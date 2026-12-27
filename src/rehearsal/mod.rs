//! Recovery rehearsals (#632): proof that an app's archives bring it back.
//!
//! A snapshot that uploads isn't yet a backup anyone has restored. A
//! rehearsal takes an app's archives from the object store (never its live
//! volume), restores them into a scratch copy of the app in a test lease's
//! `rbtest-*` namespace, starts the copy with no ingress and its egress
//! denied, runs the check the operator declared, releases the lease, and
//! records what happened: the archives' recovery point, how long the
//! restore, the start and the check took, the outcome, and whether the
//! scratch copy was confirmed gone.
//!
//! This module is the pure part: the scratch copy's spec
//! ([`scratch_copy`]), the record the council keeps ([`RehearsalRecord`],
//! [`Rehearsals`]) and the rules a record must keep, above all that a
//! rehearsal whose cleanup isn't confirmed never reads as passed. `relish
//! snapshot rehearse` runs one ([`crate::relish::rehearse`]); a node fills
//! the copy's volumes from the archives before it first starts it
//! ([`crate::config::app::RestoreFrom`]).
//!
//! The evidence is crash-consistent: an archive is a snapshot of a running
//! volume, so the check proves the app starts on what a power cut would
//! have left, not that a dump the app wrote itself is whole.

use std::collections::BTreeMap;

pub mod seed;

use serde::{Deserialize, Serialize};

use crate::config::app::{AppSpec, EgressSpec, RestoreFrom};
use crate::config::types::Replicas;
use crate::meat::types::AppId;

/// How many rehearsals the council keeps for each app, newest first.
pub const REHEARSALS_KEPT_PER_APP: usize = 5;

/// How many apps the council keeps rehearsals for. A new app's first
/// rehearsal past this is refused, so the record stays bounded.
pub const MAX_REHEARSED_APPS: usize = 4096;

/// The longest reason a record keeps, in bytes.
pub const REASON_BYTES_MAX: usize = 512;

/// The most arguments a validation command may have, and the longest one.
pub const MAX_COMMAND_ARGS: usize = 32;
const MAX_ARG_BYTES: usize = 1024;

/// The most archives one rehearsal restores (one per managed volume).
pub const MAX_ARCHIVES: usize = 64;

/// The most untested dependencies a record lists.
pub const MAX_UNTESTED: usize = 64;

/// The egress allowlist a scratch copy runs with: its own loopback, which
/// reaches nothing outside the copy. An allowlist always lets a workload
/// reach the node's DNS responder too, so the copy can still resolve
/// names; it can't connect anywhere they point.
pub const DENIED_EGRESS: &str = "127.0.0.1:9";

/// The rehearsal's own failure codes. A failure while the archive is read
/// carries the reader's code instead (`wrong_key`, `corrupted`,
/// `truncated`, `manifest_missing` and the rest of
/// [`crate::grill::archive::ArchiveError::code`]).
pub mod codes {
    /// The copy couldn't be placed on any node.
    pub const UNSCHEDULABLE: &str = "unschedulable";
    /// The copy's instance failed to start.
    pub const START_FAILED: &str = "start_failed";
    /// The copy wasn't running (and healthy) in time.
    pub const START_TIMEOUT: &str = "start_timeout";
    /// The validation command ran and exited non-zero.
    pub const VALIDATION_FAILED: &str = "validation_failed";
    /// The validation command couldn't be run at all.
    pub const VALIDATION_ERROR: &str = "validation_error";
    /// The operator interrupted the rehearsal.
    pub const CANCELLED: &str = "cancelled";
    /// The rehearsal passed its check, but its scratch copy wasn't
    /// confirmed gone, so it isn't reported as passed.
    pub const CLEANUP_UNCONFIRMED: &str = "cleanup_unconfirmed";
    /// Whatever ran the rehearsal stopped before it finished; its lease's
    /// cleanup removed the scratch copy.
    pub const ABANDONED: &str = "abandoned";
}

/// One rehearsal of one app, as the council keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RehearsalRecord {
    /// Random hex id, chosen by whoever runs the rehearsal.
    pub id: String,
    /// The rehearsed app's namespace.
    pub namespace: String,
    /// The rehearsed app's name.
    pub app: String,
    /// The test lease that owns the scratch copy.
    pub lease_id: String,
    /// The lease's namespace, where the copy runs.
    pub scratch_namespace: String,
    /// The node the copy ran on, once it was placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The token that ran it. The API sets this, not the caller.
    pub requested_by: String,
    /// When it started, Unix milliseconds.
    pub started_at_unix_ms: u64,
    /// When it ended, Unix milliseconds; `None` while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_unix_ms: Option<u64>,
    /// The object store it restored from.
    pub from: String,
    /// What it restored, one archive per volume.
    pub archives: Vec<RehearsedArchive>,
    /// The check it ran on the copy.
    pub validation: Validation,
    /// How it went.
    pub outcome: Outcome,
    /// How long each step took.
    #[serde(default)]
    pub timings: Timings,
    /// Whether the scratch copy is gone.
    pub cleanup: Cleanup,
    /// What the copy ran without, so the rehearsal didn't test it: a
    /// secret, the ingress route, egress.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untested: Vec<String>,
}

