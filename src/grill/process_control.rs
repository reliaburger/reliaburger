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

use super::oci::OciSpec;
use super::process_owner::{self, OwnerPhase, OwnerRecord, ProcessLaunch, remove_control_socket};
use super::{InstanceId, OrphanOutcome, OrphanStop};
use crate::durable::validate_directory;
use crate::file_lock::{FileLock, FileLockError};
use crate::moves::writer_lease::{LeasedStart, WriterLease};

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

/// The most a dead owner's workload gets to act on its stop signal before
/// it's killed (#3086). Its app's own grace, when shorter, wins.
///
/// Capped because a status read waits for it while holding the owner lock,
/// and startup adoption (`bun::agent::records::ADOPTION_TIMEOUT`) gives
/// each instance 10 s. With [`ORPHAN_KILL_WAIT`] on top, one orphan takes
/// at most 5 s, leaving half the budget for a loaded node's slow blocking
/// pool and file I/O.
const ORPHAN_STOP_GRACE: Duration = Duration::from_secs(3);

/// The most orphan stops kept for the agent to take (#3102). The agent
/// takes them every loop turn; past this, the oldest go, and the journal
/// still has their lines.
const MAX_PENDING_ORPHAN_STOPS: usize = 256;

/// What [`ProcessControl::kill_orphaned_workload`] did, kept until the agent
/// takes it to record as a cluster event (#3102).
#[derive(Debug, Default)]
struct OrphanReports {
    pending: std::collections::VecDeque<OrphanStop>,
    /// Workloads whose refusal is already reported. Every later look at
    /// such a launch refuses again; one event says so.
    refused: std::collections::HashSet<(InstanceId, u32)>,
}

