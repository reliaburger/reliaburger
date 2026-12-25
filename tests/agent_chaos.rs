//! An agent's game day on a real Runc node (#2845).
//!
//! One secure, single-node Bun on runc. A person's admin token makes an
//! agent token with the fault grant; the agent takes a lease on its
//! namespace and, through `relish agent fault`, delays one app's calls to
//! another and kills one replica. The checks are on the host, not in Bun's
//! records: the netem qdisc in the caller's own network namespace, the
//! connect time it adds, the replica rail refusing a kill of every replica,
//! and the killed replica restarting.
//!
//! Needs root and runc, so it runs under `make test-linux` only.
#![cfg(target_os = "linux")]

#[path = "support/bun_process.rs"]
mod bun_process;
#[path = "support/fixture_dir.rs"]
mod fixture_dir;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bun_process::{
    BunProcess, assert_success, reserve_address, reserve_ports, run_relish, run_relish_init,
    spawn_bun_with_runtime_port_retry, wait_for_relish,
};
use reliaburger::relish::client::BunClient;
use reliaburger::testkit::pinned_images::PINNED_TEST_WORKLOAD_IMAGE;

/// The agent's namespace. Cleanup removes everything under it.
const NAMESPACE: &str = "shop-staging";
const APPS: [&str; 2] = ["web", "caller"];
const WEB_PORT: u16 = 8080;

/// Stops Bun and removes what it leaves on the host, including while a
/// failed assertion unwinds: the runc containers, network namespaces, host
/// veths and cgroups. Best-effort: nothing here may panic.
struct Cleanup {
    root: PathBuf,
    bun: Option<BunProcess>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        drop(self.bun.take());
        kill_root_processes(&self.root);
        delete_runc_containers(&self.root.join("data/instances/runc/state"));
        remove_network(&format!("{NAMESPACE}__"));
        let namespace = Path::new("/sys/fs/cgroup/reliaburger").join(NAMESPACE);
        for app in APPS {
            remove_cgroups(&namespace, app);
        }
        let _ = std::fs::remove_dir(&namespace);
        // Last, once nothing runs from the root: a root Bun's identity
        // tmpfs stay mounted beneath it after the process dies, and
        // `remove_dir_all` can't remove a mount point (#3151).
        if let Err(error) = fixture_dir::clear_fixture_dir(&self.root) {
            eprintln!(
                "test cleanup: cannot remove {}: {error}",
                self.root.display()
            );
        }
    }
}

/// SIGKILL every process whose command line names a path under the root:
/// Bun and the detached owners it launched. Nothing outside this test is
/// signalled, whatever it holds open (#800).
fn kill_root_processes(root: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let mut needle = root.as_os_str().as_bytes().to_vec();
    needle.push(b'/');
    let named: Vec<_> = bun_process::root_processes::matching(&[needle])
        .into_iter()
        .filter(|process| process.names_needle)
        .collect();
    bun_process::root_processes::kill_owned(&named);
    std::thread::sleep(Duration::from_millis(500));
}

fn delete_runc_containers(state: &Path) {
    let Ok(listed) = std::process::Command::new("runc")
        .arg("--root")
        .arg(state)
        .args(["list", "--quiet"])
        .output()
    else {
        return;
    };
    for id in String::from_utf8_lossy(&listed.stdout).lines() {
        let _ = std::process::Command::new("runc")
            .arg("--root")
            .arg(state)
            .args(["delete", "--force", id])
            .output();
    }
}

/// Delete the namespaces and host veths of every instance whose id starts
/// with `prefix`.
fn remove_network(prefix: &str) {
    use reliaburger::grill::{InstanceId, netns};
    for entry in std::fs::read_dir("/run/netns")
        .into_iter()
        .flatten()
        .flatten()
    {
        let namespace = entry.file_name().to_string_lossy().into_owned();
        let Some(instance) = namespace.strip_prefix("rb-") else {
            continue;
        };
        if !instance.starts_with(prefix) {
            continue;
        }
        let veth = netns::host_veth_name(&InstanceId(instance.to_owned()));
        let _ = std::process::Command::new("ip")
            .args(["link", "del", &veth])
            .output();
        let _ = std::process::Command::new("ip")
            .args(["netns", "del", &namespace])
            .output();
    }
}

