//! A once-a-minute cron job on a one-node runc cluster (#3025).
//!
//! A tester ran one secure `bun --cluster --runtime runc` with a
//! `* * * * *` BusyBox job, and every run ended "unknown" before its
//! container started, with no reason anywhere. This test is that setup: one
//! node from `relish init`, mTLS, the pinned BusyBox image, the minute
//! schedule. A run must succeed. If one ends "unknown" instead, the failure
//! prints the run's status, whose refusal now carries the attempt's reason,
//! and Bun's log.
//!
//! Needs root and runc, so it runs under `make test-linux` only.
#![cfg(target_os = "linux")]

#[path = "support/bun_process.rs"]
mod bun_process;
// `bun_process` includes `root_processes.rs` itself (#3017).
use bun_process::root_processes;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bun_process::{
    BunProcess, assert_success, reserve_address, reserve_ports, run_relish, run_relish_init,
    spawn_bun_with_runtime_port_retry, wait_for_relish,
};
use reliaburger::relish::client::BunClient;
use reliaburger::testkit::pinned_images::PINNED_TEST_WORKLOAD_IMAGE;

/// The job's namespace. Its runc containers, networks and cgroups are named
/// after it, so cleanup touches nothing another test owns.
const NAMESPACE: &str = "cron-repro";
/// The job.
const JOB: &str = "tick";

/// Stops Bun and removes what it leaves on the host, including while a failed
/// assertion unwinds. Best-effort: nothing here may panic.
struct Cleanup {
    root: PathBuf,
    bun: Option<BunProcess>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        drop(self.bun.take());
        kill_root_processes(&self.root);
        delete_runc_containers(&self.root.join("data"));
        remove_network(&format!("{NAMESPACE}__"));
        remove_cgroup_tree(&Path::new("/sys/fs/cgroup/reliaburger").join(NAMESPACE));
    }
}

/// SIGKILL every process whose command line names a path under the root:
/// Bun and the detached owners it launched (#800).
fn kill_root_processes(root: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let mut needle = root.as_os_str().as_bytes().to_vec();
    needle.push(b'/');
    let named: Vec<_> = root_processes::matching(&[needle])
        .into_iter()
        .filter(|process| process.names_needle)
        .collect();
    root_processes::kill_owned(&named);
    std::thread::sleep(Duration::from_millis(500));
}

/// Delete every runc container under each `state` directory in `data`: the
/// apps' runtime and the jobs' executors keep their own.
fn delete_runc_containers(data: &Path) {
    let mut pending = vec![(data.to_path_buf(), 0)];
    while let Some((directory, depth)) = pending.pop() {
        for entry in std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let path = entry.path();
            if entry.file_name() == "state" {
                delete_runc_root(&path);
            } else if depth < 6 {
                pending.push((path, depth + 1));
            }
        }
    }
}

fn delete_runc_root(state: &Path) {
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

/// Kill and remove a cgroup and everything under it, bottom-up.
fn remove_cgroup_tree(path: &Path) {
    let _ = std::fs::write(path.join("cgroup.kill"), "1");
    for child in std::fs::read_dir(path).into_iter().flatten().flatten() {
        if child.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_cgroup_tree(&child.path());
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while path.exists() && std::fs::remove_dir(path).is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// The job's runs, as `relish jobs` lists them, without its schedule's row.
async fn runs(client: &BunClient) -> Vec<serde_json::Value> {
    client
        .job_summaries(false)
        .await
        .ok()
        .and_then(|rows| rows["batches"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row["name"] == JOB && row["kind"] != "schedule")
        .collect()
}

/// The schedule fires at the top of the next minute, so the first run starts
/// within 60 s of the apply; a cold BusyBox start and the run's report add a
/// few seconds more. Two minutes covers both, and a second run as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root and runc; run with make test-linux"]
async fn runc_a_one_node_clusters_minute_cron_job_succeeds() {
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
        &run_relish_init(&cluster_dir, "cron-repro", "node-01"),
        "initialise the one-node cluster",
    );
    let node_path = cluster_dir.join("reliaburger.toml");
    let mut node = reliaburger::config::NodeConfig::from_file(&node_path).unwrap();
    // The report saw the same with and without eBPF; a durable eBPF owner
    // this fixture left behind would stay attached to the host's root
    // cgroup.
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
    let (bun, address) = spawn_bun_with_runtime_port_retry(true, "runc", || {
        let [gossip, raft, reporting] = reserve_ports();
        node.cluster.gossip_port = gossip;
        node.cluster.raft_port = raft;
        node.cluster.reporting_port = reporting;
        std::fs::write(&node_path, toml::to_string_pretty(&node).unwrap()).unwrap();
        (
            node_path.clone(),
            reserve_address(),
            root.path().join("cron-repro-bun.log"),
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
    let token = run_relish(&[
        "--endpoint",
        &endpoint,
        "--ca-cert",
        ca_arg,
        "token",
        "create",
        "--name",
        "cron-repro-admin",
        "--role",
        "admin",
    ]);
    assert_success(&token, "create the administrator's token");
    let token = String::from_utf8(token.stdout).unwrap().trim().to_string();
    let client =
        BunClient::new_with_ca(&endpoint, Some(&token), &std::fs::read(&ca).unwrap()).unwrap();

    let manifest = reliaburger::config::Config::parse(&format!(
        r#"
        [job.{JOB}]
        image = "{PINNED_TEST_WORKLOAD_IMAGE}"
        namespace = "{NAMESPACE}"
        command = ["sh", "-c", "echo tick; date"]
        schedule = "* * * * *"
        "#
    ))
    .unwrap();
    let applied = tokio::time::timeout(Duration::from_secs(300), client.apply(&manifest)).await;
    assert!(
        matches!(applied, Ok(Ok(_))),
        "apply failed: {applied:?}\n{}",
        log(&bun.log_path)
    );

    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        let runs = runs(&client).await;
        if let Some(unknown) = runs.iter().find(|run| run["status"] == "Unknown") {
            let status = match unknown["batch_id"].as_u64() {
                Some(id) => format!("{:#}", client.batch_status(id).await.unwrap_or_default()),
                None => "no batch id".into(),
            };
            panic!(
                "a run ended unknown (#3025): {unknown:#}\nits status: {status}\n{}",
                log(&bun.log_path)
            );
        }
        if runs.iter().any(|run| run["status"] == "Succeeded") {
            break;
        }
        if let Some(ended) = runs
            .iter()
            .find(|run| run["done"] == true && run["status"] != "Succeeded")
        {
            panic!(
                "a run ended without succeeding: {ended:#}\n{}",
                log(&bun.log_path)
            );
        }
        bun.assert_running();
        assert!(
            Instant::now() < deadline,
            "no run succeeded in 150 s; runs: {runs:#?}\n{}",
            log(&bun.log_path)
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // What the tester would run next: `relish jobs` lists the run.
    let listed = run_relish(&[
        "--endpoint",
        &endpoint,
        "--ca-cert",
        ca_arg,
        "--token",
        &token,
        "jobs",
    ]);
    assert_success(&listed, "relish jobs");
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains(JOB),
        "relish jobs doesn't list {JOB}:\n{listed}"
    );

    let _ = tokio::time::timeout(Duration::from_secs(30), client.delete(JOB, NAMESPACE)).await;
}
