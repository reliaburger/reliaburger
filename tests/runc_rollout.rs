//! A rollout on real runc containers (#3451), where a new one starts while
//! the old ones still run. Gated: run with `make test-linux`.
#![cfg(target_os = "linux")]

#[path = "support/runc_residue.rs"]
mod runc_residue;

use std::path::Path;

use reliaburger::bun::agent::{AgentCommand, ApplyEvent, BunAgent, InstanceStatus};
use reliaburger::grill::runc::RuncGrill;
use reliaburger::grill::{Grill, ImageStore, InstanceId};
use reliaburger::onion::service_map::ServiceMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

fn runtime(root: &Path) -> RuncGrill {
    RuncGrill::new(
        root.join("bundles"),
        ImageStore::new(root.join("images")),
        false,
        root.join("state"),
        env!("CARGO_BIN_EXE_bun").into(),
    )
    .unwrap()
}

/// The namespace [`runc_residue::RuncRoot`] claims the cgroups of.
fn namespace(root: &Path) -> String {
    let suffix = root.file_name().unwrap().to_str().unwrap();
    format!("cap-{}", suffix.trim_start_matches('.').to_lowercase())
}

fn install_fixture(root: &Path, id: &InstanceId) {
    let rootfs = root.join("bundles").join(&id.0).join("rootfs");
    std::fs::create_dir_all(rootfs.join("bin")).unwrap();
    std::fs::copy("/usr/bin/busybox", rootfs.join("bin/busybox")).unwrap();
    std::fs::write(rootfs.join("index.html"), &id.0).unwrap();
}

/// A running agent on rootful runc, with a fixture for every container the
/// tests' rollouts start.
struct Node {
    namespace: String,
    grill: RuncGrill,
    commands: mpsc::Sender<AgentCommand>,
    map: watch::Receiver<ServiceMap>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    // Cleans up what a failed test left running. Last, so the agent's ends
    // of everything above have gone first.
    root: runc_residue::RuncRoot,
}

impl Node {
    fn start() -> Self {
        let root = runc_residue::RuncRoot::new();
        let namespace = namespace(root.path());
        let grill = runtime(root.path());
        let (tx, commands) = mpsc::channel(64);
        let shutdown = CancellationToken::new();
        let mut agent = BunAgent::new(
            grill.clone(),
            reliaburger::grill::port::PortAllocator::new(43100, 43200),
            commands,
            shutdown.clone(),
        );
        agent.set_volumes_dir(root.path().join("volumes"));
        agent.set_records_dir(root.path().join("records"));
        let map = agent.service_map_watch();
        let node = Self {
            namespace,
            grill,
            commands: tx,
            map,
            shutdown,
            task: tokio::spawn(async move { agent.run().await }),
            root,
        };
        for generation in ["", "g1-", "g2-"] {
            for ordinal in 0..2 {
                install_fixture(node.root.path(), &node.id(generation, ordinal));
            }
        }
        node
    }

    fn id(&self, generation: &str, ordinal: u32) -> InstanceId {
        InstanceId(format!("{}__web-{generation}{ordinal}", self.namespace))
    }

    /// Deploy `web` running the shell script `command`, with `app` and
    /// `deploy` added to its config. Returns the deploy's errors.
    async fn deploy(&self, command: &str, app: &str, deploy: &str) -> Vec<String> {
        let config = reliaburger::config::Config::parse(&format!(
            "[app.web]\nnamespace = '{}'\nimage = '/empty-fixture'\n{app}\n\
             command = ['/bin/busybox', 'sh', '-c', '{command}']\n\
             [app.web.deploy]\ndrain_timeout = '4s'\nhealth_timeout = '20s'\n{deploy}\n",
            self.namespace
        ))
        .unwrap();
        let (events, mut results) = mpsc::channel(64);
        self.commands
            .send(AgentCommand::Deploy { config, events })
            .await
            .unwrap();
        let mut errors = Vec::new();
        while let Some(event) = results.recv().await {
            if let ApplyEvent::Error { message, .. } = event {
                errors.push(message);
            }
        }
        errors
    }

