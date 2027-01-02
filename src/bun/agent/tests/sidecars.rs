//! Sidecars (#1120): containers that share an instance's network namespace
//! and lifecycle.
//!
//! Every test drives the agent against the mock runtime and reads its call
//! log, because the ordering is the feature: sidecars start after the init
//! containers and before their app, stop after it, restart alone when they
//! crash, and restart with it when it crashes.

use super::*;
use crate::bun::agent::SidecarState;
use crate::bun::agent::sidecars::SIDECAR_MAX_BACKOFF;

const WEB: &str = "default__web-0";
const PROXY: &str = "default__web-0__sidecar-proxy";
const LOGS: &str = "default__web-0__sidecar-logs";

fn id(value: &str) -> InstanceId {
    InstanceId(value.to_string())
}

/// `web` with an init container and two sidecars, in that order.
fn web_with_sidecars(image: &str) -> Config {
    Config::parse(&listening(&format!(
        r#"
        [app.web]
        image = "{image}"
        port = 8080

        [[app.web.init]]
        command = ["migrate"]

        [[app.web.sidecar]]
        name = "proxy"
        image = "envoy:1.31"

        [[app.web.sidecar]]
        name = "logs"
        command = ["/bin/ship-logs"]
        "#
    )))
    .unwrap()
}

/// A mock runtime whose init container for `parent` exits 0 at once.
fn with_finished_init(grill: &MockGrill, parent: &str) {
    let init = id(&format!("{parent}__init-0"));
    grill.set_state(&init, ContainerState::Stopped);
    grill.set_exit_code(&init, Some(0));
}

/// Where `operation` on `instance` first appears in `calls`.
fn position(calls: &[(String, InstanceId)], operation: &str, instance: &InstanceId) -> usize {
    calls
        .iter()
        .position(|(op, id)| op == operation && id == instance)
        .unwrap_or_else(|| panic!("no {operation} of {instance} in {calls:?}"))
}

/// The operations on `instance` in `calls`, in order.
fn operations(calls: &[(String, InstanceId)], instance: &InstanceId) -> Vec<String> {
    calls
        .iter()
        .filter(|(_, id)| id == instance)
        .map(|(op, _)| op.clone())
        .collect()
}

#[tokio::test]
async fn sidecars_start_after_the_init_containers_and_before_their_app() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);

    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);

    let calls = grill.calls();
    let (web, init, proxy, logs) = (id(WEB), id(&format!("{WEB}__init-0")), id(PROXY), id(LOGS));
    // The app is created first: its network namespace is what they join.
    assert!(position(&calls, "create", &web) < position(&calls, "create", &proxy));
    assert!(position(&calls, "start", &init) < position(&calls, "create", &proxy));
    assert!(position(&calls, "create", &proxy) < position(&calls, "start", &proxy));
    // In the order the app declares them.
    assert!(position(&calls, "start", &proxy) < position(&calls, "create", &logs));
    assert!(position(&calls, "start", &logs) < position(&calls, "start", &web));

    let joined = grill.created_spec(&proxy).unwrap();
    assert_eq!(
        joined.joined_network(),
        Some("/var/run/netns/rb-default__web-0")
    );
    assert_eq!(joined.root.path, "envoy:1.31");
    assert_eq!(
        grill.created_spec(&logs).unwrap().root.path,
        "myapp:v1",
        "a sidecar without an image runs the app's"
    );
    assert_eq!(agent.sidecars.of(&web), vec![proxy, logs]);
}

#[tokio::test]
async fn an_app_stop_stops_its_sidecars_after_the_app_has_exited() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let from = grill.calls().len();

    agent.stop_app("web", "default").await.unwrap();

    let calls = grill.calls()[from..].to_vec();
    let (web, proxy, logs) = (id(WEB), id(PROXY), id(LOGS));
    let app_stopped = position(&calls, "stop", &web);
    // The app's exit is observed before any sidecar is signalled.
    let app_exit_seen = calls[app_stopped..]
        .iter()
        .position(|(op, instance)| op == "state" && instance == &web)
        .map(|offset| app_stopped + offset)
        .expect("the app's exit was never read");
    assert!(
        app_exit_seen < position(&calls, "stop", &proxy),
        "{calls:?}"
    );
    assert!(position(&calls, "stop", &proxy) < position(&calls, "stop", &logs));
    // Retirement kills whatever is left and forgets them.
    assert!(operations(&calls, &proxy).contains(&"kill".to_string()));
    assert!(agent.sidecars.of(&web).is_empty());
}

/// Whether `calls` asks for `instance` with `operation` after `after`.
fn asked_after(
    calls: &[(String, InstanceId)],
    after: usize,
    operation: &str,
    instance: &InstanceId,
) -> bool {
    calls[after..]
        .iter()
        .any(|(op, id)| op == operation && id == instance)
}

/// #1315: on runc an app's network outlives its exit while a sidecar still
/// runs in it, so a sidecar's grace isn't spent cut off. Once the stop has
/// stopped the sidecars, it asks for the app again, which releases it.
#[tokio::test]
async fn an_app_stop_releases_the_apps_network_once_its_sidecars_have_stopped() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let from = grill.calls().len();

    let (web, logs) = (id(WEB), id(LOGS));
    let stop = agent.instance_stop(&web, std::time::Duration::from_secs(1));
    crate::bun::agent::stop_runtime_instance(
        agent.supervisor.grill(),
        &web,
        &stop,
        std::time::Duration::from_secs(1),
    )
    .await
    .unwrap();

    let calls = grill.calls()[from..].to_vec();
    let last_sidecar = position(&calls, "stop", &logs);
    assert!(
        asked_after(&calls, last_sidecar, "kill", &web),
        "the app's network was never released after its sidecars: {calls:?}"
    );
}

/// #1315: an app that crashes keeps its network for its sidecars until the
/// restart has killed them, and only then is it released, before the app
/// is created again.
#[tokio::test]
async fn a_crashed_apps_network_is_released_after_its_sidecars_and_before_its_restart() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, logs) = (id(WEB), id(LOGS));
    let from = grill.calls().len();

    grill.set_state(&web, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;

    let calls = grill.calls()[from..].to_vec();
    let last_sidecar = position(&calls, "kill", &logs);
    let created = position(&calls, "create", &web);
    assert!(
        calls[last_sidecar..created]
            .iter()
            .any(|(op, id)| op == "kill" && id == &web),
        "the app's network wasn't released between its sidecars and its restart: {calls:?}"
    );
}

/// #1315: a node shutdown stops the apps, then their sidecars, then
/// releases each app's network.
#[tokio::test]
async fn a_node_shutdown_releases_each_apps_network_after_its_sidecars() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, logs) = (id(WEB), id(LOGS));
    let from = grill.calls().len();

    agent.shutdown_all().await;

    let calls = grill.calls()[from..].to_vec();
    let last_sidecar = position(&calls, "stop", &logs);
    assert!(asked_after(&calls, last_sidecar, "kill", &web), "{calls:?}");
}

/// #1315: each sidecar stops its own way: its pre-stop command runs in it
/// before its signal, and it gets its own grace, not its app's.
#[tokio::test]
async fn a_sidecar_stops_with_its_own_pre_stop_and_grace() {
    let config = Config::parse(&listening(
        r#"
        [app.web]
        image = "myapp:v1"
        port = 8080
        stop_grace = "1s"

        [[app.web.sidecar]]
        name = "logs"
        stop_grace = "3s"
        pre_stop = ["/bin/flush"]
        "#,
    ))
    .unwrap();
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    expect_complete(&drain_deploy(&mut agent, config).await);
    let (web, logs) = (id(WEB), id(LOGS));
    // Both ignore their signals, so only each one's grace ends its stop.
    grill.set_ignore_stop(true);
    grill.set_state(&web, ContainerState::Running);
    grill.set_state(&logs, ContainerState::Running);
    let from = grill.calls().len();

    let stop = agent.instance_stop(&web, std::time::Duration::from_secs(10));
    tokio::time::pause();
    let begun = tokio::time::Instant::now();
    crate::bun::agent::stop_runtime_instance(
        agent.supervisor.grill(),
        &web,
        &stop,
        std::time::Duration::from_secs(1),
    )
    .await
    .unwrap();
    let took = begun.elapsed();

    let on_logs = operations(&grill.calls()[from..], &logs);
    let exec = on_logs.iter().position(|op| op == "exec");
    let signal = on_logs.iter().position(|op| op == "stop");
    let kill = on_logs.iter().position(|op| op == "kill");
    assert!(
        matches!((exec, signal, kill), (Some(exec), Some(signal), Some(kill)) if exec < signal && signal < kill),
        "its pre-stop, its signal, then the kill once its own grace ran out: {on_logs:?}"
    );
    assert!(
        took >= std::time::Duration::from_secs(4) && took < std::time::Duration::from_secs(10),
        "the app's 1 s, then the sidecar's own 3 s, not the caller's 10 s: {took:?}"
    );
}

