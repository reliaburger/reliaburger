//! OCI integration of generation-bound command and resource ownership.

#[path = "owned_rootless.rs"]
mod rootless;

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::grill::oci::RuncRunFailure;

use super::*;
use crate::grill::capture::{
    CaptureReader, FOLLOW_POLL, SourceWatch, UNKNOWN_SOURCE_LIMIT, follow_capture,
};
use crate::grill::command::{
    ClaimedCommandExecutor, CommandOutput, CommandState, DirectCommandExecutor,
    RuntimeCommandExecutor,
};
use crate::grill::runc_intent::{
    IntentConfiguration, IntentGeneration, IntentJournal, IntentPhase, RuntimeRole,
};
use crate::ketchup::types::{CapturedLine, LogStream};

/// Shared exclusive claims and the executable that starts independent owners.
#[derive(Clone)]
pub(super) struct Ownership {
    executable: PathBuf,
    contexts: Arc<Mutex<HashMap<InstanceId, ClaimedCommandExecutor>>>,
    /// Launchers seen running, so a pid read needn't queue for the
    /// instance's lifecycle lock behind slow state reads (#358).
    launchers: Arc<Mutex<HashMap<InstanceId, BoundLauncher>>>,
    inventory_reader: crate::grill::inventory::InventoryReader,
}

impl Ownership {
    pub(super) fn new(executable: PathBuf) -> Self {
        Self {
            executable,
            contexts: Arc::new(Mutex::new(HashMap::new())),
            launchers: Arc::new(Mutex::new(HashMap::new())),
            inventory_reader: Default::default(),
        }
    }
}

/// The launcher one generation bound, as last seen running. A generation
/// binds its launcher once, so the pid never changes while that process
/// lives; the start time tells it apart from a later process that reuses
/// the number.
#[derive(Debug, Clone)]
struct BoundLauncher {
    generation: IntentGeneration,
    pid: u32,
    started_at: u64,
}

/// The longest one ask of the launcher's state can take. `role_state`
/// checks every role, one owner request each for the launcher and a
/// rootless network helper, then reads the launcher once more, and each
/// request has a 2 s deadline.
const LAUNCHER_ASK_WORST: Duration =
    crate::grill::process_control::OWNER_REQUEST_TIMEOUT.saturating_mul(3);

/// How long a stop or kill keeps asking a busy launcher owner for the
/// launcher's state before it signals or seals (#2328). The agent waits
/// `stop_confirmation` for the whole request. The patience is what's left
/// after the last ask, which can overrun the patience by one worst-case ask,
/// and a `runc kill` (one short command), so a stall can't push a stop past
/// the agent's wait. With the default 10 s nothing is left, and the read
/// asks once, as before; a longer configured timeout buys patience. A late
/// answer here fails the stop without consuming the claim, and the caller
/// can stop it again.
fn launcher_read_patience(stop_confirmation: Duration) -> Duration {
    stop_confirmation
        .saturating_sub(LAUNCHER_ASK_WORST)
        .saturating_sub(crate::grill::command::COMMAND_TIMEOUT)
}

fn failure(instance: &InstanceId, error: impl std::fmt::Display) -> GrillError {
    GrillError::StateUnavailable {
        instance: instance.clone(),
        reason: error.to_string(),
    }
}

/// Read Bun's lease book again once a leased container's launcher runs,
/// and end the launcher's lease now if the book no longer grants it
/// (#3352, review of #3358). The start read its lease from the book first;
/// a failover's revoke that cleared the book in between found the launcher
/// not yet running, and so reached no owner. Reading again after the start
/// catches it: the launcher's owner kills the container, and the start
/// fails, saying why. A placement poll that left the replica out for one
/// pass, with its lease still in the book, ends nothing (#3359).
async fn confirm_writer_lease(
    instance: &InstanceId,
    context: &ClaimedCommandExecutor,
) -> io::Result<()> {
    let Err(refusal) = crate::grill::process_control::confirm_book_lease(instance) else {
        return Ok(());
    };
    context
        .role_writer_lease(RuntimeRole::Launcher, None)
        .await?;
    Err(io::Error::other(format!(
        "its writer lease ended as it started, so its owner stopped it: {refusal}"
    )))
}

/// Read what the launcher (`runc run`) wrote to stderr, or nothing if it kept no log.
async fn launcher_stderr(context: &ClaimedCommandExecutor) -> io::Result<String> {
    let Some(stem) = context.role_log_stem(RuntimeRole::Launcher).await? else {
        return Ok(String::new());
    };
    let path = stem.with_extension("stderr");
    let read = tokio::task::spawn_blocking(move || crate::grill::capture::read_retained(&path))
        .await
        .map_err(io::Error::other)?;
    match read {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

/// How long a launch waits to open its host paths. A source on an NFS or
/// autofs server that doesn't answer fails the start instead of holding it.
const STAGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Stage `sources`, the approved host paths a bundle mounts, off the
/// runtime ([`crate::grill::host_mounts`]). Rootless runc can't mount, so
/// there each source is only checked again, and runc mounts it by name.
/// The outer error is the launch's own (the check didn't answer); the inner
/// one fails the start.
async fn stage_host_paths(
    rootless: bool,
    bundle: PathBuf,
    sources: Vec<PathBuf>,
) -> io::Result<Result<crate::grill::host_mounts::StagedSources, crate::grill::host_mounts::PinError>>
{
    use crate::grill::host_mounts::{StagedSources, bind_descriptor, check_sources, stage_bundle};
    if sources.is_empty() {
        return Ok(Ok(StagedSources::default()));
    }
    let stage = tokio::task::spawn_blocking(move || {
        if rootless {
            check_sources(&sources).map(|()| StagedSources::default())
        } else {
            stage_bundle(&bundle, &sources, bind_descriptor)
        }
    });
    tokio::time::timeout(STAGE_TIMEOUT, stage)
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "opening the host paths didn't answer within 10 s; a source on NFS or \
                 autofs may not be responding",
            )
        })?
        .map_err(io::Error::other)
}

impl RuncGrill {
    /// Retain the original rootful address before a publisher exposes it.
    pub(super) async fn owned_retain_network_reference(
        &self,
        instance: &InstanceId,
    ) -> Result<super::super::runc_intent::NetworkReference, GrillError> {
        self.owned_operation(instance, |runtime, id, context| async move {
            let index = runtime
                .network_leases
                .lookup(&id, runtime.node_index)
                .await?
                .ok_or_else(|| io::Error::other("runtime network reservation is absent"))?;
            context.retain_network(index).await?;
            match context.intent().await?.network_reference {
                Some(super::super::runc_intent::NetworkReferenceState::Held(reference)) => {
                    Ok(reference)
                }
                _ => Err(io::Error::other(
                    "runtime network reference was not retained",
                )),
            }
        })
        .await
    }

