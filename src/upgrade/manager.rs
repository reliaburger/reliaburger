//! Node-level upgrade manager: fetch, verify, stage, swap, exec, revert.
//!
//! The dangerous parts are split in two so everything up to the point of no
//! return is unit-testable:
//!
//! - [`UpgradeManager::prepare`] — fetch the binary, verify signatures,
//!   stage it in the store, write the `Staged` marker. Fails cleanly; the
//!   running system is untouched (the symlink has not moved).
//! - [`UpgradeManager::execute`] — write the `Executed` marker, swap the
//!   symlink, `execv` the new binary. Only returns on error, in which case
//!   it puts the symlink back.
//!
//! Startup-side recovery ([`UpgradeManager::startup_action`]) wraps the pure
//! [`decide_startup`] state machine with the filesystem actions it demands.
//! Its first half, counting the boot, runs earlier still, in
//! [`count_upgrade_boot`]: before the new binary reads its config, so a
//! version that can't even get that far still burns its attempts (#2415).

use std::path::{Path, PathBuf};

use super::candidate::Candidate;
use super::compatibility::Probe;
use super::error::UpgradeError;
use super::marker::{
    InstanceInventory, MARKER_SCHEMA, MarkerPhase, MembershipAtStart, StartupDecision,
    UpgradeMarker, decide_startup,
};
use super::signing::{self, PublicKey, SignatureEnvelope};
use super::store::BinaryStore;
use super::types::{
    BinarySource, NodeUpgradeStatus, UnreadableRecord, UpgradeDirective, UpgradeHistoryEntry,
    UpgradeOutcome,
};
use super::version::BinaryVersion;
use crate::schema_floor::{SchemaFloor, SetAside};

/// How many history entries `status()` returns.
const STATUS_HISTORY_LIMIT: usize = 20;

/// How hard a node tries to fetch a binary whose source is unavailable
/// before it answers the directive with a transient refusal, and how long
/// any one attempt may take.
///
/// Everything here is short and bounded on purpose: the fetch runs while
/// the agent holds its command loop and the orchestrator waits on the HTTP
/// answer, so a registry that accepts and then hangs must not stall the
/// agent. Longer outages are the orchestrator's job, which re-sends the
/// directive for minutes (see `orchestrator::DIRECTIVE_RETRY_WINDOW`).
#[derive(Debug, Clone, Copy)]
struct FetchRetry {
    /// Stop retrying once another backoff would pass this much time.
    budget: std::time::Duration,
    /// The first wait; each later one doubles, up to `max_backoff`.
    initial_backoff: std::time::Duration,
    max_backoff: std::time::Duration,
    /// Connecting and receiving the response headers, per attempt.
    response_timeout: std::time::Duration,
    /// One whole attempt, headers and body.
    attempt_timeout: std::time::Duration,
    /// The whole fetch, every attempt and backoff included. No attempt is
    /// allowed to run past it, so this is a hard upper bound.
    ceiling: std::time::Duration,
}

/// Connect + headers in 5 s; a ~100 MB binary over a LAN in well under a
/// minute; the whole fetch, retries included, within 75 s.
const DEFAULT_FETCH_RETRY: FetchRetry = FetchRetry {
    budget: std::time::Duration::from_secs(10),
    initial_backoff: std::time::Duration::from_millis(500),
    max_backoff: std::time::Duration::from_secs(4),
    response_timeout: std::time::Duration::from_secs(5),
    attempt_timeout: std::time::Duration::from_secs(60),
    ceiling: std::time::Duration::from_secs(75),
};

/// How hard to try for a Pickle binary.
#[derive(Debug, Clone, Copy)]
enum Fetch {
    /// Ride out a brief outage ([`FetchRetry`]): a node preparing a directive.
    Retrying,
    /// One attempt: the leader's start-time check, which leaves an outage
    /// to the nodes rather than hold up the caller.
    Once,
}

/// A prepared upgrade: verified, staged, marked. Ready for [`execute`].
///
/// [`execute`]: UpgradeManager::execute
#[derive(Debug)]
pub struct PreparedUpgrade {
    marker: UpgradeMarker,
}

impl PreparedUpgrade {
    /// The version this prepared upgrade swaps to.
    pub fn target_version(&self) -> &BinaryVersion {
        &self.marker.target_version
    }
}

/// What a bun startup must do about upgrade state, with filesystem effects
/// already applied. Returned by [`UpgradeManager::startup_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupAction {
    /// Boot normally. If `verify` is set, this process is a freshly
    /// swapped-in version and must run post-boot verification, then call
    /// [`UpgradeManager::commit`] or [`UpgradeManager::mark_revert_pending`].
    Continue { verify: Option<UpgradeMarker> },
    /// The symlink has been reverted; exec the previous binary now via
    /// [`UpgradeManager::exec_current_symlink`]. (Returned instead of
    /// exec'ing directly so the caller controls final flushes.)
    ExecPrevious,
}

/// What [`count_upgrade_boot`] did with this boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarlyBoot {
    /// No swap is waiting on this binary's verdict, or one is but needs the
    /// full startup recovery (a completed revert, a stale marker). Startup
    /// recovery decides as before.
    Uncounted,
    /// This boot of a freshly swapped-in binary was counted, and the marker
    /// at `marker_path` now says so. [`UpgradeManager::startup_action`]
    /// must not count it again.
    Counted {
        marker_path: PathBuf,
        marker: UpgradeMarker,
    },
    /// The boot budget is spent, or the wrong version is running: the entry
    /// symlink already points back at the previous version. Exec it now
    /// with [`exec_symlink`].
    ExecPrevious { symlink: PathBuf },
}

/// What the old binary leaves beside the entry symlink when it swaps, so the
/// new binary can count its boot before it reads its config (#2415).
///
/// The marker lives in the data directory, which only the config names, and
/// the config is the first thing a broken release may fail to read. The
/// binary directory is found from the executable alone. The pointer is
/// node-local and read only by the binary that wrote it or its successor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PendingPointer {
    /// Pointer format number: [`POINTER_SCHEMA`]'s `current`.
    schema: u32,
    /// Absolute path of the upgrade marker.
    marker: PathBuf,
    /// The boot budget of the binary that started the upgrade.
    max_boot_attempts: u32,
    /// The upgrade the marker describes, and the versions it swaps. They
    /// are the marker's own, copied here so a boot that can't read the
    /// marker still knows which version to go back to (#3491).
    upgrade_id: String,
    previous_version: BinaryVersion,
    target_version: BinaryVersion,
}

/// The pointer `schema` numbers this binary reads, and the one it writes:
/// a floor, as for the marker ([`crate::schema_floor`]).
const POINTER_SCHEMA: SchemaFloor = SchemaFloor {
    oldest: 1,
    current: 1,
};

/// How an unreadable marker's log lines and refusals end: what it costs
/// the node, and the command that ends it. Bun doesn't know its node's
/// name here, so the text asks for it.
const NO_UPGRADE_UNTIL_SET_ASIDE: &str = "this node takes no upgrade while that file is there; \
     `relish upgrade set-aside --node NODE`, with this node's name, moves it aside";

/// What reading the boot pointer found.
#[derive(Debug)]
enum PointerRead {
    /// No pointer: no swap is waiting on a verdict.
    Absent,
    Readable(PendingPointer),
    /// A pointer is there and this binary can't read it, for this reason.
    /// It's left where it is.
    Unreadable(String),
}

fn read_pending_pointer(path: &Path) -> PointerRead {
    match std::fs::read(path) {
        Ok(bytes) => match POINTER_SCHEMA.decode(&bytes) {
            Ok(pointer) => PointerRead::Readable(pointer),
            Err(reason) => PointerRead::Unreadable(reason),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PointerRead::Absent,
        Err(error) => PointerRead::Unreadable(format!("cannot read it: {error}")),
    }
}

/// The pointer file for the store whose entry symlink is `symlink`:
/// `{binary_dir}/.{stem}.upgrade-pending`.
fn pending_pointer_path(symlink: &Path) -> PathBuf {
    let stem = symlink
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("bun");
    symlink.with_file_name(format!(".{stem}.upgrade-pending"))
}

/// Remove the pointer, if any. A pointer with no marker behind it is
/// harmless (the next boot removes it), so failure is only reported.
fn remove_pending_pointer(symlink: &Path) {
    match std::fs::remove_file(pending_pointer_path(symlink)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => crate::diag!("bun: warning: cannot remove the upgrade boot pointer: {error}"),
    }
}

/// Count this boot against an in-flight upgrade, before anything else.
///
/// Call it first thing in an agent boot, with only what the process knows
/// without its config: the executable it was invoked as and the version it
/// runs. It finds the old binary's [`PendingPointer`] beside the entry
/// symlink, loads the marker it names and runs [`decide_startup`]. A boot
/// that counts is persisted at once. One past the budget (or a version the
/// marker doesn't expect) points the symlink back at the previous version
/// and asks the caller to exec it. So does a marker this binary can't read:
/// it can't verify an upgrade whose record it can't read, and the pointer
/// names the version to go back to (#3491). Everything else is left to
/// [`UpgradeManager::startup_action`]. Nothing here deletes or rewrites a
/// file it couldn't read.
///
/// Only the binary directory the executable sits in is searched: a node
/// whose `[upgrades] binary_dir` puts the store elsewhere counts its boots
/// in startup recovery, as before.
pub fn count_upgrade_boot(
    invoked_path: &Path,
    running: &BinaryVersion,
) -> Result<EarlyBoot, UpgradeError> {
    let resolved = std::fs::canonicalize(invoked_path)?;
    let Some(binary_dir) = resolved.parent() else {
        return Ok(EarlyBoot::Uncounted);
    };
    let store = BinaryStore::new(binary_dir.to_path_buf(), derive_stem(invoked_path));
    let symlink = store.symlink_path();
    let pointer_path = pending_pointer_path(&symlink);
    let pointer = match read_pending_pointer(&pointer_path) {
        PointerRead::Readable(pointer) => pointer,
        PointerRead::Absent => return Ok(EarlyBoot::Uncounted),
        PointerRead::Unreadable(reason) => {
            // Left in place. Startup recovery counts this boot from the
            // marker, which the config names.
            crate::diag!(
                "bun: warning: cannot read the upgrade boot pointer {}: {reason}; \
                 it is left as it is, and this boot is counted once the config is read",
                pointer_path.display()
            );
            return Ok(EarlyBoot::Uncounted);
        }
    };
    let marker = match UpgradeMarker::load(&pointer.marker) {
        Ok(Some(marker)) => marker,
        Ok(None) => {
            // The upgrade ended without its pointer going too.
            remove_pending_pointer(&symlink);
            return Ok(EarlyBoot::Uncounted);
        }
        Err(unreadable) if *running != pointer.previous_version => {
            crate::diag!("{}", revert_without_marker_message(&unreadable, &pointer));
            store.activate(&pointer.previous_version)?;
            return Ok(EarlyBoot::ExecPrevious { symlink });
        }
        // The previous version is back already. Startup recovery records
        // the revert: the history lives in the data directory.
        Err(_) => return Ok(EarlyBoot::Uncounted),
    };
    match decide_startup(Some(marker), running, pointer.max_boot_attempts) {
        StartupDecision::VerifyUpgrade { marker } => {
            marker.store(&pointer.marker)?;
            Ok(EarlyBoot::Counted {
                marker_path: pointer.marker,
                marker,
            })
        }
        StartupDecision::RevertAndExecPrevious { marker } => {
            crate::diag!(
                "bun: upgrade to {} failed after {} boot attempt(s) running {running}; \
                 reverting to {}",
                marker.target_version,
                marker.boot_attempts,
                marker.previous_version
            );
            marker.store(&pointer.marker)?;
            store.activate(&marker.previous_version)?;
            Ok(EarlyBoot::ExecPrevious { symlink })
        }
        StartupDecision::NormalBoot
        | StartupDecision::CompleteRevert { .. }
        | StartupDecision::ArchiveStaleMarker { .. } => Ok(EarlyBoot::Uncounted),
    }
}

/// The line logged when a binary that can't read an upgrade's marker goes
/// back to the previous version.
fn revert_without_marker_message(unreadable: &UpgradeError, pointer: &PendingPointer) -> String {
    format!(
        "bun: upgrade {} to {}: {unreadable}; this Bun can't verify an upgrade whose marker \
         it can't read, so it reverts to {}; the marker is left as it is",
        pointer.upgrade_id, pointer.target_version, pointer.previous_version
    )
}

/// What `bun` does next at start-up, from startup recovery's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupStep {
    /// Carry on booting. `verify` is as in [`StartupAction::Continue`].
    Boot { verify: Option<UpgradeMarker> },
    /// Exec the previous version with
    /// [`UpgradeManager::exec_current_symlink`].
    ExecPrevious,
    /// Stop here, with this error. An error from startup recovery means
    /// the upgrade in flight can be neither verified nor reverted, and a
    /// Bun that carried on would run a version nobody checked (#3491).
    Refuse { message: String },
}

/// Decide `bun`'s next step from [`UpgradeManager::startup_action`]'s
/// answer. An error is never a warning: it stops the boot.
pub fn startup_step(recovery: Result<StartupAction, UpgradeError>) -> StartupStep {
    match recovery {
        Ok(StartupAction::Continue { verify }) => StartupStep::Boot { verify },
        Ok(StartupAction::ExecPrevious) => StartupStep::ExecPrevious,
        Err(error) => StartupStep::Refuse {
            message: format!("upgrade startup recovery failed: {error}"),
        },
    }
}

/// Replace this process with `symlink`, passing `original_argv` after it.
/// Never returns on success.
pub fn exec_symlink(symlink: &Path, original_argv: &[String]) -> UpgradeError {
    use std::ffi::CString;

    let Ok(path_c) = CString::new(symlink.to_string_lossy().into_owned()) else {
        return UpgradeError::ExecFailed {
            reason: "binary path contains a NUL byte".to_string(),
        };
    };
    // argv[0] is the symlink path; the rest is the original command line
    // (config path, --cluster, ...), which the new binary re-parses.
    let mut argv_c = vec![path_c.clone()];
    for arg in original_argv.iter().skip(1) {
        match CString::new(arg.as_str()) {
            Ok(c) => argv_c.push(c),
            Err(_) => {
                return UpgradeError::ExecFailed {
                    reason: format!("argument contains a NUL byte: {arg:?}"),
                };
            }
        }
    }

    // `execv` replaces the process, writer thread and queue included.
    crate::diag::flush(crate::diag::FLUSH_PATIENCE);
    // execv only returns on failure.
    let err = nix::unistd::execv(&path_c, &argv_c)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_else(|| "execv returned without error".to_string());
    UpgradeError::ExecFailed { reason: err }
}

/// Node-level upgrade manager. One per bun process.
#[derive(Debug, Clone)]
pub struct UpgradeManager {
    store: BinaryStore,
    marker_path: PathBuf,
    history_path: PathBuf,
    running_version: BinaryVersion,
    /// argv captured at startup; passed to the exec'd binary (argv[0] is
    /// replaced with the symlink path).
    original_argv: Vec<String>,
    release_keys: Vec<PublicKey>,
    external_key: Option<PublicKey>,
    retain_versions: u32,
    max_boot_attempts: u32,
    /// How this node addresses peers, so a binary fetch from Pickle uses the
    /// scheme the registry actually serves and a client that trusts the
    /// cluster CA (O3). Defaults to plaintext; `bun` sets the real one.
    ///
    /// Integrity was never at stake here — the sha256 gate and the embedded
    /// release signature are checked on every path regardless. What plaintext
    /// cost was *working at all* against a TLS-only registry, plus disclosing
    /// which build a node is moving to.
    cluster_http: crate::cluster::ClusterHttp,
    /// Hex SHA-256 of the running binary, hashed once on first use (see
    /// [`UpgradeManager::running_binary_sha256`]).
    running_sha256: std::sync::Arc<tokio::sync::OnceCell<String>>,
    /// Retry policy for an unavailable binary source.
    fetch_retry: FetchRetry,
    /// The executable a first upgrade adopts into the store as its rollback
    /// target. `None`, as `bun` leaves it, means the executable this process
    /// was started from. Tests point it at a small file: the lib test binary
    /// is over 800 MB, and copying it timed a test out on a busy host (#993).
    adopt_from: Option<PathBuf>,
}

/// Derive the store stem from the executable path bun was invoked as.
///
/// If invoked via the entry symlink (`/usr/local/bin/bun`), the symlink's
/// file name is the stem. If invoked directly as a versioned file
/// (`bun-v0.1.0`), strip the `-vX.Y.Z` suffix. A plain un-versioned binary
/// (first install, `target/debug/bun`) is its own stem.
pub fn derive_stem(invoked_path: &Path) -> String {
    let name = invoked_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bun");
    if let Some((stem, suffix)) = name.rsplit_once("-v")
        && !stem.is_empty()
        && format!("v{suffix}").parse::<BinaryVersion>().is_ok()
    {
        return stem.to_string();
    }
    name.to_string()
}

impl UpgradeManager {
    /// Build a manager from node config and the path bun was invoked as
    /// (`std::env::current_exe()`, un-canonicalised, so the symlink name is
    /// still visible).
    pub fn new(
        config: &crate::config::node::UpgradeSection,
        data_dir: &Path,
        invoked_path: &Path,
        running_version: BinaryVersion,
        original_argv: Vec<String>,
    ) -> Result<Self, UpgradeError> {
        let binary_dir = match &config.binary_dir {
            Some(dir) => dir.clone(),
            None => {
                let resolved = std::fs::canonicalize(invoked_path)?;
                resolved.parent().map(Path::to_path_buf).ok_or_else(|| {
                    UpgradeError::InvalidMarker {
                        path: resolved.clone(),
                        reason: "executable has no parent directory".to_string(),
                    }
                })?
            }
        };
        let stem = derive_stem(invoked_path);
        let release_keys = super::keys::release_keys(config)?;
        let external_key = config
            .external_signing_key
            .as_deref()
            .map(signing::parse_public_key)
            .transpose()?;

        Ok(Self {
            store: BinaryStore::new(binary_dir, stem),
            marker_path: UpgradeMarker::path_in(data_dir),
            history_path: data_dir.join("upgrade").join("history.jsonl"),
            running_version,
            original_argv,
            release_keys,
            external_key,
            retain_versions: config.retain_versions,
            max_boot_attempts: config.max_boot_attempts,
            cluster_http: crate::cluster::ClusterHttp::plaintext(),
            running_sha256: std::sync::Arc::new(tokio::sync::OnceCell::new()),
            fetch_retry: DEFAULT_FETCH_RETRY,
            adopt_from: None,
        })
    }