#[tokio::test]
async fn a_rolling_deploy_starts_new_sidecars_first_and_stops_old_ones_last() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_pid(std::process::id());
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let old = id(WEB);
    let old_proxy = id(PROXY);
    let from = grill.calls().len();

    let next = web_with_sidecars("myapp:v2");
    let new_id = |calls: &[(String, InstanceId)]| {
        calls
            .iter()
            .find(|(op, id)| {
                op == "create"
                    && id.0.starts_with("default__web-g")
                    && id.0.matches("__").count() == 1
            })
            .map(|(_, id)| id.clone())
    };
    // The replacement's init container exits at once too.
    for generation in 1..4 {
        with_finished_init(&grill, &format!("default__web-g{generation}-0"));
    }
    expect_complete(&drain_deploy(&mut agent, next).await);

    let calls = grill.calls()[from..].to_vec();
    let new = new_id(&calls).expect("no replacement was created");
    let new_proxy = crate::grill::oci::sidecar_instance_id(&new, "proxy");
    assert!(position(&calls, "start", &new_proxy) < position(&calls, "start", &new));
    assert_eq!(
        grill.created_spec(&new_proxy).unwrap().joined_network(),
        Some(format!("/var/run/netns/rb-{}", new.0).as_str()),
        "the new sidecar joins the new instance, not the old one"
    );
    assert!(position(&calls, "stop", &old) < position(&calls, "stop", &old_proxy));
    assert!(agent.sidecars.of(&old).is_empty());
    assert_eq!(agent.sidecars.of(&new).len(), 2);
}

#[tokio::test]
async fn a_sidecar_that_crashes_restarts_alone_and_its_app_keeps_running() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, proxy, logs) = (id(WEB), id(PROXY), id(LOGS));
    let from = grill.calls().len();

    grill.set_state(&proxy, ContainerState::Stopped);
    agent.check_apps().await;
    agent.relaunch_due_sidecars_to_completion().await;

    let calls = grill.calls()[from..].to_vec();
    let restarted: Vec<String> = operations(&calls, &proxy)
        .into_iter()
        .filter(|op| op != "state")
        .collect();
    assert_eq!(restarted, ["kill", "create", "start"], "{calls:?}");
    for op in ["stop", "kill", "create", "start"] {
        assert!(
            !operations(&calls, &web).contains(&op.to_string()),
            "the app was touched ({op}): {calls:?}"
        );
        assert!(
            !operations(&calls, &logs).contains(&op.to_string()),
            "the other sidecar was touched ({op}): {calls:?}"
        );
    }
    assert_eq!(
        agent.supervisor.get_instance(&web).unwrap().state,
        ContainerState::Running
    );
    assert_eq!(agent.sidecars.restarts(&proxy), 1);
}

/// #1434: a rollout stores the new spec before its old instances go. A
/// sidecar of an old instance that crashes meanwhile comes back as its
/// instance launched it: its old image, not a sidecar the new spec added,
/// and still there when the new spec dropped it.
#[tokio::test]
async fn a_sidecar_that_crashes_mid_rollout_comes_back_from_its_own_instances_spec() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (proxy, logs) = (id(PROXY), id(LOGS));
    let next = Config::parse(&listening(
        r#"
        [app.web]
        image = "myapp:v2"
        port = 8080

        [[app.web.sidecar]]
        name = "proxy"
        image = "envoy:1.32"

        [[app.web.sidecar]]
        name = "metrics"
        image = "exporter:1"
        "#,
    ))
    .unwrap();
    // What the deploy worker's store_deployed_spec does as the rollout begins.
    agent.deployed_specs.insert(
        ("web".to_string(), "default".to_string()),
        next.app["web"].clone(),
    );
    let from = grill.calls().len();

    grill.set_state(&proxy, ContainerState::Stopped);
    grill.set_state(&logs, ContainerState::Stopped);
    agent.check_apps().await;
    agent.relaunch_due_sidecars_to_completion().await;

    let calls = grill.calls()[from..].to_vec();
    assert_eq!(
        grill.created_spec(&proxy).unwrap().root.path,
        "envoy:1.31",
        "the old instance's proxy came back from the new spec"
    );
    assert!(
        operations(&calls, &logs).contains(&"create".to_string()),
        "a sidecar the new spec dropped never came back: {calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|(_, instance)| instance.0.ends_with("__sidecar-metrics")),
        "a sidecar only the new spec has was started beside an old instance: {calls:?}"
    );
    assert!(
        agent
            .sidecars
            .due(std::time::Instant::now() + std::time::Duration::from_secs(120))
            .is_empty()
    );
}

#[tokio::test]
async fn a_sidecar_that_keeps_crashing_waits_out_its_backoff() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let proxy = id(PROXY);

    // The first restart is at once.
    grill.set_state(&proxy, ContainerState::Stopped);
    agent.check_apps().await;
    agent.relaunch_due_sidecars_to_completion().await;
    assert_eq!(agent.sidecars.restarts(&proxy), 1);

    // It's down again (the mock still reports it stopped): the second waits.
    let from = grill.calls().len();
    agent.check_apps().await;
    agent.relaunch_due_sidecars_to_completion().await;
    assert!(
        !operations(&grill.calls()[from..], &proxy).contains(&"create".to_string()),
        "a second crash restarted at once"
    );
    assert_eq!(agent.sidecars.restarts(&proxy), 1);
}

#[tokio::test]
async fn an_app_that_crashes_restarts_with_its_sidecars_stopped_after_and_started_before_it() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, proxy, logs) = (id(WEB), id(PROXY), id(LOGS));
    let from = grill.calls().len();

    grill.set_state(&web, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;

    let calls = grill.calls()[from..].to_vec();
    // Clear: the app first, then its sidecars, which lose its namespace.
    assert!(position(&calls, "kill", &web) < position(&calls, "kill", &proxy));
    assert!(position(&calls, "kill", &proxy) < position(&calls, "kill", &logs));
    // Create, then the sidecars, then the app.
    assert!(position(&calls, "create", &web) < position(&calls, "create", &proxy));
    assert!(position(&calls, "start", &proxy) < position(&calls, "start", &web));
    assert!(position(&calls, "start", &logs) < position(&calls, "start", &web));
    assert_eq!(
        agent.supervisor.get_instance(&web).unwrap().state,
        ContainerState::Running
    );
}

#[tokio::test]
async fn a_sidecar_that_cannot_start_fails_its_instance_which_never_starts() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    grill.fail_create_of(&id(LOGS));

    let events = drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await;

    let message = events
        .iter()
        .find_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("the failed sidecar produced no Error event");
    assert!(message.contains("sidecar-logs"), "{message}");
    let calls = grill.calls();
    let web = id(WEB);
    assert!(
        !operations(&calls, &web).contains(&"start".to_string()),
        "the app started without its sidecar: {calls:?}"
    );
    // The sidecar that did start goes with its failed instance.
    let proxy = id(PROXY);
    assert!(position(&calls, "start", &proxy) < position(&calls, "kill", &proxy));
}

#[tokio::test]
async fn a_node_whose_runtime_cannot_share_a_network_refuses_sidecars_with_a_reason() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    grill.set_shares_network(false);

    let events = drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await;

    let message = events
        .iter()
        .find_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("sidecars on a runtime that can't share a network were accepted");
    assert!(message.contains("network namespace"), "{message}");
    assert!(
        !grill.calls().iter().any(|(op, _)| op == "create"),
        "nothing should reach the runtime"
    );
}

#[tokio::test]
async fn the_capability_report_says_whether_the_runtime_can_run_sidecars() {
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let (capabilities, _) = agent.live_egress_report_state().await;
    assert!(capabilities.shared_network);

    grill.set_shares_network(false);
    let (capabilities, _) = agent.live_egress_report_state().await;
    assert!(!capabilities.shared_network);
}

/// #3284: the capability report says whether the runtime stops an app
/// with a standby when its workload owner dies, which the scheduler needs
/// to keep such an app off rootless runc.
#[tokio::test]
async fn the_capability_report_says_whether_the_runtime_enforces_a_writer_lease() {
    let (agent, _tx, _shutdown, grill) = test_agent_with_grill();

    let (capabilities, _) = agent.live_egress_report_state().await;
    assert!(capabilities.writer_lease);

    grill.set_enforces_writer_lease(false);
    let (capabilities, _) = agent.live_egress_report_state().await;
    assert!(!capabilities.writer_lease);
}