    /// The instances `web` has, in order.
    async fn instances(&self) -> Vec<String> {
        let (response, statuses) = oneshot::channel();
        self.commands
            .send(AgentCommand::Status { response })
            .await
            .unwrap();
        let statuses: Vec<InstanceStatus> = statuses.await.unwrap();
        let mut ids: Vec<String> = statuses.into_iter().map(|one| one.id).collect();
        ids.sort_unstable();
        ids
    }

    async fn stop(self) {
        let (response, stopped) = oneshot::channel();
        self.commands
            .send(AgentCommand::Stop {
                app_name: "web".into(),
                namespace: self.namespace.clone(),
                response,
            })
            .await
            .unwrap();
        let stopped = stopped.await.unwrap();
        self.shutdown.cancel();
        self.task.await.unwrap();
        stopped.unwrap();
    }
}

/// The deploy failed because `id` exited, and it was rolled back.
fn assert_rolled_back(errors: &[String], id: &InstanceId) {
    let exited = format!("{id} exited with code 7 after it was ready");
    assert!(
        errors.first().is_some_and(|why| why.contains(&exited)),
        "{errors:?}"
    );
    assert!(errors.last().unwrap().contains("rolled back"), "{errors:?}");
}

/// The instances `web` is routed to.
fn routed(map: &ServiceMap) -> Vec<&str> {
    map.resolve_by_name("web").map_or(Vec::new(), |entry| {
        let backends = entry.backends.iter();
        backends.map(|one| one.instance_id.as_str()).collect()
    })
}

/// Version 2's first container exits while the first old one stops. The
/// second old one is never stopped, and the first comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn runc_a_replacement_that_exits_after_its_gate_rolls_back() {
    let node = Node::start();
    // A shell that ignores its stop signal, so stopping it takes the grace.
    let steady = "trap : TERM; while :; do /bin/busybox sleep 1; done";
    let first = node.deploy(steady, "replicas = 2", "").await;
    assert_eq!(first, Vec::<String>::new());
    let kept = node.grill.pid(&node.id("", 1)).await.unwrap();
    assert!(kept.is_some());

    let errors = node
        .deploy("/bin/busybox sleep 2; exit 7", "replicas = 2", "")
        .await;

    assert_rolled_back(&errors, &node.id("g1-", 0));
    let still = node.grill.pid(&node.id("", 1)).await.unwrap();
    assert_eq!(still, kept, "the second old container was replaced");
    assert_eq!(
        node.instances().await,
        [node.id("", 1).0, node.id("g2-", 0).0]
    );
    node.stop().await;
}

/// Green exits as soon as it's the only one routed to, while blue stops.
/// The deploy fails, and the old version answers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn runc_blue_green_rolls_back_when_green_exits_just_after_the_switch() {
    let node = Node::start();
    let serve = "/bin/busybox httpd -p 8080 -h /";
    let steady = format!("trap : TERM; {serve}; while :; do /bin/busybox sleep 1; done");
    let first = node.deploy(&steady, "port = 8080", "").await;
    assert_eq!(first, Vec::<String>::new());

    let green = node.id("g1-", 0);
    let exit_now = node.root.path().join("bundles").join(&green.0);
    let (mut map, only) = (node.map.clone(), green.0.clone());
    let switched = tokio::spawn(async move {
        map.wait_for(|map| routed(map) == [only.as_str()])
            .await
            .unwrap();
        std::fs::write(exit_now.join("rootfs/exit-now"), "").unwrap();
    });
    let dies = format!("{serve}; until [ -f /exit-now ]; do /bin/busybox sleep 0.1; done; exit 7");
    let errors = node
        .deploy(&dies, "port = 8080", "strategy = \"blue-green\"")
        .await;

    assert_rolled_back(&errors, &green);
    switched.await.unwrap();
    let back = node.id("g2-", 0);
    assert_eq!(node.instances().await, [back.0.as_str()]);
    assert_eq!(routed(&node.map.borrow()), [back.0.as_str()]);
    let address = node.grill.container_ip(&back).await.unwrap();
    let mut stream = tokio::net::TcpStream::connect((address, 8080))
        .await
        .unwrap();
    stream.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(answer.ends_with(&back.0), "{answer}");
    node.stop().await;
}
