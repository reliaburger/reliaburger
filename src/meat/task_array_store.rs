//! Every task array the cluster knows about, as the Raft state machine
//! holds them.
//!
//! [`TaskArrays`] is one field of the replicated `DesiredState`. It changes
//! only through [`TaskArrayWrite`]s, which the leader proposes and every
//! replica applies in log order with [`TaskArrays::apply`]. Standalone nodes
//! (no council) apply the same writes to an in-memory copy, so there's one
//! set of rules either way.
//!
//! The writes are few by design: one `Register` per submission, one `Tick`
//! per leader tick (carrying every array's finished chunks, new grants and
//! lost-node requeues since the last one), and a `Cancel` when someone
//! cancels. A million tasks cost a few hundred entries, not millions, and
//! sixty-four busy arrays still cost one entry a second.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::index_set::IndexRangeSet;
use super::task_array::{TaskArraySpec, TaskArraySpecError, validate_template};
use super::task_array_state::{ChunkResult, TaskArrayState};
use super::types::NodeId;
use crate::config::job::JobSpec;

/// How long a finished array stays readable (status, results, logs)
/// before the leader's retention write (or a later registration) prunes it.
pub const TERMINAL_RETENTION_SECS: u64 = 3600;

/// Most finished arrays kept across the cluster. Each can hold up to about
/// 160 KiB of failed-index ranges, so this bounds the snapshot too. When
/// more finish, the namespace keeping the most loses its oldest first, so a
/// busy namespace can't push out a quiet one's runs.
pub const MAX_TERMINAL_ARRAYS: usize = 24;

/// Most finished arrays one namespace keeps. A definition's outcome history
/// outlives this; the run's details (results, logs) don't.
pub const MAX_TERMINAL_PER_NAMESPACE: usize = 20;

/// Most runs active at once across the cluster. The leader syncs every node
/// for every running array once a second, and every active run sits in the
/// replicated state, so this bounds both. The state-size test
/// `control_state_stays_within_budget_at_the_global_cap` justifies the number.
pub const MAX_ACTIVE_ARRAYS: usize = 128;

/// Active-run slots only cron fires and deployment jobs may use. Arrays,
/// batches and manual runs stop at `MAX_ACTIVE_ARRAYS - RESERVED_TRIGGERED_RUNS`,
/// so bulk work can never lock out schedules and deployments.
pub const RESERVED_TRIGGERED_RUNS: usize = 32;

/// Most active arrays, batches and manual runs one namespace may hold, so one
/// tenant can't take every slot. Cron fires and deployment jobs don't count.
pub const MAX_ACTIVE_RUNS_PER_NAMESPACE: usize = 64;

/// Most progress writes one `Tick` entry may carry. A tick with every
/// active run, each with a sync, a quota note and a few lost nodes, fits;
/// the leader splits a larger one across entries.
pub const MAX_TICK_WRITES: usize = 1024;

/// Longest reason an [`TaskArrayWrite::Unrunnable`] write may record.
pub const MAX_UNRUNNABLE_REASON_BYTES: usize = 1024;

/// Most named jobs in one finite batch (`relish batch` with several jobs).
pub const MAX_FINITE_BATCH_JOBS: usize = 64;

/// Most resource profiles in one manifest (`relish batch submit`).
pub const MAX_MANIFEST_PROFILES: usize = 16;

/// Most arrays the store holds, active and finished, counting every profile
/// of every manifest. Admission refuses a run that would pass it.
pub const MAX_ARRAYS: usize = 2048;

/// Most manifests the store holds. Every active manifest holds at least one
/// active bulk run, and pruning keeps at most [`MAX_TERMINAL_ARRAYS`]
/// finished units, so this is what admission can really produce.
pub const MAX_MANIFESTS: usize =
    (MAX_ACTIVE_ARRAYS - RESERVED_TRIGGERED_RUNS) + MAX_TERMINAL_ARRAYS;

/// Most deployments (`relish apply` with jobs) unsettled at once.
pub const MAX_UNSETTLED_DEPLOYMENTS: usize = 64;

/// Most completed deployment receipts kept. Older ones are dropped, oldest
/// first, when a deployment begins or settles.
pub const MAX_COMPLETED_DEPLOYMENTS: usize = 20;

/// Most completed receipts the decoder accepts. Larger than what `apply`
/// keeps: before 0.3.4, `apply` trimmed receipts only when a deployment
/// began, so a store could hold up to this many. Such a store still opens,
/// and its next deployment trims it (#2365).
const MAX_DECODED_COMPLETED_DEPLOYMENTS: usize =
    MAX_COMPLETED_DEPLOYMENTS + MAX_UNSETTLED_DEPLOYMENTS;

/// Largest serialised config a deployment receipt may keep.
const MAX_DEPLOYMENT_CONFIG_BYTES: usize = 128 * 1024;

// How many whole-store copies admission made on this thread (#2445).
#[cfg(test)]
thread_local! {
    static PREVIEW_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One submitted array: what to run, and how far it has got.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskArrayRecord {
    /// The name given at submission (`relish run --batch NAME`).
    pub name: String,
    /// Namespace the array belongs to.
    pub namespace: String,
    /// The job every task runs, with `{index}` placeholders.
    pub template: JobSpec,
    /// Chunks, grants and counts.
    pub state: TaskArrayState,
    /// Timestamp of the accepted terminal transition, supplied by the leader.
    pub terminal_at_epoch_secs: Option<u64>,
    /// Why the leader is granting this run nothing more: its namespace quota
    /// is used up. Cleared once a grant fits again or the run finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_blocked: Option<crate::meat::quota::QuotaError>,
    /// Why the run failed without starting: every node refused it for
    /// good (see [`TaskArrayWrite::Unrunnable`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unrunnable: Option<String>,
}

/// One homogeneous resource profile in a mixed submission.
///
/// People write the count and policy flat beside the profile's name, so the
/// serialised form is [`CohortWire`]. Serde can't combine `flatten` with
/// `deny_unknown_fields`, and a flattened policy silently ignored typos such as
/// `max_attempt = 1`; spelling every field out lets the wire form refuse them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "CohortWire", into = "CohortWire")]
pub struct ManifestCohort {
    /// Profile name, unique within the manifest.
    pub name: String,
    /// Count and policy for this profile's array.
    pub spec: TaskArraySpec,
    /// What every task of this profile runs.
    pub template: JobSpec,
}

/// The flat, strict wire form of a [`ManifestCohort`]. Each field mirrors one
/// of [`TaskArraySpec`]'s, with the same defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CohortWire {
    name: String,
    #[serde(default = "default_cohort_count")]
    count: u32,
    #[serde(default = "default_cohort_chunk_size")]
    chunk_size: u32,
    #[serde(default = "default_cohort_max_attempts")]
    max_attempts: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_failed_indexes: Option<u32>,
    #[serde(default = "default_cohort_task_timeout_secs")]
    task_timeout_secs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    per_node_concurrency: Option<u32>,
    template: JobSpec,
}

fn default_cohort_count() -> u32 {
    TaskArraySpec::with_count(1).count
}
fn default_cohort_chunk_size() -> u32 {
    TaskArraySpec::with_count(1).chunk_size
}
fn default_cohort_max_attempts() -> u8 {
    TaskArraySpec::with_count(1).max_attempts
}
fn default_cohort_task_timeout_secs() -> u32 {
    TaskArraySpec::with_count(1).task_timeout_secs
}

impl From<CohortWire> for ManifestCohort {
    fn from(wire: CohortWire) -> Self {
        Self {
            name: wire.name,
            spec: TaskArraySpec {
                count: wire.count,
                chunk_size: wire.chunk_size,
                max_attempts: wire.max_attempts,
                max_failed_indexes: wire.max_failed_indexes,
                task_timeout_secs: wire.task_timeout_secs,
                per_node_concurrency: wire.per_node_concurrency,
            },
            template: wire.template,
        }
    }
}

impl From<ManifestCohort> for CohortWire {
    fn from(cohort: ManifestCohort) -> Self {
        // Destructure without `..` so a new policy field fails to compile
        // here until the wire form carries it too.
        let TaskArraySpec {
            count,
            chunk_size,
            max_attempts,
            max_failed_indexes,
            task_timeout_secs,
            per_node_concurrency,
        } = cohort.spec;
        Self {
            name: cohort.name,
            count,
            chunk_size,
            max_attempts,
            max_failed_indexes,
            task_timeout_secs,
            per_node_concurrency,
            template: cohort.template,
        }
    }
}
/// Durable mapping from a manifest's profile names to stable array identities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskManifest {
    pub name: String,
    pub namespace: String,
    pub cohorts: Vec<(String, u64)>,
    /// Finite named singleton group; authorise every child rather than a synthetic parent.
    pub common_jobs: bool,
    /// Idempotent finite-group request identity and complete input digest.
    pub request: Option<(String, String)>,
    pub submitted_at_epoch_secs: u64,
}

/// A change to the set of task arrays. Carried by one Raft entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum TaskArrayWrite {
    /// Atomically admit a bounded heterogeneous group of ordinary singletons.
    RegisterJobs {
        request_id: String,
        jobs: Vec<(String, JobSpec)>,
        /// The image each job declared, by job name, where admission bound
        /// or pinned it to another (#1322).
        declared_images: BTreeMap<String, String>,
        submitted_at_epoch_secs: u64,
    },
    /// Disable future occurrences and cancel all current runs in one transaction.
    StopDefinition {
        name: String,
        namespace: String,
        forget: bool,
        now_epoch_secs: u64,
    },
    /// Persist deployment ownership and admit only its prerequisite runs.
    DeployBegin {
        operation_id: String,
        config: Box<crate::config::Config>,
        /// The image each job in `config` declared, by job name, where
        /// admission bound or pinned it to another (#1322).
        declared_images: BTreeMap<String, String>,
        now_epoch_secs: u64,
    },
    /// App publication succeeded; admit ordinary jobs and register schedules.
    DeployCommitted {
        operation_id: String,
        now_epoch_secs: u64,
    },
    /// Cancel the intent before draining any running tasks.
    DeployCancel {
        operation_id: String,
        now_epoch_secs: u64,
    },
    /// Positively settled operations release workload ownership.
    DeployRelease { operation_id: String },
    /// Definition/run transaction using the same indexed execution state.
    Job(Box<super::job::JobWrite>),
    /// Persist the latest observed UTC minute independently of matching schedules.
    CronObserve { minute: i64 },
    /// Drop finished runs past retention. The leader writes this on a timer
    /// so an idle cluster still forgets them and workers delete their files.
    /// Both values come from the write, so every replica drops the same runs.
    Prune {
        now_epoch_secs: u64,
        retention_secs: u64,
    },
    /// Retain a conservative run's ownership when its outcome cannot be established.
    Unknown { batch_id: u64, node: NodeId },
    /// An operator acknowledged repeating an unknown owner's side effects.
    Replay {
        batch_id: u64,
        node: NodeId,
        grant_digest: String,
        now_epoch_secs: u64,
    },
    /// Atomically register every profile before any work is dispatched.
    RegisterManifest {
        name: String,
        namespace: String,
        /// The submission's `Idempotency-Key`: a retry with the same key and
        /// content returns the existing runs instead of admitting new ones.
        request_id: String,
        cohorts: Vec<ManifestCohort>,
        submitted_at_epoch_secs: u64,
    },
    /// Cancel every profile through one replicated operation.
    CancelManifest { batch_id: u64, now_epoch_secs: u64 },
    /// Submit a new array. The id comes from the cluster's batch counter,
    /// so array and ordinary batch ids never collide.
    Register {
        name: String,
        namespace: String,
        template: Box<JobSpec>,
        spec: TaskArraySpec,
        /// The submitter's clock; `apply` never reads its own.
        submitted_at_epoch_secs: u64,
    },
    /// Record finished chunks, then hand out new ones.
    Sync {
        now_epoch_secs: u64,
        batch_id: u64,
        /// Chunks nodes finished, each fenced by its grant attempt.
        results: Vec<(NodeId, ChunkResult)>,
        /// New grants, planned by the leader against the state with
        /// `results` applied.
        grants: Vec<(NodeId, IndexRangeSet)>,
    },
    /// Stop an array: nothing new starts, running chunks drain.
    Cancel { batch_id: u64, now_epoch_secs: u64 },
    /// A node went quiet: take its chunks back at the next attempt.
    Requeue {
        batch_id: u64,
        node: NodeId,
        now_epoch_secs: u64,
    },
    /// The leader held grants back for the namespace quota (`Some`), or no
    /// longer does (`None`).
    QuotaBlocked {
        batch_id: u64,
        reason: Option<crate::meat::quota::QuotaError>,
    },
    /// Every node the leader can reach refused the array for good (its
    /// allowlist, runtime or `mount_isolation`): fail it now, every queued
    /// task not run, instead of leaving it queued until someone notices.
    /// A run that has already stopped is left as it is.
    Unrunnable {
        batch_id: u64,
        reason: String,
        now_epoch_secs: u64,
    },
    /// One leader tick's progress for every array, in one entry: `Sync`,
    /// `Requeue`, `Unknown`, `Unrunnable` and `QuotaBlocked` writes, at most
    /// [`MAX_TICK_WRITES`]. Each applies on its own, so one refused array
    /// doesn't drop the others.
    Tick { writes: Vec<TaskArrayWrite> },
}

impl TaskArrayWrite {
    /// The array a progress write is about (`None` for every other kind).
    pub fn progress_batch_id(&self) -> Option<u64> {
        match self {
            Self::Sync { batch_id, .. }
            | Self::Requeue { batch_id, .. }
            | Self::Unknown { batch_id, .. }
            | Self::Unrunnable { batch_id, .. }
            | Self::QuotaBlocked { batch_id, .. } => Some(*batch_id),
            _ => None,
        }
    }

    /// Fill in the leader's clock where the write (or, for a `Tick`, each
    /// of its writes) left it at zero.
    pub fn stamp(&mut self, now: u64) {
        match self {
            Self::Sync { now_epoch_secs, .. }
            | Self::Cancel { now_epoch_secs, .. }
            | Self::Requeue { now_epoch_secs, .. }
            | Self::Unrunnable { now_epoch_secs, .. }
            | Self::Replay { now_epoch_secs, .. }
            | Self::CancelManifest { now_epoch_secs, .. }
                if *now_epoch_secs == 0 =>
            {
                *now_epoch_secs = now;
            }
            Self::Tick { writes } => {
                for write in writes {
                    write.stamp(now);
                }
            }
            _ => {}
        }
    }

    /// IDs required by an atomic registration; progress writes allocate none.
    pub fn registration_ids(&self) -> usize {
        match self {
            Self::Register { .. } | Self::Job(_) => 1,
            Self::RegisterManifest { cohorts, .. } => cohorts.len().saturating_add(1),
            _ => 0,
        }
    }
}

/// What an applied write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskArrayApplied {
    /// A definition was recorded or an occurrence deliberately skipped.
    JobRecorded,
    /// A new array exists under this id.
    Registered { batch_id: u64 },
    /// A run's quota-blocked reason changed.
    QuotaRecorded,
    /// A sync went through. Refused items are stale (a lost node's late
    /// report, a grant raced by a cancel) and are skipped, not fatal.
    Synced {
        results_applied: u32,
        results_refused: u32,
        grants_applied: u32,
        grants_refused: u32,
    },
    /// The array is stopping (or had already stopped).
    Cancelled,
    /// These chunks went back to the queue (or were written off, if the
    /// array had stopped).
    Requeued { chunks: IndexRangeSet },
    /// A tick applied; these of its writes were refused, by array.
    Ticked { refused: Vec<(u64, String)> },
}

/// Why a write was refused as a whole.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskArrayStoreError {
    #[error("invalid job transaction: {0}")]
    Job(String),
    #[error("invalid task manifest: {0}")]
    Manifest(String),
    #[error("task array {batch_id} not found")]
    UnknownArray { batch_id: u64 },
    #[error("invalid task array: {0}")]
    Invalid(TaskArraySpecError),
    #[error("a task array needs a name")]
    EmptyName,
    #[error(
        "{active} runs are already active; arrays, batches and manual runs may use {limit} \
         of the {MAX_ACTIVE_ARRAYS} slots, the rest are kept for cron fires and deployments"
    )]
    TooManyActive { active: usize, limit: usize },
    #[error(
        "namespace {namespace:?} already has {active} active runs; the limit is \
         {MAX_ACTIVE_RUNS_PER_NAMESPACE} per namespace"
    )]
    NamespaceFull { namespace: String, active: usize },
    #[error(
        "{held} runs and batch profiles are already held, running or finished; the limit \
         is {MAX_ARRAYS}. Wait for running batches to finish, or cancel them"
    )]
    TooManyArrays { held: usize },
}

crate::error_chain::cause_from!(TaskArrayStoreError::Invalid(TaskArraySpecError),);

/// What a job write would do, decided before anything changes.
enum JobAdmission {
    /// A cron minute already observed: nothing to do.
    Claimed,
    /// A retry of a retained run.
    Existing(u64),
    /// Only the catalogue changes (a definition, or a skipped occurrence),
    /// after a prune at `now`.
    Recorded {
        jobs: super::job::JobCatalog,
        now: u64,
    },
    /// A new run, after a prune at `now`.
    Register {
        jobs: super::job::JobCatalog,
        definition: Box<super::job::JobDefinition>,
        run: super::job::RunRecord,
        state: Box<TaskArrayState>,
        now: u64,
    },
}

/// Which share of the active-run slots a new run may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// Arrays, batches and manual runs: bounded per namespace, and kept out
    /// of the reserved headroom.
    Bulk,
    /// Cron fires and deployment jobs: may use every slot.
    Triggered,
}

impl Admission {
    fn of(trigger: Option<&super::job::RunTrigger>) -> Self {
        match trigger {
            Some(super::job::RunTrigger::Cron { .. } | super::job::RunTrigger::Hook { .. }) => {
                Self::Triggered
            }
            Some(super::job::RunTrigger::Manual { .. }) | None => Self::Bulk,
        }
    }
}