/// Sidecars with no adoption records of their own (lost, or never written)
/// are retired at startup with every other unrecorded launch. The adopted
/// instance gets them back on the next tick, joined to its namespace.
#[tokio::test]
async fn an_adopted_instance_gets_its_sidecars_started_again() {
    let records = tempfile::tempdir().unwrap();
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(records.path().to_path_buf());
    let mut record = adoption_record(WEB, "web", false);
    record.app_spec.as_mut().unwrap().sidecar =
        web_with_sidecars("myapp:v1").app["web"].sidecar.clone();
    crate::grill::records::write_record(records.path(), &record).unwrap();
    grill.set_adopt_result(&id(WEB), true);

    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    assert_eq!(agent.sidecars.of(&id(WEB)), [id(PROXY), id(LOGS)]);
    let from = grill.calls().len();
    agent.relaunch_due_sidecars_to_completion().await;

    let calls = grill.calls()[from..].to_vec();
    for sidecar in [id(PROXY), id(LOGS)] {
        let restarted: Vec<String> = operations(&calls, &sidecar)
            .into_iter()
            .filter(|op| op != "state")
            .collect();
        assert_eq!(
            restarted,
            ["kill", "create", "start"],
            "{sidecar}: {calls:?}"
        );
        assert_eq!(
            grill.created_spec(&sidecar).unwrap().joined_network(),
            Some("/var/run/netns/rb-default__web-0")
        );
    }
    assert!(
        operations(&calls, &id(WEB)).iter().all(|op| op == "state"),
        "the adopted instance was disturbed: {calls:?}"
    );
}

/// An instance that never passes its startup probe is stopped with cleanup
/// owed. A sidecar restart still in flight then must give up: the cleanup
/// kills the sidecars it knows, and a relaunch that started its sidecar
/// after that kill left it running beside a Failed instance (#1999).
#[tokio::test]
async fn a_sidecar_restarting_when_its_instance_is_given_up_does_not_survive() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(
        r#"
        [app.web]
        image = "myapp:v1"
        port = 8080

        [app.web.health]
        path = "/healthz"

        [[app.web.sidecar]]
        name = "proxy"
        image = "envoy:1.31"
        "#,
    ))
    .unwrap();
    let (deploy_events, _receiver) = mpsc::channel(64);
    agent.deploy(config, &deploy_events).await;
    let (web, proxy) = (id(WEB), id(PROXY));
    assert_eq!(
        agent.supervisor.get_instance(&web).unwrap().state,
        ContainerState::HealthWait
    );
    let from = grill.calls().len();

    // The proxy crashes, and its restart is under way: past its kill, slow
    // to create.
    grill.set_state(&proxy, ContainerState::Stopped);
    agent.check_apps().await;
    grill.set_call_delay(
        crate::grill::mock::MockCall::Create,
        Some(std::time::Duration::from_secs(1)),
    );
    agent.relaunch_due_sidecars();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(agent.sidecars.relaunching(&web));

    // Meanwhile the startup grace runs out, and the cleanup stops the
    // instance and its sidecars.
    let created_at = agent.supervisor.get_instance(&web).unwrap().created_at;
    super::age_startup_window(&mut agent, &web);
    while agent.supervisor.get_instance(&web).unwrap().state == ContainerState::HealthWait {
        agent
            .complete_health_probe(
                web.clone(),
                created_at,
                Ok(crate::bun::health::HealthStatus::ConnectionRefused),
            )
            .await;
    }
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&web).unwrap().state,
        ContainerState::Failed
    );

    // The relaunch finishes after the cleanup.
    agent.relaunch_due_sidecars_to_completion().await;
    let proxy_operations: Vec<String> = operations(&grill.calls()[from..], &proxy)
        .into_iter()
        .filter(|op| op != "state")
        .collect();
    let last_start = proxy_operations.iter().rposition(|op| op == "start");
    let last_kill = proxy_operations.iter().rposition(|op| op == "kill");
    assert!(
        last_start < last_kill,
        "the proxy was left running beside its failed instance: {proxy_operations:?}"
    );
}

// --- Adoption across a Bun restart (#1315) ---

/// The sidecar records under `records`, by instance id, once `count` of
/// them have landed: a launch writes them from a task.
async fn sidecar_records(
    records: &std::path::Path,
    count: usize,
) -> Vec<crate::grill::records::InstanceRecord> {
    let directory = crate::grill::records::sidecar_records_dir(records);
    // Records are written with an fsync from a task, which an instrumented
    // build under load does slowly: a hang guard, not a verdict (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let mut found = crate::grill::records::load_records(&directory).unwrap();
            if found.len() >= count {
                found.sort_by(|a, b| a.instance_id.cmp(&b.instance_id));
                return found;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("fewer than {count} sidecar records landed"))
}

/// Deploy `web` with its two sidecars on an agent that keeps records in
/// `records`, and wait for the sidecars' records.
async fn deployed_with_records(
    records: &std::path::Path,
) -> (
    TestAgent,
    MockGrill,
    Vec<crate::grill::records::InstanceRecord>,
) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(records.to_path_buf());
    grill.set_pid(std::process::id());
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let recorded = sidecar_records(records, 2).await;
    (agent, grill, recorded)
}

/// A restarted Bun on the same node: a fresh agent and runtime handle over
/// the records the last one left.
fn restarted_agent(records: &std::path::Path) -> (TestAgent, MockGrill) {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(records.to_path_buf());
    grill.set_pid(std::process::id());
    (agent, grill)
}

/// Each started sidecar gets an adoption record of its own, beside its
/// instance's, naming its process and the spec it was launched from.
#[tokio::test]
async fn a_started_sidecar_is_recorded_for_adoption() {
    let records = tempfile::tempdir().unwrap();
    let (agent, grill, recorded) = deployed_with_records(records.path()).await;

    let ids: Vec<&str> = recorded.iter().map(|r| r.instance_id.as_str()).collect();
    assert_eq!(ids, [LOGS, PROXY]);
    for record in &recorded {
        assert_eq!(record.app_name, "web");
        assert_eq!(record.namespace, "default");
        assert_eq!(record.pid, std::process::id());
        assert_eq!(record.host_port, None, "a sidecar holds no port");
        let sidecar = id(&record.instance_id);
        assert!(
            grill
                .created_spec(&sidecar)
                .unwrap()
                .matches_journal(&record.oci_spec),
            "{sidecar}: the record names another spec than its launch"
        );
    }
    assert_eq!(recorded[1].image, "envoy:1.31");
    assert_eq!(recorded[0].image, "myapp:v1", "logs runs the app's image");
    // The instance's own record is still the only one in the main directory.
    let main = crate::grill::records::load_records(records.path()).unwrap();
    assert_eq!(main.len(), 1);
    assert_eq!(main[0].instance_id, WEB);
    drop(agent);
}