    /// Read a retained reference without inferring withdrawal from runtime exit.
    pub(super) async fn owned_network_reference(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<super::super::runc_intent::NetworkReference>, GrillError> {
        self.owned_operation(instance, |_runtime, _id, context| async move {
            Ok(match context.intent().await?.network_reference {
                Some(super::super::runc_intent::NetworkReferenceState::Held(reference)) => {
                    Some(reference)
                }
                _ => None,
            })
        })
        .await
    }

    /// Release only the matching original reference after discovery withdrawal.
    pub(super) async fn owned_release_network_reference(
        &self,
        reference: &super::super::runc_intent::NetworkReference,
    ) -> Result<(), GrillError> {
        let original = reference.clone();
        self.owned_operation(&reference.instance_id, |runtime, id, context| async move {
            context.release_network(original).await?;
            if context.intent().await?.phase == IntentPhase::Retiring {
                runtime.owned_cleanup(&id, &context).await?;
            }
            Ok(())
        })
        .await
    }

    fn ownership(&self) -> io::Result<&Ownership> {
        Ok(&self.ownership)
    }

    fn intent_configuration(&self) -> io::Result<IntentConfiguration> {
        Ok(IntentConfiguration {
            bundle_directory: self.bundle_base.clone(),
            state_directory: self.state_dir.clone(),
            image_directory: std::path::absolute(self.image_store.storage_directory())?,
            runc_program: self.runc_program.clone(),
            rootless: self.rootless,
            node_index: self.node_index,
            dns_nameserver: self.dns_nameserver,
        })
    }

    fn intent_journal(&self) -> io::Result<IntentJournal> {
        Ok(IntentJournal::new(
            self.bundle_base.join(".intents"),
            self.intent_configuration()?,
        ))
    }

    async fn owned_context(
        &self,
        instance: &InstanceId,
        expected: Option<IntentGeneration>,
    ) -> io::Result<ClaimedCommandExecutor> {
        let ownership = self.ownership()?;
        let cached = ownership.contexts.lock().await.get(instance).cloned();
        if let Some(context) = cached {
            if let Ok(record) = context.intent().await {
                if Some(record.generation) != expected
                    || record.configuration != self.intent_configuration()?
                {
                    return Err(io::Error::other(
                        "runtime generation or configuration changed",
                    ));
                }
                return Ok(context);
            }
            ownership.contexts.lock().await.remove(instance);
        }
        let claim = self.intent_journal()?.claim(instance, expected).await?;
        let retired = claim
            .record()
            .is_some_and(|record| matches!(record.phase, IntentPhase::Retired { .. }));
        let context =
            ClaimedCommandExecutor::new(claim.supervise_commands(ownership.executable.clone())?);
        if !retired {
            ownership
                .contexts
                .lock()
                .await
                .insert(instance.clone(), context.clone());
        }
        Ok(context)
    }

    async fn owned_operation<T, F, Fut>(
        &self,
        instance: &InstanceId,
        operation: F,
    ) -> Result<T, GrillError>
    where
        T: Send + 'static,
        F: FnOnce(Self, InstanceId, ClaimedCommandExecutor) -> Fut + Send + 'static,
        Fut: Future<Output = io::Result<T>> + Send,
    {
        let expected = self
            .intent_journal()
            .map_err(|error| failure(instance, error))?
            .observe(instance)
            .await
            .map_err(|error| failure(instance, error))?;
        if expected.is_none() {
            return Err(GrillError::NotFound {
                instance: instance.clone(),
            });
        }
        let runtime = self.clone();
        let id = instance.clone();
        tokio::spawn(async move {
            let _lifecycle = runtime.lock_lifecycle(&id).await;
            let context = runtime.owned_context(&id, expected).await?;
            operation(runtime, id, context).await
        })
        .await
        .map_err(|error| failure(instance, error))?
        .map_err(|error| failure(instance, error))
    }

    /// Publish original intent and retain preparation through caller cancellation.
    pub(super) async fn owned_create(
        &self,
        instance: &InstanceId,
        spec: &OciSpec,
    ) -> Result<(), GrillError> {
        tokio::fs::create_dir_all(&self.bundle_base)
            .await
            .map_err(|error| failure(instance, error))?;
        let expected = self
            .intent_journal()
            .map_err(|error| failure(instance, error))?
            .observe(instance)
            .await
            .map_err(|error| failure(instance, error))?;
        let runtime = self.clone();
        let id = instance.clone();
        let spec = spec.clone();
        tokio::spawn(async move {
            let _lifecycle = runtime.lock_lifecycle(&id).await;
            let ownership = runtime.ownership()?;
            if ownership.contexts.lock().await.contains_key(&id) {
                return Err(io::Error::other("runtime generation still owns resources"));
            }
            let claim = runtime.intent_journal()?.claim(&id, expected).await?;
            let mut paths = vec![runtime.state_dir.join(&id.0)];
            let veth = (!runtime.rootless).then(|| netns::host_veth_name(&id));
            if !runtime.rootless {
                paths.push(netns::namespace_path(&id));
            }
            refuse_existing_resources(
                &DirectCommandExecutor,
                &paths,
                veth.as_deref(),
                "unretired OCI or network resources already exist",
            )
            .await?;
            let claim = claim.publish(&spec).await?;
            let context = ClaimedCommandExecutor::new(
                claim.supervise_commands(ownership.executable.clone())?,
            );
            ownership
                .contexts
                .lock()
                .await
                .insert(id.clone(), context.clone());
            let result = async {
                // A sidecar joins its parent's namespace and address, so it
                // reserves none of its own (#1120).
                let index = if runtime.rootless || spec.joined_network().is_some() {
                    None
                } else {
                    Some(
                        runtime
                            .network_leases
                            .reserve(&id, runtime.node_index)
                            .await?,
                    )
                };
                let image_stop_signal = runtime
                    .prepare_with_commands(&id, &spec, index, &context)
                    .await
                    .map_err(io::Error::other)?;
                // Before the start, so no stop can come first (#1309).
                if let Some(signal) = image_stop_signal {
                    context.record_image_stop_signal(signal).await?;
                }
                if runtime.rootless {
                    runtime.owned_prepare_rootless(&id, &context).await?;
                }
                Ok(())
            }
            .await;
            if result.is_err() {
                runtime.owned_cleanup_recovering(&id).await?;
            }
            result
        })
        .await
        .map_err(|error| failure(instance, error))?
        .map_err(|error| failure(instance, error))
    }

    /// The runc program and its arguments, with this runtime's state root.
    fn runc_invocation<'a>(&'a self, arguments: &[&'a str]) -> io::Result<(&'a str, Vec<&'a str>)> {
        let program = self
            .runc_program
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF-8 runc executable"))?;
        let state = self
            .state_dir
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF-8 runc state directory"))?;
        let mut full = vec!["--root", state];
        full.extend_from_slice(arguments);
        Ok((program, full))
    }

    async fn owned_runc_command(
        &self,
        context: &ClaimedCommandExecutor,
        arguments: &[&str],
    ) -> io::Result<CommandOutput> {
        let (program, full) = self.runc_invocation(arguments)?;
        context.output(program, &full).await
    }

    /// A runc command that only reads, such as `runc state`: no durable
    /// command record (#2628).
    async fn owned_runc_query(
        &self,
        context: &ClaimedCommandExecutor,
        arguments: &[&str],
    ) -> io::Result<CommandOutput> {
        let (program, full) = self.runc_invocation(arguments)?;
        context.query(program, &full).await
    }

    async fn owned_running_pid(
        &self,
        id: &InstanceId,
        context: &ClaimedCommandExecutor,
    ) -> io::Result<Option<u32>> {
        let output = self.owned_runc_query(context, &["state", &id.0]).await?;
        if output.exit_code != Some(0) {
            return Ok(None);
        }
        let state: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        if state["id"].as_str() != Some(&id.0) {
            return Err(io::Error::other(
                "runc returned a different instance identity",
            ));
        }
        if state["status"].as_str() != Some("running") {
            return Ok(None);
        }
        let pid = state["pid"]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| io::Error::other("running OCI state omitted its process identity"))?;
        Ok(Some(pid))
    }

