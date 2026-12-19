//! Durable client of the foreground owner. All filesystem/socket operations run
//! on blocking workers except exec sockets, whose lifetime carries cancellation.
//! Cancellation never cancels an in-flight lifecycle mutation.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};

use super::InstanceId;
use super::oci::OciSpec;
use super::process_owner::{self, OwnerPhase, OwnerRecord, ProcessLaunch, remove_control_socket};
use crate::durable::validate_directory;
use crate::file_lock::{FileLock, FileLockError};

/// How long Bun waits on an owner's exec socket for the answer.
///
/// A backstop: the agent's exec deadline (at most
/// `bun::agent::MAX_EXEC_TIMEOUT`) wraps this wait in the same future and
/// fires first with an error naming the app. Below the owner's own
/// `OWNER_EXEC_DEADLINE`, so this side gives up before the owner closes the
/// socket on it (#2128).
pub(crate) const OWNER_SOCKET_EXEC_TIMEOUT: Duration = Duration::from_secs(310);

/// How long an exec may go unanswered before Bun logs what its helper is
/// doing (#2128).
///
/// Half the test kit's exec bound, so a wedged exec in a `relish test` case
/// leaves its report in the node's journal before the case gives up on it.
/// An exec that is merely long, like `relish exec app -- sleep 100`, gets one
/// line in the journal and nothing else.
const EXEC_REPORT_AFTER: Duration = Duration::from_secs(30);

mod leftovers;
mod prune;

/// How many times `prepare` starts again after a concurrent forget removed
/// the identity it was replacing.
const PREPARE_ATTEMPTS: usize = 3;

/// How long Bun waits for a dead owner's workload to go once it has killed
/// it through its cgroup (#3070). A SIGKILL'd group normally goes within
/// milliseconds; init has to reap it first.
const ORPHAN_KILL_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub(crate) struct ProcessControl {
    root: PathBuf,
    executable: PathBuf,
    inventory_reader: super::inventory::InventoryReader,
    /// Blocking owner operations still running, shared by every clone.
    in_flight: Arc<AtomicUsize>,
    /// Nonces of generations this process published and flushed, not yet
    /// started or cancelled, shared by every clone. Their start needn't
    /// flush the publication again (#2628). A `std` mutex: it is only taken
    /// on the blocking pool, briefly, and never across an `.await`.
    published: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// A directory standing in for the cgroup v2 mount, for tests. `None`,
    /// as in Bun, finds workload cgroups where the owner's gate put them.
    cgroup_mount: Option<PathBuf>,
}

