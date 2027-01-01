use super::commands::{AgentCommand, ApplyEvent};
use super::deploy_ops::{DeployOp, DeployOps, retry_while_release_pending};
use super::deploy_worker::DeployWorker;
use super::health_checks::probe_host;
use super::status::{CouncilMemberInfo, CouncilStatus, InstanceStatus, NodeStatus};
use super::trace::{MAX_CONCURRENT_TRACES, trace_dns_command, trace_dns_step, trace_tcp_command};
use super::*;
use crate::grill::mock::{MockGrill, listening_port};

#[cfg(target_os = "linux")]
mod cgroup_faults;
mod cutover;
mod exec_target;
mod exit_after_ready;
mod exit_while_starting;
mod fault_coverage;
mod finalise_inventory;
mod inventory_retry;
mod job_faults;
mod loop_harness;
mod loop_rule;
mod namespace_secrets;
mod published_status;
mod restart_ownership;
mod runtime_knobs;
mod runtime_metadata;
mod secret_providers;
mod sidecars;
mod stop_hooks;
mod upgrade_answer;

#[test]
fn trace_targets_are_positional_arguments_not_shell_source() {
    let hostile = "api; touch /tmp/never";
    let dns = trace_dns_command(hostile);
    let tcp = trace_tcp_command(hostile, 443, 3, 2);
    assert!(!dns[2].contains(hostile));
    assert_eq!(dns[4], hostile);
    assert!(!tcp[2].contains(hostile));
    assert_eq!(tcp[4], hostile);
    assert_eq!(tcp[5], "443");
    assert_eq!(tcp[6], "3");
}

#[test]
fn missing_workload_probe_tool_is_unknown_not_a_network_failure() {
    let step = trace_dns_step(
        "api.internal",
        Ok(crate::onion::trace::ProbeOutput {
            status: 127,
            lines: vec!["nslookup: not found".to_string()],
            attempts: Vec::new(),
        }),
        None,
    );
    assert!(matches!(
        step.verdict,
        crate::onion::trace::TraceVerdict::Unknown { .. }
    ));
}

#[tokio::test]
async fn trace_runs_fixed_dns_and_tcp_probes_from_the_source_workload() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let handle = tokio::spawn(async move { agent.run().await });
    let config = Config::parse(&listening(
        r#"
            [app.source]
            image = "source:v1"

            [app.destination]
            image = "destination:v1"
            port = 8080
            "#,
    ))
    .unwrap();
    expect_complete(&send_deploy(&tx, config).await);
    await_ready(&tx).await;

    let vip = crate::onion::vip::VirtualIP::from_qualified("default__destination");
    grill.set_exec_outputs([
            format!(
                "Name: destination.default.internal\nAddress: {vip}\n__RB_TRACE_DNS_STATUS__=0\n"
            ),
            "__RB_TRACE_TCP_ATTEMPT__=0 1727000000000000000 1727000000002500000\n__RB_TRACE_TCP_STATUS__=0\n"
                .to_string(),
        ]);
    grill.block_execs();
    let (response, receiver) = oneshot::channel();
    tx.send(AgentCommand::Trace {
        request: crate::onion::trace::TraceRequest {
            source: "source".to_string(),
            source_namespace: "default".to_string(),
            destination: "destination".to_string(),
            destination_namespace: "default".to_string(),
            port: None,
            count: None,
        },
        internal_destination: true,
        source_node: "node-a".to_string(),
        response,
    })
    .await
    .unwrap();

    grill.wait_for_execs(1).await;
    let (status_response, status_receiver) = oneshot::channel();
    tx.send(AgentCommand::Status {
        response: status_response,
    })
    .await
    .unwrap();
    // The exec is held until the test releases it, so a blocked loop never
    // answers: the bound only catches that hang (#2955).
    let statuses = tokio::time::timeout(std::time::Duration::from_secs(30), status_receiver)
        .await
        .expect("a workload trace must not block the agent command loop")
        .unwrap();
    assert_eq!(statuses.len(), 2);
    grill.release_execs(1);

    let result = receiver.await.unwrap().unwrap();

    assert_eq!(result.steps.len(), 5);
    assert_eq!(
        result.steps[0].verdict,
        crate::onion::trace::TraceVerdict::Pass
    );
    assert_eq!(
        result.steps[1].evidence,
        crate::onion::trace::TraceEvidence::Inferred
    );
    assert_eq!(
        result.steps[4].verdict,
        crate::onion::trace::TraceVerdict::Pass
    );
    assert!(matches!(
        result.steps[2].verdict,
        crate::onion::trace::TraceVerdict::Unknown { .. }
    ));
    assert!(matches!(
        result.overall_result,
        crate::onion::trace::TraceVerdict::Unknown { .. }
    ));
    assert_eq!(result.latency_ms, Some(2.5));

    shutdown.cancel();
    handle.await.unwrap();
}

#[tokio::test]
async fn a_trace_lists_only_the_faults_that_act_on_its_own_path() {
    use crate::smoker::types::{FaultRequest, FaultType};
    let (mut agent, _tx, _shutdown) = test_agent();
    let mut inject = |fault_type: FaultType, service: &str, namespace: &str| {
        agent
            .fault_registry
            .insert(&FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type,
                target_service: service.to_string(),
                namespace: Some(namespace.to_string()),
                target_instance: None,
                target_node: None,
                duration: std::time::Duration::from_secs(60),
                injected_by: "test".to_string(),
                reason: None,
                include_leader: false,
                override_safety: false,
                acknowledged: true,
            })
            .id
            .0
    };
    let partition = inject(
        FaultType::Partition {
            source_app: Some("frontend".to_string()),
        },
        "redis",
        "default",
    );
    let delay = inject(
        FaultType::Delay {
            delay_ns: 300_000_000,
            jitter_ns: 0,
            source_app: None,
        },
        "redis",
        "default",
    );
    inject(
        FaultType::Partition {
            source_app: Some("backend".to_string()),
        },
        "redis",
        "default",
    );
    inject(FaultType::Drop { probability: 50 }, "redis", "team-b");
    inject(FaultType::DnsNxdomain, "backend", "default");
    inject(FaultType::Pause, "redis", "default");

    let faults = agent.path_faults(&crate::onion::trace::TraceRequest {
        source: "frontend".to_string(),
        source_namespace: "default".to_string(),
        destination: "redis".to_string(),
        destination_namespace: "default".to_string(),
        port: None,
        count: None,
    });
    let listed: Vec<(u64, &str)> = faults
        .iter()
        .map(|fault| (fault.id, fault.description.as_str()))
        .collect();
    assert_eq!(
        listed,
        vec![
            (partition, "partition from frontend"),
            (delay, "delay 300ms"),
        ]
    );
}

#[tokio::test]
async fn trace_requires_an_exact_dns_answer_not_server_or_name_text() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let handle = tokio::spawn(async move { agent.run().await });
    expect_complete(
        &send_deploy(
            &tx,
            Config::parse(&listening(
                r#"
            [app.source]
            image = "source:v1"
            [app.destination]
            image = "destination:v1"
            port = 8080
        "#,
            ))
            .unwrap(),
        )
        .await,
    );
    let vip = crate::onion::vip::VirtualIP::from_qualified("default__destination");
    let mut verdicts = Vec::new();
    for answer in [
        format!(
            "Server: resolver\nAddress: {vip}#53\nName: destination.default.internal\nAddress: 127.0.0.1"
        ),
        format!("Name: {vip}.invalid\nAddress: {vip}0"),
    ] {
        grill.set_exec_outputs([
            format!("{answer}\n__RB_TRACE_DNS_STATUS__=0\n"),
            "__RB_TRACE_TCP_STATUS__=0\n".into(),
        ]);
        let (response, receiver) = oneshot::channel();
        tx.send(AgentCommand::Trace {
            request: crate::onion::trace::TraceRequest {
                source: "source".into(),
                source_namespace: "default".into(),
                destination: "destination".into(),
                destination_namespace: "default".into(),
                port: None,
                count: None,
            },
            internal_destination: true,
            source_node: "node-a".into(),
            response,
        })
        .await
        .unwrap();
        verdicts.push(receiver.await.unwrap().unwrap().steps[0].verdict.clone());
    }
    shutdown.cancel();
    handle.await.unwrap();
    assert!(
        verdicts
            .iter()
            .all(|verdict| matches!(verdict, crate::onion::trace::TraceVerdict::Fail { .. })),
        "{verdicts:?}"
    );
}

#[tokio::test]
async fn trace_concurrency_is_bounded_without_queueing_more_workload_processes() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let handle = tokio::spawn(async move { agent.run().await });
    let config = Config::parse(&listening(
        r#"
            [app.source]
            image = "source:v1"

            [app.destination]
            image = "destination:v1"
            port = 8080
            "#,
    ))
    .unwrap();
    expect_complete(&send_deploy(&tx, config).await);

    grill.set_exec_outputs(
        (0..16).map(|_| "__RB_TRACE_DNS_STATUS__=0\n__RB_TRACE_TCP_STATUS__=0\n".to_string()),
    );
    grill.block_execs();
    let request = crate::onion::trace::TraceRequest {
        source: "source".to_string(),
        source_namespace: "default".to_string(),
        destination: "destination".to_string(),
        destination_namespace: "default".to_string(),
        port: None,
        count: None,
    };
    let mut active_receivers = Vec::new();
    for _ in 0..MAX_CONCURRENT_TRACES {
        let (response, receiver) = oneshot::channel();
        tx.send(AgentCommand::Trace {
            request: request.clone(),
            internal_destination: true,
            source_node: "node-a".to_string(),
            response,
        })
        .await
        .unwrap();
        active_receivers.push(receiver);
    }
    grill
        .wait_for_execs(MAX_CONCURRENT_TRACES.try_into().unwrap())
        .await;

    let (response, receiver) = oneshot::channel();
    tx.send(AgentCommand::Trace {
        request,
        internal_destination: true,
        source_node: "node-a".to_string(),
        response,
    })
    .await
    .unwrap();
    // The other traces are held, so a queued trace never answers: the bound
    // only catches that hang (#2955).
    let error = tokio::time::timeout(std::time::Duration::from_secs(30), receiver)
        .await
        .expect("the excess trace must be refused without joining a queue")
        .unwrap()
        .unwrap_err();
    assert!(matches!(error, BunError::TraceBusy));

    grill.release_execs(MAX_CONCURRENT_TRACES);
    for receiver in active_receivers {
        let _ = receiver.await;
    }
    shutdown.cancel();
    handle.await.unwrap();
}

#[tokio::test]
async fn shutdown_cancels_an_in_flight_workload_trace() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let handle = tokio::spawn(async move { agent.run().await });
    let config = Config::parse(&listening(
        r#"
            [app.source]
            image = "source:v1"

            [app.destination]
            image = "destination:v1"
            port = 8080
            "#,
    ))
    .unwrap();
    expect_complete(&send_deploy(&tx, config).await);
    await_ready(&tx).await;

    grill.block_execs();
    let (response, receiver) = oneshot::channel();
    tx.send(AgentCommand::Trace {
        request: crate::onion::trace::TraceRequest {
            source: "source".to_string(),
            source_namespace: "default".to_string(),
            destination: "destination".to_string(),
            destination_namespace: "default".to_string(),
            port: None,
            count: None,
        },
        internal_destination: true,
        source_node: "node-a".to_string(),
        response,
    })
    .await
    .unwrap();
    grill.wait_for_execs(1).await;

    shutdown.cancel();
    // The exec is held for good, so only cancellation ends the trace: the
    // bound only catches a hang (#2955).
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), receiver)
        .await
        .expect("shutdown must cancel the trace probe")
        .unwrap()
        .unwrap();
    assert!(matches!(
        result.overall_result,
        crate::onion::trace::TraceVerdict::Unknown { .. }
    ));
    handle.await.unwrap();
}

#[cfg(all(feature = "ebpf", target_os = "linux"))]
#[tokio::test]
async fn egress_health_waits_for_preparation_but_fences_unbound_execution() {
    for stage in [
        ContainerState::Pending,
        ContainerState::Preparing,
        ContainerState::Initialising,
        ContainerState::Starting,
        ContainerState::HealthWait,
        ContainerState::Running,
        ContainerState::Unhealthy,
        ContainerState::Stopping,
    ] {
        let (mut agent, _tx, _shutdown) = test_agent();
        let mut spec = Config::parse("[app.web]\nimage = 'mock:image'\n")
            .unwrap()
            .app
            .remove("web")
            .unwrap();
        let ids = agent
            .supervisor
            .deploy_app("web", "default", &spec, Instant::now())
            .await
            .unwrap();
        spec.egress = Config::parse(
            "[app.web]\nimage = 'mock:image'\n[app.web.egress]\nallow = ['203.0.113.9:443']\n",
        )
        .unwrap()
        .app
        .remove("web")
        .unwrap()
        .egress;
        agent
            .deployed_specs
            .insert(("web".into(), "default".into()), spec);
        agent.supervisor.get_instance_mut(&ids[0]).unwrap().state = stage;
        // Missing kernel ownership is expected before pre-start programming,
        // but must remain a fail-closed condition from init/start onwards.
        agent.enforce_live_egress_or_stop().await;
        let actual = agent.supervisor.get_instance(&ids[0]).unwrap().state;
        if matches!(stage, ContainerState::Pending | ContainerState::Preparing) {
            assert_eq!(
                actual, stage,
                "preparation was stopped before policy installation"
            );
            assert!(agent.egress_affected_workloads.is_empty());
        } else {
            assert!(
                matches!(actual, ContainerState::Stopping | ContainerState::Stopped),
                "{stage:?} remained {actual:?}"
            );
            assert!(
                agent
                    .egress_affected_workloads
                    .contains(&("web".into(), "default".into()))
            );
        }
    }
}

#[tokio::test]
async fn health_tick_reuses_egress_evidence_but_later_reports_refresh_it() {
    use std::sync::atomic::Ordering;
    let (mut agent, _tx, _shutdown) = test_agent();
    let readiness = crate::bun::readiness::ReadinessTracker::new();
    agent.set_readiness_tracker(readiness.clone());
    readiness
        .set_capabilities(crate::meat::cluster_state::NodeCapabilities {
            egress: crate::sesame::egress::EgressEnforcementCapability {
                connect_ipv4: true,
                connect_ipv6: true,
                udp_ipv4: true,
                udp_ipv6: true,
                pre_start: true,
            },
            ..Default::default()
        })
        .await;
    agent.refresh_egress_readiness().await;
    assert!(
        !readiness
            .capability_snapshot()
            .await
            .egress
            .can_enforce_allowlist()
    );
    assert_eq!(agent.egress_observation_count.load(Ordering::Relaxed), 1);
    agent.refresh_egress_readiness().await;
    assert_eq!(agent.egress_observation_count.load(Ordering::Relaxed), 2);
    let (capabilities, _) = agent.live_egress_report_state().await;
    assert!(!capabilities.egress.can_enforce_allowlist());
    assert_eq!(agent.egress_observation_count.load(Ordering::Relaxed), 3);
}

struct TestAgent {
    agent: BunAgent<MockGrill>,
    // Fields drop in declaration order: keep filesystem ownership through
    // agent teardown, including when the fixture moves into a spawned task.
    _volumes: tempfile::TempDir,
}

impl std::ops::Deref for TestAgent {
    type Target = BunAgent<MockGrill>;

    fn deref(&self) -> &Self::Target {
        &self.agent
    }
}

impl std::ops::DerefMut for TestAgent {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.agent
    }
}

fn test_agent() -> (TestAgent, mpsc::Sender<AgentCommand>, CancellationToken) {
    let (agent, tx, shutdown, _grill) = test_agent_with_grill();
    (agent, tx, shutdown)
}

#[tokio::test]
async fn service_registration_refuses_a_closed_agent_channel() {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let result = DeployOps { tx }
        .register_service_app("api", "default", 8080, None)
        .await;
    assert!(matches!(result, Err(BunError::BackendPublication { .. })));
}

#[tokio::test]
async fn reporting_binds_execution_to_the_original_runtime_specification() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let spec = agent
        .supervisor
        .get_instance(&id)
        .unwrap()
        .oci_spec
        .clone()
        .unwrap();
    for token in [
        "first-original-generation",
        "replacement-original-generation",
    ] {
        let launch = crate::grill::RuntimeLaunch {
            instance_id: id.clone(),
            spec: spec.clone(),
            generation: crate::grill::RuntimeGeneration::process(token),
            network_reference: None,
        };
        let expected = crate::grill::RuntimeExecution {
            instance_id: id.clone(),
            generation: launch.generation.clone(),
        };
        grill.set_launch_inventory(vec![launch.clone()]).await;
        let (tx, rx) = oneshot::channel();
        agent
            .handle_snapshot_request(CollectSnapshotRequest { response: tx })
            .await;
        assert_eq!(rx.await.unwrap().instances[0].execution, Some(expected));
        let mut wrong_spec = launch.clone();
        wrong_spec
            .spec
            .process
            .args
            .push("different-runtime-spec".into());
        for invalid in [vec![wrong_spec], vec![launch.clone(), launch], vec![]] {
            grill.set_launch_inventory(invalid).await;
            let (tx, rx) = oneshot::channel();
            agent
                .handle_snapshot_request(CollectSnapshotRequest { response: tx })
                .await;
            let report = rx.await.unwrap();
            assert_eq!(
                report.instances.len(),
                1,
                "missing identity must not hide resource commitments"
            );
            assert!(report.instances[0].execution.is_none());
        }
    }
}

/// An inventory read that misses the report's deadline must not strip the
/// executions from the report. The leader drops a backend with no
/// execution on any node with retirement history, so one slow read emptied
/// every service on the node for a report interval while its containers
/// kept serving (#1855). The report reuses the execution it last knew,
/// until something launches the instance again or a complete read
/// contradicts it.
#[tokio::test]
async fn a_slow_inventory_read_reports_the_last_known_execution() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let spec = agent
        .supervisor
        .get_instance(&id)
        .unwrap()
        .oci_spec
        .clone()
        .unwrap();
    let launch = crate::grill::RuntimeLaunch {
        instance_id: id.clone(),
        spec: spec.clone(),
        generation: crate::grill::RuntimeGeneration::process("first"),
        network_reference: None,
    };
    let known = crate::grill::RuntimeExecution {
        instance_id: id.clone(),
        generation: launch.generation.clone(),
    };
    let reported = reported_execution;
    grill.set_launch_inventory(vec![launch.clone()]).await;
    assert_eq!(reported(&mut agent).await, Some(known.clone()));

    // The next read takes longer than the loop's patience.
    grill.set_inventory_delay(Some(LOOP_RUNTIME_INVENTORY_TIMEOUT * 3));
    assert_eq!(
        reported(&mut agent).await,
        Some(known.clone()),
        "a timed-out read must not erase the execution"
    );

    // Launching the instance again replaces what the report knows.
    let restarted = crate::grill::RuntimeGeneration::process("restarted");
    agent
        .record_launch_execution(
            &id,
            &super::launch_evidence::LaunchExecution::Generation(restarted.clone()),
        )
        .unwrap();
    assert_eq!(
        reported(&mut agent).await,
        Some(crate::grill::RuntimeExecution {
            instance_id: id.clone(),
            generation: restarted,
        })
    );

    // A complete read that no longer finds it is believed, and a later slow
    // read has nothing to reuse.
    grill.set_inventory_delay(None);
    grill.set_launch_inventory(Vec::new()).await;
    assert_eq!(reported(&mut agent).await, None);
    grill.set_inventory_delay(Some(LOOP_RUNTIME_INVENTORY_TIMEOUT * 3));
    assert_eq!(reported(&mut agent).await, None);
}

/// The execution the node's next state report names for its only instance.
async fn reported_execution(agent: &mut TestAgent) -> Option<crate::grill::RuntimeExecution> {
    let (tx, rx) = oneshot::channel();
    agent
        .handle_snapshot_request(CollectSnapshotRequest { response: tx })
        .await;
    rx.await.unwrap().instances[0].execution.clone()
}

/// Deploy `web`, report its first launch from a complete inventory, crash
/// it, and hand the loop its restart's steps until the Start step is in
/// flight. Every inventory read from then on misses the report's deadline.
async fn restart_with_a_slow_inventory() -> (TestAgent, MockGrill, InstanceId) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let spec = agent
        .supervisor
        .get_instance(&id)
        .unwrap()
        .oci_spec
        .clone()
        .unwrap();
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: id.clone(),
            spec,
            generation: crate::grill::RuntimeGeneration::process("first"),
            network_reference: None,
        }])
        .await;
    assert!(reported_execution(&mut agent).await.is_some());

    grill.set_inventory_delay(Some(LOOP_RUNTIME_INVENTORY_TIMEOUT * 3));
    loop_harness::crash(&grill);
    agent.check_apps().await;
    agent.begin_restart_launches().await;
    while agent.restart_step_of(&id) != Some(super::restarts::RestartStep::Start) {
        let outcome = agent
            .restart_steps
            .join_next_with_id()
            .await
            .expect("the restart stopped before its start");
        agent.finish_restart_step(outcome).await;
    }
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Starting
    );
    (agent, grill, id)
}

/// A restart replaces the launch its report named. Until the replacement's
/// own execution is recorded, a report whose inventory read misses its
/// deadline names none, as it did before the report kept executions. The
/// predecessor's would survive a fence of the replacement's generation:
/// the leader withdraws a backend by the generation it names, and confirms
/// the release while consumers still route to the port (#1855).
#[tokio::test]
async fn a_restart_forgets_the_execution_its_predecessor_reported() {
    let (mut agent, _grill, id) = restart_with_a_slow_inventory().await;
    assert_eq!(
        reported_execution(&mut agent).await,
        None,
        "a starting replacement was reported as its predecessor"
    );

    // The replacement's launch left no execution to record.
    agent
        .record_launch_execution(&id, &super::launch_evidence::LaunchExecution::Unrecorded)
        .unwrap();
    assert_eq!(reported_execution(&mut agent).await, None);
}

/// A retirement that takes an instance back from its restart owns it from
/// then on, and the restart's own launch is never recorded. A report whose
/// inventory read misses its deadline names no execution for it.
#[tokio::test]
async fn a_restart_taken_back_reports_no_execution() {
    let (mut agent, _grill, id) = restart_with_a_slow_inventory().await;
    agent
        .record_launch_execution(
            &id,
            &super::launch_evidence::LaunchExecution::Generation(
                crate::grill::RuntimeGeneration::process("restarted"),
            ),
        )
        .unwrap();
    assert!(reported_execution(&mut agent).await.is_some());

    let taken = agent
        .take_back_from_restart(&id)
        .expect("the restart was no longer in flight");
    taken
        .settle(std::time::Duration::from_secs(5))
        .await
        .unwrap();
    agent.settle_restart_steps().await;
    assert_eq!(reported_execution(&mut agent).await, None);
}

/// #476: a retired Runc intent keeps environment names, not values. Its
/// launch must still bind to the instance that started it.
#[tokio::test]
async fn reporting_binds_a_retired_launch_whose_environment_values_were_scrubbed() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\n[app.web.env]\nAPI_TOKEN = 'decrypted'\n",
    ))
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let id = InstanceId("default__web-0".into());
    let spec = agent
        .supervisor
        .get_instance(&id)
        .unwrap()
        .oci_spec
        .clone()
        .unwrap();
    assert!(spec.process.env.contains(&"API_TOKEN=decrypted".into()));
    let launch = crate::grill::RuntimeLaunch {
        instance_id: id.clone(),
        spec: spec.without_environment_values(),
        generation: crate::grill::RuntimeGeneration::process("retired"),
        network_reference: None,
    };
    let expected = crate::grill::RuntimeExecution {
        instance_id: id.clone(),
        generation: launch.generation.clone(),
    };
    grill.set_launch_inventory(vec![launch.clone()]).await;
    let (tx, rx) = oneshot::channel();
    agent
        .handle_snapshot_request(CollectSnapshotRequest { response: tx })
        .await;
    assert_eq!(rx.await.unwrap().instances[0].execution, Some(expected));

    // Dropping a variable is still a different request.
    let mut other = launch;
    other.spec.process.env.clear();
    grill.set_launch_inventory(vec![other]).await;
    let (tx, rx) = oneshot::channel();
    agent
        .handle_snapshot_request(CollectSnapshotRequest { response: tx })
        .await;
    assert!(rx.await.unwrap().instances[0].execution.is_none());
}

/// Job leases and app replicas share one budget. When another app and job
/// work hold it, and job work leaving wouldn't be enough, a fresh deploy
/// fails for capacity, and the state report says so (and how much the jobs
/// hold) so the leader can place the replica elsewhere.
#[tokio::test]
async fn capacity_refusal_and_job_reservations_reach_the_state_snapshot() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    // Requests come with limits, which only a container runtime enforces.
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1000, 1 << 30, 0));
    let held = crate::meat::Resources::new(500, 1 << 29, 0);
    let attempt = budget
        .acquire(held, &CancellationToken::new())
        .await
        .unwrap();
    let other_app = budget.adopt(crate::meat::Resources::new(500, 0, 0));
    let config =
        Config::parse("[app.web]\nimage = 'web:v1'\ncpu = '600m'\nmemory = '64Mi'\n").unwrap();

    let events = drain_deploy(&mut agent, config.clone()).await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { .. })),
        "{events:?}"
    );
    let (tx, rx) = oneshot::channel();
    agent
        .handle_snapshot_request(CollectSnapshotRequest { response: tx })
        .await;
    let snapshot = rx.await.unwrap();
    assert_eq!(
        snapshot.job_reservations,
        crate::reporting::types::JobReservations {
            cpu_millicores: 500,
            memory_bytes: 1 << 29,
        }
    );
    assert_eq!(
        snapshot.capacity_refusals,
        vec![crate::reporting::types::CapacityRefusal {
            app_name: "web".into(),
            namespace: "default".into(),
            ordinals: vec![0],
        }]
    );

    drop((attempt, other_app));
    expect_complete(&drain_deploy(&mut agent, config).await);
    let (tx, rx) = oneshot::channel();
    agent
        .handle_snapshot_request(CollectSnapshotRequest { response: tx })
        .await;
    let snapshot = rx.await.unwrap();
    assert!(snapshot.capacity_refusals.is_empty());
    assert_eq!(snapshot.job_reservations, Default::default());
}

/// #1967: a refusal job work could make room for claims the room, with
/// the status that tells the placement reconciler to retry soon, and isn't
/// reported to the leader, so the replica stays here. Admission drops the
/// claim so job work can have the rest of the node back.
#[tokio::test]
async fn a_yielding_refusal_claims_room_and_is_not_reported_to_the_leader() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(2000, 1 << 30, 0));
    let attempt = budget
        .acquire(
            crate::meat::Resources::new(2000, 1 << 29, 0),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let config =
        Config::parse("[app.web]\nimage = 'web:v1'\ncpu = '500m'\nmemory = '64Mi'\nreplicas = 2\n")
            .unwrap();

    let events = drain_deploy(&mut agent, config.clone()).await;
    assert!(
        matches!(
            events.last(),
            Some(ApplyEvent::Error {
                status: Some(crate::bun::CAPACITY_YIELDING_STATUS),
                ..
            })
        ),
        "{events:?}"
    );
    assert!(
        reported_refusals(&mut agent).await.is_empty(),
        "a yielding refusal must not move the replica away"
    );
    drop(attempt);
    // Both replicas' requests are held back from job work.
    assert_eq!(budget.job_available().cpu_millicores, 1000);

    expect_complete(&drain_deploy(&mut agent, config).await);
    assert_eq!(budget.job_available(), budget.available());
}

/// The apps the agent's next state report says it refused for capacity,
/// with the replica ordinals it couldn't start.
async fn reported_refusals(agent: &mut TestAgent) -> Vec<(String, String, Vec<u32>)> {
    let (tx, rx) = oneshot::channel();
    agent
        .handle_snapshot_request(CollectSnapshotRequest { response: tx })
        .await;
    rx.await
        .unwrap()
        .capacity_refusals
        .into_iter()
        .map(|refusal| (refusal.app_name, refusal.namespace, refusal.ordinals))
        .collect()
}

/// An agent whose 1000m budget runs one 500m replica of `web`, with another
/// app's lease holding the other 500m. Returns the lease, which frees the
/// room. It's an app's, not job work's, so a refusal is full and reported:
/// job work would yield its room to `web` instead (#1967).
async fn agent_with_web_beside_another_apps_lease() -> (
    TestAgent,
    MockGrill,
    crate::bun::execution_budget::ResourceLease,
) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    // Requests come with limits, which only a container runtime enforces.
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1000, 1 << 30, 0));
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await);
    let job = budget.adopt(crate::meat::Resources::new(500, 1 << 29, 0));
    (agent, grill, job)
}

/// An agent whose 1000m budget runs one 500m replica of `web`, with a
/// running task attempt holding the other 500m: a node full of job work.
/// Returns the attempt's lease; dropping it is the attempt ending.
async fn agent_with_web_beside_a_job_attempt() -> (
    TestAgent,
    MockGrill,
    crate::bun::execution_budget::ResourceLease,
) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1000, 1 << 30, 0));
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await);
    let attempt = budget
        .acquire(
            crate::meat::Resources::new(500, 1 << 29, 0),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    (agent, grill, attempt)
}

/// Let the running attempt `attempt` end once `web` claims room on
/// `budget`, as an attempt ends at its command's end, and return the claim
/// it saw. `None` means no claim came within five seconds: the attempt is
/// let go then anyway, so a test that expected one still finishes.
async fn end_attempt_once_web_claims(
    budget: std::sync::Arc<crate::bun::execution_budget::ExecutionBudget>,
    attempt: crate::bun::execution_budget::ResourceLease,
) -> Option<crate::meat::Resources> {
    let web = crate::meat::AppId::new("web", "default");
    let claim = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(claim) = budget.claim_of(&web) {
                return claim;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .ok();
    drop(attempt);
    claim
}

fn waited_for_job_work(events: &[ApplyEvent]) -> bool {
    events.iter().any(|event| {
        matches!(event, ApplyEvent::Progress { message } if message.contains("waiting for job work"))
    })
}

/// #2699: a rolling replacement on a node whose spare room job work held
/// was refused as full and rolled back at once, however soon that job
/// work would end. Now it claims the room as a fresh placement does
/// (#1967), just one replacement's request, and waits: the running
/// attempt isn't stopped, and the replacement starts once it ends.
#[tokio::test]
async fn a_rolling_replacement_on_a_node_full_of_job_work_waits_for_it_to_yield() {
    let (mut agent, _grill, attempt) = agent_with_web_beside_a_job_attempt().await;
    let budget = agent.execution_budget();
    let ended = tokio::spawn(end_attempt_once_web_claims(budget.clone(), attempt));

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;
    expect_complete(&events);
    assert!(waited_for_job_work(&events), "{events:?}");
    assert_eq!(
        ended.await.unwrap(),
        Some(crate::meat::Resources::new(500, 64 << 20, 0)),
        "the replacement claims exactly its own request"
    );
    assert_eq!(
        web_instances(&agent)
            .into_iter()
            .map(|(_, image)| image)
            .collect::<Vec<_>>(),
        vec!["web:v2".to_string()]
    );
    assert!(reported_refusals(&mut agent).await.is_empty());
    assert_eq!(
        budget.claim_of(&crate::meat::AppId::new("web", "default")),
        None,
        "admission drops the claim"
    );
}

/// #2699: job work yields to a rolling replacement without losing or
/// repeating a task. The running attempt runs to its own end: nothing
/// stops it, so it is never retried. The attempt queued behind it doesn't
/// take the room the replacement claims (if it did, the replacement
/// would wait out its claim and roll back), and it isn't dropped either:
/// it is admitted once, when the old replica retires and gives its room
/// back.
#[tokio::test]
async fn job_work_yielding_to_a_rolling_replacement_admits_every_attempt_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (mut agent, _grill, running) = agent_with_web_beside_a_job_attempt().await;
    let budget = agent.execution_budget();
    let admissions = std::sync::Arc::new(AtomicUsize::new(0));
    let request = crate::meat::Resources::new(500, 64 << 20, 0);
    let queued = tokio::spawn({
        let budget = budget.clone();
        let admissions = admissions.clone();
        async move {
            let lease = budget.acquire(request, &CancellationToken::new()).await;
            admissions.fetch_add(1, Ordering::SeqCst);
            lease
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !budget.has_waiters() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the second attempt never queued");
    let ended = tokio::spawn(end_attempt_once_web_claims(budget.clone(), running));

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;
    expect_complete(&events);
    assert!(ended.await.unwrap().is_some(), "no claim was made");

    let lease = tokio::time::timeout(std::time::Duration::from_secs(5), queued)
        .await
        .expect("the queued attempt was never admitted")
        .unwrap();
    assert!(lease.is_some(), "the queued attempt was dropped");
    assert_eq!(admissions.load(Ordering::SeqCst), 1);
    assert_eq!(budget.job_reservations(), request);
}

/// #2699: only job work yields. With another app holding the room, no job
/// work leaving would make the replacement fit, so the refusal is full:
/// the rollout rolls back at once, without waiting, and leaves no claim
/// holding job work back.
#[tokio::test]
async fn a_rolling_replacement_with_no_job_work_to_yield_rolls_back_at_once() {
    let (mut agent, _grill, _other_app) = agent_with_web_beside_another_apps_lease().await;
    let budget = agent.execution_budget();
    let before = live_web_ids(&agent);

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;
    assert!(
        events.iter().any(|event| matches!(event,
            ApplyEvent::Error { message, .. } if message.contains("node capacity cannot admit"))),
        "{events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            ApplyEvent::RolloutAborted {
                rolled_back: true,
                ..
            }
        )),
        "{events:?}"
    );
    assert!(!waited_for_job_work(&events), "{events:?}");
    assert_eq!(live_web_ids(&agent), before);
    assert_eq!(
        budget.claim_of(&crate::meat::AppId::new("web", "default")),
        None
    );
}

/// #2699: the soak also saw a brand-new app refused with `RolloutFailed …
/// node capacity cannot admit`. Its first deploy was a fresh placement,
/// which claims room (#1967), but that start failed and left the replica
/// owned here. The retry then rolled over the leftover, and the rolling
/// path refused it as full. A retried first deploy is a replacement like
/// any other, so it waits for job work to yield too.
///
/// Since #2951 the retry replaces the failed replica in place, so it reuses
/// the room that replica held. Here the retry also grows the app to two
/// replicas, and the second one's room is the job work's to give up.
#[tokio::test]
async fn a_retried_first_deploy_on_a_node_full_of_job_work_waits_for_it_to_yield() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1000, 1 << 30, 0));
    grill.set_fail_start(true);
    let first = drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;
    assert!(
        matches!(first.last(), Some(ApplyEvent::Error { .. })),
        "{first:?}"
    );
    grill.set_fail_start(false);
    // Job work takes all the room the failed first start left.
    let attempt = budget
        .acquire(budget.available(), &CancellationToken::new())
        .await
        .unwrap();
    let ended = tokio::spawn(end_attempt_once_web_claims(budget.clone(), attempt));

    let events = drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await;

    expect_complete(&events);
    assert!(waited_for_job_work(&events), "{events:?}");
    assert!(ended.await.unwrap().is_some(), "no claim was made");
    assert_eq!(web_instances(&agent).len(), 2);
    assert!(reported_refusals(&mut agent).await.is_empty());
}

/// Whether a deploy's events say it replaced never-healthy replicas in
/// place (#2951).
fn replaced_in_place(events: &[ApplyEvent]) -> bool {
    events.iter().any(|event| {
        matches!(event, ApplyEvent::Progress { message } if message.contains("never became healthy"))
    })
}

/// #2951: an agent with room for exactly one 500m replica of `web`, whose
/// first start failed and left that replica owned here, never healthy.
async fn agent_with_a_failed_first_start_and_room_for_one() -> (TestAgent, MockGrill) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    agent
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(500, 1 << 30, 0));
    grill.set_fail_start(true);
    let first = drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;
    assert!(
        matches!(first.last(), Some(ApplyEvent::Error { .. })),
        "{first:?}"
    );
    grill.set_fail_start(false);
    (agent, grill)
}

/// #2951: a retry over a replica that never became healthy has nothing to
/// keep serving, so it replaces the replica in place (stop, then start)
/// instead of rolling over it. On a node with room for exactly one
/// replica it used to be refused for the room the failed replica held,
/// with "rolled back — old instances preserved" for an app applied once.
#[tokio::test]
async fn a_retried_first_deploy_replaces_its_never_healthy_replica_in_place() {
    let (mut agent, _grill) = agent_with_a_failed_first_start_and_room_for_one().await;

    let events = drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;

    expect_complete(&events);
    assert!(replaced_in_place(&events), "{events:?}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ApplyEvent::RolloutAborted { .. })),
        "{events:?}"
    );
    assert_eq!(web_instances(&agent).len(), 1, "{events:?}");
    assert_eq!(live_web_ids(&agent).len(), 1, "{events:?}");
    assert!(reported_refusals(&mut agent).await.is_empty());
}

/// #2951: a new version applied over replicas that never became healthy
/// (the fix for a broken first version, say) replaces them in place too.
#[tokio::test]
async fn a_new_version_over_never_healthy_replicas_replaces_them_in_place() {
    let (mut agent, _grill) = agent_with_a_failed_first_start_and_room_for_one().await;

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;

    expect_complete(&events);
    assert!(replaced_in_place(&events), "{events:?}");
    assert_eq!(
        web_instances(&agent)
            .into_iter()
            .map(|(_, image)| image)
            .collect::<Vec<_>>(),
        vec!["web:v2".to_string()]
    );
}

/// #2951: when the replacement in place fails too, nothing was rolled
/// over, so nothing is rolled back: the deploy fails as a first deploy
/// does, and the leader isn't told a rollout failed.
#[tokio::test]
async fn a_failed_replacement_in_place_fails_like_a_first_deploy_not_a_rollout() {
    let (mut agent, grill) = agent_with_a_failed_first_start_and_room_for_one().await;
    grill.set_fail_start(true);

    let events = drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;

    assert!(replaced_in_place(&events), "{events:?}");
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { message, .. })
            if !message.contains("rolled back")),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ApplyEvent::RolloutAborted { .. })),
        "{events:?}"
    );
    // The failed replacement was discarded, so the next retry starts the
    // replica afresh, in the room the failed one left.
    grill.set_fail_start(false);
    let retry = drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;
    expect_complete(&retry);
    assert_eq!(live_web_ids(&agent).len(), 1, "{retry:?}");
    assert!(reported_refusals(&mut agent).await.is_empty());
}

/// #3162: the process-runtime lane's `resolve_reflects_scale_up`. A
/// replica of an app with a port exited as it started, so the node had no
/// pid to record and the fresh deploy failed, leaving the replica owned and
/// its service registered. The retry replaced it in place, and the
/// replacement exited as it started too and was discarded: no replica left,
/// but the service still registered. The next retry found no replica, took
/// the fresh path and failed on "service … already registered", and
/// every retry after that did the same, so the app never came back.
#[tokio::test]
async fn a_retry_after_replacements_that_exited_as_they_started_reuses_the_service() {
    let root = tempfile::tempdir().unwrap();
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(root.path().join("records"));
    let web = || {
        Config::parse(&listening(
            "[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 1\n",
        ))
        .unwrap()
    };
    // No pid: each start exited before the node could record it.
    let first = drain_deploy(&mut agent, web()).await;
    assert!(
        matches!(first.last(), Some(ApplyEvent::Error { message, .. })
            if message.contains("no running process to record")),
        "{first:?}"
    );
    let second = drain_deploy(&mut agent, web()).await;
    assert!(replaced_in_place(&second), "{second:?}");
    assert!(
        matches!(second.last(), Some(ApplyEvent::Error { .. })),
        "{second:?}"
    );
    assert!(web_instances(&agent).is_empty(), "{second:?}");

    // The workload starts and stays up now.
    grill.set_pid(std::process::id());
    let retry = drain_deploy(&mut agent, web()).await;

    expect_complete(&retry);
    assert_eq!(live_web_ids(&agent).len(), 1, "{retry:?}");
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let entry = agent.service_map.resolve(&service).unwrap();
    assert_eq!(entry.backends.len(), 1, "{entry:?}");
}

/// #3162 review: the root cause. A deploy whose last replica on the node
/// went (here a replacement that exited as it started, discarded) releases
/// the app's service there too, so the next fresh deploy registers it as
/// it now asks. With another port, the leftover used to fail every retry
/// with "already registered", for ever. (A firewall change is the same
/// path; `allow_from` needs eBPF, which the mock runtime lacks, so
/// `a_fresh_deploy_never_reuses_a_service_with_another_port_or_firewall`
/// covers it at the registration.)
#[tokio::test]
async fn a_deploy_that_leaves_no_replica_releases_the_service_for_a_changed_port() {
    // Only the retry's port is one something listens on (`listening`
    // rewrites 8080); the failures never reach a probe.
    {
        let (failed, retried) = ("port = 8079", "port = 8080");
        let root = tempfile::tempdir().unwrap();
        let (mut agent, _, _, grill) = test_agent_with_grill();
        agent.set_records_dir(root.path().join("records"));
        let web = |port: &str| {
            Config::parse(&listening(&format!(
                "[app.web]\nimage = \"web:v1\"\nreplicas = 1\n{port}\n"
            )))
            .unwrap()
        };
        // No pid: each start exited before the node could record it.
        drain_deploy(&mut agent, web(failed)).await;
        let second = drain_deploy(&mut agent, web(failed)).await;
        assert!(replaced_in_place(&second), "{second:?}");
        assert!(web_instances(&agent).is_empty(), "{second:?}");
        let service = crate::onion::service_id::ServiceId::new("default", "web");
        assert!(
            agent.service_map.resolve(&service).is_none(),
            "no replica is left, but the service is still registered"
        );

        grill.set_pid(std::process::id());
        let config = web(retried);
        let spec = config.app["web"].clone();
        let retry = drain_deploy(&mut agent, config).await;

        expect_complete(&retry);
        let entry = agent.service_map.resolve(&service).unwrap();
        assert_eq!(Some(entry.port), spec.port, "{retried}");
        assert_eq!(
            entry.firewall_allow_from,
            spec.firewall.map(|firewall| firewall.allow_from),
            "{retried}"
        );
        assert_eq!(entry.backends.len(), 1, "{retried}: {entry:?}");
    }
}

/// #2951 review: a new version replacing never-healthy replicas in place
/// that fails too is a rollout failure, not a retried first deploy. It's
/// reported, with nothing rolled back, so the leader marks the version and
/// a #1776 rollout doesn't wait on the node for ever.
#[tokio::test]
async fn a_failed_new_version_in_place_reports_the_rollout_failure() {
    let (mut agent, grill) = agent_with_a_failed_first_start_and_room_for_one().await;
    grill.set_fail_start(true);

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;

    assert!(replaced_in_place(&events), "{events:?}");
    assert!(
        events.iter().any(|event| matches!(
            event,
            ApplyEvent::RolloutAborted {
                rolled_back: false,
                ..
            }
        )),
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { message, .. })
            if !message.contains("rolled back")),
        "{events:?}"
    );
}

/// #2951 review: a blue-green app has no blue worth keeping when its
/// replicas never became healthy, so it's replaced in place too.
#[tokio::test]
async fn a_blue_green_app_replaces_never_healthy_replicas_in_place() {
    let blue_green = |image: &str| {
        Config::parse(&format!(
            "[app.web]\nimage = '{image}'\nreplicas = 1\ncpu = '500m'\nmemory = '64Mi'\n\
             [app.web.deploy]\nstrategy = 'blue-green'\n"
        ))
        .unwrap()
    };
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    agent
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(500, 1 << 30, 0));
    grill.set_fail_start(true);
    let first = drain_deploy(&mut agent, blue_green("web:v1")).await;
    assert!(
        matches!(first.last(), Some(ApplyEvent::Error { .. })),
        "{first:?}"
    );
    grill.set_fail_start(false);

    let events = drain_deploy(&mut agent, blue_green("web:v2")).await;

    expect_complete(&events);
    assert!(replaced_in_place(&events), "{events:?}");
    assert_eq!(live_web_ids(&agent).len(), 1, "{events:?}");
}

/// #2951 review: a share with one replica that became ready and one that
/// never did has a replica serving, so the deploy rolls over both.
#[tokio::test]
async fn a_share_with_a_ready_replica_is_rolled_over() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await);
    let never = InstanceId(live_web_ids(&agent)[1].clone());
    let instance = agent.supervisor.get_instance_mut(&never).unwrap();
    instance.state = ContainerState::Failed;
    instance.became_ready = false;

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 2)).await;

    expect_complete(&events);
    assert!(!replaced_in_place(&events), "{events:?}");
}

/// #2951 review: a replica that was healthy and now crash-loops goes
/// through the real restart path, which keeps what it earned, so a deploy
/// still rolls over it.
#[tokio::test]
async fn a_healthy_replica_that_crash_loops_is_still_rolled_over() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await);
    let id = InstanceId(live_web_ids(&agent)[0].clone());
    for _ in 0..2 {
        agent
            .observe_app_exit(&id, crate::bun::restart::ProcessExit { code: Some(1) })
            .await;
    }
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_ne!(instance.state, ContainerState::Running);
    assert!(
        instance.restart_count > 0 || instance.retry_pending,
        "{:?} restarts {}",
        instance.state,
        instance.restart_count
    );
    assert!(instance.became_ready);

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;

    expect_complete(&events);
    assert!(!replaced_in_place(&events), "{events:?}");
}

/// #2951 review: after a Bun restart, an adopted replica with a health
/// check has to pass a probe again before it counts as having been ready.
/// Until then it's in its startup, which a deploy rolls over: a replica
/// that served before the restart is never stopped first.
#[tokio::test]
async fn an_adopted_replica_earns_ready_again_with_a_probe() {
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(records.clone());
    grill.set_pid(std::process::id());
    let config = Config::parse(&listening(
        "[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 1\n",
    ))
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let id = InstanceId(live_web_ids(&agent)[0].clone());
    assert!(agent.supervisor.get_instance(&id).unwrap().became_ready);
    drop(agent);

    let (mut restarted, _, _, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    restarted.set_records_dir(records);
    grill.set_adopt_result(&id, true);
    assert_eq!(restarted.adopt_recorded_instances().await.unwrap(), 1);
    assert!(!restarted.supervisor.get_instance(&id).unwrap().became_ready);

    // Adoption leaves it `Running`; its next passing probe earns it.
    restarted
        .supervisor
        .process_health_result(
            &id,
            crate::bun::health::HealthStatus::Healthy,
            Instant::now(),
        )
        .unwrap();
    assert!(restarted.supervisor.get_instance(&id).unwrap().became_ready);
}

/// #2951 review: right after a Bun restart, an adopted replica is
/// `Running` but hasn't passed a probe yet, so it hasn't earned
/// `became_ready`. A deploy over it still rolls over it: a running replica
/// is never replaced in place, whatever the flag says.
#[tokio::test]
async fn a_deploy_over_an_adopted_replica_not_yet_probed_rolls_over_it() {
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(records.clone());
    grill.set_pid(std::process::id());
    let web = |image: &str| {
        Config::parse(&listening(&format!(
            "[app.web]\nimage = \"{image}\"\nport = 8080\nreplicas = 1\n"
        )))
        .unwrap()
    };
    expect_complete(&drain_deploy(&mut agent, web("web:v1")).await);
    let id = InstanceId(live_web_ids(&agent)[0].clone());
    drop(agent);

    let (mut restarted, _, _, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    restarted.set_records_dir(records);
    grill.set_adopt_result(&id, true);
    assert_eq!(restarted.adopt_recorded_instances().await.unwrap(), 1);
    let adopted = restarted.supervisor.get_instance(&id).unwrap();
    assert!(!adopted.became_ready);
    assert_eq!(adopted.state, ContainerState::Running);

    let events = drain_deploy(&mut restarted, web("web:v2")).await;

    expect_complete(&events);
    assert!(!replaced_in_place(&events), "{events:?}");
}

/// #2951: a replica on its first attempt, still waiting for its first
/// healthy probe, may yet become ready, so a deploy rolls over it. Once it
/// has restarted without ever becoming ready, the deploy replaces it in
/// place, even mid-way through its next startup.
#[tokio::test]
async fn a_replica_still_on_its_first_startup_is_rolled_over_but_a_restarted_one_is_not() {
    for (restarts, in_place) in [(0, false), (1, true)] {
        let (mut agent, _, _, grill) = test_agent_with_grill();
        grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let config = Config::parse(&listening(
            "[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 1\n",
        ))
        .unwrap();
        let (tx, mut rx) = mpsc::channel(256);
        agent.deploy(config, &tx).await;
        drop(tx);
        while rx.recv().await.is_some() {}
        let (id, state) = agent
            .supervisor
            .list_instances()
            .iter()
            .find(|instance| instance.app_name == "web")
            .map(|instance| (instance.id.clone(), instance.state))
            .unwrap();
        assert_eq!(state, ContainerState::HealthWait);
        agent
            .supervisor
            .get_instance_mut(&id)
            .unwrap()
            .restart_count = restarts;

        let events = drain_deploy(
            &mut agent,
            Config::parse(&listening(
                "[app.web]\nimage = \"web:v2\"\nport = 8080\nreplicas = 1\n",
            ))
            .unwrap(),
        )
        .await;

        expect_complete(&events);
        assert_eq!(replaced_in_place(&events), in_place, "{events:?}");
    }
}

/// #2951: a replica that was healthy once is rolled over as before, even
/// when it has failed since: replacing in place is only for replicas that
/// never had anything to keep serving.
#[tokio::test]
async fn a_replica_that_was_healthy_once_is_still_rolled_over() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await);
    let id = InstanceId(live_web_ids(&agent)[0].clone());
    agent.supervisor.get_instance_mut(&id).unwrap().state = ContainerState::Failed;

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;

    expect_complete(&events);
    assert!(!replaced_in_place(&events), "{events:?}");
    assert!(
        events.iter().any(|event| matches!(event,
            ApplyEvent::Progress { message } if message.contains("rolling redeploy"))),
        "{events:?}"
    );
}

/// An agent whose 1000m budget another app's lease holds whole, so a fresh
/// deploy of `web` is refused outright. Returns the lease.
async fn agent_with_a_full_budget() -> (
    TestAgent,
    MockGrill,
    crate::bun::execution_budget::ResourceLease,
) {
    let (agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1000, 1 << 30, 0));
    let job = budget.adopt(crate::meat::Resources::new(1000, 1 << 29, 0));
    (agent, grill, job)
}

fn budgeted_web(image: &str, replicas: u32) -> Config {
    Config::parse(&format!(
        "[app.web]\nimage = '{image}'\nreplicas = {replicas}\ncpu = '500m'\nmemory = '64Mi'\n"
    ))
    .unwrap()
}

/// `web`'s refusal, naming the replica ordinals it couldn't start.
fn web_refused(ordinals: &[u32]) -> Vec<(String, String, Vec<u32>)> {
    vec![("web".to_string(), "default".to_string(), ordinals.to_vec())]
}

/// #967: a replica added beside running ones leases from the same budget as
/// a fresh deploy. When the budget is full, the leader must hear about the
/// refusal, or it keeps the replica on a node that can never start it. The
/// refusal names only the replica the scale-up tried to add (#971).
#[tokio::test]
async fn capacity_refusal_while_adding_replicas_reaches_the_state_snapshot() {
    let (mut agent, _grill, job) = agent_with_web_beside_another_apps_lease().await;

    let events = drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await;
    assert!(
        events.iter().any(|event| matches!(event,
            ApplyEvent::Progress { message } if message.contains("beside the running ones"))),
        "the scale-up must take the add-replicas path: {events:?}"
    );
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { message, .. }) if message.contains("capacity")),
        "{events:?}"
    );
    assert_eq!(reported_refusals(&mut agent).await, web_refused(&[1]));
    drop(job);
}

/// #971: the refused scale-up started nothing, so its retry adds the same
/// replica in place again. It used to find its own spec already stored and
/// roll the app instead, which needs room for both new replicas beside the
/// old one: more than the scale-up ever asked for.
#[tokio::test]
async fn a_refused_scale_up_retries_in_place_with_the_room_it_needed() {
    let (mut agent, _grill, job) = agent_with_web_beside_another_apps_lease().await;
    let before = live_web_ids(&agent);
    drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await;
    assert_eq!(reported_refusals(&mut agent).await, web_refused(&[1]));

    // Room for the one added replica, and no more.
    drop(job);
    let events = drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await;

    expect_complete(&events);
    assert!(
        events.iter().any(|event| matches!(event,
            ApplyEvent::Progress { message } if message.contains("beside the running ones"))),
        "the retry must add in place, not roll: {events:?}"
    );
    let after = live_web_ids(&agent);
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(
        after.contains(&before[0]),
        "the serving replica was replaced"
    );
    assert!(reported_refusals(&mut agent).await.is_empty());
}

/// #971: once the leader moves the replica this node refused, the node's
/// share is what it already runs. That deploy changes nothing, so it must
/// not roll the healthy replica, and the refusal it answered goes away.
#[tokio::test]
async fn the_share_left_after_a_refused_replica_moves_is_not_rolled() {
    let (mut agent, _grill, _job) = agent_with_web_beside_another_apps_lease().await;
    let before = live_web_ids(&agent);
    drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await;
    assert_eq!(reported_refusals(&mut agent).await, web_refused(&[1]));

    let events = drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;

    expect_complete(&events);
    assert_eq!(
        live_web_ids(&agent),
        before,
        "the serving replica was replaced"
    );
    assert!(reported_refusals(&mut agent).await.is_empty());
}

/// #2609 review: a halted rollout that started nothing and retired
/// nothing leaves exactly the old instances, so the spec this node runs is
/// still the previous one. It used to record the new spec anyway, and the
/// retry of that spec then found it "already running" with a capacity
/// refusal pending, took the empty in-place change and completed while
/// every instance still ran the old version.
#[tokio::test]
async fn a_halt_that_started_nothing_keeps_the_previous_spec_recorded() {
    let (mut agent, _grill, job) = agent_with_web_beside_another_apps_lease().await;
    let before = live_web_ids(&agent);
    let halting = |image: &str| {
        Config::parse(&format!(
            "[app.web]\nimage = '{image}'\nreplicas = 1\ncpu = '500m'\nmemory = '64Mi'\n\
             [app.web.deploy]\nauto_rollback = false\n"
        ))
        .unwrap()
    };

    let events = drain_deploy(&mut agent, halting("web:v2")).await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { message, .. }) if message.contains("halted")),
        "{events:?}"
    );
    assert_eq!(live_web_ids(&agent), before, "a halt changes nothing here");
    let key = ("web".to_string(), "default".to_string());
    assert_eq!(
        agent
            .deployed_specs
            .get(&key)
            .and_then(|spec| spec.image.clone()),
        Some("web:v1".to_string()),
        "the node records the spec it runs"
    );

    // With room, the retry of the new version really rolls it out.
    drop(job);
    expect_complete(&drain_deploy(&mut agent, halting("web:v2")).await);
    assert_eq!(web_instances(&agent).len(), 1);
    assert!(
        web_instances(&agent)
            .iter()
            .all(|(_, image)| image == "web:v2"),
        "{:?}",
        web_instances(&agent)
    );
}

/// An agent whose 1700m budget runs `web:v1` as replicas {0, 1}, and has
/// just rolled `web:v2` (700m a replica) partway: the replacement for
/// ordinal 0 came up healthy and the old 0 retired, then ordinal 1's
/// replacement didn't fit and the roll halted (`auto_rollback = false`).
/// So ordinal 0 runs v2 and ordinal 1 still runs v1 (#2610).
async fn agent_with_a_partly_rolled_web() -> (TestAgent, MockGrill) {
    let (agent, _, _, grill) = test_agent_with_grill();
    partly_roll_web(agent, grill).await
}

/// [`agent_with_a_partly_rolled_web`], with `agent` and `grill` set up by
/// the caller (adoption records, say).
async fn partly_roll_web(mut agent: TestAgent, grill: MockGrill) -> (TestAgent, MockGrill) {
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1700, 1 << 30, 0));
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await);

    let events = drain_deploy(&mut agent, halting_web_v2(2)).await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { message, .. }) if message.contains("halted")),
        "{events:?}"
    );
    let images: Vec<String> = web_instances(&agent)
        .into_iter()
        .map(|(_, image)| image)
        .collect();
    assert_eq!(images.len(), 2, "{images:?}");
    assert!(images.contains(&"web:v1".to_string()), "{images:?}");
    assert!(images.contains(&"web:v2".to_string()), "{images:?}");
    // A refusal is pending, so an unchanged share would take the empty
    // in-place change.
    assert!(!reported_refusals(&mut agent).await.is_empty());
    (agent, grill)
}

/// `web:v2` at 700m a replica, with rollback off so a refused roll halts.
fn halting_web_v2(replicas: u32) -> Config {
    Config::parse(&format!(
        "[app.web]\nimage = 'web:v2'\nreplicas = {replicas}\ncpu = '700m'\nmemory = '64Mi'\n\
         [app.web.deploy]\nauto_rollback = false\n"
    ))
    .unwrap()
}

/// #2610: a halt that kept a healthy replacement leaves the node running
/// two versions while it records the new one. The retry of the new
/// version, with room now, must roll ordinal 1 onto it. It used to find
/// two running instances at the recorded share with a refusal pending,
/// take the empty in-place change and complete while ordinal 1 ran v1.
#[tokio::test]
async fn the_retry_of_a_partly_halted_roll_rolls_the_replica_it_left_behind() {
    let (mut agent, _grill) = agent_with_a_partly_rolled_web().await;
    agent
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(4000, 1 << 30, 0));

    let events = drain_deploy(&mut agent, halting_web_v2(2)).await;

    expect_complete(&events);
    let instances = web_instances(&agent);
    assert_eq!(instances.len(), 2, "{instances:?}");
    assert!(
        instances.iter().all(|(_, image)| image == "web:v2"),
        "the retry completed with a replica on the old version: {instances:?}"
    );
}

/// #2610: the same halt, and the leader then moves the refused ordinal
/// off this node (#971). Only the v2 replica stays, so the share change
/// retires ordinal 1 in place and leaves the healthy replacement alone.
#[tokio::test]
async fn a_partly_halted_roll_whose_refused_replica_moves_retires_it_in_place() {
    let (mut agent, _grill) = agent_with_a_partly_rolled_web().await;
    let kept: Vec<(String, String)> = web_instances(&agent)
        .into_iter()
        .filter(|(_, image)| image == "web:v2")
        .collect();

    let events = drain_deploy(&mut agent, halting_web_v2(1)).await;

    expect_complete(&events);
    assert_eq!(web_instances(&agent), kept, "the v2 replica was rolled");
}

/// #2610: the same halt, and the leader then grows this node's share. The
/// added replica can't just start beside ordinal 1, which still runs v1:
/// the deploy rolls, and every replica ends on v2.
#[tokio::test]
async fn a_partly_halted_roll_whose_share_grows_rolls_every_replica() {
    let (mut agent, _grill) = agent_with_a_partly_rolled_web().await;
    agent
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(4000, 1 << 30, 0));

    let events = drain_deploy(&mut agent, halting_web_v2(3)).await;

    expect_complete(&events);
    let instances = web_instances(&agent);
    assert_eq!(instances.len(), 3, "{instances:?}");
    assert!(
        instances.iter().all(|(_, image)| image == "web:v2"),
        "{instances:?}"
    );
}

/// #2610 review: the outdated marks live in memory, so a restarted Bun
/// rebuilds them from its adoption records. Each instance's record holds
/// the spec it was launched from, so after the partial halt and a
/// restart, ordinal 1's record still says v1. A grown share must then
/// roll it, not add ordinal 2 beside it in place.
#[tokio::test]
async fn after_a_restart_a_partly_halted_roll_whose_share_grows_still_rolls() {
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(records.clone());
    grill.set_pid(std::process::id());
    let (agent, _grill) = partly_roll_web(agent, grill).await;
    let ids: Vec<String> = web_instances(&agent)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    drop(agent);

    let (mut restarted, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    grill.set_pid(std::process::id());
    restarted.set_records_dir(records);
    for id in &ids {
        grill.set_adopt_result(&InstanceId(id.clone()), true);
    }
    restarted
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(4000, 1 << 30, 0));
    assert_eq!(restarted.adopt_recorded_instances().await.unwrap(), 2);

    let events = drain_deploy(&mut restarted, halting_web_v2(3)).await;

    expect_complete(&events);
    let instances = web_instances(&restarted);
    assert_eq!(instances.len(), 3, "{instances:?}");
    assert!(
        instances.iter().all(|(_, image)| image == "web:v2"),
        "a replica the halt left on v1 was kept in place: {instances:?}"
    );
}

/// `web` at 700m a replica on v1's image: a new version that differs from
/// [`budgeted_web`]'s only outside the image, with rollback off so a
/// refused roll halts (#2619).
fn halting_web_same_image(replicas: u32) -> Config {
    Config::parse(&format!(
        "[app.web]\nimage = 'web:v1'\nreplicas = {replicas}\ncpu = '700m'\nmemory = '64Mi'\n\
         [app.web.deploy]\nauto_rollback = false\n"
    ))
    .unwrap()
}

/// The CPU, in millicores, of the spec `record` says its instance was
/// launched from.
fn recorded_cpu(record: &crate::grill::records::InstanceRecord) -> Option<u64> {
    record
        .app_spec
        .as_ref()
        .map(|spec| crate::meat::admission::app_requests(spec).cpu_millicores)
}

/// #2619: a roll from v1 to a v2 that differs only in its CPU halts
/// partway, so ordinal 1 still runs v1 while v2 is recorded. That replica
/// then crashes and restarts. It comes back from its own spec, so its
/// record must still name v1, under its own instance id. The restart used
/// to rewrite the record with the recorded spec, v2, so a Bun restart lost
/// the replica's outdated mark, and with the image unchanged nothing else
/// caught it: a grown share then kept the v1 replica in place and the node
/// reported v2.
#[tokio::test]
async fn a_restart_of_a_replica_a_halted_roll_left_behind_keeps_its_own_spec() {
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(records.clone());
    grill.set_pid(std::process::id());
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    agent
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(1700, 1 << 30, 0));
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await);
    let events = drain_deploy(&mut agent, halting_web_same_image(2)).await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { message, .. }) if message.contains("halted")),
        "{events:?}"
    );
    let left_behind = InstanceId("default__web-1".to_string());
    assert!(
        live_web_ids(&agent).contains(&left_behind.0),
        "{:?}",
        live_web_ids(&agent)
    );

    grill.set_state(&left_behind, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&left_behind).unwrap().state,
        ContainerState::Running,
        "the replica didn't restart"
    );

    let record = crate::grill::records::load_records(&records)
        .unwrap()
        .into_iter()
        .find(|record| record.instance_id == left_behind.0)
        .expect("the restarted replica has a record");
    assert_eq!(
        recorded_cpu(&record),
        Some(500),
        "the restart rewrote the record with the recorded spec"
    );
    let ids: Vec<String> = live_web_ids(&agent);
    drop(agent);

    // Bun restarts and adopts both replicas from their records.
    let (mut restarted, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    grill.set_pid(std::process::id());
    restarted.set_records_dir(records);
    for id in &ids {
        grill.set_adopt_result(&InstanceId(id.clone()), true);
    }
    restarted
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(4000, 1 << 30, 0));
    assert_eq!(restarted.adopt_recorded_instances().await.unwrap(), 2);

    let events = drain_deploy(&mut restarted, halting_web_same_image(3)).await;

    expect_complete(&events);
    assert!(
        !events.iter().any(|event| matches!(event,
            ApplyEvent::Progress { message } if message.contains("beside the running ones"))),
        "a grown share kept the v1 replica in place: {events:?}"
    );
    assert!(
        !live_web_ids(&restarted).contains(&left_behind.0),
        "the v1 replica still runs: {:?}",
        live_web_ids(&restarted)
    );
}

/// #2619 review: a v1 replica that crashes while a roll to v2 is under
/// way restarts from its own spec, and its record says so, whatever the
/// recorded spec is by then.
#[tokio::test]
async fn a_replica_restarted_while_its_app_records_a_new_spec_keeps_its_launch_spec() {
    let root = tempfile::tempdir().unwrap();
    let records = root.path().join("records");
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(records.clone());
    grill.set_pid(std::process::id());
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await);
    let id = InstanceId("default__web-0".to_string());
    // What the deploy worker's store_deployed_spec does as a rollout begins.
    agent.deployed_specs.insert(
        ("web".to_string(), "default".to_string()),
        halting_web_same_image(1).app["web"].clone(),
    );

    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;

    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Running);
    let record = crate::grill::records::load_records(&records)
        .unwrap()
        .into_iter()
        .find(|record| record.instance_id == id.0)
        .unwrap();
    assert_eq!(recorded_cpu(&record), Some(500));
}

/// A fresh Bun on `records`, as a restart starts it, with `ids` still
/// running, after it has adopted them.
async fn adopt_after_a_restart(records: &std::path::Path, ids: &[String]) -> TestAgent {
    let (mut restarted, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    grill.set_pid(std::process::id());
    restarted.set_records_dir(records.to_path_buf());
    for id in ids {
        grill.set_adopt_result(&InstanceId(id.clone()), true);
    }
    assert_eq!(
        restarted.adopt_recorded_instances().await.unwrap(),
        ids.len()
    );
    restarted
}

/// #2802: a roll from v1 to v2 halts with both versions on this node, and
/// Bun restarts. Adoption reads the records in instance-id order, and a
/// rolled replica's id carries its roll's generation (`web-g9-1`,
/// `web-g10-0`), so which version's record comes last depends on the
/// generations: `g10` sorts before `g9`. Adoption used to take the app's
/// current spec from the last record it read, so from generation 9 on the
/// node came back reporting v1 and marked the v2 replica outdated. The
/// current spec must be the one the node recorded, and the marks must name
/// the v1 replica, whatever order the records come in and however often
/// Bun restarts.
#[tokio::test]
async fn adoption_takes_the_recorded_spec_whatever_order_it_reads_the_records_in() {
    let key = ("web".to_string(), "default".to_string());
    let mut a_v1_record_came_last = false;
    let mut a_v2_record_came_last = false;
    for generation in [1, 8, 9, 10, 98, 99] {
        let root = tempfile::tempdir().unwrap();
        let records = root.path().join("records");
        let (mut agent, _, _, grill) = test_agent_with_grill();
        agent.set_records_dir(records.clone());
        grill.set_pid(std::process::id());
        grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        agent
            .execution_budget()
            .set_capacity(crate::meat::Resources::new(1700, 1 << 30, 0));
        // v1 arrives by a roll, so its replicas carry a generation too.
        expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v0", 2)).await);
        agent.next_deploy_gen = generation;
        let (agent, _grill) = partly_roll_web(agent, grill).await;
        let recorded = agent.deployed_specs[&key].clone();
        assert_eq!(recorded.image.as_deref(), Some("web:v2"));
        let instances = web_instances(&agent);
        let v1: std::collections::HashSet<InstanceId> = instances
            .iter()
            .filter(|(_, image)| image == "web:v1")
            .map(|(id, _)| InstanceId(id.clone()))
            .collect();
        let ids: Vec<String> = instances.iter().map(|(id, _)| id.clone()).collect();
        // `web_instances` sorts by id, as adoption reads the records.
        match instances.last().map(|(_, image)| image.as_str()) {
            Some("web:v1") => a_v1_record_came_last = true,
            Some("web:v2") => a_v2_record_came_last = true,
            other => panic!("unexpected last instance {other:?}"),
        }
        drop(agent);

        for restart in 0..3 {
            let restarted = adopt_after_a_restart(&records, &ids).await;
            assert_eq!(
                restarted.deployed_specs.get(&key),
                Some(&recorded),
                "generation {generation}, restart {restart}: the node came back \
                 reporting another spec than the one it recorded ({instances:?})"
            );
            assert_eq!(
                restarted.outdated_instances.get(&key),
                Some(&v1),
                "generation {generation}, restart {restart}: the outdated marks \
                 must name the v1 replica ({instances:?})"
            );
        }
    }
    assert!(
        a_v1_record_came_last && a_v2_record_came_last,
        "the generations must put each version's record last at least once"
    );
}

/// #2802: each recorded spec is written in a task of its own, so a write
/// from a deploy cancelled in flight can land after the next deploy's. The
/// older write must then leave the newer spec on disk.
#[test]
fn a_recorded_spec_written_late_does_not_replace_a_newer_one() {
    let root = tempfile::tempdir().unwrap();
    let mut writes = super::records::AppSpecWrites::default();
    let spec = |image: &str| budgeted_web(image, 1).app["web"].clone();
    let older = writes.prepare(
        root.path().to_path_buf(),
        "web".into(),
        "default".into(),
        spec("web:v1"),
    );
    let newer = writes.prepare(
        root.path().to_path_buf(),
        "web".into(),
        "default".into(),
        spec("web:v2"),
    );

    // Each says whether it landed, so a superseded spec never reaches
    // memory either.
    assert!(newer().unwrap());
    assert!(!older().unwrap());

    let recorded = crate::grill::records::load_app_specs(root.path()).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].spec.image.as_deref(), Some("web:v2"));
}

/// #2802 review: a deploy whose spec record can't be written fails, and the
/// node must still hold the spec its replicas run. Memory used to take the
/// new spec before the write, so a failed write lost the spec an aborted
/// rollout restores, and the next deploy answered the wrong one as previous.
#[tokio::test]
async fn a_spec_record_that_cannot_be_written_leaves_the_running_spec_in_memory() {
    let root = tempfile::tempdir().unwrap();
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(root.path().join("records"));
    grill.set_pid(std::process::id());
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await);
    let key = ("web".to_string(), "default".to_string());
    let running = agent.deployed_specs[&key].clone();
    let store_v2 = || {
        let (reply, answer) = oneshot::channel();
        let op = crate::bun::agent::deploy_ops::DeployOp::StoreDeployedSpec {
            app_name: "web".into(),
            namespace: "default".into(),
            spec: Box::new(budgeted_web("web:v2", 1).app["web"].clone()),
            reply,
        };
        (op, answer)
    };

    // A records directory under a regular file can't be created.
    let blocker = root.path().join("not-a-directory");
    std::fs::write(&blocker, "").unwrap();
    agent.set_records_dir(blocker.join("records"));
    let (op, answer) = store_v2();
    agent.handle_deploy_op(op).await;
    let answer = tokio::time::timeout(std::time::Duration::from_secs(30), answer)
        .await
        .expect("no answer")
        .expect("reply dropped");
    assert!(answer.is_err(), "a failed record write answered {answer:?}");
    assert_eq!(agent.deployed_specs.get(&key), Some(&running));

    // With the disk back, the next deploy answers v1 as the previous spec.
    agent.set_records_dir(root.path().join("records"));
    let (op, answer) = store_v2();
    agent.handle_deploy_op(op).await;
    let commit = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        agent.deploy_ops_rx.recv(),
    )
    .await
    .expect("no commit op")
    .expect("channel closed");
    agent.handle_deploy_op(commit).await;
    let previous = answer.await.expect("reply dropped").expect("write failed");
    assert_eq!(previous, Some(running));
    assert_eq!(agent.deployed_specs[&key].image.as_deref(), Some("web:v2"));
}

/// #2619 review: a halted roll marks the instances it didn't reach, but
/// only those launched from another version than the recorded one. A
/// halted revert roll leaves instances of the version it reverted to,
/// and marking those used to cost one needless roll.
#[tokio::test]
async fn a_stopped_rollout_marks_only_instances_of_another_version() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v1", 2)).await);
    let key = ("web".to_string(), "default".to_string());

    // The recorded spec is the version both replicas run.
    agent.note_outdated_instances("web", "default", &[]);
    assert!(
        agent
            .outdated_instances
            .get(&key)
            .is_none_or(|marks| marks.is_empty()),
        "replicas of the recorded version were marked: {:?}",
        agent.outdated_instances.get(&key)
    );

    // The recorded spec is a version neither runs.
    agent
        .deployed_specs
        .insert(key.clone(), halting_web_same_image(2).app["web"].clone());
    agent.note_outdated_instances("web", "default", &[]);
    assert_eq!(
        agent.outdated_instances.get(&key).map(|marks| marks.len()),
        Some(2)
    );
}

/// #2619 review: a stop that fails partway can leave a mixed-version app
/// running, so it keeps the outdated marks. Only a stop that finished
/// forgets them.
#[tokio::test]
async fn a_failed_stop_keeps_the_outdated_marks() {
    let (mut agent, grill) = agent_with_a_partly_rolled_web().await;
    let key = ("web".to_string(), "default".to_string());
    let left_behind = InstanceId("default__web-1".to_string());
    assert!(agent.outdated_instances[&key].contains(&left_behind));

    grill.set_fail_stop(true);
    assert!(agent.stop_app("web", "default").await.is_err());

    assert!(
        agent
            .outdated_instances
            .get(&key)
            .is_some_and(|marks| marks.contains(&left_behind)),
        "a failed stop forgot the marks"
    );
}

/// #2610 review: a retired app's marks go with it. A fresh deploy reuses
/// the ids `{ns}__{app}-{ordinal}`, and a mark left on `default__web-1`
/// would make a later share change roll replicas that all run the
/// recorded spec.
#[tokio::test]
async fn a_fresh_deploy_after_a_retirement_does_not_inherit_outdated_marks() {
    let (mut agent, _grill) = agent_with_a_partly_rolled_web().await;
    agent.retire_workload("web", "default").await.unwrap();
    agent
        .execution_budget()
        .set_capacity(crate::meat::Resources::new(4000, 1 << 30, 0));
    expect_complete(&drain_deploy(&mut agent, halting_web_v2(2)).await);
    let before = live_web_ids(&agent);
    assert!(
        before.contains(&"default__web-1".to_string()),
        "the fresh deploy reuses the id: {before:?}"
    );

    let events = drain_deploy(&mut agent, halting_web_v2(3)).await;

    expect_complete(&events);
    assert!(
        events.iter().any(|event| matches!(event,
            ApplyEvent::Progress { message } if message.contains("beside the running ones"))),
        "the grown share must add in place: {events:?}"
    );
    let after = live_web_ids(&agent);
    assert!(
        before.iter().all(|id| after.contains(id)),
        "a replica running the recorded spec was rolled: {before:?} -> {after:?}"
    );
}

/// #2610 review: a rollout that stored its new spec and then stopped before
/// starting or retiring anything (here its generation counter is spent)
/// leaves only the old instances, so the node records the previous spec
/// again.
#[tokio::test]
async fn a_rollout_that_stops_before_starting_keeps_the_previous_spec_recorded() {
    let (mut agent, _, _, _grill) = test_agent_with_grill();
    let web = |image: &str| {
        Config::parse(&format!("[app.web]\nimage = '{image}'\nreplicas = 2\n")).unwrap()
    };
    expect_complete(&drain_deploy(&mut agent, web("web:v1")).await);
    agent.next_deploy_gen = u64::MAX;

    let events = drain_deploy(&mut agent, web("web:v2")).await;

    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { message, .. }) if message.contains("generation")),
        "{events:?}"
    );
    let key = ("web".to_string(), "default".to_string());
    assert_eq!(
        agent
            .deployed_specs
            .get(&key)
            .and_then(|spec| spec.image.clone()),
        Some("web:v1".to_string()),
        "the node records the spec it runs"
    );
}

/// #967: a rolling replacement reserves its new instance from the budget
/// before the old one leaves, so a full budget can refuse it too.
#[tokio::test]
async fn capacity_refusal_while_reserving_a_rolling_replacement_reaches_the_state_snapshot() {
    let (mut agent, _grill, job) = agent_with_web_beside_another_apps_lease().await;

    let events = drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await;
    assert!(
        events.iter().any(|event| matches!(event,
            ApplyEvent::Error { message, .. } if message.contains("capacity"))),
        "{events:?}"
    );
    assert_eq!(reported_refusals(&mut agent).await, web_refused(&[0]));

    drop(job);
    expect_complete(&drain_deploy(&mut agent, budgeted_web("web:v2", 1)).await);
    assert!(reported_refusals(&mut agent).await.is_empty());
}

/// #967: the node's deploy retries back off to five minutes. A refusal that
/// lapsed after a minute was missing from most reports in between, and a
/// leader pass in that gap kept the replica where it couldn't start.
#[tokio::test]
async fn capacity_refusal_stays_reported_while_the_deploy_backs_off() {
    let (mut agent, _grill, _job) = agent_with_a_full_budget().await;
    drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;
    assert_eq!(reported_refusals(&mut agent).await, web_refused(&[0]));

    tokio::time::pause();
    tokio::time::advance(
        crate::cluster::deploy_backoff::MAX_DEPLOY_BACKOFF + std::time::Duration::from_secs(60),
    )
    .await;
    tokio::time::resume();

    assert_eq!(reported_refusals(&mut agent).await, web_refused(&[0]));
}

/// #967: once the leader moves the app off this node, the node retires it,
/// and the refusal goes with it. It was about a placement that no longer
/// exists, and would otherwise move the app off this node again later.
#[tokio::test]
async fn retiring_a_refused_app_withdraws_its_capacity_refusal() {
    let (mut agent, _grill, _job) = agent_with_a_full_budget().await;
    drain_deploy(&mut agent, budgeted_web("web:v1", 1)).await;
    assert_eq!(reported_refusals(&mut agent).await, web_refused(&[0]));

    let (response, _answer) = oneshot::channel();
    agent
        .request_app_stop(
            "web".into(),
            "default".into(),
            StopPurpose::Retire,
            response,
        )
        .await;

    assert!(reported_refusals(&mut agent).await.is_empty());
}

#[tokio::test]
async fn late_discovery_subscribers_receive_the_latest_service_snapshot() {
    let (mut agent, _commands, _shutdown) = test_agent();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let view = agent.service_map_watch();
    let snapshot = view.borrow();
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let entry = snapshot
        .resolve(&service)
        .expect("late subscriber lost the completed deployment");
    assert_eq!(entry.backends.len(), 1);
    assert_eq!(entry.backends[0].instance_id, "default__web-0");
    assert!(entry.backends[0].healthy);
}

#[tokio::test]
async fn fresh_discovery_refuses_adoption_without_original_inventory() {
    let (mut original, _, _, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    original.set_records_dir(records.path().to_owned());
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut original, basic_config()).await);
    let (mut replacement, _, _, recovered) = test_agent_with_grill();
    replacement.set_records_dir(records.path().to_owned());
    replacement
        .enable_fresh_discovery_ownership(&records.path().join("discovery"))
        .await
        .unwrap();
    let result = replacement.adopt_recorded_instances().await;
    assert!(
        matches!(result, Err(BunError::AdoptionState(_))),
        "missing discovery recovery was accepted: {result:?}"
    );
    assert!(
        !recovered
            .calls()
            .iter()
            .any(|(operation, _)| operation == "adopt" || operation == "kill"),
        "runtime recovery ran before original discovery reconciliation"
    );
    assert!(crate::grill::records::record_path(records.path(), "default__web-0").exists());
}

#[tokio::test]
async fn fresh_discovery_enablement_refuses_existing_consumer_obligations() {
    let (mut agent, _, _) = test_agent();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    let journal = crate::bun::discovery_owners::DiscoveryJournal::open_async(&path)
        .await
        .unwrap();
    let inventory = serde_json::from_value(serde_json::json!({
        "services": [], "references": [], "consumer": {
            "identity": {"node_id": "reader", "cluster_identity": vec![42_u8; 32]},
            "publications": []
        }
    }))
    .unwrap();
    drop(journal.persist(inventory).await.unwrap());
    assert!(agent.enable_fresh_discovery_ownership(&path).await.is_err());
    assert!(matches!(
        agent.discovery_ownership,
        discovery_ownership::DiscoveryOwnership::Uncertain
    ));
}

#[tokio::test]
async fn producer_agent_retains_process_port_and_owner_without_remote_confirmation() {
    for has_inventory in [true, false] {
        let (mut agent, _, _, grill) = test_agent_with_grill();
        grill.set_pid(std::process::id());
        let root = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(root.path().join("volumes"));
        agent.set_records_dir(root.path().join("records"));
        agent
            .enable_fresh_discovery_ownership(&root.path().join("discovery"))
            .await
            .unwrap();
        expect_complete(&drain_deploy(&mut agent, basic_config()).await);
        let id = InstanceId("default__web-0".into());
        let original = agent.supervisor.get_instance(&id).unwrap();
        let original_port = original.host_port;
        let original_spec = original.oci_spec.clone().unwrap();
        if has_inventory {
            grill
                .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
                    instance_id: id.clone(),
                    generation: crate::grill::RuntimeGeneration::process("original"),
                    spec: original_spec,
                    network_reference: None,
                }])
                .await;
        }
        let (mut clustered, _, _) = test_cluster_fault_agent().await;
        agent.cluster = clustered.cluster.take();
        agent.kill_and_wait_for_exit(&id).await.unwrap();
        assert!(
            agent.finish_retire_bookkeeping(&id).await.is_err(),
            "unconfirmed producer released its host port"
        );
        assert_eq!(
            agent.supervisor.get_instance(&id).unwrap().host_port,
            original_port
        );
        assert!(crate::grill::records::record_path(&root.path().join("records"), &id.0).exists());
    }
}

/// Z6.7: with a node stopped, the old instance's release waited for that
/// node's receipt. The rollout failed, the orchestrator retried it, and
/// every retry took the retained replacements for "existing" instances
/// and stopped a healthy one. A rollout now finishes and leaves the
/// release to the agent loop.
#[tokio::test]
async fn a_rollout_finishes_while_the_old_instance_waits_for_remote_release() {
    let grill = MockGrill::new();
    grill.set_pid(std::process::id());
    let allocator = PortAllocator::new(30000, 30010);
    let (_, receiver) = mpsc::channel(8);
    let mut agent = BunAgent::new(
        grill.clone(),
        allocator.clone(),
        receiver,
        CancellationToken::new(),
    );
    let root = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(root.path().join("volumes"));
    agent.set_records_dir(root.path().join("records"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let old = InstanceId("default__web-0".into());
    let original = agent.supervisor.get_instance(&old).unwrap();
    let old_port = original.host_port.unwrap();
    let execution = crate::grill::RuntimeExecution {
        instance_id: old.clone(),
        generation: crate::grill::RuntimeGeneration::process("original"),
    };
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: old.clone(),
            generation: execution.generation.clone(),
            spec: original.oci_spec.clone().unwrap(),
            network_reference: None,
        }])
        .await;
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();
    // A stopped node never sends its receipt: the leader answers 202.
    let (client, pending) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::ACCEPTED, String::new())
            .await;
    agent.set_producer_release_client(client);

    let replacement =
        Config::parse(&listening("[app.web]\nimage = 'web:v2'\nport = 8080\n")).unwrap();
    expect_complete(&drain_deploy(&mut agent, replacement).await);

    assert!(agent.deferred_retirements.contains(&old));
    assert_eq!(
        agent.supervisor.get_instance(&old).unwrap().state,
        ContainerState::Stopped
    );
    assert!(allocator.is_allocated(old_port).await, "released too early");
    let (reply, existing) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::ListExistingOwned {
            app_name: "web".into(),
            namespace: "default".into(),
            reply,
        })
        .await;
    let existing = existing.await.unwrap();
    assert!(
        !existing.contains(&old),
        "a later rollout must not retire the old instance again"
    );
    assert_eq!(existing.len(), 1, "{existing:?}");

    // Still pending: the agent loop keeps waiting, nothing else happens.
    agent.drive_deferred_retirements().await;
    assert!(agent.deferred_retirements.contains(&old));
    pending.abort();
    let _ = pending.await;

    // The leader confirms; the next tick releases the address.
    let confirmation = serde_json::json!({"node_id": "test", "execution": execution}).to_string();
    let (client, confirmed) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::OK, confirmation).await;
    agent.set_producer_release_client(client);
    agent.drive_deferred_retirements().await;
    assert!(agent.deferred_retirements.is_empty());
    assert!(agent.supervisor.get_instance(&old).is_none());
    assert!(!allocator.is_allocated(old_port).await);
    confirmed.abort();
    let _ = confirmed.await;
}

/// The states the node's next report would give every instance, by host port.
async fn reported_states(
    agent: &mut TestAgent,
) -> std::collections::BTreeMap<Option<u16>, ContainerState> {
    let (tx, rx) = oneshot::channel();
    agent
        .handle_snapshot_request(CollectSnapshotRequest { response: tx })
        .await;
    rx.await
        .unwrap()
        .instances
        .into_iter()
        .map(|instance| (instance.port, instance.container_state))
        .collect()
}

/// #1353: the leader builds the service catalogue from node reports, and a
/// report counts an instance healthy only when it's Running. A rolling
/// replacement stayed Starting until the rollout finalised, after the old
/// instance had drained and stopped, so for that whole stretch the report
/// had no healthy instance and every other node's connect hook refused the
/// service. Once its health wait passed and its backend is published, the
/// replacement serves traffic, and the report has to say so before the old
/// instance's withdrawal goes out.
#[tokio::test]
async fn a_published_rolling_replacement_reports_running_before_the_old_instance_retires() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let old = InstanceId("default__web-0".into());
    let old_port = agent.supervisor.get_instance(&old).unwrap().host_port;

    // What the deploy worker asks the loop for, step by step, up to the
    // moment it starts retiring the old instance.
    let spec = Config::parse(&listening("[app.web]\nimage = 'myapp:v2'\nport = 8080\n"))
        .unwrap()
        .app
        .remove("web")
        .unwrap();
    let new = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    let new_port = agent
        .reserve_rolling_instance(&new, "web", "default", &spec)
        .await
        .unwrap();
    agent
        .prepare_rolling_instance(&new, "web", "default", &spec, new_port)
        .await
        .unwrap();
    agent
        .transition_deploy_state(&new, ContainerState::Starting)
        .await
        .unwrap();
    assert_eq!(
        reported_states(&mut agent).await,
        std::collections::BTreeMap::from([
            (old_port, ContainerState::Running),
            (new_port, ContainerState::Starting),
        ]),
        "an unpublished replacement isn't serving yet"
    );

    agent
        .publish_new_backend("web", "default", &new, new_port, None, true)
        .await
        .unwrap();
    agent.begin_instance_retirement(&old).await.unwrap();
    assert_eq!(
        reported_states(&mut agent).await,
        std::collections::BTreeMap::from([
            (old_port, ContainerState::Stopping),
            (new_port, ContainerState::Running),
        ]),
        "the report must name a healthy instance while the old one drains"
    );
}

/// #1355: a retiring instance's drain waited only for this node's ingress
/// connections. Other nodes connect to its backend directly, and they only
/// drop it once their next view arrives, so a server that exits on SIGTERM
/// could stop while they still routed to it, and their callers got
/// `ECONNREFUSED`. The leader's producer release answers exactly "every
/// node has dropped this backend", but it was asked only after the stop.
/// Now the old instance keeps running until the leader confirms (or the
/// patience runs out), and only then gets its stop signal.
#[tokio::test]
async fn a_rolling_retirement_stops_the_old_instance_only_after_other_nodes_drop_it() {
    let grill = MockGrill::new();
    grill.set_pid(std::process::id());
    let allocator = PortAllocator::new(30000, 30010);
    let (_, receiver) = mpsc::channel(8);
    let mut agent = BunAgent::new(
        grill.clone(),
        allocator.clone(),
        receiver,
        CancellationToken::new(),
    );
    let root = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(root.path().join("volumes"));
    agent.set_records_dir(root.path().join("records"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let old = InstanceId("default__web-0".into());
    let original = agent.supervisor.get_instance(&old).unwrap();
    let execution = crate::grill::RuntimeExecution {
        instance_id: old.clone(),
        generation: crate::grill::RuntimeGeneration::process("original"),
    };
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: old.clone(),
            generation: execution.generation.clone(),
            spec: original.oci_spec.clone().unwrap(),
            network_reference: None,
        }])
        .await;
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();

    // The leader waits for one other node's receipt (202), then confirms.
    // Each request notes whether the old instance had already been told to
    // stop when it arrived.
    let confirmation = serde_json::json!({"node_id": "test", "execution": execution}).to_string();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let (client, leader) = crate::cluster::producer::test_scripted_fixture({
        let requests = requests.clone();
        let grill = grill.clone();
        let old = old.clone();
        move || {
            let stopped = grill
                .calls()
                .iter()
                .any(|(operation, id)| operation == "stop" && *id == old);
            let mut requests = requests.lock().unwrap();
            requests.push(stopped);
            if requests.len() < 2 {
                (axum::http::StatusCode::ACCEPTED, String::new())
            } else {
                (axum::http::StatusCode::OK, confirmation.clone())
            }
        }
    })
    .await;
    agent.set_producer_release_client(client);

    let replacement =
        Config::parse(&listening("[app.web]\nimage = 'web:v2'\nport = 8080\n")).unwrap();
    expect_complete(&drain_deploy(&mut agent, replacement).await);

    let requests = requests.lock().unwrap().clone();
    assert!(
        requests.len() >= 2 && !requests[0] && !requests[1],
        "the old instance must keep serving until the leader confirms every \
         node has dropped it; stopped at each release request: {requests:?}"
    );
    assert!(
        grill
            .calls()
            .iter()
            .any(|(operation, id)| operation == "stop" && *id == old),
        "the old instance was never stopped"
    );
    assert!(agent.supervisor.get_instance(&old).is_none());
    leader.abort();
    let _ = leader.await;
}

/// A clustered agent with `web` deployed under discovery ownership, and the
/// leader it asks for producer releases.
struct ScriptedLeader {
    agent: BunAgent<MockGrill>,
    grill: MockGrill,
    /// `web`'s instance.
    id: InstanceId,
    /// For each release request the leader got, whether `id` had already
    /// been told to stop.
    requests: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
    leader: tokio::task::JoinHandle<()>,
    _root: tempfile::TempDir,
}

/// Build a [`ScriptedLeader`] whose leader answers the Nth release request
/// with `statuses[N]`, and confirms once they run out.
async fn clustered_web_with_scripted_leader(
    statuses: Vec<axum::http::StatusCode>,
) -> ScriptedLeader {
    let grill = MockGrill::new();
    grill.set_pid(std::process::id());
    let (_, receiver) = mpsc::channel(8);
    let mut agent = BunAgent::new(
        grill.clone(),
        PortAllocator::new(30000, 30010),
        receiver,
        CancellationToken::new(),
    );
    let root = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(root.path().join("volumes"));
    agent.set_records_dir(root.path().join("records"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let original = agent.supervisor.get_instance(&id).unwrap();
    let execution = crate::grill::RuntimeExecution {
        instance_id: id.clone(),
        generation: crate::grill::RuntimeGeneration::process("original"),
    };
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: id.clone(),
            generation: execution.generation.clone(),
            spec: original.oci_spec.clone().unwrap(),
            network_reference: None,
        }])
        .await;
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();
    let confirmation = serde_json::json!({"node_id": "test", "execution": execution}).to_string();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
    let (client, leader) = crate::cluster::producer::test_scripted_fixture({
        let requests = requests.clone();
        let grill = grill.clone();
        let id = id.clone();
        move || {
            let stopped = grill
                .calls()
                .iter()
                .any(|(operation, called)| operation == "stop" && *called == id);
            let mut requests = requests.lock().unwrap();
            requests.push(stopped);
            let status = statuses
                .get(requests.len() - 1)
                .copied()
                .unwrap_or(axum::http::StatusCode::OK);
            if status == axum::http::StatusCode::OK {
                (status, confirmation.clone())
            } else {
                (status, String::new())
            }
        }
    })
    .await;
    agent.set_producer_release_client(client);
    ScriptedLeader {
        agent,
        grill,
        id,
        requests,
        leader,
        _root: root,
    }
}

/// Run the agent loop's share of a pending stop, as `run` would: answer the
/// exit wait's deploy ops and record each finished wait, until the stop
/// answers. A hang guard, not a verdict.
async fn drive_pending_stop(
    agent: &mut BunAgent<MockGrill>,
    mut stopped: oneshot::Receiver<Result<(), BunError>>,
) -> Result<(), BunError> {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            tokio::select! {
                answer = &mut stopped => return answer.unwrap(),
                Some(op) = agent.deploy_ops_rx.recv() => agent.handle_deploy_op(op).await,
                Some(outcome) = agent.stop_waits.join_next_with_id() => {
                    agent.complete_app_stop(outcome).await;
                }
            }
        }
    })
    .await
    .expect("the stop never answered")
}

/// #3221: an app leaving this node (a node drain moved its replica, or the
/// leader placed it elsewhere) was retired by stopping its instance at
/// once. Other nodes connect to its backend directly and still routed to
/// it: a WebSocket they spliced to it ended in a bare EOF, not Close 1001,
/// and their next request got a 502. A rolling retirement already waits for
/// the leader to confirm every node has dropped the backend (#1355); a
/// retirement now does too, before the stop signal.
#[tokio::test]
async fn an_app_leaving_this_node_stops_only_after_other_nodes_drop_it() {
    let ScriptedLeader {
        mut agent,
        grill,
        id,
        requests,
        leader,
        _root,
    } = clustered_web_with_scripted_leader(vec![axum::http::StatusCode::ACCEPTED]).await;

    let (response, stopped) = oneshot::channel();
    agent
        .request_app_stop(
            "web".into(),
            "default".into(),
            StopPurpose::Retire,
            response,
        )
        .await;
    // What the retirement's bookkeeping says after the stop is another
    // test's subject; this fixture has no consumer ownership to release.
    let _ = drive_pending_stop(&mut agent, stopped).await;

    let requests = requests.lock().unwrap().clone();
    assert!(
        requests.len() >= 2 && !requests[0] && !requests[1],
        "the instance must keep serving until the leader confirms every node \
         has dropped it; stopped at each release request: {requests:?}"
    );
    assert!(
        grill
            .calls()
            .iter()
            .any(|(operation, called)| operation == "stop" && *called == id),
        "the instance was never stopped"
    );
    leader.abort();
    let _ = leader.await;
}

/// #3221: the wait for other nodes is best effort. A leader that never
/// confirms holds a retirement up for the patience, then the stop goes
/// ahead, as a rolling retirement's does.
#[tokio::test]
async fn an_app_leaving_this_node_stops_after_the_patience_if_a_node_never_confirms() {
    let ScriptedLeader {
        mut agent,
        grill,
        id,
        requests,
        leader,
        _root,
    } = clustered_web_with_scripted_leader(vec![axum::http::StatusCode::ACCEPTED; 1000]).await;

    let (response, stopped) = oneshot::channel();
    agent
        .request_app_stop("web".into(), "default".into(), StopPurpose::Stop, response)
        .await;
    let started = tokio::time::Instant::now();
    let deadline = started + std::time::Duration::from_secs(30);
    while !grill
        .calls()
        .iter()
        .any(|(operation, called)| operation == "stop" && *called == id)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the stop never went ahead"
        );
        tokio::select! {
            Some(op) = agent.deploy_ops_rx.recv() => agent.handle_deploy_op(op).await,
            () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
    }
    let waited = started.elapsed();
    assert!(
        waited + super::deploy_ops::REMOTE_WITHDRAWAL_RETRY
            >= super::deploy_ops::PRODUCER_RELEASE_PATIENCE,
        "stopped before the patience ran out: {waited:?}"
    );
    assert!(
        requests.lock().unwrap().first() == Some(&false),
        "the leader was never asked before the stop"
    );
    drop(stopped);
    leader.abort();
    let _ = leader.await;
}

/// The egress fence's stop must not wait on other nodes: the app lost its
/// enforcement, so it stops at once (#3221 left this path alone).
#[tokio::test]
async fn an_unattended_stop_does_not_wait_for_other_nodes() {
    let ScriptedLeader {
        mut agent,
        grill,
        id,
        requests,
        leader,
        _root,
    } = clustered_web_with_scripted_leader(vec![axum::http::StatusCode::ACCEPTED; 1000]).await;

    agent.stop_app_unattended("web", "default").await.unwrap();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        agent.stop_waits.join_next_with_id(),
    )
    .await
    .expect("the fence's stop waited on the leader")
    .unwrap();
    agent.complete_app_stop(outcome).await;

    assert!(
        grill
            .calls()
            .iter()
            .any(|(operation, called)| operation == "stop" && *called == id),
        "the instance was never stopped"
    );
    assert!(
        requests.lock().unwrap().first() != Some(&false),
        "the fence asked the leader before its stop"
    );
    leader.abort();
    let _ = leader.await;
}

#[tokio::test]
async fn slow_producer_release_does_not_stall_the_agent_loop() {
    let grill = MockGrill::new();
    grill.set_pid(std::process::id());
    let allocator = PortAllocator::new(30000, 30001);
    let (_, receiver) = mpsc::channel(8);
    let mut agent = BunAgent::new(
        grill.clone(),
        allocator.clone(),
        receiver,
        CancellationToken::new(),
    );
    let root = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(root.path().join("volumes"));
    agent.set_records_dir(root.path().join("records"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = reference.instance_id.clone();
    let original = agent.supervisor.get_instance(&id).unwrap();
    let host_port = original.host_port.unwrap();
    let execution = crate::grill::RuntimeExecution {
        instance_id: id.clone(),
        generation: crate::grill::RuntimeGeneration::runc(reference.generation.as_str()),
    };
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: id.clone(),
            generation: execution.generation.clone(),
            spec: original.oci_spec.clone().unwrap(),
            network_reference: Some(crate::grill::runc_intent::NetworkReferenceState::Held(
                reference.clone(),
            )),
        }])
        .await;
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();
    agent.kill_and_wait_for_exit(&id).await.unwrap();
    let confirmation = serde_json::json!({"node_id": "test", "execution": execution}).to_string();
    // An overloaded or partitioned leader answers slowly: here, not until
    // the test opens the gate, so "waited for the leader" is a hang, not a
    // matter of how long a loaded host takes (#2801).
    let (gate, gated) = tokio::sync::watch::channel(false);
    let (client, task) = crate::cluster::producer::test_gated_fixture(
        axum::http::StatusCode::OK,
        confirmation,
        gated,
    )
    .await;
    agent.set_producer_release_client(client);
    // The client gives up on the leader after 10 s, and the agent after its
    // 1 s producer-release wait: "pending" in well under 10 s is the agent
    // giving up first.
    let started = std::time::Instant::now();
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        agent.finish_retire_bookkeeping(&id),
    )
    .await
    .expect("one retirement held the agent loop until the leader answered");
    assert!(
        matches!(first, Err(BunError::ProducerReleasePending { .. })),
        "the first retirement must stop waiting and leave the request pending: {first:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "one retirement held the agent loop for {:?}",
        started.elapsed()
    );
    // A retry only collects a finished answer. One that waited again would
    // wait the whole producer-release wait (1 s), however fast the host.
    let retry = std::time::Instant::now();
    let retried = agent.finish_retire_bookkeeping(&id).await;
    assert!(
        matches!(retried, Err(BunError::ProducerReleasePending { .. })),
        "{retried:?}"
    );
    assert!(
        retry.elapsed() < std::time::Duration::from_secs(1),
        "a retry waited for the leader again: {:?}",
        retry.elapsed()
    );
    assert!(allocator.is_allocated(host_port).await);
    gate.send_replace(true);
    // The confirmation that arrives in the background completes retirement.
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while agent.finish_retire_bookkeeping(&id).await.is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the leader's confirmation never completed the retirement");
    assert!(!allocator.is_allocated(host_port).await);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn producer_agent_releases_process_ports_and_exact_runc_addresses_only_after_confirmation() {
    for runc in [false, true] {
        let grill = MockGrill::new();
        grill.set_pid(std::process::id());
        let allocator = PortAllocator::new(30000, 30001);
        let (_, receiver) = mpsc::channel(8);
        let mut agent = BunAgent::new(
            grill.clone(),
            allocator.clone(),
            receiver,
            CancellationToken::new(),
        );
        let root = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(root.path().join("volumes"));
        agent.set_records_dir(root.path().join("records"));
        agent
            .enable_fresh_discovery_ownership(&root.path().join("discovery"))
            .await
            .unwrap();
        let reference = original_test_network_reference();
        if runc {
            grill.set_network_reference(reference.clone()).await;
        }
        expect_complete(&drain_deploy(&mut agent, basic_config()).await);
        let id = reference.instance_id.clone();
        let original = agent.supervisor.get_instance(&id).unwrap();
        let host_port = original.host_port.unwrap();
        let execution = crate::grill::RuntimeExecution {
            instance_id: id.clone(),
            generation: if runc {
                crate::grill::RuntimeGeneration::runc(reference.generation.as_str())
            } else {
                crate::grill::RuntimeGeneration::process("original")
            },
        };
        grill
            .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
                instance_id: id.clone(),
                generation: execution.generation.clone(),
                spec: original.oci_spec.clone().unwrap(),
                network_reference: runc.then(|| {
                    crate::grill::runc_intent::NetworkReferenceState::Held(reference.clone())
                }),
            }])
            .await;
        let (mut clustered, _, _) = test_cluster_fault_agent().await;
        agent.cluster = clustered.cluster.take();
        agent.kill_and_wait_for_exit(&id).await.unwrap();
        let (client, task) =
            crate::cluster::producer::test_fixture(axum::http::StatusCode::ACCEPTED, String::new())
                .await;
        agent.set_producer_release_client(client);
        assert!(agent.finish_retire_bookkeeping(&id).await.is_err());
        assert!(allocator.is_allocated(host_port).await);
        assert!(agent.supervisor.get_instance(&id).is_some());
        assert!(
            !grill
                .calls()
                .iter()
                .any(|(operation, _)| operation == "release_network_reference")
        );
        task.abort();
        let _ = task.await;
        let confirmation =
            serde_json::json!({"node_id": "test", "execution": execution}).to_string();
        let (client, delayed_task) = crate::cluster::producer::test_delayed_fixture(
            axum::http::StatusCode::OK,
            confirmation.clone(),
            std::time::Duration::from_secs(1),
        )
        .await;
        agent.set_producer_release_client(client);
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                agent.finish_retire_bookkeeping(&id)
            )
            .await
            .is_err()
        );
        assert!(allocator.is_allocated(host_port).await);
        assert!(agent.supervisor.get_instance(&id).is_some());
        assert!(
            !grill
                .calls()
                .iter()
                .any(|(operation, _)| operation == "release_network_reference")
        );
        delayed_task.abort();
        let _ = delayed_task.await;
        let (client, task) =
            crate::cluster::producer::test_fixture(axum::http::StatusCode::OK, confirmation).await;
        agent.set_producer_release_client(client);
        agent.finish_retire_bookkeeping(&id).await.unwrap();
        assert!(!allocator.is_allocated(host_port).await);
        assert!(agent.supervisor.get_instance(&id).is_none());
        assert!(!crate::grill::records::record_path(&root.path().join("records"), &id.0).exists());
        assert_eq!(
            grill
                .calls()
                .iter()
                .any(|(operation, _)| operation == "release_network_reference"),
            runc
        );
        task.abort();
        let _ = task.await;
    }
}

/// A deploy worker on `agent`'s budget whose ops arrive on the returned
/// receiver, for a test to answer by hand.
fn worker_with_hand_driven_ops(
    agent: &TestAgent,
    grill: MockGrill,
    operation: Option<crate::bun::deploy_operations::DeployOperationHandle>,
) -> (DeployWorker<MockGrill>, mpsc::Receiver<DeployOp>) {
    let (ops_tx, ops_rx) = mpsc::channel(64);
    let worker = DeployWorker {
        grill,
        ops: DeployOps { tx: ops_tx },
        drains: agent.drains.clone(),
        operation,
        stop_confirmation_timeout: agent.stop_confirmation_timeout,
        init_wait: agent.init_wait,
        egress: agent.egress_resolver(),
        secrets: agent.secret_providers.clone(),
        budget: agent.execution_budget(),
        perimeter: agent.published_ports.clone(),
    };
    (worker, ops_rx)
}

fn capacity_refusal(kind: crate::bun::execution_budget::CapacityRefusalKind) -> BunError {
    BunError::Capacity {
        requested: crate::meat::Resources::new(500, 64 << 20, 0),
        available: crate::meat::Resources::default(),
        kind,
    }
}

/// #2699: a replacement waits only while its refusal is yielding. Once the
/// claim lapses unmet the node refuses it in full, and the rollout gives up
/// with a reason that says job work didn't make room in time, after one
/// progress line saying it was waiting.
#[tokio::test(start_paused = true)]
async fn a_replacement_job_work_never_makes_room_for_gives_up_with_the_reason() {
    use crate::bun::execution_budget::CapacityRefusalKind;
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let (worker, mut ops_rx) = worker_with_hand_driven_ops(&agent, grill, None);
    let spec = budgeted_web("web:v2", 1).app.remove("web").unwrap();
    let id = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    let (events_tx, mut events_rx) = mpsc::channel(16);
    let mut answers = [
        CapacityRefusalKind::Yielding,
        CapacityRefusalKind::Yielding,
        CapacityRefusalKind::Full,
    ]
    .into_iter();
    let started = tokio::time::Instant::now();
    let reserve = worker.reserve_replacement(&id, "web", "default", &spec, &events_tx);
    tokio::pin!(reserve);
    let mut asked = 0;
    let result = loop {
        tokio::select! {
            result = &mut reserve => break result,
            Some(op) = ops_rx.recv() => match op {
                DeployOp::ReserveRollingInstance { reply, .. } => {
                    asked += 1;
                    let _ = reply.send(Err(capacity_refusal(answers.next().unwrap())));
                }
                other => panic!("unexpected op {}", other.name()),
            },
        }
    };

    let message = result.unwrap_err();
    assert!(
        message.ends_with("job work on this node did not give back the room within 60s"),
        "{message}"
    );
    assert_eq!(asked, 3);
    assert!(started.elapsed() >= super::deploy_worker::YIELDING_ROOM_RETRY * 2);
    let mut progress = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        progress.push(event);
    }
    assert!(
        matches!(progress.as_slice(), [ApplyEvent::Progress { message }] if message.contains("waiting for job work")),
        "{progress:?}"
    );
}

/// #2699: a deploy cancelled while its replacement waits for job work stops
/// waiting and drops the claim, so job work isn't held back for a rollout
/// that is no longer coming, and the app's next rollout isn't refused on a
/// lapsed claim's cooldown.
#[tokio::test]
async fn a_cancelled_rollout_stops_waiting_for_job_work_and_drops_its_claim() {
    use crate::bun::execution_budget::CapacityRefusalKind;
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1000, 1 << 30, 0));
    let _attempt = budget
        .acquire(
            crate::meat::Resources::new(1000, 1 << 29, 0),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let web = crate::meat::AppId::new("web", "default");
    let request = crate::meat::Resources::new(500, 64 << 20, 0);
    assert_eq!(
        budget.claim_for_app(&web, request),
        CapacityRefusalKind::Yielding
    );
    let config = budgeted_web("web:v2", 1);
    let tracker = crate::bun::deploy_operations::DeployOperationTracker::default();
    let operation = tracker.start(&config).await.unwrap();
    tracker.request_cancellation(operation.id()).await.unwrap();
    let (worker, mut ops_rx) = worker_with_hand_driven_ops(&agent, grill, Some(operation));
    let spec = config.app.get("web").unwrap().clone();
    let id = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    let (events_tx, _events_rx) = mpsc::channel(16);
    let reserve = worker.reserve_replacement(&id, "web", "default", &spec, &events_tx);
    tokio::pin!(reserve);
    let result = loop {
        tokio::select! {
            result = &mut reserve => break result,
            Some(op) = ops_rx.recv() => match op {
                DeployOp::ReserveRollingInstance { reply, .. } => {
                    let _ = reply.send(Err(capacity_refusal(CapacityRefusalKind::Yielding)));
                }
                other => panic!("unexpected op {}", other.name()),
            },
        }
    };

    assert!(result.unwrap_err().contains("cancellation"));
    assert_eq!(budget.claim_of(&web), None);
    assert_eq!(
        budget.claim_for_app(&web, request),
        CapacityRefusalKind::Yielding,
        "a withdrawn claim leaves no cooldown behind"
    );
}

fn pending_release() -> BunError {
    BunError::ProducerReleasePending {
        instance_id: InstanceId("default__web-0".into()),
        reason: "other nodes have not yet confirmed the endpoint's withdrawal",
    }
}

/// Z6.7: a rolling deploy on a three-node laptop cluster failed every
/// retirement on the leader's first "pending" answer and started a new
/// generation of replacements, forever.
#[tokio::test(start_paused = true)]
async fn a_pending_producer_release_is_asked_again_until_confirmed() {
    let attempts = std::sync::atomic::AtomicU32::new(0);
    let outcome = retry_while_release_pending(
        std::time::Duration::from_secs(30),
        std::time::Duration::from_secs(1),
        || async {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 {
                Err(pending_release())
            } else {
                Ok(())
            }
        },
    )
    .await;
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
}

#[tokio::test(start_paused = true)]
async fn a_producer_release_still_pending_after_the_patience_fails_the_retirement() {
    let attempts = std::sync::atomic::AtomicU32::new(0);
    let started = tokio::time::Instant::now();
    let outcome = retry_while_release_pending(
        std::time::Duration::from_secs(30),
        std::time::Duration::from_secs(1),
        || async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(pending_release())
        },
    )
    .await;
    assert!(matches!(
        outcome,
        Err(BunError::ProducerReleasePending { .. })
    ));
    assert!(started.elapsed() <= std::time::Duration::from_secs(30));
    assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) >= 29);
}

/// #1355, #1442: the wait before an old instance's stop, for every node to
/// drop its backend, gives up at its 5 s patience when a node never
/// confirms, and the stop goes ahead.
#[tokio::test(start_paused = true)]
async fn the_wait_for_remote_withdrawal_gives_up_at_its_patience() {
    use super::deploy_ops::{PRODUCER_RELEASE_PATIENCE, REMOTE_WITHDRAWAL_RETRY};

    let (tx, mut rx) = mpsc::channel(4);
    let ops = DeployOps { tx };
    let id = InstanceId("default__web-0".into());
    let started = tokio::time::Instant::now();
    let mut asked = 0u32;
    // The loop's side answers "pending" for ever, as it does while a lost
    // node holds the withdrawal up. Driven in this task, not spawned, so
    // the paused clock only moves when both sides wait.
    let wait = ops.await_remote_withdrawal(&id);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            () = &mut wait => break,
            Some(op) = rx.recv() => {
                let DeployOp::AwaitRemoteWithdrawal { reply, .. } = op else {
                    panic!("unexpected op {}", op.name());
                };
                asked += 1;
                let _ = reply.send(Err(pending_release()));
            }
        }
    }
    let waited = started.elapsed();

    assert!(
        waited + REMOTE_WITHDRAWAL_RETRY >= PRODUCER_RELEASE_PATIENCE,
        "gave up before its patience: {waited:?}"
    );
    assert!(
        waited <= PRODUCER_RELEASE_PATIENCE,
        "waited past its patience: {waited:?}"
    );
    assert!(asked >= 9, "asked only {asked} times");
}

/// #1440: retiring a batch of old instances (a scale-down, the surplus a
/// rollout leaves, all of blue) overlaps their waits for other nodes to
/// drop them. With a node that never confirms, the batch costs one
/// patience, not one per instance.
#[tokio::test(start_paused = true)]
async fn a_batch_of_retirements_waits_out_the_patience_once() {
    use super::deploy_ops::PRODUCER_RELEASE_PATIENCE;

    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let (ops_tx, mut ops_rx) = mpsc::channel(64);
    let worker = DeployWorker {
        grill,
        ops: DeployOps { tx: ops_tx },
        drains: agent.drains.clone(),
        operation: None,
        stop_confirmation_timeout: agent.stop_confirmation_timeout,
        init_wait: agent.init_wait,
        egress: agent.egress_resolver(),
        secrets: agent.secret_providers.clone(),
        budget: agent.execution_budget(),
        perimeter: agent.published_ports.clone(),
    };
    let ids: Vec<InstanceId> = (0..6)
        .map(|n| InstanceId(format!("default__web-{n}")))
        .collect();
    let started = tokio::time::Instant::now();
    // The loop's side: every retirement begins, and every node but one
    // confirms nothing, for ever. Driven in this task, as above.
    let retire = worker.retire_old_instances(&ids, std::time::Duration::ZERO);
    tokio::pin!(retire);
    let outcomes = loop {
        tokio::select! {
            outcomes = &mut retire => break outcomes,
            Some(op) = ops_rx.recv() => match op {
                DeployOp::BeginRetire { reply, .. } => {
                    let _ = reply.send(Ok(super::retirement::BegunRetirement {
                        restart: None,
                        stop: None,
                        sidecars: Vec::new(),
                    }));
                }
                DeployOp::AwaitRemoteWithdrawal { reply, .. } => {
                    let _ = reply.send(Err(pending_release()));
                }
                other => panic!("unexpected op {}", other.name()),
            },
        }
    };
    let waited = started.elapsed();

    assert_eq!(outcomes.len(), ids.len());
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert!(
        waited < PRODUCER_RELEASE_PATIENCE * 2,
        "{} retirements waited {waited:?}, one patience each",
        ids.len()
    );
}

/// #1440: one retirement in a batch failing doesn't stop the others; each
/// instance gets its own outcome, in the order given.
#[tokio::test(start_paused = true)]
async fn a_failed_retirement_in_a_batch_leaves_the_others_retired() {
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let (ops_tx, mut ops_rx) = mpsc::channel(64);
    let ids: Vec<InstanceId> = (0..3)
        .map(|n| InstanceId(format!("default__web-{n}")))
        .collect();
    // The runtime can't say whether the middle one exited, so its stop is
    // unconfirmed.
    grill.set_instance_inspection_failure(&ids[1], true);
    let worker = DeployWorker {
        grill: grill.clone(),
        ops: DeployOps { tx: ops_tx },
        drains: agent.drains.clone(),
        operation: None,
        stop_confirmation_timeout: agent.stop_confirmation_timeout,
        init_wait: agent.init_wait,
        egress: agent.egress_resolver(),
        secrets: agent.secret_providers.clone(),
        budget: agent.execution_budget(),
        perimeter: agent.published_ports.clone(),
    };
    let retire = worker.retire_old_instances(&ids, std::time::Duration::ZERO);
    tokio::pin!(retire);
    let outcomes = loop {
        tokio::select! {
            outcomes = &mut retire => break outcomes,
            Some(op) = ops_rx.recv() => match op {
                DeployOp::BeginRetire { reply, .. } => {
                    let _ = reply.send(Ok(super::retirement::BegunRetirement {
                        restart: None,
                        stop: None,
                        sidecars: Vec::new(),
                    }));
                }
                DeployOp::AwaitRemoteWithdrawal { reply, .. } => {
                    let _ = reply.send(Ok(()));
                }
                other => panic!("unexpected op {}", other.name()),
            },
        }
    };

    let failed: Vec<bool> = outcomes.iter().map(Result::is_err).collect();
    assert_eq!(failed, vec![false, true, false], "{outcomes:?}");
    for id in [&ids[0], &ids[2]] {
        assert!(
            grill
                .calls()
                .iter()
                .any(|(call, called)| call == "stop" && called == id),
            "{} was never stopped",
            id.0
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_producer_release_is_not_retried() {
    let attempts = std::sync::atomic::AtomicU32::new(0);
    let outcome = retry_while_release_pending(
        std::time::Duration::from_secs(30),
        std::time::Duration::from_secs(1),
        || async {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(BunError::RetirementState {
                instance_id: InstanceId("default__web-0".into()),
                reason: "producer release is unconfirmed (409 Conflict)".into(),
            })
        },
    )
    .await;
    assert!(matches!(outcome, Err(BunError::RetirementState { .. })));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

fn original_test_network_reference() -> crate::grill::runc_intent::NetworkReference {
    serde_json::from_value(serde_json::json!({
            "instance_id": "default__web-0", "generation": "1234567890abcdef1234567890abcdef", "container_index": 7
        })).unwrap()
}

#[tokio::test]
async fn failed_release_permission_checkpoint_preserves_the_runtime_hold() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let checkpoint = path.join("discovery.json");
    std::fs::remove_file(&checkpoint).unwrap();
    std::fs::create_dir(&checkpoint).unwrap();
    assert!(agent.stop_app("web", "default").await.is_err());
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(operation, _)| operation == "release_network_reference")
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference)
    );
}

#[tokio::test]
async fn standalone_release_persists_permission_before_runtime_acknowledgement() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    grill.block_network_releases();
    let mut task = tokio::spawn(async move {
        let result = agent.stop_app("web", "default").await;
        (agent, result)
    });
    tokio::select! {
        result = &mut task => panic!("standalone retirement returned before authorised release: {:?}", result.unwrap().1),
        // Generous: the release is blocked, so the task can't finish first
        // however long fsyncs take on a loaded host (#2801).
        result = tokio::time::timeout(std::time::Duration::from_secs(30), grill.wait_for_network_release()) => result.unwrap(),
    }
    let checkpoint: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path.join("discovery.json")).unwrap()).unwrap();
    let inventory: crate::bun::discovery_owners::DiscoveryInventory =
        serde_json::from_value(checkpoint["inventory"].clone()).unwrap();
    assert_eq!(inventory.references[0].reference, reference);
    assert_eq!(
        inventory.references[0].phase,
        crate::bun::discovery_owners::ReferencePhase::ReleaseAuthorised
    );
    assert!(
        !inventory.services[0]
            .entry
            .backends
            .iter()
            .any(|backend| backend.instance_id == reference.instance_id.0)
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference.clone())
    );
    grill.resume_network_release();
    let (agent, result) = tokio::time::timeout(std::time::Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap();
    result.unwrap();
    drop(agent);
    let journal = crate::bun::discovery_owners::DiscoveryJournal::open(&path).unwrap();
    assert!(journal.inventory().references.is_empty());
    assert!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn clustered_discovery_requires_remote_proof_before_release_permission() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&directory.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: reference.instance_id.clone(),
            generation: crate::grill::RuntimeGeneration::runc(reference.generation.as_str()),
            spec: agent
                .supervisor
                .get_instance(&reference.instance_id)
                .unwrap()
                .oci_spec
                .clone()
                .unwrap(),
            network_reference: Some(crate::grill::runc_intent::NetworkReferenceState::Held(
                reference.clone(),
            )),
        }])
        .await;
    let (mut cluster_agent, _, _) = test_cluster_fault_agent().await;
    agent.cluster = cluster_agent.cluster.take();
    let result = agent.stop_app("web", "default").await;
    assert!(
        matches!(result, Err(BunError::RetirementState { ref reason, .. }) if reason.contains("producer release transport")),
        "held reference was not fenced by its durable owner: {result:?}"
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference)
    );
}

#[tokio::test]
async fn durable_discovery_captures_the_original_runtime_reference_before_launch() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    drop(agent);
    let journal = crate::bun::discovery_owners::DiscoveryJournal::open(&path).unwrap();
    let references = &journal.inventory().references;
    assert_eq!(
        references.len(),
        1,
        "runtime started without a durable original reference"
    );
    assert_eq!(references[0].reference, reference);
    assert_eq!(
        references[0].service,
        crate::onion::service_id::ServiceId::new("default", "web")
    );
    assert_eq!(
        references[0].phase,
        crate::bun::discovery_owners::ReferencePhase::Held
    );
}

#[tokio::test]
async fn failed_runtime_reference_checkpoint_prevents_start_and_retains_the_address() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    grill.block_creates();
    let task = tokio::spawn(async move {
        let events = drain_deploy(&mut agent, basic_config()).await;
        (agent, events)
    });
    // These bounds only stop a hang: nothing here is timed. The deploy
    // journals a fresh discovery checkpoint before it creates, and on a
    // loaded host that took more than the 2 s this once allowed (#1623).
    let patience = std::time::Duration::from_secs(30);
    tokio::time::timeout(patience, grill.wait_for_creates(1))
        .await
        .expect("the deploy never reached its create");
    let checkpoint = path.join("discovery.json");
    std::fs::remove_file(&checkpoint).unwrap();
    std::fs::create_dir(&checkpoint).unwrap();
    grill.release_creates(1);
    let (_agent, events) = tokio::time::timeout(patience, task)
        .await
        .expect("the deploy never finished")
        .unwrap();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ApplyEvent::Error { .. }))
    );
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(operation, _)| operation == "start"),
        "runtime started after original-reference persistence failed"
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference)
    );
}

#[tokio::test]
async fn durable_publication_records_the_exact_service_before_acknowledgement() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let expected = agent.service_map.resolve(&service).unwrap().clone();
    drop(agent);
    let journal = crate::bun::discovery_owners::DiscoveryJournal::open(&path).unwrap();
    let entries = &journal.inventory().services;
    assert_eq!(
        entries.len(),
        1,
        "acknowledged routing has no durable service owner"
    );
    assert_eq!(
        serde_json::to_value(&entries[0].entry).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(
        entries[0].phase,
        crate::bun::discovery_owners::ServicePhase::Owned
    );
}

async fn discovery_recovery_fixture() -> (
    BunAgent<MockGrill>,
    MockGrill,
    tempfile::TempDir,
    crate::grill::runc_intent::NetworkReference,
) {
    let (mut original, _, _, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    original.set_records_dir(root.path().join("records"));
    original.set_volumes_dir(root.path().join("volumes"));
    original
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_pid(std::process::id());
    grill.set_container_ip("10.0.2.5".parse().unwrap());
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut original, basic_config()).await);
    let spec = original
        .supervisor
        .get_instance(&reference.instance_id)
        .unwrap()
        .oci_spec
        .clone()
        .unwrap();
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            generation: crate::grill::RuntimeGeneration::runc(reference.generation.as_str()),
            instance_id: reference.instance_id.clone(),
            spec,
            network_reference: Some(crate::grill::runc_intent::NetworkReferenceState::Held(
                reference.clone(),
            )),
        }])
        .await;
    drop(original);
    let (_, receiver) = mpsc::channel(32);
    let mut recovered = BunAgent::new(
        grill.clone(),
        PortAllocator::new(30000, 31000),
        receiver,
        CancellationToken::new(),
    );
    recovered.set_records_dir(root.path().join("records"));
    recovered.set_volumes_dir(root.path().join("volumes"));
    (recovered, grill, root, reference)
}

#[tokio::test]
async fn discovery_recovery_gives_up_on_a_wedged_runtime_inventory() {
    let (mut agent, grill, root, _) = discovery_recovery_fixture().await;
    grill.set_inventory_delay(Some(std::time::Duration::from_secs(300)));
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        agent.recover_discovery_ownership(&root.path().join("discovery")),
    )
    .await
    .expect("discovery recovery hung on the runtime inventory");
    assert!(result.is_err(), "recovery proceeded without an inventory");
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}

#[tokio::test]
async fn discovery_recovery_reserves_original_vip_before_republishing_adopted_runtime() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let saved =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let original_vip = saved.inventory().services[0].entry.vip;
    drop(saved);
    grill.set_adopt_result(&reference.instance_id, true);
    agent
        .recover_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    assert_eq!(
        agent.service_map.resolve(&service).unwrap().vip,
        original_vip
    );
    assert!(
        agent
            .service_map
            .resolve(&service)
            .unwrap()
            .backends
            .is_empty()
    );
    assert!(
        agent
            .service_map_watch()
            .borrow()
            .resolve(&service)
            .is_none()
    );
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    // Adopted with its implicit TCP check (#634), it's routed again at its
    // first passing probe, not on its record's word.
    answer_probe(&mut agent, &reference.instance_id).await;
    let view = agent.service_map_watch();
    let map = view.borrow();
    let live = map.resolve(&service).unwrap();
    assert_eq!(live.vip, original_vip);
    assert_eq!(live.backends[0].node_ip.to_string(), "10.0.2.5");
    assert!(live.backends[0].healthy);
    drop(map);
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn discovery_recovery_does_not_publish_historical_health() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    let records = root.path().join("records");
    let mut record = crate::grill::records::load_records(&records)
        .unwrap()
        .remove(0);
    record.app_spec.as_mut().unwrap().health = config_with_health().app["web"].health.clone();
    crate::grill::records::write_record(&records, &record).unwrap();
    grill.set_adopt_result(&reference.instance_id, true);
    agent
        .recover_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    assert!(
        !agent
            .service_map_watch()
            .borrow()
            .resolve(&service)
            .unwrap()
            .backends[0]
            .healthy
    );
    assert_eq!(
        agent
            .supervisor
            .get_instance(&reference.instance_id)
            .unwrap()
            .state,
        ContainerState::HealthWait
    );
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn discovery_recovery_retires_unrecorded_original_runtime_and_allocation() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    crate::grill::records::remove_record(&root.path().join("records"), &reference.instance_id.0)
        .unwrap();
    agent
        .recover_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);
    assert!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap()
            .is_none()
    );
    drop(agent);
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    assert!(journal.inventory().references.is_empty());
    assert!(journal.inventory().services.is_empty());
}

#[tokio::test]
async fn discovery_recovery_replays_original_permission_without_a_new_launch() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    grill.set_state(&reference.instance_id, ContainerState::Stopped);
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let mut inventory = journal.inventory().clone();
    inventory.references[0].phase = crate::bun::discovery_owners::ReferencePhase::ReleaseAuthorised;
    inventory.services[0].entry.backends.clear();
    drop(journal.persist(inventory).await.unwrap());
    let before = grill.calls().len();
    agent
        .recover_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);
    assert!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !grill.calls()[before..]
            .iter()
            .any(|(op, _)| op == "create" || op == "start")
    );
}

#[tokio::test]
async fn clustered_recovery_replays_durable_release_without_contacting_leader() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    grill.set_state(&reference.instance_id, ContainerState::Stopped);
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let mut inventory = journal.inventory().clone();
    inventory.references[0].phase = crate::bun::discovery_owners::ReferencePhase::ReleaseAuthorised;
    inventory.services[0].entry.backends.clear();
    let identity = crate::bun::consumer_owners::ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    inventory.consumer = Some(crate::bun::consumer_owners::ConsumerOwnership {
        identity: identity.clone(),
        publications: vec![],
        phase: crate::bun::consumer_owners::ConsumerPhase::Withdrawn,
        receipts: Default::default(),
    });
    drop(journal.persist(inventory).await.unwrap());
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();
    agent
        .recover_consumer_ownership(&root.path().join("discovery"), identity)
        .await
        .unwrap();
    agent.replay_discovery_releases().await.unwrap();
    assert!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(agent.network_references.is_empty());
}

#[tokio::test]
async fn discovery_recovery_refuses_changed_runtime_before_adoption_or_cleanup() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    let mut launches = grill.launch_inventory().await.unwrap().unwrap();
    let mut changed = reference.clone();
    changed.container_index += 1;
    launches[0].network_reference = Some(crate::grill::runc_intent::NetworkReferenceState::Held(
        changed,
    ));
    grill.set_launch_inventory(launches).await;
    let before = grill.calls().len();
    assert!(
        agent
            .recover_discovery_ownership(&root.path().join("discovery"))
            .await
            .is_err()
    );
    assert!(agent.adopt_recorded_instances().await.is_err());
    assert_eq!(grill.calls().len(), before);
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference)
    );
    assert!(agent.service_map_watch().borrow().resolve_all().is_empty());
}

#[tokio::test]
async fn confirmed_stop_forgets_durable_service_allocation() {
    let (mut agent, _, _) = test_agent();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    agent.stop_app("web", "default").await.unwrap();
    drop(agent);
    let journal = crate::bun::discovery_owners::DiscoveryJournal::open(&path).unwrap();
    assert!(
        journal.inventory().services.is_empty(),
        "confirmed stop retained its allocation"
    );
}

#[tokio::test]
async fn failed_service_retirement_checkpoint_keeps_the_allocated_vip() {
    let (mut agent, _, _) = test_agent();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let original = agent.service_map.resolve(&service).unwrap().vip;
    let checkpoint = path.join("discovery.json");
    std::fs::remove_file(&checkpoint).unwrap();
    std::fs::create_dir(&checkpoint).unwrap();
    assert!(
        agent.stop_app("web", "default").await.is_err(),
        "stop acknowledged failed service retirement"
    );
    assert_eq!(agent.service_map.resolve(&service).unwrap().vip, original);
}

#[tokio::test]
async fn clustered_service_retirement_requires_remote_proof_without_runtime_references() {
    let (mut agent, _, _) = test_agent();
    let directory = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&directory.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let (mut cluster_agent, _, _) = test_cluster_fault_agent().await;
    agent.cluster = cluster_agent.cluster.take();
    assert!(
        agent.stop_app("web", "default").await.is_err(),
        "clustered stop forgot an unconfirmed allocation"
    );
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    assert!(agent.service_map.resolve(&service).is_some());
}

#[tokio::test]
async fn later_publication_preserves_unretired_discovery_allocations() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let original = agent.service_map.resolve(&service).unwrap().clone();
    // Simulate lost private metadata without confirmed retirement.
    agent.service_map.unregister(&service).unwrap();
    assert!(agent.service_map.resolve(&service).is_none());
    let config = Config::parse("[app.other]\nimage = 'mock:image'\nport = 8081\n").unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    drop(agent);
    let journal = crate::bun::discovery_owners::DiscoveryJournal::open(&path).unwrap();
    assert_eq!(journal.inventory().services.len(), 2);
    let retained = journal
        .inventory()
        .services
        .iter()
        .find(|owner| owner.entry.app_name == "web")
        .unwrap();
    assert_eq!(retained.entry.vip, original.vip);
    assert_eq!(
        retained.phase,
        crate::bun::discovery_owners::ServicePhase::Owned
    );
}

#[tokio::test]
async fn failed_discovery_checkpoint_refuses_launch_and_fences_later_publication() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    let checkpoint = path.join("discovery.json");
    std::fs::remove_file(&checkpoint).unwrap();
    std::fs::create_dir(&checkpoint).unwrap();
    let events = drain_deploy(&mut agent, basic_config()).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ApplyEvent::Error { .. })),
        "deployment acknowledged a failed discovery checkpoint"
    );
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(operation, _)| operation == "create" || operation == "start")
    );
    std::fs::remove_dir(&checkpoint).unwrap();
    // Repairing the path does not establish what an interrupted write published.
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    assert!(agent.publish_backend_ebpf(&service).await.is_err());
}

#[tokio::test]
async fn stopped_runtime_keeps_artifacts_until_captured_ingress_releases() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_owned());
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let record = crate::grill::records::record_path(records.path(), &id.0);
    let identity = agent.instance_identity_dir(&id);
    assert!(record.exists() && identity.exists());
    let drains = agent.drains.clone();
    let tokens = drains
        .capture_requests(std::slice::from_ref(&id.0), false)
        .await
        .unwrap();
    grill.set_state(&id, ContainerState::Stopped);
    let result = agent.retire_instance_artifacts(&id).await;
    assert!(
        matches!(result, Err(BunError::RetirementState { .. })),
        "stopped-runtime cleanup discarded ownership before request release: {result:?}"
    );
    assert!(record.exists() && identity.exists());
    assert!(
        tokens[0].is_cancelled(),
        "an absent runtime's captured requests were not cancelled"
    );
    drains.decrement_connections(&id.0).await;
    agent.retire_instance_artifacts(&id).await.unwrap();
    assert!(!record.exists() && !identity.exists());
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn explicit_stop_waits_for_captured_ingress_before_runtime_retirement() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let drains = agent.drains.clone();
    let _tokens = drains
        .capture_requests(std::slice::from_ref(&id.0), false)
        .await
        .unwrap();
    let mut task = tokio::spawn(async move {
        let result = agent.stop_app("web", "default").await;
        (agent, result)
    });
    tokio::select! {
        result = &mut task => panic!("stop returned before captured request release: {:?}", result.unwrap().1),
        // The captured request is never released here, so a stop that doesn't
        // drain hangs: the bounds only catch that (#2955).
        result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !drains.is_draining(&id.0).await { tokio::task::yield_now().await; }
        }) => result.expect("stop did not start an ingress drain"),
    }
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(operation, instance)| instance == &id
                && matches!(operation.as_str(), "stop" | "kill")),
        "runtime retired before ingress request release"
    );
    drains.decrement_connections(&id.0).await;
    let (_agent, result) = tokio::time::timeout(std::time::Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap();
    result.unwrap();
}

#[tokio::test]
async fn automatic_restart_defers_runtime_retirement_until_captured_ingress_releases() {
    let (mut agent, grill, id, _directory) = failed_restart_fixture().await;
    let drains = agent.drains.clone();
    let view = agent.service_map_watch();
    let _tokens = drains
        .capture_requests(std::slice::from_ref(&id.0), false)
        .await
        .unwrap();
    // The captured request is still held, so a restart that waited for it
    // would never return: the bound only catches that hang (#2955).
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        agent.drive_pending_restarts_to_completion(),
    )
    .await
    .expect("waiting for ingress blocked the agent loop");
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(operation, instance)| instance == &id && operation == "kill"),
        "restart retired its predecessor before request release"
    );
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Pending
    );
    let service = crate::onion::service_id::ServiceId::new("default", "retry");
    assert!(view.borrow().resolve(&service).unwrap().backends.is_empty());
    assert!(drains.is_draining(&id.0).await);
    drains.decrement_connections(&id.0).await;
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    agent.stop_app("retry", "default").await.unwrap();
}

#[tokio::test]
async fn refused_restart_keeps_cleanup_owed_when_stop_fails() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    // Without its original cgroup path, egress preparation refuses the
    // restart after the replacement container has been created.
    grill.set_honours_cgroup_path(true);
    agent
        .supervisor
        .get_instance_mut(&id)
        .unwrap()
        .oci_spec
        .as_mut()
        .unwrap()
        .linux
        .cgroups_path = None;
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    grill.set_fail_stop(true);
    agent.drive_pending_restarts_to_completion().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_ne!(
        instance.state,
        ContainerState::Failed,
        "a refused restart abandoned its created container"
    );
    assert!(
        instance.retry_pending,
        "cleanup of the created container is no longer owed"
    );
}

/// The journal names a published backend's execution from what the
/// restart step read after starting it, and a publication never reads the
/// runtime's inventory inside the turn (#419).
#[tokio::test]
async fn publication_journals_the_execution_the_restart_step_read() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&directory.path().join("discovery"))
        .await
        .unwrap();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    let generation = crate::grill::RuntimeGeneration::process("restarted-execution");
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: id.clone(),
            spec: agent
                .supervisor
                .get_instance(&id)
                .unwrap()
                .oci_spec
                .clone()
                .unwrap(),
            generation: generation.clone(),
            network_reference: None,
        }])
        .await;
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    let journalled = |agent: &TestAgent| {
        let DiscoveryOwnership::Ready(journal) = &agent.discovery_ownership else {
            panic!("discovery ownership is not ready");
        };
        journal.inventory().services[0]
            .executions
            .get(&id.0)
            .cloned()
    };
    assert_eq!(journalled(&agent), Some(generation.clone()));

    // A wedged inventory can't hold up a publication any more: it isn't read.
    grill.set_inventory_delay(Some(std::time::Duration::from_secs(300)));
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        agent.publish_backend_ebpf(&service),
    )
    .await
    .expect("the publication waited on the runtime's inventory")
    .unwrap();
    assert_eq!(journalled(&agent), Some(generation));
}

/// A restart step that couldn't read the inventory fails the restart while
/// the discovery journal is on, as the publication that read it used to.
#[tokio::test]
async fn an_unreadable_execution_fails_the_restart_while_discovery_is_journalled() {
    let (mut agent, _, _, _) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&directory.path().join("discovery"))
        .await
        .unwrap();
    let id = InstanceId("default__web-0".into());
    let unknown =
        super::launch_evidence::LaunchExecution::Unknown("runtime inventory timed out".into());
    let refused = agent.record_launch_execution(&id, &unknown).unwrap_err();
    assert_eq!(
        refused.to_string(),
        BunError::AdoptionState("publication runtime inventory timed out".into()).to_string()
    );
    // Without the journal there is nothing to name, so nothing fails.
    let (mut plain, _, _, _) = test_agent_with_grill();
    plain.record_launch_execution(&id, &unknown).unwrap();
}

#[tokio::test]
async fn automatic_restart_releases_original_address_before_successor_creation() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    let original = original_test_network_reference();
    grill.set_network_reference(original.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    grill.set_state(&original.instance_id, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    let calls = grill.calls();
    let release = calls.iter().position(|(operation, id)| {
        operation == "release_network_reference" && id == &original.instance_id
    });
    let successor = calls
        .iter()
        .rposition(|(operation, id)| operation == "create" && id == &original.instance_id)
        .unwrap();
    assert!(
        release.is_some_and(|release| release < successor),
        "successor creation preceded original address release: {calls:?}"
    );
    assert!(!agent.network_references.contains_key(&original.instance_id));
    assert_eq!(
        agent
            .supervisor
            .get_instance(&original.instance_id)
            .unwrap()
            .state,
        ContainerState::Running
    );
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn automatic_restart_retains_original_address_when_release_permission_fails() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("discovery");
    agent.enable_fresh_discovery_ownership(&path).await.unwrap();
    let original = original_test_network_reference();
    grill.set_network_reference(original.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    grill.set_state(&original.instance_id, ContainerState::Stopped);
    agent.check_apps().await;
    let checkpoint = path.join("discovery.json");
    std::fs::remove_file(&checkpoint).unwrap();
    std::fs::create_dir(&checkpoint).unwrap();
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        grill
            .calls()
            .iter()
            .filter(|(operation, id)| operation == "create" && id == &original.instance_id)
            .count(),
        1,
        "successor created without release permission"
    );
    assert_eq!(
        grill
            .network_reference(&original.instance_id)
            .await
            .unwrap(),
        Some(original.clone())
    );
    assert_eq!(
        agent
            .supervisor
            .get_instance(&original.instance_id)
            .unwrap()
            .state,
        ContainerState::Pending
    );
}

#[tokio::test]
async fn automatic_restart_publishes_the_replacement_address() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    let old_ip = std::net::Ipv4Addr::new(10, 0, 2, 5);
    let new_ip = std::net::Ipv4Addr::new(10, 0, 2, 6);
    grill.set_container_ip(old_ip);
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let view = agent.service_map_watch();
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    answer_probe(&mut agent, &id).await;
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    grill.set_container_ip(new_ip);
    agent.drive_pending_restarts_to_completion().await;
    answer_probe(&mut agent, &id).await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(
        view.borrow().resolve(&service).unwrap().backends[0].node_ip,
        new_ip
    );
    assert!(view.borrow().resolve(&service).unwrap().backends[0].healthy);
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn automatic_restart_waits_for_health_before_publishing_a_healthy_backend() {
    let (mut agent, _commands, _shutdown) = test_agent();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let view = agent.service_map_watch();
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    health.threshold_healthy = 1;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    // Withdrawn at once, restarted only after `restart_after` (#634).
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Unhealthy
    );
    age_not_ready(&mut agent, &id);
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait
    );
    assert!(
        !agent.service_map.resolve(&service).unwrap().backends[0].healthy,
        "restart published a healthy backend before its first successful probe"
    );
    assert!(!view.borrow().resolve(&service).unwrap().backends[0].healthy);
    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;
    agent
        .complete_health_probe(
            id,
            created_at,
            Ok(super::super::health::HealthStatus::Healthy),
        )
        .await;
    assert!(view.borrow().resolve(&service).unwrap().backends[0].healthy);
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn a_probe_that_lands_after_a_kill_keeps_the_restarted_instance_probed() {
    let (mut agent, _commands, _shutdown) = test_agent();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    let now = Instant::now();
    agent.supervisor.register_health(id.clone(), health, now);
    // The check is taken off the queue for a probe, as run_health_checks does.
    let far = now + std::time::Duration::from_secs(3600);
    while agent.supervisor.health_checker_mut().pop_due(far).is_some() {}
    // The process is killed while the probe is in flight.
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.state = ContainerState::Pending;
    let created_at = instance.created_at;
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    assert_eq!(
        agent
            .supervisor
            .health_checker_mut()
            .pop_due(far)
            .map(|(due, _)| due),
        Some(id.clone()),
        "the late probe dropped the check, so the restart would never be probed"
    );
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn deployment_publishes_thirty_three_backends_and_retains_runtime_owners() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    let mut config = basic_config();
    let app = config.app.get_mut("web").unwrap();
    let replicas = crate::onion::types::MAX_BACKENDS + 1;
    app.replicas = crate::config::Replicas::Fixed(replicas as u32);
    app.ingress = Some(toml::from_str("host = 'large.web.test'\ntls = 'disabled'").unwrap());
    let view = agent.service_map_watch();
    let routes = agent.routing_table_handle();
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let events = drain_deploy(&mut agent, config).await;
    let owners: std::collections::HashSet<_> = agent
        .supervisor
        .list_instances()
        .iter()
        .map(|instance| instance.id.clone())
        .collect();
    let unowned: Vec<_> = grill
        .calls()
        .into_iter()
        .filter(|(call, id)| call == "create" && !owners.contains(id))
        .collect();
    let published = view
        .borrow()
        .resolve(&service)
        .map(|entry| entry.backends.len());
    let routed = routes
        .read()
        .await
        .lookup("large.web.test", "/")
        .map(|route| route.backends.len());
    agent.retire_workload("web", "default").await.unwrap();
    assert!(
        unowned.is_empty(),
        "created runtimes lost their cleanup owner: {unowned:?}"
    );
    assert_eq!(expect_complete(&events).0, replicas);
    assert_eq!(owners.len(), replicas);
    assert_eq!(published, Some(replicas), "DNS must see the full catalogue");
    assert_eq!(
        routed,
        Some(replicas),
        "Wrapper must see the full catalogue"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ApplyEvent::Error { .. }))
    );
    assert!(view.borrow().resolve(&service).is_none());
    assert!(routes.read().await.lookup("large.web.test", "/").is_none());
    assert!(
        owners
            .iter()
            .all(|id| agent.supervisor.get_instance(id).is_none())
    );
}

#[tokio::test]
async fn health_transitions_publish_the_confirmed_userspace_view() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let view = agent.service_map_watch();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    instance.restart_policy.max_restarts = Some(0);
    let created_at = instance.created_at;
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    assert!(
        !view.borrow().resolve(&service).unwrap().backends[0].healthy,
        "DNS/ingress retained a backend after its health withdrawal"
    );
    agent
        .complete_health_probe(
            id,
            created_at,
            Ok(super::super::health::HealthStatus::Healthy),
        )
        .await;
    assert!(view.borrow().resolve(&service).unwrap().backends[0].healthy);
}

/// #634: a ready instance that fails its check is withdrawn from the
/// service map at once, but keeps running: it's restarted only once it has
/// been failing for its `restart_after`, and the decision says so.
#[tokio::test]
async fn a_not_ready_instance_is_withdrawn_at_once_and_restarted_after_restart_after() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    let view = agent.service_map_watch();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    for _ in 0..5 {
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(super::super::health::HealthStatus::Timeout),
            )
            .await;
    }
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Unhealthy);
    assert_eq!(instance.restart_count, 0, "restarted before restart_after");
    assert!(
        !view.borrow().resolve(&service).unwrap().backends[0].healthy,
        "a not-ready instance kept its traffic"
    );

    age_not_ready(&mut agent, &id);
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Timeout),
        )
        .await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.restart_count, 1);
    let recorded = events.read().await.recent(10, None, None);
    let decision = recorded
        .iter()
        .find(|event| {
            event.details.get("rule").map(String::as_str) == Some("restart.health_failed")
        })
        .unwrap_or_else(|| panic!("no restart.health_failed in {recorded:?}"));
    assert_eq!(decision.details["restart_after_seconds"], "60");
    let not_ready: u64 = decision.details["not_ready_seconds"].parse().unwrap();
    assert!(not_ready >= 60, "{:?}", decision.details);
    assert_eq!(decision.details["probe"], "http port 8080 path /healthz");
}

/// #634: an exec check's restart says what the command printed, as
/// evidence the app wrote.
#[tokio::test]
async fn an_exec_checks_restart_carries_what_the_command_said() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.kind = super::super::health::ProbeKind::Exec {
        command: vec!["pg_isready".into(), "-q".into()],
    };
    health.threshold_unhealthy = 1;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    let fail = || Ok(exec_failure("exited 2: no response"));
    agent.complete_probe(id.clone(), created_at, fail()).await;
    age_not_ready(&mut agent, &id);
    agent.complete_probe(id.clone(), created_at, fail()).await;
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 1);
    let recorded = events.read().await.recent(10, None, None);
    let decision = recorded
        .iter()
        .find(|event| {
            event.details.get("rule").map(String::as_str) == Some("restart.health_failed")
        })
        .unwrap_or_else(|| panic!("no restart.health_failed in {recorded:?}"));
    assert_eq!(decision.details["probe"], "exec pg_isready -q");
    assert_eq!(decision.details["probe_output"], "exited 2: no response");
}

/// What an exec probe whose command failed reports, saying `evidence`.
fn exec_failure(evidence: &str) -> crate::bun::probe::ProbeReport {
    crate::bun::probe::ProbeReport {
        status: super::super::health::HealthStatus::Unhealthy,
        output: Some(evidence.to_string()),
        http_status: None,
    }
}

/// Review of #2958: a probe that couldn't run clears the last output, so
/// a later decision doesn't quote what an older command printed.
#[tokio::test]
async fn a_probe_that_cannot_run_clears_the_last_exec_output() {
    let (mut agent, _commands, _shutdown) = test_agent();
    expect_complete(&drain_deploy(&mut agent, config_with_health()).await);
    let id = InstanceId("default__web-0".into());
    let created_at = agent.supervisor.get_instance(&id).unwrap().created_at;
    agent
        .complete_probe(id.clone(), created_at, Ok(exec_failure("exited 2: old")))
        .await;
    assert!(
        agent
            .supervisor
            .get_instance(&id)
            .unwrap()
            .health_counters
            .last_probe_output
            .is_some()
    );
    agent
        .complete_probe(
            id.clone(),
            created_at,
            Err(crate::bun::probe::ProbeError::Exec("owner gone".into())),
        )
        .await;
    assert_eq!(
        agent
            .supervisor
            .get_instance(&id)
            .unwrap()
            .health_counters
            .last_probe_output,
        None
    );
    agent.retire_workload("web", "default").await.unwrap();
}

/// #634, decision 7, and the review of #2958: however many of one app's
/// instances are due an exec probe, the node runs no more than the app's
/// share at once, and the rest wait in their own tasks rather than in the
/// turn.
#[tokio::test]
async fn forty_exec_checks_of_one_app_run_no_more_than_its_share_at_once() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    let mut config = basic_config();
    config.app.get_mut("web").unwrap().replicas = crate::config::Replicas::Fixed(40);
    expect_complete(&drain_deploy(&mut agent, config).await);
    grill.block_execs();
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.kind = super::super::health::ProbeKind::Exec {
        command: vec!["pg_isready".into()],
    };
    health.timeout = std::time::Duration::from_secs(30);
    let now = Instant::now();
    let ids: Vec<InstanceId> = agent
        .supervisor
        .list_instances()
        .iter()
        .map(|instance| instance.id.clone())
        .collect();
    assert_eq!(ids.len(), 40);
    for id in &ids {
        agent
            .supervisor
            .register_health(id.clone(), health.clone(), now);
    }
    let started = std::time::Instant::now();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    agent.run_health_checks().await;
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "the tick waited for its probes"
    );
    grill
        .wait_for_execs(crate::bun::probe::MAX_EXEC_PROBES_PER_APP as u32)
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let execs = grill
        .calls()
        .iter()
        .filter(|(operation, _)| operation == "exec")
        .count();
    assert_eq!(execs, crate::bun::probe::MAX_EXEC_PROBES_PER_APP);
    agent.shutdown.cancel();
}

/// #634: a dependency outage makes the check fail for a while, then pass
/// again. The instance leaves traffic and comes back without a restart.
#[tokio::test]
async fn a_dependency_outage_withdraws_and_restores_without_a_restart() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let view = agent.service_map_watch();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    for _ in 0..10 {
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(super::super::health::HealthStatus::Unhealthy),
            )
            .await;
    }
    assert!(!view.borrow().resolve(&service).unwrap().backends[0].healthy);
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Healthy),
        )
        .await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Running);
    assert_eq!(instance.restart_count, 0);
    assert!(view.borrow().resolve(&service).unwrap().backends[0].healthy);
}

/// #634: with `restart = false`, a failing check only ever withdraws.
#[tokio::test]
async fn restart_false_withdraws_but_never_restarts() {
    let (mut agent, _commands, _shutdown) = test_agent();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    health.restart_after = None;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    let since = instance.health_counters.not_ready_since.unwrap();
    instance.health_counters.not_ready_since = Some(
        since
            .checked_sub(std::time::Duration::from_secs(86_400))
            .unwrap(),
    );
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Unhealthy);
    assert_eq!(instance.restart_count, 0);
}

/// Deliver a passing probe for `id`: its app accepts on its port. For an
/// instance whose address (a container IP the mock hands out) isn't on this
/// host, so a real probe can't reach it.
async fn answer_probe(agent: &mut BunAgent<MockGrill>, id: &InstanceId) {
    let created_at = agent.supervisor.get_instance(id).unwrap().created_at;
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Healthy),
        )
        .await;
}

/// Probe `id` the way its registered check says, for real, and apply the
/// result: what `run_health_checks` does, without its spawned task.
async fn probe_for_real(agent: &mut BunAgent<MockGrill>, id: &InstanceId) {
    let instance = agent.supervisor.get_instance(id).unwrap();
    let config = instance.health_config.clone().unwrap();
    let created_at = instance.created_at;
    let status = crate::bun::probe::probe(&config, &probe_host(instance.container_ip)).await;
    agent
        .complete_health_probe(id.clone(), created_at, status)
        .await;
}

/// #634, decision 6: an app with a `port` and no `[health]` stays starting
/// until its port accepts a connection, is ready once it does, and is
/// withdrawn, never restarted, when it stops accepting.
#[tokio::test]
async fn an_app_with_a_port_and_no_health_is_ready_only_while_its_port_accepts() {
    // Bound but not listening: a connect is refused, as it is before an app
    // has opened its port. A leased port, not one from `bind(0)`: once the
    // listener below is dropped, a test running in parallel could be handed
    // an ephemeral port and answer the probes that must fail (#3394).
    let port = crate::testkit::ports::reserve_port_block(1).unwrap();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket
        .bind(std::net::SocketAddr::from(([127, 0, 0, 1], port)))
        .unwrap();
    let (mut agent, _commands, _shutdown) = test_agent();
    let view = agent.service_map_watch();
    expect_complete(&drain_deploy(&mut agent, no_health_config(port)).await);
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let config = agent
        .supervisor
        .get_instance(&id)
        .unwrap()
        .health_config
        .clone()
        .expect("an implicit check");
    assert_eq!(config.kind, super::super::health::ProbeKind::Tcp { port });
    assert_eq!(config.restart_after, None);

    probe_for_real(&mut agent, &id).await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait
    );
    assert!(!view.borrow().resolve(&service).unwrap().backends[0].healthy);

    let listener = socket.listen(16).unwrap();
    probe_for_real(&mut agent, &id).await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    assert!(view.borrow().resolve(&service).unwrap().backends[0].healthy);

    drop(listener);
    for _ in 0..config.threshold_unhealthy {
        probe_for_real(&mut agent, &id).await;
    }
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Unhealthy
    );
    assert!(!view.borrow().resolve(&service).unwrap().backends[0].healthy);
    // Not ready for a day: still withdrawn, never restarted.
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    let since = instance.health_counters.not_ready_since.unwrap();
    instance.health_counters.not_ready_since = Some(
        since
            .checked_sub(std::time::Duration::from_secs(86_400))
            .unwrap(),
    );
    probe_for_real(&mut agent, &id).await;
    agent.drive_pending_restarts_to_completion().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Unhealthy);
    assert_eq!(instance.restart_count, 0);
    agent.retire_workload("web", "default").await.unwrap();
}

/// #634, decision 6: the implicit check mustn't make a fresh app wait a
/// whole probe interval. Its check is registered before its process starts,
/// and a check due while the instance is still on its way up is looked at
/// again at the next tick, not ten seconds later.
#[tokio::test]
async fn a_fresh_app_that_listens_is_ready_within_a_few_ticks() {
    let (mut agent, tx, shutdown, _grill) = test_agent_with_grill();
    let task = tokio::spawn(async move { agent.run().await });
    let mut agent_config = basic_config();
    agent_config.app.get_mut("web").unwrap().replicas = crate::config::Replicas::Fixed(3);
    expect_complete(&send_deploy(&tx, agent_config).await);
    // `await_ready` gives up after 5 s, half the probe interval.
    await_ready(&tx).await;
    shutdown.cancel();
    task.await.unwrap();
}

/// #634, decision 6: an app with no `port` has nothing to connect to, so
/// running still means ready.
#[tokio::test]
async fn an_app_without_a_port_is_ready_once_it_runs() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let config = Config::parse(
        r#"
            [app.worker]
            image = "worker:v1"
        "#,
    )
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let instance = agent
        .supervisor
        .get_instance(&InstanceId("default__worker-0".into()))
        .unwrap();
    assert!(instance.health_config.is_none());
    assert_eq!(instance.state, ContainerState::Running);
}

/// #634: a not-ready instance stays up for its `restart_after`, so a crash
/// meanwhile is caught by the state sweep and restarted like any exit.
#[tokio::test]
async fn a_not_ready_instance_that_exits_is_restarted_by_the_sweep() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Unhealthy
    );
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 1);
}

/// Review of #2944: a probe the node can't run (here an exec check, which
/// admission refuses, in a spec that slipped past it) used to be dropped
/// before the startup window was checked, so the instance sat starting for
/// ever. Now the window still ends, and the decision says why.
#[tokio::test]
async fn a_starting_instance_whose_probe_cannot_run_is_given_up_at_its_startup_timeout() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.kind = super::super::health::ProbeKind::Exec {
        command: vec!["pg_isready".into()],
    };
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    instance.state = ContainerState::HealthWait;
    instance.health_counters.start_startup(Instant::now());
    let created_at = instance.created_at;
    let error = || Err(crate::bun::probe::ProbeError::Unsupported("exec"));

    agent
        .complete_health_probe(id.clone(), created_at, error())
        .await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::HealthWait
    );
    age_startup_window(&mut agent, &id);
    agent
        .complete_health_probe(id.clone(), created_at, error())
        .await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopping,
        "a probe that can't run held the startup window open"
    );
    let recorded = events.read().await.recent(10, None, None);
    let decision = recorded
        .iter()
        .find(|event| {
            event.details.get("rule").map(String::as_str) == Some("restart.never_healthy")
        })
        .unwrap_or_else(|| panic!("no restart.never_healthy in {recorded:?}"));
    assert!(
        decision.details["probe_error"].contains("exec"),
        "{:?}",
        decision.details
    );
}

/// Review of #2944: the not-ready event says what the spec will do.
#[tokio::test]
async fn the_not_ready_event_says_whether_a_restart_follows() {
    for (restart, expected) in [
        (true, "restarted unless it's ready again within 60s"),
        (false, "it won't be restarted (restart = false)"),
    ] {
        let (mut agent, _commands, _shutdown) = test_agent();
        let events = Arc::new(tokio::sync::RwLock::new(
            crate::bun::events::EventStore::new(),
        ));
        agent.set_event_store(Arc::clone(&events));
        expect_complete(&drain_deploy(&mut agent, basic_config()).await);
        let id = InstanceId("default__web-0".into());
        let mut health = super::super::health::HealthCheckConfig::from_spec(
            config_with_health().app["web"].health.as_ref().unwrap(),
            8080,
        )
        .unwrap();
        health.threshold_unhealthy = 1;
        if !restart {
            health.restart_after = None;
        }
        let instance = agent.supervisor.get_instance_mut(&id).unwrap();
        instance.health_config = Some(health);
        let created_at = instance.created_at;
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(super::super::health::HealthStatus::Unhealthy),
            )
            .await;
        let recorded = events.read().await.recent(10, None, None);
        assert!(
            recorded
                .iter()
                .any(|event| event.message.contains("is not ready")
                    && event.message.contains(expected)),
            "restart {restart}: {recorded:?}"
        );
        agent.retire_workload("web", "default").await.unwrap();
    }
}

/// #634, decision 11 (maintainer, 13 Dec 2026): an instance's `state` is
/// its health phase, `starting`, `ready` or `not-ready`, and the runtime's
/// own word moves to `runtime_state`.
#[tokio::test]
async fn an_instances_state_is_its_health_phase() {
    let (mut agent, _commands, _shutdown) = test_agent();
    expect_complete(&drain_deploy(&mut agent, config_with_health()).await);
    let id = InstanceId("default__web-0".into());
    let status_of = |agent: &BunAgent<MockGrill>| {
        agent
            .status_entries()
            .into_iter()
            .find(|entry| entry.status.id == id.0)
            .unwrap()
            .status
    };
    for (state, word) in [
        (ContainerState::HealthWait, "starting"),
        (ContainerState::Running, "ready"),
        (ContainerState::Unhealthy, "not-ready"),
        (ContainerState::Failed, "failed"),
    ] {
        agent.supervisor.get_instance_mut(&id).unwrap().state = state;
        let status = status_of(&agent);
        assert_eq!(status.state, word, "{state}");
        assert_eq!(
            status.runtime_state.as_deref(),
            Some(state.to_string().as_str())
        );
        assert_eq!(status.is_ready(), word == "ready");
    }
    agent.retire_workload("web", "default").await.unwrap();
}

/// #634: withdrawals and returns are decisions (`health.not_ready`,
/// `health.ready`), and a flapping instance can't flood the event log: the
/// fourth withdrawal in an hour records `health.flapping`, and the rest
/// record nothing.
#[tokio::test]
async fn readiness_changes_are_recorded_until_the_instance_flaps() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    for _ in 0..6 {
        for status in [
            super::super::health::HealthStatus::Unhealthy,
            super::super::health::HealthStatus::Healthy,
        ] {
            agent
                .complete_health_probe(id.clone(), created_at, Ok(status))
                .await;
        }
    }
    let recorded = events.read().await.recent(100, None, None);
    let rules: Vec<&str> = recorded
        .iter()
        .filter_map(|event| event.details.get("rule").map(String::as_str))
        .filter(|rule| rule.starts_with("health."))
        .collect();
    assert_eq!(
        rules,
        [
            "health.not_ready",
            "health.ready",
            "health.not_ready",
            "health.ready",
            "health.not_ready",
            "health.ready",
            "health.flapping",
        ],
        "{recorded:?}"
    );
    let status = agent
        .status_entries()
        .into_iter()
        .find(|entry| entry.status.id == id.0)
        .unwrap()
        .status;
    let health = status
        .health
        .expect("an instance with a check reports its health");
    assert_eq!(health.phase, super::super::health::HealthPhase::Ready);
    assert_eq!(health.withdrawals_last_hour, 6);
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 0);
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn a_later_probe_retries_publication_before_starting_restart() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let view = agent.service_map_watch();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let mut health = super::super::health::HealthCheckConfig::from_spec(
        config_with_health().app["web"].health.as_ref().unwrap(),
        8080,
    )
    .unwrap();
    health.threshold_unhealthy = 1;
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.health_config = Some(health);
    let created_at = instance.created_at;
    let original = agent.service_map.clone();
    // Missing original allocation must refuse publication. Restore the same
    // evidence before retrying, rather than inventing a replacement VIP.
    agent.service_map = crate::onion::service_map::ServiceMap::new();
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Unhealthy);
    assert_eq!(instance.restart_count, 0);
    assert!(view.borrow().resolve(&service).unwrap().backends[0].healthy);
    agent.service_map = original;
    // The instance has been failing for its `restart_after` by now (#634).
    age_not_ready(&mut agent, &id);
    agent
        .complete_health_probe(
            id.clone(),
            created_at,
            Ok(super::super::health::HealthStatus::Unhealthy),
        )
        .await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Pending);
    assert_eq!(instance.restart_count, 1);
    assert!(!view.borrow().resolve(&service).unwrap().backends[0].healthy);
}

#[tokio::test]
async fn replacement_publication_refuses_a_closed_agent_channel() {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let ops = DeployOps { tx };
    let result = ops
        .publish_new_backend(
            "api",
            "default",
            &InstanceId("default__api-g1-0".into()),
            Some(8080),
            None,
            true,
        )
        .await;
    assert!(matches!(result, Err(BunError::BackendPublication { .. })));
}

#[tokio::test]
async fn replacement_publication_refuses_missing_service_or_port() {
    let (mut agent, _commands, _shutdown) = test_agent();
    let id = InstanceId("default__api-g1-0".into());
    let service = crate::onion::service_id::ServiceId::new("default", "api");
    let view = agent.service_map_watch();
    assert!(
        agent
            .publish_new_backend("api", "default", &id, Some(8080), None, true)
            .await
            .is_err()
    );
    agent.service_map.register(&service, 8080, None).unwrap();
    assert!(
        agent
            .publish_new_backend("api", "default", &id, None, None, true)
            .await
            .is_err()
    );
    assert!(
        agent
            .service_map
            .resolve(&service)
            .unwrap()
            .backends
            .is_empty()
    );
    assert!(view.borrow().resolve(&service).is_none());
}

/// The stop-confirmation deadline test agents use: the pre-configuration
/// constant, well under the timeouts the stall tests assert against.
const TEST_STOP_CONFIRMATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn test_agent_with_grill() -> (
    TestAgent,
    mpsc::Sender<AgentCommand>,
    CancellationToken,
    MockGrill,
) {
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let grill_handle = grill.clone();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    // MockGrill answers instantly unless a test stalls it, so a short
    // deadline keeps injected stalls fast without changing any outcome.
    agent.set_stop_confirmation_timeout(TEST_STOP_CONFIRMATION_TIMEOUT);
    let agent = TestAgent {
        agent,
        _volumes: volumes,
    };
    (agent, tx, shutdown, grill_handle)
}

/// Gossip's live view drops a dead member; the listing must still show
/// it, as dead, unless gossip lists it again.
#[tokio::test]
async fn cluster_nodes_list_down_members_gossip_no_longer_publishes() {
    let (agent, _, _) = test_cluster_fault_agent().await;
    let status = |name: &str, state: &str| NodeStatus {
        unreachable_since_unix_ms: None,
        labels_unheard: false,
        node_id: name.to_string(),
        address: "127.0.0.1:7946".to_string(),
        api_address: None,
        state: state.to_string(),
        incarnation: 1,
        is_council: true,
        is_leader: true,
        labels: Default::default(),
    };
    let nodes = agent.get_cluster_nodes(vec![status("gone", "dead")]);
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, "gone");
    assert_eq!(nodes[0].state, "dead");
    // Without Raft metrics the flags come from gossip, which has nothing
    // to say about a member it no longer lists.
    assert!(!nodes[0].is_council && !nodes[0].is_leader);
}

#[tokio::test]
async fn cluster_nodes_prefer_gossips_live_entry_over_a_remembered_one() {
    let (_membership_tx, membership_rx) =
        tokio::sync::watch::channel(vec![crate::mustard::membership::MembershipSnapshot {
            node_id: crate::meat::NodeId::new("back"),
            address: "127.0.0.1:7946".parse().unwrap(),
            state: crate::mustard::state::NodeState::Alive,
            incarnation: 2,
            is_council: false,
            is_leader: false,
            labels: std::collections::BTreeMap::new().into(),
            first_seen: std::time::Instant::now(),
            resources: None,
        }]);
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    if let Some(cluster) = agent.cluster.as_mut() {
        cluster.membership_rx = membership_rx;
    }
    let remembered = NodeStatus {
        unreachable_since_unix_ms: None,
        labels_unheard: false,
        node_id: "back".to_string(),
        address: "127.0.0.1:7946".to_string(),
        api_address: None,
        state: "dead".to_string(),
        incarnation: 1,
        is_council: false,
        is_leader: false,
        labels: Default::default(),
    };
    let nodes = agent.get_cluster_nodes(vec![remembered]);
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].state, "alive");
    assert_eq!(nodes[0].incarnation, 2);
}

async fn test_cluster_fault_agent() -> (
    BunAgent<MockGrill>,
    crate::smoker::node_fault::NodeTransportGate,
    crate::bun::readiness::ReadinessTracker,
) {
    let (_membership_tx, membership_rx) = tokio::sync::watch::channel(Vec::new());
    let (_snapshot_tx, snapshot_rx) = mpsc::channel(1);
    let (_command_tx, command_rx) = mpsc::channel(8);
    let node_gate = crate::smoker::node_fault::NodeTransportGate::new();
    let cluster = ClusterHandle {
        local_node_id: crate::meat::NodeId::new("test"),
        membership_rx,
        raft_metrics_rx: None,
        council: None,
        snapshot_rx,
        report_wake: Default::default(),
        wrapping_ikm: None,
        partition_blocklists: PartitionBlocklists {
            node_gate: node_gate.clone(),
            ..PartitionBlocklists::default()
        },
        crl_handle: Default::default(),
    };
    let mut agent = BunAgent::with_cluster(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        command_rx,
        CancellationToken::new(),
        cluster,
        "test".to_string(),
    );
    let readiness = crate::bun::readiness::ReadinessTracker::new();
    readiness.register("agent:test", true).await;
    readiness.ready("agent:test").await;
    agent.set_readiness_tracker(readiness.clone());
    (agent, node_gate, readiness)
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Test-only: run a deploy to completion against an agent that is not
    /// yet on its `run` loop. Deploys now execute on a spawned task that
    /// drives `&mut self` steps back through `deploy_ops_rx`, so this pumps
    /// those ops inline until the deploy's events channel closes. Keeps the
    /// direct-`deploy` unit tests working without standing up a full loop.
    async fn deploy(&mut self, config: Config, events: &mpsc::Sender<ApplyEvent>) {
        let worker = DeployWorker {
            grill: self.supervisor.grill().clone(),
            ops: DeployOps {
                tx: self.deploy_ops_tx.clone(),
            },
            drains: self.drains.clone(),
            operation: None,
            stop_confirmation_timeout: self.stop_confirmation_timeout,
            init_wait: self.init_wait,
            egress: self.egress_resolver(),
            secrets: self.secret_providers.clone(),
            budget: self.execution_budget(),
            perimeter: self.published_ports.clone(),
        };
        let events = events.clone();
        let mut task = tokio::spawn(async move { worker.run_deploy(config, events).await });
        loop {
            tokio::select! {
                Some(op) = self.deploy_ops_rx.recv() => {
                    self.handle_deploy_op(op).await;
                }
                Some(outcome) = self.identity_signing_tasks.join_next_with_id(),
                    if !self.identity_signing_tasks.is_empty() => {
                    self.finish_identity_provision(outcome).await;
                }
                result = &mut task => {
                    let _ = result;
                    // Drain any ops queued right before the task finished.
                    while let Ok(op) = self.deploy_ops_rx.try_recv() {
                        self.handle_deploy_op(op).await;
                    }
                    break;
                }
            }
        }
    }
}

#[tokio::test]
async fn lease_storage_waits_for_confirmed_runtime_retirement() {
    use crate::testkit::lease::{LeasedResource, LocalLeaseStore, TestLease, cleanup_local_lease};
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    // The runtime ignores SIGTERM on purpose; a short grace reaches the
    // unconfirmed kill without waiting out the production ten seconds.
    agent.set_stop_grace(std::time::Duration::from_millis(200));
    let task = tokio::spawn(async move { agent.run().await });
    let config = Config::parse("[app.web]\nimage = 'test:v1'\nnamespace = 'rbtest-cleanup'\n[app.web.deploy]\ndrain_timeout = '0s'\n[[app.web.volumes]]\npath = '/data'\n").unwrap();
    expect_complete(&send_deploy(&tx, config).await);
    let marker = volumes.path().join("rbtest-cleanup/web/data/marker");
    std::fs::write(&marker, "live").unwrap();
    let store = LocalLeaseStore::in_memory();
    let mut lease = TestLease::new(
        "cleanup".into(),
        "owner".into(),
        "owner".into(),
        "rbtest-cleanup".into(),
        1,
        2,
    )
    .unwrap();
    lease.resources.insert(LeasedResource::App {
        app_id: crate::meat::AppId::new("web", "rbtest-cleanup"),
    });
    store.create(lease).await.unwrap();
    grill.set_ignore_stop(true);
    grill.set_ignore_kill(true);
    let refused = cleanup_local_lease(&store, &tx, None, "cleanup", Some("owner")).await;
    assert!(refused.is_err());
    assert!(store.get("cleanup").await.is_some());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "live");
    assert!(
        volumes
            .path()
            .join(".test-storage/rbtest-cleanup__web.checkpoint")
            .exists()
    );
    grill.set_ignore_stop(false);
    grill.set_ignore_kill(false);
    cleanup_local_lease(&store, &tx, None, "cleanup", Some("owner"))
        .await
        .unwrap();
    assert!(!marker.exists());
    assert!(store.get("cleanup").await.is_none());
    shutdown.cancel();
    task.await.unwrap();
}

/// #386: storage provisioning that outlasts the turn answers
/// `StillRunning`, and the deploy worker asks again. The second ask is
/// the same step of the same incarnation, so it must carry on rather
/// than try to move a `Preparing` instance to `Preparing` again.
#[tokio::test]
async fn a_fresh_instance_asked_again_after_slow_storage_still_prepares() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let config = Config::parse(
            "[app.web]\nimage = 'test:v1'\nnamespace = 'rbtest-slow'\n[[app.web.volumes]]\npath = '/data'\n",
        )
        .unwrap();
    let spec = config.app["web"].clone();
    let ids = agent
        .supervisor
        .deploy_app("web", "rbtest-slow", &spec, Instant::now())
        .await
        .unwrap();
    let id = ids[0].clone();
    // A turn with no budget left: on this single-threaded runtime the
    // provisioning task can't even have started, so the first ask is
    // always `StillRunning`.
    agent.turn_deadline = Some(tokio::time::Instant::now());
    let first = agent
        .prepare_fresh_instance(&id, "web", "rbtest-slow", &spec)
        .await;
    assert!(
        matches!(first, Err(BunError::StillRunning { .. })),
        "expected StillRunning, got {:?}",
        first.err()
    );
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Preparing
    );
    let prepared = loop {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        match agent
            .prepare_fresh_instance(&id, "web", "rbtest-slow", &spec)
            .await
        {
            Err(BunError::StillRunning { .. }) => continue,
            outcome => break outcome,
        }
    };
    assert!(prepared.is_ok(), "retry failed: {:?}", prepared.err());
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Preparing
    );
    assert!(volumes.path().join("rbtest-slow/web/data").is_dir());
}

#[tokio::test]
async fn lease_retirement_removes_only_owned_test_volumes_after_stop_preserves_them() {
    use crate::testkit::lease::{LeasedResource, LocalLeaseStore, TestLease, cleanup_local_lease};
    let (mut agent, tx, shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let task = tokio::spawn(async move { agent.run().await });
    for namespace in ["rbtest-cleanup", "default"] {
        let config = Config::parse(&format!(
                "[app.web]\nimage = 'test:v1'\nnamespace = '{namespace}'\n[[app.web.volumes]]\npath = '/data'\n"
            )).unwrap();
        expect_complete(&send_deploy(&tx, config).await);
        std::fs::write(
            volumes.path().join(namespace).join("web/data/marker"),
            namespace,
        )
        .unwrap();
    }
    let (response, stopped) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".into(),
        namespace: "rbtest-cleanup".into(),
        response,
    })
    .await
    .unwrap();
    stopped.await.unwrap().unwrap();
    assert!(
        volumes
            .path()
            .join("rbtest-cleanup/web/data/marker")
            .is_file()
    );
    let store = LocalLeaseStore::in_memory();
    let mut lease = TestLease::new(
        "cleanup".into(),
        "owner".into(),
        "owner".into(),
        "rbtest-cleanup".into(),
        1,
        2,
    )
    .unwrap();
    lease.resources.insert(LeasedResource::App {
        app_id: crate::meat::AppId::new("web", "rbtest-cleanup"),
    });
    store.create(lease).await.unwrap();
    let cleanup = cleanup_local_lease(&store, &tx, None, "cleanup", Some("owner")).await;
    shutdown.cancel();
    task.await.unwrap();
    cleanup.unwrap();
    assert!(!volumes.path().join("rbtest-cleanup/web/data").exists());
    assert_eq!(
        std::fs::read_to_string(volumes.path().join("default/web/data/marker")).unwrap(),
        "default"
    );
    assert!(store.get("cleanup").await.is_none());
}

#[tokio::test]
async fn lease_cleanup_retires_owned_instances_without_erasing_another_namespace() {
    use crate::testkit::lease::{LeasedResource, LocalLeaseStore, TestLease, cleanup_local_lease};
    let (mut agent, tx, shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let task = tokio::spawn(async move { agent.run().await });
    for namespace in ["rbtest-cleanup", "rbtest-keep"] {
        let config = Config::parse(&format!(
            "[app.web]\nimage = 'test:v1'\nnamespace = '{namespace}'\n"
        ))
        .unwrap();
        expect_complete(&send_deploy(&tx, config).await);
    }
    let store = LocalLeaseStore::in_memory();
    let mut lease = TestLease::new(
        "cleanup".into(),
        "owner".into(),
        "owner".into(),
        "rbtest-cleanup".into(),
        1,
        2,
    )
    .unwrap();
    lease.resources.insert(LeasedResource::App {
        app_id: crate::meat::AppId::new("web", "rbtest-cleanup"),
    });
    store.create(lease).await.unwrap();
    cleanup_local_lease(&store, &tx, None, "cleanup", Some("owner"))
        .await
        .unwrap();
    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    let instances = result.await.unwrap();
    shutdown.cancel();
    task.await.unwrap();
    assert!(store.get("cleanup").await.is_none());
    assert_eq!(
        instances.len(),
        1,
        "cleanup must retire its status record too"
    );
    assert_eq!(instances[0].namespace, "rbtest-keep");
    assert_eq!(instances[0].state, "ready");
}

/// A standalone `relish stop` keeps the stopped replicas owned but
/// releases the app's service and ingress route. Applying the same spec
/// again rolls over those stopped replicas, so the rollout itself must
/// restore what the stop released: the service under its original VIP,
/// its backends and its ingress route.
#[tokio::test]
async fn apply_after_stop_restores_the_service_and_ingress_route() {
    let (mut agent, tx, shutdown) = test_agent();
    let view = agent.service_map_watch();
    let routes = agent.routing_table_handle();
    let task = tokio::spawn(async move { agent.run().await });
    let config = || {
        Config::parse(&listening(
            "[app.web]\nimage = 'myapp:v1'\nport = 8080\n\
                 [app.web.ingress]\nhost = 'web.example'\n",
        ))
        .unwrap()
    };
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    expect_complete(&send_deploy(&tx, config()).await);
    let original_vip = view.borrow().resolve(&service).unwrap().vip;

    let (response, stopped) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    stopped.await.unwrap().unwrap();
    assert!(view.borrow().resolve(&service).is_none());
    assert!(!routes.read().await.contains_host("web.example"));

    let events = send_deploy(&tx, config()).await;
    let restored = view.borrow().resolve(&service).cloned();
    let routed = routes.read().await.contains_host("web.example");
    shutdown.cancel();
    task.await.unwrap();
    expect_complete(&events);
    let restored = restored.expect("the reapplied app has no service");
    assert_eq!(restored.vip, original_vip);
    assert_eq!(restored.backends.len(), 1, "{restored:?}");
    assert!(routed, "the reapplied app has no ingress route");
}

/// #1215: the routes the node lists (`relish routes`) carry the body limit
/// it enforces: the route's own, cut to the node's cap.
#[tokio::test]
async fn listed_routes_report_the_clamped_body_limit() {
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_ingress_body_cap(10 * 1024 * 1024);
    let task = tokio::spawn(async move { agent.run().await });
    let config = Config::parse(
        "[app.llm]\nimage = 'myapp:v1'\nport = 8000\n\
         [app.llm.ingress]\nhost = 'llm.example'\nmax_request_body = '256Mi'\n",
    )
    .unwrap();
    expect_complete(&send_deploy(&tx, config).await);
    let (response, routes) = oneshot::channel();
    tx.send(AgentCommand::Routes { response }).await.unwrap();
    let routes = routes.await.unwrap();
    shutdown.cancel();
    task.await.unwrap();
    let route = routes
        .iter()
        .find(|route| route.host == "llm.example")
        .expect("the app has no route");
    assert_eq!(route.body_limit, Some(10 * 1024 * 1024));
    assert_eq!(route.max_request_body, Some(256 * 1024 * 1024));
}

/// #1215: the node's `[ingress] max_request_body_bytes` caps every route.
/// A route asking for more is clamped where it runs, and the node says so
/// with one warning event, not one per routing-table rebuild.
#[tokio::test]
async fn a_route_body_limit_over_the_node_cap_records_one_warning() {
    let (mut agent, _, _, _grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    agent.set_ingress_body_cap(10 * 1024 * 1024);
    let config = Config::parse(
        "[app.llm]\nimage = 'myapp:v1'\nport = 8000\n\
         [app.llm.ingress]\nhost = 'llm.example'\nmax_request_body = '256Mi'\n",
    )
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    agent.rebuild_routing_table().await;
    agent.rebuild_routing_table().await;

    let store = events.read().await;
    let warnings: Vec<_> = store
        .recent(100, None, None)
        .into_iter()
        .filter(|event| {
            event.kind == crate::bun::events::EventKind::Deploy
                && event.severity == crate::bun::events::EventSeverity::Warning
                && event.message.contains("max_request_body")
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].app.as_deref(), Some("llm"));
    assert!(
        warnings[0].message.contains("llm.example"),
        "{}",
        warnings[0].message
    );
    assert!(
        warnings[0].message.contains("268435456"),
        "{}",
        warnings[0].message
    );
    assert!(
        warnings[0].message.contains("10485760"),
        "{}",
        warnings[0].message
    );
}

/// #307: redeploying a running app with a different ingress host moves
/// the route, under either deploy strategy. The new host reaches the
/// replacement instances and the old host stops routing. Dropping the
/// ingress section removes the route.
#[tokio::test]
async fn redeploy_with_a_changed_ingress_host_moves_the_route() {
    for strategy in ["rolling", "blue-green"] {
        redeploy_moves_the_ingress_route(strategy).await;
    }
}

/// #307 in cluster mode: the council's route catalogue carries the new
/// host, and a replica node's own stored route must not keep the old
/// one alive underneath it. Dropping the ingress from the spec and from
/// the catalogue leaves no route on the node.
#[tokio::test]
async fn cluster_redeploy_with_a_changed_ingress_host_moves_the_route() {
    let (mut agent, tx, shutdown) = test_agent();
    let routes = agent.routing_table_handle();
    let task = tokio::spawn(async move { agent.run().await });
    let config = |ingress: &str| {
        Config::parse(&listening(&format!(
            "[app.web]\nimage = 'myapp:v1'\nport = 8080\n{ingress}"
        )))
        .unwrap()
    };
    let catalogue = |generation: u64, host: Option<&str>| {
        let tx = tx.clone();
        let ingress = host
            .map(|host| crate::cluster::orchestrate::IngressAssignment {
                name: "web".into(),
                namespace: "default".into(),
                config: toml::from_str(&format!("host = '{host}'")).unwrap(),
            })
            .into_iter()
            .collect();
        async move {
            let (response, reply) = oneshot::channel();
            tx.send(AgentCommand::SyncClusterCatalog {
                generation,
                response,
                catalog: Box::default(),
                ingress,
            })
            .await
            .unwrap();
            reply.await.unwrap().unwrap();
        }
    };

    expect_complete(&send_deploy(&tx, config("[app.web.ingress]\nhost = 'a.test'\n")).await);
    catalogue(1, Some("a.test")).await;
    let first = routes.read().await.contains_host("a.test");

    expect_complete(&send_deploy(&tx, config("[app.web.ingress]\nhost = 'b.test'\n")).await);
    catalogue(2, Some("b.test")).await;
    let moved = routes.read().await.contains_host("b.test");
    let old_host_routes = routes.read().await.contains_host("a.test");

    expect_complete(&send_deploy(&tx, config("")).await);
    catalogue(3, None).await;
    let after_drop = routes.read().await.contains_host("b.test");
    shutdown.cancel();
    task.await.unwrap();

    assert!(first, "a.test never routed");
    assert!(moved, "the changed host b.test has no route");
    assert!(!old_host_routes, "the old host a.test still routes");
    assert!(!after_drop, "dropping the ingress left b.test routing");
}

async fn redeploy_moves_the_ingress_route(strategy: &str) {
    let (mut agent, tx, shutdown) = test_agent();
    let routes = agent.routing_table_handle();
    let task = tokio::spawn(async move { agent.run().await });
    let config = |ingress: &str| {
        Config::parse(&listening(&format!(
            "[app.web]\nimage = 'myapp:v1'\nport = 8080\n\
                 [app.web.deploy]\nstrategy = '{strategy}'\n{ingress}"
        )))
        .unwrap()
    };
    let backends = |table: &crate::wrapper::routing::RoutingTable, host: &str| {
        table.lookup(host, "/").map(|route| {
            route
                .backends
                .iter()
                .map(|backend| backend.instance_id.clone())
                .collect::<Vec<_>>()
        })
    };

    expect_complete(&send_deploy(&tx, config("[app.web.ingress]\nhost = 'a.test'\n")).await);
    let first = backends(&*routes.read().await, "a.test").expect("a.test has no route");

    let events = send_deploy(&tx, config("[app.web.ingress]\nhost = 'b.test'\n")).await;
    let moved_to = backends(&*routes.read().await, "b.test");
    let old_host_routes = routes.read().await.contains_host("a.test");

    let dropped = send_deploy(&tx, config("")).await;
    let after_drop = routes.read().await.contains_host("b.test");
    shutdown.cancel();
    task.await.unwrap();

    expect_complete(&events);
    expect_complete(&dropped);
    let moved_to = moved_to.unwrap_or_else(|| panic!("{strategy}: b.test has no route"));
    assert_eq!(moved_to.len(), 1, "{strategy}: {moved_to:?}");
    assert_ne!(
        moved_to, first,
        "{strategy}: b.test routes to the old instances"
    );
    assert!(
        !old_host_routes,
        "{strategy}: the old host a.test still routes"
    );
    assert!(
        !after_drop,
        "{strategy}: dropping the ingress left b.test routing"
    );
}

/// Send a Deploy command and collect all events. Returns the list
/// of events (the last one should be Complete or Error).
async fn send_deploy(tx: &mpsc::Sender<AgentCommand>, config: Config) -> Vec<ApplyEvent> {
    let (event_tx, mut event_rx) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config,
        events: event_tx,
    })
    .await
    .unwrap();

    let mut events = Vec::new();
    while let Some(e) = event_rx.recv().await {
        events.push(e);
    }
    events
}

/// Wait, through the running agent behind `tx`, until every instance is
/// ready: a TCP-checked one (#634) becomes ready at the loop's first health
/// tick after its deploy, not at the deploy itself.
async fn await_ready(tx: &mpsc::Sender<AgentCommand>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (response, statuses) = oneshot::channel();
        tx.send(AgentCommand::Status { response }).await.unwrap();
        let statuses = statuses.await.unwrap();
        if statuses.iter().all(InstanceStatus::is_ready) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "instances not ready: {:?}",
            statuses
                .iter()
                .map(|status| (&status.id, &status.state))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Extract the Complete event from a list of deploy events.
/// Panics if the last event is an Error or if there are no events.
fn expect_complete(events: &[ApplyEvent]) -> (usize, &[String]) {
    match events.last().expect("no events received") {
        ApplyEvent::Complete { created, instances } => (*created, instances),
        ApplyEvent::Error { message, .. } => panic!("deploy failed: {message}"),
        other => panic!("unexpected final event: {other:?}"),
    }
}

/// One app, `web`, that listens on its `port`, so its implicit TCP check
/// passes (#634).
fn basic_config() -> Config {
    let toml_str = r#"
            [app.web]
            image = "myapp:v1"
            port = 8080
        "#;
    Config::parse(&listening(toml_str)).unwrap()
}

/// `toml` with every `port = 8080` moved to [`listening_port`]: its apps
/// listen on their port, as a real app would, so their implicit TCP check
/// (#634) and the deploy gate's probe pass. A fixture that keeps 8080
/// declares a port nothing listens on, and its app never becomes ready.
fn listening(toml: &str) -> String {
    toml.replace("port = 8080", &format!("port = {}", listening_port()))
}

fn config_with_health() -> Config {
    let toml_str = r#"
            [app.web]
            image = "myapp:v1"
            port = 8080

            [app.web.health]
            path = "/healthz"
        "#;
    Config::parse(toml_str).unwrap()
}

/// Move `id`'s startup clock back by its whole `startup_timeout`, so the
/// next failed probe finds the window run out (#634). Probes in these tests
/// complete on the real clock, which no test can wait five minutes for.
fn age_startup_window(agent: &mut BunAgent<MockGrill>, id: &InstanceId) {
    let instance = agent.supervisor.get_instance_mut(id).unwrap();
    let window = instance.health_config.as_ref().unwrap().startup_timeout;
    let since = instance
        .health_counters
        .starting_since
        .unwrap_or_else(Instant::now);
    instance.health_counters.starting_since = Some(since.checked_sub(window).unwrap());
}

/// Move `id`'s not-ready clock back by its whole `restart_after`, so the
/// next failed probe finds it due a restart (#634).
fn age_not_ready(agent: &mut BunAgent<MockGrill>, id: &InstanceId) {
    let instance = agent.supervisor.get_instance_mut(id).unwrap();
    let after = instance
        .health_config
        .as_ref()
        .unwrap()
        .restart_after
        .unwrap();
    let since = instance
        .health_counters
        .not_ready_since
        .unwrap_or_else(Instant::now);
    instance.health_counters.not_ready_since = Some(since.checked_sub(after).unwrap());
}

fn require_signatures_policy() -> crate::config::node::TrustPolicySection {
    crate::config::node::TrustPolicySection {
        require_signatures: true,
        keys: vec![],
        ..Default::default()
    }
}

/// Phase 12 E0 (review M21): deploying an app with a managed
/// volume creates the host directory before the container starts —
/// runc fails create on a bind mount whose source doesn't exist.
#[tokio::test]
async fn deploy_creates_managed_volume_directories() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let config = Config::parse(
        r#"
            [app.web]
            image = "myapp:v1"

            [[app.web.volumes]]
            path = "/data"
        "#,
    )
    .unwrap();
    let events = send_deploy(&tx, config).await;
    let (created, _) = expect_complete(&events);
    assert_eq!(created, 1);

    assert!(
        volumes_dir
            .path()
            .join("default")
            .join("web")
            .join("data")
            .is_dir(),
        "managed volume host directory must exist after deploy"
    );

    shutdown.cancel();
    let _ = handle.await;
}

/// #3320: an app whose volume a move or a failover handed to this node,
/// and whose copy isn't here, doesn't start, whatever the placement poll
/// says: no volume is made, nothing is created in the runtime, and the
/// deploy's error names the move and the way to accept an empty start.
#[tokio::test]
async fn an_app_owed_a_moved_copy_starts_nothing() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let live = crate::grill::volume::managed_host_path(
        volumes_dir.path(),
        "default",
        "web",
        std::path::Path::new("/data"),
    )
    .unwrap();
    crate::grill::volume::owe_moved_copy(&live, crate::moves::MoveId(4), 3).unwrap();
    let handle = tokio::spawn(async move { agent.run().await });

    let config =
        Config::parse("[app.web]\nimage = \"myapp:v1\"\n[[app.web.volumes]]\npath = \"/data\"\n")
            .unwrap();
    let events = send_deploy(&tx, config).await;
    shutdown.cancel();
    let _ = handle.await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            ApplyEvent::Error { message, .. }
                if message.contains("m4") && message.contains("relish volumes delete")
        )),
        "{events:?}"
    );
    assert!(!live.exists(), "no empty volume was made");
    assert!(
        grill.calls().iter().all(|(call, _)| call != "create"),
        "{:?}",
        grill.calls()
    );
}

/// The agent rechecks the full layout before creating the first directory.
#[tokio::test]
async fn overlapping_volume_layout_is_refused_before_any_directory_is_provisioned() {
    let volumes = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let handle = tokio::spawn(async move { agent.run().await });
    let config = Config::parse(
        "[app.web]\nimage='myapp:v1'\n[[app.web.volumes]]\npath='/data'\n[[app.web.volumes]]\npath='/data.img'\n",
    ).unwrap();
    // Direct agent dispatch deliberately bypasses HTTP configuration admission.
    let events = send_deploy(&tx, config).await;
    shutdown.cancel();
    handle.await.unwrap();
    assert!(
        events.iter().any(
            |event| matches!(event, ApplyEvent::Error { message, .. } if message.contains("overlap"))
        ),
        "{events:?}"
    );
    assert!(!volumes.path().join("default/web").exists());
}

/// Host-path volumes are the operator's responsibility — deploys
/// must not create anything under the managed volumes directory.
#[tokio::test]
async fn deploy_leaves_hostpath_volumes_alone() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let source_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    agent.set_host_path_policy(crate::bun::host_paths::HostPathPolicy::new(
        vec![source_dir.path().to_path_buf()],
        vec![volumes_dir.path().to_path_buf()],
    ));
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let toml = format!(
        r#"
            [app.web]
            image = "myapp:v1"

            [[app.web.volumes]]
            source = "{}"
            path = "/data"
        "#,
        source_dir.path().display()
    );
    let events = send_deploy(&tx, Config::parse(&toml).unwrap()).await;
    expect_complete(&events);

    assert!(
        !volumes_dir.path().join("default").exists(),
        "host-path volumes must not create managed directories"
    );

    shutdown.cancel();
    let _ = handle.await;
}

/// #797: the OCI spec a fresh instance is created from mounts the path the
/// host-path policy approved, with the symlink in the written source
/// already resolved, so runc mounts exactly what the node checked.
#[cfg(unix)]
#[tokio::test]
async fn a_fresh_instance_mounts_the_resolved_host_path_not_the_symlink() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let import = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(import.path().join("releases/v2")).unwrap();
    std::os::unix::fs::symlink(
        import.path().join("releases/v2"),
        import.path().join("current"),
    )
    .unwrap();
    agent.set_host_path_policy(crate::bun::host_paths::HostPathPolicy::new(
        vec![import.path().to_path_buf()],
        Vec::new(),
    ));
    let config = Config::parse(&format!(
        "[app.web]\nimage = 'web:v1'\n[[app.web.volumes]]\npath = '/data'\nsource = '{}'\n",
        import.path().join("current").display()
    ))
    .unwrap();
    let spec = config.app["web"].clone();
    let ids = agent
        .supervisor
        .deploy_app("web", "default", &spec, Instant::now())
        .await
        .unwrap();
    let prepared = loop {
        match agent
            .prepare_fresh_instance(&ids[0], "web", "default", &spec)
            .await
        {
            Err(BunError::StillRunning { .. }) => {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            outcome => break outcome.unwrap(),
        }
    };
    let data = prepared
        .oci_spec
        .mounts
        .iter()
        .find(|mount| mount.destination == std::path::Path::new("/data"))
        .unwrap();
    assert_eq!(
        data.source.as_deref(),
        Some(
            std::fs::canonicalize(import.path().join("releases/v2"))
                .unwrap()
                .as_path()
        )
    );
}

/// #797: a redeploy that replaces running replicas checks host paths too.
/// Adding an unlisted `source` to an app that already runs is refused, and
/// no replacement is created with it.
#[tokio::test]
async fn a_rolling_redeploy_refuses_a_host_path_the_node_does_not_allow() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let unlisted = tempfile::tempdir().unwrap();
    let first = Config::parse("[app.web]\nimage = 'web:v1'\n").unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(first, &ev_tx).await;
    drop(ev_tx);
    let mut events = Vec::new();
    while let Some(event) = ev_rx.recv().await {
        events.push(event);
    }
    expect_complete(&events);

    let creates_before = grill
        .calls()
        .iter()
        .filter(|(call, _)| call == "create")
        .count();
    let second = Config::parse(&format!(
        "[app.web]\nimage = 'web:v2'\n[[app.web.volumes]]\npath = '/steal'\nsource = '{}'\n",
        unlisted.path().display()
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(second, &ev_tx).await;
    drop(ev_tx);
    let mut events = Vec::new();
    while let Some(event) = ev_rx.recv().await {
        events.push(event);
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            ApplyEvent::Error { message, .. } if message.contains("allowed_host_paths")
        )),
        "{events:?}"
    );
    let creates_after = grill
        .calls()
        .iter()
        .filter(|(call, _)| call == "create")
        .count();
    assert_eq!(creates_before, creates_after, "{:?}", grill.calls());
    assert!(agent.supervisor.list_instances().iter().all(|instance| {
        instance.oci_spec.as_ref().is_none_or(|oci| {
            oci.mounts
                .iter()
                .all(|mount| mount.source.as_deref() != Some(unlisted.path()))
        })
    }));
}

/// Phase 12 E2: restoring a snapshot under a running app is
/// refused — the guard fires before any filesystem checks, so this
/// tests on every platform.
#[tokio::test]
async fn snapshot_restore_refused_while_app_runs() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::SnapshotRestore {
        namespace: "default".to_string(),
        app_name: "web".to_string(),
        name: "whatever".to_string(),
        volume: None,
        response: resp_tx,
    })
    .await
    .unwrap();
    let result = resp_rx.await.unwrap();
    assert!(
        matches!(
            result,
            Err(BunError::Snapshot(
                crate::grill::snapshot::SnapshotError::AppRunning { .. }
            ))
        ),
        "expected AppRunning, got {result:?}"
    );

    shutdown.cancel();
    let _ = handle.await;
}

/// #2121: an instance of the app on this node means its volume is in use,
/// whatever the desired state says, so the agent refuses to remove it and
/// names the app and the node.
#[tokio::test]
async fn volume_removal_refused_while_an_instance_of_the_app_is_on_the_node() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let data = crate::grill::volume::VolumeManager::new(volumes_dir.path())
        .create_managed_volume("default", "web", std::path::Path::new("/data"), None)
        .unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::VolumeRemove {
        namespace: "default".to_string(),
        app_name: "web".to_string(),
        path: "/data".to_string(),
        node: "node-7".to_string(),
        response: resp_tx,
    })
    .await
    .unwrap();
    let error = resp_rx.await.unwrap().unwrap_err();
    let message = error.to_string();
    assert!(
        matches!(
            error,
            crate::bun::volume_retirement::VolumeRemovalError::InstanceRunning { .. }
        ),
        "{message}"
    );
    assert!(
        message.contains("default/web") && message.contains("node-7"),
        "{message}"
    );
    assert!(data.is_dir(), "the volume was touched");

    shutdown.cancel();
    let _ = handle.await;
}

/// #2121: on a standalone node, a stopped app is one whose instances
/// `relish stop` stopped. The desired-apps answer says so, which is what
/// lets its volume be removed.
#[tokio::test]
async fn a_standalone_node_reports_a_stopped_app_as_stopped() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });
    let config =
        Config::parse("[app.web]\nimage = 'test:v1'\n[[app.web.volumes]]\npath = '/data'\n")
            .unwrap();
    expect_complete(&send_deploy(&tx, config).await);

    let desired = |tx: mpsc::Sender<AgentCommand>| async move {
        let (response, answer) = oneshot::channel();
        tx.send(AgentCommand::DesiredApps { response })
            .await
            .unwrap();
        answer.await.unwrap()
    };
    let running = desired(tx.clone()).await;
    assert_eq!(running.len(), 1);
    assert!(!running[0].stopped, "{running:?}");

    let (response, stopped) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    stopped.await.unwrap().unwrap();
    let after = desired(tx.clone()).await;
    assert!(after[0].stopped, "{after:?}");
    assert_eq!(after[0].managed_volumes, ["/data"]);

    shutdown.cancel();
    let _ = handle.await;
}

/// #340: an operation hands its volumes back before it answers. A client
/// that sends its next snapshot request the moment it has the answer
/// must never be refused as "busy" by the operation it just finished.
/// The hook parks every task after its answer, so a lease still held at
/// that point is guaranteed to be seen.
#[tokio::test]
async fn a_snapshot_operation_releases_its_volumes_before_answering() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let hold = std::sync::Arc::new(tokio::sync::RwLock::new(()));
    agent.snapshot_answered_hold = Some(hold.clone());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });
    let parked = hold.write().await;

    let create = || {
        let (response, rx) = oneshot::channel();
        let command = AgentCommand::SnapshotCreate {
            namespace: "default".to_string(),
            app_name: "web".to_string(),
            volume: None,
            name: Some("first".to_string()),
            response,
        };
        (command, async move { rx.await.unwrap().map(|_| ()) })
    };
    let restore = || {
        let (response, rx) = oneshot::channel();
        let command = AgentCommand::SnapshotRestore {
            namespace: "default".to_string(),
            app_name: "web".to_string(),
            name: "first".to_string(),
            volume: None,
            response,
        };
        (command, async move { rx.await.unwrap() })
    };
    let delete = || {
        let (response, rx) = oneshot::channel();
        let command = AgentCommand::SnapshotDelete {
            namespace: "default".to_string(),
            app_name: "web".to_string(),
            name: "first".to_string(),
            volume: None,
            response,
        };
        (command, async move { rx.await.unwrap() })
    };
    let busy = |result: &Result<(), BunError>| {
        matches!(
            result,
            Err(BunError::Snapshot(
                crate::grill::snapshot::SnapshotError::Busy { .. }
            ))
        )
    };

    let (command, answer) = create();
    tx.send(command).await.unwrap();
    let first = answer.await;
    assert!(!busy(&first), "create: {first:?}");
    let (command, answer) = restore();
    tx.send(command).await.unwrap();
    let second = answer.await;
    assert!(!busy(&second), "restore right after create: {second:?}");
    let (command, answer) = delete();
    tx.send(command).await.unwrap();
    let third = answer.await;
    assert!(!busy(&third), "delete right after restore: {third:?}");
    let (command, answer) = create();
    tx.send(command).await.unwrap();
    let fourth = answer.await;
    assert!(!busy(&fourth), "create right after delete: {fourth:?}");

    drop(parked);
    shutdown.cancel();
    let _ = handle.await;
}

/// B03: once a restore is accepted, it owns the app's volumes until it
/// resolves. A deploy and a second restore sent while it's paused are
/// refused and never touch the volume directory; after the first
/// restore resolves, the deploy goes through.
#[tokio::test]
async fn an_accepted_restore_owns_the_volumes_until_it_resolves() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let pause = std::sync::Arc::new(std::sync::Barrier::new(2));
    agent.restore_pause = Some(pause.clone());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let restore = |name: &str| {
        let (resp_tx, resp_rx) = oneshot::channel();
        let command = AgentCommand::SnapshotRestore {
            namespace: "default".to_string(),
            app_name: "web".to_string(),
            name: name.to_string(),
            volume: None,
            response: resp_tx,
        };
        (command, resp_rx)
    };
    let (first, first_rx) = restore("before-upgrade");
    tx.send(first).await.unwrap();

    let config = Config::parse(
        r#"
            [app.web]
            image = "myapp:v1"

            [[app.web.volumes]]
            path = "/data"
        "#,
    )
    .unwrap();
    let events = send_deploy(&tx, config.clone()).await;
    match events.last() {
        Some(ApplyEvent::Error { message, .. }) => {
            assert!(message.contains("being restored"), "{message}")
        }
        other => panic!("a deploy during a restore was not refused: {other:?}"),
    }
    let (second, second_rx) = restore("other");
    tx.send(second).await.unwrap();
    assert!(
        matches!(
            second_rx.await.unwrap(),
            Err(BunError::Snapshot(
                crate::grill::snapshot::SnapshotError::Busy { .. }
            ))
        ),
        "a second restore must wait for the first"
    );
    assert!(
        !volumes_dir.path().join("default").exists(),
        "nothing may touch the volume while the restore owns it"
    );

    // Let the first restore run. There's no snapshot to restore, so it
    // fails, and in failing gives up its ownership.
    tokio::task::spawn_blocking(move || pause.wait())
        .await
        .unwrap();
    assert!(first_rx.await.unwrap().is_err());

    let events = send_deploy(&tx, config).await;
    let (created, _) = expect_complete(&events);
    assert_eq!(created, 1);
    assert!(volumes_dir.path().join("default/web/data").is_dir());

    shutdown.cancel();
    let _ = handle.await;
}

/// B03: a stopped instance waiting for its automatic restart will start
/// again on its own, so a restore must treat it as running. The old
/// check looked only at the state and accepted the restore.
#[tokio::test]
async fn a_restore_is_refused_while_an_instance_awaits_its_restart() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let id = InstanceId("default__web-0".to_string());
    agent.supervisor.instances.insert(
        id.clone(),
        super::super::supervisor::WorkloadInstance {
            id: id.clone(),
            app_name: "web".into(),
            namespace: "default".into(),
            state: ContainerState::Stopped,
            health_counters: Default::default(),
            restart_count: 1,
            backoff_step: 1,
            last_restart: Some(Instant::now()),
            host_port: None,
            container_ip: None,
            created_at: Instant::now(),
            // Keep the restart pending for the whole test.
            restart_policy: crate::bun::restart::RestartPolicy {
                initial_backoff: std::time::Duration::from_secs(3600),
                ..Default::default()
            },
            health_config: None,
            retry_pending: true,
            image: "myapp:v1".into(),
            oci_spec: None,
            launch_spec: None,
            identity: None,
            identity_mount: None,
            launch_failure: None,
            restart_cause: None,
            last_exit: None,
            became_ready: false,
            rollout_check: None,
        },
    );
    agent
        .supervisor
        .app_instances
        .entry(("web".into(), "default".into()))
        .or_default()
        .push(id);
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::SnapshotRestore {
        namespace: "default".to_string(),
        app_name: "web".to_string(),
        name: "before-upgrade".to_string(),
        volume: None,
        response: resp_tx,
    })
    .await
    .unwrap();
    let result = resp_rx.await.unwrap();
    assert!(
        matches!(
            result,
            Err(BunError::Snapshot(
                crate::grill::snapshot::SnapshotError::AppRunning { .. }
            ))
        ),
        "expected AppRunning, got {result:?}"
    );

    shutdown.cancel();
    let _ = handle.await;
}

/// B03: a caller that gives up on an accepted restore doesn't end its
/// ownership; the restore still holds the volumes until it resolves.
#[tokio::test]
async fn a_restore_keeps_its_volumes_after_the_caller_goes_away() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let pause = std::sync::Arc::new(std::sync::Barrier::new(2));
    agent.restore_pause = Some(pause.clone());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::SnapshotRestore {
        namespace: "default".to_string(),
        app_name: "web".to_string(),
        name: "before-upgrade".to_string(),
        volume: None,
        response: resp_tx,
    })
    .await
    .unwrap();
    drop(resp_rx);

    let events = send_deploy(&tx, basic_config()).await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { .. })),
        "{events:?}"
    );

    tokio::task::spawn_blocking(move || pause.wait())
        .await
        .unwrap();
    shutdown.cancel();
    let _ = handle.await;
}

/// Phase 12 E2: snapshotting an app with no provisioned volumes is
/// an honest NoVolumes error, not an empty success.
#[tokio::test]
async fn snapshot_create_without_volumes_errors() {
    let volumes_dir = tempfile::tempdir().unwrap();
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_volumes_dir(volumes_dir.path().to_path_buf());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::SnapshotCreate {
        namespace: "default".to_string(),
        app_name: "ghost".to_string(),
        volume: None,
        name: None,
        response: resp_tx,
    })
    .await
    .unwrap();
    let result = resp_rx.await.unwrap();
    assert!(matches!(
        result,
        Err(BunError::Snapshot(
            crate::grill::snapshot::SnapshotError::NoVolumes { .. }
        ))
    ));

    shutdown.cancel();
    let _ = handle.await;
}

#[tokio::test]
async fn single_node_image_deploy_is_refused_without_trust_state() {
    // require_signatures is on and there's no council to consult, so a
    // standalone image deploy can't be verified. It fails CLOSED: no
    // instances come up (IMG2). The old behaviour let it through.
    let (mut agent, tx, shutdown) = test_agent();
    agent.set_trust_policy(require_signatures_policy());
    let handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    assert!(
        events.iter().any(|e| matches!(e, ApplyEvent::Error { .. })),
        "an unverifiable image deploy must be refused, got: {events:?}"
    );
    let created = events.iter().find_map(|e| match e {
        ApplyEvent::Complete { created, .. } => Some(*created),
        _ => None,
    });
    assert_ne!(created, Some(1), "no instance should be created");
    let (snapshot_tx, snapshot_rx) = oneshot::channel();
    tx.send(AgentCommand::DeployOperations {
        response: snapshot_tx,
    })
    .await
    .unwrap();
    let snapshot = snapshot_rx.await.unwrap();
    assert!(snapshot.active_deploys.is_empty());
    assert_eq!(snapshot.history.len(), 1);
    assert_eq!(
        snapshot.history[0].outcome,
        Some(crate::bun::deploy_operations::DeployOperationOutcome::Failed)
    );

    shutdown.cancel();
    let _ = handle.await;
}

#[tokio::test]
async fn enforce_image_signature_fails_closed_without_council() {
    let (mut agent, _tx, _shutdown) = test_agent();
    agent.set_trust_policy(require_signatures_policy());
    let spec: AppSpec = toml::from_str(r#"image = "myapp:v1""#).unwrap();
    // No cluster/council → the gate can't obtain verification material, so
    // it must refuse rather than skip (IMG2 fail-closed).
    let result = agent.enforce_image_signature(spec.image.as_deref()).await;
    assert!(result.is_err(), "expected refusal, got {result:?}");
    assert!(
        result.unwrap_err().contains("requires a signature"),
        "the refusal should name the missing verification"
    );
}

#[tokio::test]
async fn enforce_image_signature_allows_a_process_workload_without_council() {
    let (mut agent, _tx, _shutdown) = test_agent();
    agent.set_trust_policy(require_signatures_policy());
    // A process workload has no image — nothing to verify, so it passes
    // even with require_signatures on and no council.
    let spec: AppSpec = toml::from_str(r#"command = ["echo", "hi"]"#).unwrap();
    assert!(
        agent
            .enforce_image_signature(spec.image.as_deref())
            .await
            .is_ok()
    );
}

// --- relish sign, end to end (operator key → attach → deploy gate) ---

/// A single-node leader council, enough to hold a manifest catalogue.
async fn catalogue_council(raft_port: u16) -> Arc<CouncilNode> {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let router = InMemoryRaftRouter::new();
    let network = InMemoryRaftNetworkFactory::new(1, router.clone());
    let node = CouncilNode::new(
        1,
        CouncilConfig::default(),
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    router.register(1, &node).await;
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], raft_port));
    node.initialize(std::collections::BTreeMap::from([(
        1u64,
        CouncilNodeInfo::new(address, "node-1".to_string()),
    )]))
    .await
    .unwrap();
    for _ in 0..40 {
        if node.is_leader().await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Arc::new(node)
}

/// Push (commit) an unsigned manifest `repository:tag` with `digest_hex`.
async fn push_manifest(council: &CouncilNode, repository: &str, tag: &str, digest_hex: &str) {
    use crate::pickle::types::{Digest, ImageManifest, LayerDescriptor, ManifestCommit};
    let commit = ManifestCommit {
        observed_gc_generation: 0,
        manifest: ImageManifest {
            digest: Digest::from_sha256_hex(digest_hex),
            config: LayerDescriptor {
                digest: Digest::from_sha256_hex(&"c".repeat(64)),
                size: 100,
                media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                platform: None,
            },
            layers: vec![],
            repository: repository.to_string(),
            tags: std::collections::BTreeSet::new(),
            total_size: 100,
            pushed_at: std::time::SystemTime::UNIX_EPOCH,
            pushed_by: 1,
            signature: None,
        },
        tag: tag.to_string(),
        holder_nodes: std::collections::BTreeSet::from([1]),
    };
    let response = council
        .write(crate::council::RaftRequest::ManifestCommit(commit))
        .await
        .unwrap();
    assert!(
        matches!(
            response,
            crate::council::types::CouncilResponse::Applied { .. }
        ),
        "manifest commit: {response:?}"
    );
}

fn agent_with_council(council: Arc<CouncilNode>) -> BunAgent<MockGrill> {
    let (_membership_tx, membership_rx) = tokio::sync::watch::channel(Vec::new());
    let (_snapshot_tx, snapshot_rx) = mpsc::channel(1);
    let (_command_tx, command_rx) = mpsc::channel(8);
    let cluster = ClusterHandle {
        local_node_id: crate::meat::NodeId::new("node-1"),
        membership_rx,
        raft_metrics_rx: None,
        council: Some(council),
        snapshot_rx,
        report_wake: Default::default(),
        wrapping_ikm: None,
        partition_blocklists: PartitionBlocklists::default(),
        crl_handle: Default::default(),
    };
    BunAgent::with_cluster(
        MockGrill::new(),
        PortAllocator::new(30000, 31000),
        command_rx,
        CancellationToken::new(),
        cluster,
        "test".to_string(),
    )
}

/// Do what `relish sign IMAGE --key KEY` does against this council:
/// resolve the reference through the image listing, sign the digest
/// locally, and hand the submission to the node.
async fn relish_sign(
    agent: &BunAgent<MockGrill>,
    council: &CouncilNode,
    image: &str,
    key: &crate::pickle::signing::SigningKey,
) -> Result<String, BunError> {
    let images = council.manifest_catalog().await.images();
    let digest = crate::relish::commands::resolve_image_digest(image, &images).unwrap();
    agent.handle_sign_image(key.sign(&digest).unwrap()).await
}

fn app(image: &str) -> AppSpec {
    toml::from_str(&format!("image = {image:?}")).unwrap()
}

#[tokio::test]
async fn relish_signed_image_is_admitted_only_under_a_policy_trusting_its_key() {
    let council = catalogue_council(9301).await;
    let signed = "1".repeat(64);
    push_manifest(&council, "myapp", "v1", &signed).await;
    push_manifest(&council, "unsigned", "v1", &"2".repeat(64)).await;
    push_manifest(&council, "stranger", "v1", &"3".repeat(64)).await;
    let mut agent = agent_with_council(council.clone());

    let operator = crate::pickle::signing::SigningKey::generate().unwrap();
    let stranger = crate::pickle::signing::SigningKey::generate().unwrap();
    let message = relish_sign(&agent, &council, "myapp:v1", &operator)
        .await
        .unwrap();
    assert!(message.contains(&format!("sha256:{signed}")), "{message}");
    assert!(
        message.contains("does not list this key"),
        "an untrusted key must be called out: {message}"
    );
    relish_sign(&agent, &council, "stranger:v1", &stranger)
        .await
        .unwrap();

    agent.set_trust_policy(crate::config::node::TrustPolicySection {
        require_signatures: true,
        keys: vec![operator.public_key_base64()],
        ..Default::default()
    });

    // Signed with the trusted key: admitted, pinned to the signed digest.
    let pinned = agent
        .enforce_image_signature(app("myapp:v1").image.as_deref())
        .await;
    assert_eq!(pinned, Ok(Some(format!("myapp@sha256:{signed}"))));
    // Never signed: refused.
    let unsigned = agent
        .enforce_image_signature(app("unsigned:v1").image.as_deref())
        .await;
    assert!(unsigned.is_err(), "unsigned image admitted: {unsigned:?}");
    // Signed, but by a key the policy doesn't list: refused.
    let untrusted = agent
        .enforce_image_signature(app("stranger:v1").image.as_deref())
        .await;
    assert!(
        untrusted
            .as_ref()
            .is_err_and(|reason| reason.contains("not in trust policy")),
        "other-key image admitted: {untrusted:?}"
    );

    // With the trusted key listed, signing reports no warning.
    let message = relish_sign(&agent, &council, "myapp:v1", &operator)
        .await
        .unwrap();
    assert!(!message.contains("warning"), "{message}");
}

/// A council handle with no seat: nothing replicates to it, so its catalogue
/// is empty. A worker past the council's seats runs with one of these.
async fn seatless_council() -> Arc<CouncilNode> {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let node = CouncilNode::new(
        8,
        CouncilConfig::default(),
        InMemoryRaftNetworkFactory::new(8, InMemoryRaftRouter::new()),
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    Arc::new(node)
}

/// An image missing from an empty catalogue is unknown, not external: the
/// pull asks the leader, finds it, and would run it unsigned (#3499).
#[tokio::test]
async fn a_node_without_a_seat_refuses_an_image_it_cannot_look_up() {
    // The control: a node that holds the catalogue refuses the same image.
    let leader = catalogue_council(9304).await;
    push_manifest(&leader, "unsigned", "v1", &"2".repeat(64)).await;
    let mut control = agent_with_council(leader);
    control.set_trust_policy(require_signatures_policy());
    let refused = control
        .enforce_image_signature(app("unsigned:v1").image.as_deref())
        .await;
    assert!(refused.is_err(), "setup: the leader admits it: {refused:?}");

    let mut agent = agent_with_council(seatless_council().await);
    agent.set_trust_policy(require_signatures_policy());
    let result = agent
        .enforce_image_signature(app("unsigned:v1").image.as_deref())
        .await;
    assert!(result.is_err(), "image admitted unchecked: {result:?}");
}

/// A member whose copy is behind has the same gap: an image pushed since
/// isn't in its catalogue yet, and the pull asks the leader (#3499).
#[tokio::test]
async fn a_member_that_is_behind_refuses_an_image_pushed_since() {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let router = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    for id in 1..=2u64 {
        let node = CouncilNode::new(
            id,
            CouncilConfig::default(),
            InMemoryRaftNetworkFactory::new(id, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            None,
        )
        .await
        .unwrap();
        router.register(id, &node).await;
        nodes.push(Arc::new(node));
    }
    let info = |id: u64| {
        let port = 9320 + id as u16;
        CouncilNodeInfo::new(
            std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            format!("node-{id}"),
        )
    };
    nodes[0]
        .initialize(std::collections::BTreeMap::from([(1u64, info(1))]))
        .await
        .unwrap();
    for _ in 0..40 {
        if nodes[0].is_leader().await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // A learner, so the leader still commits once the two are cut off.
    nodes[0].add_learner(2, info(2)).await.unwrap();
    push_manifest(&nodes[0], "before", "v1", &"1".repeat(64)).await;
    let mut caught_up = false;
    for _ in 0..100 {
        caught_up = nodes[1]
            .manifest_catalog()
            .await
            .get_manifest_by_tag("before", "v1")
            .is_some();
        if caught_up {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(caught_up, "the learner never caught up");

    router.partition(1, 2).await;
    push_manifest(&nodes[0], "unsigned", "v1", &"2".repeat(64)).await;

    assert!(
        nodes[1]
            .manifest_catalog()
            .await
            .get_manifest_by_tag("unsigned", "v1")
            .is_none(),
        "setup: the member heard about the image after all"
    );

    // The control: the leader, which has the entry, refuses the image.
    let mut control = agent_with_council(Arc::clone(&nodes[0]));
    control.set_trust_policy(require_signatures_policy());
    let refused = control
        .enforce_image_signature(app("unsigned:v1").image.as_deref())
        .await;
    assert!(refused.is_err(), "setup: the leader admits it: {refused:?}");

    let mut agent = agent_with_council(Arc::clone(&nodes[1]));
    agent.set_trust_policy(require_signatures_policy());
    let result = agent
        .enforce_image_signature(app("unsigned:v1").image.as_deref())
        .await;
    assert!(result.is_err(), "image admitted unchecked: {result:?}");
}

#[tokio::test]
async fn moving_a_tag_after_signing_leaves_the_new_digest_unsigned() {
    let council = catalogue_council(9302).await;
    push_manifest(&council, "myapp", "v1", &"1".repeat(64)).await;
    let mut agent = agent_with_council(council.clone());
    let operator = crate::pickle::signing::SigningKey::generate().unwrap();
    relish_sign(&agent, &council, "myapp:v1", &operator)
        .await
        .unwrap();
    agent.set_trust_policy(crate::config::node::TrustPolicySection {
        require_signatures: true,
        keys: vec![operator.public_key_base64()],
        ..Default::default()
    });

    // Someone re-pushes v1 with different bytes: the signature covered
    // the old digest, not the tag, so the new content is refused.
    push_manifest(&council, "myapp", "v1", &"4".repeat(64)).await;
    let result = agent
        .enforce_image_signature(app("myapp:v1").image.as_deref())
        .await;
    assert!(result.is_err(), "re-tagged content admitted: {result:?}");
}

#[tokio::test]
async fn signing_a_digest_the_catalogue_does_not_hold_is_refused() {
    let council = catalogue_council(9303).await;
    let agent = agent_with_council(council);
    let operator = crate::pickle::signing::SigningKey::generate().unwrap();
    let digest = crate::pickle::types::Digest::from_sha256_hex(&"5".repeat(64));
    let result = agent
        .handle_sign_image(operator.sign(&digest).unwrap())
        .await;
    assert!(
        matches!(&result, Err(BunError::SecurityError { reason }) if reason.contains("refused")),
        "got: {result:?}"
    );
}

// --- upstream trust rules at deploy (F03 U2, #361) ---

/// `[images.trust_policy]` allowing only Docker Hub's official images.
fn official_images_only() -> crate::config::node::TrustPolicySection {
    crate::config::node::TrustPolicySection {
        upstream: vec![crate::config::node::UpstreamTrustRule {
            pattern: "docker.io/library/*".to_string(),
            require_signatures: false,
            cosign_keys: vec![],
        }],
        upstream_default: crate::config::node::UpstreamDefault { allow: false },
        ..Default::default()
    }
}

/// A council-backed agent whose runtime pulls images, under `policy`.
async fn pulling_agent(
    raft_port: u16,
    policy: crate::config::node::TrustPolicySection,
) -> (Arc<CouncilNode>, BunAgent<MockGrill>) {
    let council = catalogue_council(raft_port).await;
    let mut agent = agent_with_council(council.clone());
    agent
        .supervisor
        .grill()
        .set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    agent.set_trust_policy(policy);
    (council, agent)
}

/// Bun is the enforcement: an image the apply never judged (a spec already
/// in Raft, a node with a stricter policy) is refused at deploy, by name.
#[tokio::test]
async fn a_deploy_refuses_an_upstream_image_the_rules_do_not_allow() {
    let (_council, agent) = pulling_agent(9310, official_images_only()).await;
    let refused = agent
        .enforce_image_signature(app("ghcr.io/evil/miner:1").image.as_deref())
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|reason| reason.contains("ghcr.io/evil/miner:1")),
        "{refused:?}"
    );
    let digest = format!("sha256:{}", "a".repeat(64));
    let allowed = agent
        .enforce_image_signature(app(&format!("nginx:1.27@{digest}")).image.as_deref())
        .await;
    assert_eq!(allowed, Ok(None));
}

/// The rules are for images from outside Pickle.
#[tokio::test]
async fn a_deploy_leaves_pickle_images_to_require_signatures() {
    let (council, agent) = pulling_agent(9311, official_images_only()).await;
    push_manifest(&council, "team/web", "v1", &"5".repeat(64)).await;
    let result = agent
        .enforce_image_signature(app("localhost:5050/team/web:v1").image.as_deref())
        .await;
    assert_eq!(result, Ok(None));
}

/// A process runtime never pulls an image: it refuses image apps (#914). So
/// there's nothing for the upstream rules to judge (decision 5).
#[tokio::test]
async fn upstream_rules_do_not_judge_images_a_process_runtime_never_pulls() {
    let council = catalogue_council(9312).await;
    let mut agent = agent_with_council(council);
    agent.set_trust_policy(official_images_only());
    let result = agent
        .enforce_image_signature(app("registry.example.com/web:1").image.as_deref())
        .await;
    assert_eq!(result, Ok(None));
}

// --- cosign signatures on upstream images at deploy (F03 U3, #361) ---

/// A standalone agent whose runtime pulls images, requiring a cosign
/// signature by `key` on `ghcr.io/acme/*`, reading signatures from the
/// fixture registry (which holds the `.sig` for the fixture digest only).
fn cosign_agent(key: &str) -> (TestAgent, mpsc::Sender<AgentCommand>, CancellationToken) {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    agent.set_trust_policy(crate::config::node::TrustPolicySection {
        upstream: vec![crate::config::node::UpstreamTrustRule {
            pattern: "ghcr.io/acme/*".to_string(),
            require_signatures: true,
            cosign_keys: vec![key.to_string()],
        }],
        ..Default::default()
    });
    let registry: Arc<dyn crate::pickle::upstream::UpstreamRegistry> =
        Arc::new(crate::pickle::cosign::fixture::FixtureRegistry { signed: true });
    agent.set_signature_source(crate::pickle::cosign::SignatureSource::new(
        registry.clone(),
        registry,
    ));
    (agent, tx, shutdown)
}

fn web_config(image: &str) -> Config {
    Config::parse(&format!("[app.web]\nimage = \"{image}\"\n")).unwrap()
}

/// Deploy `image` through the agent loop; the error event's message, if any.
async fn deploy_refusal(key: &str, image: &str) -> Option<String> {
    let (agent, tx, shutdown) = cosign_agent(key);
    let handle = tokio::spawn(async move {
        let mut agent = agent;
        agent.run().await;
    });
    let events = send_deploy(&tx, web_config(image)).await;
    shutdown.cancel();
    let _ = handle.await;
    events.into_iter().find_map(|event| match event {
        ApplyEvent::Error { message, .. } => Some(message),
        _ => None,
    })
}

#[tokio::test]
async fn an_image_signed_by_a_trusted_cosign_key_deploys() {
    use crate::pickle::cosign::fixture::{PUBLIC_KEY, SIGNED_DIGEST};
    let image = format!("ghcr.io/acme/web:1.2@{SIGNED_DIGEST}");
    assert_eq!(deploy_refusal(PUBLIC_KEY, &image).await, None);
}

#[tokio::test]
async fn an_unsigned_image_is_refused_at_deploy_by_name() {
    use crate::pickle::cosign::fixture::PUBLIC_KEY;
    let image = format!("ghcr.io/acme/web:1.2@sha256:{}", "1".repeat(64));
    let refusal = deploy_refusal(PUBLIC_KEY, &image).await.expect("refused");
    assert!(refusal.contains(&image), "{refusal}");
    assert!(refusal.contains("no cosign signature"), "{refusal}");
}

#[tokio::test]
async fn an_image_signed_by_another_key_is_refused_at_deploy_by_name() {
    use crate::pickle::cosign::fixture::{OTHER_KEY, SIGNED_DIGEST};
    let image = format!("ghcr.io/acme/web:1.2@{SIGNED_DIGEST}");
    let refusal = deploy_refusal(OTHER_KEY, &image).await.expect("refused");
    assert!(refusal.contains(&image), "{refusal}");
    assert!(
        refusal.contains("verifies under the trusted keys"),
        "{refusal}"
    );
}

/// A signature covers a digest, so a tag the apply didn't bind can't be
/// checked; the deploy says so rather than guess.
#[tokio::test]
async fn an_unbound_image_under_a_signature_rule_is_refused() {
    use crate::pickle::cosign::fixture::PUBLIC_KEY;
    let refusal = deploy_refusal(PUBLIC_KEY, "ghcr.io/acme/web:1.2")
        .await
        .expect("refused");
    assert!(refusal.contains("ghcr.io/acme/web:1.2"), "{refusal}");
    assert!(refusal.contains("isn't bound"), "{refusal}");
}

/// Images no signature rule names deploy as before.
#[tokio::test]
async fn an_image_outside_the_signature_rules_needs_no_signature() {
    use crate::pickle::cosign::fixture::PUBLIC_KEY;
    assert_eq!(deploy_refusal(PUBLIC_KEY, "nginx:1.27").await, None);
}

#[tokio::test]
async fn shutdown_escalates_to_kill_when_stop_is_ignored() {
    let (_tx, rx) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let grill_handle = grill.clone();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown);
    // Escalation is under test, not the length of the production grace.
    agent.set_shutdown_budget(std::time::Duration::from_millis(200));

    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(basic_config(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    // Pin the instance to Running so stop() is effectively ignored (the
    // process refuses SIGTERM). shutdown_all must escalate to SIGKILL.
    let id = InstanceId("default__web-0".to_string());
    grill_handle.set_state(&id, ContainerState::Running);

    agent.shutdown_all().await;

    let calls = grill_handle.calls();
    assert!(
        calls
            .iter()
            .any(|(op, i)| op == "stop" && i.0 == "default__web-0"),
        "shutdown should SIGTERM first"
    );
    assert!(
        calls
            .iter()
            .any(|(op, i)| op == "kill" && i.0 == "default__web-0"),
        "shutdown should escalate to SIGKILL when the process ignores stop"
    );
}

#[tokio::test]
async fn deploy_command_creates_instances() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    let (created, instances) = expect_complete(&events);
    assert_eq!(created, 1);
    assert_eq!(instances, &["default__web-0"]);

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// #881: a binary the node can't run fails the deploy at once with the
/// reason, and the instance is `failed` with that reason in its status,
/// instead of sitting in `starting` while something retries.
#[tokio::test]
async fn a_refused_launch_fails_the_deploy_and_the_instance_with_its_reason() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    grill.set_refused_launch(Some(crate::grill::LaunchProblem::BinaryNotFound(
        "/opt/ghost/server".into(),
    )));
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    let Some(ApplyEvent::Error { message, .. }) = events.last() else {
        panic!("the deploy must fail: {events:?}");
    };
    assert!(
        message.contains("binary not found: /opt/ghost/server"),
        "{message}"
    );

    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    let instances = result.await.unwrap();
    shutdown.cancel();
    agent_handle.await.unwrap();
    let web = instances
        .iter()
        .find(|instance| instance.app_name == "web")
        .expect("the failed instance stays listed");
    assert_eq!(web.state, "failed");
    assert_eq!(
        web.reason.as_deref(),
        Some("binary not found: /opt/ghost/server")
    );
    assert!(
        !grill.calls().iter().any(|(call, _)| call == "start"),
        "a refused launch must never be started: {:?}",
        grill.calls()
    );
}

/// #905: a binary deleted between the pre-launch check and the owner gate's
/// `exec` fails the deploy and the instance with the gate's reason, as one
/// missing at `create` does, instead of leaving the instance in `starting`.
#[tokio::test]
async fn a_launch_refused_at_exec_fails_the_deploy_and_the_instance_with_its_reason() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    grill.set_refused_start(Some(crate::grill::LaunchProblem::BinaryNotFound(
        "/opt/ghost/server".into(),
    )));
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    let Some(ApplyEvent::Error { message, .. }) = events.last() else {
        panic!("the deploy must fail: {events:?}");
    };
    assert!(
        message.contains("binary not found: /opt/ghost/server"),
        "{message}"
    );

    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    let instances = result.await.unwrap();
    shutdown.cancel();
    agent_handle.await.unwrap();
    let web = instances
        .iter()
        .find(|instance| instance.app_name == "web")
        .expect("the failed instance stays listed");
    assert_eq!(web.state, "failed");
    assert_eq!(
        web.reason.as_deref(),
        Some("binary not found: /opt/ghost/server")
    );
}

/// What an instance looks like after restart ticks the runtime refused.
struct RefusedRestart {
    id: InstanceId,
    state: ContainerState,
    launch_failure: Option<String>,
    retry_pending: bool,
    restart_count: u32,
}

/// The instance after restart ticks that the runtime refused (#905).
async fn restart_refused_by(
    refuse: impl FnOnce(&MockGrill, crate::grill::LaunchProblem),
) -> (RefusedRestart, MockGrill) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    // The binary vanishes while the app runs, then the app exits.
    refuse(
        &grill,
        crate::grill::LaunchProblem::BinaryNotFound("/opt/ghost/server".into()),
    );
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    // Later ticks must not spend the restart budget on it.
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    let refused = RefusedRestart {
        id: id.clone(),
        state: instance.state,
        launch_failure: instance.launch_failure.clone(),
        retry_pending: instance.retry_pending,
        restart_count: instance.restart_count,
    };
    (refused, grill)
}

/// #905: a restart the runtime refuses at `create` because the binary has
/// gone is terminal, with the reason, as a fresh deploy's is. It doesn't
/// spend the restart budget and end `Failed` without saying why.
#[tokio::test]
async fn a_restart_after_the_binary_vanished_fails_at_once_with_binary_not_found() {
    let (instance, grill) =
        restart_refused_by(|grill, problem| grill.set_refused_launch(Some(problem))).await;
    assert_eq!(instance.state, ContainerState::Failed);
    assert_eq!(
        instance.launch_failure.as_deref(),
        Some("binary not found: /opt/ghost/server")
    );
    assert!(!instance.retry_pending, "a refused launch is not retried");
    assert_eq!(
        instance.restart_count, 1,
        "one attempt, not the whole budget"
    );
    let creates = grill
        .calls()
        .iter()
        .filter(|(call, id)| call == "create" && id == &instance.id)
        .count();
    assert_eq!(creates, 2, "the deploy's create and one restart's");
}

/// #905: a restart whose `exec` the owner gate reports failed is terminal
/// with the reason too.
#[tokio::test]
async fn a_restart_refused_at_exec_fails_at_once_with_binary_not_found() {
    let (instance, _grill) =
        restart_refused_by(|grill, problem| grill.set_refused_start(Some(problem))).await;
    assert_eq!(instance.state, ContainerState::Failed);
    assert_eq!(
        instance.launch_failure.as_deref(),
        Some("binary not found: /opt/ghost/server")
    );
    assert!(!instance.retry_pending, "a refused launch is not retried");
    assert_eq!(
        instance.restart_count, 1,
        "one attempt, not the whole budget"
    );
}

/// DEP4/codex-M3: a deploy that blocks on a slow image pull must not
/// wedge the command loop. While one deploy is stuck inside `create`,
/// a `Status` command on the running loop still answers promptly. With
/// the old serial deploy (awaited inline in the command arm) this
/// `Status` could not be serviced until the pull finished.
#[tokio::test]
async fn slow_health_probe_does_not_block_status_or_shutdown() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        let _ = started_tx.send(());
        std::future::pending::<()>().await;
    });
    let (mut agent, tx, shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let task = tokio::spawn(async move { agent.run().await });
    // The probe's own timeout is far past the bounds below, so a loop that
    // waited for the probe fails them however slow the host is (#2801).
    let config = Config::parse(&format!(
        r#"[app.web]
image = "test:v1"
port = {port}
[app.web.health]
path = "/health"
timeout = 60
interval = 1
"#
    ))
    .unwrap();
    send_deploy(&tx, config).await;
    tokio::time::timeout(std::time::Duration::from_secs(30), started_rx)
        .await
        .unwrap()
        .unwrap();
    let (response, received) = tokio::sync::oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), received).await;
    shutdown.cancel();
    let mut task = task;
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(10), &mut task).await;
    task.abort();
    server.abort();
    assert!(
        status.is_ok(),
        "a slow health probe blocked the command loop"
    );
    assert!(stopped.is_ok(), "a slow health probe blocked shutdown");
}

/// A cluster agent whose report-worker end of the snapshot channel stays
/// with the test, so a test can ask for snapshots as the worker does.
fn test_cluster_agent_with_snapshots() -> (
    TestAgent,
    mpsc::Sender<AgentCommand>,
    mpsc::Sender<CollectSnapshotRequest>,
    CancellationToken,
    MockGrill,
) {
    let (_membership_tx, membership_rx) = tokio::sync::watch::channel(Vec::new());
    let (snapshot_tx, snapshot_rx) = mpsc::channel(16);
    let (command_tx, command_rx) = mpsc::channel(64);
    let shutdown = CancellationToken::new();
    let cluster = ClusterHandle {
        local_node_id: crate::meat::NodeId::new("test"),
        membership_rx,
        raft_metrics_rx: None,
        council: None,
        snapshot_rx,
        report_wake: Default::default(),
        wrapping_ikm: None,
        partition_blocklists: PartitionBlocklists::default(),
        crl_handle: Default::default(),
    };
    let grill = MockGrill::new();
    let mut agent = BunAgent::with_cluster(
        grill.clone(),
        PortAllocator::new(30000, 31000),
        command_rx,
        shutdown.clone(),
        cluster,
        "test".to_string(),
    );
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    agent.set_stop_confirmation_timeout(TEST_STOP_CONFIRMATION_TIMEOUT);
    let agent = TestAgent {
        agent,
        _volumes: volumes,
    };
    (agent, command_tx, snapshot_tx, shutdown, grill)
}

async fn stop_agent_task(shutdown: CancellationToken, mut task: tokio::task::JoinHandle<()>) {
    shutdown.cancel();
    if tokio::time::timeout(std::time::Duration::from_secs(10), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

/// V02 final tier: during the `relish test` pulse the loop always had
/// work waiting, and the report worker's snapshot request sat behind all
/// of it. It missed its two-second deadline for over a minute, the leader
/// called the node stale, and healthy apps moved off it. A report must
/// wait for at most the one piece of work already running.
#[tokio::test]
async fn snapshot_request_is_answered_before_a_backlog_of_slow_commands() {
    let (mut agent, tx, snapshot_tx, shutdown, grill) = test_cluster_agent_with_snapshots();
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 3\n",
    ))
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    // Three pid reads per Status at 100 ms each: twenty queued Status
    // commands are six seconds of loop work.
    grill.set_pid_delay(Some(std::time::Duration::from_millis(100)));
    let mut replies = Vec::new();
    for _ in 0..20 {
        let (response, reply) = oneshot::channel();
        tx.send(AgentCommand::Status { response }).await.unwrap();
        replies.push(reply);
    }
    let task = tokio::spawn(async move { agent.run().await });
    // Let the loop start on the backlog before the worker asks.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    // Count the statuses answered around the snapshot instead of timing
    // it, so a slow host can't fail it (#2955).
    let answered_before = take_answered(&mut replies);
    let (response, snapshot) = oneshot::channel();
    snapshot_tx
        .send(CollectSnapshotRequest { response })
        .await
        .unwrap();
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(30), snapshot)
        .await
        .expect("the snapshot was never answered")
        .unwrap();
    let answered_meanwhile = take_answered(&mut replies);
    assert_eq!(snapshot.instances.len(), 3);
    // The status already running finishes first; one more if the send
    // itself yielded to the loop.
    assert!(
        answered_meanwhile <= 2,
        "the snapshot waited behind {answered_meanwhile} statuses ({answered_before} were \
         answered before it was asked for)"
    );
    for reply in replies {
        tokio::time::timeout(std::time::Duration::from_secs(30), reply)
            .await
            .unwrap()
            .unwrap();
    }
    stop_agent_task(shutdown, task).await;
}

/// #3374: the running loop wakes the reporting worker once an instance it
/// deployed serves, and a planned stop wakes nobody.
#[tokio::test]
async fn the_loop_wakes_the_report_worker_when_an_app_starts_serving() {
    let (agent, tx, snapshot_tx, shutdown, _grill) = test_cluster_agent_with_snapshots();
    let wake = Arc::clone(&agent.cluster.as_ref().unwrap().report_wake);
    let mut agent = agent;
    let task = tokio::spawn(async move { agent.run().await });
    let config = Config::parse(&listening("[app.web]\nimage = 'web:v1'\nport = 8080\n")).unwrap();
    let (events, mut received) = mpsc::channel(256);
    tx.send(AgentCommand::Deploy { config, events })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), wake.notified())
        .await
        .expect("nothing woke the report worker");
    let (response, snapshot) = oneshot::channel();
    snapshot_tx
        .send(CollectSnapshotRequest { response })
        .await
        .unwrap();
    let snapshot = snapshot.await.unwrap();
    assert_eq!(
        snapshot.instances[0].container_state,
        ContainerState::Running,
        "the worker was woken before there was news"
    );
    while received.recv().await.is_some() {}

    let (response, stopped) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    stopped.await.unwrap().unwrap();
    let woken = tokio::time::timeout(std::time::Duration::from_millis(50), wake.notified()).await;
    assert!(woken.is_err(), "a planned stop woke the report worker");
    stop_agent_task(shutdown, task).await;
}

/// Drop the replies that have arrived from `replies` and count them.
fn take_answered<T>(replies: &mut Vec<oneshot::Receiver<T>>) -> usize {
    let before = replies.len();
    replies.retain_mut(|reply| {
        matches!(
            reply.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    });
    before - replies.len()
}

/// A request the worker already gave up on has nobody to answer. Building
/// it anyway (an inventory read of up to a second each) only pushed the
/// next live request further past its deadline.
#[tokio::test]
async fn abandoned_snapshot_requests_are_not_built() {
    let (agent, _tx, snapshot_tx, shutdown, grill) = test_cluster_agent_with_snapshots();
    let mut agent = agent;
    grill.set_inventory_delay(Some(std::time::Duration::from_secs(5)));
    for _ in 0..3 {
        let (response, abandoned) = oneshot::channel();
        drop(abandoned);
        snapshot_tx
            .send(CollectSnapshotRequest { response })
            .await
            .unwrap();
    }
    let (response, live) = oneshot::channel();
    snapshot_tx
        .send(CollectSnapshotRequest { response })
        .await
        .unwrap();
    let reads_before = grill.inventory_reads();
    let task = tokio::spawn(async move { agent.run().await });
    // The live request costs one bounded (1 s) inventory read; each
    // abandoned one built first would add another. Count the reads rather
    // than time the answer, so a slow host can't fail it (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), live)
        .await
        .expect("the live snapshot request was never answered")
        .unwrap();
    let reads = grill.inventory_reads() - reads_before;
    stop_agent_task(shutdown, task).await;
    assert_eq!(
        reads, 1,
        "abandoned requests were built before the live one"
    );
}

/// V02 soak: a node killed with `kill_containers` comes back with every
/// replica waiting for its restart, and each health tick spends a few
/// hundred milliseconds per replica on runtime cleanup it cannot finish
/// yet. Ticks then run back to back. Commands queued behind one of those
/// ticks (a fault clear, the leader's fence, the consumer view that would
/// let the restarts finish) must be answered before the next tick starts,
/// not raced against it one coin toss at a time.
#[tokio::test]
async fn queued_commands_are_answered_before_the_next_slow_health_tick() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 3\n",
    ))
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let ids: Vec<InstanceId> = agent
        .supervisor
        .list_instances()
        .iter()
        .map(|instance| instance.id.clone())
        .collect();
    assert_eq!(ids.len(), 3);
    for id in &ids {
        let instance = agent.supervisor.get_instance_mut(id).unwrap();
        instance.state = ContainerState::Pending;
        instance.restart_count = 1;
    }
    // Each pending restart spends 400 ms failing to clean up its old
    // runtime, so every tick lasts 1.2 s: longer than the 1 s interval.
    const PER_RESTART: std::time::Duration = std::time::Duration::from_millis(400);
    grill.set_kill_delay(Some(PER_RESTART));
    grill.set_fail_kill(true);
    let kills = |grill: &MockGrill| {
        grill
            .calls()
            .iter()
            .filter(|(operation, _)| operation == "kill")
            .count()
    };
    let task = tokio::spawn(async move { agent.run().await });
    // Wait until a slow tick is under way, so the commands queue behind it.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while kills(&grill) < ids.len() + 1 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let kills_when_queued = kills(&grill);
    let mut replies = Vec::new();
    for _ in 0..8 {
        let (response, reply) = oneshot::channel();
        tx.send(AgentCommand::Status { response }).await.unwrap();
        replies.push(reply);
    }
    for reply in replies {
        tokio::time::timeout(std::time::Duration::from_secs(30), reply)
            .await
            .unwrap()
            .unwrap();
    }
    let kills_while_queued = kills(&grill) - kills_when_queued;
    shutdown.cancel();
    let mut task = task;
    if tokio::time::timeout(std::time::Duration::from_secs(10), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
    // At most the rest of the tick that was already running.
    assert!(
        kills_while_queued <= ids.len(),
        "{kills_while_queued} restart cleanups ran while 8 commands waited: \
             later health ticks overtook queued commands"
    );
}

/// Put `count` replicas into a pending restart whose runtime cleanup
/// spends `per_restart` and then fails, as after `kill_containers`.
async fn slow_pending_restarts(
    count: u32,
    per_restart: std::time::Duration,
) -> (TestAgent, MockGrill, Vec<InstanceId>) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(&format!(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = {count}\n"
    )))
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let ids: Vec<InstanceId> = agent
        .supervisor
        .list_instances()
        .iter()
        .map(|instance| instance.id.clone())
        .collect();
    for id in &ids {
        let instance = agent.supervisor.get_instance_mut(id).unwrap();
        instance.state = ContainerState::Pending;
        instance.restart_count = 1;
    }
    grill.set_kill_delay(Some(per_restart));
    grill.set_fail_kill(true);
    (agent, grill, ids)
}

fn kills_per_instance(grill: &MockGrill) -> std::collections::HashMap<InstanceId, usize> {
    let mut kills = std::collections::HashMap::new();
    for (operation, id) in grill.calls() {
        if operation == "kill" {
            *kills.entry(id).or_insert(0) += 1;
        }
    }
    kills
}

/// PR #260's journal: every pending restart spends ~400 ms on cleanup it
/// can't finish yet, and one tick walked all of them. Eight of them made
/// one tick 3.2 s long, and every command queued behind it waited that
/// long. A tick now only starts restarts: their kills run in tasks, and
/// no more than `RESTARTS_IN_FLIGHT_LIMIT` run at once.
#[tokio::test]
async fn one_tick_starts_restarts_without_waiting_for_their_runtime() {
    const PER_RESTART: std::time::Duration = std::time::Duration::from_millis(400);
    let count = restarts::RESTARTS_IN_FLIGHT_LIMIT as u32 + 4;
    let (mut agent, grill, ids) = slow_pending_restarts(count, PER_RESTART).await;
    // Hold every kill until the tick is over, so a tick that awaits one
    // never ends, whatever the host's speed (#2955).
    grill.block_kills();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        agent.drive_pending_restarts(),
    )
    .await
    .unwrap_or_else(|_| {
        panic!(
            "one tick waited for a kill while starting {} pending restarts",
            ids.len()
        )
    });
    assert_eq!(
        agent.restarts.len(),
        restarts::RESTARTS_IN_FLIGHT_LIMIT,
        "the tick didn't stop at the in-flight limit"
    );
    grill.release_kills(ids.len());
    agent.settle_restart_steps().await;
}

/// A tick that stops at the limit must not keep retrying the same few
/// restarts: the next tick carries on where the last one stopped, so
/// every pending restart gets its turn.
#[tokio::test]
async fn bounded_ticks_rotate_through_every_pending_restart() {
    const PER_RESTART: std::time::Duration = std::time::Duration::from_millis(100);
    let count = restarts::RESTARTS_IN_FLIGHT_LIMIT as u32 + 4;
    let (mut agent, grill, ids) = slow_pending_restarts(count, PER_RESTART).await;
    for _ in 0..3 {
        agent.drive_pending_restarts().await;
        agent.settle_restart_steps().await;
    }
    let kills = kills_per_instance(&grill);
    for id in &ids {
        assert!(
            kills.get(id).copied().unwrap_or(0) >= 1,
            "{id} never got a restart attempt: {kills:?}"
        );
    }
    let most = kills.values().copied().max().unwrap();
    let least = kills.values().copied().min().unwrap();
    assert!(
        most - least <= 1,
        "restart attempts were not shared fairly: {kills:?}"
    );
}

/// Callers that ask for status again as soon as they get an answer, the
/// way `relish test` cases poll every node while they wait for a replica.
/// Together they keep the agent's command queue from ever emptying.
fn spawn_status_pollers(
    tx: &mpsc::Sender<AgentCommand>,
    count: usize,
    stop: &CancellationToken,
) -> Vec<tokio::task::JoinHandle<()>> {
    (0..count)
        .map(|_| {
            let tx = tx.clone();
            let stop = stop.clone();
            tokio::spawn(async move {
                while !stop.is_cancelled() {
                    let (response, reply) = oneshot::channel();
                    if tx.send(AgentCommand::Status { response }).await.is_err() {
                        break;
                    }
                    let _ = reply.await;
                }
            })
        })
        .collect()
}

async fn stop_agent_and_pollers(
    shutdown: CancellationToken,
    pollers_stop: CancellationToken,
    pollers: Vec<tokio::task::JoinHandle<()>>,
    mut task: tokio::task::JoinHandle<()>,
) {
    pollers_stop.cancel();
    shutdown.cancel();
    for poller in pollers {
        poller.abort();
    }
    if tokio::time::timeout(std::time::Duration::from_secs(10), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

/// V02 soak, candidate 11: after the leader's bun was killed, the soak's
/// apps piled onto one node and the bin-packer put every `relish test`
/// workload there too. The cases polled that node's status without pause,
/// so a command always waited. The loop served commands before deploy
/// steps, so the deploy worker's first step never ran: no instance
/// appeared for 300 s, pulse after pulse, while status kept answering.
#[tokio::test]
async fn deploy_steps_progress_while_status_queries_keep_the_queue_busy() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let resident = Config::parse("[app.resident]\nimage = 'resident:v1'\nreplicas = 2\n").unwrap();
    expect_complete(&drain_deploy(&mut agent, resident).await);
    // Every status answer reads each instance's runtime.
    grill.set_pid_delay(Some(std::time::Duration::from_millis(20)));
    let task = tokio::spawn(async move { agent.run().await });
    let pollers_stop = CancellationToken::new();
    let pollers = spawn_status_pollers(&tx, 4, &pollers_stop);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let (events, mut received) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config: Config::parse("[app.fresh]\nimage = 'fresh:v1'\n").unwrap(),
        events,
    })
    .await
    .unwrap();
    // Starved steps never finish, so the bound only has to catch a stall,
    // under nextest's 60 s kill; a busy host's slow deploy isn't one (#2955).
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(45), async {
        while let Some(event) = received.recv().await {
            match event {
                ApplyEvent::Complete { .. } => return Ok(()),
                ApplyEvent::Error { message, .. } => return Err(message),
                _ => {}
            }
        }
        Err("the deploy's event stream closed without an outcome".to_string())
    })
    .await;
    stop_agent_and_pollers(shutdown, pollers_stop, pollers, task).await;

    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(message)) => panic!("the deploy failed: {message}"),
        Err(_) => panic!(
            "the deploy made no progress in 45 s while status queries kept \
                 the command queue busy: its steps were starved"
        ),
    }
}

/// The same flood must not stop the health tick either. In the soak a
/// test workload sat in health-wait for the whole case deadline: its
/// probes run from the tick, and the tick only ran when no command
/// waited. Restarts, retirements and health checks all live there.
#[tokio::test]
async fn health_tick_runs_while_status_queries_keep_the_queue_busy() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let config = Config::parse("[app.web]\nimage = 'web:v1'\n").unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    grill.set_pid_delay(Some(std::time::Duration::from_millis(20)));
    let task = tokio::spawn(async move { agent.run().await });
    let pollers_stop = CancellationToken::new();
    let pollers = spawn_status_pollers(&tx, 4, &pollers_stop);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // A replica dies. Only the health tick notices and restarts it.
    let starts = |grill: &MockGrill| {
        grill
            .calls()
            .iter()
            .filter(|(operation, _)| operation == "start")
            .count()
    };
    let starts_before = starts(&grill);
    let id = InstanceId("default__web-0".to_string());
    grill.set_state(&id, ContainerState::Stopped);
    grill.set_exit_code(&id, Some(1));
    // A hang guard only: the failure is a tick that never runs, and a busy host
    // stretches the restart backoff and the polls (#2955).
    let restarted = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while starts(&grill) == starts_before {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    stop_agent_and_pollers(shutdown, pollers_stop, pollers, task).await;

    assert!(
        restarted.is_ok(),
        "no health tick ran for 30 s while status queries kept the command \
             queue busy: the dead replica was never restarted"
    );
}

#[tokio::test]
async fn slow_deploy_does_not_block_the_command_loop() {
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let grill_handle = grill.clone();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let handle = tokio::spawn(async move { agent.run().await });

    // Hold create() at a deterministic barrier, simulating a slow image
    // pull without making the test wait for wall-clock time.
    grill_handle.block_creates();
    let (ev_tx, _ev_rx) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config: basic_config(),
        events: ev_tx,
    })
    .await
    .unwrap();

    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        grill_handle.wait_for_creates(1),
    )
    .await
    .expect("deploy never entered create");

    // A Status command must round-trip while create() is still held. If
    // the loop were blocked inside create() this would never be answered:
    // the barrier opens only after the check, so the bound only has to
    // outlast a loaded host, not race a pull (#2801).
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let answered = tokio::time::timeout(std::time::Duration::from_secs(10), resp_rx).await;
    assert!(
        answered.is_ok(),
        "status was not answered while a slow deploy was in flight — the deploy blocked the loop"
    );

    grill_handle.release_creates(1);
    shutdown.cancel();
    let _ = handle.await;
}

#[tokio::test]
async fn cancellation_waits_for_in_flight_create_before_releasing_ownership() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let task = tokio::spawn(async move { agent.run().await });
    grill.block_creates();
    let (events, mut stream) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config: basic_config(),
        events,
    })
    .await
    .unwrap();
    let ApplyEvent::Accepted { operation_id } = stream.recv().await.unwrap() else {
        panic!("no ID")
    };
    // The create is held until the test releases it, so these bounds only
    // catch a hang (#2955).
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        grill.wait_for_creates(1),
    )
    .await
    .unwrap();
    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::CancelDeploy {
        operation_id: operation_id.clone().into(),
        response,
    })
    .await
    .unwrap();
    let receipt = result.await.unwrap().unwrap();
    assert!(receipt.cancellation_requested_at.is_some());
    assert!(receipt.outcome.is_none());
    let conflict = send_deploy(&tx, basic_config()).await;
    assert!(conflict.iter().any(
        |event| matches!(event, ApplyEvent::Error { message, .. } if message.contains(&operation_id))
    ));
    grill.release_creates(1);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while stream.recv().await.is_some() {}
    })
    .await
    .unwrap();
    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::DeployOperations { response })
        .await
        .unwrap();
    assert_eq!(
        result.await.unwrap().history[0].outcome,
        Some(crate::bun::deploy_operations::DeployOperationOutcome::Cancelled)
    );
    expect_complete(&send_deploy(&tx, basic_config()).await);
    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn cancellation_interrupts_health_wait_and_holds_ownership_through_rollback() {
    for strategy in ["rolling", "blue-green"] {
        let port = spawn_health_responder(500).await;
        let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
        let task = tokio::spawn(async move { agent.run().await });
        expect_complete(&send_deploy(&tx, no_health_config(port)).await);
        let mut config = health_gated_config(port, strategy);
        config
            .app
            .get_mut("web")
            .unwrap()
            .deploy
            .as_mut()
            .unwrap()
            .health_timeout = Some("30s".into());
        let (events, mut stream) = mpsc::channel(64);
        tx.send(AgentCommand::Deploy { config, events })
            .await
            .unwrap();
        let ApplyEvent::Accepted { operation_id } = stream.recv().await.unwrap() else {
            panic!("no ID")
        };
        let canary = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
        // Hang guards only (#2955), except the kill's: an uninterrupted health
        // wait kills at its 30 s timeout, so that bound stays under it.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !grill
                .calls()
                .iter()
                .any(|(call, id)| call == "start" && id == &canary)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        grill.block_kills();
        let (response, result) = oneshot::channel();
        tx.send(AgentCommand::CancelDeploy {
            operation_id: operation_id.clone().into(),
            response,
        })
        .await
        .unwrap();
        assert!(
            result
                .await
                .unwrap()
                .unwrap()
                .cancellation_requested_at
                .is_some()
        );
        tokio::time::timeout(std::time::Duration::from_secs(15), grill.wait_for_kills(1))
            .await
            .expect("cancellation did not interrupt the 30-second health wait");
        let (response, result) = oneshot::channel();
        tx.send(AgentCommand::DeployOperations { response })
            .await
            .unwrap();
        let snapshot = result.await.unwrap();
        grill.release_kills(1);
        assert!(
            snapshot
                .active_deploys
                .iter()
                .any(|op| op.id.as_str() == operation_id)
        );
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while stream.recv().await.is_some() {}
        })
        .await
        .unwrap();
        let (response, result) = oneshot::channel();
        tx.send(AgentCommand::DeployOperations { response })
            .await
            .unwrap();
        assert_eq!(
            result.await.unwrap().history[0].outcome,
            Some(crate::bun::deploy_operations::DeployOperationOutcome::Cancelled)
        );
        expect_complete(&send_deploy(&tx, no_health_config(port)).await);
        shutdown.cancel();
        task.await.unwrap();
    }
}

#[tokio::test]
async fn failed_deploy_keeps_target_ownership_until_rollback_finishes() {
    for strategy in ["rolling", "blue-green"] {
        let port = spawn_health_responder(500).await;
        let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
        let task = tokio::spawn(async move { agent.run().await });
        expect_complete(&send_deploy(&tx, no_health_config(port)).await);
        grill.block_kills();
        let (events, mut event_rx) = mpsc::channel(64);
        tx.send(AgentCommand::Deploy {
            config: health_gated_config(port, strategy),
            events,
        })
        .await
        .unwrap();
        let operation_id = match event_rx.recv().await.unwrap() {
            ApplyEvent::Accepted { operation_id } => operation_id,
            event => panic!("expected acceptance, got {event:?}"),
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(event) = event_rx.recv().await {
                if matches!(event, ApplyEvent::Error { .. }) {
                    break;
                }
            }
            grill.wait_for_kills(1).await;
        })
        .await
        .expect("failed replacement did not enter cleanup");
        let (response, result) = oneshot::channel();
        tx.send(AgentCommand::DeployOperations { response })
            .await
            .unwrap();
        let snapshot = result.await.unwrap();
        // Release the fixture even when the assertion below fails.
        grill.release_kills(1);
        assert!(
            snapshot
                .active_deploys
                .iter()
                .any(|op| op.id.as_str() == operation_id),
            "{strategy} released target ownership while rollback still owned its runtime mutation"
        );
        assert!(
            !snapshot
                .history
                .iter()
                .any(|op| op.id.as_str() == operation_id)
        );
        while event_rx.recv().await.is_some() {}
        let (response, result) = oneshot::channel();
        tx.send(AgentCommand::DeployOperations { response })
            .await
            .unwrap();
        let snapshot = result.await.unwrap();
        assert_eq!(
            snapshot
                .history
                .iter()
                .find(|op| op.id.as_str() == operation_id)
                .unwrap()
                .outcome,
            Some(crate::bun::deploy_operations::DeployOperationOutcome::Failed)
        );
        expect_complete(&send_deploy(&tx, no_health_config(port)).await);
        shutdown.cancel();
        task.await.unwrap();
    }
}

#[tokio::test]
async fn stalled_event_consumer_cannot_pin_deployment_ownership() {
    let (mut agent, tx, shutdown, _) = test_agent_with_grill();
    let task = tokio::spawn(async move { agent.run().await });
    // Acceptance fills this queue. Keep its receiver alive without reading.
    let (events, _event_rx) = mpsc::channel(1);
    tx.send(AgentCommand::Deploy {
        config: basic_config(),
        events,
    })
    .await
    .unwrap();
    // Nobody reads the event queue, so backpressure would pin the deploy for
    // good: the bound only catches that hang (#2955).
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let (response, result) = oneshot::channel();
            tx.send(AgentCommand::DeployOperations { response })
                .await
                .unwrap();
            let snapshot = result.await.unwrap();
            if let Some(operation) = snapshot.history.first() {
                break operation.outcome;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    shutdown.cancel();
    task.await.unwrap();
    assert_eq!(
        outcome.expect("client backpressure prevented terminal history"),
        Some(crate::bun::deploy_operations::DeployOperationOutcome::Completed)
    );
}

#[tokio::test]
async fn deploy_operations_track_live_phase_conflicts_and_disconnected_clients() {
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let grill_handle = grill.clone();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let handle = tokio::spawn(async move { agent.run().await });

    grill_handle.block_creates();
    let (events, mut event_rx) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config: basic_config(),
        events,
    })
    .await
    .unwrap();
    let operation_id = match event_rx.recv().await.unwrap() {
        ApplyEvent::Accepted { operation_id } => operation_id,
        event => panic!("first event was not acceptance: {event:?}"),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        grill_handle.wait_for_creates(1),
    )
    .await
    .expect("deploy never entered create");

    let (snapshot_tx, snapshot_rx) = oneshot::channel();
    tx.send(AgentCommand::DeployOperations {
        response: snapshot_tx,
    })
    .await
    .unwrap();
    let snapshot = snapshot_rx.await.unwrap();
    assert_eq!(snapshot.active_deploys.len(), 1);
    let active = &snapshot.active_deploys[0];
    assert_eq!(active.id.as_str(), operation_id);
    assert_eq!(
        active.phase,
        crate::bun::deploy_operations::DeployOperationPhase::DeployingApps
    );
    assert_eq!(
        active
            .current_target
            .as_ref()
            .map(|target| target.name.as_str()),
        Some("web")
    );

    let (conflict_events, mut conflict_rx) = mpsc::channel(8);
    tx.send(AgentCommand::Deploy {
        config: basic_config(),
        events: conflict_events,
    })
    .await
    .unwrap();
    match conflict_rx.recv().await.unwrap() {
        ApplyEvent::Error { message, .. } => {
            assert!(message.contains(&operation_id));
            assert!(message.contains("already being changed"));
        }
        event => panic!("overlapping deploy was not refused: {event:?}"),
    }

    // Losing the SSE consumer must not lose the operation outcome.
    drop(event_rx);
    grill_handle.release_creates(1);
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let (snapshot_tx, snapshot_rx) = oneshot::channel();
            tx.send(AgentCommand::DeployOperations {
                response: snapshot_tx,
            })
            .await
            .unwrap();
            let snapshot = snapshot_rx.await.unwrap();
            if let Some(operation) = snapshot
                .history
                .into_iter()
                .find(|operation| operation.id.as_str() == operation_id)
            {
                break operation;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deploy never reached terminal operation history");
    assert_eq!(
        terminal.outcome,
        Some(crate::bun::deploy_operations::DeployOperationOutcome::Completed)
    );
    assert!(terminal.finished_at.is_some());
    assert!(terminal.finished_at.unwrap() >= terminal.started_at);

    shutdown.cancel();
    let _ = handle.await;
}

/// DEP4/codex-M3: two concurrent deploys interleave rather than
/// serialise. With both apps' create() sleeping, the second deploy's
/// first grill call happens before the first deploy's create returns —
/// impossible if deploys ran one-after-another on the command loop.
#[tokio::test]
async fn concurrent_deploys_interleave() {
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = MockGrill::new();
    let grill_handle = grill.clone();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    let handle = tokio::spawn(async move { agent.run().await });

    grill_handle.block_creates();

    let config_a = Config::parse("[app.alpha]\nimage = \"a:v1\"\n").unwrap();
    let config_b = Config::parse("[app.beta]\nimage = \"b:v1\"\n").unwrap();

    let (ev_a, _ra) = mpsc::channel(64);
    let (ev_b, _rb) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config: config_a,
        events: ev_a,
    })
    .await
    .unwrap();
    tx.send(AgentCommand::Deploy {
        config: config_b,
        events: ev_b,
    })
    .await
    .unwrap();

    // If deploys were serial, the first blocked create would prevent the
    // second from ever reaching this barrier, so the bound only has to
    // outlast a loaded host (#2801).
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        grill_handle.wait_for_creates(2),
    )
    .await
    .expect("both deploys did not enter create concurrently");

    let created: std::collections::HashSet<String> = grill_handle
        .calls()
        .into_iter()
        .filter(|(op, _)| op == "create")
        .map(|(_, id)| id.0)
        .collect();
    assert!(
        created.contains("default__alpha-0") && created.contains("default__beta-0"),
        "both deploys should be in flight together, got: {created:?}"
    );

    grill_handle.release_creates(2);
    shutdown.cancel();
    let _ = handle.await;
}

#[test]
fn probe_host_prefers_container_ip() {
    assert_eq!(probe_host(None), "127.0.0.1");
    assert_eq!(
        probe_host(Some(std::net::Ipv4Addr::new(10, 0, 2, 2))),
        "10.0.2.2"
    );
}

/// Let `agent` run host workloads: `script` apps through `/bin/sh`, and
/// `exec` apps for each of `binaries`, unisolated. The process runtime runs
/// nothing else (#914), so every real-process test here needs it.
fn allow_host_workloads<G: Grill + Clone + 'static>(
    agent: &mut BunAgent<G>,
    binaries: &[&std::path::Path],
) {
    let mut allowed_binaries = vec![std::path::PathBuf::from("/bin/sh")];
    allowed_binaries.extend(binaries.iter().map(|binary| binary.to_path_buf()));
    agent
        .supervisor
        .set_process_config(crate::config::process_workloads::ProcessWorkloadsConfig {
            allowed_binaries,
            mount_isolation: false,
        });
}

#[tokio::test]
async fn container_logs_forwarded_to_log_sink() {
    // Use a real ProcessGrill so follow_logs actually streams output.
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = crate::grill::process::ProcessGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    allow_host_workloads(&mut agent, &[]);

    let (log_tx, mut log_rx) = mpsc::channel(64);
    agent.set_log_sink(log_tx, Default::default());
    let handle = tokio::spawn(async move { agent.run().await });

    let config = Config::parse("[app.printer]\nscript = \"echo hello-logs\"\n").unwrap();
    let _ = send_deploy(&tx, config).await;

    // The per-instance forwarder should stream the echoed line into the sink.
    let record = tokio::time::timeout(std::time::Duration::from_secs(5), log_rx.recv())
        .await
        .expect("timed out waiting for a forwarded log record")
        .expect("log channel closed");
    assert_eq!(record.app, "printer");
    assert_eq!(record.line, "hello-logs");

    shutdown.cancel();
    let _ = handle.await;
}

#[tokio::test]
async fn crashed_app_without_health_check_is_restarted() {
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = crate::grill::process::ProcessGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    allow_host_workloads(&mut agent, &[]);
    let handle = tokio::spawn(async move { agent.run().await });

    // An app with no health check whose process exits immediately. Nothing
    // probes it, so only crash detection can notice and restart it.
    let config = Config::parse("[app.crasher]\nscript = \"true\"\n").unwrap();
    let _ = send_deploy(&tx, config).await;

    let crasher = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
            tx.send(AgentCommand::Status { response: resp_tx })
                .await
                .unwrap();
            if let Some(crasher) = resp_rx
                .await
                .unwrap()
                .into_iter()
                .find(|status| status.app_name == "crasher" && status.restart_count > 0)
            {
                return crasher;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("crashed app was not restarted");
    assert!(
        crasher.restart_count > 0,
        "crashed app was never restarted (state: {})",
        crasher.state
    );

    shutdown.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), handle).await;
}

#[tokio::test]
async fn redeploy_registers_backends_health_and_port() {
    // The rolling gate (M5) probes the app's health endpoint before the
    // redeploy may complete, so give it one that answers 200.
    let port = spawn_health_responder(200).await;
    let (_tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = crate::grill::process::ProcessGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let volumes = tempfile::tempdir().unwrap();
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown);
    agent.set_volumes_dir(volumes.path().to_path_buf());
    allow_host_workloads(&mut agent, &[]);

    let config = Config::parse(&format!(
            "[app.web]\nscript = \"exec sleep 60\"\nport = {port}\n\n[app.web.health]\npath = \"/healthz\"\n\n[app.web.deploy]\nhealth_timeout = \"5s\"\n",
        ))
        .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);

    // Fresh deploy, then redeploy (existing instances → rolling path).
    agent.deploy(config.clone(), &ev_tx).await;
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    // The service must have backends after the redeploy (was left empty).
    let entry = agent
        .service_map
        .resolve(&crate::onion::service_id::ServiceId::new("default", "web"))
        .expect("web missing from service map");
    assert!(
        !entry.backends.is_empty(),
        "redeploy left the service with zero backends"
    );

    // A redeployed instance keeps its port and health-check registration.
    let inst = agent
        .supervisor
        .list_instances()
        .into_iter()
        .find(|i| i.app_name == "web")
        .expect("no web instance after redeploy");
    assert!(inst.host_port.is_some(), "redeploy dropped the host port");
    assert!(
        inst.health_config.is_some(),
        "redeploy dropped the health check"
    );

    agent.stop_app("web", "default").await.unwrap();
}

async fn restart_preserves_uncertain_cleanup(inject: fn(&MockGrill)) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    let directory = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(directory.path().join("volumes"));
    let records = directory.path().join("instances");
    agent.set_records_dir(records.clone());
    let config = Config::parse(&listening(
        "[app.restart]\nimage = \"mock:image\"\nport = 8080\n",
    ))
    .unwrap();
    let (events, _received) = mpsc::channel(256);
    agent.deploy(config, &events).await;
    agent.settle_tcp_checks().await;
    assert_eq!(
        agent.supervisor.list_instances()[0].state,
        ContainerState::Running
    );
    let id = agent.supervisor.list_instances()[0].id.clone();
    let port = agent.supervisor.get_instance(&id).unwrap().host_port;
    assert!(port.is_some());
    std::fs::create_dir_all(&records).unwrap();
    let record = crate::grill::records::record_path(&records, &id.0);
    std::fs::write(&record, "retained ownership").unwrap();
    agent.supervisor.get_instance_mut(&id).unwrap().state = ContainerState::Unhealthy;
    assert!(
        agent
            .supervisor
            .maybe_restart(&id, Instant::now())
            .await
            .unwrap()
    );
    let before = grill.calls().len();
    inject(&grill);
    tokio::time::timeout(
        std::time::Duration::from_secs(6),
        agent.drive_pending_restarts_to_completion(),
    )
    .await
    .expect("restart cleanup stalled the agent");
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Pending
    );
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().host_port, port);
    assert_eq!(
        std::fs::read_to_string(&record).unwrap(),
        "retained ownership"
    );
    assert!(
        !grill.calls()[before..]
            .iter()
            .any(|(operation, _)| operation == "create" || operation == "start")
    );

    grill.set_fail_kill(false);
    grill.set_ignore_kill(false);
    grill.set_fail_state(false);
    grill.release_kills(1);
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 1);
    agent.stop_app("restart", "default").await.unwrap();
}

#[tokio::test]
async fn restart_retains_owner_after_failed_kill() {
    restart_preserves_uncertain_cleanup(|grill| grill.set_fail_kill(true)).await;
}

#[tokio::test]
async fn restart_retains_owner_after_unconfirmed_kill() {
    restart_preserves_uncertain_cleanup(|grill| grill.set_ignore_kill(true)).await;
}

#[tokio::test]
async fn restart_retains_owner_after_failed_observation() {
    restart_preserves_uncertain_cleanup(|grill| grill.set_fail_state(true)).await;
}

#[tokio::test]
async fn restart_retains_owner_after_stalled_kill() {
    restart_preserves_uncertain_cleanup(MockGrill::block_kills).await;
}

async fn failed_restart_fixture() -> (TestAgent, MockGrill, InstanceId, tempfile::TempDir) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let directory = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(directory.path().join("volumes"));
    let config = Config::parse(&listening(
        "[app.retry]\nimage = \"mock:image\"\nport = 8080\n",
    ))
    .unwrap();
    let (events, _received) = mpsc::channel(256);
    agent.deploy(config, &events).await;
    let id = agent.supervisor.list_instances()[0].id.clone();
    agent.supervisor.get_instance_mut(&id).unwrap().state = ContainerState::Unhealthy;
    assert!(
        agent
            .supervisor
            .maybe_restart(&id, Instant::now())
            .await
            .unwrap()
    );
    (agent, grill, id, directory)
}

async fn failed_restart_recovers(inject: fn(&MockGrill)) {
    let (mut agent, grill, id, _directory) = failed_restart_fixture().await;
    let port = agent.supervisor.get_instance(&id).unwrap().host_port;
    inject(&grill);
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopping
    );
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().host_port, port);
    let creates = grill
        .calls()
        .iter()
        .filter(|(op, _)| op == "create")
        .count();
    grill.set_fail_kill(true);
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopping
    );
    assert_eq!(
        grill
            .calls()
            .iter()
            .filter(|(op, _)| op == "create")
            .count(),
        creates
    );
    grill.set_fail_kill(false);
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopped
    );
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 1);
    assert_eq!(
        grill
            .calls()
            .iter()
            .filter(|(op, _)| op == "create")
            .count(),
        creates
    );
    grill.set_fail_create(false);
    grill.set_fail_start(false);
    agent.supervisor.get_instance_mut(&id).unwrap().last_restart =
        Some(Instant::now() - std::time::Duration::from_secs(600));
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 2);
    agent.stop_app("retry", "default").await.unwrap();
}

#[tokio::test]
async fn restart_create_failure_recovers_after_cleanup_and_backoff() {
    failed_restart_recovers(|grill| grill.set_fail_create(true)).await;
}

#[tokio::test]
async fn restart_start_failure_recovers_after_cleanup_and_backoff() {
    failed_restart_recovers(|grill| grill.set_fail_start(true)).await;
}

#[tokio::test]
async fn explicit_stop_cancels_failed_restart_recovery() {
    let (mut agent, grill, id, _directory) = failed_restart_fixture().await;
    grill.set_fail_start(true);
    agent.drive_pending_restarts_to_completion().await;
    agent.stop_app("retry", "default").await.unwrap();
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopped
    );
    let calls = grill.calls().len();
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(grill.calls().len(), calls);
}

#[tokio::test]
async fn explicit_stop_cancels_pending_restart_before_creation() {
    let (mut agent, grill, id, _directory) = failed_restart_fixture().await;
    agent.stop_app("retry", "default").await.unwrap();
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopped
    );
    let calls = grill.calls().len();
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(grill.calls().len(), calls);
}

/// A real process crashing during backoff stays eligible for a later tick.
/// Once its executable is gone, the restart fails at once with the reason
/// instead of retrying until the binary returns (#905). Transient restart
/// failures still retry: see `failed_restart_recovers`.
#[tokio::test]
async fn real_process_restart_stays_eligible_and_fails_at_once_without_its_executable() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("worker");
    std::fs::write(&program, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (_tx, rx) = mpsc::channel(32);
    let grill = crate::grill::process::ProcessGrill::new();
    let mut agent = BunAgent::new(
        grill.clone(),
        PortAllocator::new(30000, 31000),
        rx,
        CancellationToken::new(),
    );
    agent.set_volumes_dir(directory.path().join("volumes"));
    allow_host_workloads(&mut agent, &[&program]);
    let config = Config::parse(&format!(
        "[app.retry]\nexec = {:?}\n",
        program.to_str().unwrap()
    ))
    .unwrap();
    let (events, _received) = mpsc::channel(256);
    agent.deploy(config, &events).await;
    let id = agent.supervisor.list_instances()[0].id.clone();
    grill.kill(&id).await.unwrap();
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Running);
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 1);
    // A second crash during backoff must stay eligible for a later tick.
    grill.kill(&id).await.unwrap();
    agent.check_apps().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopped
    );
    agent.supervisor.get_instance_mut(&id).unwrap().last_restart =
        Some(Instant::now() - std::time::Duration::from_secs(600));
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Running);
    assert_eq!(agent.supervisor.get_instance(&id).unwrap().restart_count, 2);

    // Now the executable goes, and the process with it.
    std::fs::remove_file(&program).unwrap();
    grill.kill(&id).await.unwrap();
    agent.check_apps().await;
    agent.supervisor.get_instance_mut(&id).unwrap().last_restart =
        Some(Instant::now() - std::time::Duration::from_secs(600));
    agent.drive_pending_restarts_to_completion().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Failed);
    assert_eq!(
        instance.launch_failure,
        Some(format!("binary not found: {}", program.display()))
    );
    assert_eq!(instance.restart_count, 3);
    agent.stop_app("retry", "default").await.unwrap();
}

/// Every restart records one `restart` event, whether the exit was seen
/// with no backoff owed (restarted at once by `observe_app_exit`) or the
/// restart waited out its backoff (`retry_restart`). Without it, `relish
/// wtf` counted too few restarts to name a crash loop (#1652).
#[tokio::test]
async fn every_restart_after_an_exit_records_one_restart_event() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    let restart_events = |events: &crate::bun::events::EventStore| {
        events
            .recent(100, None, None)
            .iter()
            .filter(|event| event.kind == crate::bun::events::EventKind::Restart)
            .count()
    };

    // Three exits, each seen once its backoff is over: restarted at once.
    for attempt in 1..=3 {
        if let Some(instance) = agent.supervisor.get_instance_mut(&id)
            && instance.last_restart.is_some()
        {
            instance.last_restart = Some(Instant::now() - std::time::Duration::from_secs(600));
        }
        grill.set_state(&id, ContainerState::Stopped);
        agent.check_apps().await;
        assert_eq!(
            agent.supervisor.get_instance(&id).unwrap().restart_count,
            attempt
        );
        agent.drive_pending_restarts_to_completion().await;
        assert_eq!(
            agent.supervisor.get_instance(&id).unwrap().state,
            ContainerState::Running
        );
        assert_eq!(restart_events(&*events.read().await), attempt as usize);
    }

    // A fourth exit inside its backoff waits, records nothing yet, then
    // records exactly one event when the backoff ends.
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Stopped
    );
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(restart_events(&*events.read().await), 3);
    agent.supervisor.get_instance_mut(&id).unwrap().last_restart =
        Some(Instant::now() - std::time::Duration::from_secs(600));
    agent.drive_pending_restarts_to_completion().await;
    agent.drive_pending_restarts_to_completion().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Running);
    assert_eq!(instance.restart_count, 4);
    assert_eq!(restart_events(&*events.read().await), 4);
    agent.stop_app("web", "default").await.unwrap();
}

/// The replica `id` names, for the writer-lease tests.
fn replica_of(id: &InstanceId) -> crate::moves::Replica {
    let identity = crate::grill::InstanceIdentity::parse(&id.0).unwrap();
    crate::moves::Replica {
        app: crate::meat::types::AppId::new(&identity.app, &identity.namespace),
        ordinal: identity.ordinal,
    }
}

/// #3351: a home cut off from the cluster loses its replica's writer
/// lease, and its owner stops the app. Bun mustn't start it again without
/// one, and those refused starts aren't restarts: counted as restarts,
/// `relish wtf` called a healthy failover a crash loop and advised a
/// rollback. The instance waits, stopped, recorded once, and starts (one
/// real restart) as soon as a leader grants the lease again.
#[tokio::test]
async fn a_start_the_writer_lease_refuses_waits_and_is_no_restart() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    agent
        .supervisor
        .get_instance_mut(&id)
        .unwrap()
        .oci_spec
        .as_mut()
        .unwrap()
        .writer_lease = true;
    let count = |events: &crate::bun::events::EventStore, kind, rule: Option<&str>| {
        events
            .recent(100, None, None)
            .iter()
            .filter(|event| event.kind == kind)
            .filter(|event| {
                rule.is_none_or(|rule| event.details.get("rule").map(String::as_str) == Some(rule))
            })
            .count()
    };

    // The lease ran out and the owner stopped the app. This node's book
    // holds no lease for it.
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    for _ in 0..3 {
        if let Some(instance) = agent.supervisor.get_instance_mut(&id) {
            instance.last_restart = Some(Instant::now() - std::time::Duration::from_secs(600));
        }
        agent.drive_pending_restarts_to_completion().await;
    }
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Stopped);
    assert_eq!(instance.restart_count, 0);
    assert!(instance.retry_pending);
    {
        let events = events.read().await;
        assert_eq!(
            count(&events, crate::bun::events::EventKind::Restart, None),
            0
        );
        assert_eq!(
            count(
                &events,
                crate::bun::events::EventKind::Stop,
                Some("restart.awaits_writer_lease")
            ),
            1
        );
    }

    // A leader grants it again: the instance starts, one real restart.
    let replica = replica_of(&id);
    let book = crate::moves::writer_lease::book();
    let now = crate::onion::lease::boot_clock_ns();
    book.place(
        &std::collections::BTreeMap::from([(replica.clone(), 0)]),
        now,
    );
    book.grant(&replica, 0, now).unwrap();
    agent.drive_pending_restarts_to_completion().await;
    agent.drive_pending_restarts_to_completion().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Running);
    assert_eq!(instance.restart_count, 1);
    assert_eq!(
        count(
            &*events.read().await,
            crate::bun::events::EventKind::Restart,
            None
        ),
        1
    );
    agent.stop_app("web", "default").await.unwrap();
}

/// Review of #3358: an instance retired while it waited for its lease
/// leaves its note behind. A later instance under the same name (the
/// replica placed here again, then cut off again) waits too, and that wait
/// must be recorded, not hidden behind the old note.
#[tokio::test]
async fn a_wait_for_the_writer_lease_is_recorded_despite_an_earlier_instances_note() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.oci_spec.as_mut().unwrap().writer_lease = true;
    // The note an earlier instance of the same name left when it was
    // retired mid-wait.
    let earlier = instance.created_at - std::time::Duration::from_secs(60);
    agent.writer_lease_waits.insert(id.clone(), earlier);
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    agent.drive_pending_restarts_to_completion().await;
    let waits = events
        .read()
        .await
        .recent(100, None, None)
        .iter()
        .filter(|event| {
            event.details.get("rule").map(String::as_str) == Some("restart.awaits_writer_lease")
        })
        .count();
    assert_eq!(waits, 1);
    agent.stop_app("web", "default").await.unwrap();
}

/// #3352: when a cut-off home's writer lease runs out, its owner stops the
/// app on its own, and Bun says so then, in its log and on the timeline,
/// not when the link comes back.
#[tokio::test]
async fn a_writer_lease_that_runs_out_is_recorded_when_it_does() {
    let (mut agent, _, _, _) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    let lease = crate::moves::writer_lease::WriterLease {
        epoch: 0,
        expires_ns: crate::onion::lease::boot_clock_ns() + 9_000_000_000,
        recovery_epoch: 0,
    };
    agent
        .push_writer_leases(vec![crate::moves::writer_lease::LeasePush::Lapsed {
            replica: replica_of(&id),
            lease,
        }])
        .await;
    let recorded = events.read().await.recent(100, None, None);
    let stops = recorded
        .iter()
        .filter(|event| event.kind == crate::bun::events::EventKind::Stop)
        .collect::<Vec<_>>();
    assert_eq!(stops.len(), 1, "{recorded:?}");
    assert!(stops[0].message.contains(&id.0), "{}", stops[0].message);
    assert!(
        stops[0].message.contains("writer lease"),
        "{}",
        stops[0].message
    );
    agent.stop_app("web", "default").await.unwrap();
}

/// An exit that finds the restart budget spent fails the instance and says
/// so, as a restart that waited out its backoff does.
#[tokio::test]
async fn an_exit_past_the_restart_budget_records_the_exhausted_budget() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    agent
        .supervisor
        .get_instance_mut(&id)
        .unwrap()
        .restart_policy
        .max_restarts = Some(0);
    grill.set_state(&id, ContainerState::Stopped);
    agent.check_apps().await;
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Failed);
    assert!(!instance.retry_pending);
    let recorded = events.read().await.recent(100, None, None);
    assert!(
        recorded.iter().any(|event| {
            event.kind == crate::bun::events::EventKind::JobFailed
                && event.message.contains("exhausted its restart budget")
        }),
        "no exhausted-budget event: {recorded:?}"
    );
}

#[tokio::test]
async fn redeployed_instance_restarts_after_a_crash() {
    let (_tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = crate::grill::process::ProcessGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let volumes = tempfile::tempdir().unwrap();
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown);
    agent.set_volumes_dir(volumes.path().to_path_buf());
    allow_host_workloads(&mut agent, &[]);

    let config = Config::parse("[app.web]\nscript = \"exec sleep 60\"\n").unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);

    // Fresh deploy, then redeploy (existing instances → rolling path).
    agent.deploy(config.clone(), &ev_tx).await;
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let id = agent
        .supervisor
        .list_instances()
        .into_iter()
        .find(|i| i.app_name == "web")
        .expect("no web instance after redeploy")
        .id
        .clone();

    // The redeploy must have stored the OCI spec — without it the
    // crash-restart driver silently skips the instance (it filters on
    // `oci_spec.is_some()`), wedging it in Pending forever.
    assert!(
        agent
            .supervisor
            .get_instance(&id)
            .unwrap()
            .oci_spec
            .is_some(),
        "redeploy left the instance with no OCI spec, so it can never restart"
    );

    // Simulate a crash and drive one restart cycle.
    let now = std::time::Instant::now();
    agent.supervisor.get_instance_mut(&id).unwrap().state =
        crate::grill::state::ContainerState::Stopped;
    let _ = agent.supervisor.maybe_restart(&id, now).await;
    agent.drive_pending_restarts_to_completion().await;

    let state = agent.supervisor.get_instance(&id).unwrap().state;
    assert_ne!(
        state,
        crate::grill::state::ContainerState::Pending,
        "redeployed instance stayed wedged in Pending instead of re-creating"
    );

    agent.stop_app("web", "default").await.unwrap();
}

fn cluster_publication_fixture() -> (
    crate::onion::catalog::EndpointCatalog,
    Vec<crate::cluster::orchestrate::IngressAssignment>,
) {
    let config: crate::config::app::IngressSpec =
        toml::from_str("host = \"remote.local\"\ntls = \"disabled\"").unwrap();
    let catalog = crate::onion::catalog::EndpointCatalog::rebuild([(
        crate::onion::service_id::ServiceId::new("default", "remote"),
        8080,
        vec![crate::onion::catalog::CatalogBackend {
            execution: None,
            node_id: "other-node".into(),
            node_ip: "192.168.1.2".parse().unwrap(),
            host_port: 30001,
            healthy: true,
        }],
    )])
    .unwrap();
    (
        catalog,
        vec![crate::cluster::orchestrate::IngressAssignment {
            namespace: "default".into(),
            name: "remote".into(),
            config,
        }],
    )
}

#[tokio::test]
async fn cluster_consumer_refuses_stale_and_rewritten_generations_without_changing_views() {
    let (mut agent, _, _) = test_agent();
    let (original, ingress) = cluster_publication_fixture();
    agent
        .publish_cluster_catalogue(4, original.clone(), ingress.clone())
        .await
        .unwrap();
    let mut changed = original.clone();
    changed
        .services
        .get_mut("default__remote")
        .unwrap()
        .backends[0]
        .host_port = 30002;
    for (generation, catalog) in [
        (3, original.clone()),
        (3, changed.clone()),
        (4, changed.clone()),
    ] {
        assert!(
            agent
                .publish_cluster_catalogue(generation, catalog, ingress.clone())
                .await
                .is_err(),
            "accepted stale or rewritten generation {generation}"
        );
        assert_eq!(agent.cluster_catalog, original);
        assert_eq!(
            agent
                .routing_table
                .read()
                .await
                .lookup("remote.local", "/")
                .unwrap()
                .backends[0]
                .addr
                .port(),
            30001
        );
        assert_eq!(
            agent.service_map_tx.borrow().resolve_all()[0].backends[0].host_port,
            30001
        );
    }
    agent
        .publish_cluster_catalogue(5, changed.clone(), ingress)
        .await
        .unwrap();
    assert_eq!(agent.cluster_catalog, changed);
}

#[tokio::test]
async fn cluster_consumer_advances_identical_generations_and_does_not_consume_refused_updates() {
    let (mut agent, _, _) = test_agent();
    let (original, ingress) = cluster_publication_fixture();
    agent
        .publish_cluster_catalogue(1, original.clone(), ingress.clone())
        .await
        .unwrap();
    agent
        .publish_cluster_catalogue(4, original.clone(), ingress.clone())
        .await
        .unwrap();
    assert!(
        agent
            .publish_cluster_catalogue(3, original.clone(), ingress.clone())
            .await
            .is_err()
    );
    let mut changed = original.clone();
    changed
        .services
        .get_mut("default__remote")
        .unwrap()
        .backends[0]
        .host_port = 30002;
    agent
        .publish_cluster_catalogue(5, changed.clone(), ingress.clone())
        .await
        .unwrap();
    agent
        .publish_cluster_catalogue(5, changed.clone(), vec![])
        .await
        .unwrap();
    assert!(
        agent
            .routing_table
            .read()
            .await
            .lookup("remote.local", "/")
            .is_none()
    );
    agent
        .publish_cluster_catalogue(5, changed, ingress)
        .await
        .unwrap();
}

/// `base` plus a second remote service: `remote` keeps its valid ingress
/// route and `broken` gets one naming a TLS mode no node supports.
fn with_one_bad_route(
    base: &crate::onion::catalog::EndpointCatalog,
) -> (
    crate::onion::catalog::EndpointCatalog,
    Vec<crate::cluster::orchestrate::IngressAssignment>,
) {
    let (_, mut ingress) = cluster_publication_fixture();
    let remote = base.services["default__remote"].clone();
    let catalog = base
        .reconcile([
            (
                crate::onion::service_id::ServiceId::new("default", "remote"),
                remote.port,
                remote.backends,
            ),
            (
                crate::onion::service_id::ServiceId::new("default", "broken"),
                9090,
                vec![crate::onion::catalog::CatalogBackend {
                    execution: None,
                    node_id: "other-node".into(),
                    node_ip: "192.168.1.3".parse().unwrap(),
                    host_port: 30010,
                    healthy: true,
                }],
            ),
        ])
        .unwrap();
    ingress.push(crate::cluster::orchestrate::IngressAssignment {
        namespace: "default".into(),
        name: "broken".into(),
        config: toml::from_str("host = \"broken.local\"\ntls = \"letsencrypt\"").unwrap(),
    });
    (catalog, ingress)
}

/// Assert that both services resolve, `remote.local` routes, and the bad
/// route was skipped rather than installed.
async fn assert_only_the_bad_route_is_skipped(agent: &BunAgent<MockGrill>) {
    let view = agent.service_map_tx.borrow().clone();
    for name in ["remote", "broken"] {
        assert!(
            view.resolve(&crate::onion::service_id::ServiceId::new("default", name))
                .is_some(),
            "{name} must still resolve"
        );
    }
    let table = agent.routing_table.read().await;
    assert!(table.lookup("remote.local", "/").is_some());
    assert!(table.lookup("broken.local", "/").is_none());
}

/// #700: one app's invalid ingress route made every node refuse every new
/// catalogue, freezing discovery and ingress for the whole cluster. The bad
/// route is skipped and logged; everything else publishes.
#[tokio::test]
async fn one_invalid_cluster_route_does_not_block_the_catalogue() {
    let (mut agent, _, _) = test_agent();
    let (catalog, ingress) = with_one_bad_route(&cluster_publication_fixture().0);
    agent
        .publish_cluster_catalogue(1, catalog.clone(), ingress)
        .await
        .unwrap();
    assert_eq!(agent.cluster_catalog, catalog);
    assert_eq!(agent.cluster_catalog_generation, Some(1));
    assert_only_the_bad_route_is_skipped(&agent).await;
}

/// #700, the discovery-owning consumer path: the same bad route must not
/// refuse the publication either.
#[tokio::test]
async fn one_invalid_consumer_route_does_not_block_the_view() {
    let (mut agent, _root, base) = clustered_allocation_fixture().await;
    let (committed, ingress) = with_one_bad_route(&base);
    agent
        .synchronise_consumer(2, committed, ingress, vec![])
        .await
        .unwrap();
    assert_eq!(agent.cluster_catalog_generation, Some(2));
    assert_only_the_bad_route_is_skipped(&agent).await;
}

#[tokio::test]
async fn cluster_consumer_zero_generation_requires_an_empty_catalogue() {
    let (mut agent, _, _) = test_agent();
    let (catalog, ingress) = cluster_publication_fixture();
    assert!(
        agent
            .publish_cluster_catalogue(0, catalog, ingress)
            .await
            .is_err()
    );
    assert!(agent.cluster_catalog.is_empty());
    agent
        .publish_cluster_catalogue(0, Default::default(), vec![])
        .await
        .unwrap();
}

#[tokio::test]
async fn cluster_consumer_refuses_collisions_in_the_effective_local_and_remote_view() {
    let (mut agent, _, _) = test_agent();
    let local = crate::onion::service_id::ServiceId::new("default", "local");
    let vip = agent.service_map.register(&local, 8080, None).unwrap();
    let (mut catalog, ingress) = cluster_publication_fixture();
    catalog.services.get_mut("default__remote").unwrap().vip = vip;
    catalog.validate_allocations().unwrap();
    assert!(
        agent
            .publish_cluster_catalogue(1, catalog, ingress)
            .await
            .is_err()
    );
    assert!(agent.cluster_catalog.is_empty());
    assert!(agent.service_map_tx.borrow().resolve_all().is_empty());
    assert!(
        agent
            .routing_table
            .read()
            .await
            .lookup("remote.local", "/")
            .is_none()
    );
}

#[tokio::test]
async fn cluster_publication_refusal_preserves_the_confirmed_catalogue_dns_and_ingress() {
    let (mut agent, _, _) = test_agent();
    let (original, ingress) = cluster_publication_fixture();
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterCatalog {
            generation: 1,
            response,
            catalog: Box::new(original.clone()),
            ingress: ingress.clone(),
        })
        .await;
    reply.await.unwrap().unwrap();
    let mut changed = original.clone();
    changed
        .services
        .get_mut("default__remote")
        .unwrap()
        .backends[0]
        .host_port = 30002;
    // A rewritten generation 1 conflicts with the confirmed one. (An invalid
    // route no longer refuses a generation; it's skipped, #700.)
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterCatalog {
            generation: 1,
            response,
            catalog: Box::new(changed.clone()),
            ingress: ingress.clone(),
        })
        .await;
    assert!(reply.await.unwrap().is_err());
    assert_eq!(
        agent.cluster_catalog, original,
        "a refused publication changed the installed catalogue"
    );
    assert_eq!(
        agent
            .service_map_tx
            .borrow()
            .resolve(&crate::onion::service_id::ServiceId::new(
                "default", "remote"
            ))
            .unwrap()
            .backends[0]
            .host_port,
        30001
    );
    let table = agent.routing_table.read().await;
    let route = table
        .lookup("remote.local", "/")
        .expect("last confirmed ingress was lost");
    assert_eq!(route.backends[0].addr.port(), 30001);
    assert!(route.rate_limit.is_none());
    drop(table);
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterCatalog {
            generation: 2,
            catalog: Box::new(changed.clone()),
            ingress,
            response,
        })
        .await;
    reply.await.unwrap().unwrap();
    assert_eq!(agent.cluster_catalog, changed);
    assert_eq!(
        agent
            .service_map_tx
            .borrow()
            .resolve(&crate::onion::service_id::ServiceId::new(
                "default", "remote"
            ))
            .unwrap()
            .backends[0]
            .host_port,
        30002
    );
    assert_eq!(
        agent
            .routing_table
            .read()
            .await
            .lookup("remote.local", "/")
            .unwrap()
            .backends[0]
            .addr
            .port(),
        30002
    );
}

#[tokio::test]
async fn cluster_publication_refuses_invalid_allocations_before_any_view_changes() {
    let (mut agent, _, _) = test_agent();
    let (mut invalid, ingress) = cluster_publication_fixture();
    invalid.services.get_mut("default__remote").unwrap().vip.0 = std::net::Ipv4Addr::LOCALHOST;
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterCatalog {
            generation: 1,
            response,
            catalog: Box::new(invalid),
            ingress,
        })
        .await;
    assert!(reply.await.unwrap().is_err());
    assert!(agent.cluster_catalog.is_empty());
    assert!(agent.service_map_tx.borrow().resolve_all().is_empty());
    assert!(
        agent
            .routing_table
            .read()
            .await
            .lookup("remote.local", "/")
            .is_none()
    );
}

#[tokio::test]
async fn ingress_routes_are_installed_without_a_local_replica_and_removed_on_update() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let config = Config::parse(&listening(
        r#"[app.remote]
image = "example:v1"
port = 8080
[app.remote.ingress]
host = "remote.local"
"#,
    ))
    .unwrap();
    let catalog = crate::onion::catalog::EndpointCatalog::rebuild([(
        crate::onion::service_id::ServiceId::new("default", "remote"),
        8080,
        vec![crate::onion::catalog::CatalogBackend {
            execution: None,
            node_id: "other-node".into(),
            node_ip: "192.168.1.2".parse().unwrap(),
            host_port: 30001,
            healthy: true,
        }],
    )])
    .unwrap();
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterCatalog {
            generation: 1,
            response,
            catalog: Box::new(catalog.clone()),
            ingress: vec![crate::cluster::orchestrate::IngressAssignment {
                name: "remote".into(),
                namespace: "default".into(),
                config: config.app["remote"].ingress.clone().unwrap(),
            }],
        })
        .await;
    reply.await.unwrap().unwrap();
    assert!(
        agent
            .routing_table
            .read()
            .await
            .lookup("remote.local", "/")
            .is_some()
    );
    assert!(agent.supervisor.list_instances().is_empty());
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterCatalog {
            generation: 1,
            response,
            catalog: Box::new(catalog),
            ingress: Vec::new(),
        })
        .await;
    reply.await.unwrap().unwrap();
    assert!(
        agent
            .routing_table
            .read()
            .await
            .lookup("remote.local", "/")
            .is_none()
    );
}

#[tokio::test]
async fn local_probe_failure_does_not_restart_a_healthy_workload() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let (events, _receiver) = mpsc::channel(64);
    agent.deploy(config_with_health(), &events).await;
    let instance = agent.supervisor.list_instances()[0];
    let id = instance.id.clone();
    let created_at = instance.created_at;
    for _ in 0..3 {
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Ok(super::super::health::HealthStatus::Healthy),
            )
            .await;
    }
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    for _ in 0..3 {
        agent
            .complete_health_probe(
                id.clone(),
                created_at,
                Err(super::super::probe::ProbeError::Client(
                    "local TLS setup failed".into(),
                )),
            )
            .await;
    }
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Running);
    assert_eq!(instance.health_counters.consecutive_unhealthy, 0);
    assert_eq!(instance.restart_count, 0);
}

#[tokio::test]
async fn deploy_records_the_grills_container_ip_on_instance_and_backend() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let ip = std::net::Ipv4Addr::new(10, 0, 2, 5);
    grill.set_container_ip(ip);

    // The port is declared, not reached: the backend is recorded starting.
    let config = Config::parse("[app.web]\nimage = \"myapp:v1\"\nport = 8080\n").unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let inst = agent
        .supervisor
        .list_instances()
        .into_iter()
        .find(|i| i.app_name == "web")
        .expect("no web instance after deploy");
    assert_eq!(
        inst.container_ip,
        Some(ip),
        "the runtime's container IP was not recorded on the instance"
    );

    let entry = agent
        .service_map
        .resolve(&crate::onion::service_id::ServiceId::new("default", "web"))
        .expect("web not in map");
    assert!(
        entry.backends.iter().any(|b| b.node_ip == ip),
        "backend registered with loopback instead of the container IP"
    );
    assert!(
        entry
            .backends
            .iter()
            .all(|backend| backend.host_port == 8080),
        "a container IP must use its declared port, not the allocated host port"
    );
}

#[tokio::test]
async fn scrape_targets_name_each_running_instance_of_apps_with_metrics() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_container_ip(std::net::Ipv4Addr::new(10, 0, 2, 5));
    let config = Config::parse(&listening(
        r#"
            [app.web]
            image = "myapp:v1"
            port = 8080
            metrics = { port = 9797 }

            [app.quiet]
            image = "myapp:v1"
            port = 8081
            "#,
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let (response, receiver) = oneshot::channel();
    agent
        .handle_command(AgentCommand::ScrapeTargets { response })
        .await;
    let targets = receiver.await.unwrap();
    assert_eq!(
        targets,
        vec![crate::mayo::scrape::AppScrapeTarget {
            app: "web".to_string(),
            namespace: "default".to_string(),
            instance: "default__web-0".to_string(),
            url: "http://10.0.2.5:9797/metrics".to_string(),
        }]
    );
}

/// F07 part 2: `relish logs -f --instance` follows one replica, not the app.
#[tokio::test]
async fn follow_logs_keeps_only_the_asked_instance() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, web_with_replicas(2)).await);
    grill.set_logs(&InstanceId("default__web-0".into()), "from zero\n");
    grill.set_logs(&InstanceId("default__web-1".into()), "from one\n");

    let (lines_tx, mut lines_rx) = mpsc::channel(16);
    agent.spawn_logs_follow(
        "web",
        "default",
        Some(10),
        Some("default__web-1".into()),
        None,
        lines_tx,
    );
    // Wait as long as it takes for the asked instance's line, then give
    // a stray line a short window: a slow host delays the first, never
    // makes up the second (#2955).
    let mut seen = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !seen.iter().any(|line: &String| line.contains("from one")) {
            match lines_rx.recv().await {
                Some(line) => seen.push(line),
                None => break,
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the asked instance's line never came: {seen:?}"));
    while let Ok(Some(line)) =
        tokio::time::timeout(std::time::Duration::from_millis(500), lines_rx.recv()).await
    {
        seen.push(line);
    }
    assert!(
        seen.iter().any(|line| line.contains("from one")),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|line| line.contains("from zero")),
        "{seen:?}"
    );
}

#[tokio::test]
async fn follow_logs_does_not_block_the_event_loop() {
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = crate::grill::process::ProcessGrill::new();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    allow_host_workloads(&mut agent, &[]);
    let handle = tokio::spawn(async move { agent.run().await });

    // A long-running process whose follow would block the loop for 60s if
    // handled inline.
    let config = Config::parse("[app.sleeper]\nscript = \"exec sleep 60\"\n").unwrap();
    let _ = send_deploy(&tx, config).await;

    // Start following logs; never drain them.
    let (line_tx, _line_rx) = mpsc::channel(16);
    tx.send(AgentCommand::FollowLogs {
        app_name: "sleeper".into(),
        namespace: "default".into(),
        tail: None,
        instance: None,
        label: None,
        lines: line_tx,
    })
    .await
    .unwrap();

    // A subsequent command must still be answered promptly.
    let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(3), resp_rx)
        .await
        .expect("event loop blocked by FollowLogs")
        .unwrap();
    assert!(!status.is_empty(), "sleeper should be listed");

    shutdown.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), handle).await;
}

// ---------------------------------------------------------------------
// Stops whose SIGTERM is ignored wait off the command loop.
// ---------------------------------------------------------------------

/// The stop grace the stubborn-workload tests use: long enough that a
/// loop blocked on it is unmistakable, short enough to keep them quick.
const STUBBORN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// A process-runtime workload whose whole process group ignores SIGTERM,
/// as busybox `sleep` and many shells do as PID 1. It touches
/// `<dir>/<name>.trapped` once the trap is in place.
fn stubborn_app(name: &str, dir: &std::path::Path) -> String {
    let trapped = dir.join(format!("{name}.trapped"));
    format!(
        "[app.{name}]\nscript = \"trap '' TERM; touch '{}'; sleep 60\"\n",
        trapped.display()
    )
}

/// Deploy stubborn apps and wait until each has installed its trap, so
/// a SIGTERM can't land before the shell gets to ignore it.
async fn deploy_stubborn(tx: &mpsc::Sender<AgentCommand>, dir: &std::path::Path, names: &[&str]) {
    let config: String = names.iter().map(|name| stubborn_app(name, dir)).collect();
    expect_complete(&send_deploy(tx, Config::parse(&config).unwrap()).await);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !names
            .iter()
            .all(|name| dir.join(format!("{name}.trapped")).exists())
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stubborn workloads never installed their trap");
}

/// Run a process-runtime agent with `STUBBORN_GRACE`, keeping a grill
/// handle so tests can see whether the process is really gone.
fn stubborn_agent() -> (
    mpsc::Sender<AgentCommand>,
    CancellationToken,
    tokio::task::JoinHandle<()>,
    crate::grill::process::ProcessGrill,
    tempfile::TempDir,
) {
    let (tx, rx) = mpsc::channel(32);
    let shutdown = CancellationToken::new();
    let grill = crate::grill::process::ProcessGrill::new();
    let grill_handle = grill.clone();
    let port_allocator = PortAllocator::new(30000, 31000);
    let mut agent = BunAgent::new(grill, port_allocator, rx, shutdown.clone());
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    allow_host_workloads(&mut agent, &[]);
    agent.set_stop_grace(STUBBORN_GRACE);
    agent.set_shutdown_budget(std::time::Duration::from_millis(200));
    let handle = tokio::spawn(async move { agent.run().await });
    (tx, shutdown, handle, grill_handle, volumes)
}

/// Ask for status and return it with how long the loop took to answer.
async fn timed_status(
    tx: &mpsc::Sender<AgentCommand>,
) -> (Vec<InstanceStatus>, std::time::Duration) {
    let started = Instant::now();
    let (response, reply) = oneshot::channel();
    tx.send(AgentCommand::Status { response }).await.unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), reply)
        .await
        .expect("status never answered")
        .unwrap();
    (status, started.elapsed())
}

fn send_stop(
    tx: &mpsc::Sender<AgentCommand>,
    app_name: &str,
) -> oneshot::Receiver<Result<(), BunError>> {
    let (response, reply) = oneshot::channel();
    tx.try_send(AgentCommand::Stop {
        app_name: app_name.into(),
        namespace: "default".into(),
        response,
    })
    .unwrap();
    reply
}

/// The V02 soak's stall: a workload that ignores SIGTERM made the agent
/// wait its whole grace inside the command loop, so `/v1/status` and the
/// report worker timed out behind it. Status must answer at once while
/// the stop is still waiting, and the stop must still end in SIGKILL.
#[tokio::test]
async fn status_answers_promptly_while_a_sigterm_ignoring_stop_waits() {
    let (tx, shutdown, handle, grill, volumes) = stubborn_agent();
    deploy_stubborn(&tx, volumes.path(), &["stubborn"]).await;
    let id = InstanceId("default__stubborn-0".into());

    let started = Instant::now();
    let stopped = send_stop(&tx, "stubborn");
    let (status, answered_in) = timed_status(&tx).await;

    // A status that waited behind the stop would see it Stopped; the grace
    // is only the hang bound, so a slow host can't fail it (#2955).
    assert!(
        answered_in < STUBBORN_GRACE,
        "status waited {answered_in:?} behind the stop"
    );
    let instance = status.iter().find(|i| i.id == id.0).unwrap();
    assert_eq!(instance.state, ContainerState::Stopping.to_string());
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Stopping);

    tokio::time::timeout(std::time::Duration::from_secs(15), stopped)
        .await
        .expect("stop never finished")
        .unwrap()
        .unwrap();
    assert!(
        started.elapsed() >= STUBBORN_GRACE,
        "the workload must get its full grace before SIGKILL"
    );
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Stopped);
    let (status, _) = timed_status(&tx).await;
    let instance = status.iter().find(|i| i.id == id.0).unwrap();
    assert_eq!(instance.state, ContainerState::Stopped.to_string());

    shutdown.cancel();
    handle.await.unwrap();
}

/// A retirement keeps ownership (status, port) while the process lives,
/// and releases it only once the runtime has confirmed the exit.
#[tokio::test]
async fn retirement_releases_ownership_only_after_the_process_exits() {
    let (tx, shutdown, handle, grill, volumes) = stubborn_agent();
    deploy_stubborn(&tx, volumes.path(), &["stubborn"]).await;
    let id = InstanceId("default__stubborn-0".into());

    let (response, retired) = oneshot::channel();
    tx.send(AgentCommand::Retire {
        app_name: "stubborn".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    // Wait for the SIGTERM to land instead of sleeping a fixed time, which
    // a slow host could outlast (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !matches!(grill.state(&id).await, Ok(ContainerState::Stopping)) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the retirement never signalled the process");

    let (status, answered_in) = timed_status(&tx).await;
    assert!(
        answered_in < STUBBORN_GRACE,
        "status waited {answered_in:?} behind the retirement"
    );
    assert!(
        status.iter().any(|i| i.id == id.0),
        "ownership was released before the process exited"
    );
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Stopping);

    tokio::time::timeout(std::time::Duration::from_secs(15), retired)
        .await
        .expect("retirement never finished")
        .unwrap()
        .unwrap();
    // The runtime then forgets the instance (#738), which it does only
    // for one it has seen stop.
    let state = grill.state(&id).await;
    assert!(
        matches!(
            state,
            Ok(ContainerState::Stopped) | Err(crate::grill::GrillError::NotFound { .. })
        ),
        "{state:?}"
    );
    let (status, _) = timed_status(&tx).await;
    assert!(status.is_empty(), "retirement must release ownership");

    shutdown.cancel();
    handle.await.unwrap();
}

/// Two stubborn stops overlap: together they cost one grace, not two.
/// Each stubborn stop waits out its whole grace before the kill, so serial
/// stops are never both `Stopping` at once: the second is signalled only
/// after the first is gone. Seeing both waiting out their graces together,
/// before either stop is answered, proves they overlapped. That is the
/// order of events, not their timing: bounds on the total time failed
/// overlapping stops at 3.6 to 3.9 s on a loaded 4-vCPU host (#1723, #2801).
#[tokio::test]
async fn concurrent_sigterm_ignoring_stops_overlap() {
    let (tx, shutdown, handle, grill, volumes) = stubborn_agent();
    deploy_stubborn(&tx, volumes.path(), &["first", "second"]).await;
    let ids = ["first", "second"].map(|app| InstanceId(format!("default__{app}-0")));

    let mut first = send_stop(&tx, "first");
    let mut second = send_stop(&tx, "second");
    let both_stopping = async {
        loop {
            let mut stopping = 0;
            for id in &ids {
                if grill.state(id).await.ok() == Some(ContainerState::Stopping) {
                    stopping += 1;
                }
            }
            if stopping == ids.len() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        biased;
        () = both_stopping => {}
        answer = &mut first => panic!("the first stop finished before the second began: {answer:?}"),
        answer = &mut second => panic!("the second stop finished before the first began: {answer:?}"),
        () = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
            panic!("the two stops were never both waiting out their graces")
        }
    }
    for stopped in [first, second] {
        tokio::time::timeout(std::time::Duration::from_secs(30), stopped)
            .await
            .expect("stop never finished")
            .unwrap()
            .unwrap();
    }

    for app in ["first", "second"] {
        let id = InstanceId(format!("default__{app}-0"));
        assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Stopped);
    }

    shutdown.cancel();
    handle.await.unwrap();
}

/// A second stop of a workload that is already stopping joins the first
/// rather than signalling again, and both callers learn the outcome.
#[tokio::test]
async fn a_second_stop_joins_the_pending_one() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.set_stop_grace(std::time::Duration::from_millis(500));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    grill.set_ignore_stop(true);
    grill.set_state(
        &InstanceId("default__web-0".into()),
        ContainerState::Running,
    );
    let handle = tokio::spawn(async move { agent.run().await });

    let first = send_stop(&tx, "web");
    let second = send_stop(&tx, "web");
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();

    let id = InstanceId("default__web-0".into());
    let stops = grill
        .calls()
        .iter()
        .filter(|(op, i)| op == "stop" && i == &id)
        .count();
    assert_eq!(stops, 1, "a joined stop must not signal again");

    shutdown.cancel();
    handle.await.unwrap();
}

/// A retirement that arrives while an operator stop is pending joins it,
/// then forgets ownership once the shared stop confirms the exit.
#[tokio::test]
async fn a_retire_joining_a_pending_stop_releases_ownership() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.set_stop_grace(std::time::Duration::from_millis(500));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    grill.set_ignore_stop(true);
    grill.set_state(&id, ContainerState::Running);
    let handle = tokio::spawn(async move { agent.run().await });

    let stopped = send_stop(&tx, "web");
    let (response, retired) = oneshot::channel();
    tx.send(AgentCommand::Retire {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    stopped.await.unwrap().unwrap();
    retired.await.unwrap().unwrap();

    let (status, _) = timed_status(&tx).await;
    assert!(
        status.is_empty(),
        "the joined retirement must release ownership"
    );
    let stops = grill
        .calls()
        .iter()
        .filter(|(op, i)| op == "stop" && i == &id)
        .count();
    assert_eq!(stops, 1, "the retirement must not signal again");

    shutdown.cancel();
    handle.await.unwrap();
}

/// The egress fence's stop returns before any grace passes and leaves the
/// wait to `stop_waits`, which still ends in SIGKILL and Stopped.
#[tokio::test]
async fn an_unattended_stop_returns_before_its_grace() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_stop_grace(std::time::Duration::from_millis(500));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    grill.set_ignore_stop(true);
    grill.set_state(&id, ContainerState::Running);

    let started = Instant::now();
    agent.stop_app_unattended("web", "default").await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_millis(400));
    assert_eq!(
        agent.supervisor.get_instance(&id).map(|i| i.state),
        Some(ContainerState::Stopping)
    );
    // A second fence joins the pending stop rather than starting another.
    agent.stop_app_unattended("web", "default").await.unwrap();
    assert_eq!(agent.stop_waits.len(), 1);

    let outcome = agent.stop_waits.join_next_with_id().await.unwrap();
    agent.complete_app_stop(outcome).await;
    assert_eq!(
        agent.supervisor.get_instance(&id).map(|i| i.state),
        Some(ContainerState::Stopped)
    );
    assert!(
        grill.calls().iter().any(|(op, i)| op == "kill" && i == &id),
        "a stubborn workload must still be force-killed"
    );
}

/// When a stop the egress fence relied on fails, its completion fences
/// execution at once instead of leaving it to a later tick.
#[tokio::test]
async fn a_failed_stop_the_egress_fence_relies_on_fences_at_once() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_stop_grace(std::time::Duration::from_millis(200));
    let config = Config::parse("[app.web]\nimage = \"myapp:v1\"\n").unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let id = InstanceId("default__web-0".into());
    grill.set_ignore_stop(true);
    grill.set_ignore_kill(true);
    grill.set_state(&id, ContainerState::Running);

    // An operator stop is pending when the egress fence arrives.
    let (response, stopped) = oneshot::channel();
    agent
        .request_app_stop("web".into(), "default".into(), StopPurpose::Stop, response)
        .await;
    agent.stop_app_unattended("web", "default").await.unwrap();

    let outcome = agent.stop_waits.join_next_with_id().await.unwrap();
    agent.complete_app_stop(outcome).await;

    assert!(
        stopped.await.unwrap().is_err(),
        "the stop must report its failure"
    );
    let kills = grill
        .calls()
        .iter()
        .filter(|(op, i)| op == "kill" && i == &id)
        .count();
    assert_eq!(
        kills, 2,
        "the fence must force-kill again after the failed stop"
    );
}

/// The execution fence kills only an instance whose runtime still names the
/// address the agent retained for it (#357). Moving that read off the loop
/// (#393) must not let the kill start before the answer is in.
#[tokio::test]
async fn the_execution_fence_kills_nothing_while_the_runtime_names_another_address() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_container_ip(std::net::Ipv4Addr::new(10, 0, 0, 7));
    let original = original_test_network_reference();
    grill.set_network_reference(original.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let mut other = serde_json::to_value(&original).unwrap();
    other["container_index"] = serde_json::json!(8);
    agent
        .network_references
        .insert(id.clone(), serde_json::from_value(other).unwrap());

    let fenced = agent.fence_app_execution("web", "default").await;

    assert!(
        matches!(fenced, Err(BunError::RetirementState { .. })),
        "{fenced:?}"
    );
    assert!(
        !grill.calls().iter().any(|(op, i)| op == "kill" && i == &id),
        "the fence killed an instance whose address it couldn't confirm"
    );
}

/// A deploy must not replace instances a pending stop still owns.
#[tokio::test]
async fn deploy_is_refused_while_the_workload_is_stopping() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.set_stop_grace(std::time::Duration::from_secs(1));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    grill.set_ignore_stop(true);
    grill.set_state(
        &InstanceId("default__web-0".into()),
        ContainerState::Running,
    );
    let handle = tokio::spawn(async move { agent.run().await });

    let stopped = send_stop(&tx, "web");
    let events = send_deploy(&tx, basic_config()).await;
    match events.last() {
        Some(ApplyEvent::Error { message, .. }) => {
            assert!(message.contains("still stopping"), "{message}")
        }
        other => panic!("deploy over a pending stop was not refused: {other:?}"),
    }
    stopped.await.unwrap().unwrap();

    shutdown.cancel();
    handle.await.unwrap();
}

/// Shutdown doesn't wait out a pending stop's grace; the caller learns
/// the stop is unconfirmed and keeps what it owns.
#[tokio::test]
async fn shutdown_reports_pending_stops_unconfirmed() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.set_stop_grace(std::time::Duration::from_secs(60));
    agent.set_shutdown_budget(std::time::Duration::from_millis(200));
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    grill.set_ignore_stop(true);
    grill.set_state(
        &InstanceId("default__web-0".into()),
        ContainerState::Running,
    );
    let handle = tokio::spawn(async move { agent.run().await });

    let stopped = send_stop(&tx, "web");
    let _ = timed_status(&tx).await;
    shutdown.cancel();

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), stopped)
        .await
        .expect("shutdown waited out the stop grace")
        .unwrap();
    assert!(
        matches!(result, Err(BunError::StopIncomplete { .. })),
        "{result:?}"
    );
    handle.await.unwrap();
}

#[tokio::test]
async fn deploy_fails_closed_on_encrypted_secret_without_key() {
    // Single-node agent has no cluster security state, so it cannot decrypt
    // ENC[AGE:...] secrets. It must refuse to start the workload rather than
    // pass ciphertext into the container environment.
    let (mut agent, tx, shutdown) = test_agent();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let config = Config::parse(
        r#"
            [app.web]
            image = "myapp:v1"
            [app.web.env]
            SECRET = "ENC[AGE:abc123]"
        "#,
    )
    .unwrap();
    let events = send_deploy(&tx, config).await;

    match events.last().expect("no events received") {
        ApplyEvent::Error { message, .. } => {
            assert!(
                message.contains("encrypted secrets"),
                "unexpected error: {message}"
            );
        }
        other => panic!("expected fail-closed Error, got {other:?}"),
    }

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn deploy_streams_progress_events() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;

    // Should have progress events before the final Complete
    let progress_count = events
        .iter()
        .filter(|e| matches!(e, ApplyEvent::Progress { .. }))
        .count();
    assert!(progress_count >= 1, "expected progress events");

    let instance_created = events
        .iter()
        .any(|e| matches!(e, ApplyEvent::InstanceCreated { id, .. } if id == "default__web-0"));
    assert!(instance_created, "expected InstanceCreated for web-0");

    expect_complete(&events);

    shutdown.cancel();
    agent_handle.await.unwrap();
}

// `relish tui`'s node page says which apps keep data on the node, so a
// node's status flags an instance whose app has a host-path mount or a
// managed volume: the same test an OS rollout uses (#2120, #2170).
#[tokio::test]
async fn status_says_which_instances_keep_data_on_their_node() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let shared = tempfile::tempdir().unwrap();
    agent.set_host_path_policy(crate::bun::host_paths::HostPathPolicy::new(
        vec![shared.path().to_path_buf()],
        Vec::new(),
    ));
    let config = Config::parse(&format!(
        "[app.db]\nimage = \"db:v1\"\n\n[[app.db.volumes]]\npath = \"/srv\"\nsource = \"{}\"\n\n\
         [app.web]\nimage = \"web:v1\"\n",
        shared.path().display()
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let statuses = agent.get_status().await;
    let keeps_data = |app: &str| {
        statuses
            .iter()
            .find(|status| status.app_name == app)
            .unwrap_or_else(|| panic!("no {app} in {statuses:?}"))
            .data_on_node
    };
    assert!(keeps_data("db"), "a host-path app keeps data on its node");
    assert!(!keeps_data("web"), "an app with no volume keeps none");
}

#[tokio::test]
async fn status_returns_all_instances() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    // Deploy first
    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);
    await_ready(&tx).await;

    // Then get status
    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();

    let statuses = resp_rx.await.unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].app_name, "web");
    // Without health checks, goes straight to Running
    assert_eq!(statuses[0].state, "ready");

    shutdown.cancel();
    agent_handle.await.unwrap();
}

// `relish tui` shows the image an app's instances run, so a running
// instance's status names the image the node started it from (#2167).
#[tokio::test]
async fn running_instance_status_carries_its_image() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);
    await_ready(&tx).await;

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let statuses = resp_rx.await.unwrap();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, "ready");
    assert_eq!(statuses[0].image.as_deref(), Some("myapp:v1"));

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn stop_command_stops_instances() {
    let (mut agent, tx, shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    // Deploy
    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);

    // Stop
    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".to_string(),
        namespace: "default".to_string(),
        response: resp_tx,
    })
    .await
    .unwrap();
    resp_rx.await.unwrap().unwrap();

    // Verify stopped
    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let statuses = resp_rx.await.unwrap();
    assert_eq!(statuses[0].state, "stopped");

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn deploy_with_health_check_starts_in_health_wait() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, config_with_health()).await;
    expect_complete(&events);

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let statuses = resp_rx.await.unwrap();
    // The instance should be starting (awaiting its first health check)
    // or ready (if the mock health check resolved before we queried status).
    // Both are correct — it's a race between the status query and the
    // health check timer.
    let state = &statuses[0].state;
    assert!(
        state == "starting" || state == "ready",
        "expected starting or ready, got {state}"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn shutdown_stops_all_instances() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);

    shutdown.cancel();
    agent_handle.await.unwrap();
    // Agent ran shutdown_all — grill.stop() was called
}

#[tokio::test]
async fn logs_returns_result_for_deployed_app() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Logs {
        app_name: "web".to_string(),
        namespace: "default".to_string(),
        tail: None,
        response: resp_tx,
    })
    .await
    .unwrap();
    let result = resp_rx.await.unwrap();
    // MockGrill returns empty logs, but the call should succeed
    assert!(result.is_ok());

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn logs_for_unknown_app_errors() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Logs {
        app_name: "nope".to_string(),
        namespace: "default".to_string(),
        tail: None,
        response: resp_tx,
    })
    .await
    .unwrap();
    let result = resp_rx.await.unwrap();
    assert!(result.is_err());

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn retirement_retains_ownership_until_durable_artifacts_are_removed() {
    for block_identity in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let records = root.path().join("records");
        std::fs::create_dir(&records).unwrap();
        let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
        grill.set_pid(std::process::id());
        agent.set_records_dir(records.clone());
        agent.set_volumes_dir(root.path().join("volumes"));
        let id = InstanceId("default__web-0".into());
        let identity = agent.instance_identity_dir(&id);
        let task = tokio::spawn(async move {
            agent.run().await;
            agent
        });
        expect_complete(&send_deploy(&tx, basic_config()).await);
        let record = crate::grill::records::record_path(&records, &id.0);
        if block_identity {
            crate::sesame::identity::cleanup_identity_dir(&identity).unwrap();
            std::fs::write(&identity, "blocked identity cleanup").unwrap();
            std::fs::write(&record, "owned until cleanup succeeds").unwrap();
        } else {
            std::fs::remove_file(&record).unwrap();
            std::fs::create_dir(&record).unwrap();
        }
        let (response, result) = oneshot::channel();
        tx.send(AgentCommand::Retire {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
        let outcome = result.await.unwrap();
        let durable_owner_retained = record.exists();
        let (response, status) = oneshot::channel();
        tx.send(AgentCommand::Status { response }).await.unwrap();
        let retained = status.await.unwrap();
        // Restore the injected filesystem fault before stopping the fixture.
        if block_identity {
            std::fs::remove_file(&identity).unwrap();
        } else {
            std::fs::remove_dir(&record).unwrap();
        }
        let (response, result) = oneshot::channel();
        tx.send(AgentCommand::Retire {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
        let retry = result.await.unwrap();
        shutdown.cancel();
        let agent = task.await.unwrap();
        assert!(
            outcome.is_err(),
            "retirement succeeded despite failed artifact removal"
        );
        assert!(
            durable_owner_retained,
            "failed artifact cleanup discarded the adoption record"
        );
        assert_eq!(
            retained.len(),
            1,
            "uncertain cleanup lost runtime ownership"
        );
        assert!(retry.is_ok(), "{retry:?}");
        assert!(agent.supervisor.list_instances().is_empty());
        assert!(!record.exists());
    }
}

#[tokio::test]
async fn stop_unknown_app_errors() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "nope".to_string(),
        namespace: "default".to_string(),
        response: resp_tx,
    })
    .await
    .unwrap();
    let result = resp_rx.await.unwrap();
    assert!(result.is_err());

    shutdown.cancel();
    agent_handle.await.unwrap();
}

// ---- per-instance workload identity lifecycle (PKI7/D9) ----

/// Names of the entries under `{volumes}/.identity`, sorted.
fn identity_dir_names(volumes: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(volumes.join(".identity"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// PKI7: deploying two replicas prepares one identity directory per
/// instance, and stopping the app removes them (key material never
/// outlives the instance).
#[tokio::test]
async fn deploy_prepares_and_stop_removes_per_instance_identity_dirs() {
    let (mut agent, tx, shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let config = Config::parse(
        r#"
            [app.web]
            image = "myapp:v1"
            replicas = 2
        "#,
    )
    .unwrap();
    let events = send_deploy(&tx, config).await;
    expect_complete(&events);

    assert_eq!(
        identity_dir_names(volumes.path()),
        vec!["default__web-0".to_string(), "default__web-1".to_string()],
        "one identity dir per instance"
    );

    // Simulate provisioned key material so the stop has something to
    // scrub (single-node mode never reaches the council).
    std::fs::write(
        volumes.path().join(".identity/default__web-0/key.pem"),
        b"PRIVATE KEY",
    )
    .unwrap();

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".to_string(),
        namespace: "default".to_string(),
        response: resp_tx,
    })
    .await
    .unwrap();
    resp_rx.await.unwrap().unwrap();

    assert!(
        identity_dir_names(volumes.path()).is_empty(),
        "stop removes every instance identity dir"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// PKI7: a rolling redeploy leaves exactly the live (new) instances'
/// identity dirs — the retired generation's key material is gone.
#[tokio::test]
async fn rolling_redeploy_leaves_only_live_instances_identity_dirs() {
    let (mut agent, tx, shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);
    assert_eq!(
        identity_dir_names(volumes.path()),
        vec!["default__web-0".to_string()]
    );

    // Redeploy: the rolling path replaces web-0 with web-g1-0.
    let events = send_deploy(&tx, basic_config()).await;
    let (_, instances) = expect_complete(&events);
    let mut expected: Vec<String> = instances.to_vec();
    expected.sort();

    assert_eq!(
        identity_dir_names(volumes.path()),
        expected,
        "exactly the live instances' dirs survive the redeploy"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn halted_rollout_keeps_healthy_replacements_in_ordinary_supervision() {
    for strategy in ["rolling", "blue-green"] {
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        let records = tempfile::tempdir().unwrap();
        agent.set_records_dir(records.path().to_path_buf());
        grill.set_pid(std::process::id());
        let config = Config::parse(&listening(
            "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 2\n",
        ))
        .unwrap();
        expect_complete(&drain_deploy(&mut agent, config).await);
        let failed = InstanceId("default__web-g1-1".into());
        grill.set_state(&failed, ContainerState::Failed);
        let replacement = Config::parse(&listening(&format!("[app.web]\nimage = 'web:v2'\nport = 8080\nreplicas = 2\n[app.web.deploy]\nstrategy = '{strategy}'\nauto_rollback = false\nhealth_timeout = '1s'\n"))).unwrap();
        let outcome = drain_deploy(&mut agent, replacement).await;
        assert!(
            matches!(outcome.last(), Some(ApplyEvent::Error { message, .. }) if message.contains("halted")),
            "{outcome:?}"
        );
        let healthy = InstanceId("default__web-g1-0".into());
        let owner = agent.supervisor.get_instance(&healthy).unwrap();
        assert_eq!(owner.state, ContainerState::Running);
        assert!(owner.oci_spec.is_some());
        assert!(agent.supervisor.get_instance(&failed).is_none());
        assert!(crate::grill::records::record_path(records.path(), &healthy.0).exists());
        agent.retire_workload("web", "default").await.unwrap();
        assert!(agent.supervisor.instances.is_empty());
        assert_eq!(agent.supervisor.port_allocator.allocated_count().await, 0);
        assert!(
            crate::grill::records::load_records(records.path())
                .unwrap()
                .is_empty()
        );
    }
}

/// #1640: a history entry's `created_at` is when this node's deploy of the
/// app started, so `completed_at − created_at` is how long it took. Both
/// used to be stamped together as the entry was written, so the soak's app
/// start read about 1 ms however slow the start was.
#[tokio::test]
async fn deploy_history_times_a_fresh_deploy_and_a_rolling_redeploy() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    let slow = std::time::Duration::from_millis(200);
    grill.set_call_delay(crate::grill::mock::MockCall::Start, Some(slow));
    let history = agent.deploy_history_handle();
    let took = |history: &[crate::meat::deploy_types::DeployHistoryEntry]| {
        let entry = history.last().expect("a history entry");
        entry
            .completed_at
            .duration_since(entry.created_at)
            .unwrap_or_default()
    };

    let first = Config::parse(&listening("[app.web]\nimage = 'web:v1'\nport = 8080\n")).unwrap();
    expect_complete(&drain_deploy(&mut agent, first).await);
    let fresh = took(&history.read().await.entries());
    assert!(
        fresh >= slow,
        "a fresh deploy that took over {slow:?} recorded {fresh:?}"
    );

    let second = Config::parse(&listening("[app.web]\nimage = 'web:v2'\nport = 8080\n")).unwrap();
    expect_complete(&drain_deploy(&mut agent, second).await);
    let entries = history.read().await.entries();
    assert_eq!(entries.len(), 2, "{entries:?}");
    let rolled = took(&entries);
    assert!(
        rolled >= slow,
        "a rolling redeploy that took over {slow:?} recorded {rolled:?}"
    );
}

#[tokio::test]
async fn rolling_redeploy_halts_without_reverting_when_auto_rollback_is_false() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let history = agent.deploy_history_handle();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    fn halt_config() -> Config {
        Config::parse(&listening(
            r#"
                [app.web]
                image = "myapp:v1"
                port = 8080

                [app.web.deploy]
                auto_rollback = false
                health_timeout = "1s"
            "#,
        ))
        .unwrap()
    }

    // First deploy: web-0 comes up healthy (MockGrill defaults to Running).
    expect_complete(&send_deploy(&tx, halt_config()).await);

    // The next rolling redeploy's new instance (generation 1) never becomes
    // healthy, so the rollout fails after the 1s health wait.
    let new_id = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    grill.set_state(&new_id, crate::grill::state::ContainerState::Failed);

    let events = send_deploy(&tx, halt_config()).await;
    match events.last().expect("no events received") {
        ApplyEvent::Error { message, .. } => {
            assert!(
                message.contains("halted"),
                "expected a halt, got: {message}"
            );
            assert!(
                !message.contains("rolled back"),
                "must not revert: {message}"
            );
        }
        other => panic!("expected an Error (halt) event, got {other:?}"),
    }

    // Halt keeps the old instance and tears down only the failed new one.
    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let ids: Vec<String> = resp_rx.await.unwrap().into_iter().map(|s| s.id).collect();
    assert!(
        ids.iter().any(|id| id == "default__web-0"),
        "the old instance survives a halt, got {ids:?}"
    );
    assert!(
        !ids.iter().any(|id| id.contains("web-g1")),
        "the failed new instance was torn down, got {ids:?}"
    );

    // The deploy is recorded as Halted, not RolledBack.
    let hist = history.read().await.entries();
    assert!(
        hist.iter()
            .any(|e| e.result == crate::meat::deploy_types::DeployResult::Halted),
        "a Halted deploy-history entry was recorded, got {:?}",
        hist.iter().map(|e| &e.result).collect::<Vec<_>>()
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// Deploy `config` and collect its events, then let each new instance's
/// implicit TCP check (#634) run once, as the agent's next health tick
/// would: an instance whose app listens on its `port` is ready, and one
/// whose port nothing listens on stays starting.
async fn drain_deploy(agent: &mut BunAgent<MockGrill>, config: Config) -> Vec<ApplyEvent> {
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    let mut events = Vec::new();
    while let Some(e) = ev_rx.recv().await {
        events.push(e);
    }
    agent.settle_tcp_checks().await;
    events
}

#[tokio::test]
async fn failed_rollout_retains_every_owner_until_cleanup_is_confirmed() {
    for strategy in ["rolling", "blue-green"] {
        for auto_rollback in [true, false] {
            for fault in [
                "kill error",
                "kill ignored",
                "kill stalled",
                "inspection",
                "record",
                "identity",
            ] {
                let root = tempfile::tempdir().unwrap();
                let records = root.path().join("records");
                let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
                agent.set_volumes_dir(root.path().join("volumes"));
                agent.set_records_dir(records.clone());
                grill.set_pid(std::process::id());
                let new_id = InstanceId("default__web-g1-0".into());
                let record = crate::grill::records::record_path(&records, &new_id.0);
                let identity = agent.instance_identity_dir(&new_id);
                let history = agent.deploy_history_handle();
                let task = tokio::spawn(async move {
                    agent.run().await;
                    agent
                });
                expect_complete(&send_deploy(&tx, basic_config()).await);
                grill.set_state(&new_id, ContainerState::Failed);
                let config = Config::parse(&listening(&format!("[app.web]\nimage = 'web:v2'\nport = 8080\n[app.web.deploy]\nstrategy = '{strategy}'\nauto_rollback = {auto_rollback}\nhealth_timeout = '30s'\n"))).unwrap();
                let (events, mut stream) = mpsc::channel(64);
                tx.send(AgentCommand::Deploy { config, events })
                    .await
                    .unwrap();
                let ApplyEvent::Accepted { operation_id } = stream.recv().await.unwrap() else {
                    panic!("missing operation id")
                };
                // Hang guards, not verdicts: a stalled cleanup or loop
                // never ends, and a busy host only slows these (#2955).
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while !record.exists() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let original_record = std::fs::read(&record).unwrap();
                match fault {
                    "kill error" => grill.set_fail_kill(true),
                    "kill ignored" => grill.set_ignore_kill(true),
                    "kill stalled" => grill.block_kills(),
                    "inspection" => grill.set_instance_inspection_failure(&new_id, true),
                    "record" => {
                        std::fs::remove_file(&record).unwrap();
                        std::fs::create_dir(&record).unwrap();
                    }
                    _ => {
                        crate::sesame::identity::cleanup_identity_dir(&identity).unwrap();
                        std::fs::write(&identity, "blocked").unwrap();
                    }
                }
                let (response, cancelled) = oneshot::channel();
                tx.send(AgentCommand::CancelDeploy {
                    operation_id: operation_id.into(),
                    response,
                })
                .await
                .unwrap();
                cancelled.await.unwrap().unwrap();
                let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    let mut events = Vec::new();
                    while let Some(event) = stream.recv().await {
                        events.push(event);
                    }
                    events
                })
                .await;
                let (response, status) = oneshot::channel();
                tx.send(AgentCommand::Status { response }).await.unwrap();
                let retained =
                    tokio::time::timeout(std::time::Duration::from_secs(10), status).await;
                let record_retained = record.exists();
                let claimed_rollback = history.read().await.entries().iter().any(|entry| {
                    entry.result == crate::meat::deploy_types::DeployResult::RolledBack
                });
                grill.set_fail_kill(false);
                grill.set_ignore_kill(false);
                grill.set_instance_inspection_failure(&new_id, false);
                grill.release_kills(4);
                if fault == "record" {
                    std::fs::remove_dir(&record).unwrap();
                    std::fs::write(&record, original_record).unwrap();
                }
                if fault == "identity" {
                    std::fs::remove_file(&identity).unwrap();
                }
                grill.kill(&new_id).await.unwrap();
                let (response, retired) = oneshot::channel();
                tx.send(AgentCommand::Retire {
                    app_name: "web".into(),
                    namespace: "default".into(),
                    response,
                })
                .await
                .unwrap();
                let recovery = retired.await.unwrap();
                shutdown.cancel();
                let agent = task.await.unwrap();
                let outcome = outcome.expect("rollback runtime cleanup must be bounded");
                let retained = retained
                    .expect("rollback must leave the agent responsive")
                    .unwrap();
                assert!(
                    outcome
                        .iter()
                        .any(|event| matches!(event, ApplyEvent::Error { .. }))
                );
                assert_eq!(
                    retained.len(),
                    2,
                    "{strategy}/{auto_rollback}/{fault} discarded a cleanup owner: {outcome:?}"
                );
                assert!(record_retained, "{fault} discarded adoption ownership");
                assert!(
                    !claimed_rollback,
                    "unconfirmed cleanup was recorded as rolled back"
                );
                assert!(recovery.is_ok(), "{recovery:?}");
                assert!(agent.supervisor.list_instances().is_empty());
                assert_eq!(agent.supervisor.port_allocator.allocated_count().await, 0);
                assert!(
                    crate::grill::records::load_records(&records)
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }
}

#[tokio::test]
async fn rollout_retirement_fences_the_crash_restart_driver() {
    for (strategy, replicas) in [("rolling", 1), ("rolling", 2), ("blue-green", 2)] {
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        let mut initial = basic_config();
        initial.app.get_mut("web").unwrap().replicas = crate::config::Replicas::Fixed(replicas);
        expect_complete(&drain_deploy(&mut agent, initial).await);
        grill.set_ignore_stop(true);
        grill.block_kills();
        let config = Config::parse(&listening(&format!("[app.web]\nimage = 'web:v2'\nport = 8080\nreplicas = {replicas}\n[app.web.deploy]\nstrategy = '{strategy}'\ndrain_timeout = '0s'\n"))).unwrap();
        let (events, mut stream) = mpsc::channel(64);
        agent.begin_deploy(config, events).await;
        // Kills are held until released, so both bounds only catch a hang
        // (#2955).
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    Some(op) = agent.deploy_ops_rx.recv() => agent.handle_deploy_op(op).await,
                    () = grill.wait_for_kills(1) => break,
                }
            }
        })
        .await
        .unwrap();
        let old_id = grill
            .calls()
            .into_iter()
            .rev()
            .find(|(call, _)| call == "kill")
            .unwrap()
            .1;
        // Runtime exit can become observable before its request completes.
        // Run the actual periodic restart driver at that exact boundary.
        grill.set_state(&old_id, ContainerState::Stopped);
        agent.check_apps().await;
        let old = agent.supervisor.get_instance(&old_id).unwrap();
        let observed = (old.state, old.restart_count, old.retry_pending);
        // Blue-green retires all of blue at once (#1440), so every old
        // replica's kill may be held here, not just the first.
        grill.release_kills(replicas as usize);
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut events = Vec::new();
            loop {
                tokio::select! {
                    Some(op) = agent.deploy_ops_rx.recv() => agent.handle_deploy_op(op).await,
                    event = stream.recv() => match event {
                        Some(event) => events.push(event),
                        None => break events,
                    }
                }
            }
        })
        .await
        .unwrap();
        grill.set_ignore_stop(false);
        agent.stop_app("web", "default").await.unwrap();
        expect_complete(&outcome);
        assert_eq!(
            observed,
            (ContainerState::Stopping, 0, false),
            "{strategy} restarted a retiring instance"
        );
    }
}

#[tokio::test]
async fn rollout_retains_old_owner_when_runtime_retirement_is_unconfirmed() {
    for strategy in ["rolling", "blue-green"] {
        for fault in [
            "kill error",
            "kill ignored",
            "inspection error",
            "kill stalled",
        ] {
            let volumes = tempfile::tempdir().unwrap();
            let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
            agent.set_volumes_dir(volumes.path().to_path_buf());
            let task = tokio::spawn(async move {
                agent.run().await;
                agent
            });
            expect_complete(&send_deploy(&tx, basic_config()).await);
            let old_id = InstanceId("default__web-0".into());
            grill.set_ignore_stop(true);
            grill.set_state(&old_id, ContainerState::Running);
            match fault {
                "kill error" => grill.set_fail_kill(true),
                "kill ignored" => grill.set_ignore_kill(true),
                "kill stalled" => grill.block_kills(),
                _ => grill.set_instance_inspection_failure(&old_id, true),
            }
            let config = Config::parse(&listening(&format!("[app.web]\nimage = 'web:v2'\nport = 8080\n[app.web.deploy]\nstrategy = '{strategy}'\ndrain_timeout = '0s'\nhealth_timeout = '100ms'\n"))).unwrap();
            let events =
                tokio::time::timeout(std::time::Duration::from_secs(10), send_deploy(&tx, config))
                    .await
                    .expect("runtime retirement must have a deadline");
            let (response, result) = oneshot::channel();
            tx.send(AgentCommand::Status { response }).await.unwrap();
            let retained = result.await.unwrap();
            grill.set_fail_kill(false);
            grill.set_ignore_kill(false);
            grill.set_instance_inspection_failure(&old_id, false);
            grill.set_ignore_stop(false);
            grill.release_kills(1);
            grill.kill(&old_id).await.unwrap();
            let (response, retired) = oneshot::channel();
            tx.send(AgentCommand::Retire {
                app_name: "web".into(),
                namespace: "default".into(),
                response,
            })
            .await
            .unwrap();
            assert!(retired.await.unwrap().is_ok());
            let (response, status) = oneshot::channel();
            tx.send(AgentCommand::Status { response }).await.unwrap();
            assert!(
                status.await.unwrap().is_empty(),
                "recovery left a replacement unowned"
            );
            shutdown.cancel();
            task.await.unwrap();
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ApplyEvent::Complete { .. })),
                "{strategy} accepted {fault}: {events:?}"
            );
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, ApplyEvent::Error { .. })),
                "missing retirement failure"
            );
            assert_eq!(
                retained.len(),
                2,
                "{strategy} must retain both the old owner and the started replacement after {fault}"
            );
            assert!(
                retained.iter().any(|instance| instance.id == old_id.0),
                "{strategy} forgot the unconfirmed owner after {fault}"
            );
        }
    }
}

#[tokio::test]
async fn rollout_retains_owners_when_artifact_retirement_fails() {
    for strategy in ["rolling", "blue-green"] {
        for block_identity in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let records = root.path().join("records");
            let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
            agent.set_volumes_dir(root.path().join("volumes"));
            agent.set_records_dir(records.clone());
            grill.set_pid(std::process::id());
            let artifacts: Vec<_> = (0..2)
                .map(|index| {
                    let id = InstanceId(format!("default__web-{index}"));
                    (
                        agent.instance_identity_dir(&id),
                        crate::grill::records::record_path(&records, &id.0),
                    )
                })
                .collect();
            let task = tokio::spawn(async move {
                agent.run().await;
                agent
            });
            let mut initial = basic_config();
            initial.app.get_mut("web").unwrap().replicas = crate::config::Replicas::Fixed(2);
            expect_complete(&send_deploy(&tx, initial).await);
            let mut original_records = Vec::new();
            // Block either possible first owner; HashMap iteration order
            // must not decide whether this exercises the whole old fleet.
            for (identity, record) in &artifacts {
                original_records.push(std::fs::read(record).unwrap());
                if block_identity {
                    crate::sesame::identity::cleanup_identity_dir(identity).unwrap();
                    std::fs::write(identity, "blocked identity cleanup").unwrap();
                } else {
                    std::fs::remove_file(record).unwrap();
                    std::fs::create_dir(record).unwrap();
                }
            }
            let config = Config::parse(&listening(&format!("[app.web]\nimage = 'web:v2'\nport = 8080\nreplicas = 2\n[app.web.deploy]\nstrategy = '{strategy}'\ndrain_timeout = '0s'\n"))).unwrap();
            let events = send_deploy(&tx, config).await;
            let durable_owner_retained = artifacts.iter().all(|(_, record)| record.exists());
            let (response, status) = oneshot::channel();
            tx.send(AgentCommand::Status { response }).await.unwrap();
            let retained = status.await.unwrap();
            for ((identity, record), original_record) in artifacts.iter().zip(original_records) {
                if block_identity {
                    std::fs::remove_file(identity).unwrap();
                } else {
                    std::fs::remove_dir(record).unwrap();
                    std::fs::write(record, original_record).unwrap();
                }
            }
            let (response, retired) = oneshot::channel();
            tx.send(AgentCommand::Retire {
                app_name: "web".into(),
                namespace: "default".into(),
                response,
            })
            .await
            .unwrap();
            let recovery = retired.await.unwrap();
            shutdown.cancel();
            let agent = task.await.unwrap();
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ApplyEvent::Complete { .. })),
                "{strategy} ignored artifact failure: {events:?}"
            );
            assert!(durable_owner_retained);
            assert_eq!(
                retained.len(),
                if strategy == "rolling" { 3 } else { 4 },
                "both generations need a cleanup owner"
            );
            if strategy == "blue-green" {
                assert!(
                    retained
                        .iter()
                        .filter(|instance| !instance.id.contains("-g"))
                        .all(|instance| instance.state == "stopped"),
                    "every retired blue instance must be stopped: {retained:?}"
                );
            }
            assert!(
                retained
                    .iter()
                    .any(|instance| !instance.id.contains("-g") && instance.state == "stopped"),
                "the old instance must not be eligible for crash restart"
            );
            assert!(recovery.is_ok(), "{recovery:?}");
            assert!(agent.supervisor.list_instances().is_empty());
            assert!(
                crate::grill::records::load_records(&records)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

#[tokio::test]
async fn blue_green_redeploy_swaps_to_the_green_fleet() {
    let (mut agent, tx, shutdown, _grill) = test_agent_with_grill();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    fn bg_config() -> Config {
        Config::parse(&listening(
            r#"
                [app.web]
                image = "myapp:v1"
                port = 8080

                [app.web.deploy]
                strategy = "blue-green"
                health_timeout = "1s"
            "#,
        ))
        .unwrap()
    }

    // First deploy: no existing instances, so the fresh path brings up the
    // blue fleet (web-0). MockGrill defaults every container to Running.
    expect_complete(&send_deploy(&tx, bg_config()).await);

    // Redeploy: existing instances present, so the strategy dispatch routes
    // to blue-green — the green fleet (generation 1) comes up and swaps.
    expect_complete(&send_deploy(&tx, bg_config()).await);

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let ids: Vec<String> = resp_rx.await.unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(
        ids.len(),
        1,
        "exactly one green instance is live, got {ids:?}"
    );
    assert!(
        !ids.iter().any(|id| id == "default__web-0"),
        "the blue instance must be retired after the swap, got {ids:?}"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// M7 ordering guarantee: the blue-green cut-over publishes the green
/// backends *before* draining and stopping the blue fleet. An in-flight
/// request holds the blue drain open; while it does, the green backend
/// must already be routable and blue must still be unstopped — and the
/// whole wait runs on the deploy worker, so the command loop keeps
/// answering (asserted via a Status round-trip mid-drain).
#[tokio::test]
async fn blue_green_publishes_green_before_stopping_blue() {
    let (agent, tx, shutdown, grill) = test_agent_with_grill();
    let drains = agent.drains_handle();
    let mut service_maps = agent.service_map_watch();
    let mut agent = agent;
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    fn bg_config() -> Config {
        Config::parse(&listening(
            r#"
                [app.web]
                image = "myapp:v1"
                port = 8080

                [app.web.deploy]
                strategy = "blue-green"
                health_timeout = "1s"
            "#,
        ))
        .unwrap()
    }

    expect_complete(&send_deploy(&tx, bg_config()).await);
    let blue_id = InstanceId("default__web-0".to_string());

    // Simulate the proxy holding an in-flight request on blue: pre-start
    // its drain and bump the connection count. The worker's own
    // `start_drain` is a no-op on an already-draining instance, so the
    // cut-over blocks on this connection.
    drains
        .start_drain(&crate::wrapper::draining::DrainCommand {
            app_name: "web".to_string(),
            instance_id: blue_id.0.clone(),
            timeout: std::time::Duration::from_secs(30),
        })
        .await;
    drains.increment_connections(&blue_id.0).await;

    let redeploy_tx = tx.clone();
    let redeploy = tokio::spawn(async move { send_deploy(&redeploy_tx, bg_config()).await });

    // Wait until the green backend is published (the service-map watch
    // publishes on every rebuild).
    let green_id = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    // The publish and the finished redeploy are hang guards (#2955). The
    // status bound stays under blue's 30 s drain timeout, which would free a
    // blocked loop.
    let published = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let map = service_maps.borrow_and_update().clone();
            let has_green = map
                .resolve_by_name("web")
                .is_some_and(|e| e.backends.iter().any(|b| b.instance_id == green_id.0));
            if has_green {
                return;
            }
            if service_maps.changed().await.is_err() {
                panic!("service map channel closed before green was published");
            }
        }
    })
    .await;
    assert!(published.is_ok(), "green backend was never published");

    // Green is routable, blue's drain is still held open: blue must not
    // have been stopped or killed yet.
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(op, i)| (op == "stop" || op == "kill") && i == &blue_id),
        "blue was stopped before its in-flight request drained"
    );

    // The wait runs on the deploy worker, not the command loop: the agent
    // still answers commands mid-drain.
    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), resp_rx)
        .await
        .expect("command loop was blocked during the blue drain")
        .unwrap();

    // The request finishes; the cut-over completes and blue is stopped.
    drains.decrement_connections(&blue_id.0).await;
    let events = tokio::time::timeout(std::time::Duration::from_secs(30), redeploy)
        .await
        .expect("redeploy did not complete after the drain released")
        .unwrap();
    expect_complete(&events);
    assert!(
        grill
            .calls()
            .iter()
            .any(|(op, i)| op == "stop" && i == &blue_id),
        "blue must be stopped after the drain"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// A minimal HTTP responder that answers every connection with `status`,
/// standing in for the app's health endpoint. Returns the bound port.
/// MockGrill reports no container IP, so the deploy gate probes
/// `127.0.0.1:{spec.port}` — binding the responder there and pointing
/// `port` at it exercises the real `probe` path end to end.
async fn spawn_health_responder(status: u16) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let response = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
        }
    });
    port
}

fn no_health_config(port: u16) -> Config {
    Config::parse(&format!(
        r#"
            [app.web]
            image = "myapp:v1"
            port = {port}
        "#
    ))
    .unwrap()
}

fn health_gated_config(port: u16, strategy: &str) -> Config {
    Config::parse(&format!(
        r#"
            [app.web]
            image = "myapp:v2"
            port = {port}

            [app.web.health]
            path = "/healthz"

            [app.web.deploy]
            strategy = "{strategy}"
            health_timeout = "1s"
        "#
    ))
    .unwrap()
}

/// M5: a replacement whose container runs but whose HTTP health check
/// fails must NOT replace the old instance — the deploy rolls back and
/// the old instance keeps serving. Before the gate, the rolling wait
/// only polled `grill.state == Running` (which MockGrill always
/// satisfies), so this exact scenario replaced a healthy v1 with a
/// broken v2.
#[tokio::test]
async fn rolling_redeploy_rolls_back_when_the_probe_fails() {
    let port = spawn_health_responder(500).await;
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    expect_complete(&send_deploy(&tx, no_health_config(port)).await);

    let events = send_deploy(&tx, health_gated_config(port, "rolling")).await;
    let error = events
        .iter()
        .find_map(|e| match e {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("a probe-failing redeploy must produce an error event");
    assert!(
        error.contains("failed its health check"),
        "error should name the failed probe, got: {error}"
    );

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let ids: Vec<String> = resp_rx.await.unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(
        ids,
        vec!["default__web-0".to_string()],
        "the old instance must keep serving after the rollback"
    );
    let old_id = InstanceId("default__web-0".to_string());
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(op, i)| (op == "stop" || op == "kill") && i == &old_id),
        "the old instance must never be stopped when the replacement fails its probe"
    );
    let canary = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    assert!(
        grill
            .calls()
            .iter()
            .any(|(op, i)| op == "kill" && i == &canary),
        "the probe-failing replacement must be torn down"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// A deploy started in the background and the status its node reports
/// meanwhile, asked every 50 ms until `found` answers.
async fn status_during_deploy<T>(
    tx: &mpsc::Sender<AgentCommand>,
    config: Config,
    mut found: impl FnMut(&[InstanceStatus]) -> Option<T>,
) -> (T, tokio::task::JoinHandle<Vec<ApplyEvent>>) {
    let deploying = tx.clone();
    let deploy = tokio::spawn(async move { send_deploy(&deploying, config).await });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (resp_tx, resp_rx) = oneshot::channel();
        tx.send(AgentCommand::Status { response: resp_tx })
            .await
            .unwrap();
        let statuses = resp_rx.await.unwrap();
        if let Some(found) = found(&statuses) {
            return (found, deploy);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never found in the status: {statuses:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// #3375: the deploy worker probes a replacement, not the health tick, so
/// its failures never reached the node's status and `relish apply --wait`
/// said only "starting" until the rollback. The status names the check and
/// its answer while the old instance still serves.
#[tokio::test]
async fn a_replacement_failing_its_check_says_so_in_its_status() {
    for strategy in ["rolling", "blue-green"] {
        let port = spawn_health_responder(404).await;
        let (mut agent, tx, shutdown, _grill) = test_agent_with_grill();
        let agent_handle = tokio::spawn(async move {
            agent.run().await;
        });
        expect_complete(&send_deploy(&tx, no_health_config(port)).await);
        await_ready(&tx).await;

        let ((old, health), deploy) =
            status_during_deploy(&tx, health_gated_config(port, strategy), |statuses| {
                let new = statuses.iter().find(|status| status.id.contains("-g1-"))?;
                let health = new.health.clone()?;
                health.last_failure.as_ref()?;
                let old = statuses.iter().find(|status| !status.id.contains("-g1-"))?;
                Some((old.state.clone(), health))
            })
            .await;
        assert_eq!(old, "ready", "{strategy}: the old instance still serves");
        assert_eq!(health.phase, crate::bun::health::HealthPhase::Starting);
        assert_eq!(health.last_failure.as_deref(), Some("404"));
        assert_eq!(health.probe, format!("http port {port} path /healthz"));
        assert_eq!(
            health.limit_seconds,
            Some(1),
            "{strategy}: the limit is when the deploy gives up"
        );

        deploy.await.unwrap();
        shutdown.cancel();
        agent_handle.await.unwrap();
    }
}

/// [`health_gated_config`] with a health wait long enough to tell from an
/// early exit, and `deploy` added to its `[deploy]` table.
fn patient_config(port: u16, strategy: &str, deploy: &str) -> Config {
    Config::parse(&format!(
        "[app.web]\nimage = 'myapp:v2'\nport = {port}\n\
         [app.web.health]\npath = '/healthz'\n\
         [app.web.deploy]\nstrategy = '{strategy}'\nhealth_timeout = '3s'\n{deploy}\n"
    ))
    .unwrap()
}

/// #3375: with `max_failed_probes` a deploy rolls back after that many
/// failed probes in a row; without it, it waits its whole `health_timeout`.
#[tokio::test]
async fn max_failed_probes_rolls_a_deploy_back_early_and_only_when_set() {
    for (strategy, deploy, early) in [
        ("rolling", "max_failed_probes = 2", true),
        ("blue-green", "max_failed_probes = 2", true),
        ("rolling", "", false),
    ] {
        let port = spawn_health_responder(404).await;
        let (mut agent, tx, shutdown, _grill) = test_agent_with_grill();
        let agent_handle = tokio::spawn(async move {
            agent.run().await;
        });
        expect_complete(&send_deploy(&tx, no_health_config(port)).await);
        await_ready(&tx).await;

        let started = std::time::Instant::now();
        let events = send_deploy(&tx, patient_config(port, strategy, deploy)).await;
        let took = started.elapsed();
        let errors: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                ApplyEvent::Error { message, .. } => Some(message),
                _ => None,
            })
            .collect();
        assert!(errors[0].contains("(404, http port"), "{errors:?}");
        assert!(errors.last().unwrap().contains("rolled back"), "{errors:?}");
        let full_wait = std::time::Duration::from_secs(3);
        if early {
            assert!(took < full_wait, "{strategy}: took {took:?}");
            assert!(errors[0].contains("2 times in a row"), "{errors:?}");
        } else {
            assert!(took >= full_wait, "{strategy}: took {took:?}");
        }
        shutdown.cancel();
        agent_handle.await.unwrap();
    }
}

/// #3375: a slow starter's first probes fail too. One pass starts the
/// count again, and an app that comes good inside the count isn't rolled
/// back.
#[tokio::test]
async fn a_slow_starter_inside_max_failed_probes_deploys() {
    let answers = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let counted = std::sync::Arc::clone(&answers);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 1024];
            // A TCP check connects and says nothing: not an HTTP request.
            if !matches!(
                tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await,
                Ok(read) if read > 0
            ) {
                continue;
            }
            let nth = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let status = if nth < 3 { 503 } else { 200 };
            let response = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
        }
    });
    let (mut agent, tx, shutdown, _grill) = test_agent_with_grill();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });
    expect_complete(&send_deploy(&tx, no_health_config(port)).await);
    await_ready(&tx).await;
    expect_complete(
        &send_deploy(
            &tx,
            patient_config(port, "rolling", "max_failed_probes = 4"),
        )
        .await,
    );
    assert!(answers.load(std::sync::atomic::Ordering::SeqCst) >= 4);
    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// Run `first`, then `second` with the given replacements failing their
/// health wait, on a running agent. Returns the agent once it has shut
/// down, every event of the second deploy, and its deploy history.
async fn deploy_over_failing_replacements(
    first: &str,
    second: &str,
    failing: &[InstanceId],
) -> (
    TestAgent,
    Vec<ApplyEvent>,
    Vec<crate::meat::deploy_types::DeployHistoryEntry>,
) {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    let history = agent.deploy_history_handle();
    let task = tokio::spawn(async move {
        agent.run().await;
        agent
    });
    expect_complete(&send_deploy(&tx, Config::parse(&listening(first)).unwrap()).await);
    await_ready(&tx).await;
    for id in failing {
        grill.set_state(id, ContainerState::Failed);
    }
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        send_deploy(&tx, Config::parse(&listening(second)).unwrap()),
    )
    .await
    .expect("the aborted rollout must finish");
    let history = history.read().await.entries();
    shutdown.cancel();
    (task.await.unwrap(), events, history)
}

/// The live instances of `web`, sorted, with the image each runs.
fn web_instances(agent: &BunAgent<MockGrill>) -> Vec<(String, String)> {
    let mut instances: Vec<(String, String)> = agent
        .supervisor
        .list_instances()
        .iter()
        .filter(|instance| instance.app_name == "web")
        .filter(|instance| {
            !matches!(
                instance.state,
                ContainerState::Stopped | ContainerState::Failed
            )
        })
        .map(|instance| (instance.id.0.clone(), instance.image.clone()))
        .collect();
    instances.sort();
    instances
}

/// #692 scenario A: three replicas on one node, defaults. The first
/// replacement goes healthy and an old instance retires for it, then the
/// second replacement fails. Auto-rollback used to kill the healthy
/// replacement and never restart the retired old instance, leaving two of
/// three. It must end with three replicas, all on the old spec.
#[tokio::test]
async fn auto_rollback_after_a_retirement_restores_old_capacity() {
    let canary = |generation, ordinal| {
        crate::grill::InstanceIdentity::canary("default", "web", generation, ordinal).instance_id()
    };
    let (agent, events, history) = deploy_over_failing_replacements(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 3\n\
         [app.web.deploy]\ndrain_timeout = '0s'\n",
        "[app.web]\nimage = 'web:v2'\nport = 8080\nreplicas = 3\n\
         [app.web.deploy]\ndrain_timeout = '0s'\nhealth_timeout = '1s'\n",
        &[canary(1, 1)],
    )
    .await;

    let message = events
        .iter()
        .rev()
        .find_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("the failed rollout must report an error");
    assert!(message.contains("rolled back"), "{message}");
    let instances = web_instances(&agent);
    assert_eq!(
        instances.len(),
        3,
        "the abort must end with the capacity it started from: {instances:?}"
    );
    assert!(
        instances.iter().all(|(_, image)| image == "web:v1"),
        "every replica must run the old spec again: {instances:?}"
    );
    assert!(
        instances.iter().all(|(id, _)| !id.contains("-g1-")),
        "no replacement of the failed spec may survive a rollback: {instances:?}"
    );
    assert_eq!(
        instances
            .iter()
            .filter(|(id, _)| id.contains("-g2-"))
            .count(),
        1,
        "the retired old instance comes back as one old-spec replacement: {instances:?}"
    );
    assert_eq!(
        history.last().map(|entry| entry.result),
        Some(crate::meat::deploy_types::DeployResult::RolledBack)
    );
    assert_eq!(
        agent
            .deployed_specs
            .get(&("web".to_string(), "default".to_string()))
            .and_then(|spec| spec.image.clone())
            .as_deref(),
        Some("web:v1"),
        "a rolled-back app's deployed spec is the old one again"
    );
}

/// #692 scenario B: a managed volume forces stop-first, so the only old
/// instance retires before its replacement starts. When the replacement
/// fails, the old spec must run again rather than leave nothing.
#[tokio::test]
async fn auto_rollback_of_a_stop_first_volume_app_restarts_the_old_instance() {
    let (agent, events, history) = deploy_over_failing_replacements(
        "[app.web]\nimage = 'web:v1'\n[[app.web.volumes]]\npath = '/data'\n\
         [app.web.deploy]\ndrain_timeout = '0s'\n",
        "[app.web]\nimage = 'web:v2'\n[[app.web.volumes]]\npath = '/data'\n\
         [app.web.deploy]\ndrain_timeout = '0s'\nhealth_timeout = '1s'\n",
        &[crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id()],
    )
    .await;

    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { .. })),
        "{events:?}"
    );
    let instances = web_instances(&agent);
    assert_eq!(
        instances,
        vec![(
            crate::grill::InstanceIdentity::canary("default", "web", 2, 0)
                .instance_id()
                .0,
            "web:v1".to_string()
        )],
        "the volume app must run its old spec again, not nothing"
    );
    assert_eq!(
        history.last().map(|entry| entry.result),
        Some(crate::meat::deploy_types::DeployResult::RolledBack)
    );
}

/// When the old spec can't come back either, the abort keeps the healthy
/// replacement serving and says so, rather than killing it.
#[tokio::test]
async fn abort_keeps_healthy_new_instances_when_old_capacity_cannot_return() {
    let canary = |generation, ordinal| {
        crate::grill::InstanceIdentity::canary("default", "web", generation, ordinal).instance_id()
    };
    let (agent, events, history) = deploy_over_failing_replacements(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 3\n\
         [app.web.deploy]\ndrain_timeout = '0s'\nhealth_timeout = '1s'\n",
        "[app.web]\nimage = 'web:v2'\nport = 8080\nreplicas = 3\n\
         [app.web.deploy]\ndrain_timeout = '0s'\nhealth_timeout = '1s'\n",
        &[canary(1, 1), canary(2, 0), canary(2, 1), canary(2, 2)],
    )
    .await;

    let message = events
        .iter()
        .rev()
        .find_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("the failed rollout must report an error");
    assert!(message.contains("halted"), "{message}");
    let instances = web_instances(&agent);
    assert_eq!(
        instances.len(),
        3,
        "healthy new + remaining old must survive the abort: {instances:?}"
    );
    assert!(
        instances.contains(&(canary(1, 0).0, "web:v2".to_string())),
        "the healthy replacement must keep serving: {instances:?}"
    );
    assert_eq!(
        instances
            .iter()
            .filter(|(_, image)| image == "web:v1")
            .count(),
        2,
        "{instances:?}"
    );
    assert_eq!(
        history.last().map(|entry| entry.result),
        Some(crate::meat::deploy_types::DeployResult::Halted)
    );
}

/// The gate must not break healthy deploys: with the responder answering
/// 200, the rolling redeploy completes through the real probe path and
/// the replacement takes over.
#[tokio::test]
async fn rolling_redeploy_completes_when_the_probe_passes() {
    let port = spawn_health_responder(200).await;
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    expect_complete(&send_deploy(&tx, no_health_config(port)).await);
    expect_complete(&send_deploy(&tx, health_gated_config(port, "rolling")).await);

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let ids: Vec<String> = resp_rx.await.unwrap().into_iter().map(|s| s.id).collect();
    let canary = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    assert_eq!(
        ids,
        vec![canary.0.clone()],
        "the probe-passing replacement must take over"
    );
    let old_id = InstanceId("default__web-0".to_string());
    assert!(
        grill
            .calls()
            .iter()
            .any(|(op, i)| op == "stop" && i == &old_id),
        "the old instance must be retired after the healthy replacement"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// M5 on the blue-green path: a green fleet that starts but fails its
/// probe must leave blue serving untouched.
#[tokio::test]
async fn blue_green_rolls_back_when_green_fails_its_probe() {
    let port = spawn_health_responder(500).await;
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    expect_complete(&send_deploy(&tx, no_health_config(port)).await);

    let events = send_deploy(&tx, health_gated_config(port, "blue-green")).await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { .. })),
        "a probe-failing green fleet must fail the deploy, got: {events:?}"
    );

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let ids: Vec<String> = resp_rx.await.unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(
        ids,
        vec!["default__web-0".to_string()],
        "blue must keep serving when green fails its probe"
    );
    let old_id = InstanceId("default__web-0".to_string());
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(op, i)| (op == "stop" || op == "kill") && i == &old_id),
        "blue must never be stopped when green fails its probe"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn application_deploy_refuses_failed_adoption_record_write() {
    let records = tempfile::tempdir().unwrap();
    let (mut agent, _, _, grill) = test_agent_with_grill();
    agent.set_records_dir(records.path().to_path_buf());
    grill.set_pid(std::process::id());
    std::fs::create_dir(records.path().join("default__web-0.json")).unwrap();
    let events = drain_deploy(
        &mut agent,
        Config::parse("[app.web]\nimage = 'test:v1'\n").unwrap(),
    )
    .await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { .. })),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ApplyEvent::Complete { .. }))
    );
}

#[tokio::test]
async fn application_deploy_refuses_missing_runtime_identity_for_adoption() {
    let records = tempfile::tempdir().unwrap();
    let (mut agent, _, _, _) = test_agent_with_grill();
    agent.set_records_dir(records.path().to_path_buf());
    let events = drain_deploy(
        &mut agent,
        Config::parse("[app.web]\nimage = 'test:v1'\n").unwrap(),
    )
    .await;
    assert!(
        matches!(events.last(), Some(ApplyEvent::Error { .. })),
        "{events:?}"
    );
}

/// Z6.7: runc holds an instance's lifecycle lock for its whole create,
/// image pull included, so asking it for a creating instance's PID held
/// the agent loop for the length of the pull. Status timed out, reports
/// went stale, and the leader moved the node's workloads elsewhere.
#[tokio::test]
async fn status_does_not_ask_the_runtime_about_an_instance_being_created() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_pid(4242);
    let mut config = basic_config();
    config.app.get_mut("web").unwrap().replicas = crate::config::types::Replicas::Fixed(2);
    expect_complete(&drain_deploy(&mut agent, config).await);
    let creating = InstanceId("default__web-1".into());
    agent.supervisor.get_instance_mut(&creating).unwrap().state = ContainerState::Preparing;

    let statuses = agent.get_status().await;
    let pid_of = |id: &str| {
        statuses
            .iter()
            .find(|status| status.id == id)
            .map(|status| status.pid)
    };
    assert_eq!(pid_of("default__web-0"), Some(Some(4242)));
    assert_eq!(pid_of("default__web-1"), Some(None));
}

#[tokio::test]
async fn fresh_workloads_cannot_replace_another_apps_generation_owner() {
    for kind in ["app", "job"] {
        for state in [ContainerState::Running, ContainerState::Stopped] {
            let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
            let records = tempfile::tempdir().unwrap();
            agent.set_records_dir(records.path().to_path_buf());
            grill.set_pid(std::process::id());
            for image in ["worker:v1", "worker:v2"] {
                let config = Config::parse(&listening(&format!(
                    "[app.worker]\nimage = '{image}'\nport = 8080\n"
                )))
                .unwrap();
                expect_complete(&drain_deploy(&mut agent, config).await);
            }
            let id = InstanceId("default__worker-g1-0".into());
            agent.supervisor.get_instance_mut(&id).unwrap().state = state;
            grill.set_state(&id, state);
            let original_port = agent.supervisor.get_instance(&id).unwrap().host_port;
            let original_records = crate::grill::records::load_records(records.path()).unwrap();
            let original_ports = agent.supervisor.port_allocator.allocated_count().await;
            let calls_before = grill.calls().len();
            let collision =
                Config::parse(&format!("[{kind}.worker-g1]\nimage = 'intruder:v1'\n")).unwrap();
            let events = drain_deploy(&mut agent, collision).await;
            assert!(
                matches!(events.last(), Some(ApplyEvent::Error { .. })),
                "{kind}/{state:?}: {events:?}"
            );
            let owner = agent.supervisor.get_instance(&id).unwrap();
            assert_eq!(owner.app_name, "worker");
            assert_eq!(owner.image, "worker:v2");
            assert_eq!(owner.host_port, original_port);
            assert_eq!(
                agent.supervisor.port_allocator.allocated_count().await,
                original_ports
            );
            assert_eq!(
                crate::grill::records::load_records(records.path()).unwrap(),
                original_records
            );
            assert!(
                !grill.calls()[calls_before..]
                    .iter()
                    .any(|(operation, _)| matches!(
                        operation.as_str(),
                        "create" | "start" | "stop" | "kill"
                    ))
            );
        }
    }
}

#[tokio::test]
async fn workload_labels_are_refused_before_runtime_mutation() {
    for (name, namespace) in [("Bad", "default"), ("web", "bad__namespace")] {
        let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
        let mut config = basic_config();
        let mut spec = config.app.remove("web").unwrap();
        spec.namespace = Some(namespace.into());
        config.app.insert(name.into(), spec);
        let handle = tokio::spawn(async move { agent.run().await });
        let events = send_deploy(&tx, config).await;
        shutdown.cancel();
        handle.await.unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ApplyEvent::Error { .. })),
            "invalid label was deployed: {events:?}"
        );
        assert!(
            !grill
                .calls()
                .iter()
                .any(|(operation, _)| operation == "create")
        );
    }
}

fn config_with_init_container() -> Config {
    let toml_str = r#"
            [app.web]
            image = "myapp:v1"
            port = 8080

            [[app.web.init]]
            command = ["echo", "init"]
        "#;
    Config::parse(&listening(toml_str)).unwrap()
}

#[tokio::test]
async fn initialiser_identity_cannot_replace_an_ordinary_application() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let task = tokio::spawn(async move { agent.run().await });
    let foreign = InstanceId("default__web-0-init-0".into());
    let reserved = InstanceId("default__web-0__init-0".into());
    let config =
        Config::parse("[app.web-0-init]\nimage = 'foreign:image'\ncommand = ['sleep', '60']\n")
            .unwrap();
    expect_complete(&send_deploy(&tx, config).await);
    grill.set_state(&reserved, ContainerState::Stopped);
    grill.set_exit_code(&reserved, Some(0));
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        send_deploy(&tx, config_with_init_container()),
    )
    .await;
    let foreign_creates = grill
        .calls()
        .iter()
        .filter(|(operation, id)| operation == "create" && id == &foreign)
        .count();
    shutdown.cancel();
    task.await.unwrap();
    expect_complete(&events.expect("initialiser reused the running application's identity"));
    assert_eq!(
        foreign_creates, 1,
        "initialiser reused an ordinary workload identity"
    );
}

#[tokio::test]
async fn uncertain_initialiser_keeps_parent_retirement_pending() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let old = InstanceId("default__web-0-init-0".into());
    let reserved = InstanceId("default__web-0__init-0".into());
    grill.set_instance_inspection_failure(&old, true);
    grill.set_instance_inspection_failure(&reserved, true);
    let task = tokio::spawn(async move { agent.run().await });
    let events = send_deploy(&tx, config_with_init_container()).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ApplyEvent::Error { .. }))
    );
    let initialiser = grill
        .calls()
        .into_iter()
        .find_map(|(operation, id)| {
            (operation == "create" && id.0 != "default__web-0").then_some(id)
        })
        .unwrap();
    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::Retire {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    let first = result.await.unwrap();
    grill.set_instance_inspection_failure(&old, false);
    grill.set_instance_inspection_failure(&reserved, false);
    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::Retire {
        app_name: "web".into(),
        namespace: "default".into(),
        response,
    })
    .await
    .unwrap();
    let second = result.await.unwrap();
    let stopped = grill.state(&initialiser).await.unwrap() == ContainerState::Stopped;
    shutdown.cancel();
    task.await.unwrap();
    assert!(
        first.is_err(),
        "parent retired without observing its initialiser"
    );
    assert!(second.is_ok(), "confirmed retry failed: {second:?}");
    assert!(
        stopped,
        "initialiser still owns execution after parent retirement"
    );
}

#[tokio::test]
async fn rolling_replacement_runs_initialisers_and_refuses_main_after_init_failure() {
    for exit_code in [0, 7] {
        let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
        let task = tokio::spawn(async move { agent.run().await });
        let mut fresh = config_with_init_container();
        fresh.app.get_mut("web").unwrap().init.clear();
        expect_complete(&send_deploy(&tx, fresh).await);
        let main = InstanceId("default__web-g1-0".into());
        let init = InstanceId(format!("{}__init-0", main.0));
        grill.set_state(&init, ContainerState::Stopped);
        grill.set_exit_code(&init, Some(exit_code));
        let before = grill.calls().len();
        let events = send_deploy(&tx, config_with_init_container()).await;
        let calls = grill.calls()[before..].to_vec();
        let init_started = calls
            .iter()
            .position(|(op, id)| op == "start" && id == &init);
        let main_started = calls
            .iter()
            .position(|(op, id)| op == "start" && id == &main);
        shutdown.cancel();
        task.await.unwrap();
        assert!(
            init_started.is_some(),
            "rolling replacement skipped its initialiser"
        );
        if exit_code == 0 {
            expect_complete(&events);
            assert!(main_started.is_some() && init_started < main_started);
        } else {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, ApplyEvent::Error { .. }))
            );
            assert!(
                main_started.is_none(),
                "failed init allowed the main payload to start"
            );
            assert!(
                !calls
                    .iter()
                    .any(|(op, id)| (op == "stop" || op == "kill") && id.0 == "default__web-0"),
                "failed initialiser retired the original serving workload"
            );
        }
    }
}

#[tokio::test]
async fn deploy_with_init_container_succeeds() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();

    // Pre-configure: init container exits successfully
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Stopped);
    grill.set_exit_code(&init_id, Some(0));

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, config_with_init_container()).await;
    let (created, _instances) = expect_complete(&events);
    await_ready(&tx).await;
    assert_eq!(created, 1);

    // App should reach running after successful init
    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Status { response: resp_tx })
        .await
        .unwrap();
    let statuses = resp_rx.await.unwrap();
    assert_eq!(statuses[0].state, "ready");

    shutdown.cancel();
    agent_handle.await.unwrap();
}

#[tokio::test]
async fn deploy_with_failing_init_container_fails() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();

    // Pre-configure: init container exits with failure
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Stopped);
    grill.set_exit_code(&init_id, Some(1));

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, config_with_init_container()).await;
    let last = events.last().expect("no events");
    assert!(
        matches!(last, ApplyEvent::Error { message, .. } if message.contains("exited with code 1")),
        "expected an Error event naming the exit code, got {last:?}"
    );

    shutdown.cancel();
    agent_handle.await.unwrap();
}

/// Deploy `config_with_init_container` on `agent` and return its events.
async fn deploy_init_on(
    agent: TestAgent,
    tx: mpsc::Sender<AgentCommand>,
    shutdown: CancellationToken,
) -> Vec<ApplyEvent> {
    let mut agent = agent;
    let task = tokio::spawn(async move { agent.run().await });
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        send_deploy(&tx, config_with_init_container()),
    )
    .await
    .expect("the deploy never finished");
    shutdown.cancel();
    task.await.unwrap();
    events
}

/// The message of the deploy's Error event, if it failed.
fn deploy_error(events: &[ApplyEvent]) -> Option<String> {
    events.iter().find_map(|event| match event {
        ApplyEvent::Error { message, .. } => Some(message.clone()),
        _ => None,
    })
}

/// #2293: a state read the runtime doesn't answer (a process owner past
/// its request timeout under load) isn't the init container failing. The
/// wait asks again, and the deploy completes once the init exits 0.
#[tokio::test]
async fn an_init_state_read_the_runtime_did_not_answer_is_asked_again() {
    let (agent, tx, shutdown, grill) = test_agent_with_grill();
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Stopped);
    grill.set_exit_code(&init_id, Some(0));
    grill.set_state_unavailable_times(&init_id, 4);
    let events = deploy_init_on(agent, tx, shutdown).await;
    assert_eq!(deploy_error(&events), None, "{events:?}");
    expect_complete(&events);
}

/// #2293: the exit code read, once the runtime says the init stopped, is
/// asked again too when the runtime doesn't answer it.
#[tokio::test]
async fn an_init_exit_code_read_the_runtime_did_not_answer_is_asked_again() {
    let (agent, tx, shutdown, grill) = test_agent_with_grill();
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Stopped);
    grill.set_exit_code(&init_id, Some(0));
    grill.set_instance_exit_code_failure(&init_id, true);
    let answers = grill.clone();
    let answered = init_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        answers.set_instance_exit_code_failure(&answered, false);
    });
    let events = deploy_init_on(agent, tx, shutdown).await;
    assert_eq!(deploy_error(&events), None, "{events:?}");
    expect_complete(&events);
}

/// #2293: state reads that stay unanswered past the wait's patience mean
/// the init is lost, not slow. The deploy fails, saying for how long the
/// runtime didn't answer and why.
#[tokio::test]
async fn init_state_reads_unanswered_past_the_patience_fail_the_deploy() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.init_wait.patience = std::time::Duration::from_millis(300);
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Stopped);
    grill.set_exit_code(&init_id, Some(0));
    grill.set_state_unavailable_times(&init_id, u32::MAX);
    let events = deploy_init_on(agent, tx, shutdown).await;
    let message = deploy_error(&events).expect("a lost init container completed the deploy");
    assert!(message.contains("no state read answered for"), "{message}");
    assert!(message.contains("process owner is busy"), "{message}");
}

/// #2293: an init container still running at its deadline fails the
/// deploy, naming the deadline, whether or not its reads were answered.
#[tokio::test]
async fn an_init_container_past_its_deadline_fails_the_deploy() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.init_wait.timeout = std::time::Duration::from_millis(400);
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Running);
    let events = deploy_init_on(agent, tx, shutdown).await;
    let message = deploy_error(&events).expect("a hung init container completed the deploy");
    assert!(message.contains("did not finish within 400ms"), "{message}");
}

/// #2293: the deadline bounds the wait even when a read never returns. A
/// state read that hangs past it can't hold the deploy until it does.
#[tokio::test]
async fn an_init_state_read_that_hangs_past_the_deadline_fails_the_deploy() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.init_wait.timeout = std::time::Duration::from_millis(400);
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Running);
    grill.set_call_delay(
        crate::grill::mock::MockCall::State,
        Some(std::time::Duration::from_secs(60)),
    );
    let events = deploy_init_on(agent, tx, shutdown).await;
    let message = deploy_error(&events).expect("a hung state read completed the deploy");
    assert!(message.contains("did not finish within 400ms"), "{message}");
}

/// #2293: a runtime that isn't answering is asked again, but not twenty
/// times a second: after a miss the wait pauses 250 ms, not 50 ms.
#[tokio::test]
async fn an_unanswering_runtime_is_asked_again_less_often() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    agent.init_wait.patience = std::time::Duration::from_secs(1);
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state_unavailable_times(&init_id, u32::MAX);
    let events = deploy_init_on(agent, tx, shutdown).await;
    assert!(deploy_error(&events).is_some(), "{events:?}");
    let reads = grill
        .calls()
        .iter()
        .filter(|(_, id)| id == &init_id)
        .take_while(|(call, _)| call != "kill")
        .filter(|(call, _)| call == "state")
        .count();
    // One second of misses at 250 ms is about five reads; at 50 ms, twenty.
    assert!(
        (3..=8).contains(&reads),
        "{reads} state reads in one second of misses"
    );
}

/// #2293: asking an unanswering runtime again can hold a deploy for the
/// wait's patience, and a running init for its 300 s deadline. Neither
/// outlasts an operator's cancellation: the wait stops at once, kills the
/// init and the deploy ends cancelled.
#[tokio::test]
async fn cancelling_a_deploy_ends_its_init_container_wait() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Running);
    grill.set_state_unavailable_times(&init_id, u32::MAX);
    let task = tokio::spawn(async move { agent.run().await });
    let (events, mut stream) = mpsc::channel(64);
    tx.send(AgentCommand::Deploy {
        config: config_with_init_container(),
        events,
    })
    .await
    .unwrap();
    let ApplyEvent::Accepted { operation_id } = stream.recv().await.unwrap() else {
        panic!("no ID")
    };
    // The init container never reports, and its wait times out only after 300
    // s, so these bounds only catch a hang (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !grill
            .calls()
            .iter()
            .any(|(call, id)| call == "start" && id == &init_id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the init container never started");
    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::CancelDeploy {
        operation_id: operation_id.clone().into(),
        response,
    })
    .await
    .unwrap();
    assert!(
        result
            .await
            .unwrap()
            .unwrap()
            .cancellation_requested_at
            .is_some()
    );
    let mut rest = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while let Some(event) = stream.recv().await {
            rest.push(event);
        }
    })
    .await
    .expect("cancellation did not interrupt the init container wait");
    let message = deploy_error(&rest).expect("a cancelled deploy completed");
    assert!(message.contains("cancellation requested"), "{message}");
    assert!(
        grill
            .calls()
            .iter()
            .any(|(call, id)| call == "kill" && id == &init_id),
        "the cancelled wait left its init container running"
    );
    let (response, result) = oneshot::channel();
    tx.send(AgentCommand::DeployOperations { response })
        .await
        .unwrap();
    assert_eq!(
        result.await.unwrap().history[0].outcome,
        Some(crate::bun::deploy_operations::DeployOperationOutcome::Cancelled)
    );
    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn failing_init_container_reports_the_runtimes_stderr() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let init_id = InstanceId("default__web-0__init-0".to_string());
    grill.set_state(&init_id, ContainerState::Stopped);
    grill.set_exit_code(&init_id, Some(1));
    let owner = tempfile::tempdir().unwrap();
    let stem = owner.path().join("output");
    let reason = "runc run failed: container's cgroup is not empty: 1 process(es) found";
    // Enough earlier noise that only a bounded tail can reach the error.
    let noise = "EARLY-NOISE ".repeat(1_000);
    std::fs::write(
        stem.with_extension("stderr"),
        format!("{noise}\n{reason}\n"),
    )
    .unwrap();
    grill.set_log_stem(&init_id, stem);

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });
    let events = send_deploy(&tx, config_with_init_container()).await;
    shutdown.cancel();
    agent_handle.await.unwrap();

    let message = events
        .iter()
        .find_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("the failed initialiser produced no Error event");
    assert!(
        message.contains(reason),
        "the runtime's reason is missing: {message}"
    );
    assert!(
        message.contains("exited with code 1"),
        "the exit code is missing: {message}"
    );
    assert!(
        message.len() < 1_024,
        "the stderr tail is unbounded ({} bytes)",
        message.len()
    );
}

/// #701: an init container runs its own image, with the app's env and the
/// app's volume and config-file mounts. It used to run in the app's image
/// with no env and only the standard mounts, so a migration couldn't see
/// `DATABASE_URL` and a config generator couldn't write a volume.
#[tokio::test]
async fn init_container_runs_its_own_image_with_the_app_env_and_mounts() {
    let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let own = InstanceId("default__web-0__init-0".to_string());
    let inherited = InstanceId("default__web-0__init-1".to_string());
    for init in [&own, &inherited] {
        grill.set_state(init, ContainerState::Stopped);
        grill.set_exit_code(init, Some(0));
    }
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let config = Config::parse(
        r#"
            [app.web]
            image = "myapp:v1"
            env = { DATABASE_URL = "postgres://db/app" }

            [[app.web.volumes]]
            path = "/data"

            [[app.web.config_file]]
            path = "/etc/web/app.conf"
            content = "key = value"

            [[app.web.init]]
            image = "migrate:v2"
            command = ["migrate"]

            [[app.web.init]]
            command = ["echo", "inherits the app image"]
        "#,
    )
    .unwrap();
    let events = send_deploy(&tx, config).await;
    shutdown.cancel();
    agent_handle.await.unwrap();
    expect_complete(&events);

    let own = grill
        .created_spec(&own)
        .expect("the first init was created");
    assert_eq!(own.root.path, "migrate:v2");
    assert_eq!(own.process.args, vec!["migrate".to_string()]);
    assert!(
        own.process
            .env
            .contains(&"DATABASE_URL=postgres://db/app".to_string()),
        "{:?}",
        own.process.env
    );
    for destination in ["/data", "/etc/web/app.conf"] {
        assert!(
            own.mounts
                .iter()
                .any(|m| m.destination == std::path::Path::new(destination)),
            "init is missing {destination}: {:?}",
            own.mounts
        );
    }
    let inherited = grill
        .created_spec(&inherited)
        .expect("the second init was created");
    assert_eq!(inherited.root.path, "myapp:v1");
}

/// #701: each instance reads its own copy of an inline config file, and the
/// copy goes when the instance does.
#[tokio::test]
async fn stop_removes_each_instances_inline_config_files() {
    let (mut agent, tx, shutdown) = test_agent();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let config = Config::parse(
        r#"
            [app.web]
            image = "myapp:v1"
            replicas = 2

            [[app.web.config_file]]
            path = "/etc/web/app.conf"
            content = "key = value"
        "#,
    )
    .unwrap();
    expect_complete(&send_deploy(&tx, config).await);
    for instance in ["default__web-0", "default__web-1"] {
        let dir = crate::grill::oci::inline_config_dir(volumes.path(), "default", "web", instance);
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 1, "{instance} has its own copy");
    }

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Stop {
        app_name: "web".to_string(),
        namespace: "default".to_string(),
        response: resp_tx,
    })
    .await
    .unwrap();
    resp_rx.await.unwrap().unwrap();
    shutdown.cancel();
    agent_handle.await.unwrap();

    for instance in ["default__web-0", "default__web-1"] {
        let dir = crate::grill::oci::inline_config_dir(volumes.path(), "default", "web", instance);
        assert!(!dir.exists(), "{} survived the stop", dir.display());
    }
}

/// #701: `health.port` defaults the probe's port, not the app's `port`.
/// The rollout gate used to skip the probe when the app had no `port`, so
/// a failing replacement was announced healthy.
#[tokio::test]
async fn rollout_gate_probes_health_port_without_app_port() {
    let port = spawn_health_responder(500).await;
    let (mut agent, tx, shutdown, _grill) = test_agent_with_grill();
    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let v1 = Config::parse("[app.web]\nimage = \"myapp:v1\"\n").unwrap();
    expect_complete(&send_deploy(&tx, v1).await);
    let v2 = Config::parse(&format!(
        r#"
            [app.web]
            image = "myapp:v2"

            [app.web.health]
            path = "/healthz"
            port = {port}

            [app.web.deploy]
            strategy = "rolling"
            health_timeout = "1s"
        "#
    ))
    .unwrap();
    let events = send_deploy(&tx, v2).await;
    shutdown.cancel();
    agent_handle.await.unwrap();

    let error = events
        .iter()
        .find_map(|e| match e {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("the gate must probe health.port and refuse the failing replacement");
    assert!(error.contains("failed its health check"), "{error}");
}

#[test]
fn tail_lines_empty_string() {
    assert_eq!(super::tail_lines("", 5), "");
}

#[test]
fn rolling_health_wait_honours_the_configured_timeout_not_a_5s_cap() {
    // M7: a configured 60s health_timeout must be used in full, not
    // clamped to 5s (which would fail a slow-starting container).
    let spec = |timeout: &str| -> AppSpec {
        toml::from_str(&format!(
            "image = \"web:1\"\n[deploy]\nhealth_timeout = \"{timeout}\""
        ))
        .unwrap()
    };
    assert_eq!(
        super::deploy_worker::effective_health_wait(&spec("60s")),
        std::time::Duration::from_secs(60)
    );
    assert_eq!(
        super::deploy_worker::effective_health_wait(&spec("2s")),
        std::time::Duration::from_secs(2),
        "a short timeout is still honoured exactly"
    );
}

#[test]
fn tail_lines_fewer_than_n() {
    assert_eq!(super::tail_lines("a\nb\n", 5), "a\nb\n");
}

#[test]
fn tail_lines_exactly_n() {
    assert_eq!(super::tail_lines("a\nb\nc\n", 3), "a\nb\nc\n");
}

#[test]
fn tail_lines_more_than_n() {
    assert_eq!(super::tail_lines("a\nb\nc\nd\n", 2), "c\nd\n");
}

#[test]
fn tail_lines_zero_returns_empty() {
    assert_eq!(super::tail_lines("a\nb\nc\n", 0), "");
}

#[test]
fn tail_lines_no_trailing_newline() {
    assert_eq!(super::tail_lines("a\nb\nc", 2), "b\nc");
}

#[test]
fn node_status_serialisation_round_trip() {
    let status = NodeStatus {
        unreachable_since_unix_ms: None,
        labels_unheard: false,
        node_id: "node-1".to_string(),
        address: "192.168.1.1:9116".to_string(),
        api_address: None,
        state: "alive".to_string(),
        incarnation: 42,
        is_council: true,
        is_leader: false,
        labels: BTreeMap::from([("zone".to_string(), "us-east-1a".to_string())]),
    };
    let json = serde_json::to_string(&status).unwrap();
    let decoded: NodeStatus = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.node_id, "node-1");
    assert_eq!(decoded.incarnation, 42);
    assert!(decoded.is_council);
}

#[test]
fn council_status_serialisation_round_trip() {
    let status = CouncilStatus {
        members: vec![CouncilMemberInfo {
            raft_id: 1,
            name: "node-1".to_string(),
            address: "192.168.1.1:9200".to_string(),
            voter: true,
        }],
        leader: Some("node-1".to_string()),
        term: 5,
        last_applied_log: Some(42),
        app_count: 3,
        ..Default::default()
    };
    let json = serde_json::to_string(&status).unwrap();
    let decoded: CouncilStatus = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.term, 5);
    assert_eq!(decoded.leader, Some("node-1".to_string()));
    assert_eq!(decoded.members.len(), 1);
}

fn council_metrics(
    id: u64,
    voters: &[u64],
    learners: &[u64],
    state: openraft::ServerState,
) -> openraft::RaftMetrics<u64, crate::council::types::CouncilNodeInfo> {
    let nodes: std::collections::BTreeMap<u64, crate::council::types::CouncilNodeInfo> = voters
        .iter()
        .chain(learners)
        .map(|id| {
            (
                *id,
                crate::council::types::CouncilNodeInfo {
                    addr: "127.0.0.1:9444".parse().unwrap(),
                    name: format!("node-{id}"),
                },
            )
        })
        .collect();
    let membership = openraft::Membership::new(vec![voters.iter().copied().collect()], nodes);
    let mut metrics = openraft::RaftMetrics::new_initial(id);
    metrics.membership_config =
        std::sync::Arc::new(openraft::StoredMembership::new(None, membership));
    metrics.state = state;
    metrics
}

fn fence(state: crate::council::fence::FenceState) -> Option<crate::council::fence::FenceSnapshot> {
    Some(crate::council::fence::FenceSnapshot {
        epoch: 0,
        recovery_id: None,
        state,
    })
}

#[test]
fn council_role_reads_raft_state_for_a_serving_member() {
    use crate::bun::agent::{CouncilRole, council_role};
    use crate::council::fence::FenceState;
    use openraft::ServerState;
    let serving = fence(FenceState::Serving);
    let leader = council_metrics(1, &[1, 2, 3], &[], ServerState::Leader);
    assert_eq!(council_role(&leader, serving), CouncilRole::Leader);
    let follower = council_metrics(2, &[1, 2, 3], &[], ServerState::Follower);
    assert_eq!(council_role(&follower, serving), CouncilRole::Follower);
    let candidate = council_metrics(2, &[1, 2, 3], &[], ServerState::Candidate);
    assert_eq!(council_role(&candidate, serving), CouncilRole::Candidate);
    let learner = council_metrics(4, &[1, 2, 3], &[4], ServerState::Learner);
    assert_eq!(council_role(&learner, serving), CouncilRole::Learner);
    let worker = council_metrics(9, &[1, 2, 3], &[], ServerState::Learner);
    assert_eq!(council_role(&worker, None), CouncilRole::Worker);
}

#[test]
fn council_role_puts_the_fence_before_what_raft_says() {
    use crate::bun::agent::{CouncilRole, council_role};
    use crate::council::fence::FenceState;
    use openraft::ServerState;
    // A fenced old leader may still think it leads; it must say fenced.
    let stale_leader = council_metrics(1, &[1, 2, 3], &[], ServerState::Leader);
    assert_eq!(
        council_role(&stale_leader, fence(FenceState::Fenced { newer_epoch: 1 })),
        CouncilRole::Fenced
    );
    // #694: a split fences the leader of either half just the same.
    let split = FenceState::Split {
        other_id: crate::council::types::RecoveryId(7),
    };
    assert_eq!(
        council_role(&stale_leader, fence(split)),
        CouncilRole::Fenced
    );
    assert_eq!(
        council_role(&stale_leader, fence(FenceState::Probing)),
        CouncilRole::Starting
    );
}

#[tokio::test]
async fn logs_with_tail_truncates_output() {
    let (mut agent, tx, shutdown) = test_agent();

    let agent_handle = tokio::spawn(async move {
        agent.run().await;
    });

    let events = send_deploy(&tx, basic_config()).await;
    expect_complete(&events);

    let (resp_tx, resp_rx) = oneshot::channel();
    tx.send(AgentCommand::Logs {
        app_name: "web".to_string(),
        namespace: "default".to_string(),
        tail: Some(1),
        response: resp_tx,
    })
    .await
    .unwrap();
    let result = resp_rx.await.unwrap();
    // MockGrill returns empty logs, so tail of empty is still ok
    assert!(result.is_ok());

    shutdown.cancel();
    agent_handle.await.unwrap();
}

// ---- workload adoption (Phase 14) ----

fn adoption_record(
    instance: &str,
    app: &str,
    with_health: bool,
) -> crate::grill::records::InstanceRecord {
    let spec_toml = if with_health {
        "image = \"myapp:v1\"\nport = 8080\n[health]\npath = \"/health\"\n"
    } else {
        "image = \"myapp:v1\"\n"
    };
    let app_spec: AppSpec = toml::from_str(spec_toml).unwrap();
    crate::grill::records::InstanceRecord {
        schema: crate::grill::records::RECORD_SCHEMA,
        instance_id: instance.to_string(),
        namespace: "default".to_string(),
        app_name: app.to_string(),
        replica_index: 0,
        image: "myapp:v1".to_string(),
        runtime: crate::grill::records::RuntimeKind::Process,
        pid: 4242,
        pid_started_at: 1000,
        boot_id: crate::grill::records::current_boot(),
        runc_container_id: None,
        log_stem: None,
        host_port: Some(30123),
        app_spec: Some(app_spec),
        oci_spec: crate::grill::oci::OciSpec {
            managed_volumes: Vec::new(),
            host_path_sources: Vec::new(),
            reusable_executor: false,
            host_process: false,
            initialiser: false,
            writer_lease: false,
            port_mapping: None,
            stop: None,
            root: crate::grill::oci::OciRoot {
                path: "/tmp/test".to_string(),
                readonly: false,
            },
            process: crate::grill::oci::OciProcess {
                no_new_privileges: false,
                rlimits: Vec::new(),
                args: vec!["sleep".to_string(), "60".to_string()],
                env: vec![],
                provider_env: Vec::new(),
                cwd: "/".to_string(),
                user: crate::grill::oci::OciUser { uid: 0, gid: 0 },
                capabilities: None,
                oom_score_adj: None,
                overrides: None,
            },
            mounts: vec![],
            linux: crate::grill::oci::OciLinux {
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
                namespaces: vec![],
                resources: None,
                cgroups_path: None,
                uid_mappings: None,
                gid_mappings: None,
                sysctl: Default::default(),
                devices: Vec::new(),
            },
            runtime_knobs: None,
        },
        rootless_network: None,
        sidecar_restarts: None,
    }
}

#[tokio::test]
async fn portless_redeploy_after_adoption_never_reuses_an_owned_generation() {
    for (runtime_id, generation) in [("default__web-g1-0", 1), ("default__web-g17-0", 17)] {
        let records = tempfile::tempdir().unwrap();
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        agent.set_records_dir(records.path().to_path_buf());
        let mut record = adoption_record(runtime_id, "web", false);
        record.host_port = None;
        crate::grill::records::write_record(records.path(), &record).unwrap();
        grill.set_adopt_result(&InstanceId(runtime_id.into()), true);
        grill.set_pid(std::process::id());
        assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
        // Generation continuity needs no service recovery or guessed VIP.
        let mut config = basic_config();
        config.app.get_mut("web").unwrap().port = None;
        let events = drain_deploy(&mut agent, config).await;
        let expected = format!("default__web-g{}-0", generation + 1);
        let created: Vec<_> = grill
            .calls()
            .into_iter()
            .filter(|(call, _)| call == "create")
            .map(|(_, id)| id.0)
            .collect();
        let persisted = crate::grill::records::load_records(records.path()).unwrap();
        agent.stop_app("web", "default").await.unwrap();
        expect_complete(&events);
        assert_eq!(
            created,
            vec![expected.clone()],
            "adoption must advance rollout identity"
        );
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].instance_id, expected);
    }
}

#[tokio::test]
async fn exhausted_rollout_generation_refuses_without_mutating_the_old_instance() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    agent.next_deploy_gen = u64::MAX;
    let before = grill.calls().len();
    let events = drain_deploy(&mut agent, basic_config()).await;
    let calls = grill.calls();
    agent.stop_app("web", "default").await.unwrap();
    assert!(events.iter().any(|event| matches!(event, ApplyEvent::Error { message, .. } if message.contains("generation exhausted"))), "{events:?}");
    assert_eq!(calls.len(), before);
}

#[tokio::test]
async fn redeploying_the_same_spec_over_a_stopped_replica_runs_one_again() {
    // A retirement whose stop finished but whose address release is
    // still waiting on other nodes leaves the replica stopped and owned,
    // with its service still registered. When the leader hands the
    // placement back, the placement reconciler redeploys the identical
    // spec, and that must converge on a running replica.
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let stop = agent.begin_app_stop("web", "default").await.unwrap();
    agent
        .app_exit_wait(&stop, super::app_stop::OtherNodes::StopNow)
        .await
        .unwrap();
    for id in &stop.instances {
        let instance = agent.supervisor.get_instance_mut(id).unwrap();
        instance.state = instance
            .state
            .transition_to(ContainerState::Stopped)
            .unwrap();
    }
    let running = |agent: &BunAgent<MockGrill>| {
        agent
            .supervisor
            .list_instances()
            .iter()
            .filter(|instance| instance.state == ContainerState::Running)
            .count()
    };
    assert_eq!(running(&agent), 0);

    expect_complete(&drain_deploy(&mut agent, basic_config()).await);

    assert_eq!(running(&agent), 1, "the redeploy left no running replica");
}

fn web_with_replicas(replicas: u32) -> Config {
    let mut config = basic_config();
    config.app.get_mut("web").unwrap().replicas = crate::config::Replicas::Fixed(replicas);
    config
}

fn live_web_ids(agent: &BunAgent<MockGrill>) -> Vec<String> {
    let mut ids: Vec<String> = agent
        .supervisor
        .list_instances()
        .iter()
        .filter(|instance| instance.state == ContainerState::Running)
        .map(|instance| instance.id.0.clone())
        .collect();
    ids.sort();
    ids
}

/// #346: when a node dies, a survivor's share of an app grows by one.
/// The placement reconciler deploys the same spec with a higher replica
/// count, and that used to roll every replica on the node: the healthy
/// ones stopped, a new generation started, and the stopped ones lingered
/// until the dead node's view lease ran out. Only the new replica should
/// start.
#[tokio::test]
async fn raising_the_replica_count_starts_only_the_new_replicas() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, web_with_replicas(1)).await);
    let before = live_web_ids(&agent);
    assert_eq!(before.len(), 1);

    expect_complete(&drain_deploy(&mut agent, web_with_replicas(3)).await);

    let after = live_web_ids(&agent);
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(
        after.contains(&before[0]),
        "the serving replica was replaced"
    );
    assert_eq!(
        agent.supervisor.list_instances().len(),
        3,
        "nothing stopped is left behind"
    );
    let stopped: Vec<_> = grill
        .calls()
        .into_iter()
        .filter(|(call, id)| (call == "stop" || call == "kill") && id.0 == before[0])
        .collect();
    assert!(stopped.is_empty(), "{stopped:?}");
    let backends = agent
        .service_map
        .resolve(&crate::onion::service_id::ServiceId::new("default", "web"))
        .map(|entry| entry.backends.len())
        .unwrap_or(0);
    assert_eq!(backends, 3, "every replica serves");

    // A changed spec still rolls.
    let mut changed = web_with_replicas(3);
    changed.app.get_mut("web").unwrap().image = Some("myapp:v2".into());
    expect_complete(&drain_deploy(&mut agent, changed).await);
    assert!(
        live_web_ids(&agent).iter().all(|id| !after.contains(id)),
        "a new image must replace every replica"
    );
}

/// This node's share of `web`, under the cluster-wide ordinals the leader
/// assigned, the way the placement reconciler hands it over (#398).
fn web_with_ordinals(ordinals: &[u32]) -> Config {
    let mut config = web_with_replicas(ordinals.len() as u32);
    config.app.get_mut("web").unwrap().ordinals = Some(ordinals.to_vec());
    config
}

/// #398: every node used to number its own replicas from 0, so three
/// replicas on three nodes were all `web-0`. An instance takes the ordinal
/// its placement was assigned, keeps it through a rolling deploy, and a
/// node whose share grows starts the new ordinal beside the old ones.
#[tokio::test]
async fn instances_are_created_with_their_assigned_ordinals() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());

    expect_complete(&drain_deploy(&mut agent, web_with_ordinals(&[2, 5])).await);
    assert_eq!(live_web_ids(&agent), ["default__web-2", "default__web-5"]);

    // A replacement for a lost replica lands here and takes its ordinal.
    expect_complete(&drain_deploy(&mut agent, web_with_ordinals(&[2, 4, 5])).await);
    assert_eq!(
        live_web_ids(&agent),
        ["default__web-2", "default__web-4", "default__web-5"]
    );

    // A rolling deploy moves every replica to a new generation under the
    // same ordinals.
    let mut changed = web_with_ordinals(&[2, 4, 5]);
    changed.app.get_mut("web").unwrap().image = Some("myapp:v2".into());
    expect_complete(&drain_deploy(&mut agent, changed).await);
    let rolled = live_web_ids(&agent);
    assert_eq!(rolled.len(), 3, "{rolled:?}");
    let ordinals: Vec<u32> = rolled
        .iter()
        .map(|id| {
            let identity = crate::grill::InstanceIdentity::parse(id).unwrap();
            assert!(identity.generation.is_some(), "{id} was not rolled");
            identity.ordinal
        })
        .collect();
    assert_eq!(ordinals, [2, 4, 5], "{rolled:?}");
}

/// The calls `grill` saw that stop or kill one of `ids`.
fn stops_of(grill: &MockGrill, ids: &[&str]) -> Vec<(String, InstanceId)> {
    grill
        .calls()
        .into_iter()
        .filter(|(call, id)| (call == "stop" || call == "kill") && ids.contains(&id.0.as_str()))
        .collect()
}

/// Whether any of the deploy's progress lines says it rolled the app.
fn rolled(events: &[ApplyEvent]) -> bool {
    events.iter().any(|event| {
        matches!(event, ApplyEvent::Progress { message } if message.contains("rolling redeploy"))
    })
}

/// #1111: when the leader moves one of a node's replicas elsewhere and
/// gives it another, the version is the same, so only the two ordinals
/// change hands. It used to roll every replica on the node to a new
/// generation of the same spec.
#[tokio::test]
async fn a_moved_replica_starts_the_arriving_ordinal_and_retires_the_departing_one() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, web_with_ordinals(&[0, 2])).await);

    let events = drain_deploy(&mut agent, web_with_ordinals(&[0, 3])).await;

    expect_complete(&events);
    assert!(!rolled(&events), "a share move must not roll: {events:?}");
    assert_eq!(live_web_ids(&agent), ["default__web-0", "default__web-3"]);
    assert_eq!(
        agent.supervisor.list_instances().len(),
        2,
        "the departing replica is gone"
    );
    assert!(stops_of(&grill, &["default__web-0"]).is_empty());
    assert!(!stops_of(&grill, &["default__web-2"]).is_empty());
}

/// #1111: a share that loses a replica stops only that one.
#[tokio::test]
async fn a_shrunk_share_retires_only_the_departing_replica() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, web_with_ordinals(&[0, 1, 2])).await);

    let events = drain_deploy(&mut agent, web_with_ordinals(&[0, 2])).await;

    expect_complete(&events);
    assert!(
        !rolled(&events),
        "a smaller share must not roll: {events:?}"
    );
    assert_eq!(live_web_ids(&agent), ["default__web-0", "default__web-2"]);
    assert!(stops_of(&grill, &["default__web-0", "default__web-2"]).is_empty());
    let backends = agent
        .service_map
        .resolve(&crate::onion::service_id::ServiceId::new("default", "web"))
        .map(|entry| entry.backends.len())
        .unwrap_or(0);
    assert_eq!(backends, 2, "the retired replica stops serving");
}

/// #1111: a node whose whole share is swapped for other ordinals of the
/// same version starts the new ones under their own ordinals, without a
/// generation.
#[tokio::test]
async fn a_swapped_share_starts_the_new_ordinals_without_a_new_generation() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, web_with_ordinals(&[0, 2])).await);

    let events = drain_deploy(&mut agent, web_with_ordinals(&[1, 3])).await;

    expect_complete(&events);
    assert!(
        !rolled(&events),
        "a swapped share must not roll: {events:?}"
    );
    assert_eq!(live_web_ids(&agent), ["default__web-1", "default__web-3"]);
    assert_eq!(agent.supervisor.list_instances().len(), 2);
}

/// #1111: a share that moves in the same deploy as a new version still
/// rolls every replica, under the new assignment.
#[tokio::test]
async fn a_moved_share_with_a_new_version_still_rolls() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, web_with_ordinals(&[0, 2])).await);

    let mut changed = web_with_ordinals(&[0, 3]);
    changed.app.get_mut("web").unwrap().image = Some("myapp:v2".into());
    let events = drain_deploy(&mut agent, changed).await;

    expect_complete(&events);
    assert!(rolled(&events), "{events:?}");
    let ordinals: Vec<u32> = live_web_ids(&agent)
        .iter()
        .map(|id| {
            let identity = crate::grill::InstanceIdentity::parse(id).unwrap();
            assert!(identity.generation.is_some(), "{id} was not rolled");
            identity.ordinal
        })
        .collect();
    assert_eq!(ordinals, [0, 3]);
}

/// `budgeted_web` under the ordinals the leader assigned this node.
fn budgeted_web_with_ordinals(image: &str, ordinals: &[u32]) -> Config {
    let mut config = budgeted_web(image, ordinals.len() as u32);
    config.app.get_mut("web").unwrap().ordinals = Some(ordinals.to_vec());
    config
}

/// #1111, from the 0.2.1 jobs soak (#1110): on a full node, a rolling
/// redeploy needs room for a new replica before an old one goes, so moving
/// a replica failed and rolled back. Retiring the departing replica first
/// frees the room the arriving one needs.
#[tokio::test]
async fn a_replica_moves_onto_a_full_node_where_a_redeploy_would_not_fit() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    let budget = agent.execution_budget();
    budget.set_capacity(crate::meat::Resources::new(1000, 1 << 30, 0));
    expect_complete(&drain_deploy(&mut agent, budgeted_web_with_ordinals("web:v1", &[0, 2])).await);

    let events = drain_deploy(&mut agent, budgeted_web_with_ordinals("web:v1", &[0, 3])).await;

    expect_complete(&events);
    assert_eq!(live_web_ids(&agent), ["default__web-0", "default__web-3"]);
    assert!(stops_of(&grill, &["default__web-0"]).is_empty());
    assert!(reported_refusals(&mut agent).await.is_empty());
}

#[tokio::test]
async fn redeploy_does_not_overwrite_a_stopped_or_failed_cleanup_owner() {
    for state in [ContainerState::Stopped, ContainerState::Failed] {
        let records = tempfile::tempdir().unwrap();
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        agent.set_records_dir(records.path().to_path_buf());
        grill.set_pid(std::process::id());
        expect_complete(&drain_deploy(&mut agent, basic_config()).await);
        let old = InstanceId("default__web-0".into());
        let path = crate::grill::records::record_path(records.path(), &old.0);
        let original = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(agent.stop_app("web", "default").await.is_err());
        agent.supervisor.get_instance_mut(&old).unwrap().state = state;
        let events = drain_deploy(&mut agent, basic_config()).await;
        let owned = agent.supervisor.list_instances().len();
        let old_creates = grill
            .calls()
            .iter()
            .filter(|(call, id)| call == "create" && id == &old)
            .count();
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, original).unwrap();
        agent.retire_workload("web", "default").await.unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ApplyEvent::Complete { .. })),
            "{state}: {events:?}"
        );
        assert_eq!(owned, 2, "must retain both owners after cleanup fails");
        assert_eq!(old_creates, 1, "the original identity was created twice");
        assert_eq!(agent.supervisor.port_allocator.allocated_count().await, 0);
    }
}

#[tokio::test]
async fn rolling_replacement_persists_its_launch_spec_for_adoption() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    grill.set_pid(std::process::id());
    let (events, _receiver) = mpsc::channel(128);
    agent.deploy(basic_config(), &events).await;
    let mut replacement = basic_config();
    replacement.app.get_mut("web").unwrap().image = Some("web:v2".to_string());
    let (rolling_events, mut rolling_rx) = mpsc::channel(1);
    let mut deployment = Box::pin(agent.deploy(replacement, &rolling_events));
    let mut observed_during_rollout = false;
    // Records are written with an fsync from a task, which an instrumented
    // build under load does slowly: a hang guard, not a verdict (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            tokio::select! {
                Some(event) = rolling_rx.recv() => {
                    if let ApplyEvent::Progress { message } = event
                        && message.contains("healthy")
                    {
                        assert!(crate::grill::records::load_records(records.path()).unwrap().iter()
                            .any(|record| record.image == "web:v2"));
                        observed_during_rollout = true;
                    }
                }
                _ = &mut deployment => break,
            }
        }
    })
    .await
    .unwrap();
    drop(deployment);
    assert!(observed_during_rollout);
    let persisted = crate::grill::records::load_records(records.path()).unwrap();
    assert_eq!(
        persisted.len(),
        1,
        "the replacement must retain an adoption record"
    );
    assert_eq!(persisted[0].image, "web:v2");
    assert_eq!(
        persisted[0].app_spec.as_ref().unwrap().image.as_deref(),
        Some("web:v2")
    );
    let (mut restarted, _tx, _shutdown, runtime) = test_agent_with_grill();
    restarted.set_records_dir(records.path().to_path_buf());
    restarted.set_volumes_dir(volumes.path().to_path_buf());
    let id = InstanceId(persisted[0].instance_id.clone());
    runtime.set_adopt_result(&id, true);
    assert_eq!(restarted.adopt_recorded_instances().await.unwrap(), 1);
    assert!(restarted.supervisor.get_instance(&id).is_some());
    assert!(
        !runtime
            .calls()
            .iter()
            .any(|(operation, _)| operation == "create")
    );
}

#[tokio::test]
async fn rolling_record_failure_retains_cleanup_ownership_until_directory_recovery() {
    for strategy in ["rolling", "blue-green"] {
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        let records = tempfile::tempdir().unwrap();
        let volumes = tempfile::tempdir().unwrap();
        agent.set_records_dir(records.path().to_path_buf());
        agent.set_volumes_dir(volumes.path().to_path_buf());
        grill.set_pid(std::process::id());
        let initial = drain_deploy(&mut agent, basic_config()).await;
        assert!(matches!(initial.last(), Some(ApplyEvent::Complete { .. })));
        let allocated_before = agent.supervisor.port_allocator.allocated_count().await;
        // Only the replacement's record can't be written: a directory holds
        // its path. The app's spec record must still be written (#2802).
        let blocked = tempfile::tempdir().unwrap();
        std::fs::create_dir(blocked.path().join("default__web-g1-0.json")).unwrap();
        agent.set_records_dir(blocked.path().to_path_buf());
        let replacement = Config::parse(&listening(&format!(
                "[app.web]\nimage = \"web:v2\"\nport = 8080\n[app.web.deploy]\nstrategy = \"{strategy}\"\n"
            ))).unwrap();
        let outcome = drain_deploy(&mut agent, replacement).await;
        assert!(outcome.iter().any(|event| matches!(event, ApplyEvent::Error { message, .. } if message.contains("persist replacement record"))), "{outcome:?}");
        assert!(
            agent
                .supervisor
                .get_instance(&InstanceId("default__web-0".into()))
                .is_some()
        );
        assert_eq!(
            agent.supervisor.port_allocator.allocated_count().await,
            allocated_before + 1
        );
        let created: Vec<_> = grill
            .calls()
            .into_iter()
            .filter(|(op, id)| op == "create" && id.0 != "default__web-0")
            .collect();
        assert_eq!(created.len(), 1);
        let owner = agent.supervisor.get_instance(&created[0].1).unwrap();
        assert_eq!(owner.state, ContainerState::Stopped);
        agent.set_records_dir(records.path().to_path_buf());
        agent
            .finish_retire_bookkeeping(&created[0].1)
            .await
            .unwrap();
        assert_eq!(
            agent.supervisor.port_allocator.allocated_count().await,
            allocated_before
        );
        assert!(agent.supervisor.get_instance(&created[0].1).is_none());
        assert!(
            agent
                .supervisor
                .get_instance(&InstanceId("default__web-0".into()))
                .is_some()
        );

        assert!(
            grill
                .calls()
                .contains(&("kill".to_string(), created[0].1.clone()))
        );
    }
}

#[tokio::test]
async fn apple_launches_persist_records_without_a_host_workload_pid() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Apple);
    let (events, _receiver) = mpsc::channel(128);
    agent.deploy(basic_config(), &events).await;
    assert_eq!(
        crate::grill::records::load_records(records.path())
            .unwrap()
            .len(),
        1
    );
    agent.deploy(basic_config(), &events).await;
    let saved = crate::grill::records::load_records(records.path()).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].runtime, crate::grill::records::RuntimeKind::Apple);
    assert_eq!(saved[0].pid, std::process::id());
    assert!(saved[0].instance_id.contains("-g"));
}

#[tokio::test]
async fn started_rootless_instance_persists_network_recreation_state() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
    grill.set_pid(std::process::id());
    let rootless_network = crate::grill::records::RootlessNetworkRecord {
        api_socket: records.path().join("slirp4netns.sock"),
        owner_pid: 4243,
        owner_pid_started_at: 1001,
        container_pid: 4244,
        port_mapping: Some(crate::grill::oci::PortMapping {
            host_port: 30000,
            container_port: 8080,
        }),
    };
    grill.set_rootless_network(rootless_network.clone());

    let (events, mut event_rx) = mpsc::channel(64);
    agent.deploy(basic_config(), &events).await;
    drop(events);
    while event_rx.recv().await.is_some() {}

    let persisted = crate::grill::records::load_records(records.path()).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].schema, crate::grill::records::RECORD_SCHEMA);
    assert_eq!(persisted[0].boot_id, crate::grill::records::current_boot());
    assert_eq!(persisted[0].rootless_network, Some(rootless_network));
}

/// An adoption record whose workload has a cgroup and resource limits, as
/// a runc instance's has.
pub(super) fn limited_adoption_record(
    instance: &str,
    app: &str,
) -> crate::grill::records::InstanceRecord {
    let mut record = adoption_record(instance, app, false);
    record.oci_spec.linux.cgroups_path = Some(format!("/reliaburger/default/{app}/0"));
    record.oci_spec.linux.resources = Some(crate::grill::oci::OciResources {
        pids: None,
        cpu: Some(crate::grill::oci::OciCpuResources {
            quota: 50_000,
            period: 100_000,
        }),
        memory: Some(crate::grill::oci::OciMemoryResources {
            limit: 128 * 1024 * 1024,
        }),
        unified: std::collections::BTreeMap::from([(
            "memory.high".to_string(),
            "33554432".to_string(),
        )]),
        devices: Vec::new(),
    });
    record
}

/// Whether `ps` reports `pid` as stopped (state `T`).
pub(super) fn process_is_stopped(pid: u32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .trim_start()
        .starts_with('T')
}

/// Wait up to thirty seconds for `pid` to be stopped, or running. The state
/// comes from `ps`, which a busy host runs slowly, and the failure is a
/// state that never comes (#2955).
pub(super) async fn wait_for_stopped(pid: u32, stopped: bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while process_is_stopped(pid) != stopped {
        assert!(
            tokio::time::Instant::now() < deadline,
            "pid {pid} never became stopped={stopped}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Bun keeps a CPU fault's saved `cpu.max` only in memory. A Bun that was
/// killed mid-fault left the cap behind, and the next one adopted the
/// instance without lifting it (#699): the recorded specification says
/// what the limits should be, so adoption writes them back.
#[tokio::test]
async fn adopting_an_instance_restores_its_recorded_cpu_max() {
    let records = tempfile::tempdir().unwrap();
    let mount = tempfile::tempdir().unwrap();
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_cgroup_mount(mount.path().to_path_buf());
    let record = limited_adoption_record("default__web-0", "web");
    let cgroup = mount.path().join("reliaburger/default/web/0");
    std::fs::create_dir_all(&cgroup).unwrap();
    // What a 99% CPU fault, a memory fault and a disk-I/O fault left.
    std::fs::write(cgroup.join("cpu.max"), "1000 100000").unwrap();
    std::fs::write(cgroup.join("memory.high"), "1024").unwrap();
    std::fs::write(
        cgroup.join("io.max"),
        "8:0 rbps=1048576 wbps=1048576 riops=max wiops=max\n",
    )
    .unwrap();
    crate::grill::records::write_record(records.path(), &record).unwrap();
    grill.set_adopt_result(&InstanceId(record.instance_id.clone()), true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let read = |name: &str| std::fs::read_to_string(cgroup.join(name)).unwrap();
    assert_eq!(read("cpu.max"), "50000 100000");
    assert_eq!(read("memory.high"), "33554432");
    assert_eq!(read("io.max"), "8:0 rbps=max wbps=max riops=max wiops=max");
}

/// A pause fault's frozen pids lived only in the old Bun's registry, so an
/// instance paused when Bun died stayed frozen for good (#699).
#[tokio::test]
async fn adopting_an_instance_sends_sigcont_to_its_pids() {
    let records = tempfile::tempdir().unwrap();
    let mount = tempfile::tempdir().unwrap();
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_cgroup_mount(mount.path().to_path_buf());
    let mut main = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let mut worker = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    for child in [&main, &worker] {
        crate::smoker::process::pause_process(child.id() as i32).unwrap();
        wait_for_stopped(child.id(), true).await;
    }
    // The runtime names the main process; the cgroup lists the rest.
    grill.set_pid(main.id());
    let record = limited_adoption_record("default__web-0", "web");
    let cgroup = mount.path().join("reliaburger/default/web/0");
    std::fs::create_dir_all(&cgroup).unwrap();
    std::fs::write(cgroup.join("cgroup.procs"), format!("{}\n", worker.id())).unwrap();
    crate::grill::records::write_record(records.path(), &record).unwrap();
    grill.set_adopt_result(&InstanceId(record.instance_id.clone()), true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    wait_for_stopped(main.id(), false).await;
    wait_for_stopped(worker.id(), false).await;
    for child in [&mut main, &mut worker] {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[tokio::test]
async fn adoption_refuses_conflicting_port_ownership() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    for app in ["web", "api"] {
        let record = adoption_record(&format!("default__{app}-0"), app, false);
        crate::grill::records::write_record(records.path(), &record).unwrap();
        grill.set_adopt_result(&InstanceId(record.instance_id), true);
    }
    assert!(agent.adopt_recorded_instances().await.is_err());
    assert_eq!(agent.supervisor.list_instances().len(), 1);
    assert_eq!(
        crate::grill::records::load_records(records.path())
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn adoption_refuses_a_different_runtime_without_touching_the_record() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let mut record = adoption_record("default__web-0", "web", false);
    record.runtime = crate::grill::records::RuntimeKind::Runc;
    crate::grill::records::write_record(records.path(), &record).unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    assert!(agent.adopt_recorded_instances().await.is_err());
    assert!(grill.calls().is_empty());
    assert_eq!(
        crate::grill::records::load_records(records.path()).unwrap(),
        vec![record]
    );
}

#[tokio::test]
async fn adoption_retains_dead_owner_record_until_identity_cleanup_succeeds() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(records.path(), &record).unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    let identity =
        crate::sesame::identity::instance_identity_dir(volumes.path(), &record.instance_id);
    std::fs::create_dir_all(identity.parent().unwrap()).unwrap();
    std::fs::write(&identity, b"not a directory").unwrap();
    assert!(agent.adopt_recorded_instances().await.is_err());
    assert!(crate::grill::records::record_path(records.path(), &record.instance_id).exists());
    std::fs::remove_file(identity).unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);
    assert!(
        crate::grill::records::load_records(records.path())
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn uncertain_adoption_preserves_the_record_and_identity_for_retry() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(records.path(), &record).unwrap();
    write_test_identity(volumes.path(), &record.instance_id);
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    grill.set_fail_state(true);
    assert!(agent.adopt_recorded_instances().await.is_err());
    assert!(
        crate::grill::records::record_path(records.path(), &record.instance_id).exists(),
        "uncertain runtime inspection discarded durable ownership"
    );
    let identity =
        crate::sesame::identity::instance_identity_dir(volumes.path(), &record.instance_id);
    assert!(
        crate::sesame::identity::load_identity(&identity)
            .unwrap()
            .is_some(),
        "uncertain runtime inspection swept a surviving owner's identity"
    );
    grill.set_fail_state(false);
    grill.set_adopt_result(&InstanceId(record.instance_id.clone()), true);
    agent.adopt_recorded_instances().await.unwrap();
    assert!(
        agent
            .supervisor
            .get_instance(&InstanceId(record.instance_id))
            .is_some()
    );
}

#[tokio::test]
async fn corrupt_adoption_record_never_sweeps_its_workload_identity() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    let instance = "default__web-0";
    std::fs::write(
        records.path().join(format!("{instance}.json")),
        b"{incomplete",
    )
    .unwrap();
    write_test_identity(volumes.path(), instance);
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    assert!(agent.adopt_recorded_instances().await.is_err());
    let identity = crate::sesame::identity::instance_identity_dir(volumes.path(), instance);
    assert!(
        crate::sesame::identity::load_identity(&identity)
            .unwrap()
            .is_some(),
        "unreadable ownership was incorrectly treated as absence"
    );
}

#[tokio::test]
async fn a_retired_stale_record_does_not_stop_the_other_instances_adopting() {
    // #607: the runtime retires a generation whose record names another
    // process; startup carries on with everything else on the node.
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    for (index, app) in ["frontend", "redis"].into_iter().enumerate() {
        let mut record = adoption_record(&format!("default__{app}-0"), app, false);
        record.host_port = Some(30123 + index as u16);
        crate::grill::records::write_record(records.path(), &record).unwrap();
    }
    let stale = InstanceId("default__frontend-0".into());
    let healthy = InstanceId("default__redis-0".into());
    grill.set_adopt_result(&stale, false);
    grill.set_adopt_result(&healthy, true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    assert!(agent.supervisor.get_instance(&stale).is_none());
    assert_eq!(
        agent.supervisor.get_instance(&healthy).unwrap().state,
        ContainerState::Running
    );
    let kept: Vec<_> = crate::grill::records::load_records(records.path())
        .unwrap()
        .into_iter()
        .map(|record| record.instance_id)
        .collect();
    assert_eq!(kept, vec![healthy.0]);
}

/// #2541: on a loaded edge box after a power cut, re-adopting one surviving
/// instance took longer than the adoption timeout. The timeout ended
/// startup, so Bun exited and systemd had to start it again. A slow
/// adoption is an instance whose ownership is unknown: it's fenced and
/// retired, so it starts again through reconciliation, and every other
/// instance on the node is still adopted.
#[tokio::test(start_paused = true)]
async fn an_adoption_past_its_timeout_is_fenced_and_retired_and_bun_starts() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    for (index, app) in ["hello", "redis"].into_iter().enumerate() {
        let mut record = adoption_record(&format!("default__{app}-0"), app, false);
        record.host_port = Some(30123 + index as u16);
        crate::grill::records::write_record(records.path(), &record).unwrap();
    }
    let slow = InstanceId("default__hello-0".into());
    let healthy = InstanceId("default__redis-0".into());
    grill.set_adopt_result(&slow, true);
    grill.set_adopt_result(&healthy, true);
    grill.set_adopt_delay(&slow, std::time::Duration::from_secs(60));

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    assert!(agent.supervisor.get_instance(&slow).is_none());
    assert_eq!(
        agent.supervisor.get_instance(&healthy).unwrap().state,
        ContainerState::Running
    );
    let slow_calls: Vec<String> = grill
        .calls()
        .into_iter()
        .filter(|(_, id)| *id == slow)
        .map(|(op, _)| op)
        .collect();
    let adopted_at = slow_calls.iter().position(|op| op == "adopt").unwrap();
    assert!(
        slow_calls[adopted_at..].iter().any(|op| op == "kill"),
        "the slow instance was never fenced: {slow_calls:?}"
    );
    let kept: Vec<_> = crate::grill::records::load_records(records.path())
        .unwrap()
        .into_iter()
        .map(|record| record.instance_id)
        .collect();
    assert_eq!(kept, vec![healthy.0]);
}

/// Two records beside each other on disk: `stale` is changed by the test,
/// `healthy` matches its runtime launch and must still adopt (#1852).
async fn power_cut_split_fixture(
    stale: crate::grill::records::InstanceRecord,
    stale_launch: Option<crate::grill::oci::OciSpec>,
) -> (
    TestAgent,
    MockGrill,
    tempfile::TempDir,
    InstanceId,
    InstanceId,
) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    let mut healthy = adoption_record("default__redis-0", "redis", false);
    healthy.host_port = Some(30124);
    crate::grill::records::write_record(records.path(), &stale).unwrap();
    crate::grill::records::write_record(records.path(), &healthy).unwrap();
    let stale_id = InstanceId(stale.instance_id.clone());
    let healthy_id = InstanceId(healthy.instance_id.clone());
    let mut launches = vec![crate::grill::RuntimeLaunch {
        instance_id: healthy_id.clone(),
        generation: crate::grill::RuntimeGeneration::process("healthy"),
        spec: healthy.oci_spec.clone(),
        network_reference: None,
    }];
    if let Some(spec) = stale_launch {
        launches.push(crate::grill::RuntimeLaunch {
            instance_id: stale_id.clone(),
            generation: crate::grill::RuntimeGeneration::process("stale"),
            spec,
            network_reference: None,
        });
    }
    grill.set_launch_inventory(launches).await;
    grill.set_adopt_result(&healthy_id, true);
    (agent, grill, records, stale_id, healthy_id)
}

fn kept_records(records: &tempfile::TempDir) -> Vec<String> {
    crate::grill::records::load_records(records.path())
        .unwrap()
        .into_iter()
        .map(|record| record.instance_id)
        .collect()
}

#[tokio::test]
async fn a_record_from_an_earlier_boot_with_no_runtime_launch_is_retired() {
    // #1852: a power cut kept the adoption record but lost the runtime's
    // launch intent. The process died with the boot, so the instance
    // reschedules instead of stopping the node starting.
    let mut stale = adoption_record("default__frontend-0", "frontend", false);
    stale.boot_id = Some("an-earlier-boot".into());
    let (mut agent, grill, records, stale_id, healthy_id) =
        power_cut_split_fixture(stale, None).await;

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    assert!(agent.supervisor.get_instance(&stale_id).is_none());
    assert!(
        !grill
            .calls()
            .iter()
            .any(|(call, id)| call == "adopt" && *id == stale_id)
    );
    assert_eq!(
        agent.supervisor.get_instance(&healthy_id).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(kept_records(&records), vec![healthy_id.0]);
}

#[tokio::test]
async fn a_record_from_this_boot_with_no_runtime_launch_still_refuses_startup() {
    // The record's process may still be running with nothing in the runtime
    // owning it: that's uncertain, so startup keeps refusing and keeps it.
    let stale = adoption_record("default__frontend-0", "frontend", false);
    let (mut agent, _grill, records, stale_id, healthy_id) =
        power_cut_split_fixture(stale, None).await;

    let error = agent.adopt_recorded_instances().await.unwrap_err();
    assert!(
        error.to_string().contains("no runtime launch intent"),
        "{error}"
    );
    let mut kept = kept_records(&records);
    kept.sort();
    assert_eq!(kept, vec![stale_id.0, healthy_id.0]);
}

#[tokio::test]
async fn a_record_conflicting_with_its_runtime_launch_is_retired_and_the_launch_fenced() {
    // #1852: the record and the launch it names were written at different
    // moments. The launch is what the runtime runs, so it's fenced and
    // retired like a launch with no record, and the instance reschedules.
    let stale = adoption_record("default__frontend-0", "frontend", false);
    let mut launched = stale.oci_spec.clone();
    launched.process.args = vec!["sleep".into(), "120".into()];
    let (mut agent, grill, records, stale_id, healthy_id) =
        power_cut_split_fixture(stale, Some(launched)).await;
    grill.set_state(&stale_id, ContainerState::Running);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    let calls = grill.calls();
    assert!(
        calls
            .iter()
            .any(|(call, id)| call == "kill" && *id == stale_id),
        "the conflicting launch kept running: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(call, id)| call == "adopt" && *id == stale_id)
    );
    assert!(agent.supervisor.get_instance(&stale_id).is_none());
    assert_eq!(
        agent.supervisor.get_instance(&healthy_id).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(kept_records(&records), vec![healthy_id.0]);
}

#[tokio::test]
async fn startup_adopts_recorded_instances_instead_of_restarting() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(dir.path(), &record).unwrap();
    agent.set_records_dir(dir.path().to_path_buf());

    let id = InstanceId("default__web-0".to_string());
    grill.set_adopt_result(&id, true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::Running);
    assert_eq!(instance.app_name, "web");
    // Adopted, never created or started by this process.
    let calls = grill.calls();
    assert!(calls.contains(&("adopt".to_string(), id.clone())));
    assert!(!calls.contains(&("create".to_string(), id.clone())));
    assert!(!calls.contains(&("start".to_string(), id)));
}

#[tokio::test]
async fn adoption_refuses_unsupported_or_inconsistent_identities_before_mutation() {
    for (instance, app, namespace, ordinal) in [
        ("web-0", "web", "default", 0),
        ("web-g9-0", "web", "default", 0),
        ("default__web-0", "other", "default", 0),
        ("default__web-0", "web", "other", 0),
        ("default__web-0", "web", "default", 1),
        ("default__Bad-0", "Bad", "default", 0),
        ("bad__namespace__web-0", "web", "bad__namespace", 0),
        ("default__web-g01-0", "web", "default", 0),
        ("payments__web-0", "web", "payments", 0),
    ] {
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        let dir = tempfile::tempdir().unwrap();
        let mut record = adoption_record(instance, app, false);
        record.namespace = namespace.into();
        record.replica_index = ordinal;
        if namespace == "payments" {
            record.app_spec.as_mut().unwrap().namespace = Some("other".into());
        }
        crate::grill::records::write_record(dir.path(), &record).unwrap();
        agent.set_records_dir(dir.path().to_path_buf());
        let runtime_id = InstanceId(instance.into());
        grill.set_adopt_result(&runtime_id, true);
        let result = agent.adopt_recorded_instances().await;
        assert!(result.is_err(), "accepted {record:?}: {result:?}");
        assert!(
            grill.calls().is_empty(),
            "invalid ownership reached the runtime"
        );
        assert!(agent.supervisor.instances.is_empty());
        assert_eq!(
            crate::grill::records::load_records(dir.path()).unwrap(),
            vec![record]
        );
    }
}

#[tokio::test]
async fn adoption_uses_structured_names_to_validate_generation_like_suffixes() {
    for instance in ["default__worker-g9-0", "default__worker-g9-g17-0"] {
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        let dir = tempfile::tempdir().unwrap();
        let record = adoption_record(instance, "worker-g9", false);
        crate::grill::records::write_record(dir.path(), &record).unwrap();
        agent.set_records_dir(dir.path().to_path_buf());
        let id = InstanceId(instance.into());
        grill.set_adopt_result(&id, true);
        assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
        let owner = agent.supervisor.get_instance(&id).unwrap();
        assert_eq!(owner.app_name, "worker-g9");
        assert_eq!(owner.namespace, "default");
        assert_eq!(
            crate::grill::records::load_records(dir.path()).unwrap(),
            vec![record]
        );
    }
}

#[tokio::test]
async fn startup_deletes_stale_records_and_reschedules() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    // MockGrill declines adoption by default (dead process).
    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(dir.path(), &record).unwrap();
    agent.set_records_dir(dir.path().to_path_buf());
    agent.set_volumes_dir(dir.path().join("volumes"));

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);

    // The stale record is gone and nothing was seeded: the normal
    // reconcile path is free to reschedule the instance.
    assert!(
        crate::grill::records::load_records(dir.path())
            .unwrap()
            .is_empty()
    );
    assert!(
        agent
            .supervisor
            .get_instance(&InstanceId("default__web-0".to_string()))
            .is_none()
    );
}

/// Write a real identity bundle into `volumes/.identity/{instance}`
/// and return it, so adoption tests have on-disk state to restore.
fn write_test_identity(
    volumes: &std::path::Path,
    instance: &str,
) -> crate::sesame::types::WorkloadIdentity {
    let uri = crate::sesame::types::SpiffeUri {
        trust_domain: "default".to_string(),
        namespace: "default".to_string(),
        workload_type: crate::sesame::types::WorkloadType::App,
        name: "web".to_string(),
    };
    let hierarchy =
        crate::sesame::ca::generate_ca_hierarchy("default", b"test-ikm-32-bytes!").unwrap();
    let (csr_der, private_key_der) = crate::sesame::identity::create_workload_csr(&uri).unwrap();
    let cert_der = crate::sesame::identity::validate_and_sign_csr(
        &csr_der,
        &uri,
        crate::sesame::types::SerialNumber(42),
        crate::sesame::identity::CertUsage::Mtls,
        &hierarchy.workload.signing_keypair,
        &hierarchy.workload.certificate_params,
        SystemTime::now(),
    )
    .unwrap();
    let identity = crate::sesame::identity::build_identity_bundle(
        uri,
        cert_der,
        private_key_der,
        &[
            hierarchy.workload.ca.certificate_der.clone(),
            hierarchy.root.ca.certificate_der.clone(),
        ],
        "adopted-jwt".to_string(),
        "adopted-api-jwt".to_string(),
    );
    let dir = crate::sesame::identity::instance_identity_dir(volumes, instance);
    crate::sesame::identity::write_identity_files(&identity, &dir, None).unwrap();
    identity
}

/// D9: adoption rebuilds the identity and its rotation schedule from
/// the per-instance directory — no `identity: None`, no fresh CSR.
/// The restored schedule means the next rotation fires exactly when
/// the pre-restart one would have.
#[tokio::test]
async fn adoption_restores_identity_and_rotation_schedule_from_disk() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    agent.set_records_dir(records.path().to_path_buf());

    let written = write_test_identity(volumes.path(), "default__web-0");
    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(records.path(), &record).unwrap();
    let id = InstanceId("default__web-0".to_string());
    grill.set_adopt_result(&id, true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let instance = agent.supervisor.get_instance(&id).unwrap();
    let restored = instance
        .identity
        .as_ref()
        .expect("adopted instance keeps its identity");
    assert_eq!(restored.spiffe_uri, written.spiffe_uri);
    assert_eq!(restored.private_key_der, written.private_key_der);
    assert_eq!(
        restored.next_rotation, written.next_rotation,
        "the rotation schedule is the disk one, not a fresh clock"
    );
    assert_eq!(
        instance.identity_mount.as_deref(),
        Some(
            crate::sesame::identity::instance_identity_dir(volumes.path(), "default__web-0")
                .as_path()
        )
    );

    // The rotation loop fires on the restored schedule: fresh now,
    // then due once the recorded next_rotation passes.
    assert_eq!(
        crate::sesame::identity::rotation_state(restored, written.issued_at),
        crate::sesame::identity::RotationState::Valid
    );
    assert_eq!(
        crate::sesame::identity::rotation_state(
            restored,
            written.next_rotation + std::time::Duration::from_secs(1)
        ),
        crate::sesame::identity::RotationState::NeedsRotation
    );
}

/// PKI7: identity directories with no live owner (an instance that died
/// while bun was down) are swept at adoption, so stale key material
/// never lingers.
#[tokio::test]
async fn adoption_sweeps_orphaned_identity_dirs() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    agent.set_records_dir(records.path().to_path_buf());

    // A live instance's dir and a dead instance's leftovers.
    write_test_identity(volumes.path(), "default__web-0");
    let dead = volumes.path().join(".identity/old-app-0");
    std::fs::create_dir_all(&dead).unwrap();
    std::fs::write(dead.join("key.pem"), b"dead key").unwrap();

    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(records.path(), &record).unwrap();
    let id = InstanceId("default__web-0".to_string());
    grill.set_adopt_result(&id, true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    assert_eq!(
        identity_dir_names(volumes.path()),
        vec!["default__web-0".to_string()],
        "only the adopted instance's identity dir survives"
    );
}

#[tokio::test]
async fn adopted_instances_resume_health_checks() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    let record = adoption_record("default__web-0", "web", true);
    crate::grill::records::write_record(dir.path(), &record).unwrap();
    agent.set_records_dir(dir.path().to_path_buf());

    let id = InstanceId("default__web-0".to_string());
    grill.set_adopt_result(&id, true);
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert!(instance.health_config.is_some());
}

#[tokio::test]
async fn adopted_instance_port_is_reserved() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(dir.path(), &record).unwrap();
    agent.set_records_dir(dir.path().to_path_buf());

    let id = InstanceId("default__web-0".to_string());
    grill.set_adopt_result(&id, true);
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    // The adopted instance's port must not be handed out again.
    assert!(agent.supervisor.port_allocator.is_allocated(30123).await);
}

/// A recorded host app instance, published on its own port 8080 (#2601).
fn host_adoption_record(instance: &str, app: &str) -> crate::grill::records::InstanceRecord {
    let mut record = adoption_record(instance, app, false);
    record.oci_spec.host_process = true;
    record.host_port = Some(8080);
    record
}

/// #2601: two surviving replicas of one host app share its port after a
/// restart, as they did before it, until the last one retires.
#[tokio::test]
async fn adopted_host_app_replicas_share_their_port() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    agent.set_records_dir(dir.path().to_path_buf());
    for instance in ["default__web-0", "default__web-1"] {
        let mut record = host_adoption_record(instance, "web");
        record.replica_index = u32::from(instance.ends_with('1'));
        crate::grill::records::write_record(dir.path(), &record).unwrap();
        grill.set_adopt_result(&InstanceId(instance.into()), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 2);
    let allocator = agent.supervisor.port_allocator.clone();
    agent
        .supervisor
        .retire_instance(&InstanceId("default__web-0".into()))
        .await;
    assert!(allocator.is_allocated(8080).await);
    agent
        .supervisor
        .retire_instance(&InstanceId("default__web-1".into()))
        .await;
    assert!(!allocator.is_allocated(8080).await);
}

/// The launch spec of an instance awaiting startup retirement: a host
/// app's or a container's.
fn retiring_launch_spec(
    instance: &str,
    app: &str,
    host_process: bool,
) -> crate::grill::oci::OciSpec {
    let mut spec = adoption_record(instance, app, false).oci_spec;
    spec.host_process = host_process;
    spec
}

/// A container waiting for its startup retirement keeps its published port
/// until the retirement releases it. A host app's port is its declared one,
/// which its app, another host app or Bun itself may hold by now, so a
/// retiring host app holds nothing and disturbs no one's claim (#2601).
#[tokio::test]
async fn only_a_retiring_container_holds_its_port() {
    let (agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let allocator = agent.supervisor.port_allocator.clone();
    allocator
        .share(8080, &crate::meat::AppId::new("api", "default"))
        .await
        .unwrap();
    // `default__api-g2-0` reads as generation 2 of `api`, but is replica 0
    // of `api-g2`: whichever it is, it takes no claim and is refused none.
    let spec = retiring_launch_spec("default__api-g2-0", "api-g2", true);
    agent.hold_retiring_port(8080, &spec).await.unwrap();
    allocator.release(8080).await.unwrap();
    assert!(
        !allocator.is_allocated(8080).await,
        "a second claim was taken"
    );

    let db = retiring_launch_spec("default__db-0", "db", false);
    agent.hold_retiring_port(30123, &db).await.unwrap();
    assert!(allocator.is_allocated(30123).await);
}

/// A host app awaiting its startup retirement takes no claim in the
/// allocator (#2601), but its process may still listen on its port. The
/// perimeter keeps that port closed to outsiders until the retirement has
/// confirmed the exit (#2537).
#[tokio::test]
async fn a_retiring_host_app_keeps_its_port_in_the_perimeter_until_retired() {
    let (agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let spec = retiring_launch_spec("default__api-0", "api", true);
    // Inside the test agent's port_range, 30000 to 31000.
    agent.hold_retiring_port(30123, &spec).await.unwrap();
    assert!(!agent.supervisor.port_allocator.is_allocated(30123).await);
    assert!(agent.published_ports.wanted().await.contains(&30123));

    agent.release_retiring_port(30123, &spec).await.unwrap();
    assert!(!agent.published_ports.wanted().await.contains(&30123));
}

/// Two different host apps recorded on one port can't both run: the one
/// adopted second is stopped and retired, and Bun starts.
#[tokio::test]
async fn adoption_retires_a_second_host_app_on_the_same_port() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    agent.set_records_dir(dir.path().to_path_buf());
    for app in ["web", "api"] {
        let record = host_adoption_record(&format!("default__{app}-0"), app);
        crate::grill::records::write_record(dir.path(), &record).unwrap();
        grill.set_adopt_result(&InstanceId(record.instance_id), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    assert_eq!(agent.supervisor.list_instances().len(), 1);
    assert_eq!(
        crate::grill::records::load_records(dir.path())
            .unwrap()
            .len(),
        1
    );
}

/// A host app that survived a restart on a port Bun now serves on itself
/// (ingress turned on at 80, say) can't keep it. It's stopped and retired
/// with a reason, and Bun starts, instead of refusing to start at all.
#[tokio::test]
async fn adoption_retires_a_host_app_on_a_port_bun_now_serves() {
    let (tx, rx) = mpsc::channel(8);
    let grill = MockGrill::new();
    let mut agent = BunAgent::new(
        grill.clone(),
        PortAllocator::new(30000, 31000).excluding([8080]),
        rx,
        CancellationToken::new(),
    );
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    let dir = tempfile::tempdir().unwrap();
    agent.set_records_dir(dir.path().to_path_buf());
    let record = host_adoption_record("default__web-0", "web");
    crate::grill::records::write_record(dir.path(), &record).unwrap();
    grill.set_adopt_result(&InstanceId(record.instance_id), true);
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);
    assert!(agent.supervisor.list_instances().is_empty());
    assert!(
        crate::grill::records::load_records(dir.path())
            .unwrap()
            .is_empty()
    );
    assert!(
        events
            .read()
            .await
            .recent(10, None, None)
            .iter()
            .any(|event| event.message.contains("8080")),
        "no event says why web-0 was stopped"
    );
    drop(tx);
}

#[tokio::test]
async fn adoption_never_clobbers_a_tracked_instance() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    agent.set_records_dir(dir.path().to_path_buf());

    // Deploy an instance in THIS process, then drop a record for the
    // same id (as if left behind) — adoption must skip it.
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(basic_config(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let id = InstanceId("default__web-0".to_string());
    assert!(agent.supervisor.get_instance(&id).is_some());
    let record = adoption_record("default__web-0", "web", false);
    crate::grill::records::write_record(dir.path(), &record).unwrap();
    grill.set_adopt_result(&id, true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);
}

// ---------------------------------------------------------------------
// DEP6: exit-aware stop.
// ---------------------------------------------------------------------

/// A stop must SIGTERM, wait for the runtime to confirm exit, and record
/// Stopped only then. If the process ignores SIGTERM the stop escalates
/// to SIGKILL rather than lying that the app is down.
#[tokio::test]
async fn stop_escalates_to_kill_when_process_ignores_sigterm() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    // Escalation, not the length of the grace, is under test here;
    // `stop_reports_stopped_after_exit_without_kill` keeps the default.
    agent.set_stop_grace(std::time::Duration::from_millis(200));

    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(basic_config(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    // The workload refuses SIGTERM: stop() records the call but leaves the
    // state Running. The exit-aware stop must therefore kill().
    grill.set_ignore_stop(true);
    let id = InstanceId("default__web-0".to_string());
    grill.set_state(&id, ContainerState::Running);

    agent.stop_app("web", "default").await.unwrap();

    let calls = grill.calls();
    assert!(
        calls.iter().any(|(op, i)| op == "stop" && i == &id),
        "stop must SIGTERM first"
    );
    assert!(
        calls.iter().any(|(op, i)| op == "kill" && i == &id),
        "stop must escalate to SIGKILL when the process ignores SIGTERM"
    );
}

/// `runc kill` on a loaded host can take seconds to answer. The default
/// confirmation deadline must wait that out rather than report an
/// unconfirmed stop and leave the workload owned for another retry.
#[tokio::test(start_paused = true)]
async fn force_kill_waits_out_a_slow_runtime_within_the_default_deadline() {
    let grill = MockGrill::new();
    let id = InstanceId("default__web-0".to_string());
    grill.set_state(&id, ContainerState::Running);
    grill.set_kill_delay(Some(std::time::Duration::from_secs(5)));

    let deadline = crate::config::node::RuntimeSection::default().stop_confirmation_timeout();
    kill_runtime_instance(&grill, &id, deadline).await.unwrap();

    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Stopped);
}

/// A runtime slower than the configured deadline still yields an
/// unconfirmed stop, so ownership is kept rather than guessed away.
#[tokio::test(start_paused = true)]
async fn force_kill_is_unconfirmed_when_the_runtime_outlasts_the_deadline() {
    let grill = MockGrill::new();
    let id = InstanceId("default__web-0".to_string());
    grill.set_state(&id, ContainerState::Running);
    grill.set_kill_delay(Some(std::time::Duration::from_secs(5)));

    let error = kill_runtime_instance(&grill, &id, std::time::Duration::from_secs(2))
        .await
        .unwrap_err();

    assert!(
        matches!(
            error,
            BunError::StopUnconfirmed {
                reason: "force-kill request timed out",
                ..
            }
        ),
        "expected an unconfirmed force-kill, got {error:?}"
    );
}

/// The agent's kill path uses the configured deadline, not a constant:
/// a kill that outlasts a short configured deadline is unconfirmed.
#[tokio::test]
async fn kill_uses_the_configured_confirmation_deadline() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let id = InstanceId("default__web-0".to_string());
    grill.set_state(&id, ContainerState::Running);
    grill.set_kill_delay(Some(std::time::Duration::from_millis(500)));
    agent.set_stop_confirmation_timeout(std::time::Duration::from_millis(50));

    let error = agent.kill_and_wait_for_exit(&id).await.unwrap_err();

    assert!(
        error.to_string().contains("force-kill request timed out"),
        "expected the configured deadline to expire, got {error}"
    );
}

/// A cooperative stop reports Stopped once the runtime confirms exit, and
/// does not needlessly escalate to kill.
#[tokio::test]
async fn stop_reports_stopped_after_exit_without_kill() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());

    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(basic_config(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    agent.stop_app("web", "default").await.unwrap();

    // The instance is recorded Stopped, and stop did not need to
    // force-kill a cooperative process.
    let id = InstanceId("default__web-0".to_string());
    assert_eq!(
        agent.supervisor.get_instance(&id).map(|i| i.state),
        Some(ContainerState::Stopped),
        "stopped instance should be recorded Stopped after exit"
    );
    let calls = grill.calls();
    assert!(
        calls.iter().any(|(op, i)| op == "stop" && i == &id),
        "stop must SIGTERM"
    );
    assert!(
        !calls.iter().any(|(op, i)| op == "kill" && i == &id),
        "a cooperative stop must not escalate to SIGKILL"
    );
}

// ---------------------------------------------------------------------
// DEP5: drain / surge / max_unavailable.
// ---------------------------------------------------------------------

/// A retire waits for an in-flight request (tracked through the shared
/// drain tracker, as the live Wrapper proxy would report it) to finish
/// before the old container is killed.
#[tokio::test]
async fn retire_waits_for_in_flight_request_before_kill() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(config_with_health(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let id = InstanceId("default__web-0".to_string());
    let drains = agent.drains_handle();

    // Simulate the proxy holding an in-flight request open on the backend
    // that is about to be retired: start the drain and bump its count.
    drains
        .start_drain(&crate::wrapper::draining::DrainCommand {
            app_name: "web".to_string(),
            instance_id: id.0.clone(),
            timeout: std::time::Duration::from_secs(30),
        })
        .await;
    drains.increment_connections(&id.0).await;

    // Kick off the retire on a task; it must block on the drain.
    let stop = InstanceStop::for_policy(None, std::time::Duration::from_secs(30));
    let retire = async {
        drain_instance(&drains, &id, std::time::Duration::from_secs(30)).await;
        stop_runtime_instance(&grill, &id, &stop, std::time::Duration::from_secs(10)).await
    };
    tokio::pin!(retire);

    // While the request is in flight, the retire has not killed anything.
    let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut retire).await;
    assert!(
        early.is_err(),
        "retire finished before the in-flight request drained"
    );
    assert!(
        !grill.calls().iter().any(|(op, i)| op == "kill" && i == &id),
        "old instance killed while a request was still in flight"
    );

    // The request finishes: the drain completes and the retire proceeds.
    drains.decrement_connections(&id.0).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), &mut retire)
        .await
        .expect("retire did not complete after the request drained")
        .unwrap();
    let calls = grill.calls();
    assert!(
        calls.iter().any(|(op, i)| op == "stop" && i == &id),
        "retire must stop the drained instance"
    );
}

/// ING4: a retire waits for an in-flight *WebSocket* splice, not just a
/// plain HTTP request. The WebSocket bumps both counters; the HTTP part of
/// the splice finishes first, but the live WebSocket must keep the drain
/// open until it closes, so the old container isn't killed mid-splice.
#[tokio::test]
async fn retire_waits_for_in_flight_websocket_before_kill() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(config_with_health(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let id = InstanceId("default__web-0".to_string());
    let drains = agent.drains_handle();

    // The proxy would bump both counters at the 101 for a WebSocket.
    drains
        .start_drain(&crate::wrapper::draining::DrainCommand {
            app_name: "web".to_string(),
            instance_id: id.0.clone(),
            timeout: std::time::Duration::from_secs(30),
        })
        .await;
    drains.increment_connections(&id.0).await;
    drains.increment_websocket(&id.0).await;

    let stop = InstanceStop::for_policy(None, std::time::Duration::from_secs(30));
    let retire = async {
        drain_instance(&drains, &id, std::time::Duration::from_secs(30)).await;
        stop_runtime_instance(&grill, &id, &stop, std::time::Duration::from_secs(10)).await
    };
    tokio::pin!(retire);

    // The HTTP half of the splice completes, but the WebSocket is still
    // open, so the retire must not proceed.
    drains.decrement_connections(&id.0).await;
    let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut retire).await;
    assert!(
        early.is_err(),
        "retire finished while a WebSocket splice was still open"
    );
    assert!(
        !grill.calls().iter().any(|(op, i)| op == "kill" && i == &id),
        "old instance killed while a WebSocket was still spliced"
    );

    // The WebSocket closes: the drain completes and the retire proceeds.
    drains.decrement_websocket(&id.0).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), &mut retire)
        .await
        .expect("retire did not complete after the WebSocket closed")
        .unwrap();
    assert!(
        grill.calls().iter().any(|(op, i)| op == "stop" && i == &id),
        "retire must stop the drained instance once the WebSocket closed"
    );
}

/// A rolling redeploy with `max_unavailable = 1` surges the new instances
/// up before retiring the old, so the serving-instance count never drops
/// below `replicas - max_unavailable`. With surge-first, the old instance
/// is only stopped after the new one is healthy.
#[tokio::test]
async fn rolling_redeploy_never_drops_below_target_availability() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let config = Config::parse(
            &listening("[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 1\n\n[app.web.deploy]\nmax_unavailable = 1\ndrain_timeout = \"1s\"\n",)
        )
        .unwrap();

    // Fresh deploy.
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config.clone(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let calls_before = grill.calls().len();

    // Redeploy: rolling path. The new instance is created and started
    // before the old one is stopped/killed.
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let calls: Vec<(String, InstanceId)> = grill.calls().split_off(calls_before);

    // The first "start" of a new (gen-tagged) instance must come before the
    // first "stop"/"kill" of the old default__web-0 — surge-first ordering.
    let first_new_start = calls
        .iter()
        .position(|(op, i)| op == "start" && i.0.contains("-g") && i.0.starts_with("default__web"));
    let first_old_retire = calls
        .iter()
        .position(|(op, i)| (op == "stop" || op == "kill") && i.0 == "default__web-0");
    assert!(
        first_new_start.is_some(),
        "rolling redeploy never started a new instance"
    );
    assert!(
        first_old_retire.is_some(),
        "rolling redeploy never retired the old instance"
    );
    assert!(
        first_new_start < first_old_retire,
        "old instance was retired before the new one started — availability dropped below target"
    );
}

/// M7: `max_surge` bounds how many containers exist at once during a
/// rollout. It used to parse, validate and change nothing — the rollout
/// started every replacement and only then retired every old instance, so
/// a 3-replica app peaked at 6 containers whatever the config said.
///
/// Replay the grill's call log to reconstruct how many instances were live
/// at each moment, and assert the peak.
#[tokio::test]
async fn rolling_redeploy_honours_max_surge() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();

    // 3 replicas, default max_surge = 1, max_unavailable = 0.
    let config = Config::parse(
            &listening("[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 3\n\n[app.web.deploy]\nmax_surge = 1\nmax_unavailable = 0\ndrain_timeout = \"0s\"\n",)
        )
        .unwrap();

    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config.clone(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let calls_before = grill.calls().len();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}
    let calls: Vec<(String, InstanceId)> = grill.calls().split_off(calls_before);

    // Replay: a `start` adds a live instance, a `stop`/`kill` removes one.
    // Three old instances are live when the rollout begins.
    let mut live: std::collections::HashSet<String> =
        (0..3).map(|i| format!("default__web-{i}")).collect();
    let mut peak = live.len();
    for (op, id) in &calls {
        match op.as_str() {
            "start" => {
                live.insert(id.0.clone());
                peak = peak.max(live.len());
            }
            "stop" | "kill" => {
                live.remove(&id.0);
            }
            _ => {}
        }
    }

    assert_eq!(
        peak, 4,
        "peaked at {peak} live instances; max_surge = 1 on 3 replicas allows 4 \
             (the old behaviour peaked at 6)"
    );
}

/// The mirror: `max_surge = 0` with `max_unavailable = 1` must never
/// exceed the replica target, retiring before replacing.
#[tokio::test]
async fn rolling_redeploy_honours_zero_surge() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let config = Config::parse(
            &listening("[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 2\n\n[app.web.deploy]\nmax_surge = 0\nmax_unavailable = 1\ndrain_timeout = \"0s\"\n",)
        )
        .unwrap();

    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config.clone(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let calls_before = grill.calls().len();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}
    let calls: Vec<(String, InstanceId)> = grill.calls().split_off(calls_before);

    let mut live: std::collections::HashSet<String> =
        (0..2).map(|i| format!("default__web-{i}")).collect();
    let mut peak = live.len();
    for (op, id) in &calls {
        match op.as_str() {
            "start" => {
                live.insert(id.0.clone());
                peak = peak.max(live.len());
            }
            "stop" | "kill" => {
                live.remove(&id.0);
            }
            _ => {}
        }
    }

    assert_eq!(
        peak, 2,
        "peaked at {peak}; max_surge = 0 must never exceed the 2-replica target"
    );
}

/// Replay a grill call log and return the most instances of `app` that
/// were live at once, starting from `initially_live`.
fn peak_live_instances(
    calls: &[(String, InstanceId)],
    app_prefix: &str,
    initially_live: &[&str],
) -> usize {
    let mut live: std::collections::HashSet<String> =
        initially_live.iter().map(|id| id.to_string()).collect();
    let mut peak = live.len();
    for (op, id) in calls {
        if !id.0.starts_with(app_prefix) {
            continue;
        }
        match op.as_str() {
            "start" => {
                live.insert(id.0.clone());
                peak = peak.max(live.len());
            }
            "stop" | "kill" => {
                live.remove(&id.0);
            }
            _ => {}
        }
    }
    peak
}

/// V02 soak, 28 Sep 2026: after a power cut mid-upgrade, node 2 redeployed
/// the writer with the default rolling bounds. The replacement
/// (`soak-writer-g1-0`) started on the same managed volume while the old
/// instance was still appending, so two processes wrote `/data/seq` at
/// once and the file got `21926` twice. A managed volume has one writer:
/// an app that has one must retire the old instance before its
/// replacement starts, whatever `max_surge` says.
#[tokio::test]
async fn rolling_redeploy_of_a_volume_app_never_overlaps_writers() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let config = Config::parse(
            "[app.db]\nimage = \"db:v1\"\n\n[[app.db.volumes]]\npath = \"/data\"\n\n[app.db.deploy]\ndrain_timeout = \"0s\"\n",
        )
        .unwrap();

    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config.clone(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}
    assert!(
        grill
            .calls()
            .iter()
            .any(|(op, id)| op == "start" && id.0 == "default__db-0"),
        "the first deploy never started the app"
    );

    let calls_before = grill.calls().len();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    let mut errors = Vec::new();
    while let Some(event) = ev_rx.recv().await {
        if let ApplyEvent::Error { message, .. } = event {
            errors.push(message);
        }
    }
    assert!(errors.is_empty(), "redeploy failed: {errors:?}");
    let calls: Vec<(String, InstanceId)> = grill.calls().split_off(calls_before);

    assert!(
        calls
            .iter()
            .any(|(op, id)| op == "start" && id.0.starts_with("default__db-g")),
        "the redeploy never started a replacement: {calls:?}"
    );
    let peak = peak_live_instances(&calls, "default__db", &["default__db-0"]);
    assert_eq!(
        peak, 1,
        "two instances of a managed-volume app ran at once, both writing the \
             same volume: {calls:?}"
    );
}

/// Blue-green stands the whole new fleet up beside the old one, which
/// for a managed volume means two writers. A volume app rolls
/// stop-first instead.
#[tokio::test]
async fn blue_green_volume_app_redeploys_stop_first() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let config = Config::parse(
            "[app.db]\nimage = \"db:v1\"\n\n[[app.db.volumes]]\npath = \"/data\"\n\n[app.db.deploy]\nstrategy = \"blue-green\"\ndrain_timeout = \"0s\"\nhealth_timeout = \"1s\"\n",
        )
        .unwrap();

    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config.clone(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let calls_before = grill.calls().len();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}
    let calls: Vec<(String, InstanceId)> = grill.calls().split_off(calls_before);

    assert!(
        calls
            .iter()
            .any(|(op, id)| op == "start" && id.0.starts_with("default__db-g")),
        "the redeploy never started a replacement: {calls:?}"
    );
    let peak = peak_live_instances(&calls, "default__db", &["default__db-0"]);
    assert_eq!(peak, 1, "blue and green both ran on one volume: {calls:?}");
}

/// A host-path volume is the operator's to share, so an app with only
/// that keeps its configured surge-first rollout.
#[tokio::test]
async fn host_path_volume_app_keeps_surge_first_rollout() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let shared = tempfile::tempdir().unwrap();
    agent.set_host_path_policy(crate::bun::host_paths::HostPathPolicy::new(
        vec![shared.path().to_path_buf()],
        Vec::new(),
    ));

    let config = Config::parse(&format!(
            "[app.web]\nimage = \"web:v1\"\n\n[[app.web.volumes]]\npath = \"/srv\"\nsource = \"{}\"\n\n[app.web.deploy]\ndrain_timeout = \"0s\"\n",
            shared.path().display()
        ))
        .unwrap();

    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config.clone(), &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let calls_before = grill.calls().len();
    let (ev_tx, mut ev_rx) = mpsc::channel(256);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}
    let calls: Vec<(String, InstanceId)> = grill.calls().split_off(calls_before);

    let peak = peak_live_instances(&calls, "default__web", &["default__web-0"]);
    assert_eq!(peak, 2, "surge-first rollout changed: {calls:?}");
}

/// A deploy config with no room to move in either direction is refused at
/// validation rather than wedging a live rollout (M7).
#[test]
fn both_deploy_bounds_zero_is_rejected_at_validation() {
    let config = Config::parse(
            "[app.web]\nimage = \"web:v1\"\nreplicas = 2\n\n[app.web.deploy]\nmax_surge = 0\nmax_unavailable = 0\n",
        )
        .unwrap();
    let error = config
        .validate()
        .expect_err("both bounds at zero must not validate");
    let message = error.to_string();
    assert!(
        message.contains("max_surge") && message.contains("max_unavailable"),
        "unhelpful error: {message}"
    );
}

// -- Smoker effects and cleanup (CHAOS1) ----------------------------------

fn fault_rule(fault_type: crate::smoker::types::FaultType) -> crate::smoker::types::FaultRule {
    crate::smoker::types::FaultRule::new(
        crate::smoker::types::FaultId(1),
        fault_type,
        "web".into(),
        std::time::Duration::from_secs(30),
        "test".into(),
    )
}

fn register_fault(
    agent: &mut BunAgent<MockGrill>,
    fault_type: crate::smoker::types::FaultType,
    duration: std::time::Duration,
) -> crate::smoker::types::FaultRule {
    agent
        .fault_registry
        .insert(&crate::smoker::types::FaultRequest {
            author: None,
            workload: Default::default(),
            task_index: None,
            fault_type,
            target_service: String::new(),
            namespace: None,
            target_instance: None,
            target_node: Some("node-a".to_string()),
            duration,
            injected_by: "test".to_string(),
            reason: Some("node fault test".to_string()),
            include_leader: false,
            override_safety: false,
            acknowledged: true,
        })
}

#[tokio::test]
async fn dns_fault_refuses_unknown_namespace_or_instance_scope_without_recording_it() {
    let (mut agent, _tx, _shutdown) = test_agent();
    for (namespace, target_instance) in [(None, None), (Some("red".into()), Some("redis-0".into()))]
    {
        let (response, result) = oneshot::channel();
        agent
            .handle_command(AgentCommand::InjectFault {
                reservation: None,
                replica_evidence: None,
                injection: None,
                request: crate::smoker::types::FaultRequest {
                    author: None,
                    workload: Default::default(),
                    task_index: None,
                    fault_type: crate::smoker::types::FaultType::DnsNxdomain,
                    target_service: "redis".into(),
                    namespace,
                    target_instance,
                    target_node: None,
                    duration: std::time::Duration::from_secs(60),
                    injected_by: "test".into(),
                    reason: None,
                    include_leader: false,
                    override_safety: false,
                    acknowledged: true,
                },
                response,
            })
            .await;
        assert!(result.await.unwrap().is_err());
        assert_eq!(agent.fault_registry.iter().count(), 0);
    }
}

#[tokio::test]
async fn workload_fault_without_a_namespace_is_refused_before_recording() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let (response, result) = oneshot::channel();
    agent
        .handle_command(AgentCommand::InjectFault {
            reservation: None,
            replica_evidence: None,
            injection: None,
            request: crate::smoker::types::FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: crate::smoker::types::FaultType::Pause,
                target_service: "web".into(),
                namespace: None,
                target_instance: None,
                target_node: None,
                duration: std::time::Duration::from_secs(60),
                injected_by: "test".into(),
                reason: None,
                include_leader: false,
                override_safety: false,
                acknowledged: true,
            },
            response,
        })
        .await;
    let error = result.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("require a namespace"), "{error}");
    assert_eq!(agent.fault_registry.iter().count(), 0);
}

#[tokio::test]
async fn dns_fault_keeps_its_namespace_and_each_owner_until_clear() {
    use crate::onion::dns::{BoundDnsResponder, DnsConfig};
    let (mut agent, _tx, shutdown) = test_agent();
    let mut map = crate::onion::service_map::ServiceMap::new();
    map.register_app("redis", "red", 6379, None).unwrap();
    map.register_app("redis", "blue", 6379, None).unwrap();
    let (_map_tx, map_rx) = tokio::sync::watch::channel(map);
    let responder = BoundDnsResponder::bind(DnsConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    })
    .await
    .unwrap();
    let address = responder.local_addr().unwrap();
    let task = tokio::spawn(responder.run(map_rx, agent.dns_faults_watch(), shutdown.clone()));
    async fn query(address: std::net::SocketAddr, name: &str) -> u8 {
        let mut packet = vec![0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }
        packet.extend_from_slice(&[0, 0, 1, 0, 1]);
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.send_to(&packet, address).await.unwrap();
        let mut answer = [0; 1500];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            socket.recv_from(&mut answer),
        )
        .await
        .unwrap()
        .unwrap();
        answer[3] & 0xf
    }
    let mut owners = Vec::new();
    for _ in 0..2 {
        let (response, result) = oneshot::channel();
        agent
            .handle_command(AgentCommand::InjectFault {
                reservation: None,
                replica_evidence: None,
                injection: None,
                request: crate::smoker::types::FaultRequest {
                    author: None,
                    workload: Default::default(),
                    task_index: None,
                    fault_type: crate::smoker::types::FaultType::DnsNxdomain,
                    target_service: "redis".into(),
                    namespace: Some("red".into()),
                    target_instance: None,
                    target_node: None,
                    duration: std::time::Duration::from_secs(60),
                    injected_by: "test".into(),
                    reason: None,
                    include_leader: false,
                    override_safety: false,
                    acknowledged: true,
                },
                response,
            })
            .await;
        owners.push(result.await.unwrap().unwrap().id);
    }
    assert_eq!(query(address, "redis.red.internal").await, 3);
    assert_eq!(query(address, "redis.blue.internal").await, 0);
    for (index, id) in owners.into_iter().enumerate() {
        let (response, result) = oneshot::channel();
        agent
            .handle_command(AgentCommand::ClearFault {
                fault_id: id,
                allow_workload_fault: true,
                allow_node_fault: false,
                allow_node_pressure: false,
                response,
            })
            .await;
        result.await.unwrap().unwrap();
        assert_eq!(
            query(address, "redis.red.internal").await,
            if index == 0 { 3 } else { 0 }
        );
        assert_eq!(query(address, "redis.blue.internal").await, 0);
    }
    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn node_fault_fence_reverses_before_acknowledging_and_blocks_late_activation() {
    use crate::smoker::{
        reservation::NodeFaultReservation,
        types::{FaultRequest, FaultType},
    };
    let (mut agent, gate, _) = test_cluster_fault_agent().await;
    let request = FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::NodeKill {
            kill_containers: false,
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some("node-a".into()),
        duration: std::time::Duration::from_secs(30),
        injected_by: "operator".into(),
        reason: None,
        include_leader: true,
        override_safety: true,
        acknowledged: true,
    };
    let mut grant = NodeFaultReservation {
        sequence: 1,
        boot_id: agent.node_fault_fence.boot_id.clone(),
        cleanup_after_unix_ms: 30_000,
        request: request.clone(),
    };
    assert!(agent.fence_node_fault(&grant, true).await.is_err());
    let (response, result) = oneshot::channel();
    agent
        .handle_command(AgentCommand::InjectFault {
            reservation: Some(Box::new(grant.clone())),
            replica_evidence: None,
            injection: None,
            request: request.clone(),
            response,
        })
        .await;
    result.await.unwrap().unwrap();
    assert!(gate.is_quiesced());
    assert!(agent.fence_node_fault(&grant, true).await.is_err());
    agent.fence_node_fault(&grant, false).await.unwrap();
    assert!(!gate.is_quiesced());
    assert!(agent.fault_registry.iter().next().is_none());
    let (response, result) = oneshot::channel();
    agent
        .handle_command(AgentCommand::InjectFault {
            reservation: Some(Box::new(grant.clone())),
            replica_evidence: None,
            injection: None,
            request: request.clone(),
            response,
        })
        .await;
    assert!(result.await.unwrap().is_err());
    assert!(!gate.is_quiesced());
    let old = grant.clone();
    grant.sequence = 2;
    let (response, result) = oneshot::channel();
    agent
        .handle_command(AgentCommand::InjectFault {
            reservation: Some(Box::new(grant.clone())),
            replica_evidence: None,
            injection: None,
            request,
            response,
        })
        .await;
    result.await.unwrap().unwrap();
    agent.fence_node_fault(&old, false).await.unwrap();
    assert!(
        gate.is_quiesced(),
        "an old fence must not reverse a later operation"
    );
    agent.fence_node_fault(&grant, false).await.unwrap();
    assert!(!gate.is_quiesced());
}

#[tokio::test]
async fn clearing_a_reserved_node_fault_reports_its_reservation_until_fenced() {
    use crate::smoker::{
        reservation::NodeFaultReservation,
        types::{FaultRequest, FaultType},
    };
    let (mut agent, gate, _) = test_cluster_fault_agent().await;
    let request = FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: FaultType::NodeKill {
            kill_containers: false,
        },
        target_service: String::new(),
        namespace: None,
        target_instance: None,
        target_node: Some("node-a".into()),
        duration: std::time::Duration::from_secs(30),
        injected_by: "operator".into(),
        reason: None,
        include_leader: true,
        override_safety: true,
        acknowledged: true,
    };
    let grant = NodeFaultReservation {
        sequence: 7,
        boot_id: agent.node_fault_fence.boot_id.clone(),
        cleanup_after_unix_ms: 30_000,
        request: request.clone(),
    };
    let (response, result) = oneshot::channel();
    agent
        .handle_command(AgentCommand::InjectFault {
            reservation: Some(Box::new(grant.clone())),
            replica_evidence: None,
            injection: None,
            request,
            response,
        })
        .await;
    let fault_id = result.await.unwrap().unwrap().id;
    let clear = async |agent: &mut BunAgent<MockGrill>| {
        let (response, result) = oneshot::channel();
        agent
            .handle_command(AgentCommand::ClearFault {
                fault_id,
                allow_workload_fault: false,
                allow_node_fault: true,
                allow_node_pressure: false,
                response,
            })
            .await;
        result.await.unwrap().unwrap()
    };

    // The API waits on this sequence, so "cleared" can mean the cluster
    // has released the slot, not just that this node reopened its gate.
    assert_eq!(clear(&mut agent).await.reservation, Some(7));
    assert!(!gate.is_quiesced());
    assert_eq!(
        clear(&mut agent).await.reservation,
        Some(7),
        "a retried clear must keep waiting until the leader fences the grant"
    );
    agent.fence_node_fault(&grant, true).await.unwrap();
    assert_eq!(clear(&mut agent).await.reservation, None);
}

#[tokio::test]
async fn node_drain_stops_scheduling_but_keeps_cluster_transports() {
    let (mut agent, gate, readiness) = test_cluster_fault_agent().await;
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::NodeDrain,
        std::time::Duration::from_secs(30),
    );

    agent.apply_fault(&rule).await.unwrap();
    assert!(!gate.is_quiesced(), "drain must keep gossip and Raft alive");
    assert!(
        !readiness.snapshot().await.ready,
        "drain must withdraw scheduler readiness"
    );

    let stored = agent.fault_registry.get(rule.id).cloned().unwrap();
    agent.reverse_fault(&stored).await;
    assert!(readiness.snapshot().await.ready);
}

#[tokio::test]
async fn node_kill_quiesces_all_cluster_transports_and_restores() {
    let (mut agent, gate, _readiness) = test_cluster_fault_agent().await;
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::NodeKill {
            kill_containers: false,
        },
        std::time::Duration::from_secs(30),
    );

    agent.apply_fault(&rule).await.unwrap();
    assert!(gate.is_quiesced());

    let stored = agent.fault_registry.get(rule.id).cloned().unwrap();
    agent.reverse_fault(&stored).await;
    assert!(!gate.is_quiesced());
}

#[tokio::test]
async fn node_fault_expiry_restores_the_transport_gate() {
    let (mut agent, gate, _) = test_cluster_fault_agent().await;
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::NodeKill {
            kill_containers: false,
        },
        std::time::Duration::from_millis(1),
    );
    agent.apply_fault(&rule).await.unwrap();
    assert!(gate.is_quiesced());
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    agent.expire_faults().await;
    assert!(agent.fault_registry.is_empty());
    assert!(!gate.is_quiesced());
}

#[tokio::test]
async fn expired_fault_records_fault_expired() {
    let (mut agent, _gate, _) = test_cluster_fault_agent().await;
    let dir = tempfile::tempdir().unwrap();
    let log = crate::bun::audit::AuditLog::open(
        dir.path().join("audit"),
        crate::bun::audit::AuditLimits::from_total(1 << 20),
    )
    .unwrap();
    let mut store = crate::bun::events::EventStore::new();
    store.set_audit_log(log.clone());
    let events = Arc::new(tokio::sync::RwLock::new(store));
    agent.set_event_store(Arc::clone(&events));
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::NodeKill {
            kill_containers: false,
        },
        std::time::Duration::from_millis(1),
    );
    agent.apply_fault(&rule).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    agent.expire_faults().await;

    let ring = events.read().await.recent(10, None, None);
    let expired = ring
        .iter()
        .find(|event| event.action.as_deref() == Some("fault.expired"))
        .expect("expiry is in the event ring");
    assert_eq!(expired.principal.as_deref(), Some("system"));
    assert_eq!(expired.details.get("fault_id"), Some(&rule.id.to_string()));
    // A hang guard: the failure is a record that never lands (#2955).
    // The agent loop doesn't wait for the disk, so the durable copy lands
    // shortly after.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let filter = crate::bun::audit::AuditFilter {
            action: Some("fault.expired".to_string()),
            ..crate::bun::audit::AuditFilter::default()
        };
        if log.query(filter).await.unwrap().len() == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fault.expired never reached the audit log"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn node_fault_refuses_without_a_duration() {
    let (mut agent, _gate, _readiness) = test_cluster_fault_agent().await;
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::NodeKill {
            kill_containers: false,
        },
        std::time::Duration::ZERO,
    );

    let error = agent
        .apply_fault(&rule)
        .await
        .expect_err("node faults must always be reversible by a deadline");
    assert!(error.contains("duration"));
}

#[tokio::test]
async fn node_pressure_refuses_when_server_limits_are_disabled() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::NodePressure {
            cpu_percentage: 80,
            memory_percentage: 90,
        },
        std::time::Duration::from_secs(30),
    );
    let error = agent
        .apply_fault(&rule)
        .await
        .expect_err("pressure must not claim success while server limits are zero");
    assert!(error.contains("configured maximum of 0%"), "{error}");
}

#[tokio::test]
async fn node_fault_clear_needs_explicit_node_authorisation() {
    let (mut agent, gate, _readiness) = test_cluster_fault_agent().await;
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::NodeKill {
            kill_containers: false,
        },
        std::time::Duration::from_secs(30),
    );
    agent.apply_fault(&rule).await.unwrap();

    let (response, result) = oneshot::channel();
    agent
        .handle_command(AgentCommand::ClearFault {
            fault_id: rule.id.0,
            allow_workload_fault: false,
            allow_node_fault: false,
            allow_node_pressure: false,
            response,
        })
        .await;
    assert!(result.await.unwrap().is_err());
    assert!(agent.fault_registry.get(rule.id).is_some());
    assert!(gate.is_quiesced());

    let (response, result) = oneshot::channel();
    agent
        .handle_command(AgentCommand::ClearFault {
            fault_id: rule.id.0,
            allow_workload_fault: false,
            allow_node_fault: true,
            allow_node_pressure: false,
            response,
        })
        .await;
    assert!(result.await.unwrap().is_ok());
    assert!(agent.fault_registry.get(rule.id).is_none());
    assert!(!gate.is_quiesced());
}

#[tokio::test]
async fn service_partition_without_ebpf_is_refused_not_recorded_as_success() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let rule = fault_rule(crate::smoker::types::FaultType::Partition {
        source_app: Some("web".to_string()),
    });
    let error = agent
        .apply_fault(&rule)
        .await
        .expect_err("partition must not claim success without a loaded eBPF path");
    assert!(error.contains("eBPF data path"), "{error}");
}

#[tokio::test]
async fn delay_without_runc_namespaces_and_bandwidth_are_refused_honestly() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let delay = fault_rule(crate::smoker::types::FaultType::Delay {
        delay_ns: 10_000_000,
        jitter_ns: 0,
        source_app: None,
    });
    let error = agent.apply_fault(&delay).await.unwrap_err();
    assert!(
        error.contains("runc runtime") || error.contains("Linux traffic control"),
        "{error}"
    );

    let bandwidth = fault_rule(crate::smoker::types::FaultType::Bandwidth {
        bytes_per_sec: 125_000,
    });
    let error = agent.apply_fault(&bandwidth).await.unwrap_err();
    assert!(error.contains("not implemented"), "{error}");
}

#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn resource_faults_reject_off_linux() {
    // Off Linux there are no cgroups, so a resource fault reports an
    // honest error instead of recording a fake success.
    let (mut agent, _tx, _shutdown) = test_agent();
    let rule = fault_rule(crate::smoker::types::FaultType::CpuStress {
        percentage: 80,
        cores: None,
    });
    let err = agent
        .apply_fault(&rule)
        .await
        .expect_err("cpu stress must reject without cgroups");
    assert!(err.contains("Linux cgroups"), "unexpected reason: {err}");
}

/// A pause freezes the workload's processes, not the process the runtime
/// names as the instance's. On runc that one is the `runc run` launcher,
/// and freezing it left the container running (#2079). A kill still
/// signals the instance's process.
#[tokio::test]
async fn a_pause_signals_the_workload_processes_and_a_kill_the_instance_process() {
    use super::signal_faults::{Signal, SignalTarget, read_pids};
    let grill = MockGrill::new();
    grill.set_pid(100);
    grill.set_workload_pids(vec![200, 201]);
    let targets = [SignalTarget::Instance(InstanceId("default__web-0".into()))];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    assert_eq!(
        read_pids(&grill, &targets, Signal::Pause, deadline).await,
        vec![200, 201]
    );
    assert_eq!(
        read_pids(&grill, &targets, Signal::Resume, deadline).await,
        vec![200, 201]
    );
    assert_eq!(
        read_pids(&grill, &targets, Signal::Kill { count: 0 }, deadline).await,
        vec![100]
    );
}

/// Reversing a Pause fault SIGCONTs the frozen process.
///
/// We freeze a real child with SIGSTOP, then drive `reverse_fault` with
/// the same `Pause` reversal the apply path records. If reversal resumes
/// the process it exits and `waitpid` reaps it; if it doesn't, the child
/// stays stopped and the bounded wait never sees an exit — the test fails
/// on the assertion, not a sleep.
#[cfg(unix)]
#[tokio::test]
async fn clearing_a_pause_resumes_the_process() {
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;

    // A child that exits immediately once it's allowed to run. We reap it
    // via `waitpid` below rather than `Child::wait`, so drop the handle's
    // reaping responsibility to avoid the double-wait clippy flags.
    let child = std::process::Command::new("sh")
        .arg("-c")
        .arg("exit 0")
        .spawn()
        .expect("spawn child");
    let pid = child.id() as i32;
    std::mem::forget(child);
    let nix_pid = Pid::from_raw(pid);

    // Freeze it before it can finish.
    crate::smoker::process::pause_process(pid).expect("pause");

    let mut rule = fault_rule(crate::smoker::types::FaultType::Pause);
    rule.reversal = crate::smoker::types::FaultReversal::Pause(vec![pid]);

    let (mut agent, _tx, _shutdown) = test_agent();
    agent.reverse_fault(&rule).await;

    // Poll waitpid until the resumed child exits. A frozen child never
    // does, so the 30 s bound only catches that; a busy host can take more
    // than a second to schedule it (#2955).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut exited = false;
    while std::time::Instant::now() < deadline {
        match waitpid(nix_pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, _)) | Ok(WaitStatus::Signaled(_, _, _)) => {
                exited = true;
                break;
            }
            Ok(WaitStatus::StillAlive) | Ok(_) => {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Err(_) => break,
        }
    }
    assert!(
        exited,
        "paused process was never resumed by reverse_fault — it stayed frozen"
    );
}

/// A Pause fault with no reversal recorded (e.g. cleared before it ever
/// applied) is a no-op, not a panic.
#[cfg(unix)]
#[tokio::test]
async fn reversing_a_pause_without_state_is_a_noop() {
    let (mut agent, _tx, _shutdown) = test_agent();
    let rule = fault_rule(crate::smoker::types::FaultType::Pause);
    // reversal defaults to None; must not panic or error.
    agent.reverse_fault(&rule).await;
}

/// M1: the replica-minimum rail must run even with no cluster handle. The
/// old `build_safety_context` returned `None` there, so `InjectFault`
/// skipped safety entirely and `fault kill --count 0` could take out a
/// service's last replica. With a locally-known replica count the rail
/// fires and the fault is rejected.
#[tokio::test]
async fn kill_all_is_refused_for_the_last_replica_without_a_cluster() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();

    // One running replica of "web".
    let config = Config::parse(&listening(
        "[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 1\n",
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    // `--count 0` means "all replicas"; killing all of a single-replica
    // service leaves zero survivors.
    let request = crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::Kill { count: 0 },
        target_service: "web".into(),
        namespace: Some("default".into()),
        target_instance: None,
        target_node: None,
        duration: std::time::Duration::from_secs(30),
        injected_by: "test".into(),
        reason: None,
        include_leader: false,
        override_safety: false,
        acknowledged: false,
    };
    let context = agent.build_safety_context(&request, None).await;
    let check = crate::smoker::safety::evaluate_safety(&request, &context);
    assert!(
        !check.approved,
        "killing the last replica must be refused even with no cluster handle"
    );
    assert!(matches!(
        check.violation,
        Some(crate::smoker::types::SafetyViolation::ReplicaMinimum { .. })
    ));
}

/// #2833: with no cluster, the refusal the agent itself gives names the
/// recent kill on its own fault list that still counts a replica as out.
#[tokio::test]
async fn a_local_replica_refusal_names_the_recent_kill() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        "[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 2\n",
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let request = crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::Kill { count: 1 },
        target_service: "web".into(),
        namespace: Some("default".into()),
        target_instance: Some("default/web-0".into()),
        target_node: None,
        duration: std::time::Duration::from_secs(30),
        injected_by: "test".into(),
        reason: None,
        include_leader: false,
        override_safety: false,
        acknowledged: false,
    };
    let first = agent.fault_registry.insert(&request);

    let second = crate::smoker::types::FaultRequest {
        target_instance: Some("default/web-1".into()),
        ..request
    };
    let context = agent.build_safety_context(&second, None).await;
    let check = crate::smoker::safety::evaluate_safety(&second, &context);
    let refusal = check
        .violation
        .expect("the second kill is refused")
        .to_string();
    assert!(
        refusal.contains(&format!("fault {} killed default/web-0", first.id.0)),
        "{refusal}"
    );
    assert!(refusal.contains("until it settles in"), "{refusal}");
}

/// Z2.1: a routed kill of the only replica this node holds is judged
/// against the cluster-wide count the API gathered, not the local one.
#[tokio::test]
async fn cluster_replica_evidence_replaces_the_local_count() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        "[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 1\n",
    ))
    .unwrap();
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    agent.deploy(config, &ev_tx).await;
    drop(ev_tx);
    while ev_rx.recv().await.is_some() {}

    let request = crate::smoker::types::FaultRequest {
        author: None,
        workload: Default::default(),
        task_index: None,
        fault_type: crate::smoker::types::FaultType::Kill { count: 1 },
        target_service: "web".into(),
        namespace: Some("default".into()),
        target_instance: None,
        target_node: None,
        duration: std::time::Duration::from_secs(0),
        injected_by: "test".into(),
        reason: None,
        include_leader: false,
        override_safety: false,
        acknowledged: true,
    };
    let local = agent.build_safety_context(&request, None).await;
    assert!(!crate::smoker::safety::evaluate_safety(&request, &local).approved);

    let evidence = crate::smoker::types::ReplicaEvidence {
        replicas: 3,
        faulted_replicas: 0,
    };
    let cluster = agent.build_safety_context(&request, Some(evidence)).await;
    assert_eq!(cluster.target_service_replicas, 3);
    assert!(crate::smoker::safety::evaluate_safety(&request, &cluster).approved);
}

#[tokio::test]
async fn application_restart_retires_predecessor_artifacts_before_successor_create() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let record = crate::grill::records::record_path(records.path(), &id.0);
    let identity = agent.instance_identity_dir(&id);
    std::fs::write(identity.join("old-generation"), b"old identity material").unwrap();
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.state = ContainerState::Pending;
    instance.restart_count = 1;
    grill.block_creates();
    let task = tokio::spawn(async move {
        agent.drive_pending_restarts_to_completion().await;
    });
    // Creates are held until released: a hang guard only (#2955).
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        grill.wait_for_creates(1),
    )
    .await
    .unwrap();
    let predecessor_record_retired = !record.exists();
    let logical_identity_retained = identity.join("old-generation").exists();
    let successor_identity_prepared = identity.is_dir();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    crate::sesame::identity::cleanup_identity_dir(&identity).unwrap();
    assert!(
        predecessor_record_retired,
        "successor creation retained the predecessor adoption record"
    );
    assert!(
        logical_identity_retained,
        "automatic restart discarded the logical workload identity"
    );
    assert!(
        successor_identity_prepared,
        "successor creation has no identity mount source"
    );
}

#[tokio::test]
async fn application_restart_refuses_successor_creation_until_artifact_cleanup_succeeds() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let records = tempfile::tempdir().unwrap();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_records_dir(records.path().to_path_buf());
    agent.set_volumes_dir(volumes.path().to_path_buf());
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId("default__web-0".into());
    let record = crate::grill::records::record_path(records.path(), &id.0);
    let identity = agent.instance_identity_dir(&id);
    let original = std::fs::read(&record).unwrap();
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.state = ContainerState::Pending;
    instance.restart_count = 1;
    agent.drive_pending_restarts_to_completion().await;
    let creates = grill
        .calls()
        .iter()
        .filter(|(operation, instance)| operation == "create" && instance == &id)
        .count();
    let predecessor_retained = record.exists();
    let pending = agent.supervisor.get_instance(&id).unwrap().state == ContainerState::Pending;
    std::fs::remove_dir(&record).unwrap();
    std::fs::write(&record, original).unwrap();
    assert_eq!(
        creates, 1,
        "a successor was created despite failed artifact cleanup"
    );
    assert!(
        predecessor_retained && pending,
        "restart lost the predecessor cleanup obligation"
    );
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&id).unwrap().state,
        ContainerState::Running
    );
    assert!(record.exists() && identity.is_dir());
    agent.retire_workload("web", "default").await.unwrap();
}

#[tokio::test]
async fn rollout_generations_have_independent_cgroup_paths() {
    for strategy in ["rolling", "blue-green"] {
        let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        grill.set_pid(std::process::id());
        expect_complete(&drain_deploy(&mut agent, basic_config()).await);
        let previous = agent.supervisor.list_instances()[0]
            .oci_spec
            .as_ref()
            .unwrap()
            .linux
            .cgroups_path
            .clone();
        let replacement = Config::parse(&listening(&format!(
            "[app.web]\nimage = 'web:v2'\nport = 8080\n[app.web.deploy]\nstrategy = '{strategy}'\n"
        )))
        .unwrap();
        expect_complete(&drain_deploy(&mut agent, replacement).await);
        let current = agent.supervisor.list_instances()[0]
            .oci_spec
            .as_ref()
            .unwrap()
            .linux
            .cgroups_path
            .clone();
        agent.retire_workload("web", "default").await.unwrap();
        assert!(previous.is_some() && current.is_some());
        assert_ne!(
            previous, current,
            "{strategy} reused its predecessor's cgroup"
        );
    }
}
/// A consumer that runs `default__web-0` itself (`web`, local) and sees
/// another node's `remote`, before the leader's first answer.
struct LocalConsumer {
    agent: BunAgent<MockGrill>,
    local: InstanceId,
    own: crate::onion::types::BackendInstance,
    web: crate::onion::service_id::ServiceId,
    catalog: crate::onion::catalog::EndpointCatalog,
    ingress: Vec<crate::cluster::orchestrate::IngressAssignment>,
    lease: std::sync::Arc<crate::onion::lease::ViewLease>,
}

async fn local_consumer_fixture(root: &std::path::Path) -> LocalConsumer {
    use crate::bun::consumer_owners::ConsumerIdentity;
    use crate::onion::service_id::ServiceId;
    let identity = ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    agent.set_records_dir(root.to_owned());
    let local = InstanceId("default__web-0".into());
    let execution = crate::grill::RuntimeExecution {
        instance_id: local.clone(),
        generation: crate::grill::RuntimeGeneration::process("original"),
    };
    let spec: crate::grill::OciSpec = serde_json::from_value(serde_json::json!({
        "root": {"path": "/fixture", "readonly": true},
        "process": {"args": ["/app"], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
        "mounts": [], "linux": {"namespaces": []},
    }))
    .unwrap();
    agent
        .supervisor
        .grill()
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: local.clone(),
            generation: execution.generation.clone(),
            spec,
            network_reference: None,
        }])
        .await;
    let (mut catalog, ingress) = cluster_publication_fixture();
    let web = ServiceId::new("default", "web");
    let with_web = crate::onion::catalog::EndpointCatalog::rebuild(
        catalog
            .services
            .iter()
            .map(|(qualified, service)| {
                (
                    ServiceId::parse(qualified).unwrap(),
                    service.port,
                    service.backends.clone(),
                )
            })
            .chain([(
                web.clone(),
                8080,
                vec![crate::onion::catalog::CatalogBackend {
                    execution: Some(execution),
                    node_id: "test".into(),
                    node_ip: "192.168.1.1".parse().unwrap(),
                    host_port: 30002,
                    healthy: true,
                }],
            )]),
    )
    .unwrap();
    catalog = with_web;
    let vip = catalog.resolve(&web).unwrap().vip;
    let lease = agent.view_lease_handle();
    assert!(lease.is_valid(), "a standalone view never lapses");
    agent
        .recover_consumer_ownership(&root.join("discovery"), identity)
        .await
        .unwrap();
    assert!(!lease.is_valid(), "nothing routes before the first answer");
    // The instance this node runs, as adoption would register it.
    let own = agent.local_backend(&local, &web, Some("10.0.2.2".parse().unwrap()), 30002, true);
    agent.service_map = crate::onion::service_map::ServiceMap::from_snapshot(&[
        crate::onion::types::ServiceEntry {
            app_name: "web".into(),
            namespace: "default".into(),
            namespace_id: crate::onion::vip::name_to_id("default"),
            app_id: u32::from(vip.0),
            vip,
            port: 8080,
            backends: vec![own.clone()],
            firewall_allow_from: None,
        },
    ])
    .unwrap();
    LocalConsumer {
        agent,
        local,
        own,
        web,
        catalog,
        ingress,
        lease,
    }
}

/// Z6.7: the leader may stop waiting for a node that has been silent past
/// its view lease. That's only safe if the node has stopped routing to
/// other nodes by then. Its own backends are different: only this agent
/// can release their addresses, so they keep serving through a lapse, and
/// the agent refuses to release one while any view it published names it.
#[tokio::test]
async fn a_lapsed_view_lease_keeps_local_backends_until_the_leader_answers() {
    use crate::bun::consumer_owners::ConsumerPhase;
    use crate::onion::service_id::ServiceId;
    let root = tempfile::tempdir().unwrap();
    let LocalConsumer {
        mut agent,
        local,
        own,
        web,
        catalog,
        ingress,
        lease,
    } = local_consumer_fixture(root.path()).await;

    let answer = |generation, response| AgentCommand::SyncClusterConsumer {
        generation,
        catalog: Box::new(catalog.clone()),
        ingress: ingress.clone(),
        withdrawals: vec![],
        requested_at_ns: crate::onion::lease::boot_clock_ns(),
        response,
    };
    let backends = |agent: &BunAgent<MockGrill>, app: &str| {
        agent
            .service_map_tx
            .borrow()
            .resolve(&ServiceId::new("default", app))
            .map(|entry| entry.backends.clone())
    };
    let (response, reply) = oneshot::channel();
    agent.handle_command(answer(1, response)).await;
    agent.finish_consumer_syncs().await;
    assert!(reply.await.unwrap().unwrap().published);
    assert!(lease.is_valid(), "publishing the leader's answer renews it");
    assert_eq!(backends(&agent, "web"), Some(vec![own.clone()]));
    assert_eq!(backends(&agent, "remote").unwrap().len(), 1);

    // The leader stops answering for longer than the lease.
    lease.expire();
    agent.fence_lapsed_view().await.unwrap();
    assert_eq!(
        backends(&agent, "web"),
        Some(vec![own.clone()]),
        "this node's own backend keeps serving"
    );
    assert_eq!(
        backends(&agent, "remote"),
        Some(vec![]),
        "another node's backend stops"
    );
    assert_eq!(agent.consumer_owner().unwrap().phase, ConsumerPhase::Active);
    let routes = agent.routing_table.read().await.list_routes(None);
    assert!(routes.iter().all(|route| route.healthy_backends == 0));
    assert!(
        matches!(
            agent.confirm_producer_release(&local).await,
            Err(BunError::ProducerReleasePending { .. })
        ),
        "a routed local address must not be released"
    );

    // A local change still reaches the local view, but never remote ones.
    agent.service_map.remove_backend(&web, &local.0).unwrap();
    agent.consumer_view_stale = true;
    agent.refresh_consumer_view().await.unwrap();
    assert_eq!(backends(&agent, "web"), Some(vec![]));
    assert_eq!(backends(&agent, "remote"), Some(vec![]));

    // The next answer, even for the same catalogue, restores the rest.
    let (response, reply) = oneshot::channel();
    agent.handle_command(answer(1, response)).await;
    agent.finish_consumer_syncs().await;
    assert!(reply.await.unwrap().unwrap().published);
    assert!(lease.is_valid());
    assert_eq!(agent.consumer_owner().unwrap().phase, ConsumerPhase::Active);
    assert_eq!(backends(&agent, "remote").unwrap().len(), 1);
    assert_eq!(backends(&agent, "web"), Some(vec![]));
}

/// #2712: a WebSocket to a backend this node runs itself keeps its drain
/// when the consumer view drops the backend. This node's deploy drains it
/// for the app's `drain_timeout` and closes it with 1001 before the stop;
/// only a backend another node stops is closed at once.
#[tokio::test]
async fn withdrawing_a_local_backend_leaves_its_websockets_to_the_local_drain() {
    use crate::onion::service_id::ServiceId;
    let root = tempfile::tempdir().unwrap();
    let LocalConsumer {
        mut agent,
        local,
        web,
        catalog,
        ingress,
        ..
    } = local_consumer_fixture(root.path()).await;
    let (response, reply) = oneshot::channel();
    agent
        .handle_command(AgentCommand::SyncClusterConsumer {
            generation: 1,
            catalog: Box::new(catalog),
            ingress,
            withdrawals: vec![],
            requested_at_ns: crate::onion::lease::boot_clock_ns(),
            response,
        })
        .await;
    agent.finish_consumer_syncs().await;
    assert!(reply.await.unwrap().unwrap().published);
    let ids = vec![local.0.clone()];
    let websocket = agent.drains.capture_requests(&ids, true).await.unwrap();

    agent.service_map.remove_backend(&web, &local.0).unwrap();
    agent.consumer_view_stale = true;
    agent.refresh_consumer_view().await.unwrap();

    let routed = agent
        .service_map_tx
        .borrow()
        .resolve(&ServiceId::new("default", "web"))
        .map(|entry| entry.backends.clone());
    assert_eq!(routed, Some(vec![]), "the local backend is still routed");
    assert!(
        agent.drains.is_draining(&local.0).await,
        "the dropped local backend is not draining"
    );
    assert!(
        !websocket[0].is_cancelled(),
        "a WebSocket to this node's own backend lost its drain"
    );
}

#[tokio::test]
async fn durable_consumer_waits_for_http_and_websocket_release_then_recovers_receipt_retry() {
    use crate::bun::consumer_owners::ConsumerIdentity;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("discovery");
    let identity = ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    agent.set_records_dir(root.path().to_owned());
    agent.supervisor.grill().set_launch_inventory(vec![]).await;
    agent
        .recover_consumer_ownership(&path, identity.clone())
        .await
        .unwrap();
    let (catalog, ingress) = cluster_publication_fixture();
    let result = agent
        .synchronise_consumer(1, catalog.clone(), ingress.clone(), vec![])
        .await
        .unwrap();
    assert!(result.published && result.receipts.is_empty());
    let backend = agent.service_map_tx.borrow().resolve_all()[0].backends[0]
        .instance_id
        .clone();
    let http = agent
        .drains
        .capture_requests(std::slice::from_ref(&backend), false)
        .await
        .unwrap();
    let websocket = agent
        .drains
        .capture_requests(std::slice::from_ref(&backend), true)
        .await
        .unwrap();
    let instruction = crate::onion::withdrawal::EndpointWithdrawalInstruction {
        generation: 1,
        services: catalog
            .services
            .iter()
            .map(|(id, service)| {
                (
                    id.clone(),
                    crate::onion::withdrawal::ServiceWithdrawal {
                        service: service.clone(),
                        retire_vip: true,
                    },
                )
            })
            .collect(),
    };
    let result = agent
        .synchronise_consumer(2, Default::default(), vec![], vec![instruction.clone()])
        .await
        .unwrap();
    // The new view publishes at once; the withdrawn backend drains gracefully.
    assert!(result.published && result.receipts.is_empty());
    assert!(
        http.iter().all(|token| !token.is_cancelled()),
        "withdrawal cancelled requests before their drain deadline"
    );
    // #2712: the backend runs on another node, which stops it on its own
    // clock, so its WebSockets close with 1001 now rather than at this
    // node's deadline, after the backend has gone.
    assert!(
        websocket.iter().all(|token| token.is_cancelled()),
        "a WebSocket to a withdrawn remote backend was left open"
    );
    assert!(agent.service_map_tx.borrow().resolve_all().is_empty());
    agent.drains.decrement_connections(&backend).await;
    let result = agent
        .synchronise_consumer(2, Default::default(), vec![], vec![instruction.clone()])
        .await
        .unwrap();
    assert!(result.published && result.receipts.is_empty());
    agent.drains.decrement_connections(&backend).await;
    agent.drains.decrement_websocket(&backend).await;
    let result = agent
        .synchronise_consumer(2, Default::default(), vec![], vec![instruction.clone()])
        .await
        .unwrap();
    assert!(result.published);
    assert_eq!(result.receipts, vec![1]);
    drop(agent);
    let (mut recovered, _, _) = test_cluster_fault_agent().await;
    recovered.set_records_dir(root.path().to_owned());
    recovered
        .supervisor
        .grill()
        .set_launch_inventory(vec![])
        .await;
    recovered
        .recover_consumer_ownership(&path, identity)
        .await
        .unwrap();
    assert!(recovered.service_map_tx.borrow().resolve_all().is_empty());
    assert!(
        recovered
            .synchronise_consumer(1, catalog, ingress, vec![])
            .await
            .is_err()
    );
    let result = recovered
        .synchronise_consumer(2, Default::default(), vec![], vec![instruction])
        .await
        .unwrap();
    assert_eq!(result.receipts, vec![1]);
    let (response, reply) = oneshot::channel();
    recovered
        .handle_command(AgentCommand::SyncClusterConsumer {
            generation: 0,
            catalog: Box::default(),
            ingress: vec![],
            withdrawals: vec![],
            requested_at_ns: crate::onion::lease::boot_clock_ns(),
            response,
        })
        .await;
    recovered.finish_consumer_syncs().await;
    let retry = reply.await.unwrap().unwrap();
    assert!(!retry.published);
    assert_eq!(retry.receipts, vec![1]);
    // Confirmed twice: the second finds it already forgotten.
    for _ in 0..2 {
        let (response, reply) = oneshot::channel();
        recovered
            .handle_command(AgentCommand::ConfirmConsumerReceipt {
                generation: 1,
                response,
            })
            .await;
        reply.await.unwrap().unwrap();
    }
    drop(recovered);
    let journal = crate::bun::discovery_owners::DiscoveryJournal::open(&path).unwrap();
    let consumer = journal.inventory().consumer.as_ref().unwrap();
    assert!(consumer.receipts.is_empty());
    assert_eq!(consumer.publications.len(), 1);
    assert_eq!(consumer.publications[0].generation, 2);
}

async fn fresh_discovery_agent() -> (TestAgent, tempfile::TempDir) {
    let (mut agent, _, _, _) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent.set_records_dir(root.path().join("records"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    (agent, root)
}

async fn discovery_journal_state(
    readiness: &crate::bun::readiness::ReadinessTracker,
) -> Option<crate::bun::readiness::SubsystemState> {
    readiness
        .snapshot()
        .await
        .subsystems
        .into_iter()
        .find(|subsystem| subsystem.name == "discovery:journal")
        .map(|subsystem| subsystem.state)
}

#[tokio::test]
async fn failed_discovery_write_recovers_by_reopening_the_journal() {
    let (mut agent, _root) = fresh_discovery_agent().await;
    let readiness = crate::bun::readiness::ReadinessTracker::new();
    agent.set_readiness_tracker(readiness.clone());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let DiscoveryOwnership::Ready(journal) = &mut agent.discovery_ownership else {
        panic!("fresh discovery ownership is not ready");
    };
    journal.fail_next_write();
    // A publication that changes the inventory: an unchanged one writes
    // nothing, so it couldn't fail (#2636).
    let mut map = crate::onion::service_map::ServiceMap::new();
    map.register(&service, 8080, None).unwrap();
    assert!(
        agent
            .persist_discovery_publication(&service, &map)
            .await
            .is_err()
    );
    assert_eq!(
        discovery_journal_state(&readiness).await,
        Some(crate::bun::readiness::SubsystemState::Degraded),
        "a fenced journal must be visible"
    );
    // A transient ENOSPC or EIO must not fence discovery until restart.
    agent
        .persist_discovery_publication(&service, &map)
        .await
        .unwrap();
    assert!(matches!(
        agent.discovery_ownership,
        DiscoveryOwnership::Ready(_)
    ));
    assert_eq!(
        discovery_journal_state(&readiness).await,
        Some(crate::bun::readiness::SubsystemState::Ready)
    );
}

#[tokio::test]
async fn refused_discovery_update_does_not_fence_the_journal() {
    let (mut agent, _root) = fresh_discovery_agent().await;
    let service = crate::onion::service_id::ServiceId::new("system", "discovery");
    // An invalid consumer identity fails validation before any disk write.
    let refused = agent
        .update_discovery_inventory(&service, |next| {
            next.consumer = Some(crate::bun::consumer_owners::ConsumerOwnership {
                identity: crate::bun::consumer_owners::ConsumerIdentity {
                    node_id: crate::meat::NodeId::new(""),
                    cluster_identity: [0; 32],
                },
                publications: vec![],
                phase: crate::bun::consumer_owners::ConsumerPhase::Withdrawn,
                receipts: Default::default(),
            })
        })
        .await;
    assert!(refused.is_err());
    assert!(
        matches!(agent.discovery_ownership, DiscoveryOwnership::Ready(_)),
        "a refusal that never reached disk fenced discovery"
    );
}

#[tokio::test]
async fn durable_consumer_catalogue_change_keeps_captured_requests_and_view() {
    let (mut agent, _root, catalog) = clustered_allocation_fixture().await;
    let (_, ingress) = cluster_publication_fixture();
    let backend = agent.service_map_tx.borrow().resolve_all()[0].backends[0]
        .instance_id
        .clone();
    let captured = agent
        .drains
        .capture_requests(std::slice::from_ref(&backend), false)
        .await
        .unwrap();
    // A deploy anywhere in the cluster commits a new generation. This
    // node's backends are unchanged, so its requests must not notice.
    let result = agent
        .synchronise_consumer(2, catalog, ingress, vec![])
        .await
        .unwrap();
    assert!(result.published);
    assert!(
        captured.iter().all(|token| !token.is_cancelled()),
        "a catalogue change cancelled requests to an unchanged backend"
    );
    assert!(!agent.drains.is_draining(&backend).await);
    assert_eq!(
        agent.service_map_tx.borrow().resolve_all()[0].backends[0].instance_id,
        backend
    );
    agent.drains.decrement_connections(&backend).await;
}

/// #478: a council recovered from a backup restores the catalogue
/// generation the backup holds, older than what the dead council went on to
/// publish. The node must follow the recovered council's new epoch, and
/// still refuse a leader of the council it replaced.
#[tokio::test]
async fn durable_consumer_follows_a_recovered_council_and_still_refuses_the_replaced_one() {
    let (mut agent, _root, catalog) = clustered_allocation_fixture().await;
    let (_, ingress) = cluster_publication_fixture();
    // The last backup was taken at generation 2; the old council published
    // generation 3 before every voter died.
    agent
        .synchronise_consumer(3, catalog.clone(), ingress.clone(), vec![])
        .await
        .unwrap();
    let mut backup = crate::council::types::DesiredState::default();
    backup.endpoint_withdrawals.generation = 2;
    let recovered =
        crate::council::state_machine::CouncilStateMachine::from_recovered_state(backup)
            .desired_state()
            .await
            .endpoint_withdrawals
            .generation;
    let result = agent
        .synchronise_consumer(recovered, catalog.clone(), ingress.clone(), vec![])
        .await
        .expect("the recovered council's publication was refused");
    assert!(result.published);
    assert!(
        agent
            .synchronise_consumer(4, catalog, ingress, vec![])
            .await
            .is_err(),
        "a leader of the replaced council was accepted after recovery"
    );
}

#[tokio::test]
async fn durable_consumer_history_compacts_once_a_long_capture_releases() {
    let (mut agent, _root, catalog) = clustered_allocation_fixture().await;
    let (_, ingress) = cluster_publication_fixture();
    let backend = agent.service_map_tx.borrow().resolve_all()[0].backends[0]
        .instance_id
        .clone();
    agent
        .drains
        .capture_requests(std::slice::from_ref(&backend), false)
        .await
        .unwrap();
    // The backend leaves the catalogue while a request still holds it, and
    // the cluster keeps publishing. Every change stays retained...
    let empty = crate::onion::catalog::EndpointCatalog::default();
    for generation in 2..=40 {
        let next = if generation % 2 == 0 {
            &empty
        } else {
            &catalog
        };
        let _ = agent
            .synchronise_consumer(generation, next.clone(), ingress.clone(), vec![])
            .await;
    }
    let retained = agent.consumer_owner().unwrap().publications.len();
    assert!(
        retained > 1,
        "views were forgotten while a request held one"
    );
    // ...until the request releases, and then one pass compacts them all.
    agent.drains.decrement_connections(&backend).await;
    agent
        .synchronise_consumer(41, empty, ingress, vec![])
        .await
        .unwrap();
    assert_eq!(agent.consumer_owner().unwrap().publications.len(), 1);
}

#[tokio::test]
async fn durable_consumer_local_change_keeps_the_published_view() {
    let (mut agent, _root, _catalog) = clustered_allocation_fixture().await;
    let service = crate::onion::service_id::ServiceId::new("default", "remote");
    let published = agent.service_map_tx.borrow().resolve_all().len();
    assert_eq!(published, 1);
    // Health probes, restarts and replacements all publish through here.
    agent
        .publish_backend_snapshot(&service, &agent.service_map.clone())
        .await
        .unwrap();
    assert_eq!(
        agent.service_map_tx.borrow().resolve_all().len(),
        published,
        "a local change blanked DNS and ingress"
    );
    assert!(
        !agent
            .routing_table
            .read()
            .await
            .list_routes(None)
            .is_empty()
    );
}

#[tokio::test]
async fn unchanged_health_probe_does_not_rewrite_discovery_ownership() {
    use std::os::unix::fs::MetadataExt;
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent.set_records_dir(root.path().join("records"));
    agent.set_volumes_dir(root.path().join("volumes"));
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    grill.set_pid(std::process::id());
    grill.set_container_ip("10.0.2.5".parse().unwrap());
    grill
        .set_network_reference(original_test_network_reference())
        .await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    let journal = root.path().join("discovery").join("discovery.json");
    agent.publish_instance_health(&id).await.unwrap();
    let before = std::fs::metadata(&journal).unwrap().ino();
    agent.publish_instance_health(&id).await.unwrap();
    assert_eq!(
        std::fs::metadata(&journal).unwrap().ino(),
        before,
        "an unchanged probe result rewrote the discovery journal"
    );
}

#[tokio::test]
async fn durable_consumer_refuses_changed_enrolment_before_recovery() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("discovery");
    let identity = crate::bun::consumer_owners::ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    agent.set_records_dir(root.path().to_owned());
    agent.supervisor.grill().set_launch_inventory(vec![]).await;
    agent
        .recover_consumer_ownership(&path, identity.clone())
        .await
        .unwrap();
    let (catalog, ingress) = cluster_publication_fixture();
    agent
        .synchronise_consumer(3, catalog, ingress, vec![])
        .await
        .unwrap();
    drop(agent);
    let original = std::fs::read(path.join("discovery.json")).unwrap();
    let (mut replacement, _, _) = test_cluster_fault_agent().await;
    replacement.set_records_dir(root.path().to_owned());
    replacement
        .supervisor
        .grill()
        .set_launch_inventory(vec![])
        .await;
    let mut changed = identity;
    changed.cluster_identity = [43; 32];
    assert!(
        replacement
            .recover_consumer_ownership(&path, changed)
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read(path.join("discovery.json")).unwrap(),
        original
    );
    assert!(replacement.service_map_tx.borrow().resolve_all().is_empty());
}
async fn clustered_allocation_fixture() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    crate::onion::catalog::EndpointCatalog,
) {
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    let root = tempfile::tempdir().unwrap();
    agent.set_records_dir(root.path().join("records"));
    agent.supervisor.grill().set_launch_inventory(vec![]).await;
    agent
        .recover_consumer_ownership(
            &root.path().join("discovery"),
            crate::bun::consumer_owners::ConsumerIdentity {
                node_id: crate::meat::NodeId::new("test"),
                cluster_identity: [42; 32],
            },
        )
        .await
        .unwrap();
    let (mut catalog, ingress) = cluster_publication_fixture();
    catalog.services.get_mut("default__remote").unwrap().vip =
        crate::onion::vip::VirtualIP("127.128.43.42".parse().unwrap());
    agent
        .synchronise_consumer(1, catalog.clone(), ingress, vec![])
        .await
        .unwrap();
    // As if the leader had just answered: a lapsed lease would shrink
    // the view to local backends on the next refresh.
    agent
        .renew_view_lease(crate::onion::lease::boot_clock_ns())
        .await;
    (agent, root, catalog)
}

#[tokio::test]
async fn clustered_local_registration_uses_the_committed_vip() {
    let (mut agent, _root, catalog) = clustered_allocation_fixture().await;
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::RegisterServiceApp {
            app_name: "remote".into(),
            namespace: "default".into(),
            port: 8080,
            firewall: None,
            reply,
        })
        .await;
    result.await.unwrap().unwrap();
    let service = crate::onion::service_id::ServiceId::new("default", "remote");
    assert_eq!(
        agent.service_map.resolve(&service).unwrap().vip,
        catalog.resolve(&service).unwrap().vip
    );
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::RegisterServiceApp {
            app_name: "uncommitted".into(),
            namespace: "default".into(),
            port: 8080,
            firewall: None,
            reply,
        })
        .await;
    assert!(
        result.await.unwrap().is_err(),
        "invented an uncommitted cluster allocation"
    );
}

/// A `relish stop` can land mid-rollout: the council withdraws the app's
/// allocation, the next consumer poll drops it from the committed
/// catalogue, and only then does the rollout try to finalise. The failed
/// finalisation must leave the local reservation in place, because the
/// retained replacement's retirement proves withdrawal against it. Losing
/// it made every retry fail with "original service withdrawal is unproven".
#[tokio::test]
async fn failed_rollout_finalisation_keeps_the_reservation_retirement_needs() {
    let (mut agent, _root, _catalog) = clustered_allocation_fixture().await;
    let service = crate::onion::service_id::ServiceId::new("default", "remote");
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::RegisterServiceApp {
            app_name: "remote".into(),
            namespace: "default".into(),
            port: 8080,
            firewall: None,
            reply,
        })
        .await;
    result.await.unwrap().unwrap();
    // The rollout published its replacement before retiring the old one.
    let replacement = InstanceId("default__remote-g1-0".into());
    let backend = agent.local_backend(&replacement, &service, None, 30002, true);
    agent.service_map.add_backend(&service, backend).unwrap();
    agent
        .persist_discovery_publication(&service, &agent.service_map.clone())
        .await
        .unwrap();
    let reserved = agent.service_map.resolve(&service).unwrap().clone();
    agent
        .synchronise_consumer(2, Default::default(), vec![], vec![])
        .await
        .unwrap();

    let spec = Config::parse(&listening("[app.remote]\nimage = 'test:v1'\nport = 8080\n"))
        .unwrap()
        .app
        .remove("remote")
        .unwrap();
    let finalised = agent
        .finalise_rolling_deploy(
            "remote",
            "default",
            &spec,
            &[],
            std::slice::from_ref(&replacement),
            &[(replacement.clone(), Some(30002))].into_iter().collect(),
            &[(replacement.clone(), None)].into_iter().collect(),
            Default::default(),
            Instant::now(),
            std::time::SystemTime::now(),
        )
        .await;
    assert!(
        finalised.is_err(),
        "finalised against a withdrawn allocation"
    );

    let retained = agent.service_map.resolve(&service).cloned();
    assert_eq!(retained.as_ref().map(|entry| entry.vip), Some(reserved.vip));
    // Stop withdraws the replacement's backend, then retirement proves it.
    agent
        .service_map
        .remove_backend(&service, &replacement.0)
        .unwrap();
    agent.retire_discovery_service(&service).await.unwrap();
}

/// Ask the loop to register `default/remote` on `port`, as a fresh deploy
/// does.
async fn register_remote(
    agent: &mut BunAgent<MockGrill>,
    port: u16,
    firewall: Option<Vec<String>>,
) -> Result<(), BunError> {
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::RegisterServiceApp {
            app_name: "remote".into(),
            namespace: "default".into(),
            port,
            firewall,
            reply,
        })
        .await;
    result.await.unwrap()
}

/// #3162 review: a fresh deploy may take a service this node still has
/// registered as its own, but in a cluster only while the council's
/// committed allocation still names it, at the same port and VIP. One the
/// council withdrew, or allocated again under another VIP, isn't this
/// deploy's: it goes through the checks a registration makes.
#[tokio::test]
async fn a_clustered_fresh_deploy_reuses_a_leftover_service_only_under_its_committed_vip() {
    let service = crate::onion::service_id::ServiceId::new("default", "remote");

    // Same allocation: the leftover is reused.
    let (mut agent, _root, _catalog) = clustered_allocation_fixture().await;
    register_remote(&mut agent, 8080, None).await.unwrap();
    register_remote(&mut agent, 8080, None).await.unwrap();

    // The council withdrew the allocation: no reuse, and no launch.
    let (mut agent, _root, _catalog) = clustered_allocation_fixture().await;
    register_remote(&mut agent, 8080, None).await.unwrap();
    agent
        .synchronise_consumer(2, Default::default(), vec![], vec![])
        .await
        .unwrap();
    assert!(
        register_remote(&mut agent, 8080, None).await.is_err(),
        "reused a service the council no longer allocates"
    );

    // Allocated again under another VIP: never served under the old one.
    let (mut agent, _root, catalog) = clustered_allocation_fixture().await;
    register_remote(&mut agent, 8080, None).await.unwrap();
    let stale = agent.service_map.resolve(&service).unwrap().vip;
    let (mut moved, ingress) = (catalog.clone(), cluster_publication_fixture().1);
    let new_vip = crate::onion::vip::VirtualIP("127.128.43.43".parse().unwrap());
    assert_ne!(new_vip, stale);
    moved.services.get_mut("default__remote").unwrap().vip = new_vip;
    agent
        .synchronise_consumer(2, moved, ingress, vec![])
        .await
        .unwrap();
    let registered = register_remote(&mut agent, 8080, None).await;
    assert!(
        registered.is_err() || agent.service_map.resolve(&service).unwrap().vip == new_vip,
        "reused the service under its stale VIP: {registered:?}"
    );
}

/// #3162 review: a leftover service at another port or firewall isn't
/// this deploy's, so the registration refuses it as it always did; the
/// fresh deploy releases an empty one before it gets here.
#[tokio::test]
async fn a_fresh_deploy_never_reuses_a_service_with_another_port_or_firewall() {
    let (mut agent, _, _) = test_agent();
    register_remote(&mut agent, 8080, None).await.unwrap();
    assert!(register_remote(&mut agent, 8081, None).await.is_err());
    let firewall = Some(vec!["default".to_string()]);
    assert!(register_remote(&mut agent, 8080, firewall).await.is_err());
}

/// #3162 review, round 2: a release can stop halfway. Its two journal
/// writes can each outlast a turn, and an instance appearing between asks
/// ends it early, with the journal at `Withdrawn` (or the allocation's
/// removal in flight) and the entry still in the service map. Such a
/// service is on its way out, never a fresh deploy's to reuse: the
/// registration refuses, and the next fresh deploy's release finishes it.
#[tokio::test]
async fn a_fresh_deploy_never_reuses_a_service_whose_release_has_begun() {
    let service = crate::onion::service_id::ServiceId::new("default", "remote");

    let (mut agent, _root, _catalog) = clustered_allocation_fixture().await;
    register_remote(&mut agent, 8080, None).await.unwrap();
    agent
        .write_discovery_inventory(
            &service,
            |next| {
                for owner in &mut next.services {
                    if owner.entry.namespace == "default" && owner.entry.app_name == "remote" {
                        owner.phase = crate::bun::discovery_owners::ServicePhase::Withdrawn;
                    }
                }
            },
            None,
            super::discovery_ownership::WriteOwner::ConsumerStep,
        )
        .await
        .unwrap();
    assert!(
        register_remote(&mut agent, 8080, None).await.is_err(),
        "reused a service the journal records as withdrawn"
    );

    let (mut agent, _root, _catalog) = clustered_allocation_fixture().await;
    register_remote(&mut agent, 8080, None).await.unwrap();
    agent.retired_discovery_services.insert(service.clone());
    assert!(
        register_remote(&mut agent, 8080, None).await.is_err(),
        "reused a service whose allocation's removal is in flight"
    );
}

/// #3162 review, round 2: a replica waiting on other nodes to confirm its
/// retirement is still the app's on this node, so its service stays; once
/// it's gone, the release runs.
#[tokio::test]
async fn releasing_an_empty_service_waits_for_a_deferred_retirement() {
    let (mut agent, _, _, _grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let id = InstanceId(live_web_ids(&agent)[0].clone());
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    // Withdrawn locally, as a deferred retirement is; only other nodes'
    // confirmations are outstanding.
    agent.service_map.remove_backend(&service, &id.0).unwrap();
    agent.deferred_retirements.insert(id.clone());

    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::ReleaseEmptyService {
            app_name: "web".into(),
            namespace: "default".into(),
            reply,
        })
        .await;
    result.await.unwrap().unwrap();
    assert!(
        agent.service_map.resolve(&service).is_some(),
        "released the service under a deferred retirement"
    );

    agent.deferred_retirements.remove(&id);
    agent.supervisor.retire_instance(&id).await;
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::ReleaseEmptyService {
            app_name: "web".into(),
            namespace: "default".into(),
            reply,
        })
        .await;
    result.await.unwrap().unwrap();
    assert!(agent.service_map.resolve(&service).is_none());
}

/// #3162 review: a leftover service that still lists a backend isn't
/// empty, so a fresh deploy doesn't inherit it; the registration refuses
/// as it always did.
#[tokio::test]
async fn a_fresh_deploy_never_reuses_a_service_that_still_lists_a_backend() {
    let (mut agent, _, _) = test_agent();
    register_remote(&mut agent, 8080, None).await.unwrap();
    let service = crate::onion::service_id::ServiceId::new("default", "remote");
    let gone = InstanceId("default__remote-0".into());
    let backend = agent.local_backend(&gone, &service, None, 30002, true);
    agent.service_map.add_backend(&service, backend).unwrap();

    assert!(register_remote(&mut agent, 8080, None).await.is_err());
}

/// Run `config` through the loop's own deploy admission, as the reconciler
/// does, pumping what the loop would: the deploy's ops and any stop it set
/// off. Returns the deploy's events.
async fn deploy_through_admission(
    agent: &mut BunAgent<MockGrill>,
    config: Config,
) -> Vec<ApplyEvent> {
    let (sender, mut receiver) = mpsc::channel(256);
    agent.begin_deploy(config, sender).await;
    let mut events = Vec::new();
    loop {
        tokio::select! {
            Some(op) = agent.deploy_ops_rx.recv() => agent.handle_deploy_op(op).await,
            Some(outcome) = agent.stop_waits.join_next_with_id(),
                if !agent.stop_waits.is_empty() => agent.complete_app_stop(outcome).await,
            event = receiver.recv() => match event {
                Some(event) => events.push(event),
                None => break,
            },
        }
    }
    // A stop the refused deploy set off finishes after the deploy's answer.
    settle_stop_waits(agent).await;
    events
}

/// Record every pending stop's exit wait, as the agent loop would. Each
/// exit wait may ask the loop whether other nodes have dropped its
/// instance (#3221), so the loop's deploy ops are answered meanwhile.
async fn settle_stop_waits(agent: &mut BunAgent<MockGrill>) {
    while !agent.stop_waits.is_empty() {
        tokio::select! {
            Some(op) = agent.deploy_ops_rx.recv() => agent.handle_deploy_op(op).await,
            Some(outcome) = agent.stop_waits.join_next_with_id() => {
                agent.complete_app_stop(outcome).await;
            }
        }
    }
}

/// What #1500's evaluation hit. `web` runs here at its committed VIP, and
/// `relish delete` retires it: the replica stops, but its address waits for
/// the other nodes' withdrawal receipts. An immediate `relish apply` comes
/// back before they arrive, so the council can't reuse the old VIP, which
/// it reserves until every consumer has confirmed, and commits another one.
/// Returns the agent ready to deploy `web` again, the fixture's directory,
/// the old and new VIPs and the original network reference.
async fn reapplied_under_a_new_vip() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    crate::onion::vip::VirtualIP,
    crate::onion::vip::VirtualIP,
    crate::grill::runc_intent::NetworkReference,
) {
    use crate::onion::service_id::ServiceId;
    let (mut agent, root, catalog) = clustered_allocation_fixture().await;
    let grill = agent.supervisor.grill().clone();
    grill.set_pid(std::process::id());
    grill.set_container_ip("10.0.2.5".parse().unwrap());
    let web = ServiceId::new("default", "web");
    let remote_id = ServiceId::new("default", "remote");
    let remote = catalog.services["default__remote"].clone();
    let remote_entry = || (remote_id.clone(), remote.port, remote.backends.clone());
    let (_, ingress) = cluster_publication_fixture();

    let placed = catalog
        .reconcile([remote_entry(), (web.clone(), listening_port(), vec![])])
        .unwrap();
    let old_vip = placed.resolve(&web).unwrap().vip;
    agent
        .synchronise_consumer(2, placed.clone(), ingress.clone(), vec![])
        .await
        .unwrap();
    agent
        .renew_view_lease(crate::onion::lease::boot_clock_ns())
        .await;
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let spec = agent
        .supervisor
        .get_instance(&reference.instance_id)
        .unwrap()
        .oci_spec
        .clone()
        .unwrap();
    grill
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            generation: crate::grill::RuntimeGeneration::runc(reference.generation.as_str()),
            instance_id: reference.instance_id.clone(),
            spec,
            network_reference: Some(crate::grill::runc_intent::NetworkReferenceState::Held(
                reference.clone(),
            )),
        }])
        .await;

    // `relish delete`: the allocation leaves the catalogue, and the retiring
    // replica waits on the other nodes' receipts.
    let deleted = placed.reconcile([remote_entry()]).unwrap();
    agent
        .synchronise_consumer(3, deleted.clone(), ingress.clone(), vec![])
        .await
        .unwrap();
    agent
        .renew_view_lease(crate::onion::lease::boot_clock_ns())
        .await;
    let (client, pending) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::ACCEPTED, String::new())
            .await;
    agent.set_producer_release_client(client);
    let (reply, retired) = oneshot::channel();
    agent
        .request_app_stop("web".into(), "default".into(), StopPurpose::Retire, reply)
        .await;
    settle_stop_waits(&mut agent).await;
    assert!(
        matches!(
            retired.await.unwrap(),
            Err(BunError::ProducerReleasePending { .. })
        ),
        "the retirement should wait for the other nodes"
    );
    pending.abort();
    let _ = pending.await;

    // `relish apply`, straight back: the old VIP is still reserved.
    let reapplied = deleted
        .reconcile_reserving(
            [remote_entry(), (web.clone(), listening_port(), vec![])],
            [old_vip, remote.vip],
        )
        .unwrap();
    let new_vip = reapplied.resolve(&web).unwrap().vip;
    assert_ne!(old_vip, new_vip);
    agent
        .synchronise_consumer(4, reapplied, ingress, vec![])
        .await
        .unwrap();
    agent
        .renew_view_lease(crate::onion::lease::boot_clock_ns())
        .await;
    (agent, root, old_vip, new_vip, reference)
}

/// #1500: once every node has confirmed, the deleted incarnation retires
/// and the re-applied app comes up under its new VIP, with nothing wedged
/// in between and no restart of Bun.
#[tokio::test]
async fn a_reapplied_app_under_a_new_vip_converges_without_a_restart() {
    let (mut agent, root, _old_vip, new_vip, reference) = reapplied_under_a_new_vip().await;
    let grill = agent.supervisor.grill().clone();
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let execution = serde_json::json!({
        "node_id": "test",
        "execution": {
            "instance_id": reference.instance_id,
            "generation": crate::grill::RuntimeGeneration::runc(reference.generation.as_str()),
        },
    })
    .to_string();
    let (client, leader) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::OK, execution).await;
    agent.set_producer_release_client(client);

    // The reconciler sends the deploy again each tick until it completes.
    let mut last = Vec::new();
    for _ in 0..4 {
        last = deploy_through_admission(&mut agent, basic_config()).await;
        if matches!(last.last(), Some(ApplyEvent::Complete { .. })) {
            break;
        }
    }
    leader.abort();
    let _ = leader.await;
    assert!(
        matches!(last.last(), Some(ApplyEvent::Complete { .. })),
        "the re-apply never converged: {last:?}"
    );
    assert_eq!(agent.service_map.resolve(&service).unwrap().vip, new_vip);
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        None,
        "the runtime still holds the old incarnation's address"
    );
    drop(agent);
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let owner = journal
        .inventory()
        .services
        .iter()
        .find(|owner| owner.entry.app_name == "web")
        .unwrap();
    assert_eq!(owner.entry.vip, new_vip);
}

/// #1500's safety half: while the other nodes haven't confirmed, nothing of
/// the new incarnation starts here. The old replica keeps its address, the
/// journal keeps the old VIP, and the deploy says why and leaves the retry
/// to the reconciler.
#[tokio::test]
async fn a_new_allocation_waits_here_until_the_old_incarnation_has_retired() {
    let (mut agent, root, old_vip, _new_vip, reference) = reapplied_under_a_new_vip().await;
    let grill = agent.supervisor.grill().clone();
    let (client, pending) =
        crate::cluster::producer::test_fixture(axum::http::StatusCode::ACCEPTED, String::new())
            .await;
    agent.set_producer_release_client(client);

    let events = deploy_through_admission(&mut agent, basic_config()).await;
    pending.abort();
    let _ = pending.await;

    match events.as_slice() {
        [ApplyEvent::Error { message, .. }] => assert!(
            message.contains("new service allocation"),
            "unexpected refusal: {message}"
        ),
        other => panic!("the deploy went ahead: {other:?}"),
    }
    assert_eq!(
        grill
            .calls()
            .iter()
            .filter(|(operation, _)| operation == "create")
            .count(),
        1,
        "started a replica before the old incarnation retired"
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference.clone()),
        "released the address before the other nodes confirmed"
    );
    assert!(
        agent
            .supervisor
            .get_instance(&reference.instance_id)
            .is_some()
    );
    drop(agent);
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let owner = journal
        .inventory()
        .services
        .iter()
        .find(|owner| owner.entry.app_name == "web")
        .unwrap();
    assert_eq!(owner.entry.vip, old_vip);
}

/// Only a replaced allocation sends a deploy through retirement. A rollout
/// under the allocation the node already has stays a rollout, or every
/// ordinary `apply` would stop the app.
#[tokio::test]
async fn a_deploy_under_the_same_allocation_supersedes_nothing() {
    let (agent, _root, _vip) = consumer_web_fixture().await;
    assert_eq!(agent.superseded_target(&basic_config()), None);
}

/// A changed port replaces the allocation as much as a changed VIP does:
/// the journal refuses either until the old one has retired.
#[tokio::test]
async fn a_changed_port_supersedes_the_old_allocation() {
    use crate::onion::service_id::ServiceId;
    let (mut agent, _root, _vip) = consumer_web_fixture().await;
    let web = ServiceId::new("default", "web");
    let mut moved = agent
        .consumer_owner()
        .unwrap()
        .publications
        .last()
        .unwrap()
        .catalog
        .clone();
    moved.services.get_mut("default__web").unwrap().port = 9090;
    let (_, ingress) = cluster_publication_fixture();
    agent
        .synchronise_consumer(4, moved, ingress, vec![])
        .await
        .unwrap();
    assert_eq!(
        agent
            .superseded_target(&basic_config())
            .map(|target| target.name),
        Some(web.name)
    );
}

/// A reservation with nothing of the app left here has no stop to run, so
/// it can't hold a deploy up.
#[tokio::test]
async fn a_reservation_without_instances_supersedes_nothing() {
    let (mut agent, _root, _catalog) = clustered_allocation_fixture().await;
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::RegisterServiceApp {
            app_name: "remote".into(),
            namespace: "default".into(),
            port: 8080,
            firewall: None,
            reply,
        })
        .await;
    result.await.unwrap().unwrap();
    let mut moved = agent
        .consumer_owner()
        .unwrap()
        .publications
        .last()
        .unwrap()
        .catalog
        .clone();
    moved.services.get_mut("default__remote").unwrap().vip =
        crate::onion::vip::VirtualIP("127.128.43.43".parse().unwrap());
    let (_, ingress) = cluster_publication_fixture();
    agent
        .synchronise_consumer(2, moved, ingress, vec![])
        .await
        .unwrap();
    let config =
        Config::parse(&listening("[app.remote]\nimage = 'test:v1'\nport = 8080\n")).unwrap();
    assert_eq!(agent.superseded_target(&config), None);
}

#[tokio::test]
async fn clustered_local_allocation_retires_without_cancelling_remote_replica_requests() {
    let (mut agent, root, catalog) = clustered_allocation_fixture().await;
    // Restore the exact local reservation; the public view also has a remote replica.
    let mut entry = agent.service_map_tx.borrow().resolve_all()[0].clone();
    let backend = entry.backends[0].instance_id.clone();
    entry.backends.clear();
    agent.service_map = crate::onion::service_map::ServiceMap::from_snapshot(&[entry]).unwrap();
    let service = crate::onion::service_id::ServiceId::new("default", "remote");
    agent
        .persist_discovery_publication(&service, &agent.service_map.clone())
        .await
        .unwrap();
    let guards = agent
        .drains
        .capture_requests(std::slice::from_ref(&backend), false)
        .await
        .unwrap();
    // Only this node's reservation retires. The remote replica keeps
    // serving, so a request it captured must not notice.
    agent.retire_discovery_service(&service).await.unwrap();
    assert!(
        !guards[0].is_cancelled(),
        "retiring a local allocation cancelled a remote replica's request"
    );
    agent.drains.decrement_connections(&backend).await;
    agent.service_map.unregister(&service).unwrap();
    assert_eq!(
        agent
            .service_map_tx
            .borrow()
            .resolve(&service)
            .unwrap()
            .backends[0]
            .instance_id,
        backend
    );
    assert!(
        agent
            .synchronise_consumer(1, catalog.clone(), vec![], vec![])
            .await
            .unwrap()
            .published
    );
    assert_eq!(
        agent.service_map_tx.borrow().resolve(&service).unwrap().vip,
        catalog.resolve(&service).unwrap().vip
    );
    drop(agent);
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    assert!(journal.inventory().services.is_empty());
    assert!(journal.inventory().consumer.is_some());
}
/// V02 soak: a restarted node received a deploy before the council's
/// allocation reached its view. The failed attempt left a Pending
/// instance behind, so every retry became a rollout of a service this
/// node had never published, and the deploy wedged for good.
#[tokio::test]
async fn deploy_before_its_committed_allocation_leaves_nothing_for_the_retry() {
    let (mut agent, _root, catalog) = clustered_allocation_fixture().await;
    agent.supervisor.grill().set_pid(std::process::id());
    let events = drain_deploy(&mut agent, basic_config()).await;
    match events.last() {
        Some(ApplyEvent::Error { message, .. }) => assert!(
            message.contains("committed cluster allocation"),
            "unexpected failure: {message}"
        ),
        other => panic!("deploy ran without its allocation: {other:?}"),
    }
    assert!(
        agent
            .supervisor
            .list_instances()
            .iter()
            .all(|instance| instance.app_name != "web"),
        "the failed attempt left instances for its retry to replace"
    );
    assert!(
        !agent
            .supervisor
            .grill()
            .calls()
            .iter()
            .any(|(_, id)| id.0.starts_with("default__web")),
        "the failed attempt touched the runtime"
    );

    // The allocation arrives; the retry is an ordinary fresh deploy.
    let (_, ingress) = cluster_publication_fixture();
    let remote = catalog.services["default__remote"].clone();
    let committed = catalog
        .reconcile([
            (
                crate::onion::service_id::ServiceId::new("default", "remote"),
                remote.port,
                remote.backends,
            ),
            (
                crate::onion::service_id::ServiceId::new("default", "web"),
                listening_port(),
                vec![],
            ),
        ])
        .unwrap();
    agent
        .synchronise_consumer(2, committed, ingress, vec![])
        .await
        .unwrap();
    agent
        .renew_view_lease(crate::onion::lease::boot_clock_ns())
        .await;
    let events = drain_deploy(&mut agent, basic_config()).await;
    let (_, instances) = expect_complete(&events);
    assert_eq!(instances, ["default__web-0".to_string()]);
}

/// A consumer node running `web-0`, whose published view of `web` also
/// names a replica on another node. Returns the agent, its records and
/// `web`'s VIP.
async fn consumer_web_fixture() -> (
    BunAgent<MockGrill>,
    tempfile::TempDir,
    crate::onion::vip::VirtualIP,
) {
    use crate::onion::catalog::CatalogBackend;
    use crate::onion::service_id::ServiceId;
    let (mut agent, root, catalog) = clustered_allocation_fixture().await;
    agent.supervisor.grill().set_pid(std::process::id());
    let (_, ingress) = cluster_publication_fixture();
    let web = ServiceId::new("default", "web");
    let remote = catalog.services["default__remote"].clone();
    let elsewhere = CatalogBackend {
        execution: None,
        node_id: "other-node".into(),
        node_ip: "192.168.1.2".parse().unwrap(),
        host_port: 30003,
        healthy: true,
    };
    let with_web = |backends: Vec<CatalogBackend>| {
        catalog
            .reconcile([
                (
                    ServiceId::new("default", "remote"),
                    remote.port,
                    remote.backends.clone(),
                ),
                (web.clone(), listening_port(), backends),
            ])
            .unwrap()
    };
    agent
        .synchronise_consumer(
            2,
            with_web(vec![elsewhere.clone()]),
            ingress.clone(),
            vec![],
        )
        .await
        .unwrap();
    agent
        .renew_view_lease(crate::onion::lease::boot_clock_ns())
        .await;
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);

    // The leader learns of the local replica and publishes both.
    let local = InstanceId("default__web-0".into());
    let execution = crate::grill::RuntimeExecution {
        instance_id: local.clone(),
        generation: crate::grill::RuntimeGeneration::process("original"),
    };
    let spec: crate::grill::OciSpec = serde_json::from_value(serde_json::json!({
        "root": {"path": "/fixture", "readonly": true},
        "process": {"args": ["/app"], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
        "mounts": [], "linux": {"namespaces": []},
    }))
    .unwrap();
    agent
        .supervisor
        .grill()
        .set_launch_inventory(vec![crate::grill::RuntimeLaunch {
            instance_id: local.clone(),
            generation: execution.generation.clone(),
            spec,
            network_reference: None,
        }])
        .await;
    let here = CatalogBackend {
        execution: Some(execution),
        node_id: "test".into(),
        node_ip: "192.168.1.1".parse().unwrap(),
        host_port: 30002,
        healthy: true,
    };
    let committed = with_web(vec![here, elsewhere]);
    let vip = committed.resolve(&web).unwrap().vip;
    agent
        .synchronise_consumer(3, committed, ingress, vec![])
        .await
        .unwrap();
    let view = consumer_web_view(&agent);
    assert_eq!(view.len(), 2, "the view should name both replicas");
    assert!(view.iter().any(|backend| backend.local));
    (agent, root, vip)
}

/// The backends the installed consumer view names for `web`.
fn consumer_web_view(agent: &BunAgent<MockGrill>) -> Vec<crate::onion::types::BackendInstance> {
    agent
        .service_map_tx
        .borrow()
        .resolve(&crate::onion::service_id::ServiceId::new("default", "web"))
        .map(|entry| entry.backends.clone())
        .unwrap_or_default()
}

/// Whether an agent on this thread withdrew `vip`'s whole kernel entry
/// since the last call. Unit tests have no eBPF data path, so the agent
/// records the withdrawal instead.
fn withdrew_whole_entry(vip: crate::onion::vip::VirtualIP) -> bool {
    #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
    let withdrew = super::routing::take_whole_entry_withdrawals().contains(&vip);
    // With the data path compiled in, an agent without a loaded handle
    // withdraws nothing, whole or not.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    let withdrew = {
        let _ = vip;
        false
    };
    withdrew
}

/// #481: stopping this node's last replica of a service that still runs
/// on other nodes withdrew the whole VIP from the kernel, so local clients
/// got `EPERM` until the next catalogue arrived. The stop must take only
/// this node's backends out of the installed view; the kernel entry is
/// written from that same view, so it keeps the remote backends too.
#[tokio::test]
async fn stopping_the_last_local_replica_keeps_routing_to_other_nodes() {
    let (mut agent, _root, vip) = consumer_web_fixture().await;
    let before = consumer_web_view(&agent);
    let _ = withdrew_whole_entry(vip);

    agent.begin_app_stop("web", "default").await.unwrap();
    assert!(
        !withdrew_whole_entry(vip),
        "the stop deleted the kernel entry, other nodes' backends included"
    );
    assert_eq!(
        consumer_web_view(&agent),
        before
            .into_iter()
            .filter(|backend| !backend.local)
            .collect::<Vec<_>>(),
        "the stop must withdraw only this node's backend, not the whole VIP"
    );
    assert!(agent.consumer_view_stale, "the next tick rebuilds the view");
}

/// #481, the rollout half: finishing a local rolling deploy withdrew the
/// whole kernel entry the same way, the other node's backend and the new
/// local replica included, until the next view refresh put it back.
#[tokio::test]
async fn a_local_rollout_keeps_routing_to_other_nodes() {
    let (mut agent, _root, vip) = consumer_web_fixture().await;
    let _ = withdrew_whole_entry(vip);

    let mut changed = basic_config();
    changed.app.get_mut("web").unwrap().image = Some("myapp:v2".into());
    expect_complete(&drain_deploy(&mut agent, changed).await);
    assert!(
        !withdrew_whole_entry(vip),
        "the rollout deleted the kernel entry, other nodes' backends included"
    );
    let view = consumer_web_view(&agent);
    assert!(
        view.iter().any(|backend| !backend.local),
        "the other node's backend left the view: {view:?}"
    );
    assert!(
        !view
            .iter()
            .any(|backend| backend.local && backend.instance_id == "default__web-0"),
        "the replaced replica is still routed: {view:?}"
    );
}

/// A discovery-owning agent with a Pending `web` instance whose runtime
/// holds an address, for a service this node never published.
async fn unpublished_hold_fixture() -> (
    TestAgent,
    MockGrill,
    tempfile::TempDir,
    crate::grill::runc_intent::NetworkReference,
) {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let root = tempfile::tempdir().unwrap();
    agent
        .enable_fresh_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    let spec = basic_config().app.remove("web").unwrap();
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::SupervisorDeployApp {
            app_name: "web".into(),
            namespace: "default".into(),
            spec: Box::new(spec),
            reply,
        })
        .await;
    assert_eq!(
        result.await.unwrap().unwrap(),
        std::slice::from_ref(&reference.instance_id)
    );
    (agent, grill, root, reference)
}

#[tokio::test]
async fn refused_reference_record_hands_the_runtime_hold_back() {
    let (mut agent, grill, root, reference) = unpublished_hold_fixture().await;
    let spec = basic_config().app.remove("web").unwrap();
    // The deploy worker retains the reference off the loop.
    let retained = grill
        .retain_network_reference(&reference.instance_id)
        .await
        .map_err(BunError::from);
    let (reply, result) = oneshot::channel();
    agent
        .handle_deploy_op(DeployOp::ApplyNetworkPreStart {
            instance_id: reference.instance_id.clone(),
            app_name: "web".into(),
            spec: Some(Box::new(spec)),
            cgroup_path: root.path().join("cgroup"),
            retained,
            egress: Box::default(),
            reply,
        })
        .await;
    assert!(result.await.unwrap().is_err());
    assert!(matches!(
        agent.discovery_ownership,
        DiscoveryOwnership::Ready(_)
    ));
    // A hang guard: the failure is a hold that's never handed back (#2955).
    // The hand-back runs in a task; nothing on the loop waits for it.
    let handed_back = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap()
            .is_some()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        handed_back.is_ok(),
        "a hold nothing records outlived its refused launch"
    );
}

#[tokio::test]
async fn retirement_releases_a_hold_the_journal_never_recorded() {
    let (mut agent, grill, _root, reference) = unpublished_hold_fixture().await;
    // The runtime kept a hold the agent lost track of before recording it.
    agent
        .release_network_reference(&reference.instance_id, None)
        .await
        .unwrap();
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn retirement_keeps_an_untracked_hold_without_an_authoritative_journal() {
    let (mut agent, _, _, grill) = test_agent_with_grill();
    let reference = original_test_network_reference();
    grill.set_network_reference(reference.clone()).await;
    assert!(
        agent
            .release_network_reference(&reference.instance_id, None)
            .await
            .is_err()
    );
    assert_eq!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap(),
        Some(reference)
    );
}

#[tokio::test]
async fn clustered_startup_retains_orphan_ports_until_api_driven_cleanup_can_finish() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    crate::grill::records::remove_record(&root.path().join("records"), &reference.instance_id.0)
        .unwrap();
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let mut inventory = journal.inventory().clone();
    let identity = crate::bun::consumer_owners::ConsumerIdentity {
        node_id: crate::meat::NodeId::new("test"),
        cluster_identity: [42; 32],
    };
    inventory.consumer = Some(crate::bun::consumer_owners::ConsumerOwnership {
        identity: identity.clone(),
        publications: vec![],
        phase: crate::bun::consumer_owners::ConsumerPhase::Withdrawn,
        receipts: Default::default(),
    });
    drop(journal.persist(inventory).await.unwrap());
    let (mut clustered, _, _) = test_cluster_fault_agent().await;
    agent.cluster = clustered.cluster.take();
    agent
        .recover_consumer_ownership(&root.path().join("discovery"), identity)
        .await
        .unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);
    let launch = grill.launch_inventory().await.unwrap().unwrap().remove(0);
    assert!(
        agent
            .supervisor
            .port_allocator
            .is_allocated(launch.spec.port_mapping.unwrap().host_port)
            .await
    );
    assert!(
        grill
            .network_reference(&reference.instance_id)
            .await
            .unwrap()
            .is_some()
    );
    let (events, mut received) = mpsc::channel(8);
    agent.begin_deploy(basic_config(), events).await;
    assert!(matches!(
        received.recv().await,
        Some(ApplyEvent::Error { .. })
    ));
    agent.drive_startup_retirements().await;
    assert!(agent.startup_cleanup_pending);
    assert!(
        agent
            .supervisor
            .port_allocator
            .is_allocated(launch.spec.port_mapping.unwrap().host_port)
            .await
    );
    let confirmation = serde_json::json!({"node_id": "test", "execution": {"instance_id": reference.instance_id, "generation": launch.generation}}).to_string();
    let (client, server) =
        crate::cluster::producer::test_fixture(reqwest::StatusCode::OK, confirmation).await;
    agent.set_producer_release_client(client);
    agent.drive_startup_retirements().await;
    // The retirement is done; the discovery recovery after it journals on
    // the next tick (#422).
    assert!(agent.startup_cleanup_pending);
    agent.drive_startup_retirements().await;
    assert!(!agent.startup_cleanup_pending);
    assert!(
        !agent
            .supervisor
            .port_allocator
            .is_allocated(launch.spec.port_mapping.unwrap().host_port)
            .await
    );
    assert!(agent.network_references.is_empty());
    assert!(agent.service_map.resolve_all().is_empty());
    server.abort();
}

#[tokio::test]
async fn rootless_discovery_adoption_restores_owned_host_forward_without_container_ip() {
    let (mut agent, grill, root, reference) = discovery_recovery_fixture().await;
    let mut launches = grill.launch_inventory().await.unwrap().unwrap();
    launches[0].network_reference = None;
    grill.release_network_reference(&reference).await.unwrap();
    grill.set_launch_inventory(launches.clone()).await;
    grill.set_adopt_result(&reference.instance_id, true);
    grill.clear_container_ip();
    grill.set_rootless_network(crate::grill::records::RootlessNetworkRecord {
        api_socket: root.path().join("slirp.sock"),
        owner_pid: std::process::id(),
        owner_pid_started_at: 1,
        container_pid: std::process::id(),
        port_mapping: launches[0].spec.port_mapping,
    });
    let journal =
        crate::bun::discovery_owners::DiscoveryJournal::open(&root.path().join("discovery"))
            .unwrap();
    let mut inventory = journal.inventory().clone();
    inventory.references.clear();
    let backend = &mut inventory.services[0].entry.backends[0];
    backend.node_ip = std::net::Ipv4Addr::LOCALHOST;
    backend.host_port = launches[0].spec.port_mapping.unwrap().host_port;
    inventory.services[0].executions.insert(
        reference.instance_id.0.clone(),
        launches[0].generation.clone(),
    );
    drop(journal);
    std::fs::write(
        root.path().join("discovery/discovery.json"),
        serde_json::to_vec(&serde_json::json!({"schema": 4, "inventory": inventory})).unwrap(),
    )
    .unwrap();
    agent
        .recover_discovery_ownership(&root.path().join("discovery"))
        .await
        .unwrap();
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    let service = crate::onion::service_id::ServiceId::new("default", "web");
    let entry = agent
        .service_map_tx
        .borrow()
        .resolve(&service)
        .unwrap()
        .clone();
    assert_eq!(entry.backends[0].node_ip, std::net::Ipv4Addr::LOCALHOST);
    assert_eq!(
        entry.backends[0].host_port,
        launches[0].spec.port_mapping.unwrap().host_port
    );
}

// --- workload identity signing off the command loop ---

/// A council that is not the leader, so signing goes to the leader transport.
async fn follower_council() -> Arc<CouncilNode> {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::CouncilConfig;

    let network = InMemoryRaftNetworkFactory::new(2, InMemoryRaftRouter::new());
    let node = CouncilNode::new(
        2,
        CouncilConfig::default(),
        network,
        MemLogStore::new(),
        CouncilStateMachine::new(),
        None,
    )
    .await
    .unwrap();
    assert!(!node.is_leader().await);
    Arc::new(node)
}

/// A leader transport whose "leader" accepts connections and then either
/// says nothing (`silent`) or hangs up at once.
async fn leader_transport(silent: bool) -> crate::cluster::workload_identity::WorkloadCsrClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            if silent {
                held.push(stream);
            }
        }
    });
    // A receiver keeps its last value after the sender goes.
    let (_, metrics) = watch::channel(openraft::RaftMetrics::new_initial(2));
    let directory = crate::mustard::directory::NodeDirectory {
        leader: Some(crate::mustard::message::LeaderHint {
            node_id: crate::meat::NodeId::new("leader"),
            term: 0,
            recovery_epoch: 0,
            api_address: address,
            reporting_address: address,
        }),
        ..Default::default()
    };
    let (_, directory) = watch::channel(directory);
    crate::cluster::workload_identity::WorkloadCsrClient::new(
        crate::cluster::ClusterHttp::secure(reqwest::Client::new()),
        metrics,
        directory,
        0,
    )
}

async fn follower_agent(silent_leader: bool) -> BunAgent<MockGrill> {
    let mut agent = agent_with_council(follower_council().await);
    agent.set_workload_csr_client(leader_transport(silent_leader).await);
    agent
}

fn provision_op(instance: &str) -> (DeployOp, oneshot::Receiver<()>) {
    let (reply, answered) = oneshot::channel();
    let op = DeployOp::ProvisionIdentity {
        app_name: "web".into(),
        namespace: "default".into(),
        instance_id: InstanceId(instance.into()),
        reply,
    };
    (op, answered)
}

/// PR #270's investigation: a follower's CSR goes to the leader with a
/// 10 s limit, and it ran inline from the deploy op, so a slow leader
/// held every queued command for up to 10 s. The loop now only starts
/// the signing; the deploy worker's reply comes when it has finished.
#[tokio::test]
async fn follower_csr_to_a_silent_leader_does_not_hold_the_command_loop() {
    let mut agent = follower_agent(true).await;
    let (op, mut answered) = provision_op("default__web-0");
    // The CSR's own limit is 10 s, so a loop that ran it inline takes 10 s; 5
    // s tells the two apart with room for a busy host (#2955).
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        agent.handle_deploy_op(op),
    )
    .await
    .expect("the identity CSR held the agent loop");
    assert_eq!(agent.identity_signings.len(), 1);
    assert!(
        matches!(
            answered.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ),
        "the deploy worker was answered before its identity was signed"
    );
}

/// The rotation tick provisions a missing identity the same way: it
/// starts the signing and moves on.
#[tokio::test]
async fn identity_rotation_does_not_wait_for_the_leader() {
    // Deploy with no leader transport, so the deploy's own CSR fails
    // fast; then the leader goes silent.
    let mut agent = agent_with_council(follower_council().await);
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    agent.set_workload_csr_client(leader_transport(true).await);
    let id = agent.supervisor.list_instances()[0].id.clone();
    agent.supervisor.get_instance_mut(&id).unwrap().identity = None;
    agent.identity_retry_ticks = IDENTITY_RETRY_TICKS - 1;
    // The CSR's own limit is 10 s; 5 s tells a tick that waits from one that
    // doesn't, with room for a busy host (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        agent.check_identity_rotation(None);
    })
    .await
    .expect("the rotation tick waited for the leader");
    assert_eq!(agent.identity_signings.len(), 1);
}

/// #2533: a workload certificate that expired while the council couldn't
/// sign is renewed on the normal rotation tick once the signer answers,
/// not only when the instance restarts. The tick used to log a warning
/// for an expired identity and never try again.
#[tokio::test]
async fn expired_identity_is_renewed_once_the_signer_answers_again() {
    // The leader hangs up on every CSR: the council can't sign.
    let mut agent = follower_agent(false).await;
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = agent.supervisor.list_instances()[0].id.clone();

    // The certificate's life ran out during the outage.
    let mut expired = write_test_identity(volumes.path(), &id.0);
    let now = SystemTime::now();
    expired.next_rotation = now - std::time::Duration::from_secs(3600);
    expired.expires_at = now - std::time::Duration::from_secs(1);
    agent.supervisor.get_instance_mut(&id).unwrap().identity = Some(expired);

    // While the outage lasts, every tick tries again and fails.
    for _ in 0..2 {
        agent.check_identity_rotation(None);
        assert_eq!(
            agent.identity_signings.len(),
            1,
            "the rotation tick didn't try to renew an expired identity"
        );
        while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
            agent.finish_identity_provision(outcome).await;
        }
        let identity = agent.supervisor.get_instance(&id).unwrap().identity.clone();
        assert_eq!(
            crate::sesame::identity::rotation_state(&identity.unwrap(), SystemTime::now()),
            crate::sesame::identity::RotationState::Expired
        );
    }

    // The signer is back: the next tick's signing comes back signed.
    agent.check_identity_rotation(None);
    assert_eq!(agent.identity_signings.len(), 1);
    agent.abandon_identity_signings();
    let issued = write_test_identity(volumes.path(), "scratch");
    let result = super::identity_signing::SignedIdentity::for_test(
        issued.spiffe_uri.clone(),
        issued.private_key_der.clone(),
        Ok(crate::cluster::workload_identity::SignedWorkload {
            cert_der: issued.certificate_der.clone(),
            workload_ca_cert_der: vec![1],
            root_ca_cert_der: vec![2],
            ca_bundle_der: vec![vec![1], vec![2]],
            jwt_token: Some("renewed-jwt".into()),
            api_jwt_token: Some("renewed-api-jwt".into()),
        }),
    );
    let task = agent
        .identity_signing_tasks
        .spawn(async move { result })
        .id();
    agent.identity_signings.insert(
        task,
        super::identity_signing::IdentitySigning::for_test(id.clone()),
    );
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }

    let renewed = agent
        .supervisor
        .get_instance(&id)
        .unwrap()
        .identity
        .clone()
        .unwrap();
    assert_eq!(renewed.jwt_token, "renewed-jwt");
    assert_eq!(
        crate::sesame::identity::rotation_state(&renewed, SystemTime::now()),
        crate::sesame::identity::RotationState::Valid
    );
}

/// #2756: a replica whose CSR failed while the leader was briefly
/// unreachable is still waiting for its first healthy probe, and an app
/// that reads its certificate before it serves its health check never
/// passes one without it. The rotation tick retried a missing identity
/// only for Running instances, so this one was never retried: it sat in
/// HealthWait until its startup grace ran out. It is retried while it
/// waits for its first healthy probe, too.
#[tokio::test]
async fn missing_identity_is_retried_before_the_first_healthy_probe() {
    // The leader hangs up on every CSR: the deploy's own signing fails.
    let mut agent = follower_agent(false).await;
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, config_with_health()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = agent.supervisor.list_instances()[0].id.clone();
    let instance = agent.supervisor.get_instance(&id).unwrap();
    assert_eq!(instance.state, ContainerState::HealthWait);
    assert!(instance.identity.is_none());

    agent.identity_retry_ticks = IDENTITY_RETRY_TICKS - 1;
    agent.check_identity_rotation(None);
    assert_eq!(
        agent.identity_signings.len(),
        1,
        "the rotation tick didn't retry the identity of a replica awaiting its first healthy probe"
    );
    agent.abandon_identity_signings();
}

/// #3005: a rolling replacement waits in `Starting` until its health check
/// passes. The rotation tick retried a missing identity only from
/// HealthWait onwards, so a replacement whose deploy-time signing failed
/// was never retried, and an app that reads its certificate before it
/// listens never answered its health check.
#[tokio::test]
async fn missing_identity_is_retried_for_a_starting_replacement() {
    let mut agent = follower_agent(false).await;
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = agent.supervisor.list_instances()[0].id.clone();
    let instance = agent.supervisor.get_instance_mut(&id).unwrap();
    instance.state = ContainerState::Starting;
    assert!(instance.identity.is_none());

    agent.identity_retry_ticks = IDENTITY_RETRY_TICKS - 1;
    agent.check_identity_rotation(None);
    assert_eq!(
        agent.identity_signings.len(),
        1,
        "the rotation tick didn't retry the identity of a starting replacement"
    );
    agent.abandon_identity_signings();
}

/// Stands in for an mTLS app that waits for its certificate before it
/// listens: answers 200 once some instance other than `default__web-0`
/// has a `cert.pem` in its identity directory, and 503 until then.
async fn spawn_identity_gated_responder(volumes: std::path::PathBuf) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let replacement_has_cert = identity_dir_names(&volumes)
                .iter()
                .filter(|name| name.as_str() != "default__web-0")
                .any(|name| {
                    crate::sesame::identity::instance_identity_dir(&volumes, name)
                        .join("cert.pem")
                        .exists()
                });
            let status = if replacement_has_cert { 200 } else { 503 };
            let response = format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
        }
    });
    port
}

/// #3005: a replacement got its workload identity only after it passed
/// its health check. An app that waits for `cert.pem` before it answers
/// (the documented mTLS pattern) never passed, so every rolling and
/// blue-green update of it rolled back. The identity now comes first, as
/// on the fresh path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_that_needs_its_certificate_to_be_healthy_is_rolled_out() {
    let ikm = [7u8; 32];
    let hierarchy = crate::sesame::ca::generate_ca_hierarchy("default", &ikm).unwrap();
    let council = signing_leader_council(&hierarchy, ikm).await;
    for strategy in ["rolling", "blue-green"] {
        let mut agent = agent_with_council(council.clone());
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        let port = spawn_identity_gated_responder(volumes.path().to_path_buf()).await;

        expect_complete(&drain_deploy(&mut agent, no_health_config(port)).await);
        let events = drain_deploy(&mut agent, health_gated_config(port, strategy)).await;
        expect_complete(&events);

        let ids: Vec<String> = agent
            .supervisor
            .list_instances()
            .iter()
            .map(|instance| instance.id.0.clone())
            .collect();
        assert!(
            !ids.contains(&"default__web-0".to_string()),
            "{strategy}: the replacement didn't take over: {ids:?}"
        );
        agent.abandon_identity_signings();
    }
}

/// #2758: once a Workload CA rotation is finalised, a running workload's
/// `ca.pem` must stop naming the retired CA. Its certificate was issued
/// while both CAs were trusted and isn't due for 30 minutes, so the
/// rotation tick used to leave the old bundle in place until then. Now an
/// identity whose bundle isn't the council's current one is renewed at
/// once, and one whose bundle matches is left alone.
#[tokio::test]
async fn identity_whose_ca_bundle_the_council_no_longer_trusts_is_renewed() {
    let mut agent = follower_agent(false).await;
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = agent.supervisor.list_instances()[0].id.clone();
    // Issued during the rotation: fresh, and trusting both Workload CAs.
    let mut issued = write_test_identity(volumes.path(), &id.0);
    let retiring = crate::sesame::ca::generate_ca_hierarchy("default", b"retiring-ikm-32-bytes")
        .unwrap()
        .workload
        .ca
        .certificate_der;
    let current = issued.ca_chain_pem.clone();
    issued.ca_chain_pem = format!(
        "{}{current}",
        crate::sesame::cert::der_to_pem(&retiring, "CERTIFICATE")
    );
    let during_rotation = issued.ca_chain_pem.clone();
    // Issued a few minutes ago, so a mismatch may renew it, and no spread:
    // its turn comes at once.
    issued.issued_at = SystemTime::now() - std::time::Duration::from_secs(180);
    agent.supervisor.get_instance_mut(&id).unwrap().identity = Some(issued);
    agent.bundle_renewals = super::identity::BundleRenewals::new(std::time::Duration::ZERO);
    assert_eq!(
        crate::sesame::identity::rotation_state(
            agent
                .supervisor
                .get_instance(&id)
                .unwrap()
                .identity
                .as_ref()
                .unwrap(),
            SystemTime::now()
        ),
        crate::sesame::identity::RotationState::Valid
    );

    // The rotation is still running: the bundle matches, nothing to do.
    agent.check_identity_rotation(Some(&during_rotation));
    assert!(
        agent.identity_signings.is_empty(),
        "an identity with the current bundle was renewed"
    );

    // Finalised: the council trusts only the new CA and the root.
    agent.check_identity_rotation(Some(&current));
    assert_eq!(
        agent.identity_signings.len(),
        1,
        "an identity naming the retired Workload CA wasn't renewed"
    );
    agent.abandon_identity_signings();

    // The renewal didn't land (the signer is down, or this node's view
    // never caught up), so the bundle still doesn't match. The next ticks
    // don't sign again: one renewal per mismatch every few minutes, not one
    // per tick.
    for _ in 0..5 {
        agent.check_identity_rotation(Some(&current));
        assert!(
            agent.identity_signings.is_empty(),
            "a mismatch that stayed renewed the identity on every tick"
        );
    }

    // With no trust set to judge by (no council state yet), nothing changes.
    agent.check_identity_rotation(None);
    assert!(agent.identity_signings.is_empty());
}

/// #2758: an identity issued within the last minute isn't renewed for a
/// mismatch. It was issued against a state this node's view hasn't caught
/// up with yet, or it is the renewal for this very mismatch.
#[tokio::test]
async fn a_bundle_mismatch_waits_until_the_identity_is_a_minute_old() {
    let mut renewals = super::identity::BundleRenewals::new(std::time::Duration::ZERO);
    let instance = InstanceId("default__web-0".into());
    let wall = SystemTime::now();
    let now = tokio::time::Instant::now();
    assert!(!renewals.due(
        &instance,
        wall - std::time::Duration::from_secs(10),
        wall,
        now
    ));
    assert!(renewals.due(
        &instance,
        wall - std::time::Duration::from_secs(10),
        wall + std::time::Duration::from_secs(60),
        now + std::time::Duration::from_secs(50)
    ));
}

/// #2758: the renewals a begin or finalise sets off are spread over a
/// minute, each instance at its own offset, and a mismatch that persists
/// is renewed again only after five minutes.
#[tokio::test]
async fn bundle_renewals_are_spread_over_a_minute_and_retried_after_five() {
    let spread = super::identity::BUNDLE_RENEWAL_SPREAD;
    let mut renewals = super::identity::BundleRenewals::new(spread);
    let wall = SystemTime::now();
    let issued = wall - std::time::Duration::from_secs(600);
    let start = tokio::time::Instant::now();
    let instances: Vec<InstanceId> = (0..20)
        .map(|index| InstanceId(format!("default__web-{index}")))
        .collect();
    // Each instance's turn: the first tick, a second apart, that renews it.
    let mut turns = Vec::new();
    for instance in &instances {
        let mut tick = 0;
        while !renewals.due(
            instance,
            issued,
            wall,
            start + std::time::Duration::from_secs(tick),
        ) {
            tick += 1;
            assert!(
                tick <= spread.as_secs(),
                "{} never got its turn",
                instance.0
            );
        }
        turns.push(tick);
    }
    let distinct: std::collections::BTreeSet<_> = turns.iter().collect();
    assert!(
        distinct.len() > 5,
        "twenty instances' renewals bunched into {} seconds: {turns:?}",
        distinct.len()
    );

    // Still mismatched after its renewal: not again before five minutes.
    let first = &instances[0];
    let renewed_at = start + std::time::Duration::from_secs(turns[0]);
    let retry = super::identity::BUNDLE_RENEWAL_RETRY;
    assert!(!renewals.due(first, issued, wall, renewed_at + retry / 2));
    assert!(renewals.due(first, issued, wall, renewed_at + retry));

    // Once its bundle matches it's forgotten; a later mismatch starts over.
    renewals.settle(first);
    renewals.retain(|instance| instance != &instances[1]);
    let later = renewed_at + retry * 2;
    let _ = renewals.due(first, issued, wall, later);
    assert!(renewals.due(first, issued, wall, later + spread));
}

/// A single-node council that leads and signs workload CSRs itself: a
/// wrapping key, and a security state seeded with `hierarchy`.
async fn signing_leader_council(
    hierarchy: &crate::sesame::ca::CaHierarchy,
    ikm: [u8; 32],
) -> Arc<CouncilNode> {
    use crate::council::log_store::MemLogStore;
    use crate::council::network::{InMemoryRaftNetworkFactory, InMemoryRaftRouter};
    use crate::council::state_machine::CouncilStateMachine;
    use crate::council::types::{CouncilConfig, RaftRequest};

    let router = InMemoryRaftRouter::new();
    let node = Arc::new(
        CouncilNode::new(
            1,
            CouncilConfig {
                heartbeat_interval_ms: 50,
                election_timeout_min_ms: 150,
                election_timeout_max_ms: 300,
                ..Default::default()
            },
            InMemoryRaftNetworkFactory::new(1, router.clone()),
            MemLogStore::new(),
            CouncilStateMachine::new(),
            Some(ikm),
        )
        .await
        .unwrap(),
    );
    router.register(1, &node).await;
    node.initialize(std::collections::BTreeMap::from([(
        1,
        CouncilNodeInfo::new("127.0.0.1:9000".parse().unwrap(), "node-1".to_string()),
    )]))
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !node.is_leader().await {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    node.write(RaftRequest::SecurityStateInit(Box::new(
        crate::sesame::types::SecurityState {
            certificate_authorities: vec![
                crate::sesame::types::CertificateAuthority {
                    private_key_wrapped: None,
                    ..hierarchy.root.ca.clone()
                },
                hierarchy.node.ca.clone(),
                hierarchy.workload.ca.clone(),
                hierarchy.ingress.ca.clone(),
            ],
            next_serial: 10,
            oidc_signing_config: Some(
                crate::sesame::oidc::generate_oidc_keypair("https://test.reliaburger.dev", &ikm)
                    .unwrap(),
            ),
            ..Default::default()
        },
    )))
    .await
    .unwrap();
    node
}

/// Have the leader sign a fresh identity for `id` through the agent's own
/// signing path, and return its `ca.pem`.
async fn sign_through_the_agent(agent: &mut BunAgent<MockGrill>, id: &InstanceId) -> String {
    agent.begin_identity_provision("web", "default", id, None);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    agent
        .supervisor
        .get_instance(id)
        .unwrap()
        .identity
        .as_ref()
        .expect("the leader didn't sign the identity")
        .ca_chain_pem
        .clone()
}

/// #2758: the bundle Bun compares a workload's `ca.pem` with must be the
/// one the leader actually gives a workload it signs for, before a Workload
/// CA rotation, after its begin and after its finalise. If they ever
/// differed, every identity would look out of date on every tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trust_bundle_bun_compares_with_is_the_one_the_leader_signs_with() {
    use crate::council::types::RaftRequest;
    use crate::sesame::types::{CaRole, CertificateAuthority, SerialNumber};

    let ikm = [7u8; 32];
    let hierarchy = crate::sesame::ca::generate_ca_hierarchy("default", &ikm).unwrap();
    let council = signing_leader_council(&hierarchy, ikm).await;
    let mut agent = agent_with_council(council.clone());
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
        agent.finish_identity_provision(outcome).await;
    }
    let id = agent.supervisor.list_instances()[0].id.clone();

    let before = sign_through_the_agent(&mut agent, &id).await;
    assert_eq!(
        agent.workload_trust_bundle().await.as_deref(),
        Some(before.as_str())
    );

    // Begin: a new Workload CA signs, and both are trusted.
    let successor = crate::sesame::ca::generate_intermediate_ca(
        CaRole::Workload,
        "default",
        SerialNumber(500),
        hierarchy.root.ca.serial,
        &hierarchy.root.signing_keypair,
        &hierarchy.root.certificate_params,
        &ikm,
    )
    .unwrap();
    council
        .write(RaftRequest::CaRotationBegin {
            role: CaRole::Workload,
            ca: Box::new(CertificateAuthority {
                generation: 1,
                ..successor.ca.clone()
            }),
        })
        .await
        .unwrap();
    let during = sign_through_the_agent(&mut agent, &id).await;
    assert_ne!(during, before, "begin didn't change the bundle");
    assert_eq!(
        agent.workload_trust_bundle().await.as_deref(),
        Some(during.as_str())
    );

    // Finalise, once the retiring CA's leaves have run out.
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2 * 3600);
    let finalised = council
        .write(RaftRequest::CaRotationFinalize {
            role: CaRole::Workload,
            now_unix_ms: later
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        })
        .await
        .unwrap();
    assert!(
        !matches!(
            finalised,
            crate::council::types::CouncilResponse::Refused { .. }
        ),
        "{finalised:?}"
    );
    let after = sign_through_the_agent(&mut agent, &id).await;
    assert_ne!(after, during, "finalise didn't change the bundle");
    assert_eq!(
        agent.workload_trust_bundle().await.as_deref(),
        Some(after.as_str())
    );
    council.shutdown().await.unwrap();
}

/// A deploy and the rotation tick asking for the same instance share one
/// CSR, and both are answered when it finishes, even when it fails.
#[tokio::test]
async fn concurrent_requests_for_one_identity_share_one_signing() {
    let mut agent = follower_agent(false).await;
    let (first, first_answered) = provision_op("default__web-0");
    let (second, second_answered) = provision_op("default__web-0");
    agent.handle_deploy_op(first).await;
    agent.handle_deploy_op(second).await;
    assert_eq!(agent.identity_signing_tasks.len(), 1);
    let signing = agent.identity_signings.values().next().unwrap();
    assert_eq!(signing.waiter_count(), 2);

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        agent.identity_signing_tasks.join_next_with_id(),
    )
    .await
    .unwrap()
    .unwrap();
    agent.finish_identity_provision(outcome).await;
    for answered in [first_answered, second_answered] {
        answered.await.expect("a waiter was dropped unanswered");
    }
    assert!(agent.identity_signings.is_empty());
}

/// A signed identity is written to the instance's mount and recorded;
/// one for an instance retired while its CSR was out is dropped, so it
/// can't recreate the directory retirement removed.
#[tokio::test]
async fn signed_identity_is_stored_only_for_a_live_instance() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    let volumes = tempfile::tempdir().unwrap();
    agent.set_volumes_dir(volumes.path().to_path_buf());
    expect_complete(&drain_deploy(&mut agent, basic_config()).await);
    let live = agent.supervisor.list_instances()[0].id.clone();
    agent.supervisor.get_instance_mut(&live).unwrap().identity = None;
    let retired = InstanceId("default__web-9".into());

    let issued = write_test_identity(volumes.path(), "scratch");
    let signed = || {
        super::identity_signing::SignedIdentity::for_test(
            issued.spiffe_uri.clone(),
            issued.private_key_der.clone(),
            Ok(crate::cluster::workload_identity::SignedWorkload {
                cert_der: issued.certificate_der.clone(),
                workload_ca_cert_der: vec![1],
                root_ca_cert_der: vec![2],
                ca_bundle_der: vec![vec![1], vec![2]],
                jwt_token: Some("jwt".into()),
                api_jwt_token: Some("api-jwt".into()),
            }),
        )
    };
    for id in [&live, &retired] {
        let result = signed();
        let task = agent
            .identity_signing_tasks
            .spawn(async move { result })
            .id();
        agent.identity_signings.insert(
            task,
            super::identity_signing::IdentitySigning::for_test(id.clone()),
        );
        // The signature, then the write of its files (#1853).
        while let Some(outcome) = agent.identity_signing_tasks.join_next_with_id().await {
            agent.finish_identity_provision(outcome).await;
        }
    }

    let instance = agent.supervisor.get_instance(&live).unwrap();
    assert_eq!(instance.identity.as_ref().unwrap().jwt_token, "jwt");
    assert_eq!(instance.identity.as_ref().unwrap().api_jwt_token, "api-jwt");
    assert!(agent.instance_identity_dir(&live).exists());
    assert!(
        !agent.instance_identity_dir(&retired).exists(),
        "a late signature recreated a retired instance's identity directory"
    );
}

/// PR #270's investigation: runc answers `pid` and `exit_code` under the
/// instance's lifecycle lock, which a slow create or stop can hold for
/// seconds, and `get_status` waited on it with no deadline. Status now
/// answers anyway: what it knows, with the slow instance marked.
#[tokio::test]
async fn status_answers_promptly_when_one_instance_holds_its_runtime_lock() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 3\n",
    ))
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    grill.set_pid(4242);
    let slow = InstanceId("default__web-1".into());
    grill.set_instance_pid_delay(&slow, std::time::Duration::from_secs(30));

    let statuses = tokio::time::timeout(
        STATUS_RUNTIME_READ_TIMEOUT + std::time::Duration::from_secs(2),
        agent.get_status(),
    )
    .await
    .expect("status waited for the busy instance");

    assert_eq!(statuses.len(), 3);
    for status in &statuses {
        if status.id == slow.0 {
            assert!(status.runtime_unknown, "{status:?}");
            assert_eq!(status.pid, None);
            assert_eq!(status.state, "ready", "known state was dropped");
        } else {
            assert!(!status.runtime_unknown, "{status:?}");
            assert_eq!(status.pid, Some(4242));
        }
    }
}

/// The deadline covers the whole answer, not each instance in turn:
/// several busy instances cost one deadline, not one each.
#[tokio::test]
async fn busy_instances_share_one_status_deadline() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 6\n",
    ))
    .unwrap();
    expect_complete(&drain_deploy(&mut agent, config).await);
    grill.set_pid_delay(Some(std::time::Duration::from_secs(30)));

    // Paused from here, so the reads and the deadline run on the test's
    // clock and a slow host can't stretch the answer (#2955).
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let statuses = agent.get_status().await;
    let took = started.elapsed();

    assert!(
        took < 2 * STATUS_RUNTIME_READ_TIMEOUT,
        "six busy instances took {took:?}"
    );
    assert!(statuses.iter().all(|status| status.runtime_unknown));
}

/// A marked status still round-trips, and an unmarked one keeps its old
/// wire form.
#[test]
fn runtime_unknown_is_serialised_only_when_set() {
    let mut status = InstanceStatus {
        id: "default__web-0".into(),
        app_name: "web".into(),
        namespace: "default".into(),
        state: "ready".into(),
        restart_count: 0,
        host_port: None,
        exit_code: None,
        pid: Some(7),
        runtime_unknown: false,
        status_age_ms: None,
        age_seconds: None,
        image: None,
        data_on_node: false,
        sidecars: Vec::new(),
        reason: None,
        health: None,
        runtime_state: None,
    };
    let plain = serde_json::to_value(&status).unwrap();
    assert!(plain.get("runtime_unknown").is_none(), "{plain}");
    status.runtime_unknown = true;
    let marked: InstanceStatus =
        serde_json::from_value(serde_json::to_value(&status).unwrap()).unwrap();
    assert!(marked.runtime_unknown);
}

// --- adopted instances that already run their placement ---

/// PR #267's timeline: a Bun upgraded before its reconciler recorded the
/// writer's deploy as applied adopted the running writer, then found the
/// placement still pending and rolled it (surge-first, two writers on one
/// volume). The adopting agent must be able to say that its adopted
/// instances already run exactly that placement.
#[tokio::test]
async fn adopted_instances_that_run_their_placement_are_recognised() {
    let directory = tempfile::tempdir().unwrap();
    let records = directory.path().join("instances");
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(records.clone());
    agent.set_volumes_dir(directory.path().join("volumes"));
    grill.set_pid(std::process::id());
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 2\n",
    ))
    .unwrap();
    let placed = config.app["web"].clone();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let ids: Vec<InstanceId> = agent
        .supervisor
        .list_instances()
        .iter()
        .map(|instance| instance.id.clone())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(
        !agent.adopted_instances_match("web", "default", &placed),
        "instances this agent deployed itself are not adoption evidence"
    );

    let (mut replacement, _tx, _shutdown, runtime) = test_agent_with_grill();
    replacement.set_records_dir(records);
    replacement.set_volumes_dir(directory.path().join("volumes"));
    runtime.set_pid(std::process::id());
    for id in &ids {
        runtime.set_adopt_result(id, true);
    }
    assert_eq!(replacement.adopt_recorded_instances().await.unwrap(), 2);
    assert!(replacement.adopted_instances_match("web", "default", &placed));

    let mut newer = placed.clone();
    newer.image = Some("web:v2".into());
    assert!(!replacement.adopted_instances_match("web", "default", &newer));
    let mut bigger = placed.clone();
    bigger.replicas = crate::config::Replicas::Fixed(3);
    assert!(!replacement.adopted_instances_match("web", "default", &bigger));
    assert!(!replacement.adopted_instances_match("api", "default", &placed));

    // An instance that isn't running any more needs the deploy.
    replacement
        .supervisor
        .get_instance_mut(&ids[0])
        .unwrap()
        .state = ContainerState::Unhealthy;
    assert!(!replacement.adopted_instances_match("web", "default", &placed));
    replacement
        .supervisor
        .get_instance_mut(&ids[0])
        .unwrap()
        .state = ContainerState::Running;
    assert!(replacement.adopted_instances_match("web", "default", &placed));

    // Once this agent deploys the app itself, adoption says nothing more.
    let config = Config::parse(&listening(
        "[app.web]\nimage = 'web:v1'\nport = 8080\nreplicas = 2\n",
    ))
    .unwrap();
    expect_complete(&drain_deploy(&mut replacement, config).await);
    assert!(!replacement.adopted_instances_match("web", "default", &placed));
}

/// Adopted instances whose records disagree about their spec prove
/// nothing, so the placement is deployed as before.
#[tokio::test]
async fn adopted_instances_with_disagreeing_records_are_not_converged() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let dir = tempfile::tempdir().unwrap();
    let first = adoption_record("default__web-0", "web", false);
    let mut second = adoption_record("default__web-1", "web", false);
    second.replica_index = 1;
    second.host_port = Some(30124);
    second.app_spec.as_mut().unwrap().port = Some(9999);
    crate::grill::records::write_record(dir.path(), &first).unwrap();
    crate::grill::records::write_record(dir.path(), &second).unwrap();
    agent.set_records_dir(dir.path().to_path_buf());
    for id in ["default__web-0", "default__web-1"] {
        grill.set_adopt_result(&InstanceId(id.into()), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 2);
    let mut placed = first.app_spec.clone().unwrap();
    placed.replicas = crate::config::Replicas::Fixed(2);
    assert!(!agent.adopted_instances_match("web", "default", &placed));
}

/// The reconciler asks over the command channel.
#[tokio::test]
async fn adopted_placement_query_is_answered_on_the_command_channel() {
    let (agent, tx, shutdown) = test_agent();
    let task = tokio::spawn(async move {
        let mut agent = agent;
        agent.run().await
    });
    let (response, answer) = oneshot::channel();
    tx.send(AgentCommand::AdoptedPlacementMatches {
        app_name: "web".into(),
        namespace: "default".into(),
        spec: Box::new(toml::from_str("image = 'web:v1'").unwrap()),
        response,
    })
    .await
    .unwrap();
    assert!(
        !tokio::time::timeout(std::time::Duration::from_secs(5), answer)
            .await
            .unwrap()
            .unwrap()
    );
    shutdown.cancel();
    task.await.unwrap();
}

/// A partitioned node sees every peer it blocked go Dead, and gossip then
/// stops listing them. Clearing the fault without the leader's fence must
/// still unblock them, so the heal can't depend on looking peers up in the
/// live membership (#1820).
#[tokio::test]
async fn council_partition_heals_after_its_peers_leave_the_membership() {
    let peer = |name: &str, port: u16| crate::mustard::membership::MembershipSnapshot {
        node_id: crate::meat::NodeId::new(name),
        address: std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        state: crate::mustard::state::NodeState::Alive,
        incarnation: 1,
        is_council: true,
        is_leader: false,
        labels: std::collections::BTreeMap::new().into(),
        first_seen: std::time::Instant::now(),
        resources: None,
    };
    let (membership_tx, membership_rx) =
        tokio::sync::watch::channel(vec![peer("q2", 7002), peer("q3", 7003)]);
    let gossip = std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashSet::new()));
    let raft = std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashSet::new()));
    let (mut agent, _, _) = test_cluster_fault_agent().await;
    if let Some(cluster) = agent.cluster.as_mut() {
        cluster.membership_rx = membership_rx;
        cluster.partition_blocklists.gossip = Some(gossip.clone());
        cluster.partition_blocklists.raft = Some(raft.clone());
        cluster.partition_blocklists.raft_port_offset = 100;
    }
    let rule = register_fault(
        &mut agent,
        crate::smoker::types::FaultType::CouncilPartition {
            peers: vec!["q2".to_string(), "q3".to_string()],
        },
        std::time::Duration::from_secs(30),
    );

    agent.apply_fault(&rule).await.unwrap();
    assert_eq!(gossip.read().await.len(), 2, "gossip must block both peers");
    assert_eq!(raft.read().await.len(), 2, "raft must block both peers");

    // The blocked peers go Dead and drop out of the live membership.
    membership_tx.send_replace(Vec::new());

    let stored = agent.fault_registry.get(rule.id).cloned().unwrap();
    agent.reverse_fault(&stored).await;
    let gossip_left = gossip.read().await.clone();
    let raft_left = raft.read().await.clone();
    assert!(
        gossip_left.is_empty(),
        "gossip still blocks peers after the heal: {gossip_left:?}"
    );
    assert!(
        raft_left.is_empty(),
        "raft still blocks peers after the heal: {raft_left:?}"
    );
}

/// #1640: a deploy history entry's `created_at` is when this node's deploy
/// of the app began, so `completed_at - created_at` is how long it took.
/// Every writer used to stamp both with the same `SystemTime::now()` as it
/// wrote the entry, so a deploy always looked instant.
#[tokio::test]
async fn deploy_history_spans_the_time_the_deploy_took() {
    const CREATE_DELAY: std::time::Duration = std::time::Duration::from_millis(300);
    const SLACK: std::time::Duration = std::time::Duration::from_millis(5);
    let (agent, tx, shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    let history = agent.deploy_history_handle();
    let mut agent = agent;
    let task = tokio::spawn(async move {
        agent.run().await;
    });
    grill.set_call_delay(crate::grill::mock::MockCall::Create, Some(CREATE_DELAY));

    // The fresh deploy, a rolling redeploy, a blue-green redeploy, an
    // in-place share change and a rollout that halts after its 1 s health
    // wait each write one entry.
    let halted = crate::grill::InstanceIdentity::canary("default", "web", 3, 0).instance_id();
    let deploys = [
        (
            "fresh",
            "[app.web]\nimage = 'web:v1'\nport = 8080\n",
            CREATE_DELAY,
            None,
        ),
        (
            "rolling",
            "[app.web]\nimage = 'web:v2'\nport = 8080\n",
            CREATE_DELAY,
            None,
        ),
        (
            "blue-green",
            "[app.web]\nimage = 'web:v3'\nport = 8080\n\
             [app.web.deploy]\nstrategy = 'blue-green'\n",
            CREATE_DELAY,
            None,
        ),
        // Only the replica count changes, so the second replica starts
        // beside the first through `change_share_in_place`.
        (
            "share change",
            "[app.web]\nimage = 'web:v3'\nport = 8080\nreplicas = 2\n\
             [app.web.deploy]\nstrategy = 'blue-green'\n",
            CREATE_DELAY,
            None,
        ),
        (
            "halted",
            "[app.web]\nimage = 'web:v4'\nport = 8080\nreplicas = 2\n\
             [app.web.deploy]\nauto_rollback = false\nhealth_timeout = '1s'\n",
            CREATE_DELAY + std::time::Duration::from_secs(1),
            Some(halted),
        ),
    ];
    for (name, config, at_least, failing) in deploys {
        if let Some(id) = &failing {
            grill.set_state(id, ContainerState::Failed);
        }
        let before = history.read().await.entries().len();
        let began = std::time::Instant::now();
        let events = send_deploy(&tx, Config::parse(&listening(config)).unwrap()).await;
        let took = began.elapsed();
        if failing.is_none() {
            expect_complete(&events);
        }
        if name == "share change" {
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    ApplyEvent::Progress { message } if message.contains("beside the running ones")
                )),
                "the replica must start in place, not roll: {events:?}"
            );
        }
        let entries = history.read().await.entries();
        assert_eq!(
            entries.len(),
            before + 1,
            "{name}: one new entry, {events:?}"
        );
        let entry = entries.last().unwrap();
        let span = entry
            .completed_at
            .duration_since(entry.created_at)
            .expect("a deploy can't finish before it starts");
        // The entry's span comes from the wall clock (`SystemTime`), the
        // bounds from `Instant` and the mock's sleeps, which are monotonic.
        // The two clocks can disagree by a little, and retries are 0, so
        // both bounds allow a few milliseconds of slack.
        assert!(
            span + SLACK >= at_least,
            "{name}: the entry spans {span:?}, but the deploy took at least {at_least:?}"
        );
        assert!(
            span <= took + SLACK,
            "{name}: the entry spans {span:?}, longer than the {took:?} the deploy took"
        );
    }

    shutdown.cancel();
    task.await.unwrap();
}

/// #2601: a host app's local backend is where the instance itself listens,
/// 127.0.0.1 on the port it holds, decided from the instance and not from
/// the app's spec. A rollout stores the new spec before its replacement
/// starts, so a redeploy from a host app to an image app (or back) must not
/// move the old instance's backend to the new version's port.
#[tokio::test]
async fn a_host_apps_local_backend_follows_the_instance_not_the_new_spec() {
    let (mut agent, _tx, _shutdown, _grill) = test_agent_with_grill();
    // The new version, an image app on another port, already deployed.
    let next: AppSpec = toml::from_str("image = \"myapp:v2\"\nport = 9090\n").unwrap();
    agent
        .deployed_specs
        .insert(("web".into(), "default".into()), next);
    let web = crate::onion::service_id::ServiceId::new("default", "web");
    let backend = agent.local_backend(&InstanceId("default__web-0".into()), &web, None, 8080, true);
    assert_eq!(
        (backend.node_ip, backend.host_port),
        (std::net::Ipv4Addr::LOCALHOST, 8080)
    );
}

/// #3102: a host workload the runtime killed because its process owner
/// died is recorded as an `orphaned-workload` event once startup adoption
/// is done, naming the instance and the outcome, and only once.
#[tokio::test]
async fn adoption_records_an_event_for_each_orphan_the_runtime_stopped() {
    let (mut agent, _commands, _shutdown, grill) = test_agent_with_grill();
    let events = Arc::new(tokio::sync::RwLock::new(
        crate::bun::events::EventStore::new(),
    ));
    agent.set_event_store(Arc::clone(&events));
    grill.report_orphan_stop(crate::grill::OrphanStop {
        instance: InstanceId("default__web-0".into()),
        process_group: 4242,
        graceful: true,
        outcome: crate::grill::OrphanOutcome::Killed {
            cgroup: "/sys/fs/cgroup/reliaburger/default/web/0".into(),
        },
    });

    agent.adopt_recorded_instances().await.unwrap();
    // A later turn finds nothing new to record.
    agent.record_orphan_stops().await;

    let recorded = events.read().await.recent(100, None, None);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    let event = &recorded[0];
    assert_eq!(event.kind, crate::bun::events::EventKind::OrphanedWorkload);
    assert_eq!(event.severity, crate::bun::events::EventSeverity::Warning);
    assert_eq!(event.app.as_deref(), Some("web"));
    assert_eq!(event.details["instance"], "default__web-0");
    assert_eq!(event.details["outcome"], "killed");
}
