//! Bounded image-compatible command slots beneath the common job lifecycle.
#[cfg(target_os = "linux")]
mod pool;
#[cfg(any(target_os = "linux", test))]
pub mod timings;
#[cfg(target_os = "linux")]
pub(crate) use pool::{CommandReporting, ReusablePool};
#[cfg(any(target_os = "linux", test))]
mod protocol;
use crate::config::job::JobSpec;
use crate::config::types::ResourceRange;
use crate::meat::Resources;

/// Upper bound on retained helpers per node-local owned executor pool.
pub(crate) const MAX_EXECUTOR_SLOTS: usize = 32;

/// Per-node concurrency for a reusable array that doesn't set one.
///
/// Kept below [`MAX_EXECUTOR_SLOTS`]: with every context committed, slow
/// preparation and one-second idle expiry hit each new context, and the
/// measured shared throughput fell from a median of 3,150/s at 27 to 500/s
/// at 32 (docs/qualification/2026-10-09-timed-job-scenarios). Host commands
/// still reach their plateau at 27. An explicit `per_node_concurrency`
/// overrides this, up to the pool size.
pub(crate) const DEFAULT_REUSABLE_CONCURRENCY: u32 = 27;

/// Explicit reservation for the container's idle command helper.
pub const HELPER_CPU_REQUEST: u64 = 10;
/// The helper is independently capped, outside each command's memory limit.
/// This is the host helper's whole cap, and the helper's own share of a
/// container helper's.
pub const HELPER_MEMORY_BYTES: u64 = 8 << 20;
/// A shared-runc executor's helper cap and reservation: the helper's own
/// [`HELPER_MEMORY_BYTES`] plus [`RUNC_INIT_MEMORY_BYTES`], since `runc init`
/// runs in the helper's cgroup before the helper does (#1957).
///
/// [`RUNC_INIT_MEMORY_BYTES`]: crate::grill::oci::RUNC_INIT_MEMORY_BYTES
pub const CONTAINER_HELPER_MEMORY_BYTES: u64 =
    HELPER_MEMORY_BYTES + crate::grill::oci::RUNC_INIT_MEMORY_BYTES;
