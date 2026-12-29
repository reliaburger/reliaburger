//! Node policy for host-path mounts (`source` on a volume or config file).
//!
//! A host-path `source` bind-mounts a directory or file of the node into a
//! container exactly as given. Every rootful container on a node shares one
//! user-namespace id range, and managed volumes are chowned into it, so an
//! unrestricted `source` lets any deployer read or rewrite another tenant's
//! managed volume. The node therefore refuses every host path unless an
//! operator lists a prefix that covers it in `[storage] allowed_host_paths`,
//! and it always refuses the node's own storage and security directories,
//! even when a listed prefix contains them.
//!
//! The check resolves symlinks, and the node then mounts the resolved path
//! the check approved ([`ApprovedHostPath`]), not the path as written (#797).
//! runc mounts it later, so just before each rootful launch the runtime
//! opens that path without following any symlink and has runc mount what it
//! opened, through a staging bind mount (`grill::host_mounts`): a symlink
//! swapped in after the check fails the start instead of redirecting the
//! mount (#2644).

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::config::app::AppSpec;

/// Why the node refused a host-path `source`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostPathRefusal {
    /// A relative source has no fixed meaning on the node.
    #[error("host path {path:?} must be absolute")]
    NotAbsolute { path: PathBuf },
    /// `..` could walk out of a listed prefix, so it is never accepted.
    #[error("host path {path:?} must not contain '..' components")]
    ParentComponent { path: PathBuf },
    /// No `[storage] allowed_host_paths` prefix covers the source.
    #[error(
        "host path {path:?} isn't under any of this node's [storage] allowed_host_paths \
         (an empty list refuses every host path)"
    )]
    NotAllowed { path: PathBuf },
    /// The source is, contains or sits under one of the node's own directories.
    #[error(
        "host path {path:?} overlaps this node's own directory {directory:?}, \
         which no workload may mount"
    )]
    Protected { path: PathBuf, directory: PathBuf },
    /// A config-file source is a string, and the path its symlinks resolve
    /// to isn't valid UTF-8, so it can't be carried as one.
    #[error("host path {path:?} resolves to {resolved:?}, which isn't valid UTF-8")]
    NotUnicode { path: PathBuf, resolved: PathBuf },
    /// The blocking thread that resolved the sources panicked, so nothing
    /// was approved.
    #[error("the host path check failed: {reason}")]
    CheckFailed { reason: String },
    /// An earlier check of this source is still running on its blocking
    /// thread, as it does when the source's NFS or autofs server isn't
    /// answering. Another would only leave a second thread stuck behind it
    /// (#2335), so none is started.
    #[error("an earlier check of host path {path:?} hasn't returned yet")]
    StillResolving { path: PathBuf },
}

/// A host path this node's policy approved: absolute, with every symlink in
/// the part of it that exists resolved. Only [`HostPathPolicy::admit`] makes
/// one, so holding one means the check passed for exactly this path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedHostPath(PathBuf);

