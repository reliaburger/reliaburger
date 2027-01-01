//! Running a selection of cases and turning it into a report.
//!
//! The runner owns three things a case body must never have to think about:
//! **parallelism** (cases run concurrently, bounded so a big cluster isn't
//! stampeded), **timeouts** (a wedged case fails with a message rather than
//! hanging the run), and **teardown** (attempted after every case, with a
//! separate confirmed, failed or unknown outcome). Keeping those here is what lets a case body be a plain
//! `async fn` that applies some config and asserts.
//!
//! Nothing here uses `tokio`'s paused clock. Combining `start_paused` with
//! `tokio::spawn` is a standing trap in this codebase — a spawned task can
//! advance the virtual clock out from under the driver — so the runner is
//! timed against the real one, with small durations in tests.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::bun::capabilities::{CapabilityState, ClusterCapabilities};
use crate::relish::client::BunClient;

use super::context::{PeerNamespace, TestContext};
use super::deadline::Deadline;
use super::lease::LeaseScope;
use super::registry::{CaseError, TestCase};
use super::report::{
    CleanupOutcome, EvidenceKind, TestCaseResult, TestEvidence, TestGroup, TestOutcome,
    TestProfile, TestReport, UnknownKind,
};

/// Teardown time beyond the lease release: reversing owned faults and
/// checking independently that the runtime holds nothing of the case's.
const TEARDOWN_MARGIN: Duration = Duration::from_secs(30);

/// How long teardown gets before the runner records that cleanup is unknown:
/// the lease release's own budget, which is the product's bound for an owner
/// to retire what the lease held, plus [`TEARDOWN_MARGIN`]. A hung agent must
/// not wedge the whole run, but lack of cleanup evidence must not disappear
/// behind a green case result either.
fn teardown_timeout() -> Duration {
    crate::relish::client::lease_release_budget() + TEARDOWN_MARGIN
}

/// How long the runner spends recording a failing case's state before its
/// teardown (#2131). Each read inside gets less (see
/// [`CAPTURE_READ_BUDGET`](super::context::CAPTURE_READ_BUDGET)), so one hung
/// node costs its read, not the whole capture.
const CAPTURE_BUDGET: Duration = Duration::from_secs(15);

/// How long lease creation keeps retrying a 503 "retry shortly": long enough
/// to ride out a council leader change, which answers with exactly that while
/// no leader is known (#510). The case deadline still bounds the whole wait.
const LEASE_RETRY_WINDOW: Duration = Duration::from_secs(30);

/// Pause between lease creation attempts while the cluster has no leader.
const LEASE_RETRY_PAUSE: Duration = Duration::from_millis(250);

/// Whether a lease refusal is the server's "no leader yet, retry shortly"
/// answer. Nothing was created, so asking again is safe.
fn lease_refusal_is_transient(error: &crate::relish::RelishError) -> bool {
    matches!(
        error,
        crate::relish::RelishError::ApiError { status: 503, body } if body.contains("retry shortly")
    )
}

/// Create the case's lease of the kind it declares, retrying a transient
/// refusal for up to [`LEASE_RETRY_WINDOW`]. A job lease ignores
/// `namespace`: the server picks its own `rbtest-node-*` namespace.
async fn create_lease(
    client: &BunClient,
    scope: LeaseScope,
    ttl_seconds: u64,
    namespace: &str,
) -> Result<crate::testkit::lease::TestLease, crate::relish::RelishError> {
    let give_up = Instant::now() + LEASE_RETRY_WINDOW;
    loop {
        let attempt = match scope {
            LeaseScope::NodeJobs => client.create_node_job_lease(ttl_seconds).await,
            LeaseScope::Applications => {
                client.create_test_lease(ttl_seconds, Some(namespace)).await
            }
        };
        match attempt {
            Err(error) if lease_refusal_is_transient(&error) && Instant::now() < give_up => {
                tokio::time::sleep(LEASE_RETRY_PAUSE).await;
            }
            other => return other,
        }
    }
}

/// How long a case's lease lasts: the case's budget plus the failure capture
/// and the teardown, both of which still need its resources owned.
fn lease_ttl_seconds(timeout: Duration) -> u64 {
    let lifetime = timeout
        .saturating_add(CAPTURE_BUDGET)
        .saturating_add(teardown_timeout());
    lifetime
        .as_secs()
        .saturating_add(u64::from(lifetime.subsec_nanos() != 0))
}

/// Lease the case's second namespace, `<namespace>-peer`, for as long as its
/// own lease lasts. The error is the case's `Unknown` reason.
async fn create_peer(
    context: &TestContext,
    lease_ownership: LeaseOwnership,
    timeout: Duration,
) -> Result<PeerNamespace, String> {
    let namespace = format!("{}-peer", context.namespace);
    match lease_ownership {
        LeaseOwnership::Required => {
            match context
                .deadline
                .run(
                    "peer lease creation",
                    create_lease(
                        &context.client,
                        LeaseScope::Applications,
                        lease_ttl_seconds(timeout),
                        &namespace,
                    ),
                )
                .await
            {
                Ok(Ok(lease)) => Ok(PeerNamespace {
                    namespace: lease.namespace,
                    lease_id: Some(lease.lease_id),
                }),
                Ok(Err(error)) => Err(format!(
                    "server did not grant the case's peer namespace {namespace} a lease: {error}"
                )),
                Err(error) => Err(format!(
                    "peer namespace {namespace} got no lease in time: {error}"
                )),
            }
        }
        #[cfg(test)]
        LeaseOwnership::UnleasedForUnitTests => Ok(PeerNamespace {
            namespace,
            lease_id: None,
        }),
    }
}

/// Resource ownership mode. Production command wiring always requires server
/// leases; the unleased variant exists only for runner unit tests whose tiny
/// mock servers don't implement the lease API.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LeaseOwnership {
    Required,
    #[cfg(test)]
    UnleasedForUnitTests,
}

/// Everything a run needs beyond the cases themselves.
pub struct RunConfig {
    pub client: BunClient,
    pub capabilities: ClusterCapabilities,
    /// Ties every namespace to this invocation. Generated once per
    /// `relish test` call so two concurrent runs can't collide.
    pub run_id: String,
    /// Maximum cases running at once.
    pub parallel: usize,
    /// Per-case budget. A case that overruns it becomes `Unknown(TimedOut)`.
    pub timeout: Duration,
    /// Whether this is the chaos suite (recorded in the report, not behaviour).
    pub chaos: bool,
    /// Determines which known capability gaps may remain optional.
    pub profile: TestProfile,
    /// `--namespace`: readable base for the per-case namespace suffix.
    /// `None` derives the base from the random run id. Both forms preserve
    /// per-case isolation against a live cluster.
    pub fixed_namespace: Option<String>,
    pub(crate) lease_ownership: LeaseOwnership,
    /// How cases reach peer nodes (see [`PeerRoute::detect`]).
    pub peer_route: crate::testkit::context::PeerRoute,
}

/// Invalid runner input, rejected before tasks, leases or requests are created.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    /// Budgets must fit the server's absolute lease ceiling.
    #[error("case timeout must be greater than zero and at most 24 hours")]
    InvalidTimeout,
    /// A zero-width or oversized semaphore cannot run the catalogue.
    #[error("parallelism must be between 1 and the runtime semaphore limit")]
    InvalidParallelism,
    /// Every generated namespace must obey the server's ownership boundary.
    #[error("run id or fixed namespace does not produce valid rbtest-* namespaces")]
    InvalidNamespace,
}

impl RunConfig {
    fn validate(&self, case_count: usize) -> Result<(), RunError> {
        if self.timeout.is_zero()
            || self.timeout > Duration::from_secs(super::safety::MAX_TEST_LEASE_SECONDS)
        {
            return Err(RunError::InvalidTimeout);
        }
        if self.parallel == 0 || self.parallel > Semaphore::MAX_PERMITS {
            return Err(RunError::InvalidParallelism);
        }
        let last_index = case_count.saturating_sub(1);
        let namespace = match &self.fixed_namespace {
            Some(base) => format!("{base}-{last_index:02}"),
            None => TestContext::namespace_for(&self.run_id, last_index),
        };
        if !super::lease::valid_test_namespace(&namespace) {
            return Err(RunError::InvalidNamespace);
        }
        Ok(())
    }
}

/// A finished case tagged with its position in the catalogue, so results can
/// be put back in order after finishing whenever they finished.
struct Indexed {
    index: usize,
    result: TestCaseResult,
}

