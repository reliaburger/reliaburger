//! Bounded node-scoped CPU and memory pressure.
//!
//! Workload CPU and memory faults edit an existing workload cgroup. That
//! cannot exercise a whole node. This controller instead owns a dedicated
//! cgroup and a child copy of `bun`, so the experiment consumes real capacity
//! without moving Bun's control-plane process into the pressured cgroup.
//!
//! The primitive is deliberately opt-in. Both percentages are constrained by
//! server-owned `[testing]` limits, which default to zero. Linux cgroup v2 is
//! required; Apple Container and rootless nodes report the capability as
//! unavailable.
//!
//! Control ordering matters: the memory ceiling is written before the helper
//! spawns (it bounds the ballast allocation), but the CPU quota is written
//! only after the helper reports ready, so startup page-faulting is never
//! throttled against the readiness timeout.

use std::path::{Path, PathBuf};

use crate::smoker::types::FaultId;

/// The cgroup subtree owned exclusively by node-pressure helpers.
pub const NODE_PRESSURE_CGROUP_ROOT: &str = "/sys/fs/cgroup/reliaburger-chaos";
const CPU_PERIOD_US: u64 = 100_000;
#[cfg(target_os = "linux")]
const HELPER_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// Operator-owned bounds for node pressure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodePressureLimits {
    /// Largest total-node CPU percentage a helper may consume.
    pub max_cpu_percentage: u8,
    /// Largest total-node memory-usage target a helper may request.
    pub max_memory_percentage: u8,
}

impl NodePressureLimits {
    /// Whether the operator enabled at least one pressure dimension.
    pub fn enabled(self) -> bool {
        self.max_cpu_percentage > 0 || self.max_memory_percentage > 0
    }
}

/// Validate a pressure request against server-owned limits.
pub fn validate_request(
    cpu_percentage: u8,
    memory_percentage: u8,
    limits: NodePressureLimits,
) -> Result<(), String> {
    if cpu_percentage == 0 && memory_percentage == 0 {
        return Err("node pressure must request CPU, memory, or both".to_string());
    }
    if cpu_percentage > limits.max_cpu_percentage {
        return Err(format!(
            "node CPU pressure {cpu_percentage}% exceeds the configured maximum of {}%",
            limits.max_cpu_percentage
        ));
    }
    if memory_percentage > limits.max_memory_percentage {
        return Err(format!(
            "node memory pressure {memory_percentage}% exceeds the configured maximum of {}%",
            limits.max_memory_percentage
        ));
    }
    Ok(())
}

/// CPU quota for a helper consuming `percentage` of every available core.
pub fn node_cpu_max(percentage: u8, cores: u32) -> String {
    let quota = CPU_PERIOD_US
        .saturating_mul(cores.max(1) as u64)
        .saturating_mul(percentage as u64)
        / 100;
    format!("{} {CPU_PERIOD_US}", quota.max(1))
}

/// Bytes a helper must make resident to bring total node usage to a target.
///
/// `available_bytes` comes from Linux `MemAvailable`, which accounts for
/// reclaimable cache. If the node is already at or above the requested usage,
/// no extra memory is allocated.
pub fn memory_bytes_to_target(
    total_bytes: u64,
    available_bytes: u64,
    target_percentage: u8,
) -> u64 {
    let used = total_bytes.saturating_sub(available_bytes.min(total_bytes));
    let target = total_bytes.saturating_mul(target_percentage as u64) / 100;
    target.saturating_sub(used)
}

/// Hard cgroup ceiling for a requested share of physical node memory.
///
/// This ceiling is independent of the node's momentary usage. The helper
/// recalculates how much ballast it needs after joining the cgroup, so deriving
/// the ceiling from an earlier delta would race with that calculation.
pub fn node_memory_max(total_bytes: u64, target_percentage: u8) -> u64 {
    total_bytes.saturating_mul(target_percentage as u64) / 100
}

/// Owns any live node-pressure helper on this Bun process.
#[derive(Default)]
pub struct NodePressureController {
    limits: NodePressureLimits,
    executable: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    active: std::collections::HashMap<FaultId, NodePressureHandle>,
    /// Cgroup directories whose helper was killed but whose (now-empty)
    /// directory failed to remove — retried on each health tick. Freeing the
    /// `active` slot regardless of this is what stops a transient removal
    /// failure from wedging every future pressure fault.
    #[cfg(target_os = "linux")]
    pending_cleanup: Vec<PathBuf>,
}

#[cfg(target_os = "linux")]
struct NodePressureHandle {
    child: tokio::process::Child,
    cgroup: PathBuf,
    // Dropping the owner aborts the drain, including a pipe held by a descendant.
    _stderr_tasks: tokio::task::JoinSet<()>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Default)]
struct HelperDiagnostic {
    prefix: Vec<u8>,
    truncated: bool,
    read_error: Option<String>,
}