/// One archive a rehearsal restored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RehearsedArchive {
    /// The volume's mount path.
    pub volume: String,
    /// The manifest's key in the store.
    pub manifest: String,
    /// When its snapshot was taken, Unix milliseconds: the recovery point.
    pub taken_at_unix_ms: u64,
}

/// The check a rehearsal runs on its scratch copy once it's up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Validation {
    /// `--validate`: a command run inside the copy; exit status 0 passes.
    Command { command: Vec<String> },
    /// No command: the copy passes once it runs and its own health check
    /// (if it has one) passes.
    Health,
}

/// How a rehearsal went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    /// It's still running.
    Running,
    /// The copy started on the archives' data and passed its check, and
    /// the scratch copy is confirmed gone.
    Passed,
    /// It failed: `code` is the reader's or one of [`codes`].
    Failed { code: String, reason: String },
}

/// How long each step of a rehearsal took, in milliseconds, as whoever
/// ran it measured them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timings {
    /// From asking for the copy until its node had fetched, checked and
    /// unpacked the archives and began to start it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_ms: Option<u64>,
    /// From then until the copy ran and was healthy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<u64>,
    /// How long the check took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validate_ms: Option<u64>,
    /// How long the lease's cleanup took to confirm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_ms: Option<u64>,
}

/// Whether a rehearsal's scratch copy is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Cleanup {
    /// Not asked for yet, or asked for and not yet confirmed.
    Pending,
    /// The lease is gone: the cluster removed every resource it owned,
    /// the copy's volumes included, and said so.
    Confirmed,
    /// Asked for and not confirmed in time. The lease's own expiry still
    /// removes the copy.
    Unconfirmed { reason: String },
}

impl RehearsalRecord {
    /// The rehearsed app.
    pub fn app_id(&self) -> AppId {
        AppId::new(&self.app, &self.namespace)
    }

    /// The oldest archive's recovery point, Unix milliseconds: what a
    /// restore from these archives gets back to.
    pub fn recovery_point_unix_ms(&self) -> Option<u64> {
        self.archives
            .iter()
            .map(|archive| archive.taken_at_unix_ms)
            .min()
    }

    /// The record as a reader should see it, given the live leases: one
    /// still running whose lease has gone was abandoned (whatever ran it
    /// stopped), and its lease's cleanup removed the copy; one whose lease
    /// is being cleaned up was abandoned, its cleanup not yet confirmed.
    pub fn as_seen(
        &self,
        leases: &BTreeMap<String, crate::testkit::lease::TestLease>,
    ) -> RehearsalRecord {
        if self.outcome != Outcome::Running {
            return self.clone();
        }
        let mut seen = self.clone();
        match leases.get(&self.lease_id).map(|lease| &lease.state) {
            Some(crate::testkit::lease::TestLeaseState::Active) => return seen,
            Some(crate::testkit::lease::TestLeaseState::Cleaning { .. }) => {
                seen.cleanup = Cleanup::Pending;
            }
            None => seen.cleanup = Cleanup::Confirmed,
        }
        seen.outcome = Outcome::Failed {
            code: codes::ABANDONED.to_string(),
            reason: "whatever ran the rehearsal stopped before it finished; its test lease's \
                     cleanup removes the scratch copy"
                .to_string(),
        };
        seen
    }

