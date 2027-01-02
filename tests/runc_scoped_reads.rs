//! Promise 9 on real runc (#3420): the two reads the portable matrix can't
//! seed for real.
//!
//! `src/bun/api/refusal_tests.rs` shows that `GET /v1/volumes` and
//! `GET /v1/fault/attempts` filter for a scoped token, with a volume made by
//! hand and an attempt listed by hand. Here the runtime makes both: a
//! one-node runc cluster runs an app with a volume and a job that sleeps,
//! and the same two reads are asked by an unscoped reader, who must be shown
//! them, and by a reader scoped to another namespace, who must not.
//!
//! Needs root and runc, so it runs under `make test-linux` only. The file
//! compiles everywhere, so the portable lint checks everything in it but
//! the host cleanup.

#[path = "support/bun_process.rs"]
mod bun_process;
// Linux only: elsewhere nothing is mounted, and its helpers would be dead code.
#[cfg(target_os = "linux")]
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

/// The tenant's namespace. Its runc containers, networks and cgroups are
/// named after it, so cleanup touches nothing another test owns.
const NAMESPACE: &str = "p9-tenant";
/// The namespace the scoped reader's token names. Nothing runs in it.
const OTHER_NAMESPACE: &str = "p9-elsewhere";
/// In the name of everything the tenant runs, and in nothing else.
const MARKER: &str = "p9-default-marker";

/// Stops Bun and removes what it leaves on the host, including while a failed
/// assertion unwinds. Best-effort: nothing here may panic.
struct Cleanup {
    root: PathBuf,
    bun: Option<BunProcess>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        drop(self.bun.take());
        host::clean(&self.root);
    }
}

/// What Bun leaves on a Linux host, as `tests/runc_cron.rs` removes it.
#[cfg(target_os = "linux")]
mod host {
    use std::path::Path;
    use std::time::{Duration, Instant};

    // `bun_process` includes `root_processes.rs` itself (#3017).
    use super::bun_process::root_processes;