/// The gap #1315 closed: a Bun restart adopts the running sidecars with
/// their instance, so nothing restarts and the sidecars keep their
/// process. Before, startup retired them and the next tick started them
/// again a second later.
#[tokio::test]
async fn a_bun_restart_adopts_running_sidecars_instead_of_restarting_them() {
    let records = tempfile::tempdir().unwrap();
    let (first, _grill, _) = deployed_with_records(records.path()).await;
    drop(first);

    let (mut agent, grill) = restarted_agent(records.path());
    for instance in [WEB, PROXY, LOGS] {
        grill.set_adopt_result(&id(instance), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let (web, proxy, logs) = (id(WEB), id(PROXY), id(LOGS));
    assert_eq!(agent.sidecars.of(&web), [proxy.clone(), logs.clone()]);
    assert_eq!(
        agent.sidecars.running_beside(&web),
        [proxy.clone(), logs.clone()],
        "adopted sidecars are running, not due"
    );
    agent.relaunch_due_sidecars_to_completion().await;
    let calls = grill.calls();
    for sidecar in [&proxy, &logs] {
        let touched: Vec<String> = operations(&calls, sidecar)
            .into_iter()
            .filter(|op| op != "state")
            .collect();
        assert_eq!(touched, ["adopt"], "{sidecar}: {calls:?}");
        assert_eq!(agent.sidecars.restarts(sidecar), 0);
    }
    // Their records stay, for the next restart.
    assert_eq!(sidecar_records(records.path(), 2).await.len(), 2);
}

/// `web` and its two sidecars with `PROVIDER[...]` variables: one on the
/// app, which both sidecars inherit, and one on the proxy alone.
fn web_with_provider_secrets() -> Config {
    Config::parse(&listening(
        r#"
        [app.web]
        image = "myapp:v1"
        port = 8080

        [app.web.env]
        DB_PASSWORD = "PROVIDER[vault:secret/db#password]"
        MODE = "plain"

        [[app.web.init]]
        command = ["migrate"]

        [[app.web.sidecar]]
        name = "proxy"
        image = "envoy:1.31"

        [app.web.sidecar.env]
        PROXY_TOKEN = "PROVIDER[vault:secret/proxy#token]"

        [[app.web.sidecar]]
        name = "logs"
        command = ["/bin/ship-logs"]
        "#,
    ))
    .unwrap()
}

/// Deploy [`web_with_provider_secrets`] on an agent that keeps records in
/// `records`, and return the launches its runtime journalled: the
/// resolved specs it was handed, as runc's intent journal keeps them.
async fn deployed_with_provider_secrets(
    records: &std::path::Path,
    provider_dir: &std::path::Path,
) -> Vec<crate::grill::RuntimeLaunch> {
    use super::secret_providers::{PATIENT, answering, vault};
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(records.to_path_buf());
    agent.set_secret_providers(vault(&answering(provider_dir), PATIENT));
    grill.set_pid(std::process::id());
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_provider_secrets()).await);
    sidecar_records(records, 2).await;
    [WEB, PROXY, LOGS]
        .into_iter()
        .map(|instance| crate::grill::RuntimeLaunch {
            generation: crate::grill::RuntimeGeneration::runc(instance),
            instance_id: id(instance),
            spec: grill.created_spec(&id(instance)).unwrap(),
            network_reference: None,
        })
        .collect()
}