/// Counts one blocking operation for as long as its closure exists, so a
/// caller that drops the future does not end the count early.
struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ProcessControl {
    pub(crate) fn new(root: PathBuf, executable: PathBuf) -> Self {
        Self {
            root,
            executable,
            inventory_reader: Default::default(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            published: Arc::default(),
            cgroup_mount: None,
        }
    }

    /// Look for workload cgroups under `mount` rather than the host's
    /// cgroup v2 mount.
    #[cfg(test)]
    fn with_cgroup_mount(mut self, mount: PathBuf) -> Self {
        self.cgroup_mount = Some(mount);
        self
    }

    /// The cgroup `spec`'s workload runs in, which only that instance owns.
    /// `None` where the gate puts workloads in no cgroup: macOS, rootless
    /// and cgroup v1 nodes.
    fn workload_cgroup(&self, spec: &OciSpec) -> Option<PathBuf> {
        match &self.cgroup_mount {
            Some(mount) => spec
                .linux
                .cgroup_path_under(mount)
                .filter(|path| path.starts_with(mount.join("reliaburger"))),
            None => process_owner::workload_cgroup(spec),
        }
    }

    /// Kill the workload of a launch whose owner died, through the
    /// workload's cgroup, and wait until its process group is gone (#3070).
    ///
    /// Nothing else can stop it: Bun never signals a recorded PID, and the
    /// only process that could, the owner, is dead. The cgroup can be
    /// trusted where a PID can't. The gate moved the workload into it
    /// before any user code ran, every descendant inherits it, and its leaf
    /// is named after this exact instance (an init container shares its
    /// app's, and runs before the app starts). So what's in it is this
    /// launch's, and a kill there can't reach a stranger that inherited a
    /// recycled PID. Retirement still needs the old proof as well, an empty
    /// process group, so the kill adds no new way to declare a workload
    /// gone. The caller holds the owner lock.
    fn kill_orphaned_workload(
        &self,
        id: &InstanceId,
        record: &OwnerRecord,
        leader: u32,
    ) -> io::Result<()> {
        let refused = |detail: &str| {
            io::Error::other(format!(
                "process owner died while its workload still runs (process group {leader}): {detail}"
            ))
        };
        let Some(cgroup) = self.workload_cgroup(&record.launch.spec) else {
            return Err(refused(
                "it has no workload cgroup to stop it by; stop that group and ask again",
            ));
        };
        crate::diag!(
            "bun: {id}: process owner died while its workload still runs; killing the workload through {}",
            cgroup.display()
        );
        let deadline = Instant::now() + ORPHAN_KILL_WAIT;
        loop {
            let emptied = kill_cgroup(&cgroup);
            if emptied.is_ok() && process_owner::process_group_absent(leader)? {
                // Empty now, and nothing can use it until this launch
                // retires: remove it, as the owner does on its own
                // retirement. One that stays must not stay frozen, or the
                // instance's next launch would join a frozen cgroup.
                if std::fs::remove_dir(&cgroup).is_err() {
                    let _ = std::fs::write(cgroup.join("cgroup.freeze"), "0");
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                let detail = match emptied {
                    Err(error) => format!("killing {} failed: {error}", cgroup.display()),
                    Ok(()) => format!(
                        "{} is empty but the process group remains",
                        cgroup.display()
                    ),
                };
                return Err(refused(&detail));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Remember that this generation's publication is durable.
    fn remember_published(&self, nonce: &str) {
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(nonce.to_owned());
    }

    /// Whether this process flushed this generation's publication, forgetting
    /// it: a nonce is started or cancelled once.
    fn take_published(&self, nonce: &str) -> bool {
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(nonce)
    }

    /// Blocking owner operations that have not finished, including ones
    /// whose caller was cancelled. See `ProcessGrill::owner_operations_in_flight`.
    pub(crate) fn operations_in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    fn directory(&self, id: &InstanceId) -> io::Result<PathBuf> {
        if id.0.is_empty()
            || id.0.len() > 200
            || !id
                .0
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        {
            return Err(io::Error::other("invalid process instance identity"));
        }
        Ok(self.root.join(&id.0))
    }

    // An inventory's read of an entry it enumerated, or none once it is gone.
    // Only a forget or a prune removes an owner directory, and only a retired
    // one, renamed away whole, so a vanished entry owned nothing (#877). A
    // directory that is still there but unreadable is corrupt and refuses.
    fn load_enumerated(&self, id: &InstanceId) -> io::Result<Option<OwnerRecord>> {
        match self.load(id) {
            Ok(record) => Ok(Some(record)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(self.directory(id)?) {
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(None),
                    _ => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn load(&self, id: &InstanceId) -> io::Result<OwnerRecord> {
        let directory = self.directory(id)?;
        validate_directory(&self.root)?;
        validate_directory(&directory)?;
        let record = process_owner::load(&directory)?;
        let launch = &record.launch;
        if launch.instance_id != *id
            || record.command != command(&launch.spec)
            || !recorded_environment_matches(&launch.spec, &record.environment)
        {
            return Err(io::Error::other(
                "process intent conflicts with instance or command",
            ));
        }
        Ok(record)
    }

    async fn run<T: Send + 'static>(
        &self,
        id: &InstanceId,
        operation: impl FnOnce(Self, InstanceId) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let this = self.clone();
        let id = id.clone();
        let in_flight = InFlight::enter(&self.in_flight);
        tokio::task::spawn_blocking(move || {
            let _in_flight = in_flight;
            operation(this, id)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(crate) async fn inventory(&self) -> io::Result<Vec<super::RuntimeLaunch>> {
        let this = self.clone();
        self.inventory_reader
            .read(async move {
                tokio::task::spawn_blocking(move || {
                    match std::fs::symlink_metadata(&this.root) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            return Ok(Vec::new());
                        }
                        Err(error) => return Err(error),
                        Ok(_) => validate_directory(&this.root)?,
                    }
                    let mut launches = Vec::new();
                    for entry in std::fs::read_dir(&this.root)? {
                        let entry = entry?;
                        let name = entry
                            .file_name()
                            .into_string()
                            .map_err(|_| io::Error::other("non-UTF-8 process launch identity"))?;
                        if name.starts_with(".preparing-") && entry.file_type()?.is_dir() {
                            // Publication precedes owner launch. An abandoned staging
                            // directory has never granted permission to execute.
                            continue;
                        }
                        let instance_id = InstanceId(name);
                        let Some(record) = this.load_enumerated(&instance_id)? else {
                            continue;
                        };
                        let launch = record.launch;
                        launches.push(super::RuntimeLaunch {
                            generation: super::RuntimeGeneration::process(&record.nonce),
                            instance_id,
                            spec: launch.spec,
                            network_reference: None,
                        });
                    }
                    launches.sort_by(|left, right| left.instance_id.0.cmp(&right.instance_id.0));
                    Ok(launches)
                })
                .await
                .map_err(io::Error::other)?
            })
            .await
    }

    /// The generation of `id`'s current launch, or `None` when it has none.
    pub(crate) async fn generation(
        &self,
        id: &InstanceId,
    ) -> io::Result<Option<super::RuntimeGeneration>> {
        self.run(id, |this, id| {
            match std::fs::symlink_metadata(this.directory(&id)?) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
                Ok(_) => this
                    .load(&id)
                    .map(|record| Some(super::RuntimeGeneration::process(&record.nonce))),
            }
        })
        .await
    }

    /// Publish a new prepared generation of `id`, replacing a retired one.
    pub(crate) async fn prepare(&self, id: &InstanceId, spec: &OciSpec) -> io::Result<()> {
        // Forgetting the retired generation (#738, #850) can remove the
        // identity while this waits for its locks, as when an app is deleted
        // and applied again at once. Nothing owns it then, so prepare again
        // from nothing, exactly as on a new node.
        for _ in 1..PREPARE_ATTEMPTS {
            match self.prepare_once(id, spec).await {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                result => return result,
            }
        }
        self.prepare_once(id, spec).await
    }

    async fn prepare_once(&self, id: &InstanceId, spec: &OciSpec) -> io::Result<()> {
        let previous_nonce = self
            .run(id, |this, id| {
                match std::fs::symlink_metadata(this.directory(&id)?) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error),
                    Ok(_) => this.load(&id).map(|record| Some(record.nonce)),
                }
            })
            .await?;
        if spec.process.args.is_empty() {
            return Err(io::Error::other("process launch has no command to run"));
        }
        let spec = spec.clone();
        self.run(id, move |this, id| {
            let directory = this.directory(&id)?;
            if let Some(parent) = this.root.parent() {
                create_parent_directories(parent)?;
            }
            create_directory(&this.root)?;
            let mut nonce = [0u8; 16];
            SystemRandom::new()
                .fill(&mut nonce)
                .map_err(|_| io::Error::other("cannot generate process capability"))?;
            let record = OwnerRecord {
                schema: 3,
                boot_id: process_owner::current_boot_id()?
                    .ok_or_else(|| io::Error::other("kernel boot identity unavailable"))?,
                nonce: hex::encode(nonce),
                command: command(&spec),
                environment: environment(&spec),
                phase: OwnerPhase::Prepared,
                launch: ProcessLaunch {
                    instance_id: id.clone(),
                    spec,
                },
                gate: None,
                stdio: None,
            };
            match std::fs::symlink_metadata(&directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if previous_nonce.is_some() {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "process generation disappeared before preparation",
                        ));
                    }
                    // No helper accepts an unpublished temporary directory.
                    // Keep the operation lock through publication and sync so
                    // another adapter cannot start an undurable generation.
                    let temporary = tempfile::Builder::new()
                        .prefix(".preparing-")
                        .permissions(std::fs::Permissions::from_mode(0o700))
                        .tempdir_in(&this.root)?;
                    let _operation = operation_lock(temporary.path())?;
                    process_owner::persist(temporary.path(), &record)?;
                    std::fs::rename(temporary.path(), &directory)?;
                    let _unpublished_path = temporary.keep();
                    sync_directory(&this.root)?;
                    this.remember_published(&record.nonce);
                    Ok(())
                }
                Err(error) => Err(error),
                Ok(_) => {
                    validate_directory(&directory)?;
                    let _operation = operation_lock(&directory)?;
                    let _owner = wait_for_owner_lock(&directory)?;
                    let previous = this.load(&id)?;
                    if previous_nonce.as_deref() != Some(previous.nonce.as_str()) {
                        return Err(io::Error::other(
                            "process generation changed before preparation",
                        ));
                    }
                    if !matches!(
                        previous.phase,
                        OwnerPhase::Retired { .. } | OwnerPhase::Cancelled
                    ) {
                        return Err(io::Error::other(
                            "previous process generation has not retired",
                        ));
                    }
                    remove_control_socket(&previous)?;
                    process_owner::persist(&directory, &record)
                }
            }
        })
        .await
    }

    /// Launch the prepared generation's owner. Returns its record once the
    /// execution gate has reported about `exec` (#905), or once the owner
    /// has retired, which it may do without recording a report.
    pub(crate) async fn start(&self, id: &InstanceId) -> io::Result<OwnerRecord> {
        // Cancellation can leave a blocking mutation queued behind another
        // operation. Bind its authority before queueing that mutation, so it
        // cannot activate a successor prepared by the intervening lock holder.
        // Cancellation during this first, read-only operation grants no launch.
        let nonce = self.record(id).await?.nonce;
        self.run(id, move |this, id| {
            let directory = this.directory(&id)?;
            let _operation = operation_lock(&directory)?;
            let record = this.load(&id)?;
            if record.nonce != nonce {
                return Err(io::Error::other(
                    "process launch generation changed before start",
                ));
            }
            // A prior preparer could have died after rename but before its
            // directory sync. Re-establish publication before any execution,
            // unless this process flushed it when it prepared it.
            if !this.take_published(&record.nonce) {
                sync_directory(&this.root)?;
            }
            if process_owner::from_previous_boot(&record)? {
                return Err(io::Error::other(
                    "process generation belongs to a previous kernel boot",
                ));
            }
            if !matches!(record.phase, OwnerPhase::Prepared) {
                return Err(io::Error::other("process generation is not prepared"));
            }
            let output = OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(directory.join("owner.log"))?;
            let mut child = tokio::process::Command::new(&this.executable)
                .args(["__process-owner", "--detach", "--directory"])
                .arg(&directory)
                .arg("--generation")
                .arg(&record.nonce)
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(output)
                .kill_on_drop(false)
                .spawn()?;
            // A long-lived helper must not depend on a waiter that Bun loses
            // during exec. Reap the short bootstrapper before returning start.
            let mut launch_status = None;
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if launch_status.is_none() {
                    launch_status = child.try_wait()?;
                }
                if launch_status.is_some_and(|status| !status.success()) {
                    return Err(io::Error::other(
                        "process owner bootstrapper failed; launch intent retained",
                    ));
                }
                let current = this.load(&id)?;
                if current.nonce != record.nonce {
                    return Err(io::Error::other("process launch generation changed"));
                }
                match current.phase {
                    // The gate reports moments after activation. Waiting
                    // for it means a binary that vanished after `create`'s
                    // check fails this start, with the reason (#905).
                    OwnerPhase::Running { .. } if launch_status.is_some() => {
                        if current.gate.is_some() {
                            return Ok(current);
                        }
                        // An owner that died before recording the report
                        // never will. Its lock is free then, and start
                        // reports what it always did: the owner ran.
                        if process_owner::lock_owner(&directory).is_ok() {
                            return Ok(current);
                        }
                    }
                    OwnerPhase::Retiring { .. } | OwnerPhase::Retired { .. }
                        if launch_status.is_some() =>
                    {
                        return Ok(current);
                    }
                    OwnerPhase::Cancelled => {
                        return Err(io::Error::other("process launch was cancelled"));
                    }
                    _ => {}
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "process owner did not start; launch intent retained",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
        .await
    }

    pub(crate) async fn record(&self, id: &InstanceId) -> io::Result<OwnerRecord> {
        self.run(id, |this, id| this.load(&id)).await
    }

    /// Absence is only an unpublished directory, never a missing journal or socket.
    ///
    /// A forget renames a retired owner's directory away whole, so a read
    /// that loses its journal because the directory went with it found a
    /// forgotten owner (#2032); a directory still there without its journal
    /// is corrupt and refuses, as the inventory's reads do (#877).
    pub(crate) async fn status_if_present(
        &self,
        id: &InstanceId,
    ) -> io::Result<Option<OwnerRecord>> {
        self.run(id, |this, id| {
            let directory = this.directory(&id)?;
            for path in [&this.root, &directory] {
                match validate_directory(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
            match this.inspect_status(&id) {
                Ok(record) => Ok(Some(record)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match std::fs::symlink_metadata(&directory) {
                        Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(None),
                        _ => Err(error),
                    }
                }
                Err(error) => Err(error),
            }
        })
        .await
    }

    pub(crate) async fn status(&self, id: &InstanceId) -> io::Result<OwnerRecord> {
        self.run(id, |this, id| this.inspect_status(&id)).await
    }

    fn inspect_status(&self, id: &InstanceId) -> io::Result<OwnerRecord> {
        let mut attempt = 1;
        loop {
            let record = self.finish_retirement(id)?;
            if !matches!(record.phase, OwnerPhase::Running { .. }) {
                return Ok(record);
            }
            let result = request(&record, "status");
            // The owner may commit completion and remove its socket between
            // reading the record and connecting. Re-read that positive proof.
            let current = self.finish_retirement(id)?;
            if current.nonce != record.nonce {
                return Err(io::Error::other(
                    "process generation changed during inspection",
                ));
            }
            if matches!(current.phase, OwnerPhase::Retired { .. }) {
                return Ok(current);
            }
            // finish_retirement just failed to take the owner lock, so the
            // owner is alive. A dropped connection only means it closed
            // this client, never that the workload is gone: ask again.
            let response = match result {
                Err(error) if dropped_connection(&error) && attempt < OWNER_REQUEST_ATTEMPTS => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                result => result?,
            };
            let phase: OwnerPhase = serde_json::from_value(
                response
                    .get("phase")
                    .cloned()
                    .ok_or_else(|| io::Error::other("owner returned no phase"))?,
            )?;
            if !matches!((phase, &record.phase), (OwnerPhase::Running { pid: live }, OwnerPhase::Running { pid: recorded }) if live == *recorded)
            {
                return Err(io::Error::other(
                    "owner returned conflicting process identity",
                ));
            }
            return Ok(current);
        }
    }

    pub(crate) async fn signal(&self, id: &InstanceId, force: bool) -> io::Result<()> {
        let nonce = self.record(id).await?.nonce;
        self.run(id, move |this, id| {
            let directory = this.directory(&id)?;
            let _operation = operation_lock(&directory)?;
            if this.load(&id)?.nonce != nonce {
                return Err(io::Error::other(
                    "process generation changed before signalling",
                ));
            }
            let mut record = this.finish_retirement(&id)?;
            if matches!(record.phase, OwnerPhase::Prepared)
                && let Ok(_owner) = process_owner::lock_owner(&directory)
            {
                record = this.load(&id)?;
                if matches!(record.phase, OwnerPhase::Prepared) {
                    // Locking fences a helper still waiting to start. Its
                    // subsequent reload sees Cancelled, never user code.
                    record.phase = OwnerPhase::Cancelled;
                    process_owner::persist(&directory, &record)?;
                    remove_control_socket(&record)?;
                    return Ok(());
                }
            }
            if matches!(
                record.phase,
                OwnerPhase::Retired { .. } | OwnerPhase::Cancelled
            ) {
                return Ok(());
            }
            let mut attempt = 1;
            loop {
                let result = request(&record, if force { "kill" } else { "terminate" });
                let current = this.finish_retirement(&id)?;
                if current.nonce != record.nonce {
                    return Err(io::Error::other(
                        "process generation changed during signalling",
                    ));
                }
                if matches!(current.phase, OwnerPhase::Retired { .. }) {
                    return Ok(());
                }
                // As in status: a live owner that dropped this client has not
                // acted on the request, so asking again is safe.
                let response = match result {
                    Err(error)
                        if dropped_connection(&error) && attempt < OWNER_REQUEST_ATTEMPTS =>
                    {
                        attempt += 1;
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    result => result?,
                };
                if response["accepted"] != true {
                    return Err(io::Error::other("owner did not accept signal"));
                }
                return Ok(());
            }
        })
        .await
    }

    /// Cancel a generation whose owner never started, fencing any delayed
    /// start. Returns whether it is now Cancelled. A generation in any other
    /// phase, or one whose owner holds its lock because it is starting right
    /// now, is left alone. Never sends a signal.
    pub(crate) async fn cancel_unstarted(&self, id: &InstanceId) -> io::Result<bool> {
        let nonce = self.record(id).await?.nonce;
        self.run(id, move |this, id| {
            let directory = this.directory(&id)?;
            let _operation = operation_lock(&directory)?;
            if this.load(&id)?.nonce != nonce {
                return Err(io::Error::other(
                    "process generation changed before cancellation",
                ));
            }
            this.take_published(&nonce);
            this.cancel_locked(&id)
        })
        .await
    }

    /// Under the operation lock, turn a Prepared record into Cancelled if no
    /// owner holds the owner lock. Locking fences a helper still waiting to
    /// start: its reload sees Cancelled and never runs user code.
    fn cancel_locked(&self, id: &InstanceId) -> io::Result<bool> {
        let directory = self.directory(id)?;
        if !matches!(self.load(id)?.phase, OwnerPhase::Prepared) {
            return Ok(false);
        }
        let _owner = match process_owner::lock_owner(&directory) {
            Ok(owner) => owner,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        };
        let mut record = self.load(id)?;
        if !matches!(record.phase, OwnerPhase::Prepared) {
            return Ok(false);
        }
        record.phase = OwnerPhase::Cancelled;
        process_owner::persist(&directory, &record)?;
        remove_control_socket(&record)?;
        Ok(true)
    }

    fn finish_retirement(&self, id: &InstanceId) -> io::Result<OwnerRecord> {
        let directory = self.directory(id)?;
        let mut record = self.load(id)?;
        if process_owner::from_previous_boot(&record)? {
            // A different kernel cannot retain any old owner or child. Holding
            // the owner lock also fences delayed helpers before updating proof.
            let _owner = process_owner::lock_owner(&directory)?;
            record = self.load(id)?;
            if process_owner::from_previous_boot(&record)? {
                match record.phase {
                    OwnerPhase::Prepared => {
                        record.phase = OwnerPhase::Cancelled;
                        process_owner::persist(&directory, &record)?;
                    }
                    OwnerPhase::Running { .. } => {
                        record.phase = OwnerPhase::Retiring { exit_code: None };
                        process_owner::persist(&directory, &record)?;
                        process_owner::complete_retirement(&directory, &mut record)?;
                    }
                    OwnerPhase::Retiring { .. } => {
                        process_owner::complete_retirement(&directory, &mut record)?;
                    }
                    OwnerPhase::Cancelled | OwnerPhase::Retired { .. } => {}
                }
            }
            return Ok(record);
        }
        if matches!(record.phase, OwnerPhase::Running { .. })
            && let Ok(_owner) = process_owner::lock_owner(&directory)
        {
            // A live owner holds this lock for its whole life, so getting it
            // proves the owner died: a crash, an OOM kill, or systemd stopping
            // Bun's unit. Only its workload's absence permits retirement.
            record = self.load(id)?;
            if let OwnerPhase::Running { pid } = record.phase {
                if !process_owner::process_group_absent(pid)? {
                    self.kill_orphaned_workload(id, &record, pid)?;
                }
                // Nobody observed the exit, so its code stays unknown.
                record.phase = OwnerPhase::Retiring { exit_code: None };
                process_owner::persist(&directory, &record)?;
                process_owner::complete_retirement(&directory, &mut record)?;
            }
            return Ok(record);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while matches!(record.phase, OwnerPhase::Retiring { .. }) {
            match process_owner::lock_owner(&directory) {
                Ok(_owner) => {
                    record = self.load(id)?;
                    if matches!(record.phase, OwnerPhase::Retiring { .. }) {
                        process_owner::complete_retirement(&directory, &mut record)?;
                    }
                    return Ok(record);
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                    record = self.load(id)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(record)
    }

    /// Run through the durable owner; dropping this future cancels its socket.
    pub(crate) async fn exec(
        &self,
        id: &InstanceId,
        command: &[String],
    ) -> io::Result<super::ExecOutput> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};
        let record = self.record(id).await?;
        if !matches!(record.phase, OwnerPhase::Running { .. }) {
            return Err(io::Error::other("instance is not running"));
        }
        let path = process_owner::socket_path(&record);
        let request = format!(
            "{}\n",
            serde_json::json!({"nonce": record.nonce, "action": "exec", "command": command})
        );
        if request.len() > process_owner::exec::REQUEST_LIMIT {
            return Err(io::Error::other("exec request exceeds size limit"));
        }
        let directory = self.directory(id)?;
        let report = || async move {
            // The helpers' records and procfs, read off the runtime.
            let report = tokio::task::spawn_blocking(move || {
                process_owner::exec::describe_helpers(&directory)
            })
            .await
            .unwrap_or_else(|error| format!("report failed: {error}"));
            crate::diag!(
                "bun: exec through owner {id} has had no answer for {} s: {report}",
                EXEC_REPORT_AFTER.as_secs()
            );
        };
        // Keep this socket in the caller's async future. Cancellation or Bun
        // death closes it, allowing the independent owner to retire execution.
        tokio::time::timeout(OWNER_SOCKET_EXEC_TIMEOUT, async {
            let socket = deliver_exec_request(&path, &request).await?;
            let mut bytes = Vec::new();
            // BLOCKING-OK: tokio's `read_until` on a socket, a future that `report_if_slow` awaits
            report_if_slow(
                tokio::io::BufReader::new(socket)
                    .take(process_owner::exec::RESPONSE_LIMIT + 1)
                    .read_until(b'\n', &mut bytes),
                EXEC_REPORT_AFTER,
                report,
            )
            .await?;
            if bytes.len() as u64 > process_owner::exec::RESPONSE_LIMIT
                || bytes.last() != Some(&b'\n')
            {
                return Err(io::Error::other("invalid exec response size"));
            }
            let response: serde_json::Value = serde_json::from_slice(&bytes)?;
            if let Some(error) = response.get("error") {
                return Err(io::Error::other(format!("process exec refused: {error}")));
            }
            log_missed_exit(id, &response);
            serde_json::from_value::<super::ExecOutput>(response)
                .map_err(|error| io::Error::other(format!("invalid process exec answer: {error}")))
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "process exec timed out"))?
    }

    /// Start a streaming exec of `command` through the durable owner, with
    /// the stdio `request` asks for (#710).
    ///
    /// The owner, not Bun, holds the command, so it answers for it even if
    /// Bun goes away. The returned session holds the owner socket; dropping
    /// it closes the socket, and the owner kills the command.
    pub(crate) async fn attach(
        &self,
        id: &InstanceId,
        command: &[String],
        request: &super::exec_stream::AttachRequest,
    ) -> io::Result<super::exec_stream::ExecSession> {
        let record = self.record(id).await?;
        if !matches!(record.phase, OwnerPhase::Running { .. }) {
            return Err(io::Error::other("instance is not running"));
        }
        let path = process_owner::socket_path(&record);
        let request_line = format!(
            "{}\n",
            serde_json::json!({
                "nonce": record.nonce,
                "action": "attach",
                "command": command,
                "tty": request.terminal.is_some(),
            })
        );
        if request_line.len() > process_owner::exec::REQUEST_LIMIT {
            return Err(io::Error::other("exec request exceeds size limit"));
        }
        // BLOCKING-OK: opens /dev/null, a character device with no disk behind it
        let (local, child) = super::exec_stream::command_stdio(request)?;
        let socket = tokio::time::timeout(
            OWNER_ATTACH_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                // `child` drops when this returns: once the owner has its
                // copies, Bun must hold none.
                send_attach_request(&path, &request_line, child)
            }),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "process attach timed out"))?
        .map_err(io::Error::other)??;
        let mut reader = tokio::io::BufReader::new(socket);
        let started = tokio::time::timeout(OWNER_ATTACH_TIMEOUT, read_owner_line(&mut reader))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "process attach timed out"))??;
        if let Some(error) = started.get("error") {
            return Err(io::Error::other(format!("process exec refused: {error}")));
        }
        if started.get("started") != Some(&serde_json::Value::Bool(true)) {
            return Err(io::Error::other("invalid process attach answer"));
        }
        // The owner's second line is the command's exit. The reader holds the
        // socket, so dropping this future (the session ending) closes it.
        let instance = id.clone();
        let exit = async move {
            let answer = read_owner_line(&mut reader).await?;
            if let Some(error) = answer.get("error") {
                return Err(io::Error::other(format!("process exec failed: {error}")));
            }
            log_missed_exit(&instance, &answer);
            let mut exit = match answer.get("exit_code") {
                Some(serde_json::Value::Null) => super::exec_stream::ExecExit::exited(None),
                Some(code) => code
                    .as_i64()
                    .and_then(|code| i32::try_from(code).ok())
                    .map(|code| super::exec_stream::ExecExit::exited(Some(code)))
                    .ok_or_else(|| io::Error::other("invalid process exec exit code"))?,
                None => return Err(io::Error::other("invalid process exec answer")),
            };
            // The command never started (#2830); absent for one that ran.
            exit.start_failure = answer
                .get("start_failure")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| {
                    io::Error::other(format!("invalid process exec start failure: {error}"))
                })?;
            Ok(exit)
        };
        Ok(super::exec_stream::spawn_fd_session(local, exit))
    }

    pub(crate) fn log_stem(&self, id: &InstanceId) -> io::Result<PathBuf> {
        Ok(self.directory(id)?.join("output"))
    }
}

/// Log that runc missed the exit of an exec in `id` and the process owner
/// answered for it, when the owner's `answer` says so (#2881). One line each
/// time, so a node's log shows how often its runc does it (#2897). Returns
/// whether it did.
fn log_missed_exit(id: &InstanceId, answer: &serde_json::Value) -> bool {
    let missed =
        answer.get(process_owner::exec::RUNC_MISSED_EXIT) == Some(&serde_json::Value::Bool(true));
    if missed {
        crate::diag!(
            "bun: runc missed the exit of an exec in {id}; its owner answered with the \
             command's own exit (runc#5208, #2881); runc 1.3.6 or 1.4.2 fixes it"
        );
    }
    missed
}

/// Kill every member of `cgroup` and report whether it's empty.
///
/// `cgroup.kill` (Linux 5.14) kills the whole group at once. An older kernel
/// has no such file, so the group is frozen, which stops its members
/// forking, and each member in `cgroup.procs` gets SIGKILL. A cgroup that's
/// already gone is empty. `Ok(())` once nothing is left; an error while
/// members remain, so the caller asks again.
fn kill_cgroup(cgroup: &Path) -> io::Result<()> {
    // cgroupfs refuses to create files, so open without O_CREAT: a missing
    // interface file then reads as missing, not as a permission error.
    let write = |name: &str| -> io::Result<()> {
        use std::io::Write;
        OpenOptions::new()
            .write(true)
            .open(cgroup.join(name))?
            .write_all(b"1")
    };
    match std::fs::symlink_metadata(cgroup) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    match write("cgroup.kill") {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write("cgroup.freeze")?;
            let members = std::fs::read_to_string(cgroup.join("cgroup.procs"))?;
            for pid in members.lines().filter_map(|line| line.trim().parse().ok()) {
                // A member of this instance's own cgroup, read while frozen.
                match nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGKILL,
                ) {
                    Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Err(error) => return Err(error),
    }
    let events = std::fs::read_to_string(cgroup.join("cgroup.events"))?;
    if !events.lines().any(|line| line == "populated 0") {
        return Err(io::Error::other("cgroup still populated"));
    }
    Ok(())
}

/// Wait for `work`, running `report` once if it hasn't finished after
/// `after`. The answer never waits for the report: one still running when
/// `work` finishes is dropped.
async fn report_if_slow<T, R>(
    work: impl std::future::Future<Output = T>,
    after: Duration,
    report: impl FnOnce() -> R,
) -> T
where
    R: std::future::Future<Output = ()>,
{
    tokio::pin!(work);
    tokio::select! {
        output = &mut work => return output,
        () = tokio::time::sleep(after) => {}
    }
    let report = report();
    tokio::pin!(report);
    let mut reporting = true;
    loop {
        tokio::select! {
            output = &mut work => return output,
            () = &mut report, if reporting => reporting = false,
        }
    }
}

/// What the owner's gate executes: the spec's own arguments. There is no
/// stand-in for an empty command (#914); `prepare` refuses one.
fn command(spec: &OciSpec) -> Vec<String> {
    spec.process.args.clone()
}

/// Recorded in full so the exec gate needs nothing from its own environment,
/// which it inherits from whichever Bun started the owner.
fn environment(spec: &OciSpec) -> std::collections::BTreeMap<String, String> {
    super::process::host_environment(&spec.process.env)
}

/// Inherited defaults belong to the preparing Bun, not the recovering caller.
/// The private record supplies that snapshot; workload overrides must still
/// match exactly, and unrequested private variables must never be inherited.
fn recorded_environment_matches(
    spec: &OciSpec,
    recorded: &std::collections::BTreeMap<String, String>,
) -> bool {
    let explicit: std::collections::BTreeMap<&str, &str> = spec
        .process
        .env
        .iter()
        .filter_map(|entry| entry.split_once('='))
        .collect();
    explicit
        .iter()
        .all(|(key, value)| recorded.get(*key).map(String::as_str) == Some(*value))
        && recorded.keys().all(|key| {
            explicit.contains_key(key.as_str()) || super::process::inherited_by_host_commands(key)
        })
}

fn create_parent_directories(path: &Path) -> io::Result<()> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::other(
            "process ownership parent is not a directory",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                create_parent_directories(parent)?;
            }
            create_directory(path)
        }
        Err(error) => Err(error),
    }
}

fn create_directory(path: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            sync_directory(path)?;
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                sync_directory(parent)?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    validate_directory(path)
}

/// Flush a directory's entries to disk. Blocking I/O.
pub(in crate::grill) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    record_flush(path);
    File::open(path)?.sync_all()
}

/// Every directory flushed through [`sync_directory`], so a test can count
/// the flushes under its own temporary directory while others run.
#[cfg(test)]
static FLUSHED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn record_flush(path: &Path) {
    FLUSHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(path.to_path_buf());
}

/// How many directory flushes there have been under `root`.
#[cfg(test)]
pub(in crate::grill) fn flushes_under(root: &Path) -> usize {
    FLUSHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter(|path| path.starts_with(root))
        .count()
}

/// Serialise operations on one process directory, waiting up to two seconds
/// for another operation to finish.
fn operation_lock(directory: &Path) -> io::Result<FileLock> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(directory.join("client.lock"))?;
    FileLock::lock_within(file, Duration::from_secs(2)).map_err(|error| match error {
        FileLockError::Busy => {
            io::Error::new(io::ErrorKind::WouldBlock, "process operation is busy")
        }
        FileLockError::Io(error) => error,
    })
}

fn wait_for_owner_lock(directory: &Path) -> io::Result<FileLock> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match process_owner::lock_owner(directory) {
            Ok(lock) => return Ok(lock),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Requests made to a live owner before a dropped connection is an error.
const OWNER_REQUEST_ATTEMPTS: u32 = 10;

/// How long one request may wait for a live owner's answer.
pub(crate) const OWNER_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether the owner closed or refused this connection before answering.
///
/// A live single-threaded owner drops a client that is slower than its read
/// timeout, and an exiting owner drops its queued connections. Neither says
/// anything about the workload.
fn dropped_connection(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
    )
}

/// Connect to a live owner and hand it an exec request, asking again when the
/// owner drops the connection before the request reaches it.
///
/// The owner serves one client at a time and hangs up on one whose request
/// hasn't arrived within its read timeout. A Bun starved between `connect`
/// and `write` on a loaded host got "Broken pipe" and failed the exec. The
/// owner can't have started a command it never read, so sending again is
/// safe. A failure after the request is sent is never retried: by then the
/// command may be running.
/// How long starting a streaming exec may take: connecting to the owner,
/// handing it the stdio and hearing that it launched the command.
pub(crate) const OWNER_ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest line an owner answers a streaming exec with.
const OWNER_ATTACH_ANSWER_LIMIT: u64 = 4096;

/// Read one JSON line from an owner, at most [`OWNER_ATTACH_ANSWER_LIMIT`]
/// bytes.
async fn read_owner_line(
    reader: &mut tokio::io::BufReader<tokio::net::UnixStream>,
) -> io::Result<serde_json::Value> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut bytes = Vec::new();
    (&mut *reader)
        .take(OWNER_ATTACH_ANSWER_LIMIT)
        .read_until(b'\n', &mut bytes)
        .await?;
    if bytes.last() != Some(&b'\n') {
        return Err(io::Error::other("the process owner closed the exec early"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::from)
}

/// Connect to the owner at `path` and send it `request`, with the
/// command's stdio as SCM_RIGHTS beside it. Blocking: run it off the
/// runtime. Returns the connected socket, non-blocking, for Tokio.
fn send_attach_request(
    path: &Path,
    request: &str,
    stdio: super::exec_stream::ChildStdio,
) -> io::Result<tokio::net::UnixStream> {
    use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let mut attempt = 1;
    let mut socket = loop {
        match connect_owner(path) {
            Err(error) if dropped_connection(&error) && attempt < OWNER_REQUEST_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            connected => break connected?,
        }
    };
    let descriptors = stdio.each_ref().map(|fd| fd.as_raw_fd());
    let bytes = request.as_bytes();
    let sent = sendmsg::<()>(
        socket.as_raw_fd(),
        &[io::IoSlice::new(bytes)],
        &[ControlMessage::ScmRights(&descriptors)],
        MsgFlags::empty(),
        None,
    )
    .map_err(io::Error::from)?;
    // The descriptors went with the first byte; the rest is plain bytes.
    socket.write_all(&bytes[sent..])?;
    socket.set_nonblocking(true)?;
    tokio::net::UnixStream::from_std(socket)
}

async fn deliver_exec_request(path: &Path, request: &str) -> io::Result<tokio::net::UnixStream> {
    deliver_exec_request_observed(path, request, |_| {}).await
}

/// [`deliver_exec_request`], calling `before_retry` with the attempt number
/// just before each attempt after the first. A test uses it to bring its
/// owner up at a known point instead of racing the retry interval (#448).
async fn deliver_exec_request_observed(
    path: &Path,
    request: &str,
    mut before_retry: impl FnMut(u32),
) -> io::Result<tokio::net::UnixStream> {
    use tokio::io::AsyncWriteExt;
    let mut attempt = 1;
    loop {
        let delivered = async {
            let mut socket = tokio::net::UnixStream::connect(path).await?;
            socket.write_all(request.as_bytes()).await?;
            Ok(socket)
        }
        .await;
        match delivered {
            Err(error) if dropped_connection(&error) && attempt < OWNER_REQUEST_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
                before_retry(attempt);
            }
            delivered => return delivered,
        }
    }
}

/// Connect to an owner's control socket without ever blocking in `connect`.
///
/// A full listen backlog fails at once with `WouldBlock`, as Tokio's connect
/// did, instead of waiting for room. Each read and write waits at most
/// [`OWNER_REQUEST_TIMEOUT`]. The timeouts are set before connecting because
/// macOS refuses them with `EINVAL` once the owner has hung up.
fn connect_owner(path: &Path) -> io::Result<std::os::unix::net::UnixStream> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_read_timeout(Some(OWNER_REQUEST_TIMEOUT))?;
    socket.set_write_timeout(Some(OWNER_REQUEST_TIMEOUT))?;
    socket.set_nonblocking(true)?;
    socket.connect(&socket2::SockAddr::unix(path)?)?;
    socket.set_nonblocking(false)?;
    Ok(socket.into())
}