    pub(super) fn clean(root: &Path) {
        kill_root_processes(root);
        delete_runc_containers(&root.join("data"));
        remove_network(&format!("{}__", super::NAMESPACE));
        remove_cgroup_tree(&Path::new("/sys/fs/cgroup/reliaburger").join(super::NAMESPACE));
        // The job's overlay and each workload's identity tmpfs are still
        // mounted beneath the root, and `TempDir` can't remove a mount point
        // and says nothing when it fails. So unmount and remove it here.
        if let Err(error) = super::fixture_dir::clear_fixture_dir(root) {
            eprintln!("could not clear {}: {error}", root.display());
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

    /// Delete every runc container under each `state` directory in `data`:
    /// the apps' runtime and the jobs' executors keep their own.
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

    /// Delete the namespaces and host veths of every instance whose id
    /// starts with `prefix`.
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
}

/// Nothing to clean where the test can't run.
#[cfg(not(target_os = "linux"))]
mod host {
    pub(super) fn clean(_root: &std::path::Path) {}
}

fn log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// GET `path` as `client`'s token, and the answer's status and text.
async fn read(client: &BunClient, endpoint: &str, path: &str) -> (u16, String) {
    let response = client
        .http()
        .expect("a usable client")
        .get(format!("{endpoint}{path}"))
        .send()
        .await
        .expect("the node answers");
    let status = response.status().as_u16();
    (status, response.text().await.unwrap_or_default())
}

/// A volume runc provisioned and a job attempt runc is running, both in one
/// tenant's namespace: the unscoped reader is shown them by
/// `GET /v1/volumes` and `GET /v1/fault/attempts`, and a token scoped to
/// another namespace is shown neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires root and runc; run with make test-linux"]
async fn runc_a_scoped_token_is_shown_no_other_tenants_volume_or_running_attempt() {
    if !cfg!(target_os = "linux") {
        panic!("runc runs on Linux only (make test-linux)");
    }
    let root = tempfile::tempdir().unwrap();
    // Declared after `root`, so it runs before the directory is removed.
    let mut cleanup = Cleanup {
        root: root.path().to_path_buf(),
        bun: None,
    };
    let cluster_dir = root.path().join("cluster");
    assert_success(
        &run_relish_init(&cluster_dir, "p9-scoped-reads", "node-01"),
        "initialise the one-node cluster",
    );
    let node_path = cluster_dir.join("reliaburger.toml");
    let mut node = reliaburger::config::NodeConfig::from_file(&node_path).unwrap();
    // A durable eBPF owner this fixture left behind would stay attached to
    // the host's root cgroup.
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
            root.path().join("p9-scoped-reads-bun.log"),
        )
    });
    let bun = cleanup.bun.insert(bun);
    let endpoint = format!("https://{address}");
    let ca = cluster_dir.join("identity/root-ca.crt");
    let ca_arg = ca.to_str().unwrap();
    let ca_pem = std::fs::read(&ca).unwrap();
    wait_for_relish(
        bun,
        &["--endpoint", &endpoint, "--ca-cert", ca_arg, "status"],
    );

    // The first token is made in the bootstrap window; the others by it.
    let admin = run_relish(&[
        "--endpoint",
        &endpoint,
        "--ca-cert",
        ca_arg,
        "token",
        "create",
        "--name",
        "p9-admin",
        "--role",
        "admin",
    ]);
    assert_success(&admin, "create the administrator's token");
    let admin = String::from_utf8(admin.stdout).unwrap().trim().to_string();
    let mint = |name: &str, namespaces: Option<&str>| {
        let mut args = vec![
            "--endpoint",
            endpoint.as_str(),
            "--ca-cert",
            ca_arg,
            "--token",
            admin.as_str(),
            "token",
            "create",
            "--name",
            name,
            "--role",
            "read-only",
        ];
        if let Some(namespaces) = namespaces {
            args.extend(["--namespaces", namespaces]);
        }
        let made = run_relish(&args);
        assert_success(&made, "create a read-only token");
        String::from_utf8(made.stdout).unwrap().trim().to_string()
    };
    let reader = mint("p9-reader", None);
    let scoped = mint("p9-elsewhere", Some(OTHER_NAMESPACE));
    let client = |token: &str| BunClient::new_with_ca(&endpoint, Some(token), &ca_pem).unwrap();
    let (admin, reader, scoped) = (client(&admin), client(&reader), client(&scoped));

    // An app with a volume, and a job that is still running when the reads
    // are made.
    let manifest = reliaburger::config::Config::parse(&format!(
        r#"
        [app.{MARKER}-db]
        image = "{PINNED_TEST_WORKLOAD_IMAGE}"
        namespace = "{NAMESPACE}"
        command = ["sleep", "600"]

        [[app.{MARKER}-db.volumes]]
        path = "/data"

        [job.{MARKER}-job]
        image = "{PINNED_TEST_WORKLOAD_IMAGE}"
        namespace = "{NAMESPACE}"
        command = ["sleep", "240"]
        "#
    ))
    .unwrap();
    // The apply's answer is a stream that may not end while the job runs,
    // so it goes on beside the reads.
    let (applier, log_path) = (admin.clone(), bun.log_path.clone());
    let applying = tokio::spawn(async move { applier.apply(&manifest).await.map(|_| ()) });

    // The control: the unscoped reader is shown the volume and the attempt.
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        let (volumes_status, volumes) = read(&reader, &endpoint, "/v1/volumes").await;
        let (attempts_status, attempts) = read(&reader, &endpoint, "/v1/fault/attempts").await;
        if volumes_status == 200
            && attempts_status == 200
            && volumes.contains(MARKER)
            && attempts.contains(MARKER)
        {
            break;
        }
        bun.assert_running();
        assert!(
            Instant::now() < deadline,
            "the unscoped reader wasn't shown both in 150 s (apply ended: {})\n\
             volumes ({volumes_status}): {volumes}\nattempts ({attempts_status}): {attempts}\n{}",
            applying.is_finished(),
            log(&log_path)
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // A token scoped to another namespace is answered, and shown neither.
    for path in ["/v1/volumes", "/v1/fault/attempts"] {
        let (status, body) = read(&scoped, &endpoint, path).await;
        assert_eq!(status, 200, "GET {path} as the scoped reader: {body}");
        assert!(
            !body.contains(MARKER),
            "GET {path} showed a token scoped to {OTHER_NAMESPACE} something of {NAMESPACE}'s: {body}"
        );
        // The attempt was still running when the scoped reader asked.
        let (status, body) = read(&reader, &endpoint, path).await;
        assert!(
            status == 200 && body.contains(MARKER),
            "GET {path}: the control had gone by the time the scoped reader asked ({status}): {body}"
        );
    }

    applying.abort();
    let _ = tokio::time::timeout(
        Duration::from_secs(30),
        admin.delete(&format!("{MARKER}-job"), NAMESPACE),
    )
    .await;
    let _ = tokio::time::timeout(
        Duration::from_secs(30),
        admin.delete(&format!("{MARKER}-db"), NAMESPACE),
    )
    .await;
}