/// #2334: the records keep the `PROVIDER[...]` references and the runtime
/// journals the resolved values. A Bun restart (or a self-upgrade, which
/// is one) must still see the same launch and adopt the instance and its
/// sidecars. Before, the two never matched, so every app that used a
/// secret provider was killed and started again.
#[tokio::test]
async fn a_bun_restart_adopts_an_instance_and_sidecars_that_use_provider_secrets() {
    use super::secret_providers::SECRET;
    let records = tempfile::tempdir().unwrap();
    let provider_dir = tempfile::tempdir().unwrap();
    let launches = deployed_with_provider_secrets(records.path(), provider_dir.path()).await;
    for launch in &launches {
        assert!(
            launch
                .spec
                .process
                .env
                .iter()
                .any(|entry| entry.ends_with(SECRET)),
            "{}: the runtime got no resolved value: {:?}",
            launch.instance_id,
            launch.spec.process.env
        );
    }

    let (mut agent, grill) = restarted_agent(records.path());
    grill.set_launch_inventory(launches).await;
    for instance in [WEB, PROXY, LOGS] {
        grill.set_adopt_result(&id(instance), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let (web, proxy, logs) = (id(WEB), id(PROXY), id(LOGS));
    assert_eq!(
        agent.sidecars.running_beside(&web),
        [proxy.clone(), logs.clone()]
    );
    agent.relaunch_due_sidecars_to_completion().await;
    let calls = grill.calls();
    for instance in [&web, &proxy, &logs] {
        let touched: Vec<String> = operations(&calls, instance)
            .into_iter()
            .filter(|op| op != "state")
            .collect();
        assert_eq!(touched, ["adopt"], "{instance}: {calls:?}");
    }

    // The records still hold references, never the provider's value.
    let mut recorded = crate::grill::records::load_records(records.path()).unwrap();
    recorded.extend(sidecar_records(records.path(), 2).await);
    for record in &recorded {
        let env = &record.oci_spec.process.env;
        assert!(
            env.iter().all(|entry| !entry.contains(SECRET)),
            "{}: {env:?}",
            record.instance_id
        );
        assert!(
            env.iter().any(|entry| entry.contains("PROVIDER[vault:")),
            "{}: {env:?}",
            record.instance_id
        );
    }
}

/// The provider's value is the only thing allowed to differ: a launch the
/// runtime journalled from another request is still a conflict, so the
/// instance and its sidecars are retired, not adopted.
#[tokio::test]
async fn a_provider_secret_launch_from_another_request_is_still_retired() {
    let records = tempfile::tempdir().unwrap();
    let provider_dir = tempfile::tempdir().unwrap();
    let mut launches = deployed_with_provider_secrets(records.path(), provider_dir.path()).await;
    launches[0].spec.process.args = vec!["/bin/something-else".into()];

    let (mut agent, grill) = restarted_agent(records.path());
    grill.set_launch_inventory(launches).await;
    for instance in [WEB, PROXY, LOGS] {
        grill.set_adopt_result(&id(instance), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);

    let calls = grill.calls();
    for instance in [id(WEB), id(PROXY), id(LOGS)] {
        let touched = operations(&calls, &instance);
        assert!(!touched.contains(&"adopt".to_string()), "{calls:?}");
        assert!(touched.contains(&"kill".to_string()), "{calls:?}");
    }
}

/// A sidecar whose record the runtime won't vouch for (its process is gone,
/// or another runs under its name) is retired and starts again beside its
/// adopted instance, as every sidecar did before #1315.
#[tokio::test]
async fn a_sidecar_the_runtime_will_not_adopt_starts_again() {
    let records = tempfile::tempdir().unwrap();
    let (first, _grill, _) = deployed_with_records(records.path()).await;
    drop(first);

    let (mut agent, grill) = restarted_agent(records.path());
    grill.set_adopt_result(&id(WEB), true);
    grill.set_adopt_result(&id(PROXY), true);
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let (web, proxy, logs) = (id(WEB), id(PROXY), id(LOGS));
    assert_eq!(
        agent.sidecars.running_beside(&web),
        std::slice::from_ref(&proxy)
    );
    let from = grill.calls().len();
    agent.relaunch_due_sidecars_to_completion().await;
    let calls = grill.calls()[from..].to_vec();
    let restarted: Vec<String> = operations(&calls, &logs)
        .into_iter()
        .filter(|op| op != "state")
        .collect();
    assert_eq!(restarted, ["kill", "create", "start"], "{calls:?}");
    assert!(
        operations(&calls, &proxy).iter().all(|op| op == "state"),
        "the adopted sidecar was disturbed: {calls:?}"
    );
    // The restarted one is recorded again.
    let recorded = sidecar_records(records.path(), 2).await;
    assert!(recorded.iter().any(|record| record.instance_id == LOGS));
}

/// An instance that isn't adopted takes its recorded sidecars with it:
/// they mustn't run beside nothing.
#[tokio::test]
async fn the_sidecars_of_an_instance_that_is_not_adopted_are_retired() {
    let records = tempfile::tempdir().unwrap();
    let (first, _grill, _) = deployed_with_records(records.path()).await;
    drop(first);

    let (mut agent, grill) = restarted_agent(records.path());
    grill.set_adopt_result(&id(PROXY), true);
    grill.set_adopt_result(&id(LOGS), true);
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 0);

    let calls = grill.calls();
    for sidecar in [id(PROXY), id(LOGS)] {
        let touched = operations(&calls, &sidecar);
        assert!(!touched.contains(&"adopt".to_string()), "{calls:?}");
        assert!(touched.contains(&"kill".to_string()), "{calls:?}");
    }
    assert!(agent.sidecars.of(&id(WEB)).is_empty());
    let directory = crate::grill::records::sidecar_records_dir(records.path());
    assert!(
        crate::grill::records::load_records(&directory)
            .unwrap()
            .is_empty(),
        "the retired sidecars' records stayed"
    );
}

/// A sidecar restarted on its own records its new process, and an instance
/// stopped for good removes its sidecars' records.
#[tokio::test]
async fn a_restarted_sidecar_is_recorded_again_and_a_stop_removes_the_records() {
    let records = tempfile::tempdir().unwrap();
    let (mut agent, grill, _) = deployed_with_records(records.path()).await;
    let directory = crate::grill::records::sidecar_records_dir(records.path());
    crate::grill::records::remove_record(&directory, PROXY).unwrap();

    grill.set_state(&id(PROXY), ContainerState::Stopped);
    agent.check_apps().await;
    grill.set_state(&id(PROXY), ContainerState::Running);
    agent.relaunch_due_sidecars_to_completion().await;
    assert_eq!(agent.sidecars.restarts(&id(PROXY)), 1);
    sidecar_records(records.path(), 2).await;

    agent.stop_app("web", "default").await.unwrap();
    // Records are written with an fsync from a task, which an instrumented
    // build under load does slowly: a hang guard, not a verdict (#2955).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !crate::grill::records::load_records(&directory)
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stopped instance's sidecar records stayed");
}

/// #1315: the node's status carries each instance's sidecars, so `relish
/// apps` can show them. Before, a sidecar showed up only as Restart events.
#[tokio::test]
async fn an_instances_status_lists_its_sidecars_with_their_restarts() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let sidecars_of_web = |agent: &TestAgent| {
        agent
            .status_entries()
            .into_iter()
            .find(|entry| entry.status.id == WEB)
            .unwrap()
            .status
            .sidecars
            .into_iter()
            .map(|sidecar| (sidecar.id, sidecar.state, sidecar.restart_count))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        sidecars_of_web(&agent),
        [
            (PROXY.to_string(), SidecarState::Running, 0),
            (LOGS.to_string(), SidecarState::Running, 0)
        ]
    );

    grill.set_state(&id(PROXY), ContainerState::Stopped);
    agent.check_apps().await;
    assert_eq!(sidecars_of_web(&agent)[0].1, SidecarState::Backoff);
    grill.set_state(&id(PROXY), ContainerState::Running);
    agent.relaunch_due_sidecars_to_completion().await;
    assert_eq!(
        sidecars_of_web(&agent)[0],
        (PROXY.to_string(), SidecarState::Running, 1)
    );
}

/// On a runtime that lists its launches, as runc does, startup keeps a
/// recorded sidecar's launch for adoption and still retires a sidecar
/// launch beside no recorded instance.
#[tokio::test]
async fn startup_keeps_recorded_sidecar_launches_and_retires_the_rest() {
    let records = tempfile::tempdir().unwrap();
    let (first, _grill, sidecars) = deployed_with_records(records.path()).await;
    drop(first);
    let main = crate::grill::records::load_records(records.path()).unwrap();
    let launch = |id: &str, spec: &crate::grill::oci::OciSpec| crate::grill::RuntimeLaunch {
        instance_id: InstanceId(id.to_string()),
        spec: spec.clone(),
        generation: crate::grill::RuntimeGeneration::process(id),
        network_reference: None,
    };
    const ORPHAN: &str = "default__gone-0__sidecar-proxy";
    let mut launches = vec![launch(WEB, &main[0].oci_spec)];
    launches.extend(
        sidecars
            .iter()
            .map(|record| launch(&record.instance_id, &record.oci_spec)),
    );
    launches.push(launch(ORPHAN, &sidecars[0].oci_spec));

    let (mut agent, grill) = restarted_agent(records.path());
    grill.set_launch_inventory(launches).await;
    for instance in [WEB, PROXY, LOGS, ORPHAN] {
        grill.set_adopt_result(&id(instance), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let calls = grill.calls();
    for sidecar in [id(PROXY), id(LOGS)] {
        let touched = operations(&calls, &sidecar);
        assert!(!touched.contains(&"kill".to_string()), "{calls:?}");
        assert!(touched.contains(&"adopt".to_string()), "{calls:?}");
    }
    let orphan = operations(&calls, &id(ORPHAN));
    assert!(orphan.contains(&"kill".to_string()), "{calls:?}");
    assert!(!orphan.contains(&"adopt".to_string()), "{calls:?}");
    assert_eq!(
        agent.sidecars.running_beside(&id(WEB)),
        [id(PROXY), id(LOGS)]
    );
}

/// Review of #2269: a sidecar that exited while Bun was down is refused by
/// the runtime's adoption, and its retirement makes runc forget it. Startup
/// then killed it a second time, runc answered `NotFound`, and Bun didn't
/// start. The mock forgets for real here, as runc does.
#[tokio::test]
async fn a_sidecar_that_died_while_bun_was_down_is_retired_once_and_bun_starts() {
    let records = tempfile::tempdir().unwrap();
    let (first, _grill, _) = deployed_with_records(records.path()).await;
    drop(first);

    let (mut agent, grill) = restarted_agent(records.path());
    grill.forget_retired_for_real();
    grill.set_adopt_result(&id(WEB), true);
    grill.set_adopt_result(&id(PROXY), true);
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let calls = grill.calls();
    let logs = operations(&calls, &id(LOGS));
    let forgets = logs.iter().filter(|op| *op == "forget_retired").count();
    assert_eq!(forgets, 1, "{calls:?}");
    let forgot = logs.iter().position(|op| op == "forget_retired").unwrap();
    assert!(
        !logs[forgot..].iter().any(|op| op == "kill"),
        "a forgotten sidecar was killed again: {calls:?}"
    );
    assert_eq!(agent.sidecars.running_beside(&id(WEB)), [id(PROXY)]);
    agent.relaunch_due_sidecars_to_completion().await;
    assert_eq!(
        agent.sidecars.running_beside(&id(WEB)),
        [id(PROXY), id(LOGS)]
    );
}

/// Review of #2269: a sidecar the runtime can't vouch for either way is
/// best effort, as its records are. It's retired and starts again; the node
/// still starts, with its instance and the other sidecar adopted.
#[tokio::test]
async fn a_sidecar_whose_adoption_fails_starts_again_and_bun_still_starts() {
    let records = tempfile::tempdir().unwrap();
    let (first, _grill, _) = deployed_with_records(records.path()).await;
    drop(first);

    let (mut agent, grill) = restarted_agent(records.path());
    grill.forget_retired_for_real();
    for instance in [WEB, PROXY, LOGS] {
        grill.set_adopt_result(&id(instance), true);
    }
    grill.set_adopt_failure(&id(LOGS));
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);

    let logs = operations(&grill.calls(), &id(LOGS));
    assert!(logs.contains(&"kill".to_string()), "{logs:?}");
    assert_eq!(agent.sidecars.running_beside(&id(WEB)), [id(PROXY)]);
    let from = grill.calls().len();
    agent.relaunch_due_sidecars_to_completion().await;
    let restarted: Vec<String> = operations(&grill.calls()[from..], &id(LOGS))
        .into_iter()
        .filter(|op| op != "state")
        .collect();
    assert_eq!(restarted.last().map(String::as_str), Some("start"));
}

// --- Restart counts and backoff across a Bun restart (#2336) ---

/// The sidecar record of `sidecar` under `records`, once `landed` says the
/// write it waits for is there: records are written from tasks.
async fn sidecar_record_once(
    records: &std::path::Path,
    sidecar: &str,
    landed: impl Fn(&crate::grill::records::InstanceRecord) -> bool,
) -> crate::grill::records::InstanceRecord {
    let directory = crate::grill::records::sidecar_records_dir(records);
    // Generous, under nextest's 60 s: an instrumented build under load
    // writes slowly (#2336).
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let found = crate::grill::records::load_records(&directory)
                .unwrap()
                .into_iter()
                .find(|record| record.instance_id == sidecar && landed(record));
            if let Some(record) = found {
                return record;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{sidecar}'s record never showed the write"))
}

fn restart_count(record: &crate::grill::records::InstanceRecord) -> Option<u32> {
    record.sidecar_restarts.map(|restarts| restarts.count)
}

/// The status of `parent`'s sidecars: identity, state and restarts.
fn sidecar_statuses(
    agent: &TestAgent,
    parent: &str,
) -> Vec<(String, crate::bun::agent::SidecarState, u32)> {
    agent
        .status_entries()
        .into_iter()
        .find(|entry| entry.status.id == parent)
        .unwrap()
        .status
        .sidecars
        .into_iter()
        .map(|sidecar| (sidecar.id, sidecar.state, sidecar.restart_count))
        .collect()
}

/// #2336: a sidecar's restart count is how often it restarted on its own,
/// as manual 01 says, and a Bun restart that adopts it doesn't reset it.
/// Before, every adopted sidecar showed `RESTARTS 0`.
#[tokio::test]
async fn a_bun_restart_keeps_a_sidecars_restart_count() {
    let records = tempfile::tempdir().unwrap();
    let (mut first, grill, _) = deployed_with_records(records.path()).await;
    grill.set_state(&id(PROXY), ContainerState::Stopped);
    first.check_apps().await;
    grill.set_state(&id(PROXY), ContainerState::Running);
    first.relaunch_due_sidecars_to_completion().await;
    assert_eq!(first.sidecars.restarts(&id(PROXY)), 1);
    sidecar_record_once(records.path(), PROXY, |record| {
        restart_count(record) == Some(1)
    })
    .await;
    drop(first);

    let (mut agent, grill) = restarted_agent(records.path());
    for instance in [WEB, PROXY, LOGS] {
        grill.set_adopt_result(&id(instance), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    assert_eq!(agent.sidecars.restarts(&id(PROXY)), 1);
    assert_eq!(agent.sidecars.restarts(&id(LOGS)), 0);
    assert_eq!(
        sidecar_statuses(&agent, WEB),
        [
            (PROXY.to_string(), SidecarState::Running, 1),
            (LOGS.to_string(), SidecarState::Running, 0)
        ]
    );
}

/// #2336: a sidecar waiting out its backoff when Bun restarts keeps waiting
/// it out. Before, startup retired it and started it again at once, so a
/// crash loop skipped its backoff on every Bun restart.
#[tokio::test]
async fn a_sidecar_in_backoff_at_a_bun_restart_keeps_its_backoff() {
    let records = tempfile::tempdir().unwrap();
    let (mut first, grill, _) = deployed_with_records(records.path()).await;
    // Its first restart is at once; the mock then keeps reporting it
    // stopped, so the next sweep sees it crash again.
    grill.set_state(&id(PROXY), ContainerState::Stopped);
    first.check_apps().await;
    first.relaunch_due_sidecars_to_completion().await;
    sidecar_record_once(records.path(), PROXY, |record| {
        restart_count(record) == Some(1)
    })
    .await;
    first.check_apps().await;
    assert!(first.sidecars.due(std::time::Instant::now()).is_empty());
    // The crash itself writes when its backoff ends.
    let record = sidecar_record_once(records.path(), PROXY, |record| {
        record
            .sidecar_restarts
            .is_some_and(|restarts| restarts.due_at_unix_ms.is_some())
    })
    .await;
    // A one-second backoff is too short to assert on, so make it the
    // longest a backoff can be. Every second the restart below takes comes
    // off what's left, so the check leaves it half a minute (#2955).
    let restarts = record.sidecar_restarts.unwrap();
    let longest_on = std::time::SystemTime::now() + SIDECAR_MAX_BACKOFF;
    let due_at_unix_ms = longest_on
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let directory = crate::grill::records::sidecar_records_dir(records.path());
    crate::grill::records::update_sidecar_restarts(
        &directory,
        PROXY,
        crate::grill::records::SidecarRestarts {
            due_at_unix_ms: Some(due_at_unix_ms),
            ..restarts
        },
    )
    .unwrap();
    drop(first);

    // Its process is gone, so the runtime refuses it.
    let (mut agent, grill) = restarted_agent(records.path());
    grill.set_adopt_result(&id(WEB), true);
    grill.set_adopt_result(&id(LOGS), true);
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    let from = grill.calls().len();
    agent.relaunch_due_sidecars_to_completion().await;
    assert!(
        !operations(&grill.calls()[from..], &id(PROXY)).contains(&"create".to_string()),
        "the sidecar skipped its backoff"
    );
    assert_eq!(
        sidecar_statuses(&agent, WEB)[0],
        (PROXY.to_string(), SidecarState::Backoff, 1)
    );
    let now = std::time::Instant::now();
    assert!(
        agent
            .sidecars
            .due(now + std::time::Duration::from_secs(30))
            .is_empty()
    );
    assert_eq!(
        agent
            .sidecars
            .due(now + SIDECAR_MAX_BACKOFF + std::time::Duration::from_secs(1)),
        [(id(WEB), id(PROXY))]
    );
}

/// #2336: sidecars start before their app, so during a slow app start the
/// status says they're starting. Before, they showed `stopped`.
#[tokio::test]
async fn sidecars_say_starting_while_their_app_starts_slowly() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    // Where a slow app start holds it: its sidecars run, the app doesn't yet.
    agent.supervisor.get_instance_mut(&id(WEB)).unwrap().state = ContainerState::Starting;
    assert_eq!(
        sidecar_statuses(&agent, WEB),
        [
            (PROXY.to_string(), SidecarState::Starting, 0),
            (LOGS.to_string(), SidecarState::Starting, 0)
        ]
    );
}

/// #2336: a rolling replacement's sidecar records name the image its
/// instance runs as the supervisor keeps it, digest-pinned where the trust
/// policy pinned it, as a fresh instance's records do. Before, they took
/// the spec's image.
#[tokio::test]
async fn a_rolling_replacements_sidecar_records_name_its_pinned_image() {
    let records = tempfile::tempdir().unwrap();
    let (mut agent, grill, _) = deployed_with_records(records.path()).await;
    const PINNED: &str =
        "myapp:v1@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let web = id(WEB);
    let instance = agent.supervisor.get_instance_mut(&web).unwrap();
    instance.image = PINNED.to_string();
    let oci_spec = instance.oci_spec.clone().unwrap();
    let host_port = instance.host_port;
    let spec = agent.deployed_specs[&("web".to_string(), "default".to_string())].clone();
    let launch = launch_evidence::LaunchEvidence::read(&grill, &web).await;
    let replacement = RollingInstance {
        instance_id: web.clone(),
        app_name: "web".to_string(),
        namespace: "default".to_string(),
        spec,
        oci_spec,
        host_port,
        launch,
    };
    agent.persist_rolling_instance(&replacement).await.unwrap();

    let logs = sidecar_record_once(records.path(), LOGS, |record| record.image == PINNED).await;
    assert_eq!(logs.image, PINNED, "logs runs the app's image");
    let proxy = sidecar_record_once(records.path(), PROXY, |_| true).await;
    assert_eq!(proxy.image, "envoy:1.31", "proxy names its own image");
}

/// #2689: a rolling replacement whose process was gone by the time it was
/// read fails its rollout saying the process exited, not that the runtime
/// keeps no process identity, which sent a soak's reader looking for a bug
/// in adoption.
#[tokio::test]
async fn a_rolling_replacement_with_no_process_fails_saying_it_exited() {
    let records = tempfile::tempdir().unwrap();
    let (mut agent, grill, _) = deployed_with_records(records.path()).await;
    let web = id(WEB);
    let instance = agent.supervisor.get_instance(&web).unwrap();
    let oci_spec = instance.oci_spec.clone().unwrap();
    let host_port = instance.host_port;
    let spec = agent.deployed_specs[&("web".to_string(), "default".to_string())].clone();
    let mut launch = launch_evidence::LaunchEvidence::read(&grill, &web).await;
    launch.pid = None;
    let replacement = RollingInstance {
        instance_id: web.clone(),
        app_name: "web".to_string(),
        namespace: "default".to_string(),
        spec,
        oci_spec,
        host_port,
        launch,
    };
    let error = agent
        .persist_rolling_instance(&replacement)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("exited as it started"), "{error}");
}

/// #2336: a crash's write of the backoff and a restart's write of the
/// whole record land in the order they were queued. They used to race in
/// separate tasks, and a crash's write that read the record before the
/// restart's landed put its older count back over it, which coverage CI
/// caught as a record that never showed one restart.
#[tokio::test]
async fn a_crash_write_never_overwrites_a_later_restart_record() {
    let records = tempfile::tempdir().unwrap();
    let (mut agent, grill, _) = deployed_with_records(records.path()).await;
    let directory = crate::grill::records::sidecar_records_dir(records.path());
    let proxy_record = || {
        crate::grill::records::load_records(&directory)
            .unwrap()
            .into_iter()
            .find(|record| record.instance_id == PROXY)
            .unwrap()
    };
    for round in 1..=3u32 {
        // Crash: the backoff write is queued...
        grill.set_state(&id(PROXY), ContainerState::Stopped);
        agent.check_apps().await;
        // ...and straight after it, the restart's whole record, with the
        // backoff cut short so the restart needn't wait for it.
        agent
            .sidecars
            .make_due(&id(PROXY), std::time::Instant::now());
        grill.set_state(&id(PROXY), ContainerState::Running);
        agent.relaunch_due_sidecars_to_completion().await;
        agent.flush_sidecar_records().await;
        let record = proxy_record();
        assert_eq!(restart_count(&record), Some(round), "round {round}");
        assert_eq!(
            record.sidecar_restarts.unwrap().due_at_unix_ms,
            None,
            "round {round}: a running sidecar's record says it's in backoff"
        );
    }
    // A last crash queues after the restart, so its backoff lands.
    grill.set_state(&id(PROXY), ContainerState::Stopped);
    agent.check_apps().await;
    agent.flush_sidecar_records().await;
    let restarts = proxy_record().sidecar_restarts.unwrap();
    assert_eq!(restarts.count, 3);
    assert!(restarts.due_at_unix_ms.is_some());
}

/// #2727: the firewall sync binds each running sidecar's cgroup on every
/// tick. Asking runc for it is a journalled `runc state` with an fsync, so
/// it's asked once and remembered while the sidecar runs.
#[tokio::test]
async fn a_running_sidecars_cgroup_is_read_from_the_runtime_once() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let proxy = id(PROXY);
    grill.set_workload_cgroup(&proxy, 4101);

    for _tick in 0..3 {
        assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4101));
    }
    assert_eq!(grill.workload_cgroup_reads(&proxy), 1);
}