/// The replicated set of task arrays, keyed by batch id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ArraysWire", into = "ArraysWire")]
pub struct TaskArrays {
    jobs: super::job::JobCatalog,
    cron_observed_minute: Option<i64>,
    deployments: BTreeMap<String, super::job_deploy::DeploymentRecord>,
    arrays: BTreeMap<u64, TaskArrayRecord>,
    manifests: BTreeMap<u64, TaskManifest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArraysWire {
    jobs: super::job::JobCatalog,
    cron_observed_minute: Option<i64>,
    deployments: BTreeMap<String, super::job_deploy::DeploymentRecord>,
    arrays: BTreeMap<u64, TaskArrayRecord>,
    manifests: BTreeMap<u64, TaskManifest>,
}
impl From<TaskArrays> for ArraysWire {
    fn from(store: TaskArrays) -> Self {
        Self {
            jobs: store.jobs,
            cron_observed_minute: store.cron_observed_minute,
            deployments: store.deployments,
            arrays: store.arrays,
            manifests: store.manifests,
        }
    }
}
impl TryFrom<ArraysWire> for TaskArrays {
    type Error = String;
    fn try_from(wire: ArraysWire) -> Result<Self, String> {
        let store = Self {
            jobs: wire.jobs,
            cron_observed_minute: wire.cron_observed_minute,
            deployments: wire.deployments,
            arrays: wire.arrays,
            manifests: wire.manifests,
        };
        if store.cron_observed_minute.is_some_and(|minute| minute < 0)
            || store.active().count() > MAX_ACTIVE_ARRAYS
            || store.arrays.len() > MAX_ARRAYS
            || store.manifests.len() > MAX_MANIFESTS
            || store
                .deployments
                .values()
                .filter(|record| !record.completed)
                .count()
                > MAX_UNSETTLED_DEPLOYMENTS
            || store
                .deployments
                .values()
                .filter(|record| record.completed)
                .count()
                > MAX_DECODED_COMPLETED_DEPLOYMENTS
        {
            return Err("job state exceeds its capacity or clock bounds".into());
        }
        for (id, record) in &store.arrays {
            if *id == 0
                || !crate::config::valid_workload_label(&record.name)
                || !crate::config::valid_workload_label(&record.namespace)
            {
                return Err("invalid run identity".into());
            }
            validate_template(&record.template).map_err(|error| error.to_string())?;
            record.state.validate_snapshot()?;
            if record.state.status().is_terminal() != record.terminal_at_epoch_secs.is_some() {
                return Err("run has inconsistent terminal receipt".into());
            }
        }
        for (id, run) in store.jobs.runs() {
            if store
                .get(id)
                .is_none_or(|record| record.name != run.name || record.namespace != run.namespace)
            {
                return Err("run provenance has no matching execution state".into());
            }
        }
        let mut children = std::collections::BTreeSet::new();
        for (id, manifest) in &store.manifests {
            if *id == 0
                || store.arrays.contains_key(id)
                || manifest.cohorts.is_empty()
                || manifest.cohorts.len()
                    > if manifest.common_jobs {
                        MAX_FINITE_BATCH_JOBS
                    } else {
                        MAX_MANIFEST_PROFILES
                    }
            {
                return Err("invalid manifest identity or profile count".into());
            }
            let mut names = std::collections::BTreeSet::new();
            for (name, child) in &manifest.cohorts {
                if !names.insert(name)
                    || !children.insert(*child)
                    || store.get(*child).is_none()
                    || (manifest.common_jobs && store.jobs.run(*child).is_none())
                {
                    return Err("manifest has a missing or duplicate profile".into());
                }
            }
        }
        let mut owned = std::collections::BTreeSet::new();
        for (id, record) in &store.deployments {
            if id.len() != 32
                || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
                || serde_json::to_vec(&record.config)
                    .map_or(true, |bytes| bytes.len() > MAX_DEPLOYMENT_CONFIG_BYTES)
            {
                return Err("invalid deployment identity or size".into());
            }
            record
                .config
                .validate_intrinsic()
                .map_err(|error| error.to_string())?;
            let expected: std::collections::BTreeSet<_> = record
                .config
                .job
                .iter()
                .filter(|(_, spec)| !spec.run_before.is_empty())
                .map(|(name, _)| name)
                .collect();
            if record
                .hook_runs
                .keys()
                .collect::<std::collections::BTreeSet<_>>()
                != expected
            {
                return Err("deployment has missing or unexpected hooks".into());
            }
            let expected_jobs: std::collections::BTreeSet<_> = record
                .config
                .job
                .iter()
                .filter(|(_, spec)| spec.run_before.is_empty() && spec.schedule.is_none())
                .map(|(name, _)| name)
                .collect();
            if (record.apps_committed
                && record
                    .job_runs
                    .keys()
                    .collect::<std::collections::BTreeSet<_>>()
                    != expected_jobs)
                || (!record.apps_committed && !record.job_runs.is_empty())
            {
                return Err("deployment has inconsistent ordinary run identities".into());
            }
            if record.completed != record.outcome.is_some()
                || record.completed != record.finished_at.is_some()
            {
                return Err("deployment has inconsistent settlement receipt".into());
            }
            if record.completed {
                continue;
            }
            for (name, run_id) in record.hook_runs.iter().chain(&record.job_runs) {
                let spec = record
                    .config
                    .job
                    .get(name)
                    .ok_or("deployment references an unknown job")?;
                let run = store
                    .jobs
                    .run(*run_id)
                    .ok_or("pending deployment lost run provenance")?;
                if run.name != *name
                    || run.namespace != spec.namespace.as_deref().unwrap_or("default")
                    || run.trigger
                        != (super::job::RunTrigger::Hook {
                            operation_id: id.clone(),
                        })
                {
                    return Err("deployment run belongs to a different operation".into());
                }
            }
            if record.apps_committed
                && !record.hook_runs.values().all(|id| {
                    store.get(*id).is_some_and(|run| {
                        run.state.status() == super::task_array_state::TaskArrayStatus::Succeeded
                    })
                })
            {
                return Err("dependent apps have no accepted successful hook proof".into());
            }
            for (name, namespace) in
                record
                    .config
                    .app
                    .iter()
                    .map(|(name, spec)| (name, spec.namespace.as_deref().unwrap_or("default")))
                    .chain(
                        record.config.job.iter().map(|(name, spec)| {
                            (name, spec.namespace.as_deref().unwrap_or("default"))
                        }),
                    )
            {
                if record.blocks(name, namespace) && !owned.insert((namespace, name)) {
                    return Err("deployments have conflicting workload ownership".into());
                }
            }
        }
        Ok(store)
    }
}

/// One finished run, or one manifest with all its profiles, as pruning
/// sees it.
struct RetentionUnit<'a> {
    finished_at: u64,
    id: u64,
    parent: bool,
    namespace: &'a str,
}