    /// Why the council refuses this record, or `None` when it's well
    /// formed. Bounds every field a caller sets, and keeps the rule a
    /// rehearsal exists for: it never passes with its cleanup unconfirmed.
    pub fn refusal(&self) -> Option<String> {
        let hex = |id: &str| {
            (8..=64).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
        };
        if !hex(&self.id) {
            return Some("a rehearsal id is 8 to 64 hex digits".into());
        }
        if !crate::config::valid_workload_label(&self.app)
            || !crate::config::valid_workload_label(&self.namespace)
        {
            return Some(format!("{}/{} isn't an app name", self.namespace, self.app));
        }
        if crate::testkit::lease::valid_test_namespace(&self.namespace) {
            return Some("a rehearsal rehearses an app, not a test lease's copy".into());
        }
        if !crate::testkit::lease::valid_test_namespace(&self.scratch_namespace) {
            return Some(format!(
                "scratch namespace {} isn't a test lease's",
                self.scratch_namespace
            ));
        }
        if self.archives.is_empty() || self.archives.len() > MAX_ARCHIVES {
            return Some(format!("a rehearsal restores 1 to {MAX_ARCHIVES} archives"));
        }
        if let Validation::Command { command } = &self.validation
            && (command.is_empty()
                || command.len() > MAX_COMMAND_ARGS
                || command.iter().any(|arg| arg.len() > MAX_ARG_BYTES))
        {
            return Some(format!(
                "a validation command has 1 to {MAX_COMMAND_ARGS} arguments of at most \
                 {MAX_ARG_BYTES} bytes"
            ));
        }
        if self.untested.len() > MAX_UNTESTED {
            return Some(format!(
                "a rehearsal lists at most {MAX_UNTESTED} untested items"
            ));
        }
        let long = [
            self.from.as_str(),
            self.lease_id.as_str(),
            self.requested_by.as_str(),
            self.node.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .chain(self.archives.iter().map(|a| a.manifest.as_str()))
        .chain(self.archives.iter().map(|a| a.volume.as_str()))
        .chain(self.untested.iter().map(String::as_str))
        .chain(match &self.outcome {
            Outcome::Failed { code, reason } => vec![code.as_str(), reason.as_str()],
            _ => Vec::new(),
        })
        .chain(match &self.cleanup {
            Cleanup::Unconfirmed { reason } => vec![reason.as_str()],
            _ => Vec::new(),
        })
        .any(|text| text.len() > REASON_BYTES_MAX);
        if long {
            return Some(format!(
                "a rehearsal's text fields hold at most {REASON_BYTES_MAX} bytes each"
            ));
        }
        match (&self.outcome, &self.cleanup, self.finished_at_unix_ms) {
            (Outcome::Running, _, Some(_)) => Some("a running rehearsal hasn't finished".into()),
            (Outcome::Running, _, None) => None,
            (_, _, None) => Some("a finished rehearsal says when it finished".into()),
            (Outcome::Passed, Cleanup::Confirmed, Some(_)) => None,
            (Outcome::Passed, _, Some(_)) => {
                Some("a rehearsal whose scratch copy isn't confirmed gone hasn't passed".into())
            }
            (Outcome::Failed { .. }, _, Some(_)) => None,
        }
    }
}

/// Every app's last rehearsals, newest first, as the council keeps them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rehearsals {
    /// By app (`namespace/name`, as [`AppId`] displays), newest first, at
    /// most [`REHEARSALS_KEPT_PER_APP`] each. Keyed by text so the record
    /// serialises as a JSON object.
    pub by_app: BTreeMap<String, Vec<RehearsalRecord>>,
}

impl Rehearsals {
    /// Record `record`: a new rehearsal (which must start out running), or
    /// the end of one that is running. A finished rehearsal never changes,
    /// and the oldest of an app's rehearsals past the limit is forgotten.
    pub fn record(&mut self, record: RehearsalRecord) -> Result<(), String> {
        if let Some(reason) = record.refusal() {
            return Err(reason);
        }
        let app = record.app_id().to_string();
        if !self.by_app.contains_key(&app) && self.by_app.len() >= MAX_REHEARSED_APPS {
            return Err(format!(
                "the council keeps rehearsals for at most {MAX_REHEARSED_APPS} apps"
            ));
        }
        let kept = self.by_app.entry(app).or_default();
        match kept.iter_mut().find(|kept| kept.id == record.id) {
            Some(existing) => {
                if existing.outcome != Outcome::Running {
                    return Err(format!("rehearsal {} has already ended", record.id));
                }
                if existing.lease_id != record.lease_id
                    || existing.scratch_namespace != record.scratch_namespace
                    || existing.started_at_unix_ms != record.started_at_unix_ms
                {
                    return Err(format!(
                        "rehearsal {} was started with another lease",
                        record.id
                    ));
                }
                *existing = record;
            }
            None => {
                if record.outcome != Outcome::Running {
                    return Err("a rehearsal is recorded when it starts".into());
                }
                kept.insert(0, record);
                // Forget the oldest finished one first; a running one is
                // forgotten only when every kept one runs.
                while kept.len() > REHEARSALS_KEPT_PER_APP {
                    let oldest = kept
                        .iter()
                        .rposition(|kept| kept.outcome != Outcome::Running)
                        .unwrap_or(kept.len() - 1);
                    kept.remove(oldest);
                }
            }
        }
        Ok(())
    }

    /// The rehearsal `id` of `app`, if it's kept.
    pub fn get(&self, app: &AppId, id: &str) -> Option<&RehearsalRecord> {
        self.by_app
            .get(&app.to_string())?
            .iter()
            .find(|record| record.id == id)
    }

    /// `app`'s newest rehearsal, as a reader should see it.
    pub fn latest(
        &self,
        app: &AppId,
        leases: &BTreeMap<String, crate::testkit::lease::TestLease>,
    ) -> Option<RehearsalRecord> {
        self.by_app
            .get(&app.to_string())?
            .first()
            .map(|record| record.as_seen(leases))
    }

    /// Forget an app's rehearsals, when the app is deleted.
    pub fn forget(&mut self, app: &AppId) {
        self.by_app.remove(&app.to_string());
    }
}

