//! `relish test` — run the built-in integration suite against the cluster.
//!
//! This is the operator-facing front door to [`crate::testkit`]. It asks the
//! node what it can do, selects the cases that suit, runs them through the
//! harness, and renders the report — human-readable by default, JSON for CI.
//!
//! The exit code is the point. A run with a failure exits non-zero so a
//! pipeline can gate on it, and that "found problems" signal is distinct from
//! "the tool couldn't run at all" (a `RelishError`, exit 1 via the usual
//! path). A development profile may accept a typed optional skip; a full
//! profile rejects required skips, unknown evidence, timeouts and unconfirmed
//! cleanup.

use crate::testkit::{self, RunConfig, TestGroup, TestOutcome, TestProfile, TestReport};

use super::client::BunClient;
use super::fault::parse_duration;
use super::output::OutputFormat;
use super::{CommandOutcome, RelishError};

/// Everything `relish test` takes from the command line.
pub struct TestArgs {
    /// `--filter scheduling,firewall`; `None` runs every group.
    pub filter: Option<String>,
    /// `--parallel`: maximum cases running at once.
    pub parallel: usize,
    /// `--timeout`: per-case budget, e.g. `"120s"`.
    pub timeout: String,
    /// `--chaos`: run the chaos suite instead of the integration suite.
    pub chaos: bool,
    /// `--yes`: acknowledge real fault injection without expanding authority.
    pub yes: bool,
    /// Acceptance policy for required cases and known skips.
    pub profile: String,
    /// `--namespace`: readable base for each case's isolated namespace.
    pub namespace: Option<String>,
    /// `--output`: how to render the report.
    pub output: OutputFormat,
}

/// Run the suite against the local agent (honouring the global endpoint
/// override).
pub async fn run(args: TestArgs) -> Result<CommandOutcome, RelishError> {
    run_with_client(args, &BunClient::default_local()).await
}

async fn run_with_client(
    args: TestArgs,
    client: &BunClient,
) -> Result<CommandOutcome, RelishError> {
    let timeout = parse_duration(&args.timeout)?;
    if timeout.is_zero() {
        return Err(RelishError::InvalidFlag {
            flag: "timeout".to_string(),
            reason: "must be greater than zero".to_string(),
        });
    }
    let profile: TestProfile = args
        .profile
        .parse()
        .map_err(|reason| RelishError::InvalidFlag {
            flag: "profile".to_string(),
            reason,
        })?;
    if let Some(namespace) = &args.namespace
        && (!testkit::TestContext::is_test_namespace(namespace)
            || !testkit::lease::valid_test_namespace(&format!("{namespace}-00")))
    {
        return Err(RelishError::InvalidFlag {
            flag: "namespace".to_string(),
            reason:
                "must be a DNS-label prefix beginning rbtest- and leave room for a per-case suffix"
                    .to_string(),
        });
    }

    // The whole harness keys off capabilities, so a node we can't ask is a
    // hard error, not an empty run that looks like a pass.
    // Every case changes the cluster, and how far it may go is the node's
    // test policy: a policy this relish can't read in full stops the run
    // here, before the first lease (#3404).
    let capabilities = client
        .capabilities_for_change()
        .await
        .map_err(|error| match error {
            unread @ RelishError::UnreadTestPolicy(_) => unread,
            error => RelishError::ApiError {
                status: 0,
                body: format!(
                    "could not read cluster capabilities (is the agent running?): {error}"
                ),
            },
        })?;

    let cases = if args.chaos {
        testkit::chaos::select_scenarios(args.filter.as_deref())
            .map_err(|body| RelishError::ApiError { status: 0, body })?
    } else {
        // A conformance profile runs its own group's cases; its manifest
        // says which of them it requires.
        let catalogue: Vec<testkit::TestCase> = match profile {
            TestProfile::Move => testkit::all_cases()
                .into_iter()
                .filter(|case| case.group == TestGroup::Moves)
                .collect(),
            _ => testkit::all_cases(),
        };
        testkit::select(catalogue, args.filter.as_deref().unwrap_or(""))
            .map_err(|body| RelishError::ApiError { status: 0, body })?
    };

    if args.chaos {
        confirm_chaos(&capabilities, &cases, args.yes)?;
    }

    let peer_route = testkit::context::PeerRoute::detect(client, &capabilities.node_id).await;

    let mut report = testkit::run(
        cases,
        RunConfig {
            client: client.clone(),
            capabilities,
            run_id: generate_run_id(),
            // Two individually safe node faults can be unsafe together.
            parallel: if args.chaos { 1 } else { args.parallel },
            timeout,
            chaos: args.chaos,
            profile,
            fixed_namespace: args.namespace.clone(),
            lease_ownership: testkit::runner::LeaseOwnership::Required,
            peer_route,
        },
    )
    .await
    .map_err(RelishError::TestRun)?;
    if profile == TestProfile::Move && !args.chaos {
        let filtered = args
            .filter
            .as_deref()
            .is_some_and(|filter| !filter.trim().is_empty());
        report.conformance = Some(testkit::conformance::MOVE.judge(&report.results, filtered));
    }

    render(&report, args.output)?;

    Ok(if report.failed_any() {
        CommandOutcome::Problems
    } else {
        CommandOutcome::Clean
    })
}

