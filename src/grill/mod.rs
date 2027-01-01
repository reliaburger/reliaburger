/// Container runtime interface.
///
/// Grill abstracts the container runtime (runc, Apple Container, or
/// a simple process fallback), providing container state management,
/// port allocation, cgroup configuration, and OCI spec generation.
#[cfg(target_os = "macos")]
pub mod apple;
pub mod archive;
pub mod btrfs;
mod bundle;
pub mod capture;
pub mod cgroup;
pub mod command;
pub mod exec_stream;
// Only runc stages host paths; the unit tests run everywhere.
#[cfg(any(target_os = "linux", test))]
pub mod host_mounts;
pub mod image;
pub mod image_config;
mod inventory;
#[cfg(target_os = "linux")]
pub mod kernel;
pub mod knobs;
pub mod mixed;
// Also exposed under the `ebpf` feature: the Lima-gated integration
// tests drive the agent's pre-start egress programming through a mock
// grill (a runtime whose `pid()` is `None`), which unit tests can't.
#[cfg(any(test, feature = "ebpf"))]
pub mod mock;
#[cfg(target_os = "linux")]
pub mod netns;
#[cfg(target_os = "linux")]
mod network_leases;
pub mod oci;
pub(crate) mod oci_pull;
pub mod port;
pub mod portmap;
pub mod process;
mod process_control;
// Only the exec-deadline nesting test reads it from outside.
#[cfg(test)]
pub(crate) use process_control::OWNER_ATTACH_TIMEOUT;
#[cfg(test)]
pub(crate) use process_control::OWNER_SOCKET_EXEC_TIMEOUT;
pub mod process_owner;
pub mod process_workload;
pub mod records;
#[cfg(target_os = "linux")]
mod rootfs;
#[cfg(target_os = "linux")]
pub mod rootless;
#[cfg(target_os = "linux")]
pub mod runc;
pub mod runc_intent;
pub mod runc_version;
pub mod seccomp;
pub mod snapshot;
pub mod state;
pub mod stop;
pub mod userns;
pub mod volume;
mod whiteout;
pub mod workload_groups;

use std::fmt;
use std::path::PathBuf;

use tokio::sync::mpsc;

pub use cgroup::{CgroupParams, cgroup_path, compute_cgroup_params, cpu_max_from_millicores};
pub use image::{ImageMirrors, ImageStore};
pub use oci::{OciSpec, generate_job_oci_spec, generate_oci_spec};
pub use port::{PortAllocator, PortError};
pub use process::ProcessGrill;
pub use state::ContainerState;

/// Unique identifier for a workload instance on this node.
///
/// The wrapped string is the instance's *canonical* form, which is
/// namespace-qualified so two apps of the same name in different
/// namespaces never collide (DEP1). Build it through
/// [`InstanceIdentity::instance_id`] rather than formatting by hand — the
/// raw string is opaque to everything that keys on it (the supervisor
/// map, on-disk records, container ids, netns names, identity dirs).
#[derive(Debug, Clone, Hash, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct InstanceId(pub String);

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The structured identity behind an [`InstanceId`].
///
/// An instance is uniquely identified by four parts:
///
/// - `namespace` — the namespace the app runs in (`default`, `payments`, …);
/// - `app` — the app (or job) name;
/// - `generation` — `Some(n)` for a canary/blue-green instance from deploy
///   generation `n`, or `None` for a steady-state instance;
/// - `ordinal` — the replica index within the app (`0`, `1`, …).
///
/// The canonical string form is
/// `{namespace}__{app}-{ordinal}` (steady state) or
/// `{namespace}__{app}-g{generation}-{ordinal}` (canary). The `__`
/// separator can never appear inside a namespace or app name — both are
/// DNS-1123 labels, which allow only `[a-z0-9-]` — so parsing the
/// namespace back out is unambiguous even when the app name itself
/// contains a hyphen. Generation-like app suffixes can still produce the same
/// string as another app's canary (for example `worker-g1` and generation 1 of
/// `worker`). Allocation must check the inventory's structured owner before
/// claiming an ID; parsing the text alone cannot disambiguate those tuples.
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct InstanceIdentity {
    /// Namespace the app runs in.
    pub namespace: String,
    /// App (or job) name.
    pub app: String,
    /// Deploy generation for a canary instance, or `None` for steady state.
    pub generation: Option<u64>,
    /// Replica index within the app.
    pub ordinal: u32,
}

/// The separator between the namespace prefix and the app-scoped suffix in
/// a canonical instance id. Two underscores because a single underscore is
/// already illegal in a DNS-1123 label, so this can't collide with any
/// real app or namespace name.
const NAMESPACE_SEPARATOR: &str = "__";

impl InstanceIdentity {
    /// A steady-state (non-canary) instance identity.
    pub fn new(namespace: impl Into<String>, app: impl Into<String>, ordinal: u32) -> Self {
        Self {
            namespace: namespace.into(),
            app: app.into(),
            generation: None,
            ordinal,
        }
    }

    /// A canary instance identity carrying its deploy generation.
    pub fn canary(
        namespace: impl Into<String>,
        app: impl Into<String>,
        generation: u64,
        ordinal: u32,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            app: app.into(),
            generation: Some(generation),
            ordinal,
        }
    }

    /// The app-scoped suffix (`{app}-{ordinal}` or `{app}-g{gen}-{ordinal}`),
    /// without the namespace prefix.
    fn app_suffix(&self) -> String {
        match self.generation {
            Some(generation) => format!("{}-g{generation}-{}", self.app, self.ordinal),
            None => format!("{}-{}", self.app, self.ordinal),
        }
    }

    /// The canonical, namespace-qualified [`InstanceId`].
    pub fn instance_id(&self) -> InstanceId {
        InstanceId(format!(
            "{}{NAMESPACE_SEPARATOR}{}",
            self.namespace,
            self.app_suffix()
        ))
    }

    /// Parse a canonical instance id back into its structured identity.
    ///
    /// Returns `None` for a string that isn't in canonical form, such as a
    /// bare `{app}-{ordinal}` with no namespace prefix.
    ///
    /// The suffix is ambiguous when an app name's last hyphenated segment
    /// looks like `g{digits}` (e.g. an app literally named `worker-g5`).
    /// Adoption instead checks the canonical ID against the record's separate
    /// `namespace`/`app_name` fields, so this heuristic only matters for a
    /// bare id parse.
    pub fn parse(id: &str) -> Option<Self> {
        let (namespace, suffix) = id.split_once(NAMESPACE_SEPARATOR)?;
        Self::parse_suffix(suffix, namespace)
    }

    /// Parse the app-scoped suffix (`{app}-{ordinal}` or
    /// `{app}-g{generation}-{ordinal}`) of a canonical id. The app name may
    /// itself contain hyphens.
    fn parse_suffix(suffix: &str, namespace: &str) -> Option<Self> {
        let (head, ordinal_part) = suffix.rsplit_once('-')?;
        let ordinal: u32 = ordinal_part.parse().ok()?;

        // Canary form: the segment before the ordinal is `g{generation}`.
        if let Some((app, gen_part)) = head.rsplit_once('-')
            && let Some(gen_str) = gen_part.strip_prefix('g')
            && let Ok(generation) = gen_str.parse::<u64>()
        {
            return Some(Self {
                namespace: namespace.to_string(),
                app: app.to_string(),
                generation: Some(generation),
                ordinal,
            });
        }

        Some(Self {
            namespace: namespace.to_string(),
            app: head.to_string(),
            generation: None,
            ordinal,
        })
    }
}