/// Which finished units `prune` drops, given units sorted oldest first:
/// everything past the retention window (normally [`TERMINAL_RETENTION_SECS`]), then each namespace's
/// oldest beyond [`MAX_TERMINAL_PER_NAMESPACE`], then, while more than
/// [`MAX_TERMINAL_ARRAYS`] remain, the oldest of whichever namespace keeps
/// the most. Deterministic, so every replica drops the same units.
fn retention_evictions(
    terminal: &[RetentionUnit<'_>],
    now_epoch_secs: u64,
    retention_secs: u64,
) -> Vec<(u64, bool)> {
    let mut evicted = Vec::new();
    let mut kept: BTreeMap<&str, std::collections::VecDeque<(u64, bool)>> = BTreeMap::new();
    for unit in terminal {
        if now_epoch_secs.saturating_sub(unit.finished_at) > retention_secs {
            evicted.push((unit.id, unit.parent));
        } else {
            kept.entry(unit.namespace)
                .or_default()
                .push_back((unit.id, unit.parent));
        }
    }
    for units in kept.values_mut() {
        while units.len() > MAX_TERMINAL_PER_NAMESPACE {
            evicted.extend(units.pop_front());
        }
    }
    let mut total: usize = kept.values().map(|units| units.len()).sum();
    while total > MAX_TERMINAL_ARRAYS {
        // `max_by_key` keeps the last maximum it sees; walking backwards
        // makes a tie go to the first namespace by name on every replica.
        let Some(units) = kept.values_mut().rev().max_by_key(|units| units.len()) else {
            break;
        };
        evicted.extend(units.pop_front());
        total -= 1;
    }
    evicted
}

/// Digest of everything a manifest admits, so a retry can prove it names the
/// same work as the receipt it matches.
fn manifest_digest(write: &TaskArrayWrite) -> Result<String, TaskArrayStoreError> {
    use sha2::{Digest, Sha256};
    let TaskArrayWrite::RegisterManifest {
        name,
        namespace,
        cohorts,
        ..
    } = write
    else {
        return Err(TaskArrayStoreError::Manifest("not a manifest".into()));
    };
    let bytes = serde_json::to_vec(&(name, namespace, cohorts))
        .map_err(|error| TaskArrayStoreError::Manifest(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

impl TaskArrays {
    /// Apply one write. `allocate_id` is called only for a registration
    /// that will succeed, so a refused one doesn't burn an id.
    pub fn apply(
        &mut self,
        write: &TaskArrayWrite,
        mut allocate_id: impl FnMut() -> u64,
    ) -> Result<TaskArrayApplied, TaskArrayStoreError> {
        if let TaskArrayWrite::Register {
            name, namespace, ..
        }
        | TaskArrayWrite::RegisterManifest {
            name, namespace, ..
        } = write
            && self.deployment_owner(name, namespace).is_some()
        {
            return Err(TaskArrayStoreError::Job(
                "an unsettled deployment owns this workload".into(),
            ));
        }
        match write {
            TaskArrayWrite::RegisterJobs { .. }
            | TaskArrayWrite::DeployBegin { .. }
            | TaskArrayWrite::DeployCommitted { .. }
            | TaskArrayWrite::DeployCancel { .. }
            | TaskArrayWrite::DeployRelease { .. } => {
                // Preflight the complete transaction, including every definition and ID,
                // before touching the caller's allocation counter or publishing any state.
                self.registration_ids(write)?;
                let mut candidate = self.copy_for_preview();
                let result = candidate.apply_deployment(write, &mut allocate_id)?;
                *self = candidate;
                Ok(result)
            }
            TaskArrayWrite::StopDefinition {
                name,
                namespace,
                forget,
                now_epoch_secs,
            } => {
                self.jobs
                    .stop(namespace, name, *forget)
                    .map_err(TaskArrayStoreError::Job)?;
                let ids: Vec<_> = self
                    .jobs
                    .runs()
                    .filter(|(_, run)| run.name == *name && run.namespace == *namespace)
                    .map(|(id, _)| id)
                    .collect();
                for id in ids {
                    self.record_mut(id)?.state.cancel();
                    self.mark_terminal(id, *now_epoch_secs)?;
                }
                Ok(TaskArrayApplied::Cancelled)
            }
            TaskArrayWrite::CronObserve { minute } => {
                if *minute < 0 {
                    return Err(TaskArrayStoreError::Job(
                        "cron minute precedes the epoch".into(),
                    ));
                }
                self.cron_observed_minute = self.cron_observed_minute.max(Some(*minute));
                Ok(TaskArrayApplied::JobRecorded)
            }
            TaskArrayWrite::Prune {
                now_epoch_secs,
                retention_secs,
            } => {
                self.prune_within(*now_epoch_secs, *retention_secs);
                Ok(TaskArrayApplied::JobRecorded)
            }
            TaskArrayWrite::Job(write) => self.apply_job(write, allocate_id),
            TaskArrayWrite::Tick { writes } => {
                if writes.len() > MAX_TICK_WRITES
                    || writes
                        .iter()
                        .any(|write| write.progress_batch_id().is_none())
                {
                    return Err(TaskArrayStoreError::Job(format!(
                        "a tick carries at most {MAX_TICK_WRITES} progress writes"
                    )));
                }
                // Each progress write checks everything before it changes
                // anything, so a refused one leaves its array as it was.
                let mut refused = Vec::new();
                for write in writes {
                    // A function pointer, not a closure: a closure here would be a
                    // new type for every `allocate_id`, and `apply` would recurse
                    // through them for ever at compile time.
                    let no_ids: fn() -> u64 = || 0;
                    if let Err(error) = self.apply(write, no_ids) {
                        let batch_id = write.progress_batch_id().unwrap_or_default();
                        refused.push((batch_id, error.to_string()));
                    }
                }
                Ok(TaskArrayApplied::Ticked { refused })
            }
            TaskArrayWrite::RegisterManifest {
                name,
                namespace,
                request_id,
                cohorts,
                submitted_at_epoch_secs,
            } => {
                if let Some(batch_id) = self.manifest_replay(write)? {
                    return Ok(TaskArrayApplied::Registered { batch_id });
                }
                if !crate::config::valid_workload_label(name)
                    || !crate::config::valid_workload_label(namespace)
                    || cohorts.is_empty()
                    || cohorts.len() > MAX_MANIFEST_PROFILES
                {
                    return Err(TaskArrayStoreError::Manifest(format!(
                        "give DNS-label name/namespace and 1–{MAX_MANIFEST_PROFILES} resource profiles"
                    )));
                }
                let mut names = std::collections::BTreeSet::new();
                let mut total = 0u64;
                for cohort in cohorts {
                    if !crate::config::valid_workload_label(&cohort.name)
                        || !names.insert(&cohort.name)
                    {
                        return Err(TaskArrayStoreError::Manifest(
                            "profile names must be nonempty and unique".into(),
                        ));
                    }
                    cohort.spec.validate()?;
                    validate_template(&cohort.template)?;
                    total += u64::from(cohort.spec.count);
                }
                if total > u64::from(super::task_array::MAX_TASK_COUNT) {
                    return Err(TaskArrayStoreError::Manifest(
                        "manifest exceeds the task-count bound".into(),
                    ));
                }
                self.check_capacity(namespace, Admission::Bulk, cohorts.len())?;
                self.check_room(*submitted_at_epoch_secs, cohorts.len(), 1)?;
                self.prune(*submitted_at_epoch_secs);
                let batch_id = allocate_id();
                let mut identities = Vec::new();
                for cohort in cohorts {
                    let id = allocate_id();
                    let state = TaskArrayState::new(cohort.spec.clone(), *submitted_at_epoch_secs)?;
                    self.arrays.insert(
                        id,
                        TaskArrayRecord {
                            name: name.clone(),
                            namespace: namespace.clone(),
                            template: cohort.template.clone(),
                            state,
                            terminal_at_epoch_secs: None,
                            quota_blocked: None,
                            unrunnable: None,
                        },
                    );
                    identities.push((cohort.name.clone(), id));
                }
                self.manifests.insert(
                    batch_id,
                    TaskManifest {
                        name: name.clone(),
                        namespace: namespace.clone(),
                        cohorts: identities,
                        common_jobs: false,
                        request: Some((request_id.clone(), manifest_digest(write)?)),
                        submitted_at_epoch_secs: *submitted_at_epoch_secs,
                    },
                );
                Ok(TaskArrayApplied::Registered { batch_id })
            }
            TaskArrayWrite::CancelManifest {
                batch_id,
                now_epoch_secs,
            } => {
                let manifest = self
                    .manifests
                    .get(batch_id)
                    .ok_or(TaskArrayStoreError::UnknownArray {
                        batch_id: *batch_id,
                    })?
                    .clone();
                for (_, id) in manifest.cohorts {
                    self.record_mut(id)?.state.cancel();
                    self.mark_terminal(id, *now_epoch_secs)?;
                }
                Ok(TaskArrayApplied::Cancelled)
            }
            TaskArrayWrite::Register {
                name,
                namespace,
                template,
                spec,
                submitted_at_epoch_secs,
            } => {
                if !crate::config::valid_workload_label(name)
                    || !crate::config::valid_workload_label(namespace)
                {
                    return Err(TaskArrayStoreError::EmptyName);
                }
                validate_template(template)?;
                let state = TaskArrayState::new(spec.clone(), *submitted_at_epoch_secs)?;
                self.check_capacity(namespace, Admission::Bulk, 1)?;
                self.check_room(*submitted_at_epoch_secs, 1, 0)?;
                self.prune(*submitted_at_epoch_secs);
                let batch_id = allocate_id();
                self.arrays.insert(
                    batch_id,
                    TaskArrayRecord {
                        terminal_at_epoch_secs: None,
                        quota_blocked: None,
                        unrunnable: None,
                        name: name.clone(),
                        namespace: namespace.clone(),
                        template: (**template).clone(),
                        state,
                    },
                );
                Ok(TaskArrayApplied::Registered { batch_id })
            }
            TaskArrayWrite::Sync {
                now_epoch_secs,
                batch_id,
                results,
                grants,
            } => {
                let state = &mut self.record_mut(*batch_id)?.state;
                let mut applied = (0, 0, 0, 0);
                for (node, result) in results {
                    match state.complete(node, result) {
                        Ok(_) => applied.0 += 1,
                        Err(_) => applied.1 += 1,
                    }
                }
                for (node, chunks) in grants {
                    match state.grant(node, chunks) {
                        Ok(()) => applied.2 += 1,
                        Err(_) => applied.3 += 1,
                    }
                }
                self.mark_terminal(*batch_id, *now_epoch_secs)?;
                Ok(TaskArrayApplied::Synced {
                    results_applied: applied.0,
                    results_refused: applied.1,
                    grants_applied: applied.2,
                    grants_refused: applied.3,
                })
            }
            TaskArrayWrite::Cancel {
                batch_id,
                now_epoch_secs,
            } => {
                self.record_mut(*batch_id)?.state.cancel();
                self.mark_terminal(*batch_id, *now_epoch_secs)?;
                Ok(TaskArrayApplied::Cancelled)
            }
            TaskArrayWrite::Unrunnable {
                batch_id,
                reason,
                now_epoch_secs,
            } => {
                if reason.len() > MAX_UNRUNNABLE_REASON_BYTES {
                    return Err(TaskArrayStoreError::Job(format!(
                        "an unrunnable reason is at most {MAX_UNRUNNABLE_REASON_BYTES} bytes"
                    )));
                }
                let record = self.record_mut(*batch_id)?;
                if record.state.stop_reason().is_none() {
                    record.state.refuse_unrunnable();
                    record.unrunnable = Some(reason.clone());
                }
                self.mark_terminal(*batch_id, *now_epoch_secs)?;
                Ok(TaskArrayApplied::Cancelled)
            }
            TaskArrayWrite::Unknown { batch_id, node } => {
                if self
                    .get(*batch_id)
                    .ok_or(TaskArrayStoreError::UnknownArray {
                        batch_id: *batch_id,
                    })?
                    .state
                    .held_by(node)
                    .is_none()
                {
                    return Err(TaskArrayStoreError::Job(
                        "unknown observation does not name a held grant".into(),
                    ));
                }
                let run = self
                    .jobs
                    .run_mut(*batch_id)
                    .ok_or_else(|| TaskArrayStoreError::Job("unknown run".into()))?;
                if run.unknown_owners.len() >= 64 && !run.unknown_owners.contains(node) {
                    return Err(TaskArrayStoreError::Job(
                        "unknown owner limit reached".into(),
                    ));
                }
                run.unknown_owners.insert(node.clone());
                Ok(TaskArrayApplied::JobRecorded)
            }
            TaskArrayWrite::Replay {
                batch_id,
                node,
                grant_digest,
                now_epoch_secs,
            } => {
                let run = self
                    .jobs
                    .run(*batch_id)
                    .ok_or_else(|| TaskArrayStoreError::Job("unknown run".into()))?;
                if !run.unknown_owners.contains(node) {
                    return Err(TaskArrayStoreError::Job(
                        "owner has no unresolved execution".into(),
                    ));
                }
                if self.owner_fingerprint(*batch_id, node).as_deref() != Some(grant_digest.as_str())
                {
                    return Err(TaskArrayStoreError::Job(
                        "replay acknowledgement names stale grants".into(),
                    ));
                }
                let chunks = self.record_mut(*batch_id)?.state.requeue_node(node);
                if let Some(run) = self.jobs.run_mut(*batch_id) {
                    run.unknown_owners.remove(node);
                }
                self.mark_terminal(*batch_id, *now_epoch_secs)?;
                Ok(TaskArrayApplied::Requeued { chunks })
            }
            TaskArrayWrite::QuotaBlocked { batch_id, reason } => {
                let record = self.record_mut(*batch_id)?;
                record.quota_blocked = if record.state.status().is_terminal() {
                    None
                } else {
                    reason.clone()
                };
                Ok(TaskArrayApplied::QuotaRecorded)
            }
            TaskArrayWrite::Requeue {
                batch_id,
                node,
                now_epoch_secs,
            } => {
                if self
                    .jobs
                    .run(*batch_id)
                    .is_some_and(|run| !run.replay_unknown)
                {
                    return Err(TaskArrayStoreError::Job(
                        "unknown outcome requires acknowledged replay".into(),
                    ));
                }
                let chunks = self.record_mut(*batch_id)?.state.requeue_node(node);
                self.mark_terminal(*batch_id, *now_epoch_secs)?;
                Ok(TaskArrayApplied::Requeued { chunks })
            }
        }
    }

    /// The parent id a manifest retry already created, if its `request_id`
    /// names a retained receipt with the same content. The same key with
    /// different content is refused rather than merged or duplicated.
    fn manifest_replay(&self, write: &TaskArrayWrite) -> Result<Option<u64>, TaskArrayStoreError> {
        let TaskArrayWrite::RegisterManifest { request_id, .. } = write else {
            return Ok(None);
        };
        if request_id.is_empty()
            || request_id.len() > 128
            || request_id.chars().any(char::is_control)
        {
            return Err(TaskArrayStoreError::Manifest(
                "request identity must contain 1–128 bytes without control characters".into(),
            ));
        }
        let Some((batch_id, prior)) = self.manifests.iter().find(|(_, record)| {
            record
                .request
                .as_ref()
                .is_some_and(|(id, _)| id == request_id)
        }) else {
            return Ok(None);
        };
        let digest = manifest_digest(write)?;
        if prior
            .request
            .as_ref()
            .is_some_and(|(_, prior)| *prior == digest)
        {
            Ok(Some(*batch_id))
        } else {
            Err(TaskArrayStoreError::Manifest(
                "this Idempotency-Key already names different work".into(),
            ))
        }
    }

    /// IDs needed by this exact transaction; idempotent replays and skipped
    /// occurrences remain admissible even when the shared counter is exhausted.
    pub fn registration_ids(&self, write: &TaskArrayWrite) -> Result<usize, TaskArrayStoreError> {
        if self.manifest_replay(write)?.is_some() {
            return Ok(0);
        }
        if matches!(
            write,
            TaskArrayWrite::RegisterJobs { .. }
                | TaskArrayWrite::DeployBegin { .. }
                | TaskArrayWrite::DeployCommitted { .. }
                | TaskArrayWrite::DeployCancel { .. }
                | TaskArrayWrite::DeployRelease { .. }
        ) {
            let mut candidate = self.copy_for_preview();
            let mut next = 0u64;
            let mut count = 0;
            candidate.apply_deployment(write, &mut || {
                next += 1;
                while self.arrays.contains_key(&next) || self.manifests.contains_key(&next) {
                    next += 1;
                }
                count += 1;
                next
            })?;
            return Ok(count);
        }
        if let TaskArrayWrite::Job(write) = write {
            return Ok(match self.admit_job(write)? {
                JobAdmission::Register { .. } => 1,
                _ => 0,
            });
        }
        Ok(write.registration_ids())
    }

    /// Counter headroom for all stages known at deployment admission.
    pub fn planned_ids(&self, write: &TaskArrayWrite) -> Result<usize, TaskArrayStoreError> {
        let actual = self.registration_ids(write)?;
        if let TaskArrayWrite::DeployBegin {
            operation_id,
            config,
            ..
        } = write
            && !self.deployments.contains_key(operation_id)
        {
            return Ok(config
                .job
                .values()
                .filter(|spec| spec.schedule.is_none())
                .count()
                .max(actual));
        }
        Ok(actual)
    }

    /// Cluster/standalone schedule clock high-water mark.
    pub fn cron_observed_minute(&self) -> Option<i64> {
        self.cron_observed_minute
    }

    /// Fingerprint an owner's exact held chunk generations for replay acknowledgements.
    pub fn owner_fingerprint(&self, id: u64, node: &NodeId) -> Option<String> {
        use sha2::{Digest, Sha256};
        let record = self.get(id)?;
        let held = record.state.held_by(node)?;
        let generations: Vec<_> = held
            .iter()
            .map(|chunk| {
                (
                    chunk,
                    record.state.attempt_of(super::task_array::ChunkId(chunk)),
                )
            })
            .collect();
        let bytes = serde_json::to_vec(&(id, node, generations)).ok()?;
        Some(hex::encode(Sha256::digest(bytes)))
    }

    /// Reusable definitions and immutable provenance accompanying execution runs.
    pub fn jobs(&self) -> &super::job::JobCatalog {
        &self.jobs
    }

    /// A workload kind cannot reuse an identity while its job history remains visible.
    pub fn job_identity_reserved(&self, namespace: &str, name: &str) -> bool {
        self.jobs.definition(namespace, name).is_some()
            || self
                .jobs
                .runs()
                .any(|(_, run)| run.namespace == namespace && run.name == name)
    }

    /// Decide what a job write would do, without changing anything: every
    /// check `apply_job` makes, run against borrowed state and a copy of the
    /// job catalogue only (#2445).
    fn admit_job(&self, write: &super::job::JobWrite) -> Result<JobAdmission, TaskArrayStoreError> {
        use super::job::JobPlan;
        if let super::job::JobWrite::Fire { minute, .. } = write
            && self
                .cron_observed_minute
                .is_some_and(|observed| observed > *minute)
        {
            return Ok(JobAdmission::Claimed);
        }
        let active = self.active().map(|(id, _)| id).collect();
        let mut replay = self.jobs.clone();
        if let Ok(JobPlan::Existing(batch_id)) = replay.prepare(write, &active) {
            return Ok(JobAdmission::Existing(batch_id));
        }
        let now = match write {
            super::job::JobWrite::Put { now_epoch_secs, .. }
            | super::job::JobWrite::Fire { now_epoch_secs, .. } => *now_epoch_secs,
        };
        // The catalogue as a prune at `now` would leave it. Pruning drops
        // only finished runs, so the store's active runs, and so its
        // capacity, are the same before and after.
        let expired = self.expired(now, TERMINAL_RETENTION_SECS);
        let mut jobs = self.jobs.clone();
        self.prune_catalogue(&mut jobs, &expired);
        let plan = jobs
            .prepare(write, &active)
            .map_err(TaskArrayStoreError::Job)?;
        if !matches!(plan, JobPlan::Existing(_)) {
            let (name, namespace, operation) = match write {
                super::job::JobWrite::Put {
                    name,
                    namespace,
                    trigger,
                    ..
                } => (
                    name,
                    namespace,
                    match trigger {
                        Some(super::job::RunTrigger::Hook { operation_id }) => {
                            Some(operation_id.as_str())
                        }
                        _ => None,
                    },
                ),
                super::job::JobWrite::Fire {
                    name, namespace, ..
                } => (name, namespace, None),
            };
            if self
                .deployment_owner(name, namespace)
                .is_some_and(|owner| Some(owner) != operation)
            {
                return Err(TaskArrayStoreError::Job(
                    "a deployment owns this workload".into(),
                ));
            }
        }
        match plan {
            JobPlan::Existing(batch_id) => Ok(JobAdmission::Existing(batch_id)),
            JobPlan::Recorded => Ok(JobAdmission::Recorded { jobs, now }),
            JobPlan::Register {
                definition,
                run,
                now_epoch_secs,
            } => {
                let state = TaskArrayState::new(definition.tasks.clone(), now_epoch_secs)?;
                let admission = Admission::of(Some(&run.trigger));
                if let Err(full) = self
                    .check_capacity(&run.namespace, admission, 1)
                    .and_then(|()| self.check_room_after(&expired, 1, 0))
                {
                    let super::job::RunTrigger::Cron { minute } = run.trigger else {
                        return Err(full);
                    };
                    // A refused cron fire still claims its minute, so the
                    // leader doesn't retry it all minute and lose it silently.
                    jobs.record_skip(&run.namespace, &run.name, minute);
                    return Ok(JobAdmission::Recorded {
                        jobs,
                        now: now_epoch_secs,
                    });
                }
                Ok(JobAdmission::Register {
                    jobs,
                    definition,
                    run,
                    state: Box::new(state),
                    now: now_epoch_secs,
                })
            }
        }
    }

    fn apply_job(
        &mut self,
        write: &super::job::JobWrite,
        mut allocate_id: impl FnMut() -> u64,
    ) -> Result<TaskArrayApplied, TaskArrayStoreError> {
        // Every fallible check completes before pruning, allocating or publishing.
        match self.admit_job(write)? {
            JobAdmission::Claimed => Ok(TaskArrayApplied::JobRecorded),
            JobAdmission::Existing(batch_id) => Ok(TaskArrayApplied::Registered { batch_id }),
            JobAdmission::Recorded { jobs, now } => {
                self.prune(now);
                self.jobs = jobs;
                Ok(TaskArrayApplied::JobRecorded)
            }
            JobAdmission::Register {
                mut jobs,
                definition,
                run,
                state,
                now,
            } => {
                self.prune(now);
                let batch_id = allocate_id();
                self.arrays.insert(
                    batch_id,
                    TaskArrayRecord {
                        name: run.name.clone(),
                        namespace: run.namespace.clone(),
                        template: definition.template,
                        state: *state,
                        terminal_at_epoch_secs: None,
                        quota_blocked: None,
                        unrunnable: None,
                    },
                );
                jobs.record_run(batch_id, run);
                let retained = self.arrays.keys().copied().collect();
                jobs.retain_runs(&retained);
                self.jobs = jobs;
                Ok(TaskArrayApplied::Registered { batch_id })
            }
        }
    }

    fn mark_terminal(&mut self, id: u64, now: u64) -> Result<(), TaskArrayStoreError> {
        // Borrow the two fields separately: the record stays readable while
        // the run is changed, with no copy of the array's state.
        let Self { arrays, jobs, .. } = self;
        let record = arrays
            .get_mut(&id)
            .ok_or(TaskArrayStoreError::UnknownArray { batch_id: id })?;
        let mut outcome = None;
        if record.state.status().is_terminal() && record.terminal_at_epoch_secs.is_none() {
            let finished = now.max(record.state.submitted_at_epoch_secs);
            record.terminal_at_epoch_secs = Some(finished);
            record.quota_blocked = None;
            let summary = record.state.summary();
            outcome = Some((
                record.namespace.clone(),
                record.name.clone(),
                super::job::RunOutcome {
                    run: id,
                    started_at_epoch_secs: record.state.submitted_at_epoch_secs,
                    finished_at_epoch_secs: finished,
                    status: summary.status,
                    succeeded: summary.succeeded,
                    failed: summary.failed,
                    not_run: summary.not_run,
                    first_failed_index: record
                        .state
                        .failed_indices()
                        .ranges()
                        .next()
                        .map(|range| *range.start()),
                },
            ));
        }
        // Only runs a definition admitted carry history; a raw array or a
        // manifest profile has no definition to keep it on.
        if let Some((namespace, name, outcome)) = outcome
            && jobs.run(id).is_some()
        {
            jobs.record_outcome(&namespace, &name, outcome);
        }
        if let Some(run) = jobs.run_mut(id) {
            run.unknown_owners
                .retain(|node| record.state.held_by(node).is_some());
        }
        Ok(())
    }

    fn record_mut(&mut self, batch_id: u64) -> Result<&mut TaskArrayRecord, TaskArrayStoreError> {
        self.arrays
            .get_mut(&batch_id)
            .ok_or(TaskArrayStoreError::UnknownArray { batch_id })
    }

    /// Drop finished arrays past the retention window, then keep at most
    /// [`MAX_TERMINAL_ARRAYS`] of the rest (newest ids win). `now` comes
    /// from the write, so every replica prunes the same arrays.
    pub(crate) fn prune(&mut self, now_epoch_secs: u64) {
        self.prune_within(now_epoch_secs, TERMINAL_RETENTION_SECS);
    }

    /// Whether a retention write at `now_epoch_secs` would drop anything.
    /// The leader asks first, so an idle cluster writes nothing.
    pub fn has_expired(&self, now_epoch_secs: u64, retention_secs: u64) -> bool {
        !self.expired(now_epoch_secs, retention_secs).is_empty()
    }

    fn prune_within(&mut self, now_epoch_secs: u64, retention_secs: u64) {
        for (id, parent) in self.expired(now_epoch_secs, retention_secs) {
            if parent {
                if let Some(manifest) = self.manifests.remove(&id) {
                    for (_, child) in manifest.cohorts {
                        self.arrays.remove(&child);
                    }
                }
            } else {
                self.arrays.remove(&id);
            }
        }
        let retained = self.arrays.keys().copied().collect();
        let deployments = &self.deployments;
        Self::forget_pruned_runs(&mut self.jobs, &retained, deployments);
    }

    /// Bring `jobs` to what a prune dropping `expired` would leave, from this store's
    /// arrays, without pruning the store itself.
    fn prune_catalogue(&self, jobs: &mut super::job::JobCatalog, expired: &[(u64, bool)]) {
        let mut retained: std::collections::BTreeSet<u64> = self.arrays.keys().copied().collect();
        for &(id, parent) in expired {
            if !parent {
                retained.remove(&id);
            } else if let Some(manifest) = self.manifests.get(&id) {
                for (_, child) in &manifest.cohorts {
                    retained.remove(child);
                }
            }
        }
        Self::forget_pruned_runs(jobs, &retained, &self.deployments);
    }

    /// Drop run provenance for arrays no longer `retained`, then one-off
    /// definitions nothing references or deploys.
    fn forget_pruned_runs(
        jobs: &mut super::job::JobCatalog,
        retained: &std::collections::BTreeSet<u64>,
        deployments: &BTreeMap<String, super::job_deploy::DeploymentRecord>,
    ) {
        jobs.retain_runs(retained);
        jobs.expire_one_off(|namespace, name| {
            deployments
                .values()
                .any(|record| record.blocks(name, namespace))
        });
    }

    /// The namespace a manifest's finished runs count against. A finite
    /// batch is stored under `default` whatever its jobs' namespaces, so it
    /// counts against the namespace its jobs share; a batch spanning several
    /// stays under `default` (#2519).
    fn retention_namespace<'a>(&'a self, manifest: &'a TaskManifest) -> &'a str {
        if !manifest.common_jobs {
            return &manifest.namespace;
        }
        let mut namespaces = manifest
            .cohorts
            .iter()
            .filter_map(|(_, child)| self.arrays.get(child))
            .map(|record| record.namespace.as_str());
        match namespaces.next() {
            Some(first) if namespaces.all(|namespace| namespace == first) => first,
            _ => &manifest.namespace,
        }
    }

    /// The namespaces where runs that finished at or after `since_epoch_secs`
    /// may have been dropped already, so counting the finished runs the store
    /// keeps from then on gives a lower bound, not the total (#2643).
    ///
    /// Retention drops each namespace's oldest finished runs first, once it
    /// holds [`MAX_TERMINAL_PER_NAMESPACE`] or the cluster holds
    /// [`MAX_TERMINAL_ARRAYS`]. A namespace at either cap whose oldest kept
    /// run finished inside the window may have lost runs inside it too. One
    /// whose oldest kept run is older lost only older runs.
    pub fn namespaces_trimmed_since(
        &self,
        since_epoch_secs: u64,
    ) -> std::collections::BTreeSet<String> {
        let units = self.retention_units();
        let at_global_cap = units.len() >= MAX_TERMINAL_ARRAYS;
        // Oldest kept finish and count per namespace; `units` is sorted
        // oldest first, so the first one seen is the oldest.
        let mut namespaces: BTreeMap<&str, (u64, usize)> = BTreeMap::new();
        for unit in &units {
            namespaces
                .entry(unit.namespace)
                .or_insert((unit.finished_at, 0))
                .1 += 1;
        }
        namespaces
            .into_iter()
            .filter(|(_, (oldest, kept))| {
                *oldest >= since_epoch_secs
                    && (at_global_cap || *kept >= MAX_TERMINAL_PER_NAMESPACE)
            })
            .map(|(namespace, _)| namespace.to_string())
            .collect()
    }

    /// Finished retention units to drop, as `(id, is_manifest_parent)`.
    fn expired(&self, now_epoch_secs: u64, retention_secs: u64) -> Vec<(u64, bool)> {
        let terminal = self.retention_units();
        retention_evictions(&terminal, now_epoch_secs, retention_secs)
    }

    /// Every finished retention unit, oldest first: a run, or a manifest with
    /// all its profiles once the last one finishes. Runs a deployment still
    /// pins aren't units.
    fn retention_units(&self) -> Vec<RetentionUnit<'_>> {
        let pinned: std::collections::BTreeSet<_> = self
            .deployments
            .values()
            .filter(|record| !record.completed)
            .flat_map(|record| record.runs())
            .collect();
        let children: std::collections::BTreeSet<u64> = self
            .manifests
            .values()
            .flat_map(|m| m.cohorts.iter().map(|(_, id)| *id))
            .collect();
        // A parent and all its profiles are one retention unit. Its clock
        // starts when the last profile finishes, not at submission.
        let mut terminal: Vec<RetentionUnit<'_>> = self
            .manifests
            .iter()
            .filter_map(|(id, m)| {
                let completed: Option<Vec<u64>> = m
                    .cohorts
                    .iter()
                    .map(|(_, child)| self.arrays.get(child)?.terminal_at_epoch_secs)
                    .collect();
                completed.map(|times| RetentionUnit {
                    finished_at: times.into_iter().max().unwrap_or(0),
                    id: *id,
                    parent: true,
                    namespace: self.retention_namespace(m),
                })
            })
            .chain(self.arrays.iter().filter_map(|(id, r)| {
                if children.contains(id) || pinned.contains(id) {
                    return None;
                }
                r.terminal_at_epoch_secs.map(|time| RetentionUnit {
                    finished_at: time,
                    id: *id,
                    parent: false,
                    namespace: &r.namespace,
                })
            }))
            .collect();
        terminal.sort_unstable_by_key(|unit| (unit.finished_at, unit.id));
        terminal
    }

    /// Refuse a new run when its share of the active-run slots is full.
    /// Bulk work stops short of the reserved headroom and at its namespace's
    /// cap; cron fires and deployment jobs may use every slot.
    fn check_capacity(
        &self,
        namespace: &str,
        admission: Admission,
        adding: usize,
    ) -> Result<(), TaskArrayStoreError> {
        let mut active = 0;
        let mut namespace_bulk = 0;
        for (id, record) in self.active() {
            active += 1;
            let trigger = self.jobs.run(id).map(|run| &run.trigger);
            if record.namespace == namespace && Admission::of(trigger) == Admission::Bulk {
                namespace_bulk += 1;
            }
        }
        let limit = match admission {
            Admission::Bulk => MAX_ACTIVE_ARRAYS - RESERVED_TRIGGERED_RUNS,
            Admission::Triggered => MAX_ACTIVE_ARRAYS,
        };
        if active + adding > limit {
            return Err(TaskArrayStoreError::TooManyActive { active, limit });
        }
        if admission == Admission::Bulk && namespace_bulk + adding > MAX_ACTIVE_RUNS_PER_NAMESPACE {
            return Err(TaskArrayStoreError::NamespaceFull {
                namespace: namespace.to_string(),
                active: namespace_bulk,
            });
        }
        Ok(())
    }

    /// Refuse a registration that would leave more than [`MAX_ARRAYS`]
    /// arrays or [`MAX_MANIFESTS`] manifests once a prune at `now` has run.
    /// Every bound the decoder checks must be one `apply` keeps (#2365).
    fn check_room(
        &self,
        now_epoch_secs: u64,
        arrays: usize,
        manifests: usize,
    ) -> Result<(), TaskArrayStoreError> {
        let expired = self.expired(now_epoch_secs, TERMINAL_RETENTION_SECS);
        self.check_room_after(&expired, arrays, manifests)
    }

    /// [`Self::check_room`], given what a prune would drop.
    fn check_room_after(
        &self,
        expired: &[(u64, bool)],
        arrays: usize,
        manifests: usize,
    ) -> Result<(), TaskArrayStoreError> {
        let (mut kept_arrays, mut kept_manifests) = (self.arrays.len(), self.manifests.len());
        for &(id, parent) in expired {
            if parent {
                kept_manifests -= 1;
                kept_arrays -= self.manifests.get(&id).map_or(0, |m| m.cohorts.len());
            } else {
                kept_arrays -= 1;
            }
        }
        if kept_arrays + arrays > MAX_ARRAYS {
            return Err(TaskArrayStoreError::TooManyArrays { held: kept_arrays });
        }
        if kept_manifests + manifests > MAX_MANIFESTS {
            return Err(TaskArrayStoreError::Manifest(format!(
                "{kept_manifests} batches are already held; the limit is {MAX_MANIFESTS}"
            )));
        }
        Ok(())
    }

    /// A whole copy of the store, for admission to try a write on before
    /// publishing it. The store can hold megabytes, and this runs inside a
    /// Raft apply on every replica, so tests count the copies (#2445).
    fn copy_for_preview(&self) -> Self {
        #[cfg(test)]
        PREVIEW_COPIES.with(|copies| copies.set(copies.get() + 1));
        self.clone()
    }

    /// Keep only the newest `keep` completed deployment receipts.
    fn trim_completed_deployments(&mut self, keep: usize) {
        let mut completed: Vec<_> = self
            .deployments
            .iter()
            .filter(|(_, record)| record.completed)
            .map(|(id, record)| (record.submitted_at_epoch_secs, id.clone()))
            .collect();
        completed.sort();
        for (_, id) in completed.iter().take(completed.len().saturating_sub(keep)) {
            self.deployments.remove(id);
        }
    }

    /// Active deployment intent, excluding bounded terminal receipts.
    pub fn deployment(&self, operation_id: &str) -> Option<&super::job_deploy::DeploymentRecord> {
        self.deployments
            .get(operation_id)
            .filter(|record| !record.completed)
    }
    /// Active and recent terminal deployment receipts.
    pub fn deployments(
        &self,
    ) -> impl Iterator<Item = (&str, &super::job_deploy::DeploymentRecord)> {
        self.deployments
            .iter()
            .map(|(id, record)| (id.as_str(), record))
    }
    /// The operation identity for an apply of `config` that carries no
    /// `Idempotency-Key` (#2637).
    ///
    /// A retried apply must name the deployment it retries, so it admits
    /// nothing twice. The identity starts as a hash of the content. When a
    /// retained deployment has the same content, the newest one's identity
    /// is the answer, unless a later deployment of one of its apps or jobs
    /// made it stale: then this apply is a new deployment (A, B, then A
    /// again runs A again), named by a hash of the stale one's identity, so
    /// a retry of it finds it.
    pub fn deployment_identity(
        &self,
        config: &crate::config::Config,
        declared_images: &BTreeMap<String, String>,
    ) -> Result<String, serde_json::Error> {
        use sha2::{Digest, Sha256};
        let digest = |bytes: &[u8]| hex::encode(Sha256::digest(bytes))[..32].to_string();
        let Some((id, latest)) = self
            .deployments
            .iter()
            .filter(|(_, record)| {
                *record.config == *config && record.declared_images == *declared_images
            })
            .max_by_key(|(_, record)| record.sequence)
        else {
            return Ok(digest(&serde_json::to_vec(&(config, declared_images))?));
        };
        let stale = self
            .deployments
            .values()
            .any(|other| other.sequence > latest.sequence && other.shares_workload(latest));
        Ok(if stale {
            digest(id.as_bytes())
        } else {
            id.clone()
        })
    }
    /// Durable workload ownership, shared by apply, cron and direct run admission.
    pub fn deployment_owner(&self, name: &str, namespace: &str) -> Option<&str> {
        self.deployments()
            .find_map(|(id, record)| record.blocks(name, namespace).then_some(id))
    }
    fn apply_deployment(
        &mut self,
        write: &TaskArrayWrite,
        allocate: &mut impl FnMut() -> u64,
    ) -> Result<TaskArrayApplied, TaskArrayStoreError> {
        use super::{
            job::{JobDefinition, JobWrite, RunTrigger},
            job_deploy::DeploymentRecord,
            task_array_state::TaskArrayStatus,
        };
        let refuse = |reason: &str| TaskArrayStoreError::Job(reason.into());
        match write {
            TaskArrayWrite::RegisterJobs {
                request_id,
                jobs,
                declared_images,
                submitted_at_epoch_secs,
            } => {
                use sha2::{Digest, Sha256};
                if request_id.is_empty()
                    || request_id.len() > 128
                    || request_id.chars().any(char::is_control)
                    || jobs.is_empty()
                    || jobs.len() > MAX_FINITE_BATCH_JOBS
                {
                    return Err(refuse(
                        "finite batches require a request identity and 1–64 named jobs; use resource profiles for larger submissions",
                    ));
                }
                let mut jobs = jobs.clone();
                jobs.sort_by(|a, b| a.0.cmp(&b.0));
                let mut names = std::collections::BTreeSet::new();
                for (name, spec) in &mut jobs {
                    if !crate::config::valid_workload_label(name)
                        || !names.insert(name.clone())
                        || spec.schedule.is_some()
                        || !spec.run_before.is_empty()
                    {
                        return Err(refuse(
                            "finite batch jobs need distinct DNS-label names and no trigger fields",
                        ));
                    }
                    let namespace = spec.namespace.clone().unwrap_or_else(|| "default".into());
                    if !crate::config::valid_workload_label(&namespace) {
                        return Err(refuse("invalid finite job namespace"));
                    }
                    spec.namespace = Some(namespace);
                    JobDefinition::from_spec(spec.clone())
                        .validate()
                        .map_err(TaskArrayStoreError::Job)?;
                }
                if declared_images.keys().any(|name| !names.contains(name)) {
                    return Err(refuse("a declared image names a job outside the batch"));
                }
                let bytes = serde_json::to_vec(&(&jobs, declared_images))
                    .map_err(|error| TaskArrayStoreError::Job(error.to_string()))?;
                let digest = hex::encode(Sha256::digest(bytes));
                if let Some((id, prior)) = self.manifests.iter().find(|(_, record)| {
                    record
                        .request
                        .as_ref()
                        .is_some_and(|(id, _)| id == request_id)
                }) {
                    return if prior
                        .request
                        .as_ref()
                        .is_some_and(|(_, prior)| prior == &digest)
                    {
                        Ok(TaskArrayApplied::Registered { batch_id: *id })
                    } else {
                        Err(refuse("batch request already names different work"))
                    };
                }
                self.check_room(*submitted_at_epoch_secs, 0, 1)?;
                let mut cohorts = Vec::new();
                for (name, spec) in jobs {
                    let namespace = spec.namespace.clone().unwrap_or_else(|| "default".into());
                    let mut definition = JobDefinition::from_spec(spec);
                    definition.declared_image = declared_images.get(&name).cloned();
                    let result = self.apply_job(
                        &JobWrite::Put {
                            name: name.clone(),
                            namespace,
                            definition: Box::new(definition),
                            trigger: Some(RunTrigger::Manual {
                                request_id: request_id.clone(),
                            }),
                            now_epoch_secs: *submitted_at_epoch_secs,
                        },
                        &mut *allocate,
                    )?;
                    let TaskArrayApplied::Registered { batch_id } = result else {
                        return Err(refuse("finite job produced no run"));
                    };
                    cohorts.push((name, batch_id));
                }
                let batch_id = allocate();
                self.manifests.insert(
                    batch_id,
                    TaskManifest {
                        name: format!(
                            "jobs-{}",
                            &hex::encode(Sha256::digest(request_id.as_bytes()))[..32]
                        ),
                        namespace: "default".into(),
                        cohorts,
                        common_jobs: true,
                        request: Some((request_id.clone(), digest)),
                        submitted_at_epoch_secs: *submitted_at_epoch_secs,
                    },
                );
                Ok(TaskArrayApplied::Registered { batch_id })
            }
            TaskArrayWrite::DeployBegin {
                operation_id,
                config,
                declared_images,
                now_epoch_secs,
            } => {
                if operation_id.len() != 32
                    || !operation_id.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err(refuse(
                        "deployment identity must be 32 hexadecimal characters",
                    ));
                }
                config
                    .validate_intrinsic()
                    .map_err(|error| TaskArrayStoreError::Job(error.to_string()))?;
                if serde_json::to_vec(config)
                    .map_or(true, |bytes| bytes.len() > MAX_DEPLOYMENT_CONFIG_BYTES)
                {
                    return Err(refuse("deployment exceeds 128 KiB"));
                }
                if declared_images
                    .keys()
                    .any(|name| !config.job.contains_key(name))
                {
                    return Err(refuse(
                        "a declared image names a job outside the deployment",
                    ));
                }
                if let Some(prior) = self.deployments.get(operation_id) {
                    return if prior.config == *config && prior.declared_images == *declared_images {
                        Ok(TaskArrayApplied::JobRecorded)
                    } else {
                        Err(refuse("deployment identity already names different work"))
                    };
                }
                if self
                    .deployments
                    .values()
                    .filter(|record| !record.completed)
                    .count()
                    >= MAX_UNSETTLED_DEPLOYMENTS
                {
                    return Err(TaskArrayStoreError::Job(format!(
                        "{MAX_UNSETTLED_DEPLOYMENTS} deployments are already unsettled"
                    )));
                }
                for (name, namespace) in
                    config
                        .app
                        .iter()
                        .map(|(name, spec)| (name, spec.namespace.as_deref().unwrap_or("default")))
                        .chain(config.job.iter().map(|(name, spec)| {
                            (name, spec.namespace.as_deref().unwrap_or("default"))
                        }))
                {
                    if self.deployment_owner(name, namespace).is_some() {
                        return Err(refuse("another deployment still owns this workload"));
                    }
                }
                if config.app.iter().any(|(name, spec)| {
                    self.job_identity_reserved(spec.namespace.as_deref().unwrap_or("default"), name)
                }) {
                    return Err(refuse(
                        "app identity belongs to a job definition or retained run",
                    ));
                }
                let mut prospective = self.copy_for_preview();
                let mut preview_id = 0u64;
                for (name, spec) in &config.job {
                    let namespace = spec.namespace.clone().unwrap_or_else(|| "default".into());
                    let mut definition = JobDefinition::from_spec(spec.clone());
                    definition.template.namespace = Some(namespace.clone());
                    definition.declared_image = declared_images.get(name).cloned();
                    let trigger = definition.cron.is_none().then(|| RunTrigger::Hook {
                        operation_id: operation_id.clone(),
                    });
                    prospective.apply_job(
                        &JobWrite::Put {
                            name: name.clone(),
                            namespace,
                            definition: Box::new(definition),
                            trigger,
                            now_epoch_secs: *now_epoch_secs,
                        },
                        || {
                            preview_id += 1;
                            while self.arrays.contains_key(&preview_id)
                                || self.manifests.contains_key(&preview_id)
                            {
                                preview_id += 1;
                            }
                            preview_id
                        },
                    )?;
                }
                // Leave room for this one's receipt once it settles.
                self.trim_completed_deployments(MAX_COMPLETED_DEPLOYMENTS - 1);
                let sequence = self
                    .deployments
                    .values()
                    .map(|record| record.sequence)
                    .max()
                    .map_or(1, |latest| latest + 1);
                let mut record = DeploymentRecord {
                    config: config.clone(),
                    declared_images: declared_images.clone(),
                    hook_runs: BTreeMap::new(),
                    job_runs: BTreeMap::new(),
                    apps_committed: false,
                    cancelled_at: None,
                    completed: false,
                    outcome: None,
                    finished_at: None,
                    submitted_at_epoch_secs: *now_epoch_secs,
                    sequence,
                };
                // Ownership is recorded before prune can discard an earlier hook result.
                self.deployments
                    .insert(operation_id.clone(), record.clone());
                for (name, spec) in &config.job {
                    if spec.run_before.is_empty() {
                        continue;
                    }
                    let namespace = spec.namespace.clone().unwrap_or_else(|| "default".into());
                    let mut definition = JobDefinition::from_spec(spec.clone());
                    definition.template.namespace = Some(namespace.clone());
                    definition.declared_image = declared_images.get(name).cloned();
                    let result = self.apply_job(
                        &JobWrite::Put {
                            name: name.clone(),
                            namespace,
                            definition: Box::new(definition),
                            trigger: Some(RunTrigger::Hook {
                                operation_id: operation_id.clone(),
                            }),
                            now_epoch_secs: *now_epoch_secs,
                        },
                        &mut *allocate,
                    )?;
                    let TaskArrayApplied::Registered { batch_id } = result else {
                        return Err(refuse("hook admission produced no run"));
                    };
                    record.hook_runs.insert(name.clone(), batch_id);
                    self.deployments
                        .insert(operation_id.clone(), record.clone());
                }
                Ok(TaskArrayApplied::JobRecorded)
            }
            TaskArrayWrite::DeployCommitted {
                operation_id,
                now_epoch_secs,
            } => {
                let mut record = self
                    .deployments
                    .get(operation_id)
                    .cloned()
                    .ok_or_else(|| refuse("unknown deployment"))?;
                if record.cancelled() {
                    return Err(refuse("cancelled deployment cannot publish apps"));
                }
                if record.apps_committed {
                    return Ok(TaskArrayApplied::JobRecorded);
                }
                if !record.hook_runs.values().all(|id| {
                    self.get(*id)
                        .is_some_and(|run| run.state.status() == TaskArrayStatus::Succeeded)
                }) {
                    return Err(refuse("hooks have no accepted successful outcome"));
                }
                // This is a preflighted candidate: release this operation's own
                // definition ownership before admitting its ordinary jobs and schedules.
                record.apps_committed = true;
                self.deployments
                    .insert(operation_id.clone(), record.clone());
                for (name, spec) in &record.config.job {
                    if !spec.run_before.is_empty() {
                        continue;
                    }
                    let namespace = spec.namespace.clone().unwrap_or_else(|| "default".into());
                    let mut definition = JobDefinition::from_spec(spec.clone());
                    definition.template.namespace = Some(namespace.clone());
                    definition.declared_image = record.declared_images.get(name).cloned();
                    let trigger = definition.cron.is_none().then(|| RunTrigger::Hook {
                        operation_id: operation_id.clone(),
                    });
                    let result = self.apply_job(
                        &JobWrite::Put {
                            name: name.clone(),
                            namespace,
                            definition: Box::new(definition),
                            trigger,
                            now_epoch_secs: *now_epoch_secs,
                        },
                        &mut *allocate,
                    )?;
                    if let TaskArrayApplied::Registered { batch_id } = result {
                        record.job_runs.insert(name.clone(), batch_id);
                    }
                    self.deployments
                        .insert(operation_id.clone(), record.clone());
                }
                record.apps_committed = true;
                self.deployments.insert(operation_id.clone(), record);
                Ok(TaskArrayApplied::JobRecorded)
            }
            TaskArrayWrite::DeployCancel {
                operation_id,
                now_epoch_secs,
            } => {
                let mut record = self
                    .deployments
                    .get(operation_id)
                    .cloned()
                    .ok_or_else(|| refuse("unknown deployment"))?;
                if record.completed {
                    return Ok(TaskArrayApplied::JobRecorded);
                }
                // A repeated cancel keeps the time of the first (#2047).
                record.cancelled_at.get_or_insert(*now_epoch_secs);
                for id in record.runs() {
                    self.record_mut(id)?.state.cancel();
                    self.mark_terminal(id, *now_epoch_secs)?;
                }
                self.deployments.insert(operation_id.clone(), record);
                Ok(TaskArrayApplied::Cancelled)
            }
            TaskArrayWrite::DeployRelease { operation_id } => {
                let record = self
                    .deployments
                    .get(operation_id)
                    .ok_or_else(|| refuse("unknown deployment"))?;
                if record.completed {
                    return Ok(TaskArrayApplied::JobRecorded);
                }
                let terminal = record.runs().all(|id| {
                    self.get(id)
                        .is_some_and(|run| run.state.status().is_terminal())
                });
                let failed = record.hook_runs.values().any(|id| {
                    self.get(*id).is_some_and(|run| {
                        run.state.status().is_terminal()
                            && run.state.status() != TaskArrayStatus::Succeeded
                    })
                });
                if !terminal || (!record.apps_committed && !record.cancelled() && !failed) {
                    return Err(refuse("deployment has not positively settled"));
                }
                let any_failed = record.runs().any(|id| {
                    self.get(id).is_some_and(|run| {
                        matches!(
                            run.state.status(),
                            TaskArrayStatus::Failed | TaskArrayStatus::CompletedWithFailures
                        )
                    })
                });
                let finished_at = record
                    .runs()
                    .filter_map(|id| self.get(id).and_then(|run| run.terminal_at_epoch_secs))
                    .max()
                    .unwrap_or(record.submitted_at_epoch_secs);
                let outcome = if any_failed {
                    super::job_deploy::DeploymentOutcome::Failed
                } else if record.cancelled() {
                    super::job_deploy::DeploymentOutcome::Cancelled
                } else {
                    super::job_deploy::DeploymentOutcome::Completed
                };
                if let Some(record) = self.deployments.get_mut(operation_id) {
                    record.completed = true;
                    record.outcome = Some(outcome);
                    record.finished_at = Some(finished_at);
                }
                // Overlapping deployments settle after the next one began, so
                // settling trims too, or receipts pass what the decoder reads.
                self.trim_completed_deployments(MAX_COMPLETED_DEPLOYMENTS);
                Ok(TaskArrayApplied::JobRecorded)
            }
            _ => Err(refuse("not a deployment transaction")),
        }
    }

    /// Retained parent summaries, without enumerating any task.
    pub fn manifests(&self) -> impl Iterator<Item = (u64, &TaskManifest)> {
        self.manifests.iter().map(|(id, manifest)| (*id, manifest))
    }

    /// Look up a mixed-profile submission.
    pub fn manifest(&self, batch_id: u64) -> Option<&TaskManifest> {
        self.manifests.get(&batch_id)
    }

    /// Look up an array.
    pub fn get(&self, batch_id: u64) -> Option<&TaskArrayRecord> {
        self.arrays.get(&batch_id)
    }

    /// Every array, oldest id first.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &TaskArrayRecord)> {
        self.arrays.iter().map(|(id, record)| (*id, record))
    }

    /// Arrays that haven't reached a terminal status.
    pub fn active(&self) -> impl Iterator<Item = (u64, &TaskArrayRecord)> {
        self.iter()
            .filter(|(_, record)| !record.state.status().is_terminal())
    }

    /// Whether any array is still running or stopping.
    pub fn has_active(&self) -> bool {
        self.active().next().is_some()
    }

    /// Ids of every array still held (running or finished but retained).
    pub fn ids(&self) -> Vec<u64> {
        self.arrays.keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::task_array::ChunkId;
    use crate::meat::task_array_state::TaskArrayStatus;

    fn template() -> Box<JobSpec> {
        Box::new(JobSpec {
            pids: None,
            runtime: crate::config::job::JobRuntime::Process,
            image: None,
            command: None,
            schedule: None,
            run_before: Vec::new(),
            memory: None,
            cpu: None,
            env: BTreeMap::new(),
            namespace: None,
            exec: Some("/usr/bin/true".into()),
            script: None,
            firewall: None,
            egress: None,
            max_attempts: None,
            task_timeout_secs: None,
            overlap: None,
            replay_unknown: false,
            provenance: None,
        })
    }

    fn register(count: u32, chunk_size: u32, at: u64) -> TaskArrayWrite {
        TaskArrayWrite::Register {
            name: "render".to_string(),
            namespace: "default".to_string(),
            template: template(),
            spec: TaskArraySpec {
                chunk_size,
                ..TaskArraySpec::with_count(count)
            },
            submitted_at_epoch_secs: at,
        }
    }

    fn node(name: &str) -> NodeId {
        NodeId::new(name)
    }

    fn counter() -> impl FnMut() -> u64 {
        let mut next = 0;
        move || {
            next += 1;
            next
        }
    }

    fn registered(arrays: &mut TaskArrays, write: &TaskArrayWrite, id: u64) -> u64 {
        match arrays.apply(write, || id).unwrap() {
            TaskArrayApplied::Registered { batch_id } => batch_id,
            other => panic!("expected a registration, got {other:?}"),
        }
    }

    fn finished(chunk: u32, attempt: u64, succeeded: u32) -> ChunkResult {
        ChunkResult {
            duration_counts: [0; 16],
            chunk: ChunkId(chunk),
            attempt,
            succeeded,
            failed_count: 0,
            failed_indices: IndexRangeSet::new(),
            not_run: 0,
            retried: 0,
            retry_causes: Default::default(),
        }
    }

    fn sync(
        batch_id: u64,
        results: Vec<(NodeId, ChunkResult)>,
        grants: Vec<(NodeId, IndexRangeSet)>,
    ) -> TaskArrayWrite {
        TaskArrayWrite::Sync {
            now_epoch_secs: 0,
            batch_id,
            results,
            grants,
        }
    }

    #[test]
    fn register_stores_the_array_under_the_allocated_id() {
        let mut arrays = TaskArrays::default();
        let id = registered(&mut arrays, &register(10, 4, 100), 7);
        assert_eq!(id, 7);
        let record = arrays.get(7).unwrap();
        assert_eq!(record.name, "render");
        assert_eq!(record.state.spec.chunk_count(), 3);
        assert_eq!(record.state.submitted_at_epoch_secs, 100);
        assert!(arrays.has_active());
    }

    #[test]
    fn refused_registration_does_not_allocate_an_id() {
        let mut arrays = TaskArrays::default();
        let mut allocated = false;
        let result = arrays.apply(&register(0, 4, 1), || {
            allocated = true;
            1
        });
        assert!(matches!(result, Err(TaskArrayStoreError::Invalid(_))));
        assert!(!allocated);
    }

    #[test]
    fn register_accepts_an_image_template() {
        let mut arrays = TaskArrays::default();
        let mut image = template();
        image.runtime = crate::config::job::JobRuntime::Runc;
        image.exec = None;
        image.image = Some("alpine:3".to_string());
        let write = TaskArrayWrite::Register {
            name: "x".to_string(),
            namespace: "default".to_string(),
            template: image,
            spec: TaskArraySpec::with_count(3),
            submitted_at_epoch_secs: 1,
        };
        assert_eq!(
            arrays.apply(&write, || 1).unwrap(),
            TaskArrayApplied::Registered { batch_id: 1 }
        );
        assert_eq!(
            arrays.get(1).unwrap().template.image.as_deref(),
            Some("alpine:3")
        );
    }

    #[test]
    fn register_refuses_an_empty_name() {
        let mut arrays = TaskArrays::default();
        let write = TaskArrayWrite::Register {
            name: "  ".to_string(),
            namespace: "default".to_string(),
            template: template(),
            spec: TaskArraySpec::with_count(3),
            submitted_at_epoch_secs: 1,
        };
        assert_eq!(
            arrays.apply(&write, || 1),
            Err(TaskArrayStoreError::EmptyName)
        );
    }

    fn register_in(namespace: &str) -> TaskArrayWrite {
        TaskArrayWrite::Register {
            name: "render".to_string(),
            namespace: namespace.to_string(),
            template: template(),
            spec: TaskArraySpec::with_count(4),
            submitted_at_epoch_secs: 1,
        }
    }

    /// Fill every bulk slot: whole namespaces of arrays, then the rest.
    fn fill_bulk(arrays: &mut TaskArrays, ids: &mut impl FnMut() -> u64) {
        let bulk = MAX_ACTIVE_ARRAYS - RESERVED_TRIGGERED_RUNS;
        for i in 0..bulk {
            let namespace = format!("bulk-{}", i / MAX_ACTIVE_RUNS_PER_NAMESPACE);
            arrays.apply(&register_in(&namespace), &mut *ids).unwrap();
        }
        assert_eq!(
            arrays.apply(&register_in("latecomer"), &mut *ids),
            Err(TaskArrayStoreError::TooManyActive {
                active: bulk,
                limit: bulk,
            })
        );
    }

    fn job_put(
        namespace: &str,
        name: &str,
        cron: Option<&str>,
        trigger: Option<super::super::job::RunTrigger>,
        now_epoch_secs: u64,
    ) -> TaskArrayWrite {
        let mut definition = super::super::job::JobDefinition::from_spec(*template());
        definition.cron = cron.map(|expression| super::super::job::CronPolicy {
            expression: expression.into(),
            overlap: super::super::job::OverlapPolicy::Allow,
            missed: super::super::job::MissedRunPolicy::Skip,
        });
        TaskArrayWrite::Job(Box::new(super::super::job::JobWrite::Put {
            name: name.into(),
            namespace: namespace.into(),
            definition: Box::new(definition),
            trigger,
            now_epoch_secs,
        }))
    }

    fn cron_fire(namespace: &str, name: &str, minute: i64) -> TaskArrayWrite {
        TaskArrayWrite::Job(Box::new(super::super::job::JobWrite::Fire {
            name: name.into(),
            namespace: namespace.into(),
            revision: 1,
            minute,
            now_epoch_secs: u64::try_from(minute).unwrap() * 60,
        }))
    }

    #[test]
    fn one_namespace_cannot_take_every_active_run() {
        let mut arrays = TaskArrays::default();
        let mut ids = counter();
        for _ in 0..MAX_ACTIVE_RUNS_PER_NAMESPACE {
            arrays.apply(&register_in("greedy"), &mut ids).unwrap();
        }
        let refused = arrays.apply(&register_in("greedy"), &mut ids);
        assert_eq!(
            refused,
            Err(TaskArrayStoreError::NamespaceFull {
                namespace: "greedy".into(),
                active: MAX_ACTIVE_RUNS_PER_NAMESPACE,
            })
        );
        let message = refused.unwrap_err().to_string();
        assert!(message.contains("\"greedy\""), "{message}");
        assert!(
            message.contains(&MAX_ACTIVE_RUNS_PER_NAMESPACE.to_string()),
            "{message}"
        );
        // Everyone else still gets in.
        assert!(arrays.apply(&register_in("modest"), &mut ids).is_ok());
    }

    #[test]
    fn cron_fire_uses_reserved_headroom_when_bulk_runs_fill_the_cap() {
        let mut arrays = TaskArrays::default();
        let mut ids = counter();
        arrays
            .apply(
                &job_put("ops", "nightly", Some("* * * * *"), None, 120),
                &mut ids,
            )
            .unwrap();
        fill_bulk(&mut arrays, &mut ids);
        assert!(matches!(
            arrays.apply(&cron_fire("ops", "nightly", 3), &mut ids),
            Ok(TaskArrayApplied::Registered { .. })
        ));
    }

    #[test]
    fn hook_registers_when_bulk_arrays_fill_the_cap() {
        let mut arrays = TaskArrays::default();
        let mut ids = counter();
        fill_bulk(&mut arrays, &mut ids);
        let config = crate::config::Config::parse(
            "[app.web]\nimage='web:v1'\n[job.migrate]\nruntime='process'\nexec='/bin/true'\nrun_before=['app.web']",
        )
        .unwrap();
        arrays
            .apply(
                &TaskArrayWrite::DeployBegin {
                    operation_id: "b".repeat(32),
                    config: Box::new(config),
                    declared_images: Default::default(),
                    now_epoch_secs: 2,
                },
                &mut ids,
            )
            .unwrap();
        let hook = arrays.deployment(&"b".repeat(32)).unwrap().hook_runs["migrate"];
        assert!(arrays.get(hook).is_some());
    }

    #[test]
    fn refused_cron_fire_is_recorded_as_skipped_capacity() {
        let mut arrays = TaskArrays::default();
        let mut ids = counter();
        arrays
            .apply(
                &job_put("ops", "nightly", Some("* * * * *"), None, 120),
                &mut ids,
            )
            .unwrap();
        fill_bulk(&mut arrays, &mut ids);
        // Deployment-style runs take the reserved slots too.
        for i in 0..RESERVED_TRIGGERED_RUNS {
            let trigger = super::super::job::RunTrigger::Hook {
                operation_id: format!("op-{i}"),
            };
            arrays
                .apply(
                    &job_put("deploys", &format!("hook-{i}"), None, Some(trigger), 120),
                    &mut ids,
                )
                .unwrap();
        }
        assert_eq!(arrays.active().count(), MAX_ACTIVE_ARRAYS);

        let mut allocated = false;
        let applied = arrays.apply(&cron_fire("ops", "nightly", 3), || {
            allocated = true;
            0
        });
        assert_eq!(applied, Ok(TaskArrayApplied::JobRecorded));
        assert!(!allocated, "a skipped occurrence spends no id");
        let record = arrays.jobs().definition("ops", "nightly").unwrap();
        assert_eq!(record.last_observed_minute, Some(3));
        assert_eq!(
            record.skipped,
            Some(super::super::job::SkippedOccurrence {
                minute: 3,
                reason: super::super::job::SkipReason::Capacity,
            })
        );
        assert_eq!(record.skipped_count, 1);
        // The same minute again is a no-op, not a second skip.
        arrays
            .apply(&cron_fire("ops", "nightly", 3), &mut ids)
            .unwrap();
        assert_eq!(
            arrays
                .jobs()
                .definition("ops", "nightly")
                .unwrap()
                .skipped_count,
            1
        );
        // Once a slot frees, the next occurrence runs; the skip stays visible.
        let first = arrays.active().next().unwrap().0;
        arrays
            .apply(
                &TaskArrayWrite::Cancel {
                    batch_id: first,
                    now_epoch_secs: 200,
                },
                &mut ids,
            )
            .unwrap();
        assert!(matches!(
            arrays.apply(&cron_fire("ops", "nightly", 4), &mut ids),
            Ok(TaskArrayApplied::Registered { .. })
        ));
        assert_eq!(
            arrays
                .jobs()
                .definition("ops", "nightly")
                .unwrap()
                .skipped
                .map(|skip| skip.minute),
            Some(3)
        );
    }

    #[test]
    fn a_quota_blocked_reason_lasts_until_the_run_finishes() {
        let mut arrays = TaskArrays::default();
        let id = registered(&mut arrays, &register(4, 4, 1), 1);
        let reason = crate::meat::quota::QuotaError::CpuExceeded {
            namespace: "default".into(),
            current: 2000,
            requested: 1000,
            limit: 2000,
        };
        arrays
            .apply(
                &TaskArrayWrite::QuotaBlocked {
                    batch_id: id,
                    reason: Some(reason.clone()),
                },
                || 0,
            )
            .unwrap();
        assert_eq!(arrays.get(id).unwrap().quota_blocked, Some(reason));
        let reopened: TaskArrays =
            serde_json::from_value(serde_json::to_value(&arrays).unwrap()).unwrap();
        assert_eq!(reopened, arrays);
        arrays
            .apply(
                &TaskArrayWrite::Cancel {
                    batch_id: id,
                    now_epoch_secs: 5,
                },
                || 0,
            )
            .unwrap();
        assert_eq!(arrays.get(id).unwrap().quota_blocked, None);
    }

    #[test]
    fn a_run_no_node_can_run_fails_with_the_reason_in_one_tick() {
        let mut arrays = TaskArrays::default();
        let id = registered(&mut arrays, &register(4, 4, 1), 1);
        let reason = "no node can run it: task arrays don't run under mount_isolation yet";
        let applied = arrays
            .apply(
                &TaskArrayWrite::Tick {
                    writes: vec![TaskArrayWrite::Unrunnable {
                        batch_id: id,
                        reason: reason.to_string(),
                        now_epoch_secs: 7,
                    }],
                },
                || 0,
            )
            .unwrap();
        assert_eq!(applied, TaskArrayApplied::Ticked { refused: vec![] });
        let record = arrays.get(id).unwrap();
        assert_eq!(record.state.status(), TaskArrayStatus::Failed);
        assert_eq!(record.state.summary().not_run, 4);
        assert_eq!(record.unrunnable.as_deref(), Some(reason));
        assert_eq!(record.terminal_at_epoch_secs, Some(7));
        let reopened: TaskArrays =
            serde_json::from_value(serde_json::to_value(&arrays).unwrap()).unwrap();
        assert_eq!(reopened, arrays);
        // A repeat (a second leader's tick) changes nothing.
        arrays
            .apply(
                &TaskArrayWrite::Unrunnable {
                    batch_id: id,
                    reason: "something else".into(),
                    now_epoch_secs: 9,
                },
                || 0,
            )
            .unwrap();
        assert_eq!(arrays.get(id).unwrap().unrunnable.as_deref(), Some(reason));
        assert_eq!(arrays.get(id).unwrap().terminal_at_epoch_secs, Some(7));
    }

    #[test]
    fn an_unrunnable_write_with_an_oversized_reason_is_refused() {
        let mut arrays = TaskArrays::default();
        let id = registered(&mut arrays, &register(4, 4, 1), 1);
        let error = arrays
            .apply(
                &TaskArrayWrite::Unrunnable {
                    batch_id: id,
                    reason: "x".repeat(MAX_UNRUNNABLE_REASON_BYTES + 1),
                    now_epoch_secs: 7,
                },
                || 0,
            )
            .unwrap_err();
        assert!(error.to_string().contains("reason"), "{error}");
        assert_eq!(
            arrays.get(id).unwrap().state.status(),
            TaskArrayStatus::Running
        );
    }

    /// The largest template admission accepts: big argv and environment.
    fn largest_template() -> JobSpec {
        let mut template = *template();
        template.command = Some(vec!["x".repeat(3584); 2]);
        for i in 0..8 {
            template.env.insert(
                format!("VALUE_{i}"),
                crate::config::types::EnvValue::Plain("v".repeat(1000)),
            );
        }
        assert!(validate_template(&template).is_ok());
        assert!(serde_json::to_vec(&template).unwrap().len() > 14 * 1024);
        template
    }

    /// An active run as large as the store lets one get: the largest
    /// template, and as many failed-index ranges as it keeps.
    fn largest_active_record() -> TaskArrayRecord {
        use super::super::task_array_state::MAX_FAILED_RANGES;
        let spec = TaskArraySpec {
            chunk_size: 512,
            ..TaskArraySpec::with_count(super::super::task_array::MAX_TASK_COUNT)
        };
        let mut state = TaskArrayState::new(spec, 1).unwrap();
        let mut chunk = 0;
        while state.failed_indices().range_count() < MAX_FAILED_RANGES {
            let set = IndexRangeSet::from_range(chunk..=chunk);
            state.grant(&node("n1"), &set).unwrap();
            let range = state.spec.chunk_range(ChunkId(chunk)).unwrap();
            let mut failures = IndexRangeSet::new();
            for index in range.clone().step_by(2) {
                failures.insert(index);
            }
            let tasks = range.end() - range.start() + 1;
            let result = ChunkResult {
                duration_counts: [0; 16],
                chunk: ChunkId(chunk),
                attempt: 1,
                succeeded: tasks - failures.len() as u32,
                failed_count: failures.len() as u32,
                failed_indices: failures,
                not_run: 0,
                retried: 0,
                retry_causes: Default::default(),
            };
            state.complete(&node("n1"), &result).unwrap();
            chunk += 1;
        }
        // Many nodes each hold a chunk, so the grant map is full too.
        for holder in 0..64 {
            let set = IndexRangeSet::from_range(chunk..=chunk);
            state
                .grant(&node(&format!("node-{holder:03}")), &set)
                .unwrap();
            chunk += 1;
        }
        assert!(!state.status().is_terminal());
        TaskArrayRecord {
            name: "a".repeat(63),
            namespace: "n".repeat(63),
            template: largest_template(),
            state,
            terminal_at_epoch_secs: None,
            quota_blocked: Some(crate::meat::quota::QuotaError::CpuExceeded {
                namespace: "n".repeat(63),
                current: u64::MAX,
                requested: u64::MAX,
                limit: u64::MAX,
            }),
            unrunnable: None,
        }
    }

    /// Replicated job state at the global active-run cap must fit a Raft
    /// snapshot frame with room to spare, and every node's sync call must
    /// fit the sync route's body limit. These two budgets are what justify
    /// `MAX_ACTIVE_ARRAYS`.
    #[test]
    fn control_state_stays_within_budget_at_the_global_cap() {
        const SNAPSHOT_BUDGET: usize = 32 * 1024 * 1024;
        let record = largest_active_record();
        let mut arrays = TaskArrays::default();
        for id in 1..=MAX_ACTIVE_ARRAYS as u64 {
            arrays.arrays.insert(id, record.clone());
        }
        let snapshot = serde_json::to_vec(&arrays).unwrap();
        assert!(
            snapshot.len() <= SNAPSHOT_BUDGET,
            "{} bytes of job state at the cap",
            snapshot.len()
        );
        // The snapshot is accepted back: the cap is inside the store's own bounds.
        let reopened: TaskArrays = serde_json::from_slice(&snapshot).unwrap();
        assert_eq!(reopened.active().count(), MAX_ACTIVE_ARRAYS);

        let request = crate::bun::task_array_leader::sync_request_for(&arrays, &node("node-000"));
        let bytes = serde_json::to_vec(&request).unwrap().len();
        assert!(
            bytes <= crate::bun::task_array_node::MAX_SYNC_REQUEST_BYTES,
            "{bytes} bytes in one node's sync call at the cap"
        );
        // Every later call leaves the templates out (#2444): what a node
        // is sent each second doesn't grow with the template size.
        use crate::bun::task_array_leader::{RequestPlan, TemplatesSent};
        let mut sent = TemplatesSent::default();
        let targets = [node("node-000")];
        sent.mark(&targets[0], &request);
        let steady = RequestPlan::read(&arrays, &targets, &sent).request_for(&targets[0], &sent);
        let steady_bytes = serde_json::to_vec(&steady).unwrap().len();
        assert!(
            steady_bytes <= 64 * 1024,
            "{steady_bytes} bytes in one node's steady-state sync call at the cap"
        );
    }

    #[test]
    fn registration_prunes_finished_arrays_past_retention() {
        let mut arrays = TaskArrays::default();
        let old = registered(&mut arrays, &register(4, 4, 100), 1);
        arrays
            .apply(
                &TaskArrayWrite::Cancel {
                    now_epoch_secs: 0,
                    batch_id: old,
                },
                || 0,
            )
            .unwrap();
        assert!(arrays.get(old).unwrap().state.status().is_terminal());

        // Within the window it stays; past it, the next registration drops it.
        registered(
            &mut arrays,
            &register(4, 4, 100 + TERMINAL_RETENTION_SECS),
            2,
        );
        assert!(arrays.get(old).is_some());
        registered(
            &mut arrays,
            &register(4, 4, 101 + TERMINAL_RETENTION_SECS),
            3,
        );
        assert!(arrays.get(old).is_none());
    }

    #[test]
    fn finished_arrays_expire_on_the_timer_without_new_submissions() {
        let mut leader = TaskArrays::default();
        let old = registered(&mut leader, &register(4, 4, 100), 1);
        let running = registered(&mut leader, &register(4, 4, 100), 2);
        leader
            .apply(
                &TaskArrayWrite::Cancel {
                    now_epoch_secs: 200,
                    batch_id: old,
                },
                || 0,
            )
            .unwrap();
        let mut follower = leader.clone();

        // Nothing is due inside the window, so the leader writes nothing.
        assert!(!leader.has_expired(200 + TERMINAL_RETENTION_SECS, TERMINAL_RETENTION_SECS));
        assert!(leader.has_expired(201 + TERMINAL_RETENTION_SECS, TERMINAL_RETENTION_SECS));

        // The timer write carries its own clock and window: every replica
        // that applies it drops the same runs, with no registration at all.
        let write = TaskArrayWrite::Prune {
            now_epoch_secs: 201 + TERMINAL_RETENTION_SECS,
            retention_secs: TERMINAL_RETENTION_SECS,
        };
        for replica in [&mut leader, &mut follower] {
            replica.apply(&write, || panic!("no id allocated")).unwrap();
            assert!(
                replica.get(old).is_none(),
                "finished run outlived retention"
            );
            assert!(
                replica.get(running).is_some(),
                "a running array is never pruned"
            );
        }
        assert_eq!(leader, follower);
        assert!(!leader.has_expired(201 + TERMINAL_RETENTION_SECS, TERMINAL_RETENTION_SECS));
    }

    /// #2643: once a namespace keeps only its newest finished runs, a count
    /// of the runs that finished since a moment can miss the ones it
    /// dropped. Each run here finishes one second after the last.
    #[test]
    fn a_namespace_at_its_cap_may_have_dropped_runs_inside_the_window() {
        let finish = |arrays: &mut TaskArrays, ids: std::ops::RangeInclusive<u64>| {
            for id in ids {
                registered(arrays, &register(4, 4, 1000 + id), id);
                arrays
                    .apply(
                        &TaskArrayWrite::Cancel {
                            now_epoch_secs: 1000 + id,
                            batch_id: id,
                        },
                        || 0,
                    )
                    .unwrap();
            }
        };
        let mut few = TaskArrays::default();
        finish(&mut few, 1..=5);
        assert!(few.namespaces_trimmed_since(0).is_empty());

        let mut many = TaskArrays::default();
        finish(&mut many, 1..=(MAX_TERMINAL_PER_NAMESPACE as u64 + 5));
        // A registration prunes the store down to the cap.
        registered(&mut many, &register(4, 4, 2000), 1000);
        // Runs 6 to 25 are kept, so 1 to 5 were dropped.
        assert_eq!(
            many.namespaces_trimmed_since(1006),
            std::collections::BTreeSet::from(["default".to_string()])
        );
        // From after the oldest kept run, every dropped run is older still.
        assert!(many.namespaces_trimmed_since(1007).is_empty());
    }

    #[test]
    fn registration_keeps_only_a_namespaces_newest_finished_arrays() {
        let mut arrays = TaskArrays::default();
        for id in 1..=(MAX_TERMINAL_PER_NAMESPACE as u64 + 5) {
            registered(&mut arrays, &register(4, 4, 1), id);
            arrays
                .apply(
                    &TaskArrayWrite::Cancel {
                        now_epoch_secs: 0,
                        batch_id: id,
                    },
                    || 0,
                )
                .unwrap();
        }
        registered(&mut arrays, &register(4, 4, 1), 1000);
        let terminal: Vec<u64> = arrays
            .iter()
            .filter(|(_, r)| r.state.status().is_terminal())
            .map(|(id, _)| id)
            .collect();
        assert_eq!(terminal.len(), MAX_TERMINAL_PER_NAMESPACE);
        assert_eq!(terminal.first(), Some(&6), "the oldest go first");
    }

    /// Run a singleton to a failed end on node `a`, at `now`.
    fn fail_singleton(arrays: &mut TaskArrays, id: u64, now: u64) {
        arrays
            .apply(
                &sync(
                    id,
                    Vec::new(),
                    vec![(node("a"), IndexRangeSet::from_range(0..=0))],
                ),
                || 0,
            )
            .unwrap();
        let mut result = finished(0, 1, 0);
        result.failed_count = 1;
        result.failed_indices = IndexRangeSet::from_range(0..=0);
        arrays
            .apply(
                &TaskArrayWrite::Sync {
                    now_epoch_secs: now,
                    batch_id: id,
                    results: vec![(node("a"), result)],
                    grants: Vec::new(),
                },
                || 0,
            )
            .unwrap();
        assert!(arrays.get(id).unwrap().state.status().is_terminal());
    }

    fn cancelled_in(arrays: &mut TaskArrays, namespace: &str, id: u64, now: u64) {
        let mut write = register_in(namespace);
        if let TaskArrayWrite::Register {
            submitted_at_epoch_secs,
            ..
        } = &mut write
        {
            *submitted_at_epoch_secs = now;
        }
        registered(arrays, &write, id);
        arrays
            .apply(
                &TaskArrayWrite::Cancel {
                    now_epoch_secs: now,
                    batch_id: id,
                },
                || 0,
            )
            .unwrap();
    }

    #[test]
    fn a_failed_cron_run_stays_in_definition_history_after_twenty_newer_runs() {
        let mut arrays = TaskArrays::default();
        arrays
            .apply(
                &job_put("ops", "nightly", Some("* * * * *"), None, 120),
                || 0,
            )
            .unwrap();
        let failed = registered(&mut arrays, &cron_fire("ops", "nightly", 3), 1);
        fail_singleton(&mut arrays, failed, 200);

        for id in 2..=(MAX_TERMINAL_PER_NAMESPACE as u64 + 2) {
            cancelled_in(&mut arrays, "ops", id, 300);
        }
        assert!(
            arrays.get(failed).is_none(),
            "the run's details were pruned"
        );

        let history = &arrays.jobs().definition("ops", "nightly").unwrap().history;
        assert_eq!(history.len(), 1);
        let outcome = &history[0];
        assert_eq!(outcome.run, failed);
        assert_eq!(outcome.status, TaskArrayStatus::CompletedWithFailures);
        assert_eq!((outcome.succeeded, outcome.failed), (0, 1));
        assert_eq!(outcome.started_at_epoch_secs, 180);
        assert_eq!(outcome.finished_at_epoch_secs, 200);
        assert_eq!(outcome.first_failed_index, Some(0));
        assert!(outcome.failed());
    }

    #[test]
    fn one_namespace_cannot_evict_another_namespaces_terminal_runs() {
        let mut arrays = TaskArrays::default();
        cancelled_in(&mut arrays, "quiet", 1, 10);
        for id in 2..=(MAX_TERMINAL_ARRAYS as u64 * 2) {
            cancelled_in(&mut arrays, "busy", id, 20);
        }
        // The next registration prunes.
        registered(&mut arrays, &register_in("busy"), 1000);
        assert!(arrays.get(1).is_some(), "quiet's only run was evicted");
        let terminal: Vec<_> = arrays
            .iter()
            .filter(|(_, record)| record.state.status().is_terminal())
            .collect();
        assert!(
            terminal.len() <= MAX_TERMINAL_ARRAYS,
            "{} kept",
            terminal.len()
        );
        let busy = terminal
            .iter()
            .filter(|(_, record)| record.namespace == "busy")
            .count();
        assert!(busy <= MAX_TERMINAL_PER_NAMESPACE, "{busy} kept for busy");
    }

    #[test]
    fn finite_batches_are_retained_under_their_jobs_namespace() {
        let mut arrays = TaskArrays::default();
        cancelled_in(&mut arrays, "default", 1, 100);
        let mut next = 100;
        for i in 0..MAX_TERMINAL_PER_NAMESPACE as u64 {
            let mut spec = *template();
            spec.namespace = Some("team-a".into());
            let write = TaskArrayWrite::RegisterJobs {
                declared_images: Default::default(),
                request_id: format!("r-{i}"),
                jobs: vec![("work".into(), spec)],
                submitted_at_epoch_secs: 101 + i,
            };
            let TaskArrayApplied::Registered { batch_id } = arrays
                .apply(&write, || {
                    next += 1;
                    next
                })
                .unwrap()
            else {
                panic!("expected a registration");
            };
            let child = arrays.manifest(batch_id).unwrap().cohorts[0].1;
            arrays
                .apply(
                    &TaskArrayWrite::Cancel {
                        batch_id: child,
                        now_epoch_secs: 101 + i,
                    },
                    || 0,
                )
                .unwrap();
        }
        arrays
            .apply(
                &TaskArrayWrite::Prune {
                    now_epoch_secs: 200,
                    retention_secs: TERMINAL_RETENTION_SECS,
                },
                || 0,
            )
            .unwrap();
        assert!(
            arrays.get(1).is_some(),
            "team-a's batches evicted default's only run"
        );
    }

    #[test]
    fn definition_history_is_bounded_to_n_entries() {
        use super::super::job::MAX_DEFINITION_HISTORY;
        let mut arrays = TaskArrays::default();
        arrays
            .apply(
                &job_put("ops", "nightly", Some("* * * * *"), None, 120),
                || 0,
            )
            .unwrap();
        let runs = MAX_DEFINITION_HISTORY as u64 + 3;
        for minute in 3..3 + runs {
            let id = registered(
                &mut arrays,
                &cron_fire("ops", "nightly", minute as i64),
                minute,
            );
            arrays
                .apply(
                    &TaskArrayWrite::Cancel {
                        now_epoch_secs: minute * 60,
                        batch_id: id,
                    },
                    || 0,
                )
                .unwrap();
        }
        let history = &arrays.jobs().definition("ops", "nightly").unwrap().history;
        assert_eq!(history.len(), MAX_DEFINITION_HISTORY);
        assert_eq!(history.first().map(|outcome| outcome.run), Some(6));
        assert_eq!(history.last().map(|outcome| outcome.run), Some(2 + runs));
        assert!(
            history
                .iter()
                .all(|outcome| outcome.status == TaskArrayStatus::Cancelled)
        );
        // The bound is part of the durable format too.
        let reopened: TaskArrays =
            serde_json::from_slice(&serde_json::to_vec(&arrays).unwrap()).unwrap();
        assert_eq!(reopened, arrays);
    }

    #[test]
    fn sync_retires_results_before_granting() {
        let mut arrays = TaskArrays::default();
        let id = registered(&mut arrays, &register(8, 4, 1), 1);
        arrays
            .apply(
                &sync(
                    id,
                    vec![],
                    vec![(node("a"), IndexRangeSet::from_range(0..=0))],
                ),
                || 0,
            )
            .unwrap();
        // One write both retires chunk 0 and grants chunk 1 to the same node.
        let applied = arrays
            .apply(
                &sync(
                    id,
                    vec![(node("a"), finished(0, 1, 4))],
                    vec![(node("a"), IndexRangeSet::from_range(1..=1))],
                ),
                || 0,
            )
            .unwrap();
        assert_eq!(
            applied,
            TaskArrayApplied::Synced {
                results_applied: 1,
                results_refused: 0,
                grants_applied: 1,
                grants_refused: 0,
            }
        );
        let summary = arrays.get(id).unwrap().state.summary();
        assert_eq!(summary.succeeded, 4);
        assert_eq!(summary.held, 4);
    }

    #[test]
    fn batched_tick_write_applies_every_array_atomically() {
        let mut arrays = TaskArrays::default();
        let ids: Vec<u64> = (1..=3)
            .map(|id| registered(&mut arrays, &register(8, 4, 1), id))
            .collect();
        arrays
            .apply(
                &sync(
                    1,
                    vec![],
                    vec![(node("a"), IndexRangeSet::from_range(0..=0))],
                ),
                || 0,
            )
            .unwrap();
        // One entry: retire and regrant array 1, grant array 2, take array
        // 1's other chunk back from a lost node, and note a quota on 3.
        arrays
            .apply(
                &sync(
                    1,
                    vec![],
                    vec![(node("b"), IndexRangeSet::from_range(1..=1))],
                ),
                || 0,
            )
            .unwrap();
        let tick = TaskArrayWrite::Tick {
            writes: vec![
                TaskArrayWrite::Requeue {
                    batch_id: 1,
                    node: node("b"),
                    now_epoch_secs: 5,
                },
                sync(
                    1,
                    vec![(node("a"), finished(0, 1, 4))],
                    vec![(node("a"), IndexRangeSet::from_range(1..=1))],
                ),
                sync(
                    2,
                    vec![],
                    vec![(node("b"), IndexRangeSet::from_range(0..=1))],
                ),
                TaskArrayWrite::QuotaBlocked {
                    batch_id: 3,
                    reason: Some(crate::meat::quota::QuotaError::CpuExceeded {
                        namespace: "default".into(),
                        current: 1000,
                        requested: 1000,
                        limit: 1000,
                    }),
                },
            ],
        };
        assert_eq!(tick.registration_ids(), 0);
        assert_eq!(
            arrays.apply(&tick, || panic!("a tick allocates no ids")),
            Ok(TaskArrayApplied::Ticked {
                refused: Vec::new()
            })
        );
        let first = &arrays.get(ids[0]).unwrap().state;
        assert_eq!(first.summary().succeeded, 4);
        assert_eq!(
            first.held_by(&node("a")),
            Some(&IndexRangeSet::from_range(1..=1))
        );
        assert_eq!(
            first.attempt_of(ChunkId(1)),
            2,
            "requeued before regranting"
        );
        assert_eq!(arrays.get(ids[1]).unwrap().state.summary().held, 8);
        assert!(arrays.get(ids[2]).unwrap().quota_blocked.is_some());

        // A tick may carry only progress writes; anything else refuses the
        // whole entry before any of it applies.
        let before = arrays.clone();
        let mixed = TaskArrayWrite::Tick {
            writes: vec![
                sync(2, vec![(node("b"), finished(0, 1, 4))], vec![]),
                register(8, 4, 1),
            ],
        };
        assert!(arrays.apply(&mixed, || 9).is_err());
        let nested = TaskArrayWrite::Tick {
            writes: vec![TaskArrayWrite::Tick { writes: vec![] }],
        };
        assert!(arrays.apply(&nested, || 9).is_err());
        let oversized = TaskArrayWrite::Tick {
            writes: vec![sync(2, vec![], vec![]); MAX_TICK_WRITES + 1],
        };
        assert!(arrays.apply(&oversized, || 9).is_err());
        assert_eq!(arrays, before);
    }

    #[test]
    fn one_refused_array_in_a_batch_does_not_drop_the_others() {
        let mut arrays = TaskArrays::default();
        registered(&mut arrays, &register(8, 4, 1), 1);
        registered(&mut arrays, &register(8, 4, 1), 2);
        let tick = TaskArrayWrite::Tick {
            writes: vec![
                sync(
                    1,
                    vec![],
                    vec![(node("a"), IndexRangeSet::from_range(0..=0))],
                ),
                // Pruned since the leader planned it.
                sync(
                    7,
                    vec![],
                    vec![(node("a"), IndexRangeSet::from_range(0..=0))],
                ),
                TaskArrayWrite::Unknown {
                    batch_id: 2,
                    node: node("nobody"),
                },
                sync(
                    2,
                    vec![],
                    vec![(node("a"), IndexRangeSet::from_range(1..=1))],
                ),
            ],
        };
        let Ok(TaskArrayApplied::Ticked { refused }) = arrays.apply(&tick, || 0) else {
            panic!("the tick as a whole applies");
        };
        let refused: Vec<u64> = refused.iter().map(|(id, _)| *id).collect();
        assert_eq!(refused, vec![7, 2]);
        assert_eq!(arrays.get(1).unwrap().state.summary().held, 4);
        assert_eq!(arrays.get(2).unwrap().state.summary().held, 4);
    }

    #[test]
    fn sync_skips_stale_items_without_refusing_the_entry() {
        let mut arrays = TaskArrays::default();
        let id = registered(&mut arrays, &register(8, 4, 1), 1);
        arrays
            .apply(
                &sync(
                    id,
                    vec![],
                    vec![(node("a"), IndexRangeSet::from_range(0..=0))],
                ),
                || 0,
            )
            .unwrap();
        arrays
            .apply(
                &TaskArrayWrite::Requeue {
                    now_epoch_secs: 0,
                    batch_id: id,
                    node: node("a"),
                },
                || 0,
            )
            .unwrap();
        // "a"'s late report is fenced; granting a chunk already held fails
        // too; the good grant still lands.
        let applied = arrays
            .apply(
                &sync(
                    id,
                    vec![(node("a"), finished(0, 1, 4))],
                    vec![
                        (node("b"), IndexRangeSet::from_range(0..=0)),
                        (node("c"), IndexRangeSet::from_range(0..=0)),
                    ],
                ),
                || 0,
            )
            .unwrap();
        assert_eq!(
            applied,
            TaskArrayApplied::Synced {
                results_applied: 0,
                results_refused: 1,
                grants_applied: 1,
                grants_refused: 1,
            }
        );
        let state = &arrays.get(id).unwrap().state;
        assert_eq!(state.attempt_of(ChunkId(0)), 2);
        assert!(state.held_by(&node("b")).is_some());
    }

    #[test]
    fn raw_arrays_cannot_take_over_an_unsettled_deployment_name() {
        for manifest in [false, true] {
            let mut arrays = TaskArrays::default();
            let config = crate::config::Config::parse(
                "[app.web]\nimage='web:v1'\n[job.render]\nruntime='process'\nexec='/bin/true'\nrun_before=['app.web']",
            )
            .unwrap();
            let mut next = 1;
            arrays
                .apply(
                    &TaskArrayWrite::DeployBegin {
                        operation_id: "a".repeat(32),
                        config: Box::new(config),
                        declared_images: Default::default(),
                        now_epoch_secs: 1,
                    },
                    || {
                        let id = next;
                        next += 1;
                        id
                    },
                )
                .unwrap();
            let mut write = register(1, 1, 2);
            let TaskArrayWrite::Register { name, .. } = &mut write else {
                unreachable!()
            };
            *name = "render".into();
            if manifest {
                let TaskArrayWrite::Register {
                    name,
                    namespace,
                    template,
                    spec,
                    submitted_at_epoch_secs,
                } = write
                else {
                    unreachable!()
                };
                write = TaskArrayWrite::RegisterManifest {
                    name,
                    namespace,
                    request_id: "manifest-1".into(),
                    cohorts: vec![ManifestCohort {
                        name: "small".into(),
                        template: *template,
                        spec,
                    }],
                    submitted_at_epoch_secs,
                };
            }
            let before = arrays.clone();
            assert!(
                arrays
                    .apply(&write, || {
                        let id = next;
                        next += 1;
                        id
                    })
                    .is_err()
            );
            assert_eq!(arrays, before);
            assert_eq!(next, 2, "refusal must not allocate an identity");
        }
    }

    #[test]
    fn writes_to_an_unknown_array_are_refused() {
        let mut arrays = TaskArrays::default();
        for write in [
            sync(9, vec![], vec![]),
            TaskArrayWrite::Cancel {
                now_epoch_secs: 0,
                batch_id: 9,
            },
            TaskArrayWrite::Requeue {
                now_epoch_secs: 0,
                batch_id: 9,
                node: node("a"),
            },
        ] {
            assert_eq!(
                arrays.apply(&write, || 0),
                Err(TaskArrayStoreError::UnknownArray { batch_id: 9 })
            );
        }
    }

    #[test]
    fn cancel_stops_the_queue_and_requeue_writes_off_held_chunks() {
        let mut arrays = TaskArrays::default();
        let id = registered(&mut arrays, &register(12, 4, 1), 1);
        arrays
            .apply(
                &sync(
                    id,
                    vec![],
                    vec![(node("a"), IndexRangeSet::from_range(0..=0))],
                ),
                || 0,
            )
            .unwrap();
        arrays
            .apply(
                &TaskArrayWrite::Cancel {
                    now_epoch_secs: 0,
                    batch_id: id,
                },
                || 0,
            )
            .unwrap();
        let state = &arrays.get(id).unwrap().state;
        assert_eq!(state.status(), TaskArrayStatus::Stopping);
        assert_eq!(state.summary().not_run, 8);

        let applied = arrays
            .apply(
                &TaskArrayWrite::Requeue {
                    now_epoch_secs: 0,
                    batch_id: id,
                    node: node("a"),
                },
                || 0,
            )
            .unwrap();
        assert_eq!(
            applied,
            TaskArrayApplied::Requeued {
                chunks: IndexRangeSet::from_range(0..=0)
            }
        );
        let state = &arrays.get(id).unwrap().state;
        assert_eq!(state.status(), TaskArrayStatus::Cancelled);
        assert!(!arrays.has_active());
    }

    #[test]
    fn writes_and_the_store_round_trip_through_json() {
        let mut arrays = TaskArrays::default();
        let write = register(10, 4, 5);
        let json = serde_json::to_string(&write).unwrap();
        let back: TaskArrayWrite = serde_json::from_str(&json).unwrap();
        assert_eq!(back, write);
        registered(&mut arrays, &back, 3);
        let json = serde_json::to_string(&arrays).unwrap();
        let back: TaskArrays = serde_json::from_str(&json).unwrap();
        assert_eq!(back, arrays);
    }
    #[test]
    fn manifest_retention_starts_at_last_completion_and_keeps_profiles_together() {
        let mut arrays = TaskArrays::default();
        let mut next = 1;
        let cohort = |name: &str| ManifestCohort {
            name: name.into(),
            spec: TaskArraySpec {
                chunk_size: 1,
                ..TaskArraySpec::with_count(1)
            },
            template: *template(),
        };
        arrays
            .apply(
                &TaskArrayWrite::RegisterManifest {
                    name: "mixed".into(),
                    namespace: "default".into(),
                    request_id: "mixed-1".into(),
                    cohorts: vec![cohort("small"), cohort("large")],
                    submitted_at_epoch_secs: 0,
                },
                || {
                    let id = next;
                    next += 1;
                    id
                },
            )
            .unwrap();
        let n = NodeId::new("n1");
        arrays
            .apply(
                &sync(
                    2,
                    vec![],
                    vec![(n.clone(), IndexRangeSet::from_range(0..=0))],
                ),
                || panic!("sync allocated ID"),
            )
            .unwrap();
        arrays
            .apply(
                &TaskArrayWrite::Sync {
                    batch_id: 2,
                    now_epoch_secs: 100,
                    results: vec![(n.clone(), finished(0, 1, 1))],
                    grants: vec![],
                },
                || unreachable!(),
            )
            .unwrap();
        registered(&mut arrays, &register(1, 1, 4200), 10);
        assert!(
            arrays.get(2).is_some(),
            "early profile pruned while parent was active"
        );
        arrays
            .apply(
                &sync(
                    3,
                    vec![],
                    vec![(n.clone(), IndexRangeSet::from_range(0..=0))],
                ),
                || unreachable!(),
            )
            .unwrap();
        arrays
            .apply(
                &TaskArrayWrite::Sync {
                    batch_id: 3,
                    now_epoch_secs: 5000,
                    results: vec![(n, finished(0, 1, 1))],
                    grants: vec![],
                },
                || unreachable!(),
            )
            .unwrap();
        registered(&mut arrays, &register(1, 1, 8500), 11);
        assert!(arrays.manifest(1).is_some());
        assert!(arrays.get(2).is_some());
        registered(&mut arrays, &register(1, 1, 8601), 12);
        assert!(arrays.manifest(1).is_none());
        assert!(arrays.get(2).is_none());
        assert!(arrays.get(3).is_none());
    }

    #[test]
    fn manifest_cohort_with_misspelt_policy_key_is_refused() {
        let good = "name='mixed'\n[[cohort]]\nname='small'\ncount=4\ntask_timeout_secs=30\n[cohort.template]\nruntime='process'\nexec='/bin/true'";
        let parsed: crate::bun::task_array_api::TaskManifestRequest = toml::from_str(good).unwrap();
        assert_eq!(parsed.cohort[0].spec.task_timeout_secs, 30);
        for typo in ["task_timeout = 30", "max_attempt = 1", "concurrency = 4"] {
            let source = good.replace("task_timeout_secs=30", typo);
            let error = toml::from_str::<crate::bun::task_array_api::TaskManifestRequest>(&source)
                .unwrap_err()
                .to_string();
            let key = typo.split(' ').next().unwrap();
            assert!(error.contains(key), "{typo}: {error}");
        }
        // The JSON API refuses the same typo.
        let json = serde_json::json!({"name":"mixed","cohort":[{"name":"small","count":4,
            "max_attempt":1,"template":{"runtime":"process","exec":"/bin/true"}}]});
        assert!(
            serde_json::from_value::<crate::bun::task_array_api::TaskManifestRequest>(json)
                .is_err()
        );
    }

    #[test]
    fn manifest_cohort_round_trips_every_policy_field() {
        let cohort = ManifestCohort {
            name: "small".into(),
            spec: TaskArraySpec {
                count: 9,
                chunk_size: 3,
                max_attempts: 2,
                max_failed_indexes: Some(1),
                task_timeout_secs: 0,
                per_node_concurrency: Some(4),
            },
            template: *template(),
        };
        let encoded = serde_json::to_value(&cohort).unwrap();
        // Flat on the wire, like the TOML a person writes.
        assert_eq!(encoded["per_node_concurrency"], 4);
        assert_eq!(
            serde_json::from_value::<ManifestCohort>(encoded).unwrap(),
            cohort
        );
    }

    fn manifest_write(request_id: &str, count: u32) -> TaskArrayWrite {
        TaskArrayWrite::RegisterManifest {
            name: "mixed".into(),
            namespace: "default".into(),
            request_id: request_id.into(),
            cohorts: vec![ManifestCohort {
                name: "small".into(),
                spec: TaskArraySpec::with_count(count),
                template: *template(),
            }],
            submitted_at_epoch_secs: 0,
        }
    }

    #[test]
    fn manifest_retry_with_same_key_returns_the_existing_runs() {
        let mut arrays = TaskArrays::default();
        let mut next = 0;
        let mut allocate = || {
            next += 1;
            next
        };
        let first = arrays
            .apply(&manifest_write("retry-1", 4), &mut allocate)
            .unwrap();
        let before = arrays.clone();
        assert_eq!(
            arrays
                .registration_ids(&manifest_write("retry-1", 4))
                .unwrap(),
            0
        );
        let retry = arrays
            .apply(&manifest_write("retry-1", 4), &mut allocate)
            .unwrap();
        assert_eq!(retry, first);
        assert_eq!(arrays, before, "a retry admits nothing new");
        // Changed content under the same key is refused, not silently merged.
        let error = arrays
            .apply(&manifest_write("retry-1", 5), &mut allocate)
            .unwrap_err();
        assert!(error.to_string().contains("different work"), "{error}");
        // A new key is a new submission.
        let other = arrays
            .apply(&manifest_write("retry-2", 4), &mut allocate)
            .unwrap();
        assert_ne!(other, first);
    }

    fn preview_copies() -> usize {
        PREVIEW_COPIES.with(std::cell::Cell::get)
    }

    #[test]
    fn admitting_one_job_copies_the_store_at_most_once() {
        let mut arrays = TaskArrays::default();
        let write = job_put(
            "default",
            "work",
            None,
            Some(super::super::job::RunTrigger::Manual {
                request_id: "r1".into(),
            }),
            10,
        );
        let before = preview_copies();
        // As the state machine does: plan the ids, then apply.
        assert_eq!(arrays.planned_ids(&write).unwrap(), 1);
        assert!(matches!(
            arrays.apply(&write, counter()).unwrap(),
            TaskArrayApplied::Registered { batch_id: 1 }
        ));
        let copies = preview_copies() - before;
        assert!(
            copies <= 1,
            "admitting one job copied the store {copies} times"
        );
    }

    /// Serialise and decode the store, as a snapshot or `jobs.json` does.
    /// Whatever `apply` produces must come back (#2365).
    fn assert_reopens(arrays: &TaskArrays) {
        let bytes = serde_json::to_vec(arrays).unwrap();
        let reopened: TaskArrays = serde_json::from_slice(&bytes)
            .unwrap_or_else(|error| panic!("the store wrote state it can't read back: {error}"));
        assert_eq!(&reopened, arrays);
    }

    fn deploy_begin(i: u64) -> TaskArrayWrite {
        TaskArrayWrite::DeployBegin {
            declared_images: Default::default(),
            operation_id: format!("{i:032x}"),
            config: Box::new(
                crate::config::Config::parse(&format!("[app.web-{i}]\nimage='web:v1'")).unwrap(),
            ),
            now_epoch_secs: 100 + i,
        }
    }

    /// Commit and release a deployment with no jobs: nothing to wait for.
    fn deploy_settle(arrays: &mut TaskArrays, i: u64) {
        arrays
            .apply(
                &TaskArrayWrite::DeployCommitted {
                    operation_id: format!("{i:032x}"),
                    now_epoch_secs: 100 + i,
                },
                || 0,
            )
            .unwrap();
        arrays
            .apply(
                &TaskArrayWrite::DeployRelease {
                    operation_id: format!("{i:032x}"),
                },
                || 0,
            )
            .unwrap();
    }

    #[test]
    fn completed_receipts_stay_within_decoder_bound() {
        let mut arrays = TaskArrays::default();
        for i in 0..20 {
            arrays.apply(&deploy_begin(i), || 0).unwrap();
            deploy_settle(&mut arrays, i);
            assert_reopens(&arrays);
        }
        // Two applies overlap: the second begins before the first settles.
        arrays.apply(&deploy_begin(20), || 0).unwrap();
        arrays.apply(&deploy_begin(21), || 0).unwrap();
        deploy_settle(&mut arrays, 20);
        assert_reopens(&arrays);
        deploy_settle(&mut arrays, 21);
        assert_reopens(&arrays);
        let completed = arrays
            .deployments()
            .filter(|(_, record)| record.completed)
            .count();
        assert_eq!(completed, MAX_COMPLETED_DEPLOYMENTS);
        // The newest receipts are the ones kept.
        assert!(arrays.deployments.contains_key(&format!("{:032x}", 21)));
    }

    #[test]
    fn active_manifests_across_namespaces_stay_within_decoder_bound() {
        let mut arrays = TaskArrays::default();
        let mut ids = counter();
        for i in 0..85 {
            let mut write = manifest_write(&format!("m-{i}"), 4);
            if let TaskArrayWrite::RegisterManifest { namespace, .. } = &mut write {
                *namespace = if i < 64 { "team-a" } else { "team-b" }.into();
            }
            arrays.apply(&write, &mut ids).unwrap();
        }
        assert_reopens(&arrays);
    }

    /// Register a finite batch of `size` jobs at `at`: `j63` in namespace
    /// `keep` and the rest in `default`. Cancel every job but `j63`, so the
    /// running `j63` keeps the whole batch retained.
    fn register_running_batch(
        arrays: &mut TaskArrays,
        ids: &mut impl FnMut() -> u64,
        request_id: &str,
        size: usize,
        at: u64,
    ) -> Result<u64, TaskArrayStoreError> {
        let jobs = (0..size - 1)
            .map(|n| (format!("j{n}"), "default"))
            .chain([("j63".to_string(), "keep")])
            .map(|(name, namespace)| {
                let mut spec = *template();
                spec.namespace = Some(namespace.into());
                (name, spec)
            })
            .collect();
        let write = TaskArrayWrite::RegisterJobs {
            declared_images: Default::default(),
            request_id: request_id.into(),
            jobs,
            submitted_at_epoch_secs: at,
        };
        let TaskArrayApplied::Registered { batch_id } = arrays.apply(&write, &mut *ids)? else {
            panic!("a finite batch registers");
        };
        let children: Vec<_> = arrays.manifest(batch_id).unwrap().cohorts.clone();
        for (name, child) in children {
            if name == "j63" {
                continue;
            }
            arrays
                .apply(
                    &TaskArrayWrite::Cancel {
                        batch_id: child,
                        now_epoch_secs: at + 1,
                    },
                    || 0,
                )
                .unwrap();
        }
        Ok(batch_id)
    }

    #[test]
    fn arrays_retained_by_running_batches_stay_within_decoder_bound() {
        use sha2::{Digest, Sha256};
        const LAST: usize = 2;
        let mut arrays = TaskArrays::default();
        let mut ids = counter();
        // One real batch of the largest size, then copies of it written
        // straight into the store under fresh IDs and request identities,
        // until only `LAST` arrays fit. Registering every batch through
        // `apply` reaches the same state, but takes seconds in a debug build
        // and ran past nextest's limit under coverage (#2563).
        let first = register_running_batch(&mut arrays, &mut ids, "r-0", MAX_FINITE_BATCH_JOBS, 10)
            .unwrap();
        let manifest = arrays.manifests[&first].clone();
        for k in 1.. {
            let room = MAX_ARRAYS - LAST - arrays.arrays.len();
            if room == 0 {
                break;
            }
            let request_id = format!("r-{k}");
            let mut copy = manifest.clone();
            copy.name = format!(
                "jobs-{}",
                &hex::encode(Sha256::digest(request_id.as_bytes()))[..32]
            );
            // A partial copy still holds the running `j63`.
            let (running, cancelled): (Vec<_>, Vec<_>) = copy
                .cohorts
                .into_iter()
                .partition(|(name, _)| name == "j63");
            copy.cohorts = running
                .into_iter()
                .chain(cancelled.into_iter().take(room - 1))
                .collect();
            for (_, child) in &mut copy.cohorts {
                let id = ids();
                let record = arrays.arrays[child].clone();
                let mut run = arrays.jobs.run(*child).unwrap().clone();
                run.trigger = crate::meat::job::RunTrigger::Manual {
                    request_id: request_id.clone(),
                };
                arrays.arrays.insert(id, record);
                arrays.jobs.record_run(id, run);
                *child = id;
            }
            copy.request = Some((request_id, manifest.request.clone().unwrap().1));
            arrays.manifests.insert(ids(), copy);
        }

        // The last batch that fits goes through `apply`, leaving the store
        // exactly at the bound with every array retained by a running batch.
        register_running_batch(&mut arrays, &mut ids, "last", LAST, 10).unwrap();
        assert_eq!(arrays.arrays.len(), MAX_ARRAYS);

        // Nothing more fits. Another finite batch meets the job-run cap,
        // which equals `MAX_ARRAYS`; a manifest, which adds no job runs,
        // meets the array cap #2365 added.
        assert!(register_running_batch(&mut arrays, &mut ids, "over", LAST, 12).is_err());
        let mut extra = manifest_write("extra", 4);
        if let TaskArrayWrite::RegisterManifest {
            submitted_at_epoch_secs,
            ..
        } = &mut extra
        {
            *submitted_at_epoch_secs = 12;
        }
        assert!(matches!(
            arrays.apply(&extra, &mut ids),
            Err(TaskArrayStoreError::TooManyArrays { .. })
        ));
        assert_eq!(arrays.arrays.len(), MAX_ARRAYS);
        assert_reopens(&arrays);
    }

    /// Generated lifecycles through the store's own transitions (#1060): the
    /// writes a leader and the API commit, in any order, with the invariants
    /// every replica relies on checked after each one.
    mod lifecycle {
        use super::super::super::job::{
            CronPolicy, JobDefinition, JobWrite, MissedRunPolicy, OverlapPolicy, RunTrigger,
        };
        use super::super::super::task_array_state::{NodeSlots, plan_grants};
        use super::*;
        use proptest::prelude::*;

        const NODES: [&str; 3] = ["n1", "n2", "n3"];
        const NAMESPACE: &str = "default";
        /// The manual job every request names.
        const JOB: &str = "work";
        /// The scheduled job.
        const SCHEDULED: &str = "nightly";
        /// Short, so generated sequences see runs pruned.
        const RETENTION_SECS: u64 = 120;
        const START: u64 = 600_000;

        /// How stale a generated completion is.
        #[derive(Debug, Clone, Copy)]
        enum Report {
            /// From the holder, at the current grant attempt.
            Current,
            /// From the holder, at another attempt.
            OtherAttempt,
            /// From a node that doesn't hold the chunk.
            OtherNode,
        }

        #[derive(Debug, Clone)]
        enum Step {
            /// A manual run under an `Idempotency-Key`; `variant` picks its content.
            Request {
                key: u8,
                variant: u8,
            },
            /// Define (or redefine) the scheduled job.
            Schedule {
                forbid_overlap: bool,
            },
            /// The leader observes the current minute and fires the schedule.
            Fire,
            /// One leader tick of grants for every active run.
            Grant,
            Complete {
                run: usize,
                node: usize,
                pick: usize,
                report: Report,
            },
            /// A node went quiet.
            Lose {
                run: usize,
                node: usize,
            },
            /// A node's outcome couldn't be established.
            Unknown {
                run: usize,
                node: usize,
            },
            /// An operator acknowledges replay, with the current or a wrong digest.
            Replay {
                run: usize,
                node: usize,
                current: bool,
            },
            Cancel {
                run: usize,
            },
            Advance {
                secs: u16,
            },
            Prune,
            /// Serialise and reopen, as a snapshot or the standalone store does.
            Reopen,
            /// `relish apply` with one app and no jobs; `settle` commits and
            /// releases it at once, otherwise it stays unsettled.
            Deploy {
                key: u8,
                settle: bool,
            },
            /// `relish batch submit` with this many profiles.
            Manifest {
                key: u8,
                profiles: u8,
            },
            /// `relish batch FILE` with this many named jobs.
            Jobs {
                key: u8,
                count: u8,
            },
        }

        fn step() -> impl Strategy<Value = Step> {
            let report = prop_oneof![
                3 => Just(Report::Current),
                1 => Just(Report::OtherAttempt),
                1 => Just(Report::OtherNode),
            ];
            prop_oneof![
                3 => (0u8..4, 0u8..3).prop_map(|(key, variant)| Step::Request { key, variant }),
                1 => any::<bool>().prop_map(|forbid_overlap| Step::Schedule { forbid_overlap }),
                2 => Just(Step::Fire),
                4 => Just(Step::Grant),
                6 => (0usize..8, 0usize..3, 0usize..8, report).prop_map(
                    |(run, node, pick, report)| Step::Complete { run, node, pick, report }
                ),
                1 => (0usize..8, 0usize..3).prop_map(|(run, node)| Step::Lose { run, node }),
                1 => (0usize..8, 0usize..3).prop_map(|(run, node)| Step::Unknown { run, node }),
                1 => (0usize..8, 0usize..3, any::<bool>())
                    .prop_map(|(run, node, current)| Step::Replay { run, node, current }),
                1 => (0usize..8).prop_map(|run| Step::Cancel { run }),
                2 => (0u16..200).prop_map(|secs| Step::Advance { secs }),
                1 => Just(Step::Prune),
                1 => Just(Step::Reopen),
                2 => (0u8..48, any::<bool>()).prop_map(|(key, settle)| Step::Deploy { key, settle }),
                1 => (0u8..8, 1u8..4).prop_map(|(key, profiles)| Step::Manifest { key, profiles }),
                1 => (0u8..8, 1u8..4).prop_map(|(key, count)| Step::Jobs { key, count }),
            ]
        }

        /// Request content: the task count and whether lost work replays
        /// on its own. Changing either changes the request.
        fn definition(variant: u8) -> JobDefinition {
            let mut definition = JobDefinition::from_spec(*template());
            definition.tasks = TaskArraySpec {
                chunk_size: 2,
                ..TaskArraySpec::with_count([5, 5, 9][usize::from(variant % 3)])
            };
            definition.replay_unknown = variant == 1;
            definition
        }

        fn scheduled(forbid_overlap: bool) -> JobDefinition {
            let mut definition = definition(0);
            definition.cron = Some(CronPolicy {
                expression: "* * * * *".into(),
                overlap: if forbid_overlap {
                    OverlapPolicy::Forbid
                } else {
                    OverlapPolicy::Allow
                },
                missed: MissedRunPolicy::Skip,
            });
            definition
        }

        /// What the model expects of the store, kept beside it.
        #[derive(Default)]
        struct Model {
            /// Allocator high-water mark: every id ever handed out.
            next_id: u64,
            /// Each request key's run and the content it was accepted with.
            requests: BTreeMap<u8, (u64, u8)>,
            /// Tasks each run has had accepted as succeeded.
            succeeded: BTreeMap<u64, u64>,
            /// Runs seen terminal; they must stay so while retained.
            terminal: BTreeSet<u64>,
        }

        use std::collections::BTreeSet;

        /// Apply `write` as a replica does. A refusal must leave the store
        /// exactly as it was and must not take an id.
        fn apply(
            store: &mut TaskArrays,
            model: &mut Model,
            write: &TaskArrayWrite,
        ) -> Result<TaskArrayApplied, TaskArrayStoreError> {
            let before = store.clone();
            let mut allocated = 0;
            let next = &mut model.next_id;
            let result = store.apply(write, || {
                allocated += 1;
                *next += 1;
                *next
            });
            if result.is_err() {
                assert_eq!(*store, before, "a refused {write:?} changed the store");
                assert_eq!(allocated, 0, "a refused write took an id");
            }
            result
        }

        fn pick(store: &TaskArrays, run: usize) -> Option<u64> {
            let ids = store.ids();
            (!ids.is_empty()).then(|| ids[run % ids.len()])
        }

        fn unknown_owners(store: &TaskArrays, id: u64) -> BTreeSet<NodeId> {
            store
                .jobs()
                .run(id)
                .map(|run| run.unknown_owners.clone())
                .unwrap_or_default()
        }

        /// What every replica relies on, whatever happened before.
        fn check(store: &TaskArrays, model: &mut Model) {
            let mut triggers = BTreeSet::new();
            for (id, record) in store.iter() {
                let summary = record.state.summary();
                assert_eq!(
                    summary.succeeded
                        + summary.failed
                        + summary.not_run
                        + summary.queued
                        + summary.held,
                    summary.total,
                    "run {id} lost or duplicated tasks"
                );
                assert_eq!(
                    summary.succeeded,
                    model.succeeded.get(&id).copied().unwrap_or(0),
                    "run {id} counted a result the model didn't accept"
                );
                record.state.validate_snapshot().unwrap();
                if summary.status.is_terminal() {
                    model.terminal.insert(id);
                } else {
                    assert!(
                        !model.terminal.contains(&id),
                        "run {id} left a terminal state"
                    );
                }
                let owners = unknown_owners(store, id);
                for owner in &owners {
                    assert!(
                        record.state.held_by(owner).is_some(),
                        "run {id}: unknown owner {owner} no longer holds its grant"
                    );
                }
                if let Some(run) = store.jobs().run(id) {
                    assert!(
                        triggers.insert(serde_json::to_string(&(&run.name, &run.trigger)).unwrap()),
                        "two runs share {:?}",
                        run.trigger
                    );
                }
            }
            for (key, (id, _)) in &model.requests {
                if let Some(run) = store.jobs().run(*id) {
                    assert_eq!(
                        run.trigger,
                        RunTrigger::Manual {
                            request_id: format!("key-{key}")
                        }
                    );
                }
            }
            assert!(store.ids().iter().all(|id| *id <= model.next_id));
        }

        fn run_step(store: &mut TaskArrays, model: &mut Model, now: &mut u64, step: Step) {
            let nodes: Vec<NodeSlots> = NODES
                .iter()
                .zip([2, 4, 1])
                .map(|(name, slots)| NodeSlots {
                    node: node(name),
                    slots,
                })
                .collect();
            match step {
                Step::Request { key, variant } => {
                    let write = TaskArrayWrite::Job(Box::new(JobWrite::Put {
                        name: JOB.into(),
                        namespace: NAMESPACE.into(),
                        definition: Box::new(definition(variant)),
                        trigger: Some(RunTrigger::Manual {
                            request_id: format!("key-{key}"),
                        }),
                        now_epoch_secs: *now,
                    }));
                    let retained = model
                        .requests
                        .get(&key)
                        .copied()
                        .filter(|(id, _)| store.jobs().run(*id).is_some());
                    let fenced = store.active().any(|(id, _)| {
                        store.jobs().run(id).is_some_and(|run| run.name == JOB)
                            && !unknown_owners(store, id).is_empty()
                    });
                    let before = model.next_id;
                    let result = apply(store, model, &write);
                    match retained {
                        // A retry finds the same run.
                        Some((id, accepted)) if accepted == variant => {
                            assert_eq!(result, Ok(TaskArrayApplied::Registered { batch_id: id }))
                        }
                        // The same key never names different work.
                        Some(_) => assert!(result.is_err(), "changed request admitted"),
                        None if fenced => {
                            assert!(result.is_err(), "admitted past an unknown outcome")
                        }
                        None => {
                            assert_eq!(
                                result,
                                Ok(TaskArrayApplied::Registered {
                                    batch_id: before + 1
                                }),
                                "a new request gets the next identity"
                            );
                            model.requests.insert(key, (before + 1, variant));
                        }
                    }
                }
                Step::Schedule { forbid_overlap } => {
                    let write = TaskArrayWrite::Job(Box::new(JobWrite::Put {
                        name: SCHEDULED.into(),
                        namespace: NAMESPACE.into(),
                        definition: Box::new(scheduled(forbid_overlap)),
                        trigger: None,
                        now_epoch_secs: *now,
                    }));
                    assert_eq!(
                        apply(store, model, &write),
                        Ok(TaskArrayApplied::JobRecorded)
                    );
                }
                Step::Fire => {
                    let minute = i64::try_from(*now / 60).unwrap();
                    apply(store, model, &TaskArrayWrite::CronObserve { minute }).unwrap();
                    let Some(record) = store.jobs().definition(NAMESPACE, SCHEDULED) else {
                        return;
                    };
                    let (revision, claimed) = (
                        record.revision,
                        record
                            .last_observed_minute
                            .is_some_and(|seen| seen >= minute),
                    );
                    let forbids_overlap = record
                        .definition
                        .cron
                        .as_ref()
                        .is_some_and(|cron| cron.overlap == OverlapPolicy::Forbid);
                    let fenced = store.iter().any(|(id, _)| {
                        store.jobs().run(id).is_some_and(|run| {
                            run.name == SCHEDULED && !run.unknown_owners.is_empty()
                        })
                    });
                    let overlapping = forbids_overlap
                        && store.active().any(|(_, record)| record.name == SCHEDULED);
                    let before = model.next_id;
                    let write = TaskArrayWrite::Job(Box::new(JobWrite::Fire {
                        name: SCHEDULED.into(),
                        namespace: NAMESPACE.into(),
                        revision,
                        minute,
                        now_epoch_secs: *now,
                    }));
                    let result = apply(store, model, &write);
                    if claimed {
                        // A minute fires once, however often the leader asks.
                        assert_eq!(result, Ok(TaskArrayApplied::JobRecorded));
                        assert_eq!(model.next_id, before);
                    }
                    if fenced {
                        // An unknown outcome blocks the next occurrence.
                        assert_eq!(model.next_id, before, "fired past an unknown outcome");
                    }
                    if overlapping {
                        assert_eq!(model.next_id, before, "fired over a forbidden overlap");
                    }
                    if !claimed && !fenced && !overlapping {
                        // Nothing holds the occurrence back, so it runs, or
                        // it's recorded as skipped for want of room.
                        let skipped = store
                            .jobs()
                            .definition(NAMESPACE, SCHEDULED)
                            .and_then(|record| record.skipped.as_ref())
                            .is_some_and(|skip| skip.minute == minute);
                        assert!(
                            matches!(result, Ok(TaskArrayApplied::Registered { .. })) || skipped,
                            "a free occurrence neither ran nor was skipped: {result:?}"
                        );
                        if !skipped {
                            assert_eq!(model.next_id, before + 1);
                        }
                    }
                }
                Step::Grant => {
                    let writes: Vec<TaskArrayWrite> = store
                        .active()
                        .filter_map(|(id, record)| {
                            let lookahead =
                                store.jobs().run(id).is_none_or(|run| run.replay_unknown);
                            let grants = plan_grants(&record.state, &nodes, lookahead);
                            (!grants.is_empty()).then(|| TaskArrayWrite::Sync {
                                now_epoch_secs: *now,
                                batch_id: id,
                                results: Vec::new(),
                                grants,
                            })
                        })
                        .collect();
                    if writes.is_empty() {
                        return;
                    }
                    assert_eq!(
                        apply(store, model, &TaskArrayWrite::Tick { writes }),
                        Ok(TaskArrayApplied::Ticked {
                            refused: Vec::new()
                        })
                    );
                }
                Step::Complete {
                    run,
                    node: which,
                    pick: chosen,
                    report,
                } => {
                    let Some(id) = pick(store, run) else { return };
                    let holder = node(NODES[which]);
                    let state = &store.get(id).unwrap().state;
                    let held: Vec<u32> = state
                        .held_by(&holder)
                        .map(|set| set.iter().collect())
                        .unwrap_or_default();
                    let Some(&chunk) = held.get(chosen % held.len().max(1)) else {
                        return;
                    };
                    let current = state.attempt_of(ChunkId(chunk));
                    let range = state.spec.chunk_range(ChunkId(chunk)).unwrap();
                    let tasks = range.end() - range.start() + 1;
                    let (reporter, attempt) = match report {
                        Report::Current => (holder, current),
                        Report::OtherAttempt if current > 1 => (holder, current - 1),
                        Report::OtherAttempt => (holder, current + 1),
                        Report::OtherNode => (node(NODES[(which + 1) % NODES.len()]), current),
                    };
                    let write = sync(
                        id,
                        vec![(reporter, finished(chunk, attempt, tasks))],
                        vec![],
                    );
                    let accepted = matches!(report, Report::Current);
                    assert_eq!(
                        apply(store, model, &write),
                        Ok(TaskArrayApplied::Synced {
                            results_applied: u32::from(accepted),
                            results_refused: u32::from(!accepted),
                            grants_applied: 0,
                            grants_refused: 0,
                        })
                    );
                    if accepted {
                        *model.succeeded.entry(id).or_default() += u64::from(tasks);
                    }
                }
                Step::Lose { run, node: which } => {
                    let Some(id) = pick(store, run) else { return };
                    let lost = node(NODES[which]);
                    let needs_acknowledgement =
                        store.jobs().run(id).is_some_and(|run| !run.replay_unknown);
                    let write = TaskArrayWrite::Requeue {
                        batch_id: id,
                        node: lost.clone(),
                        now_epoch_secs: *now,
                    };
                    let result = apply(store, model, &write);
                    if needs_acknowledgement {
                        assert!(
                            result.is_err(),
                            "lost work replayed without acknowledgement"
                        );
                    } else {
                        assert!(result.is_ok());
                        assert!(store.get(id).unwrap().state.held_by(&lost).is_none());
                    }
                }
                Step::Unknown { run, node: which } => {
                    let Some(id) = pick(store, run) else { return };
                    let owner = node(NODES[which]);
                    let holds = store.get(id).unwrap().state.held_by(&owner).is_some();
                    let result = apply(
                        store,
                        model,
                        &TaskArrayWrite::Unknown {
                            batch_id: id,
                            node: owner.clone(),
                        },
                    );
                    if holds && store.jobs().run(id).is_some() {
                        assert!(result.is_ok());
                        assert!(unknown_owners(store, id).contains(&owner));
                    } else {
                        assert!(result.is_err());
                    }
                }
                Step::Replay {
                    run,
                    node: which,
                    current,
                } => {
                    let Some(id) = pick(store, run) else { return };
                    let owner = node(NODES[which]);
                    let unknown = unknown_owners(store, id).contains(&owner);
                    let grant_digest = if current {
                        store.owner_fingerprint(id, &owner).unwrap_or_default()
                    } else {
                        "0".repeat(64)
                    };
                    let result = apply(
                        store,
                        model,
                        &TaskArrayWrite::Replay {
                            batch_id: id,
                            node: owner.clone(),
                            grant_digest,
                            now_epoch_secs: *now,
                        },
                    );
                    if unknown && current {
                        assert!(result.is_ok());
                        assert!(!unknown_owners(store, id).contains(&owner));
                        assert!(store.get(id).unwrap().state.held_by(&owner).is_none());
                    } else {
                        assert!(result.is_err(), "replay without a current acknowledgement");
                    }
                }
                Step::Cancel { run } => {
                    let Some(id) = pick(store, run) else { return };
                    let write = TaskArrayWrite::Cancel {
                        batch_id: id,
                        now_epoch_secs: *now,
                    };
                    assert_eq!(apply(store, model, &write), Ok(TaskArrayApplied::Cancelled));
                    assert!(store.get(id).unwrap().state.stop_reason().is_some());
                }
                Step::Advance { secs } => *now += u64::from(secs),
                Step::Prune => {
                    let active: Vec<u64> = store.active().map(|(id, _)| id).collect();
                    let write = TaskArrayWrite::Prune {
                        now_epoch_secs: *now,
                        retention_secs: RETENTION_SECS,
                    };
                    apply(store, model, &write).unwrap();
                    for id in active {
                        assert!(store.get(id).is_some(), "pruned active run {id}");
                    }
                }
                Step::Reopen => {
                    let bytes = serde_json::to_vec(&*store).unwrap();
                    let reopened: TaskArrays = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(reopened, *store, "reopening changed the store");
                    *store = reopened;
                }
                Step::Deploy { key, settle } => {
                    let operation_id = format!("{key:032x}");
                    let config =
                        crate::config::Config::parse(&format!("[app.web-{key}]\nimage='web:v1'"))
                            .unwrap();
                    let begin = TaskArrayWrite::DeployBegin {
                        declared_images: Default::default(),
                        operation_id: operation_id.clone(),
                        config: Box::new(config),
                        now_epoch_secs: *now,
                    };
                    // Keys never exceed the unsettled cap, and each names its
                    // own app, so a new one or a retry is always admitted.
                    apply(store, model, &begin).unwrap();
                    if settle {
                        let committed = TaskArrayWrite::DeployCommitted {
                            operation_id: operation_id.clone(),
                            now_epoch_secs: *now,
                        };
                        apply(store, model, &committed).unwrap();
                        let release = TaskArrayWrite::DeployRelease { operation_id };
                        apply(store, model, &release).unwrap();
                    }
                }
                Step::Manifest { key, profiles } => {
                    let write = TaskArrayWrite::RegisterManifest {
                        name: "mixed".into(),
                        namespace: "batch".into(),
                        request_id: format!("manifest-{key}"),
                        cohorts: (0..profiles)
                            .map(|profile| ManifestCohort {
                                name: format!("p{profile}"),
                                spec: TaskArraySpec {
                                    chunk_size: 2,
                                    ..TaskArraySpec::with_count(3)
                                },
                                template: *template(),
                            })
                            .collect(),
                        submitted_at_epoch_secs: *now,
                    };
                    // A retry with other content is refused; capacity may refuse too.
                    let _ = apply(store, model, &write);
                }
                Step::Jobs { key, count } => {
                    let write = TaskArrayWrite::RegisterJobs {
                        declared_images: Default::default(),
                        request_id: format!("jobs-{key}"),
                        jobs: (0..count)
                            .map(|n| {
                                let mut spec = *template();
                                spec.namespace = Some("batch".into());
                                (format!("finite-{n}"), spec)
                            })
                            .collect(),
                        submitted_at_epoch_secs: *now,
                    };
                    let _ = apply(store, model, &write);
                }
            }
        }

        proptest! {
            #[test]
            fn generated_lifecycles_keep_identity_conservation_and_fences(
                steps in proptest::collection::vec(step(), 1..80),
            ) {
                let mut store = TaskArrays::default();
                let mut model = Model::default();
                let mut now = START;
                for step in steps {
                    run_step(&mut store, &mut model, &mut now, step);
                    check(&store, &mut model);
                }
            }
        }
    }

    /// The #1032 day run: 2,000,000,000 host-job tasks in 24 hours on three
    /// nodes, as the biggest arrays the API accepts, one every 12 minutes.
    /// Each array's counters stay within its own count, the cluster-wide sum
    /// is a `u64`, and retention keeps only the last hour of finished runs
    /// however many the day finishes.
    #[test]
    fn a_two_billion_task_day_counts_every_task_and_keeps_only_the_last_hour() {
        use crate::meat::task_array::{MAX_CHUNK_SIZE, MAX_TASK_COUNT};
        const DAY: u64 = 2_000_000_000;
        let chunks = MAX_TASK_COUNT / MAX_CHUNK_SIZE;
        let runs = DAY.div_ceil(u64::from(MAX_TASK_COUNT));
        let nodes = [node("a"), node("b"), node("c")];
        let mut arrays = TaskArrays::default();
        let mut succeeded = 0u64;
        let mut peak_terminal = 0;
        let mut peak_bytes = 0;
        for run in 0..runs {
            let at = run * 720;
            let id = registered(
                &mut arrays,
                &register(MAX_TASK_COUNT, MAX_CHUNK_SIZE, at),
                run + 1,
            );
            let mut held = [
                IndexRangeSet::new(),
                IndexRangeSet::new(),
                IndexRangeSet::new(),
            ];
            for chunk in 0..chunks {
                held[chunk as usize % 3].insert(chunk);
            }
            let granted = TaskArrayWrite::Sync {
                now_epoch_secs: at,
                batch_id: id,
                results: Vec::new(),
                grants: nodes.iter().cloned().zip(held).collect(),
            };
            arrays.apply(&granted, || 0).unwrap();
            let results = (0..chunks)
                .map(|chunk| {
                    (
                        nodes[chunk as usize % 3].clone(),
                        finished(chunk, 1, MAX_CHUNK_SIZE),
                    )
                })
                .collect();
            let retired = TaskArrayWrite::Sync {
                now_epoch_secs: at + 600,
                batch_id: id,
                results,
                grants: Vec::new(),
            };
            arrays.apply(&retired, || 0).unwrap();
            let summary = arrays.get(id).unwrap().state.summary();
            assert_eq!(summary.status, TaskArrayStatus::Succeeded);
            assert_eq!(summary.succeeded, u64::from(MAX_TASK_COUNT));
            succeeded += summary.succeeded;
            let terminal = arrays
                .iter()
                .filter(|(_, record)| record.state.status().is_terminal())
                .count();
            peak_terminal = peak_terminal.max(terminal);
            peak_bytes = peak_bytes.max(serde_json::to_vec(&arrays).unwrap().len());
        }
        assert!(succeeded >= DAY, "{succeeded} succeeded");
        assert_eq!(succeeded, runs * u64::from(MAX_TASK_COUNT));
        // An hour's window at one run every 12 minutes holds five or six
        // finished runs, far under the cap, and the state stays small.
        assert!(peak_terminal <= 7, "{peak_terminal} finished runs kept");
        assert!(peak_terminal <= MAX_TERMINAL_ARRAYS);
        assert!(peak_bytes < 256 * 1024, "{peak_bytes} bytes of state");
    }
}
