/// OCI runtime specification generation.
///
/// Generates a simplified OCI runtime spec from a `config::AppSpec`.
/// We define our own types rather than importing the full OCI spec
/// crate, because we only need a subset and want control over the
/// serialisation and derives.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::app::AppSpec;
use crate::config::job::JobSpec;
use crate::config::types::{EnvValue, ResourceRange};
use crate::grill::cgroup;

/// The root a host workload (`exec` or `script`) runs in: the node's own
/// filesystem, not an image. An init container of a host app inherits it.
pub const HOST_ROOT: &str = "proc-grill:host";

/// The `oom_score_adj` every workload process starts with: apps, init
/// containers, jobs, task executors and the tasks they run.
///
/// The kernel's global OOM killer picks the process with the highest
/// score, roughly its share of memory in thousandths plus this value
/// (-1000 to 1000). The systemd units we ship run Bun at -900, and a child
/// inherits its parent's value, so without this every workload ran at -900
/// too and Bun was no safer than the workloads it supervises. At +500 a
/// workload goes before Bun, before the node's own daemons (which run at 0
/// or below) and before Lima's guest agent (-500), however small it is.
/// Losing a task or one replica costs far less than losing the node agent.
/// A workload's own cgroup `memory.max` still decides a cgroup OOM; this
/// only orders the node-wide one.
pub const WORKLOAD_OOM_SCORE_ADJ: i32 = 500;

/// The `pids.max` an image app's container and each of its sidecars get
/// when they don't set `pids` (#2386). Enough for a JVM or a database with
/// hundreds of connections, and far below a node's process table, so one
/// fork bomb or leaking thread pool can't stop Bun from forking `runc` to
/// stop it. An init container runs in its app's cgroup, so it gets the
/// app's limit. Jobs keep their own rule: none unless they set `pids`.
pub const DEFAULT_CONTAINER_PIDS: u32 = 4096;

/// A simplified OCI runtime specification.
///
/// Contains the fields Reliaburger actually uses. Additional fields
/// are added as later phases require them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciSpec {
    /// Internal owned PID-1 executor contract; never an application capability override.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reusable_executor: bool,
    /// Trusted execution discriminator generated from exec/script, never an image name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_process: bool,
    /// An init container ([`generate_init_oci_spec`]): it mounts the app's
    /// volumes but leaves their ownership with the app's user, so a runtime
    /// that hands a managed volume to its container's user skips it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub initialiser: bool,
    /// The app runs under a writer lease (#2114): its workload owner
    /// starts it only with a lease, and stops it before the lease runs
    /// out, Bun or no Bun. Set for an app with a standby
    /// ([`crate::moves::writer_lease::standby_protected`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub writer_lease: bool,
    pub root: OciRoot,
    pub process: OciProcess,
    pub mounts: Vec<OciMount>,
    pub linux: OciLinux,
    /// Host-port publication for the workload, when the app declares a
    /// port. Not part of the OCI runtime spec proper — runtimes with
    /// per-container networking (runc) read it to install the DNAT map
    /// element alongside the network namespace. `None` is omitted from
    /// the serialised spec, so `#[serde(default)]` reads it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_mapping: Option<PortMapping>,
    /// How the workload asks to be stopped (#1121): its signal, grace and
    /// pre-stop command. Not part of the OCI runtime spec either; runtimes
    /// read the signal from it on every graceful stop. `None` is SIGTERM,
    /// the caller's grace and no pre-stop command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<super::stop::StopPolicy>,
    /// The app's gated runtime knobs (#1122): added capabilities, sysctls
    /// and devices. Not part of the OCI runtime spec: only rootful runc
    /// applies them, writing them into `process.capabilities`,
    /// `linux.sysctl` and `linux.devices` just before it creates the
    /// container (see [`super::knobs::apply_to_spec`]). Every other runtime
    /// refuses a spec that carries them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_knobs: Option<super::knobs::RuntimeKnobs>,
    /// The managed volumes among [`Self::mounts`], recorded when the spec
    /// is built. Not part of the OCI runtime spec: rootful runc hands
    /// exactly these to the container user, and every other bind source
    /// is the operator's and is never chowned, whatever files sit beside it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managed_volumes: Vec<ManagedVolumeMount>,
    /// The host paths among [`Self::mounts`]: every volume and config-file
    /// `source` the app named, as the node's host-path policy approved
    /// them, recorded when the spec is built. Not part of the OCI runtime
    /// spec: a restart creates the container from this stored spec, so it
    /// asks the node's policy about exactly these again (#2335). The other
    /// bind mounts are the node's own (managed volumes, inline config
    /// files, the identity directory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_path_sources: Vec<PathBuf>,
}

/// A managed volume a spec mounts, as the spec builder named it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagedVolumeMount {
    /// The node's volumes directory, which the source lies below.
    pub volumes_dir: PathBuf,
    /// The host directory bind-mounted read-write into the container.
    pub source: PathBuf,
}

impl OciSpec {
    /// The refusal a runtime that can't apply runtime knobs (#1122) gives
    /// this spec, naming its first knob and the `runtime`. `None` when the
    /// spec carries none.
    pub fn runtime_knobs_refusal(&self, runtime: &'static str) -> Option<super::LaunchProblem> {
        let knob = self.runtime_knobs.as_ref()?.uses().next()?;
        Some(super::LaunchProblem::RuntimeKnobsUnsupported { knob, runtime })
    }

    /// The signal a graceful stop sends this workload.
    pub fn stop_signal(&self) -> super::stop::StopSignal {
        super::stop::StopPolicy::signal_of(self.stop.as_ref())
    }

    /// The same spec with every environment entry cut down to its variable
    /// name, so no value (decrypted secrets included) remains.
    ///
    /// A retired runtime intent keeps this copy instead of the original. A
    /// launched entry is always `NAME=value`, so a scrubbed entry (no `=`)
    /// can never be mistaken for a live one, and scrubbing twice changes
    /// nothing.
    pub fn without_environment_values(&self) -> OciSpec {
        let mut scrubbed = self.clone();
        for entry in &mut scrubbed.process.env {
            if let Some((name, _value)) = entry.split_once('=') {
                *entry = name.to_string();
            }
        }
        scrubbed
    }

    /// Whether `journal`, a runtime intent's copy, records this spec.
    ///
    /// A live intent keeps the exact spec, so it must be equal. A retired
    /// intent keeps [`OciSpec::without_environment_values`], so everything
    /// except environment values must be equal.
    ///
    /// A spec with `PROVIDER[...]` variables is the exception (#2334). The
    /// supervisor keeps the references, but the runtime is handed, and
    /// journals, the values the provider gave, with
    /// [`OciProcess::provider_env`] cleared. So the provider's variables,
    /// as either side declares them, are compared by name only, and
    /// everything else must match as above.
    pub fn matches_journal(&self, journal: &OciSpec) -> bool {
        if self == journal || self.without_environment_values() == *journal {
            return true;
        }
        let declared: Vec<&str> = self
            .process
            .provider_env
            .iter()
            .chain(&journal.process.provider_env)
            .map(String::as_str)
            .collect();
        if declared.is_empty() {
            return false;
        }
        let launched = self.without_provider_values(&declared);
        let journal = journal.without_provider_values(&declared);
        launched == journal || launched.without_environment_values() == journal
    }

    /// The same spec with each `declared` provider variable cut down to its
    /// name and no provider declarations: the shape a supervisor's spec
    /// and the resolved copy a runtime journalled from it share.
    fn without_provider_values(&self, declared: &[&str]) -> OciSpec {
        let mut shape = self.clone();
        for entry in &mut shape.process.env {
            if let Some((name, _value)) = entry.split_once('=')
                && declared.contains(&name)
            {
                *entry = name.to_string();
            }
        }
        shape.process.provider_env.clear();
        shape
    }
}

/// A published port: traffic to `host_port` on the node reaches the
/// workload's `container_port` inside its network namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    pub host_port: u16,
    pub container_port: u16,
}

/// The container's root filesystem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciRoot {
    pub path: String,
    pub readonly: bool,
}

/// The container's main process configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciProcess {
    /// Optional POSIX limits enforced by OCI runtimes before executing the task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rlimits: Vec<OciRlimit>,
    pub args: Vec<String>,
    pub env: Vec<String>,
    /// The variables in `env` that the workload's config declared as a
    /// `PROVIDER[...]` reference ([`EnvValue::Provider`]), which a launch
    /// resolves just before the runtime creates the instance (#1123).
    ///
    /// Not part of the OCI runtime spec. Only these are resolved: `env`
    /// also holds decrypted secrets, and one whose plaintext happens to
    /// start with `PROVIDER[` was never checked at apply, so it must reach
    /// the workload as it is (#1819). The resolved copy a runtime gets has
    /// none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_env: Vec<String>,
    pub cwd: String,
    pub user: OciUser,
    /// Linux capability sets. `None` gives the process no capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<OciCapabilities>,
    /// The process's `oom_score_adj` (the OCI `oomScoreAdj` field, which runc
    /// applies). Workloads carry [`WORKLOAD_OOM_SCORE_ADJ`]. `None` keeps the
    /// score the process inherits, which suits Bun's own runtime commands.
    #[serde(
        rename = "oomScoreAdj",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub oom_score_adj: Option<i32>,
    /// Set `no_new_privs` on the process (the OCI `noNewPrivileges`
    /// field), so no set-id binary or file capability can raise its
    /// privileges after it starts. Rootful runc sets it on every container
    /// (#2402).
    #[serde(
        rename = "noNewPrivileges",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub no_new_privileges: bool,
    /// What the workload asked for before its image config fills the gaps.
    ///
    /// Not part of the OCI runtime spec. `Some` means `args`, `env`, `cwd`
    /// and `user` are provisional: a runtime that unpacks the image itself
    /// (runc) resolves them against the image's `Entrypoint`, `Cmd`, `Env`,
    /// `WorkingDir` and `User` with Kubernetes rules, then drops this field
    /// before writing `config.json`. `None` means the process is final.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<ProcessOverrides>,
}

/// One standard OCI process limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciRlimit {
    #[serde(rename = "type")]
    pub kind: String,
    pub hard: u64,
    pub soft: u64,
}

/// The parts of a container's process an app may set, each replacing one
/// piece of the image's own config (the Kubernetes rules).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessOverrides {
    /// Replaces the image's `Entrypoint` (and drops its `Cmd`) when non-empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Replaces the image's `Cmd` when non-empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Replaces the image's `WorkingDir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// Replaces the uid from the image's `User`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<u32>,
    /// Replaces the gid from the image's `User`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u32>,
}

/// Linux capability sets for the container process, by OCI capability name
/// (`CAP_CHOWN` and so on).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciCapabilities {
    pub bounding: Vec<String>,
    pub effective: Vec<String>,
    pub permitted: Vec<String>,
}

/// The user and group to run the container process as.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciUser {
    pub uid: u32,
    pub gid: u32,
}

/// A filesystem mount inside the container.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciMount {
    pub destination: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub mount_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// Linux-specific container configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciLinux {
    pub namespaces: Vec<OciNamespace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<OciResources>,
    /// Absolute path within the cgroup hierarchy, excluding its host mount point.
    #[serde(rename = "cgroupsPath", skip_serializing_if = "Option::is_none")]
    pub cgroups_path: Option<String>,
    #[serde(rename = "uidMappings", skip_serializing_if = "Option::is_none")]
    pub uid_mappings: Option<Vec<OciIdMapping>>,
    #[serde(rename = "gidMappings", skip_serializing_if = "Option::is_none")]
    pub gid_mappings: Option<Vec<OciIdMapping>>,
    /// Sysctls runc writes inside the container's namespaces (#1122).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sysctl: BTreeMap<String, String>,
    /// Device nodes runc creates or binds in the container (#1122).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<OciDevice>,
    /// The system-call filter (#2402): rootful runc sets
    /// [`super::seccomp::default_profile`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seccomp: Option<OciSeccomp>,
    /// Paths runc hides from the container: a file becomes `/dev/null`, a
    /// directory an empty read-only tmpfs.
    #[serde(rename = "maskedPaths", default, skip_serializing_if = "Vec::is_empty")]
    pub masked_paths: Vec<String>,
    /// Paths runc remounts read-only inside the container.
    #[serde(
        rename = "readonlyPaths",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub readonly_paths: Vec<String>,
}

/// A seccomp filter (the OCI `linux.seccomp` block).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciSeccomp {
    /// What a call no rule names gets, such as `SCMP_ACT_ERRNO`.
    #[serde(rename = "defaultAction")]
    pub default_action: String,
    /// The errno a refused call returns when `default_action` is
    /// `SCMP_ACT_ERRNO`.
    #[serde(
        rename = "defaultErrnoRet",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub default_errno_ret: Option<u32>,
    /// The architectures the filter covers, such as `SCMP_ARCH_X86_64`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub architectures: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syscalls: Vec<OciSyscall>,
}

/// One rule of a seccomp filter: `action` for the calls in `names` whose
/// arguments match every entry of `args`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciSyscall {
    pub names: Vec<String>,
    pub action: String,
    #[serde(rename = "errnoRet", default, skip_serializing_if = "Option::is_none")]
    pub errno_ret: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<OciSeccompArg>,
}

/// A condition on one argument of a call, such as "argument 0 equals 10".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciSeccompArg {
    pub index: u32,
    pub value: u64,
    #[serde(rename = "valueTwo", default, skip_serializing_if = "is_zero")]
    pub value_two: u64,
    /// The comparison, such as `SCMP_CMP_EQ` or `SCMP_CMP_MASKED_EQ`.
    pub op: String,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// A device node in the container (the OCI `linux.devices` entry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciDevice {
    pub path: PathBuf,
    /// `c` for a character device, `b` for a block device.
    #[serde(rename = "type")]
    pub kind: String,
    pub major: i64,
    pub minor: i64,
    #[serde(rename = "fileMode", default, skip_serializing_if = "Option::is_none")]
    pub file_mode: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
}