/// Run `cases` and aggregate a [`TestReport`].
///
/// Cases run concurrently, capped at `config.parallel`. A case missing a
/// capability records a typed skip; a full acceptance profile rejects that
/// skip when the case is required. Each case gets its own namespace (unless a
/// safe `rbtest-*` namespace was explicitly requested) and is torn down
/// afterwards regardless of outcome. Results come back in catalogue order
/// even though cases complete out of order.
pub async fn run(cases: Vec<TestCase>, config: RunConfig) -> Result<TestReport, RunError> {
    config.validate(cases.len())?;
    let started_at = now_rfc3339();
    let run_start = Instant::now();
    let cluster_nodes = config.capabilities.node_count;
    let chaos = config.chaos;
    let profile = config.profile;

    let semaphore = Arc::new(Semaphore::new(config.parallel));
    let capabilities = Arc::new(config.capabilities);

    let mut set: JoinSet<Indexed> = JoinSet::new();
    // Task id → identity, so a *panicking* case can still be reported as a
    // failure at its right place instead of sinking the whole run. A panicked
    // task aborts before it can return anything, so its name and index have to
    // be recorded out here.
    let mut identities: HashMap<tokio::task::Id, (usize, String, TestGroup)> = HashMap::new();

    for (index, case) in cases.into_iter().enumerate() {
        let semaphore = Arc::clone(&semaphore);
        let capabilities = Arc::clone(&capabilities);
        let client = config.client.clone();
        let namespace = config
            .fixed_namespace
            .as_ref()
            .map(|base| format!("{base}-{index:02}"))
            .unwrap_or_else(|| TestContext::namespace_for(&config.run_id, index));
        let timeout = config.timeout;
        let profile = config.profile;
        let name = case.name.to_string();
        let group = case.group;
        let lease_ownership = config.lease_ownership;
        let peer_route = config.peer_route;

        let handle = set.spawn(async move {
            // Acquire *inside* the task, not before spawning: the semaphore is
            // meant to bound how many run at once, not how many we queue up.
            // The runner owns the semaphore and never closes it.
            let _permit = semaphore
                .acquire()
                .await
                .expect("runner semaphore is never closed");
            let result = run_one(
                &case,
                client,
                namespace,
                capabilities.as_ref(),
                timeout,
                profile,
                lease_ownership,
                peer_route,
            )
            .await;
            Indexed { index, result }
        });
        identities.insert(handle.id(), (index, name, group));
    }

    let mut collected: Vec<Indexed> = Vec::new();
    while let Some(joined) = set.join_next_with_id().await {
        match joined {
            Ok((_id, indexed)) => collected.push(indexed),
            Err(join_error) => {
                let (index, name, group) = identities.get(&join_error.id()).cloned().unwrap_or((
                    usize::MAX,
                    "<unknown>".to_string(),
                    TestGroup::Scheduling,
                ));
                collected.push(Indexed {
                    index,
                    result: TestCaseResult {
                        name,
                        group,
                        required: true,
                        started_at: now_rfc3339(),
                        finished_at: now_rfc3339(),
                        deadline_at: now_rfc3339(),
                        outcome: TestOutcome::Unknown {
                            kind: UnknownKind::Panicked,
                            reason: format!("runner task panicked: {join_error}"),
                        },
                        duration_ms: 0,
                        evidence: Vec::new(),
                        cleanup: CleanupOutcome::Unknown {
                            reason: "runner task ended before cleanup evidence".to_string(),
                        },
                        failure_state: None,
                    },
                });
            }
        }
    }

    collected.sort_by_key(|entry| entry.index);
    let results = collected.into_iter().map(|entry| entry.result).collect();

    Ok(TestReport::from_results(
        results,
        started_at,
        run_start.elapsed().as_millis() as u64,
        cluster_nodes,
        chaos,
        profile,
    ))
}

/// Run one case: skip-check, timed execution, then unconditional teardown.
// Each argument is one per-run setting the case context is built from.
#[allow(clippy::too_many_arguments)]
async fn run_one(
    case: &TestCase,
    client: BunClient,
    namespace: String,
    capabilities: &ClusterCapabilities,
    timeout: Duration,
    profile: TestProfile,
    lease_ownership: LeaseOwnership,
    peer_route: crate::testkit::context::PeerRoute,
) -> TestCaseResult {
    let start = Instant::now();
    let wall_start = std::time::SystemTime::now();
    let started_at = now_rfc3339();
    let deadline_at = rfc3339_after(timeout);
    let required = profile_requires_case(profile, case.requires);
    let deadline = match Deadline::after(timeout) {
        Ok(deadline) => deadline,
        Err(error) => {
            return TestCaseResult {
                name: case.name.to_owned(),
                group: case.group,
                required,
                started_at,
                finished_at: now_rfc3339(),
                deadline_at,
                outcome: TestOutcome::Unknown {
                    kind: UnknownKind::MissingEvidence,
                    reason: error.to_string(),
                },
                duration_ms: 0,
                evidence: vec![],
                cleanup: CleanupOutcome::NotRequired,
                failure_state: None,
            };
        }
    };
    let refresh_capabilities = case.group == TestGroup::Chaos
        || case
            .requires
            .iter()
            .any(|capability| capabilities.state(*capability) == CapabilityState::Unknown);
    let refreshed;
    let capabilities = if refresh_capabilities {
        match tokio::time::timeout(
            timeout.min(Duration::from_secs(5)),
            client.capabilities_for_change(),
        )
        .await
        {
            Ok(Ok(report)) => {
                refreshed = report;
                &refreshed
            }
            Ok(Err(error)) => {
                return TestCaseResult {
                    name: case.name.to_string(),
                    group: case.group,
                    required,
                    started_at,
                    finished_at: now_rfc3339(),
                    deadline_at,
                    outcome: TestOutcome::Unknown {
                        kind: UnknownKind::CollectorFailed,
                        reason: format!(
                            "could not refresh capability evidence before case: {error}"
                        ),
                    },
                    duration_ms: start.elapsed().as_millis() as u64,
                    evidence: Vec::new(),
                    cleanup: CleanupOutcome::NotRequired,
                    failure_state: None,
                };
            }
            Err(_) => {
                return TestCaseResult {
                    name: case.name.to_string(),
                    group: case.group,
                    required,
                    started_at,
                    finished_at: now_rfc3339(),
                    deadline_at,
                    outcome: TestOutcome::timed_out(
                        "capability refresh",
                        timeout.as_millis().try_into().unwrap_or(u64::MAX),
                    ),
                    duration_ms: start.elapsed().as_millis() as u64,
                    evidence: Vec::new(),
                    cleanup: CleanupOutcome::NotRequired,
                    failure_state: None,
                };
            }
        }
    } else {
        capabilities
    };

    let unavailable: Vec<_> = case
        .requires
        .iter()
        .copied()
        .filter(|capability| capabilities.state(*capability) == CapabilityState::Unavailable)
        .collect();
    if let Some(capability) = unavailable.first().copied() {
        let names: Vec<String> = unavailable.iter().map(|c| c.to_string()).collect();
        return TestCaseResult {
            name: case.name.to_string(),
            group: case.group,
            required,
            started_at,
            finished_at: now_rfc3339(),
            deadline_at,
            outcome: TestOutcome::Skipped {
                capability,
                reason: format!("requires {}", names.join(", ")),
            },
            duration_ms: start.elapsed().as_millis() as u64,
            evidence: Vec::new(),
            cleanup: CleanupOutcome::NotRequired,
            failure_state: None,
        };
    }
    let unknown: Vec<_> = case
        .requires
        .iter()
        .copied()
        .filter(|capability| capabilities.state(*capability) == CapabilityState::Unknown)
        .collect();
    if !unknown.is_empty() {
        let names: Vec<String> = unknown.iter().map(|c| c.to_string()).collect();
        return TestCaseResult {
            name: case.name.to_string(),
            group: case.group,
            required,
            started_at,
            finished_at: now_rfc3339(),
            deadline_at,
            outcome: TestOutcome::Unknown {
                kind: UnknownKind::MissingEvidence,
                reason: format!(
                    "capability evidence is missing or stale: {}",
                    names.join(", ")
                ),
            },
            duration_ms: start.elapsed().as_millis() as u64,
            evidence: Vec::new(),
            cleanup: CleanupOutcome::NotRequired,
            failure_state: None,
        };
    }

    let (namespace, lease_id) = match lease_ownership {
        LeaseOwnership::Required => {
            let ttl_seconds = lease_ttl_seconds(timeout);
            if ttl_seconds > capabilities.test_policy.max_lease_seconds {
                return TestCaseResult {
                    name: case.name.to_string(),
                    group: case.group,
                    required,
                    started_at,
                    finished_at: now_rfc3339(),
                    deadline_at,
                    outcome: TestOutcome::Unknown {
                        kind: UnknownKind::MissingEvidence,
                        reason: format!(
                            "case and cleanup need a {ttl_seconds}s resource lease, but the server permits at most {}s",
                            capabilities.test_policy.max_lease_seconds
                        ),
                    },
                    duration_ms: start.elapsed().as_millis() as u64,
                    evidence: Vec::new(),
                    cleanup: CleanupOutcome::NotRequired,
                    failure_state: None,
                };
            }
            match deadline
                .run(
                    "lease creation",
                    create_lease(&client, case.lease, ttl_seconds, &namespace),
                )
                .await
            {
                Ok(Ok(lease)) => (lease.namespace, Some(lease.lease_id)),
                Ok(Err(error)) => {
                    return TestCaseResult {
                        name: case.name.to_string(),
                        group: case.group,
                        required,
                        started_at,
                        finished_at: now_rfc3339(),
                        deadline_at,
                        outcome: TestOutcome::Unknown {
                            kind: UnknownKind::CollectorFailed,
                            reason: format!("server did not grant a resource lease: {error}"),
                        },
                        duration_ms: start.elapsed().as_millis() as u64,
                        evidence: Vec::new(),
                        cleanup: CleanupOutcome::Unknown {
                            reason: "lease creation returned no ownership evidence; the server TTL reaper must decide cleanup".to_string(),
                        },
                        failure_state: None,
                    };
                }
                Err(error) => {
                    return TestCaseResult {
                        name: case.name.to_string(),
                        group: case.group,
                        required,
                        started_at,
                        finished_at: now_rfc3339(),
                        deadline_at,
                        outcome: TestOutcome::timed_out("lease creation", deadline.budget_ms()),
                        duration_ms: start.elapsed().as_millis() as u64,
                        evidence: Vec::new(),
                        cleanup: CleanupOutcome::Unknown {
                            reason: format!(
                                "{error}; the server TTL reaper must decide whether a late lease was created"
                            ),
                        },
                        failure_state: None,
                    };
                }
            }
        }
        #[cfg(test)]
        LeaseOwnership::UnleasedForUnitTests => (namespace, None),
    };

    let mut context = TestContext {
        client,
        namespace,
        lease_id,
        chaos_guard: crate::testkit::chaos::ChaosGuard::default(),
        capabilities: capabilities.clone(),
        timeout,
        deadline,
        peer_route,
        trace: Default::default(),
        peer: None,
    };
    if case.peer_namespace {
        match create_peer(&context, lease_ownership, timeout).await {
            Ok(peer) => context.peer = Some(peer),
            Err(reason) => {
                // Release the lease the case already holds before reporting.
                let cleanup_deadline =
                    Deadline::after(teardown_timeout()).expect("non-zero cleanup timeout");
                let cleanup = context.teardown(cleanup_deadline).await;
                return TestCaseResult {
                    name: case.name.to_string(),
                    group: case.group,
                    required,
                    started_at,
                    finished_at: now_rfc3339(),
                    deadline_at,
                    outcome: TestOutcome::Unknown {
                        kind: UnknownKind::CollectorFailed,
                        reason,
                    },
                    duration_ms: start.elapsed().as_millis() as u64,
                    evidence: Vec::new(),
                    cleanup,
                    failure_state: None,
                };
            }
        }
    }

    // The case body gets its own task so a panic is data and the outer owner
    // still reaches cleanup. Spawning `run_one` directly did the opposite.
    let mut body = tokio::spawn((case.run)(context.clone()));
    let mut outcome = match deadline.run("case", &mut body).await {
        Ok(Ok(Ok(()))) => TestOutcome::Pass,
        Ok(Ok(Err(CaseError::Unknown(reason)))) => TestOutcome::Unknown {
            kind: UnknownKind::MissingEvidence,
            reason: format!("case could not establish a verdict: {reason}"),
        },
        Ok(Ok(Err(CaseError::Failed(reason)))) => TestOutcome::Fail { reason },
        Ok(Err(join_error)) => TestOutcome::Unknown {
            kind: UnknownKind::Panicked,
            reason: format!("case panicked: {join_error}"),
        },
        Err(_) => {
            // Dropping a JoinHandle detaches its task. Abort and join it before
            // cleanup so a timed-out body cannot recreate resources after the
            // lease has been released.
            body.abort();
            let _ = body.await;
            let mut outcome = TestOutcome::timed_out("case", deadline.budget_ms());
            if let TestOutcome::Unknown { reason, .. } = &mut outcome {
                // Name the step the runner cancelled the body in (#2131).
                let trace = context.trace.snapshot().await;
                if let (Some(step), true) = (trace.step, trace.step_open) {
                    reason.push_str(&format!(" during step {step:?}"));
                }
                // The case's own wait gives up on this same deadline, usually
                // a moment too late to return its message. It left a note.
                if let Some(note) = context.trace.take_wait().await {
                    reason.push_str("; it was still ");
                    reason.push_str(&note);
                }
            }
            outcome
        }
    };
    let wall_elapsed = wall_start.elapsed().unwrap_or_default();
    if let Some(note) = host_suspension_note(wall_elapsed, start.elapsed()) {
        append_reason(&mut outcome, &note);
    }

    // Take the failing case's state while its resources still exist: the
    // lease release below removes the very instances a failure is about
    // (#2131).
    let failure_state = match &outcome {
        TestOutcome::Fail { .. } | TestOutcome::Unknown { .. } => {
            match Deadline::after(CAPTURE_BUDGET) {
                Ok(capture_deadline) => Some(context.capture_failure_state(capture_deadline).await),
                Err(error) => Some(super::report::FailureState {
                    captured_at: now_rfc3339(),
                    errors: vec![format!("could not start the capture: {error}")],
                    ..Default::default()
                }),
            }
        }
        TestOutcome::Pass | TestOutcome::Skipped { .. } => None,
    };

    // `Deadline::after` refuses only a zero or overflowing budget, and the
    // teardown budget is a constant margin on top of the lease release bound.
    let cleanup_deadline = Deadline::after(teardown_timeout()).expect("non-zero cleanup timeout");
    let cleanup = context.teardown(cleanup_deadline).await;
    let finished_at = now_rfc3339();
    let evidence = matches!(outcome, TestOutcome::Pass)
        .then(|| TestEvidence {
            kind: EvidenceKind::Observed,
            source: case.name.to_string(),
            observed_at: finished_at.clone(),
            detail: "case completed its live assertions".to_string(),
        })
        .into_iter()
        .collect();

    TestCaseResult {
        name: case.name.to_string(),
        group: case.group,
        required,
        started_at,
        finished_at,
        deadline_at,
        outcome,
        duration_ms: start.elapsed().as_millis() as u64,
        evidence,
        cleanup,
        failure_state,
    }
}