#[cfg(target_os = "linux")]
fn capture_helper_stderr(
    mut stderr: tokio::process::ChildStderr,
) -> (
    tokio::task::JoinSet<()>,
    tokio::sync::watch::Receiver<HelperDiagnostic>,
) {
    use tokio::io::AsyncReadExt;

    const PREFIX_LIMIT: usize = 8192;
    let (sender, receiver) = tokio::sync::watch::channel(HelperDiagnostic::default());
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        let mut diagnostic = HelperDiagnostic::default();
        let mut buffer = [0; 4096];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) => break,
                Ok(count) => {
                    let retained = count.min(PREFIX_LIMIT - diagnostic.prefix.len());
                    let newly_truncated = retained < count && !diagnostic.truncated;
                    diagnostic.prefix.extend_from_slice(&buffer[..retained]);
                    diagnostic.truncated |= retained < count;
                    if retained > 0 || newly_truncated {
                        sender.send_replace(diagnostic.clone());
                    }
                }
                Err(error) => {
                    diagnostic.read_error = Some(error.to_string());
                    sender.send_replace(diagnostic);
                    break;
                }
            }
        }
    });
    (tasks, receiver)
}

impl NodePressureController {
    /// Configure the controller and clean leftovers owned by a crashed Bun.
    ///
    /// Returns whether the primitive was usable at startup. A false result
    /// is capability evidence, not a fault: the default policy intentionally
    /// disables pressure. It isn't final either: the host may enable the cpu
    /// and memory controllers later, so [`apply`](Self::apply) and
    /// [`probe`] prepare the cgroup again before relying on it (#2242).
    pub fn configure(&mut self, limits: NodePressureLimits, executable: PathBuf) -> bool {
        self.limits = limits;
        self.executable = Some(executable);
        match prepare_controller(limits) {
            Ok(()) => true,
            Err(reason) => {
                if limits.enabled() {
                    crate::diag!("smoker: node pressure is unavailable for now: {reason}");
                }
                false
            }
        }
    }

    /// Whether `apply` would accept this request now: within the server's
    /// limits, with no other pressure fault active. Cheap, so the agent loop
    /// can refuse a request before it hands the helper's start to a task.
    /// Whether the cgroup hierarchy is usable is `apply`'s question: that
    /// answer needs cgroupfs I/O, and it can change after startup.
    pub fn check_apply(&self, cpu_percentage: u8, memory_percentage: u8) -> Result<(), String> {
        validate_request(cpu_percentage, memory_percentage, self.limits)?;
        #[cfg(not(target_os = "linux"))]
        return Err("node pressure requires Linux cgroup v2".to_string());
        #[cfg(target_os = "linux")]
        if !self.active.is_empty() {
            return Err(
                "a node-pressure fault is already active; clear it before starting another"
                    .to_string(),
            );
        }
        #[cfg(target_os = "linux")]
        Ok(())
    }

