//! Managed status must communicate unhealthy nodes through its process exit code.
#![cfg(unix)]

use reliaburger::relish::quickstart::{
    artifacts, security,
    state::{ClusterSpec, Operation},
};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;

async fn capture_status_output(
    mut reader: impl tokio::io::AsyncRead + Unpin + Send,
    captured: Arc<Mutex<Vec<u8>>>,
) -> std::io::Result<()> {
    let mut chunk = [0_u8; 4096];
    loop {
        let length = reader.read(&mut chunk).await?;
        if length == 0 {
            return Ok(());
        }
        captured.lock().unwrap().extend_from_slice(&chunk[..length]);
    }
}

async fn finish_status_readers(
    readers: &mut [tokio::task::JoinHandle<std::io::Result<()>>],
) -> Vec<String> {
    let mut errors = Vec::new();
    for (index, reader) in readers.iter_mut().enumerate() {
        match tokio::time::timeout(std::time::Duration::from_secs(1), &mut *reader).await {
            Ok(Ok(Ok(()))) => {}
            Ok(result) => errors.push(format!("reader {index} failed: {result:?}")),
            Err(_) => {
                reader.abort();
                let joined = reader.await;
                errors.push(format!(
                    "reader {index} did not reach EOF; aborted: {joined:?}"
                ));
            }
        }
    }
    // Finish both readers before reporting any failure so one bad pipe cannot
    // leave its sibling task unowned, and a truncated capture cannot pass.
    errors
}

/// The fake `limactl`: it answers only `list`, marks that it ran, and prints
/// the `list.json` beside the path it was started as.
const FAKE_LIMA: &str = "#!/bin/sh\n[ \"$1\" = list ] || exit 70\ndir=${0%/*}\ntouch \"$dir/ready\"\ncat \"$dir/list.json\"\n";

#[tokio::test]
async fn managed_status_fails_for_missing_stopped_and_unreachable_nodes() {
    // The 15-second deadline below bounds `relish local status`, not the
    // host. macOS assesses each newly written executable on its first exec,
    // after spawn returns, and a fresh debug relish queued behind other fresh
    // binaries took longer than the whole deadline (#573). Pay that once
    // here, and write the fake Lima once: every phase hard-links the same,
    // already launched file instead of writing a new one.
    let relish = std::path::Path::new(env!("CARGO_BIN_EXE_relish"));
    let fixtures = tempfile::tempdir().unwrap();
    let fake_lima = fixtures.path().join("limactl");
    std::fs::write(&fake_lima, FAKE_LIMA).unwrap();
    std::fs::set_permissions(&fake_lima, std::fs::Permissions::from_mode(0o700)).unwrap();
    crate::first_launch::first_launch(&[(relish, &["--version"]), (&fake_lima, &["warm-up"])]);
    for status in [None, Some("Stopped"), Some("Running")] {
        let phase = status.unwrap_or("missing");
        let started = tokio::time::Instant::now();
        eprintln!("managed-status phase={phase} setup-begin");
        let root = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let operation = Operation::open(
            root.path(),
            &ClusterSpec {
                name: "status-test".into(),
                nodes: 1,
                version: "v0.1.0".parse().unwrap(),
                api_port: port,
                ingress_port: if port == 18080 { 18081 } else { 18080 },
                ssh: Vec::new(),
                registry_port: if port == 15050 { 15051 } else { 15050 },
                profile: reliaburger::config::node::NodeProfile::Standard,
            },
        )
        .unwrap();
        security::prepare(&operation).unwrap();
        let name = operation.state.nodes[0].name.clone();
        drop(operation);
        // Holding a listener without accepting proves that a running VM with
        // an unresponsive TLS API must not succeed either.
        let lima = artifacts::managed_limactl(root.path());
        std::fs::create_dir_all(lima.parent().unwrap()).unwrap();
        let lima_ready = lima.parent().unwrap().join("ready");
        let output = status
            .map(|status| serde_json::json!({"name":name,"status":status}).to_string())
            .unwrap_or_default();
        std::fs::write(
            lima.parent().unwrap().join("list.json"),
            format!("{output}\n"),
        )
        .unwrap();
        std::fs::hard_link(&fake_lima, &lima).unwrap();
        eprintln!(
            "managed-status phase={phase} setup-end elapsed={:?}",
            started.elapsed()
        );
        let mut child = tokio::process::Command::new(relish)
            .args(["local", "status", "--name", "status-test"])
            .env("RELIABURGER_HOME", root.path())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let stdout_bytes = Arc::new(Mutex::new(Vec::new()));
        let stderr_bytes = Arc::new(Mutex::new(Vec::new()));
        let mut readers = [
            tokio::spawn(capture_status_output(
                child.stdout.take().unwrap(),
                stdout_bytes.clone(),
            )),
            tokio::spawn(capture_status_output(
                child.stderr.take().unwrap(),
                stderr_bytes.clone(),
            )),
        ];
        eprintln!(
            "managed-status phase={phase} child-spawned pid={pid} elapsed={:?}",
            started.elapsed()
        );
        // A hang guard: relish's own probes give up after a few seconds, but a
        // coverage relish on a busy host starts slowly (#2955).
        let waited = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait()).await;
        let exit = match waited {
            Ok(Ok(status)) => status,
            error => {
                // Own the actual Child through kill and reap. Never signal a
                // saved numeric pid; the number is diagnostic evidence only.
                let kill = child.start_kill();
                let reaped =
                    tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;
                let reader_errors = finish_status_readers(&mut readers).await;
                panic!(
                    "managed-status phase={phase} pid={pid} elapsed={:?} lima-ready={} wait={error:?} kill={kill:?} reap={reaped:?} reader-errors={reader_errors:?} stdout={} stderr={}",
                    started.elapsed(),
                    lima_ready.exists(),
                    String::from_utf8_lossy(&stdout_bytes.lock().unwrap()),
                    String::from_utf8_lossy(&stderr_bytes.lock().unwrap())
                );
            }
        };
        let reader_errors = finish_status_readers(&mut readers).await;
        assert!(
            reader_errors.is_empty(),
            "managed-status phase={phase} incomplete output capture: {reader_errors:?}"
        );
        let result = std::process::Output {
            status: exit,
            stdout: stdout_bytes.lock().unwrap().clone(),
            stderr: stderr_bytes.lock().unwrap().clone(),
        };
        eprintln!(
            "managed-status phase={phase} child-completed pid={pid} elapsed={:?} lima-ready={}",
            started.elapsed(),
            lima_ready.exists()
        );
        assert!(
            lima_ready.exists(),
            "managed-status phase={phase} did not reach the Lima fixture"
        );
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert!(
            stdout.contains(&name),
            "status was not inspected: {stdout}; {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            result.status.code(),
            Some(1),
            "unhealthy {status:?} reported success: {stdout}"
        );
        drop(listener);
    }
}