impl fmt::Display for InstanceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.instance_id())
    }
}

/// What a one-shot `exec` produced: its combined output and its exit code.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExecOutput {
    /// Standard output, then standard error.
    pub output: String,
    /// The command's own exit code. When `start_failure` is set, the code
    /// is the runtime's, not the command's: the command never ran.
    pub exit_code: i32,
    /// Why the command never started, when the runtime couldn't run it
    /// (#2830). Absent for a command that ran, whatever its exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_failure: Option<StartFailure>,
}

/// Why an exec's command never started: the runtime's `exec` of it failed,
/// so nothing of the command ran (#2830).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartFailure {
    /// The OS error `exec` returned (`ENOENT`, `EACCES`, ...), or `None`
    /// when the runtime failed before it got to `exec`.
    #[serde(default)]
    pub errno: Option<i32>,
    /// What went wrong, for a person: the error's own text, such as
    /// "No such file or directory" for `ENOENT`.
    pub reason: String,
}

impl StartFailure {
    /// A failure whose `exec` returned `errno`, with the system's text for
    /// it as the reason.
    pub fn from_errno(errno: i32) -> Self {
        StartFailure {
            errno: Some(errno),
            reason: nix::errno::Errno::from_raw(errno).desc().to_string(),
        }
    }

    /// Whether the command wasn't there: no such file at its path or on
    /// `PATH` (`ENOENT`, or `ENOTDIR` for a path through a file).
    pub fn not_found(&self) -> bool {
        matches!(self.errno, Some(nix::libc::ENOENT | nix::libc::ENOTDIR))
    }

    /// The code a shell exits with for this failure: 127 for a command it
    /// can't find, 126 for one it found but couldn't run.
    pub fn shell_exit_code(&self) -> u8 {
        if self.not_found() { 127 } else { 126 }
    }
}

/// Errors from Grill operations.
#[derive(Debug, thiserror::Error)]
pub enum GrillError {
    #[error("invalid state transition: {0}")]
    InvalidTransition(state::InvalidTransition),

    #[error("port allocation failed: {0}")]
    Port(PortError),

    #[error("container {instance} failed to start: {reason}")]
    StartFailed {
        instance: InstanceId,
        reason: String,
    },

    /// A stop signal or exit wait could not be completed safely.
    #[error("container {instance} failed to stop: {reason}")]
    StopFailed {
        instance: InstanceId,
        reason: String,
    },

    /// The runtime didn't answer a stop or kill request in time: a process
    /// owner stalled past its request timeout, or busy with another
    /// operation (#1902). It may or may not have sent the signal, and
    /// sending it again is harmless, so the caller may ask again.
    #[error("container {instance} stop request got no answer: {reason}")]
    StopUnanswered {
        instance: InstanceId,
        reason: String,
    },

    /// Runtime inspection could not establish the instance's current state.
    #[error("container {instance} state unavailable: {reason}")]
    StateUnavailable {
        instance: InstanceId,
        reason: String,
    },

    /// Durable launch inventory could not be established.
    #[error("runtime launch inventory unavailable: {reason}")]
    InventoryUnavailable {
        /// The evidence that could not be read or validated.
        reason: String,
    },

    /// The workload's executable can't run on this node (#881). Launching it
    /// again fails the same way until someone installs the binary or fixes
    /// the spec, so callers fail the instance instead of retrying.
    #[error("instance {instance} cannot launch: {problem}")]
    LaunchRefused {
        instance: InstanceId,
        problem: LaunchProblem,
    },

    #[error("container {instance} not found")]
    NotFound { instance: InstanceId },

    #[error("image pull failed: {0}")]
    ImagePull(image::ImageError),
    /// The instance's writer lease (#2114) couldn't be extended or ended.
    #[error("container {instance} writer lease: {reason}")]
    WriterLease {
        instance: InstanceId,
        reason: String,
    },

    /// No command of the instance holds a writer lease to extend or end
    /// (#3352): its start hasn't reached its owner yet, and takes its lease
    /// from Bun's book when it does, or its workload has already exited.
    /// Nothing runs under a lease, so there is nothing to do.
    #[error("container {instance} runs nothing under a writer lease")]
    NoLeaseHolder { instance: InstanceId },
}

crate::error_chain::cause_from!(
    GrillError::InvalidTransition(state::InvalidTransition),
    GrillError::Port(PortError),
    GrillError::ImagePull(image::ImageError),
);

/// Why a workload's executable can't run, found before launching it.
///
/// Its message is the reason `relish apps` and `relish wtf` show.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LaunchProblem {
    /// No file at the path, or no match on the workload's `PATH`.
    #[error("binary not found: {}", .0.display())]
    BinaryNotFound(PathBuf),
    /// The path names a directory, or a file without execute permission.
    #[error("binary not executable: {}", .0.display())]
    BinaryNotExecutable(PathBuf),
    /// The workload is a container, and this node's runtime runs only host
    /// processes (`--runtime process`, #914). An image needs a container
    /// runtime: the process runtime never pulls one, and running the app's
    /// `command` on the host instead would only pretend to run it.
    ///
    /// It carries the image: an app's or an init container's own (or, for
    /// an app with only a `command`, the root filesystem it would run in).
    #[error("needs a container runtime to run image {0}, and this node's runtime is process")]
    NeedsContainerRuntime(String),
    /// The image has nothing for this node's architecture (#3376), so its
    /// program couldn't execute here however often it was started.
    #[error(transparent)]
    NoBuildForNode(#[from] image::NoBuildForNode),
    /// The spec names nothing to execute.
    #[error("no command to run")]
    NoCommand,
    /// The spec carries runtime knobs (#1122), which only rootful runc
    /// applies. Starting the workload without them would pretend it got
    /// what it asked for, so the runtime refuses instead.
    #[error(
        "{knob} can't be applied: runtime knobs need rootful runc, and this node's runtime is {runtime}"
    )]
    RuntimeKnobsUnsupported {
        knob: knobs::KnobUse,
        runtime: &'static str,
    },
    /// A `PROVIDER[...]` env value couldn't be resolved (#1123). The launch
    /// fails closed: the instance never runs without its secret.
    #[error(transparent)]
    SecretUnavailable(#[from] crate::sesame::secret_provider::SecretResolutionError),
}

impl GrillError {
    /// Why this launch can never succeed as it stands, if that's what failed.
    pub fn launch_problem(&self) -> Option<&LaunchProblem> {
        match self {
            GrillError::LaunchRefused { problem, .. } => Some(problem),
            _ => None,
        }
    }