    /// Address peers the way this node's cluster plane does (O3).
    ///
    /// Builder-style rather than a `new` parameter: every test constructs a
    /// manager and none of them need TLS, so only `bun` has to say so.
    pub fn with_cluster_http(mut self, cluster_http: crate::cluster::ClusterHttp) -> Self {
        self.cluster_http = cluster_http;
        self
    }

    /// Attach the internal service token as the bearer for binary fetches (B2).
    ///
    /// A Pickle binary fetch on a routable cluster requires a principal
    /// (`require_read_auth`); without the token every self-upgrade download
    /// 401s. Only `bun` has the token, so it sets this after deriving it.
    pub fn with_bearer(mut self, bearer: Option<String>) -> Self {
        self.cluster_http = self.cluster_http.with_bearer(bearer);
        self
    }

    /// The version this process is running.
    pub fn running_version(&self) -> &BinaryVersion {
        &self.running_version
    }

    /// Hex SHA-256 of the binary this process runs, or `None` if it can't
    /// be read.
    ///
    /// The store's file for the running version is the source (it is what
    /// the entry symlink exec'd, and [`BinaryStore::stage`] refuses to put
    /// different bytes under an existing version). A plain install with no
    /// store file yet falls back to the executable itself. Hashing a whole
    /// Bun binary is CPU work, so it runs once, on its own thread.
    /// `bun` starts that work at boot with
    /// [`UpgradeManager::spawn_running_binary_hash`]; a caller that arrives
    /// while it is still running waits for the same result.
    pub async fn running_binary_sha256(&self) -> Option<String> {
        hash_once(
            &self.running_sha256,
            self.store.binary_path(&self.running_version),
        )
        .await
    }

    /// Start hashing the running binary in the background, so the first
    /// `/v1/version` request reads a cached digest instead of paying for it.
    ///
    /// A debug Bun is over 500 MB. Hashed on demand, the first request
    /// waited seconds for it, longer than a joiner's deadline on a loaded
    /// host (#765). The handle resolves once the cache is filled, or once
    /// hashing has failed and the next caller will retry. An unfinished
    /// hash never delays a start-up error's exit (#816).
    pub fn spawn_running_binary_hash(&self) -> tokio::task::JoinHandle<()> {
        let cell = std::sync::Arc::clone(&self.running_sha256);
        let stored = self.store.binary_path(&self.running_version);
        tokio::spawn(async move {
            hash_once(&cell, stored).await;
        })
    }

    /// Can this node accept a cluster (network) upgrade? Those directives
    /// fetch the binary from Pickle and so need the operator's external
    /// key to verify it; without one every directive is refused.
    pub fn accepts_network_upgrades(&self) -> bool {
        self.external_key.is_some()
    }