impl Rehearsals {
    /// Whether a test lease's app may carry `restore_from` (#632): only
    /// the scratch copy of a rehearsal that runs under `lease_id`, filling
    /// its volumes from exactly the archives that rehearsal names. So a
    /// lease can't pull another namespace's archives into a copy without a
    /// rehearsal the API admitted for that namespace.
    pub fn admits_copy(&self, lease_id: &str, restore_from: &RestoreFrom) -> bool {
        let app = AppId::new(&restore_from.app, &restore_from.namespace).to_string();
        self.by_app.get(&app).is_some_and(|kept| {
            kept.iter().any(|record| {
                record.lease_id == lease_id
                    && record.outcome == Outcome::Running
                    && record.from == restore_from.from
                    && record.archives.len() == restore_from.archives.len()
                    && record.archives.iter().all(|rehearsed| {
                        restore_from.archives.iter().any(|archive| {
                            archive.volume == rehearsed.volume
                                && archive.manifest == rehearsed.manifest
                        })
                    })
            })
        })
    }
}

/// `POST /v1/rehearsals`: start a rehearsal of `namespace/app`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RehearsalStart {
    /// A fresh random hex id.
    pub id: String,
    pub app: String,
    pub namespace: String,
    /// The object store.
    pub from: String,
    /// One archive per managed volume, with its recovery point.
    pub archives: Vec<RehearsedArchive>,
    /// The check to run.
    pub validation: Validation,
    /// Keep the app's own egress instead of denying it.
    #[serde(default)]
    pub allow_egress: bool,
    /// How long the scratch copy's lease lives unless renewed.
    pub ttl_seconds: u64,
}

/// What `POST /v1/rehearsals` answers: the record, the lease that owns the
/// scratch copy, and the copy's spec, for the caller to apply under it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RehearsalStarted {
    pub record: RehearsalRecord,
    pub lease: crate::testkit::lease::TestLease,
    /// The copy's name in the lease's namespace (the app's own name).
    pub copy_name: String,
    pub copy: AppSpec,
}

/// `POST /v1/rehearsals/{id}/finish`: how a rehearsal ended. The council
/// decides the cleanup itself, from whether the lease is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RehearsalFinish {
    pub app: String,
    pub namespace: String,
    /// The node the copy ran on, if it was placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Passed or failed; never running.
    pub outcome: Outcome,
    #[serde(default)]
    pub timings: Timings,
    /// Why the caller couldn't confirm the cleanup, when it couldn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_note: Option<String>,
}

/// The finished record for `running`, given `finish`, the time, and
/// whether its lease is gone. The council's own view of the lease decides
/// the cleanup, whatever the caller says: a lease that still exists hasn't
/// been cleaned up, and a pass then becomes `cleanup_unconfirmed`.
pub fn finished_record(
    running: &RehearsalRecord,
    finish: RehearsalFinish,
    now_unix_ms: u64,
    lease_gone: bool,
) -> RehearsalRecord {
    let mut record = running.clone();
    record.finished_at_unix_ms = Some(now_unix_ms.max(running.started_at_unix_ms));
    record.node = finish.node;
    record.timings = finish.timings;
    record.cleanup = if lease_gone {
        Cleanup::Confirmed
    } else {
        Cleanup::Unconfirmed {
            reason: clip(&finish.cleanup_note.unwrap_or_else(|| {
                "its test lease still holds the scratch copy; the lease's expiry removes it"
                    .to_string()
            })),
        }
    };
    record.outcome = match finish.outcome {
        Outcome::Passed if !lease_gone => Outcome::Failed {
            code: codes::CLEANUP_UNCONFIRMED.to_string(),
            reason: "the copy passed its check, but its scratch copy wasn't confirmed gone"
                .to_string(),
        },
        Outcome::Running => Outcome::Failed {
            code: codes::CANCELLED.to_string(),
            reason: "the rehearsal ended without an outcome".to_string(),
        },
        Outcome::Failed { code, reason } => Outcome::Failed {
            code: clip(&code),
            reason: clip(&reason),
        },
        Outcome::Passed => Outcome::Passed,
    };
    record
}

/// Check a copy's `restore_from` by the rules a restore's source keeps
/// (`crate::moves::restore::check_source`): a `file://`, `s3://` or `gs://`
/// store with no user, password, query or fragment, so no credential is
/// ever stored in the council, and bounded keys and count.
pub fn check_restore_from(restore_from: &RestoreFrom) -> Result<(), String> {
    crate::moves::restore::check_source(&crate::moves::RestoreSource {
        from: restore_from.from.clone(),
        archives: restore_from
            .archives
            .iter()
            .map(|archive| crate::moves::RestoreArchive {
                volume: archive.volume.clone(),
                manifest: archive.manifest.clone(),
                size_bytes: None,
            })
            .collect(),
        failure: None,
        home_off: None,
        app_stopped: false,
    })
}

/// `text`, cut at a character boundary to [`REASON_BYTES_MAX`].
pub fn clip(text: &str) -> String {
    if text.len() <= REASON_BYTES_MAX {
        return text.to_string();
    }
    let mut end = REASON_BYTES_MAX - 3;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// The summary of an app's last rehearsal that `relish inspect` and
/// `relish wtf` read from the council's desired-apps answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastRehearsal {
    /// The rehearsal's id.
    pub id: String,
    /// When it started, Unix milliseconds.
    pub started_at_unix_ms: u64,
    /// When it ended, Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_unix_ms: Option<u64>,
    /// The recovery point it restored, Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_point_unix_ms: Option<u64>,
    /// How it went.
    pub outcome: Outcome,
    /// Whether its scratch copy is gone.
    pub cleanup: Cleanup,
}