/// A sidecar the runtime has no cgroup for yet (still starting) has
/// nothing to remember, so the next sync asks again.
#[tokio::test]
async fn a_sidecar_with_no_cgroup_yet_is_asked_about_again() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let proxy = id(PROXY);

    assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), None);
    grill.set_workload_cgroup(&proxy, 4101);
    assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4101));
    assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4101));
    assert_eq!(grill.workload_cgroup_reads(&proxy), 2);
}

/// A sidecar restarted alone runs in a new cgroup: the one remembered goes
/// when it exits, and its successor's is read once.
#[tokio::test]
async fn a_sidecar_restarted_alone_has_its_new_cgroup_read() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let proxy = id(PROXY);
    grill.set_workload_cgroup(&proxy, 4101);
    assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4101));

    grill.set_state(&proxy, ContainerState::Stopped);
    agent.check_apps().await;
    assert_eq!(agent.sidecars.cgroup_of(&proxy), None, "it exited");
    agent.relaunch_due_sidecars_to_completion().await;
    grill.set_state(&proxy, ContainerState::Running);
    grill.set_workload_cgroup(&proxy, 4202);

    for _tick in 0..3 {
        assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4202));
    }
    assert_eq!(grill.workload_cgroup_reads(&proxy), 2);
}