    /// Versions in this node's binary store, or `None` if the store can't
    /// be read. The leader reads these before recording a cluster rollback,
    /// which can only return a node to a binary it already holds.
    pub async fn installed_versions(&self) -> Option<Vec<BinaryVersion>> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.installed_versions().ok())
            .await
            .ok()
            .flatten()
    }

    /// Ask a cluster upgrade's candidate for its formats before the run is
    /// recorded, exactly as each node will when it prepares the directive:
    /// fetch it, verify its signatures, then run `--compatibility`.
    /// Nothing is staged and no marker is written. The fetch is tried
    /// once, so a registry outage comes back as a transient error at once.
    pub async fn check_candidate(&self, directive: &UpgradeDirective) -> Result<(), UpgradeError> {
        let (probe, _) = self.fetch_verified(directive, Fetch::Once).await?;
        super::compatibility::discard_probe(probe).await;
        Ok(())
    }

    /// Fetch a directive's binary, verify its signatures, and only then
    /// run it once to check its formats. Returns the probe, which is the
    /// verified binary on disk, and the envelope it was verified against.
    ///
    /// The binary is never in memory: it arrives in a private file (a
    /// [`Candidate`]) and every check reads that file (#892).
    async fn fetch_verified(
        &self,
        directive: &UpgradeDirective,
        fetch: Fetch,
    ) -> Result<(Probe, SignatureEnvelope), UpgradeError> {
        #[cfg(test)]
        let fixture_phase_started = std::time::Instant::now();
        #[cfg(test)]
        eprintln!("upgrade-fixture phase=fetch-begin");
        let candidate = self.fetch_binary(directive, fetch).await?;
        #[cfg(test)]
        eprintln!(
            "upgrade-fixture phase=fetch-end elapsed={:?}",
            fixture_phase_started.elapsed()
        );
        let envelope = SignatureEnvelope {
            schema: 1,
            sha256: directive.binary_sha256.clone(),
            embedded: directive.embedded_signature.clone(),
            external: directive.external_signature.clone(),
        };
        // Treat the upgrade as network — and so demand the external signature —
        // when the bytes came from the network by either route (M5): a Pickle
        // fetch, or a single-node download staged as a local file.
        let is_network = directive.source.is_network() || directive.network_provenance;
        // Hashing and checking two signatures over a release-sized binary is
        // seconds of CPU. Done in place it starved this worker's other tasks,
        // the council's Raft core among them, and a node being upgraded
        // called an election that deposed a healthy leader (#783). So it runs
        // on the blocking pool, and the checked file becomes the probe there.
        let release_keys = self.release_keys.clone();
        let external_key = self.external_key;
        let checked = envelope.clone();
        let probe = tokio::task::spawn_blocking(move || {
            candidate.verify(&checked, &release_keys, external_key.as_ref(), is_network)?;
            candidate.into_probe()
        })
        .await
        .map_err(std::io::Error::other)??;

        #[cfg(test)]
        eprintln!(
            "upgrade-fixture phase=signature-verified-probe-begin elapsed={:?}",
            fixture_phase_started.elapsed()
        );
        // BLOCKING-OK: reads only a debug build's small `.version` sidecar; a
        // release build's override is a constant `None`
        let checked = match super::compatibility::query_probe(&probe).await {
            Ok(reported) => self.check_reported_version(directive, reported),
            Err(error) => Err(error),
        };
        if let Err(error) = checked {
            super::compatibility::discard_probe(probe).await;
            return Err(error);
        }
        #[cfg(test)]
        eprintln!(
            "upgrade-fixture phase=compatibility-probe-end elapsed={:?}",
            fixture_phase_started.elapsed()
        );
        Ok((probe, envelope))
    }

    /// Is an upgrade currently in flight on this node? (Cheap: one stat.)
    pub fn upgrade_in_flight(&self) -> bool {
        self.marker_path.exists()
    }

    /// The binary store (leader-side orchestration stages into it too).
    pub fn store(&self) -> &BinaryStore {
        &self.store
    }

    /// [`Self::upgrade_in_flight`], checked on the blocking pool for async
    /// callers (#2915).
    pub async fn upgrade_in_flight_off_runtime(&self) -> Result<bool, UpgradeError> {
        let path = self.marker_path.clone();
        tokio::task::spawn_blocking(move || path.exists())
            .await
            .map_err(|error| UpgradeError::Io(std::io::Error::other(error)))
    }

    /// Upgrade ids this node attempted and reverted (recent history).
    /// The leader polls these to detect node-side reverts. The history is
    /// read on the blocking pool (#1887, #2915).
    pub async fn reverted_upgrade_ids(&self) -> Result<Vec<String>, UpgradeError> {
        let path = self.history_path.clone();
        tokio::task::spawn_blocking(move || reverted_ids(read_history_file(&path)))
            .await
            .map_err(|error| UpgradeError::Io(std::io::Error::other(error)))
    }

    /// Node-level status: running version, in-flight marker, recent history.
    ///
    /// The marker and the history are files in the data directory, read on
    /// the blocking pool: the agent loop asks for this, and under I/O
    /// pressure a page-cache miss on the history held a runtime worker for
    /// 805 ms (#2915).
    pub async fn status(&self) -> Result<NodeUpgradeStatus, UpgradeError> {
        let marker_path = self.marker_path.clone();
        let history_path = self.history_path.clone();
        let running_version = self.running_version.clone();
        tokio::task::spawn_blocking(move || {
            status_from_files(&marker_path, &history_path, running_version)
        })
        .await
        .map_err(|error| UpgradeError::Io(std::io::Error::other(error)))
    }

    /// [`Self::status`] on the calling thread, for synchronous code. It
    /// reads two files, so async code calls [`Self::status`] instead; the
    /// blocking rule flags this name in async code.
    pub fn status_blocking(&self) -> NodeUpgradeStatus {
        status_from_files(
            &self.marker_path,
            &self.history_path,
            self.running_version.clone(),
        )
    }

    /// Move the marker aside, at an admin's explicit request, if this Bun
    /// can't read it: `POST /v1/upgrade/marker/set-aside`. The marker goes
    /// to a new name beside it, with its bytes as they were, and this node
    /// takes upgrades again. Nothing else is touched: a boot pointer left
    /// behind names a marker that is gone, and the next start removes it.
    ///
    /// One thing can be lost with the pointer (accepted in review). The
    /// previous version records a revert whose marker it can't read from
    /// the pointer, and retries at each start while that history write
    /// fails. If it had not succeeded when the marker is set aside, the
    /// next start finds a pointer with no marker, takes the upgrade for
    /// ended and removes the pointer: the revert is then missing from the
    /// history, and the leader never sees this node report it.
    ///
    /// There is no verdict to refresh here, unlike the OS slot's: the
    /// manager holds nothing about the marker in memory. `status`,
    /// `prepare` and this call each read the file, so a marker that reads
    /// again is simply read, and this call refuses it as readable.
    ///
    /// A marker this Bun can read is refused
    /// ([`UpgradeError::MarkerReadable`]), and so is a node with none
    /// ([`UpgradeError::NoMarkerToSetAside`]). Bun never calls this by
    /// itself (#3491).
    pub async fn set_marker_aside(&self) -> Result<SetAside, UpgradeError> {
        let path = self.marker_path.clone();
        tokio::task::spawn_blocking(move || {
            set_unreadable_marker_aside(&path, std::time::SystemTime::now())
        })
        .await
        .map_err(|error| UpgradeError::Io(std::io::Error::other(error)))?
    }

    /// The in-flight marker, read on a blocking thread: it is a file in the
    /// data directory, and `prepare` runs on the async runtime (#1860).
    async fn load_marker(&self) -> Result<Option<UpgradeMarker>, UpgradeError> {
        let path = self.marker_path.clone();
        tokio::task::spawn_blocking(move || UpgradeMarker::load(&path))
            .await
            .map_err(|error| UpgradeError::Io(std::io::Error::other(error)))?
    }

    // -----------------------------------------------------------------
    // Upgrade path: prepare -> execute
    // -----------------------------------------------------------------

    /// Fetch, verify, and stage the directive's binary; write the `Staged`
    /// marker with the pre-upgrade workload inventory.
    ///
    /// Returns `Ok(None)` if the same `upgrade_id` is already in flight
    /// (idempotent re-delivery). Fails without touching the running system
    /// otherwise — the symlink only moves in [`execute`](Self::execute).
    pub async fn prepare(
        &self,
        directive: &UpgradeDirective,
        pre_upgrade_instances: Vec<InstanceInventory>,
        membership_at_start: MembershipAtStart,
    ) -> Result<Option<PreparedUpgrade>, UpgradeError> {
        let in_flight = self.load_marker().await.map_err(|error| match error {
            // The refusal is what the rollout pauses on, so it says the
            // way out: on an appliance nobody can reach the file.
            UpgradeError::InvalidMarker { path, reason } => UpgradeError::InvalidMarker {
                path,
                reason: format!("{reason}; {NO_UPGRADE_UNTIL_SET_ASIDE}"),
            },
            other => other,
        })?;
        if let Some(existing) = in_flight {
            if existing.upgrade_id == directive.upgrade_id {
                return Ok(None);
            }
            return Err(UpgradeError::AlreadyInFlight {
                upgrade_id: existing.upgrade_id,
            });
        }
        // Never re-attempt an id this node already reverted: after a revert
        // the marker is gone, so without this check a re-delivered (or
        // leader-retried) directive would crash-loop the node forever.
        // Retries get a fresh id (orchestrator::resume renames the run).
        if self
            .reverted_upgrade_ids()
            .await?
            .contains(&directive.upgrade_id)
        {
            return Err(UpgradeError::PreviouslyFailed {
                upgrade_id: directive.upgrade_id.clone(),
            });
        }

        self.check_directive_target(directive).await?;

        let (probe, envelope) = self.fetch_verified(directive, Fetch::Retrying).await?;

        let stem = self
            .store
            .symlink_path()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bun")
            .to_string();
        let marker = UpgradeMarker {
            schema: MARKER_SCHEMA.current,
            upgrade_id: directive.upgrade_id.clone(),
            previous_version: self.running_version.clone(),
            previous_binary: self.running_version.file_name(&stem),
            target_version: directive.target_version.clone(),
            target_binary: directive.target_version.file_name(&stem),
            phase: MarkerPhase::Staged,
            boot_attempts: 0,
            pre_upgrade_instances,
            membership_at_start,
        };

        #[cfg(test)]
        let fixture_stage_started = std::time::Instant::now();
        #[cfg(test)]
        eprintln!("upgrade-fixture phase=stage-begin");
        // Staging syncs the whole binary and renames it into place: blocking
        // work, kept off the runtime for the same reason as the signature
        // check (#783). The marker goes with it: its two syncs waited behind
        // the binary's own on a busy disk, for up to half a second (#794).
        // The probe that passed is the file staged, so the bytes that run
        // are the bytes that were checked.
        let store = self.store.clone();
        let running_version = self.running_version.clone();
        let adopt_from = self.adopt_from.clone();
        let marker_path = self.marker_path.clone();
        let marker = tokio::task::spawn_blocking(move || -> Result<_, UpgradeError> {
            // First upgrade from an un-versioned install: adopt the running
            // binary into the store so rollback has something to return to.
            adopt_running_binary_if_missing(&store, &running_version, adopt_from.as_deref())?;
            store.stage_file(&marker.target_version, probe.into_temp_path(), &envelope)?;
            marker.store(&marker_path)?;
            Ok(marker)
        })
        .await
        .map_err(std::io::Error::other)??;
        #[cfg(test)]
        eprintln!(
            "upgrade-fixture phase=stage-end elapsed={:?}",
            fixture_stage_started.elapsed()
        );

        Ok(Some(PreparedUpgrade { marker }))
    }

    /// The point of no return: record `Executed`, swap the symlink, exec.
    ///
    /// On success this never returns — the process image is replaced. It
    /// returns only on error, after putting the symlink back on the
    /// previous version and archiving the marker.
    pub fn execute(&self, prepared: PreparedUpgrade) -> UpgradeError {
        let mut marker = prepared.marker;
        marker.phase = MarkerPhase::Executed;
        let symlink = self.store.symlink_path();
        if let Err(e) = marker.store(&self.marker_path) {
            let _ = UpgradeMarker::remove(&self.marker_path);
            return e;
        }
        // The new binary counts its boot through this pointer before it
        // reads its config (#2415), so it goes down before the swap.
        if let Err(e) = self.store_pending_pointer(&marker) {
            let _ = UpgradeMarker::remove(&self.marker_path);
            remove_pending_pointer(&symlink);
            return e;
        }
        if let Err(e) = self.store.activate(&marker.target_version) {
            let _ = UpgradeMarker::remove(&self.marker_path);
            remove_pending_pointer(&symlink);
            return e;
        }

        let error = self.exec_current_symlink();

        // Exec failed (missing binary, ENOEXEC...): put the previous version
        // back. Only archive the marker if that restore succeeded — otherwise
        // the current symlink still points at the broken target, so we must
        // keep the marker so the next boot's check triggers a revert rather
        // than exec the broken binary again with no marker (M17).
        if let Err(restore_err) = self.store.activate(&marker.previous_version) {
            crate::diag!(
                "bun: CRITICAL: failed to restore the previous version after a failed exec \
                 ({restore_err}); leaving the upgrade marker in place so the next boot reverts"
            );
        } else {
            let _ = UpgradeMarker::archive_stale(&self.marker_path);
            remove_pending_pointer(&symlink);
        }
        let _ = self.append_history(&UpgradeHistoryEntry {
            upgrade_id: marker.upgrade_id.clone(),
            from_version: marker.previous_version.clone(),
            to_version: marker.target_version.clone(),
            outcome: UpgradeOutcome::Abandoned,
            detail: format!("exec failed: {error}"),
            recorded_at: std::time::SystemTime::now(),
        });
        error
    }

    /// Replace this process with whatever the entry symlink points at,
    /// passing the original argv. Never returns on success.
    pub fn exec_current_symlink(&self) -> UpgradeError {
        exec_symlink(&self.store.symlink_path(), &self.original_argv)
    }

    // -----------------------------------------------------------------
    // Rollback path
    // -----------------------------------------------------------------

    /// Prepare a rollback to `version` (default: the newest installed
    /// version older than the running one). No download, no signature
    /// re-check — the binary was verified when it was first staged.
    ///
    /// Returns `Ok(None)` if a rollback to the same explicit `version` is
    /// already in flight (idempotent re-delivery, as for
    /// [`prepare`](Self::prepare)).
    pub async fn prepare_rollback(
        &self,
        version: Option<BinaryVersion>,
        pre_upgrade_instances: Vec<InstanceInventory>,
        membership_at_start: MembershipAtStart,
    ) -> Result<Option<PreparedUpgrade>, UpgradeError> {
        if let Some(existing) = self.load_marker().await? {
            // A leader rolling itself back execs once its answer is written,
            // before it records sending the directive, so its successor sends
            // the same rollback again while this marker verifies (#526).
            if version
                .as_ref()
                .is_some_and(|version| existing.upgrade_id == rollback_id(version))
            {
                return Ok(None);
            }
            return Err(UpgradeError::AlreadyInFlight {
                upgrade_id: existing.upgrade_id,
            });
        }

        let target = match version {
            Some(version) => version,
            None => {
                let mut installed = self.store.installed_versions()?;
                installed.sort();
                installed
                    .into_iter()
                    .rfind(|v| *v < self.running_version)
                    .ok_or(UpgradeError::NoRollbackTarget)?
            }
        };
        if !self.store.binary_path(&target).is_file() {
            return Err(UpgradeError::UnknownVersion { version: target });
        }

        // Re-verify the stored binary against its signature envelope before
        // staging it for exec (O4). Staging a binary already implied code-exec
        // trust, but re-checking catches on-disk tampering or bit-rot between
        // the original stage and the rollback, for the cost of a hash and a
        // couple of signature verifications. Only a binary that carries a real
        // signature is re-verified: a pre-existing / directly-installed binary
        // has no `.sig`, and one adopted from the running process carries a stub
        // envelope with an empty embedded signature — both are trusted by virtue
        // of already being on disk / executing, so there is nothing to check.
        // An envelope with an external signature is verified as a network
        // artefact (both signatures required); otherwise just the embedded one.
        // Hashing a whole Bun binary is too slow for an async task. The
        // stored binary is copied to a private candidate first and the copy
        // is what is checked and run, a piece at a time and never in memory
        // (#892), on the same blocking thread (#794).
        let binary = self.store.binary_path(&target);
        let envelope_path = self.store.envelope_path(&target);
        let candidate_directory = self.candidate_directory()?;
        let release_keys = self.release_keys.clone();
        let external_key = self.external_key;
        let probe = tokio::task::spawn_blocking(move || {
            let candidate = Candidate::copy_from(&binary, &candidate_directory)?;
            if let Ok(envelope) = SignatureEnvelope::load(&envelope_path)
                && !envelope.embedded.is_empty()
            {
                candidate.verify(
                    &envelope,
                    &release_keys,
                    external_key.as_ref(),
                    envelope.external.is_some(),
                )?;
            }
            candidate.into_probe()
        })
        .await
        .map_err(|error| UpgradeError::IncompatibleBinary(error.to_string()))??;
        // A stored binary is checked by its version-keyed name in the
        // store, and an older release can't report its version anyway.
        let answer = super::compatibility::query_probe(&probe).await;
        super::compatibility::discard_probe(probe).await;
        answer?;

        let stem = self
            .store
            .symlink_path()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("bun")
            .to_string();
        let marker = UpgradeMarker {
            schema: MARKER_SCHEMA.current,
            upgrade_id: rollback_id(&target),
            previous_version: self.running_version.clone(),
            previous_binary: self.running_version.file_name(&stem),
            target_version: target.clone(),
            target_binary: target.file_name(&stem),
            phase: MarkerPhase::Staged,
            boot_attempts: 0,
            pre_upgrade_instances,
            membership_at_start,
        };
        // The bootstrap copies the running executable and the marker syncs
        // twice: both block, as in `prepare` (#794).
        let store = self.store.clone();
        let running_version = self.running_version.clone();
        let adopt_from = self.adopt_from.clone();
        let marker_path = self.marker_path.clone();
        let marker = tokio::task::spawn_blocking(move || -> Result<_, UpgradeError> {
            adopt_running_binary_if_missing(&store, &running_version, adopt_from.as_deref())?;
            marker.store(&marker_path)?;
            Ok(marker)
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(Some(PreparedUpgrade { marker }))
    }

    // -----------------------------------------------------------------
    // Startup-side recovery
    // -----------------------------------------------------------------

    /// Run the startup decision and apply its filesystem effects.
    ///
    /// Call once, immediately after config load, before subsystems start,
    /// with what [`count_upgrade_boot`] did earlier in the same boot. A
    /// boot it already counted is not counted again.
    ///
    /// An error means the upgrade in flight can be neither verified nor
    /// reverted. Pass the answer to [`startup_step`]: `bun` must not boot
    /// on.
    pub fn startup_action(&self, early: &EarlyBoot) -> Result<StartupAction, UpgradeError> {
        // Nothing is fetching yet, so any candidate file is a killed
        // process's leftover, as big as a release (#892).
        match self.store.remove_stale_candidates() {
            Ok(0) => {}
            Ok(removed) => {
                crate::diag!("bun: removed {removed} unfinished upgrade candidate file(s)")
            }
            Err(e) => {
                crate::diag!("bun: warning: cannot remove unfinished upgrade candidates: {e}")
            }
        }
        if let EarlyBoot::Counted {
            marker_path,
            marker,
        } = early
            && *marker_path == self.marker_path
        {
            return Ok(StartupAction::Continue {
                verify: Some(marker.clone()),
            });
        }
        let symlink = self.store.symlink_path();
        let marker = match UpgradeMarker::load(&self.marker_path) {
            Ok(marker) => marker,
            Err(unreadable) => return self.startup_without_marker(unreadable),
        };

        match decide_startup(marker, &self.running_version, self.max_boot_attempts) {
            StartupDecision::NormalBoot => Ok(StartupAction::Continue { verify: None }),

            StartupDecision::VerifyUpgrade { marker } => {
                if let Err(error) = marker.store(&self.marker_path) {
                    // The marker reads, so the version to go back to is
                    // known. A boot that can't be counted can't be held
                    // to its budget, and a full disk shouldn't leave the
                    // node down: go back. Only a revert that fails is a
                    // refusal. The marker stays as it was, and the
                    // previous version completes the revert from it.
                    crate::diag!(
                        "bun: upgrade {} to {}: cannot save this boot in the upgrade marker \
                         {}: {error}; a boot that isn't counted can't be verified, so this \
                         Bun reverts to {}",
                        marker.upgrade_id,
                        marker.target_version,
                        self.marker_path.display(),
                        marker.previous_version
                    );
                    self.store.activate(&marker.previous_version)?;
                    return Ok(StartupAction::ExecPrevious);
                }
                Ok(StartupAction::Continue {
                    verify: Some(marker),
                })
            }

            StartupDecision::RevertAndExecPrevious { marker } => {
                crate::diag!(
                    "bun: upgrade to {} failed after {} boot attempt(s); reverting to {}",
                    marker.target_version,
                    marker.boot_attempts,
                    marker.previous_version
                );
                // The revert doesn't wait on this write: the previous
                // version completes a revert from `Executed` too.
                if let Err(error) = marker.store(&self.marker_path) {
                    crate::diag!(
                        "bun: warning: cannot record the revert in the upgrade marker: {error}"
                    );
                }
                self.store.activate(&marker.previous_version)?;
                Ok(StartupAction::ExecPrevious)
            }

            StartupDecision::CompleteRevert { marker } => {
                let recorded = self.append_history(&UpgradeHistoryEntry {
                    upgrade_id: marker.upgrade_id.clone(),
                    from_version: marker.previous_version.clone(),
                    to_version: marker.target_version.clone(),
                    outcome: UpgradeOutcome::Reverted,
                    detail: format!(
                        "reverted after {} boot attempt(s) on {}",
                        marker.boot_attempts, marker.target_version
                    ),
                    recorded_at: std::time::SystemTime::now(),
                });
                if let Err(error) = recorded {
                    // The previous version is running, which is the
                    // revert. The marker stays, so the next start records
                    // it: the marker goes only once the history is durable.
                    crate::diag!(
                        "bun: warning: revert to {} complete, but the upgrade history can't \
                         be written ({error}); the marker stays until it can",
                        marker.previous_version
                    );
                    return Ok(StartupAction::Continue { verify: None });
                }
                let _ = UpgradeMarker::remove(&self.marker_path);
                remove_pending_pointer(&symlink);
                crate::diag!(
                    "bun: revert to {} complete; upgrade {} failed",
                    marker.previous_version,
                    marker.upgrade_id
                );
                Ok(StartupAction::Continue { verify: None })
            }

            StartupDecision::ArchiveStaleMarker { reason } => {
                crate::diag!("bun: warning: archiving stale upgrade marker: {reason}");
                let _ = UpgradeMarker::archive_stale(&self.marker_path);
                remove_pending_pointer(&symlink);
                Ok(StartupAction::Continue { verify: None })
            }
        }
    }

    /// Startup recovery when the marker is there and can't be read
    /// (`unreadable` says why). The marker and the pointer are never
    /// archived, deleted or rewritten here, and the answer is never a
    /// plain "no upgrade in flight" (#3491). What the boot pointer says
    /// decides:
    ///
    /// - no pointer: the swap never happened (the pointer is written
    ///   before it), so the running version is the one that ran before.
    ///   Boot it. The marker stays, and so this node refuses a new upgrade
    ///   until someone has looked at the file.
    /// - a pointer, and the previous version is running: the revert has
    ///   happened. Record it from the pointer, once, and boot.
    /// - a pointer, and another version is running: it can't verify the
    ///   upgrade, so go back to the previous version.
    /// - a pointer this binary can't read either: refuse to start.
    fn startup_without_marker(
        &self,
        unreadable: UpgradeError,
    ) -> Result<StartupAction, UpgradeError> {
        let pointer_path = pending_pointer_path(&self.store.symlink_path());
        let pointer = match read_pending_pointer(&pointer_path) {
            PointerRead::Readable(pointer) => pointer,
            PointerRead::Absent => {
                crate::diag!(
                    "bun: warning: {unreadable}; no boot pointer is beside {}, so no swap \
                     happened and {} is the version that ran before; the marker is left as \
                     it is, and {NO_UPGRADE_UNTIL_SET_ASIDE}",
                    self.store.symlink_path().display(),
                    self.running_version
                );
                return Ok(StartupAction::Continue { verify: None });
            }
            PointerRead::Unreadable(pointer_reason) => {
                return Err(UpgradeError::UpgradeRecordUnreadable {
                    marker: unreadable.to_string(),
                    pointer: pointer_path,
                    pointer_reason,
                });
            }
        };
        if pointer.previous_version != self.running_version {
            crate::diag!("{}", revert_without_marker_message(&unreadable, &pointer));
            self.store.activate(&pointer.previous_version)?;
            return Ok(StartupAction::ExecPrevious);
        }
        let recorded = reverted_ids(read_history_file(&self.history_path))
            .contains(&pointer.upgrade_id)
            || self
                .append_history(&UpgradeHistoryEntry {
                    upgrade_id: pointer.upgrade_id.clone(),
                    from_version: pointer.previous_version.clone(),
                    to_version: pointer.target_version.clone(),
                    outcome: UpgradeOutcome::Reverted,
                    detail: format!("reverted from {}; {unreadable}", pointer.target_version),
                    recorded_at: std::time::SystemTime::now(),
                })
                .map_err(|error| {
                    crate::diag!("bun: warning: cannot record the revert in the history: {error}")
                })
                .is_ok();
        crate::diag!(
            "bun: warning: upgrade {} to {} failed: {} is running again{}; {unreadable}; \
             the marker is left as it is, and {NO_UPGRADE_UNTIL_SET_ASIDE}",
            pointer.upgrade_id,
            pointer.target_version,
            pointer.previous_version,
            if recorded {
                ", and the revert is in the upgrade history"
            } else {
                ""
            }
        );
        Ok(StartupAction::Continue { verify: None })
    }

    /// Post-boot verification succeeded: the swap is permanent. Records
    /// history, prunes old binaries, then deletes the marker, in that order:
    /// the marker goes only once the history entry is durable.
    ///
    /// Blocking file work, deleting binaries of about 100 MB: the agent
    /// runs it on a blocking thread, off the loop (#1381).
    pub fn commit(&self, marker: &UpgradeMarker) -> Result<(), UpgradeError> {
        self.append_history(&UpgradeHistoryEntry {
            upgrade_id: marker.upgrade_id.clone(),
            from_version: marker.previous_version.clone(),
            to_version: marker.target_version.clone(),
            outcome: UpgradeOutcome::Committed,
            detail: format!("verified after {} boot attempt(s)", marker.boot_attempts),
            recorded_at: std::time::SystemTime::now(),
        })?;
        // Prune old binaries *before* clearing the in-flight marker.
        // `upgrade_in_flight` is a single stat on the marker file, so a node
        // reports "settled" the instant the marker is gone. If GC ran after
        // that, an observer could catch the store mid-prune — a binary
        // already removed but its `.sig` sidecar not yet — which is exactly
        // the race the retention test hit on a loaded runner. Retention GC is
        // best-effort: failing to prune an old binary must never fail an
        // otherwise-verified upgrade.
        // Protect BOTH the version we rolled back from (`previous_version`,
        // kept for a re-roll-forward) AND the version the symlink now points
        // at (`target_version`, the live binary). A rollback to a version
        // older than the retention window would otherwise leave `target_version`
        // among the deletion candidates and GC would delete the running
        // binary — the symlink then dangles and the next exec/restart hits
        // ENOENT with no automatic revert.
        match self.store.garbage_collect(
            self.retain_versions,
            &[
                marker.previous_version.clone(),
                marker.target_version.clone(),
            ],
        ) {
            Ok(deleted) => {
                for version in deleted {
                    crate::diag_stdout!("bun: retention gc removed binary {version}");
                }
            }
            Err(e) => crate::diag!("bun: warning: retention gc failed: {e}"),
        }
        UpgradeMarker::remove(&self.marker_path)?;
        remove_pending_pointer(&self.store.symlink_path());
        Ok(())
    }

    /// Post-boot verification failed: flag for revert. The caller should
    /// exit(1) afterwards; the supervisor restarts us and startup reverts.
    pub fn mark_revert_pending(
        &self,
        marker: &UpgradeMarker,
        reason: &str,
    ) -> Result<(), UpgradeError> {
        crate::diag!(
            "bun: upgrade verification failed ({reason}); reverting to {}",
            marker.previous_version
        );
        let mut marker = marker.clone();
        marker.phase = MarkerPhase::RevertPending;
        marker.store(&self.marker_path)
    }

    // -----------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------

    /// Write the [`PendingPointer`] beside the entry symlink, atomically.
    fn store_pending_pointer(&self, marker: &UpgradeMarker) -> Result<(), UpgradeError> {
        let pointer = PendingPointer {
            schema: POINTER_SCHEMA.current,
            marker: std::path::absolute(&self.marker_path)?,
            max_boot_attempts: self.max_boot_attempts,
            upgrade_id: marker.upgrade_id.clone(),
            previous_version: marker.previous_version.clone(),
            target_version: marker.target_version.clone(),
        };
        let path = pending_pointer_path(&self.store.symlink_path());
        let directory = path.parent().ok_or_else(|| UpgradeError::InvalidMarker {
            path: path.clone(),
            reason: "boot pointer path has no parent directory".to_string(),
        })?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, &pointer).map_err(std::io::Error::other)?;
        file.as_file().sync_all()?;
        file.persist(&path)
            .map_err(|failed| UpgradeError::from(failed.error))?;
        std::fs::File::open(directory)?.sync_all()?;
        Ok(())
    }

    /// Refuse a same-version or unrequested downgrade directive before
    /// fetching anything. Identical bytes on the same version come back as
    /// [`UpgradeError::AlreadyRunning`] so the caller can say "nothing to do".
    async fn check_directive_target(
        &self,
        directive: &UpgradeDirective,
    ) -> Result<(), UpgradeError> {
        // Only a same-version directive needs the (hashed) running digest.
        let sha256 = if directive.target_version == self.running_version {
            self.running_binary_sha256().await
        } else {
            None
        };
        let running = super::plan::RunningBinary {
            node: "this node".to_string(),
            version: self.running_version.clone(),
            sha256,
            platform: None,
        };
        match super::plan::check_target(
            &directive.target_version,
            &directive.binary_sha256,
            directive.allow_downgrade,
            &[running],
        )? {
            super::plan::TargetCheck::Proceed => Ok(()),
            super::plan::TargetCheck::AlreadyRunning => Err(UpgradeError::AlreadyRunning {
                version: directive.target_version.clone(),
            }),
        }
    }

    /// Refuse a candidate whose own version isn't the directive's (#2403).
    ///
    /// The signatures cover the bytes, so a genuine build of one version
    /// can be labelled as another. A candidate that names no version is
    /// older than 0.3.4, so it can only be a downgrade.
    fn check_reported_version(
        &self,
        directive: &UpgradeDirective,
        reported: Option<BinaryVersion>,
    ) -> Result<(), UpgradeError> {
        let labelled = &directive.target_version;
        let reported =
            super::version::development_version_override(&self.store.binary_path(labelled))
                .or(reported);
        match reported {
            Some(actual) if actual == *labelled => Ok(()),
            Some(actual) => Err(UpgradeError::VersionMismatch {
                labelled: labelled.clone(),
                actual,
            }),
            None if directive.allow_downgrade => Ok(()),
            None => Err(UpgradeError::VersionUnreported {
                labelled: labelled.clone(),
            }),
        }
    }

    /// Where a candidate binary is written: the binary directory, so
    /// staging it is a rename on the same filesystem.
    fn candidate_directory(&self) -> Result<PathBuf, UpgradeError> {
        self.store
            .symlink_path()
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| UpgradeError::IncompatibleBinary("binary directory is missing".into()))
    }

    async fn fetch_binary(
        &self,
        directive: &UpgradeDirective,
        fetch: Fetch,
    ) -> Result<Candidate, UpgradeError> {
        match &directive.source {
            BinarySource::LocalFile { path } => {
                let source = path.clone();
                let directory = self.candidate_directory()?;
                tokio::task::spawn_blocking(move || Candidate::copy_from(&source, &directory))
                    .await
                    .map_err(std::io::Error::other)?
            }
            BinarySource::Pickle { registry_address } => {
                // Pickle stores the binary as a content-addressed blob under
                // a single-segment repository name (axum {name} routes).
                let url = self.cluster_http.url(
                    registry_address,
                    &format!(
                        "/v2/{}/blobs/sha256:{}",
                        super::BINARY_BLOB_REPO,
                        directive.binary_sha256
                    ),
                );
                match fetch {
                    Fetch::Retrying => self.fetch_with_retry(&url).await,
                    Fetch::Once => self.fetch_once(&url).await,
                }
            }
        }
    }

    /// Fetch `url`, riding out a source that is briefly unavailable (a
    /// registry restarting with its node) for up to the retry budget.
    /// A permanent failure returns at once; nothing runs past the ceiling.
    async fn fetch_with_retry(&self, url: &str) -> Result<Candidate, UpgradeError> {
        let started = tokio::time::Instant::now();
        let mut backoff = self.fetch_retry.initial_backoff;
        loop {
            let remaining = self.fetch_retry.ceiling.saturating_sub(started.elapsed());
            let attempt_timeout = self.fetch_retry.attempt_timeout.min(remaining);
            let error = match tokio::time::timeout(attempt_timeout, self.fetch_once(url)).await {
                Ok(Ok(candidate)) => return Ok(candidate),
                Ok(Err(error)) => error,
                Err(_) => UpgradeError::FetchUnavailable {
                    url: url.to_string(),
                    reason: format!(
                        "no complete response within {}ms",
                        attempt_timeout.as_millis()
                    ),
                },
            };
            if !error.is_transient() || started.elapsed() + backoff > self.fetch_retry.budget {
                return Err(error);
            }
            crate::diag!(
                "bun: {error}; retrying the binary fetch in {}ms",
                backoff.as_millis()
            );
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(self.fetch_retry.max_backoff);
        }
    }

    /// One GET of the binary, written to a new [`Candidate`] as it arrives,
    /// classified: connection trouble, a cut-off body and 5xx/408/429 are
    /// [`UpgradeError::FetchUnavailable`]; any other non-success status is
    /// [`UpgradeError::FetchFailed`]. A failed attempt deletes its file.
    async fn fetch_once(&self, url: &str) -> Result<Candidate, UpgradeError> {
        use tokio::io::AsyncWriteExt as _;
        let unavailable = |reason: String| UpgradeError::FetchUnavailable {
            url: url.to_string(),
            reason,
        };
        // `get` carries the internal service token as a bearer: on a
        // routable cluster the registry sets `require_read_auth`, so a
        // bearer-less binary fetch 401s (B2).
        let mut response = tokio::time::timeout(
            self.fetch_retry.response_timeout,
            self.cluster_http.get(url).send(),
        )
        .await
        .map_err(|_| {
            unavailable(format!(
                "no response headers within {}ms",
                self.fetch_retry.response_timeout.as_millis()
            ))
        })?
        .map_err(|e| unavailable(e.to_string()))?;
        let status = response.status();
        if super::is_transient_status(status) {
            return Err(unavailable(format!("status {status}")));
        }
        if !status.is_success() {
            return Err(UpgradeError::FetchFailed {
                url: url.to_string(),
                reason: format!("status {status}"),
            });
        }
        // Each piece goes to disk as it arrives, so the fetch holds one
        // piece, never the binary (#892). reqwest reports a body cut off
        // short of its content-length as an error here.
        let (candidate, mut file) = Candidate::create(&self.candidate_directory()?).await?;
        while let Some(piece) = response
            .chunk()
            .await
            .map_err(|e| unavailable(e.to_string()))?
        {
            file.write_all(&piece).await?;
        }
        // A Tokio file finishes its last write in the background; wait for
        // it, then close the handle so the candidate can be run.
        file.flush().await?;
        drop(file);
        Ok(candidate)
    }

    fn append_history(&self, entry: &UpgradeHistoryEntry) -> Result<(), UpgradeError> {
        use std::io::Write as _;
        if let Some(dir) = self.history_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        let created = !self.history_path.exists();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.history_path)?;
        writeln!(file, "{line}")?;
        // Durable before the caller removes the marker: a power cut must not
        // leave a committed or reverted upgrade with neither.
        file.sync_all()?;
        if created && let Some(dir) = self.history_path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
}

