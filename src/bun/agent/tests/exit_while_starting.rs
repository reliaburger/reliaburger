//! A process that exits before it's ready isn't a slow starter (#3444): a
//! first deploy restarts it, a rollout gives up on it at once, and both say
//! that it exited and with which code.

use super::commands::ApplyEvent;
use super::*;
use crate::bun::events::EventStore;
use std::time::Duration;

/// Longer than any of these processes live, and far longer than it takes to
/// see one gone.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(12);

/// What an app is checked with. `Implicit` is the TCP check an app with a
/// `port` and no `[health]` gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Implicit,
    Http,
    Tcp,
    Exec,
}

/// When and how the process exits, and how many replicas there are.
#[derive(Debug, Clone, Copy)]
struct Case {
    check: Check,
    /// Seconds it lives: 0.2 is over before a second probe, 1.5 is in the
    /// middle of starting.
    lives: &'static str,
    code: i32,
    replicas: u32,
}

/// Every check, an exit before and after the first probes, and a clean exit
/// as well as a failed one. A host app with a `port` runs one replica per
/// node, so the implicit check has no case with two.
fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for (check, replicas) in [
        (Check::Implicit, 1),
        (Check::Http, 1),
        (Check::Http, 2),
        (Check::Tcp, 1),
        (Check::Tcp, 2),
        (Check::Exec, 1),
        (Check::Exec, 2),
    ] {
        for lives in ["0.2", "1.5"] {
            for code in [0, 7] {
                cases.push(Case {
                    check,
                    lives,
                    code,
                    replicas,
                });
            }
        }
    }
    cases
}

/// A port nothing accepts on, held for as long as the socket lives so no
/// other test can take it.
fn refused_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

/// The version that exits, as `case` says.
fn exiting(case: Case, port: u16) -> Config {
    let Case {
        check,
        lives,
        code,
        replicas,
    } = case;
    let (app_port, health) = match check {
        Check::Implicit => (format!("port = {port}"), String::new()),
        Check::Http => (
            String::new(),
            format!("[app.web.health]\nport = {port}\npath = '/healthz'\ninterval = 1"),
        ),
        Check::Tcp => (
            String::new(),
            format!("[app.web.health]\nprotocol = 'tcp'\nport = {port}\ninterval = 1"),
        ),
        Check::Exec => (
            String::new(),
            "[app.web.health]\nprotocol = 'exec'\ncommand = ['/bin/sh', '-c', 'exit 1']\n\
             interval = 1"
                .to_string(),
        ),
    };
    Config::parse(&format!(
        "[app.web]\nscript = 'sleep {lives}; exit {code}'\nreplicas = {replicas}\n{app_port}\n\
         {health}\n[app.web.deploy]\nhealth_timeout = '{}s'\n",
        HEALTH_TIMEOUT.as_secs()
    ))
    .unwrap()
}