    /// Bind and activate the launcher, retaining ownership through startup inspection.
    ///
    /// A launcher that exits non-zero because runc init was OOM-killed in
    /// the container's cgroup fails the start with a reason that names the
    /// memory limit and the floor (#1959), instead of a bare exit. One that
    /// exits with runc's own error fails it too, with runc's reason: a
    /// program runc can't execute is a [`GrillError::LaunchRefused`]
    /// (#2689).
    pub(super) async fn owned_start(&self, instance: &InstanceId) -> Result<(), GrillError> {
        let failure = self
            .owned_operation(instance, |runtime, id, context| async move {
                let intent = context.intent().await?;
                let memory_limit = intent
                    .spec
                    .linux
                    .resources
                    .as_ref()
                    .and_then(|resources| resources.memory.as_ref())
                    .and_then(|memory| u64::try_from(memory.limit).ok());
                if intent.from_previous_boot().await? {
                    return Err(io::Error::other(
                        "runtime generation belongs to a previous kernel boot",
                    ));
                }
                if intent.phase != IntentPhase::Owned || intent.roles.launcher.is_some() {
                    return Err(io::Error::other(
                        "runtime launcher is already bound or admission is sealed",
                    ));
                }
                let args = vec![
                    "--root".into(),
                    runtime
                        .state_dir
                        .to_str()
                        .ok_or_else(|| io::Error::other("non-UTF-8 runc state directory"))?
                        .into(),
                    "run".into(),
                    "--bundle".into(),
                    runtime
                        .bundle_base
                        .join(&id.0)
                        .to_str()
                        .ok_or_else(|| io::Error::other("non-UTF-8 bundle directory"))?
                        .into(),
                    id.0.clone(),
                ];
                let bundle = runtime.bundle_base.join(&id.0);
                let sources = intent.spec.host_path_sources.clone();
                // A workload under a writer lease (#2114) starts only with
                // a lease from this Bun's book, which its owner enforces.
                // The owner's own child is `runc run`, not the container,
                // so it's told the container's cgroup: if the owner dies,
                // that cgroup is emptied (#3269). A container with no cgroup
                // of Reliaburger's (a rootless one) would have no such fence,
                // so it doesn't start under a lease at all (#3284).
                let writer_lease = if intent.spec.writer_lease {
                    let cgroup = intent
                        .spec
                        .linux
                        .host_cgroup_path()
                        .filter(|path| path.starts_with("/sys/fs/cgroup/reliaburger"))
                        .ok_or_else(|| {
                            // #3284.
                            io::Error::other(
                                "an app with a standby needs a container cgroup its writer \
                                 lease can kill if the workload owner dies, and this node gives \
                                 it none (a rootless node has no such fence)",
                            )
                        })?;
                    Some(crate::moves::writer_lease::LeasedStart {
                        lease: crate::grill::process_control::book_lease(&id)?,
                        cgroup: Some(cgroup),
                    })
                } else {
                    None
                };
                let fence = writer_lease.as_ref().and_then(|start| start.cgroup.clone());
                let result = async {
                    // runc mounts by name, so each host path reaches it as a
                    // staging point bound to what the node opened and
                    // approved, held until runc has mounted it (#2644).
                    let _staged = match stage_host_paths(runtime.rootless, bundle, sources).await? {
                        Ok(staged) => staged,
                        Err(error) => {
                            return Ok(Some(RuncRunFailure::Failed(error.to_string())));
                        }
                    };
                    context
                        .start_role_leased(
                            RuntimeRole::Launcher,
                            &runtime.runc_program,
                            &args,
                            &BTreeMap::new(),
                            writer_lease,
                        )
                        .await?;
                    if intent.spec.writer_lease {
                        confirm_writer_lease(&id, &context).await?;
                    }
                    if runtime.rootless {
                        runtime.owned_open_rootless_gate(&context).await?;
                    }
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                    loop {
                        if runtime.owned_running_pid(&id, &context).await?.is_some() {
                            // The guardian's fence must work before the
                            // container runs on under it (#3269).
                            if let Some(cgroup) = &fence
                                && !cgroup.join("cgroup.kill").exists()
                            {
                                return Ok(Some(RuncRunFailure::Failed(format!(
                                    "{} has no cgroup.kill: the writer lease needs cgroup v2 \
                                     on Linux 5.14 or later to fence its container",
                                    cgroup.display()
                                ))));
                            }
                            return Ok(None);
                        }
                        if let Some(CommandState::Retired { exit_code }) =
                            context.role_state(RuntimeRole::Launcher).await?
                        {
                            if exit_code == Some(0) {
                                return Ok(None);
                            }
                            let stderr = launcher_stderr(&context).await?;
                            if let Some(reason) =
                                crate::grill::oci::explain_runc_init_oom(&stderr, memory_limit)
                            {
                                return Ok(Some(RuncRunFailure::Failed(reason)));
                            }
                            // A workload that ran and exited on its own is
                            // the supervisor's to handle; runc failing to
                            // run it at all is a failed start (#2689).
                            return Ok(crate::grill::oci::runc_run_failure(&stderr));
                        }
                        if tokio::time::Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "runc startup timed out",
                            ));
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                .await;
                if !matches!(result, Ok(None)) {
                    runtime.owned_cleanup_recovering(&id).await?;
                }
                result
            })
            .await?;
        match failure {
            Some(RuncRunFailure::Refused(problem)) => Err(GrillError::LaunchRefused {
                instance: instance.clone(),
                problem,
            }),
            Some(RuncRunFailure::Failed(reason)) => Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason,
            }),
            None => Ok(()),
        }
    }

    async fn owned_cleanup_recovering(&self, id: &InstanceId) -> io::Result<()> {
        let expected = self.intent_journal()?.observe(id).await?;
        let context = self.owned_context(id, expected).await?;
        self.owned_cleanup(id, &context).await
    }

    async fn owned_cleanup(
        &self,
        id: &InstanceId,
        context: &ClaimedCommandExecutor,
    ) -> io::Result<()> {
        self.owned_cleanup_after(id, context, None).await
    }

    /// [`owned_cleanup`](Self::owned_cleanup) for a caller that has just
    /// read the launcher's state and passes it in `launcher`, so a stalled
    /// owner isn't asked twice (#2328). `None` reads it here.
    async fn owned_cleanup_after(
        &self,
        id: &InstanceId,
        context: &ClaimedCommandExecutor,
        launcher: Option<Option<CommandState>>,
    ) -> io::Result<()> {
        self.forget_launcher(id).await;
        let record = context.intent().await?;
        if matches!(record.phase, IntentPhase::Retired { .. }) {
            return Ok(());
        }
        let previous_boot = record.from_previous_boot().await?;
        if previous_boot {
            // Old PIDs and namespace names are not authority over new kernel
            // objects. Refuse conflicts before running any cleanup command.
            let cgroup = record
                .spec
                .linux
                .host_cgroup_path()
                .unwrap_or_else(|| Path::new("/sys/fs/cgroup").join(&id.0));
            let veth = (!self.rootless).then(|| netns::host_veth_name(id));
            refuse_existing_resources(
                &DirectCommandExecutor,
                &[cgroup, netns::namespace_path(id)],
                veth.as_deref(),
                "prior-boot runtime has conflicting current kernel resources",
            )
            .await?;
        }
        let launcher = match launcher {
            Some(state) => state,
            None => {
                context
                    .role_state_patiently(
                        RuntimeRole::Launcher,
                        launcher_read_patience(self.stop_confirmation),
                    )
                    .await?
            }
        };
        let exit_code = match launcher {
            Some(CommandState::Retired { exit_code }) => exit_code,
            _ => None,
        };
        let cleanup = context.seal(Duration::from_secs(15)).await?;
        if record.spec.reusable_executor {
            let helper = record
                .spec
                .linux
                .host_cgroup_path()
                .ok_or_else(|| io::Error::other("invalid reusable helper cgroup"))?;
            if helper.file_name().and_then(|name| name.to_str()) != Some("helper") {
                return Err(io::Error::other(
                    "reusable executor does not own the expected helper leaf",
                ));
            }
            let task = helper
                .parent()
                .ok_or_else(|| io::Error::other("missing executor cgroup branch"))?
                .join("task");
            if tokio::fs::try_exists(&task).await? {
                if previous_boot {
                    return Err(io::Error::other(
                        "prior-boot executor has a conflicting task cgroup",
                    ));
                }
                // The original launch is sealed and its entire descendant tree
                // reaped. Retain intent until the independently limited sibling
                // is empty; recovery must never clear this obligation early.
                let group = task.clone();
                tokio::task::spawn_blocking(move || {
                    let method = crate::grill::kernel::executor_support().group_kill;
                    crate::grill::kernel::kill_group(&group, method)
                })
                .await
                .map_err(io::Error::other)?
                .map_err(|error| {
                    io::Error::other(format!("reusable task cgroup has not retired: {error}"))
                })?;
                tokio::fs::remove_dir(&task).await?;
            }
        }
        let state = self.state_dir.join(&id.0);
        if tokio::fs::try_exists(&state).await? {
            if previous_boot {
                // Under the exclusive original claim, remove only stale private
                // metadata. Never feed prior-boot PIDs to `runc delete --force`.
                tokio::fs::remove_dir_all(&state).await?;
                let parent = self.state_dir.clone();
                tokio::task::spawn_blocking(move || std::fs::File::open(parent)?.sync_all())
                    .await
                    .map_err(io::Error::other)??;
            } else {
                self.owned_runc_command(&cleanup, &["delete", "--force", &id.0])
                    .await?;
            }
            if tokio::fs::try_exists(&state).await? {
                return Err(io::Error::other("runc deletion left OCI state"));
            }
        }
        let bundle = self.bundle_base.join(&id.0);
        if !self.rootless {
            super::super::rootfs::unmount_bundle(bundle.clone())
                .await
                .map_err(io::Error::other)?;
        }
        if self.rootless {
            self.owned_remove_rootless(&record).await?;
        }
        // Runc has deleted the container, so nothing reads the spec again and
        // its decrypted env must not outlive the instance. The rest of the
        // bundle stays: a restart of this instance remounts its private upper.
        tokio::task::spawn_blocking(move || super::super::bundle::remove_spec(&bundle))
            .await
            .map_err(io::Error::other)??;
        // A sidecar still running in this instance's namespace keeps its
        // network until it has exited (#1315), so a log shipper's last
        // flush still goes out after its app. The intent stays sealed and
        // retiring, and the next state, kill or release once the sidecars
        // are gone finishes the cleanup.
        if !self.rootless && self.hold_network_for_sidecars(id).await? {
            return Ok(());
        }
        let index = if self.rootless {
            None
        } else {
            self.network_leases.lookup(id, self.node_index).await?
        };
        let held = match &record.network_reference {
            Some(super::super::runc_intent::NetworkReferenceState::Held(reference)) => {
                Some(reference)
            }
            _ => None,
        };
        if held.is_some_and(|reference| index != Some(reference.container_index)) {
            return Err(io::Error::other(
                "retained discovery address has no matching reservation",
            ));
        }
        if let Some(index) = index {
            let network = netns::planned_container_network(id, self.node_index, index)
                .map_err(io::Error::other)?;
            netns::retire_address_forwarding_with_commands(&cleanup, network.container_ip)
                .await
                .map_err(io::Error::other)?;
            netns::teardown_container_network_with_commands(
                &cleanup,
                &self.ip_batch_directory(),
                &network,
            )
            .await
            .map_err(io::Error::other)?;
        } else if !self.rootless {
            refuse_existing_resources(
                &DirectCommandExecutor,
                &[netns::namespace_path(id)],
                Some(&netns::host_veth_name(id)),
                "network resources have no owned address reservation",
            )
            .await?;
        }
        self.port_handles.lock().await.remove(id);
        {
            let mut networks = self.networks.lock().await;
            networks.remove(id);
            self.publish_dns_sources(&networks);
        }
        if held.is_some() {
            // Commands and host resources are gone. Keep the allocation and
            // sealed original intent until discovery confirms its own retirement.
            return Ok(());
        }
        if let Some(index) = index {
            self.network_leases
                .retire(id, self.node_index, index)
                .await?;
        }
        cleanup.finish(exit_code).await?;
        self.ownership()?.contexts.lock().await.remove(id);
        Ok(())
    }

    /// Whether `id`'s network stays for a sidecar still running in it
    /// (#1315), keeping its clock in `held_networks` ([`network_hold`]).
    /// A sidecar that outlives every stop it could have been given is an
    /// orphan nobody will stop, and its app's address mustn't stay reserved
    /// for it for ever.
    async fn hold_network_for_sidecars(&self, id: &InstanceId) -> io::Result<bool> {
        let running = self.sidecars_still_running(id).await?;
        let mut held = self.held_networks.lock().await;
        let previous = held.remove(id);
        match network_hold(previous, running, tokio::time::Instant::now()) {
            Some(hold) => {
                held.insert(id.clone(), hold);
                Ok(true)
            }
            None => {
                if running > 0 {
                    crate::diag!(
                        "runc: {id}: a sidecar still runs after {} min of its stop; releasing \
                         its network anyway",
                        SIDECAR_NETWORK_HOLD_LIMIT.as_secs() / 60
                    );
                }
                Ok(false)
            }
        }
    }

    /// Whether a sidecar of `id` still runs in its network namespace: runc
    /// holds state for one whose init process is alive (#1315). `runc run`
    /// deletes a container's state when its process exits; a launcher that
    /// died uncleanly can leave state naming a process that's gone, which
    /// holds nothing. Returns how many run.
    async fn sidecars_still_running(&self, id: &InstanceId) -> io::Result<usize> {
        let prefix = crate::grill::oci::sidecar_instance_id(id, "").0;
        let mut entries = match tokio::fs::read_dir(&self.state_dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let mut running = 0;
        while let Some(entry) = entries.next_entry().await? {
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix))
            {
                continue;
            }
            let state = entry.path().join("state.json");
            // BLOCKING-OK: runc's small state file, then one procfs read
            let live = tokio::task::spawn_blocking(move || {
                std::fs::read(&state).is_ok_and(|json| {
                    runc_state_names_a_live_process(
                        &json,
                        crate::grill::records::process_start_time,
                    )
                })
            })
            .await
            .map_err(io::Error::other)?;
            if live {
                running += 1;
            }
        }
        Ok(running)
    }

    /// Retire all admitted runtime work before releasing kernel resources.
    pub(super) async fn owned_kill(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.owned_operation(instance, |runtime, id, context| async move {
            runtime.owned_cleanup(&id, &context).await
        })
        .await
    }

    /// Extend the writer lease (#2114) of the launcher that owns a running
    /// container, or end it now when `lease` is `None`. A container whose
    /// launcher isn't running, before its start or after its exit, is
    /// [`GrillError::NoLeaseHolder`] (#3352).
    pub(super) async fn owned_writer_lease(
        &self,
        instance: &InstanceId,
        lease: Option<crate::moves::writer_lease::WriterLease>,
    ) -> Result<u64, GrillError> {
        self.owned_operation(instance, move |_runtime, _id, context| async move {
            context
                .role_writer_lease(RuntimeRole::Launcher, lease)
                .await
        })
        .await?
        .ok_or_else(|| GrillError::NoLeaseHolder {
            instance: instance.clone(),
        })
    }

    /// [`confirm_writer_lease`] for a started container, outside its start.
    #[cfg(test)]
    pub(super) async fn owned_confirm_writer_lease(
        &self,
        instance: &InstanceId,
    ) -> Result<(), GrillError> {
        self.owned_operation(instance, |_runtime, id, context| async move {
            confirm_writer_lease(&id, &context).await
        })
        .await
    }

    /// Signal a running container through an owned Runc command.
    pub(super) async fn owned_stop(&self, instance: &InstanceId) -> Result<(), GrillError> {
        self.owned_operation(instance, |runtime, id, context| async move {
            let launcher = context
                .role_state_patiently(
                    RuntimeRole::Launcher,
                    launcher_read_patience(runtime.stop_confirmation),
                )
                .await?;
            if !matches!(launcher, Some(CommandState::Running { .. })) {
                return runtime
                    .owned_cleanup_after(&id, &context, Some(launcher))
                    .await;
            }
            // The app's own stop signal (#1121), else its image's (#1309),
            // as the intent recorded them.
            let signal = context.intent().await?.stop_signal().name();
            let output = runtime
                .owned_runc_command(&context, &["kill", &id.0, signal])
                .await?;
            if output.exit_code != Some(0) {
                if matches!(
                    context.role_state(RuntimeRole::Launcher).await?,
                    Some(CommandState::Retired { .. })
                ) {
                    return runtime.owned_cleanup(&id, &context).await;
                }
                return Err(io::Error::other(format!(
                    "runc signal failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
            runtime.owned_resume(&id, &context).await;
            Ok(())
        })
        .await
    }

    /// Follow a stop signal with SIGCONT, as ProcessGrill does (#2041).
    ///
    /// A paused process holds its stop signal pending: a workload that traps
    /// it would sit out its grace and die by SIGKILL. Smoker's pause freezes
    /// every process in the container (#2079), and a shell init runs its
    /// trap only once its frozen child returns, so every one of them gets
    /// SIGCONT. A running process ignores it, and a failure only leaves the
    /// stop to its grace and force kill, so neither result is an error.
    async fn owned_resume(&self, id: &InstanceId, context: &ClaimedCommandExecutor) {
        let processes = self
            .owned_container_processes(id, context)
            .await
            .unwrap_or_default();
        for pid in processes {
            if let Ok(pid) = i32::try_from(pid) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid),
                    nix::sys::signal::Signal::SIGCONT,
                );
            }
        }
    }

    /// The processes Smoker's pause freezes: the container's, never the
    /// `runc run` launcher `owned_pid` reports (#2079). Empty when no
    /// container is running.
    pub(super) async fn owned_workload_pids(
        &self,
        instance: &InstanceId,
    ) -> Result<Vec<u32>, GrillError> {
        let read = self.owned_operation(instance, |runtime, id, context| async move {
            runtime.owned_container_processes(&id, &context).await
        });
        match read.await {
            Err(GrillError::NotFound { .. }) => Ok(Vec::new()),
            result => result,
        }
    }

    /// The processes in `id`'s running container, as [`container_processes`]
    /// names them from its init.
    async fn owned_container_processes(
        &self,
        id: &InstanceId,
        context: &ClaimedCommandExecutor,
    ) -> io::Result<Vec<u32>> {
        let Some(CommandState::Running { pid: launcher }) =
            context.role_state(RuntimeRole::Launcher).await?
        else {
            return Ok(Vec::new());
        };
        let Some(init) = self.owned_running_pid(id, context).await? else {
            return Ok(Vec::new());
        };
        // BLOCKING-OK: procfs and cgroupfs, in-memory kernel interfaces: no disk behind them
        Ok(container_processes(init, launcher))
    }

    /// Report positive owner evidence and complete any observed retirement.
    pub(super) async fn owned_state(
        &self,
        instance: &InstanceId,
    ) -> Result<ContainerState, GrillError> {
        self.owned_operation(instance, |runtime, id, context| async move {
            let record = context.intent().await?;
            if matches!(record.phase, IntentPhase::Retired { .. }) {
                runtime.forget_launcher(&id).await;
                return Ok(ContainerState::Stopped);
            }
            if record.phase == IntentPhase::Retiring || record.from_previous_boot().await? {
                runtime.owned_cleanup(&id, &context).await?;
                return Ok(ContainerState::Stopped);
            }
            match context.role_state(RuntimeRole::Launcher).await? {
                None | Some(CommandState::Prepared) => Ok(ContainerState::Pending),
                Some(CommandState::Running { pid: launcher }) => {
                    runtime.remember_launcher(&id, &context, launcher).await?;
                    if runtime.rootless {
                        let Some(pid) = runtime.owned_running_pid(&id, &context).await? else {
                            if matches!(
                                context.role_state(RuntimeRole::Launcher).await?,
                                Some(CommandState::Retired { .. })
                            ) {
                                runtime.owned_cleanup(&id, &context).await?;
                                return Ok(ContainerState::Stopped);
                            }
                            return Ok(ContainerState::Pending);
                        };
                        runtime.owned_rootless_network(&context, pid).await?;
                    }
                    Ok(ContainerState::Running)
                }
                Some(CommandState::Cancelled | CommandState::Retired { .. }) => {
                    runtime.owned_cleanup(&id, &context).await?;
                    Ok(ContainerState::Stopped)
                }
            }
        })
        .await
    }

    /// Whether the workload has exited, for status.
    ///
    /// `runc run` lives exactly as long as the container, so a remembered
    /// launcher that is still running answers without the lifecycle lock.
    /// Status asks this beside the pid and exit code, and behind a state
    /// read that probes the rootless network helper it used to miss its
    /// deadline on every poll (#456). Anything else asks `state`.
    pub(super) async fn owned_has_exited(&self, instance: &InstanceId) -> Result<bool, GrillError> {
        if self.remembered_launcher(instance).await.is_some() {
            return Ok(false);
        }
        Ok(self.owned_state(instance).await? == ContainerState::Stopped)
    }

    /// Read the actual workload outcome without inventing a cleanup result.
    ///
    /// An instance with no generation has no exit code; any other failure
    /// is an error, never "no exit code" (#389). A launcher still running
    /// has no outcome yet, which needs no lifecycle lock (#456).
    pub(super) async fn owned_exit_code(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<i32>, GrillError> {
        if self.remembered_launcher(instance).await.is_some() {
            return Ok(None);
        }
        let read = self.owned_operation(instance, |_runtime, _id, context| async move {
            if let IntentPhase::Retired { exit_code } = context.intent().await?.phase {
                return Ok(exit_code);
            }
            Ok(match context.role_state(RuntimeRole::Launcher).await? {
                Some(CommandState::Retired { exit_code }) => exit_code,
                _ => None,
            })
        });
        match read.await {
            Err(GrillError::NotFound { .. }) => Ok(None),
            result => result,
        }
    }

    /// Return informational identity from the bound launcher owner.
    ///
    /// A launcher already seen running answers without the lifecycle lock:
    /// state reads hold that lock for a `runc state` and, rootless, a
    /// network helper probe each, and a status read's pid used to queue
    /// behind them past its deadline (#358). An instance with no generation
    /// has no process; any other failure is an error, never "no process".
    pub(super) async fn owned_pid(&self, instance: &InstanceId) -> Result<Option<u32>, GrillError> {
        if let Some(pid) = self.remembered_launcher(instance).await {
            return Ok(Some(pid));
        }
        let read = self.owned_operation(instance, |runtime, id, context| async move {
            match context.role_state(RuntimeRole::Launcher).await? {
                Some(CommandState::Running { pid }) => {
                    runtime.remember_launcher(&id, &context, pid).await?;
                    Ok(Some(pid))
                }
                _ => {
                    runtime.forget_launcher(&id).await;
                    Ok(None)
                }
            }
        });
        match read.await {
            Err(GrillError::NotFound { .. }) => Ok(None),
            result => result,
        }
    }

    /// Record that `id`'s current generation has `pid` as its running
    /// launcher.
    async fn remember_launcher(
        &self,
        id: &InstanceId,
        context: &ClaimedCommandExecutor,
        pid: u32,
    ) -> io::Result<()> {
        let generation = context.intent().await?.generation;
        let known = self.ownership()?.launchers.lock().await.get(id).cloned();
        if known.is_some_and(|known| known.generation == generation && known.pid == pid) {
            return Ok(());
        }
        let started_at =
            tokio::task::spawn_blocking(move || crate::grill::records::process_start_time(pid))
                .await
                .map_err(io::Error::other)?;
        let Some(started_at) = started_at else {
            // Gone already: there is nothing to remember.
            self.forget_launcher(id).await;
            return Ok(());
        };
        self.ownership()?.launchers.lock().await.insert(
            id.clone(),
            BoundLauncher {
                generation,
                pid,
                started_at,
            },
        );
        Ok(())
    }

    /// Drop what [`Self::remember_launcher`] recorded for `id`.
    async fn forget_launcher(&self, id: &InstanceId) {
        self.ownership.launchers.lock().await.remove(id);
    }

    /// The remembered launcher's pid, if it belongs to the instance's
    /// current generation and that process is still alive.
    async fn remembered_launcher(&self, instance: &InstanceId) -> Option<u32> {
        let launcher = self
            .ownership
            .launchers
            .lock()
            .await
            .get(instance)
            .cloned()?;
        let generation = self.intent_journal().ok()?.observe(instance).await.ok()??;
        if generation != launcher.generation {
            return None;
        }
        let BoundLauncher {
            pid, started_at, ..
        } = launcher;
        let alive = tokio::task::spawn_blocking(move || {
            crate::grill::records::process_matches(pid, started_at)
        })
        .await
        .ok()?;
        alive.then_some(pid)
    }

    /// Verify source attribution against the original launch and retained owner.
    pub(super) async fn owned_workload_cgroup(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<u64>, GrillError> {
        self.owned_operation(instance, |runtime, id, context| async move {
            let intent = context.intent().await?;
            if intent.phase != IntentPhase::Owned || runtime.rootless {
                return Ok(None);
            }
            let Some(CommandState::Running { pid: launcher }) =
                context.role_state(RuntimeRole::Launcher).await?
            else {
                return Ok(None);
            };
            if intent.spec.linux.cgroups_path.is_none() {
                return Ok(None);
            }
            let path = intent
                .spec
                .linux
                .host_cgroup_path()
                .ok_or_else(|| io::Error::other("original workload cgroup path is invalid"))?;
            let pid = runtime
                .owned_running_pid(&id, &context)
                .await?
                .ok_or_else(|| io::Error::other("owned launcher has no verified live container"))?;
            // Retain both kernel objects until the owner confirms the same
            // launcher after inspection. Numeric PID reuse cannot change an
            // already-open /proc directory underneath these reads.
            let (_process, _cgroup, cgroup_id) = tokio::task::spawn_blocking(move || {
                use std::os::fd::AsRawFd;
                use std::os::unix::fs::MetadataExt;
                let process = std::fs::File::open(format!("/proc/{pid}"))?;
                let base = format!("/proc/self/fd/{}", process.as_raw_fd());
                let status = std::fs::read_to_string(format!("{base}/status"))?;
                let parent = status
                    .lines()
                    .find_map(|line| line.strip_prefix("PPid:"))
                    .and_then(|value| value.trim().parse::<u32>().ok());
                let nested_init = status
                    .lines()
                    .find_map(|line| line.strip_prefix("NSpid:"))
                    .is_some_and(|value| {
                        let ids: Vec<_> = value.split_whitespace().collect();
                        ids.len() >= 2 && ids.last() == Some(&"1")
                    });
                let membership = std::fs::read_to_string(format!("{base}/cgroup"))?;
                let hierarchy = membership.lines().find_map(|line| line.strip_prefix("0::"));
                let expected = path
                    .strip_prefix("/sys/fs/cgroup")
                    .map_err(io::Error::other)?;
                let expected = format!("/{}", expected.display());
                if parent != Some(launcher) || !nested_init || hierarchy != Some(expected.as_str())
                {
                    return Err(io::Error::other(
                        "container source identity conflicts with its original owner",
                    ));
                }
                let cgroup = std::fs::File::open(path)?;
                let metadata = cgroup.metadata()?;
                if !metadata.is_dir() {
                    return Err(io::Error::other("workload cgroup is not a directory"));
                }
                Ok::<_, io::Error>((process, cgroup, metadata.ino()))
            })
            .await
            .map_err(io::Error::other)??;
            if context.role_state(RuntimeRole::Launcher).await?
                != Some(CommandState::Running { pid: launcher })
            {
                return Err(io::Error::other(
                    "workload owner retired during source inspection",
                ));
            }
            Ok(Some(cgroup_id))
        })
        .await
    }

    /// Bind a socket peer to the original helper launch, rather than a numeric
    /// PID alone. Retain proc/cgroup descriptors across owner confirmation.
    pub(crate) async fn authenticate_executor(
        &self,
        instance: &InstanceId,
        peer: u32,
    ) -> Result<(), GrillError> {
        self.owned_operation(instance, move |runtime, id, context| async move {
            let intent = context.intent().await?;
            if intent.phase != IntentPhase::Owned
                || !intent.spec.reusable_executor
                || runtime.rootless
            {
                return Err(io::Error::other("socket peer has no reusable owned launch"));
            }
            let Some(CommandState::Running { pid: launcher }) =
                context.role_state(RuntimeRole::Launcher).await?
            else {
                return Err(io::Error::other("executor launcher is not running"));
            };
            if runtime.owned_running_pid(&id, &context).await? != Some(peer) {
                return Err(io::Error::other(
                    "socket peer differs from the owned container init",
                ));
            }
            let path = intent
                .spec
                .linux
                .host_cgroup_path()
                .ok_or_else(|| io::Error::other("invalid helper cgroup"))?;
            let (_process, _cgroup) = tokio::task::spawn_blocking(move || {
                use std::os::fd::AsRawFd;
                let process = std::fs::File::open(format!("/proc/{peer}"))?;
                let base = format!("/proc/self/fd/{}", process.as_raw_fd());
                let status = std::fs::read_to_string(format!("{base}/status"))?;
                let field = |name| status.lines().find_map(|line| line.strip_prefix(name));
                let parent = field("PPid:").and_then(|value| value.trim().parse::<u32>().ok());
                let nested = field("NSpid:").is_some_and(|value| {
                    value.split_whitespace().count() >= 2
                        && value.split_whitespace().last() == Some("1")
                });
                let internal = field("Uid:").is_some_and(|value| {
                    value.split_whitespace().all(|uid| {
                        uid.parse::<u32>().ok() == Some(crate::grill::userns::EXECUTOR_HOST_UID)
                    })
                });
                let membership = std::fs::read_to_string(format!("{base}/cgroup"))?;
                let expected = format!(
                    "/{}",
                    path.strip_prefix("/sys/fs/cgroup")
                        .map_err(io::Error::other)?
                        .display()
                );
                if parent != Some(launcher)
                    || !nested
                    || !internal
                    || !membership
                        .lines()
                        .any(|line| line.strip_prefix("0::") == Some(&expected))
                {
                    return Err(io::Error::other(
                        "executor socket source conflicts with its original owner",
                    ));
                }
                let cgroup = std::fs::File::open(path)?;
                Ok::<_, io::Error>((process, cgroup))
            })
            .await
            .map_err(io::Error::other)??;
            if context.role_state(RuntimeRole::Launcher).await?
                != Some(CommandState::Running { pid: launcher })
            {
                return Err(io::Error::other(
                    "executor owner retired during socket binding",
                ));
            }
            Ok(())
        })
        .await
    }

    /// Return original requests independently of agent adoption records.
    /// Delete a retired instance's bundle, journal and lock file (#678).
    /// Refuses, deleting nothing, while its generation is unretired, still
    /// cached as live, holds an address or has OCI state or a mounted rootfs,
    /// and, when the caller names `generation`, while any other generation
    /// owns the identity (#850).
    pub(super) async fn owned_forget_retired(
        &self,
        instance: &InstanceId,
        generation: Option<&crate::grill::RuntimeGeneration>,
    ) -> io::Result<()> {
        let expected = self.intent_journal()?.observe(instance).await?;
        if let Some(generation) = generation
            && expected.as_ref().is_some_and(|current| {
                crate::grill::RuntimeGeneration::runc(current.as_str()) != *generation
            })
        {
            return Err(io::Error::other(
                "a successor runtime generation owns the identity",
            ));
        }
        let runtime = self.clone();
        let id = instance.clone();
        tokio::spawn(async move {
            let _lifecycle = runtime.lock_lifecycle(&id).await;
            let ownership = runtime.ownership()?;
            if ownership.contexts.lock().await.contains_key(&id) {
                return Err(io::Error::other("runtime generation still owns resources"));
            }
            let claim = runtime.intent_journal()?.claim(&id, expected).await?;
            if claim
                .record()
                .is_some_and(|record| !matches!(record.phase, IntentPhase::Retired { .. }))
            {
                return Err(io::Error::other("runtime generation has not retired"));
            }
            let state = runtime.state_dir.join(&id.0);
            let bundle = runtime.bundle_base.join(&id.0);
            tokio::task::spawn_blocking(move || {
                if std::fs::symlink_metadata(&state).is_ok() {
                    return Err(io::Error::other("retired instance still has OCI state"));
                }
                match std::fs::symlink_metadata(&bundle) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error),
                    Ok(_) => {}
                }
                // remove_dir_all would descend into a live overlay.
                if crate::grill::rootfs::is_mountpoint(&bundle.join("rootfs")) {
                    return Err(io::Error::other("retired instance still mounts its rootfs"));
                }
                // Or into a host directory a crashed launch left staged.
                crate::grill::host_mounts::detach_bundle(&bundle)?;
                std::fs::remove_dir_all(&bundle)
            })
            .await
            .map_err(io::Error::other)??;
            claim.forget().await?;
            runtime.forget_launcher(&id).await;
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    /// The generation of the instance's current runtime intent, if any.
    pub(super) async fn owned_launch_generation(
        &self,
        instance: &InstanceId,
    ) -> io::Result<Option<crate::grill::RuntimeGeneration>> {
        Ok(self
            .intent_journal()?
            .observe(instance)
            .await?
            .map(|generation| crate::grill::RuntimeGeneration::runc(generation.as_str())))
    }

    pub(super) async fn owned_inventory(
        &self,
    ) -> Result<Option<Vec<crate::grill::RuntimeLaunch>>, GrillError> {
        let unavailable = |error: io::Error| GrillError::InventoryUnavailable {
            reason: error.to_string(),
        };
        let ownership = self.ownership().map_err(unavailable)?;
        let journal = self.intent_journal().map_err(unavailable)?;
        let records = ownership
            .inventory_reader
            .read(async move { journal.inventory().await })
            .await
            .map_err(unavailable)?;
        Ok(Some(
            records
                .into_iter()
                .map(|record| crate::grill::RuntimeLaunch {
                    generation: crate::grill::RuntimeGeneration::runc(record.generation.as_str()),
                    instance_id: record.instance_id,
                    spec: record.spec,
                    network_reference: record.network_reference,
                })
                .collect(),
        ))
    }

    /// Validate adoption against this generation before restoring network bindings.
    pub(super) async fn owned_adopt(
        &self,
        instance: &InstanceId,
        adoption: &crate::grill::records::InstanceRecord,
    ) -> Result<bool, GrillError> {
        let adoption = adoption.clone();
        self.owned_operation(instance, move |runtime, id, context| async move {
            let intent = context.intent().await?;
            if !adoption.oci_spec.matches_journal(&intent.spec)
                || adoption.instance_id != id.0
                || adoption.runtime != crate::grill::records::RuntimeKind::Runc
                || adoption.runc_container_id.as_deref() != Some(&id.0)
            {
                return Err(io::Error::other(
                    "runtime intent conflicts with adoption record",
                ));
            }
            if matches!(intent.phase, IntentPhase::Retired { .. }) {
                return Ok(false);
            }
            if intent.phase == IntentPhase::Retiring {
                // A sealed generation never runs again. Its host resources are
                // gone or go now; a retained discovery address stays held until
                // the caller's confirmed withdrawal releases it. Refusing here
                // left the agent unable to start at all.
                runtime.owned_cleanup(&id, &context).await?;
                return Ok(false);
            }
            // The record and the launcher binding are written at different
            // moments, and a power cut can keep one without the other. A record
            // that names no launch, or another launch's logs, no longer
            // describes this generation: it's stale, like one naming another
            // process below. Retire the generation so the instance starts
            // again. Refusing stopped Bun at every start (#1849).
            let stem = context.role_log_stem(RuntimeRole::Launcher).await?;
            if stem.is_none() || adoption.log_stem != stem {
                crate::diag!(
                    "runc: {id}: adoption record names other logs than the generation's launcher; retiring the generation"
                );
                runtime.owned_cleanup(&id, &context).await?;
                return Ok(false);
            }
            let Some(CommandState::Running { pid: launcher_pid }) =
                context.role_state(RuntimeRole::Launcher).await?
            else {
                runtime.owned_cleanup(&id, &context).await?;
                return Ok(false);
            };
            // The owner proves which launcher runs this generation. An
            // adoption record naming another process is stale: retire the
            // generation so the instance starts again. Refusing here took
            // the agent, and every workload on the node, down with it (#607).
            // BLOCKING-OK: procfs, answered from memory
            if adoption.pid != launcher_pid || !crate::grill::records::is_live(&adoption) {
                crate::diag!(
                    "runc: {id}: adoption record names another process than the running launcher {launcher_pid}; retiring the generation"
                );
                runtime.owned_cleanup(&id, &context).await?;
                return Ok(false);
            }
            runtime
                .remember_launcher(&id, &context, launcher_pid)
                .await?;
            // Exec sessions died with the Bun before this one (their owner
            // ends them when Bun's socket closes), so a terminal exec's
            // process spec left in the bundle is only a stale copy of the
            // decrypted environment (#3334).
            let bundle = runtime.bundle_base.join(&id.0);
            match tokio::task::spawn_blocking(move || {
                super::super::bundle::remove_exec_processes(&bundle)
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    crate::diag!("runc: {id}: sweeping stale exec process specs failed: {error}")
                }
                Err(error) => {
                    crate::diag!("runc: {id}: sweeping stale exec process specs stopped: {error}")
                }
            }
            let pid = runtime
                .owned_running_pid(&id, &context)
                .await?
                .ok_or_else(|| io::Error::other("owned launcher has no running OCI state"))?;
            if runtime.rootless {
                runtime.owned_rootless_network(&context, pid).await?;
                return Ok(true);
            }
            // A sidecar lives in its parent's namespace and holds no address
            // of its own (#1120), so there's no network of its own to adopt:
            // its parent's adoption restores the one it shares (#1315).
            if intent.spec.joined_network().is_some() {
                return Ok(true);
            }
            let index = runtime
                .network_leases
                .lookup(&id, runtime.node_index)
                .await?
                .ok_or_else(|| io::Error::other("owned container has no address reservation"))?;
            let expected = netns::planned_container_network(&id, runtime.node_index, index)
                .map_err(io::Error::other)?;
            let network = netns::adopt_container_network(&id, pid)
                .await
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("owned container network is absent"))?;
            if network.container_ip != expected.container_ip
                || network.host_veth != expected.host_veth
                || network.namespace_path != expected.namespace_path
            {
                return Err(io::Error::other(
                    "container network conflicts with its address reservation",
                ));
            }
            let mut networks = runtime.networks.lock().await;
            networks.insert(id, network);
            runtime.publish_dns_sources(&networks);
            Ok(true)
        })
        .await
    }

    /// Locate this generation’s original launcher logs.
    pub(super) async fn owned_log_stem(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<PathBuf>, GrillError> {
        self.owned_operation(instance, |_runtime, _id, context| async move {
            context.role_log_stem(RuntimeRole::Launcher).await
        })
        .await
    }

    /// Read captured output from the bound launcher.
    pub(super) async fn owned_logs(&self, instance: &InstanceId) -> Result<String, GrillError> {
        let Some(stem) = self.owned_log_stem(instance).await? else {
            return Ok(String::new());
        };
        let mut output = String::new();
        for extension in ["stdout", "stderr"] {
            let path = stem.with_extension(extension);
            let bytes =
                tokio::task::spawn_blocking(move || crate::grill::capture::read_retained(&path))
                    .await
                    .map_err(|error| failure(instance, error))?
                    .map_err(|error| failure(instance, error))?;
            output.push_str(&String::from_utf8_lossy(&bytes));
        }
        Ok(output)
    }

    /// Run container exec under the launcher owner with caller cancellation.
    pub(super) async fn owned_exec(
        &self,
        instance: &InstanceId,
        command: &[String],
    ) -> Result<crate::grill::ExecOutput, GrillError> {
        if command.is_empty() {
            return Err(failure(instance, "no command specified"));
        }
        let context = self
            .owned_operation(
                instance,
                |_runtime, _id, context| async move { Ok(context) },
            )
            .await?;
        let mut arguments = vec![
            self.runc_program
                .to_str()
                .ok_or_else(|| failure(instance, "non-UTF-8 runc executable"))?
                .into(),
            "--root".into(),
            self.state_dir
                .to_str()
                .ok_or_else(|| failure(instance, "non-UTF-8 runc state directory"))?
                .into(),
            "exec".into(),
            "--".into(),
            instance.0.clone(),
        ];
        arguments.extend_from_slice(command);
        context
            .exec_role(RuntimeRole::Launcher, &arguments)
            .await
            .map_err(|error| failure(instance, error))
    }

    /// Start a streaming `runc exec` under the launcher owner (#710). With a
    /// terminal, `runc exec` makes a terminal inside the container and
    /// copies between it and the one Bun handed in, so the command sees a
    /// real terminal of the container's own, and resizes reach it. The
    /// terminal gets the asked size before the command runs, from a process
    /// spec runc reads (#3334); the session deletes that spec when it ends.
    pub(super) async fn owned_attach(
        &self,
        instance: &InstanceId,
        request: &crate::grill::exec_stream::AttachRequest,
    ) -> Result<crate::grill::exec_stream::ExecSession, GrillError> {
        if request.command.is_empty() {
            return Err(failure(instance, "no command specified"));
        }
        let context = self
            .owned_operation(
                instance,
                |_runtime, _id, context| async move { Ok(context) },
            )
            .await?;
        let mut arguments = vec![
            self.runc_program
                .to_str()
                .ok_or_else(|| failure(instance, "non-UTF-8 runc executable"))?
                .into(),
            "--root".into(),
            self.state_dir
                .to_str()
                .ok_or_else(|| failure(instance, "non-UTF-8 runc state directory"))?
                .into(),
            "exec".into(),
        ];
        let process_file = match request.terminal {
            Some(size) => Some(
                self.write_terminal_exec_process(instance, &request.command, size)
                    .await?,
            ),
            None => None,
        };
        match &process_file {
            Some(file) => arguments.extend([
                "--process".into(),
                file.path()
                    .to_str()
                    .ok_or_else(|| failure(instance, "non-UTF-8 bundle directory"))?
                    .into(),
                "--".into(),
                instance.0.clone(),
            ]),
            None => {
                arguments.extend(["--".into(), instance.0.clone()]);
                arguments.extend_from_slice(&request.command);
            }
        }
        let session = context
            .attach_role(RuntimeRole::Launcher, &arguments, request)
            .await
            .map_err(|error| failure(instance, error))?;
        Ok(match process_file {
            Some(file) => session.delete_when_ended(file),
            None => session,
        })
    }

    /// Write the process spec of a terminal exec of `command` into the
    /// instance's bundle: the container's own process, on a terminal of
    /// `size` from its first moment (#3334).
    async fn write_terminal_exec_process(
        &self,
        instance: &InstanceId,
        command: &[String],
        size: crate::grill::exec_stream::TerminalSize,
    ) -> Result<
        crate::off_runtime_drop::DropOffRuntime<super::super::bundle::ExecProcessFile>,
        GrillError,
    > {
        let bundle = self.bundle_base.join(&instance.0);
        let command = command.to_vec();
        tokio::task::spawn_blocking(move || {
            let spec = std::fs::read(bundle.join(super::super::bundle::SPEC_FILE))?;
            let process = super::super::bundle::terminal_exec_process(&spec, &command, size)?;
            super::super::bundle::write_exec_process(&bundle, &process)
                .map(crate::off_runtime_drop::DropOffRuntime::new)
        })
        .await
        .map_err(|error| failure(instance, error))?
        .map_err(|error| failure(instance, format!("terminal exec process: {error}")))
    }

    /// Follow the captured generation and drain its final output.
    pub(super) async fn owned_follow_logs(
        &self,
        instance: &InstanceId,
        sender: tokio::sync::mpsc::Sender<CapturedLine>,
        resume: &crate::ketchup::types::CaptureOffsets,
    ) {
        // One failed start would leave this instance out of the log store
        // until Bun restarted, as a failed check later on would (#1493).
        let mut watch = SourceWatch::new(UNKNOWN_SOURCE_LIMIT);
        let (stem, context, generation) = loop {
            let source = self
                .owned_operation(instance, |_runtime, _id, context| async move {
                    let stem = context.role_log_stem(RuntimeRole::Launcher).await?;
                    let intent = context.intent().await?;
                    let retired = matches!(intent.phase, IntentPhase::Retired { .. });
                    // Immutable retired logs need no lifecycle claim. A slow reader
                    // must not retain the lock required to prepare the next generation.
                    Ok((
                        stem,
                        if retired { None } else { Some(context) },
                        intent.generation,
                    ))
                })
                .await;
            match source {
                Ok((Some(stem), context, generation)) => break (stem, context, generation),
                Ok((None, _, _)) | Err(GrillError::NotFound { .. }) => return,
                Err(error) => {
                    if sender.is_closed() || watch.check_failed(tokio::time::Instant::now()) {
                        crate::diag!("ketchup: not following {instance}: {error}");
                        return;
                    }
                    tokio::time::sleep(FOLLOW_POLL).await;
                }
            }
        };
        let readers = [
            CaptureReader::resume(LogStream::Stdout, stem.with_extension("stdout"), resume).await,
            CaptureReader::resume(LogStream::Stderr, stem.with_extension("stderr"), resume).await,
        ];
        // Follow the captured generation, never a successor using its name.
        let journal = self.intent_journal();
        follow_capture(readers, sender, UNKNOWN_SOURCE_LIMIT, || {
            let context = context.as_ref();
            let journal = journal.as_ref();
            let generation = &generation;
            async move {
                let Some(context) = context else {
                    return Ok(false);
                };
                match context.role_state(RuntimeRole::Launcher).await {
                    Ok(state) => Ok(matches!(state, Some(CommandState::Running { .. }))),
                    // The claim this follower shares is consumed when the
                    // generation retires, and never answers again. Without
                    // this the follower read on for `UNKNOWN_SOURCE_LIMIT`,
                    // and a single-task run waiting on it stayed pending
                    // (#2879). A retired generation is positive evidence.
                    Err(error) => {
                        let Ok(journal) = journal else {
                            return Err(error);
                        };
                        if journal.generation_ended(instance, generation).await? {
                            Ok(false)
                        } else {
                            Err(error)
                        }
                    }
                }
            }
        })
        .await;
    }
}

/// The processes in the container whose init is `init`: every member of
/// init's cgroup v2 group. When that group isn't the container's own, init
/// alone: the root group, or one that also holds the `runc run` launcher or
/// Bun itself, as when rootless runc leaves the workload in its caller's
/// group. Freezing those would freeze Bun's side of the container too.
fn container_processes(init: u32, launcher: u32) -> Vec<u32> {
    let members = std::fs::read_to_string(format!("/proc/{init}/cgroup"))
        .ok()
        .and_then(|membership| {
            membership
                .lines()
                .find_map(|line| line.strip_prefix("0::"))
                .map(str::to_owned)
        })
        .filter(|group| group != "/")
        .and_then(|group| {
            let procs = Path::new("/sys/fs/cgroup")
                .join(group.trim_start_matches('/'))
                .join("cgroup.procs");
            std::fs::read_to_string(procs).ok()
        })
        .map(|listed| {
            listed
                .lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let own = members.contains(&init)
        && !members.contains(&launcher)
        && !members.contains(&std::process::id());
    if own { members } else { vec![init] }
}

/// The longest one sidecar can hold its app's network (#1315): longer than
/// any sidecar's own stop, a pre-stop command and a grace of at most an
/// hour each, with time to spare. Sidecars stop in turn, so each gets this
/// from when the one before it exited ([`network_hold`]).
const SIDECAR_NETWORK_HOLD_LIMIT: Duration = Duration::from_secs(2 * 60 * 60 + 10 * 60);

/// A network held for sidecars still running in it: since when the clock
/// runs, and how many ran then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NetworkHold {
    since: tokio::time::Instant,
    running: usize,
}

/// The hold after a look at `now` found `running` sidecars, `None` to
/// release the network: none runs, or the one stopping now has held it
/// for [`SIDECAR_NETWORK_HOLD_LIMIT`]. Sidecars stop in turn, so the clock
/// starts again whenever one has exited since the last look: a second
/// sidecar with long stop hooks gets its own limit, not what the first
/// left of it (#3089).
fn network_hold(
    previous: Option<NetworkHold>,
    running: usize,
    now: tokio::time::Instant,
) -> Option<NetworkHold> {
    if running == 0 {
        return None;
    }
    let since = match previous {
        Some(previous) if running >= previous.running => previous.since,
        _ => now,
    };
    (now.saturating_duration_since(since) < SIDECAR_NETWORK_HOLD_LIMIT)
        .then_some(NetworkHold { since, running })
}

/// Whether runc's `state.json` names a process that's still the one runc
/// started: its `init_process_pid` is alive with the `init_process_start`
/// runc recorded. `start_of` reads a process's start time.
fn runc_state_names_a_live_process(json: &[u8], start_of: impl Fn(u32) -> Option<u64>) -> bool {
    let Ok(state) = serde_json::from_slice::<serde_json::Value>(json) else {
        return false;
    };
    let pid = state["init_process_pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0);
    let start = state["init_process_start"].as_u64();
    match (pid, start) {
        (Some(pid), Some(start)) => start_of(pid) == Some(start),
        _ => false,
    }
}

/// Refuse with `conflict` when any of `paths` exists or `ip` shows link
/// `veth` in this process's network namespace, and refuse too when `ip`
/// can't say: an unconfirmed veth is never taken as absent.
///
/// The veth isn't looked for under `/sys/class/net`, which lists the links
/// of the namespace that mounted sysfs: under `unshare --net`, as the OCI
/// interruption gate runs Bun, a veth Bun's namespace still holds is
/// missing there ([`netns::link_presence`]).
async fn refuse_existing_resources(
    executor: &impl RuntimeCommandExecutor,
    paths: &[PathBuf],
    veth: Option<&str>,
    conflict: &str,
) -> io::Result<()> {
    for path in paths {
        if tokio::fs::try_exists(path).await? {
            return Err(io::Error::other(conflict.to_owned()));
        }
    }
    let Some(veth) = veth else {
        return Ok(());
    };
    match netns::link_presence(executor, veth).await {
        netns::LinkPresence::Absent => Ok(()),
        netns::LinkPresence::Present => Err(io::Error::other(conflict.to_owned())),
        netns::LinkPresence::Unknown(reason) => Err(io::Error::other(format!(
            "cannot confirm that {veth} is absent: {reason}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    /// #3089: sidecars stop in turn, and each gets the whole limit from
    /// when the one before it exited; one that never exits loses the
    /// network once its own limit is up.
    #[test]
    fn each_sidecar_in_turn_gets_the_whole_network_hold() {
        use super::{SIDECAR_NETWORK_HOLD_LIMIT as LIMIT, network_hold};
        let start = tokio::time::Instant::now();
        let first = network_hold(None, 2, start).expect("two run");
        let almost = start + LIMIT - Duration::from_secs(1);
        let still = network_hold(Some(first), 2, almost).expect("within the limit");
        // The first has exited: the second's own stop begins.
        let second = network_hold(Some(still), 1, almost).expect("one runs");
        assert!(network_hold(Some(second), 1, almost + LIMIT / 2).is_some());
        assert_eq!(network_hold(Some(second), 1, almost + LIMIT), None);
        assert_eq!(network_hold(Some(second), 0, almost), None, "none runs");
    }

    /// #1315 (review): stale runc state, whose process died or whose pid
    /// was reused, holds nothing; only the process runc started does.
    #[test]
    fn only_runc_state_naming_its_own_live_process_holds_a_network() {
        let state =
            br#"{"id":"web-0__sidecar-logs","init_process_pid":4242,"init_process_start":9001}"#;
        let start_of = |pid: u32| (pid == 4242).then_some(9001);
        assert!(super::runc_state_names_a_live_process(state, start_of));
        assert!(
            !super::runc_state_names_a_live_process(state, |_| None),
            "it died"
        );
        assert!(
            !super::runc_state_names_a_live_process(state, |_| Some(12)),
            "its pid was reused"
        );
        assert!(!super::runc_state_names_a_live_process(b"{}", start_of));
        assert!(!super::runc_state_names_a_live_process(
            b"not json",
            start_of
        ));
    }

    use super::{container_processes, launcher_read_patience, refuse_existing_resources};
    use crate::grill::command::{CommandOutput, RuntimeCommandExecutor};
    use std::io;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Duration;

    /// Answers every command with one fixed result, and records it.
    struct LinkShow {
        answer: Result<(i32, &'static str), io::ErrorKind>,
        queries: Mutex<Vec<String>>,
    }

    impl LinkShow {
        fn answering(answer: Result<(i32, &'static str), io::ErrorKind>) -> Self {
            Self {
                answer,
                queries: Mutex::new(Vec::new()),
            }
        }
    }

    impl RuntimeCommandExecutor for LinkShow {
        async fn output(&self, program: &str, arguments: &[&str]) -> io::Result<CommandOutput> {
            // A short, non-async critical section: never held across an await.
            self.queries
                .lock()
                .unwrap()
                .push(format!("{program} {}", arguments.join(" ")));
            let (code, stderr) = self.answer.map_err(io::Error::from)?;
            Ok(CommandOutput {
                exit_code: Some(code),
                stdout: Vec::new(),
                stderr: stderr.as_bytes().to_vec(),
            })
        }
    }

    const GONE: Result<(i32, &str), io::ErrorKind> = Ok((1, "Device \"veth-x\" does not exist.\n"));

    /// Under `unshare --net`, `/sys/class/net` lists another namespace's
    /// links, so a veth Bun's namespace still held looked absent there.
    /// `ip` answers for Bun's own namespace, and a veth it shows is a
    /// conflict.
    #[tokio::test]
    async fn a_veth_ip_shows_is_an_existing_resource() {
        let commands = LinkShow::answering(Ok((0, "")));
        let error = refuse_existing_resources(&commands, &[], Some("veth-x"), "conflict")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "conflict");
        assert_eq!(
            *commands.queries.lock().unwrap(),
            vec!["ip link show dev veth-x".to_string()]
        );
    }

    #[tokio::test]
    async fn a_veth_ip_says_does_not_exist_is_no_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let commands = LinkShow::answering(GONE);
        refuse_existing_resources(
            &commands,
            &[tmp.path().join("absent")],
            Some("veth-x"),
            "conflict",
        )
        .await
        .unwrap();
    }

    /// Any other answer from `ip` proves nothing, so the caller refuses
    /// rather than create over, or clean up past, a veth it can't see.
    #[tokio::test]
    async fn a_veth_ip_cannot_answer_for_refuses() {
        for answer in [
            Ok((255, "Cannot open netlink socket: Permission denied\n")),
            Err(io::ErrorKind::NotFound),
        ] {
            let commands = LinkShow::answering(answer);
            let error = refuse_existing_resources(&commands, &[], Some("veth-x"), "conflict")
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("cannot confirm"), "{error}");
            assert!(error.contains("veth-x"), "{error}");
        }
    }

    #[tokio::test]
    async fn an_existing_path_is_a_conflict_without_asking_ip() {
        let tmp = tempfile::tempdir().unwrap();
        let commands = LinkShow::answering(GONE);
        let paths: Vec<PathBuf> = vec![tmp.path().join("absent"), tmp.path().to_path_buf()];
        let error = refuse_existing_resources(&commands, &paths, Some("veth-x"), "conflict")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "conflict");
        assert!(commands.queries.lock().unwrap().is_empty());
    }

    /// A rootless runtime makes no host veth, so nothing asks `ip`.
    #[tokio::test]
    async fn no_veth_asks_nothing() {
        let commands = LinkShow::answering(Ok((0, "")));
        refuse_existing_resources(&commands, &[], None, "conflict")
            .await
            .unwrap();
        assert!(commands.queries.lock().unwrap().is_empty());
    }

    #[test]
    fn the_default_stop_confirmation_leaves_no_room_to_ask_again() {
        assert_eq!(
            launcher_read_patience(Duration::from_secs(10)),
            Duration::ZERO
        );
        assert_eq!(
            launcher_read_patience(Duration::from_secs(1)),
            Duration::ZERO
        );
    }

    #[test]
    fn a_longer_stop_confirmation_leaves_one_ask_and_a_runc_kill_unspent() {
        // 30 s, less one 6 s worst-case ask and the 5 s `runc kill` bound.
        assert_eq!(
            launcher_read_patience(Duration::from_secs(30)),
            Duration::from_secs(19)
        );
    }

    #[test]
    fn a_group_that_holds_the_launcher_names_only_the_init() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // The child shares this test's group, which holds the test itself.
        let named = container_processes(child.id(), std::process::id());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(named, vec![child.id()]);
    }
}