fn confirm_chaos(
    capabilities: &crate::bun::capabilities::ClusterCapabilities,
    cases: &[testkit::registry::TestCase],
    yes: bool,
) -> Result<(), RelishError> {
    use std::io::{IsTerminal, Write};

    let is_tty = std::io::stdin().is_terminal();
    match testkit::chaos::chaos_preflight_for_cases(
        capabilities,
        cases,
        testkit::chaos::ChaosFlags { yes },
        is_tty,
    ) {
        Ok(()) => Ok(()),
        Err(testkit::chaos::RefusalReason::InteractiveConfirmation) => {
            eprint!(
                "This will inject real faults into cluster '{}'. Type 'yes' to continue: ",
                capabilities.cluster_name
            );
            std::io::stderr().flush().map_err(RelishError::Io)?;
            let mut answer = String::new();
            std::io::stdin()
                .read_line(&mut answer)
                .map_err(RelishError::Io)?;
            if answer.trim() == "yes" {
                Ok(())
            } else {
                Err(RelishError::ChaosRefused(
                    testkit::chaos::RefusalReason::Cancelled,
                ))
            }
        }
        Err(reason) => Err(RelishError::ChaosRefused(reason)),
    }
}

/// A random 128-bit lowercase-hex tag, independent of clock resolution and PID.
/// Lease admission remains the authority if a namespace is already owned.
fn generate_run_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn render(report: &TestReport, output: OutputFormat) -> Result<(), RelishError> {
    match output {
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(report).map_err(RelishError::SerialiseJson)?;
            println!("{json}");
        }
        OutputFormat::Yaml => {
            let yaml = yaml_serde::to_string(report).map_err(RelishError::SerialiseYaml)?;
            print!("{yaml}");
        }
        OutputFormat::Human => print!("{}", render_human(report)),
    }
    Ok(())
}

/// Render a report as aligned plain text.
///
/// Kept a pure `&TestReport -> String` so it snapshot-tests without a cluster.
/// No colour and no TTY detection: the labels carry the meaning, and a report
/// that reads the same in a terminal and in a CI log is one fewer thing to
/// reason about.
fn render_human(report: &TestReport) -> String {
    use std::fmt::Write;

    let suite = if report.chaos {
        "chaos scenarios"
    } else {
        "tests"
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "running {} {suite} against a {}-node cluster\n",
        report.total, report.cluster_nodes
    );

    let mut last_group: Option<TestGroup> = None;
    for result in &report.results {
        if last_group != Some(result.group) {
            let _ = writeln!(out, "{}", result.group);
            last_group = Some(result.group);
        }
        let (mark, detail) = match &result.outcome {
            TestOutcome::Pass => ("PASS", String::new()),
            TestOutcome::Fail { reason } => ("FAIL", format!("  {reason}")),
            TestOutcome::Skipped { reason, .. } => ("SKIP", format!("  {reason}")),
            TestOutcome::Unknown { reason, .. } => ("UNKN", format!("  {reason}")),
        };
        let _ = writeln!(
            out,
            "  {mark}  {}  ({} ms){detail}",
            result.name, result.duration_ms
        );
        if let Some(state) = &result.failure_state {
            render_failure_state(&mut out, state);
        }
    }

    let seconds = report.duration_ms as f64 / 1000.0;
    let _ = writeln!(
        out,
        "\n{} {suite}: {} passed, {} failed, {} skipped, {} unknown  ({:.1}s)",
        report.total, report.passed, report.failed, report.skipped, report.unknown, seconds
    );
    if let Some(conformance) = &report.conformance {
        render_conformance(&mut out, conformance);
    }
    out
}