    /// Start one bounded helper. Concurrent pressure faults are refused so
    /// independent requests cannot add up past the configured ceiling.
    pub async fn apply(
        &mut self,
        id: FaultId,
        cpu_percentage: u8,
        memory_percentage: u8,
    ) -> Result<(), String> {
        self.check_apply(cpu_percentage, memory_percentage)?;

        #[cfg(not(target_os = "linux"))]
        {
            let _ = id;
            Err("node pressure requires Linux cgroup v2".to_string())
        }

        #[cfg(target_os = "linux")]
        {
            let executable = self
                .executable
                .as_ref()
                .ok_or_else(|| "node-pressure helper executable is unavailable".to_string())?;
            // Prepare again on every use: the controllers may have come on
            // since startup, or been switched off by the host (#2242).
            prepare(self.limits)
                .await
                .map_err(|reason| format!("node pressure is unavailable: {reason}"))?;
            let cgroup = Path::new(NODE_PRESSURE_CGROUP_ROOT).join(id.to_string());
            // Setting up writes cgroupfs, and a failed setup removes the
            // cgroup, which retries with a sleep: off the runtime (#1860).
            // The await is before the creator's thread is recorded below.
            let prepared = cgroup.clone();
            let (_memory_ceiling_bytes, cores) = tokio::task::spawn_blocking(move || {
                prepare_fault_cgroup(&prepared, memory_percentage)
            })
            .await
            .map_err(|e| format!("cgroup setup task panicked: {e}"))??;

            // No await may move this task to another worker between recording
            // the creator and spawn: Linux ties PDEATHSIG to this exact thread.
            // SAFETY: gettid reads the caller's kernel thread ID without pointers.
            let parent_tid = unsafe { libc::gettid() };
            let mut command = tokio::process::Command::new(executable);
            command
                .arg("__node-pressure-helper")
                .arg("--cgroup")
                .arg(&cgroup)
                .arg("--parent-pid")
                .arg(std::process::id().to_string())
                .arg("--parent-tid")
                .arg(parent_tid.to_string())
                .arg("--memory-percentage")
                .arg(memory_percentage.to_string())
                .arg("--cpu-workers")
                .arg(if cpu_percentage > 0 { cores } else { 0 }.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);

            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    let _ = remove_fault_cgroup_async(cgroup.clone()).await;
                    return Err(format!("failed to start node-pressure helper: {error}"));
                }
            };
            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = remove_fault_cgroup_async(cgroup.clone()).await;
                return Err("node-pressure helper stdout was not captured".to_string());
            };
            let Some(stderr) = child.stderr.take() else {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = remove_fault_cgroup_async(cgroup.clone()).await;
                return Err("node-pressure helper stderr was not captured".to_string());
            };
            let (mut stderr_tasks, diagnostic) = capture_helper_stderr(stderr);
            // A malformed helper must not grow the readiness buffer indefinitely.
            let mut reader = tokio::io::BufReader::new(tokio::io::AsyncReadExt::take(stdout, 64));
            let mut ready = String::new();
            let started = tokio::time::timeout(
                HELPER_START_TIMEOUT,
                tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut ready),
            )
            .await;
            if !matches!(&started, Ok(Ok(_))) || ready.trim() != "ready" {
                let readiness = if started.is_err() {
                    "did not become ready within 4 seconds".to_string()
                } else {
                    format!("failed before readiness: {started:?}; stdout: {ready:?}")
                };
                let status = child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|status| status.to_string())
                    .unwrap_or_else(|| "still running".to_string());
                let _ = child.kill().await;
                let _ = child.wait().await;
                // A descendant can retain the pipe after the helper exits. Keep
                // the prefix already observed even if EOF never arrives.
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(100),
                    stderr_tasks.join_next(),
                )
                .await;
                let diagnostic = diagnostic.borrow().clone();
                let stderr_message = String::from_utf8_lossy(&diagnostic.prefix);
                let truncation = if diagnostic.truncated {
                    " (truncated)"
                } else {
                    ""
                };
                // BLOCKING-OK: cgroupfs reads, answered from memory, for a failed helper's diagnostic
                let memory_events =
                    std::fs::read_to_string(cgroup.join("memory.events")).unwrap_or_default();
                // BLOCKING-OK: cgroupfs, answered from memory
                let memory_current =
                    std::fs::read_to_string(cgroup.join("memory.current")).unwrap_or_default();
                // BLOCKING-OK: cgroupfs, answered from memory
                let memory_peak =
                    std::fs::read_to_string(cgroup.join("memory.peak")).unwrap_or_default();
                // BLOCKING-OK: cgroupfs, answered from memory
                let memory_max =
                    std::fs::read_to_string(cgroup.join("memory.max")).unwrap_or_default();
                let reason = format!(
                    "node-pressure helper {readiness} \
                     (status: {status}; stderr: {stderr_message:?}{truncation}; \
                     stderr read error: {:?}; memory.current: {:?}; memory.peak: {:?}; \
                     memory.max: {:?}; memory.events: {:?})",
                    diagnostic.read_error,
                    memory_current.trim(),
                    memory_peak.trim(),
                    memory_max.trim(),
                    memory_events.trim(),
                );
                let _ = remove_fault_cgroup_async(cgroup.clone()).await;
                return Err(reason);
            }

            // Throttle only after the helper is resident and ready. The spin
            // workers run unthrottled for at most this one round-trip; the
            // memory ceiling has bounded the allocation since before spawn.
            if cpu_percentage > 0
                // BLOCKING-OK: cgroupfs, an in-memory kernel interface: no disk behind it
                && let Err(error) = write_control(
                    &cgroup,
                    "cpu.max",
                    &node_cpu_max(cpu_percentage, cores as u32),
                )
            {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let _ = remove_fault_cgroup_async(cgroup.clone()).await;
                return Err(error);
            }

            self.active.insert(
                id,
                NodePressureHandle {
                    child,
                    cgroup,
                    _stderr_tasks: stderr_tasks,
                },
            );
            Ok(())
        }
    }

    /// Terminate a helper and remove its owned cgroup.
    pub async fn clear(&mut self, id: FaultId) -> Result<(), String> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = id;
            Ok(())
        }

        #[cfg(target_os = "linux")]
        {
            let Some(mut handle) = self.active.remove(&id) else {
                return Ok(());
            };
            let _ = handle.child.kill().await;
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(2), handle.child.wait()).await;
            // The helper is dead and the active slot is already freed, so a
            // transient directory-removal failure can never wedge future
            // pressure faults. Queue the empty directory for `retry_pending_cleanup`
            // rather than re-inserting into `active` (the old bug).
            if let Err(error) = remove_fault_cgroup_async(handle.cgroup.clone()).await {
                self.pending_cleanup.push(handle.cgroup);
                return Err(error);
            }
            Ok(())
        }
    }

    /// Terminate every helper this controller started, for shutdown.
    pub async fn clear_all(&mut self) {
        #[cfg(target_os = "linux")]
        {
            let ids: Vec<FaultId> = self.active.keys().copied().collect();
            for id in ids {
                if let Err(error) = self.clear(id).await {
                    crate::diag!("smoker: clear node pressure for {id} failed: {error}");
                }
            }
        }
    }

    /// Whether a lingering cgroup directory awaits `retry_pending_cleanup`.
    pub fn has_pending_cleanup(&self) -> bool {
        #[cfg(target_os = "linux")]
        return !self.pending_cleanup.is_empty();
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Establish that no pressure process remains, including helpers inherited
    /// from an earlier Bun process. A cleanup error must retain cluster capacity.
    pub async fn confirm_no_helpers(&self) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            tokio::task::spawn_blocking(|| {
                let root = Path::new(NODE_PRESSURE_CGROUP_ROOT);
                if !root.try_exists().map_err(|error| error.to_string())? {
                    return Ok(());
                }
                for entry in std::fs::read_dir(root).map_err(|error| error.to_string())? {
                    let path = entry.map_err(|error| error.to_string())?.path();
                    if !path.is_dir() {
                        continue;
                    }
                    let processes = std::fs::read_to_string(path.join("cgroup.procs"))
                        .map_err(|error| format!("cannot establish pressure cleanup: {error}"))?;
                    if !processes.trim().is_empty() {
                        return Err("node pressure helpers remain active".to_string());
                    }
                }
                Ok(())
            })
            .await
            .map_err(|error| error.to_string())?
        }
        #[cfg(not(target_os = "linux"))]
        Err("node pressure cleanup requires Linux cgroup evidence".to_string())
    }

    /// Re-attempt removal of any cgroup directory that lingered after its helper
    /// was killed (a transient busy/permission error during `clear` or expiry).
    /// Invoked on each health tick; a directory that still won't remove stays
    /// queued for the next tick. No-op off Linux.
    pub async fn retry_pending_cleanup(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if self.pending_cleanup.is_empty() {
                return;
            }
            let mut still_pending = Vec::new();
            for cgroup in std::mem::take(&mut self.pending_cleanup) {
                if remove_fault_cgroup_async(cgroup.clone()).await.is_err() {
                    still_pending.push(cgroup);
                }
            }
            self.pending_cleanup = still_pending;
        }
    }
}