impl From<&RehearsalRecord> for LastRehearsal {
    fn from(record: &RehearsalRecord) -> Self {
        Self {
            id: record.id.clone(),
            started_at_unix_ms: record.started_at_unix_ms,
            finished_at_unix_ms: record.finished_at_unix_ms,
            recovery_point_unix_ms: record.recovery_point_unix_ms(),
            outcome: record.outcome.clone(),
            cleanup: record.cleanup.clone(),
        }
    }
}

/// What `GET /v1/rehearsals` answers: every kept rehearsal the caller may
/// read, newest first, each as a reader should see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RehearsalListing {
    /// The rehearsals.
    pub rehearsals: Vec<RehearsalRecord>,
}

/// Whether the scratch copy may reach anything outside itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Egress {
    /// Denied ([`DENIED_EGRESS`]): the default. Needs a node that enforces
    /// egress allowlists (rootful runc with eBPF).
    Denied,
    /// The app's own allowlist, or none: `--allow-egress`, for a node that
    /// can't enforce one, or an app that must reach something to start.
    AsTheApp,
}

/// Why an app can't be rehearsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CopyRefusal {
    #[error("app {0} has no managed volume, so there's nothing to restore")]
    NoManagedVolume(AppId),
    #[error(
        "app {app} mounts host path {path}, which a scratch copy would share with the app; \
         a rehearsal never touches production data"
    )]
    HostPath { app: AppId, path: String },
    #[error("app {0} is a daemon set; a rehearsal restores one copy of one replica")]
    DaemonSet(AppId),
    #[error("no archive was chosen for volume {volume} of app {app}")]
    MissingArchive { app: AppId, volume: String },
}

