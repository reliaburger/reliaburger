//! A real Bun leaves nothing running once it's gone (#3017).
//!
//! Bun runs each process workload under a detached owner, which outlives
//! Bun on purpose so a restarted Bun can adopt the workload. Only Bun's own
//! shutdown, on SIGTERM, stops them. A Bun that a test kills instead, or
//! that crashes, leaves its owners and their workloads running with parent
//! PID 1, each in a process group of its own, beyond the reach of a test
//! runner's group kill. Orphans like that were found on a developer's
//! laptop up to two days after their test runs.
//!
//! These tests hold Bun to stopping on SIGTERM, from start-up, while a
//! workload runs and when the signal comes twice, and hold the
//! [`BunProcess`] fixture to cleaning up after a Bun that was killed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::bun_process::{
    self, BunProcess, WAIT, assert_success, reserve_address, root_processes, run_relish,
    spawn_bun_with_port_retry, wait_for_relish, write_portable_node_config,
};

/// The longest Bun may take to exit after SIGTERM: its own bound for
/// stopping workloads, plus room for a loaded host.
fn exit_bound() -> Duration {
    reliaburger::bun::agent::shutdown_completion_bound() + Duration::from_secs(10)
}

/// A single-node Bun on the process runtime, allowed to run `testapp`.
fn start_node(root: &Path) -> (BunProcess, String) {
    let (bun, address) = spawn_bun_with_port_retry(false, || {
        let config = write_portable_node_config(root);
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "\n[process_workloads]\nallowed_binaries = [{:?}]\nmount_isolation = false\n",
            env!("CARGO_BIN_EXE_testapp")
        ));
        std::fs::write(&config, text).unwrap();
        (config, reserve_address(), root.join("bun.log"))
    });
    (bun, format!("http://{address}"))
}

/// Deploy one `testapp` instance and return its pid once it runs.
fn deploy_app(bun: &mut BunProcess, root: &Path, endpoint: &str) -> Pid {
    wait_for_relish(bun, &["--endpoint", endpoint, "status"]);
    let port = reserve_address().port();
    let manifest = root.join("app.toml");
    std::fs::write(
        &manifest,
        format!(
            "[app.web]\nexec = {:?}\ncommand = [\"--port\", \"{port}\"]\nport = {port}\n",
            env!("CARGO_BIN_EXE_testapp"),
        ),
    )
    .unwrap();
    let apply = run_relish(&["--endpoint", endpoint, "apply", manifest.to_str().unwrap()]);
    assert_success(&apply, "apply the test app");
    let record = owner_directory(root).join("owner.json");
    let deadline = Instant::now() + WAIT;
    loop {
        bun.assert_running();
        // The owner records the workload's pid before it runs any of its
        // code, and the app answers on its port once it does.
        let pid = std::fs::read(&record)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|record| record["phase"]["pid"].as_u64());
        if let Some(pid) = pid
            && std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        {
            return Pid::from_raw(pid as i32);
        }
        assert!(
            Instant::now() < deadline,
            "the test app never ran\nbun log={}",
            bun_process::bun_log_diagnostic(&bun.log_path)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn owner_directory(root: &Path) -> PathBuf {
    root.join("data/instances/process-owners/default__web-0")
}

/// Whether `pid` still runs (a zombie has stopped).
fn running(pid: Pid) -> bool {
    if kill(pid, None).is_err() {
        return false;
    }
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&state.stdout);
    !state.trim().is_empty() && !state.trim_start().starts_with('Z')
}

/// The processes still naming `root`'s data directory: Bun's owners.
fn named_under(root: &Path) -> Vec<root_processes::Matched> {
    use std::os::unix::ffi::OsStrExt;
    let mut needle = root.join("data").as_os_str().as_bytes().to_vec();
    needle.push(b'/');
    root_processes::matching(&[needle])
        .into_iter()
        .filter(|process| process.names_needle)
        .collect()
}

/// Wait for `pid` to stop, up to `bound`.
fn stops_within(pid: Pid, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    while running(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Wait for Bun to exit after a signal, failing past [`exit_bound`].
fn exits_within_bound(bun: &mut BunProcess, what: &str) {
    let deadline = Instant::now() + exit_bound();
    loop {
        if bun.child.try_wait().unwrap().is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "bun ignored SIGTERM {what} for {:?}\nbun log={}",
            exit_bound(),
            bun_process::bun_log_diagnostic(&bun.log_path)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn dropping_a_killed_bun_stops_the_owners_and_apps_it_left() {
    let root = tempfile::tempdir().unwrap();
    let (mut bun, endpoint) = start_node(root.path());
    let app = deploy_app(&mut bun, root.path(), &endpoint);

    // A crash, or a test that kills Bun: no shutdown stops the app.
    bun.child.kill().unwrap();
    bun.child.wait().unwrap();
    assert!(
        running(app),
        "the owner should keep the app through a crash"
    );

    drop(bun);
    let left = named_under(root.path());
    let app_ran_on = running(app);
    // Don't leak them from this test if the fixture didn't stop them.
    root_processes::stop_named(&root.path().join("data"), Duration::from_secs(5));
    let _ = nix::sys::signal::killpg(app, Signal::SIGKILL);
    assert!(left.is_empty(), "the fixture left these running: {left:?}");
    assert!(!app_ran_on, "the fixture left the app {app} running");
}

#[test]
fn bun_stops_its_app_and_exits_on_sigterm() {
    let root = tempfile::tempdir().unwrap();
    let (mut bun, endpoint) = start_node(root.path());
    let app = deploy_app(&mut bun, root.path(), &endpoint);

    kill(Pid::from_raw(bun.child.id() as i32), Signal::SIGTERM).unwrap();
    exits_within_bound(&mut bun, "while an app runs");
    assert!(
        stops_within(app, Duration::from_secs(5)),
        "bun exited and left its app {app} running"
    );
    // An owner exits moments after it reports its workload's exit.
    let deadline = Instant::now() + Duration::from_secs(5);
    let left = loop {
        let left = named_under(root.path());
        if left.is_empty() || Instant::now() >= deadline {
            break left;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(left.is_empty(), "bun exited and left these: {left:?}");
}

#[test]
fn bun_exits_when_sigterm_comes_twice_during_its_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let (mut bun, endpoint) = start_node(root.path());
    let app = deploy_app(&mut bun, root.path(), &endpoint);

    let pid = Pid::from_raw(bun.child.id() as i32);
    kill(pid, Signal::SIGTERM).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    // A second SIGTERM, as a service manager or a test runner sends, lands
    // in the middle of the shutdown the first one started.
    let _ = kill(pid, Signal::SIGTERM);
    exits_within_bound(&mut bun, "sent twice");
    assert!(
        stops_within(app, Duration::from_secs(5)),
        "bun exited and left its app {app} running"
    );
}

#[test]
fn bun_exits_on_sigterm_during_start_up() {
    let root = tempfile::tempdir().unwrap();
    bun_process::first_launch_binaries();
    let config = write_portable_node_config(root.path());
    let mut bun = BunProcess::spawn(
        &config,
        reserve_address(),
        false,
        root.path().join("bun.log"),
    );
    // Start-up has begun, and the API isn't listening yet.
    std::thread::sleep(Duration::from_millis(200));
    kill(Pid::from_raw(bun.child.id() as i32), Signal::SIGTERM).unwrap();
    exits_within_bound(&mut bun, "during start-up");
}