/// A command's `pids.max` when its job doesn't set `pids`.
pub const DEFAULT_COMMAND_PIDS: u32 = 256;
/// The helper's own `pids.max`, outside every command's limit.
pub const HELPER_PIDS: u32 = 16;

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ExecutorKey([u8; 32]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExecutorProfile {
    pub cpu: ResourceRange,
    pub memory: ResourceRange,
    /// The command cgroup's `pids.max`.
    pub pids: u32,
    /// The helper cgroup's `memory.max`: [`CONTAINER_HELPER_MEMORY_BYTES`]
    /// for a shared-runc executor, [`HELPER_MEMORY_BYTES`] for a host one.
    pub helper_memory: u64,
    pub reservation: Resources,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ExecutorError {
    #[error("executor refused: {0}")]
    Configuration(&'static str),
    /// The executor or its slot isn't usable right now: an old executor
    /// hasn't retired, or the helper's state is missing. Not the job's fault.
    #[cfg(any(target_os = "linux", test))]
    #[error("executor unavailable: {0}")]
    Unavailable(&'static str),
    #[cfg(any(target_os = "linux", test))]
    #[error("cannot encode executor configuration: {0}")]
    Encoding(serde_json::Error),
    #[cfg(any(target_os = "linux", test))]
    #[error("executor I/O: {0}")]
    Io(std::io::Error),
    #[cfg(any(target_os = "linux", test))]
    #[error("executor runtime: {0}")]
    Runtime(crate::grill::GrillError),
    #[cfg(any(target_os = "linux", test))]
    #[error("executor protocol: {0}")]
    Protocol(String),
}

crate::error_chain::cause_from!(
    #[cfg(any(target_os = "linux", test))]
    ExecutorError::Encoding(serde_json::Error),
    #[cfg(any(target_os = "linux", test))]
    ExecutorError::Io(std::io::Error),
    #[cfg(any(target_os = "linux", test))]
    ExecutorError::Runtime(crate::grill::GrillError),
);

#[cfg(any(target_os = "linux", test))]
impl ExecutorError {
    /// Whether a fresh executor could get past this startup failure: the
    /// runtime, the host or the helper failed, not the job's configuration.
    pub(crate) fn is_transient(&self) -> bool {
        match self {
            Self::Configuration(_) | Self::Encoding(_) => false,
            Self::Runtime(error) => !error.refuses_spec(),
            Self::Io(_) | Self::Unavailable(_) | Self::Protocol(_) => true,
        }
    }
}

/// How an attempt ends when the helper couldn't spawn the command, from the
/// `errno` it reported. An executable that is missing, not executable or
/// malformed is the job's spec, so the task is refused. Anything else (no
/// memory, no processes left, too many open files) is the host, and the
/// command never ran, so it's a launch failure the task pool retries (#889).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn helper_spawn_outcome(errno: u32) -> crate::bun::task_executor::AttemptOutcome {
    use crate::bun::task_executor::AttemptOutcome;
    use nix::errno::Errno;
    let code = i32::try_from(errno).unwrap_or(i32::MAX);
    let reason = format!(
        "atomic cgroup launch: {}",
        std::io::Error::from_raw_os_error(code)
    );
    match Errno::from_raw(code) {
        Errno::ENOENT
        | Errno::ENOTDIR
        | Errno::EACCES
        | Errno::EPERM
        | Errno::ENOEXEC
        | Errno::E2BIG
        | Errno::ELOOP
        | Errno::ENAMETOOLONG
        | Errno::EISDIR => AttemptOutcome::Refused { reason },
        _ => AttemptOutcome::LaunchFailed { reason },
    }
}

#[cfg(any(target_os = "linux", test))]
impl ExecutorKey {
    pub(crate) fn new(template: &JobSpec) -> Result<Self, ExecutorError> {
        use sha2::{Digest, Sha256};
        template
            .validate_runtime()
            .map_err(ExecutorError::Configuration)?;
        let reference = if template.runtime == crate::config::job::JobRuntime::Process {
            None
        } else {
            let image = template
                .image
                .as_deref()
                .ok_or(ExecutorError::Configuration("an image is required"))?;
            let reference = crate::grill::image::ImageReference::parse(image)
                .map_err(|_| ExecutorError::Configuration("invalid image reference"))?;
            if !reference.tag.strip_prefix("sha256:").is_some_and(|digest| {
                digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) {
                return Err(ExecutorError::Configuration(
                    "the admitted image must be pinned by digest",
                ));
            }
            Some(reference)
        };
        if template.env.values().any(|value| value.is_encrypted()) {
            return Err(ExecutorError::Configuration(
                "credentials must be resolved against live namespace keys",
            ));
        }
        let profile = ExecutorProfile::new(template)?;
        let mut compatible = template.clone();
        compatible.image = reference.map(|image| image.full_reference());
        compatible.exec = None;
        compatible.namespace = Some(template.namespace.as_deref().unwrap_or("default").into());
        compatible.command = None;
        compatible.schedule = None;
        compatible.run_before.clear();
        compatible.script = None;
        compatible.cpu = Some(profile.cpu);
        compatible.memory = Some(profile.memory);
        // An omitted limit and an explicit 256 build the same task cgroup.
        compatible.pids = template
            .pids
            .filter(|limit| limit.get() != DEFAULT_COMMAND_PIDS);
        let encoded = serde_json::to_vec(&compatible)?;
        Ok(Self(Sha256::digest(encoded).into()))
    }

    /// This key for the tasks of one job. An executor's task cgroup answers
    /// to one job's run identity, which another namespace's `allow_from` may
    /// name (#737), so jobs with the same template never share an executor.
    pub(crate) fn for_job(self, job: Option<&str>) -> Self {
        use sha2::{Digest, Sha256};
        let Some(job) = job else {
            return self;
        };
        let mut digest = Sha256::new();
        digest.update(self.0);
        digest.update(job.as_bytes());
        Self(digest.finalize().into())
    }
}
impl ExecutorProfile {
    pub(crate) fn new(template: &JobSpec) -> Result<Self, ExecutorError> {
        let cpu = template.cpu.unwrap_or(ResourceRange {
            request: 1000,
            limit: 1000,
        });
        let memory = template.memory.unwrap_or(ResourceRange {
            request: 64 << 20,
            limit: 64 << 20,
        });
        if cpu.request == 0
            || cpu.limit < cpu.request
            || cpu.limit.checked_mul(100_000).is_none()
            || memory.request == 0
            || memory.limit < memory.request
            || memory.limit > i64::MAX as u64
        {
            return Err(ExecutorError::Configuration(
                "unsupported CPU or memory range",
            ));
        }
        let helper_memory = if template.runtime == crate::config::job::JobRuntime::Process {
            HELPER_MEMORY_BYTES
        } else {
            CONTAINER_HELPER_MEMORY_BYTES
        };
        let reservation = Resources::new(
            cpu.request
                .checked_add(HELPER_CPU_REQUEST)
                .ok_or(ExecutorError::Configuration("CPU reservation overflow"))?,
            memory
                .request
                .checked_add(helper_memory)
                .ok_or(ExecutorError::Configuration("memory reservation overflow"))?,
            0,
        );
        Ok(Self {
            cpu,
            memory,
            pids: template
                .pids
                .map_or(DEFAULT_COMMAND_PIDS, crate::config::types::PidsLimit::get),
            helper_memory,
            reservation,
        })
    }

    /// The files of the executor's `task` cgroup, where every command it runs
    /// lands, and the value each gets, in the order they are written.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn task_cgroup_files(&self) -> [(&'static str, String); 7] {
        let cpu_max = if self.cpu.limit < 10 {
            format!("{} 1000000", self.cpu.limit * 1000)
        } else {
            crate::grill::cpu_max_from_millicores(self.cpu.limit)
        };
        [
            ("cpu.max", cpu_max),
            (
                "cpu.weight",
                crate::grill::cgroup::cpu_weight_from_millicores(self.cpu.request).to_string(),
            ),
            ("memory.max", self.memory.limit.to_string()),
            ("memory.swap.max", "0".into()),
            // A memory request is a scheduling reservation, not a throttle:
            // the limit is the only ceiling, as for a container (#1955).
            ("memory.high", "max".into()),
            ("memory.oom.group", "1".into()),
            ("pids.max", self.pids.to_string()),
        ]
    }
}

/// A bounded live tail for one command, never the next occupant of its slot.
pub(crate) struct CommandLogStream {
    state: std::sync::Mutex<(
        std::collections::VecDeque<crate::ketchup::types::CapturedLine>,
        usize,
    )>,
    changed: tokio::sync::broadcast::Sender<crate::ketchup::types::CapturedLine>,
}
impl CommandLogStream {
    #[cfg(target_os = "linux")]
    pub(crate) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            state: Default::default(),
            changed: tokio::sync::broadcast::channel(256).0,
        })
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn push(&self, line: crate::ketchup::types::CapturedLine) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1 += line.line.len();
        state.0.push_back(line.clone());
        while state.0.len() > 256 || state.1 > 65_536 {
            if let Some(old) = state.0.pop_front() {
                state.1 -= old.line.len();
            }
        }
        let _ = self.changed.send(line);
    }
    pub(crate) async fn follow(
        &self,
        output: tokio::sync::mpsc::Sender<crate::ketchup::types::CapturedLine>,
        retired: &tokio_util::sync::CancellationToken,
    ) {
        let (history, mut live) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.0.iter().cloned().collect::<Vec<_>>(),
                self.changed.subscribe(),
            )
        };
        for line in history {
            if output.send(line).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! { biased;
                () = retired.cancelled() => return,
                line = live.recv() => match line {
                    Ok(line) => if output.send(line).await.is_err() { return; },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let _ = output.send(crate::ketchup::types::CapturedLine { stream: crate::ketchup::types::LogStream::Stderr,
                            line: "Live log reader fell behind; query the stored run logs for the missing lines".into(), position: None }).await;
                    },
                    Err(_) => return,
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn template() -> JobSpec {
        toml::from_str("image='fixture@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\nnamespace='tenant-a'\nruntime='shared-runc'\ncpu='100m-1000m'\nmemory='32Mi-64Mi'\n[env]\nTOKEN='first'").unwrap()
    }
    #[test]
    fn executor_key_for_a_job_matches_its_known_answer() {
        // SHA-256 of 32 zero bytes followed by "x".
        let key = ExecutorKey([0; 32]).for_job(Some("x"));
        assert_eq!(
            hex::encode(key.0),
            "fdded6faced1af47fdaaac589602f58e0e040a882627806c42ddcc38da604cf0"
        );
    }
    #[test]
    fn startup_retries_runtime_host_and_helper_failures_but_not_refusals() {
        let timed_out = ExecutorError::Runtime(crate::grill::GrillError::StateUnavailable {
            instance: crate::grill::InstanceId("rbtest__executor-0".into()),
            reason: "runtime command did not finish within 5s".into(),
        });
        assert!(timed_out.is_transient());
        assert!(ExecutorError::Io(std::io::Error::other("busy")).is_transient());
        assert!(ExecutorError::Protocol("helper connection timed out".into()).is_transient());
        assert!(!ExecutorError::Configuration("an image is required").is_transient());
        let encoding = serde_json::from_str::<u8>("x").unwrap_err();
        assert!(!ExecutorError::Encoding(encoding).is_transient());
        // A slot whose old executor is still retiring is not the job's fault.
        assert!(
            ExecutorError::Unavailable("the slot's previous executor has not retired")
                .is_transient()
        );
        // A registry failure while pulling is transient; an unusable image
        // reference is the job's spec (#889).
        let pull = |error| ExecutorError::Runtime(crate::grill::GrillError::ImagePull(error));
        assert!(
            pull(crate::grill::image::ImageError::ManifestPull {
                image: "busybox".into(),
                reason: "503 Service Unavailable".into(),
            })
            .is_transient()
        );
        assert!(
            !pull(crate::grill::image::ImageError::InvalidReference(
                "empty image reference".into()
            ))
            .is_transient()
        );
    }

    #[test]
    fn a_helper_that_cannot_exec_the_command_refuses_it_but_host_limits_retry() {
        use crate::bun::task_executor::AttemptOutcome;
        for errno in [nix::libc::ENOENT, nix::libc::EACCES, nix::libc::ENOEXEC] {
            let outcome = helper_spawn_outcome(errno as u32);
            assert!(
                matches!(outcome, AttemptOutcome::Refused { .. }),
                "{errno}: {outcome:?}"
            );
        }
        for errno in [nix::libc::EAGAIN, nix::libc::ENOMEM, nix::libc::EMFILE] {
            let outcome = helper_spawn_outcome(errno as u32);
            assert!(
                matches!(outcome, AttemptOutcome::LaunchFailed { .. }),
                "{errno}: {outcome:?}"
            );
        }
        let AttemptOutcome::Refused { reason } = helper_spawn_outcome(nix::libc::ENOENT as u32)
        else {
            unreachable!()
        };
        assert!(reason.starts_with("atomic cgroup launch: "), "{reason}");
    }
    #[test]
    fn host_commands_share_only_a_namespace_and_resource_profile() {
        let mut first: JobSpec = toml::from_str("runtime='process'\nexec='/bin/true'\ncpu='100m-1000m'\nmemory='32Mi'\nnamespace='tenant-a'").unwrap();
        let key = ExecutorKey::new(&first).unwrap();
        first.exec = Some("/bin/echo".into());
        first.command = Some(vec!["different".into()]);
        assert_eq!(ExecutorKey::new(&first).unwrap(), key);
        first.namespace = Some("tenant-b".into());
        assert_ne!(ExecutorKey::new(&first).unwrap(), key);
        first.namespace = Some("tenant-a".into());
        first.cpu.as_mut().unwrap().limit += 1;
        assert_ne!(ExecutorKey::new(&first).unwrap(), key);
        first.image = Some("unexpected-image".into());
        assert!(ExecutorKey::new(&first).is_err());
    }
    #[test]
    fn tasks_of_different_jobs_never_share_an_executor() {
        // An executor's task cgroup carries one job's source identity, which
        // another app's `allow_from` may name, so two jobs with the same
        // template still get executors of their own.
        let key = ExecutorKey::new(&template()).unwrap();
        let report = key.for_job(Some("report"));
        assert_eq!(report, key.for_job(Some("report")));
        assert_ne!(report, key.for_job(Some("render")));
        assert_ne!(report, key.for_job(None));
        assert_eq!(key.for_job(None), key.for_job(None));
    }
    #[test]
    fn compatible_commands_share_a_slot_but_trust_and_profiles_do_not() {
        let first = template();
        let key = ExecutorKey::new(&first).unwrap();
        let mut next = first.clone();
        next.command = Some(vec!["other-command".into()]);
        next.schedule = Some("0 * * * *".into());
        next.run_before = vec!["app.web".into()];
        assert_eq!(ExecutorKey::new(&next).unwrap(), key);
        next.namespace = Some("tenant-b".into());
        assert_ne!(ExecutorKey::new(&next).unwrap(), key);
        next = first.clone();
        next.env.insert(
            "TOKEN".into(),
            crate::config::types::EnvValue::Plain("rotated".into()),
        );
        assert_ne!(ExecutorKey::new(&next).unwrap(), key);
        next = first.clone();
        next.memory.as_mut().unwrap().limit += 1;
        assert_ne!(ExecutorKey::new(&next).unwrap(), key);
        next = first;
        next.image = Some(
            "fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                .into(),
        );
        assert_ne!(ExecutorKey::new(&next).unwrap(), key);
    }
    #[test]
    fn tasks_with_different_egress_never_share_an_executor() {
        let first = template();
        let key = ExecutorKey::new(&first).unwrap();
        let mut allowed = first.clone();
        allowed.egress = Some(crate::config::app::EgressSpec {
            allow: vec!["api.example.com:443".into()],
            allow_franchise: Vec::new(),
        });
        let allowed_key = ExecutorKey::new(&allowed).unwrap();
        assert_ne!(
            allowed_key, key,
            "an allowlist must not reuse an open executor"
        );
        let mut other = allowed.clone();
        other.egress.as_mut().unwrap().allow = vec!["db.example.com:5432".into()];
        assert_ne!(ExecutorKey::new(&other).unwrap(), allowed_key);
        let mut ingress = first.clone();
        ingress.firewall = Some(crate::config::app::FirewallSpec {
            allow_from: vec!["frontend/web".into()],
        });
        assert_ne!(ExecutorKey::new(&ingress).unwrap(), key);
        // The same policy with a different command still shares.
        let mut same = allowed.clone();
        same.command = Some(vec!["another".into()]);
        assert_eq!(ExecutorKey::new(&same).unwrap(), allowed_key);
    }

    #[test]
    fn pools_require_resolved_credentials_and_pinned_images() {
        let mut job = template();
        job.image = Some("fixture:latest".into());
        assert!(ExecutorKey::new(&job).is_err());
        job = template();
        job.env.insert(
            "TOKEN".into(),
            crate::config::types::EnvValue::Encrypted("sealed".into()),
        );
        assert!(ExecutorKey::new(&job).is_err());
    }
    #[test]
    fn command_pids_default_to_256_and_follow_the_jobs_limit() {
        let profile = ExecutorProfile::new(&template()).unwrap();
        assert_eq!(profile.pids, 256);
        let mut threaded = template();
        threaded.pids = Some(crate::config::types::PidsLimit::try_from(4096).unwrap());
        assert_eq!(ExecutorProfile::new(&threaded).unwrap().pids, 4096);
        // The helper's limit isn't the job's to raise, and the reservation
        // doesn't change: processes aren't a schedulable resource.
        assert_eq!(HELPER_PIDS, 16);
        assert_eq!(
            ExecutorProfile::new(&threaded).unwrap().reservation,
            profile.reservation
        );
    }
    #[test]
    fn executors_with_different_pids_limits_never_share_but_omitted_means_256() {
        let first = template();
        let key = ExecutorKey::new(&first).unwrap();
        let mut explicit = first.clone();
        explicit.pids = Some(crate::config::types::PidsLimit::try_from(256).unwrap());
        assert_eq!(
            ExecutorKey::new(&explicit).unwrap(),
            key,
            "pids = 256 is the default, so it shares with an omitted limit"
        );
        let mut more = first;
        more.pids = Some(crate::config::types::PidsLimit::try_from(512).unwrap());
        assert_ne!(
            ExecutorKey::new(&more).unwrap(),
            key,
            "a warm executor's task cgroup keeps the limit it was built with"
        );
    }
    #[test]
    fn a_memory_request_sets_no_soft_limit_on_the_task_cgroup() {
        // A request is a scheduling reservation, never a throttle (#1955).
        // The task cgroup's limit is its only memory ceiling, as for an app's
        // container cgroup (#1956).
        let profile = ExecutorProfile::new(&template()).unwrap();
        let files: std::collections::BTreeMap<_, _> =
            profile.task_cgroup_files().into_iter().collect();
        assert_eq!(files["memory.high"], "max");
        assert_eq!(files["memory.max"], (64u64 << 20).to_string());
        assert_eq!(files["memory.swap.max"], "0");
        assert_eq!(files["pids.max"], DEFAULT_COMMAND_PIDS.to_string());
    }
    #[test]
    fn a_container_helper_has_room_for_runc_init_and_a_host_helper_stays_small() {
        // runc init runs in the helper's cgroup before the helper does.
        // Ubuntu 26.04's runc 1.4.0 holds a copy of its 10.9 MB binary
        // there: memory.peak reached 13,266,944 bytes on a soak guest, and an
        // 8 MiB memory.max OOM-killed every shared-runc executor (#1957).
        let container = ExecutorProfile::new(&template()).unwrap();
        assert_eq!(
            container.helper_memory,
            (8 << 20) + crate::grill::oci::RUNC_INIT_MEMORY_BYTES
        );
        assert_eq!(
            container.reservation.memory_bytes,
            (32 << 20) + CONTAINER_HELPER_MEMORY_BYTES
        );
        // A host helper is a process Bun starts itself: no runc init, so it
        // keeps the small cap and the host slots it buys.
        let mut host = template();
        host.runtime = crate::config::job::JobRuntime::Process;
        host.image = None;
        host.exec = Some("/bin/true".into());
        let host = ExecutorProfile::new(&host).unwrap();
        assert_eq!(host.helper_memory, HELPER_MEMORY_BYTES);
        assert_eq!(host.reservation.memory_bytes, (32 << 20) + (8 << 20));
    }
    #[test]
    fn idle_profile_reservation_includes_the_helper_without_weakening_task_limits() {
        let profile = ExecutorProfile::new(&template()).unwrap();
        assert_eq!(
            profile.reservation,
            Resources::new(110, (32 << 20) + CONTAINER_HELPER_MEMORY_BYTES, 0)
        );
        assert_eq!(profile.cpu.limit, 1000);
        assert_eq!(profile.memory.limit, 64 << 20);
        let mut invalid = template();
        invalid.cpu.as_mut().unwrap().request = 0;
        assert!(ExecutorProfile::new(&invalid).is_err());
        invalid = template();
        invalid.memory.as_mut().unwrap().limit = 0;
        assert!(ExecutorProfile::new(&invalid).is_err());
    }
}