impl OrphanReports {
    fn report(&mut self, stop: OrphanStop) {
        let key = (stop.instance.clone(), stop.process_group);
        match stop.outcome {
            OrphanOutcome::Refused { .. } => {
                if !self.refused.insert(key) {
                    return;
                }
            }
            OrphanOutcome::Killed { .. } => {
                self.refused.remove(&key);
            }
        }
        if self.pending.len() == MAX_PENDING_ORPHAN_STOPS {
            self.pending.pop_front();
        }
        self.pending.push_back(stop);
    }
}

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
    /// A directory standing in for the cgroup v2 mount, with `proc/` in it
    /// standing in for procfs, for tests. `None`, as in Bun, finds workload
    /// cgroups where the owner's gate put them, and reads `/proc`.
    cgroup_mount: Option<PathBuf>,
    /// Orphaned workloads stopped or refused, shared by every clone, until
    /// the agent takes them (#3102). A `std` mutex: taken briefly, on the
    /// blocking pool or in the agent's synchronous take, never across an
    /// `.await`.
    orphan_reports: Arc<std::sync::Mutex<OrphanReports>>,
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
            orphan_reports: Arc::default(),
        }
    }

    /// Take the orphaned workloads stopped or refused since the last call
    /// (#3102), oldest first.
    pub(crate) fn take_orphan_stops(&self) -> Vec<OrphanStop> {
        match self.orphan_reports.lock() {
            Ok(mut reports) => reports.pending.drain(..).collect(),
            // A panic mid-report leaves nothing worth reading.
            Err(_) => Vec::new(),
        }
    }

    /// Look for workload cgroups under `mount` rather than the host's
    /// cgroup v2 mount, and for `/proc/<pid>/cgroup` under `mount/proc`.
    #[cfg(test)]
    fn with_cgroup_mount(mut self, mount: PathBuf) -> Self {
        self.cgroup_mount = Some(mount);
        self
    }

    /// The cgroup v2 mount, and procfs.
    fn mounts(&self) -> (PathBuf, PathBuf) {
        match &self.cgroup_mount {
            Some(mount) => (mount.clone(), mount.join("proc")),
            None => (PathBuf::from("/sys/fs/cgroup"), PathBuf::from("/proc")),
        }
    }

    /// The cgroup `id`'s workload runs in, which only that instance owns.
    /// `None` where the gate puts workloads in no cgroup (macOS, rootless
    /// and cgroup v1 nodes), and for a recorded path that isn't the leaf Bun
    /// gives this instance (#3086): `cgroup.kill` on the hierarchy's root or
    /// a namespace's directory would stop every workload under it.
    fn workload_cgroup(&self, id: &InstanceId, spec: &OciSpec) -> Option<PathBuf> {
        let (mount, _) = self.mounts();
        let path = match &self.cgroup_mount {
            Some(mount) => spec.linux.cgroup_path_under(mount)?,
            None => process_owner::workload_cgroup(spec)?,
        };
        instance_owns_cgroup(id, path.strip_prefix(&mount).ok()?).then_some(path)
    }

    /// The cgroup v2 identity of the workload a launch `record` runs: the
    /// inode of the cgroup directory its spec names, which is the id
    /// `bpf_get_current_cgroup_id()` reports for its sockets (#3202).
    /// `None` for a launch that isn't running, where [`Self::workload_cgroup`]
    /// finds no cgroup of the instance's own, and while the gate hasn't
    /// reported joining that cgroup. An error when the workload isn't in
    /// that cgroup, or can't be read.
    pub(crate) fn workload_cgroup_id(&self, record: &OwnerRecord) -> io::Result<Option<u64>> {
        use std::os::unix::fs::MetadataExt;
        let OwnerPhase::Running { pid } = record.phase else {
            return Ok(None);
        };
        // The owner records the launch as running before its gate joins the
        // cgroup, so until the gate reports its handover `/proc` still shows
        // the owner's cgroup. Only a gate that handed over has joined: one
        // that failed never did, and an unanswered one may not have.
        if record.gate != Some(process_owner::GateReport::Closed) {
            return Ok(None);
        }
        let id = &record.launch.instance_id;
        let Some(cgroup) = self.workload_cgroup(id, &record.launch.spec) else {
            return Ok(None);
        };
        let (mount, proc) = self.mounts();
        let ours = Path::new("/").join(cgroup.strip_prefix(&mount).map_err(io::Error::other)?);
        // The policy bound to the cgroup holds the workload only while it's
        // in that very cgroup: not one beside it, nor one below it.
        let membership = std::fs::read_to_string(proc.join(pid.to_string()).join("cgroup"))?;
        let theirs = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .map(str::trim);
        if theirs != ours.to_str() {
            return Err(io::Error::other(format!(
                "host workload {id} (pid {pid}) is not in its cgroup {}",
                cgroup.display()
            )));
        }
        let metadata = std::fs::metadata(&cgroup)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("workload cgroup is not a directory"));
        }
        Ok(Some(metadata.ino()))
    }

    /// Stop the workload of a launch whose owner died, through the
    /// workload's cgroup, and wait until its process group is gone (#3070).
    ///
    /// Nothing else can stop it: Bun never signals a recorded PID, and the
    /// only process that could, the owner, is dead. The cgroup can be
    /// trusted where a PID can't. The gate moved the workload into it
    /// before any user code ran, every descendant inherits it, and
    /// [`instance_owns_cgroup`] checks it's this instance's own leaf. So
    /// what's in it is this launch's, and a signal there can't reach a
    /// stranger that inherited a recycled PID. An init container shares its
    /// app's leaf, but it holds nothing else meanwhile: the app's launch
    /// can't be prepared until every init has retired, and an init can't
    /// start while the app's launch is still unretired.
    ///
    /// A `graceful` stop sends the workload its stop signal first and waits
    /// for it, capped at [`ORPHAN_STOP_GRACE`]; then, or at once when not
    /// graceful, everything left is killed (#3086). Retirement still needs
    /// the old proof as well, an empty process group, unless the group's
    /// leader is now a stranger outside the cgroup. The caller holds the
    /// owner lock.
    ///
    /// Either way it's reported once for the agent's cluster event (#3102).
    fn kill_orphaned_workload(
        &self,
        id: &InstanceId,
        record: &OwnerRecord,
        leader: u32,
        graceful: bool,
    ) -> io::Result<()> {
        let stopped = self.stop_orphaned_workload(id, record, leader, graceful);
        let outcome = match &stopped {
            Ok(cgroup) => OrphanOutcome::Killed {
                cgroup: cgroup.clone(),
            },
            Err(reason) => OrphanOutcome::Refused {
                reason: reason.clone(),
            },
        };
        if let Ok(mut reports) = self.orphan_reports.lock() {
            reports.report(OrphanStop {
                instance: id.clone(),
                process_group: leader,
                graceful,
                outcome,
            });
        }
        stopped.map(|_| ()).map_err(|detail| {
            io::Error::other(format!(
                "process owner died while its workload still runs (process group {leader}): {detail}"
            ))
        })
    }

    /// [`Self::kill_orphaned_workload`]'s work: the cgroup it emptied, or
    /// why it couldn't.
    fn stop_orphaned_workload(
        &self,
        id: &InstanceId,
        record: &OwnerRecord,
        leader: u32,
        graceful: bool,
    ) -> Result<PathBuf, String> {
        let Some(cgroup) = self.workload_cgroup(id, &record.launch.spec) else {
            return Err(
                "it has no workload cgroup of its own to stop it by; stop that group and ask again"
                    .to_string(),
            );
        };
        crate::diag!(
            "bun: {id}: process owner died while its workload still runs; stopping the workload through {}",
            cgroup.display()
        );
        let spec = &record.launch.spec;
        if graceful {
            let grace = spec
                .stop
                .as_ref()
                .and_then(|stop| stop.grace)
                .map_or(ORPHAN_STOP_GRACE, |grace| grace.min(ORPHAN_STOP_GRACE));
            stop_cgroup(&cgroup, leader, spec.stop_signal().to_nix(), grace);
        }
        let stopped = self.empty_orphan_cgroup(&cgroup, leader);
        // A cgroup left frozen would keep its members from even the
        // operator's own `kill -TERM`, and a frozen leaf would freeze the
        // instance's next launch (#3086).
        thaw(&cgroup);
        stopped?;
        // Empty now, and nothing can use it until this launch retires:
        // remove it, as the owner does on its own retirement.
        let _ = std::fs::remove_dir(&cgroup);
        Ok(cgroup)
    }

    /// Kill what's left in `cgroup` until it's empty and `leader`'s group is
    /// gone, or the deadline passes. The error says why it didn't empty.
    fn empty_orphan_cgroup(&self, cgroup: &Path, leader: u32) -> Result<(), String> {
        let deadline = Instant::now() + ORPHAN_KILL_WAIT;
        loop {
            let emptied = kill_cgroup(cgroup);
            if emptied.is_ok() {
                match process_owner::process_group_absent(leader) {
                    Ok(true) => return Ok(()),
                    Ok(false) if self.leader_is_a_stranger(cgroup, leader) => {
                        crate::diag!(
                            "bun: process group {leader} now leads outside {}: a recycled ID, not the workload",
                            cgroup.display()
                        );
                        return Ok(());
                    }
                    Ok(false) => {}
                    Err(error) => {
                        return Err(format!("cannot look for the process group: {error}"));
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(match emptied {
                    Err(error) => format!("killing {} failed: {error}", cgroup.display()),
                    Ok(()) => format!(
                        "{} is empty but the process group remains",
                        cgroup.display()
                    ),
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether `leader`, whose process group outlived the empty `cgroup`, is
    /// a live process in a cgroup outside it: the kernel gave the dead
    /// workload's PID to someone else, who leads a group of their own (#3086).
    /// A leader that's gone, or still in the cgroup, proves nothing.
    fn leader_is_a_stranger(&self, cgroup: &Path, leader: u32) -> bool {
        let (mount, proc) = self.mounts();
        let Ok(ours) = cgroup.strip_prefix(&mount) else {
            return false;
        };
        let ours = Path::new("/").join(ours);
        let Ok(membership) = std::fs::read_to_string(proc.join(leader.to_string()).join("cgroup"))
        else {
            return false;
        };
        membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .is_some_and(|theirs| !Path::new(theirs.trim()).starts_with(&ours))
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
                    // A generation nothing started holds no process: the
                    // owner lock held here proves no owner runs it, and a
                    // helper still waiting to start it finds a new nonce and
                    // refuses. A prepare a dropped deploy left queued can
                    // publish one after the stop that found no owner and
                    // counted the instance stopped (#3162), so it's replaced,
                    // not refused for ever.
                    if !matches!(
                        previous.phase,
                        OwnerPhase::Retired { .. } | OwnerPhase::Cancelled | OwnerPhase::Prepared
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
        self.start_leased(id, None).await
    }

    /// Start a prepared generation, under `writer_lease` when it's `Some`
    /// (#2114): its epoch, and its expiry on the boot clock. A
    /// generation whose own spec runs under a writer lease takes its lease
    /// from this Bun's lease book when none is given, and doesn't start
    /// without one; once its owner runs, it reads the book again
    /// ([`Self::confirm_writer_lease`]).
    pub(crate) async fn start_leased(
        &self,
        id: &InstanceId,
        writer_lease: Option<LeasedStart>,
    ) -> io::Result<OwnerRecord> {
        // Cancellation can leave a blocking mutation queued behind another
        // operation. Bind its authority before queueing that mutation, so it
        // cannot activate a successor prepared by the intervening lock holder.
        // Cancellation during this first, read-only operation grants no launch.
        let nonce = self.record(id).await?.nonce;
        let (record, from_book) = self
            .run(id, move |this, id| {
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
                let from_book = writer_lease.is_none() && record.launch.spec.writer_lease;
                let writer_lease = match writer_lease {
                    Some(lease) => Some(lease),
                    None if from_book => Some(book_lease(&id)?.into()),
                    None => None,
                };
                let output = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .custom_flags(nix::libc::O_NOFOLLOW)
                    .open(directory.join("owner.log"))?;
                let mut owner = tokio::process::Command::new(&this.executable);
                owner
                    .args(["__process-owner", "--detach", "--directory"])
                    .arg(&directory)
                    .arg("--generation")
                    .arg(&record.nonce);
                if let Some(start) = &writer_lease {
                    owner.args(process_owner::lease_arguments(start));
                }
                let mut child = owner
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
                                return Ok((current, from_book));
                            }
                            // An owner that died before recording the report
                            // never will. Its lock is free then, and start
                            // reports what it always did: the owner ran.
                            if process_owner::lock_owner(&directory).is_ok() {
                                return Ok((current, from_book));
                            }
                        }
                        OwnerPhase::Retiring { .. } | OwnerPhase::Retired { .. }
                            if launch_status.is_some() =>
                        {
                            return Ok((current, from_book));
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
            .await?;
        if from_book {
            self.confirm_writer_lease(id, &record).await?;
        }
        Ok(record)
    }

    /// Read Bun's lease book again once a leased start's owner runs, and
    /// end the owner's lease now if the book no longer holds it (#3359), as
    /// the runc start does (#3352). The start read its lease from the book
    /// before it launched the owner; a failover's revoke that cleared the
    /// book in between found no owner to tell. Reading again after the
    /// launch catches it: the owner kills the workload, and the start
    /// fails, saying why. A placement poll that left the replica out for a
    /// pass, with its lease still in the book, ends nothing.
    async fn confirm_writer_lease(&self, id: &InstanceId, record: &OwnerRecord) -> io::Result<()> {
        let Err(refusal) = confirm_book_lease(id) else {
            return Ok(());
        };
        // An owner that is retiring or has retired holds no lease to end:
        // its workload has exited already.
        if !matches!(record.phase, OwnerPhase::Running { .. }) {
            return Err(io::Error::other(format!(
                "its writer lease ended as it started, and its workload had already exited: \
                 {refusal}"
            )));
        }
        if let Err(error) = self.revoke_writer_lease(id).await {
            return Err(io::Error::other(format!(
                "its writer lease ended as it started ({refusal}), and its owner couldn't be \
                 told to stop it ({error}); it stops when the lease runs out"
            )));
        }
        Err(io::Error::other(format!(
            "its writer lease ended as it started, so its owner stopped it: {refusal}"
        )))
    }

    /// Extend the writer lease of a running generation to `lease` (#2114).
    /// Its owner refuses a lease for another epoch than the one it started
    /// under. Returns the expiry its owner now holds.
    pub(crate) async fn renew_writer_lease(
        &self,
        id: &InstanceId,
        lease: WriterLease,
    ) -> io::Result<u64> {
        let record = self.record(id).await?;
        let response = tokio::task::spawn_blocking(move || {
            request_json(
                &record,
                serde_json::json!({
                    "nonce": record.nonce,
                    "action": "lease",
                    "epoch": lease.epoch,
                    "expires_ns": lease.expires_ns,
                    "recovery_epoch": lease.recovery_epoch,
                }),
            )
        })
        .await
        .map_err(io::Error::other)??;
        response["expires_ns"]
            .as_u64()
            .ok_or_else(|| io::Error::other("the owner's lease answer has no expiry"))
    }

    /// End the writer lease of a running generation now (#2114): its owner
    /// kills the workload.
    pub(crate) async fn revoke_writer_lease(&self, id: &InstanceId) -> io::Result<()> {
        let record = self.record(id).await?;
        tokio::task::spawn_blocking(move || {
            request_json(
                &record,
                serde_json::json!({"nonce": record.nonce, "action": "revoke"}),
            )
        })
        .await
        .map_err(io::Error::other)??;
        Ok(())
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
            let record = self.finish_retirement(id, true)?;
            if !matches!(record.phase, OwnerPhase::Running { .. }) {
                return Ok(record);
            }
            let result = request(&record, "status");
            // The owner may commit completion and remove its socket between
            // reading the record and connecting. Re-read that positive proof.
            let current = self.finish_retirement(id, true)?;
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

    /// Whether `id` has no owner directory at all: its generation was never
    /// prepared, or a forget renamed its retired owner away whole. Nothing
    /// of it can still run (#877, #3162).
    pub(crate) async fn owner_absent(&self, id: &InstanceId) -> io::Result<bool> {
        self.run(id, |this, id| {
            this.load_enumerated(&id).map(|record| record.is_none())
        })
        .await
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
            let mut record = this.finish_retirement(&id, !force)?;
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
                let current = this.finish_retirement(&id, !force)?;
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

    fn finish_retirement(&self, id: &InstanceId, graceful: bool) -> io::Result<OwnerRecord> {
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
                    self.kill_orphaned_workload(id, &record, pid, graceful)?;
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
        let deadline = tokio::time::Instant::now() + OWNER_ATTACH_TIMEOUT;
        self.attach_by(id, command, request, deadline).await
    }

    /// [`Self::attach`], hearing that the command started by `deadline`.
    async fn attach_by(
        &self,
        id: &InstanceId,
        command: &[String],
        request: &super::exec_stream::AttachRequest,
        deadline: tokio::time::Instant,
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
        // One deadline for every attempt, so asking again never stretches
        // what a caller waits to hear that its command started.
        // An attempt starts only while one send still fits before the
        // deadline, so none is sent after the caller has heard that the
        // attach failed. One already waiting in a stalled owner's queue then
        // is the owner's to drop: it starts nothing for a caller that has
        // gone (`caller_waits`).
        let mut attempt = 1;
        let (local, mut reader) = loop {
            if time_for_a_send(deadline).is_none() {
                return Err(attach_timed_out(attempt - 1));
            }
            match start_attach(&path, &request_line, request, deadline).await {
                Err(AttachStart::Unread(_)) if attempt < OWNER_REQUEST_ATTEMPTS => {
                    attempt += 1;
                    let pause = time_for_a_send(deadline).unwrap_or_default();
                    tokio::time::sleep(pause.min(Duration::from_millis(20))).await;
                }
                Err(AttachStart::Unread(error) | AttachStart::Failed(error)) => return Err(error),
                Ok(started) => break started,
            }
        };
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
        // #2881.
        crate::diag!(
            "bun: runc missed the exit of an exec in {id}; its owner answered with the \
             command's own exit (runc#5208); runc 1.3.6 or 1.4.2 fixes it"
        );
    }
    missed
}

/// Write `value` to an interface file of `cgroup` that must already exist.
/// cgroupfs refuses to create files, so this opens without O_CREAT: a
/// missing file then reads as missing, not as a permission error.
fn write_interface(cgroup: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    use std::io::Write;
    OpenOptions::new()
        .write(true)
        .open(cgroup.join(name))?
        .write_all(value)
}

/// Let `cgroup`'s members run again. Best effort: a cgroup that's gone, or
/// a kernel without a freezer, has nothing frozen.
fn thaw(cgroup: &Path) {
    let _ = write_interface(cgroup, "cgroup.freeze", b"0");
}

/// Every process in `cgroup` and the cgroups below it. Read while the
/// cgroup is frozen, so none of them can exit and give its PID away.
fn cgroup_members(cgroup: &Path) -> io::Result<Vec<i32>> {
    let mut members = Vec::new();
    let mut pending = vec![cgroup.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let procs = std::fs::read_to_string(directory.join("cgroup.procs"))?;
        members.extend(
            procs
                .lines()
                .filter_map(|line| line.trim().parse::<i32>().ok()),
        );
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(members)
}

/// Send `signal`, then SIGCONT, to every member of the frozen `cgroup`.
fn signal_members(cgroup: &Path, signal: nix::sys::signal::Signal) -> io::Result<usize> {
    let members = cgroup_members(cgroup)?;
    for pid in &members {
        let pid = nix::unistd::Pid::from_raw(*pid);
        for signal in [signal, nix::sys::signal::Signal::SIGCONT] {
            match nix::sys::signal::kill(pid, signal) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(members.len())
}

/// How long Bun waits for `cgroup.events` to say `frozen 1` after it asks
/// the freezer (#3094's review). Freezing completes asynchronously, once
/// every member has stopped, which takes microseconds on an idle node.
const FREEZE_WAIT: Duration = Duration::from_millis(100);

/// Freeze `cgroup` and wait until the kernel says every member has stopped.
/// Only then can a member list be trusted: until `frozen 1`, a member can
/// still exit and its PID go to someone else before a signal lands. A
/// cgroup that doesn't report it within [`FREEZE_WAIT`] is thawed again and
/// the answer is `false`.
fn freeze(cgroup: &Path) -> bool {
    if write_interface(cgroup, "cgroup.freeze", b"1").is_err() {
        return false;
    }
    let deadline = Instant::now() + FREEZE_WAIT;
    loop {
        let frozen = std::fs::read_to_string(cgroup.join("cgroup.events"))
            .is_ok_and(|events| events.lines().any(|line| line == "frozen 1"));
        if frozen {
            return true;
        }
        if Instant::now() >= deadline {
            thaw(cgroup);
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Give `cgroup`'s members their stop `signal`, then wait up to `grace` for
/// `leader`'s process group to go (#3086). Best effort: anything that
/// fails here, a cgroup that won't freeze included, leaves the kill that
/// follows to finish the job.
///
/// The members are listed and signalled only once the freezer reports them
/// all stopped, so none can exit and hand its PID on before its signal
/// lands. A frozen process can't act on a signal, so the cgroup is thawed
/// again before the wait. SIGCONT follows, as on an ordinary stop, for a
/// workload Smoker paused.
fn stop_cgroup(cgroup: &Path, leader: u32, signal: nix::sys::signal::Signal, grace: Duration) {
    if !freeze(cgroup) {
        return;
    }
    let signalled = signal_members(cgroup, signal);
    thaw(cgroup);
    if !matches!(signalled, Ok(members) if members > 0) {
        return;
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if process_owner::process_group_absent(leader).unwrap_or(false) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Kill every member of `cgroup` and report whether it's empty.
///
/// `cgroup.kill` (Linux 5.14) kills the whole subtree at once. An older
/// kernel has no such file, so the cgroup is frozen, which stops its
/// members forking, and once the kernel says it's frozen each member of it
/// and the cgroups below it gets SIGKILL. The caller thaws it. A cgroup that's already gone is empty.
/// `Ok(())` once nothing is left; an error while members remain, so the
/// caller asks again.
fn kill_cgroup(cgroup: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(cgroup) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    match write_interface(cgroup, "cgroup.kill", b"1") {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !freeze(cgroup) {
                return Err(io::Error::other("cgroup did not freeze"));
            }
            signal_members(cgroup, nix::sys::signal::Signal::SIGKILL)?;
        }
        Err(error) => return Err(error),
    }
    let events = std::fs::read_to_string(cgroup.join("cgroup.events"))?;
    if !events.lines().any(|line| line == "populated 0") {
        return Err(io::Error::other("cgroup still populated"));
    }
    Ok(())
}

/// Whether `relative`, a cgroup path below the cgroup v2 mount, is the
/// leaf Bun gives instance `id` (#3086): `reliaburger/<ns>/<app>/<leaf>`
/// exactly as [`crate::grill::cgroup::instance_cgroup_path`] builds it.
/// An init container (`X__init-N`) runs in its app instance `X`'s leaf; a
/// sidecar (`X__sidecar-NAME`) in `X`'s leaf with `-sidecar-NAME` on the
/// end; a reusable executor's helper in its instance's leaf's `helper`.
fn instance_owns_cgroup(id: &InstanceId, relative: &Path) -> bool {
    let Some(parts) = relative
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let (namespace, app, leaf) = match parts.as_slice() {
        ["reliaburger", namespace, app, leaf] => (*namespace, *app, *leaf),
        ["reliaburger", namespace, app, leaf, "helper"] => (*namespace, *app, *leaf),
        _ => return false,
    };
    let (owner, suffix) = match crate::grill::oci::sidecar_parent(id) {
        Some((parent, name)) => (parent, format!("-sidecar-{name}")),
        None => {
            let parent =
                id.0.rsplit_once("__init-")
                    .filter(|(parent, index)| !parent.is_empty() && index.parse::<u32>().is_ok())
                    .map_or_else(|| id.clone(), |(parent, _)| InstanceId(parent.to_string()));
            (parent, String::new())
        }
    };
    if parts.len() == 5 && (owner != *id) {
        return false;
    }
    crate::grill::cgroup::instance_cgroup_path(namespace, app, &owner)
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| format!("{}{suffix}", name.to_string_lossy()))
        })
        .is_some_and(|expected| expected == leaf)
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

/// How long starting a streaming exec may take: connecting to the owner,
/// handing it the stdio and hearing that it launched the command.
pub(crate) const OWNER_ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// Time one attach attempt's send needs before the deadline: an attempt
/// with less than this left isn't started, so a send never outlives the
/// attach that made it.
const ATTACH_SEND_RESERVE: Duration = Duration::from_secs(1);

/// Longest one write of an attach request may wait for room.
const ATTACH_WRITE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long before `deadline` an attach attempt may still start, or `None`
/// once one send no longer fits.
fn time_for_a_send(deadline: tokio::time::Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(tokio::time::Instant::now())?
        .checked_sub(ATTACH_SEND_RESERVE)
}

fn attach_timed_out(attempts: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("process attach timed out after {attempts} attempts"),
    )
}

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

/// Why one attempt to start a streaming exec failed.
enum AttachStart {
    /// The owner never got the whole request: it hung up unread, or the
    /// send timed out partway. No command started, so asking again is safe.
    Unread(io::Error),
    /// Anything else. The command may be running, so this is the answer.
    Failed(io::Error),
}

/// One attempt to start a streaming exec through the owner at `path`:
/// fresh stdio for the command, the request with that stdio beside it, and
/// the owner's first answer, all by `deadline`. Returns Bun's side of the
/// stdio and the socket, positioned after the owner's "started" line.
///
/// A live owner hangs up on a client whose request hasn't arrived within
/// its read timeout (#3401). A Bun starved between `connect` and `sendmsg`
/// then hears "Broken pipe" as it sends, or, when the request lands just as
/// the owner hangs up, "Connection reset by peer" as it reads: Linux resets
/// the connection only when the owner closed it with the request still
/// unread. Either way the owner never read the request, so no command
/// started. On macOS that reset reads as an end of file, which is also
/// what an owner that died after starting the command leaves, so it is
/// never asked again.
async fn start_attach(
    path: &Path,
    request_line: &str,
    request: &super::exec_stream::AttachRequest,
    deadline: tokio::time::Instant,
) -> Result<
    (
        super::exec_stream::LocalStdio,
        tokio::io::BufReader<tokio::net::UnixStream>,
    ),
    AttachStart,
> {
    let timed_out = || {
        AttachStart::Failed(io::Error::new(
            io::ErrorKind::TimedOut,
            "process attach timed out",
        ))
    };
    // BLOCKING-OK: opens /dev/null, a character device with no disk behind it
    let (local, child) = super::exec_stream::command_stdio(request).map_err(AttachStart::Failed)?;
    let path = path.to_path_buf();
    let line = request_line.to_string();
    let latest_start = (deadline - ATTACH_SEND_RESERVE).into_std();
    // No timeout around the send: one that gave up here would carry on in
    // the blocking pool and could still hand the owner the request after
    // the caller heard the attach failed. `send_attach_request` bounds
    // itself instead, and refuses to start past `latest_start`, as a send
    // queued behind a busy pool might. Only the wait for one of the pool's
    // threads can then outlast the deadline, and such a send never connects.
    let socket = tokio::task::spawn_blocking(move || {
        // `child` drops when this returns: once the owner has its
        // copies, Bun must hold none.
        send_attach_request(&path, &line, child, latest_start)
    })
    .await
    .map_err(|error| AttachStart::Failed(io::Error::other(error)))?
    .map_err(|error| {
        // Every timeout in the send comes before the request's last byte,
        // its newline, has gone, and an owner starts nothing without that.
        if dropped_connection(&error) || error.kind() == io::ErrorKind::TimedOut {
            AttachStart::Unread(error)
        } else {
            AttachStart::Failed(error)
        }
    })?;
    let mut reader = tokio::io::BufReader::new(socket);
    // A deadline that passes here drops the socket, and the owner kills a
    // command it started, as for any session that ends.
    let started = tokio::time::timeout_at(deadline, read_owner_line(&mut reader))
        .await
        .map_err(|_| timed_out())?
        .map_err(|error| {
            // Only a reset proves the request went unread. An end of file
            // is never asked again: the owner may have read the request and
            // died after starting the command, and running it twice is
            // worse than a failed attach.
            if error.kind() == io::ErrorKind::ConnectionReset {
                AttachStart::Unread(error)
            } else {
                AttachStart::Failed(error)
            }
        })?;
    if let Some(error) = started.get("error") {
        return Err(AttachStart::Failed(io::Error::other(format!(
            "process exec refused: {error}"
        ))));
    }
    if started.get("started") != Some(&serde_json::Value::Bool(true)) {
        return Err(AttachStart::Failed(io::Error::other(
            "invalid process attach answer",
        )));
    }
    Ok((local, reader))
}

/// Connect to the owner at `path` and send it `request`, with the
/// command's stdio as SCM_RIGHTS beside it, once: [`start_attach`]'s caller
/// asks again. Blocking: run it off the runtime. Returns the connected
/// socket, non-blocking, for Tokio.
///
/// Never connects after `latest_start`, and gives up within
/// [`ATTACH_SEND_RESERVE`] of it: each write waits at most
/// [`ATTACH_WRITE_TIMEOUT`], and none starts after the last moment one can
/// finish. An owner left with part of a request never starts its command.
fn send_attach_request(
    path: &Path,
    request: &str,
    stdio: super::exec_stream::ChildStdio,
    latest_start: Instant,
) -> io::Result<tokio::net::UnixStream> {
    use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    if Instant::now() > latest_start {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "process attach timed out before its request could be sent",
        ));
    }
    let last_write = latest_start + ATTACH_SEND_RESERVE - ATTACH_WRITE_TIMEOUT;
    let mut socket = connect_owner_waiting(path, ATTACH_WRITE_TIMEOUT)?;
    let descriptors = stdio.each_ref().map(|fd| fd.as_raw_fd());
    let bytes = request.as_bytes();
    let sent = sendmsg::<()>(
        socket.as_raw_fd(),
        &[io::IoSlice::new(bytes)],
        &[ControlMessage::ScmRights(&descriptors)],
        MsgFlags::empty(),
        None,
    )
    .map_err(|error| owner_timeout(error.into()))?;
    // The descriptors went with the first byte; the rest is plain bytes.
    let mut written = sent;
    while written < bytes.len() {
        if Instant::now() > last_write {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "process attach timed out sending its request",
            ));
        }
        match socket.write(&bytes[written..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(size) => written += size,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(owner_timeout(error)),
        }
    }
    socket.set_nonblocking(true)?;
    tokio::net::UnixStream::from_std(socket)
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
    connect_owner_waiting(path, OWNER_REQUEST_TIMEOUT)
}

/// [`connect_owner`], with each read and write waiting at most `wait`.
fn connect_owner_waiting(
    path: &Path,
    wait: Duration,
) -> io::Result<std::os::unix::net::UnixStream> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_read_timeout(Some(wait))?;
    socket.set_write_timeout(Some(wait))?;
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
    request_json(
        record,
        serde_json::json!({"nonce": record.nonce, "action": action}),
    )
}

/// The lease this Bun's book holds for the replica `id` names, to start it
/// under (#2114).
pub(crate) fn book_lease(id: &InstanceId) -> io::Result<WriterLease> {
    crate::moves::writer_lease::book()
        .start_lease(&leased_replica(id)?, crate::onion::lease::boot_clock_ns())
        .map_err(io::Error::other)
}

/// The lease this Bun's book still holds for the replica `id` names, for a
/// start that has already launched (#3359): `Err` once a revoke, a refusal
/// or the lease's end has taken it away. A placement poll that left the
/// replica out for a pass doesn't.
pub(crate) fn confirm_book_lease(id: &InstanceId) -> io::Result<WriterLease> {
    crate::moves::writer_lease::book()
        .confirm_lease(&leased_replica(id)?, crate::onion::lease::boot_clock_ns())
        .map_err(io::Error::other)
}

fn leased_replica(id: &InstanceId) -> io::Result<crate::moves::Replica> {
    let identity = super::InstanceIdentity::parse(&id.0).ok_or_else(|| {
        io::Error::other("a workload under a writer lease needs a replica's instance id")
    })?;
    Ok(crate::moves::Replica {
        app: crate::meat::types::AppId::new(&identity.app, &identity.namespace),
        ordinal: identity.ordinal,
    })
}

/// Send one request line to the owner and read its one-line answer.
fn request_json(record: &OwnerRecord, body: serde_json::Value) -> io::Result<serde_json::Value> {
    use std::io::{Read, Write};
    let path = process_owner::socket_path(record);
    process_owner::validate_socket_directory(
        path.parent()
            .ok_or_else(|| io::Error::other("invalid socket path"))?,
    )?;
    let request = format!("{body}\n");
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
            writer_lease: false,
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
    /// file that says it's frozen and empty, so the process group decides.
    fn stand_in_cgroup(mount: &Path, relative: &str, pid: u32) -> PathBuf {
        let cgroup = mount.join(relative);
        std::fs::create_dir_all(&cgroup).unwrap();
        std::fs::write(cgroup.join("cgroup.freeze"), "0\n").unwrap();
        std::fs::write(cgroup.join("cgroup.procs"), format!("{pid}\n")).unwrap();
        std::fs::write(cgroup.join("cgroup.events"), "populated 0\nfrozen 1\n").unwrap();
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
        orphaned_launch_of(control, id, cgroups_path, &["sleep", "60"]).await
    }

    /// [`orphaned_launch`] with `command` as the workload.
    async fn orphaned_launch_of(
        control: &ProcessControl,
        id: &InstanceId,
        cgroups_path: Option<&str>,
        command: &[&str],
    ) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut spec = spec();
        spec.linux.cgroups_path = cgroups_path.map(str::to_owned);
        control.prepare(id, &spec).await.unwrap();
        let workload = std::process::Command::new(command[0])
            .args(&command[1..])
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

    /// Stand in for `/proc/<pid>/cgroup` under `mount`, naming `cgroup` as
    /// the cgroup v2 path `pid` is in.
    fn stand_in_proc(mount: &Path, pid: u32, cgroup: &str) {
        let directory = mount.join("proc").join(pid.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
    }

    /// Whether `child`, which no one else reaps, still runs a moment after
    /// whatever might have signalled it. Its process group can't say: an
    /// unreaped zombie still holds it.
    fn still_running(child: &mut std::process::Child) -> bool {
        std::thread::sleep(Duration::from_millis(50));
        child.try_wait().unwrap().is_none()
    }

    /// Kill `pid`'s process group, so a test that fails leaves nothing.
    fn kill_group(pid: u32) {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    /// Reap `workload` on a thread of its own, as init reaps a real orphan,
    /// so a killed workload's process group goes rather than staying a
    /// zombie. Returns how it ended.
    fn reap(
        mut workload: std::process::Child,
    ) -> std::thread::JoinHandle<std::process::ExitStatus> {
        std::thread::spawn(move || workload.wait().unwrap())
    }

    fn signal_of(status: std::process::ExitStatus) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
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
        kill_group(pid);
        let ended = reaper.join().unwrap();

        let status = status.unwrap();
        assert!(
            matches!(status.phase, OwnerPhase::Retired { exit_code: None }),
            "{:?}",
            status.phase
        );
        // Its stop signal came first, and `sleep` dies of it (#3086).
        assert_eq!(signal_of(ended), Some(nix::libc::SIGTERM));
        assert!(process_owner::process_group_absent(pid).unwrap());
    }

    /// Stopping and killing go through the same look, so a stop of an
    /// orphaned launch finds it retired rather than failing (#3070), and its
    /// workload gets its stop signal before any kill (#3086).
    #[tokio::test]
    async fn a_stop_of_an_orphaned_workload_stops_it_through_its_cgroup() {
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
        kill_group(pid);
        let ended = reaper.join().unwrap();

        stopped.unwrap();
        assert_eq!(signal_of(ended), Some(nix::libc::SIGTERM));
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

    /// #3102: a killed orphan is reported once, naming the instance, its
    /// process group, the cgroup it was stopped through and whether it got
    /// its stop signal, for the agent to record as a cluster event.
    #[tokio::test]
    async fn a_killed_orphan_is_reported_once_for_its_event() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__reported-0".into());
        let workload =
            orphaned_launch(&control, &id, Some("/reliaburger/default/reported/0")).await;
        let pid = workload.id();
        let cgroup = stand_in_cgroup(mount.path(), "reliaburger/default/reported/0", pid);
        let reaper = reap(workload);

        let status = control.status(&id).await;
        kill_group(pid);
        reaper.join().unwrap();
        status.unwrap();

        assert_eq!(
            control.take_orphan_stops(),
            vec![OrphanStop {
                instance: id.clone(),
                process_group: pid,
                graceful: true,
                outcome: OrphanOutcome::Killed { cgroup },
            }]
        );
        // The launch is retired: asking again stops nothing and reports
        // nothing.
        control.status(&id).await.unwrap();
        assert!(control.take_orphan_stops().is_empty());
    }

    /// #3102: an orphan Bun can't stop is reported once, with the reason,
    /// however many state reads refuse it after that; a poll every few
    /// seconds would otherwise flood the event ring.
    #[tokio::test]
    async fn a_refused_orphan_is_reported_once_however_often_it_is_asked() {
        let (control, _root, _mount) = stand_in_control();
        let id = InstanceId("default__refused-0".into());
        let mut workload = orphaned_launch(&control, &id, None).await;
        let pid = workload.id();

        let first = control.status(&id).await;
        let second = control.signal(&id, true).await;
        let _ = workload.kill();
        let _ = workload.wait();
        assert!(first.is_err() && second.is_err());

        let stops = control.take_orphan_stops();
        assert_eq!(stops.len(), 1, "{stops:?}");
        assert_eq!(stops[0].instance, id);
        assert_eq!(stops[0].process_group, pid);
        assert!(stops[0].graceful, "the first look was a graceful one");
        let OrphanOutcome::Refused { reason } = &stops[0].outcome else {
            panic!("{:?}", stops[0].outcome);
        };
        assert!(reason.contains("no workload cgroup"), "{reason}");
        assert!(control.take_orphan_stops().is_empty());
    }

    /// Nobody may take the reports for a long time (a runtime with no
    /// agent); the oldest go first, so memory stays bounded (#3102).
    #[test]
    fn orphan_reports_keep_only_the_newest() {
        let mut reports = OrphanReports::default();
        for index in 0..MAX_PENDING_ORPHAN_STOPS + 2 {
            reports.report(OrphanStop {
                instance: InstanceId(format!("default__many-{index}")),
                process_group: 1,
                graceful: false,
                outcome: OrphanOutcome::Killed {
                    cgroup: PathBuf::from("/x"),
                },
            });
        }
        assert_eq!(reports.pending.len(), MAX_PENDING_ORPHAN_STOPS);
        assert_eq!(
            reports.pending.front().unwrap().instance,
            InstanceId("default__many-2".into())
        );
    }

    /// The leaf Bun gives each kind of instance is the only cgroup its
    /// launch may be stopped through; anything shallower, deeper or
    /// another instance's is refused (#3086).
    #[test]
    fn only_an_instances_own_leaf_is_its_cgroup() {
        let owns =
            |id: &str, path: &str| instance_owns_cgroup(&InstanceId(id.into()), Path::new(path));
        assert!(owns("default__web-0", "reliaburger/default/web/0"));
        assert!(owns("default__web-g3-1", "reliaburger/default/web/g3-1"));
        assert!(owns("default__web-0__init-2", "reliaburger/default/web/0"));
        assert!(owns(
            "default__web-0__sidecar-log",
            "reliaburger/default/web/0-sidecar-log"
        ));
        assert!(owns(
            "team__executor-ab12-3",
            "reliaburger/team/executor-ab12/3/helper"
        ));
        for (id, path) in [
            ("default__web-0", "reliaburger"),
            ("default__web-0", "reliaburger/default"),
            ("default__web-0", "reliaburger/default/web"),
            ("default__web-0", "reliaburger/default/web/1"),
            ("default__web-0", "reliaburger/default/api/0"),
            ("default__web-0", "reliaburger/other/web/0"),
            ("default__web-0", "elsewhere/default/web/0"),
            ("default__web-0", "reliaburger/default/web/0/task"),
            ("default__web-0", "reliaburger/default/web/0/helper/deeper"),
            ("default__web-0__init-2", "reliaburger/default/web/0/helper"),
            ("default__web-0__sidecar-log", "reliaburger/default/web/0"),
            ("default__web-0__init-x", "reliaburger/default/web/0"),
        ] {
            assert!(!owns(id, path), "{id} owned {path}");
        }
    }

    /// A control over a stand-in cgroup mount, and the mount.
    fn stand_in_control() -> (ProcessControl, tempfile::TempDir, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let mount = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), "/unused".into())
            .with_cgroup_mount(mount.path().to_path_buf());
        (control, root, mount)
    }

    /// The launch record of `id`'s running host workload `pid`, whose
    /// stand-in `/proc/<pid>/cgroup` puts it in `member` (a path under the
    /// cgroup mount, as the kernel writes it), with a spec naming `recorded`
    /// as its cgroup and the gate's report `gate`.
    fn host_workload_in(
        mount: &Path,
        id: &InstanceId,
        pid: u32,
        member: &str,
        recorded: Option<&str>,
        gate: Option<process_owner::GateReport>,
    ) -> OwnerRecord {
        let proc = mount.join("proc").join(pid.to_string());
        std::fs::create_dir_all(&proc).unwrap();
        std::fs::write(proc.join("cgroup"), format!("0::{member}\n")).unwrap();
        let mut spec = spec();
        spec.host_process = true;
        spec.linux.cgroups_path = recorded.map(str::to_owned);
        OwnerRecord {
            schema: 3,
            boot_id: "boot".into(),
            nonce: "0".repeat(32),
            command: spec.process.args.clone(),
            environment: Default::default(),
            phase: OwnerPhase::Running { pid },
            launch: ProcessLaunch {
                instance_id: id.clone(),
                spec,
            },
            gate,
            stdio: None,
        }
    }

    /// The report of a gate that joined the workload's cgroup and handed
    /// over to its command.
    const JOINED: Option<process_owner::GateReport> = Some(process_owner::GateReport::Closed);

    /// #3202: a Bun restart adopts a host app only when its runtime reports
    /// the cgroup its namespace binding names. The process runtime reported
    /// none, so every restart on a rootful cgroup v2 node killed its host
    /// apps and failed once. It reports its own leaf's inode now.
    #[test]
    fn a_host_workload_in_its_own_cgroup_reports_that_cgroups_inode() {
        use std::os::unix::fs::MetadataExt;
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__web-0".into());
        let cgroup = stand_in_cgroup(mount.path(), "reliaburger/default/web/0", 4242);
        let record = host_workload_in(
            mount.path(),
            &id,
            4242,
            "/reliaburger/default/web/0",
            Some("/reliaburger/default/web/0"),
            JOINED,
        );

        let reported = control.workload_cgroup_id(&record).unwrap();

        assert_eq!(reported, Some(std::fs::metadata(cgroup).unwrap().ino()));
    }

    /// The owner records a launch as running before its gate joins the
    /// workload's cgroup, so until the gate reports, `/proc` still shows
    /// the owner's cgroup. That's no identity yet, not an error: an error
    /// made the namespace firewall skip the whole node's sync for a tick.
    /// A gate that failed never joined either. Once the gate reports its
    /// handover, the cgroup's inode is the workload's.
    #[test]
    fn a_host_workload_reports_its_cgroup_only_once_its_gate_has_joined_it() {
        use std::os::unix::fs::MetadataExt;
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__web-0".into());
        let cgroup = stand_in_cgroup(mount.path(), "reliaburger/default/web/0", 4246);
        let owner = "/system.slice/reliaburger.service";
        for gate in [
            None,
            Some(process_owner::GateReport::Unanswered),
            Some(process_owner::GateReport::Failed {
                errno: Some(2),
                reason: "no such file".into(),
            }),
        ] {
            let record = host_workload_in(
                mount.path(),
                &id,
                4246,
                owner,
                Some("/reliaburger/default/web/0"),
                gate.clone(),
            );
            assert_eq!(
                control.workload_cgroup_id(&record).unwrap(),
                None,
                "{gate:?}"
            );
        }

        let joined = host_workload_in(
            mount.path(),
            &id,
            4246,
            "/reliaburger/default/web/0",
            Some("/reliaburger/default/web/0"),
            JOINED,
        );

        assert_eq!(
            control.workload_cgroup_id(&joined).unwrap(),
            Some(std::fs::metadata(cgroup).unwrap().ino())
        );
    }

    /// A launch that isn't running has no workload to place.
    #[test]
    fn a_host_launch_that_is_not_running_reports_none() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__web-0".into());
        stand_in_cgroup(mount.path(), "reliaburger/default/web/0", 4247);
        let mut record = host_workload_in(
            mount.path(),
            &id,
            4247,
            "/reliaburger/default/web/0",
            Some("/reliaburger/default/web/0"),
            JOINED,
        );
        record.phase = OwnerPhase::Prepared;

        assert_eq!(control.workload_cgroup_id(&record).unwrap(), None);
    }

    /// A launch without a cgroup, or one whose recorded path isn't the
    /// instance's own leaf (#3086), has no identity to report, so adoption
    /// refuses its binding rather than trust a shared directory's.
    #[test]
    fn a_host_workload_without_a_cgroup_of_its_own_reports_none() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__web-0".into());
        stand_in_cgroup(mount.path(), "reliaburger/default/web/0", 4243);
        let none = host_workload_in(
            mount.path(),
            &id,
            4243,
            "/reliaburger/default/web/0",
            None,
            JOINED,
        );
        let shared = host_workload_in(
            mount.path(),
            &id,
            4243,
            "/reliaburger/default",
            Some("/reliaburger/default"),
            JOINED,
        );

        assert_eq!(control.workload_cgroup_id(&none).unwrap(), None);
        assert_eq!(control.workload_cgroup_id(&shared).unwrap(), None);
    }

    /// A workload that left its cgroup isn't held by the policy bound to
    /// it, so its old cgroup's identity is not its own. The refusal names
    /// the instance, as adoption's other refusals do.
    #[test]
    fn a_host_workload_outside_its_recorded_cgroup_is_refused() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__web-0".into());
        stand_in_cgroup(mount.path(), "reliaburger/default/web/0", 4244);
        let record = host_workload_in(
            mount.path(),
            &id,
            4244,
            "/reliaburger/default/web/0/elsewhere",
            Some("/reliaburger/default/web/0"),
            JOINED,
        );

        let error = control.workload_cgroup_id(&record).unwrap_err();

        let message = error.to_string();
        assert!(
            message.starts_with("host workload default__web-0 (pid 4244) is not in its cgroup "),
            "{message}"
        );
    }

    /// A workload that's gone can't be placed in any cgroup.
    #[test]
    fn a_host_workload_that_is_gone_is_refused() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__web-0".into());
        stand_in_cgroup(mount.path(), "reliaburger/default/web/0", 4245);
        let record = host_workload_in(
            mount.path(),
            &id,
            4245,
            "/reliaburger/default/web/0",
            Some("/reliaburger/default/web/0"),
            JOINED,
        );
        std::fs::remove_dir_all(mount.path().join("proc").join("4245")).unwrap();

        assert!(control.workload_cgroup_id(&record).is_err());
    }

    /// A workload that exits 7 on SIGTERM, so a test can tell a graceful
    /// stop from a kill. Once its trap is set it creates the file named by
    /// its first argument: a SIGTERM before then takes the default action
    /// and kills the shell, which a slow, loaded host made a flake.
    const GRACEFUL: &str = "trap 'exit 7' TERM; : > \"$1\"; while :; do sleep 0.01; done";

    /// [`orphaned_launch_of`] running [`GRACEFUL`], returned once its trap
    /// is set. `scratch` holds the file that says so.
    async fn graceful_orphaned_launch(
        control: &ProcessControl,
        id: &InstanceId,
        cgroups_path: Option<&str>,
        scratch: &Path,
    ) -> std::process::Child {
        let ready = scratch.join(format!("{}.trapped", id.0));
        let ready_argument = ready.to_str().unwrap();
        let mut workload = orphaned_launch_of(
            control,
            id,
            cgroups_path,
            &["sh", "-c", GRACEFUL, "sh", ready_argument],
        )
        .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !tokio::fs::try_exists(&ready).await.unwrap_or(false) {
            if tokio::time::Instant::now() >= deadline {
                let _ = workload.kill();
                let _ = workload.wait();
                panic!("the workload never set its TERM trap");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        workload
    }

    /// A graceful look gives an orphan its stop signal and time to use it,
    /// as an ordinary stop would; a database run as a host app shuts down
    /// cleanly rather than crashing (#3086).
    #[tokio::test]
    async fn an_orphan_gets_its_stop_signal_and_exits_cleanly() {
        let (control, root, mount) = stand_in_control();
        let id = InstanceId("default__graceful-0".into());
        let workload = graceful_orphaned_launch(
            &control,
            &id,
            Some("/reliaburger/default/graceful/0"),
            root.path(),
        )
        .await;
        let pid = workload.id();
        stand_in_cgroup(mount.path(), "reliaburger/default/graceful/0", pid);
        let reaper = reap(workload);

        let stopped = control.signal(&id, false).await;
        kill_group(pid);
        let ended = reaper.join().unwrap();

        stopped.unwrap();
        assert_eq!(ended.code(), Some(7), "{ended:?}");
    }

    /// A forced kill of an orphan doesn't wait for a grace (#3086).
    #[tokio::test]
    async fn a_forced_kill_of_an_orphan_skips_its_stop_signal() {
        let (control, root, mount) = stand_in_control();
        let id = InstanceId("default__forced-0".into());
        let workload = graceful_orphaned_launch(
            &control,
            &id,
            Some("/reliaburger/default/forced/0"),
            root.path(),
        )
        .await;
        let pid = workload.id();
        stand_in_cgroup(mount.path(), "reliaburger/default/forced/0", pid);
        let reaper = reap(workload);

        let killed = control.signal(&id, true).await;
        kill_group(pid);
        let ended = reaper.join().unwrap();

        killed.unwrap();
        assert_eq!(signal_of(ended), Some(nix::libc::SIGKILL));
    }

    /// A cgroup that never empties (a member that escaped the kill) refuses
    /// after the deadline, and leaves the cgroup thawed, so the operator's
    /// own `kill -TERM -PGID` can still work (#3086).
    #[tokio::test]
    async fn an_orphan_cgroup_that_never_empties_refuses_and_is_left_thawed() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__stuck-0".into());
        let workload = orphaned_launch(&control, &id, Some("/reliaburger/default/stuck/0")).await;
        let pid = workload.id();
        let cgroup = stand_in_cgroup(mount.path(), "reliaburger/default/stuck/0", pid);
        std::fs::write(cgroup.join("cgroup.events"), "populated 1\nfrozen 1\n").unwrap();
        let reaper = reap(workload);

        let killed = control.signal(&id, true).await;
        kill_group(pid);
        reaper.join().unwrap();

        let error = killed.unwrap_err().to_string();
        assert!(error.contains("owner died"), "{error}");
        assert_eq!(
            std::fs::read_to_string(cgroup.join("cgroup.freeze"))
                .unwrap()
                .trim(),
            "0"
        );
        assert!(matches!(
            control.load(&id).unwrap().phase,
            OwnerPhase::Running { .. }
        ));
    }

    /// The freezer works asynchronously: until `cgroup.events` says
    /// `frozen 1`, a member can still exit and its PID go to someone else
    /// between the listing and the signal. A cgroup that never says so gets
    /// no signal from a PID list at all, graceful or fallback (#3094's
    /// review, R2-1); only `cgroup.kill`, which needs no list, may stop it.
    #[tokio::test]
    async fn a_cgroup_that_never_reports_frozen_gets_no_member_signal() {
        let (control, root, mount) = stand_in_control();
        let id = InstanceId("default__thawed-0".into());
        let mut workload = graceful_orphaned_launch(
            &control,
            &id,
            Some("/reliaburger/default/thawed/0"),
            root.path(),
        )
        .await;
        let pid = workload.id();
        let cgroup = stand_in_cgroup(mount.path(), "reliaburger/default/thawed/0", pid);
        std::fs::write(cgroup.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();

        let stopped = control.signal(&id, false).await;
        let alive = still_running(&mut workload);
        let _ = workload.kill();
        let _ = workload.wait();

        assert!(stopped.is_err(), "the launch retired");
        assert!(alive, "a member was signalled from an unfrozen listing");
    }

    /// Only the instance's own leaf is ever killed. A record naming the
    /// hierarchy's root, a namespace, another instance's leaf or a cgroup
    /// outside Reliaburger's would make `cgroup.kill` stop far more than one
    /// workload, so such a launch refuses and nothing is signalled (#3086).
    #[tokio::test]
    async fn a_cgroup_that_is_not_the_instances_own_leaf_is_never_killed() {
        let (control, _root, mount) = stand_in_control();
        for (n, path) in [
            "/reliaburger",
            "/reliaburger/default",
            "/reliaburger/default/wide",
            "/reliaburger/default/other/0",
            "/reliaburger/other/wide/0",
            "/elsewhere/default/wide/0",
        ]
        .into_iter()
        .enumerate()
        {
            let id = InstanceId(format!("default__wide-{n}"));
            let mut workload = orphaned_launch(&control, &id, Some(path)).await;
            let pid = workload.id();
            stand_in_cgroup(mount.path(), path.trim_start_matches('/'), pid);

            let killed = control.signal(&id, true).await;
            let alive = still_running(&mut workload);
            let _ = workload.kill();
            let _ = workload.wait();

            assert!(killed.is_err(), "{path}: the launch retired");
            assert!(alive, "{path}: the workload was killed");
        }
    }

    /// The workload exited unobserved and the kernel gave its PID to a
    /// stranger that leads a group of its own, in another cgroup. The
    /// instance's cgroup is empty, so the launch retires, and the stranger
    /// is left alone (#3086). It used to read as the workload, and Bun
    /// refused to start again.
    #[tokio::test]
    async fn an_empty_cgroup_whose_leader_pid_is_a_strangers_retires() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__recycled-0".into());
        let mut stranger =
            orphaned_launch(&control, &id, Some("/reliaburger/default/recycled/0")).await;
        let pid = stranger.id();
        let cgroup = stand_in_cgroup(mount.path(), "reliaburger/default/recycled/0", pid);
        std::fs::write(cgroup.join("cgroup.procs"), "").unwrap();
        stand_in_proc(mount.path(), pid, "/user.slice/stranger");

        let status = control.status(&id).await;
        let alive = still_running(&mut stranger);
        let _ = stranger.kill();
        let _ = stranger.wait();

        assert!(matches!(
            status.unwrap().phase,
            OwnerPhase::Retired { exit_code: None }
        ));
        assert!(alive, "the stranger was signalled");
    }

    /// An empty cgroup whose group leader still says it's in that cgroup
    /// proves nothing: the launch still refuses (#3086).
    #[tokio::test]
    async fn an_empty_cgroup_whose_leader_is_still_in_it_refuses() {
        let (control, _root, mount) = stand_in_control();
        let id = InstanceId("default__inside-0".into());
        let mut workload =
            orphaned_launch(&control, &id, Some("/reliaburger/default/inside/0")).await;
        let pid = workload.id();
        let cgroup = stand_in_cgroup(mount.path(), "reliaburger/default/inside/0", pid);
        std::fs::write(cgroup.join("cgroup.procs"), "").unwrap();
        stand_in_proc(mount.path(), pid, "/reliaburger/default/inside/0");

        let killed = control.signal(&id, true).await;
        let alive = still_running(&mut workload);
        let _ = workload.kill();
        let _ = workload.wait();

        assert!(killed.is_err(), "the launch retired");
        assert!(alive);
    }

    /// A live owner that hangs up on its first clients without answering, the
    /// way the real one drops a client slower than its read timeout.
    struct ImpatientOwner {
        _lock: FileLock,
        socket_directory: PathBuf,
    }

    impl ImpatientOwner {
        async fn start(control: &ProcessControl, id: &InstanceId, dropped: usize) -> Self {
            Self::serving(control, id, dropped, false, |connection, pid| {
                let mut line = String::new();
                std::io::BufReader::new(&*connection)
                    .read_line(&mut line)
                    .unwrap();
                let response = serde_json::json!({"phase": {"state": "running", "pid": pid}});
                writeln!(connection, "{response}").unwrap();
            })
            .await
        }

        /// An owner that drops its first `dropped` connections, each once
        /// its request has arrived when `unread` (so the client may hear a
        /// reset, not a broken pipe), and answers the rest with `answer`.
        async fn serving(
            control: &ProcessControl,
            id: &InstanceId,
            dropped: usize,
            unread: bool,
            answer: impl Fn(&mut std::os::unix::net::UnixStream, u32) + Send + 'static,
        ) -> Self {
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
                        if unread {
                            use std::os::fd::AsRawFd;
                            let mut byte = [0_u8; 1];
                            // Blocks until the request is there, and leaves it.
                            let _ = nix::sys::socket::recv(
                                connection.as_raw_fd(),
                                &mut byte,
                                nix::sys::socket::MsgFlags::MSG_PEEK,
                            );
                        }
                        continue;
                    }
                    answer(&mut connection, pid);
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

    /// The owner's answer to a streaming exec: the command started, and
    /// exited 0. Reading the request with a plain read drops the stdio sent
    /// beside it, so the session's output ends.
    fn answer_attach(connection: &mut std::os::unix::net::UnixStream, _pid: u32) {
        let mut line = String::new();
        std::io::BufReader::new(&*connection)
            .read_line(&mut line)
            .unwrap();
        assert!(line.contains("\"action\":\"attach\""), "{line}");
        connection
            .write_all(b"{\"started\":true}\n{\"exit_code\":0}\n")
            .unwrap();
    }

    fn attach_request() -> super::super::exec_stream::AttachRequest {
        super::super::exec_stream::AttachRequest {
            command: vec!["true".into()],
            terminal: None,
            stdin: false,
        }
    }

    /// #3401: a live owner hangs up on a client whose request hasn't
    /// arrived within its read timeout, and a starved Bun's streaming exec
    /// then failed with "Broken pipe", or with "Connection reset by peer"
    /// when the request landed just as the owner hung up. The owner never
    /// read it, so no command started: the attach sends it again, with
    /// fresh stdio. Linux only: macOS reports the unread hang-up as an end
    /// of file, which can't be told from an owner that died after starting
    /// the command.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn attach_request_is_sent_again_when_the_owner_drops_it_unread() {
        use super::super::exec_stream::{ExecEvent, ExecExit};
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__impatient-attach-0".into());
        let _owner = ImpatientOwner::serving(&control, &id, 3, true, answer_attach).await;
        let mut session = control
            .attach(&id, &["true".into()], &attach_request())
            .await
            .unwrap();
        let last = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match session.events.recv().await {
                    Some(ExecEvent::Output { .. }) => {}
                    last => return last,
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(0)))));
    }

    /// An attach to an owner that drops every request unread fails, soon,
    /// instead of asking forever.
    #[tokio::test(flavor = "multi_thread")]
    async fn attach_gives_up_on_an_owner_that_drops_every_request() {
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__silent-attach-0".into());
        let _owner = ImpatientOwner::serving(&control, &id, usize::MAX, true, answer_attach).await;
        let started = Instant::now();
        let Err(error) = control
            .attach(&id, &["true".into()], &attach_request())
            .await
        else {
            panic!("an owner that never reads must fail the attach");
        };
        #[cfg(target_os = "linux")]
        assert!(dropped_connection(&error), "{error:?}");
        #[cfg(not(target_os = "linux"))]
        let _ = error;
        assert!(
            started.elapsed() < OWNER_ATTACH_TIMEOUT,
            "{:?}",
            started.elapsed()
        );
    }

    /// An attach with less than one send's reserve left before its
    /// deadline starts no attempt: a send it couldn't finish in time could
    /// deliver the request after the caller heard the attach failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_attach_without_time_for_a_send_starts_no_attempt() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__late-attach-0".into());
        let answered = Arc::new(AtomicUsize::new(0));
        let counted = answered.clone();
        let _owner = ImpatientOwner::serving(&control, &id, 0, false, move |connection, pid| {
            counted.fetch_add(1, Ordering::SeqCst);
            answer_attach(connection, pid);
        })
        .await;
        let deadline = tokio::time::Instant::now() + ATTACH_SEND_RESERVE / 2;
        let Err(error) = control
            .attach_by(&id, &["true".into()], &attach_request(), deadline)
            .await
        else {
            panic!("an attach with no time for a send must fail");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            answered.load(Ordering::SeqCst),
            0,
            "the owner got a request"
        );
    }

    /// The review's case for #3401: an owner drops every request unread
    /// until just before the deadline. The attach stops asking while one
    /// send still fits, so no request reaches the owner after the deadline,
    /// and the caller hears the failure before it.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_attach_stops_asking_in_time_for_its_last_send() {
        use std::sync::{Arc, Mutex};
        let root = tempfile::tempdir().unwrap();
        let control = ProcessControl::new(root.path().join("owners"), PathBuf::from("/bin/false"));
        let id = InstanceId("default__dropping-attach-0".into());
        let window = Duration::from_millis(300);
        // Set once the owner is up: preparing it on a cold run can take
        // longer than the whole window.
        let timing: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let answers_from = timing.clone();
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let seen = arrivals.clone();
        let _owner = ImpatientOwner::serving(&control, &id, 0, false, move |connection, pid| {
            use std::os::fd::AsRawFd;
            let mut byte = [0_u8; 1];
            // Wait for the request, leaving it unread.
            let _ = nix::sys::socket::recv(
                connection.as_raw_fd(),
                &mut byte,
                nix::sys::socket::MsgFlags::MSG_PEEK,
            );
            seen.lock().unwrap().push(Instant::now());
            let answers_from = answers_from.lock().unwrap().unwrap_or_else(Instant::now);
            if Instant::now() < answers_from {
                // Hold it a while, as a busy owner does, then hang up unread.
                std::thread::sleep(Duration::from_millis(150));
                return;
            }
            answer_attach(connection, pid);
        })
        .await;
        let started = Instant::now();
        let deadline_std = started + ATTACH_SEND_RESERVE + window;
        *timing.lock().unwrap() = Some(deadline_std - Duration::from_millis(50));
        let deadline = tokio::time::Instant::from_std(deadline_std);
        let result = control
            .attach_by(&id, &["true".into()], &attach_request(), deadline)
            .await;
        let returned = Instant::now();
        assert!(
            result.is_err(),
            "the owner answered only after the attach stopped asking"
        );
        assert!(
            returned <= deadline_std,
            "returned {:?} late",
            returned - deadline_std
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        let arrivals = arrivals.lock().unwrap().clone();
        assert!(!arrivals.is_empty());
        for arrival in &arrivals {
            assert!(
                *arrival <= deadline_std,
                "a request arrived {:?} after the deadline",
                arrival.saturating_duration_since(deadline_std)
            );
        }
    }

    /// A send that starts later than its latest start, as one queued behind
    /// a busy blocking pool would, never connects.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_attach_send_past_its_latest_start_never_reaches_the_owner() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("owner.sock");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        // The stdio registers Bun's ends with the runtime, as attach's does.
        let (_local, child) = super::super::exec_stream::command_stdio(&attach_request()).unwrap();
        let latest_start = Instant::now() - Duration::from_millis(1);
        let sent = tokio::task::spawn_blocking(move || {
            send_attach_request(&path, "attach\n", child, latest_start).map(drop)
        })
        .await
        .unwrap();
        let Err(error) = sent else {
            panic!("a send past its latest start must not go");
        };
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
        let accepted = listener.accept();
        assert!(
            matches!(&accepted, Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "the owner got a connection: {accepted:?}"
        );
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
        // The socket's directory is in /tmp, not in `root`: remove it, or
        // every run leaves one there (#3039).
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _socket_directory = RemoveOnDrop(socket.parent().unwrap().to_path_buf());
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