/// A cgroup device controller rule (the OCI `linux.resources.devices`
/// entry). runc denies every device but its defaults, so a passed-in
/// device needs an allow rule as well as its node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciDeviceRule {
    pub allow: bool,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub major: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minor: Option<i64>,
    /// Some subset of `rwm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
}

impl OciLinux {
    /// Resolve an explicit OCI hierarchy path to its host cgroup v2 directory.
    /// Relative, root, non-canonical and legacy host-prefixed paths refuse:
    /// none gives Reliaburger an unambiguous workload identity.
    pub fn host_cgroup_path(&self) -> Option<PathBuf> {
        self.cgroup_path_under(Path::new("/sys/fs/cgroup"))
    }

    /// [`Self::host_cgroup_path`] under a cgroup v2 mount other than
    /// `/sys/fs/cgroup`, so tests can stand a directory in for it.
    pub fn cgroup_path_under(&self, mount: &Path) -> Option<PathBuf> {
        let path = self.cgroups_path.as_deref()?;
        let relative = path.strip_prefix('/')?;
        if relative.is_empty()
            || relative
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
            || Path::new(path).starts_with("/sys/fs/cgroup")
        {
            return None;
        }
        Some(mount.join(relative))
    }
}

/// The OCI `cgroupsPath` for a host cgroup directory. The generators receive
/// the host path Bun uses for policy and resource files, while OCI resolves
/// an absolute path from the cgroup mount point.
pub fn hierarchy_cgroup_path(host_path: &str) -> String {
    match host_path.strip_prefix("/sys/fs/cgroup/") {
        Some(relative) => format!("/{relative}"),
        None => host_path.to_owned(),
    }
}

/// UID/GID mapping for user namespaces.
///
/// Maps a range of IDs inside the container to a range on the host.
/// Used by rootless runc to map the current user to container root.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciIdMapping {
    #[serde(rename = "containerID")]
    pub container_id: u32,
    #[serde(rename = "hostID")]
    pub host_id: u32,
    pub size: u32,
}

/// A Linux namespace to create for the container.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciNamespace {
    #[serde(rename = "type")]
    pub ns_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Resource limits for the container.
///
/// The `cpu`/`memory` blocks carry the *hard* limits (quota and OOM
/// ceiling). Resource *requests* have no dedicated field in the classic
/// OCI schema, so they ride in `unified` — see that field's doc comment.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OciResources {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<OciCpuResources>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<OciMemoryResources>,
    /// The process and thread ceiling (`pids.max`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<OciPidsResources>,
    /// cgroup v2 native controller keys, written verbatim by runc into
    /// the workload's cgroup. We use it for the resource *requests* that
    /// the classic `cpu`/`memory` blocks can't express:
    ///
    /// - `cpu.weight` (1-10000): proportional CPU share under contention,
    ///   derived from the CPU request. Passing it here avoids runc's
    ///   lossy `cpu.shares` (2-262144) -> weight conversion, since our
    ///   value is already in the v2 range.
    ///
    /// A memory request writes nothing here: it's a scheduling reservation,
    /// and as `memory.high` it throttled `runc init` itself, which runs in
    /// the workload's cgroup before the workload does (#1955).
    ///
    /// `BTreeMap` keeps serialisation deterministic; empty maps are
    /// omitted so specs without requests are unchanged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unified: BTreeMap<String, String>,
    /// Allow rules for devices passed in with runtime knobs (#1122).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<OciDeviceRule>,
}

/// CPU resource limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciCpuResources {
    pub quota: i64,
    pub period: u64,
}

/// Memory resource limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciMemoryResources {
    pub limit: i64,
}

/// Process-count limit: runc writes `limit` to the cgroup's `pids.max`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OciPidsResources {
    pub limit: i64,
}

/// Generate an OCI runtime spec from a config AppSpec.
///
/// Environment variables with `EnvValue::Encrypted` are passed through
/// as the literal encrypted string. To decrypt them, use
/// [`generate_oci_spec_with_decryptor`] with a `SecretDecryptor`.
#[allow(clippy::too_many_arguments)]
pub fn generate_oci_spec(
    app_name: &str,
    namespace: &str,
    spec: &AppSpec,
    instance_id: &str,
    host_port: Option<u16>,
    cgroup_path: &str,
    volumes_dir: Option<&Path>,
    netns_path: Option<&str>,
) -> OciSpec {
    generate_oci_spec_with_decryptor(
        app_name,
        namespace,
        spec,
        instance_id,
        host_port,
        cgroup_path,
        volumes_dir,
        netns_path,
        None,
    )
    // Infallible with no decryptor: encrypted values are passed through, so the
    // env build never hits a decryption failure.
    .expect("env build without a decryptor cannot fail")
}

/// Generate an OCI runtime spec, decrypting `ENC[AGE:...]` env values with the
/// supplied `decryptor` (see [`SecretDecryptor`]).
///
/// When `decryptor` is `None`, encrypted values are passed through unchanged —
/// the caller is responsible for refusing to start a workload whose secrets it
/// cannot decrypt (the agent fails such deploys closed rather than leaking
/// ciphertext into the container environment).
#[allow(clippy::too_many_arguments)]
pub fn generate_oci_spec_with_decryptor(
    app_name: &str,
    namespace: &str,
    spec: &AppSpec,
    instance_id: &str,
    host_port: Option<u16>,
    cgroup_path: &str,
    volumes_dir: Option<&Path>,
    netns_path: Option<&str>,
    decryptor: Option<&SecretDecryptor>,
) -> Result<OciSpec, String> {
    let env = build_env_with_decryptor(spec, decryptor)?;
    let provider_env = declared_provider_env(&spec.env);
    let args = build_args(app_name, spec);
    let (mounts, managed_volumes, host_path_sources) = build_mounts(
        spec,
        host_port,
        app_name,
        namespace,
        instance_id,
        volumes_dir,
    );

    let namespaces = standard_namespaces(netns_path);

    let resources = build_resources(spec);

    Ok(OciSpec {
        managed_volumes,
        host_path_sources,
        reusable_executor: false,
        host_process: spec.exec.is_some() || spec.script.is_some(),
        initialiser: false,
        writer_lease: crate::moves::writer_lease::standby_protected(spec),
        root: OciRoot {
            // Process workloads (exec/script) use the host root filesystem.
            // Container workloads use the image reference (Apple Container)
            // or resolved rootfs path (runc).
            path: if spec.exec.is_some() || spec.script.is_some() {
                HOST_ROOT.to_string()
            } else {
                spec.image.clone().unwrap_or_else(|| {
                    format!("/var/lib/reliaburger/images/{namespace}/{app_name}/rootfs")
                })
            },
            readonly: false,
        },
        process: OciProcess {
            no_new_privileges: false,
            rlimits: Vec::new(),
            args,
            env,
            provider_env,
            cwd: spec
                .working_dir
                .as_ref()
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_else(|| "/".to_string()),
            // Runtimes that can't read the image config (the process grill,
            // Apple Container's CLI) run as nobody (65534). Runc replaces
            // this with the image's `User`, inside a user namespace.
            user: OciUser {
                uid: spec.run_as_user.unwrap_or(65534),
                gid: spec.run_as_group.unwrap_or(65534),
            },
            capabilities: None,
            oom_score_adj: Some(WORKLOAD_OOM_SCORE_ADJ),
            overrides: app_overrides(spec),
        },
        mounts,
        linux: OciLinux {
            seccomp: None,
            masked_paths: Vec::new(),
            readonly_paths: Vec::new(),
            namespaces,
            resources,
            cgroups_path: Some(hierarchy_cgroup_path(cgroup_path)),
            uid_mappings: None,
            gid_mappings: None,
            sysctl: Default::default(),
            devices: Vec::new(),
        },
        port_mapping: host_port.zip(spec.port).map(|(hp, cp)| PortMapping {
            host_port: hp,
            container_port: cp,
        }),
        stop: super::stop::StopPolicy::from_app(spec),
        runtime_knobs: spec.runtime.clone().filter(|knobs| !knobs.is_empty()),
    })
}

/// A callback for decrypting `ENC[AGE:...]` values.
///
/// Accepts the encrypted string (including the `ENC[AGE:...]` wrapper)
/// and returns the decrypted plaintext. If decryption fails, the error
/// message is used instead (prefixed with `DECRYPT_ERROR:`).
pub type SecretDecryptor = Box<dyn Fn(&str) -> Result<String, String>>;

/// Build env vars with optional secret decryption.
///
/// When a `SecretDecryptor` is provided, `ENC[AGE:...]` values are decrypted
/// before injection. A decryption **failure** is an error (M4): the container
/// must not start with a broken secret — the old code injected
/// `KEY=DECRYPT_ERROR:...` and ran anyway. Without a decryptor the values are
/// passed through as literal strings (pre-Phase 4 behaviour); the caller is
/// responsible for refusing to start a workload whose secrets it can't decrypt.
pub fn build_env_with_decryptor(
    spec: &AppSpec,
    decryptor: Option<&SecretDecryptor>,
) -> Result<Vec<String>, String> {
    let mut env = Vec::new();
    for (key, value) in &spec.env {
        match value {
            EnvValue::Plain(v) => env.push(format!("{key}={v}")),
            // Passed through as written: the node resolves it just before
            // the runtime creates the instance, off the agent loop (#1123).
            EnvValue::Provider(reference) => env.push(format!("{key}={}", reference.as_str())),
            EnvValue::Encrypted(v) => {
                if let Some(decrypt) = decryptor {
                    let plaintext =
                        decrypt(v).map_err(|e| format!("failed to decrypt secret {key:?}: {e}"))?;
                    env.push(format!("{key}={plaintext}"));
                } else {
                    // No decryptor available — pass through as-is.
                    env.push(format!("{key}={v}"));
                }
            }
        }
    }
    Ok(env)
}

/// The names of the variables `env` declares as `PROVIDER[...]` references,
/// in order: the only ones a launch may send to a provider (#1819).
pub fn declared_provider_env(env: &BTreeMap<String, EnvValue>) -> Vec<String> {
    env.iter()
        .filter(|(_, value)| value.is_provider())
        .map(|(key, _)| key.clone())
        .collect()
}

/// Build the process arguments from an app spec.
///
/// Returns the app's `command` followed by its `args`. When both are
/// empty, runc resolves the image's `Entrypoint` and `Cmd` from
/// [`OciProcess::overrides`]. ProcessGrill runs no images (#914).
fn build_args(app_name: &str, spec: &AppSpec) -> Vec<String> {
    let _ = app_name;

    // Process workloads: exec binary or inline script via /bin/sh
    if let Some(ref exec_path) = spec.exec {
        let mut args = vec![exec_path.to_string_lossy().to_string()];
        args.extend(spec.command.iter().cloned());
        return args;
    }
    if let Some(ref script) = spec.script {
        return vec!["/bin/sh".to_string(), "-c".to_string(), script.clone()];
    }

    spec.command.iter().chain(&spec.args).cloned().collect()
}

/// What an image-based app overrides in its image's config.
///
/// `None` for process workloads and for apps without an image: there is no
/// image config for their process to be resolved against.
fn app_overrides(spec: &AppSpec) -> Option<ProcessOverrides> {
    if spec.image.is_none() || spec.exec.is_some() || spec.script.is_some() {
        return None;
    }
    Some(ProcessOverrides {
        command: spec.command.clone(),
        args: spec.args.clone(),
        working_dir: spec
            .working_dir
            .as_ref()
            .map(|dir| dir.to_string_lossy().into_owned()),
        user: spec.run_as_user,
        group: spec.run_as_group,
    })
}

/// Where an instance's inline config files live on the node:
/// `{volumes_dir}/.config/{namespace}/{app}/{instance_id}`. Bun removes the
/// directory when it retires the instance.
pub fn inline_config_dir(
    volumes_dir: &Path,
    namespace: &str,
    app_name: &str,
    instance_id: &str,
) -> PathBuf {
    volumes_dir
        .join(".config")
        .join(namespace)
        .join(app_name)
        .join(instance_id)
}

/// The host file name for the inline config file mounted at `container_path`:
/// a hash of the whole path, so files with the same basename stay apart and
/// no container path can name anything outside the instance's directory.
fn inline_config_file_name(container_path: &Path) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(container_path.as_os_str().as_encoded_bytes());
    hex::encode(&digest[..8])
}

/// Write `content` to `path` by renaming a fresh file over it, so an entry
/// already at `path` (a symlink, say) is replaced rather than written through.
fn write_inline_config(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut staged = path.as_os_str().to_owned();
    staged.push(format!(".{}.tmp", std::process::id()));
    let staged = PathBuf::from(staged);
    let _ = std::fs::remove_file(&staged);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)?;
    file.write_all(content.as_bytes())?;
    drop(file);
    std::fs::rename(&staged, path)
}

/// How a volume is mounted into a container. Its contents may have come
/// from anywhere: the app, a restored archive (#2115), a moved or standby
/// copy, or whatever else writes to a host directory. So a setuid binary in
/// it runs without its owner's privilege, and a device node in it can't be
/// opened (#3274, #3336).
pub const VOLUME_MOUNT_OPTIONS: [&str; 4] = ["bind", "rw", "nosuid", "nodev"];

/// How a host-path volume that says `holds_devices = true` is mounted: its
/// device nodes and setuid bits keep their meaning (#3336).
pub const DEVICE_VOLUME_MOUNT_OPTIONS: [&str; 2] = ["bind", "rw"];