/// Fill `cell` with the running binary's digest unless it already holds one.
///
/// `OnceCell::get_or_try_init` runs the closure for the first caller only;
/// a concurrent caller awaits that same attempt rather than hashing again.
async fn hash_once(cell: &tokio::sync::OnceCell<String>, stored: PathBuf) -> Option<String> {
    cell.get_or_try_init(|| async move { hash_on_detached_thread(stored).await.ok_or(()) })
        .await
        .ok()
        .cloned()
}

/// Hash the running binary on a plain thread that nothing joins.
///
/// Not `spawn_blocking`: dropping a Tokio runtime waits for its blocking
/// pool, so a start-up error raised while the boot-time hash was still
/// reading a large debug binary exited only once the hash finished, up to
/// 17 s later (#816). A detached thread doesn't hold up the runtime's drop,
/// and it dies with the process when `main` returns. The digest comes back
/// on a oneshot channel. If the thread can't be spawned there is no digest,
/// just as when the file can't be read, and the next caller tries again.
async fn hash_on_detached_thread(stored: PathBuf) -> Option<String> {
    let (digest_tx, digest_rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("binary-hash".to_string())
        .spawn(move || {
            // The receiver is gone only if the caller was cancelled.
            let _ = digest_tx.send(hash_running_binary(&stored));
        })
        .ok()?;
    digest_rx.await.ok().flatten()
}

/// Hash the running binary: the store's copy if present, else the
/// executable this process was started from.
fn hash_running_binary(stored: &Path) -> Option<String> {
    match signing::sha256_file(stored) {
        Ok(digest) => Some(digest),
        Err(_) => signing::sha256_file(&running_executable()?).ok(),
    }
}

/// The executable this process runs. On Linux `/proc/self/exe` opens the
/// exact inode even if the path was replaced since exec.
fn running_executable() -> Option<PathBuf> {
    if cfg!(target_os = "linux") {
        return Some(PathBuf::from("/proc/self/exe"));
    }
    std::env::current_exe().ok()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The marker id of a rollback to `target`.
fn rollback_id(target: &BinaryVersion) -> String {
    format!("rollback-to-{target}")
}

/// First-upgrade bootstrap: if the running version has no versioned file
/// in the store (plain `bun` install), copy the running executable in so
/// rollback has a target. Blocking: it reads and writes a whole binary.
fn adopt_running_binary_if_missing(
    store: &BinaryStore,
    running_version: &BinaryVersion,
    adopt_from: Option<&Path>,
) -> Result<(), UpgradeError> {
    let path = store.binary_path(running_version);
    if path.is_file() {
        return Ok(());
    }
    let current = adoption_source(adopt_from)?;
    // Copied and hashed a piece at a time: the running binary is as big as
    // any candidate (#892).
    let directory = path
        .parent()
        .ok_or_else(|| UpgradeError::IncompatibleBinary("binary directory is missing".into()))?;
    let copy = Candidate::copy_from(&current, directory)?;
    // No signature envelope for a pre-existing binary; store a stub so
    // the file pair stays consistent. It is never re-verified locally.
    let envelope = SignatureEnvelope {
        schema: 1,
        sha256: copy.sha256()?,
        embedded: String::new(),
        external: None,
    };
    store.stage_file(running_version, copy.into_temp_path(), &envelope)?;
    Ok(())
}

/// The file a first upgrade adopts: `adopt_from` when a test set it, or else
/// the one this process was started from, with symlinks resolved.
fn adoption_source(adopt_from: Option<&Path>) -> std::io::Result<PathBuf> {
    match adopt_from {
        Some(path) => std::fs::canonicalize(path),
        None => std::fs::canonicalize(std::env::current_exe()?),
    }
}

/// [`UpgradeManager::set_marker_aside`], on the calling thread.
fn set_unreadable_marker_aside(
    path: &Path,
    now: std::time::SystemTime,
) -> Result<SetAside, UpgradeError> {
    let reason = match UpgradeMarker::load(path) {
        Ok(None) => {
            return Err(UpgradeError::NoMarkerToSetAside {
                path: path.to_path_buf(),
            });
        }
        Ok(Some(marker)) => {
            return Err(UpgradeError::MarkerReadable {
                path: path.to_path_buf(),
                upgrade_id: marker.upgrade_id,
            });
        }
        Err(UpgradeError::InvalidMarker { reason, .. }) => reason,
        Err(other) => return Err(other),
    };
    let moved_to = crate::schema_floor::set_aside(path, now)?;
    crate::diag!(
        "bun: an admin set the upgrade marker aside: {} is now {} (it couldn't be read: \
         {reason}); this node takes upgrades again",
        path.display(),
        moved_to.display()
    );
    Ok(SetAside {
        file: path.display().to_string(),
        moved_to: moved_to.display().to_string(),
        reason,
    })
}

/// The last [`STATUS_HISTORY_LIMIT`] entries of the history file at `path`,
/// or none if it can't be read.
fn read_history_file(path: &Path) -> Vec<UpgradeHistoryEntry> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<UpgradeHistoryEntry> = contents
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    if entries.len() > STATUS_HISTORY_LIMIT {
        entries.drain(..entries.len() - STATUS_HISTORY_LIMIT);
    }
    entries
}

/// The node's upgrade status from its marker and history files.
fn status_from_files(
    marker_path: &Path,
    history_path: &Path,
    running_version: BinaryVersion,
) -> NodeUpgradeStatus {
    // A marker that can't be read is said so, never dropped: `in_flight:
    // null` alone would read as "no upgrade" (#3491).
    let (in_flight, in_flight_unreadable) = match UpgradeMarker::load(marker_path) {
        Ok(marker) => (marker, None),
        Err(UpgradeError::InvalidMarker { path, reason }) => (
            None,
            Some(UnreadableRecord {
                file: path.display().to_string(),
                reason,
            }),
        ),
        Err(other) => (
            None,
            Some(UnreadableRecord {
                file: marker_path.display().to_string(),
                reason: other.to_string(),
            }),
        ),
    };
    NodeUpgradeStatus {
        running_version,
        in_flight,
        in_flight_unreadable,
        history: read_history_file(history_path),
    }
}

/// The ids of the upgrades in `history` that this node reverted.
fn reverted_ids(history: Vec<UpgradeHistoryEntry>) -> Vec<String> {
    history
        .into_iter()
        .filter(|entry| entry.outcome == UpgradeOutcome::Reverted)
        .map(|entry| entry.upgrade_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::node::UpgradeSection;
    use crate::upgrade::signing::{encode_public_key, generate_keypair, sha256_hex, sign};

    fn v(s: &str) -> BinaryVersion {
        s.parse().unwrap()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        manager: UpgradeManager,
        release_pkcs8: Vec<u8>,
        external_pkcs8: Vec<u8>,
        binary_dir: PathBuf,
    }

    /// The fixture's fetch: short backoffs, so a retry comes quickly, but
    /// budgets of seconds, so a fetch that should succeed does on a loaded
    /// host (#2801).
    const PATIENT_FETCH: FetchRetry = FetchRetry {
        budget: std::time::Duration::from_secs(20),
        initial_backoff: std::time::Duration::from_millis(10),
        max_backoff: std::time::Duration::from_millis(50),
        response_timeout: std::time::Duration::from_secs(10),
        attempt_timeout: std::time::Duration::from_secs(20),
        ceiling: std::time::Duration::from_secs(30),
    };

    /// Same retry behaviour with test-sized budgets, for the tests about a
    /// fetch giving up.
    const IMPATIENT_FETCH: FetchRetry = FetchRetry {
        budget: std::time::Duration::from_millis(300),
        initial_backoff: std::time::Duration::from_millis(10),
        max_backoff: std::time::Duration::from_millis(50),
        response_timeout: std::time::Duration::from_millis(200),
        attempt_timeout: std::time::Duration::from_millis(500),
        ceiling: std::time::Duration::from_secs(1),
    };

    /// [`fixture`] with [`IMPATIENT_FETCH`].
    fn impatient_fixture() -> Fixture {
        let mut fixture = fixture();
        fixture.manager.fetch_retry = IMPATIENT_FETCH;
        fixture
    }

    /// A manager over a temp binary dir + data dir, with throwaway keys and
    /// a fake "running" binary installed as bun-v0.1.0 (symlinked).
    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let binary_dir = dir.path().join("bin");
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&binary_dir).unwrap();

        let (release_pkcs8, release_public) = generate_keypair().unwrap();
        let (external_pkcs8, external_public) = generate_keypair().unwrap();

        // Install the "running" binary and the entry symlink.
        let store = BinaryStore::new(binary_dir.clone(), "bun".to_string());
        let stub_envelope = SignatureEnvelope {
            schema: 1,
            sha256: sha256_hex(b"old binary"),
            embedded: String::new(),
            external: None,
        };
        store
            .stage(&v("0.1.0"), b"old binary", &stub_envelope)
            .unwrap();
        store.activate(&v("0.1.0")).unwrap();

        let config = UpgradeSection {
            external_signing_key: Some(encode_public_key(&external_public)),
            binary_dir: Some(binary_dir.clone()),
            release_keys_override: Some(vec![encode_public_key(&release_public)]),
            ..UpgradeSection::default()
        };
        let mut manager = UpgradeManager::new(
            &config,
            &data_dir,
            &binary_dir.join("bun"),
            v("0.1.0"),
            vec![
                "bun".to_string(),
                "--config".to_string(),
                "x.toml".to_string(),
            ],
        )
        .unwrap();
        manager.fetch_retry = PATIENT_FETCH;

        Fixture {
            _dir: dir,
            manager,
            release_pkcs8,
            external_pkcs8,
            binary_dir,
        }
    }

    /// A candidate that answers `--compatibility` like this build, as
    /// version 0.2.0, the version `directive_for` asks for.
    fn compatible_binary(label: &[u8]) -> Vec<u8> {
        binary_reporting(Some("v0.2.0"), label)
    }

    /// A candidate that answers with this build's formats and `version`
    /// (none at all, like a release from before #2403).
    fn binary_reporting(version: Option<&str>, label: &[u8]) -> Vec<u8> {
        let answer = serde_json::to_string(&crate::upgrade::CompatibilityAnswer {
            protocol: crate::compatibility::CURRENT.protocol,
            state: crate::compatibility::CURRENT.state,
            version: version.map(v),
        })
        .unwrap();
        let mut binary = format!("#!/bin/sh\nprintf '%s' '{answer}'\n# ").into_bytes();
        binary.extend_from_slice(label);
        binary.push(b'\n');
        binary
    }

    fn directive_for(fixture: &Fixture, bytes: &[u8], id: &str) -> UpgradeDirective {
        let executable = if bytes.starts_with(b"#!/") {
            bytes.to_vec()
        } else {
            compatible_binary(bytes)
        };
        let bytes = executable.as_slice();
        let path = fixture.binary_dir.join("incoming-binary");
        std::fs::write(&path, bytes).unwrap();
        UpgradeDirective {
            upgrade_id: id.to_string(),
            target_version: v("0.2.0"),
            binary_sha256: sha256_hex(bytes),
            embedded_signature: sign(&fixture.release_pkcs8, bytes).unwrap(),
            external_signature: Some(sign(&fixture.external_pkcs8, bytes).unwrap()),
            source: BinarySource::LocalFile { path },
            network_provenance: false,
            allow_downgrade: false,
        }
    }

    fn inventory() -> Vec<InstanceInventory> {
        vec![InstanceInventory {
            namespace: "default".to_string(),
            app_name: "web".to_string(),
            instance_id: 0,
            pid: 4242,
            full_id: "default__web-0".to_string(),
        }]
    }

    /// The CPU time the calling thread has used so far. It doesn't grow
    /// while a loaded host leaves the thread waiting for a core, so it
    /// measures the work the thread did, not how long it took.
    fn thread_cpu_time() -> std::time::Duration {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `CLOCK_THREAD_CPUTIME_ID` is a valid clock on Linux and
        // macOS, and `time` is a valid, exclusively borrowed out-pointer
        // for the duration of the call.
        let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
        assert_eq!(status, 0, "clock_gettime failed");
        std::time::Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    }

    /// #783: verifying and staging a release-sized binary took seconds of
    /// synchronous hashing and disk work on a Tokio worker. The council's
    /// Raft core on that worker missed its heartbeats, and the node being
    /// upgraded called an election just before it exec'd, deposing a healthy
    /// leader. On a one-thread runtime the test's own thread is the
    /// runtime's only worker, so the CPU time that thread spends polling
    /// `prepare` is the work `prepare` did on the runtime.
    ///
    /// The bound is one SHA-256 pass over the binary, timed on the same
    /// thread: hashing, verifying or copying the bytes in place would cost
    /// that much on any host, however slow or loaded. A wall-clock ticker
    /// used to judge this, and a loaded host's scheduling delays alone
    /// pushed it past its bound (#1078, #2801).
    #[tokio::test(flavor = "current_thread")]
    async fn preparing_a_large_binary_leaves_the_runtime_free() {
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;
        let fixture = fixture();
        let mut binary = binary_reporting(Some("v0.2.0"), b"large");
        // Build and sign the candidate on a thread of its own, so its CPU
        // time isn't counted below.
        let directive = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    binary.resize(binary.len() + 96 * 1024 * 1024, b'#');
                    directive_for(&fixture, &binary, "large")
                })
                .join()
                .unwrap()
        });
        let one_pass = {
            let before = thread_cpu_time();
            std::hint::black_box(sha256_hex(std::hint::black_box(&binary)));
            thread_cpu_time().saturating_sub(before)
        };
        drop(binary);

        // A hang guard for waits that cost no CPU, such as a blocking
        // fsync in place: far above scheduling noise on a loaded host.
        let stop = CancellationToken::new();
        let ticker = tokio::spawn({
            let stop = stop.clone();
            async move {
                let mut longest = Duration::ZERO;
                let mut last = std::time::Instant::now();
                while !stop.is_cancelled() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    longest = longest.max(last.elapsed());
                    last = std::time::Instant::now();
                }
                longest
            }
        });
        // Let the ticker take its first reading: on this one-thread runtime
        // it doesn't run until the test yields, so without this it would
        // miss anything `prepare` blocked on before its first `.await`.
        tokio::task::yield_now().await;
        let started = std::time::Instant::now();
        // Count only the CPU time spent inside `prepare`'s own polls: the
        // runtime's timer and I/O driver, and the ticker beside it, use
        // the same thread.
        let mut preparing = std::pin::pin!(fixture.manager.prepare(
            &directive,
            vec![],
            MembershipAtStart::HadPeers
        ));
        let mut on_runtime = Duration::ZERO;
        let prepared = std::future::poll_fn(|context| {
            let before = thread_cpu_time();
            let poll = preparing.as_mut().poll(context);
            on_runtime += thread_cpu_time().saturating_sub(before);
            poll
        })
        .await;
        let took = started.elapsed();
        stop.cancel();
        let longest = ticker.await.unwrap();

        assert!(prepared.unwrap().is_some());
        assert!(
            on_runtime < one_pass / 2,
            "prepare used {on_runtime:?} of the runtime's CPU in its {took:?}; \
             one SHA-256 pass over the binary takes {one_pass:?}"
        );
        assert!(
            longest < Duration::from_secs(1),
            "prepare held the runtime for {longest:?} of its {took:?}"
        );
    }

    #[tokio::test]
    async fn signed_incompatible_binary_is_refused_before_staging() {
        let fixture = fixture();
        let directive = directive_for(
            &fixture,
            b"#!/bin/sh\nprintf '%s' '{\"protocol\":1,\"state\":1}'\n",
            "incompatible",
        );
        assert!(
            fixture
                .manager
                .prepare(&directive, vec![], MembershipAtStart::HadPeers)
                .await
                .is_err()
        );
        assert!(!fixture.manager.upgrade_in_flight());
        assert!(!fixture.manager.store().binary_path(&v("0.2.0")).exists());
        assert_eq!(
            fixture.manager.store().current_target().unwrap(),
            v("0.1.0")
        );
    }

    #[tokio::test]
    async fn a_candidate_with_other_formats_is_refused_naming_found_and_expected() {
        use crate::compatibility::{CURRENT, Compatibility};
        let fixture = fixture();
        let directive = directive_for(
            &fixture,
            b"#!/bin/sh\nprintf '%s' '{\"protocol\":1,\"state\":1}'\n",
            "incompatible",
        );
        let err = fixture
            .manager
            .check_candidate(&directive)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                UpgradeError::IncompatibleFormats { found, expected }
                    if found == Compatibility { protocol: 1, state: 1 } && expected == CURRENT
            ),
            "{err}"
        );
        let message = err.to_string();
        assert!(message.contains("found protocol 1, state 1"), "{message}");
        assert!(
            message.contains(&format!(
                "needs protocol {}, state {}",
                CURRENT.protocol, CURRENT.state
            )),
            "{message}"
        );
        assert!(!fixture.manager.upgrade_in_flight());
        assert!(!fixture.manager.store().binary_path(&v("0.2.0")).exists());
    }

    #[tokio::test]
    async fn a_candidate_is_verified_before_it_is_asked_for_its_formats() {
        let fixture = fixture();
        // A script that would leave a trace if it ever ran.
        let trace = fixture.binary_dir.join("ran");
        let script = format!("#!/bin/sh\ntouch '{}'\n", trace.display());
        let mut directive = directive_for(&fixture, script.as_bytes(), "unsigned");
        directive.external_signature =
            Some(sign(&fixture.release_pkcs8, b"different bytes").unwrap());
        let err = fixture
            .manager
            .check_candidate(&directive)
            .await
            .unwrap_err();
        assert!(
            matches!(err, UpgradeError::ExternalSignatureInvalid),
            "{err}"
        );
        assert!(!trace.exists(), "an unverified candidate must never run");
    }

    /// #2403: the signatures cover bytes, not the version label, so the
    /// candidate is asked which version it is. A genuine older build under
    /// a newer label is refused before anything is staged.
    #[tokio::test]
    async fn a_candidate_whose_own_version_differs_from_the_directive_is_refused_before_staging() {
        let fixture = fixture();
        let directive = directive_for(
            &fixture,
            &binary_reporting(Some("v0.1.5"), b"an older release, relabelled"),
            "up-1",
        );

        let error = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(
            matches!(&error, UpgradeError::VersionMismatch { labelled, actual }
                if *labelled == v("0.2.0") && *actual == v("0.1.5")),
            "{error}"
        );
        assert!(error.to_string().contains("v0.1.5"), "{error}");
        assert!(!fixture.manager.upgrade_in_flight());
        assert!(!fixture.binary_dir.join("bun-v0.2.0").exists());
        assert_eq!(stray_files(&fixture), Vec::<String>::new());
    }

    /// #2403: a candidate too old to say its version can only be a
    /// downgrade, so it needs `allow_downgrade`.
    #[tokio::test]
    async fn a_candidate_that_does_not_say_its_version_needs_allow_downgrade() {
        let fixture = fixture();
        let mut directive =
            directive_for(&fixture, &binary_reporting(None, b"before #2403"), "up-1");

        let error = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();
        assert!(
            matches!(error, UpgradeError::VersionUnreported { .. }),
            "{error}"
        );
        assert!(!fixture.manager.upgrade_in_flight());

        directive.allow_downgrade = true;
        fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_compatible_candidate_passes_without_being_staged() {
        let fixture = fixture();
        let directive = directive_for(&fixture, b"new binary", "compatible");
        fixture.manager.check_candidate(&directive).await.unwrap();
        assert!(!fixture.manager.upgrade_in_flight());
        assert!(!fixture.manager.store().binary_path(&v("0.2.0")).exists());
        assert_eq!(
            fixture.manager.store().current_target().unwrap(),
            v("0.1.0")
        );
    }

    /// Put a FIFO where the upgrade history lives and run `read` on this
    /// test's single-threaded runtime. A read of the FIFO waits until its
    /// write end opens, so a `read` that opened it on the runtime thread
    /// would hold the runtime and the short timer below could not fire
    /// first. A writer thread opens it once told to, or after five seconds
    /// so a regression fails instead of hanging. Returns what `read` gave.
    async fn read_history_through_a_fifo<T>(
        fixture: &Fixture,
        read: impl std::future::Future<Output = T>,
    ) -> T {
        let history = fixture.manager.history_path.clone();
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        nix::unistd::mkfifo(&history, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let line = serde_json::to_string(&UpgradeHistoryEntry {
            upgrade_id: "upg-2915".into(),
            from_version: v("0.1.0"),
            to_version: v("0.2.0"),
            outcome: UpgradeOutcome::Reverted,
            detail: "verification failed".into(),
            recorded_at: std::time::SystemTime::now(),
        })
        .unwrap();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            let _ = wait.recv_timeout(std::time::Duration::from_secs(5));
            std::fs::write(&history, format!("{line}\n")).unwrap();
        });

        tokio::pin!(read);
        tokio::select! {
            biased;
            _ = &mut read => panic!("the history was read on the runtime thread (#2915)"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
        go.send(()).unwrap();
        let answer = read.await;
        writer.join().unwrap();
        answer
    }

    #[tokio::test]
    async fn status_reads_the_history_off_the_runtime() {
        // #2915: under I/O pressure a page-cache miss on history.jsonl held
        // a runtime worker for 805 ms while the agent loop waited.
        let fixture = fixture();
        let status = read_history_through_a_fifo(&fixture, fixture.manager.status())
            .await
            .unwrap();
        assert_eq!(status.history.len(), 1);
        assert_eq!(status.history[0].upgrade_id, "upg-2915");
        assert!(status.in_flight.is_none());
    }

    #[tokio::test]
    async fn reverted_upgrade_ids_read_the_history_off_the_runtime() {
        // The version endpoint the leader polls asks for these (#2915).
        let fixture = fixture();
        let reverted =
            read_history_through_a_fifo(&fixture, fixture.manager.reverted_upgrade_ids())
                .await
                .unwrap();
        assert_eq!(reverted, vec!["upg-2915".to_string()]);
    }

    #[tokio::test]
    async fn installed_versions_lists_the_binary_store() {
        let fixture = fixture();
        assert_eq!(
            fixture.manager.installed_versions().await,
            Some(vec![v("0.1.0")])
        );
    }

    #[tokio::test]
    async fn running_binary_sha256_hashes_the_stored_running_version() {
        let fixture = fixture();
        assert_eq!(
            fixture.manager.running_binary_sha256().await.as_deref(),
            Some(sha256_hex(b"old binary").as_str())
        );
    }

    #[tokio::test]
    async fn the_boot_time_hash_answers_later_requests_without_hashing_again() {
        // #765: `/v1/version` used to hash a 580 MB debug Bun on its first
        // request, which took longer than a joiner's 10 s deadline under
        // load. Bun now hashes at boot; a request afterwards reads the cache.
        let fixture = fixture();
        fixture.manager.spawn_running_binary_hash().await.unwrap();

        // Change the stored bytes. A request that hashed now would see them.
        let stored = fixture.manager.store().binary_path(&v("0.1.0"));
        std::fs::write(&stored, b"bytes written after boot").unwrap();

        assert_eq!(
            fixture.manager.running_binary_sha256().await.as_deref(),
            Some(sha256_hex(b"old binary").as_str())
        );
    }

    // A plain `#[test]` with its own runtime, because the behaviour under
    // test is what dropping that runtime does.
    #[test]
    fn dropping_the_runtime_does_not_wait_for_an_unfinished_boot_time_hash() {
        // #816: a start-up error drops Bun's runtime, and a runtime waits for
        // its blocking-pool tasks when dropped. A hash still reading a large
        // binary held the error exit back for seconds.
        use std::os::unix::fs::OpenOptionsExt;

        let fixture = fixture();
        // A FIFO in place of the stored binary: the hash reads it until we
        // close the write end, so it is "slow" for exactly as long as we say.
        let stored = fixture.manager.store().binary_path(&v("0.1.0"));
        std::fs::remove_file(&stored).unwrap();
        nix::unistd::mkfifo(&stored, nix::sys::stat::Mode::S_IRWXU).unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _hash = runtime.enter();
        drop(fixture.manager.spawn_running_binary_hash());

        // A non-blocking open for writing fails until a reader has the FIFO
        // open, so once it succeeds the hash is running and blocked in read.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let writer = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&stored)
            {
                Ok(writer) => break writer,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("the boot-time hash never opened the binary: {error}"),
            }
        };
        drop(_hash);

        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(runtime);
            let _ = dropped_tx.send(());
        });
        let dropped = dropped_rx.recv_timeout(std::time::Duration::from_secs(5));

        // Let the hash finish either way, so no thread outlives the test blocked.
        drop(writer);
        assert!(
            dropped.is_ok(),
            "dropping the runtime waited for the boot-time hash"
        );
    }

    #[test]
    fn the_running_binary_hash_streams_a_file_larger_than_one_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bun");
        // Not a multiple of the chunk size, so the last read is partial.
        let bytes: Vec<u8> = (0..2 * 1024 * 1024 + 12_345)
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&path, &bytes).unwrap();

        assert_eq!(
            hash_running_binary(&path).as_deref(),
            Some(sha256_hex(&bytes).as_str())
        );
    }

    #[tokio::test]
    async fn same_version_directive_with_different_bytes_is_refused_untouched() {
        let fixture = fixture();
        let mut directive = directive_for(&fixture, b"rebuilt binary", "same-version");
        directive.target_version = v("0.1.0");

        let err = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(
            matches!(err, UpgradeError::SameVersionDifferentBinary { .. }),
            "{err}"
        );
        assert!(!fixture.manager.upgrade_in_flight());
        // The running version's bytes are still the original ones.
        assert_eq!(
            std::fs::read(fixture.manager.store().binary_path(&v("0.1.0"))).unwrap(),
            b"old binary"
        );
    }

    #[tokio::test]
    async fn same_version_directive_with_identical_bytes_reports_already_running() {
        let fixture = fixture();
        let mut directive = directive_for(&fixture, b"unused", "same-bytes");
        directive.target_version = v("0.1.0");
        directive.binary_sha256 = sha256_hex(b"old binary");

        let err = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(matches!(err, UpgradeError::AlreadyRunning { .. }), "{err}");
        assert!(!fixture.manager.upgrade_in_flight());
    }

    #[tokio::test]
    async fn downgrade_directive_needs_allow_downgrade() {
        let fixture = fixture();
        let mut directive = directive_for(
            &fixture,
            &binary_reporting(Some("v0.1.0-soak.1"), b"soak build"),
            "downgrade",
        );
        directive.target_version = v("0.1.0-soak.1");

        let err = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();
        assert!(
            matches!(err, UpgradeError::DowngradeRefused { .. }),
            "{err}"
        );
        assert!(!fixture.manager.upgrade_in_flight());

        directive.allow_downgrade = true;
        let prepared = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .expect("an allowed downgrade stages");
        assert_eq!(prepared.target_version(), &v("0.1.0-soak.1"));
    }

    #[tokio::test]
    async fn prepare_stages_binary_and_writes_staged_marker() {
        let fixture = fixture();
        let directive = directive_for(&fixture, b"new binary", "up-1");

        let prepared = fixture
            .manager
            .prepare(&directive, inventory(), MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(prepared.target_version(), &v("0.2.0"));
        // Staged but NOT activated: the symlink still points at 0.1.0.
        assert!(fixture.binary_dir.join("bun-v0.2.0").is_file());
        assert_eq!(
            fixture.manager.store().current_target().unwrap(),
            v("0.1.0")
        );
        let status = fixture.manager.status_blocking();
        let marker = status.in_flight.unwrap();
        assert_eq!(marker.phase, MarkerPhase::Staged);
        assert_eq!(marker.pre_upgrade_instances, inventory());
        assert_eq!(marker.membership_at_start, MembershipAtStart::HadPeers);
    }

    // #2607: the replacement decides what proves its rejoin from the
    // membership recorded here, before the swap.
    #[tokio::test]
    async fn prepare_records_the_membership_at_the_upgrades_start() {
        let fixture = fixture();
        let directive = directive_for(&fixture, b"new binary", "up-1");

        fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::SoleMember)
            .await
            .unwrap()
            .unwrap();

        let marker = fixture.manager.status_blocking().in_flight.unwrap();
        assert_eq!(marker.membership_at_start, MembershipAtStart::SoleMember);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn verified_upgrade_probes_survive_concurrent_process_creation() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        let mut churn = Vec::new();
        for _ in 0..4 {
            let shutdown = shutdown.clone();
            churn.push(tokio::spawn(async move {
                while !shutdown.is_cancelled() {
                    let status = tokio::process::Command::new("true")
                        .kill_on_drop(true)
                        .status()
                        .await
                        .unwrap();
                    assert!(status.success());
                }
            }));
        }
        // 32 probes, at most four in flight: they still overlap each other
        // and the churn (the Linux `ETXTBSY` race needs a fork during a
        // probe's write), but they don't queue 32 new executables at once.
        // macOS assesses each new executable's first exec one at a time
        // across the host, so 32 simultaneous probes measured that queue
        // (12.9 s for 32 fresh scripts) rather than the probe (#722). A node
        // runs one probe at a time.
        //
        // The race is Linux's: macOS runs a file that another process
        // holds open for writing, so there it has nothing to catch, and
        // each probe only pays for its assessment. With other new
        // executables starting on the host, 32 assessments outlasted the
        // test's whole minute (#1078), so a Mac runs one round of four.
        const PROBES: usize = if cfg!(target_os = "linux") { 32 } else { 4 };
        use futures_util::StreamExt as _;
        let probes: Vec<_> = (0..PROBES)
            .map(|_| {
                let fixture = fixture();
                let directive = directive_for(&fixture, b"concurrent probe", "concurrent");
                (fixture, directive)
            })
            .collect();
        let results: Vec<_> = futures_util::stream::iter(probes)
            .map(|(fixture, directive)| async move {
                // Move the whole fixture in: the block only names its
                // manager, and a field-by-field capture would drop the
                // temporary directory before the probe runs.
                let fixture = fixture;
                fixture
                    .manager
                    .prepare(&directive, vec![], MembershipAtStart::HadPeers)
                    .await
                    .map(|prepared| {
                        assert!(prepared.is_some());
                        assert!(fixture.manager.upgrade_in_flight());
                    })
            })
            .buffer_unordered(4)
            .collect()
            .await;
        shutdown.cancel();
        for task in churn {
            task.await.unwrap();
        }
        for result in results {
            result.unwrap();
        }
    }

    #[tokio::test]
    async fn apply_rejects_second_concurrent_upgrade() {
        let fixture = fixture();
        let first = directive_for(&fixture, b"new binary", "up-1");
        fixture
            .manager
            .prepare(&first, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();

        let second = directive_for(&fixture, b"other binary", "up-2");
        let err = fixture
            .manager
            .prepare(&second, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::AlreadyInFlight { .. }));
    }

    #[tokio::test]
    async fn apply_is_idempotent_for_same_upgrade_id() {
        let fixture = fixture();
        let directive = directive_for(&fixture, b"new binary", "up-1");
        fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();

        // Re-delivery of the same directive: no error, nothing to execute.
        let again = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap();
        assert!(again.is_none());
    }

    #[tokio::test]
    async fn apply_verifies_before_staging() {
        let fixture = fixture();
        let mut directive = directive_for(&fixture, b"new binary", "up-1");
        // Corrupt the external signature.
        directive.external_signature =
            Some(sign(&fixture.release_pkcs8, b"different bytes").unwrap());

        let err = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(matches!(err, UpgradeError::ExternalSignatureInvalid));
        // Nothing staged, no marker, symlink untouched.
        assert!(!fixture.binary_dir.join("bun-v0.2.0").exists());
        assert!(!fixture.manager.upgrade_in_flight());
        assert_eq!(
            fixture.manager.store().current_target().unwrap(),
            v("0.1.0")
        );
    }

    #[tokio::test]
    async fn successful_verification_commits_and_gcs() {
        let fixture = fixture();
        // Install enough versions that GC has something to do.
        let stub = SignatureEnvelope {
            schema: 1,
            sha256: String::new(),
            embedded: String::new(),
            external: None,
        };
        for version in ["0.0.1", "0.0.2", "0.0.3"] {
            fixture
                .manager
                .store()
                .stage(&v(version), b"x", &stub)
                .unwrap();
        }

        let directive = directive_for(&fixture, b"new binary", "up-1");
        let prepared = fixture
            .manager
            .prepare(&directive, inventory(), MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();

        fixture.manager.commit(&prepared.marker).unwrap();

        assert!(!fixture.manager.upgrade_in_flight());
        let status = fixture.manager.status_blocking();
        assert_eq!(status.history.len(), 1);
        assert_eq!(status.history[0].outcome, UpgradeOutcome::Committed);
        // retain_versions default 3, previous version protected: the very
        // oldest stubs are gone.
        assert!(!fixture.binary_dir.join("bun-v0.0.1").exists());
        assert!(fixture.binary_dir.join("bun-v0.1.0").is_file());
    }

    /// The marker goes only after the history entry is recorded: a commit
    /// whose history can't be written keeps the marker and prunes nothing,
    /// so the next boot still sees the upgrade in flight (#1381).
    #[test]
    fn commit_keeps_the_marker_and_the_binaries_when_history_cannot_be_written() {
        let fixture = fixture();
        let stub = SignatureEnvelope {
            schema: 1,
            sha256: String::new(),
            embedded: String::new(),
            external: None,
        };
        for version in ["0.0.1", "0.0.2", "0.0.3", "0.2.0"] {
            fixture
                .manager
                .store()
                .stage(&v(version), b"x", &stub)
                .unwrap();
        }
        let marker = UpgradeMarker {
            schema: 1,
            upgrade_id: "up-1".to_string(),
            previous_version: v("0.1.0"),
            previous_binary: v("0.1.0").file_name("bun"),
            target_version: v("0.2.0"),
            target_binary: v("0.2.0").file_name("bun"),
            phase: MarkerPhase::Verifying,
            boot_attempts: 1,
            pre_upgrade_instances: vec![],
            membership_at_start: MembershipAtStart::HadPeers,
        };
        marker.store(&fixture.manager.marker_path).unwrap();
        // A directory where the history file should be: appending fails.
        std::fs::create_dir_all(&fixture.manager.history_path).unwrap();

        assert!(fixture.manager.commit(&marker).is_err());

        assert_eq!(
            UpgradeMarker::load(&fixture.manager.marker_path).unwrap(),
            Some(marker)
        );
        assert!(fixture.binary_dir.join("bun-v0.0.1").is_file());
    }

    #[test]
    fn commit_never_gc_deletes_the_current_symlink_target_on_rollback() {
        let fixture = fixture();
        let stub = SignatureEnvelope {
            schema: 1,
            sha256: String::new(),
            embedded: String::new(),
            external: None,
        };
        // Store holds 0.1.0 (active, from the fixture) plus four newer
        // versions: five in total, retention default is 3.
        for version in ["0.2.0", "0.3.0", "0.4.0", "0.5.0"] {
            fixture
                .manager
                .store()
                .stage(&v(version), b"x", &stub)
                .unwrap();
        }
        // The symlink still targets 0.1.0 — the version we rolled back to,
        // which sorts oldest and would be a GC candidate.
        assert_eq!(
            fixture.manager.store().current_target().unwrap(),
            v("0.1.0")
        );

        let marker = UpgradeMarker {
            schema: 1,
            upgrade_id: "rollback-to-0.1.0".to_string(),
            previous_version: v("0.5.0"),
            previous_binary: v("0.5.0").file_name("bun"),
            target_version: v("0.1.0"),
            target_binary: v("0.1.0").file_name("bun"),
            phase: MarkerPhase::Executed,
            boot_attempts: 1,
            pre_upgrade_instances: vec![],
            membership_at_start: MembershipAtStart::HadPeers,
        };

        fixture.manager.commit(&marker).unwrap();

        // The live binary and its symlink must survive the retention sweep;
        // only a genuinely superseded, unprotected version (0.2.0) is pruned.
        assert!(
            fixture.binary_dir.join("bun-v0.1.0").is_file(),
            "GC deleted the running rollback target — the node would fail to exec"
        );
        assert_eq!(
            fixture.manager.store().current_target().unwrap(),
            v("0.1.0")
        );
        assert!(!fixture.binary_dir.join("bun-v0.2.0").exists());
    }

    #[tokio::test]
    async fn verification_failure_marks_revert_pending() {
        let fixture = fixture();
        let directive = directive_for(&fixture, b"new binary", "up-1");
        let prepared = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();

        fixture
            .manager
            .mark_revert_pending(&prepared.marker, "adopted instances missing")
            .unwrap();

        let status = fixture.manager.status_blocking();
        assert_eq!(status.in_flight.unwrap().phase, MarkerPhase::RevertPending);
    }

    /// A leader that rolls itself back execs as soon as its answer is
    /// written, before it records that it sent the directive, so its
    /// successor sends the same rollback again while the marker is still
    /// verifying (#526). That re-delivery is answered, not refused.
    #[tokio::test]
    async fn a_redelivered_rollback_to_the_same_version_is_idempotent() {
        let fixture = fixture();
        let marker = UpgradeMarker {
            schema: 1,
            upgrade_id: "rollback-to-v0.0.9".to_string(),
            previous_version: v("0.1.0"),
            previous_binary: v("0.1.0").file_name("bun"),
            target_version: v("0.0.9"),
            target_binary: v("0.0.9").file_name("bun"),
            phase: MarkerPhase::Executed,
            boot_attempts: 1,
            pre_upgrade_instances: vec![],
            membership_at_start: MembershipAtStart::HadPeers,
        };
        marker.store(&fixture.manager.marker_path).unwrap();

        assert!(
            fixture
                .manager
                .prepare_rollback(Some(v("0.0.9")), vec![], MembershipAtStart::HadPeers)
                .await
                .unwrap()
                .is_none()
        );
        for other in [Some(v("0.0.8")), None] {
            assert!(matches!(
                fixture
                    .manager
                    .prepare_rollback(other, vec![], MembershipAtStart::HadPeers)
                    .await,
                Err(UpgradeError::AlreadyInFlight { .. })
            ));
        }
        assert_eq!(
            UpgradeMarker::load(&fixture.manager.marker_path).unwrap(),
            Some(marker)
        );
    }

    #[tokio::test]
    async fn rollback_rejects_version_not_on_disk() {
        let fixture = fixture();
        let err = fixture
            .manager
            .prepare_rollback(Some(v("0.0.9")), vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::UnknownVersion { .. }));
    }

    #[tokio::test]
    async fn rollback_refuses_a_development_binary_without_a_marker() {
        let fixture = fixture();
        let stub = SignatureEnvelope {
            schema: 1,
            sha256: String::new(),
            embedded: String::new(),
            external: None,
        };
        fixture
            .manager
            .store()
            .stage(
                &v("0.0.9"),
                b"#!/bin/sh\nprintf '%s' '{\"protocol\":1,\"state\":1}'\n",
                &stub,
            )
            .unwrap();
        assert!(matches!(
            fixture
                .manager
                .prepare_rollback(None, vec![], MembershipAtStart::HadPeers)
                .await,
            Err(UpgradeError::IncompatibleFormats { .. })
        ));
        assert!(!fixture.manager.upgrade_in_flight());
        assert_eq!(
            fixture.manager.store().current_target().unwrap(),
            v("0.1.0")
        );
    }

    #[tokio::test]
    async fn compatibility_query_timeout_leaves_no_marker_or_candidate() {
        let fixture = fixture();
        let directive = directive_for(&fixture, b"#!/bin/sh\nexec sleep 30\n", "stalled");
        let started = std::time::Instant::now();
        // The query deadline is a Tokio timer. With the clock paused it
        // expires as soon as the runtime idles on the silent candidate, so
        // the test proves the bound without spending a real minute.
        tokio::time::pause();
        let prepared = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await;
        tokio::time::resume();
        // Only the deadline says "timed out"; a spawn or exit failure would
        // be a different incompatibility and must not pass as a timeout.
        // The message says how far the candidate got (#722): it was
        // launched, said nothing, and was still running at the deadline.
        let Err(UpgradeError::IncompatibleBinary(message)) = &prepared else {
            panic!("expected a timed-out query, got {prepared:?}");
        };
        let bound = super::super::compatibility::QUERY_DEADLINE.as_secs();
        assert!(
            message.contains(&format!("timed out after {bound}s")),
            "{message}"
        );
        assert!(message.contains("launched as pid "), "{message}");
        assert!(message.contains("no output"), "{message}");
        assert!(message.contains("still running"), "{message}");
        // Real time: well short of the minute a real deadline would take,
        // with room for a busy Mac's first assessment of the new script
        // (#2955).
        assert!(started.elapsed() < std::time::Duration::from_secs(45));
        assert!(!fixture.manager.upgrade_in_flight());
        assert!(!fixture.manager.store().binary_path(&v("0.2.0")).exists());
    }

    #[tokio::test]
    async fn rollback_defaults_to_newest_older_version() {
        let dir = tempfile::tempdir().unwrap();
        let binary_dir = dir.path().join("bin");
        std::fs::create_dir_all(&binary_dir).unwrap();
        let store = BinaryStore::new(binary_dir.clone(), "bun".to_string());
        let stub = SignatureEnvelope {
            schema: 1,
            sha256: String::new(),
            embedded: String::new(),
            external: None,
        };
        for version in ["0.1.0", "0.2.0", "0.3.0"] {
            store
                .stage(&v(version), &compatible_binary(b"rollback"), &stub)
                .unwrap();
        }
        store.activate(&v("0.3.0")).unwrap();

        let config = UpgradeSection {
            binary_dir: Some(binary_dir.clone()),
            ..UpgradeSection::default()
        };
        let manager = UpgradeManager::new(
            &config,
            &dir.path().join("data"),
            &binary_dir.join("bun"),
            v("0.3.0"),
            vec!["bun".to_string()],
        )
        .unwrap();

        let prepared = manager
            .prepare_rollback(None, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(prepared.target_version(), &v("0.2.0"));
    }

    /// O4: a rollback target whose stored bytes no longer match its signature
    /// envelope (on-disk tampering or rot) is refused before it's staged for
    /// exec. A stub-envelope (adopted) binary is exempt — it carries no
    /// signature and is trusted by virtue of having been the running process.
    #[tokio::test]
    async fn rollback_rejects_a_tampered_signed_binary() {
        let dir = tempfile::tempdir().unwrap();
        let binary_dir = dir.path().join("bin");
        std::fs::create_dir_all(&binary_dir).unwrap();
        let (release_pkcs8, release_public) = generate_keypair().unwrap();
        let store = BinaryStore::new(binary_dir.clone(), "bun".to_string());

        // A properly-signed older version, and a running version (adopted stub).
        let old = b"old signed binary";
        store
            .stage(
                &v("0.1.0"),
                old,
                &SignatureEnvelope {
                    schema: 1,
                    sha256: sha256_hex(old),
                    embedded: sign(&release_pkcs8, old).unwrap(),
                    external: None,
                },
            )
            .unwrap();
        let running = b"running binary";
        store
            .stage(
                &v("0.2.0"),
                running,
                &SignatureEnvelope {
                    schema: 1,
                    sha256: sha256_hex(running),
                    embedded: String::new(),
                    external: None,
                },
            )
            .unwrap();
        store.activate(&v("0.2.0")).unwrap();

        // Corrupt the signed 0.1.0 bytes on disk after staging.
        std::fs::write(store.binary_path(&v("0.1.0")), b"TAMPERED").unwrap();

        let config = UpgradeSection {
            binary_dir: Some(binary_dir.clone()),
            release_keys_override: Some(vec![encode_public_key(&release_public)]),
            ..UpgradeSection::default()
        };
        let manager = UpgradeManager::new(
            &config,
            &dir.path().join("data"),
            &binary_dir.join("bun"),
            v("0.2.0"),
            vec!["bun".to_string()],
        )
        .unwrap();

        let err = manager
            .prepare_rollback(None, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();
        assert!(
            matches!(err, UpgradeError::HashMismatch { .. }),
            "got: {err:?}"
        );
    }

    #[tokio::test]
    async fn first_upgrade_adopts_unversioned_binary_into_store() {
        // A store with no versioned files at all (fresh install).
        let dir = tempfile::tempdir().unwrap();
        let binary_dir = dir.path().join("bin");
        std::fs::create_dir_all(&binary_dir).unwrap();

        let (release_pkcs8, release_public) = generate_keypair().unwrap();
        let config = UpgradeSection {
            binary_dir: Some(binary_dir.clone()),
            release_keys_override: Some(vec![encode_public_key(&release_public)]),
            ..UpgradeSection::default()
        };
        let mut manager = UpgradeManager::new(
            &config,
            &dir.path().join("data"),
            &binary_dir.join("bun"),
            v("0.1.0"),
            vec!["bun".to_string()],
        )
        .unwrap();
        // Stand in for the running executable. The real one is the lib
        // test binary, over 800 MB: copying, hashing and syncing it took
        // 3 s idle and past nextest's 60 s on a loaded laptop (#993).
        let running = dir.path().join("running-bun");
        std::fs::write(&running, b"the running binary").unwrap();
        manager.adopt_from = Some(running);

        let executable = compatible_binary(b"new binary");
        let bytes = executable.as_slice();
        let path = binary_dir.join("incoming");
        std::fs::write(&path, bytes).unwrap();
        let directive = UpgradeDirective {
            upgrade_id: "up-1".to_string(),
            target_version: v("0.2.0"),
            binary_sha256: sha256_hex(bytes),
            embedded_signature: sign(&release_pkcs8, bytes).unwrap(),
            external_signature: None,
            source: BinarySource::LocalFile { path },
            network_provenance: false,
            allow_downgrade: false,
        };
        manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();

        // The running binary was copied in as the rollback target, with a
        // stub envelope that records its digest.
        assert_eq!(
            std::fs::read(binary_dir.join("bun-v0.1.0")).unwrap(),
            b"the running binary"
        );
        let envelope = manager.store().envelope_path(&v("0.1.0"));
        assert_eq!(
            SignatureEnvelope::load(&envelope).unwrap().sha256,
            sha256_hex(b"the running binary")
        );
    }

    #[test]
    fn adoption_copies_the_executable_this_process_runs_by_default() {
        let expected = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(adoption_source(None).unwrap(), expected);
    }

    #[test]
    fn adoption_copies_the_configured_executable_when_one_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let running = dir.path().join("running-bun");
        std::fs::write(&running, b"bytes").unwrap();
        assert_eq!(
            adoption_source(Some(&running)).unwrap(),
            std::fs::canonicalize(&running).unwrap()
        );
    }

    // M5: the single-node network flow downloads the artefact and stages it as
    // a LocalFile, so `source.is_network()` is false. It must still demand the
    // operator's external signature — otherwise anyone who can write the staged
    // file bypasses the second key that network upgrades exist to require.
    #[tokio::test]
    async fn network_provenance_local_file_still_requires_external_signature() {
        let fixture = fixture();
        let executable = compatible_binary(b"downloaded binary");
        let bytes = executable.as_slice();
        let path = fixture.binary_dir.join("staged-download");
        std::fs::write(&path, bytes).unwrap();

        // A downloaded-then-staged binary with only the embedded signature: the
        // shape a compromised mirror or a stripped external signature produces.
        let unsigned = UpgradeDirective {
            upgrade_id: "net-1".to_string(),
            target_version: v("0.2.0"),
            binary_sha256: sha256_hex(bytes),
            embedded_signature: sign(&fixture.release_pkcs8, bytes).unwrap(),
            external_signature: None,
            source: BinarySource::LocalFile { path: path.clone() },
            network_provenance: true,
            allow_downgrade: false,
        };
        let err = fixture
            .manager
            .prepare(&unsigned, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();
        assert!(matches!(err, UpgradeError::ExternalSignatureInvalid));

        // The same provenance with the external signature present is accepted.
        let signed = UpgradeDirective {
            external_signature: Some(sign(&fixture.external_pkcs8, bytes).unwrap()),
            ..unsigned
        };
        fixture
            .manager
            .prepare(&signed, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();
    }

    /// O3: the Pickle fetch URL was a hardcoded `http://`, so a node could
    /// not pull a binary from a TLS-only registry at all. It now follows the
    /// cluster plane's own scheme.
    ///
    /// Driven through the real fetch against a closed port: the error carries
    /// the URL it tried, which is the observable we care about. Integrity is
    /// unaffected either way — the sha256 gate and embedded release signature
    /// are checked on every path.
    #[tokio::test]
    async fn a_pickle_binary_fetch_follows_the_cluster_scheme() {
        let fixture = impatient_fixture();
        let directive = UpgradeDirective {
            upgrade_id: "u1".to_string(),
            target_version: v("0.2.0"),
            binary_sha256: "abc123".to_string(),
            embedded_signature: String::new(),
            external_signature: None,
            source: BinarySource::Pickle {
                // Port 1 is reserved and never listening, so the fetch fails
                // fast without depending on anything being up.
                registry_address: "127.0.0.1:1".to_string(),
            },
            network_provenance: true,
            allow_downgrade: false,
        };

        let plaintext = fixture
            .manager
            .fetch_binary(&directive, Fetch::Retrying)
            .await;
        match plaintext {
            Err(UpgradeError::FetchUnavailable { url, .. }) => {
                assert!(url.starts_with("http://127.0.0.1:1/v2/"), "got {url}");
            }
            other => panic!("expected a fetch failure, got {other:?}"),
        }

        let secure = fixture
            .manager
            .with_cluster_http(crate::cluster::ClusterHttp::secure(reqwest::Client::new()))
            .fetch_binary(&directive, Fetch::Retrying)
            .await;
        match secure {
            Err(UpgradeError::FetchUnavailable { url, .. }) => {
                assert!(url.starts_with("https://127.0.0.1:1/v2/"), "got {url}");
            }
            other => panic!("expected a fetch failure, got {other:?}"),
        }
    }

    /// B2: a Pickle binary fetch presents the internal service token as a
    /// bearer, so it authenticates against a routable registry
    /// (`require_read_auth`) instead of 401ing. Driven through a raw TCP
    /// capture server that records the request line and headers.
    #[tokio::test]
    async fn a_pickle_binary_fetch_carries_the_service_token_bearer() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let capture = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = socket
                .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                .await;
            request
        });

        let fixture = fixture();
        let manager = fixture
            .manager
            .with_bearer(Some("rbrg_service".to_string()));
        let directive = UpgradeDirective {
            upgrade_id: "u1".to_string(),
            target_version: v("0.2.0"),
            binary_sha256: "abc123".to_string(),
            embedded_signature: String::new(),
            external_signature: None,
            source: BinarySource::Pickle {
                registry_address: addr.to_string(),
            },
            network_provenance: true,
            allow_downgrade: false,
        };

        // The 404 makes the fetch fail, but the request has already been sent.
        let _ = manager.fetch_binary(&directive, Fetch::Retrying).await;

        let request = capture.await.unwrap().to_lowercase();
        assert!(
            request.contains("authorization: bearer rbrg_service"),
            "binary fetch did not carry the service-token bearer:\n{request}"
        );
    }

    /// What a [`flaky_registry`] does with one request.
    #[derive(Clone, Copy)]
    enum RegistryAnswer {
        /// Close the connection without answering (a registry mid-restart).
        Hangup,
        /// Answer with this status line and no body.
        Status(&'static str),
        /// Answer 200 with the blob.
        Blob,
        /// Accept the request and never answer.
        Silent,
        /// Send the headers and half the blob, then stall.
        StallMidBody,
        /// Send the headers and half the blob, then close the connection.
        CutMidBody,
    }

    /// A registry that gives `script`'s answers in order, then serves the
    /// blob. Returns its address and a count of requests it saw.
    async fn flaky_registry(
        script: Vec<RegistryAnswer>,
        blob: Vec<u8>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let index = seen.fetch_add(1, Ordering::SeqCst);
                let answer = script.get(index).copied().unwrap_or(RegistryAnswer::Blob);
                match answer {
                    RegistryAnswer::Hangup => drop(socket),
                    RegistryAnswer::Status(line) => {
                        let response = format!(
                            "HTTP/1.1 {line}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                    RegistryAnswer::Silent => {
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
                            drop(socket);
                        });
                    }
                    RegistryAnswer::StallMidBody => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            blob.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&blob[..blob.len() / 2]).await;
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
                            drop(socket);
                        });
                    }
                    RegistryAnswer::CutMidBody => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            blob.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&blob[..blob.len() / 2]).await;
                        drop(socket);
                    }
                    RegistryAnswer::Blob => {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            blob.len()
                        );
                        let _ = socket.write_all(head.as_bytes()).await;
                        let _ = socket.write_all(&blob).await;
                    }
                }
            }
        });
        (address, requests)
    }

    /// A directive for a properly signed binary served by `registry`.
    fn pickle_directive(fixture: &Fixture, bytes: &[u8], registry: &str) -> UpgradeDirective {
        UpgradeDirective {
            source: BinarySource::Pickle {
                registry_address: registry.to_string(),
            },
            network_provenance: true,
            ..directive_for(fixture, bytes, "pickle-1")
        }
    }

    /// The leader's start-time check asks once: a registry that is down
    /// says so straight away, and the nodes ride the outage out later.
    #[tokio::test]
    async fn a_candidate_check_does_not_wait_out_a_registry_outage() {
        let fixture = fixture();
        let binary = compatible_binary(b"from a registry that is down");
        let (registry, requests) = flaky_registry(
            vec![RegistryAnswer::Hangup, RegistryAnswer::Hangup],
            binary.clone(),
        )
        .await;
        let directive = pickle_directive(&fixture, &binary, &registry);
        let err = fixture
            .manager
            .check_candidate(&directive)
            .await
            .unwrap_err();
        assert!(err.is_transient(), "{err}");
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the check must not retry"
        );
    }

    /// The V02 soak failure, node side: the leader restarted, and a worker
    /// asked its registry for the binary before it was listening again.
    #[tokio::test]
    async fn prepare_rides_out_a_registry_that_is_briefly_unavailable() {
        let fixture = fixture();
        let binary = compatible_binary(b"from a restarting registry");
        let (registry, requests) = flaky_registry(
            vec![
                RegistryAnswer::Hangup,
                RegistryAnswer::Status("503 Service Unavailable"),
            ],
            binary.clone(),
        )
        .await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        let prepared = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap();

        assert!(prepared.is_some());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_blob_the_registry_does_not_hold_is_refused_without_retrying() {
        let fixture = fixture();
        let binary = compatible_binary(b"never pushed");
        let (registry, requests) = flaky_registry(
            vec![RegistryAnswer::Status("404 Not Found")],
            binary.clone(),
        )
        .await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        let error = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(matches!(error, UpgradeError::FetchFailed { .. }), "{error}");
        assert!(!error.is_transient());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_registry_down_for_the_whole_budget_is_a_transient_failure() {
        let fixture = impatient_fixture();
        let binary = compatible_binary(b"registry never comes back");
        let (registry, requests) =
            flaky_registry(vec![RegistryAnswer::Hangup; 1000], binary.clone()).await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        let error = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(
            matches!(error, UpgradeError::FetchUnavailable { .. }),
            "{error}"
        );
        assert!(error.is_transient());
        assert!(requests.load(std::sync::atomic::Ordering::SeqCst) > 1);
        // Nothing staged: the running system is untouched.
        assert!(!fixture.binary_dir.join("bun-v0.2.0").exists());
    }

    /// A registry that accepts and then hangs (before the headers, or
    /// halfway through the body) must not hold the agent's command loop:
    /// every attempt times out, and the whole fetch ends by the ceiling.
    #[tokio::test]
    async fn a_hanging_registry_is_a_transient_failure_within_the_ceiling() {
        for answer in [RegistryAnswer::Silent, RegistryAnswer::StallMidBody] {
            let fixture = impatient_fixture();
            let binary = compatible_binary(b"a registry that hangs");
            let (registry, requests) = flaky_registry(vec![answer; 1000], binary.clone()).await;
            let directive = pickle_directive(&fixture, &binary, &registry);

            let started = std::time::Instant::now();
            let error = fixture
                .manager
                .prepare(&directive, vec![], MembershipAtStart::HadPeers)
                .await
                .unwrap_err();
            let took = started.elapsed();

            assert!(
                matches!(error, UpgradeError::FetchUnavailable { .. }),
                "{error}"
            );
            // The ceiling is 1 s and the registry holds on for 600 s: 10 s
            // is slack for a loaded host, not a hang (#2801).
            assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
            assert!(requests.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        }
    }

    /// Bytes that fail verification are a refusal, even though they came
    /// from a registry: retrying would fetch the same bytes again.
    #[tokio::test]
    async fn a_binary_that_fails_verification_is_not_transient() {
        let fixture = fixture();
        let binary = compatible_binary(b"the signed one");
        let (registry, _) = flaky_registry(Vec::new(), compatible_binary(b"something else")).await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        let error = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(!error.is_transient(), "{error}");
    }

    /// What's in the binary directory besides the store's own files: a
    /// candidate left behind by a failed fetch would show up here.
    fn stray_files(fixture: &Fixture) -> Vec<String> {
        std::fs::read_dir(&fixture.binary_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect()
    }

    /// #892: the binary now streams to a file as it arrives. A body cut off
    /// short of its length is a transient failure, and the partial file is
    /// gone: nothing staged, nothing left behind.
    #[tokio::test]
    async fn a_binary_cut_off_mid_body_is_refused_and_leaves_no_file() {
        let fixture = fixture();
        let binary = compatible_binary(b"cut off halfway");
        let (registry, _) = flaky_registry(vec![RegistryAnswer::CutMidBody], binary.clone()).await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        let error = fixture
            .manager
            .check_candidate(&directive)
            .await
            .unwrap_err();

        assert!(
            matches!(error, UpgradeError::FetchUnavailable { .. }),
            "{error}"
        );
        assert!(!fixture.binary_dir.join("bun-v0.2.0").exists());
        assert_eq!(stray_files(&fixture), Vec::<String>::new());
    }

    /// A cut-off attempt is retried, and the retry's whole binary is the
    /// one staged, not the first attempt's half appended to it.
    #[tokio::test]
    async fn a_retry_after_a_cut_off_body_stages_the_whole_binary() {
        let fixture = fixture();
        let binary = compatible_binary(b"whole on the second try");
        let (registry, requests) =
            flaky_registry(vec![RegistryAnswer::CutMidBody], binary.clone()).await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        let prepared = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap();

        assert!(prepared.is_some());
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            std::fs::read(fixture.binary_dir.join("bun-v0.2.0")).unwrap(),
            binary
        );
        assert_eq!(stray_files(&fixture), Vec::<String>::new());
    }

    /// Tampered bytes are refused from the file as they were from memory,
    /// and the refused candidate is deleted.
    #[tokio::test]
    async fn a_tampered_binary_is_refused_and_leaves_no_file() {
        let fixture = fixture();
        let binary = compatible_binary(b"the signed one");
        let mut tampered = binary.clone();
        let last = tampered.len() - 2;
        tampered[last] ^= 1;
        let (registry, _) = flaky_registry(Vec::new(), tampered).await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        let error = fixture
            .manager
            .prepare(&directive, vec![], MembershipAtStart::HadPeers)
            .await
            .unwrap_err();

        assert!(
            matches!(error, UpgradeError::HashMismatch { .. }),
            "{error}"
        );
        assert!(!fixture.binary_dir.join("bun-v0.2.0").exists());
        assert_eq!(stray_files(&fixture), Vec::<String>::new());
    }

    /// The leader's check runs the candidate and then deletes it; only a
    /// node preparing the directive keeps the file, as its staged binary.
    #[tokio::test]
    async fn a_passed_candidate_check_leaves_no_file() {
        let fixture = fixture();
        let binary = compatible_binary(b"checked, not staged");
        let (registry, _) = flaky_registry(Vec::new(), binary.clone()).await;
        let directive = pickle_directive(&fixture, &binary, &registry);

        fixture.manager.check_candidate(&directive).await.unwrap();

        assert!(!fixture.binary_dir.join("bun-v0.2.0").exists());
        assert_eq!(stray_files(&fixture), Vec::<String>::new());
    }

    #[test]
    fn derive_stem_handles_all_invocation_shapes() {
        assert_eq!(derive_stem(Path::new("/usr/local/bin/bun")), "bun");
        assert_eq!(derive_stem(Path::new("/usr/local/bin/bun-v0.2.0")), "bun");
        assert_eq!(derive_stem(Path::new("target/debug/bun")), "bun");
        // A dash that isn't a version suffix stays put.
        assert_eq!(derive_stem(Path::new("/opt/bun-vnext")), "bun-vnext");
    }

    /// Do what [`UpgradeManager::execute`] does up to the `execv`: mark the
    /// upgrade executed, leave the boot pointer and swap the symlink. The
    /// test process can't exec, so the "new binary" is then played by
    /// calling [`count_upgrade_boot`] with the target version.
    async fn swap_without_exec(fixture: &Fixture) -> UpgradeMarker {
        let directive = directive_for(fixture, b"new binary", "up-early");
        let prepared = fixture
            .manager
            .prepare(&directive, inventory(), MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();
        let mut marker = prepared.marker;
        marker.phase = MarkerPhase::Executed;
        marker.store(&fixture.manager.marker_path).unwrap();
        fixture.manager.store_pending_pointer(&marker).unwrap();
        fixture
            .manager
            .store()
            .activate(&marker.target_version)
            .unwrap();
        marker
    }

    fn pointer_exists(fixture: &Fixture) -> bool {
        fixture.binary_dir.join(".bun.upgrade-pending").exists()
    }

    /// #2415: the new binary counts each boot from the executable path
    /// alone, before it has a config, and one past the budget points the
    /// symlink back at the previous version.
    #[tokio::test]
    async fn a_swapped_in_binary_counts_its_boots_before_reading_config() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let symlink = fixture.binary_dir.join("bun");
        assert!(pointer_exists(&fixture));

        for attempt in 1..=2 {
            let early = count_upgrade_boot(&symlink, &v("0.2.0")).unwrap();
            let EarlyBoot::Counted { marker, .. } = early else {
                panic!("boot {attempt} was not counted: {early:?}");
            };
            assert_eq!(marker.boot_attempts, attempt);
            let stored = fixture.manager.status_blocking().in_flight.unwrap();
            assert_eq!(stored.boot_attempts, attempt, "the count is on disk");
            assert_eq!(stored.phase, MarkerPhase::Verifying);
        }

        let early = count_upgrade_boot(&symlink, &v("0.2.0")).unwrap();
        let EarlyBoot::ExecPrevious { symlink: exec } = early else {
            panic!("the spent budget did not revert: {early:?}");
        };
        // The binary directory is found through `canonicalize`, which on
        // macOS turns the temp dir's `/var` into `/private/var`.
        assert_eq!(
            exec,
            std::fs::canonicalize(&symlink)
                .unwrap()
                .with_file_name("bun")
        );
        assert_eq!(
            std::fs::read_link(&symlink).unwrap(),
            Path::new("bun-v0.1.0")
        );
        let stored = fixture.manager.status_blocking().in_flight.unwrap();
        assert_eq!(stored.phase, MarkerPhase::RevertPending);
    }

    /// #2415: startup recovery, run later in the same boot, takes the early
    /// count as it is instead of counting the boot a second time.
    #[tokio::test]
    async fn startup_recovery_does_not_count_a_boot_counted_early() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0")).unwrap();
        assert!(matches!(early, EarlyBoot::Counted { .. }), "{early:?}");

        // The manager of the new binary, which runs 0.2.0.
        let mut manager = fixture.manager.clone();
        manager.running_version = v("0.2.0");
        let action = manager.startup_action(&early).unwrap();

        let StartupAction::Continue {
            verify: Some(marker),
        } = action
        else {
            panic!("expected verification, got {action:?}");
        };
        assert_eq!(marker.boot_attempts, 1);
        assert_eq!(
            manager.status_blocking().in_flight.unwrap().boot_attempts,
            1
        );
    }

    /// #2415: with no swap in flight there is nothing to count, and a
    /// pointer whose upgrade has ended is cleared.
    #[tokio::test]
    async fn a_boot_with_no_upgrade_in_flight_is_not_counted() {
        let fixture = fixture();
        let symlink = fixture.binary_dir.join("bun");
        assert_eq!(
            count_upgrade_boot(&symlink, &v("0.1.0")).unwrap(),
            EarlyBoot::Uncounted
        );

        let ended = UpgradeMarker {
            schema: MARKER_SCHEMA.current,
            upgrade_id: "up-ended".to_string(),
            previous_version: v("0.1.0"),
            previous_binary: "bun-v0.1.0".to_string(),
            target_version: v("0.2.0"),
            target_binary: "bun-v0.2.0".to_string(),
            phase: MarkerPhase::Executed,
            boot_attempts: 0,
            pre_upgrade_instances: inventory(),
            membership_at_start: MembershipAtStart::HadPeers,
        };
        fixture.manager.store_pending_pointer(&ended).unwrap();
        assert_eq!(
            count_upgrade_boot(&symlink, &v("0.1.0")).unwrap(),
            EarlyBoot::Uncounted
        );
        assert!(
            !pointer_exists(&fixture),
            "a pointer with no marker is removed"
        );
    }

    /// #2415: the pointer goes with the marker, on a commit and on a
    /// completed revert.
    #[tokio::test]
    async fn the_boot_pointer_is_gone_after_a_commit_and_after_a_revert() {
        let fixture = fixture();
        let marker = swap_without_exec(&fixture).await;
        fixture.manager.commit(&marker).unwrap();
        assert!(!pointer_exists(&fixture), "commit left the pointer");

        let fixture = fixture_reverted().await;
        let action = fixture
            .manager
            .startup_action(&EarlyBoot::Uncounted)
            .unwrap();
        assert_eq!(action, StartupAction::Continue { verify: None });
        assert!(!fixture.manager.upgrade_in_flight());
        assert!(
            !pointer_exists(&fixture),
            "the completed revert left the pointer"
        );
    }

    // -- Upgrade state this binary can't read (#3491) ----------------------

    /// Rewrite the fixture's marker as a later release might: a higher
    /// `schema` and a phase name this binary doesn't have. Returns the
    /// bytes now on disk.
    fn write_marker_from_a_later_release(fixture: &Fixture) -> Vec<u8> {
        let marker_path = &fixture.manager.marker_path;
        let mut later: serde_json::Value =
            serde_json::from_slice(&std::fs::read(marker_path).unwrap()).unwrap();
        later["schema"] = serde_json::json!(2);
        later["phase"] = serde_json::json!("Draining");
        let bytes = serde_json::to_vec_pretty(&later).unwrap();
        std::fs::write(marker_path, &bytes).unwrap();
        assert!(UpgradeMarker::load(marker_path).is_err());
        bytes
    }

    fn pointer_path(fixture: &Fixture) -> PathBuf {
        fixture.binary_dir.join(".bun.upgrade-pending")
    }

    /// Rewrite the fixture's boot pointer so that it doesn't decode.
    /// Returns the bytes now on disk.
    fn write_pointer_that_does_not_decode(fixture: &Fixture) -> Vec<u8> {
        let pointer = pointer_path(fixture);
        let mut later: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&pointer).unwrap()).unwrap();
        later["max_boot_attempts"] = serde_json::json!({ "before_config": 2 });
        let bytes = serde_json::to_vec_pretty(&later).unwrap();
        std::fs::write(&pointer, &bytes).unwrap();
        bytes
    }

    fn symlink_target(fixture: &Fixture) -> String {
        std::fs::read_link(fixture.binary_dir.join("bun"))
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn manager_running(fixture: &Fixture, version: &str) -> UpgradeManager {
        let mut manager = fixture.manager.clone();
        manager.running_version = v(version);
        manager
    }

    /// An upgrade is in flight and its marker doesn't decode: here a phase
    /// name this binary doesn't have, as a later release would write it.
    /// Startup recovery must not answer "boot, nothing to verify".
    ///
    /// The probe for #3491 expected `Err(InvalidMarker)` here, as the only
    /// outcome that didn't need the marker. The boot pointer now names
    /// the previous version, so the new binary can do better than refuse:
    /// it goes back, both at the early count and in startup recovery. The
    /// marker and the pointer stay where they are, for the previous
    /// binary to read.
    #[tokio::test]
    async fn startup_recovery_refuses_a_marker_it_cannot_decode_and_leaves_it_in_place() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let bytes = write_marker_from_a_later_release(&fixture);

        // The new binary's boot: the early count, then startup recovery.
        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0")).unwrap();
        assert!(matches!(early, EarlyBoot::ExecPrevious { .. }), "{early:?}");
        assert_eq!(symlink_target(&fixture), "bun-v0.1.0");
        // Were that exec to fail, startup recovery decides the same.
        fixture.manager.store().activate(&v("0.2.0")).unwrap();
        let action = manager_running(&fixture, "0.2.0").startup_action(&EarlyBoot::Uncounted);

        assert_ne!(
            action.as_ref().ok(),
            Some(&StartupAction::Continue { verify: None }),
            "an upgrade in flight with an unreadable marker booted as if none was"
        );
        assert!(
            matches!(&action, Ok(StartupAction::ExecPrevious)),
            "expected a revert to the previous version, got {action:?}"
        );
        assert_eq!(symlink_target(&fixture), "bun-v0.1.0");
        assert_eq!(
            std::fs::read_to_string(&marker_path).ok(),
            String::from_utf8(bytes).ok(),
            "the marker was moved or rewritten"
        );
        assert!(pointer_exists(&fixture), "the boot pointer was removed");
    }

    /// The previous binary, back after that revert, can't read the marker
    /// either (the new one updated it). It is the reverted state, so it
    /// boots, and the failure isn't forgotten: the history gets its
    /// `Reverted` entry from the pointer, once, which is what the leader
    /// polls. The files stay, and a new upgrade is refused by name.
    #[tokio::test]
    async fn the_previous_binary_records_a_revert_whose_marker_it_cannot_read() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let bytes = write_marker_from_a_later_release(&fixture);
        fixture.manager.store().activate(&v("0.1.0")).unwrap();

        for _boot in 0..2 {
            let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.1.0")).unwrap();
            assert_eq!(early, EarlyBoot::Uncounted);
            assert_eq!(
                fixture.manager.startup_action(&early).unwrap(),
                StartupAction::Continue { verify: None }
            );
        }

        assert_eq!(
            fixture.manager.reverted_upgrade_ids().await.unwrap(),
            vec!["up-early".to_string()],
            "the revert is recorded once, however many boots follow"
        );
        assert_eq!(std::fs::read(&marker_path).unwrap(), bytes);
        assert!(pointer_exists(&fixture), "the boot pointer was removed");
        let refused = fixture
            .manager
            .prepare(
                &directive_for(&fixture, b"another binary", "up-next"),
                inventory(),
                MembershipAtStart::HadPeers,
            )
            .await;
        assert!(
            matches!(
                &refused,
                Err(UpgradeError::InvalidMarker { path, .. }) if *path == marker_path
            ),
            "expected a refusal naming the marker, got {refused:?}"
        );
    }

    /// A marker from a later release whose known fields still decode is
    /// read: a later release only adds fields, and the number is a floor.
    /// The boot is counted, and the marker keeps the number it came with.
    #[tokio::test]
    async fn a_marker_with_a_higher_schema_that_decodes_is_read_and_keeps_its_number() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let mut later: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        later["schema"] = serde_json::json!(2);
        later["added_in_a_later_release"] = serde_json::json!({ "anything": true });
        std::fs::write(&marker_path, serde_json::to_vec_pretty(&later).unwrap()).unwrap();

        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0")).unwrap();
        let EarlyBoot::Counted { marker, .. } = early else {
            panic!("expected the boot to be counted, got {early:?}");
        };
        assert_eq!(marker.boot_attempts, 1);
        let on_disk = UpgradeMarker::load(&marker_path).unwrap().unwrap();
        assert_eq!(on_disk.schema, 2);
        assert_eq!(on_disk.phase, MarkerPhase::Verifying);
    }

    /// A marker below the floor (here one with no number at all) is as
    /// unreadable as one that doesn't decode, and says which numbers this
    /// binary reads.
    #[tokio::test]
    async fn a_marker_below_the_schema_floor_is_unreadable_and_says_the_numbers() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let mut older: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        older["schema"] = serde_json::json!(0);
        std::fs::write(&marker_path, serde_json::to_vec_pretty(&older).unwrap()).unwrap();

        let error = UpgradeMarker::load(&marker_path).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "invalid upgrade marker {}: schema 0 is older than this Bun reads (schema 1)",
                marker_path.display()
            )
        );
        let action = manager_running(&fixture, "0.2.0").startup_action(&EarlyBoot::Uncounted);
        assert_eq!(action.unwrap(), StartupAction::ExecPrevious);
    }

    /// A marker that is there and can't be read (a permission error stands
    /// in for any read error) is not "no marker": the new binary reverts,
    /// and the file isn't moved aside.
    #[tokio::test]
    async fn a_marker_whose_read_fails_is_not_taken_for_no_upgrade() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let bytes = std::fs::read(&marker_path).unwrap();
        std::fs::set_permissions(&marker_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&marker_path).is_ok() {
            eprintln!("skipped: root reads a file of mode 000");
            return;
        }

        let error = UpgradeMarker::load(&marker_path).unwrap_err();
        assert!(
            matches!(&error, UpgradeError::InvalidMarker { path, reason }
                if *path == marker_path && reason.starts_with("cannot read it: ")),
            "{error:?}"
        );
        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0")).unwrap();
        assert!(matches!(early, EarlyBoot::ExecPrevious { .. }), "{early:?}");
        fixture.manager.store().activate(&v("0.2.0")).unwrap();
        let action = manager_running(&fixture, "0.2.0").startup_action(&EarlyBoot::Uncounted);
        assert_eq!(action.unwrap(), StartupAction::ExecPrevious);

        std::fs::set_permissions(&marker_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&marker_path).unwrap(), bytes);
        let stale = marker_path.with_file_name("marker.json.stale-1");
        assert!(!stale.exists(), "the marker was archived");
    }

    /// Neither the marker nor the boot pointer can be read: the swap
    /// happened, and this binary can't verify it or tell which version to
    /// go back to. Startup recovery answers with an error naming both
    /// files, `bun` refuses to start on it, and the files are untouched.
    #[tokio::test]
    async fn startup_recovery_refuses_when_neither_marker_nor_pointer_can_be_read() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let marker_bytes = write_marker_from_a_later_release(&fixture);
        let pointer_bytes = write_pointer_that_does_not_decode(&fixture);

        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0")).unwrap();
        assert_eq!(early, EarlyBoot::Uncounted);
        let action = manager_running(&fixture, "0.2.0").startup_action(&early);

        let Err(UpgradeError::UpgradeRecordUnreadable {
            marker,
            pointer,
            pointer_reason,
        }) = &action
        else {
            panic!("expected a refusal naming both files, got {action:?}");
        };
        assert!(
            marker.contains(&marker_path.display().to_string())
                && marker.contains("schema 2 (this Bun reads schema 1)"),
            "{marker}"
        );
        assert_eq!(*pointer, pointer_path(&fixture));
        assert!(
            pointer_reason.starts_with("schema 1 (this Bun reads schema 1): invalid type: map"),
            "{pointer_reason}"
        );
        assert_eq!(symlink_target(&fixture), "bun-v0.2.0");
        assert_eq!(std::fs::read(&marker_path).unwrap(), marker_bytes);
        assert_eq!(
            std::fs::read(pointer_path(&fixture)).unwrap(),
            pointer_bytes
        );

        let StartupStep::Refuse { message } = startup_step(action) else {
            panic!("bun would boot on after a refusal");
        };
        assert!(
            message.starts_with(
                "upgrade startup recovery failed: an upgrade is in flight on this node, and \
                 neither of its two records can be read: invalid upgrade marker "
            ),
            "{message}"
        );
    }

    /// `bun` never turns an error from startup recovery into a warning:
    /// whatever the error, the step is a refusal. The two good answers
    /// pass through.
    #[test]
    fn an_error_from_startup_recovery_always_stops_the_boot() {
        assert_eq!(
            startup_step(Ok(StartupAction::Continue { verify: None })),
            StartupStep::Boot { verify: None }
        );
        assert_eq!(
            startup_step(Ok(StartupAction::ExecPrevious)),
            StartupStep::ExecPrevious
        );
        for error in [
            UpgradeError::Io(std::io::Error::other("disk on fire")),
            UpgradeError::UnknownVersion {
                version: v("0.1.0"),
            },
            UpgradeError::InvalidMarker {
                path: PathBuf::from("/data/upgrade/marker.json"),
                reason: "cannot read it: input/output error".to_string(),
            },
        ] {
            let expected = format!("upgrade startup recovery failed: {error}");
            assert_eq!(
                startup_step(Err(error)),
                StartupStep::Refuse { message: expected }
            );
        }
    }

    /// The marker says to go back and the previous binary is gone from the
    /// store: there is nothing to revert to, and that is a refusal too,
    /// never a normal boot of the version that can't be verified.
    #[tokio::test]
    async fn a_revert_with_no_previous_binary_is_a_refusal() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        write_marker_from_a_later_release(&fixture);
        std::fs::remove_file(fixture.binary_dir.join("bun-v0.1.0")).unwrap();

        let action = manager_running(&fixture, "0.2.0").startup_action(&EarlyBoot::Uncounted);
        assert!(
            matches!(&action, Err(UpgradeError::UnknownVersion { version }) if *version == v("0.1.0")),
            "{action:?}"
        );
        assert!(matches!(startup_step(action), StartupStep::Refuse { .. }));
    }

    /// An unreadable marker with no boot pointer: the pointer is written
    /// before the swap, so nothing was swapped and the running version is
    /// the one that ran before. It boots, the marker stays, and a new
    /// upgrade is refused by name until someone has looked at the file.
    #[tokio::test]
    async fn an_unreadable_marker_with_no_boot_pointer_boots_and_blocks_the_next_upgrade() {
        let fixture = fixture();
        let directive = directive_for(&fixture, b"new binary", "up-staged");
        fixture
            .manager
            .prepare(&directive, inventory(), MembershipAtStart::HadPeers)
            .await
            .unwrap()
            .unwrap();
        let marker_path = fixture.manager.marker_path.clone();
        let bytes = write_marker_from_a_later_release(&fixture);
        assert!(!pointer_exists(&fixture));

        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.1.0")).unwrap();
        assert_eq!(
            fixture.manager.startup_action(&early).unwrap(),
            StartupAction::Continue { verify: None }
        );
        assert_eq!(std::fs::read(&marker_path).unwrap(), bytes);
        assert!(fixture.manager.upgrade_in_flight());
        let refused = fixture
            .manager
            .prepare(&directive, inventory(), MembershipAtStart::HadPeers)
            .await;
        assert!(
            matches!(&refused, Err(UpgradeError::InvalidMarker { path, .. }) if *path == marker_path),
            "{refused:?}"
        );
    }

    /// The boot pointer is the same promise one step earlier: a pointer
    /// that doesn't decode is not deleted, which would drop the count of
    /// the boots taken before the config is read.
    #[tokio::test]
    async fn a_boot_pointer_that_cannot_be_decoded_is_not_deleted() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let bytes = write_pointer_that_does_not_decode(&fixture);

        // Refusing the boot is as good as leaving it uncounted: only the
        // file is checked.
        let _ = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0"));
        assert_eq!(
            std::fs::read_to_string(pointer_path(&fixture)).ok(),
            String::from_utf8(bytes).ok(),
            "the boot pointer was deleted or rewritten"
        );
    }

    /// With the pointer unreadable and the marker sound, the boot is still
    /// counted: startup recovery reads the marker the config names. The
    /// pointer goes with the upgrade, when it's committed.
    #[tokio::test]
    async fn a_boot_whose_pointer_cannot_be_read_is_counted_from_the_marker() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        write_pointer_that_does_not_decode(&fixture);

        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0")).unwrap();
        assert_eq!(early, EarlyBoot::Uncounted);
        let manager = manager_running(&fixture, "0.2.0");
        let StartupAction::Continue {
            verify: Some(marker),
        } = manager.startup_action(&early).unwrap()
        else {
            panic!("the boot wasn't counted from the marker");
        };
        assert_eq!(marker.boot_attempts, 1);
        assert!(pointer_exists(&fixture));
        manager.commit(&marker).unwrap();
        assert!(!pointer_exists(&fixture), "commit left the pointer");
    }

    /// Make the fixture's upgrade directory read-only, so the marker in it
    /// can be read and not rewritten, as on a full disk. `false` if this
    /// user writes there anyway (root).
    fn make_the_marker_unwritable(fixture: &Fixture) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let directory = fixture.manager.marker_path.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o555)).unwrap();
        let unwritable = std::fs::write(directory.join("probe"), b"").is_err();
        if !unwritable {
            eprintln!("skipped: root writes into a directory of mode 555");
        }
        unwritable
    }

    fn make_the_marker_writable(fixture: &Fixture) {
        use std::os::unix::fs::PermissionsExt;
        let directory = fixture.manager.marker_path.parent().unwrap();
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The marker reads, and the boot it counts can't be saved (a full
    /// disk, here a read-only directory). A boot nobody counted can't be
    /// verified against its budget, and the marker names the version that
    /// ran before, so startup recovery goes back to it. A node with a full
    /// disk stays up on the version it had.
    #[tokio::test]
    async fn a_counted_boot_that_cannot_be_saved_reverts_to_the_previous_version() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let bytes = std::fs::read(&marker_path).unwrap();
        if !make_the_marker_unwritable(&fixture) {
            return;
        }

        // The early count can't save it either, and leaves the decision.
        let early = count_upgrade_boot(&fixture.binary_dir.join("bun"), &v("0.2.0"));
        assert!(early.is_err(), "{early:?}");
        let action = manager_running(&fixture, "0.2.0").startup_action(&EarlyBoot::Uncounted);
        make_the_marker_writable(&fixture);

        assert_eq!(action.unwrap(), StartupAction::ExecPrevious);
        assert_eq!(symlink_target(&fixture), "bun-v0.1.0");
        assert_eq!(std::fs::read(&marker_path).unwrap(), bytes);
        // The previous version then completes the revert from the marker.
        assert_eq!(
            fixture
                .manager
                .startup_action(&EarlyBoot::Uncounted)
                .unwrap(),
            StartupAction::Continue { verify: None }
        );
        assert_eq!(
            fixture.manager.reverted_upgrade_ids().await.unwrap(),
            vec!["up-early".to_string()]
        );
    }

    /// The same, with the previous binary gone from the store: the revert
    /// itself fails, and only then does Bun refuse to start.
    #[tokio::test]
    async fn a_counted_boot_that_cannot_be_saved_refuses_only_when_the_revert_fails() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        std::fs::remove_file(fixture.binary_dir.join("bun-v0.1.0")).unwrap();
        if !make_the_marker_unwritable(&fixture) {
            return;
        }

        let action = manager_running(&fixture, "0.2.0").startup_action(&EarlyBoot::Uncounted);
        make_the_marker_writable(&fixture);

        assert!(
            matches!(&action, Err(UpgradeError::UnknownVersion { version }) if *version == v("0.1.0")),
            "{action:?}"
        );
        assert_eq!(symlink_target(&fixture), "bun-v0.2.0");
        assert!(matches!(startup_step(action), StartupStep::Refuse { .. }));
    }

    /// `/v1/upgrade/status` for a marker nobody can read: not an upgrade
    /// in flight it can describe, and not "none" either. The answer names
    /// the file and the reason.
    #[tokio::test]
    async fn the_status_names_a_marker_it_cannot_read() {
        let fixture = fixture();
        assert_eq!(
            fixture.manager.status().await.unwrap().in_flight_unreadable,
            None
        );
        swap_without_exec(&fixture).await;
        let readable = fixture.manager.status().await.unwrap();
        assert!(readable.in_flight.is_some());
        assert_eq!(readable.in_flight_unreadable, None);
        assert!(
            serde_json::to_value(&readable).unwrap()["in_flight_unreadable"].is_null(),
            "the field is always in the answer"
        );

        write_marker_from_a_later_release(&fixture);
        let status = fixture.manager.status().await.unwrap();
        assert_eq!(status.in_flight, None);
        let unreadable = status
            .in_flight_unreadable
            .expect("the marker was forgotten");
        assert_eq!(
            unreadable.file,
            fixture.manager.marker_path.display().to_string()
        );
        assert!(
            unreadable
                .reason
                .starts_with("schema 2 (this Bun reads schema 1): unknown variant `Draining`"),
            "{}",
            unreadable.reason
        );
        assert_eq!(fixture.manager.status_blocking().in_flight, None);
        assert!(
            fixture
                .manager
                .status_blocking()
                .in_flight_unreadable
                .is_some()
        );
    }

    /// The refusal as `bun` prints it, whole.
    #[test]
    fn the_refusal_for_two_unreadable_records_reads_as_sentences() {
        let error = UpgradeError::UpgradeRecordUnreadable {
            marker: UpgradeError::InvalidMarker {
                path: PathBuf::from("/var/lib/reliaburger/upgrade/marker.json"),
                reason: "schema 2 (this Bun reads schema 1): unknown variant `Draining`".into(),
            }
            .to_string(),
            pointer: PathBuf::from("/usr/local/bin/.bun.upgrade-pending"),
            pointer_reason: "not JSON: expected value at line 1 column 1".into(),
        };
        let StartupStep::Refuse { message } = startup_step(Err(error)) else {
            panic!("not a refusal");
        };
        assert_eq!(
            message,
            "upgrade startup recovery failed: an upgrade is in flight on this node, and \
             neither of its two records can be read: invalid upgrade marker \
             /var/lib/reliaburger/upgrade/marker.json: schema 2 (this Bun reads schema 1): \
             unknown variant `Draining`; boot pointer /usr/local/bin/.bun.upgrade-pending: not \
             JSON: expected value at line 1 column 1. Bun won't start, because it can't check \
             the upgrade or tell which version to go back to. Nothing was changed. Point the \
             bun symlink at the version you want to run, move both files somewhere safe, and \
             start Bun again"
        );
    }

    // -- Setting an unreadable marker aside, on request (#3491) -------------

    /// The way out that needs no shell on the node. The previous binary
    /// runs, can't read the marker and refuses every upgrade by name. An
    /// admin's set-aside moves the marker to a dated name beside it, with
    /// its bytes as they were, and the next upgrade is prepared.
    #[tokio::test]
    async fn an_unreadable_marker_set_aside_keeps_its_bytes_and_lifts_the_refusal() {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let marker_path = fixture.manager.marker_path.clone();
        let bytes = write_marker_from_a_later_release(&fixture);
        fixture.manager.store().activate(&v("0.1.0")).unwrap();
        fixture
            .manager
            .startup_action(&EarlyBoot::Uncounted)
            .unwrap();
        // The same binary again, under a new id, as a resumed run sends.
        let next = directive_for(&fixture, b"new binary", "up-next");
        let refused = fixture
            .manager
            .prepare(&next, inventory(), MembershipAtStart::HadPeers)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().ends_with(
                "; this node takes no upgrade while that file is there; `relish upgrade \
                 set-aside --node NODE`, with this node's name, moves it aside"
            ),
            "{refused}"
        );

        let moved = fixture.manager.set_marker_aside().await.unwrap();

        assert_eq!(moved.file, marker_path.display().to_string());
        let moved_to = PathBuf::from(&moved.moved_to);
        assert_eq!(moved_to.parent(), marker_path.parent());
        let name = moved_to.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("marker.json.set-aside-2"), "{name}");
        assert!(
            moved
                .reason
                .starts_with("schema 2 (this Bun reads schema 1): unknown variant `Draining`"),
            "{}",
            moved.reason
        );
        assert_eq!(std::fs::read(&moved_to).unwrap(), bytes);
        assert!(!marker_path.exists());
        assert!(!fixture.manager.upgrade_in_flight());
        let status = fixture.manager.status().await.unwrap();
        assert_eq!(
            (status.in_flight, status.in_flight_unreadable),
            (None, None)
        );
        // No reader picks the file up again under its new name.
        assert_eq!(
            fixture
                .manager
                .startup_action(&EarlyBoot::Uncounted)
                .unwrap(),
            StartupAction::Continue { verify: None }
        );
        let prepared = fixture
            .manager
            .prepare(&next, inventory(), MembershipAtStart::HadPeers)
            .await
            .unwrap();
        assert!(prepared.is_some(), "the node still refuses an upgrade");
        assert_eq!(std::fs::read(&moved_to).unwrap(), bytes);
    }

    /// Only a marker Bun can't read is set aside. One it can read is the
    /// record of an upgrade being handled, and no marker is nothing to
    /// move: both are refused by name, and nothing changes on disk.
    #[tokio::test]
    async fn a_readable_marker_and_no_marker_are_not_set_aside() {
        let fixture = fixture();
        let marker_path = fixture.manager.marker_path.clone();
        let none = fixture.manager.set_marker_aside().await.unwrap_err();
        assert_eq!(
            none.to_string(),
            format!(
                "there is no upgrade marker at {}, so there is nothing to set aside",
                marker_path.display()
            )
        );

        swap_without_exec(&fixture).await;
        let bytes = std::fs::read(&marker_path).unwrap();
        let readable = fixture.manager.set_marker_aside().await.unwrap_err();
        assert_eq!(
            readable.to_string(),
            format!(
                "the upgrade marker {} can be read (upgrade up-early is in flight), so it \
                 stays where it is: only a marker Bun can't read is set aside",
                marker_path.display()
            )
        );
        assert_eq!(std::fs::read(&marker_path).unwrap(), bytes);
        let beside: Vec<String> = std::fs::read_dir(marker_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("set-aside"))
            .collect();
        assert!(beside.is_empty(), "{beside:?}");
    }

    /// A fixture whose upgrade crash-looped and was pointed back at 0.1.0:
    /// the previous binary is about to boot.
    async fn fixture_reverted() -> Fixture {
        let fixture = fixture();
        swap_without_exec(&fixture).await;
        let symlink = fixture.binary_dir.join("bun");
        while !matches!(
            count_upgrade_boot(&symlink, &v("0.2.0")).unwrap(),
            EarlyBoot::ExecPrevious { .. }
        ) {}
        fixture
    }
}
