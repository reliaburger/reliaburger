//! Which of an app's instances `relish exec` and `relish attach` reach.
//!
//! Since #634 an instance whose readiness check fails stays up in
//! `Unhealthy`, withdrawn from routing and not restarted, so an operator
//! can get in and fix it. Exec and attach must therefore reach any instance
//! whose process is alive, not only a `Running` one: the soak's health
//! feature restores a not-ready instance by exec, and got a 404 instead.

use super::commands::AgentCommand;
use super::*;

/// An agent running two replicas of `web`, both `Running`, and their ids.
async fn two_running_replicas() -> (TestAgent, MockGrill, Vec<InstanceId>) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        "[app.web]\nimage = \"web:v1\"\nport = 8080\nreplicas = 2\n",
    ))
    .unwrap();
    let (events, _received) = mpsc::channel(256);
    agent.deploy(config, &events).await;
    agent.settle_tcp_checks().await;
    let mut ids: Vec<InstanceId> = agent
        .supervisor
        .list_instances()
        .iter()
        .map(|instance| {
            assert_eq!(instance.state, ContainerState::Running);
            instance.id.clone()
        })
        .collect();
    ids.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(ids.len(), 2);
    (agent, grill, ids)
}

fn set_state(agent: &mut TestAgent, id: &InstanceId, state: ContainerState) {
    agent.supervisor.get_instance_mut(id).unwrap().state = state;
}

/// The states whose process is up: exec and attach reach these.
const ALIVE: [ContainerState; 3] = [
    ContainerState::HealthWait,
    ContainerState::Running,
    ContainerState::Unhealthy,
];

/// Every other state: there is no process to exec in, or it's going away.
const NOT_ALIVE: [ContainerState; 7] = [
    ContainerState::Pending,
    ContainerState::Preparing,
    ContainerState::Initialising,
    ContainerState::Starting,
    ContainerState::Stopping,
    ContainerState::Stopped,
    ContainerState::Failed,
];

#[tokio::test]
async fn exec_reaches_an_instance_whose_process_is_alive_named_or_not() {
    for state in ALIVE {
        let (mut agent, _grill, ids) = two_running_replicas().await;
        // Only one replica left, in `state`.
        set_state(&mut agent, &ids[0], state);
        set_state(&mut agent, &ids[1], ContainerState::Stopped);

        let any = agent.resolve_exec_target("web", "default", None);
        assert_eq!(any.unwrap(), ids[0], "{state} unnamed");
        let named = agent.resolve_exec_target("web", "default", Some(&ids[0].0));
        assert_eq!(named.unwrap(), ids[0], "{state} named");
    }
}

#[tokio::test]
async fn exec_refuses_an_instance_with_no_live_process() {
    for state in NOT_ALIVE {
        let (mut agent, _grill, ids) = two_running_replicas().await;
        set_state(&mut agent, &ids[0], state);
        set_state(&mut agent, &ids[1], state);

        for instance in [None, Some(ids[0].0.as_str())] {
            let refused = agent.resolve_exec_target("web", "default", instance);
            assert!(
                matches!(refused, Err(BunError::NotRunningHere { .. })),
                "{state} {instance:?}: {refused:?}"
            );
        }
    }
}

#[tokio::test]
async fn exec_with_no_instance_named_prefers_a_running_one() {
    // Whichever order the supervisor lists them in, the ready one wins.
    for unhealthy in [0, 1] {
        let (mut agent, _grill, ids) = two_running_replicas().await;
        set_state(&mut agent, &ids[unhealthy], ContainerState::Unhealthy);
        let running = &ids[1 - unhealthy];

        let chosen = agent.resolve_exec_target("web", "default", None).unwrap();
        assert_eq!(&chosen, running, "unhealthy replica {unhealthy}");
    }
}

/// The command loop itself: an exec and an attach sent for a not-ready
/// instance reach it, as `relish exec` and `relish attach` do through the
/// API (the soak's health feature, #634).
#[tokio::test]
async fn exec_and_attach_commands_reach_a_not_ready_instance() {
    let (mut agent, grill, ids) = two_running_replicas().await;
    set_state(&mut agent, &ids[0], ContainerState::Unhealthy);
    set_state(&mut agent, &ids[1], ContainerState::Stopped);
    grill.set_exec_outputs(["restored\n".to_string()]);

    let (response, answer) = tokio::sync::oneshot::channel();
    agent
        .handle_command(AgentCommand::Exec {
            app_name: "web".into(),
            namespace: "default".into(),
            instance: None,
            command: vec!["touch".into(), "/tmp/ready".into()],
            timeout: std::time::Duration::from_secs(5),
            response,
        })
        .await;
    let output = answer.await.unwrap().unwrap();
    assert_eq!(output.output, "restored\n");
    assert!(
        grill
            .calls()
            .iter()
            .any(|(call, id)| call == "exec" && id == &ids[0])
    );

    let (response, answer) = tokio::sync::oneshot::channel();
    agent
        .handle_command(AgentCommand::Attach {
            app_name: "web".into(),
            namespace: "default".into(),
            instance: Some(ids[0].0.clone()),
            request: crate::grill::exec_stream::AttachRequest {
                command: vec!["sh".into()],
                terminal: None,
                stdin: false,
            },
            response,
        })
        .await;
    let session = answer.await.unwrap().unwrap();
    assert_eq!(session.instance, ids[0]);
}