/// The mount options for one volume: [`VOLUME_MOUNT_OPTIONS`], unless it's
/// a host path that holds devices. Validation refuses `holds_devices` on a
/// managed volume; a managed volume that slips through still gets the flags.
pub fn volume_mount_options(volume: &crate::config::types::VolumeSpec) -> &'static [&'static str] {
    if volume.holds_devices && volume.source.is_some() {
        &DEVICE_VOLUME_MOUNT_OPTIONS
    } else {
        &VOLUME_MOUNT_OPTIONS
    }
}

/// How a host-path config file (`source` on a `config_file`) is mounted:
/// read-only, and a device node or set-uid binary swapped in on the node
/// means nothing in the container. A config file is never a device, so
/// there's no opt-out (#3336).
pub const HOST_CONFIG_FILE_MOUNT_OPTIONS: [&str; 4] = ["bind", "ro", "nosuid", "nodev"];

fn build_mounts(
    spec: &AppSpec,
    _host_port: Option<u16>,
    app_name: &str,
    namespace: &str,
    instance_id: &str,
    volumes_dir: Option<&Path>,
) -> (Vec<OciMount>, Vec<ManagedVolumeMount>, Vec<PathBuf>) {
    let mut mounts = standard_mounts();
    let mut host_paths = Vec::new();

    // Config files: read-only bind mounts.
    // Inline content is written to a file under volumes_dir so it can be
    // bind-mounted into the container. Source paths are used directly.
    // Each instance gets its own copy, named after its container path, so
    // two files with one basename can't collide and a rollout never
    // rewrites the file under a running instance (#701).
    for cf in &spec.config_file {
        let options: &[&str] = if cf.source.is_some() {
            &HOST_CONFIG_FILE_MOUNT_OPTIONS
        } else {
            &["bind", "ro"]
        };
        let source = if let Some(ref source_path) = cf.source {
            host_paths.push(PathBuf::from(source_path));
            Some(PathBuf::from(source_path))
        } else if let Some(ref content) = cf.content {
            let base = volumes_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/var/lib/reliaburger/volumes"));
            let config_dir = inline_config_dir(&base, namespace, app_name, instance_id);
            let host_path = config_dir.join(inline_config_file_name(&cf.path));
            if let Err(e) = std::fs::create_dir_all(&config_dir) {
                crate::diag!("failed to create config dir {}: {e}", config_dir.display());
            } else if let Err(e) = write_inline_config(&host_path, content) {
                crate::diag!("failed to write inline config {}: {e}", host_path.display());
            }
            Some(host_path)
        } else {
            None
        };

        mounts.push(OciMount {
            destination: cf.path.clone(),
            source,
            mount_type: Some("bind".to_string()),
            options: options.iter().map(|option| option.to_string()).collect(),
        });
    }

    // Volumes: read-write bind mounts, `nosuid,nodev` unless a host path
    // holds devices (#3274, #3336).
    let mut managed = Vec::new();
    for vol in &spec.volumes {
        let host_path = if let Some(source) = &vol.source {
            // HostPath mode: use the explicit host path
            host_paths.push(source.clone());
            source.clone()
        } else {
            // Managed mode: resolve to a subdirectory under volumes_dir
            let base = volumes_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("/var/lib/reliaburger/volumes"));
            let host_path = base
                .join(namespace)
                .join(app_name)
                .join(vol.path.strip_prefix("/").unwrap_or(&vol.path));
            managed.push(ManagedVolumeMount {
                volumes_dir: base,
                source: host_path.clone(),
            });
            host_path
        };

        mounts.push(OciMount {
            destination: vol.path.clone(),
            source: Some(host_path),
            mount_type: Some("bind".to_string()),
            options: volume_mount_options(vol)
                .iter()
                .map(|option| option.to_string())
                .collect(),
        });
    }

    // Workload identity mount — populated by Bun after CSR signing.
    // Starts empty; cert.pem, key.pem, ca.pem, bundle.pem, token,
    // api-token and meta.json appear once the council signs the workload's CSR. The
    // source is per-INSTANCE (PKI7): replicas of the same app must not
    // share (or overwrite) each other's private key. Bun prepares the
    // directory (tmpfs-backed on Linux root) before create; the
    // create_dir_all here is a fallback for direct grill users.
    let identity_host_dir = crate::sesame::identity::instance_identity_dir(
        &volumes_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/var/lib/reliaburger/volumes")),
        instance_id,
    );
    let _ = std::fs::create_dir_all(&identity_host_dir);
    mounts.push(OciMount {
        destination: PathBuf::from("/run/reliaburger/identity"),
        source: Some(identity_host_dir),
        mount_type: Some("bind".to_string()),
        options: vec!["bind".to_string(), "ro".to_string()],
    });

    (mounts, managed, host_paths)
}

/// Standard Linux namespaces for container isolation.
///
/// If `netns_path` is provided, the container joins that pre-created
/// network namespace (where the veth pair is already configured)
/// instead of creating a new empty one.
pub fn standard_namespaces(netns_path: Option<&str>) -> Vec<OciNamespace> {
    vec![
        OciNamespace {
            ns_type: "pid".to_string(),
            path: None,
        },
        OciNamespace {
            ns_type: "ipc".to_string(),
            path: None,
        },
        OciNamespace {
            ns_type: "uts".to_string(),
            path: None,
        },
        OciNamespace {
            ns_type: "mount".to_string(),
            path: None,
        },
        OciNamespace {
            ns_type: "network".to_string(),
            path: netns_path.map(String::from),
        },
    ]
}

/// Standard base mounts (/proc, /dev, /dev/pts, /sys) for OCI containers.
///
/// `/dev/pts` is a private devpts instance: `runc exec --tty`, which
/// `relish exec -t` runs (#710), opens the container's own `/dev/pts/ptmx`
/// to make the session's terminal, and fails without one.
pub fn standard_mounts() -> Vec<OciMount> {
    vec![
        OciMount {
            destination: PathBuf::from("/proc"),
            source: Some(PathBuf::from("proc")),
            mount_type: Some("proc".to_string()),
            options: vec![
                "nosuid".to_string(),
                "noexec".to_string(),
                "nodev".to_string(),
            ],
        },
        OciMount {
            destination: PathBuf::from("/dev"),
            source: Some(PathBuf::from("tmpfs")),
            mount_type: Some("tmpfs".to_string()),
            options: vec![
                "nosuid".to_string(),
                "strictatime".to_string(),
                "mode=755".to_string(),
                "size=65536k".to_string(),
            ],
        },
        OciMount {
            destination: PathBuf::from("/dev/pts"),
            source: Some(PathBuf::from("devpts")),
            mount_type: Some("devpts".to_string()),
            options: vec![
                "nosuid".to_string(),
                "noexec".to_string(),
                "newinstance".to_string(),
                "ptmxmode=0666".to_string(),
                "mode=0620".to_string(),
            ],
        },
        OciMount {
            destination: PathBuf::from("/sys"),
            source: Some(PathBuf::from("sysfs")),
            mount_type: Some("sysfs".to_string()),
            options: vec![
                "nosuid".to_string(),
                "noexec".to_string(),
                "nodev".to_string(),
                "ro".to_string(),
            ],
        },
    ]
}

/// The memory `runc init` needs, charged to the cgroup it starts in.
///
/// `runc init` runs inside the new container's own cgroup before the
/// workload does. With runc 1.4 (Ubuntu 26.04) it holds a copy of its
/// 10.9 MB binary there, and its `memory.peak` reached 13,266,944 bytes on a
/// soak node, so `runc create` failed at 8, 10 and 12 MiB with "container
/// init was OOM-killed". runc 1.5 needs about 4 MiB, but a node can run
/// either. Rounded up to 16 MiB for a runc a little bigger than that one.
///
/// It's two rules with one cause: the smallest memory limit an app or a
/// fresh runc job may ask for (#1959), and the room a shared-runc executor's
/// helper cgroup gets on top of the helper's own (#1957).
pub const RUNC_INIT_MEMORY_BYTES: u64 = 16 << 20;

// The highest memory.peak measured for runc init: lowering the room below it
// fails the build.
const _: () = assert!(RUNC_INIT_MEMORY_BYTES >= 13_266_944);

/// Render a memory size as whole mebibytes (`"16Mi"`) when it is one, else
/// in bytes, so a message reads like the config the user wrote.
pub fn render_memory(bytes: u64) -> String {
    if bytes.is_multiple_of(1 << 20) {
        format!("{}Mi", bytes >> 20)
    } else {
        format!("{bytes} bytes")
    }
}

/// Explain a runc start failure caused by `runc init` running out of memory.
///
/// Returns `None` unless runc's stderr says its init was OOM-killed. The
/// reason names the container's memory limit and
/// [`RUNC_INIT_MEMORY_BYTES`], because runc's own words ("memory
/// limit too low?") don't say how much it needs.
pub fn explain_runc_init_oom(runc_stderr: &str, memory_limit: Option<u64>) -> Option<String> {
    if !runc_stderr.contains("OOM-killed") {
        return None;
    }
    let floor = render_memory(RUNC_INIT_MEMORY_BYTES);
    let limit = match memory_limit {
        Some(bytes) => format!("the memory limit of {}", render_memory(bytes)),
        None => "the container's memory".to_string(),
    };
    Some(format!(
        "runc init was OOM-killed before the workload started: it runs inside \
         the container's cgroup and {limit} is too small for it; give the app or \
         job a memory limit of at least {floor}"
    ))
}

/// Why `runc run` failed before the workload's own process ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuncRunFailure {
    /// runc couldn't execute the workload's program. Another launch of the
    /// same spec fails the same way.
    Refused(crate::grill::LaunchProblem),
    /// Any other runc failure, in runc's own words.
    Failed(String),
}

/// What runc's own error says, when the launcher's stderr holds one.
///
/// `runc run` exits with the workload's exit code once the workload has
/// run, and with an error of its own, `runc run failed: …`, when it never
/// got that far. Only the second is a failed start; the first is a workload
/// that exited, which the supervisor handles like any other exit. A start
/// that looked fine but ran nothing left no process to record, so the
/// deploy used to fail later, naming the adoption record rather than the
/// program (#2689).
pub fn runc_run_failure(runc_stderr: &str) -> Option<RuncRunFailure> {
    const PREFIX: &str = "runc run failed: ";
    let line = runc_stderr
        .lines()
        .rev()
        .find(|line| line.contains(PREFIX))?;
    let (_, message) = line.split_once(PREFIX)?;
    // runc logs in logrus's text format, `msg="…"`, with inner quotes
    // escaped.
    let message = message.trim_end();
    let message = message
        .strip_suffix('"')
        .unwrap_or(message)
        .replace("\\\"", "\"");
    Some(match runc_exec_problem(&message) {
        Some(problem) => RuncRunFailure::Refused(problem),
        None => RuncRunFailure::Failed(message),
    })
}

/// The launch problem in runc's `exec: "PROGRAM": REASON`, when it says the
/// program is missing or can't be executed.
fn runc_exec_problem(message: &str) -> Option<crate::grill::LaunchProblem> {
    let (_, rest) = message.split_once("exec: \"")?;
    let (program, reason) = rest.split_once("\": ")?;
    let program = PathBuf::from(program);
    if reason.contains("executable file not found") || reason.contains("no such file or directory")
    {
        Some(crate::grill::LaunchProblem::BinaryNotFound(program))
    } else if reason.contains("permission denied") || reason.contains("is a directory") {
        Some(crate::grill::LaunchProblem::BinaryNotExecutable(program))
    } else {
        None
    }
}

/// An app's resource block. A host app runs on the node, outside any
/// container cgroup, so it gets no process limit; an image app gets its own
/// `pids` or [`DEFAULT_CONTAINER_PIDS`].
fn build_resources(spec: &AppSpec) -> Option<OciResources> {
    let host = spec.exec.is_some() || spec.script.is_some();
    let pids = (!host).then(|| container_pids(spec.pids));
    build_resources_from_ranges(spec.cpu.as_ref(), spec.memory.as_ref(), pids)
}

/// A container's `pids.max`: what it asked for, or the default.
fn container_pids(asked: Option<crate::config::types::PidsLimit>) -> u32 {
    asked.map_or(DEFAULT_CONTAINER_PIDS, |limit| limit.get())
}

/// Build the OCI resource block from CPU and memory ranges and a process
/// limit. `None` when none of them is set.
///
/// Hard limits go into the `cpu`/`memory` blocks; a CPU request goes into
/// the `unified` map as `cpu.weight`, and only when it is actually declared
/// (`request > 0`), so an app that sets only a limit (e.g. `cpu = "0-1000m"`)
/// gets the ceiling without a weight forced on it.
///
/// A memory request sets no cgroup file. The scheduler reserves it, and the
/// limit is the only ceiling. It used to become `memory.high`, but `runc
/// init` runs in the workload's cgroup first and holds about 10 MiB of
/// anonymous memory with runc 1.4. With no swap the kernel can't reclaim
/// that, so an 8 MiB request throttled the start past Bun's deadline
/// (#1955).
fn build_resources_from_ranges(
    cpu: Option<&ResourceRange>,
    memory: Option<&ResourceRange>,
    pids: Option<u32>,
) -> Option<OciResources> {
    let mut unified = BTreeMap::new();

    let cpu_res = cpu.and_then(|range| {
        if range.request > 0 {
            let weight = cgroup::cpu_weight_from_millicores(range.request);
            unified.insert("cpu.weight".to_string(), weight.to_string());
        }
        // A quota too large to compute sets none, like `cpu.max`'s `max`.
        // Config parsing refuses such a limit; this guards the arithmetic.
        let quota =
            cgroup::cpu_quota_us(range.limit).and_then(|quota| i64::try_from(quota).ok())?;
        Some(OciCpuResources {
            quota,
            period: cgroup::CGROUP_PERIOD_US,
        })
    });

    let memory_res = memory.map(|range| OciMemoryResources {
        limit: range.limit as i64,
    });

    let pids = pids.map(|limit| OciPidsResources {
        limit: i64::from(limit),
    });

    if cpu_res.is_some() || memory_res.is_some() || pids.is_some() || !unified.is_empty() {
        Some(OciResources {
            pids,
            cpu: cpu_res,
            memory: memory_res,
            unified,
            devices: Vec::new(),
        })
    } else {
        None
    }
}