/// Remove a fault cgroup off the async runtime. The removal polls the kernel
/// with short sleeps, so running it inline would block a tokio worker; keep it
/// on the blocking pool.
#[cfg(target_os = "linux")]
async fn remove_fault_cgroup_async(cgroup: PathBuf) -> Result<(), String> {
    tokio::task::spawn_blocking(move || remove_fault_cgroup(&cgroup))
        .await
        .map_err(|e| format!("cgroup cleanup task panicked: {e}"))?
}

/// Prepare node pressure's cgroup for a fault, or say what is missing.
///
/// Idempotent and cheap once the cgroup is ready, so it runs before every
/// pressure fault: a host that enabled the cpu and memory controllers after
/// Bun started gets node pressure without a restart (#2242). It may create
/// the cgroup and enable controllers, so only `apply` calls it; a capability
/// report calls [`probe`], which writes nothing. The cgroupfs work runs on
/// the blocking pool.
pub async fn prepare(limits: NodePressureLimits) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        tokio::task::spawn_blocking(move || ensure_ready(limits))
            .await
            .map_err(|error| format!("node-pressure preparation task panicked: {error}"))?
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = limits;
        Err("node pressure requires Linux cgroup v2".to_string())
    }
}

/// Whether a pressure fault could run now, without changing anything: what
/// `/v1/capabilities` reports, which any token may read, so it mustn't
/// create cgroups or enable controllers on the host (#2323). `Ok` means
/// [`prepare`] would succeed, given the permission to write. The error says
/// what is missing.
pub async fn probe(limits: NodePressureLimits) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        tokio::task::spawn_blocking(move || {
            check_policy(limits)?;
            check_controllers(Path::new(NODE_PRESSURE_CGROUP_ROOT))
        })
        .await
        .map_err(|error| format!("node-pressure probe task panicked: {error}"))?
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = limits;
        Err("node pressure requires Linux cgroup v2".to_string())
    }
}

/// Startup preparation: clean leftovers from a crashed Bun, then prepare.
#[cfg(target_os = "linux")]
fn prepare_controller(limits: NodePressureLimits) -> Result<(), String> {
    if crate::grill::rootless::is_rootless() {
        return Err("rootless Bun has no delegated pressure cgroup".to_string());
    }
    let root = Path::new(NODE_PRESSURE_CGROUP_ROOT);
    // Policy controls new faults, not our responsibility for existing helpers.
    // Do not create or enable a cgroup hierarchy when pressure is disabled.
    if root
        .try_exists()
        .map_err(|error| format!("failed to inspect {}: {error}", root.display()))?
    {
        cleanup_stale_cgroups(root)?;
    }
    ensure_ready(limits)
}