    /// A failed image pull for `instance`. An image with no build for this
    /// node is a refused launch, which isn't retried here; everything else
    /// is a pull that may work later.
    pub fn from_image(instance: &InstanceId, error: image::ImageError) -> Self {
        match error {
            image::ImageError::NoBuild(problem) => GrillError::LaunchRefused {
                instance: instance.clone(),
                problem: problem.into(),
            },
            error => GrillError::ImagePull(error),
        }
    }

    /// Whether this error says the workload's spec can't run as written,
    /// so another launch would fail the same way: a launch the runtime
    /// refused (a missing or unexecutable binary, nothing to run, or an image
    /// on a node whose runtime runs only host processes), an image reference
    /// that doesn't parse, or an image whose digest-verified config is
    /// invalid.
    ///
    /// Every other error is the runtime, the host or a registry failing
    /// (a pull, a runc call, disk, network setup), which a later attempt
    /// may get past. When it isn't clear which, the answer is `false`: a
    /// launch that never ran its command is safe to retry, and the retry
    /// is bounded by the job's `max_attempts` (#889). An image with no build
    /// for this node is one of those: a node of the architecture it was
    /// built for runs the task (#3376).
    pub fn refuses_spec(&self) -> bool {
        matches!(
            self,
            Self::LaunchRefused { .. }
                | Self::ImagePull(
                    image::ImageError::InvalidReference(_)
                        | image::ImageError::InvalidConfig { .. }
                )
        ) && !matches!(
            self.launch_problem(),
            Some(LaunchProblem::NoBuildForNode(_))
        )
    }
}

/// Non-secret identity of one original runtime execution generation.
#[derive(Debug, Clone, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct RuntimeGeneration(String);

impl TryFrom<String> for RuntimeGeneration {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        {
            return Err("invalid runtime generation fingerprint");
        }
        Ok(Self(value))
    }
}

impl RuntimeGeneration {
    /// Stable fingerprint for correlation, never an execution capability.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn process(token: &str) -> Self {
        Self::fingerprint(b"reliaburger/runtime-generation/process/v1\0", token)
    }

    pub(crate) fn runc(token: &str) -> Self {
        Self::fingerprint(b"reliaburger/runtime-generation/runc/v1\0", token)
    }

    fn fingerprint(domain: &[u8], token: &str) -> Self {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        digest.update(domain);
        digest.update(token.as_bytes());
        Self(hex::encode(digest.finish().as_ref()))
    }
}

/// Original execution behind a reported or published workload endpoint.
#[derive(Debug, Clone, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeExecution {
    /// Exact canonical runtime instance name, including deployment generation.
    pub instance_id: InstanceId,
    /// Non-secret fingerprint from that instance's original runtime intent.
    pub generation: RuntimeGeneration,
}

/// What Bun did with a host workload whose process owner had died (#3102).
///
/// The process runtime reports each one once, through
/// [`Grill::take_orphan_stops`], so the agent can record it as a cluster
/// event; the node's journal only ever had a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanStop {
    /// The launch whose owner died.
    pub instance: InstanceId,
    /// The workload's process group, as the dead owner recorded it.
    pub process_group: u32,
    /// Whether the workload got its stop signal first, or was killed at once.
    pub graceful: bool,
    /// What came of it.
    pub outcome: OrphanOutcome,
}

/// How stopping an orphaned host workload ended (#3102).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrphanOutcome {
    /// Its cgroup emptied and was removed, so the launch retired and the
    /// instance can start again.
    Killed {
        /// The workload cgroup it was stopped through.
        cgroup: std::path::PathBuf,
    },
    /// Bun couldn't stop it, so the workload may still run and the launch
    /// stays unretired.
    Refused {
        /// Why, in words an operator can act on.
        reason: String,
    },
}

/// A durable runtime launch, written before user code can execute.
#[derive(Debug, Clone)]
pub struct RuntimeLaunch {
    /// Identity derived from the original private runtime intent.
    pub generation: RuntimeGeneration,
    /// Canonical workload identity.
    pub instance_id: InstanceId,
    /// Specification committed for this generation. A retired generation,
    /// runc or process, keeps environment variable names only, so compare it
    /// with [`RuntimeLaunch::launched`], never `==`.
    pub spec: OciSpec,
    /// Original address hold or release receipt from the same durable runtime intent.
    /// Process runtimes have no reusable container address and return None.
    pub network_reference: Option<runc_intent::NetworkReferenceState>,
}

impl RuntimeLaunch {
    /// Whether this generation was launched from `spec`, even after its
    /// retirement scrubbed the environment values from the journal.
    pub fn launched(&self, spec: &OciSpec) -> bool {
        spec.matches_journal(&self.spec)
    }
}