/// Generate an OCI runtime spec from a job spec.
///
/// Jobs are simpler than apps: no port allocation, no health checks,
/// no config files or volumes. The process runs to completion.
pub fn generate_job_oci_spec(
    job_name: &str,
    namespace: &str,
    spec: &JobSpec,
    cgroup_path: &str,
    netns_path: Option<&str>,
) -> OciSpec {
    // Only a reused executor's commands get a default; a fresh container
    // without `pids` keeps no limit, like one without `cpu` or `memory`.
    let mut resources = build_resources_from_ranges(
        spec.cpu.as_ref(),
        spec.memory.as_ref(),
        spec.pids.map(|limit| limit.get()),
    );
    if spec.image.is_some()
        && spec.exec.is_none()
        && spec.script.is_none()
        && spec.memory.is_some()
        && let Some(resources) = &mut resources
    {
        // A command's memory budget must not turn into unaccounted swap I/O.
        // Use the same contract for fresh and reused image execution.
        resources
            .unified
            .insert("memory.swap.max".into(), "0".into());
    }
    OciSpec {
        managed_volumes: Vec::new(),
        host_path_sources: Vec::new(),
        reusable_executor: false,
        host_process: spec.is_host(),
        initialiser: false,
        writer_lease: false,
        root: OciRoot {
            path: if spec.is_host() {
                HOST_ROOT.to_string()
            } else {
                spec.image.clone().unwrap_or_else(|| {
                    format!("/var/lib/reliaburger/images/{namespace}/{job_name}/rootfs")
                })
            },
            readonly: false,
        },
        process: job_process(spec),
        mounts: standard_mounts(),
        linux: OciLinux {
            seccomp: None,
            masked_paths: Vec::new(),
            readonly_paths: Vec::new(),
            namespaces: standard_namespaces(netns_path),
            resources,
            cgroups_path: Some(hierarchy_cgroup_path(cgroup_path)),
            uid_mappings: None,
            gid_mappings: None,
            sysctl: Default::default(),
            devices: Vec::new(),
        },
        // Jobs run to completion and don't publish ports.
        port_mapping: None,
        stop: None,
        runtime_knobs: None,
    }
}

/// The process of a job's container: its command, environment and user,
/// as [`generate_job_oci_spec`] sets them. A reused executor runs each
/// command with just this, so it builds this alone rather than a whole
/// container spec per command.
pub fn job_process(spec: &JobSpec) -> OciProcess {
    let env: Vec<String> = spec
        .env
        .iter()
        .map(|(key, value)| match value {
            EnvValue::Plain(v) => format!("{key}={v}"),
            EnvValue::Encrypted(v) => format!("{key}={v}"),
            // Validation refuses provider values in jobs (#1123).
            EnvValue::Provider(reference) => format!("{key}={}", reference.as_str()),
        })
        .collect();

    // Process workloads: exec binary or inline script via /bin/sh
    let args = if let Some(ref exec_path) = spec.exec {
        let mut a = vec![exec_path.to_string_lossy().to_string()];
        a.extend(spec.command.clone().unwrap_or_default());
        a
    } else if let Some(ref script) = spec.script {
        vec!["/bin/sh".to_string(), "-c".to_string(), script.clone()]
    } else {
        spec.command.clone().unwrap_or_default()
    };

    OciProcess {
        no_new_privileges: false,
        rlimits: Vec::new(),
        args,
        env,
        // Validation refuses provider values in jobs, and no job launch
        // resolves one (#1123).
        provider_env: Vec::new(),
        cwd: "/".to_string(),
        user: OciUser {
            uid: 65534,
            gid: 65534,
        },
        capabilities: None,
        oom_score_adj: Some(WORKLOAD_OOM_SCORE_ADJ),
        overrides: (spec.image.is_some() && spec.exec.is_none() && spec.script.is_none()).then(
            || ProcessOverrides {
                command: spec.command.clone().unwrap_or_default(),
                ..ProcessOverrides::default()
            },
        ),
    }
}

/// Generate the OCI spec for an init container of an app whose own spec is
/// `app`.
///
/// The init runs `init.command` in its own image, or the app's when it names
/// none (on the host, for an `exec` or `script` app), with the app's
/// environment (secrets already decrypted) and its own `env` on top
/// (#1498), the app's
/// mounts (volumes, config files and identity, host paths already approved)
/// and the app's cgroup. It takes nothing from the app's process settings and
/// publishes no port. Building on the app's finished spec rather than its
/// config means the init can't drift from what the app itself got.
pub fn generate_init_oci_spec(
    init: &crate::config::app::InitContainerSpec,
    app: &OciSpec,
) -> OciSpec {
    let root = init.image.clone().unwrap_or_else(|| app.root.path.clone());
    // An image's config fills in what the init doesn't set, as it does for
    // the app; a bare root filesystem has no config to read.
    let from_image = init.image.is_some() || app.process.overrides.is_some();
    let host_process = app.host_process && init.image.is_none();
    // The init runs in the app's cgroup before the app does, so it gets the
    // app's process limit (#2386); one on the host gets none.
    let app_pids = app
        .linux
        .resources
        .as_ref()
        .and_then(|resources| resources.pids.as_ref())
        .and_then(|pids| u32::try_from(pids.limit).ok());
    let pids = (!host_process).then(|| app_pids.unwrap_or(DEFAULT_CONTAINER_PIDS));
    OciSpec {
        managed_volumes: Vec::new(),
        host_path_sources: app.host_path_sources.clone(),
        reusable_executor: false,
        // A host app's init that names no image runs on the host like its
        // app, so the mixed runtime routes it there too (#935).
        host_process,
        initialiser: true,
        writer_lease: false,
        root: OciRoot {
            path: root,
            readonly: false,
        },
        process: OciProcess {
            no_new_privileges: false,
            rlimits: Vec::new(),
            args: init.command.clone(),
            env: layered_env(&app.process.env, &init.env),
            provider_env: layered_provider_env(&app.process.provider_env, &init.env),
            cwd: "/".to_string(),
            user: OciUser {
                uid: 65534,
                gid: 65534,
            },
            capabilities: None,
            oom_score_adj: Some(WORKLOAD_OOM_SCORE_ADJ),
            overrides: from_image.then(|| ProcessOverrides {
                command: init.command.clone(),
                ..ProcessOverrides::default()
            }),
        },
        mounts: app.mounts.clone(),
        linux: OciLinux {
            seccomp: None,
            masked_paths: Vec::new(),
            readonly_paths: Vec::new(),
            namespaces: standard_namespaces(None),
            resources: build_resources_from_ranges(None, None, pids),
            cgroups_path: app.linux.cgroups_path.clone(),
            uid_mappings: None,
            gid_mappings: None,
            sysctl: Default::default(),
            devices: Vec::new(),
        },
        // Init containers run before the app and don't publish ports.
        port_mapping: None,
        stop: None,
        runtime_knobs: None,
    }
}

/// Where rootful runc keeps an instance's named network namespace. Bun
/// creates one per instance, and an instance's sidecars join it by this
/// path (#1120).
pub fn network_namespace_path(instance: &crate::grill::InstanceId) -> String {
    format!("/var/run/netns/rb-{}", instance.0)
}

/// The runtime identity of the sidecar `name` of instance `parent`:
/// `{parent}__sidecar-{name}`. A DNS workload label can't hold `__`, so no
/// app's instance can take it, as with an init container's `__init-N`.
pub fn sidecar_instance_id(
    parent: &crate::grill::InstanceId,
    name: &str,
) -> crate::grill::InstanceId {
    crate::grill::InstanceId(format!("{}__sidecar-{name}", parent.0))
}

/// The instance a sidecar's runtime identity runs beside, and the
/// sidecar's name: the inverse of [`sidecar_instance_id`]. `None` for an
/// identity that isn't a sidecar's.
pub fn sidecar_parent(id: &crate::grill::InstanceId) -> Option<(crate::grill::InstanceId, &str)> {
    id.0.rsplit_once("__sidecar-")
        .filter(|(parent, name)| !parent.is_empty() && !name.is_empty())
        .map(|(parent, name)| (crate::grill::InstanceId(parent.to_string()), name))
}

/// Generate the OCI spec for `sidecar`, which runs beside instance `parent`
/// of an app whose own spec is `app` (#1120).
///
/// Like an init container it builds on the app's finished spec: its own
/// image (or the app's), the app's environment with the sidecar's own `env`
/// on top, and the app's mounts. Unlike one it joins `parent`'s network
/// namespace instead of getting its own, so the two talk over `localhost`,
/// and it gets its own cgroup beside the app's, with its own `cpu` and
/// `memory`, because two runc containers can't share one cgroup. It
/// publishes no port: the app's port mapping already reaches the namespace
/// they share.
pub fn generate_sidecar_oci_spec(
    sidecar: &crate::config::app::SidecarSpec,
    app: &OciSpec,
    parent: &crate::grill::InstanceId,
) -> OciSpec {
    let root = sidecar
        .image
        .clone()
        .unwrap_or_else(|| app.root.path.clone());
    let from_image = sidecar.image.is_some() || app.process.overrides.is_some();
    let mut namespaces = app.linux.namespaces.clone();
    let shared = network_namespace_path(parent);
    match namespaces.iter_mut().find(|ns| ns.ns_type == "network") {
        Some(network) => network.path = Some(shared),
        None => namespaces.push(OciNamespace {
            ns_type: "network".to_string(),
            path: Some(shared),
        }),
    }
    OciSpec {
        managed_volumes: Vec::new(),
        // The app's mounts, and with them its host paths, which a
        // sidecar's own restart asks about again (#2335).
        host_path_sources: app.host_path_sources.clone(),
        reusable_executor: false,
        host_process: false,
        // A sidecar borrows the app's volumes as an init does, so a runtime
        // that hands a managed volume to its container's user leaves this
        // one alone.
        initialiser: true,
        writer_lease: false,
        root: OciRoot {
            path: root,
            readonly: false,
        },
        process: OciProcess {
            no_new_privileges: false,
            rlimits: Vec::new(),
            args: sidecar
                .command
                .iter()
                .chain(&sidecar.args)
                .cloned()
                .collect(),
            env: layered_env(&app.process.env, &sidecar.env),
            provider_env: layered_provider_env(&app.process.provider_env, &sidecar.env),
            cwd: "/".to_string(),
            user: OciUser {
                uid: 65534,
                gid: 65534,
            },
            capabilities: None,
            oom_score_adj: Some(WORKLOAD_OOM_SCORE_ADJ),
            overrides: from_image.then(|| ProcessOverrides {
                command: sidecar.command.clone(),
                args: sidecar.args.clone(),
                ..ProcessOverrides::default()
            }),
        },
        mounts: app.mounts.clone(),
        linux: OciLinux {
            seccomp: None,
            masked_paths: Vec::new(),
            readonly_paths: Vec::new(),
            namespaces,
            resources: build_resources_from_ranges(
                sidecar.cpu.as_ref(),
                sidecar.memory.as_ref(),
                Some(container_pids(sidecar.pids)),
            ),
            cgroups_path: app
                .linux
                .cgroups_path
                .as_ref()
                .map(|path| format!("{path}-sidecar-{}", sidecar.name)),
            uid_mappings: None,
            gid_mappings: None,
            sysctl: Default::default(),
            devices: Vec::new(),
        },
        port_mapping: None,
        // Its own stop fields, never its app's (#1315): the runtime reads
        // the stop signal from here.
        stop: super::stop::StopPolicy::from_sidecar(sidecar),
        // A sidecar gets none of the app's runtime knobs (#1122): the gates
        // admitted them for the app's own container. It shares the app's
        // network namespace, so the app's `net.*` sysctls reach it anyway.
        runtime_knobs: None,
    }
}

/// The app's environment entries with a sidecar's or an init container's
/// own on top: an entry it names replaces the app's. A `PROVIDER[...]`
/// reference passes through for the launch to resolve. Encrypted values
/// never reach here (validation refuses them in a sidecar's or an init's
/// `env`), so one is left out rather than passed on as ciphertext.
/// The declared provider variables of [`layered_env`]'s result: the app's,
/// except those the container's own env replaces, and the container's own.
fn layered_provider_env(app: &[String], own: &BTreeMap<String, EnvValue>) -> Vec<String> {
    app.iter()
        .filter(|name| !own.contains_key(name.as_str()))
        .cloned()
        .chain(declared_provider_env(own))
        .collect()
}

fn layered_env(app: &[String], own: &BTreeMap<String, EnvValue>) -> Vec<String> {
    let inherited = app.iter().filter(|entry| {
        let name = entry
            .split_once('=')
            .map_or(entry.as_str(), |(name, _)| name);
        !own.contains_key(name)
    });
    let added = own.iter().filter_map(|(name, value)| match value {
        EnvValue::Plain(value) => Some(format!("{name}={value}")),
        EnvValue::Provider(reference) => Some(format!("{name}={}", reference.as_str())),
        EnvValue::Encrypted(_) => None,
    });
    inherited.cloned().chain(added).collect()
}