/// What remains of a request's deadline, or a timeout once it has passed.
fn time_left(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| owner_timeout(io::ErrorKind::TimedOut.into()))
}

/// A socket deadline reports `WouldBlock` on Linux and `TimedOut` on macOS.
fn owner_timeout(error: io::Error) -> io::Error {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            io::Error::new(io::ErrorKind::TimedOut, "process owner request timed out")
        }
        _ => error,
    }
}

fn request(record: &OwnerRecord, action: &str) -> io::Result<serde_json::Value> {
    use std::io::{Read, Write};
    let path = process_owner::socket_path(record);
    process_owner::validate_socket_directory(
        path.parent()
            .ok_or_else(|| io::Error::other("invalid socket path"))?,
    )?;
    let request = format!(
        "{}\n",
        serde_json::json!({"nonce": record.nonce, "action": action})
    );
    // This function runs on a blocking worker, and Tokio lets those finish
    // after it has stopped its timer during shutdown: a Tokio timeout here
    // panicked a Bun that had just shut down cleanly. A plain socket with one
    // deadline needs no runtime at all.
    let deadline = Instant::now() + OWNER_REQUEST_TIMEOUT;
    let mut socket = connect_owner(&path)?;
    socket
        .write_all(request.as_bytes())
        .map_err(owner_timeout)?;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 512];
    while !bytes.contains(&b'\n') && bytes.len() <= 4096 {
        time_left(deadline)?;
        let read = socket.read(&mut chunk).map_err(owner_timeout)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    if let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
        bytes.truncate(end + 1);
    }
    if bytes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "process owner closed before responding",
        ));
    }
    if bytes.len() > 4096 || bytes.last() != Some(&b'\n') {
        return Err(io::Error::other("invalid process owner response size"));
    }
    let response: serde_json::Value = serde_json::from_slice(&bytes)?;
    if let Some(error) = response.get("error") {
        return Err(io::Error::other(format!("process owner refused: {error}")));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::os::unix::net::UnixListener;

    /// #2897: Bun logs each exec runc missed the exit of, and only those.
    #[test]
    fn a_missed_exit_in_an_exec_answer_is_logged() {
        let id = InstanceId("default__redis-0".to_string());
        assert!(log_missed_exit(
            &id,
            &serde_json::json!({"output": "", "exit_code": 0, "runc_missed_exit": true})
        ));
        assert!(!log_missed_exit(
            &id,
            &serde_json::json!({"output": "", "exit_code": 0})
        ));
        assert!(!log_missed_exit(
            &id,
            &serde_json::json!({"exit_code": 0, "runc_missed_exit": false})
        ));
    }

    // Under a paused clock the timer below advances only when everything
    // else waits, so these show the order exactly, with no real sleeping.
    #[tokio::test(start_paused = true)]
    async fn an_exec_answered_in_time_is_not_reported() {
        let reports = std::cell::Cell::new(0);
        let answer = report_if_slow(
            async {
                tokio::time::sleep(EXEC_REPORT_AFTER / 2).await;
                "answer"
            },
            EXEC_REPORT_AFTER,
            || async { reports.set(reports.get() + 1) },
        )
        .await;
        assert_eq!(answer, "answer");
        assert_eq!(reports.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_exec_is_reported_once_and_still_answered() {
        let reports = std::cell::Cell::new(0);
        let started = tokio::time::Instant::now();
        let reported_at = std::cell::Cell::new(None);
        let answer = report_if_slow(
            async {
                tokio::time::sleep(EXEC_REPORT_AFTER * 3).await;
                "late answer"
            },
            EXEC_REPORT_AFTER,
            || async {
                reports.set(reports.get() + 1);
                reported_at.set(Some(started.elapsed()));
            },
        )
        .await;
        assert_eq!(answer, "late answer");
        assert_eq!(reports.get(), 1);
        assert_eq!(reported_at.get(), Some(EXEC_REPORT_AFTER));
        assert_eq!(started.elapsed(), EXEC_REPORT_AFTER * 3);
    }

    /// The report reads the disk and procfs while the exec may be stuck on
    /// exactly those, so a slow report mustn't hold back the answer.
    #[tokio::test(start_paused = true)]
    async fn a_slow_report_does_not_delay_the_answer() {
        let started = tokio::time::Instant::now();
        let answer = report_if_slow(
            async {
                tokio::time::sleep(EXEC_REPORT_AFTER + Duration::from_secs(1)).await;
                "answer"
            },
            EXEC_REPORT_AFTER,
            std::future::pending::<()>,
        )
        .await;
        assert_eq!(answer, "answer");
        assert_eq!(
            started.elapsed(),
            EXEC_REPORT_AFTER + Duration::from_secs(1)
        );
    }

    pub(super) fn spec() -> OciSpec {
        use super::super::oci::{OciLinux, OciProcess, OciRoot, OciUser};
        OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            root: OciRoot {
                path: "/".into(),
                readonly: false,
            },
            process: OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["sleep".into(), "60".into()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".into(),
                user: OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            port_mapping: None,
            stop: None,
            runtime_knobs: None,
        }
    }

    #[tokio::test]
    async fn owner_records_the_complete_host_environment() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into());
        let id = InstanceId("env-0".into());
        let mut spec = spec();
        spec.process.env = vec!["JOB=1".into()];
        control.prepare(&id, &spec).await.unwrap();
        let environment = control.load(&id).unwrap().environment;
        assert_eq!(environment.get("JOB").map(String::as_str), Some("1"));
        assert_eq!(environment.get("PATH"), std::env::var("PATH").ok().as_ref());
        assert!(
            environment
                .keys()
                .all(|key| key == "JOB" || super::super::process::inherited_by_host_commands(key)),
            "{environment:?}"
        );
    }

    #[tokio::test]
    async fn owner_recovery_preserves_inherited_environment_from_preparation() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into());
        let id = InstanceId("saved-env-0".into());
        let mut spec = spec();
        spec.process.env = vec!["JOB=1".into()];
        control.prepare(&id, &spec).await.unwrap();
        let directory = control.directory(&id).unwrap();
        let mut record = process_owner::load(&directory).unwrap();
        // Model an owner prepared by another Bun, without changing global env.
        record
            .environment
            .insert("PATH".into(), "/original-bun/bin".into());
        record.environment.remove("HOME");
        record
            .environment
            .insert("LC_SAVED".into(), "original".into());
        process_owner::persist(&directory, &record).unwrap();
        assert_eq!(control.load(&id).unwrap().environment, record.environment);
        assert_eq!(control.inventory().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn owner_recovery_rejects_conflicting_explicit_or_private_environment() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into());
        let id = InstanceId("invalid-env-0".into());
        let mut spec = spec();
        spec.process.env = vec!["JOB=old".into(), "JOB=1".into(), "PATH=/work/bin".into()];
        control.prepare(&id, &spec).await.unwrap();
        let directory = control.directory(&id).unwrap();
        let record = process_owner::load(&directory).unwrap();
        assert_eq!(
            control.load(&id).unwrap().environment.get("JOB").unwrap(),
            "1"
        );
        for (key, value) in [
            ("JOB", Some("wrong")),
            ("JOB", None),
            ("PATH", Some("/other/bin")),
            ("RELIABURGER_PRIVATE_SECRET", Some("private")),
        ] {
            let mut invalid = record.clone();
            if let Some(value) = value {
                invalid.environment.insert(key.into(), value.into());
            } else {
                invalid.environment.remove(key);
            }
            process_owner::persist(&directory, &invalid).unwrap();
            assert!(control.load(&id).is_err(), "accepted invalid {key}");
        }
    }

    /// A launch that retires during recovery, here one from a previous boot,
    /// keeps only variable names, and recovery still reads, inventories and
    /// replaces that record.
    #[tokio::test]
    async fn a_launch_retired_by_recovery_keeps_only_variable_names() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into());
        let id = InstanceId("default__rebooted-0".into());
        let mut spec = spec();
        spec.process.env = vec![
            "DB_PASSWORD=provider-value-1".into(),
            "API_KEY=decrypted-value-2".into(),
        ];
        control.prepare(&id, &spec).await.unwrap();
        let directory = control.directory(&id).unwrap();
        let mut record = control.load(&id).unwrap();
        record.phase = OwnerPhase::Running { pid: 1 };
        record.boot_id = "00000000-0000-4000-8000-000000000000".into();
        process_owner::persist(&directory, &record).unwrap();

        let status = control.status(&id).await.unwrap();
        assert!(matches!(
            status.phase,
            OwnerPhase::Retired { exit_code: None }
        ));
        let raw = std::fs::read_to_string(directory.join("owner.json")).unwrap();
        for value in ["provider-value-1", "decrypted-value-2"] {
            assert!(!raw.contains(value), "{value} kept: {raw}");
        }
        let inventory = control.inventory().await.unwrap();
        assert_eq!(inventory[0].spec, spec.without_environment_values());
        assert!(spec.matches_journal(&inventory[0].spec));

        control.prepare(&id, &spec).await.unwrap();
        let replacement = control.load(&id).unwrap();
        assert!(matches!(replacement.phase, OwnerPhase::Prepared));
        assert_eq!(
            replacement
                .environment
                .get("DB_PASSWORD")
                .map(String::as_str),
            Some("provider-value-1")
        );
    }

    /// A stand-in for a workload's cgroup v2 directory under `mount`, holding
    /// `pid`: the freezer and `cgroup.procs` the kill uses, and an events
    /// file that says it's empty, so the process group decides.
    fn stand_in_cgroup(mount: &Path, relative: &str, pid: u32) -> PathBuf {
        let cgroup = mount.join(relative);
        std::fs::create_dir_all(&cgroup).unwrap();
        std::fs::write(cgroup.join("cgroup.freeze"), "0\n").unwrap();
        std::fs::write(cgroup.join("cgroup.procs"), format!("{pid}\n")).unwrap();
        std::fs::write(cgroup.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
        cgroup
    }

    /// A launch whose owner died while its workload, a live process group of
    /// its own, still runs: what `systemctl kill -s KILL reliaburger` or an
    /// OOM kill of the owner leaves behind (#3070). Returns the workload.
    async fn orphaned_launch(
        control: &ProcessControl,
        id: &InstanceId,
        cgroups_path: Option<&str>,
    ) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut spec = spec();
        spec.linux.cgroups_path = cgroups_path.map(str::to_owned);
        control.prepare(id, &spec).await.unwrap();
        let workload = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let directory = control.directory(id).unwrap();
        let mut record = control.load(id).unwrap();
        // Nobody holds the owner lock: the owner is dead.
        record.phase = OwnerPhase::Running { pid: workload.id() };
        process_owner::persist(&directory, &record).unwrap();
        workload
    }

    /// Reap `workload` on a thread of its own, as init reaps a real orphan,
    /// so a killed workload's process group goes rather than staying a
    /// zombie. Returns its exit signal once it ends.
    fn reap(mut workload: std::process::Child) -> std::thread::JoinHandle<Option<i32>> {
        use std::os::unix::process::ExitStatusExt;
        std::thread::spawn(move || workload.wait().unwrap().signal())
    }

    /// #3070: an owner killed with its Bun, or by the OOM killer, leaves its
    /// workload running in the workload's own cgroup. Every look at the
    /// launch then refused, and Bun's startup with it, so systemd restarted
    /// the whole node in a loop. Now the first look kills the workload
    /// through its cgroup, which only that instance owns, and retires the
    /// launch with an unknown exit code, so the instance starts again.
    #[tokio::test]
    async fn an_orphaned_workload_is_killed_through_its_cgroup_and_retired() {
        let root = tempfile::tempdir().unwrap();
        let mount = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into())
            .with_cgroup_mount(mount.path().to_path_buf());
        let id = InstanceId("default__orphan-0".into());
        let workload = orphaned_launch(&control, &id, Some("/reliaburger/default/orphan/0")).await;
        let pid = workload.id();
        stand_in_cgroup(mount.path(), "reliaburger/default/orphan/0", pid);
        let reaper = reap(workload);

        let status = control.status(&id).await;
        // Never leave the workload behind, whatever the answer.
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
        let signal = reaper.join().unwrap();

        let status = status.unwrap();
        assert!(
            matches!(status.phase, OwnerPhase::Retired { exit_code: None }),
            "{:?}",
            status.phase
        );
        assert_eq!(signal, Some(nix::libc::SIGKILL));
        assert!(process_owner::process_group_absent(pid).unwrap());
    }

    /// Stopping and killing go through the same look, so a stop of an
    /// orphaned launch finds it retired rather than failing (#3070).
    #[tokio::test]
    async fn a_stop_of_an_orphaned_workload_kills_it_through_its_cgroup() {
        let root = tempfile::tempdir().unwrap();
        let mount = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into())
            .with_cgroup_mount(mount.path().to_path_buf());
        let id = InstanceId("default__orphan-1".into());
        let workload = orphaned_launch(&control, &id, Some("/reliaburger/default/orphan/1")).await;
        let pid = workload.id();
        stand_in_cgroup(mount.path(), "reliaburger/default/orphan/1", pid);
        let reaper = reap(workload);

        let stopped = control.signal(&id, false).await;
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
        let signal = reaper.join().unwrap();

        stopped.unwrap();
        assert_eq!(signal, Some(nix::libc::SIGKILL));
        assert!(matches!(
            control.load(&id).unwrap().phase,
            OwnerPhase::Retired { exit_code: None }
        ));
    }

    /// Without a workload cgroup (macOS, a rootless node), nothing but the
    /// dead owner could prove which processes are the workload's: a recorded
    /// process group may by now be someone else's. So the launch still
    /// refuses, and the workload runs on untouched (#3070).
    #[tokio::test]
    async fn an_orphan_without_a_workload_cgroup_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let mount = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into())
            .with_cgroup_mount(mount.path().to_path_buf());
        let id = InstanceId("default__orphan-2".into());
        let mut workload = orphaned_launch(&control, &id, None).await;
        let pid = workload.id();

        let status = control.status(&id).await;
        let alive = !process_owner::process_group_absent(pid).unwrap();
        let _ = workload.kill();
        let _ = workload.wait();

        let error = status.unwrap_err().to_string();
        assert!(error.contains("owner died"), "{error}");
        assert!(alive, "the workload was killed without a cgroup");
    }

    /// A live owner that hangs up on its first clients without answering, the
    /// way the real one drops a client slower than its read timeout.
    struct ImpatientOwner {
        _lock: FileLock,
        socket_directory: PathBuf,
    }

    impl ImpatientOwner {
        async fn start(control: &ProcessControl, id: &InstanceId, dropped: usize) -> Self {
            control.prepare(id, &spec()).await.unwrap();
            let directory = control.directory(id).unwrap();
            let mut record = control.load(id).unwrap();
            let pid = std::process::id();
            record.phase = OwnerPhase::Running { pid };
            process_owner::persist(&directory, &record).unwrap();
            // Holding the owner lock is what makes an owner live.
            let lock = process_owner::lock_owner(&directory).unwrap();
            let socket = process_owner::socket_path(&record);
            let socket_directory = socket.parent().unwrap().to_path_buf();
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&socket_directory)
                .unwrap();
            let listener = UnixListener::bind(&socket).unwrap();
            std::thread::spawn(move || {
                for (index, connection) in listener.incoming().enumerate() {
                    let mut connection = connection.unwrap();
                    if index < dropped {
                        continue;
                    }
                    let mut line = String::new();
                    std::io::BufReader::new(&connection)
                        .read_line(&mut line)
                        .unwrap();
                    let response = serde_json::json!({"phase": {"state": "running", "pid": pid}});
                    writeln!(connection, "{response}").unwrap();
                }
            });
            Self {
                _lock: lock,
                socket_directory,
            }
        }
    }

    impl Drop for ImpatientOwner {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.socket_directory);
        }
    }

    /// Bun spawns workloads while it prepares, starts and signals others, so
    /// the operation lock is taken beside process spawning. A child mid-spawn
    /// holds a copy of every descriptor until its `exec`: a lock closed
    /// without unlocking stayed held by that copy after its guard was gone
    /// (#613, the #285 class). `operation_lock`'s own retry hides that, so
    /// the test probes the file without waiting straight after each drop.
    #[test]
    fn a_dropped_operation_lock_is_free_while_other_threads_spawn_processes() {
        let directory = tempfile::tempdir().unwrap();
        let _spawning = crate::file_lock::SpawningThreads::start(2);
        let probe = || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(directory.path().join("client.lock"))
                .unwrap()
        };
        let mut still_held = 0;
        for _ in 0..1000 {
            let operation = operation_lock(directory.path()).unwrap();
            drop(operation);
            if FileLock::try_lock(probe()).is_err() {
                still_held += 1;
            }
        }
        assert_eq!(still_held, 0, "operation locks still held after drop");
    }

    /// Only an attempt nobody is starting may be cancelled: an owner that
    /// holds its lock is starting right now and must be left to run (#812).
    #[tokio::test]
    async fn cancelling_an_unstarted_generation_leaves_a_starting_or_running_owner_alone() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("command-unstarted".into());
        control.prepare(&id, &spec()).await.unwrap();
        let directory = control.directory(&id).unwrap();
        let starting = process_owner::lock_owner(&directory).unwrap();
        assert!(!control.cancel_unstarted(&id).await.unwrap());
        assert!(matches!(
            control.load(&id).unwrap().phase,
            OwnerPhase::Prepared
        ));
        drop(starting);
        assert!(control.cancel_unstarted(&id).await.unwrap());
        assert!(matches!(
            control.load(&id).unwrap().phase,
            OwnerPhase::Cancelled
        ));
        assert!(control.start(&id).await.is_err(), "a delayed start ran");

        let running = InstanceId("command-running".into());
        let _owner = ImpatientOwner::start(&control, &running, 0).await;
        assert!(!control.cancel_unstarted(&running).await.unwrap());
        assert!(matches!(
            control.load(&running).unwrap().phase,
            OwnerPhase::Running { .. }
        ));
    }

    /// A forget for a retired generation that arrives after the identity
    /// launched again must leave the successor alone (#850).
    #[tokio::test]
    async fn forgetting_a_stale_generation_keeps_the_successors_journal() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__web-0__init-0".into());
        assert_eq!(control.generation(&id).await.unwrap(), None);
        control.prepare(&id, &spec()).await.unwrap();
        assert!(control.cancel_unstarted(&id).await.unwrap());
        let retired = control.generation(&id).await.unwrap().unwrap();

        control.prepare(&id, &spec()).await.unwrap();
        assert!(control.cancel_unstarted(&id).await.unwrap());
        let successor = control.generation(&id).await.unwrap().unwrap();
        assert_ne!(retired, successor);

        assert!(
            control.forget_retired(&id, Some(&retired)).await.is_err(),
            "a stale generation forgot its successor"
        );
        assert_eq!(
            control.generation(&id).await.unwrap(),
            Some(successor.clone())
        );
        control.forget_retired(&id, Some(&successor)).await.unwrap();
        assert_eq!(control.generation(&id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn owner_forgotten_after_enumeration_is_absent_from_the_inventory() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("executor-0".into());
        control.prepare(&id, &spec()).await.unwrap();
        assert!(control.cancel_unstarted(&id).await.unwrap());
        assert_eq!(control.inventory().await.unwrap().len(), 1);
        // An inventory has enumerated the owner while a forget, such as the
        // one startup spawns for each retirement it finishes, deletes it.
        control.forget_retired(&id, None).await.unwrap();
        assert!(control.load_enumerated(&id).unwrap().is_none());
        assert!(control.inventory().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn owner_without_its_record_still_refuses_the_inventory() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("executor-0".into());
        control.prepare(&id, &spec()).await.unwrap();
        std::fs::remove_file(control.directory(&id).unwrap().join("owner.json")).unwrap();
        assert!(control.load_enumerated(&id).is_err());
        assert!(control.inventory().await.is_err());
    }

    #[tokio::test]
    async fn optional_status_distinguishes_absent_directories_from_broken_records() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__absent-0".into());
        assert!(control.status_if_present(&id).await.unwrap().is_none());
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&control.root)
            .unwrap();
        assert!(control.status_if_present(&id).await.unwrap().is_none());
        let directory = control.directory(&id).unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        assert!(control.status_if_present(&id).await.is_err());
        std::fs::write(directory.join("owner.json"), b"broken").unwrap();
        assert!(control.status_if_present(&id).await.is_err());
    }

    // #2032: a reader in another process (a test's own `ProcessGrill`, a
    // second tool on the node) races Bun forgetting a retired generation.
    // The forget renames the directory away whole, so a read that finds it
    // gone halfway has found a forgotten owner, not a broken one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn optional_status_reads_a_generation_forgotten_under_it_as_absent() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        for round in 0..100 {
            let id = InstanceId(format!("default__forgotten-{round}"));
            control.prepare(&id, &spec()).await.unwrap();
            assert!(control.cancel_unstarted(&id).await.unwrap());
            let readers: Vec<_> = (0..3)
                .map(|_| {
                    let control = control.clone();
                    let id = id.clone();
                    tokio::spawn(async move {
                        loop {
                            match control.status_if_present(&id).await {
                                Ok(Some(_)) => tokio::task::yield_now().await,
                                Ok(None) => return Ok(()),
                                Err(error) => return Err(error),
                            }
                        }
                    })
                })
                .collect();
            control.forget_retired(&id, None).await.unwrap();
            for reader in readers {
                let read = reader.await.unwrap();
                assert!(read.is_ok(), "round {round}: {read:?}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn optional_status_does_not_treat_a_missing_live_socket_as_absence() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__missing-socket-0".into());
        let owner = ImpatientOwner::start(&control, &id, 0).await;
        std::fs::remove_dir_all(&owner.socket_directory).unwrap();
        assert!(control.status_if_present(&id).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_asks_a_live_owner_again_after_it_drops_the_connection() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__impatient-0".into());
        let _owner = ImpatientOwner::start(&control, &id, 3).await;
        let record = control.status(&id).await.unwrap();
        assert!(matches!(record.phase, OwnerPhase::Running { .. }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exec_request_is_sent_again_until_the_owner_listens() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("control.sock");
        // A socket file nobody listens on refuses connections, the way an
        // owner's socket does while it is busy dropping a slow client.
        drop(UnixListener::bind(&socket).unwrap());
        // The live owner is listening before delivery starts, under another
        // name. It takes the socket's place only once delivery has been
        // refused and is about to try again, so the test never races the
        // retry interval on a loaded runner (#448).
        let listening = root.path().join("listening.sock");
        let listener = UnixListener::bind(&listening).unwrap();
        let owner = std::thread::spawn(move || {
            let (connection, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(&connection)
                .read_line(&mut line)
                .unwrap();
            line
        });
        let mut retries = 0;
        deliver_exec_request_observed(&socket, "exec\n", |_| {
            retries += 1;
            if retries == 1 {
                // Swap the live socket in with one rename: removing the dead
                // file first opened a window where connect saw NotFound,
                // which correctly means "no owner" and is never retried.
                std::fs::rename(&listening, &socket).unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(owner.join().unwrap(), "exec\n");
        assert_eq!(retries, 1, "delivery was refused once, then sent again");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exec_request_gives_up_on_an_owner_that_never_listens() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("control.sock");
        drop(UnixListener::bind(&socket).unwrap());
        let error = deliver_exec_request(&socket, "exec\n").await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_gives_up_on_an_owner_that_never_answers() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__silent-0".into());
        let _owner = ImpatientOwner::start(&control, &id, usize::MAX).await;
        // Still no proof of absence: the caller gets an error, not Stopped.
        assert!(control.status(&id).await.is_err());
    }

    /// Owner requests run on blocking threads, which Tokio lets finish after
    /// it has stopped its timer during shutdown. A request that leaned on the
    /// runtime panicked a Bun that had already shut down cleanly.
    #[tokio::test(flavor = "multi_thread")]
    async fn owner_requests_need_no_tokio_runtime() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__runtime-free-0".into());
        let _owner = ImpatientOwner::start(&control, &id, 0).await;
        let record = control.load(&id).unwrap();
        let response = std::thread::spawn(move || request(&record, "status"))
            .join()
            .expect("an owner request outside the runtime panicked")
            .unwrap();
        assert_eq!(response["phase"]["state"], "running");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_owner_request_times_out_when_the_owner_never_answers() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__mute-0".into());
        control.prepare(&id, &spec()).await.unwrap();
        let record = control.load(&id).unwrap();
        let socket = process_owner::socket_path(&record);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(socket.parent().unwrap())
            .unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        // Accept, then hold the connection open without a word, for far
        // longer than the bound below: a request without a timeout waits
        // for good, and a busy host can't blur the two (#2955).
        let _mute = std::thread::spawn(move || {
            let (connection, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(60));
            drop(connection);
        });
        let started = Instant::now();
        let error = std::thread::spawn(move || request(&record, "status"))
            .join()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    /// A command identity that pruning accepts: `command-` and 32 hex digits.
    fn command_id(n: u8) -> InstanceId {
        InstanceId(format!("command-{n:032x}"))
    }

    /// Publish a command that never ran and retire it at once, as a cleanup
    /// command whose output was read leaves it.
    async fn retired_command(control: &ProcessControl, n: u8) -> InstanceId {
        let id = command_id(n);
        control.prepare(&id, &spec()).await.unwrap();
        assert!(control.cancel_unstarted(&id).await.unwrap());
        id
    }

    /// #2628: every owned command prunes the ones before it. Deleting what
    /// is already out of the inventory needs no flush, because the next
    /// pass reaps whatever a crash leaves, so a pass with nothing to prune
    /// must not flush the disk. On btrfs each flush is a log commit.
    #[tokio::test]
    async fn pruning_with_nothing_to_prune_flushes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let control =
            ProcessControl::new(root.path().join("commands"), PathBuf::from("/bin/false"));
        // The first pass creates the garbage directory, durably.
        retired_command(&control, 1).await;
        assert_eq!(control.prune_retired_commands().await.unwrap(), 1);
        let before = flushes_under(root.path());
        assert_eq!(control.prune_retired_commands().await.unwrap(), 0);
        assert_eq!(control.prune_retired_commands().await.unwrap(), 0);
        assert_eq!(flushes_under(root.path()), before);
    }

    /// #2628: pruning flushes nothing at all. A crash that undoes a prune
    /// only brings back a finished command, which the next prune removes
    /// again, and the next command's publication flushes the same
    /// directory before anything runs. On btrfs the garbage directory's
    /// flush was a full filesystem commit, about a dozen per cold run.
    #[tokio::test]
    async fn pruning_retired_commands_flushes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let control =
            ProcessControl::new(root.path().join("commands"), PathBuf::from("/bin/false"));
        // The first pass creates the garbage directory, durably.
        retired_command(&control, 1).await;
        assert_eq!(control.prune_retired_commands().await.unwrap(), 1);
        retired_command(&control, 2).await;
        retired_command(&control, 3).await;
        let before = flushes_under(root.path());
        assert_eq!(control.prune_retired_commands().await.unwrap(), 2);
        assert_eq!(flushes_under(root.path()), before);
        assert!(control.inventory().await.unwrap().is_empty());
        let garbage = root.path().join("retired-commands");
        assert!(std::fs::read_dir(garbage).unwrap().next().is_none());
    }

    /// The crash the dropped flush allows: the deletion of a pruned
    /// command is lost, so its garbage comes back after a restart. It never
    /// reappears in the inventory, and the next pass deletes it.
    #[tokio::test]
    async fn garbage_a_crash_brings_back_stays_out_of_the_inventory_and_is_reaped() {
        let root = tempfile::tempdir().unwrap();
        let commands = root.path().join("commands");
        let control = ProcessControl::new(commands.clone(), PathBuf::from("/bin/false"));
        let id = retired_command(&control, 4).await;
        let nonce = control.load(&id).unwrap().nonce;
        let kept = root.path().join("kept");
        copy_tree(&control.directory(&id).unwrap(), &kept);
        assert_eq!(control.prune_retired_commands().await.unwrap(), 1);
        // The rename into the garbage was flushed; the deletion was not.
        let garbage = root.path().join("retired-commands");
        std::fs::rename(&kept, garbage.join(format!("{}-{nonce}", id.0))).unwrap();

        let restarted = ProcessControl::new(commands, PathBuf::from("/bin/false"));
        assert!(restarted.inventory().await.unwrap().is_empty());
        retired_command(&restarted, 5).await;
        assert_eq!(restarted.prune_retired_commands().await.unwrap(), 1);
        assert!(std::fs::read_dir(&garbage).unwrap().next().is_none());
        assert!(restarted.inventory().await.unwrap().is_empty());
    }

    /// The crash pruning's missing flush allows: the rename out of the
    /// inventory is lost, so a finished command is back in it after a
    /// restart. It is exactly what the inventory held before that prune:
    /// it can't start again, and the next prune removes it once more.
    #[tokio::test]
    async fn a_pruned_command_a_crash_brings_back_is_finished_and_pruned_again() {
        let root = tempfile::tempdir().unwrap();
        let commands = root.path().join("commands");
        let control = ProcessControl::new(commands.clone(), PathBuf::from("/bin/false"));
        let id = retired_command(&control, 6).await;
        let kept = root.path().join("kept");
        copy_tree(&control.directory(&id).unwrap(), &kept);
        assert_eq!(control.prune_retired_commands().await.unwrap(), 1);
        // The rename out of the inventory never reached the disk.
        std::fs::rename(&kept, commands.join(&id.0)).unwrap();

        let restarted = ProcessControl::new(commands, PathBuf::from("/bin/false"));
        let inventory = restarted.inventory().await.unwrap();
        assert_eq!(inventory.len(), 1);
        assert_eq!(inventory[0].instance_id, id);
        assert!(matches!(
            restarted.record(&id).await.unwrap().phase,
            OwnerPhase::Cancelled
        ));
        assert!(restarted.start(&id).await.is_err());
        retired_command(&restarted, 7).await;
        assert_eq!(restarted.prune_retired_commands().await.unwrap(), 2);
        assert!(restarted.inventory().await.unwrap().is_empty());
    }

    /// #2628: an executor pool forgets each executor's process generation
    /// when it retires it, every run. Deleting the generation once it is out
    /// of the inventory needs no flush, and an empty garbage directory needs
    /// none either.
    #[tokio::test]
    async fn forgetting_a_retired_generation_flushes_only_its_removal() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let first = InstanceId("executor-0".into());
        let second = InstanceId("executor-1".into());
        for id in [&first, &second] {
            control.prepare(id, &spec()).await.unwrap();
            assert!(control.cancel_unstarted(id).await.unwrap());
        }
        control.forget_retired(&first, None).await.unwrap();
        let before = flushes_under(root.path());
        control.forget_retired(&second, None).await.unwrap();
        // Only the owners' directory, after the rename: the garbage holds
        // nothing a crash could lose.
        assert_eq!(flushes_under(root.path()) - before, 1);
        assert_eq!(control.generation(&second).await.unwrap(), None);
        let garbage = root.path().join("forgotten-process-owners");
        assert!(std::fs::read_dir(garbage).unwrap().next().is_none());
    }

    /// How many times `start` flushed `root`'s entries for one command.
    /// The owner executable here is `/bin/false`, so the start itself fails
    /// once it has made publication durable; only the flush matters.
    async fn flushes_starting(control: &ProcessControl, root: &Path, id: &InstanceId) -> usize {
        let before = flushes_under(root);
        let _ = control.start(id).await;
        flushes_under(root) - before
    }

    /// #2628: an owned command is prepared and started at once, by the
    /// same Bun. The prepare already flushed its publication, so the start
    /// needn't flush it again: one filesystem commit fewer per command.
    #[tokio::test]
    async fn starting_a_command_this_control_published_does_not_flush_it_again() {
        let root = tempfile::tempdir().unwrap();
        let commands = root.path().join("commands");
        let control = ProcessControl::new(commands.clone(), PathBuf::from("/bin/false"));
        let id = command_id(1);
        control.prepare(&id, &spec()).await.unwrap();
        assert_eq!(flushes_starting(&control, &commands, &id).await, 0);
    }

    /// The crash the flush in `start` exists for: a preparer that died
    /// after its rename, before its flush. A restarted Bun, which didn't
    /// prepare the command itself, flushes before any execution.
    #[tokio::test]
    async fn starting_a_command_another_process_published_flushes_it_first() {
        let root = tempfile::tempdir().unwrap();
        let commands = root.path().join("commands");
        let preparer = ProcessControl::new(commands.clone(), PathBuf::from("/bin/false"));
        let id = command_id(2);
        preparer.prepare(&id, &spec()).await.unwrap();
        let restarted = ProcessControl::new(commands.clone(), PathBuf::from("/bin/false"));
        assert_eq!(flushes_starting(&restarted, &commands, &id).await, 1);
    }

    /// A generation prepared over a retired one, in place, never flushed
    /// the directory entry itself, so its start still does.
    #[tokio::test]
    async fn starting_a_generation_prepared_in_place_flushes_it_first() {
        let root = tempfile::tempdir().unwrap();
        let owners = root.path().join("owners");
        let control = ProcessControl::new(owners.clone(), PathBuf::from("/bin/false"));
        let id = InstanceId("executor-0".into());
        control.prepare(&id, &spec()).await.unwrap();
        assert!(control.cancel_unstarted(&id).await.unwrap());
        control.prepare(&id, &spec()).await.unwrap();
        assert_eq!(flushes_starting(&control, &owners, &id).await, 1);
    }

    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir(to).unwrap();
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o700)).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
}