/// The spec of `app`'s scratch copy, for the test lease namespace
/// `scratch_namespace`, and what it leaves untested.
///
/// The copy runs the app's image, command, config files, health check and
/// managed volumes (filled from `restore_from` before it first starts), as
/// one replica. It has no ingress route, takes no connections from other
/// namespaces, runs without the app's secrets (they belong to the app's
/// namespace, and the rehearsal uses its own credentials) and, with
/// [`Egress::Denied`], reaches nothing outside itself. Its service name is
/// the lease namespace's, never one in production's catalogue.
pub fn scratch_copy(
    app: &AppId,
    spec: &AppSpec,
    scratch_namespace: &str,
    restore_from: RestoreFrom,
    egress: Egress,
) -> Result<(AppSpec, Vec<String>), CopyRefusal> {
    if spec.replicas == Replicas::DaemonSet {
        return Err(CopyRefusal::DaemonSet(app.clone()));
    }
    if let Some(volume) = spec.volumes.iter().find(|volume| volume.source.is_some()) {
        return Err(CopyRefusal::HostPath {
            app: app.clone(),
            path: volume
                .source
                .as_deref()
                .map(|source| source.display().to_string())
                .unwrap_or_default(),
        });
    }
    let managed: Vec<String> = spec
        .volumes
        .iter()
        .map(|volume| volume.path.display().to_string())
        .collect();
    if managed.is_empty() {
        return Err(CopyRefusal::NoManagedVolume(app.clone()));
    }
    if let Some(volume) = managed.iter().find(|volume| {
        !restore_from
            .archives
            .iter()
            .any(|archive| &archive.volume == *volume)
    }) {
        return Err(CopyRefusal::MissingArchive {
            app: app.clone(),
            volume: volume.clone(),
        });
    }

    let mut untested = Vec::new();
    let mut copy = spec.clone();
    copy.namespace = Some(scratch_namespace.to_string());
    copy.replicas = Replicas::Fixed(1);
    copy.ordinals = None;
    copy.autoscale = None;
    copy.deploy = None;
    copy.owner = None;
    copy.restarted_at = None;
    if let Some(ingress) = copy.ingress.take() {
        untested.push(format!("the ingress route {}", ingress.host));
    }
    if copy
        .firewall
        .take()
        .is_some_and(|firewall| !firewall.allow_from.is_empty())
    {
        untested.push("connections from the apps its firewall allows".to_string());
    }
    let secret =
        |value: &crate::config::types::EnvValue| value.is_encrypted() || value.is_provider();
    for (name, _) in copy.env.iter().filter(|(_, value)| secret(value)) {
        untested.push(format!("the secret in {name}"));
    }
    copy.env.retain(|_, value| !secret(value));
    for init in &mut copy.init {
        for (name, _) in init.env.iter().filter(|(_, value)| secret(value)) {
            untested.push(format!("the secret in an init container's {name}"));
        }
        init.env.retain(|_, value| !secret(value));
    }
    for sidecar in &mut copy.sidecar {
        for (name, _) in sidecar.env.iter().filter(|(_, value)| secret(value)) {
            untested.push(format!("the secret in sidecar {}'s {name}", sidecar.name));
        }
        sidecar.env.retain(|_, value| !secret(value));
    }
    match egress {
        Egress::Denied => {
            untested.push("anything outside the cluster: the copy's egress was denied".to_string());
            copy.egress = Some(EgressSpec {
                allow: vec![DENIED_EGRESS.to_string()],
                allow_franchise: Vec::new(),
            });
        }
        Egress::AsTheApp => {}
    }
    untested
        .push("application consistency: the archives are crash-consistent snapshots".to_string());
    copy.restore_from = Some(restore_from);
    untested.truncate(MAX_UNTESTED);
    Ok((copy, untested))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::app::RestoreFromArchive;

    fn spec(toml: &str) -> AppSpec {
        let config = crate::config::Config::parse(toml).unwrap();
        config.app.into_values().next().unwrap()
    }

    fn db() -> AppSpec {
        spec(
            r#"
            [app.db]
            image = "postgres:17"
            port = 5432
            replicas = 1
            [app.db.env]
            PLAIN = "kept"
            [[app.db.volumes]]
            path = "/data"
            size = "1Gi"
            [app.db.ingress]
            host = "db.example.com"
            [app.db.firewall]
            allow_from = ["web"]
            [app.db.egress]
            allow = ["api.stripe.com:443"]
            "#,
        )
    }

    fn restore_from(volumes: &[&str]) -> RestoreFrom {
        RestoreFrom {
            from: "file:///store".into(),
            namespace: "default".into(),
            app: "db".into(),
            archives: volumes
                .iter()
                .map(|volume| RestoreFromArchive {
                    volume: volume.to_string(),
                    manifest: format!("default/db/n1{volume}/manifests/1.json"),
                })
                .collect(),
        }
    }

    fn app() -> AppId {
        AppId::new("db", "default")
    }

    /// #632: the scratch copy is one replica in the lease namespace, with
    /// no ingress, no firewall grants and egress denied, its volumes filled
    /// from the archives; what it can't test is listed.
    #[test]
    fn a_scratch_copy_is_isolated_and_says_what_it_leaves_untested() {
        let (copy, untested) = scratch_copy(
            &app(),
            &db(),
            "rbtest-0123456789abcdef",
            restore_from(&["/data"]),
            Egress::Denied,
        )
        .unwrap();
        assert_eq!(copy.namespace.as_deref(), Some("rbtest-0123456789abcdef"));
        assert_eq!(copy.replicas, Replicas::Fixed(1));
        assert!(copy.ingress.is_none());
        assert!(copy.firewall.is_none());
        assert_eq!(
            copy.egress.as_ref().unwrap().allow,
            vec![DENIED_EGRESS.to_string()]
        );
        assert_eq!(copy.restore_from, Some(restore_from(&["/data"])));
        assert_eq!(copy.image, db().image);
        assert_eq!(copy.volumes, db().volumes);
        assert!(untested.iter().any(|u| u.contains("db.example.com")));
        assert!(untested.iter().any(|u| u.contains("egress was denied")));
        assert!(untested.iter().any(|u| u.contains("crash-consistent")));
    }

    /// `--allow-egress` keeps the app's own allowlist.
    #[test]
    fn allowing_egress_keeps_the_apps_own_allowlist() {
        let (copy, untested) = scratch_copy(
            &app(),
            &db(),
            "rbtest-0123456789abcdef",
            restore_from(&["/data"]),
            Egress::AsTheApp,
        )
        .unwrap();
        assert_eq!(copy.egress, db().egress);
        assert!(!untested.iter().any(|u| u.contains("egress")));
    }

    /// #632's boundaries: the copy uses its own credentials, so the app's
    /// secrets stay behind, each named as untested.
    #[test]
    fn a_scratch_copy_runs_without_the_apps_secrets() {
        let mut spec = db();
        spec.env.insert(
            "PASSWORD".into(),
            crate::config::types::EnvValue::Encrypted("ENC[AGE:abc]".into()),
        );
        let (copy, untested) = scratch_copy(
            &app(),
            &spec,
            "rbtest-0123456789abcdef",
            restore_from(&["/data"]),
            Egress::Denied,
        )
        .unwrap();
        assert!(!copy.env.contains_key("PASSWORD"));
        assert!(copy.env.contains_key("PLAIN"));
        assert!(untested.iter().any(|u| u.contains("PASSWORD")));
    }

    /// An app with nothing to restore, a host path a copy would share, a
    /// daemon set, or a volume with no archive is refused by name.
    #[test]
    fn apps_a_rehearsal_cant_copy_are_refused_by_name() {
        let none = spec("[app.web]\nimage = \"nginx\"\n");
        assert!(matches!(
            scratch_copy(
                &app(),
                &none,
                "rbtest-a1",
                restore_from(&["/data"]),
                Egress::Denied
            ),
            Err(CopyRefusal::NoManagedVolume(_))
        ));
        let host = spec(
            "[app.db]\nimage = \"pg\"\n[[app.db.volumes]]\npath = \"/data\"\nsource = \"/srv/db\"\n",
        );
        assert!(matches!(
            scratch_copy(
                &app(),
                &host,
                "rbtest-a1",
                restore_from(&["/data"]),
                Egress::Denied
            ),
            Err(CopyRefusal::HostPath { .. })
        ));
        let mut daemon = db();
        daemon.replicas = Replicas::DaemonSet;
        assert!(matches!(
            scratch_copy(
                &app(),
                &daemon,
                "rbtest-a1",
                restore_from(&["/data"]),
                Egress::Denied
            ),
            Err(CopyRefusal::DaemonSet(_))
        ));
        assert!(matches!(
            scratch_copy(
                &app(),
                &db(),
                "rbtest-a1",
                restore_from(&["/logs"]),
                Egress::Denied
            ),
            Err(CopyRefusal::MissingArchive { .. })
        ));
    }

    pub(crate) fn running(id: &str) -> RehearsalRecord {
        RehearsalRecord {
            id: id.into(),
            namespace: "default".into(),
            app: "db".into(),
            lease_id: "lease-1".into(),
            scratch_namespace: "rbtest-0123456789abcdef".into(),
            node: None,
            requested_by: "ops".into(),
            started_at_unix_ms: 1_000,
            finished_at_unix_ms: None,
            from: "file:///store".into(),
            archives: vec![RehearsedArchive {
                volume: "/data".into(),
                manifest: "m1".into(),
                taken_at_unix_ms: 500,
            }],
            validation: Validation::Health,
            outcome: Outcome::Running,
            timings: Timings::default(),
            cleanup: Cleanup::Pending,
            untested: Vec::new(),
        }
    }

    fn finished(
        mut record: RehearsalRecord,
        outcome: Outcome,
        cleanup: Cleanup,
    ) -> RehearsalRecord {
        record.outcome = outcome;
        record.cleanup = cleanup;
        record.finished_at_unix_ms = Some(2_000);
        record
    }

    /// The rule #632 asks for: unconfirmed cleanup is never success.
    #[test]
    fn a_rehearsal_never_passes_with_its_cleanup_unconfirmed() {
        let mut kept = Rehearsals::default();
        kept.record(running("aaaaaaaa")).unwrap();
        for cleanup in [
            Cleanup::Pending,
            Cleanup::Unconfirmed {
                reason: "timed out".into(),
            },
        ] {
            let refused = kept
                .record(finished(running("aaaaaaaa"), Outcome::Passed, cleanup))
                .unwrap_err();
            assert!(refused.contains("isn't confirmed gone"), "{refused}");
        }
        kept.record(finished(
            running("aaaaaaaa"),
            Outcome::Passed,
            Cleanup::Confirmed,
        ))
        .unwrap();
        assert_eq!(
            kept.get(&app(), "aaaaaaaa").unwrap().outcome,
            Outcome::Passed
        );
    }

    /// A rehearsal starts running, ends once, and never changes after.
    #[test]
    fn a_rehearsal_is_recorded_running_then_ends_once() {
        let mut kept = Rehearsals::default();
        let failed = Outcome::Failed {
            code: "wrong_key".into(),
            reason: "sealed under another key".into(),
        };
        assert!(
            kept.record(finished(
                running("bbbbbbbb"),
                failed.clone(),
                Cleanup::Confirmed
            ))
            .is_err(),
            "an unknown rehearsal can't arrive finished"
        );
        kept.record(running("bbbbbbbb")).unwrap();
        let mut other_lease = running("bbbbbbbb");
        other_lease.lease_id = "lease-2".into();
        assert!(kept.record(other_lease).is_err());
        kept.record(finished(running("bbbbbbbb"), failed, Cleanup::Confirmed))
            .unwrap();
        let again = kept
            .record(finished(
                running("bbbbbbbb"),
                Outcome::Passed,
                Cleanup::Confirmed,
            ))
            .unwrap_err();
        assert!(again.contains("already ended"), "{again}");
    }

    /// Bounded: five per app, the oldest finished one forgotten first.
    #[test]
    fn the_council_keeps_an_apps_last_five_rehearsals() {
        let mut kept = Rehearsals::default();
        for n in 0..7u32 {
            let id = format!("{n:08x}");
            kept.record(running(&id)).unwrap();
            kept.record(finished(running(&id), Outcome::Passed, Cleanup::Confirmed))
                .unwrap();
        }
        let ids: Vec<_> = kept.by_app[&app().to_string()]
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(
            ids,
            ["00000006", "00000005", "00000004", "00000003", "00000002"]
        );
    }

    /// Malformed records are refused: a copy of a copy, a scratch
    /// namespace that isn't a lease's, an empty command, oversized text.
    #[test]
    fn malformed_rehearsals_are_refused() {
        let mut copy_of_copy = running("cccccccc");
        copy_of_copy.namespace = "rbtest-0123456789abcdef".into();
        assert!(copy_of_copy.refusal().is_some());
        let mut production = running("cccccccc");
        production.scratch_namespace = "default".into();
        assert!(production.refusal().is_some());
        let mut empty = running("cccccccc");
        empty.validation = Validation::Command {
            command: Vec::new(),
        };
        assert!(empty.refusal().is_some());
        let mut long = running("cccccccc");
        long.from = "x".repeat(REASON_BYTES_MAX + 1);
        assert!(long.refusal().is_some());
        let mut bad_id = running("not-hex!");
        bad_id.id = "not-hex!".into();
        assert!(bad_id.refusal().is_some());
        assert!(running("cccccccc").refusal().is_none());
    }

    /// #632: a crash of whatever ran the rehearsal leaves it running in
    /// the record; once its lease is gone, a reader sees it abandoned with
    /// its cleanup confirmed, and while the lease is cleaned up, pending.
    #[test]
    fn a_rehearsal_whose_lease_is_gone_reads_as_abandoned_and_cleaned_up() {
        let record = running("dddddddd");
        let lease = |state| {
            let mut lease = crate::testkit::lease::TestLease::new(
                "lease-1".into(),
                "owner".into(),
                "ops".into(),
                "rbtest-0123456789abcdef".into(),
                0,
                60_000,
            )
            .unwrap();
            lease.state = state;
            BTreeMap::from([("lease-1".to_string(), lease)])
        };
        let active = record.as_seen(&lease(crate::testkit::lease::TestLeaseState::Active));
        assert_eq!(active.outcome, Outcome::Running);
        let cleaning = record.as_seen(&lease(crate::testkit::lease::TestLeaseState::Cleaning {
            attempts: 1,
            last_error: None,
        }));
        assert!(
            matches!(&cleaning.outcome, Outcome::Failed { code, .. } if code == codes::ABANDONED)
        );
        assert_eq!(cleaning.cleanup, Cleanup::Pending);
        let gone = record.as_seen(&BTreeMap::new());
        assert!(matches!(&gone.outcome, Outcome::Failed { code, .. } if code == codes::ABANDONED));
        assert_eq!(gone.cleanup, Cleanup::Confirmed);
        assert!(gone.refusal().is_some(), "the view is never written back");
    }

    /// The recovery point is the oldest archive's, since that's how far
    /// back a restore of all of them goes.
    #[test]
    fn the_recovery_point_is_the_oldest_archives() {
        let mut record = running("eeeeeeee");
        record.archives.push(RehearsedArchive {
            volume: "/logs".into(),
            manifest: "m2".into(),
            taken_at_unix_ms: 300,
        });
        assert_eq!(record.recovery_point_unix_ms(), Some(300));
    }

    /// #632: only a running rehearsal's lease may fill a copy, and only
    /// from the archives it names.
    #[test]
    fn only_a_running_rehearsals_lease_may_fill_a_copy_from_its_archives() {
        let mut kept = Rehearsals::default();
        let mut record = running("ffffffff");
        record.archives[0].manifest = "default/db/n1/data/manifests/1.json".into();
        kept.record(record.clone()).unwrap();
        let mut wanted = restore_from(&["/data"]);
        wanted.archives[0].manifest = record.archives[0].manifest.clone();
        assert!(kept.admits_copy("lease-1", &wanted));
        assert!(!kept.admits_copy("lease-2", &wanted), "another lease");
        let mut other_app = wanted.clone();
        other_app.app = "billing".into();
        assert!(
            !kept.admits_copy("lease-1", &other_app),
            "another app's archives"
        );
        let mut other_archive = wanted.clone();
        other_archive.archives[0].manifest = "default/db/n1/data/manifests/2.json".into();
        assert!(!kept.admits_copy("lease-1", &other_archive));
        kept.record(finished(record, Outcome::Passed, Cleanup::Confirmed))
            .unwrap();
        assert!(
            !kept.admits_copy("lease-1", &wanted),
            "a finished rehearsal"
        );
    }

    fn finish(outcome: Outcome) -> RehearsalFinish {
        RehearsalFinish {
            app: "db".into(),
            namespace: "default".into(),
            node: Some("n2".into()),
            outcome,
            timings: Timings::default(),
            cleanup_note: None,
        }
    }

    /// The council, not the caller, says whether the copy is gone: a pass
    /// whose lease still exists is recorded as `cleanup_unconfirmed`.
    #[test]
    fn a_pass_whose_lease_still_exists_is_recorded_as_cleanup_unconfirmed() {
        let record = running("12345678");
        let gone = finished_record(&record, finish(Outcome::Passed), 5_000, true);
        assert_eq!(gone.outcome, Outcome::Passed);
        assert_eq!(gone.cleanup, Cleanup::Confirmed);
        assert!(gone.refusal().is_none());
        let kept = finished_record(&record, finish(Outcome::Passed), 5_000, false);
        assert!(matches!(
            &kept.outcome,
            Outcome::Failed { code, .. } if code == codes::CLEANUP_UNCONFIRMED
        ));
        assert!(matches!(kept.cleanup, Cleanup::Unconfirmed { .. }));
        assert!(kept.refusal().is_none());
    }
}
