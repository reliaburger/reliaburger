//! A partition from one app answers only once it reaches every instance of
//! the app (#625).
//!
//! The partition is keyed by each caller's cgroup, which the runtime names
//! only when asked, and the injecting turn asks under its 500 ms budget. Here
//! the first read answers at once and each later one outlasts the whole
//! turn, as runc's owner did on a loaded runner: the first of three
//! frontends fits the turn and the other two don't. Each read used to take
//! 300 ms, so which fitted depended on the wall clock, and a starved host
//! could push the first past the deadline too (#1641).
//!
//! The turn's deadline runs on tokio's paused clock, like the mock's slow
//! reads, so a prompt read always fits and a stalled one never does,
//! however late a starved host runs the test (#2955).

use super::loop_harness::replicated;
use super::*;
use crate::bun::agent::fault_coverage::Injection;
use crate::smoker::network::LateCuts;
use crate::smoker::types::{FaultRequest, FaultSummary, FaultType};

fn partition_from_frontend() -> FaultRequest {
    FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::Partition {
            source_app: Some("frontend".into()),
        },
        target_service: "redis".into(),
        namespace: Some("default".into()),
        target_instance: None,
        target_node: None,
        duration: std::time::Duration::from_secs(60),
        injected_by: "test".into(),
        reason: None,
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    }
}

/// Three frontends, a partition from them in the registry, and a turn that
/// has just read their cgroups slowly, as `InjectFault`'s does.
async fn partition_after_a_slow_turn() -> (TestAgent, MockGrill, crate::smoker::types::FaultRule) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("frontend", 3)).await);
    let rule = agent.fault_registry.insert(&partition_from_frontend());
    grill.set_prompt_workload_cgroup_reads(1);
    grill.set_workload_cgroup_delay(Some(STALLED_CGROUP_READ));
    tokio::time::pause();
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    agent.local_callers().await;
    agent.turn_deadline = None;
    (agent, grill, rule)
}

fn pending_ids(agent: &TestAgent) -> Vec<String> {
    let mut ids: Vec<String> = agent
        .network_faults
        .pending_callers
        .iter()
        .map(|caller| caller.id.0.clone())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn a_caller_whose_cgroup_read_outlasts_the_turn_is_pending() {
    let (agent, _grill, _rule) = partition_after_a_slow_turn().await;
    // The supervisor lists instances in no fixed order, so which frontend
    // fits the turn varies; two of the three never do.
    let pending = pending_ids(&agent);
    assert_eq!(pending.len(), 2, "{pending:?}");
    assert!(
        pending
            .iter()
            .all(|id| id.starts_with("default__frontend-")),
        "{pending:?}"
    );
}

#[tokio::test]
async fn an_injection_answers_only_after_its_unnamed_callers_are_read() {
    let (mut agent, _grill, rule) = partition_after_a_slow_turn().await;
    let (response, mut answer) = oneshot::channel();
    agent
        .answer_fault_injection(Injection::new(
            rule.id,
            FaultSummary::from(&rule),
            LateCuts::default(),
            response,
        ))
        .await;
    assert!(
        answer.try_recv().is_err(),
        "the partition was reported in place before two frontends were read"
    );

    let read = agent.follow_ups.join_next_with_id().await.unwrap();
    agent.apply_follow_up(read).await;
    let summary = answer.await.unwrap().expect("every frontend was read");
    assert_eq!(summary.id, rule.id.0);
    assert!(agent.follow_ups.is_empty());
}

#[tokio::test]
async fn an_injection_cleared_while_its_callers_are_read_is_refused() {
    let (mut agent, _grill, rule) = partition_after_a_slow_turn().await;
    let (response, answer) = oneshot::channel();
    agent
        .answer_fault_injection(Injection::new(
            rule.id,
            FaultSummary::from(&rule),
            LateCuts::default(),
            response,
        ))
        .await;
    agent.fault_registry.remove(rule.id);

    let read = agent.follow_ups.join_next_with_id().await.unwrap();
    agent.apply_follow_up(read).await;
    let error = answer.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("cleared"), "{error}");
}

#[tokio::test]
async fn an_injection_with_every_caller_named_answers_in_its_turn() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("frontend", 3)).await);
    let rule = agent.fault_registry.insert(&partition_from_frontend());
    tokio::time::pause();
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    agent.local_callers().await;
    let (response, mut answer) = oneshot::channel();
    agent
        .answer_fault_injection(Injection::new(
            rule.id,
            FaultSummary::from(&rule),
            LateCuts::default(),
            response,
        ))
        .await;
    assert!(answer.try_recv().unwrap().is_ok());
    assert!(agent.follow_ups.is_empty());
}