impl ApprovedHostPath {
    /// The path to bind-mount.
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Which host paths this node lets a workload bind-mount.
///
/// The default refuses every host path: there are no allowed prefixes.
#[derive(Debug, Clone, Default)]
pub struct HostPathPolicy {
    allowed: Vec<PathBuf>,
    protected: Vec<PathBuf>,
    /// The sources a check off the runtime is resolving now, shared by every
    /// copy of this policy. A check that outlives its caller's timeout keeps
    /// its sources here until its thread returns (#2335).
    resolving: Arc<Mutex<HashSet<PathBuf>>>,
    /// How long each check off the runtime blocks before it resolves, as a
    /// source on an NFS server that doesn't answer would (#2335).
    #[cfg(test)]
    stall: Option<std::time::Duration>,
    /// A gate each check off the runtime waits at before it resolves, for a
    /// test that decides when a hung source answers.
    #[cfg(test)]
    gate: Option<Arc<CheckGate>>,
    /// How many checks off the runtime started a blocking thread.
    #[cfg(test)]
    started: Arc<std::sync::atomic::AtomicUsize>,
}

/// The sources one check is resolving, released from
/// [`HostPathPolicy::resolving`] when the check's thread is done with them,
/// or when its closure is dropped without running.
struct ResolvingClaim {
    resolving: Arc<Mutex<HashSet<PathBuf>>>,
    sources: Vec<PathBuf>,
}

impl Drop for ResolvingClaim {
    fn drop(&mut self) {
        // A std mutex, because this runs on the blocking thread, outside the
        // runtime; the critical section only edits the set.
        let mut resolving = self
            .resolving
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for source in &self.sources {
            resolving.remove(source);
        }
    }
}

impl HostPathPolicy {
    /// A policy admitting sources under `allowed`, never overlapping `protected`.
    pub fn new(allowed: Vec<PathBuf>, protected: Vec<PathBuf>) -> Self {
        Self {
            allowed: allowed.iter().map(|path| resolve(path)).collect(),
            protected: protected.iter().map(|path| resolve(path)).collect(),
            ..Self::default()
        }
    }

    /// How many checks off the runtime have started a blocking thread.
    #[cfg(test)]
    pub fn checks_started(&self) -> usize {
        self.started.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// This policy, with every check off the runtime blocking for `stall`
    /// first, for tests of what a hung source does to its caller.
    #[cfg(test)]
    pub fn stalling(self, stall: std::time::Duration) -> Self {
        Self {
            stall: Some(stall),
            ..self
        }
    }

    /// The policy `node.toml` describes: `[storage] allowed_host_paths`, with
    /// the storage directories, the identity directory, the directories holding
    /// the master key and security bootstrap protected.
    pub fn from_node_config(config: &crate::config::NodeConfig) -> Self {
        let storage = &config.storage;
        let security = &config.security;
        let mut protected = vec![
            storage.data.clone(),
            storage.images.clone(),
            storage.logs.clone(),
            storage.metrics.clone(),
            storage.volumes.clone(),
            security
                .identity_dir
                .clone()
                .unwrap_or_else(|| crate::sesame::identity_store::identity_dir(&storage.data)),
        ];
        // The key files live in an operator-chosen directory. Protect the
        // file and that directory, unless the directory is the filesystem
        // root: protecting `/` would refuse every host path.
        for file in [&security.master_key_path, &security.bootstrap_path]
            .into_iter()
            .flatten()
        {
            protected.push(file.clone());
            if let Some(parent) = file.parent()
                && parent.parent().is_some()
            {
                protected.push(parent.to_path_buf());
            }
        }
        Self::new(storage.allowed_host_paths.clone(), protected)
    }

    /// Admit or refuse one host-path `source`, returning the resolved path to
    /// mount in its place.
    ///
    /// Prefixes match by whole path components after symlinks are resolved,
    /// so `/srv/import-evil` is not under `/srv/import`. A source must not be,
    /// sit under, or contain a protected directory.
    pub fn admit(&self, source: &Path) -> Result<ApprovedHostPath, HostPathRefusal> {
        if !source.is_absolute() {
            return Err(HostPathRefusal::NotAbsolute {
                path: source.to_path_buf(),
            });
        }
        if source.components().any(|c| c == Component::ParentDir) {
            return Err(HostPathRefusal::ParentComponent {
                path: source.to_path_buf(),
            });
        }
        let resolved = resolve(source);
        if let Some(directory) = self
            .protected
            .iter()
            .find(|directory| resolved.starts_with(directory) || directory.starts_with(&resolved))
        {
            return Err(HostPathRefusal::Protected {
                path: source.to_path_buf(),
                directory: directory.clone(),
            });
        }
        if self
            .allowed
            .iter()
            .any(|prefix| resolved.starts_with(prefix))
        {
            Ok(ApprovedHostPath(resolved))
        } else {
            Err(HostPathRefusal::NotAllowed {
                path: source.to_path_buf(),
            })
        }
    }

    /// Admit every host-path `source` of `spec`, or refuse the app with the
    /// first refusal.
    ///
    /// On success the result is the spec to build the container from: a copy
    /// whose volume and config-file sources are the approved, resolved paths.
    /// An app with no host-path source comes back borrowed, uncopied.
    pub fn approve_app<'a>(&self, spec: &'a AppSpec) -> Result<Cow<'a, AppSpec>, HostPathRefusal> {
        if spec.host_path_sources().next().is_none() {
            return Ok(Cow::Borrowed(spec));
        }
        let mut approved = spec.clone();
        for volume in &mut approved.volumes {
            if let Some(source) = &mut volume.source {
                *source = self.admit(source)?.0;
            }
        }
        for file in &mut approved.config_file {
            if let Some(source) = &mut file.source {
                let resolved = self.admit(Path::new(source.as_str()))?.0;
                *source = resolved
                    .to_str()
                    .ok_or_else(|| HostPathRefusal::NotUnicode {
                        path: PathBuf::from(source.as_str()),
                        resolved: resolved.clone(),
                    })?
                    .to_string();
            }
        }
        Ok(Cow::Owned(approved))
    }