/// Whether a profile promises to exercise this case rather than merely list it.
fn profile_requires_case(
    profile: TestProfile,
    requires: &[crate::bun::capabilities::Capability],
) -> bool {
    use crate::bun::capabilities::Capability;
    match profile {
        TestProfile::Development => false,
        TestProfile::Move => true,
        TestProfile::FullRunc => !requires.contains(&Capability::ProcessRuntime),
        TestProfile::FullApple => !requires.iter().any(|capability| {
            matches!(
                capability,
                Capability::ProcessRuntime
                    | Capability::Ebpf
                    | Capability::Firewall
                    | Capability::CgroupFaults
            )
        }),
        TestProfile::ProcessGrill => !requires.iter().any(|capability| {
            matches!(
                capability,
                Capability::ContainerRuntime
                    | Capability::Ebpf
                    | Capability::Firewall
                    | Capability::Ingress
                    | Capability::CgroupFaults
            )
        }),
    }
}

/// The current UTC time as an RFC 3339 string, e.g. `2026-07-26T18:30:00Z`.
///
/// Built from `OffsetDateTime`'s accessors rather than the `formatting`
/// feature, which the `time` dependency doesn't enable — the accessors are
/// always available, the format string is not.
pub(crate) fn now_rfc3339() -> String {
    let now = time::OffsetDateTime::now_utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    )
}

/// How far the wall clock may run ahead of the monotonic one during a case
/// before the runner says so. NTP slews the wall clock by milliseconds; a
/// gap this size means the host slept, or its clock was stepped.
const HOST_SUSPENSION_THRESHOLD: Duration = Duration::from_secs(10);

/// Name a host suspension, when the wall clock ran well ahead of the
/// monotonic clock while a case ran.
///
/// The case's deadline is an `Instant`, and on macOS (and Linux) `Instant`
/// doesn't count time asleep. The server's lease expiry is wall-clock time. So a laptop
/// that sleeps mid-case wakes with the case's budget nearly untouched and
/// its lease long expired, and the lease's cleanup has already removed what
/// the case was waiting for (#1527). The case then fails in a way that
/// points at the product. This says what really happened.
fn host_suspension_note(wall_elapsed: Duration, monotonic_elapsed: Duration) -> Option<String> {
    let gap = wall_elapsed.checked_sub(monotonic_elapsed)?;
    (gap >= HOST_SUSPENSION_THRESHOLD).then(|| {
        format!(
            "the host's wall clock ran {} s ahead of the case's monotonic clock, so the host \
             slept or its clock was stepped; the lease's server-side expiry is wall-clock \
             time, so it may have expired and been cleaned up mid-case",
            gap.as_secs()
        )
    })
}

/// Add `note` to a failed or unknown outcome's reason. A pass or a skip
/// keeps its own.
fn append_reason(outcome: &mut TestOutcome, note: &str) {
    if let TestOutcome::Fail { reason } | TestOutcome::Unknown { reason, .. } = outcome {
        reason.push_str("; ");
        reason.push_str(note);
    }
}