/// A runtime read that outlasts the whole turn, as runc's owner lock did
/// under the 0.2.6 jobs final (#1601).
const STALLED_CGROUP_READ: std::time::Duration = std::time::Duration::from_millis(700);

/// One frontend, a partition from it in the registry as `InjectFault` puts
/// it there, and a turn deadline running.
async fn one_frontend_and_a_partition() -> (
    TestAgent,
    MockGrill,
    crate::smoker::types::FaultRule,
    InstanceId,
) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, replicated("frontend", 1)).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    let rule = agent.fault_registry.insert(&partition_from_frontend());
    tokio::time::pause();
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    (agent, grill, rule, id)
}

/// Inject `rule` the way `InjectFault` does once its check passes, and
/// return the answer after every follow-up read has come back.
async fn answer_after_follow_ups(
    agent: &mut TestAgent,
    rule: &crate::smoker::types::FaultRule,
) -> Result<FaultSummary, BunError> {
    agent.turn_deadline = None;
    let (response, mut answer) = oneshot::channel();
    agent
        .answer_fault_injection(Injection::new(
            rule.id,
            FaultSummary::from(rule),
            LateCuts::default(),
            response,
        ))
        .await;
    while let Some(read) = agent.follow_ups.join_next_with_id().await {
        agent.apply_follow_up(read).await;
    }
    answer.try_recv().expect("the injection was answered")
}

/// The source is running, but the runtime can't name its cgroup before the
/// turn's deadline. That is "not yet", not "no": the partition is accepted,
/// a follow-up read proves the caller off the loop, and only then does the
/// operator hear it is in (#1601).
#[tokio::test]
async fn a_partition_whose_only_source_misses_the_turn_deadline_is_not_refused() {
    let (mut agent, grill, rule, id) = one_frontend_and_a_partition().await;
    grill.set_workload_cgroup(&id, 4242);
    grill.set_workload_cgroup_delay(Some(STALLED_CGROUP_READ));

    agent
        .check_fault_sources(&rule)
        .await
        .expect("a pending source is not a missing one");
    let summary = answer_after_follow_ups(&mut agent, &rule)
        .await
        .expect("the follow-up read proved the frontend");
    assert_eq!(summary.id, rule.id.0);
    assert_eq!(
        agent.network_faults.caller_cgroups.get(&id),
        Some(&(0, 4242)),
        "the fault is keyed by the caller's proven cgroup"
    );
    assert!(agent.fault_registry.get(rule.id).is_some());
}

/// A pending source the follow-up read then finds no cgroup for is refused,
/// for the same reason as one refused in the turn: the rule would key
/// nothing and never take effect.
#[tokio::test]
async fn a_pending_source_later_found_to_have_no_cgroup_is_refused() {
    let (mut agent, grill, rule, _id) = one_frontend_and_a_partition().await;
    grill.set_workload_cgroup_delay(Some(STALLED_CGROUP_READ));

    agent.check_fault_sources(&rule).await.unwrap();
    let error = answer_after_follow_ups(&mut agent, &rule)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("verified workload cgroup"), "{error}");
    assert!(agent.fault_registry.get(rule.id).is_none());
}

#[tokio::test]
async fn a_partition_from_an_app_with_no_running_instance_is_refused() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let rule = agent.fault_registry.insert(&partition_from_frontend());
    tokio::time::pause();
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    let error = agent.check_fault_sources(&rule).await.unwrap_err();
    assert_eq!(
        error,
        "no running instance of source app frontend on this node has a verified workload cgroup"
    );
}

/// The runtime answered in time and said the source has no cgroup it can
/// prove: a real refusal, not a timeout.
#[tokio::test]
async fn a_partition_whose_source_has_no_verified_cgroup_is_refused() {
    let (mut agent, _grill, rule, _id) = one_frontend_and_a_partition().await;
    let error = agent.check_fault_sources(&rule).await.unwrap_err();
    assert_eq!(
        error,
        "no running instance of source app frontend on this node has a verified workload cgroup"
    );
    assert!(agent.network_faults.pending_callers.is_empty());
}

/// A partition from the job `render`.
fn partition_from_render() -> FaultRequest {
    FaultRequest {
        fault_type: FaultType::Partition {
            source_app: Some("render".into()),
        },
        ..partition_from_frontend()
    }
}