    /// [`Self::approve_app`], with the symlink resolution on a blocking
    /// thread.
    ///
    /// Resolving a source walks the filesystem, and a source on NFS or
    /// autofs can take seconds to answer, so an async caller mustn't do it
    /// on a runtime worker. An app with no host-path source does no I/O and
    /// comes back borrowed, without leaving the caller's thread.
    pub async fn approve_app_off_runtime<'a>(
        &self,
        spec: &'a AppSpec,
    ) -> Result<Cow<'a, AppSpec>, HostPathRefusal> {
        if spec.host_path_sources().next().is_none() {
            return Ok(Cow::Borrowed(spec));
        }
        let policy = self.clone();
        let spec = spec.clone();
        let approved = tokio::task::spawn_blocking(move || {
            policy.stall_for_test();
            policy.approve_app(&spec).map(Cow::into_owned)
        })
        .await
        .map_err(|error| HostPathRefusal::CheckFailed {
            reason: error.to_string(),
        })??;
        Ok(Cow::Owned(approved))
    }

    /// Admit each of `sources` again, with the symlink resolution on a
    /// blocking thread, or refuse with the first refusal.
    ///
    /// A restart asks this about the host paths its stored OCI spec mounts
    /// ([`crate::grill::oci::OciSpec::host_path_sources`]), which the deploy
    /// already approved and resolved, because `node.toml` may have dropped
    /// one since (#1316, #2335). No sources means no I/O, and the answer
    /// comes back without leaving the caller's thread.
    pub async fn approve_sources_off_runtime(
        &self,
        sources: &[PathBuf],
    ) -> Result<(), HostPathRefusal> {
        if sources.is_empty() {
            return Ok(());
        }
        let claim = self.claim(sources)?;
        let policy = self.clone();
        tokio::task::spawn_blocking(move || {
            policy.stall_for_test();
            claim
                .sources
                .iter()
                .try_for_each(|source| policy.admit(source).map(drop))
        })
        .await
        .map_err(|error| HostPathRefusal::CheckFailed {
            reason: error.to_string(),
        })?
    }

    /// Claim `sources` for one check, or refuse with the first that an
    /// earlier check is still resolving.
    fn claim(&self, sources: &[PathBuf]) -> Result<ResolvingClaim, HostPathRefusal> {
        // A std mutex: no `.await` while it's held, and the claim's `Drop`
        // releases it from a blocking thread.
        let mut resolving = self
            .resolving
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(busy) = sources.iter().find(|source| resolving.contains(*source)) {
            return Err(HostPathRefusal::StillResolving { path: busy.clone() });
        }
        resolving.extend(sources.iter().cloned());
        Ok(ResolvingClaim {
            resolving: Arc::clone(&self.resolving),
            sources: sources.to_vec(),
        })
    }

    /// This policy, with every check off the runtime blocking until the
    /// returned gate opens, as a source on a server that doesn't answer
    /// would until it comes back. Dropping the gate opens it.
    #[cfg(test)]
    pub fn gated(self) -> (Self, CheckGateOpener) {
        let gate = Arc::new(CheckGate::default());
        let opener = CheckGateOpener(Arc::clone(&gate));
        (
            Self {
                gate: Some(gate),
                ..self
            },
            opener,
        )
    }

    /// Block for the test stall or gate, if one is set, and count the
    /// check. Runs on a blocking thread.
    fn stall_for_test(&self) {
        #[cfg(test)]
        {
            self.started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(stall) = self.stall {
                std::thread::sleep(stall);
            }
            if let Some(gate) = &self.gate {
                gate.wait();
            }
        }
    }
}