/// An app that crashes restarts with its sidecars, each in a new cgroup.
#[tokio::test]
async fn a_sidecar_restarted_with_its_app_has_its_new_cgroup_read() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, proxy) = (id(WEB), id(PROXY));
    grill.set_workload_cgroup(&proxy, 4101);
    assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4101));

    grill.set_state(&web, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    assert_eq!(
        agent.supervisor.get_instance(&web).unwrap().state,
        ContainerState::Running
    );
    grill.set_state(&proxy, ContainerState::Running);
    grill.set_workload_cgroup(&proxy, 4303);
    assert_eq!(
        agent.sidecars.cgroup_of(&proxy),
        None,
        "restarted with its app"
    );

    assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4303));
    assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4303));
    assert_eq!(grill.workload_cgroup_reads(&proxy), 2);
}

/// A restarted Bun remembers nothing: an adopted sidecar's cgroup is read
/// once, on the first sync after adoption.
#[tokio::test]
async fn an_adopted_sidecars_cgroup_is_read_once_after_a_bun_restart() {
    let records = tempfile::tempdir().unwrap();
    let (first, _grill, _) = deployed_with_records(records.path()).await;
    drop(first);
    let (mut agent, grill) = restarted_agent(records.path());
    for instance in [WEB, PROXY, LOGS] {
        grill.set_adopt_result(&id(instance), true);
    }
    assert_eq!(agent.adopt_recorded_instances().await.unwrap(), 1);
    let proxy = id(PROXY);
    grill.set_workload_cgroup(&proxy, 4101);

    for _tick in 0..3 {
        assert_eq!(agent.sidecar_cgroup(&proxy).await.unwrap(), Some(4101));
    }
    assert_eq!(grill.workload_cgroup_reads(&proxy), 1);
}

/// #1315 (review): the firewall sync keeps binding an instance's sidecars
/// while the instance stops and after it crashes, because they still run:
/// they stop after it, and a crash restart kills them only at its Clear
/// step. Only a sidecar known to have exited drops out.
#[tokio::test]
async fn a_stopping_or_failed_instances_sidecars_stay_bound() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, proxy, logs) = (id(WEB), id(PROXY), id(LOGS));
    let bound = |agent: &TestAgent| -> Vec<InstanceId> {
        agent
            .sidecars_to_bind()
            .into_iter()
            .map(|(_, _, sidecar)| sidecar)
            .collect()
    };
    assert_eq!(bound(&agent), vec![proxy.clone(), logs.clone()]);

    // Pending is where a restart of the whole instance waits, its old
    // sidecars still running, until its Clear step kills them.
    agent
        .supervisor
        .get_instance_mut(&web)
        .unwrap()
        .restart_count = 1;
    for state in [
        ContainerState::Stopping,
        ContainerState::Failed,
        ContainerState::Stopped,
        ContainerState::Pending,
    ] {
        agent.supervisor.get_instance_mut(&web).unwrap().state = state;
        // What a retirement or a crash does to them.
        agent.sidecars.cancel_relaunches(&web);
        assert_eq!(
            bound(&agent),
            vec![proxy.clone(), logs.clone()],
            "{state:?}"
        );
    }
    agent.sidecars.mark_exited(&logs, std::time::Instant::now());
    assert_eq!(bound(&agent), vec![proxy]);
}

/// #1315 (review): the runtime says when it still holds an exited
/// instance's network for a sidecar. Retirement asks for the instance
/// again, and while the network stays held it doesn't forget the instance:
/// it says it's still running and asks again later.
#[tokio::test]
async fn retirement_waits_while_the_runtime_holds_an_instances_network() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let web = id(WEB);
    grill.set_network_held(&web, true);
    let from = grill.calls().len();

    let held = agent.retire_instance_artifacts_up_to_disk(&web).await;

    assert!(
        matches!(held, Err(BunError::StillRunning { .. })),
        "{held:?}"
    );
    assert!(
        operations(&grill.calls()[from..], &web).contains(&"kill".to_string()),
        "it asks for the instance again"
    );
    grill.set_network_held(&web, false);
    agent
        .retire_instance_artifacts_up_to_disk(&web)
        .await
        .unwrap();
}

/// #1315 (review, round 3): a sidecar's restart that its instance cancels
/// after it started the new process kills that process again. If the kill
/// isn't confirmed, the new process may be running, so the sidecar isn't
/// taken for exited and stays bound.
#[tokio::test]
async fn a_cancelled_restart_whose_kill_fails_leaves_the_sidecar_bound() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, proxy) = (id(WEB), id(PROXY));
    grill.set_state(&proxy, ContainerState::Stopped);
    agent.check_apps().await;
    grill.set_call_delay(
        crate::grill::mock::MockCall::Create,
        Some(std::time::Duration::from_millis(500)),
    );
    agent.relaunch_due_sidecars();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(agent.sidecars.relaunching(&web));

    // Its instance stops meanwhile, and the runtime won't confirm a kill.
    agent.sidecars.cancel_relaunches(&web);
    grill.set_fail_kill(true);
    agent.relaunch_due_sidecars_to_completion().await;

    assert!(
        agent.sidecars.running_beside(&web).contains(&proxy),
        "a sidecar whose kill wasn't confirmed was taken for exited"
    );
}

/// #3089: a cancelled restart's kill that the runtime answers `NotFound`
/// found nothing to kill (nothing of the launch was left), so the sidecar
/// is exited, not left bound as one that may still run.
#[tokio::test]
async fn a_cancelled_restart_whose_kill_finds_nothing_takes_the_sidecar_for_exited() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    with_finished_init(&grill, WEB);
    expect_complete(&drain_deploy(&mut agent, web_with_sidecars("myapp:v1")).await);
    let (web, proxy) = (id(WEB), id(PROXY));
    grill.set_state(&proxy, ContainerState::Stopped);
    agent.check_apps().await;
    grill.set_call_delay(
        crate::grill::mock::MockCall::Create,
        Some(std::time::Duration::from_millis(500)),
    );
    agent.relaunch_due_sidecars();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(agent.sidecars.relaunching(&web));

    // Its instance stops meanwhile, and the runtime knows nothing to kill.
    agent.sidecars.cancel_relaunches(&web);
    grill.set_kill_not_found(true);
    agent.relaunch_due_sidecars_to_completion().await;

    assert!(
        !agent.sidecars.running_beside(&web).contains(&proxy),
        "a sidecar the runtime doesn't know was kept as possibly running"
    );
}

/// `web` with one sidecar, `proxy`, whose health check is `health` (TOML
/// lines), and no init container.
fn web_with_a_checked_sidecar(health: &str) -> Config {
    Config::parse(&listening(&format!(
        r#"
        [app.web]
        image = "myapp:v1"
        port = 8080

        [[app.web.sidecar]]
        name = "proxy"
        image = "envoy:1.31"

        [app.web.sidecar.health]
        {health}
        "#
    )))
    .unwrap()
}