/// The verdict against a conformance manifest, and every required case that
/// stands in its way.
fn render_conformance(out: &mut String, conformance: &testkit::conformance::Conformance) {
    use crate::testkit::conformance::ConformanceVerdict;
    use std::fmt::Write;

    let verdict = match conformance.verdict {
        ConformanceVerdict::Conformant => "conformant",
        ConformanceVerdict::Partial => "partial: --filter narrowed the run, so it claims nothing",
        ConformanceVerdict::NotConformant => "not conformant",
    };
    let _ = writeln!(out, "{}: {verdict}", conformance.manifest);
    if !conformance.missing.is_empty() {
        let _ = writeln!(out, "  missing: {}", conformance.missing.join(", "));
    }
    if !conformance.not_passed.is_empty() {
        let _ = writeln!(out, "  not passed: {}", conformance.not_passed.join(", "));
    }
}

/// How many instances and events a failing case shows in the plain-text
/// report. `-o json` carries the whole bounded capture.
const HUMAN_CAPTURE_LINES: usize = 3;

/// The few lines of a failing case's captured state worth reading first:
/// where it was, what its instances were doing, what happened last.
fn render_failure_state(out: &mut String, state: &crate::testkit::FailureState) {
    use std::fmt::Write;

    match (&state.step, state.step_open) {
        (Some(step), true) => {
            let _ = writeln!(out, "        step: {step}");
        }
        (Some(step), false) => {
            let _ = writeln!(out, "        last finished step: {step}");
        }
        (None, _) => {}
    }
    if state.instances.is_empty() && !state.apps.is_empty() {
        let _ = writeln!(out, "        no instances of {}", state.apps.join(", "));
    }
    for instance in state.instances.iter().take(HUMAN_CAPTURE_LINES) {
        let reason = instance
            .reason
            .as_deref()
            .map(|reason| format!(" ({reason})"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "        instance {} on {}: {}{reason}",
            instance.id, instance.node, instance.state
        );
    }
    let skip = state.events.len().saturating_sub(HUMAN_CAPTURE_LINES);
    for event in state.events.iter().skip(skip) {
        let _ = writeln!(out, "        event: {}", event.message.lines().join(" "));
    }
    for error in &state.errors {
        let _ = writeln!(out, "        not captured: {error}");
    }
    let hidden = state.instances.len().saturating_sub(HUMAN_CAPTURE_LINES) + skip;
    if hidden > 0 || state.truncated {
        let _ = writeln!(out, "        (more in -o json)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::report::{
        CleanupOutcome, EvidenceKind, TestCaseResult, TestEvidence, TestGroup, TestOutcome,
        UnknownKind,
    };
    use axum::routing::get;
    use axum::{Json, Router};

    fn result(
        name: &str,
        group: TestGroup,
        outcome: TestOutcome,
        duration_ms: u64,
    ) -> TestCaseResult {
        let evidence = matches!(outcome, TestOutcome::Pass)
            .then(|| TestEvidence {
                kind: EvidenceKind::Observed,
                source: name.to_string(),
                observed_at: "2026-07-28T12:00:00Z".to_string(),
                detail: "assertion observed".to_string(),
            })
            .into_iter()
            .collect();
        TestCaseResult {
            name: name.to_string(),
            group,
            required: false,
            started_at: "2026-07-28T12:00:00Z".to_string(),
            finished_at: "2026-07-28T12:00:01Z".to_string(),
            deadline_at: "2026-07-28T12:02:00Z".to_string(),
            outcome,
            duration_ms,
            evidence,
            cleanup: CleanupOutcome::NotRequired,
            failure_state: None,
        }
    }

    fn sample_failure_state() -> crate::testkit::FailureState {
        crate::testkit::FailureState {
            captured_at: "2026-07-26T12:02:00Z".to_string(),
            step: Some("wait for hang to reach unhealthy".to_string()),
            step_open: true,
            apps: vec!["hang".to_string()],
            instances: vec![crate::testkit::CapturedInstance {
                node: "node-2".to_string(),
                id: "hang-0".to_string(),
                app: "hang".to_string(),
                state: "running".to_string(),
                restart_count: 0,
                exit_code: None,
                reason: None,
                age_seconds: Some(118),
            }],
            events: vec![crate::testkit::CapturedEvent::new(
                1_785_067_200,
                crate::bun::events::EventSeverity::Info,
                Some("node-2"),
                Some("hang"),
                Some("rbtest-a-00"),
                "hang deployed",
            )],
            ..Default::default()
        }
    }

    #[test]
    fn a_failure_outside_any_step_names_the_last_finished_one_as_finished() {
        let state = crate::testkit::FailureState {
            step: Some("apply web".to_string()),
            step_open: false,
            ..Default::default()
        };
        let mut out = String::new();
        render_failure_state(&mut out, &state);
        assert!(out.contains("last finished step: apply web"), "{out}");
        assert!(!out.contains("        step:"), "{out}");
    }

    fn sample_report() -> TestReport {
        TestReport::from_results(
            vec![
                result(
                    "schedule_fixed_replicas_across_nodes",
                    TestGroup::Scheduling,
                    TestOutcome::Pass,
                    120,
                ),
                result(
                    "schedule_respects_required_placement_label",
                    TestGroup::Scheduling,
                    TestOutcome::Skipped {
                        capability: crate::bun::capabilities::Capability::MultiNode,
                        reason: "requires multi_node".to_string(),
                    },
                    0,
                ),
                result(
                    "resolve_returns_vip_and_healthy_backends",
                    TestGroup::ServiceDiscovery,
                    TestOutcome::Fail {
                        reason: "expected 2 backends, saw 1".to_string(),
                    },
                    80,
                ),
                TestCaseResult {
                    failure_state: Some(sample_failure_state()),
                    ..result(
                        "hanging_health_check_marks_instance_unhealthy",
                        TestGroup::HealthChecks,
                        TestOutcome::Unknown {
                            kind: UnknownKind::TimedOut,
                            reason: "case exceeded its 120000 ms deadline during step \"wait for hang to reach unhealthy\"".to_string(),
                        },
                        120_000,
                    )
                },
            ],
            "2026-07-26T12:00:00Z".to_string(),
            4321,
            3,
            false,
            TestProfile::Development,
        )
    }

    /// #661: a move run names its manifest, its verdict and every
    /// required case in the way, and a run that isn't conformant fails
    /// even when every case it ran passed.
    #[test]
    fn a_move_run_names_its_manifest_and_what_keeps_it_from_conforming() {
        let mut report = TestReport::from_results(
            Vec::new(),
            "2026-12-19T12:00:00Z".to_string(),
            10,
            3,
            false,
            TestProfile::Move,
        );
        assert!(!report.failed_any());
        report.conformance = Some(testkit::conformance::MOVE.judge(&report.results, false));
        assert!(report.failed_any(), "nothing ran, so move/1 isn't met");
        let human = render_human(&report);
        assert!(human.contains("move/1: not conformant\n"), "{human}");
        assert!(
            human.contains("  missing: move_cold_volume_keeps_every_acknowledged_write, "),
            "{human}"
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["profile"], "move");
        assert_eq!(json["conformance"]["verdict"], "not-conformant");

        report.conformance = Some(testkit::conformance::MOVE.judge(&report.results, true));
        assert!(render_human(&report).contains("move/1: partial"));
        assert!(report.failed_any(), "a filtered run claims nothing");
    }

    #[test]
    fn other_profiles_carry_no_conformance() {
        let json = serde_json::to_value(sample_report()).unwrap();
        assert!(json.get("conformance").is_none(), "{json}");
        assert!(!render_human(&sample_report()).contains("conformant"));
    }

    #[test]
    fn a_run_id_is_short_lowercase_hex() {
        let id = generate_run_id();
        assert!(!id.is_empty());
        assert_eq!(id.len(), 32, "{id}");
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{id}"
        );
    }

    #[test]
    fn concurrent_run_ids_make_distinct_valid_namespaces() {
        let ids: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| (0..128).map(|_| generate_run_id()).collect::<Vec<_>>()))
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect()
        });
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "concurrent invocations collided");
        for id in ids {
            assert!(testkit::lease::valid_test_namespace(
                &testkit::TestContext::namespace_for(&id, 999)
            ));
        }
    }

    #[test]
    fn the_human_report_groups_and_marks_each_outcome() {
        let text = render_human(&sample_report());
        insta::assert_snapshot!(text);
    }

    #[test]
    fn a_failure_maps_to_problems_a_clean_run_to_clean() {
        assert!(sample_report().failed_any());
        // Clean report: only a pass and a skip.
        let clean = TestReport::from_results(
            vec![
                result("passes", TestGroup::Scheduling, TestOutcome::Pass, 10),
                result(
                    "skips",
                    TestGroup::Ingress,
                    TestOutcome::Skipped {
                        capability: crate::bun::capabilities::Capability::Ingress,
                        reason: "no ingress".to_string(),
                    },
                    0,
                ),
            ],
            "2026-07-26T12:00:00Z".to_string(),
            10,
            1,
            false,
            TestProfile::Development,
        );
        assert!(!clean.failed_any());
    }

    #[test]
    fn command_outcome_exit_codes() {
        assert_eq!(CommandOutcome::Clean.exit_code(), 0);
        assert_eq!(CommandOutcome::Problems.exit_code(), 1);
        // 2 is clap's usage error, so warnings take 3.
        assert_eq!(CommandOutcome::Warnings.exit_code(), 3);
        assert_eq!(CommandOutcome::Exited(42).exit_code(), 42);
    }

    #[tokio::test]
    async fn chaos_against_a_one_node_harness_refuses_before_running_cases() {
        let capabilities = crate::bun::capabilities::ClusterCapabilities {
            node_count: 1,
            cluster_name: "one-node".to_string(),
            ..crate::bun::capabilities::ClusterCapabilities::default()
        };
        let app = Router::new().route(
            "/v1/capabilities",
            get(move || {
                let capabilities = capabilities.clone();
                async move { Json(capabilities) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let error = run_with_client(
            TestArgs {
                filter: None,
                parallel: 4,
                timeout: "120s".to_string(),
                chaos: true,
                yes: true,
                profile: "development".to_string(),
                namespace: None,
                output: OutputFormat::Human,
            },
            &BunClient::new(&format!("http://{address}")),
        )
        .await
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("chaos suite requires at least 3 nodes (found 1)"),
            "{error}"
        );
        // A refusal isn't an API answer: no "API error (status 0)" (#2604).
        assert!(
            matches!(
                error,
                RelishError::ChaosRefused(testkit::chaos::RefusalReason::TooFewNodes { found: 1 })
            ),
            "{error:?}"
        );
    }

    fn test_args(chaos: bool) -> TestArgs {
        TestArgs {
            filter: None,
            parallel: 4,
            timeout: "120s".to_string(),
            chaos,
            yes: true,
            profile: "development".to_string(),
            namespace: None,
            output: OutputFormat::Human,
        }
    }

    /// An older `relish` meets a node whose test policy has a field it
    /// doesn't know. It can't tell what that field forbids, so it stops
    /// before it asks for a lease, deploys or breaks anything: the one
    /// request the node saw is the read of its capabilities (#3404).
    #[tokio::test]
    async fn a_policy_field_this_relish_cannot_read_stops_the_suite_before_any_change() {
        use crate::relish::client::newer_node;
        for chaos in [false, true] {
            let node =
                newer_node::serve(newer_node::report_with_a_new_policy_field("node-1")).await;
            let error = run_with_client(test_args(chaos), &BunClient::new(&node.address))
                .await
                .unwrap_err();

            let message = error.to_string();
            assert!(message.contains("test_policy.forbidden_hours"), "{message}");
            assert!(message.contains("upgrade relish"), "{message}");
            assert!(message.contains("9.9.9"), "{message}");
            // The refusal itself, not "API error (status 0): could not
            // read cluster capabilities": under `-o json` it's `conflict`.
            assert!(
                matches!(error, RelishError::UnreadTestPolicy(_)),
                "{error:?}"
            );
            assert_eq!(node.requests(), ["GET /v1/capabilities"], "chaos: {chaos}");
        }
    }

    /// A capability, an operation or an endpoint this `relish` can't name
    /// stops nothing: leaving one out only ever permits less. Chaos gets
    /// as far as its own preflight, which refuses this one-node cluster.
    #[tokio::test]
    async fn names_this_relish_cannot_read_outside_the_policy_fields_stop_nothing() {
        use crate::relish::client::newer_node;
        let node = newer_node::serve(newer_node::report("node-1")).await;
        let error = run_with_client(test_args(true), &BunClient::new(&node.address))
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                RelishError::ChaosRefused(testkit::chaos::RefusalReason::TooFewNodes { .. })
            ),
            "{error:?}"
        );
    }
}