/// Run `relish local status --name NAME` against the local state in `home`.
fn local_status(home: &std::path::Path, name: &str, json: bool) -> std::process::Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_relish"));
    command.args(["local", "status", "--name", name]);
    if json {
        command.args(["-o", "json"]);
    }
    command.env("RELIABURGER_HOME", home).output().unwrap()
}

/// A cluster that was destroyed, or never created, is one plain line and
/// exit 5, as `not_found` is in the agent envelope (#2577).
#[test]
fn local_status_for_a_missing_cluster_says_so_once_and_exits_5() {
    let home = tempfile::tempdir().unwrap();
    let destroyed = ClusterSpec {
        name: "laptop".into(),
        nodes: 1,
        version: "v0.1.0".parse().unwrap(),
        api_port: 19117,
        ingress_port: 18080,
        ssh: Vec::new(),
        registry_port: 15050,
        profile: reliaburger::config::node::NodeProfile::Standard,
    };
    drop(Operation::open(home.path(), &destroyed).unwrap());
    // `relish local destroy` leaves only the operation lock behind.
    std::fs::remove_file(home.path().join("clusters/laptop/state.json")).unwrap();
    for (name, expected) in [
        (
            "laptop",
            "error: no local cluster named \"laptop\"; create it with `relish setup --quickstart`\n",
        ),
        (
            "never",
            "error: no local cluster named \"never\"; create it with `relish setup --quickstart --name never`\n",
        ),
    ] {
        let output = local_status(home.path(), name, false);
        assert_eq!(output.status.code(), Some(5), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), expected);
        assert!(output.stdout.is_empty(), "{output:?}");
    }
}

#[test]
fn local_status_json_for_a_missing_cluster_is_a_not_found_envelope() {
    let home = tempfile::tempdir().unwrap();
    let output = local_status(home.path(), "gone", true);
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["ok"], false, "{envelope}");
    assert_eq!(envelope["command"], "local status", "{envelope}");
    assert_eq!(envelope["error"]["code"], "not_found", "{envelope}");
    assert_eq!(
        envelope["error"]["hint"], "create it with `relish setup --quickstart --name gone`",
        "{envelope}"
    );
}

/// Start, stop and destroy of a cluster that isn't there exit 5 as status
/// does, so with `-o json` they print the same `not_found` envelope: an
/// agent that reads exit 5 finds its reason on stdout (#2577 review).
#[test]
fn local_start_stop_and_destroy_json_for_a_missing_cluster_are_not_found_envelopes() {
    let home = tempfile::tempdir().unwrap();
    for (action, extra) in [("start", None), ("stop", None), ("destroy", Some("--yes"))] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_relish"));
        command.args(["local", action, "--name", "gone", "-o", "json"]);
        command.args(extra);
        let output = command
            .env("RELIABURGER_HOME", home.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(5), "{action}: {output:?}");
        assert!(output.stderr.is_empty(), "{action}: {output:?}");
        let envelope: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{action}: {error}: {output:?}"));
        assert_eq!(envelope["ok"], false, "{envelope}");
        assert_eq!(envelope["command"], format!("local {action}"), "{envelope}");
        assert_eq!(envelope["error"]["code"], "not_found", "{envelope}");
    }
}