#[cfg(not(target_os = "linux"))]
fn prepare_controller(_limits: NodePressureLimits) -> Result<(), String> {
    Err("node pressure requires Linux cgroup v2".to_string())
}

/// Every precondition for a pressure fault, without touching live helpers.
#[cfg(target_os = "linux")]
fn ensure_ready(limits: NodePressureLimits) -> Result<(), String> {
    check_policy(limits)?;
    ensure_controllers(Path::new(NODE_PRESSURE_CGROUP_ROOT))
}

/// The preconditions that aren't cgroupfs: a rootful Bun, and a policy
/// that allows pressure.
#[cfg(target_os = "linux")]
fn check_policy(limits: NodePressureLimits) -> Result<(), String> {
    if crate::grill::rootless::is_rootless() {
        return Err("rootless Bun has no delegated pressure cgroup".to_string());
    }
    if !limits.enabled() {
        return Err("node pressure is disabled by policy".to_string());
    }
    Ok(())
}

/// The cpu and memory controllers `root`'s children would get, read only:
/// `Ok` when `root` offers both, or when its parent does, which
/// [`ensure_controllers`] then delegates. A `root` that doesn't exist yet is
/// judged by its parent alone, as `ensure_controllers` would create it.
#[cfg(any(target_os = "linux", test))]
fn check_controllers(root: &Path) -> Result<(), String> {
    const REQUIRED: [&str; 2] = ["cpu", "memory"];
    let offers = |listed: &str, wanted: &str| listed.split_whitespace().any(|item| item == wanted);
    let at_root = std::fs::read_to_string(root.join("cgroup.controllers")).unwrap_or_default();
    if REQUIRED.iter().all(|required| offers(&at_root, required)) {
        return Ok(());
    }
    let parent = root
        .parent()
        .ok_or_else(|| format!("{} has no parent cgroup", root.display()))?;
    let parent_offers =
        std::fs::read_to_string(parent.join("cgroup.controllers")).unwrap_or_default();
    match REQUIRED
        .iter()
        .find(|required| !offers(&parent_offers, required))
    {
        Some(absent) => Err(format!(
            "cgroup v2 {absent} controller is unavailable: {} doesn't offer it",
            parent.display()
        )),
        None => Ok(()),
    }
}