fn rfc3339_after(duration: Duration) -> String {
    let system_time = std::time::SystemTime::now() + duration;
    let now = time::OffsetDateTime::from(system_time);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::agent::InstanceStatus;
    use crate::bun::capabilities::{Capability, StaticCapabilities, WiredSubsystems};
    use crate::testkit_case;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::routing::{delete, get, post};
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// A cluster with everything wired, so capability gates never skip in a
    /// test that isn't about skipping.
    fn full_capabilities() -> ClusterCapabilities {
        ClusterCapabilities::derive(
            &StaticCapabilities {
                container_runtime: "process".to_string(),
                ebpf: true,
                ingress: true,
                firewall: true,
                identity: true,
                process_workloads: true,
                cgroup_faults: true,
                ..StaticCapabilities::default()
            },
            &WiredSubsystems {
                metrics: true,
                logs: true,
                rollups: true,
                council: true,
                registry: true,
                events: true,
                member_count: Some(3),
                ..WiredSubsystems::default()
            },
        )
    }

    fn config(client: BunClient, capabilities: ClusterCapabilities, parallel: usize) -> RunConfig {
        RunConfig {
            client,
            capabilities,
            run_id: "unit".to_string(),
            parallel,
            timeout: Duration::from_secs(5),
            chaos: false,
            profile: TestProfile::Development,
            fixed_namespace: None,
            lease_ownership: LeaseOwnership::UnleasedForUnitTests,
            peer_route: crate::testkit::context::PeerRoute::Direct,
        }
    }

    /// A client pointed nowhere. Teardown against it fails fast and is
    /// swallowed, so cases that don't care about teardown can use it.
    fn dead_client() -> BunClient {
        BunClient::new_with_token("http://127.0.0.1:1", None)
    }

    fn case(
        name: &'static str,
        requires: &'static [Capability],
        run: super::super::registry::TestFn,
    ) -> TestCase {
        TestCase {
            name,
            group: TestGroup::Scheduling,
            requires,
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run,
        }
    }

    fn chaos_case(
        name: &'static str,
        requires: &'static [Capability],
        run: super::super::registry::TestFn,
    ) -> TestCase {
        TestCase {
            name,
            group: TestGroup::Chaos,
            requires,
            lease: LeaseScope::Applications,
            peer_namespace: false,
            run,
        }
    }

    static SKIP_BODY_RAN: AtomicBool = AtomicBool::new(false);

    #[tokio::test]
    async fn a_missing_capability_skips_the_case_without_running_it() {
        SKIP_BODY_RAN.store(false, Ordering::SeqCst);
        async fn body(_ctx: TestContext) -> Result<(), String> {
            SKIP_BODY_RAN.store(true, Ordering::SeqCst);
            Ok(())
        }
        // Capabilities with everything *except* eBPF; the case needs eBPF.
        let caps = ClusterCapabilities::derive(
            &StaticCapabilities {
                container_runtime: "process".to_string(),
                process_workloads: true,
                ..StaticCapabilities::default()
            },
            &WiredSubsystems::default(),
        );
        let cases = vec![case("needs_ebpf", &[Capability::Ebpf], testkit_case!(body))];

        let report = run(cases, config(dead_client(), caps, 4)).await.unwrap();

        assert_eq!(report.skipped, 1);
        assert_eq!(report.passed, 0);
        assert_eq!(report.failed, 0);
        assert!(
            !SKIP_BODY_RAN.load(Ordering::SeqCst),
            "a skipped case must not have run its body"
        );
        match &report.results[0].outcome {
            TestOutcome::Skipped { reason, capability } => {
                assert_eq!(*capability, Capability::Ebpf);
                assert!(reason.contains("ebpf"), "{reason}");
            }
            other => panic!("expected skip, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unknown_or_stale_capability_is_unknown_not_skipped() {
        SKIP_BODY_RAN.store(false, Ordering::SeqCst);
        async fn body(_ctx: TestContext) -> Result<(), String> {
            SKIP_BODY_RAN.store(true, Ordering::SeqCst);
            Ok(())
        }
        let mut caps = full_capabilities();
        caps.expires_at_unix_ms = 0;
        let cases = vec![case(
            "needs_fresh_ebpf",
            &[Capability::Ebpf],
            testkit_case!(body),
        )];

        let report = run(cases, config(dead_client(), caps, 4)).await.unwrap();

        assert_eq!(report.skipped, 0);
        assert_eq!(report.unknown, 1);
        assert!(!SKIP_BODY_RAN.load(Ordering::SeqCst));
        assert!(matches!(
            report.results[0].outcome,
            TestOutcome::Unknown {
                kind: UnknownKind::CollectorFailed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn queued_cases_refresh_expired_capabilities() {
        static CHAOS_BODY_RAN: AtomicBool = AtomicBool::new(false);

        async fn body(ctx: TestContext) -> Result<(), String> {
            assert_eq!(
                ctx.capabilities.state(Capability::Ebpf),
                CapabilityState::Available
            );
            CHAOS_BODY_RAN.store(true, Ordering::SeqCst);
            Ok(())
        }

        CHAOS_BODY_RAN.store(false, Ordering::SeqCst);
        let fresh = full_capabilities();
        let app = Router::new()
            .route(
                "/v1/capabilities",
                get(move || {
                    let fresh = fresh.clone();
                    async move { Json(fresh) }
                }),
            )
            .route("/v1/status", get(empty_mock_list));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut stale = full_capabilities();
        stale.expires_at_unix_ms = 0;
        let report = run(
            vec![
                chaos_case(
                    "fresh_destructive_evidence",
                    &[Capability::Ebpf],
                    testkit_case!(body),
                ),
                case(
                    "fresh_ordinary_evidence",
                    &[Capability::Ebpf],
                    testkit_case!(body),
                ),
            ],
            config(BunClient::new_with_token(&address, None), stale, 1),
        )
        .await
        .unwrap();

        assert_eq!(report.passed, 2, "{:?}", report.results);
        assert!(CHAOS_BODY_RAN.load(Ordering::SeqCst));
    }

    /// A chaos case reads the node's evidence and policy again when its
    /// turn comes. If that policy now has a field this `relish` can't read
    /// (the node was upgraded while the case queued), the case ends
    /// `Unknown` before it asks for its lease, and its body never runs.
    #[tokio::test]
    async fn a_refreshed_policy_this_relish_cannot_read_stops_the_case_before_its_lease() {
        use crate::relish::client::newer_node;
        static BODY_RAN: AtomicBool = AtomicBool::new(false);

        async fn body(_ctx: TestContext) -> Result<(), String> {
            BODY_RAN.store(true, Ordering::SeqCst);
            Ok(())
        }

        BODY_RAN.store(false, Ordering::SeqCst);
        let node = newer_node::serve(newer_node::report_with_a_new_policy_field("node-1")).await;
        let mut stale = full_capabilities();
        stale.expires_at_unix_ms = 0;
        let mut config = config(BunClient::new_with_token(&node.address, None), stale, 1);
        config.lease_ownership = LeaseOwnership::Required;
        let report = run(
            vec![chaos_case(
                "destructive",
                &[Capability::Ebpf],
                testkit_case!(body),
            )],
            config,
        )
        .await
        .unwrap();

        match &report.results[0].outcome {
            TestOutcome::Unknown { reason, .. } => {
                assert!(reason.contains("test_policy.forbidden_hours"), "{reason}");
                assert!(reason.contains("upgrade relish"), "{reason}");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
        assert!(!BODY_RAN.load(Ordering::SeqCst));
        assert_eq!(node.requests(), ["GET /v1/capabilities"]);
    }

    #[tokio::test]
    async fn a_passing_case_is_passed_and_a_failing_case_carries_its_message() {
        async fn passes(_ctx: TestContext) -> Result<(), String> {
            Ok(())
        }
        async fn fails(_ctx: TestContext) -> Result<(), String> {
            Err("expected 3, saw 1".to_string())
        }
        let cases = vec![
            case("passes", &[], testkit_case!(passes)),
            case("fails", &[], testkit_case!(fails)),
        ];

        let report = run(cases, config(dead_client(), full_capabilities(), 4))
            .await
            .unwrap();

        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.results[0].outcome, TestOutcome::Pass);
        match &report.results[1].outcome {
            TestOutcome::Fail { reason } => assert_eq!(reason, "expected 3, saw 1"),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_library_configuration_is_rejected_before_any_case_runs() {
        async fn never(_context: TestContext) -> Result<(), String> {
            panic!("invalid run started a case")
        }
        for (timeout, parallel, expected) in [
            (Duration::ZERO, 1, RunError::InvalidTimeout),
            (Duration::MAX, 1, RunError::InvalidTimeout),
            (Duration::from_secs(1), 0, RunError::InvalidParallelism),
            (
                Duration::from_secs(1),
                usize::MAX,
                RunError::InvalidParallelism,
            ),
        ] {
            let mut cfg = config(dead_client(), full_capabilities(), parallel);
            cfg.timeout = timeout;
            assert_eq!(
                run(vec![case("never", &[], testkit_case!(never))], cfg)
                    .await
                    .unwrap_err(),
                expected
            );
        }
        let mut cfg = config(dead_client(), full_capabilities(), 1);
        cfg.fixed_namespace = Some("production".into());
        assert_eq!(
            run(vec![], cfg).await.unwrap_err(),
            RunError::InvalidNamespace
        );
    }

    #[tokio::test]
    async fn workload_error_text_cannot_impersonate_an_unknown_outcome() {
        async fn body(_ctx: TestContext) -> Result<(), String> {
            Err("__unknown__:this is a workload failure".to_owned())
        }
        let report = run(
            vec![case("untrusted_failure", &[], testkit_case!(body))],
            config(dead_client(), full_capabilities(), 1),
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(report.unknown, 0);
    }

    #[tokio::test]
    async fn a_case_without_runtime_evidence_becomes_unknown() {
        async fn body(_ctx: TestContext) -> super::super::registry::CaseResult {
            super::super::registry::unknown("no labelled node to target")
        }
        let cases = vec![case("missing_evidence", &[], testkit_case!(body))];

        let report = run(cases, config(dead_client(), full_capabilities(), 4))
            .await
            .unwrap();

        assert_eq!(report.unknown, 1);
        assert_eq!(report.failed, 0);
        match &report.results[0].outcome {
            TestOutcome::Unknown { kind, reason } => {
                assert_eq!(*kind, UnknownKind::MissingEvidence);
                assert!(reason.contains("no labelled node to target"));
            }
            other => panic!("expected unknown, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_case_that_overruns_its_timeout_is_timed_out() {
        async fn slow(_ctx: TestContext) -> Result<(), String> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
        let cases = vec![case("slow", &[], testkit_case!(slow))];
        let mut cfg = config(dead_client(), full_capabilities(), 4);
        cfg.timeout = Duration::from_millis(50);

        let report = run(cases, cfg).await.unwrap();

        assert_eq!(
            report.failed, 0,
            "unknown is counted separately from failure"
        );
        assert_eq!(report.unknown, 1);
        assert!(matches!(
            report.results[0].outcome,
            TestOutcome::Unknown {
                kind: UnknownKind::TimedOut,
                ..
            }
        ));
    }

    /// V02 soak: C2's own wait knew it was stuck on three running replicas,
    /// but the runner's deadline fired first and the report said only
    /// "exceeded its deadline". A timeout now carries what the case's last
    /// wait was waiting for, without the body outliving its deadline.
    #[tokio::test]
    async fn a_timed_out_case_reports_what_its_last_wait_was_waiting_for() {
        async fn stuck(ctx: TestContext) -> Result<(), String> {
            // Stand in for the runner winning the race with the wait's own
            // error: the body never gets to return it.
            let _ = ctx
                .wait_for_cluster("web", "3 running replica(s)", |_| false)
                .await;
            std::future::pending().await
        }
        let cases = vec![case("stuck", &[], testkit_case!(stuck))];
        let mut cfg = config(dead_client(), full_capabilities(), 4);
        // Long enough for a busy host to reach the case's step or wait
        // before the deadline fires (#2955).
        cfg.timeout = Duration::from_millis(2_000);

        let report = run(cases, cfg).await.unwrap();

        match &report.results[0].outcome {
            TestOutcome::Unknown { kind, reason } => {
                assert_eq!(*kind, UnknownKind::TimedOut);
                assert!(reason.contains("exceeded its 2000 ms deadline"), "{reason}");
                assert!(
                    reason.contains("waiting for web to reach 3 running replica(s) cluster-wide"),
                    "{reason}"
                );
            }
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    /// #2128: a registry case hit its deadline and the report said only
    /// "case exceeded its 300000 ms deadline", so nobody could tell whether
    /// staging, the apply, the wait or the exec inside the workload hung. A
    /// timeout now names the step the runner cancelled, and the report keeps
    /// every step with how long it took.
    #[tokio::test]
    async fn a_timed_out_case_names_the_step_it_was_cancelled_in() {
        async fn stuck(ctx: TestContext) -> Result<(), String> {
            ctx.step("stage pinned runnable image", async {}).await?;
            ctx.step("exec in registry-web", std::future::pending::<()>())
                .await?;
            Ok(())
        }
        let cases = vec![case("stuck", &[], testkit_case!(stuck))];
        let mut cfg = config(dead_client(), full_capabilities(), 4);
        // Long enough for a busy host to reach the case's step or wait
        // before the deadline fires (#2955).
        cfg.timeout = Duration::from_millis(2_000);

        let report = run(cases, cfg).await.unwrap();

        let result = &report.results[0];
        match &result.outcome {
            TestOutcome::Unknown { kind, reason } => {
                assert_eq!(*kind, UnknownKind::TimedOut);
                assert!(
                    reason.contains(
                        "case exceeded its 2000 ms deadline during step \"exec in registry-web\""
                    ),
                    "{reason}"
                );
            }
            other => panic!("expected a timeout, got {other:?}"),
        }
        let state = result
            .failure_state
            .as_ref()
            .expect("a timed-out case carries its state");
        assert_eq!(state.step.as_deref(), Some("exec in registry-web"));
        assert!(state.step_open);
        let steps: Vec<_> = state
            .steps
            .iter()
            .map(|step| (step.name.as_str(), step.duration_ms.is_some()))
            .collect();
        assert_eq!(
            steps,
            [
                ("stage pinned runnable image", true),
                ("exec in registry-web", false)
            ]
        );
    }

    /// A timeout outside any step must not name a step that already
    /// finished as the one the case was stuck in.
    #[tokio::test]
    async fn a_timeout_outside_any_step_names_only_the_last_finished_one() {
        async fn stuck(ctx: TestContext) -> Result<(), String> {
            ctx.step("stage pinned runnable image", async {}).await?;
            std::future::pending::<()>().await;
            Ok(())
        }
        let mut cfg = config(dead_client(), full_capabilities(), 1);
        // Long enough for a busy host to reach the case's step or wait
        // before the deadline fires (#2955).
        cfg.timeout = Duration::from_millis(2_000);

        let report = run(vec![case("stuck", &[], testkit_case!(stuck))], cfg)
            .await
            .unwrap();

        let result = &report.results[0];
        match &result.outcome {
            TestOutcome::Unknown { reason, .. } => {
                assert!(!reason.contains("during step"), "{reason}")
            }
            other => panic!("expected a timeout, got {other:?}"),
        }
        let state = result.failure_state.as_ref().unwrap();
        assert_eq!(state.step.as_deref(), Some("stage pinned runnable image"));
        assert!(!state.step_open);
    }

    /// The state a failing case leaves must be read before its lease is
    /// released, because the release removes the instances (#2131).
    #[tokio::test]
    async fn a_failing_case_records_its_instances_and_events_before_its_lease_is_released() {
        async fn fails(ctx: TestContext) -> Result<(), String> {
            ctx.trace.note_app("registry-web").await;
            ctx.step("wait for registry-web", async {}).await?;
            Err("registry-web never answered".to_string())
        }
        let (address, records) = spawn_stuck_app_server().await;
        let mut cfg = config(
            BunClient::new_with_token(&address, None),
            full_capabilities(),
            1,
        );
        cfg.fixed_namespace = Some("rbtest-fixed".to_string());
        cfg.lease_ownership = LeaseOwnership::Required;

        let report = run(vec![case("fails", &[], testkit_case!(fails))], cfg)
            .await
            .unwrap();

        let result = &report.results[0];
        assert!(matches!(result.outcome, TestOutcome::Fail { .. }));
        assert_eq!(result.cleanup, CleanupOutcome::Confirmed);
        let state = result.failure_state.as_ref().expect("captured state");
        assert_eq!(state.step.as_deref(), Some("wait for registry-web"));
        assert_eq!(state.apps, ["registry-web"]);
        assert_eq!(state.instances.len(), 1, "{state:?}");
        assert_eq!(state.instances[0].state, "pending");
        assert_eq!(state.instances[0].reason.as_deref(), Some("pulling image"));
        let messages: Vec<_> = state.events.iter().map(|e| e.message.lines()).collect();
        assert_eq!(messages, [["pull started for registry-web"]]);
        // The mock has no deployment listing: the capture says so rather
        // than reporting an empty one.
        assert!(
            state
                .errors
                .iter()
                .any(|error| error.starts_with("deployments unreadable")),
            "{:?}",
            state.errors
        );
        let order = records.lock().await.clone();
        let release = order
            .iter()
            .position(|entry| entry.starts_with("release:"))
            .expect("lease released");
        let first_capture = order
            .iter()
            .position(|entry| entry == "events")
            .expect("events read");
        assert!(first_capture < release, "{order:?}");
        // The lease is read before the events, which take the longest.
        let lease = order
            .iter()
            .position(|entry| entry == "lease")
            .expect("lease read");
        assert!(lease < first_capture, "{order:?}");
    }

    #[tokio::test]
    async fn a_passing_case_carries_no_failure_state() {
        async fn passes(_ctx: TestContext) -> Result<(), String> {
            Ok(())
        }
        let report = run(
            vec![case("passes", &[], testkit_case!(passes))],
            config(dead_client(), full_capabilities(), 1),
        )
        .await
        .unwrap();
        assert_eq!(report.results[0].outcome, TestOutcome::Pass);
        assert!(report.results[0].failure_state.is_none());
    }

    #[tokio::test]
    async fn a_panicking_case_becomes_unknown_and_still_reaches_cleanup() {
        async fn boom(_ctx: TestContext) -> Result<(), String> {
            panic!("something unexpected");
        }
        async fn fine(_ctx: TestContext) -> Result<(), String> {
            Ok(())
        }
        let cases = vec![
            case("boom", &[], testkit_case!(boom)),
            case("fine", &[], testkit_case!(fine)),
        ];

        let report = run(cases, config(dead_client(), full_capabilities(), 4))
            .await
            .unwrap();

        assert_eq!(report.total, 2);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(report.unknown, 1);
        // The panicked case keeps its identity and its place.
        assert_eq!(report.results[0].name, "boom");
        assert!(matches!(
            report.results[0].outcome,
            TestOutcome::Unknown {
                kind: UnknownKind::Panicked,
                ..
            }
        ));
        assert_eq!(report.results[1].name, "fine");
    }

    static ORDER_TAIL_RAN: AtomicBool = AtomicBool::new(false);

    #[tokio::test]
    async fn results_come_back_in_catalogue_order_despite_finishing_out_of_order() {
        // `first` sleeps longest, so it finishes last; `third` finishes first.
        async fn first(_ctx: TestContext) -> Result<(), String> {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok(())
        }
        async fn second(_ctx: TestContext) -> Result<(), String> {
            tokio::time::sleep(Duration::from_millis(80)).await;
            Ok(())
        }
        async fn third(_ctx: TestContext) -> Result<(), String> {
            ORDER_TAIL_RAN.store(true, Ordering::SeqCst);
            Ok(())
        }
        let cases = vec![
            case("first", &[], testkit_case!(first)),
            case("second", &[], testkit_case!(second)),
            case("third", &[], testkit_case!(third)),
        ];

        let report = run(cases, config(dead_client(), full_capabilities(), 4))
            .await
            .unwrap();

        let names: Vec<&str> = report.results.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["first", "second", "third"]);
        assert!(ORDER_TAIL_RAN.load(Ordering::SeqCst));
    }

    static CONC_CURRENT: AtomicUsize = AtomicUsize::new(0);
    static CONC_MAX: AtomicUsize = AtomicUsize::new(0);

    #[tokio::test]
    async fn concurrency_never_exceeds_the_parallel_limit() {
        CONC_CURRENT.store(0, Ordering::SeqCst);
        CONC_MAX.store(0, Ordering::SeqCst);
        async fn body(_ctx: TestContext) -> Result<(), String> {
            let now = CONC_CURRENT.fetch_add(1, Ordering::SeqCst) + 1;
            CONC_MAX.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            CONC_CURRENT.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
        let cases: Vec<TestCase> = (0..6)
            .map(|_| case("body", &[], testkit_case!(body)))
            .collect();

        let report = run(cases, config(dead_client(), full_capabilities(), 2))
            .await
            .unwrap();

        assert_eq!(report.passed, 6);
        let max = CONC_MAX.load(Ordering::SeqCst);
        assert!(max <= 2, "ran {max} at once with a limit of 2");
        assert!(max >= 2, "the two-wide limit was never actually reached");
    }

    #[derive(Clone)]
    struct LeaseMockState {
        records: Arc<tokio::sync::Mutex<Vec<String>>>,
        next_id: Arc<AtomicUsize>,
    }

    async fn create_mock_lease(
        State(state): State<LeaseMockState>,
        Json(request): Json<serde_json::Value>,
    ) -> (StatusCode, Json<crate::testkit::lease::TestLease>) {
        let namespace = request["namespace"].as_str().unwrap().to_string();
        let ttl_seconds = request["ttl_seconds"].as_u64().unwrap();
        let sequence = state.next_id.fetch_add(1, Ordering::SeqCst);
        let lease_id = format!("lease-{sequence}");
        state
            .records
            .lock()
            .await
            .push(format!("create:{namespace}:{ttl_seconds}"));
        let lease = crate::testkit::lease::TestLease::new(
            lease_id,
            "token:runner".to_string(),
            "runner".to_string(),
            namespace,
            1,
            1 + ttl_seconds * 1_000,
        )
        .unwrap();
        (StatusCode::CREATED, Json(lease))
    }

    async fn release_mock_lease(
        State(state): State<LeaseMockState>,
        Path(lease_id): Path<String>,
    ) -> StatusCode {
        state
            .records
            .lock()
            .await
            .push(format!("release:{lease_id}"));
        StatusCode::NO_CONTENT
    }

    async fn empty_mock_list() -> Json<Vec<serde_json::Value>> {
        Json(Vec::new())
    }

    async fn inject_mock_fault(
        State(state): State<LeaseMockState>,
        Json(request): Json<crate::smoker::types::FaultRequest>,
    ) -> Json<crate::smoker::types::FaultSummary> {
        let id = state.next_id.fetch_add(1, Ordering::SeqCst) as u64;
        state
            .records
            .lock()
            .await
            .push(format!("fault-inject:{id}"));
        Json(crate::smoker::types::FaultSummary {
            author: None,
            task_index: None,
            id,
            fault_type: request.fault_type.to_string(),
            kind: request.fault_type.clone(),
            target_service: request.target_service,
            namespace: request.namespace.clone(),
            target_instance: request.target_instance,
            target_node: request.target_node,
            remaining_secs: request.duration.as_secs(),
            started_at_unix_secs: None,
            duration_secs: None,
            reason: None,
            injected_by: "runner-test".to_string(),
            node: None,
            routed: Vec::new(),
            injection: None,
            nodes: Vec::new(),
        })
    }

    async fn clear_mock_fault(
        State(state): State<LeaseMockState>,
        Path(id): Path<u64>,
    ) -> Json<serde_json::Value> {
        state.records.lock().await.push(format!("fault-clear:{id}"));
        Json(serde_json::json!({ "message": "cleared" }))
    }

    async fn spawn_lease_server() -> (String, Arc<tokio::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let records = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let state = LeaseMockState {
            records: Arc::clone(&records),
            next_id: Arc::new(AtomicUsize::new(1)),
        };
        let app = Router::new()
            .route("/v1/test/leases", post(create_mock_lease))
            .route("/v1/test/leases/{id}", delete(release_mock_lease))
            .route("/v1/fault", post(inject_mock_fault))
            .route("/v1/fault/{id}", delete(clear_mock_fault))
            .route("/v1/cluster/nodes", axum::routing::get(empty_mock_list))
            .route("/v1/status", axum::routing::get(empty_mock_list))
            .with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address, records)
    }

    /// A lease server whose namespace holds one `pending` instance of
    /// `registry-web` until the lease is released, and whose events name it.
    /// Records the order of status reads, event reads and the release.
    async fn spawn_stuck_app_server() -> (String, Arc<tokio::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let records = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let state = LeaseMockState {
            records: Arc::clone(&records),
            next_id: Arc::new(AtomicUsize::new(1)),
        };
        async fn status(State(state): State<LeaseMockState>) -> Json<Vec<InstanceStatus>> {
            let mut records = state.records.lock().await;
            let released = records.iter().any(|entry| entry.starts_with("release:"));
            records.push("status".to_string());
            if released {
                return Json(Vec::new());
            }
            let mut stuck = instance("registry-web", "rbtest-fixed-00");
            stuck.state = "pending".to_string();
            stuck.reason = Some("pulling image".to_string());
            Json(vec![stuck])
        }
        async fn events(State(state): State<LeaseMockState>) -> Json<serde_json::Value> {
            state.records.lock().await.push("events".to_string());
            Json(serde_json::json!({
                "events": [
                    {"sequence": 1, "timestamp": 1795148235, "kind": "deploy",
                     "severity": "info", "app": "registry-web", "namespace": "rbtest-fixed-00",
                     "node": "node-1", "message": "pull started for registry-web"},
                    {"sequence": 2, "timestamp": 1795148236, "kind": "deploy",
                     "severity": "info", "app": "registry-web", "namespace": "someone-else",
                     "node": "node-1", "message": "another namespace's app"}
                ],
                "warnings": []
            }))
        }
        async fn read_lease(State(state): State<LeaseMockState>) -> StatusCode {
            state.records.lock().await.push("lease".to_string());
            StatusCode::NOT_FOUND
        }
        let app = Router::new()
            .route("/v1/test/leases", post(create_mock_lease))
            .route(
                "/v1/test/leases/{id}",
                delete(release_mock_lease).get(read_lease),
            )
            .route("/v1/cluster/nodes", get(empty_mock_list))
            .route("/v1/status", get(status))
            .route("/v1/events", get(events))
            .with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address, records)
    }

    /// A lease server that answers the first `refusals` creations with
    /// `status` and `body`, then grants leases as [`create_mock_lease`] does.
    async fn spawn_refusing_lease_server(
        refusals: usize,
        status: StatusCode,
        body: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let attempts = Arc::new(AtomicUsize::new(0));
        let state = LeaseMockState {
            records: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            next_id: Arc::new(AtomicUsize::new(1)),
        };
        let counter = Arc::clone(&attempts);
        let create = move |State(state): State<LeaseMockState>,
                           Json(request): Json<serde_json::Value>| {
            let counter = Arc::clone(&counter);
            async move {
                use axum::response::IntoResponse;
                if counter.fetch_add(1, Ordering::SeqCst) < refusals {
                    return (status, body).into_response();
                }
                create_mock_lease(State(state), Json(request))
                    .await
                    .into_response()
            }
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/v1/test/leases", post(create))
            .route("/v1/test/leases/{id}", delete(release_mock_lease))
            .route("/v1/cluster/nodes", get(empty_mock_list))
            .route("/v1/status", get(empty_mock_list))
            .with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address, attempts)
    }

    #[tokio::test]
    async fn lease_creation_retries_while_the_cluster_has_no_leader() {
        // #510: a short leader change answers lease creation with a 503
        // "retry shortly". The runner waits it out instead of failing the case.
        async fn passes(_ctx: TestContext) -> Result<(), String> {
            Ok(())
        }
        let (address, attempts) = spawn_refusing_lease_server(
            2,
            StatusCode::SERVICE_UNAVAILABLE,
            "no cluster leader known yet; retry shortly",
        )
        .await;
        let mut cfg = config(
            BunClient::new_with_token(&address, None),
            full_capabilities(),
            1,
        );
        cfg.fixed_namespace = Some("rbtest-leaderless".to_string());
        cfg.lease_ownership = LeaseOwnership::Required;

        let report = run(vec![case("passes", &[], testkit_case!(passes))], cfg)
            .await
            .unwrap();

        assert_eq!(report.passed, 1, "{:?}", report.results[0].outcome);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn lease_creation_does_not_retry_other_refusals() {
        async fn passes(_ctx: TestContext) -> Result<(), String> {
            Ok(())
        }
        let (address, attempts) =
            spawn_refusing_lease_server(1, StatusCode::FORBIDDEN, "test leases are disabled").await;
        let mut cfg = config(
            BunClient::new_with_token(&address, None),
            full_capabilities(),
            1,
        );
        cfg.fixed_namespace = Some("rbtest-refused".to_string());
        cfg.lease_ownership = LeaseOwnership::Required;

        let report = run(vec![case("passes", &[], testkit_case!(passes))], cfg)
            .await
            .unwrap();

        assert_eq!(report.unknown, 1);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    /// A case that must pass gets seconds: its lease, body and teardown
    /// cross HTTP, which a loaded host can slow past any sub-second budget
    /// (#2801).
    const PASSING_CASE_TIMEOUT: Duration = Duration::from_secs(30);

    /// A case that must time out never finishes, so this is how long it
    /// takes. It still covers the case's lease creation, which crosses
    /// HTTP, and its sub-second part rounds the lease up.
    const TIMING_OUT_CASE_TIMEOUT: Duration = Duration::from_millis(2_500);

    /// A leased run's configuration against the mock lease server.
    fn leased_config(
        address: &str,
        namespace: &str,
        parallel: usize,
        timeout: Duration,
    ) -> RunConfig {
        let mut cfg = config(
            BunClient::new_with_token(address, None),
            full_capabilities(),
            parallel,
        );
        cfg.fixed_namespace = Some(namespace.to_string());
        cfg.lease_ownership = LeaseOwnership::Required;
        cfg.timeout = timeout;
        cfg
    }

    /// The lease TTL the runner asks for, written out: the case's budget,
    /// the capture and the teardown, rounded up to a whole second.
    fn expected_ttl(timeout: Duration) -> u64 {
        let lifetime = timeout + CAPTURE_BUDGET + teardown_timeout();
        lifetime.as_secs() + u64::from(lifetime.subsec_nanos() > 0)
    }

    #[tokio::test]
    async fn production_runner_releases_leases_after_pass_fail_and_timeout() {
        static TIMED_OUT_BODY_DROPPED: AtomicBool = AtomicBool::new(false);
        /// Notes that the timed-out body was cancelled, not left running.
        struct NoteDrop;
        impl Drop for NoteDrop {
            fn drop(&mut self) {
                TIMED_OUT_BODY_DROPPED.store(true, Ordering::SeqCst);
            }
        }

        async fn passes(_ctx: TestContext) -> Result<(), String> {
            Ok(())
        }
        async fn fails(_ctx: TestContext) -> Result<(), String> {
            Err("expected failure".to_string())
        }
        async fn times_out(_ctx: TestContext) -> Result<(), String> {
            let _dropped = NoteDrop;
            std::future::pending::<()>().await;
            Ok(())
        }
        TIMED_OUT_BODY_DROPPED.store(false, Ordering::SeqCst);
        let (address, records) = spawn_lease_server().await;

        let finished = run(
            vec![
                case("passes", &[], testkit_case!(passes)),
                case("fails", &[], testkit_case!(fails)),
            ],
            leased_config(&address, "rbtest-fixed", 2, PASSING_CASE_TIMEOUT),
        )
        .await
        .unwrap();
        let timed_out = run(
            vec![case("times_out", &[], testkit_case!(times_out))],
            leased_config(&address, "rbtest-late", 1, TIMING_OUT_CASE_TIMEOUT),
        )
        .await
        .unwrap();

        assert_eq!(finished.passed, 1, "{:?}", finished.results);
        assert_eq!(finished.failed, 1, "{:?}", finished.results);
        assert_eq!(timed_out.unknown, 1);
        assert!(
            matches!(
                &timed_out.results[0].outcome,
                TestOutcome::Unknown { kind: UnknownKind::TimedOut, reason }
                    if reason.starts_with("case exceeded")
            ),
            "{:?}",
            timed_out.results[0].outcome
        );
        // The runner aborts and joins a timed-out body before cleanup.
        assert!(
            TIMED_OUT_BODY_DROPPED.load(Ordering::SeqCst),
            "timed-out case body kept running after cleanup"
        );
        assert!(
            finished
                .results
                .iter()
                .chain(&timed_out.results)
                .all(|result| result.cleanup == CleanupOutcome::Confirmed)
        );
        let mut observed = records.lock().await.clone();
        observed.sort();
        let ttl = expected_ttl(PASSING_CASE_TIMEOUT);
        // The sub-second part of the timing-out case's budget rounds its
        // lease up by one second.
        let short_ttl = (CAPTURE_BUDGET + teardown_timeout()).as_secs() + 3;
        assert_eq!(expected_ttl(TIMING_OUT_CASE_TIMEOUT), short_ttl);
        assert_eq!(
            observed,
            vec![
                format!("create:rbtest-fixed-00:{ttl}"),
                format!("create:rbtest-fixed-01:{ttl}"),
                format!("create:rbtest-late-00:{short_ttl}"),
                "release:lease-1".to_string(),
                "release:lease-2".to_string(),
                "release:lease-3".to_string(),
            ]
        );
    }

    /// #2206: `allow_from` only governs callers from another namespace, so a
    /// firewall case needs a second namespace with a lease of its own.
    #[tokio::test]
    async fn a_case_with_a_peer_namespace_holds_a_second_lease_and_releases_both() {
        async fn uses_peer(ctx: TestContext) -> Result<(), String> {
            let peer = ctx.peer().ok_or("no peer namespace")?;
            if peer.namespace != format!("{}-peer", ctx.namespace) {
                return Err(format!("peer namespace is {}", peer.namespace));
            }
            if peer.lease_id.is_none() || peer.lease_id == ctx.lease_id {
                return Err("the peer namespace has no lease of its own".to_string());
            }
            if peer.peer().is_some() {
                return Err("a peer has a peer".to_string());
            }
            Ok(())
        }
        async fn has_no_peer(ctx: TestContext) -> Result<(), String> {
            match ctx.peer() {
                Some(peer) => Err(format!("unexpected peer {}", peer.namespace)),
                None => Ok(()),
            }
        }
        let (address, records) = spawn_lease_server().await;
        let cfg = leased_config(&address, "rbtest-pair", 1, PASSING_CASE_TIMEOUT);
        let mut paired = case("uses_peer", &[], testkit_case!(uses_peer));
        paired.peer_namespace = true;

        let report = run(
            vec![paired, case("has_no_peer", &[], testkit_case!(has_no_peer))],
            cfg,
        )
        .await
        .unwrap();

        assert_eq!(report.passed, 2, "{:?}", report.results);
        assert!(
            report
                .results
                .iter()
                .all(|result| result.cleanup == CleanupOutcome::Confirmed)
        );
        let mut observed = records.lock().await.clone();
        observed.sort();
        let ttl = expected_ttl(PASSING_CASE_TIMEOUT);
        assert_eq!(
            observed,
            vec![
                format!("create:rbtest-pair-00-peer:{ttl}"),
                format!("create:rbtest-pair-00:{ttl}"),
                format!("create:rbtest-pair-01:{ttl}"),
                "release:lease-1".to_string(),
                "release:lease-2".to_string(),
                "release:lease-3".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_peer_lease_releases_the_case_lease_and_is_unknown() {
        async fn must_not_run(_ctx: TestContext) -> Result<(), String> {
            panic!("case ran without its peer namespace");
        }
        let records = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let state = LeaseMockState {
            records: Arc::clone(&records),
            next_id: Arc::new(AtomicUsize::new(1)),
        };
        let create = |State(state): State<LeaseMockState>,
                      Json(request): Json<serde_json::Value>| async move {
            use axum::response::IntoResponse;
            if request["namespace"]
                .as_str()
                .is_some_and(|namespace| namespace.ends_with("-peer"))
            {
                return (
                    StatusCode::FORBIDDEN,
                    "token scope does not allow the requested test namespace",
                )
                    .into_response();
            }
            create_mock_lease(State(state), Json(request))
                .await
                .into_response()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/v1/test/leases", post(create))
            .route("/v1/test/leases/{id}", delete(release_mock_lease))
            .route("/v1/cluster/nodes", get(empty_mock_list))
            .route("/v1/status", get(empty_mock_list))
            .with_state(state);
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut cfg = config(
            BunClient::new_with_token(&address, None),
            full_capabilities(),
            1,
        );
        cfg.fixed_namespace = Some("rbtest-lonely".to_string());
        cfg.lease_ownership = LeaseOwnership::Required;
        let mut paired = case("must_not_run", &[], testkit_case!(must_not_run));
        paired.peer_namespace = true;

        let report = run(vec![paired], cfg).await.unwrap();

        assert_eq!(report.unknown, 1);
        let result = &report.results[0];
        assert!(
            matches!(&result.outcome, TestOutcome::Unknown { reason, .. } if reason.contains("peer namespace")),
            "{:?}",
            result.outcome
        );
        assert_eq!(result.cleanup, CleanupOutcome::Confirmed);
        assert!(
            records
                .lock()
                .await
                .contains(&"release:lease-1".to_string())
        );
    }

    #[tokio::test]
    async fn runner_reverses_exact_owned_faults_after_timeout_and_panic() {
        fn request() -> crate::smoker::types::FaultRequest {
            crate::smoker::types::FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: crate::smoker::types::FaultType::NodeKill {
                    kill_containers: false,
                },
                target_service: String::new(),
                namespace: None,
                target_instance: None,
                target_node: Some("node-a".to_string()),
                duration: Duration::from_secs(30),
                injected_by: String::new(),
                reason: Some("runner ownership test".to_string()),
                include_leader: false,
                override_safety: false,
                acknowledged: true,
            }
        }

        async fn times_out(ctx: TestContext) -> Result<(), String> {
            ctx.chaos()
                .inject_fault(ctx.client.clone(), &request())
                .await?;
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
        async fn panics(ctx: TestContext) -> Result<(), String> {
            ctx.chaos()
                .inject_fault(ctx.client.clone(), &request())
                .await?;
            panic!("after fault injection");
        }

        let (address, records) = spawn_lease_server().await;
        // The panicking case gets a passing case's budget; only the case
        // that must time out gets a short one (#2801).
        let timed_out = run(
            vec![case("times_out", &[], testkit_case!(times_out))],
            leased_config(&address, "rbtest-chaos-late", 1, TIMING_OUT_CASE_TIMEOUT),
        )
        .await
        .unwrap();
        let panicked = run(
            vec![case("panics", &[], testkit_case!(panics))],
            leased_config(&address, "rbtest-chaos-owner", 1, PASSING_CASE_TIMEOUT),
        )
        .await
        .unwrap();

        assert!(
            matches!(
                &timed_out.results[0].outcome,
                TestOutcome::Unknown { kind: UnknownKind::TimedOut, reason }
                    if reason.starts_with("case exceeded")
            ),
            "{:?}",
            timed_out.results[0].outcome
        );
        assert!(
            matches!(
                &panicked.results[0].outcome,
                TestOutcome::Unknown {
                    kind: UnknownKind::Panicked,
                    ..
                }
            ),
            "{:?}",
            panicked.results[0].outcome
        );
        assert!(
            timed_out
                .results
                .iter()
                .chain(&panicked.results)
                .all(|result| result.cleanup == CleanupOutcome::Confirmed),
            "{:?} {:?}",
            timed_out.results,
            panicked.results
        );
        let observed = records.lock().await;
        assert_eq!(
            observed
                .iter()
                .filter(|record| record.starts_with("fault-inject:"))
                .count(),
            2
        );
        assert_eq!(
            observed
                .iter()
                .filter(|record| record.starts_with("fault-clear:"))
                .count(),
            2
        );
    }

    /// V02 soak: teardown gave the lease release 30 s, less than one owner's
    /// retirement may take, so a passing case reported cleanup `unknown`.
    #[test]
    fn teardown_outlasts_the_lease_release_budget() {
        let release = crate::relish::client::lease_release_budget();
        assert!(teardown_timeout() > release, "{:?}", teardown_timeout());
        assert!(release > Duration::from_secs(30), "{release:?}");
    }

    #[tokio::test]
    async fn runner_refuses_a_lease_shorter_than_case_plus_cleanup() {
        async fn must_not_run(_ctx: TestContext) -> Result<(), String> {
            panic!("case ran without a sufficient ownership lifetime");
        }
        let mut capabilities = full_capabilities();
        capabilities.test_policy.max_lease_seconds = 30;
        let mut cfg = config(dead_client(), capabilities, 1);
        cfg.lease_ownership = LeaseOwnership::Required;
        cfg.timeout = Duration::from_millis(1);

        let report = run(
            vec![case("must_not_run", &[], testkit_case!(must_not_run))],
            cfg,
        )
        .await
        .unwrap();

        assert!(matches!(
            report.results[0].outcome,
            TestOutcome::Unknown {
                kind: UnknownKind::MissingEvidence,
                ..
            }
        ));
        assert_eq!(report.results[0].cleanup, CleanupOutcome::NotRequired);
    }

    /// A minimal HTTP/1.1 mock that answers `GET /v1/status` with a fixed
    /// instance list and records every `POST /v1/stop/...` path. Enough to
    /// prove the runner tears down; not a general server.
    async fn spawn_stop_recorder(
        status_body: String,
    ) -> (String, Arc<tokio::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let recorder = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let recorder_for_task = Arc::clone(&recorder);
        let remaining: Vec<InstanceStatus> = serde_json::from_str(&status_body).unwrap();
        let remaining = Arc::new(tokio::sync::Mutex::new(remaining));
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let recorder = Arc::clone(&recorder_for_task);
                let remaining = Arc::clone(&remaining);
                tokio::spawn(handle_mock_conn(socket, recorder, remaining));
            }
        });
        (address, recorder)
    }

    async fn handle_mock_conn(
        mut socket: TcpStream,
        recorder: Arc<tokio::sync::Mutex<Vec<String>>>,
        remaining: Arc<tokio::sync::Mutex<Vec<InstanceStatus>>>,
    ) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match socket.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(_) => return,
            }
        }
        let request = String::from_utf8_lossy(&buf);
        let request_line = request.lines().next().unwrap_or("");
        let response = if request_line.starts_with("GET /v1/status") {
            let status_body = serde_json::to_string(&*remaining.lock().await).unwrap();
            mock_response(200, &status_body)
        } else if request_line.starts_with("POST /v1/stop/") {
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            recorder.lock().await.push(path.clone());
            if let Some(target) = path.strip_prefix("/v1/stop/")
                && let Some((app, namespace)) = target.split_once('/')
            {
                remaining
                    .lock()
                    .await
                    .retain(|instance| instance.app_name != app || instance.namespace != namespace);
            }
            mock_response(200, "")
        } else {
            mock_response(404, "")
        };
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.flush().await;
    }

    fn mock_response(status: u16, body: &str) -> String {
        let reason = if status == 200 { "OK" } else { "Not Found" };
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn instance(app: &str, namespace: &str) -> InstanceStatus {
        InstanceStatus {
            id: format!("{app}-0"),
            app_name: app.to_string(),
            namespace: namespace.to_string(),
            state: "running".to_string(),
            restart_count: 0,
            host_port: None,
            exit_code: None,
            pid: None,
            runtime_unknown: false,
            status_age_ms: None,
            age_seconds: None,
            image: None,
            data_on_node: false,
            sidecars: Vec::new(),
            reason: None,
            health: None,
            runtime_state: None,
        }
    }

    #[tokio::test]
    async fn teardown_runs_after_pass_fail_and_timeout() {
        // One leftover app per case namespace. run_id "td" + indices 0..2 →
        // rbtest-td-00 / -01 / -02.
        let namespaces = ["rbtest-td-00", "rbtest-td-01", "rbtest-td-02"];
        let instances: Vec<InstanceStatus> = namespaces
            .iter()
            .map(|ns| instance("leftover", ns))
            .collect();
        let status_body = serde_json::to_string(&instances).unwrap();
        let (address, recorder) = spawn_stop_recorder(status_body).await;
        let client = BunClient::new_with_token(&address, None);

        async fn passes(_ctx: TestContext) -> Result<(), String> {
            Ok(())
        }
        async fn fails(_ctx: TestContext) -> Result<(), String> {
            Err("nope".to_string())
        }
        async fn slow(_ctx: TestContext) -> Result<(), String> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(())
        }
        let cases = vec![
            case("passes", &[], testkit_case!(passes)),
            case("fails", &[], testkit_case!(fails)),
            case("slow", &[], testkit_case!(slow)),
        ];

        let mut cfg = config(client, full_capabilities(), 4);
        cfg.run_id = "td".to_string();
        cfg.timeout = Duration::from_millis(50);
        let report = run(cases, cfg).await.unwrap();

        assert_eq!(report.total, 3);
        // Give any trailing teardown connections a moment to be recorded.
        let stops = recorder.lock().await.clone();
        let mut stopped: Vec<String> = stops;
        stopped.sort();
        assert_eq!(
            stopped,
            vec![
                "/v1/stop/leftover/rbtest-td-00".to_string(),
                "/v1/stop/leftover/rbtest-td-01".to_string(),
                "/v1/stop/leftover/rbtest-td-02".to_string(),
            ],
            "every case — pass, fail and timeout — must be torn down"
        );
    }

    #[test]
    fn now_rfc3339_looks_like_a_timestamp() {
        let stamp = now_rfc3339();
        assert_eq!(stamp.len(), 20, "{stamp}");
        assert!(stamp.ends_with('Z'), "{stamp}");
        assert_eq!(&stamp[4..5], "-", "{stamp}");
        assert_eq!(&stamp[10..11], "T", "{stamp}");
        // Parses back as an RFC 3339 instant if the feature is on; at minimum
        // the year is four digits.
        assert!(stamp[..4].chars().all(|c| c.is_ascii_digit()), "{stamp}");
    }

    /// #1527: the Mac fell asleep 11 s into the node-jobs catalogue case
    /// and woke 518 s later. The case's deadline doesn't count sleep, but
    /// its lease's expiry does, so the case failed with nothing that said
    /// the host had slept.
    #[test]
    fn a_host_that_slept_through_a_case_is_named_in_its_outcome() {
        let note = host_suspension_note(Duration::from_secs(608), Duration::from_secs(90))
            .expect("a 518 s gap is a suspension");
        assert!(note.contains("ran 518 s ahead"), "{note}");
        let mut timed_out = TestOutcome::timed_out("case", 90_000);
        append_reason(&mut timed_out, &note);
        let TestOutcome::Unknown { reason, .. } = &timed_out else {
            panic!("a timeout stays unknown: {timed_out:?}");
        };
        assert!(
            reason.starts_with("case exceeded its 90000 ms deadline; the host's wall clock"),
            "{reason}"
        );
        let mut failed = TestOutcome::Fail {
            reason: "no row".into(),
        };
        append_reason(&mut failed, &note);
        assert!(matches!(&failed, TestOutcome::Fail { reason } if reason.contains("slept")));
        let mut passed = TestOutcome::Pass;
        append_reason(&mut passed, &note);
        assert_eq!(passed, TestOutcome::Pass);
    }

    #[test]
    fn ordinary_clock_drift_is_not_called_a_suspension() {
        for (wall, monotonic) in [(90_000, 90_000), (90_500, 90_000), (89_000, 90_000)] {
            assert_eq!(
                host_suspension_note(
                    Duration::from_millis(wall),
                    Duration::from_millis(monotonic)
                ),
                None
            );
        }
    }
}