/// A gate checks off the runtime wait at, opened once by a test
/// ([`HostPathPolicy::gated`]).
#[cfg(test)]
#[derive(Debug, Default)]
pub struct CheckGate {
    open: Mutex<bool>,
    opened: std::sync::Condvar,
}

#[cfg(test)]
impl CheckGate {
    fn wait(&self) {
        // A std mutex and condvar: this runs on a blocking thread.
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        while !*open {
            open = self
                .opened
                .wait(open)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Opens its [`CheckGate`] when told to or when dropped, so a failing test
/// doesn't leave a blocking thread waiting for ever.
#[cfg(test)]
pub struct CheckGateOpener(Arc<CheckGate>);

#[cfg(test)]
impl CheckGateOpener {
    /// Let every waiting and later check resolve.
    pub fn open(&self) {
        *self.0.open.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.0.opened.notify_all();
    }
}

#[cfg(test)]
impl Drop for CheckGateOpener {
    fn drop(&mut self) {
        self.open();
    }
}

/// Resolve symlinks in the longest prefix of `path` that exists, keeping the
/// rest as written. A source may not exist yet, but a symlinked directory
/// above it must still count as the place it points at.
fn resolve(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(existing) {
            return rest
                .iter()
                .rev()
                .fold(canonical, |resolved, part| resolved.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_volume_source(source: PathBuf) -> AppSpec {
        let mut app: AppSpec = toml::from_str("image = \"busybox:1.36\"\n").unwrap();
        app.volumes = vec![crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: Some(source),
            size: None,
            holds_devices: false,
        }];
        app
    }

    #[test]
    fn approving_host_paths_resolves_them_off_the_runtime() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("import");
        std::fs::create_dir_all(&import).unwrap();
        let policy = policy(&[&import], &root.path().join("volumes"));
        let app = app_with_volume_source(import.join("daily"));
        let approved =
            crate::off_runtime::assert_runs_on_blocking_pool(policy.approve_app_off_runtime(&app))
                .unwrap();
        assert_eq!(
            approved.volumes[0].source,
            Some(std::fs::canonicalize(&import).unwrap().join("daily"))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_app_without_host_paths_is_approved_in_one_poll() {
        let root = tempfile::tempdir().unwrap();
        let policy = policy(&[], &root.path().join("volumes"));
        let app: AppSpec = toml::from_str("image = \"busybox:1.36\"\n").unwrap();

        let first = futures_util::poll!(std::pin::pin!(policy.approve_app_off_runtime(&app)));

        assert!(matches!(
            first,
            std::task::Poll::Ready(Ok(Cow::Borrowed(_)))
        ));
    }

    #[tokio::test]
    async fn a_refusal_comes_back_from_the_blocking_thread() {
        let root = tempfile::tempdir().unwrap();
        let policy = policy(&[], &root.path().join("volumes"));
        let app = app_with_volume_source(root.path().join("import"));

        let error = policy.approve_app_off_runtime(&app).await.unwrap_err();

        assert!(
            matches!(error, HostPathRefusal::NotAllowed { .. }),
            "{error}"
        );
    }

    /// #2335: a restart asks again about the host paths its stored spec
    /// mounts, off the runtime, and any one the policy no longer allows
    /// refuses the lot.
    #[test]
    fn approving_stored_sources_resolves_them_off_the_runtime_and_refuses_any_unlisted() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("import");
        std::fs::create_dir_all(&import).unwrap();
        let policy = policy(&[&import], &root.path().join("volumes"));
        let listed = vec![import.join("daily")];
        crate::off_runtime::assert_runs_on_blocking_pool(
            policy.approve_sources_off_runtime(&listed),
        )
        .unwrap();

        let mixed = vec![import.join("daily"), root.path().join("elsewhere")];
        let refusal = crate::off_runtime::assert_runs_on_blocking_pool(
            policy.approve_sources_off_runtime(&mixed),
        )
        .unwrap_err();
        assert!(
            matches!(refusal, HostPathRefusal::NotAllowed { ref path } if path == &mixed[1]),
            "{refusal}"
        );
    }

    /// #2335: a check stuck on a source that doesn't answer keeps it
    /// claimed after its caller gave up, and a second check of that source
    /// starts no thread of its own until the first returns.
    ///
    /// The check is held until the test opens its gate. A fixed 300 ms
    /// stall let a runtime starved that long see it answer before the
    /// caller's 20 ms timeout fired (#2955).
    #[tokio::test]
    async fn a_source_still_being_resolved_starts_no_second_check() {
        let root = tempfile::tempdir().unwrap();
        let (policy, gate) = policy(&[root.path()], &root.path().join("volumes")).gated();
        let sources = vec![root.path().join("import")];
        let first = tokio::time::timeout(
            std::time::Duration::from_millis(20),
            policy.approve_sources_off_runtime(&sources),
        )
        .await;
        assert!(first.is_err(), "the stalled check answered");

        let second = policy.approve_sources_off_runtime(&sources).await;
        assert!(
            matches!(second, Err(HostPathRefusal::StillResolving { .. })),
            "{second:?}"
        );
        // The source is claimed before `spawn_blocking` queues the first
        // check, so on a loaded host its thread may not have run, and
        // counted itself, yet (#2615). Wait for it, bounded, instead of
        // reading the count once.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while policy.checks_started() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first check's thread never started");
        assert_eq!(policy.checks_started(), 1);

        // Once the first thread returns, the source can be checked again.
        gate.open();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while policy.approve_sources_off_runtime(&sources).await.is_err() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the stalled check never released its source");
        assert_eq!(policy.checks_started(), 2);
    }

    /// #2615: a source is claimed before its check's thread runs. If the
    /// blocking pool drops the check without running it, as a runtime that
    /// is shutting down does, the claim goes with the closure, so the
    /// source isn't left "still resolving" for good.
    #[test]
    fn a_check_the_blocking_pool_never_runs_releases_its_source() {
        let root = tempfile::tempdir().unwrap();
        let policy = policy(&[root.path()], &root.path().join("volumes"));
        let sources = vec![root.path().join("import")];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        drop(runtime);

        // The runtime is gone, so `spawn_blocking` drops the closure,
        // claim and all, without running it.
        let dropped = handle.block_on(policy.approve_sources_off_runtime(&sources));
        assert!(
            matches!(dropped, Err(HostPathRefusal::CheckFailed { .. })),
            "{dropped:?}"
        );
        assert_eq!(policy.checks_started(), 0);

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(policy.approve_sources_off_runtime(&sources))
            .unwrap();
        assert_eq!(policy.checks_started(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_stored_sources_are_approved_in_one_poll() {
        let policy = HostPathPolicy::default();
        let first = futures_util::poll!(std::pin::pin!(policy.approve_sources_off_runtime(&[])));
        assert!(matches!(first, std::task::Poll::Ready(Ok(()))));
    }

    fn policy(allowed: &[&Path], volumes: &Path) -> HostPathPolicy {
        HostPathPolicy::new(
            allowed.iter().map(|path| path.to_path_buf()).collect(),
            vec![volumes.to_path_buf()],
        )
    }

    #[test]
    fn host_path_refused_when_allowlist_is_empty() {
        let root = tempfile::tempdir().unwrap();
        let policy = HostPathPolicy::default();
        assert!(matches!(
            policy.admit(&root.path().join("data")),
            Err(HostPathRefusal::NotAllowed { .. })
        ));
    }

    #[test]
    fn host_path_admitted_under_a_listed_prefix() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("srv/import");
        std::fs::create_dir_all(import.join("daily")).unwrap();
        let policy = policy(&[&import], &root.path().join("volumes"));
        policy.admit(&import).unwrap();
        policy.admit(&import.join("daily")).unwrap();
        // A source that doesn't exist yet is judged by where it would be.
        policy.admit(&import.join("weekly/report.csv")).unwrap();
    }

    #[test]
    fn prefix_match_is_by_path_component_not_string() {
        let root = tempfile::tempdir().unwrap();
        let policy = policy(&[&root.path().join("srv/import")], &root.path().join("v"));
        assert!(matches!(
            policy.admit(&root.path().join("srv/import-evil")),
            Err(HostPathRefusal::NotAllowed { .. })
        ));
    }

    #[test]
    fn host_path_under_the_volumes_directory_is_refused_even_when_listed() {
        let root = tempfile::tempdir().unwrap();
        let volumes = root.path().join("volumes");
        std::fs::create_dir_all(volumes.join("team-b/db/data")).unwrap();
        // The operator lists a parent of the volumes directory.
        let policy = policy(&[root.path()], &volumes);
        for source in [
            volumes.join("team-b/db"),
            volumes.clone(),
            // Mounting a parent would expose every managed volume too.
            root.path().to_path_buf(),
        ] {
            assert!(
                matches!(
                    policy.admit(&source),
                    Err(HostPathRefusal::Protected { .. })
                ),
                "{source:?}"
            );
        }
        policy.admit(&root.path().join("elsewhere")).unwrap();
    }

    #[test]
    fn dot_dot_in_source_cannot_escape_a_listed_prefix() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("srv/import");
        std::fs::create_dir_all(&import).unwrap();
        let policy = policy(&[&import], &root.path().join("volumes"));
        assert!(matches!(
            policy.admit(&import.join("../../volumes/team-b")),
            Err(HostPathRefusal::ParentComponent { .. })
        ));
    }

    #[test]
    fn a_relative_source_is_refused() {
        let policy = HostPathPolicy::new(vec![PathBuf::from("/")], Vec::new());
        assert!(matches!(
            policy.admit(Path::new("configs/app.yaml")),
            Err(HostPathRefusal::NotAbsolute { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_a_listed_prefix_cannot_reach_the_volumes_directory() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("srv/import");
        let volumes = root.path().join("volumes");
        std::fs::create_dir_all(&import).unwrap();
        std::fs::create_dir_all(volumes.join("team-b")).unwrap();
        std::os::unix::fs::symlink(&volumes, import.join("link")).unwrap();
        let policy = policy(&[&import], &volumes);
        assert!(matches!(
            policy.admit(&import.join("link/team-b")),
            Err(HostPathRefusal::Protected { .. })
        ));
    }

    /// #797: what the node mounts is what it checked. A symlink inside a
    /// listed prefix is approved as the directory it points at, so swapping
    /// the link after the check can't change what gets mounted.
    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_a_listed_prefix_is_approved_as_its_resolved_target() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("srv/import");
        std::fs::create_dir_all(import.join("releases/v2/data")).unwrap();
        std::os::unix::fs::symlink(import.join("releases/v2"), import.join("current")).unwrap();
        let policy = policy(&[&import], &root.path().join("volumes"));
        let approved = policy.admit(&import.join("current/data")).unwrap();
        let target = std::fs::canonicalize(import.join("releases/v2/data")).unwrap();
        assert_eq!(approved.as_path(), target);
        // A source that doesn't exist yet keeps its missing tail as written,
        // under the resolved part.
        let pending = policy.admit(&import.join("current/later.csv")).unwrap();
        assert_eq!(
            pending.as_path(),
            std::fs::canonicalize(import.join("releases/v2"))
                .unwrap()
                .join("later.csv")
        );
    }

    /// #797: the copy of the app the node builds its mounts from names the
    /// resolved volume and config-file sources, never the symlinks.
    #[cfg(unix)]
    #[test]
    fn an_approved_app_mounts_the_resolved_volume_and_config_file_sources() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("srv/import");
        std::fs::create_dir_all(import.join("releases/v2")).unwrap();
        std::fs::write(import.join("releases/v2/app.yaml"), "a: 1").unwrap();
        std::os::unix::fs::symlink(import.join("releases/v2"), import.join("current")).unwrap();
        let app: crate::config::app::AppSpec = toml::from_str(&format!(
            r#"
            image = "web:v1"

            [[volumes]]
            source = "{current}"
            path = "/data"

            [[volumes]]
            path = "/cache"

            [[config_file]]
            source = "{current}/app.yaml"
            path = "/etc/app.yaml"
            "#,
            current = import.join("current").display()
        ))
        .unwrap();
        let policy = policy(&[&import], &root.path().join("volumes"));
        let approved = policy.approve_app(&app).unwrap();

        let resolved = std::fs::canonicalize(import.join("releases/v2")).unwrap();
        let oci = crate::grill::oci::generate_oci_spec(
            "web",
            "default",
            &approved,
            "default__web-0",
            None,
            "/cg",
            Some(&root.path().join("volumes")),
            None,
        );
        let source_of = |destination: &str| {
            oci.mounts
                .iter()
                .find(|mount| mount.destination == Path::new(destination))
                .and_then(|mount| mount.source.clone())
                .unwrap()
        };
        assert_eq!(source_of("/data"), resolved);
        assert_eq!(source_of("/etc/app.yaml"), resolved.join("app.yaml"));
        // A managed volume is untouched: it never had a host-path source.
        assert_eq!(
            source_of("/cache"),
            root.path().join("volumes/default/web/cache")
        );
    }

    /// The policy hands back a refusal for the whole app if any source is
    /// refused, and borrows an app with no host paths rather than copying it.
    #[test]
    fn approve_app_refuses_any_unlisted_source_and_borrows_an_app_without_one() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("srv/import");
        std::fs::create_dir_all(&import).unwrap();
        let policy = policy(&[&import], &root.path().join("volumes"));
        let mut app: crate::config::app::AppSpec = toml::from_str("image = \"web:v1\"").unwrap();
        assert!(matches!(
            policy.approve_app(&app).unwrap(),
            std::borrow::Cow::Borrowed(_)
        ));
        app.config_file = vec![crate::config::types::ConfigFileSpec {
            path: "/etc/app.yaml".into(),
            content: None,
            source: Some(root.path().join("elsewhere/app.yaml").display().to_string()),
        }];
        assert!(matches!(
            policy.approve_app(&app),
            Err(HostPathRefusal::NotAllowed { .. })
        ));
    }

    #[test]
    fn node_config_protects_its_storage_and_security_directories() {
        let mut config = crate::config::NodeConfig::default();
        config.storage.allowed_host_paths = vec![PathBuf::from("/var/lib"), PathBuf::from("/etc")];
        config.security.master_key_path = Some(PathBuf::from("/etc/reliaburger/c-master.key"));
        let policy = HostPathPolicy::from_node_config(&config);
        for source in [
            "/var/lib/reliaburger/volumes/team-b/db",
            "/var/lib/reliaburger/data/identity",
            "/var/lib/reliaburger",
            "/etc/reliaburger/c-master.key",
        ] {
            assert!(
                matches!(
                    policy.admit(Path::new(source)),
                    Err(HostPathRefusal::Protected { .. })
                ),
                "{source}"
            );
        }
        policy.admit(Path::new("/var/lib/shared-imports")).unwrap();
    }
}