/// A running agent on real host processes.
struct ProcessNode {
    tx: mpsc::Sender<AgentCommand>,
    events: Arc<tokio::sync::RwLock<EventStore>>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl ProcessNode {
    fn start() -> Self {
        let (tx, rx) = mpsc::channel(32);
        let shutdown = CancellationToken::new();
        let grill = crate::grill::process::ProcessGrill::new();
        let ports = PortAllocator::new(30000, 31000);
        let mut agent = BunAgent::new(grill, ports, rx, shutdown.clone());
        let volumes = tempfile::tempdir().unwrap();
        agent.set_volumes_dir(volumes.path().to_path_buf());
        allow_host_workloads(&mut agent, &[]);
        let events = Arc::new(tokio::sync::RwLock::new(EventStore::new()));
        agent.set_event_store(Arc::clone(&events));
        let task = tokio::spawn(async move {
            agent.run().await;
            drop(volumes);
        });
        Self {
            tx,
            events,
            shutdown,
            task,
        }
    }

    async fn status(&self) -> Vec<InstanceStatus> {
        let (response, statuses) = oneshot::channel();
        self.tx
            .send(AgentCommand::Status { response })
            .await
            .unwrap();
        statuses.await.unwrap()
    }

    async fn stop(self) {
        let (response, stopped) = oneshot::channel();
        self.tx
            .send(AgentCommand::Stop {
                app_name: "web".into(),
                namespace: "default".into(),
                response,
            })
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(20), stopped).await;
        self.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

fn errors(events: &[ApplyEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            ApplyEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// What `case` got wrong as a replacement for a version that serves, or
/// `None`.
async fn replace_a_serving_version(case: Case) -> Option<String> {
    let (_held, port) = refused_port();
    let node = ProcessNode::start();
    let replicas = case.replicas;
    let serving = Config::parse(&format!(
        "[app.web]\nscript = 'exec sleep 600'\nreplicas = {replicas}\n"
    ))
    .unwrap();
    expect_complete(&send_deploy(&node.tx, serving).await);
    await_ready(&node.tx).await;

    let started = std::time::Instant::now();
    let events = send_deploy(&node.tx, exiting(case, port)).await;
    let took = started.elapsed();
    let errors = errors(&events);
    let left = node.status().await;
    node.stop().await;

    eprintln!("{case:?}: {took:?} {errors:?}");
    let exited = format!("exited with code {}", case.code);
    let wrong = if took > HEALTH_TIMEOUT / 2 {
        "took as long as a slow starter may"
    } else if !errors.first().is_some_and(|why| why.contains(&exited)) {
        "its first error doesn't say that it exited"
    } else if !errors.last().is_some_and(|why| why.contains("rolled back")) {
        "it didn't roll back"
    } else if left.iter().filter(|one| one.is_ready()).count() != replicas as usize {
        "the version that served isn't back"
    } else {
        return None;
    };
    Some(format!("{case:?}: {wrong}: {took:?} {errors:?} {left:?}"))
}

/// A replacement whose process exits can't become ready: nothing restarts
/// it until its rollout is over. So the rollout rolls back as soon as it has
/// gone, whatever checks it and whatever it exited with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replacement_that_exits_rolls_back_at_once_and_says_so() {
    let wrong: Vec<String> =
        futures_util::future::join_all(cases().into_iter().map(replace_a_serving_version))
            .await
            .into_iter()
            .flatten()
            .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What `case` got wrong as a first deploy, or `None`.
async fn deploy_for_the_first_time(case: Case) -> Option<String> {
    let (_held, port) = refused_port();
    let node = ProcessNode::start();
    let started = std::time::Instant::now();
    let deployed = errors(&send_deploy(&node.tx, exiting(case, port)).await);
    let exited = format!("exited with code {}", case.code);

    // Two restarts of every replica, and a status that says why.
    let mut said = false;
    let mut restarted = false;
    let mut last = Vec::new();
    while started.elapsed() < HEALTH_TIMEOUT && !(said && restarted) {
        last = node.status().await;
        said |= last.iter().any(|one| {
            one.reason
                .as_deref()
                .is_some_and(|why| why.contains(&exited))
        });
        restarted =
            last.len() == case.replicas as usize && last.iter().all(|one| one.restart_count >= 2);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let took = started.elapsed();
    let restarts: Vec<String> = node
        .events
        .read()
        .await
        .recent(100, None, None)
        .into_iter()
        .filter(|event| event.kind == crate::bun::events::EventKind::Restart)
        .map(|event| event.message)
        .collect();
    node.stop().await;

    eprintln!("{case:?}: {took:?} {deployed:?} {restarts:?}");
    let wrong = if !deployed.is_empty() {
        "the deploy failed"
    } else if !restarted {
        "it wasn't restarted"
    } else if !said {
        "its status never says that it exited"
    } else if !restarts.iter().all(|message| message.contains(&exited)) {
        "its restart events don't say that it exited"
    } else {
        return None;
    };
    Some(format!(
        "{case:?}: {wrong}: {took:?} {deployed:?} {last:?} {restarts:?}"
    ))
}

/// A first deploy has nothing to go back to, so a process that exits while
/// it's starting restarts with the usual backoff, and each restart says what
/// it exited with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_deploy_that_exits_restarts_and_says_so() {
    let wrong: Vec<String> =
        futures_util::future::join_all(cases().into_iter().map(deploy_for_the_first_time))
            .await
            .into_iter()
            .flatten()
            .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An app its operator stopped isn't waiting to restart, so an earlier exit
/// isn't why it's down.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_app_stopped_by_its_operator_no_longer_says_that_it_exited() {
    let (_held, port) = refused_port();
    let node = ProcessNode::start();
    send_deploy(&node.tx, exiting(cases()[0], port)).await;
    let says_so = |statuses: &[InstanceStatus]| statuses.iter().any(|one| one.reason.is_some());
    let deadline = std::time::Instant::now() + HEALTH_TIMEOUT;
    while !says_so(&node.status().await) {
        assert!(std::time::Instant::now() < deadline, "it never said so");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let (response, stopped) = oneshot::channel();
    node.tx
        .send(AgentCommand::Stop {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    stopped.await.unwrap().unwrap();

    let left = node.status().await;
    node.stop().await;
    assert!(!says_so(&left), "{left:?}");
}

/// A process gone before the node could record its pid: its first deploy or
/// its rollout fails at the record, and that says the exit code too.
#[tokio::test]
async fn a_process_gone_before_it_is_recorded_says_its_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(root.path().join("records"));
    let version =
        |version: u32| Config::parse(&format!("[app.web]\nimage = 'web:v{version}'\n")).unwrap();
    let old = InstanceId("default__web-0".to_string());
    grill.set_state(&old, ContainerState::Stopped);
    grill.set_exit_code(&old, Some(7));
    grill.set_fail_pid(true);

    let first = errors(&drain_deploy(&mut agent, version(1)).await);

    assert!(
        first[0].contains("it exited with code 7 as it started"),
        "{first:?}"
    );
    let instance = agent.supervisor.get_instance(&old).unwrap();
    assert_eq!(
        instance.exit_to_report().map(|exit| exit.to_string()),
        Some("exited with code 7".to_string()),
        "its status says so until the deploy is tried again"
    );

    // One that serves, then a replacement that's gone as it starts.
    let (mut agent, _tx, _shutdown, grill) = test_agent_with_grill();
    agent.set_records_dir(root.path().join("other-records"));
    grill.set_pid(std::process::id());
    expect_complete(&drain_deploy(&mut agent, version(1)).await);
    let canary = crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
    grill.set_state(&canary, ContainerState::Stopped);
    grill.set_exit_code(&canary, Some(7));
    grill.set_fail_pid(true);

    let replaced = errors(&drain_deploy(&mut agent, version(2)).await);

    assert!(
        replaced[0].contains("it exited with code 7 as it started"),
        "{replaced:?}"
    );
    assert!(replaced[1].contains("rolled back"), "{replaced:?}");
}

/// A slow starter is alive with its port closed, and it still gets its whole
/// window: this one opens its port after two seconds and deploys.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_starter_that_is_alive_still_deploys() {
    let (socket, port) = refused_port();
    let node = ProcessNode::start();
    let serving = Config::parse("[app.web]\nscript = 'exec sleep 600'\n").unwrap();
    expect_complete(&send_deploy(&node.tx, serving).await);
    await_ready(&node.tx).await;

    let opens = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let listener = socket.listen(16).unwrap();
        while let Ok(accepted) = listener.accept().await {
            drop(accepted);
        }
    });
    let started = std::time::Instant::now();
    let slow = Config::parse(&format!(
        "[app.web]\nscript = 'exec sleep 601'\nport = {port}\n"
    ))
    .unwrap();
    expect_complete(&send_deploy(&node.tx, slow).await);
    assert!(started.elapsed() >= Duration::from_secs(2));
    node.stop().await;
    opens.abort();
}

/// Containers, where the old version can serve beside its replacement: the
/// replacement goes as soon as its process does, rolling or blue-green, and
/// the old version is never touched. A runtime that can't say the exit code
/// still says that it exited.
#[tokio::test]
async fn a_containers_exit_rolls_back_while_the_old_version_serves() {
    for strategy in ["rolling", "blue-green"] {
        for (code, words) in [
            (Some(137), "default__web-g1-0 exited with code 137 before"),
            (None, "default__web-g1-0 exited before it was ready"),
        ] {
            let (_held, port) = refused_port();
            let (mut agent, tx, shutdown, grill) = test_agent_with_grill();
            let task = tokio::spawn(async move { agent.run().await });
            let serving = "[app.web]\nimage = 'web:v1'\nport = 8080\n";
            expect_complete(&send_deploy(&tx, Config::parse(&listening(serving)).unwrap()).await);
            await_ready(&tx).await;

            let canary =
                crate::grill::InstanceIdentity::canary("default", "web", 1, 0).instance_id();
            grill.set_exit_code(&canary, code);
            // A busy runtime first: no answer isn't an exit.
            grill.set_state_unavailable_times(&canary, 2);
            let dying = grill.clone();
            let exiting = canary.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                dying.set_state(&exiting, ContainerState::Stopped);
            });
            let started = std::time::Instant::now();
            let replacement = Config::parse(&format!(
                "[app.web]\nimage = 'web:v2'\nport = {port}\n\
                 [app.web.deploy]\nstrategy = '{strategy}'\nhealth_timeout = '12s'\n"
            ))
            .unwrap();
            let errors = errors(&send_deploy(&tx, replacement).await);

            let took = started.elapsed();
            assert!(took >= Duration::from_millis(600), "{strategy}: {took:?}");
            assert!(took < HEALTH_TIMEOUT / 2, "{strategy}: {took:?}");
            assert!(errors[0].contains(words), "{strategy}: {errors:?}");
            assert!(errors[1].contains("rolled back"), "{strategy}: {errors:?}");
            let old = InstanceId("default__web-0".to_string());
            assert!(
                !grill
                    .calls()
                    .iter()
                    .any(|(call, id)| (call == "stop" || call == "kill") && *id == old),
                "{strategy}: the old version was touched"
            );
            shutdown.cancel();
            task.await.unwrap();
        }
    }
}