/// A local port nothing listens on: a TCP probe of it is refused. Not a port
/// from a dropped `bind(0)` listener: a test running in parallel can be
/// handed that one, answer the probe and pass the check (#3394).
fn closed_port() -> u16 {
    crate::refused_address::refused_address().port()
}

fn exec_exit(exit_code: i32) -> crate::grill::ExecOutput {
    crate::grill::ExecOutput {
        output: String::new(),
        exit_code,
        start_failure: None,
    }
}

/// #1315: a sidecar whose health check never passes within its
/// `startup_timeout` fails its instance's launch, and the app behind it
/// never starts; the sidecar goes with its instance.
#[tokio::test]
async fn a_checked_sidecar_that_never_passes_fails_its_instance_before_the_app_starts() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = web_with_a_checked_sidecar(&format!(
        "protocol = \"tcp\"\nport = {}\ninterval = 1\nstartup_timeout = 1",
        closed_port()
    ));

    let events = drain_deploy(&mut agent, config).await;

    let message = events
        .iter()
        .find_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("the failing sidecar produced no Error event");
    assert!(message.contains("health check"), "{message}");
    let calls = grill.calls();
    assert!(
        !operations(&calls, &id(WEB)).contains(&"start".to_string()),
        "the app started behind a sidecar that never passed: {calls:?}"
    );
    let proxy = id(PROXY);
    assert!(position(&calls, "start", &proxy) < position(&calls, "kill", &proxy));
}

/// #1315: a sidecar that passes its check lets its app start; until it
/// passed, the app's start waited.
#[tokio::test]
async fn a_checked_sidecar_that_passes_lets_its_app_start() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = web_with_a_checked_sidecar(&format!(
        "protocol = \"tcp\"\nport = {}\nthreshold_healthy = 2",
        crate::grill::mock::listening_port()
    ));

    expect_complete(&drain_deploy(&mut agent, config).await);

    let calls = grill.calls();
    assert!(position(&calls, "start", &id(PROXY)) < position(&calls, "start", &id(WEB)));
    assert_eq!(
        sidecar_statuses(&agent, WEB),
        vec![(PROXY.to_string(), SidecarState::Running, 0)]
    );
}

/// #1315: once its app runs, a sidecar failing its check is `not-ready`,
/// and once it has been for `restart_after` it's killed and restarts on
/// its own, its app untouched; its check starts over ready.
#[tokio::test]
async fn a_sidecar_failing_its_check_for_restart_after_restarts_alone() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = web_with_a_checked_sidecar(
        "protocol = \"exec\"\ncommand = [\"/bin/ready\"]\ninterval = 5\n\
         threshold_unhealthy = 1\nrestart_after = 30",
    );
    // The startup wait's probe passes.
    grill.push_exec_result(exec_exit(0));
    expect_complete(&drain_deploy(&mut agent, config).await);
    let (web, proxy) = (id(WEB), id(PROXY));
    let from = grill.calls().len();

    // Not yet due: nothing probes it.
    agent.probe_due_sidecars_to_completion().await;
    assert!(!operations(&grill.calls()[from..], &proxy).contains(&"exec".to_string()));

    grill.push_exec_result(exec_exit(1));
    agent
        .sidecars
        .age_health(&proxy, std::time::Duration::from_secs(5));
    agent.probe_due_sidecars_to_completion().await;
    assert_eq!(
        sidecar_statuses(&agent, WEB),
        vec![(PROXY.to_string(), SidecarState::NotReady, 0)]
    );
    assert!(!operations(&grill.calls()[from..], &proxy).contains(&"kill".to_string()));

    // Still failing after restart_after: stopped with its own signal, so
    // it can flush, and down for its backoff. The mock exits on the signal,
    // so nothing has to be killed.
    grill.push_exec_result(exec_exit(1));
    agent
        .sidecars
        .age_health(&proxy, std::time::Duration::from_secs(30));
    agent.probe_due_sidecars_to_completion().await;
    let stopped = operations(&grill.calls()[from..], &proxy);
    assert!(stopped.contains(&"stop".to_string()), "{stopped:?}");
    assert!(!stopped.contains(&"kill".to_string()), "{stopped:?}");
    assert_eq!(sidecar_statuses(&agent, WEB)[0].1, SidecarState::Backoff);

    // It comes back alone, passing its startup wait again.
    grill.push_exec_result(exec_exit(0));
    agent.relaunch_due_sidecars_to_completion().await;
    assert_eq!(
        sidecar_statuses(&agent, WEB),
        vec![(PROXY.to_string(), SidecarState::Running, 1)]
    );
    let calls = grill.calls()[from..].to_vec();
    for op in ["stop", "kill", "create", "start"] {
        assert!(
            !operations(&calls, &web).contains(&op.to_string()),
            "the app was touched ({op}): {calls:?}"
        );
    }
}

/// #3089 (review, round 4): a deploy's wait for a checked sidecar ends at
/// the deploy's own `health_timeout`, not the sidecar's 300 s startup
/// window, so a fast rollback stays fast.
#[tokio::test]
async fn a_deploys_health_timeout_caps_its_wait_for_a_sidecar() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = Config::parse(&listening(&format!(
        r#"
        [app.web]
        image = "myapp:v1"
        port = 8080

        [app.web.deploy]
        health_timeout = "1s"

        [[app.web.sidecar]]
        name = "proxy"
        image = "envoy:1.31"

        [app.web.sidecar.health]
        protocol = "tcp"
        port = {}
        interval = 1
        "#,
        closed_port()
    )))
    .unwrap();

    let started = std::time::Instant::now();
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        drain_deploy(&mut agent, config),
    )
    .await
    .expect("the deploy waited out the sidecar's startup window");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ApplyEvent::Error { .. })),
        "a sidecar that never passed let the deploy succeed"
    );
    assert!(!operations(&grill.calls(), &id(WEB)).contains(&"start".to_string()));
}

/// #3089 (review, round 4): an app that crashes while its sidecar's health
/// restart is still stopping the sidecar waits for that stop to end before
/// its own restart starts the sidecar again: the stop can't reach the new
/// one.
#[tokio::test]
async fn a_whole_restart_waits_for_a_sidecars_health_stop_in_flight() {
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    let config = web_with_a_checked_sidecar(
        "protocol = \"exec\"\ncommand = [\"/bin/ready\"]\ninterval = 5\n\
         threshold_unhealthy = 1\nrestart_after = 30",
    );
    grill.push_exec_result(exec_exit(0));
    expect_complete(&drain_deploy(&mut agent, config).await);
    let (web, proxy) = (id(WEB), id(PROXY));
    grill.push_exec_result(exec_exit(1));
    agent
        .sidecars
        .age_health(&proxy, std::time::Duration::from_secs(5));
    agent.probe_due_sidecars_to_completion().await;

    // The probe that asks for the restart lands; its stop is slow.
    grill.set_call_delay(
        crate::grill::mock::MockCall::Stop,
        Some(std::time::Duration::from_millis(1500)),
    );
    grill.push_exec_result(exec_exit(1));
    agent
        .sidecars
        .age_health(&proxy, std::time::Duration::from_secs(30));
    agent.probe_due_sidecars();
    let probed = agent.follow_ups.join_next_with_id().await.unwrap();
    agent.apply_follow_up(probed).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(agent.sidecars.relaunching(&web), "no stop in flight");

    // The app crashes meanwhile: its restart waits.
    let from = grill.calls().len();
    grill.set_state(&web, ContainerState::Stopped);
    agent.check_apps().await;
    agent.drive_pending_restarts_to_completion().await;
    assert!(
        !operations(&grill.calls()[from..], &proxy).contains(&"create".to_string()),
        "the sidecar was started again under a stop in flight"
    );

    // Once the stop has ended, the restart goes ahead.
    grill.set_call_delay(crate::grill::mock::MockCall::Stop, None);
    while let Some(done) = agent.follow_ups.join_next_with_id().await {
        agent.apply_follow_up(done).await;
    }
    assert!(!agent.sidecars.relaunching(&web));
    grill.push_exec_result(exec_exit(0));
    agent.drive_pending_restarts_to_completion().await;
    let calls = grill.calls()[from..].to_vec();
    assert!(
        operations(&calls, &proxy).contains(&"create".to_string()),
        "{calls:?}"
    );
    assert!(position(&calls, "create", &proxy) < position(&calls, "start", &web));
}