/// Make `root` a cgroup whose children get the cpu and memory controllers.
///
/// A cgroup only offers the controllers its parent enabled in the parent's
/// `cgroup.subtree_control`. systemd enables them at the root lazily, when a
/// unit first asks, so a fresh boot can leave them off (#2242). If the
/// parent offers them, we enable them there ourselves, as runc does for a
/// container's ancestors. Only missing controllers are written, so a ready
/// cgroup costs two reads.
#[cfg(any(target_os = "linux", test))]
fn ensure_controllers(root: &Path) -> Result<(), String> {
    const REQUIRED: [&str; 2] = ["cpu", "memory"];
    let lacks = |listed: &str, wanted: &str| !listed.split_whitespace().any(|item| item == wanted);

    std::fs::create_dir_all(root)
        .map_err(|error| format!("failed to create {}: {error}", root.display()))?;
    let offered = std::fs::read_to_string(root.join("cgroup.controllers"))
        .map_err(|error| format!("failed to read cgroup controllers: {error}"))?;
    let undelegated: Vec<_> = REQUIRED
        .into_iter()
        .filter(|required| lacks(&offered, required))
        .collect();
    if !undelegated.is_empty() {
        let parent = root
            .parent()
            .ok_or_else(|| format!("{} has no parent cgroup", root.display()))?;
        // A missing file reads as "offers nothing", which the check below
        // reports with the controller's name.
        let parent_offers =
            std::fs::read_to_string(parent.join("cgroup.controllers")).unwrap_or_default();
        if let Some(absent) = undelegated
            .iter()
            .find(|required| lacks(&parent_offers, required))
        {
            return Err(format!(
                "cgroup v2 {absent} controller is unavailable: {} doesn't offer it",
                parent.display()
            ));
        }
        let enable: Vec<_> = undelegated.iter().map(|item| format!("+{item}")).collect();
        std::fs::write(parent.join("cgroup.subtree_control"), enable.join(" ")).map_err(
            |error| {
                format!(
                    "failed to enable {} in {}: {error}",
                    undelegated.join(" and "),
                    parent.display()
                )
            },
        )?;
    }

    let enabled = std::fs::read_to_string(root.join("cgroup.subtree_control")).unwrap_or_default();
    let missing: Vec<_> = REQUIRED
        .into_iter()
        .filter(|required| lacks(&enabled, required))
        .map(|item| format!("+{item}"))
        .collect();
    if !missing.is_empty() {
        std::fs::write(root.join("cgroup.subtree_control"), missing.join(" "))
            .map_err(|error| format!("failed to enable pressure cgroup controllers: {error}"))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn cleanup_stale_cgroups(root: &Path) -> Result<(), String> {
    let entries = std::fs::read_dir(root)
        .map_err(|error| format!("failed to inspect {}: {error}", root.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("failed to inspect pressure cgroup: {error}"))?;
        if entry.file_name().to_string_lossy().starts_with("fault-") {
            remove_fault_cgroup(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn prepare_fault_cgroup(cgroup: &Path, memory_percentage: u8) -> Result<(u64, usize), String> {
    std::fs::create_dir(cgroup)
        .map_err(|error| format!("failed to create {}: {error}", cgroup.display()))?;
    let setup = (|| {
        let memory_ceiling = if memory_percentage == 0 {
            0
        } else {
            let (total, _) = read_linux_memory()?;
            node_memory_max(total, memory_percentage)
        };
        if memory_percentage > 0 {
            write_control(cgroup, "memory.max", &memory_ceiling.to_string())?;
            write_control_if_present(cgroup, "memory.swap.max", "0")?;
            write_control_if_present(cgroup, "memory.oom.group", "1")?;
        }

        // The CPU quota is deliberately NOT written here. The helper faults
        // its ballast in while inside this cgroup; a pre-applied quota would
        // throttle that startup work and race the readiness timeout. `apply`
        // writes `cpu.max` once the helper reports ready. The memory ceiling
        // must stay pre-spawn: it is the safety bound on the allocation.
        let cores = std::thread::available_parallelism()
            .map(|cores| cores.get())
            .unwrap_or(1);
        Ok((memory_ceiling, cores))
    })();
    if setup.is_err() {
        let _ = remove_fault_cgroup(cgroup);
    }
    setup
}

#[cfg(target_os = "linux")]
fn remove_fault_cgroup(cgroup: &Path) -> Result<(), String> {
    if !cgroup.exists() {
        return Ok(());
    }
    write_control_if_present(cgroup, "cgroup.kill", "1")?;
    for _ in 0..20 {
        match std::fs::remove_dir(cgroup) {
            Ok(()) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::DirectoryNotEmpty
                        | std::io::ErrorKind::ResourceBusy
                        | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => {
                return Err(format!(
                    "failed to remove pressure cgroup {}: {error}",
                    cgroup.display()
                ));
            }
        }
    }
    Err(format!(
        "pressure cgroup {} remained populated after cleanup",
        cgroup.display()
    ))
}

#[cfg(target_os = "linux")]
fn write_control(cgroup: &Path, name: &str, value: &str) -> Result<(), String> {
    std::fs::write(cgroup.join(name), value)
        .map_err(|error| format!("failed to write {name} for {}: {error}", cgroup.display()))
}

#[cfg(target_os = "linux")]
fn write_control_if_present(cgroup: &Path, name: &str, value: &str) -> Result<(), String> {
    let path = cgroup.join(name);
    if path.exists() {
        std::fs::write(&path, value)
            .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn read_linux_memory() -> Result<(u64, u64), String> {
    let meminfo = std::fs::read_to_string("/proc/meminfo")
        .map_err(|error| format!("failed to read /proc/meminfo: {error}"))?;
    parse_linux_meminfo(&meminfo)
}

/// Parse total and available memory from Linux `/proc/meminfo`.
pub fn parse_linux_meminfo(meminfo: &str) -> Result<(u64, u64), String> {
    fn value(meminfo: &str, key: &str) -> Option<u64> {
        meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix(key)?;
            rest.split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
                .map(|kib| kib.saturating_mul(1024))
        })
    }
    let total =
        value(meminfo, "MemTotal:").ok_or_else(|| "MemTotal is absent from meminfo".to_string())?;
    let available = value(meminfo, "MemAvailable:")
        .ok_or_else(|| "MemAvailable is absent from meminfo".to_string())?;
    Ok((total, available))
}

/// Run inside the hidden helper subprocess.
#[cfg(target_os = "linux")]
pub fn run_helper(
    cgroup: &Path,
    parent_pid: u32,
    parent_tid: u32,
    memory_percentage: u8,
    cpu_workers: usize,
) -> Result<(), String> {
    // Linux ties this signal to the creating thread, not the parent's whole
    // process. A Tokio worker exiting can therefore end pressure early; the
    // cgroup remains owned until the controller confirms cleanup.
    // SAFETY: PR_SET_PDEATHSIG only changes this process's parent-death
    // signal. SIGKILL has no handler and needs no shared memory invariants.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } != 0 {
        return Err(format!(
            "failed to set parent-death signal: {}",
            std::io::Error::last_os_error()
        ));
    }
    // Close the fork/exec race: if Bun died before prctl took effect, this
    // helper has already been reparented and must exit rather than pressuring
    // a node without an owner.
    // SAFETY: getppid reads process metadata and does not dereference memory.
    let actual_parent = unsafe { libc::getppid() } as u32;
    if actual_parent == 1 || actual_parent != parent_pid {
        return Err("node-pressure helper lost its Bun parent before startup".to_string());
    }
    // getppid still names a live process when only its creator thread died.
    // After arming the signal, require that task to remain in the parent group.
    let parent_thread = PathBuf::from(format!("/proc/{parent_pid}/task/{parent_tid}"));
    if !parent_thread
        .try_exists()
        .map_err(|error| format!("cannot inspect Bun parent thread: {error}"))?
    {
        return Err("node-pressure helper lost its Bun parent thread before startup".to_string());
    }
    std::fs::write(cgroup.join("cgroup.procs"), std::process::id().to_string())
        .map_err(|error| format!("failed to join pressure cgroup: {error}"))?;

    // Re-read after joining the cgroup. Starting the helper itself consumes
    // memory; calculating only in the parent would add that overhead on top
    // of the requested node target.
    let memory_bytes = if memory_percentage == 0 {
        0
    } else {
        let (total, available) = read_linux_memory()?;
        memory_bytes_to_target(total, available, memory_percentage)
    };
    let memory_len = usize::try_from(memory_bytes)
        .map_err(|_| "requested pressure memory does not fit this architecture".to_string())?;
    let mut ballast = Vec::new();
    ballast
        .try_reserve_exact(memory_len)
        .map_err(|error| format!("failed to reserve pressure memory: {error}"))?;
    // Fill by page-sized memcpy, not `resize(len, 0xa5)`: an unoptimised
    // build lowers the per-byte resize loop to ~100 MB/s, slow enough to
    // trip the parent's readiness timeout on multi-hundred-MB deltas.
    const PAGE: usize = 4096;
    let page = [0xa5u8; PAGE];
    while memory_len - ballast.len() >= PAGE {
        ballast.extend_from_slice(&page);
    }
    let tail = memory_len - ballast.len();
    ballast.extend_from_slice(&page[..tail]);

    let mut workers = Vec::with_capacity(cpu_workers);
    for _ in 0..cpu_workers {
        workers.push(std::thread::spawn(|| {
            let mut value = 1u64;
            loop {
                value = value.wrapping_mul(6364136223846793005).wrapping_add(1);
                std::hint::black_box(value);
            }
        }));
    }

    use std::io::Write as _;
    crate::diag_stdout!("ready");
    std::io::stdout()
        .flush()
        .map_err(|error| format!("failed to report helper readiness: {error}"))?;

    // Keep both the resident pages and worker handles owned until Bun clears
    // the fault, its TTL expires, or PR_SET_PDEATHSIG terminates this process.
    std::hint::black_box(&ballast);
    std::hint::black_box(&workers);
    loop {
        std::thread::park();
    }
}

/// Non-Linux helper guard. The hidden subcommand exists for a stable CLI shape
/// but cannot apply pressure without cgroup v2.
#[cfg(not(target_os = "linux"))]
pub fn run_helper(
    _cgroup: &Path,
    _parent_pid: u32,
    _parent_tid: u32,
    _memory_percentage: u8,
    _cpu_workers: usize,
) -> Result<(), String> {
    Err("node pressure requires Linux cgroup v2".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C4: a queued cleanup that now succeeds (here, an already-absent
    /// directory) is drained, freeing the controller — so a transient removal
    /// failure never permanently blocks new pressure faults.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn retry_pending_cleanup_drains_removable_directories() {
        let mut controller = NodePressureController::default();
        controller.pending_cleanup.push(std::path::PathBuf::from(
            "/sys/fs/cgroup/reliaburger-chaos/nonexistent-retry-test",
        ));
        controller.retry_pending_cleanup().await;
        assert!(
            controller.pending_cleanup.is_empty(),
            "an absent directory removes cleanly and leaves the queue empty"
        );
    }

    #[test]
    fn request_needs_work_and_stays_under_both_server_ceilings() {
        let limits = NodePressureLimits {
            max_cpu_percentage: 80,
            max_memory_percentage: 90,
        };
        assert!(validate_request(80, 90, limits).is_ok());
        assert!(validate_request(0, 90, limits).is_ok());
        assert!(validate_request(80, 0, limits).is_ok());
        assert!(
            validate_request(0, 0, limits)
                .unwrap_err()
                .contains("must request")
        );
        assert!(
            validate_request(81, 90, limits)
                .unwrap_err()
                .contains("CPU")
        );
        assert!(
            validate_request(80, 91, limits)
                .unwrap_err()
                .contains("memory")
        );
    }

    #[test]
    fn quota_scales_across_the_whole_node() {
        assert_eq!(node_cpu_max(80, 1), "80000 100000");
        assert_eq!(node_cpu_max(80, 4), "320000 100000");
    }

    #[test]
    fn memory_allocation_targets_total_usage_not_an_extra_percentage() {
        let gib = 1024 * 1024 * 1024;
        assert_eq!(memory_bytes_to_target(10 * gib, 6 * gib, 90), 5 * gib);
        assert_eq!(memory_bytes_to_target(10 * gib, gib, 90), 0);
        assert_eq!(node_memory_max(10 * gib, 90), 9 * gib);
    }

    /// A fake cgroup v2 tree: `parent` stands in for `/sys/fs/cgroup` and
    /// `parent/reliaburger-chaos` for the pressure root.
    fn fake_cgroup_tree() -> (tempfile::TempDir, PathBuf) {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("reliaburger-chaos");
        std::fs::create_dir(&root).unwrap();
        // A fresh child cgroup offers nothing until its parent delegates.
        std::fs::write(root.join("cgroup.controllers"), "").unwrap();
        (parent, root)
    }

    /// #2242: Bun started before systemd enabled cpu and memory at the
    /// root, so the first preparation failed. Once the controllers exist,
    /// the next preparation must succeed without a Bun restart.
    #[test]
    fn preparation_succeeds_once_controllers_appear_after_startup() {
        let (_parent, root) = fake_cgroup_tree();

        let error = ensure_controllers(&root).expect_err("nothing is delegated yet");
        assert!(error.contains("cpu controller is unavailable"), "{error}");

        // systemd (or runc) later enables cpu and memory at the root.
        std::fs::write(root.join("cgroup.controllers"), "cpu memory pids").unwrap();

        ensure_controllers(&root).expect("controllers now exist");
        assert_eq!(
            std::fs::read_to_string(root.join("cgroup.subtree_control")).unwrap(),
            "+cpu +memory"
        );
    }

    /// #2242: the parent offers cpu and memory but hasn't delegated them,
    /// which is how a fresh appliance boot looks. Preparation delegates
    /// them itself, as runc does for a container's ancestors.
    #[test]
    fn preparation_delegates_controllers_the_parent_offers() {
        let (parent, root) = fake_cgroup_tree();
        std::fs::write(
            parent.path().join("cgroup.controllers"),
            "cpuset cpu io memory pids",
        )
        .unwrap();
        std::fs::write(parent.path().join("cgroup.subtree_control"), "").unwrap();

        ensure_controllers(&root).expect("the parent can delegate");
        assert_eq!(
            std::fs::read_to_string(parent.path().join("cgroup.subtree_control")).unwrap(),
            "+cpu +memory"
        );
    }

    /// Preparation runs before every use, so it must not rewrite controls
    /// that are already right (a live helper may be using them).
    #[test]
    fn preparation_leaves_enabled_controllers_alone() {
        let (_parent, root) = fake_cgroup_tree();
        std::fs::write(root.join("cgroup.controllers"), "cpu memory").unwrap();
        std::fs::write(root.join("cgroup.subtree_control"), "cpu memory").unwrap();

        ensure_controllers(&root).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("cgroup.subtree_control")).unwrap(),
            "cpu memory"
        );
    }

    /// Every file under `dir`, with its contents, to compare before and
    /// after.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, String)> {
        let mut files = Vec::new();
        for entry in walkdir(dir) {
            let contents = std::fs::read_to_string(&entry).unwrap_or_default();
            files.push((entry, contents));
        }
        files.sort();
        files
    }

    fn walkdir(dir: &Path) -> Vec<PathBuf> {
        let mut found = vec![dir.to_path_buf()];
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(walkdir(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    /// #2323: any token may read `/v1/capabilities`, so its probe answers
    /// as preparation would, and creates and writes nothing.
    #[test]
    fn the_capability_probe_creates_and_writes_nothing() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("reliaburger-chaos");
        std::fs::write(parent.path().join("cgroup.controllers"), "cpu io").unwrap();
        std::fs::write(parent.path().join("cgroup.subtree_control"), "").unwrap();
        let before = snapshot(parent.path());

        let error = check_controllers(&root).expect_err("the parent lacks memory");
        assert!(
            error.contains("memory controller is unavailable"),
            "{error}"
        );
        std::fs::write(parent.path().join("cgroup.controllers"), "cpu io memory").unwrap();
        let before_ready = snapshot(parent.path());
        check_controllers(&root).expect("the parent offers both, so apply could delegate");

        assert!(!root.exists(), "the probe created the pressure cgroup");
        assert_eq!(snapshot(parent.path()), before_ready);
        assert_ne!(before, before_ready);
        // An existing root that offers both is ready, whatever the parent says.
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("cgroup.controllers"), "cpu memory").unwrap();
        std::fs::write(parent.path().join("cgroup.controllers"), "").unwrap();
        let before = snapshot(parent.path());
        check_controllers(&root).unwrap();
        assert_eq!(snapshot(parent.path()), before);
    }

    #[test]
    fn linux_meminfo_parser_uses_kibibytes() {
        let (total, available) =
            parse_linux_meminfo("MemTotal:       1024 kB\nMemAvailable:    256 kB\n").unwrap();
        assert_eq!(total, 1024 * 1024);
        assert_eq!(available, 256 * 1024);
    }
}