/// One running attempt of the job `render`, in a runtime instance of its
/// own, a partition from it in the registry, and a turn deadline running.
fn one_render_attempt_and_a_partition() -> (
    TestAgent,
    MockGrill,
    crate::smoker::types::FaultRule,
    InstanceId,
    crate::bun::live_attempts::AttemptListing,
) {
    use crate::bun::live_attempts::{AttemptHandle, LiveAttempt};
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let id = InstanceId("default/render-42-0".into());
    let listing = agent.live_attempts().register(LiveAttempt {
        namespace: "default".into(),
        job: "render".into(),
        batch_id: 42,
        task_count: 1,
        index: 0,
        attempt: 1,
        handle: AttemptHandle::Instance(id.clone()),
        cgroup: None,
        shared_executor: None,
    });
    let rule = agent.fault_registry.insert(&partition_from_render());
    tokio::time::pause();
    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    (agent, grill, rule, id, listing)
}

/// A job attempt is a source like an app instance: a runtime that can't
/// name its cgroup before the turn's deadline is "not yet", not "no". The
/// follow-up read proves it, and the proof outlives the next reconcile, so
/// the partition keys the attempt even while the runtime stays slow (#1602).
#[tokio::test]
async fn a_partition_whose_only_source_attempt_misses_the_turn_deadline_is_not_refused() {
    let (mut agent, grill, rule, id, _listing) = one_render_attempt_and_a_partition();
    grill.set_workload_cgroup(&id, 4343);
    grill.set_workload_cgroup_delay(Some(STALLED_CGROUP_READ));

    agent
        .check_fault_sources(&rule)
        .await
        .expect("a pending attempt is not a missing one");
    answer_after_follow_ups(&mut agent, &rule)
        .await
        .expect("the follow-up read proved the attempt");
    assert!(agent.fault_registry.get(rule.id).is_some());

    agent.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    let callers = agent.local_callers().await;
    let caller = callers
        .iter()
        .find(|caller| caller.instance_id == id.0)
        .expect("the attempt is a caller");
    assert_eq!(
        caller.cgroup_id,
        Some(4343),
        "the attempt keeps its proven cgroup while the runtime is slow"
    );
}

/// A pending attempt the follow-up read finds no cgroup for is refused, as
/// a pending app instance is.
#[tokio::test]
async fn a_pending_source_attempt_later_found_to_have_no_cgroup_is_refused() {
    let (mut agent, grill, rule, _id, _listing) = one_render_attempt_and_a_partition();
    grill.set_workload_cgroup_delay(Some(STALLED_CGROUP_READ));

    agent.check_fault_sources(&rule).await.unwrap();
    let error = answer_after_follow_ups(&mut agent, &rule)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("verified workload cgroup"), "{error}");
    assert!(agent.fault_registry.get(rule.id).is_none());
}

/// An attempt the runtime answered for in time, with no cgroup, is still
/// refused in the turn.
#[tokio::test]
async fn a_partition_whose_source_attempt_has_no_verified_cgroup_is_refused() {
    let (mut agent, _grill, rule, _id, _listing) = one_render_attempt_and_a_partition();
    let error = agent.check_fault_sources(&rule).await.unwrap_err();
    assert_eq!(
        error,
        "no running instance of source app render on this node has a verified workload cgroup"
    );
    assert!(agent.network_faults.pending_callers.is_empty());
}

#[test]
fn delays_shape_container_callers_and_skip_host_processes() {
    use crate::smoker::network::LocalCaller;
    let caller = |id: &str| LocalCaller {
        instance_id: id.into(),
        app: "frontend".into(),
        namespace: "default".into(),
        cgroup_id: None,
    };
    // On a mixed node only the container has its own address and eth0.
    let addressed = std::collections::HashSet::from(["default__frontend-0".to_string()]);
    let kept = super::super::faults::delay_callers(
        vec![
            caller("default__frontend-0"),
            caller("default__frontend-host-0"),
        ],
        &addressed,
    );
    assert_eq!(kept, vec![caller("default__frontend-0")]);
}