impl OciSpec {
    /// The network namespace this workload joins instead of getting its
    /// own: its parent instance's, for a sidecar (#1120). `None` for every
    /// other workload, whose runtime gives it a namespace of its own.
    pub fn joined_network(&self) -> Option<&str> {
        self.linux
            .namespaces
            .iter()
            .find(|ns| ns.ns_type == "network")
            .and_then(|ns| ns.path.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::types::{ConfigFileSpec, VolumeSpec};

    #[test]
    fn runc_init_oom_names_the_limit_and_the_floor() {
        let stderr = "time=\"2026-11-14T10:00:00Z\" level=error msg=\"runc run failed: \
                      container init was OOM-killed (memory limit too low?)\"\n";
        let reason = explain_runc_init_oom(stderr, Some(8 << 20)).unwrap();
        assert!(reason.contains("8Mi"), "{reason}");
        assert!(reason.contains("16Mi"), "{reason}");
        assert!(reason.contains("runc init"), "{reason}");
    }

    #[test]
    fn runc_init_oom_with_no_limit_still_names_the_floor() {
        let reason = explain_runc_init_oom("container init was OOM-killed", None).unwrap();
        assert!(reason.contains("16Mi"), "{reason}");
    }

    #[test]
    fn a_start_failure_without_an_init_oom_gets_no_explanation() {
        assert_eq!(
            explain_runc_init_oom("exec: \"/app\": no such file or directory", Some(8 << 20)),
            None
        );
    }

    /// What runc 1.2+ writes when the image has no `Entrypoint` and an
    /// app's `args` replaced its `Cmd`, as podinfo's do (#2689).
    const RUNC_EXEC_NOT_FOUND: &str = "time=\"2026-12-06T02:41:03Z\" level=error \
        msg=\"runc run failed: unable to start container process: error during container \
        init: exec: \\\"--port=9898\\\": executable file not found in $PATH\"\n";

    #[test]
    fn runc_refusing_a_missing_program_is_a_launch_problem() {
        assert_eq!(
            runc_run_failure(RUNC_EXEC_NOT_FOUND),
            Some(RuncRunFailure::Refused(
                crate::grill::LaunchProblem::BinaryNotFound("--port=9898".into())
            ))
        );
    }

    #[test]
    fn runc_refusing_a_missing_absolute_path_is_a_launch_problem() {
        let stderr = "time=\"x\" level=error msg=\"runc run failed: unable to start container \
                      process: exec: \\\"/app/server\\\": stat /app/server: no such file or \
                      directory\"\n";
        assert_eq!(
            runc_run_failure(stderr),
            Some(RuncRunFailure::Refused(
                crate::grill::LaunchProblem::BinaryNotFound("/app/server".into())
            ))
        );
    }

    #[test]
    fn runc_refusing_an_unexecutable_program_is_a_launch_problem() {
        let stderr = "time=\"x\" level=error msg=\"runc run failed: unable to start container \
                      process: exec: \\\"/etc/passwd\\\": permission denied\"\n";
        assert_eq!(
            runc_run_failure(stderr),
            Some(RuncRunFailure::Refused(
                crate::grill::LaunchProblem::BinaryNotExecutable("/etc/passwd".into())
            ))
        );
    }

    #[test]
    fn another_runc_run_failure_keeps_runcs_own_words() {
        let stderr = "some workload output\ntime=\"x\" level=error msg=\"runc run failed: \
                      container's cgroup is not empty: 1 process(es) found\"\n";
        assert_eq!(
            runc_run_failure(stderr),
            Some(RuncRunFailure::Failed(
                "container's cgroup is not empty: 1 process(es) found".into()
            ))
        );
    }

    #[test]
    fn a_workload_that_exited_on_its_own_is_no_runc_failure() {
        assert_eq!(runc_run_failure("panic: listen tcp :80: bind\n"), None);
        assert_eq!(runc_run_failure(""), None);
    }

    #[test]
    fn mebibytes_render_whole_or_in_bytes() {
        assert_eq!(render_memory(16 << 20), "16Mi");
        assert_eq!(render_memory(1_000_000), "1000000 bytes");
    }

    #[test]
    fn inline_config_file_name_is_the_first_eight_bytes_of_the_path_digest() {
        assert_eq!(
            inline_config_file_name(Path::new("/etc/app.conf")),
            "8670dcb679766bcc"
        );
    }

    fn minimal_app() -> AppSpec {
        toml::from_str(r#"image = "test:v1""#).unwrap()
    }

    fn init_container(
        image: Option<&str>,
        command: &[&str],
    ) -> crate::config::app::InitContainerSpec {
        crate::config::app::InitContainerSpec {
            image: image.map(String::from),
            command: command.iter().map(|part| part.to_string()).collect(),
            env: BTreeMap::new(),
        }
    }

    /// #1498: an init container gets the app's environment with its own
    /// `env` on top: a name it sets replaces the app's, the rest pass
    /// through, and a provider reference stays a reference for the launch
    /// to resolve. It used to get the app's alone, so Online Boutique's
    /// loadgenerator init never saw `FRONTEND_ADDR`.
    #[test]
    fn init_spec_layers_its_own_env_over_the_apps() {
        let app: AppSpec = toml::from_str(
            r#"
            image = "loadgen:v1"
            env = { MODE = "app", SHARED = "from-app" }
            "#,
        )
        .unwrap();
        let app = app_oci(&app);
        let init: crate::config::app::InitContainerSpec = toml::from_str(
            r#"
            command = ["wait"]
            env = { FRONTEND_ADDR = "frontend:80", SHARED = "from-init", TOKEN = "PROVIDER[vault:lg/token]" }
            "#,
        )
        .unwrap();
        let env = generate_init_oci_spec(&init, &app).process.env;
        for expected in [
            "MODE=app",
            "SHARED=from-init",
            "FRONTEND_ADDR=frontend:80",
            "TOKEN=PROVIDER[vault:lg/token]",
        ] {
            assert!(env.contains(&expected.to_string()), "{expected}: {env:?}");
        }
        assert!(!env.contains(&"SHARED=from-app".to_string()), "{env:?}");
    }

    /// The spec Bun would generate for instance `default__web-0` of `app`.
    fn app_oci(app: &AppSpec) -> OciSpec {
        generate_oci_spec(
            "web",
            "default",
            app,
            "default__web-0",
            None,
            "/cg",
            None,
            None,
        )
    }

    #[test]
    fn init_spec_uses_its_own_image() {
        // #701: `[[app.api.init]] image = "migrate:v2"` used to run its
        // command in the app's image.
        let app: AppSpec = toml::from_str(r#"image = "myapp:v1""#).unwrap();
        let app = app_oci(&app);
        let init = generate_init_oci_spec(&init_container(Some("migrate:v2"), &["migrate"]), &app);
        assert_eq!(init.root.path, "migrate:v2");
        assert_eq!(init.process.args, vec!["migrate".to_string()]);
        assert_eq!(
            init.process.overrides.unwrap().command,
            vec!["migrate".to_string()]
        );

        // Without an image of its own it inherits the app's.
        let inherited = generate_init_oci_spec(&init_container(None, &["true"]), &app);
        assert_eq!(inherited.root.path, "myapp:v1");
    }

    /// #935: an `exec` or `script` app's init container that names no image
    /// runs on the host like its app, so it records as a host spec. One
    /// that names an image, or an image app's init, stays a container.
    #[test]
    fn an_init_container_of_a_host_app_records_as_a_host_spec() {
        for host_app in [r#"exec = "/bin/sleep""#, r#"script = "sleep 60""#] {
            let app = app_oci(&toml::from_str(host_app).unwrap());
            assert!(app.host_process, "{host_app}");

            let init = generate_init_oci_spec(&init_container(None, &["/bin/true"]), &app);
            assert!(init.host_process, "{host_app}: init must be a host spec");
            assert_eq!(init.root.path, HOST_ROOT);

            let own_image =
                generate_init_oci_spec(&init_container(Some("migrate:v2"), &["migrate"]), &app);
            assert!(
                !own_image.host_process,
                "{host_app}: an init with its own image is a container"
            );
        }

        let image_app = app_oci(&minimal_app());
        let init = generate_init_oci_spec(&init_container(None, &["true"]), &image_app);
        assert!(!init.host_process, "an image app's init is a container");
    }

    #[test]
    fn init_spec_gets_app_env_and_volume_mounts() {
        let tmp = tempfile::tempdir().unwrap();
        let app: AppSpec = toml::from_str(
            r#"
            image = "myapp:v1"
            env = { DATABASE_URL = "postgres://db/app" }

            [[volumes]]
            path = "/data"

            [[config_file]]
            path = "/etc/myapp/app.conf"
            content = "key = value"
            "#,
        )
        .unwrap();
        let app = generate_oci_spec(
            "web",
            "default",
            &app,
            "default__web-0",
            None,
            "/cg",
            Some(tmp.path()),
            None,
        );
        let init = generate_init_oci_spec(&init_container(Some("migrate:v2"), &["migrate"]), &app);

        assert_eq!(init.process.env, app.process.env);
        assert!(
            init.process
                .env
                .contains(&"DATABASE_URL=postgres://db/app".to_string()),
            "{:?}",
            init.process.env
        );
        for destination in ["/data", "/etc/myapp/app.conf"] {
            let app_mount = app
                .mounts
                .iter()
                .find(|m| m.destination == Path::new(destination))
                .unwrap();
            assert!(
                init.mounts.contains(app_mount),
                "init is missing the app's {destination} mount: {:?}",
                init.mounts
            );
        }
        assert_eq!(init.linux.cgroups_path, app.linux.cgroups_path);
        // The app owns its volumes; an init borrowing them must not take
        // their ownership away from the app's user.
        assert!(init.initialiser && !app.initialiser);
        assert_eq!(init.port_mapping, None);
    }

    #[test]
    fn inline_config_files_with_same_basename_do_not_collide() {
        let tmp = tempfile::tempdir().unwrap();
        let app: AppSpec = toml::from_str(
            r#"
            image = "myapp:v1"

            [[config_file]]
            path = "/etc/a/config.yaml"
            content = "a"

            [[config_file]]
            path = "/etc/b/config.yaml"
            content = "b"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &app,
            "default__web-0",
            None,
            "/cg",
            Some(tmp.path()),
            None,
        );
        let content = |destination: &str| {
            let mount = oci
                .mounts
                .iter()
                .find(|m| m.destination == Path::new(destination))
                .unwrap();
            std::fs::read_to_string(mount.source.as_ref().unwrap()).unwrap()
        };
        assert_eq!(content("/etc/a/config.yaml"), "a");
        assert_eq!(content("/etc/b/config.yaml"), "b");
    }

    #[test]
    fn inline_config_files_are_kept_per_instance() {
        // A rollout writes the new content for the new instance only: the
        // old instance keeps reading the file it started with (#701).
        let tmp = tempfile::tempdir().unwrap();
        let app = |content: &str| -> AppSpec {
            toml::from_str(&format!(
                "image = \"myapp:v1\"\n[[config_file]]\npath = \"/etc/app.conf\"\ncontent = {content:?}\n"
            ))
            .unwrap()
        };
        let source = |instance: &str, content: &str| {
            let oci = generate_oci_spec(
                "web",
                "default",
                &app(content),
                instance,
                None,
                "/cg",
                Some(tmp.path()),
                None,
            );
            oci.mounts
                .iter()
                .find(|m| m.destination == Path::new("/etc/app.conf"))
                .and_then(|m| m.source.clone())
                .unwrap()
        };
        let old = source("default__web-0", "old");
        let new = source("default__web-g1-0", "new");
        assert_ne!(old, new);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "new");
        assert_eq!(
            old.parent().unwrap(),
            inline_config_dir(tmp.path(), "default", "web", "default__web-0")
        );
    }

    #[test]
    fn generate_minimal_app() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        assert_eq!(oci.root.path, "test:v1");
        assert_eq!(oci.process.cwd, "/");
        assert_eq!(oci.process.user.uid, 65534);
        assert!(oci.process.env.is_empty());
    }

    #[test]
    fn port_mapping_set_when_app_declares_a_port() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            port = 8080
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            Some(30017),
            "/cg",
            None,
            None,
        );

        assert_eq!(
            oci.port_mapping,
            Some(PortMapping {
                host_port: 30017,
                container_port: 8080,
            })
        );
    }

    #[test]
    fn port_mapping_absent_without_allocated_host_port() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            port = 8080
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec("web", "default", &spec, "web-0", None, "/cg", None, None);