/// Kill and remove, bottom-up, every cgroup under `parent` named after `app`.
fn remove_cgroups(parent: &Path, app: &str) {
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(app) {
            remove_cgroup_tree(&entry.path());
        }
    }
}

fn remove_cgroup_tree(path: &Path) {
    let _ = std::fs::write(path.join("cgroup.kill"), "1");
    for child in std::fs::read_dir(path).into_iter().flatten().flatten() {
        if child.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_cgroup_tree(&child.path());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::remove_dir(path).is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The instance id Bun gives `app`'s replica `index` in the namespace.
fn instance(app: &str, index: u32) -> String {
    reliaburger::grill::InstanceIdentity::new(NAMESPACE, app, index)
        .instance_id()
        .0
}

/// The root qdiscs on an instance's container interface.
fn qdisc(instance: &str) -> String {
    let output = std::process::Command::new("ip")
        .args([
            "netns",
            "exec",
            &format!("rb-{instance}"),
            "tc",
            "qdisc",
            "show",
            "dev",
            "eth0",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// An instance's IPv4 address on its container interface.
fn container_address(instance: &str) -> String {
    let output = std::process::Command::new("ip")
        .args([
            "netns",
            "exec",
            &format!("rb-{instance}"),
            "ip",
            "-4",
            "-o",
            "addr",
            "show",
            "dev",
            "eth0",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .skip_while(|word| *word != "inet")
        .nth(1)
        .and_then(|cidr| cidr.split('/').next())
        .unwrap_or_else(|| panic!("{instance} has no IPv4 address: {text}"))
        .to_string()
}

/// How long a TCP connect from `instance`'s network namespace to
/// `address:WEB_PORT` takes, timed inside the namespace so process start-up
/// isn't in it.
fn connect_time(instance: &str, address: &str) -> Duration {
    let output = std::process::Command::new("ip")
        .args([
            "netns",
            "exec",
            &format!("rb-{instance}"),
            "python3",
            "-c",
            "import socket, sys, time\n\
             started = time.monotonic()\n\
             socket.create_connection((sys.argv[1], int(sys.argv[2])), 5).close()\n\
             print(time.monotonic() - started)",
            address,
            &WEB_PORT.to_string(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "connect from {instance} to {address}:{WEB_PORT} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seconds: f64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap();
    Duration::from_secs_f64(seconds)
}

/// The median of five connect times.
fn median_connect_time(instance: &str, address: &str) -> Duration {
    let mut samples: Vec<Duration> = (0..5).map(|_| connect_time(instance, address)).collect();
    samples.sort();
    samples[2]
}

/// The node's status row for `instance`, once it runs and is ready.
async fn ready_restarts(client: &BunClient, instance: &str) -> Option<u32> {
    client
        .status()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|status| status.id == instance && status.is_ready())
        .map(|status| status.restart_count)
}

fn log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Run a `relish agent` command as the agent and parse its envelope.
fn agent(connection: &[&str], args: &[&str]) -> serde_json::Value {
    let mut all: Vec<&str> = connection.to_vec();
    all.extend(["-o", "json", "agent"]);
    all.extend(args);
    let output = run_relish(&all);
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "relish agent {args:?} printed no envelope ({error})\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// The plan's real check (#2845): an agent token's delay and kill take
/// effect on runc, under the agent rails and Smoker's replica rail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root and runc; run with make test-linux"]
async fn runc_an_agent_tokens_delay_and_kill_take_effect_under_the_rails() {
    assert!(
        nix::unistd::geteuid().is_root(),
        "run this acceptance as root (make test-linux does)"
    );
    let root = tempfile::tempdir().unwrap();
    // Declared after `root`, so it runs before the directory is removed.
    let mut cleanup = Cleanup {
        root: root.path().to_path_buf(),
        bun: None,
    };
    let cluster_dir = root.path().join("cluster");
    assert_success(
        &run_relish_init(&cluster_dir, "agent-chaos", "node-01"),
        "initialise agent chaos fixture",
    );
    let node_path = cluster_dir.join("reliaburger.toml");
    let mut node = reliaburger::config::NodeConfig::from_file(&node_path).unwrap();
    // A delay shapes the caller's own interface with netem; it needs no
    // eBPF, and a durable eBPF owner left behind would stay attached to the
    // host's root cgroup.
    node.ebpf.enabled = false;
    node.dns.enabled = false;
    node.node.name = Some("node-01".into());
    node.network.advertise_address = Some("127.0.0.1".into());
    node.storage.data = root.path().join("data");
    node.storage.images = root.path().join("images");
    node.storage.logs = root.path().join("logs");
    node.storage.metrics = root.path().join("metrics");
    node.storage.volumes = root.path().join("volumes");
    node.images.registry_port = 0;
    node.images.mirrors = reliaburger::testkit::pinned_images::local_test_mirrors().unwrap();
    // A person's faults and, separately, an agent's.
    node.testing = toml::from_str(
        r#"
        safety_class = "development"
        allowed_operations = ["inject_workload_faults", "inject_agent_workload_faults"]
        "#,
    )
    .unwrap();
    let (bun, address) = spawn_bun_with_runtime_port_retry(true, "runc", || {
        let [gossip, raft, reporting] = reserve_ports();
        node.cluster.gossip_port = gossip;
        node.cluster.raft_port = raft;
        node.cluster.reporting_port = reporting;
        std::fs::write(&node_path, toml::to_string_pretty(&node).unwrap()).unwrap();
        (
            node_path.clone(),
            reserve_address(),
            root.path().join("agent-chaos-bun.log"),
        )
    });
    let bun = cleanup.bun.insert(bun);
    let endpoint = format!("https://{address}");
    let ca = cluster_dir.join("identity/root-ca.crt");
    let ca_arg = ca.to_str().unwrap();
    wait_for_relish(
        bun,
        &["--endpoint", &endpoint, "--ca-cert", ca_arg, "status"],
    );
    let admin = run_relish(&[
        "--endpoint",
        &endpoint,
        "--ca-cert",
        ca_arg,
        "token",
        "create",
        "--name",
        "operator",
        "--role",
        "admin",
    ]);
    assert_success(&admin, "create the operator's token");
    let admin = String::from_utf8(admin.stdout).unwrap().trim().to_string();
    let client =
        BunClient::new_with_ca(&endpoint, Some(&admin), &std::fs::read(&ca).unwrap()).unwrap();
    let chaos = run_relish(&[
        "--endpoint",
        &endpoint,
        "--ca-cert",
        ca_arg,
        "--token",
        &admin,
        "token",
        "create",
        "--name",
        "holmes-chaos",
        "--agent",
        "--role",
        "deployer",
        "--namespaces",
        NAMESPACE,
        "--faults",
        "--ttl",
        "1h",
    ]);
    assert_success(&chaos, "create the agent's chaos token");
    let chaos = String::from_utf8(chaos.stdout).unwrap().trim().to_string();
    let as_agent = [
        "--endpoint",
        endpoint.as_str(),
        "--ca-cert",
        ca_arg,
        "--token",
        chaos.as_str(),
    ];

    // `web` answers on its port; `caller` is the app whose calls to it the
    // agent slows down.
    let manifest = reliaburger::config::Config::parse(&format!(
        r#"
        [app.web]
        image = "{PINNED_TEST_WORKLOAD_IMAGE}"
        namespace = "{NAMESPACE}"
        command = ["sh", "-c", "echo ok > /tmp/index.html; exec httpd -f -p {WEB_PORT} -h /tmp"]
        port = {WEB_PORT}
        replicas = 2

        [app.web.health]
        path = "/index.html"
        interval = 1

        [app.caller]
        image = "{PINNED_TEST_WORKLOAD_IMAGE}"
        namespace = "{NAMESPACE}"
        command = ["sh", "-c", "while :; do sleep 5; done"]
        replicas = 1
        "#
    ))
    .unwrap();
    let applied = tokio::time::timeout(Duration::from_secs(300), client.apply(&manifest)).await;
    assert!(
        matches!(applied, Ok(Ok(_))),
        "apply failed: {applied:?}\n{}",
        log(&bun.log_path)
    );
    let web = [instance("web", 0), instance("web", 1)];
    let caller = instance("caller", 0);
    let started = Instant::now() + Duration::from_secs(240);
    loop {
        let mut ready = true;
        for id in web.iter().chain([&caller]) {
            ready &= ready_restarts(&client, id).await.is_some();
        }
        if ready {
            break;
        }
        bun.assert_running();
        assert!(
            Instant::now() < started,
            "the apps never became ready; status: {:?}\n{}",
            client.status().await,
            log(&bun.log_path)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Without a lease, the cluster refuses the agent.
    let refused = agent(
        &as_agent,
        &[
            "fault",
            "inject",
            "delay",
            "web",
            "--namespace",
            NAMESPACE,
            "--value",
            "300ms",
            "--from",
            "caller",
            "--reason",
            "game day without a lease",
        ],
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(
        refused.to_string().contains("lease"),
        "the refusal should name the lease: {refused}"
    );

    let lease = agent(
        &as_agent,
        &[
            "lease",
            "take",
            "namespace",
            NAMESPACE,
            "--purpose",
            "game day",
            "--ttl",
            "15m",
        ],
    );
    assert_eq!(lease["ok"], true, "{lease}");

    // The delay: 300 ms on caller's connections to web, in caller's own
    // network namespace.
    let target = container_address(&web[0]);
    let before = median_connect_time(&caller, &target);
    let delay = agent(
        &as_agent,
        &[
            "fault",
            "inject",
            "delay",
            "web",
            "--namespace",
            NAMESPACE,
            "--value",
            "300ms",
            "--from",
            "caller",
            "--duration",
            "5m",
            "--reason",
            "does caller cope with a slow web?",
        ],
    );
    assert_eq!(
        delay["ok"],
        true,
        "delay refused: {delay}\n{}",
        log(&bun.log_path)
    );
    assert_eq!(delay["data"]["fault"]["injected_by"], "holmes-chaos");
    let shaped = qdisc(&caller);
    assert!(
        shaped.contains("netem") && shaped.contains("fa01:"),
        "caller's interface carries no delay: {shaped}"
    );
    let during = median_connect_time(&caller, &target);
    eprintln!("connect to web: {before:?} before the delay, {during:?} during it");
    assert!(
        during >= Duration::from_millis(290),
        "a 300ms delay only made the connect take {during:?} (it took {before:?} before)"
    );
    // Only the caller is shaped: web's own interfaces are untouched.
    for id in &web {
        assert!(!qdisc(id).contains("fa01:"), "{id} was shaped too");
    }

    // The replica rail: a kill of both web replicas is refused, whoever asks.
    let both = agent(
        &as_agent,
        &[
            "fault",
            "inject",
            "kill",
            "web",
            "--namespace",
            NAMESPACE,
            "--count",
            "2",
            "--reason",
            "take every web replica",
        ],
    );
    assert_eq!(both["ok"], false, "a kill of every replica passed: {both}");
    for id in &web {
        assert!(
            ready_restarts(&client, id).await.is_some(),
            "{id} stopped after a refused kill"
        );
    }

    // One replica is fine: it dies and Bun restarts it.
    let restarts_before = ready_restarts(&client, &web[1]).await.unwrap();
    let kill = agent(
        &as_agent,
        &[
            "fault",
            "inject",
            "kill",
            "web",
            "--namespace",
            NAMESPACE,
            "--instance",
            &web[1],
            "--reason",
            "does web survive losing a replica?",
        ],
    );
    assert_eq!(
        kill["ok"],
        true,
        "kill refused: {kill}\n{}",
        log(&bun.log_path)
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if ready_restarts(&client, &web[1])
            .await
            .is_some_and(|restarts| restarts > restarts_before)
        {
            break;
        }
        bun.assert_running();
        assert!(
            Instant::now() < deadline,
            "{} never restarted after the agent's kill; status: {:?}\n{}",
            web[1],
            client.status().await,
            log(&bun.log_path)
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // The agent leaves nothing behind.
    let cleared = agent(&as_agent, &["fault", "clear", "--namespace", NAMESPACE]);
    assert_eq!(cleared["ok"], true, "{cleared}");
    let unshaped = qdisc(&caller);
    assert!(
        !unshaped.contains("fa01:"),
        "caller kept its delay: {unshaped}"
    );
    let after = median_connect_time(&caller, &target);
    assert!(
        after < Duration::from_millis(200),
        "the delay outlived its clear: {after:?}"
    );
    let left = client.list_faults().await.unwrap();
    assert!(left.is_empty(), "faults left behind: {left:?}");

    for app in APPS {
        let _ = tokio::time::timeout(Duration::from_secs(30), client.delete(app, NAMESPACE)).await;
    }
}