/// The container runtime interface.
///
/// Abstracts the underlying container runtime. Implementations exist
/// for `runc` (Linux), Apple Container (macOS), and plain OS processes
/// (cross-platform fallback).
pub trait Grill: Send + Sync {
    /// Create a container from an OCI spec. Does not start it.
    fn create(
        &self,
        instance: &InstanceId,
        spec: &OciSpec,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send;

    /// Start a previously created container.
    fn start(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send;

    /// Send SIGTERM to the container. Returns immediately.
    fn stop(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send;

    /// Send SIGKILL to the container.
    fn kill(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send;

    /// Get the current state of a container.
    fn state(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<ContainerState, GrillError>> + Send;

    /// Whether the instance's process has exited, and nothing more.
    ///
    /// Status asks this to confirm that an instance the loop last saw alive
    /// still is. Unlike [`Grill::state`], it never supervises anything, so a
    /// runtime may answer it without queueing behind its own lifecycle work
    /// (#456). The default asks `state`.
    fn has_exited(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<bool, GrillError>> + Send {
        async move { Ok(self.state(instance).await? == ContainerState::Stopped) }
    }

    /// Attempt to adopt a previously started instance from its on-disk
    /// record (after a bun restart or self-upgrade exec).
    ///
    /// Returns `Ok(true)` if the instance is live and is now tracked by
    /// this runtime, `Ok(false)` if it is gone (the caller should delete
    /// the record and reschedule through the normal path). The default
    /// declines: runtimes without adoption support never adopt.
    fn adopt(
        &self,
        instance: &InstanceId,
        record: &records::InstanceRecord,
    ) -> impl std::future::Future<Output = Result<bool, GrillError>> + Send {
        let _ = (instance, record);
        std::future::ready(Ok(false))
    }

    /// Read the complete durable launch inventory, including launches without
    /// agent adoption records. `None` means this runtime cannot establish that
    /// inventory; it must never be interpreted as an empty inventory.
    fn launch_inventory(
        &self,
    ) -> impl std::future::Future<Output = Result<Option<Vec<RuntimeLaunch>>, GrillError>> + Send
    {
        std::future::ready(Ok(None))
    }

    /// Delete the durable metadata of an instance whose retirement is already
    /// proven: its ownership journal, routing record and their lock files.
    ///
    /// Refuses, deleting nothing, while the instance may still own a process,
    /// an address or any other resource. A later `create` of the same
    /// identity starts from nothing, as it would on a fresh node. Runtimes
    /// that keep no per-instance metadata do nothing.
    fn forget_retired(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send {
        let _ = instance;
        std::future::ready(Ok(()))
    }

    /// [`Grill::forget_retired`], for one known generation of a reused
    /// identity: it also refuses while the identity's current generation is
    /// any other, so a late request can't forget a successor's launch, such
    /// as an init container whose exit code a redeploy still has to read
    /// (#850).
    fn forget_retired_generation(
        &self,
        instance: &InstanceId,
        generation: &RuntimeGeneration,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send {
        let _ = (instance, generation);
        std::future::ready(Ok(()))
    }

    /// The generation of the instance's current launch, for a later
    /// [`Grill::forget_retired_generation`]. `None` when this runtime keeps
    /// no launch for it, or keeps no per-instance metadata at all.
    fn launch_generation(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<Option<RuntimeGeneration>, GrillError>> + Send
    {
        let _ = instance;
        std::future::ready(Ok(None))
    }

    /// Extend a running instance's writer lease (#2114) to `lease`'s expiry
    /// on the boot clock, for the epoch the instance runs at. Returns the expiry its workload owner now holds,
    /// which never moves earlier. A runtime whose owner can't enforce a
    /// lease refuses.
    fn renew_writer_lease(
        &self,
        instance: &InstanceId,
        lease: crate::moves::writer_lease::WriterLease,
    ) -> impl std::future::Future<Output = Result<u64, GrillError>> + Send {
        let _ = lease;
        std::future::ready(Err(GrillError::WriterLease {
            instance: instance.clone(),
            reason: "this runtime can't enforce a writer lease".into(),
        }))
    }

    /// End a running instance's writer lease now (#2114): its workload
    /// owner kills it, and no later grant revives the lease.
    fn revoke_writer_lease(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send {
        std::future::ready(Err(GrillError::WriterLease {
            instance: instance.clone(),
            reason: "this runtime can't enforce a writer lease".into(),
        }))
    }

    /// Identities this runtime keeps metadata for although no backend has a
    /// launch for them, so nothing they record can still run. Candidates for
    /// [`Grill::forget_retired`] at startup; most runtimes have none.
    fn unlaunched_metadata(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<InstanceId>, GrillError>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    /// Hold a rootful address before discovery publication. Unsupported adapters
    /// return None; the production recovery profile must require this capability.
    fn retain_network_reference(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<Option<runc_intent::NetworkReference>, GrillError>>
    + Send {
        let _ = instance;
        std::future::ready(Ok(None))
    }

    /// Read an outstanding discovery reference independently of execution state.
    fn network_reference(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<Option<runc_intent::NetworkReference>, GrillError>>
    + Send {
        let _ = instance;
        std::future::ready(Ok(None))
    }

    /// Confirm withdrawal of every route naming this exact original address.
    /// Callers must retain the reference on any failed or uncertain withdrawal.
    fn release_network_reference(
        &self,
        reference: &runc_intent::NetworkReference,
    ) -> impl std::future::Future<Output = Result<(), GrillError>> + Send {
        std::future::ready(Err(GrillError::StateUnavailable {
            instance: reference.instance_id.clone(),
            reason: "runtime cannot release a discovery reference".into(),
        }))
    }

    /// Whether the runtime still holds `instance`'s network for a sidecar
    /// running in it (#1315): the instance's own exit is confirmed, but on
    /// rootful runc its namespace, interface and address stay until its
    /// sidecars have exited, and asking for it again afterwards releases
    /// them. Retirement doesn't forget an instance while this holds.
    fn holds_network_for_sidecars(
        &self,
        _instance: &InstanceId,
    ) -> impl std::future::Future<Output = bool> + Send {
        std::future::ready(false)
    }

    /// Which runtime kind this grill starts instances with. Recorded in
    /// instance records so adoption is routed to the right runtime.
    fn runtime_kind(&self) -> records::RuntimeKind {
        records::RuntimeKind::Process
    }

    /// The backend selected by the validated workload's execution kind.
    fn runtime_kind_for_host(&self, _host: bool) -> records::RuntimeKind {
        self.runtime_kind()
    }
    fn runtime_kind_for(&self, spec: &OciSpec) -> records::RuntimeKind {
        self.runtime_kind_for_host(spec.host_process)
    }
    /// Whether recovery can route an original backend without a fallback.
    fn supports_runtime(&self, kind: records::RuntimeKind) -> bool {
        self.runtime_kind() == kind
    }
    /// Whether this runtime runs containers, which an image app needs
    /// (#914). The process runtime runs host workloads only.
    fn runs_containers(&self) -> bool {
        self.runtime_kind_for_host(false) != records::RuntimeKind::Process
    }
    /// Whether this runtime applies an app's runtime knobs (#1122): added
    /// capabilities, sysctls and devices. Only rootful runc does; every
    /// other runtime refuses a spec that carries them.
    fn applies_runtime_knobs(&self) -> bool {
        false
    }
    /// Whether a container can join another's network namespace, as an
    /// app's sidecars join its instance's (#1120): a spec whose network
    /// namespace names a path ([`OciSpec::joined_network`]). Rootful runc
    /// can. The default declines: the process runtime has no namespace to
    /// share, and an Apple Container VM has its own network stack.
    fn shares_network_namespaces(&self) -> bool {
        false
    }
    /// Whether this runtime can run an app with a standby (#3284): its
    /// workload owner enforces the app's writer lease (#2114), and the app
    /// dies with its owner, so an owner the OOM killer took can't leave it
    /// writing past its lease. Rootful runc's guardian kills the
    /// container's cgroup (#3269), and an owned host process on rootful
    /// cgroup v2 Linux runs in a cgroup the guardian empties the same way.
    /// The default declines: rootless runc has no cgroup to kill, Apple
    /// Container has no workload owner, and a host process outside a
    /// cgroup of its own has only the parent-death signal, which misses its
    /// children.
    fn enforces_writer_lease(&self) -> bool {
        false
    }
    /// Per-workload enforcement: whether this workload's process will run in
    /// the cgroup its spec names, so the agent can bind policy to it first.
    fn honours_cgroup_path_for(&self, spec: &OciSpec) -> bool {
        if spec.host_process {
            self.places_host_processes()
        } else {
            self.honours_cgroup_path()
        }
    }

    /// Whether host commands (`exec`/`script`) start inside the cgroup their
    /// spec names, which lets namespace isolation hold them too. Only the
    /// owned process runtime on rootful cgroup v2 Linux does.
    fn places_host_processes(&self) -> bool {
        false
    }

    /// Owned rootful host backend capable of bounded native command executors.
    #[cfg(target_os = "linux")]
    fn host_executor_runtime(&self) -> Option<ProcessGrill> {
        None
    }

    /// Rootful owned runtime capable of the private reusable command protocol.
    #[cfg(target_os = "linux")]
    fn reusable_runtime(&self) -> Option<runc::RuncGrill> {
        None
    }

    /// Whether this runtime places workloads into the cgroup v2 path in
    /// the OCI spec (`cgroupsPath`). When true, the agent can create the
    /// cgroup directory itself, program the eBPF egress maps against its
    /// inode *before* `start`, and close the start-window during which a
    /// workload would otherwise run unpoliced. The default declines:
    /// process/VM runtimes run workloads elsewhere.
    fn honours_cgroup_path(&self) -> bool {
        false
    }

    /// Base path of an instance's on-disk log files (`{stem}.stdout` /
    /// `{stem}.stderr`), when the runtime captures to files. `None` for
    /// in-memory capture.
    fn log_stem(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Option<std::path::PathBuf>> + Send {
        let _ = instance;
        std::future::ready(None)
    }

    /// Snapshot rootless userspace-network ownership for an adoption record.
    fn rootless_network_record(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Option<records::RootlessNetworkRecord>> + Send {
        let _ = instance;
        std::future::ready(None)
    }

    /// Return the verified live workload's cgroup v2 identity, when supported.
    /// A launcher PID is not a workload cgroup. Unavailable or conflicting
    /// ownership returns an error; unsupported runtimes return `None`.
    fn workload_cgroup(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<Option<u64>, GrillError>> + Send {
        let _ = instance;
        std::future::ready(Ok(None))
    }

    /// Get the OS process ID for an instance, if available.
    ///
    /// Returns `Ok(None)` when the instance has no process, and for runtimes
    /// where the PID isn't directly visible (e.g. containers running inside
    /// VMs). Runc reports its owned launcher here; use `workload_cgroup` for
    /// verified container network attribution. An error means the runtime
    /// couldn't say, which is not the same as "no process" (#358).
    fn pid(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<Option<u32>, GrillError>> + Send {
        let _ = instance;
        std::future::ready(Ok(None))
    }

    /// The processes a Smoker pause freezes and its resume thaws: the
    /// workload's own (#2079).
    ///
    /// Most runtimes run the workload as the process `pid` names, so this
    /// defaults to that one. Runc's `pid` is its `runc run` launcher, and
    /// freezing that leaves the container running, so runc names the
    /// container's processes instead. Empty when the instance has no
    /// process; an error means the runtime couldn't say.
    fn workload_pids(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<Vec<u32>, GrillError>> + Send {
        async move { Ok(self.pid(instance).await?.into_iter().collect()) }
    }

    /// Take what this runtime did, since the last call, with workloads
    /// whose process owner had died (#3102). Each is reported once, and a
    /// refusal only once per workload however often it's asked again.
    /// Runtimes without process owners have nothing to report.
    fn take_orphan_stops(&self) -> Vec<OrphanStop> {
        Vec::new()
    }

    /// Get the runtime-assigned IP of a running instance's container, if any.
    ///
    /// Runtimes with per-container networking (runc netns, Apple container)
    /// return the address the workload actually listens on. The default
    /// returns `None`; callers then fall back to loopback, which is correct
    /// for process/host-networked runtimes.
    fn container_ip(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Option<std::net::Ipv4Addr>> + Send {
        let _ = instance;
        std::future::ready(None)
    }

    /// Get the exit code of a stopped instance.
    ///
    /// `Ok(None)` if the instance hasn't exited, doesn't exist, or the
    /// runtime doesn't track exit codes. `Err` if the runtime couldn't
    /// tell (#389), which never means "no exit code".
    fn exit_code(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<Option<i32>, GrillError>> + Send {
        let _ = instance;
        std::future::ready(Ok(None))
    }

    /// Get captured logs for an instance.
    ///
    /// Returns whatever output the runtime has captured. The default
    /// returns an empty string for runtimes that don't capture logs.
    fn logs(
        &self,
        instance: &InstanceId,
    ) -> impl std::future::Future<Output = Result<String, GrillError>> + Send {
        let _ = instance;
        std::future::ready(Ok(String::new()))
    }

    /// Stream logs for an instance.
    ///
    /// Sends every captured line over the channel, then new lines as they
    /// are produced. File-backed runtimes start each capture file at its
    /// offset in `resume` (byte 0 when it has none, or when the file is now
    /// shorter than the offset) and tag each line with its capture position,
    /// so a restarted agent neither re-reads nor re-ingests what the log
    /// store already holds. The default does nothing (stream closes
    /// immediately). Runtimes that support streaming override this.
    fn follow_logs(
        &self,
        instance: &InstanceId,
        lines_tx: mpsc::Sender<crate::ketchup::types::CapturedLine>,
        resume: &crate::ketchup::types::CaptureOffsets,
    ) -> impl std::future::Future<Output = ()> + Send {
        let _ = (instance, lines_tx, resume);
        std::future::ready(())
    }

    /// Execute a command in the context of a running instance.
    ///
    /// Runs the given command and returns its combined stdout/stderr
    /// output and exit code. For process-based runtimes this spawns a new
    /// process; for container runtimes it enters the container's namespaces.
    /// A command that ran and exited non-zero is `Ok`: only failing to run
    /// it is an error.
    fn exec(
        &self,
        instance: &InstanceId,
        command: &[String],
    ) -> impl std::future::Future<Output = Result<ExecOutput, GrillError>> + Send {
        let _ = (instance, command);
        std::future::ready(Err(GrillError::NotFound {
            instance: InstanceId("exec not supported".to_string()),
        }))
    }

    /// Start a streaming exec in a running instance: output arrives as the
    /// command writes it, stdin and terminal resizes go in, and the last
    /// event is its exit (#710).
    ///
    /// The command runs where a one-shot [`Grill::exec`] would, with the same
    /// environment. Dropping the returned session kills it. The default
    /// refuses: a runtime that can stream overrides this.
    fn attach(
        &self,
        instance: &InstanceId,
        request: &exec_stream::AttachRequest,
    ) -> impl std::future::Future<Output = Result<exec_stream::ExecSession, GrillError>> + Send
    {
        let _ = request;
        std::future::ready(Err(GrillError::StartFailed {
            instance: instance.clone(),
            reason: "this runtime can't stream an exec".to_string(),
        }))
    }
}

/// Runtime-selected Grill implementation.
///
/// Since `Grill` uses `impl Future` return types (not `dyn`-safe),
/// we can't use trait objects. This enum dispatches to the concrete
/// implementation selected at startup.
#[derive(Clone)]
pub enum AnyGrill {
    /// Cross-platform process-based runtime.
    Process(ProcessGrill),
    /// Linux runc-based container runtime.
    #[cfg(target_os = "linux")]
    Runc(runc::RuncGrill),
    /// Per-workload runc and owned host-process execution.
    #[cfg(target_os = "linux")]
    Mixed(mixed::MixedGrill<runc::RuncGrill>),
    /// macOS Apple Container runtime.
    #[cfg(target_os = "macos")]
    Apple(apple::AppleContainerGrill),
}

impl AnyGrill {
    /// Remove what a crash or power loss left under the process runtime's
    /// owners, as [`ProcessGrill::remove_owner_leftovers`] describes, and
    /// the runc runtime's `ip -batch` files, as
    /// [`runc::RuncGrill::remove_owner_leftovers`] does. Bun calls it once
    /// at startup, before recovery.
    pub async fn remove_owner_leftovers(&self) -> std::io::Result<()> {
        match self {
            Self::Process(runtime) => runtime.remove_owner_leftovers().await,
            #[cfg(target_os = "linux")]
            Self::Runc(runtime) => runtime.remove_owner_leftovers().await,
            #[cfg(target_os = "linux")]
            Self::Mixed(runtime) => {
                // Each tidies its own directories, whatever the other found.
                let container = runtime.container().remove_owner_leftovers().await;
                let host = runtime.host().remove_owner_leftovers().await;
                container.and(host)
            }
            #[allow(unreachable_patterns)]
            _ => Ok(()),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn runc_runtime(&self) -> Option<&runc::RuncGrill> {
        match self {
            Self::Runc(g) => Some(g),
            Self::Mixed(g) => Some(g.container()),
            _ => None,
        }
    }
    #[cfg(target_os = "linux")]
    pub fn with_host_processes(
        container: runc::RuncGrill,
        instances: &std::path::Path,
        executable: std::path::PathBuf,
    ) -> Self {
        Self::Mixed(mixed::MixedGrill::new(
            container,
            ProcessGrill::with_owner(instances.to_path_buf(), executable),
            instances.join("runtime-routes"),
        ))
    }
    pub(crate) async fn tail_snapshot(&self, instance: &InstanceId) -> capture::TailSnapshot {
        if let Self::Process(runtime) = self {
            return runtime.tail_snapshot(instance).await;
        }
        if let Some(stem) = self.log_stem(instance).await {
            capture::TailSnapshot::files(&stem).await
        } else {
            Default::default()
        }
    }

    /// The runtime's image-store handle, when the runtime pulls OCI
    /// images itself (runc). Lets the binary install the cluster P2P
    /// image source after the cluster subsystems start — the runtime
    /// is selected long before the registry and catalog exist.
    pub fn image_store(&self) -> Option<ImageStore> {
        match self {
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => Some(g.image_store().clone()),
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => Some(g.container().image_store().clone()),
            _ => None,
        }
    }
}

impl Grill for AnyGrill {
    fn runtime_kind_for_host(&self, host: bool) -> records::RuntimeKind {
        let _ = host;
        #[cfg(target_os = "linux")]
        if let Self::Mixed(g) = self {
            return g.runtime_kind_for_host(host);
        }
        self.runtime_kind()
    }
    fn supports_runtime(&self, kind: records::RuntimeKind) -> bool {
        #[cfg(target_os = "linux")]
        if let Self::Mixed(g) = self {
            return g.supports_runtime(kind);
        }
        self.runtime_kind() == kind
    }
    async fn create(&self, instance: &InstanceId, spec: &OciSpec) -> Result<(), GrillError> {
        // Apple Container has no workload owner to enforce a writer lease
        // (#2114), so it can't run an app with a standby.
        #[cfg(target_os = "macos")]
        if spec.writer_lease && matches!(self, AnyGrill::Apple(_)) {
            return Err(GrillError::StartFailed {
                instance: instance.clone(),
                reason: "an app with a standby needs a runtime whose workload owner enforces \
                         its writer lease; Apple Container has none"
                    .into(),
            });
        }
        match self {
            AnyGrill::Process(g) => g.create(instance, spec).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.create(instance, spec).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.create(instance, spec).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.create(instance, spec).await,
        }
    }

    async fn start(&self, instance: &InstanceId) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(g) => g.start(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.start(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.start(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.start(instance).await,
        }
    }

    async fn renew_writer_lease(
        &self,
        instance: &InstanceId,
        lease: crate::moves::writer_lease::WriterLease,
    ) -> Result<u64, GrillError> {
        match self {
            AnyGrill::Process(g) => g.renew_writer_lease(instance, lease).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.renew_writer_lease(instance, lease).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.renew_writer_lease(instance, lease).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.renew_writer_lease(instance, lease).await,
        }
    }

    async fn revoke_writer_lease(&self, instance: &InstanceId) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(g) => g.revoke_writer_lease(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.revoke_writer_lease(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.revoke_writer_lease(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.revoke_writer_lease(instance).await,
        }
    }

    async fn stop(&self, instance: &InstanceId) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(g) => g.stop(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.stop(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.stop(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.stop(instance).await,
        }
    }

    async fn kill(&self, instance: &InstanceId) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(g) => g.kill(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.kill(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.kill(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.kill(instance).await,
        }
    }

    async fn state(&self, instance: &InstanceId) -> Result<ContainerState, GrillError> {
        match self {
            AnyGrill::Process(g) => g.state(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.state(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.state(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.state(instance).await,
        }
    }

    async fn has_exited(&self, instance: &InstanceId) -> Result<bool, GrillError> {
        match self {
            AnyGrill::Process(g) => g.has_exited(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.has_exited(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.has_exited(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.has_exited(instance).await,
        }
    }

    async fn adopt(
        &self,
        instance: &InstanceId,
        record: &records::InstanceRecord,
    ) -> Result<bool, GrillError> {
        match self {
            AnyGrill::Process(g) => g.adopt(instance, record).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.adopt(instance, record).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.adopt(instance, record).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.adopt(instance, record).await,
        }
    }

    async fn launch_inventory(&self) -> Result<Option<Vec<RuntimeLaunch>>, GrillError> {
        match self {
            AnyGrill::Process(g) => g.launch_inventory().await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.launch_inventory().await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.launch_inventory().await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.launch_inventory().await,
        }
    }

    async fn forget_retired(&self, instance: &InstanceId) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(g) => g.forget_retired(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.forget_retired(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.forget_retired(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.forget_retired(instance).await,
        }
    }

    async fn forget_retired_generation(
        &self,
        instance: &InstanceId,
        generation: &RuntimeGeneration,
    ) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(g) => g.forget_retired_generation(instance, generation).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.forget_retired_generation(instance, generation).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.forget_retired_generation(instance, generation).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.forget_retired_generation(instance, generation).await,
        }
    }

    async fn launch_generation(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<RuntimeGeneration>, GrillError> {
        match self {
            AnyGrill::Process(g) => g.launch_generation(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.launch_generation(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.launch_generation(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.launch_generation(instance).await,
        }
    }

    async fn unlaunched_metadata(&self) -> Result<Vec<InstanceId>, GrillError> {
        match self {
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.unlaunched_metadata().await,
            _ => Ok(Vec::new()),
        }
    }

    async fn retain_network_reference(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<runc_intent::NetworkReference>, GrillError> {
        match self {
            AnyGrill::Process(runtime) => runtime.retain_network_reference(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(runtime) => runtime.retain_network_reference(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(runtime) => runtime.retain_network_reference(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(runtime) => runtime.retain_network_reference(instance).await,
        }
    }

    async fn network_reference(
        &self,
        instance: &InstanceId,
    ) -> Result<Option<runc_intent::NetworkReference>, GrillError> {
        match self {
            AnyGrill::Process(runtime) => runtime.network_reference(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(runtime) => runtime.network_reference(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(runtime) => runtime.network_reference(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(runtime) => runtime.network_reference(instance).await,
        }
    }

    async fn release_network_reference(
        &self,
        reference: &runc_intent::NetworkReference,
    ) -> Result<(), GrillError> {
        match self {
            AnyGrill::Process(runtime) => runtime.release_network_reference(reference).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(runtime) => runtime.release_network_reference(reference).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(runtime) => runtime.release_network_reference(reference).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(runtime) => runtime.release_network_reference(reference).await,
        }
    }

    fn runtime_kind(&self) -> records::RuntimeKind {
        match self {
            AnyGrill::Process(_) => records::RuntimeKind::Process,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(_) => records::RuntimeKind::Runc,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(_) => records::RuntimeKind::Runc,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(_) => records::RuntimeKind::Apple,
        }
    }

    #[cfg(target_os = "linux")]
    fn host_executor_runtime(&self) -> Option<ProcessGrill> {
        match self {
            Self::Process(runtime) => runtime.host_executor_runtime(),
            Self::Mixed(runtime) => runtime.host_executor_runtime(),
            _ => None,
        }
    }
    #[cfg(target_os = "linux")]
    fn reusable_runtime(&self) -> Option<runc::RuncGrill> {
        match self {
            Self::Runc(runtime) => runtime.reusable_runtime(),
            Self::Mixed(runtime) => runtime.reusable_runtime(),
            _ => None,
        }
    }
    fn honours_cgroup_path(&self) -> bool {
        match self {
            AnyGrill::Process(_) => false,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.honours_cgroup_path(),
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.honours_cgroup_path(),
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(_) => false,
        }
    }
    fn applies_runtime_knobs(&self) -> bool {
        match self {
            AnyGrill::Process(_) => false,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.applies_runtime_knobs(),
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.applies_runtime_knobs(),
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(_) => false,
        }
    }
    fn shares_network_namespaces(&self) -> bool {
        match self {
            AnyGrill::Process(_) => false,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.shares_network_namespaces(),
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.shares_network_namespaces(),
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(_) => false,
        }
    }
    fn enforces_writer_lease(&self) -> bool {
        match self {
            AnyGrill::Process(g) => g.enforces_writer_lease(),
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.enforces_writer_lease(),
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.enforces_writer_lease(),
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(_) => false,
        }
    }
    fn places_host_processes(&self) -> bool {
        match self {
            AnyGrill::Process(g) => g.places_host_processes(),
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(_) => false,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.places_host_processes(),
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(_) => false,
        }
    }

    async fn log_stem(&self, instance: &InstanceId) -> Option<std::path::PathBuf> {
        match self {
            AnyGrill::Process(g) => g.log_stem(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.log_stem(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.log_stem(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.log_stem(instance).await,
        }
    }

    async fn rootless_network_record(
        &self,
        instance: &InstanceId,
    ) -> Option<records::RootlessNetworkRecord> {
        match self {
            AnyGrill::Process(g) => g.rootless_network_record(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.rootless_network_record(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.rootless_network_record(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.rootless_network_record(instance).await,
        }
    }

    async fn pid(&self, instance: &InstanceId) -> Result<Option<u32>, GrillError> {
        match self {
            AnyGrill::Process(g) => g.pid(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.pid(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.pid(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.pid(instance).await,
        }
    }

    async fn holds_network_for_sidecars(&self, instance: &InstanceId) -> bool {
        match self {
            AnyGrill::Process(g) => g.holds_network_for_sidecars(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.holds_network_for_sidecars(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.holds_network_for_sidecars(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.holds_network_for_sidecars(instance).await,
        }
    }

    async fn workload_cgroup(&self, instance: &InstanceId) -> Result<Option<u64>, GrillError> {
        match self {
            AnyGrill::Process(g) => g.workload_cgroup(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.workload_cgroup(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.workload_cgroup(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.workload_cgroup(instance).await,
        }
    }

    async fn workload_pids(&self, instance: &InstanceId) -> Result<Vec<u32>, GrillError> {
        match self {
            AnyGrill::Process(g) => g.workload_pids(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.workload_pids(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.workload_pids(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.workload_pids(instance).await,
        }
    }

    fn take_orphan_stops(&self) -> Vec<OrphanStop> {
        match self {
            AnyGrill::Process(g) => g.take_orphan_stops(),
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.take_orphan_stops(),
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.take_orphan_stops(),
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.take_orphan_stops(),
        }
    }

    async fn container_ip(&self, instance: &InstanceId) -> Option<std::net::Ipv4Addr> {
        match self {
            AnyGrill::Process(g) => g.container_ip(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.container_ip(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.container_ip(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.container_ip(instance).await,
        }
    }

    async fn exit_code(&self, instance: &InstanceId) -> Result<Option<i32>, GrillError> {
        match self {
            AnyGrill::Process(g) => g.exit_code(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.exit_code(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.exit_code(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.exit_code(instance).await,
        }
    }

    async fn logs(&self, instance: &InstanceId) -> Result<String, GrillError> {
        match self {
            AnyGrill::Process(g) => g.logs(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.logs(instance).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.logs(instance).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.logs(instance).await,
        }
    }

    async fn follow_logs(
        &self,
        instance: &InstanceId,
        lines_tx: mpsc::Sender<crate::ketchup::types::CapturedLine>,
        resume: &crate::ketchup::types::CaptureOffsets,
    ) {
        match self {
            AnyGrill::Process(g) => g.follow_logs(instance, lines_tx, resume).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.follow_logs(instance, lines_tx, resume).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.follow_logs(instance, lines_tx, resume).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.follow_logs(instance, lines_tx, resume).await,
        }
    }

    async fn exec(
        &self,
        instance: &InstanceId,
        command: &[String],
    ) -> Result<ExecOutput, GrillError> {
        match self {
            AnyGrill::Process(g) => g.exec(instance, command).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.exec(instance, command).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.exec(instance, command).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.exec(instance, command).await,
        }
    }

    async fn attach(
        &self,
        instance: &InstanceId,
        request: &exec_stream::AttachRequest,
    ) -> Result<exec_stream::ExecSession, GrillError> {
        match self {
            AnyGrill::Process(g) => g.attach(instance, request).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Runc(g) => g.attach(instance, request).await,
            #[cfg(target_os = "linux")]
            AnyGrill::Mixed(g) => g.attach(instance, request).await,
            #[cfg(target_os = "macos")]
            AnyGrill::Apple(g) => g.attach(instance, request).await,
        }
    }
}

/// Which runtime `detect_runtime` found on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedRuntime {
    /// Native processes; no container runtime is available.
    Process,
    /// Runc is installed; `rootless` says whether Bun lacks root.
    #[cfg(target_os = "linux")]
    Runc {
        /// Whether Bun runs without root and needs user namespaces.
        rootless: bool,
    },
}

/// Auto-detect the best available runtime.
///
/// On Linux, selects runc when installed. Otherwise selects native processes.
/// For 0.1.0, macOS containers use managed Linux VMs; the direct Apple adapter
/// is excluded pending daemon-command recovery. The caller builds the runtime
/// with its configured storage and owner executable.
pub async fn detect_runtime() -> DetectedRuntime {
    #[cfg(target_os = "linux")]
    if which_exists("runc").await {
        return DetectedRuntime::Runc {
            rootless: rootless::is_rootless(),
        };
    }
    DetectedRuntime::Process
}

/// Check if a binary exists in PATH.
#[cfg(target_os = "linux")]
async fn which_exists(name: &str) -> bool {
    tokio::process::Command::new("which")
        .arg(name)
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    /// #3376: an app stops there with the reason, as with any launch this
    /// node refuses; a task may still run on a node of the right kind.
    #[test]
    fn an_image_with_no_build_for_the_node_refuses_the_launch_but_not_the_spec() {
        use super::image::{ImageError, NoBuildForNode};
        let instance = InstanceId("default__web-0".into());
        let problem = NoBuildForNode {
            image: "web:v1".into(),
            platform: "linux/arm64".into(),
            offered: vec!["linux/amd64".into()],
        };
        let error = GrillError::from_image(&instance, ImageError::NoBuild(problem.clone()));
        assert_eq!(
            error.launch_problem(),
            Some(&LaunchProblem::NoBuildForNode(problem))
        );
        assert!(!error.refuses_spec());

        let failed =
            GrillError::from_image(&instance, ImageError::Io(std::io::Error::other("disk")));
        assert!(failed.launch_problem().is_none());
    }

    #[test]
    fn only_an_unusable_spec_refuses_a_launch() {
        use super::image::ImageError;
        let instance = InstanceId("default__job-0".into());
        let refused = |problem| GrillError::LaunchRefused {
            instance: instance.clone(),
            problem,
        };
        let refusals = [
            GrillError::ImagePull(ImageError::InvalidReference("no tag".into())),
            GrillError::ImagePull(ImageError::InvalidConfig {
                digest: "sha256:00".into(),
                reason: "not JSON".into(),
            }),
            // The runtime's own launch refusals (#881, #914) are the spec's
            // fault too, so a task is refused rather than retried (#889).
            refused(LaunchProblem::BinaryNotFound("/missing".into())),
            refused(LaunchProblem::BinaryNotExecutable("/etc".into())),
            refused(LaunchProblem::NeedsContainerRuntime("busybox:1.36".into())),
            refused(LaunchProblem::NoCommand),
        ];
        for error in &refusals {
            assert!(error.refuses_spec(), "{error}");
        }
        let transient = [
            GrillError::ImagePull(ImageError::ManifestPull {
                image: "busybox".into(),
                reason: "registry leader refused proposal: 503 Service Unavailable".into(),
            }),
            GrillError::ImagePull(ImageError::LayerPull {
                digest: "sha256:00".into(),
                reason: "connection reset".into(),
            }),
            GrillError::ImagePull(ImageError::DigestMismatch {
                digest: "sha256:00".into(),
                expected: "a".into(),
                actual: "b".into(),
            }),
            GrillError::ImagePull(ImageError::UnpackFailed {
                digest: "sha256:00".into(),
                reason: "No space left on device".into(),
            }),
            GrillError::ImagePull(ImageError::Io(std::io::Error::other("disk"))),
            GrillError::StartFailed {
                instance: instance.clone(),
                reason: "runc create: exit status 1".into(),
            },
            GrillError::StateUnavailable {
                instance: instance.clone(),
                reason: "runtime command did not finish within 5s".into(),
            },
            GrillError::InventoryUnavailable {
                reason: "journal unreadable".into(),
            },
            GrillError::NotFound { instance },
        ];
        for error in &transient {
            assert!(!error.refuses_spec(), "{error}");
        }
    }

    #[test]
    fn runtime_generation_wire_values_require_canonical_fingerprints() {
        let original = RuntimeGeneration::process("private-generation");
        let json = serde_json::to_string(&original).unwrap();
        assert_eq!(
            serde_json::from_str::<RuntimeGeneration>(&json).unwrap(),
            original
        );
        for invalid in [
            String::new(),
            "private-owner-token".into(),
            "A".repeat(64),
            "g".repeat(64),
            "a".repeat(65),
        ] {
            assert!(
                serde_json::from_value::<RuntimeGeneration>(serde_json::json!(invalid)).is_err()
            );
        }
    }

    #[test]
    fn runtime_generation_fingerprints_never_expose_or_confuse_owner_tokens() {
        let token = "1234567890abcdef1234567890abcdef";
        let process = super::RuntimeGeneration::process(token);
        let runc = super::RuntimeGeneration::runc(token);
        assert_ne!(process.as_str(), token);
        assert_ne!(runc.as_str(), token);
        assert_ne!(process, runc);
        assert_eq!(process, super::RuntimeGeneration::process(token));
        assert_ne!(
            process,
            super::RuntimeGeneration::process("abcdef1234567890abcdef1234567890")
        );
    }

    use super::*;

    #[test]
    fn steady_state_id_is_namespace_qualified() {
        let id = InstanceIdentity::new("default", "api", 0).instance_id();
        assert_eq!(id.0, "default__api-0");
    }

    #[test]
    fn canary_id_carries_the_generation() {
        let id = InstanceIdentity::canary("payments", "api", 5, 2).instance_id();
        assert_eq!(id.0, "payments__api-g5-2");
    }

    #[test]
    fn same_app_in_two_namespaces_does_not_collide() {
        let a = InstanceIdentity::new("default", "api", 0).instance_id();
        let b = InstanceIdentity::new("payments", "api", 0).instance_id();
        assert_ne!(a, b);
    }

    #[test]
    fn parse_round_trips_steady_state() {
        let ident = InstanceIdentity::new("default", "api", 3);
        let parsed = InstanceIdentity::parse(&ident.instance_id().0).expect("parses");
        assert_eq!(parsed, ident);
    }

    #[test]
    fn parse_round_trips_canary() {
        let ident = InstanceIdentity::canary("payments", "web", 12, 4);
        let parsed = InstanceIdentity::parse(&ident.instance_id().0).expect("parses");
        assert_eq!(parsed, ident);
    }

    #[test]
    fn parse_round_trips_hyphenated_app_name() {
        let ident = InstanceIdentity::new("team-a", "my-web-app", 1);
        let parsed = InstanceIdentity::parse(&ident.instance_id().0).expect("parses");
        assert_eq!(parsed, ident);
        assert_eq!(parsed.namespace, "team-a");
        assert_eq!(parsed.app, "my-web-app");
    }

    #[test]
    fn parse_rejects_bare_id_without_namespace() {
        assert!(InstanceIdentity::parse("api-0").is_none());
    }
}