/// Programming a delay that outlasts the turn, or waits on an earlier Bun's
/// sweep, finishes on the next tick: the rule is in the registry. Refusing
/// the injection for it told the client a fault had failed that then went
/// ahead (#1199). Only a real failure for one of this rule's callers refuses.
#[test]
fn a_delay_still_being_programmed_is_accepted_and_only_a_real_failure_refuses() {
    use super::super::faults::{DelayFailure, delay_injection_outcome};
    let callers = vec!["default__frontend-0".to_string()];
    let pending = vec![(
        "default__frontend-0".to_string(),
        DelayFailure::Pending("programming the delay did not finish within the turn".into()),
    )];
    assert_eq!(delay_injection_outcome(&callers, &pending), Ok(()));

    let failed = vec![
        (
            "default__frontend-0".to_string(),
            DelayFailure::Pending("programming the delay did not finish within the turn".into()),
        ),
        (
            "default__frontend-0".to_string(),
            DelayFailure::Failed("RTNETLINK answers: File exists".into()),
        ),
    ];
    assert_eq!(
        delay_injection_outcome(&callers, &failed),
        Err("cannot delay traffic: RTNETLINK answers: File exists".to_string())
    );

    let elsewhere = vec![(
        "default__backend-0".to_string(),
        DelayFailure::Failed("RTNETLINK answers: File exists".into()),
    )];
    assert_eq!(delay_injection_outcome(&callers, &elsewhere), Ok(()));
}

/// The V02 soak's executor attempt retired while `tc` ran, and `tc` said
/// `RTNETLINK answers: No such device`: the attempt's veth was deleted
/// mid-program, the same race as `Cannot find device` (#1291, #1587). For
/// an attempt that waits for the next tick; an app instance still refuses.
#[test]
fn an_attempt_whose_device_vanishes_mid_tc_waits_but_an_instance_refuses() {
    use super::super::faults::{CallerNow, DelayFailure, delay_program_failure};
    use crate::smoker::network::NetnsCommandError;
    let no_such_device = NetnsCommandError::Failed {
        instance: "default__executor-4a941173577e1f8ab33007e9028c37c2-6".to_string(),
        program: "tc".to_string(),
        stderr: "RTNETLINK answers: No such device\nWe have an error talking to the kernel"
            .to_string(),
    };
    assert!(matches!(
        delay_program_failure(CallerNow::Attempt, &no_such_device),
        Some(DelayFailure::Pending(_))
    ));
    assert!(matches!(
        delay_program_failure(CallerNow::Instance, &no_such_device),
        Some(DelayFailure::Failed(_))
    ));
}

/// A runc job attempt is a delay caller too (#704), and thousands of them
/// start and finish an hour. One that finished while `tc` ran took its
/// `eth0` with it, and that refused the operator's whole delay (#1291).
/// A caller that has gone drops out; an attempt without its interface waits
/// for the next tick; an app instance that can't be shaped still refuses.
#[test]
fn a_job_attempt_that_finishes_mid_delay_does_not_refuse_the_fault() {
    use super::super::faults::{CallerNow, DelayFailure, delay_program_failure};
    use crate::smoker::network::NetnsCommandError;
    let no_device = || NetnsCommandError::Failed {
        instance: "default__executor-f2-254".to_string(),
        program: "tc".to_string(),
        stderr: "Cannot find device \"eth0\"".to_string(),
    };
    let no_namespace = || NetnsCommandError::NoNamespace {
        instance: "default__executor-f2-254".to_string(),
    };

    assert_eq!(delay_program_failure(CallerNow::Gone, &no_device()), None);
    assert_eq!(
        delay_program_failure(CallerNow::Gone, &no_namespace()),
        None
    );
    assert!(matches!(
        delay_program_failure(CallerNow::Attempt, &no_device()),
        Some(DelayFailure::Pending(_))
    ));
    assert!(matches!(
        delay_program_failure(CallerNow::Attempt, &no_namespace()),
        Some(DelayFailure::Pending(_))
    ));

    let file_exists = NetnsCommandError::Failed {
        instance: "default__executor-f2-254".to_string(),
        program: "tc".to_string(),
        stderr: "RTNETLINK answers: File exists".to_string(),
    };
    assert!(matches!(
        delay_program_failure(CallerNow::Attempt, &file_exists),
        Some(DelayFailure::Failed(_))
    ));
    assert!(matches!(
        delay_program_failure(CallerNow::Instance, &no_device()),
        Some(DelayFailure::Failed(_))
    ));
    assert_eq!(
        delay_program_failure(CallerNow::Instance, &no_namespace()),
        Some(DelayFailure::Failed(
            "instance default__executor-f2-254 has no network namespace".to_string()
        ))
    );
}