        assert_eq!(oci.port_mapping, None);
    }

    #[test]
    fn port_mapping_absent_when_app_has_no_port() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            Some(30017),
            "/cg",
            None,
            None,
        );

        assert_eq!(oci.port_mapping, None);
    }

    #[test]
    fn port_mapping_survives_record_round_trip() {
        // New records carry the mapping through serde…
        let spec: AppSpec = toml::from_str(r#"image = "t:v1""#).unwrap();
        let mut oci = generate_oci_spec("web", "default", &spec, "web-0", None, "/cg", None, None);
        oci.port_mapping = Some(PortMapping {
            host_port: 30017,
            container_port: 8080,
        });
        let json = serde_json::to_string(&oci).unwrap();
        let back: OciSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back.port_mapping, oci.port_mapping);

        // …and so does its absence, which serde omits from the record.
        oci.port_mapping = None;
        let json = serde_json::to_string(&oci).unwrap();
        assert!(!json.contains("port_mapping"));
        let back: OciSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back.port_mapping, None);
    }

    fn spec_for(toml_source: &str) -> OciSpec {
        let app: AppSpec = toml::from_str(toml_source).unwrap();
        generate_oci_spec("web", "default", &app, "web-0", None, "/cg", None, None)
    }

    #[test]
    fn image_apps_carry_their_overrides_for_the_runtime() {
        let oci = spec_for(
            r#"
            image = "nginx:1"
            command = ["nginx"]
            args = ["-g", "daemon off;"]
            working_dir = "/srv"
            run_as_user = 101
            "#,
        );
        assert_eq!(
            oci.process.overrides,
            Some(ProcessOverrides {
                command: vec!["nginx".into()],
                args: vec!["-g".into(), "daemon off;".into()],
                working_dir: Some("/srv".into()),
                user: Some(101),
                group: None,
            })
        );
        // Runtimes that can't read the image config still see one argv.
        assert_eq!(oci.process.args, ["nginx", "-g", "daemon off;"]);
        assert_eq!(oci.process.cwd, "/srv");
        assert_eq!(oci.process.user.uid, 101);
    }

    #[test]
    fn an_image_app_without_command_leaves_the_process_to_its_image() {
        let oci = spec_for(r#"image = "redis:8""#);
        assert!(oci.process.args.is_empty());
        assert_eq!(oci.process.overrides, Some(ProcessOverrides::default()));
    }

    #[test]
    fn process_workloads_have_no_image_overrides() {
        let oci = spec_for(r#"script = "echo hi""#);
        assert_eq!(oci.process.overrides, None);
        let oci = spec_for(r#"command = ["sleep", "1"]"#);
        assert_eq!(oci.process.overrides, None);
    }

    #[test]
    fn init_containers_and_jobs_resolve_against_their_image_too() {
        let app: AppSpec = toml::from_str(r#"image = "web:v1""#).unwrap();
        let init = generate_init_oci_spec(&init_container(None, &["migrate"]), &app_oci(&app));
        assert_eq!(
            init.process.overrides.unwrap().command,
            vec!["migrate".to_string()]
        );
        let job: JobSpec = toml::from_str(r#"image = "tool:v1""#).unwrap();
        let job = generate_job_oci_spec("tool", "default", &job, "/cg", None);
        assert_eq!(job.process.overrides, Some(ProcessOverrides::default()));
    }

    #[test]
    fn generate_without_image_uses_filesystem_path() {
        let spec: AppSpec = toml::from_str(r#"command = ["echo", "hi"]"#).unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        assert_eq!(
            oci.root.path,
            "/var/lib/reliaburger/images/default/web/rootfs"
        );
    }

    #[test]
    fn generate_with_env_vars() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            [env]
            FOO = "bar"
            BAZ = "qux"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        assert!(oci.process.env.contains(&"FOO=bar".to_string()));
        assert!(oci.process.env.contains(&"BAZ=qux".to_string()));
    }

    #[test]
    fn generate_encrypted_env_passed_through() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            [env]
            SECRET = "ENC[AGE:abc123]"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        assert!(
            oci.process
                .env
                .contains(&"SECRET=ENC[AGE:abc123]".to_string())
        );
    }

    #[test]
    fn generate_with_decryptor_decrypts_env() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            [env]
            SECRET = "ENC[AGE:abc123]"
            PLAIN = "visible"
            "#,
        )
        .unwrap();
        let decryptor: SecretDecryptor = Box::new(|_enc: &str| Ok("plaintext".to_string()));
        let oci = generate_oci_spec_with_decryptor(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
            Some(&decryptor),
        )
        .unwrap();

        assert!(oci.process.env.contains(&"SECRET=plaintext".to_string()));
        assert!(oci.process.env.contains(&"PLAIN=visible".to_string()));
        assert!(
            !oci.process.env.iter().any(|e| e.contains("ENC[AGE:")),
            "ciphertext leaked into container env"
        );
    }

    #[test]
    fn generate_with_cpu_limits() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            cpu = "500m-1000m"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let resources = oci.linux.resources.unwrap();
        let cpu = resources.cpu.unwrap();
        assert_eq!(cpu.quota, 100_000); // 1000m = full CPU
        assert_eq!(cpu.period, 100_000);
    }

    /// A CPU limit whose quota can't be computed sets no CFS quota rather
    /// than a wrapped or negative one (#2042).
    #[test]
    fn a_cpu_limit_whose_quota_overflows_sets_no_quota() {
        let range = ResourceRange {
            request: 1000,
            limit: u64::MAX,
        };
        let resources = build_resources_from_ranges(Some(&range), None, None).unwrap();
        assert!(resources.cpu.is_none());
        assert_eq!(
            resources.unified.get("cpu.weight").map(String::as_str),
            Some("100")
        );
    }

    #[test]
    fn generate_with_memory_limits() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            memory = "128Mi-512Mi"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let resources = oci.linux.resources.unwrap();
        let memory = resources.memory.unwrap();
        assert_eq!(memory.limit, 512 * 1024 * 1024);
    }

    #[test]
    fn cpu_request_produces_weight_in_unified() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            cpu = "500m-1000m"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let resources = oci.linux.resources.unwrap();
        // Hard limit unchanged: 1000m = a full CPU.
        assert_eq!(resources.cpu.unwrap().quota, 100_000);
        // Request of 500m maps to weight 50 (500 / 10), in the v2 range.
        assert_eq!(resources.unified.get("cpu.weight"), Some(&"50".to_string()));
    }

    #[test]
    fn memory_request_sets_no_soft_limit() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            memory = "128Mi-512Mi"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let resources = oci.linux.resources.unwrap();
        // The limit is the only memory ceiling. A request is a reservation
        // the scheduler counts, never a throttle: as `memory.high` it stalled
        // `runc init` before the workload ran (#1955).
        assert_eq!(resources.memory.unwrap().limit, 512 * 1024 * 1024);
        assert_eq!(resources.unified.get("memory.high"), None);
        assert!(resources.unified.is_empty());
    }

    #[test]
    fn limit_only_does_not_force_weight_or_soft_limit() {
        // A leading `0-` request means "cap it here, but request nothing".
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            cpu = "0-1000m"
            memory = "0-512Mi"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let resources = oci.linux.resources.unwrap();
        // Hard limits still applied…
        assert_eq!(resources.cpu.unwrap().quota, 100_000);
        assert_eq!(resources.memory.unwrap().limit, 512 * 1024 * 1024);
        // …but no request-derived enforcement is forced on the workload.
        assert!(resources.unified.is_empty());
    }

    #[test]
    fn unified_map_omitted_from_json_when_empty() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            cpu = "0-1000m"
            "#,
        )
        .unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let json = serde_json::to_string(&oci).unwrap();
        assert!(!json.contains("unified"));
    }

    #[test]
    fn generate_without_resources_has_only_the_default_process_limit() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );
        let resources = oci.linux.resources.unwrap();
        assert_eq!((resources.cpu, resources.memory), (None, None));
        assert!(resources.unified.is_empty());
        assert_eq!(
            resources.pids,
            Some(OciPidsResources {
                limit: i64::from(DEFAULT_CONTAINER_PIDS)
            })
        );
    }

    #[test]
    fn generate_has_all_namespaces() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let ns_types: Vec<&str> = oci
            .linux
            .namespaces
            .iter()
            .map(|n| n.ns_type.as_str())
            .collect();
        assert!(ns_types.contains(&"pid"));
        assert!(ns_types.contains(&"ipc"));
        assert!(ns_types.contains(&"uts"));
        assert!(ns_types.contains(&"mount"));
        assert!(ns_types.contains(&"network"));
    }

    #[test]
    fn generate_sets_cgroups_path() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/sys/fs/cgroup/reliaburger/default/web/0",
            None,
            None,
        );

        assert_eq!(
            oci.linux.cgroups_path,
            Some("/reliaburger/default/web/0".to_string())
        );
    }

    #[test]
    fn generate_has_standard_mounts() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let mount_paths: Vec<&str> = oci
            .mounts
            .iter()
            .map(|m| m.destination.to_str().unwrap())
            .collect();
        assert!(mount_paths.contains(&"/proc"));
        // `runc exec --tty` needs the container's own devpts (#710).
        assert!(mount_paths.contains(&"/dev/pts"));
        assert!(mount_paths.contains(&"/dev"));
        assert!(mount_paths.contains(&"/sys"));
    }

    /// PKI7: the identity mount source is keyed by instance, so two
    /// replicas of the same app never share (or overwrite) key material.
    #[test]
    fn identity_mount_source_is_per_instance_not_per_app() {
        let tmp = tempfile::tempdir().unwrap();
        let spec = minimal_app();

        let identity_source = |instance_id: &str| {
            let oci = generate_oci_spec(
                "web",
                "default",
                &spec,
                instance_id,
                None,
                "/cg",
                Some(tmp.path()),
                None,
            );
            oci.mounts
                .iter()
                .find(|m| m.destination == std::path::Path::new("/run/reliaburger/identity"))
                .expect("identity mount present")
                .source
                .clone()
                .expect("identity mount has a source")
        };

        let source_0 = identity_source("web-0");
        let source_1 = identity_source("web-1");
        assert_ne!(source_0, source_1, "replicas must not share a source");
        assert!(source_0.ends_with(".identity/web-0"));
        assert!(source_1.ends_with(".identity/web-1"));
    }

    #[test]
    fn generate_with_config_file_source() {
        let mut spec = minimal_app();
        spec.config_file.push(ConfigFileSpec {
            path: PathBuf::from("/etc/app.conf"),
            content: None,
            source: Some("/host/configs/app.conf".to_string()),
        });
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let cf_mount = oci
            .mounts
            .iter()
            .find(|m| m.destination == std::path::Path::new("/etc/app.conf"))
            .expect("config file mount not found");
        assert_eq!(
            cf_mount.source,
            Some(PathBuf::from("/host/configs/app.conf"))
        );
        // #3336: a host file could be a device node or a set-uid binary
        // whoever writes to the node put there; it's never meant as one.
        assert_eq!(cf_mount.options, HOST_CONFIG_FILE_MOUNT_OPTIONS);
        assert_eq!(cf_mount.options, ["bind", "ro", "nosuid", "nodev"]);
    }

    #[test]
    fn generate_with_config_file_inline_content() {
        let tmp = tempfile::tempdir().unwrap();
        let mut spec = minimal_app();
        spec.config_file.push(ConfigFileSpec {
            path: PathBuf::from("/etc/app.conf"),
            content: Some("key = value".to_string()),
            source: None,
        });
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            Some(tmp.path()),
            None,
        );

        let cf_mount = oci
            .mounts
            .iter()
            .find(|m| m.destination == std::path::Path::new("/etc/app.conf"))
            .expect("config file mount not found");
        let source = cf_mount
            .source
            .as_ref()
            .expect("inline config should have source");
        assert!(
            source.exists(),
            "inline config file should be written to disk"
        );
        assert_eq!(std::fs::read_to_string(source).unwrap(), "key = value");
        assert!(cf_mount.options.contains(&"ro".to_string()));
    }

    #[test]
    fn generate_with_volume_hostpath() {
        let mut spec = minimal_app();
        spec.volumes.push(VolumeSpec {
            path: PathBuf::from("/data"),
            source: Some(PathBuf::from("/host/data")),
            size: None,
            holds_devices: false,
        });
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let vol_mount = oci
            .mounts
            .iter()
            .find(|m| m.destination == std::path::Path::new("/data"))
            .expect("volume mount not found");
        assert_eq!(vol_mount.source, Some(PathBuf::from("/host/data")));
        assert!(vol_mount.options.contains(&"rw".to_string()));
    }

    #[test]
    fn generate_with_volume_managed() {
        let mut spec = minimal_app();
        spec.volumes.push(VolumeSpec {
            path: PathBuf::from("/data"),
            source: None,
            size: Some("10Gi".to_string()),
            holds_devices: false,
        });
        let volumes_dir = PathBuf::from("/var/lib/reliaburger/volumes");
        let oci = generate_oci_spec(
            "redis",
            "prod",
            &spec,
            "redis-0",
            None,
            "/cgroup/path",
            Some(&volumes_dir),
            None,
        );

        let vol_mount = oci
            .mounts
            .iter()
            .find(|m| m.destination == std::path::Path::new("/data"))
            .expect("volume mount not found");
        assert_eq!(
            vol_mount.source,
            Some(PathBuf::from(
                "/var/lib/reliaburger/volumes/prod/redis/data"
            ))
        );
        assert!(vol_mount.options.contains(&"rw".to_string()));
    }

    /// #3274, #3336: a volume holds whatever the app, a restored archive,
    /// a moved copy or whatever else writes to a host directory put there,
    /// so a setuid binary or a device node in it means nothing inside the
    /// container. Only a host-path volume that says `holds_devices = true` is
    /// mounted without the two flags.
    #[test]
    fn every_volume_is_mounted_nosuid_and_nodev_unless_a_host_path_holds_devices() {
        let mut spec = minimal_app();
        for (path, source, holds_devices) in [
            ("/data", None, false),
            ("/logs", Some("/host/logs"), false),
            ("/gpu", Some("/host/gpu"), true),
        ] {
            spec.volumes.push(VolumeSpec {
                path: PathBuf::from(path),
                source: source.map(PathBuf::from),
                size: None,
                holds_devices,
            });
        }
        let volumes_dir = PathBuf::from("/var/lib/reliaburger/volumes");
        let oci = generate_oci_spec(
            "redis",
            "prod",
            &spec,
            "redis-0",
            None,
            "/cgroup/path",
            Some(&volumes_dir),
            None,
        );
        let options = |path: &str| {
            oci.mounts
                .iter()
                .find(|m| m.destination == std::path::Path::new(path))
                .expect("volume mount not found")
                .options
                .clone()
        };
        assert_eq!(options("/data"), ["bind", "rw", "nosuid", "nodev"]);
        assert_eq!(options("/logs"), ["bind", "rw", "nosuid", "nodev"]);
        assert_eq!(options("/gpu"), ["bind", "rw"]);
        for volume in &spec.volumes {
            assert_eq!(
                options(volume.path.to_str().unwrap()),
                volume_mount_options(volume),
                "the rootless test mounts with what the spec builder uses"
            );
        }
    }

    #[test]
    fn generate_with_multiple_volumes() {
        let mut spec = minimal_app();
        spec.volumes.push(VolumeSpec {
            path: PathBuf::from("/data"),
            source: Some(PathBuf::from("/host/data")),
            size: None,
            holds_devices: false,
        });
        spec.volumes.push(VolumeSpec {
            path: PathBuf::from("/logs"),
            source: None,
            size: None,
            holds_devices: false,
        });
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let data_mount = oci
            .mounts
            .iter()
            .find(|m| m.destination == std::path::Path::new("/data"));
        let logs_mount = oci
            .mounts
            .iter()
            .find(|m| m.destination == std::path::Path::new("/logs"));
        assert!(data_mount.is_some());
        assert!(logs_mount.is_some());
        // Only the managed volume is recorded as one: runc hands exactly
        // these to the container user and never touches the host path.
        assert_eq!(
            oci.managed_volumes,
            vec![ManagedVolumeMount {
                volumes_dir: PathBuf::from("/var/lib/reliaburger/volumes"),
                source: PathBuf::from("/var/lib/reliaburger/volumes/default/web/logs"),
            }]
        );
    }

    #[test]
    fn generate_serialises_to_json() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let json = serde_json::to_string_pretty(&oci).unwrap();
        assert!(json.contains("\"root\""));
        assert!(json.contains("\"process\""));
        assert!(json.contains("\"linux\""));
        assert!(json.contains("\"namespaces\""));
    }

    #[test]
    fn image_jobs_with_memory_limits_cannot_spill_into_swap() {
        for isolation in [
            crate::config::job::JobRuntime::Runc,
            crate::config::job::JobRuntime::SharedRunc,
        ] {
            let mut spec = minimal_job();
            spec.runtime = isolation;
            spec.memory = Some(crate::config::types::ResourceRange {
                request: 16 << 20,
                limit: 32 << 20,
            });
            let generated = generate_job_oci_spec("work", "default", &spec, "/cg", None);
            assert_eq!(
                generated
                    .linux
                    .resources
                    .unwrap()
                    .unified
                    .get("memory.swap.max")
                    .map(String::as_str),
                Some("0")
            );
        }
        let generated = generate_job_oci_spec("work", "default", &minimal_job(), "/cg", None);
        assert!(generated.linux.resources.is_none());
    }

    // -- generate_job_oci_spec ------------------------------------------------

    fn minimal_job() -> JobSpec {
        toml::from_str(
            r#"
            image = "myapp:v1"
            command = ["echo", "done"]
        "#,
        )
        .unwrap()
    }

    #[test]
    fn generate_job_minimal() {
        let spec = minimal_job();
        let oci = generate_job_oci_spec("migrate", "default", &spec, "/cgroup/path", None);

        assert_eq!(oci.root.path, "myapp:v1");
        assert_eq!(
            oci.process.args,
            vec!["echo".to_string(), "done".to_string()]
        );
        assert!(oci.process.env.is_empty());
        assert!(oci.linux.resources.is_none());
    }

    /// #2386: one fork bomb in one container used to be able to fill the
    /// node's process table.
    #[test]
    fn an_image_app_container_gets_a_default_pids_limit() {
        let pids = |oci: &OciSpec| oci.linux.resources.as_ref().and_then(|r| r.pids.clone());
        let app = app_oci(&minimal_app());
        assert_eq!(pids(&app), Some(OciPidsResources { limit: 4096 }));
        // A limit alone sets no CPU or memory limit.
        let resources = app.linux.resources.clone().unwrap();
        assert_eq!((resources.cpu, resources.memory), (None, None));

        let parent = crate::grill::InstanceId("default__web-0".into());
        let proxy = generate_sidecar_oci_spec(&sidecar("name = \"proxy\""), &app, &parent);
        assert_eq!(pids(&proxy), Some(OciPidsResources { limit: 4096 }));
        // An init runs in the app's cgroup, so it gets the app's limit.
        let init = generate_init_oci_spec(&init_container(None, &["true"]), &app);
        assert_eq!(pids(&init), Some(OciPidsResources { limit: 4096 }));

        // A host app runs on the node, where no container cgroup exists.
        let host = spec_for("exec = \"/usr/bin/true\"");
        assert_eq!(host.linux.resources, None);
        let host_init = generate_init_oci_spec(&init_container(None, &["true"]), &host);
        assert_eq!(host_init.linux.resources, None);
    }

    #[test]
    fn an_app_can_set_its_own_pids_limit() {
        let pids = |oci: &OciSpec| oci.linux.resources.as_ref().and_then(|r| r.pids.clone());
        let app = spec_for("image = 'x:1'\npids = 512");
        assert_eq!(pids(&app), Some(OciPidsResources { limit: 512 }));
        let raised = spec_for("image = 'x:1'\npids = 32768\nmemory = '64Mi-1Gi'");
        assert_eq!(pids(&raised), Some(OciPidsResources { limit: 32768 }));
        assert!(raised.linux.resources.unwrap().memory.is_some());
        let init = generate_init_oci_spec(&init_container(None, &["true"]), &app);
        assert_eq!(pids(&init), Some(OciPidsResources { limit: 512 }));

        // A sidecar has its own cgroup and its own `pids`.
        let parent = crate::grill::InstanceId("default__web-0".into());
        let proxy =
            generate_sidecar_oci_spec(&sidecar("name = \"proxy\"\npids = 128"), &app, &parent);
        assert_eq!(pids(&proxy), Some(OciPidsResources { limit: 128 }));
    }

    #[test]
    fn a_fresh_job_container_enforces_an_explicit_pids_limit() {
        let mut spec = minimal_job();
        spec.pids = Some(crate::config::types::PidsLimit::try_from(512).unwrap());
        let oci = generate_job_oci_spec("migrate", "default", &spec, "/cg", None);
        let resources = oci.linux.resources.clone().unwrap();
        assert_eq!(resources.pids, Some(OciPidsResources { limit: 512 }));
        // A pids limit alone sets no CPU or memory limit.
        assert_eq!((resources.cpu, resources.memory), (None, None));
        // runc reads the OCI field `linux.resources.pids.limit`.
        let json = serde_json::to_value(&oci).unwrap();
        assert_eq!(
            json["linux"]["resources"]["pids"],
            serde_json::json!({ "limit": 512 })
        );
        // It combines with CPU and memory rather than replacing them.
        spec.memory = Some(ResourceRange::parse_memory("64Mi").unwrap());
        let combined = generate_job_oci_spec("migrate", "default", &spec, "/cg", None)
            .linux
            .resources
            .unwrap();
        assert_eq!(combined.pids, Some(OciPidsResources { limit: 512 }));
        assert!(combined.memory.is_some());
    }

    // -- OOM score (#984) -----------------------------------------------------

    #[test]
    fn workloads_are_the_oom_killers_first_choice_before_bun() {
        // Bun's units ask for -900; every workload must sit well above it,
        // and above zero, so a global OOM takes a workload or a task first.
        const _: () = assert!(WORKLOAD_OOM_SCORE_ADJ > 0);
        const _: () = assert!(WORKLOAD_OOM_SCORE_ADJ <= 1000);
        let app = app_oci(&minimal_app());
        let host_app: AppSpec = toml::from_str(r#"exec = "/bin/true""#).unwrap();
        let host_app = app_oci(&host_app);
        let init = generate_init_oci_spec(&init_container(None, &["true"]), &app);
        let job = generate_job_oci_spec("migrate", "default", &minimal_job(), "/cg", None);
        let host_job: JobSpec = toml::from_str(r#"script = "true""#).unwrap();
        let host_job = generate_job_oci_spec("tidy", "default", &host_job, "/cg", None);
        for (what, spec) in [
            ("app", &app),
            ("host app", &host_app),
            ("init container", &init),
            ("job", &job),
            ("host job", &host_job),
        ] {
            assert_eq!(
                spec.process.oom_score_adj,
                Some(WORKLOAD_OOM_SCORE_ADJ),
                "{what}"
            );
        }
    }

    #[test]
    fn oom_score_is_written_as_the_oci_process_field() {
        // runc reads `process.oomScoreAdj` from config.json.
        let job = generate_job_oci_spec("migrate", "default", &minimal_job(), "/cg", None);
        let json = serde_json::to_value(&job).unwrap();
        assert_eq!(
            json["process"]["oomScoreAdj"],
            serde_json::json!(WORKLOAD_OOM_SCORE_ADJ)
        );
        // A spec without one (an internal runtime command) leaves the field
        // out, so the process keeps the score it inherits.
        let mut inherited = job.clone();
        inherited.process.oom_score_adj = None;
        let json = serde_json::to_value(&inherited).unwrap();
        assert!(json["process"].get("oomScoreAdj").is_none(), "{json}");
        let back: OciSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back.process.oom_score_adj, None);
    }

    #[test]
    fn generate_job_has_standard_mounts() {
        let spec = minimal_job();
        let oci = generate_job_oci_spec("migrate", "default", &spec, "/cgroup/path", None);

        let mount_paths: Vec<&str> = oci
            .mounts
            .iter()
            .map(|m| m.destination.to_str().unwrap())
            .collect();
        assert!(mount_paths.contains(&"/proc"));
        assert!(mount_paths.contains(&"/dev"));
        assert!(mount_paths.contains(&"/sys"));
    }

    #[test]
    fn generate_job_with_no_command() {
        let spec: JobSpec = toml::from_str(r#"image = "myapp:v1""#).unwrap();
        let oci = generate_job_oci_spec("cleanup", "default", &spec, "/cgroup/path", None);

        assert!(oci.process.args.is_empty());
    }

    // -- OciIdMapping ----------------------------------------------------------

    #[test]
    fn oci_id_mapping_serialises_correctly() {
        let mapping = OciIdMapping {
            container_id: 0,
            host_id: 1000,
            size: 1,
        };
        let json = serde_json::to_value(&mapping).unwrap();
        assert_eq!(json["containerID"], 0);
        assert_eq!(json["hostID"], 1000);
        assert_eq!(json["size"], 1);
    }

    #[test]
    fn uid_gid_mappings_omitted_when_none() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );

        let json = serde_json::to_string(&oci).unwrap();
        assert!(!json.contains("uidMappings"));
        assert!(!json.contains("gidMappings"));
    }

    // -- Sidecars (#1120) -----------------------------------------------------

    fn sidecar(toml: &str) -> crate::config::app::SidecarSpec {
        let app: AppSpec =
            toml::from_str(&format!("image = \"x:1\"\n[[sidecar]]\n{toml}")).unwrap();
        app.sidecar.into_iter().next().unwrap()
    }

    #[test]
    fn a_sidecar_joins_its_parents_network_namespace_and_nothing_else_does() {
        let app = app_oci(&minimal_app());
        let parent = crate::grill::InstanceId("default__web-0".into());
        let spec = generate_sidecar_oci_spec(&sidecar("name = \"proxy\""), &app, &parent);

        assert_eq!(
            spec.joined_network(),
            Some("/var/run/netns/rb-default__web-0")
        );
        assert_eq!(
            app.joined_network(),
            None,
            "the app gets a namespace of its own"
        );
        // Every other namespace is its own, as for any container.
        for ns in spec
            .linux
            .namespaces
            .iter()
            .filter(|ns| ns.ns_type != "network")
        {
            assert_eq!(ns.path, None, "{}", ns.ns_type);
        }
        assert_eq!(
            sidecar_instance_id(&parent, "proxy").0,
            "default__web-0__sidecar-proxy"
        );
        let sidecar = sidecar_instance_id(&parent, "proxy");
        assert_eq!(sidecar_parent(&sidecar), Some((parent.clone(), "proxy")));
        assert_eq!(sidecar_parent(&parent), None, "an instance is no sidecar");
    }

    /// #1315: a sidecar's spec carries its own stop policy, which is where
    /// the runtime reads its stop signal.
    #[test]
    fn a_sidecars_spec_carries_its_own_stop_policy() {
        let app = app_oci(&minimal_app());
        let parent = crate::grill::InstanceId("default__web-0".into());
        let spec = generate_sidecar_oci_spec(
            &sidecar("name = \"logs\"\nstop_signal = \"SIGQUIT\"\nstop_grace = \"20s\""),
            &app,
            &parent,
        );
        let stop = spec.stop.expect("the sidecar's stop policy");
        assert_eq!(stop.signal, Some(crate::grill::stop::StopSignal::Quit));
        assert_eq!(stop.grace, Some(std::time::Duration::from_secs(20)));
        let plain = generate_sidecar_oci_spec(&sidecar("name = \"proxy\""), &app, &parent);
        assert_eq!(plain.stop, None);
    }

    /// #2335: the spec names the host paths it mounts, so a restart can ask
    /// about exactly those, and the sidecar and init specs built from it
    /// carry them with the mounts they copy.
    #[test]
    fn the_spec_records_the_apps_host_paths_and_a_sidecar_and_an_init_carry_them() {
        let app: AppSpec = toml::from_str(
            r#"
            image = "web:v1"
            [[volumes]]
            source = "/srv/import"
            path = "/data"
            [[volumes]]
            path = "/cache"
            [[config_file]]
            source = "/etc/shared/app.yaml"
            path = "/etc/app.yaml"
            [[config_file]]
            content = "a: 1"
            path = "/etc/inline.yaml"
            [[sidecar]]
            name = "proxy"
            [[init]]
            command = ["migrate"]
            "#,
        )
        .unwrap();
        let volumes = tempfile::tempdir().unwrap();
        let oci = generate_oci_spec(
            "web",
            "default",
            &app,
            "default__web-0",
            None,
            "/cg",
            Some(volumes.path()),
            None,
        );
        // Only the app's own sources: not the managed volume, the inline
        // config file's copy or the identity directory, which are the node's.
        let expected = vec![
            PathBuf::from("/etc/shared/app.yaml"),
            PathBuf::from("/srv/import"),
        ];
        assert_eq!(oci.host_path_sources, expected);
        let parent = crate::grill::InstanceId("default__web-0".into());
        let sidecar = generate_sidecar_oci_spec(&app.sidecar[0], &oci, &parent);
        assert_eq!(sidecar.host_path_sources, expected);
        assert_eq!(
            generate_init_oci_spec(&app.init[0], &oci).host_path_sources,
            expected
        );
    }

    /// #1122: the gates admitted the app's runtime knobs for the app's own
    /// container, so a sidecar built from its finished spec carries none.
    #[test]
    fn a_sidecar_gets_none_of_the_apps_runtime_knobs() {
        let app = app_oci(
            &toml::from_str(
                "image = \"vpn:1\"\n[runtime]\ncapabilities = [\"IPC_OWNER\"]\n\
                 devices = [{ path = \"/dev/net/tun\" }]\n",
            )
            .unwrap(),
        );
        assert!(app.runtime_knobs.is_some(), "the app carries its knobs");
        let parent = crate::grill::InstanceId("default__vpn-0".into());
        let spec = generate_sidecar_oci_spec(&sidecar("name = \"proxy\""), &app, &parent);
        assert_eq!(spec.runtime_knobs, None);
        assert!(spec.linux.sysctl.is_empty() && spec.linux.devices.is_empty());
        assert_eq!(spec.process.capabilities, None);
    }

    #[test]
    fn a_sidecar_runs_its_own_image_and_argv_or_the_apps_image() {
        let app = app_oci(&toml::from_str("image = \"myapp:v1\"").unwrap());
        let parent = crate::grill::InstanceId("default__web-0".into());
        let proxy = generate_sidecar_oci_spec(
            &sidecar(
                "name = \"proxy\"\nimage = \"envoy:1.31\"\ncommand = [\"envoy\"]\n\
                 args = [\"-c\", \"/etc/envoy.yaml\"]",
            ),
            &app,
            &parent,
        );
        assert_eq!(proxy.root.path, "envoy:1.31");
        assert_eq!(proxy.process.args, ["envoy", "-c", "/etc/envoy.yaml"]);
        let overrides = proxy.process.overrides.unwrap();
        assert_eq!(overrides.command, ["envoy"]);
        assert_eq!(overrides.args, ["-c", "/etc/envoy.yaml"]);

        let worker = generate_sidecar_oci_spec(
            &sidecar("name = \"worker\"\ncommand = [\"/app/worker\"]"),
            &app,
            &parent,
        );
        assert_eq!(worker.root.path, "myapp:v1");
        assert!(!worker.host_process);
    }

    #[test]
    fn a_sidecar_gets_the_apps_env_and_mounts_with_its_own_env_on_top() {
        let tmp = tempfile::tempdir().unwrap();
        let app: AppSpec = toml::from_str(
            r#"
            image = "myapp:v1"
            env = { MODE = "app", DATABASE_URL = "postgres://db/app" }

            [[volumes]]
            path = "/data"
            "#,
        )
        .unwrap();
        let app = generate_oci_spec(
            "web",
            "default",
            &app,
            "default__web-0",
            None,
            "/cg",
            Some(tmp.path()),
            None,
        );
        let spec = generate_sidecar_oci_spec(
            &sidecar(
                "name = \"logs\"\nenv = { MODE = \"sidecar\", TOKEN = \"PROVIDER[vault:logs/token]\" }",
            ),
            &app,
            &crate::grill::InstanceId("default__web-0".into()),
        );

        let mut env = spec.process.env.clone();
        env.sort();
        assert_eq!(
            env,
            [
                "DATABASE_URL=postgres://db/app",
                "MODE=sidecar",
                "TOKEN=PROVIDER[vault:logs/token]",
            ]
        );
        assert_eq!(spec.mounts, app.mounts);
        // Borrowed volumes stay the app's.
        assert!(spec.initialiser);
        assert_eq!(spec.port_mapping, None);
    }

    #[test]
    fn a_sidecar_has_its_own_cgroup_and_limits_beside_the_apps() {
        let app: AppSpec = toml::from_str("image = \"myapp:v1\"\ncpu = \"1\"").unwrap();
        let app = generate_oci_spec(
            "web",
            "default",
            &app,
            "default__web-0",
            None,
            "/sys/fs/cgroup/reliaburger/default/web/0",
            None,
            None,
        );
        let spec = generate_sidecar_oci_spec(
            &sidecar("name = \"proxy\"\ncpu = \"100m-200m\"\nmemory = \"64Mi-128Mi\""),
            &app,
            &crate::grill::InstanceId("default__web-0".into()),
        );
        assert_eq!(
            spec.linux.cgroups_path.as_deref(),
            Some("/reliaburger/default/web/0-sidecar-proxy")
        );
        let resources = spec.linux.resources.unwrap();
        assert_eq!(resources.memory.unwrap().limit, 128 * 1024 * 1024);
        assert_eq!(resources.cpu.unwrap().quota, 20_000);
    }

    // -- Network namespace path -----------------------------------------------

    #[test]
    fn standard_namespaces_without_netns_path() {
        let ns = standard_namespaces(None);
        let net = ns.iter().find(|n| n.ns_type == "network").unwrap();
        assert!(net.path.is_none());
    }

    #[test]
    fn standard_namespaces_with_netns_path() {
        let ns = standard_namespaces(Some("/var/run/netns/rb-web-0"));
        let net = ns.iter().find(|n| n.ns_type == "network").unwrap();
        assert_eq!(net.path.as_deref(), Some("/var/run/netns/rb-web-0"));
    }

    #[test]
    fn generate_with_netns_path_sets_network_namespace() {
        let spec = minimal_app();
        let oci = generate_oci_spec(
            "web",
            "default",
            &spec,
            "web-0",
            None,
            "/cgroup/path",
            None,
            Some("/var/run/netns/rb-web-0"),
        );

        let net_ns = oci
            .linux
            .namespaces
            .iter()
            .find(|n| n.ns_type == "network")
            .unwrap();
        assert_eq!(net_ns.path.as_deref(), Some("/var/run/netns/rb-web-0"));
    }

    // -- Secret decryption ---------------------------------------------------

    #[test]
    fn build_env_with_decryptor_decrypts_secrets() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            [env]
            PLAIN = "hello"
            SECRET = "ENC[AGE:encrypted-data]"
            "#,
        )
        .unwrap();

        let decryptor: SecretDecryptor = Box::new(|_encrypted| Ok("decrypted-value".to_string()));
        let env = build_env_with_decryptor(&spec, Some(&decryptor)).unwrap();

        assert!(env.contains(&"PLAIN=hello".to_string()));
        assert!(env.contains(&"SECRET=decrypted-value".to_string()));
    }

    #[test]
    fn build_env_with_decryptor_fails_closed_on_error() {
        // M4: a decryption failure is an error, so the caller blocks the start
        // — it no longer injects `SECRET=DECRYPT_ERROR:...` and runs anyway.
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            [env]
            SECRET = "ENC[AGE:bad-data]"
            "#,
        )
        .unwrap();

        let decryptor: SecretDecryptor = Box::new(|_encrypted| Err("key not found".to_string()));
        let result = build_env_with_decryptor(&spec, Some(&decryptor));
        let err = result.unwrap_err();
        assert!(err.contains("SECRET"), "{err}");
        assert!(err.contains("key not found"), "{err}");
    }

    #[test]
    fn build_env_without_decryptor_passes_through() {
        let spec: AppSpec = toml::from_str(
            r#"
            image = "test:v1"
            [env]
            SECRET = "ENC[AGE:abc123]"
            "#,
        )
        .unwrap();

        let env = build_env_with_decryptor(&spec, None).unwrap();
        assert!(env.contains(&"SECRET=ENC[AGE:abc123]".to_string()));
    }

    // -- Journal copies of a retired spec -------------------------------------

    fn spec_with_env(env: &[&str]) -> OciSpec {
        let mut oci = generate_oci_spec(
            "web",
            "default",
            &minimal_app(),
            "web-0",
            None,
            "/cgroup/path",
            None,
            None,
        );
        oci.process.env = env.iter().map(|entry| entry.to_string()).collect();
        oci
    }

    #[test]
    fn without_environment_values_keeps_only_variable_names() {
        let oci = spec_with_env(&["SECRET=plaintext", "EMPTY=", "URL=a=b"]);
        let scrubbed = oci.without_environment_values();
        assert_eq!(scrubbed.process.env, vec!["SECRET", "EMPTY", "URL"]);
        assert_eq!(scrubbed.process.args, oci.process.args);
        assert_eq!(scrubbed.linux, oci.linux);
        assert_eq!(scrubbed.without_environment_values(), scrubbed);
    }

    #[test]
    fn a_spec_matches_its_live_and_its_scrubbed_journal_copy() {
        let oci = spec_with_env(&["SECRET=plaintext", "PLAIN=visible"]);
        assert!(oci.matches_journal(&oci));
        assert!(oci.matches_journal(&oci.without_environment_values()));
    }

    #[test]
    fn a_live_journal_copy_must_match_every_environment_value() {
        let journal = spec_with_env(&["SECRET=plaintext"]);
        assert!(!spec_with_env(&["SECRET=other"]).matches_journal(&journal));
        assert!(!spec_with_env(&["SECRET"]).matches_journal(&journal));
    }

    #[test]
    fn a_scrubbed_journal_copy_still_refuses_a_different_request() {
        let journal = spec_with_env(&["SECRET=plaintext"]).without_environment_values();
        assert!(!spec_with_env(&["OTHER=plaintext"]).matches_journal(&journal));
        assert!(!spec_with_env(&[]).matches_journal(&journal));
        let mut moved = spec_with_env(&["SECRET=plaintext"]);
        moved.process.args = vec!["elsewhere".into()];
        assert!(!moved.matches_journal(&journal));
    }

    /// What the supervisor keeps for a launch with a `PROVIDER[...]`
    /// variable (#1123): the reference, with the variable declared.
    fn spec_with_provider(env: &[&str], declared: &[&str]) -> OciSpec {
        let mut oci = spec_with_env(env);
        oci.process.provider_env = declared.iter().map(|name| name.to_string()).collect();
        oci
    }

    /// The copy a runtime got and journalled: the value resolved, and no
    /// declaration left.
    fn resolved(oci: &OciSpec, env: &[&str]) -> OciSpec {
        let mut launched = oci.clone();
        launched.process.env = env.iter().map(|entry| entry.to_string()).collect();
        launched.process.provider_env.clear();
        launched
    }

    /// #2334: the record keeps the reference and the journal the value the
    /// provider gave, so the two must still match, live or retired, from
    /// either side.
    #[test]
    fn a_spec_with_a_provider_reference_matches_its_resolved_journal_copy() {
        let record = spec_with_provider(
            &[
                "DB_PASSWORD=PROVIDER[vault:secret/db#password]",
                "MODE=plain",
            ],
            &["DB_PASSWORD"],
        );
        let journal = resolved(&record, &["DB_PASSWORD=s3cret", "MODE=plain"]);
        assert!(record.matches_journal(&journal));
        assert!(record.matches_journal(&journal.without_environment_values()));
        assert!(journal.matches_journal(&record));
    }

    /// Only the provider's value may differ: every other part of the spec,
    /// the other variables included, still has to match.
    #[test]
    fn a_provider_journal_copy_still_refuses_a_different_request() {
        let record = spec_with_provider(
            &[
                "DB_PASSWORD=PROVIDER[vault:secret/db#password]",
                "MODE=plain",
            ],
            &["DB_PASSWORD"],
        );
        let journal = resolved(&record, &["DB_PASSWORD=s3cret", "MODE=plain"]);

        let mut moved = record.clone();
        moved.process.args = vec!["elsewhere".into()];
        assert!(!moved.matches_journal(&journal));
        assert!(!moved.matches_journal(&journal.without_environment_values()));

        let other_mode = spec_with_provider(
            &[
                "DB_PASSWORD=PROVIDER[vault:secret/db#password]",
                "MODE=loud",
            ],
            &["DB_PASSWORD"],
        );
        assert!(!other_mode.matches_journal(&journal));

        let renamed = spec_with_provider(
            &["DB_TOKEN=PROVIDER[vault:secret/db#password]", "MODE=plain"],
            &["DB_TOKEN"],
        );
        assert!(!renamed.matches_journal(&journal));

        // A literal value that only looks like a reference isn't resolved
        // (#1819), so it must match exactly.
        let literal = spec_with_env(&["DB_PASSWORD=PROVIDER[vault:secret/db#password]"]);
        assert!(!literal.matches_journal(&resolved(&literal, &["DB_PASSWORD=s3cret"])));
    }

    #[test]
    fn all_workload_generators_preserve_the_host_cgroup_identity() {
        let path = "/sys/fs/cgroup/reliaburger/test/web/3";
        let specifications = [
            generate_oci_spec(
                "web",
                "test",
                &minimal_app(),
                "test__web-3",
                None,
                path,
                None,
                None,
            ),
            generate_job_oci_spec("web", "test", &minimal_job(), path, None),
            generate_init_oci_spec(
                &init_container(None, &["true"]),
                &generate_oci_spec(
                    "web",
                    "test",
                    &minimal_app(),
                    "test__web-3",
                    None,
                    path,
                    None,
                    None,
                ),
            ),
        ];
        for specification in specifications {
            assert_eq!(
                specification.linux.cgroups_path.as_deref(),
                Some("/reliaburger/test/web/3")
            );
            assert_eq!(
                specification.linux.host_cgroup_path().as_deref(),
                Some(Path::new(path))
            );
        }
    }

    #[test]
    fn recovered_cgroup_paths_refuse_ambiguous_or_legacy_identity() {
        let mut specification =
            generate_init_oci_spec(&init_container(None, &[]), &app_oci(&minimal_app()));
        for invalid in [
            "",
            "/",
            "relative",
            "/a/../b",
            "/a/./b",
            "/a//b",
            "/a/",
            "/sys/fs/cgroup/web",
        ] {
            specification.linux.cgroups_path = Some(invalid.into());
            assert!(
                specification.linux.host_cgroup_path().is_none(),
                "accepted {invalid:?}"
            );
        }
        specification.linux.cgroups_path = None;
        assert!(specification.linux.host_cgroup_path().is_none());
    }
}
