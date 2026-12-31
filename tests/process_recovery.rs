//! Durable process runtime contracts, independent of Bun's later PID record.
use std::path::Path;
use std::time::Duration;

use reliaburger::grill::oci::{OciLinux, OciProcess, OciRoot, OciSpec, OciUser};
use reliaburger::grill::process::ProcessGrill;
use reliaburger::grill::state::ContainerState;
use reliaburger::grill::{Grill, InstanceId};

#[path = "support/first_launch.rs"]
mod first_launch;
#[path = "support/host_lateness.rs"]
mod host_lateness;

/// Pay `bun`'s first launch in this test process. Every owned start runs a
/// `bun` owner that gets 15 s to answer, so its first launch mustn't land
/// inside that (#1149).
fn first_launch_bun() {
    first_launch::first_launch(&[(Path::new(env!("CARGO_BIN_EXE_bun")), &["--version"])]);
}

fn runtime(directory: &Path) -> ProcessGrill {
    first_launch_bun();
    ProcessGrill::with_owner(directory.to_path_buf(), env!("CARGO_BIN_EXE_bun").into())
}

/// A host workload: the only kind the process runtime runs (#914).
fn spec(script: &str) -> OciSpec {
    OciSpec {
        managed_volumes: Vec::new(),
        host_path_sources: Vec::new(),
        reusable_executor: false,
        host_process: true,
        initialiser: false,
        writer_lease: false,
        root: OciRoot {
            path: reliaburger::grill::oci::HOST_ROOT.into(),
            readonly: false,
        },
        process: OciProcess {
            no_new_privileges: false,
            rlimits: Vec::new(),
            args: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: vec!["OWNER_TEST=preserved".into()],
            provider_env: Vec::new(),
            cwd: "/".into(),
            user: OciUser { uid: 0, gid: 0 },
            capabilities: None,
            oom_score_adj: None,
            overrides: None,
        },
        mounts: vec![],
        linux: OciLinux {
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
        port_mapping: None,
        stop: None,
        runtime_knobs: None,
    }
}

async fn stopped(grill: &ProcessGrill, id: &InstanceId) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if matches!(grill.state(id).await, Ok(ContainerState::Stopped)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn runtime_generation_survives_recovery_without_disclosing_control_capabilities() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__generation-0".into());
    let first = runtime(directory.path());
    first.create(&id, &spec("exit 0")).await.unwrap();
    let original = first
        .launch_inventory()
        .await
        .unwrap()
        .unwrap()
        .remove(0)
        .generation;
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            directory
                .path()
                .join("process-owners")
                .join(&id.0)
                .join("owner.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let secret = record["nonce"].as_str().unwrap();
    assert_ne!(original.as_str(), secret);
    assert!(!format!("{original:?}").contains(secret));
    drop(first);
    let recovered = runtime(directory.path());
    assert_eq!(
        recovered.launch_inventory().await.unwrap().unwrap()[0].generation,
        original
    );
    recovered.kill(&id).await.unwrap();
    recovered.create(&id, &spec("exit 0")).await.unwrap();
    let replacement = recovered
        .launch_inventory()
        .await
        .unwrap()
        .unwrap()
        .remove(0)
        .generation;
    assert_ne!(
        replacement, original,
        "recreating the same instance must not reuse its generation"
    );
    assert_eq!(
        runtime(directory.path())
            .launch_inventory()
            .await
            .unwrap()
            .unwrap()[0]
            .generation,
        replacement
    );
    recovered.kill(&id).await.unwrap();
}

#[tokio::test]
async fn recovered_runtime_reads_short_job_outcome_without_pid_record() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__short-0".into());
    let first = runtime(directory.path());
    first
        .create(&id, &spec("echo $OWNER_TEST; exit 23"))
        .await
        .unwrap();
    first.start(&id).await.unwrap();
    stopped(&first, &id).await;
    drop(first);
    let recovered = runtime(directory.path());
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Stopped);
    assert_eq!(recovered.exit_code(&id).await.unwrap(), Some(23));
    assert_eq!(recovered.logs(&id).await.unwrap().trim(), "preserved");
}

#[tokio::test]
async fn recovered_runtime_controls_live_generation_without_adoption() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__live-0".into());
    let first = runtime(directory.path());
    first.create(&id, &spec("sleep 30")).await.unwrap();
    first.start(&id).await.unwrap();
    let pid = first.pid(&id).await.unwrap().unwrap();
    drop(first);
    let recovered = runtime(directory.path());
    let result = recovered.state(&id).await;
    recovered.kill(&id).await.unwrap();
    stopped(&recovered, &id).await;
    assert!(reliaburger::grill::records::process_start_time(pid).is_none());
    assert_eq!(result.unwrap(), ContainerState::Running);
}

/// The owner of a live instance doesn't answer (#358): the pid is unknown,
/// which must not read as "no process". Status used to report such an
/// instance with no pid and nothing to say the runtime hadn't answered.
#[tokio::test]
async fn a_live_instance_whose_owner_does_not_answer_has_an_unknown_pid_not_none() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__silent-0".into());
    let grill = runtime(directory.path());
    grill.create(&id, &spec("sleep 30")).await.unwrap();
    grill.start(&id).await.unwrap();
    let pid = grill.pid(&id).await.unwrap().unwrap();

    let silenced = SilencedOwner::new(directory.path(), &id);
    let read = grill.pid(&id).await;
    drop(silenced);
    assert!(read.is_err(), "a silent owner's pid read as {read:?}");
    assert_eq!(grill.pid(&id).await.unwrap(), Some(pid));
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert_eq!(grill.pid(&id).await.unwrap(), None);
}

/// The same for the exit code (#389): an owner that doesn't answer leaves
/// the exit code unknown, which must not read as "no exit code yet". Job
/// recovery and the state sweep used to take that `None` as an outcome.
#[tokio::test]
async fn an_instance_whose_owner_does_not_answer_has_an_unknown_exit_code_not_none() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__silent-exit-0".into());
    let grill = runtime(directory.path());
    grill.create(&id, &spec("sleep 30")).await.unwrap();
    grill.start(&id).await.unwrap();
    assert_eq!(grill.exit_code(&id).await.unwrap(), None);

    let silenced = SilencedOwner::new(directory.path(), &id);
    let read = grill.exit_code(&id).await;
    drop(silenced);
    assert!(read.is_err(), "a silent owner's exit code read as {read:?}");
    assert_eq!(grill.exit_code(&id).await.unwrap(), None);
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
}

/// Swaps an instance's owner control socket for a listener that accepts
/// connections into its backlog and never answers them. Dropping it puts
/// the real socket back.
struct SilencedOwner {
    socket: std::path::PathBuf,
    aside: std::path::PathBuf,
    _listener: std::os::unix::net::UnixListener,
}

impl SilencedOwner {
    fn new(directory: &Path, id: &InstanceId) -> Self {
        let record: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                directory
                    .join("process-owners")
                    .join(&id.0)
                    .join("owner.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let socket = std::path::PathBuf::from(format!(
            "/tmp/rbp-{}-{}",
            nix::unistd::geteuid(),
            record["nonce"].as_str().unwrap()
        ))
        .join("control.sock");
        let aside = socket.with_extension("aside");
        std::fs::rename(&socket, &aside).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        Self {
            socket,
            aside,
            _listener: listener,
        }
    }
}

impl Drop for SilencedOwner {
    fn drop(&mut self) {
        // The listener field drops after this body, so remove its path
        // first; the real socket's rename then replaces nothing.
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::rename(&self.aside, &self.socket);
    }
}

#[tokio::test]
async fn recovered_preparation_can_be_cancelled_before_execution() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("ran");
    let id = InstanceId("default__prepared-0".into());
    let first = runtime(directory.path());
    first
        .create(&id, &spec(&format!("touch '{}'", marker.display())))
        .await
        .unwrap();
    drop(first);
    let recovered = runtime(directory.path());
    recovered.kill(&id).await.unwrap();
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Stopped);
    assert!(recovered.start(&id).await.is_err());
    assert!(!marker.exists());
}

#[tokio::test]
async fn generation_from_a_previous_boot_never_runs() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("ran");
    let id = InstanceId("default__rebooted-0".into());
    let grill = runtime(directory.path());
    grill
        .create(&id, &spec(&format!("touch '{}'", marker.display())))
        .await
        .unwrap();
    // Simulate a reboot between preparation and start: the durable record
    // names a kernel boot that is no longer running.
    let path = directory
        .path()
        .join("process-owners")
        .join(&id.0)
        .join("owner.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(record["boot_id"].is_string(), "{record}");
    record["boot_id"] = "00000000-0000-4000-8000-000000000000".into();
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let recovered = runtime(directory.path());
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Stopped);
    assert!(recovered.start(&id).await.is_err());
    assert!(!marker.exists());
}

#[tokio::test]
async fn long_data_paths_and_repeated_generations_preserve_control() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("a".repeat(100)).join("b".repeat(100));
    let grill = runtime(&directory);
    let id = InstanceId("default__repeat-0".into());
    for code in 1..=4 {
        grill
            .create(&id, &spec(&format!("exit {code}")))
            .await
            .unwrap();
        grill.start(&id).await.unwrap();
        stopped(&grill, &id).await;
        assert_eq!(grill.exit_code(&id).await.unwrap(), Some(code));
    }
}

#[tokio::test]
async fn delayed_helper_cannot_start_a_replacement_generation() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("ran");
    let id = InstanceId("default__fenced-0".into());
    let grill = runtime(directory.path());
    grill.create(&id, &spec("exit 0")).await.unwrap();
    let owner_directory = directory.path().join("process-owners").join(&id.0);
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(owner_directory.join("owner.json")).unwrap())
            .unwrap();
    let nonce = record["nonce"].as_str().unwrap();
    grill.kill(&id).await.unwrap();
    grill
        .create(&id, &spec(&format!("touch '{}'", marker.display())))
        .await
        .unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_bun"))
        .args(["__process-owner", "--directory"])
        .arg(&owner_directory)
        .arg("--generation")
        .arg(nonce)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("generation mismatch"));
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Pending);
    assert!(!marker.exists());
    grill.kill(&id).await.unwrap();
}

#[tokio::test]
async fn owner_loss_retires_only_after_the_workload_process_group_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("owner-killed");
    let release = directory.path().join("release");
    let done = directory.path().join("done");
    let id = InstanceId("default__uncertain-0".into());
    let grill = runtime(directory.path());
    // The workload kills its own owner to inject failure without recovering a
    // PID in the test. It exits on release or after a bounded fallback timeout.
    let script = format!(
        "echo diagnostic-output; kill -KILL \"$PPID\"; touch '{}'; n=0; while [ ! -f '{}' ] && [ $n -lt 200 ]; do sleep 0.05; n=$((n+1)); done; touch '{}'",
        marker.display(),
        release.display(),
        done.display()
    );
    grill.create(&id, &spec(&script)).await.unwrap();
    grill.start(&id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let recovered = runtime(directory.path());
    let status = recovered.state(&id).await;
    let kill = recovered.kill(&id).await;
    let diagnostic_logs = recovered.logs(&id).await;
    std::fs::write(release, "release").unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        status.is_err(),
        "a live workload without its owner is not absent"
    );
    assert!(kill.is_err(), "cannot signal a PID recovered from disk");
    // Once nothing in the workload's process group remains, the dead owner's
    // generation retires with an unknown exit code instead of wedging.
    stopped(&recovered, &id).await;
    let record: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            directory
                .path()
                .join("process-owners")
                .join(&id.0)
                .join("owner.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(record["phase"]["state"], "retired", "{record}");
    assert!(record["phase"]["exit_code"].is_null(), "{record}");
    let socket_directory = std::path::PathBuf::from(format!(
        "/tmp/rbp-{}-{}",
        nix::unistd::geteuid(),
        record["nonce"].as_str().unwrap()
    ));
    assert!(
        !socket_directory.exists(),
        "retirement left the control socket"
    );
    assert!(diagnostic_logs.unwrap().contains("diagnostic-output"));
}

#[tokio::test]
async fn corrupt_intent_refuses_recovery_and_duplicate_launch() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__corrupt-0".into());
    let grill = runtime(directory.path());
    grill.create(&id, &spec("exit 0")).await.unwrap();
    let path = directory
        .path()
        .join("process-owners")
        .join(&id.0)
        .join("owner.json");
    std::fs::write(path, "{").unwrap();
    let recovered = runtime(directory.path());
    assert!(recovered.state(&id).await.is_err());
    assert!(recovered.kill(&id).await.is_err());
    assert!(recovered.create(&id, &spec("exit 0")).await.is_err());
}

struct ReleaseOwnedHelper(std::path::PathBuf);
impl Drop for ReleaseOwnedHelper {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"release");
    }
}

fn redacted_owner_phase(directory: &Path, id: &InstanceId) -> String {
    let record = std::fs::read(
        directory
            .join("process-owners")
            .join(&id.0)
            .join("owner.json"),
    )
    .ok()
    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    match record {
        Some(record) => format!(
            "phase={} pid={:?}",
            record["phase"]["state"].as_str().unwrap_or("unavailable"),
            record["phase"]["pid"].as_u64()
        ),
        None => "owner-record-unavailable".into(),
    }
}

#[tokio::test]
async fn cancellation_of_start_preserves_the_owned_launch_transaction() {
    let directory = tempfile::tempdir().unwrap();
    let launched = directory.path().join("helper-started");
    let release = directory.path().join("release-helper");
    let released = directory.path().join("helper-released");
    // The guard exists before the launch; unwinding cannot leave our owned
    // wrapper gated forever. It signals a file, never an unverified PID.
    let _release_on_failure = ReleaseOwnedHelper(release.clone());
    let wrapper = directory.path().join("delayed-bun");
    // One shared, already-launched wrapper (#582): it finds this test's
    // marker files beside the link it was started as, so the 15-second wait
    // for `helper-started` no longer includes macOS assessing a new file.
    first_launch::install_script(
        &wrapper,
        &format!(
            "#!/bin/sh\ndir=${{0%/*}}\ntouch \"$dir/helper-started\"\ndeadline=$(( $(date +%s) + 15 ))\nwhile [ ! -f \"$dir/release-helper\" ]; do [ $(date +%s) -lt $deadline ] || exit 71; sleep 0.05; done\ntouch \"$dir/helper-released\"\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_bun")
        ),
    );
    // The wrapper ends by exec'ing `bun`, inside the 15-second wait too.
    first_launch_bun();
    let grill = ProcessGrill::with_owner(directory.path().to_path_buf(), wrapper);
    let id = InstanceId("default__cancelled-caller-0".into());
    grill.create(&id, &spec("sleep 30")).await.unwrap();
    let began = tokio::time::Instant::now();
    let mut starting = tokio::spawn({
        let grill = grill.clone();
        let id = id.clone();
        async move { grill.start(&id).await }
    });
    let ready = tokio::time::timeout(Duration::from_secs(15), async {
        let mut poll = tokio::time::interval(Duration::from_millis(10));
        loop {
            if launched.exists() { break; }
            tokio::select! {
                result = &mut starting => panic!("start completed before helper acknowledgement: {result:?}"),
                _ = poll.tick() => {}
            }
        }
    }).await;
    if ready.is_err() {
        starting.abort();
        let canceled = starting.await;
        panic!(
            "owned-helper phase=started elapsed={:?} started={} released={} task={canceled:?} {}",
            began.elapsed(),
            launched.exists(),
            released.exists(),
            redacted_owner_phase(directory.path(), &id)
        );
    }
    assert!(
        !released.exists(),
        "helper passed the gate before cancellation"
    );
    starting.abort();
    assert!(starting.await.unwrap_err().is_cancelled());
    std::fs::write(&release, b"release").unwrap();
    let observed_release = tokio::time::timeout(Duration::from_secs(15), async {
        while !released.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        observed_release.is_ok(),
        "owned-helper phase=released elapsed={:?} started={} released={} {}",
        began.elapsed(),
        launched.exists(),
        released.exists(),
        redacted_owner_phase(directory.path(), &id)
    );
    let recovered = runtime(directory.path());
    let recovered_running = tokio::time::timeout(Duration::from_secs(15), async {
        while !matches!(recovered.state(&id).await, Ok(ContainerState::Running)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if recovered_running.is_err() {
        // Ask the authenticated recovered runtime to clean up; never signal
        // the informational pid from our redacted diagnostic record.
        let cleanup = tokio::time::timeout(Duration::from_secs(2), recovered.kill(&id)).await;
        panic!(
            "owned-helper phase=recovered-running elapsed={:?} started={} released={} cleanup={cleanup:?} {}",
            began.elapsed(),
            launched.exists(),
            released.exists(),
            redacted_owner_phase(directory.path(), &id)
        );
    }
    recovered.kill(&id).await.unwrap();
    stopped(&recovered, &id).await;
}

#[tokio::test]
async fn recovery_finishes_socket_cleanup_only_after_durable_absence_proof() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let release = directory.path().join("release");
    let id = InstanceId("default__retiring-0".into());
    let grill = runtime(directory.path());
    grill.create(&id, &spec(&format!(
        "n=0; while [ ! -f '{}' ] && [ $n -lt 200 ]; do sleep 0.05; n=$((n+1)); done; exit 17", release.display()
    ))).await.unwrap();
    grill.start(&id).await.unwrap();
    let record_path = directory
        .path()
        .join("process-owners")
        .join(&id.0)
        .join("owner.json");
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    let socket_directory = std::path::PathBuf::from(format!(
        "/tmp/rbp-{}-{}",
        nix::unistd::geteuid(),
        record["nonce"].as_str().unwrap()
    ));
    // Fail the owner's private-directory validation after execution. This
    // preserves Retiring proof but prevents the final cleanup acknowledgement.
    std::fs::set_permissions(&socket_directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    std::fs::write(release, "release").unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
            if record["phase"]["state"] == "retiring" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let recovered = runtime(directory.path());
    assert!(recovered.state(&id).await.is_err());
    std::fs::set_permissions(&socket_directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Stopped);
    assert_eq!(recovered.exit_code(&id).await.unwrap(), Some(17));
    assert!(!socket_directory.exists());
}

#[tokio::test]
async fn failed_first_preparation_never_publishes_an_incomplete_instance() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__oversized-0".into());
    assert!(
        grill
            .create(&id, &spec(&"x".repeat(1024 * 1024)))
            .await
            .is_err()
    );
    assert!(
        !directory.path().join("process-owners").join(&id.0).exists(),
        "failed preparation published an instance without durable intent"
    );
    grill.create(&id, &spec("exit 0")).await.unwrap();
    grill.kill(&id).await.unwrap();
}

#[tokio::test]
async fn owner_reaping_survives_parent_exec() {
    use std::os::unix::process::CommandExt;
    const PHASE: &str = "RELIABURGER_OWNER_REEXEC_PHASE";
    const DIRECTORY: &str = "RELIABURGER_OWNER_REEXEC_DIRECTORY";
    let Some(phase) = std::env::var_os(PHASE) else {
        let directory = tempfile::tempdir().unwrap();
        // The child starts a `bun` owner inside the 45 s below.
        first_launch_bun();
        let output = tokio::time::timeout(
            Duration::from_secs(45),
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "owner_reaping_survives_parent_exec",
                    "--nocapture",
                ])
                .env(PHASE, "start")
                .env(DIRECTORY, directory.path())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "child fixture failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let directory = std::path::PathBuf::from(std::env::var_os(DIRECTORY).unwrap());
    let grill = runtime(&directory);
    let id = InstanceId("default__reexec-0".into());
    if phase == "start" {
        grill.create(&id, &spec("sleep 30")).await.unwrap();
        grill.start(&id).await.unwrap();
        let error = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "owner_reaping_survives_parent_exec",
                "--nocapture",
            ])
            .env(PHASE, "recovered")
            .exec();
        panic!("fixture exec failed: {error}");
    }
    assert_eq!(phase, "recovered");
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    // The exec discarded the original Tokio child waiter. A durable owner
    // must not become an unreaped child of the replacement runtime.
    assert_eq!(
        nix::sys::wait::waitpid(
            nix::unistd::Pid::from_raw(-1),
            Some(nix::sys::wait::WaitPidFlag::WNOHANG)
        ),
        Err(nix::errno::Errno::ECHILD),
        "replacement runtime inherited an unreaped helper"
    );
}

#[tokio::test]
async fn inventory_finds_prepared_live_and_completed_unrecorded_launches() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    assert!(grill.launch_inventory().await.unwrap().unwrap().is_empty());
    for name in ["prepared", "live", "completed"] {
        let id = InstanceId(format!("default__{name}-0"));
        grill
            .create(
                &id,
                &spec(if name == "live" {
                    "sleep 30"
                } else {
                    "exit 19"
                }),
            )
            .await
            .unwrap();
        if name != "prepared" {
            grill.start(&id).await.unwrap();
        }
        if name == "completed" {
            stopped(&grill, &id).await;
        }
    }
    let result = runtime(directory.path()).launch_inventory().await;
    grill
        .kill(&InstanceId("default__live-0".into()))
        .await
        .unwrap();
    stopped(&grill, &InstanceId("default__live-0".into())).await;
    let inventory = result.unwrap().unwrap();
    assert_eq!(
        inventory
            .iter()
            .map(|entry| entry.instance_id.0.as_str())
            .collect::<Vec<_>>(),
        [
            "default__completed-0",
            "default__live-0",
            "default__prepared-0"
        ]
    );
    assert_eq!(inventory[1].spec, spec("sleep 30"));
}

#[tokio::test]
async fn inventory_refuses_damaged_or_unexpected_published_entries() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__valid-0".into());
    grill.create(&id, &spec("exit 0")).await.unwrap();
    let root = directory.path().join("process-owners");
    // A staged intent cannot execute and is not a published generation.
    std::fs::create_dir(root.join(".preparing-abandoned")).unwrap();
    assert_eq!(grill.launch_inventory().await.unwrap().unwrap().len(), 1);
    std::fs::write(root.join("unexpected"), b"bad").unwrap();
    assert!(grill.launch_inventory().await.is_err());
    std::fs::remove_file(root.join("unexpected")).unwrap();
    std::fs::write(root.join(&id.0).join("owner.json"), b"bad").unwrap();
    assert!(grill.launch_inventory().await.is_err());
}

fn recovery_agent(directory: &Path) -> reliaburger::bun::agent::BunAgent<ProcessGrill> {
    let (_, receiver) = tokio::sync::mpsc::channel(8);
    let mut agent = reliaburger::bun::agent::BunAgent::new(
        runtime(directory),
        reliaburger::grill::PortAllocator::new(30000, 30100),
        receiver,
        tokio_util::sync::CancellationToken::new(),
    );
    agent.set_records_dir(directory.to_path_buf());
    agent.set_volumes_dir(directory.join("volumes"));
    agent
}

#[tokio::test]
async fn agent_retires_launches_that_have_no_adoption_record() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let live = InstanceId("default__orphan-0".into());
    let prepared = InstanceId("default__orphan-init-0".into());
    for id in [&live, &prepared] {
        grill.create(id, &spec("sleep 30")).await.unwrap();
    }
    grill.start(&live).await.unwrap();
    let result = recovery_agent(directory.path())
        .adopt_recorded_instances()
        .await;
    // The runtime forgets only a generation that has retired, so the
    // journals going is the proof that neither launch can still run (#738).
    owners_forgotten(directory.path(), &[&live.0, &prepared.0]).await;
    assert_eq!(result.unwrap(), 0);
}

#[tokio::test]
async fn agent_preflights_all_launch_intents_before_retiring_any() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let live = InstanceId("default__live-0".into());
    grill.create(&live, &spec("sleep 30")).await.unwrap();
    grill.start(&live).await.unwrap();
    let bad = InstanceId("default__broken-0".into());
    grill.create(&bad, &spec("exit 0")).await.unwrap();
    std::fs::write(
        directory
            .path()
            .join("process-owners")
            .join(&bad.0)
            .join("owner.json"),
        b"bad",
    )
    .unwrap();
    let result = recovery_agent(directory.path())
        .adopt_recorded_instances()
        .await;
    let state = grill.state(&live).await;
    grill.kill(&live).await.unwrap();
    stopped(&grill, &live).await;
    assert!(result.is_err());
    assert_eq!(state.unwrap(), ContainerState::Running);
}

#[derive(Debug, Clone, Copy)]
enum QueuedMutation {
    Start,
    Stop,
    Kill,
    Create,
}

async fn cancelled_queued_mutation_preserves_successor(mutation: QueuedMutation) {
    use reliaburger::grill::process_owner;
    use ring::rand::SecureRandom;
    use std::future::Future;
    use std::task::Poll;

    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__queued-0".into());
    let marker = directory.path().join("unexpected-execution");
    grill
        .create(&id, &spec(&format!("touch '{}'", marker.display())))
        .await
        .unwrap();
    if matches!(mutation, QueuedMutation::Create) {
        grill.kill(&id).await.unwrap();
    }
    let owner_directory = directory.path().join("process-owners").join(&id.0);
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(owner_directory.join("client.lock"))
        .unwrap();
    let lock =
        reliaburger::file_lock::FileLock::lock_within(lock, Duration::from_secs(10)).unwrap();
    let stale_spec = spec("exit 42");
    let mut operation: std::pin::Pin<
        Box<dyn Future<Output = Result<(), reliaburger::grill::GrillError>> + Send + '_>,
    > = match mutation {
        QueuedMutation::Start => Box::pin(grill.start(&id)),
        QueuedMutation::Stop => Box::pin(grill.stop(&id)),
        QueuedMutation::Kill => Box::pin(grill.kill(&id)),
        QueuedMutation::Create => Box::pin(grill.create(&id, &stale_spec)),
    };
    // Poll exactly once while the operation lock forbids mutation. Dropping
    // the caller leaves any already queued blocking mutation alive.
    std::future::poll_fn(|cx| {
        assert!(operation.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    drop(operation);
    let read_record = || -> process_owner::OwnerRecord {
        serde_json::from_slice(&std::fs::read(owner_directory.join("owner.json")).unwrap()).unwrap()
    };
    let persist_record = |record: &process_owner::OwnerRecord| {
        use std::os::unix::fs::PermissionsExt;
        let mut temporary = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o600))
            .tempfile_in(&owner_directory)
            .unwrap();
        serde_json::to_writer(temporary.as_file_mut(), record).unwrap();
        temporary.as_file().sync_all().unwrap();
        temporary
            .persist(owner_directory.join("owner.json"))
            .unwrap();
        std::fs::File::open(&owner_directory)
            .unwrap()
            .sync_all()
            .unwrap();
    };
    // Model the exclusive lock holder committing cancellation and a successor
    // before the cancelled caller's queued mutation acquires that same lock.
    let mut record = read_record();
    record.phase = process_owner::OwnerPhase::Cancelled;
    persist_record(&record);
    let mut nonce = [0u8; 16];
    ring::rand::SystemRandom::new().fill(&mut nonce).unwrap();
    record.nonce = hex::encode(nonce);
    record.phase = if matches!(mutation, QueuedMutation::Create) {
        process_owner::OwnerPhase::Retired {
            exit_code: Some(37),
        }
    } else {
        process_owner::OwnerPhase::Prepared
    };
    persist_record(&record);
    let expected = serde_json::to_value(&record).unwrap();
    drop(lock);
    // Wait for the cancelled caller's blocking work to finish instead of
    // watching a fixed window. A queued mutation holds its in-flight count
    // until it returns, and the broken implementation changes the record
    // (start waits for its owner to run) before returning. The ceiling only
    // turns a wedged operation into a failure.
    tokio::time::timeout(Duration::from_secs(60), async {
        while grill.owner_operations_in_flight() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cancelled caller's queued work never finished");
    let changed = serde_json::to_value(read_record()).unwrap() != expected || marker.exists();
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert!(
        !changed,
        "cancelled {mutation:?} changed a successor generation"
    );
}

#[tokio::test]
async fn cancelled_queued_start_cannot_activate_a_successor_generation() {
    cancelled_queued_mutation_preserves_successor(QueuedMutation::Start).await;
}

#[tokio::test]
async fn cancelled_queued_stop_cannot_cancel_a_successor_generation() {
    cancelled_queued_mutation_preserves_successor(QueuedMutation::Stop).await;
}

#[tokio::test]
async fn cancelled_queued_kill_cannot_cancel_a_successor_generation() {
    cancelled_queued_mutation_preserves_successor(QueuedMutation::Kill).await;
}

#[tokio::test]
async fn cancelled_queued_create_cannot_overwrite_a_successor_outcome() {
    cancelled_queued_mutation_preserves_successor(QueuedMutation::Create).await;
}

async fn read_exec_pid(path: &Path) -> u32 {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(value) = tokio::fs::read_to_string(path).await
                && let Ok(pid) = value.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

/// Whether `pid` goes within thirty seconds. A hang guard: a killed process
/// goes in milliseconds, but a busy host can take a while to reap it, and
/// every caller asserts that it goes (#2955).
async fn exec_process_is_gone(pid: u32) -> bool {
    tokio::time::timeout(Duration::from_secs(30), async {
        while reliaburger::grill::records::process_start_time(pid).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

async fn interrupted_exec_is_retired(cancel_caller: bool) {
    let directory = tempfile::tempdir().unwrap();
    let grill = std::sync::Arc::new(runtime(directory.path()));
    let id = InstanceId("default__exec-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let marker = directory.path().join("exec-pid");
    let command = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!("echo $$ > '{}'; exec sleep 60", marker.display()),
    ];
    let task = {
        let grill = grill.clone();
        let id = id.clone();
        tokio::spawn(async move { grill.exec(&id, &command).await })
    };
    let pid = read_exec_pid(&marker).await;
    if cancel_caller {
        task.abort();
    } else {
        grill.kill(&id).await.unwrap();
    }
    let gone = exec_process_is_gone(pid).await;
    if !gone {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    task.abort();
    let _ = task.await;
    if cancel_caller {
        grill.kill(&id).await.unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(grill.state(&id).await, Ok(ContainerState::Stopped)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if result.is_err() {
        let owner_dir = directory.path().join("process-owners").join(&id.0);
        for entry in std::fs::read_dir(&owner_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                eprintln!(
                    "aux {:?}: {:?}, log {:?}",
                    path,
                    std::fs::read_to_string(path.join("owner.json")),
                    std::fs::read_to_string(path.join("owner.log"))
                );
            } else {
                eprintln!("file {:?}: {:?}", path, std::fs::read_to_string(&path));
            }
        }
    }
    assert!(result.is_ok(), "parent did not retire");
    assert!(
        gone,
        "exec subprocess survived cancellation or confirmed workload retirement"
    );
}

#[tokio::test]
async fn cancelled_exec_retires_its_process() {
    interrupted_exec_is_retired(true).await;
}

#[tokio::test]
async fn workload_retirement_waits_for_exec_processes() {
    interrupted_exec_is_retired(false).await;
}

#[tokio::test]
async fn exec_returns_output_only_after_retiring_surviving_children() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__exec-output-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let marker = directory.path().join("child-pid");
    let command = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!(
            "sleep 60 & echo $! > '{}'; printf stdout; printf stderr >&2; exit 7",
            marker.display()
        ),
    ];
    let output = grill.exec(&id, &command).await;
    let pid = read_exec_pid(&marker).await;
    let gone = exec_process_is_gone(pid).await;
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    // D34: the command's own exit code comes back with its output.
    assert_eq!(
        output.unwrap(),
        reliaburger::grill::ExecOutput {
            output: "stdout\nstderr".into(),
            exit_code: 7,
            start_failure: None,
        }
    );
    assert!(gone, "exec returned while its descendant remained");
}

/// runc 1.3.0–1.3.5 can miss its command's `SIGCHLD` and wait for ever with
/// the command a zombie under it (#2881, runc#5208). A stand-in `runc`
/// that never reaps: its command exits with 3 a moment after it has become
/// `sleep`, which never waits. The owner sees the zombie, kills the stand-in
/// and answers with the command's exit and the output so far, in seconds
/// rather than when `sleep` ends.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_exec_whose_runc_misses_the_commands_exit_answers_with_that_exit() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let bin = directory.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let runc = bin.join("runc");
    std::fs::write(
        &runc,
        "#!/bin/sh\nprintf started\n(sleep 0.3; printf ' finished'; exit 3) &\nexec sleep 60\n",
    )
    .unwrap();
    std::fs::set_permissions(&runc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__exec-missed-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let command: Vec<String> = [
        runc.to_str().unwrap(),
        "--root",
        "/state",
        "exec",
        "--",
        "app",
        "true",
    ]
    .map(String::from)
    .to_vec();
    let started = std::time::Instant::now();
    let output = tokio::time::timeout(Duration::from_secs(20), grill.exec(&id, &command)).await;
    let took = started.elapsed();
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert_eq!(
        output
            .expect("the exec hung behind its stand-in runc")
            .unwrap(),
        reliaburger::grill::ExecOutput {
            output: "started finished".into(),
            exit_code: 3,
            start_failure: None,
        }
    );
    assert!(took < Duration::from_secs(15), "took {took:?}");
}

#[tokio::test]
async fn exec_rejects_empty_commands_and_cuts_excessive_output() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__exec-limits-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let empty = grill.exec(&id, &[]).await;
    let oversized_request = grill
        .exec(&id, &["/bin/echo".into(), "x".repeat(64 * 1024)])
        .await;
    let long_request = grill
        .exec(&id, &["/bin/echo".into(), "x".repeat(2048)])
        .await;
    let oversized = grill
        .exec(
            &id,
            &[
                "/bin/sh".into(),
                "-c".into(),
                "head -c 1048577 /dev/zero".into(),
            ],
        )
        .await;
    let following = grill
        .exec(&id, &["/bin/echo".into(), "still-running".into()])
        .await;
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert!(empty.unwrap_err().to_string().contains("no exec command"));
    assert!(
        oversized_request
            .unwrap_err()
            .to_string()
            .contains("request exceeds")
    );
    assert_eq!(
        long_request.unwrap().output,
        format!("{}\n", "x".repeat(2048))
    );
    // Past 1 MiB the output is cut, not refused (#2392).
    let oversized = oversized.unwrap();
    assert_eq!(oversized.exit_code, 0);
    assert!(oversized.output.ends_with(CUT_MARKER), "not cut");
    assert_eq!(following.unwrap().output, "still-running\n");
}

/// What an exec's output ends with once it's been cut at 1 MiB.
const CUT_MARKER: &str = "[output cut at 1 MiB]\n";
const MEBIBYTE: usize = 1024 * 1024;

/// #2392: a command that prints 4 MiB gets its first mebibyte back, and a
/// marker saying the rest was cut, instead of an error and nothing.
#[tokio::test]
async fn exec_output_past_the_limit_is_cut_and_the_first_mebibyte_returned() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__exec-cut-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let result = grill
        .exec(
            &id,
            &[
                "/bin/sh".into(),
                "-c".into(),
                "head -c 4194304 /dev/zero | tr '\\0' 'a'".into(),
            ],
        )
        .await;
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    let result = result.unwrap();
    assert_eq!(result.exit_code, 0);
    let output = result.output;
    assert!(output.len() > MEBIBYTE, "{} bytes", output.len());
    assert!(
        output.len() <= MEBIBYTE + 1 + CUT_MARKER.len(),
        "{} bytes",
        output.len()
    );
    assert!(output.ends_with(CUT_MARKER), "{:?}", &output[MEBIBYTE..]);
    assert!(output[..MEBIBYTE].bytes().all(|byte| byte == b'a'));
}

/// The largest `output.stdout` of any exec helper under `owners`.
fn largest_exec_output(owners: &Path) -> u64 {
    let Ok(instances) = std::fs::read_dir(owners) else {
        return 0;
    };
    let mut largest = 0;
    for instance in instances.filter_map(Result::ok) {
        let Ok(helpers) = std::fs::read_dir(instance.path()) else {
            continue;
        };
        for helper in helpers.filter_map(Result::ok) {
            if let Ok(metadata) = std::fs::metadata(helper.path().join("output.stdout")) {
                largest = largest.max(metadata.len());
            }
        }
    }
    largest
}

/// #2392: the cap holds while the command runs, not only when its output
/// is read back, so a chatty command can't fill the node's disk.
#[tokio::test]
async fn exec_output_file_never_grows_past_its_limit() {
    let directory = tempfile::tempdir().unwrap();
    let grill = std::sync::Arc::new(runtime(directory.path()));
    let id = InstanceId("default__exec-disk-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let task = {
        let grill = grill.clone();
        let id = id.clone();
        tokio::spawn(async move {
            let command = "yes & writer=$!; sleep 2; kill $writer".to_string();
            tokio::time::timeout(
                Duration::from_secs(10),
                grill.exec(&id, &["/bin/sh".into(), "-c".into(), command]),
            )
            .await
        })
    };
    let owners = directory.path().join("process-owners");
    let mut largest = 0;
    while !task.is_finished() {
        largest = largest.max(largest_exec_output(&owners));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let result = task.await.unwrap();
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert!(
        largest <= 2 * MEBIBYTE as u64,
        "output.stdout reached {largest} bytes"
    );
    let output = result.expect("exec timed out").unwrap().output;
    assert!(output.ends_with(CUT_MARKER), "not cut");
}

/// `voluntary_ctxt_switches` of `pid`: how many times it has gone to sleep.
#[cfg(target_os = "linux")]
fn voluntary_switches(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// #2447: an owner whose workload is idle sleeps until something happens,
/// rather than waking a hundred times a second to look.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_idle_owner_does_not_wake_on_a_timer() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__idle-owner-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let (record, _) = owner_file(directory.path(), &id);
    let record: serde_json::Value = serde_json::from_str(&record).unwrap();
    let workload = record["phase"]["pid"].as_u64().unwrap();
    // The workload is the owner's child: field 4 of its stat, after the
    // parenthesised name.
    let stat = std::fs::read_to_string(format!("/proc/{workload}/stat")).unwrap();
    let owner: u32 = stat[stat.rfind(')').unwrap() + 1..]
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    // Let the start's own traffic settle first: until the owner sleeps
    // through 300 ms, which an idle owner does at once and a busy host only
    // puts off. A fixed 500 ms counted a slow start's traffic as wake-ups
    // (#2955). An owner on a 10 ms tick never settles, so the wait gives up
    // and the count below catches it.
    let settling = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut last = voluntary_switches(owner);
    while tokio::time::Instant::now() < settling {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = voluntary_switches(owner);
        if now == last {
            break;
        }
        last = now;
    }
    let before = voluntary_switches(owner);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let woken = voluntary_switches(owner) - before;
    // What one owner costs in memory, for the design doc's per-app figure.
    let memory = std::fs::read_to_string(format!("/proc/{owner}/smaps_rollup")).unwrap_or_default();
    let proportional = memory.lines().find(|line| line.starts_with("Pss:"));
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    eprintln!("the idle owner woke {woken} times in 2 s; {proportional:?}");
    assert!(woken < 40, "the idle owner woke {woken} times in 2 s");
}

/// #2447: an owner that sleeps until something happens still sees its
/// workload exit at once.
#[tokio::test]
async fn an_owner_sees_its_workload_exit_promptly() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__prompt-exit-0".into());
    grill.create(&id, &spec("sleep 1")).await.unwrap();
    grill.start(&id).await.unwrap();
    let host = host_lateness::HostLateness::start();
    let started = std::time::Instant::now();
    stopped(&grill, &id).await;
    let took = started.elapsed();
    let lateness = host.worst();
    // One second of sleep, then the exit. An owner that missed it would see
    // it at its 5 s safety-net wait at the soonest, so the bound stays under
    // that, plus however late a busy host ran a thread meanwhile (#2955).
    assert!(
        took < Duration::from_millis(4500) + lateness,
        "exit seen after {took:?}, with the host up to {lateness:?} late"
    );
}

#[tokio::test]
async fn killed_exec_caller_closes_ownership_without_stopping_application() {
    const DIRECTORY: &str = "RELIABURGER_EXEC_CALLER_DIRECTORY";
    let id = InstanceId("default__exec-crash-0".into());
    if let Some(path) = std::env::var_os(DIRECTORY) {
        let directory = std::path::PathBuf::from(path);
        let grill = runtime(&directory);
        let command = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "echo $$ > '{}'; exec sleep 60",
                directory.join("exec-pid").display()
            ),
        ];
        let _ = grill.exec(&id, &command).await;
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let mut caller = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "killed_exec_caller_closes_ownership_without_stopping_application",
            "--nocapture",
        ])
        .env(DIRECTORY, directory.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = read_exec_pid(&directory.path().join("exec-pid")).await;
    caller.kill().await.unwrap();
    let gone = exec_process_is_gone(pid).await;
    let main_state = grill.state(&id).await;
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert!(gone, "exec escaped actual caller SIGKILL");
    assert_eq!(main_state.unwrap(), ContainerState::Running);
}

#[tokio::test]
async fn lost_exec_owner_keeps_application_retirement_unconfirmed() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__exec-owner-loss-0".into());
    let release = directory.path().join("release");
    let owner_pid = directory.path().join("owner-pid");
    grill
        .create(
            &id,
            &spec(&format!(
                "echo $PPID > '{}'; while [ ! -f '{}' ]; do sleep 0.01; done",
                owner_pid.display(),
                release.display()
            )),
        )
        .await
        .unwrap();
    grill.start(&id).await.unwrap();
    let parent_owner = read_exec_pid(&owner_pid).await;
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        grill.exec(
            &id,
            &[
                "/bin/sh".into(),
                "-c".into(),
                "kill -KILL \"$PPID\"; exit 0".into(),
            ],
        ),
    )
    .await
    .unwrap();
    std::fs::write(&release, "exit").unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let state = grill.state(&id).await;
    let parent_dir = directory.path().join("process-owners").join(&id.0);
    // Fault-injection cleanup: this fixture's retained helper deliberately
    // cannot certify absence after its auxiliary owner was killed. The
    // contract is the durable record, not the helper's lifetime: an owner
    // that has already exited (#335) must still have left it unconfirmed,
    // which the record read after its death shows.
    match nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(parent_owner as i32),
        nix::sys::signal::Signal::SIGKILL,
    ) {
        Ok(()) => {}
        Err(nix::errno::Errno::ESRCH) => eprintln!(
            "parent owner had already exited; its log: {:?}",
            std::fs::read_to_string(parent_dir.join("owner.log"))
        ),
        Err(error) => panic!("cannot kill the parent owner: {error}"),
    }
    assert!(
        exec_process_is_gone(parent_owner).await,
        "parent owner survived SIGKILL"
    );
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(parent_dir.join("owner.json")).unwrap()).unwrap();
    for path in std::iter::once(parent_dir.clone()).chain(
        std::fs::read_dir(&parent_dir)
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_dir()),
    ) {
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path.join("owner.json")).unwrap()).unwrap();
        let socket_directory = std::path::PathBuf::from(format!(
            "/tmp/rbp-{}-{}",
            nix::unistd::geteuid(),
            record["nonce"].as_str().unwrap()
        ));
        let _ = std::fs::remove_file(socket_directory.join("control.sock"));
        let _ = std::fs::remove_dir(socket_directory);
    }
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("without retirement proof")
    );
    assert!(!matches!(state, Ok(ContainerState::Stopped)));
    assert_eq!(record["phase"]["state"], "running");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn exec_owner_can_launch_after_its_binary_has_been_unlinked() {
    let directory = tempfile::tempdir().unwrap();
    let executable = directory.path().join("bun-old");
    tokio::fs::copy(env!("CARGO_BIN_EXE_bun"), &executable)
        .await
        .unwrap();
    let grill = ProcessGrill::with_owner(directory.path().join("logs"), executable.clone());
    let id = InstanceId("default__exec-old-binary-0".into());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    tokio::fs::remove_file(executable).await.unwrap();
    let result = grill
        .exec(&id, &["/bin/echo".into(), "mapped-image".into()])
        .await;
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert_eq!(result.unwrap().output, "mapped-image\n");
}

/// A variable in this test process that host commands must not inherit
/// (nextest sets `CARGO_*`).
fn private_variable() -> String {
    std::env::vars_os()
        .filter_map(|(key, _)| key.into_string().ok())
        .find(|key| !reliaburger::grill::process::inherited_by_host_commands(key))
        .expect("the test environment has a variable outside the allowlist")
}

/// A directory holding an executable `rb-exec-tool` that prints `found`.
fn tool_directory(root: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let directory = root.join("tools");
    std::fs::create_dir(&directory).unwrap();
    let tool = directory.join("rb-exec-tool");
    std::fs::write(&tool, "#!/bin/sh\nprintf found\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    directory
}

#[tokio::test]
async fn exec_runs_with_the_workloads_environment_and_none_of_buns() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let id = InstanceId("default__exec-env-0".into());
    let tools = tool_directory(directory.path());
    let mut workload = spec("sleep 60");
    workload.process.env = vec![
        "JOB=1".into(),
        format!("PATH={}:/usr/bin:/bin", tools.display()),
    ];
    grill.create(&id, &workload).await.unwrap();
    grill.start(&id).await.unwrap();
    let env = grill.exec(&id, &["/usr/bin/env".into()]).await;
    let resolved = grill.exec(&id, &["rb-exec-tool".into()]).await;
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    let env = env.unwrap().output;
    let lines: Vec<&str> = env.lines().collect();
    assert!(lines.contains(&"JOB=1"), "{env}");
    assert!(
        lines.contains(&format!("PATH={}:/usr/bin:/bin", tools.display()).as_str()),
        "{env}"
    );
    if let Ok(home) = std::env::var("HOME") {
        assert!(lines.contains(&format!("HOME={home}").as_str()), "{env}");
    }
    let private = private_variable();
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with(&format!("{private}="))),
        "{private} leaked: {env}"
    );
    assert_eq!(resolved.unwrap().output, "found");
}

/// An agent with a durable process runtime and records under `directory`,
/// its loop running, and the sender that commands it.
/// A running agent over the owned process runtime that allows `script`
/// apps (`/bin/sh`) and `exec` apps of `binaries`.
fn running_agent(
    directory: &Path,
    binaries: &[&Path],
) -> (
    tokio::sync::mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<()>,
) {
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    let shutdown = tokio_util::sync::CancellationToken::new();
    let mut agent = reliaburger::bun::agent::BunAgent::new(
        runtime(directory),
        reliaburger::grill::PortAllocator::new(30000, 30100),
        receiver,
        shutdown.clone(),
    );
    agent.set_records_dir(directory.to_path_buf());
    agent.set_volumes_dir(directory.join("volumes"));
    agent.set_perimeter_enabled(false);
    let mut allowed_binaries = vec![std::path::PathBuf::from("/bin/sh")];
    allowed_binaries.extend(binaries.iter().map(|binary| binary.to_path_buf()));
    agent.set_process_config(
        reliaburger::config::process_workloads::ProcessWorkloadsConfig {
            allowed_binaries,
            mount_isolation: false,
        },
    );
    let task = tokio::spawn(async move { agent.run().await });
    (sender, shutdown, task)
}

async fn deploy(
    sender: &tokio::sync::mpsc::Sender<reliaburger::bun::agent::AgentCommand>,
    toml: &str,
) {
    use reliaburger::bun::agent::{AgentCommand, ApplyEvent};
    let (events, mut received) = tokio::sync::mpsc::channel(64);
    sender
        .send(AgentCommand::Deploy {
            config: reliaburger::config::Config::parse(toml).unwrap(),
            events,
        })
        .await
        .unwrap();
    let mut last = None;
    while let Some(event) = received.recv().await {
        last = Some(event);
    }
    assert!(
        matches!(last, Some(ApplyEvent::Complete { .. })),
        "deploy failed: {last:?}"
    );
}

/// The process runtime's ownership journal for `id`.
fn owner_directory(directory: &Path, id: &str) -> std::path::PathBuf {
    directory.join("process-owners").join(id)
}

/// Wait until the ownership journals of every one of `ids` are gone.
async fn owners_forgotten(directory: &Path, ids: &[&str]) {
    let gone = tokio::time::timeout(Duration::from_secs(15), async {
        while ids.iter().any(|id| owner_directory(directory, id).exists()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let kept: Vec<_> = ids
        .iter()
        .filter(|id| owner_directory(directory, id).exists())
        .collect();
    assert!(
        gone.is_ok(),
        "ownership journals outlived retirement: {kept:?}"
    );
}

const SLEEPER: &str = "script = 'sleep 60'\n";

#[tokio::test]
async fn deleting_an_app_removes_the_ownership_journal_of_every_instance() {
    let directory = tempfile::tempdir().unwrap();
    let (sender, shutdown, task) = running_agent(directory.path(), &[]);
    deploy(&sender, &format!("[app.web]\n{SLEEPER}replicas = 2\n")).await;
    let ids = ["default__web-0", "default__web-1"];
    assert!(
        ids.iter()
            .all(|id| owner_directory(directory.path(), id).is_dir())
    );

    let (response, retired) = tokio::sync::oneshot::channel();
    sender
        .send(reliaburger::bun::agent::AgentCommand::Retire {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), retired)
        .await
        .expect("retirement never finished")
        .unwrap()
        .unwrap();
    owners_forgotten(directory.path(), &ids).await;

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn deleting_an_app_removes_its_init_containers_journals_and_a_redeploy_runs_its_own() {
    let directory = tempfile::tempdir().unwrap();
    let (sender, shutdown, task) = running_agent(directory.path(), &[]);
    let app =
        format!("[app.web]\n{SLEEPER}[[app.web.init]]\ncommand = ['/bin/sh', '-c', 'exit 0']\n");
    deploy(&sender, &app).await;
    let init = "default__web-0__init-0";
    assert!(owner_directory(directory.path(), init).is_dir());

    let (response, retired) = tokio::sync::oneshot::channel();
    sender
        .send(reliaburger::bun::agent::AgentCommand::Retire {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), retired)
        .await
        .expect("retirement never finished")
        .unwrap()
        .unwrap();
    // The redeploy reuses the initialiser's identity straight away and
    // must still read its own exit code (#850).
    deploy(&sender, &app).await;
    assert!(
        owner_directory(directory.path(), init).is_dir(),
        "the redeploy's initialiser lost its journal"
    );

    let (response, retired) = tokio::sync::oneshot::channel();
    sender
        .send(reliaburger::bun::agent::AgentCommand::Retire {
            app_name: "web".into(),
            namespace: "default".into(),
            response,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), retired)
        .await
        .expect("retirement never finished")
        .unwrap()
        .unwrap();
    owners_forgotten(directory.path(), &["default__web-0", init]).await;

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn scaling_down_removes_the_ownership_journals_of_retired_instances() {
    let directory = tempfile::tempdir().unwrap();
    let (sender, shutdown, task) = running_agent(directory.path(), &[]);
    deploy(&sender, &format!("[app.web]\n{SLEEPER}replicas = 3\n")).await;
    // A smaller share of the same version retires only the replicas that
    // leave it; `web-0` stays as it was (#1111).
    let retired = ["default__web-1", "default__web-2"];
    deploy(&sender, &format!("[app.web]\n{SLEEPER}replicas = 1\n")).await;
    owners_forgotten(directory.path(), &retired).await;
    let kept: Vec<String> = std::fs::read_dir(directory.path().join("process-owners"))
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.starts_with("default__web"))
        .collect();
    assert_eq!(
        kept,
        ["default__web-0"],
        "the remaining replica keeps its journal"
    );

    shutdown.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn restart_adoption_keeps_a_live_instances_journal_and_forgets_a_dead_ones() {
    let directory = tempfile::tempdir().unwrap();
    let (sender, _shutdown, task) = running_agent(directory.path(), &[]);
    deploy(
        &sender,
        &format!("[app.live]\n{SLEEPER}[app.dead]\n{SLEEPER}"),
    )
    .await;
    // The previous bun process goes away without stopping its workloads.
    task.abort();
    let _ = task.await;
    let grill = runtime(directory.path());
    let dead = InstanceId("default__dead-0".into());
    grill.kill(&dead).await.unwrap();
    stopped(&grill, &dead).await;

    let mut restarted = recovery_agent(directory.path());
    let adopted = restarted.adopt_recorded_instances().await;
    owners_forgotten(directory.path(), &[&dead.0]).await;
    // Give a wrong forget of the adopted instance the chance to land.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let live = InstanceId("default__live-0".into());
    let live_journal = owner_directory(directory.path(), &live.0).is_dir();
    let live_state = grill.state(&live).await;
    grill.kill(&live).await.unwrap();
    stopped(&grill, &live).await;
    assert_eq!(adopted.unwrap(), 1);
    assert!(live_journal, "the adopted instance lost its journal");
    assert_eq!(live_state.unwrap(), ContainerState::Running);
}

/// Kills whatever is left in a test's workload cgroup and removes it when
/// the test ends, pass or fail, so a failed run leaves no `sleep` behind.
struct WorkloadCgroup(std::path::PathBuf);

impl Drop for WorkloadCgroup {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("cgroup.kill"), "1");
        for _ in 0..200 {
            if std::fs::remove_dir(&self.0).is_ok() || !self.0.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // The app's directory, emptied of its instance's.
        if let Some(app) = self.0.parent() {
            let _ = std::fs::remove_dir(app);
        }
    }
}

fn process_alive(pid: u32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let reached = tokio::time::timeout(Duration::from_secs(15), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "never reached: {what}");
}

/// #3070, on a real cgroup v2 tree as root. `systemctl kill -s KILL
/// reliaburger` kills Bun and every process owner in Bun's unit together;
/// a host app's workload lives on in its own cgroup. The next Bun refused
/// that launch ("process owner died while its workload still runs") and
/// exited, and systemd restarted the node in a loop. Now startup kills the
/// workload through its cgroup, retires the instance so it starts again,
/// and starts. An OOM kill of the owner leaves the same state.
#[tokio::test]
#[ignore = "requires Linux root and cgroup v2 (RELIABURGER_CGROUP_TESTS=1); run with make test-linux"]
async fn cgroup_orphan_of_an_owner_killed_with_bun_is_killed_and_bun_starts() {
    assert!(
        std::env::var("RELIABURGER_CGROUP_TESTS").is_ok(),
        "run via `make test-linux` (needs RELIABURGER_CGROUP_TESTS=1)"
    );
    let directory = tempfile::tempdir().unwrap();
    let app = format!("orphan{}", std::process::id());
    let cgroup = WorkloadCgroup(
        Path::new("/sys/fs/cgroup/reliaburger/default")
            .join(&app)
            .join("0"),
    );
    let owner_marker = directory.path().join("owner-pid");
    let (sender, _shutdown, task) = running_agent(directory.path(), &[]);
    // The gate execs the script's shell, so `$PPID` is the owner. The
    // workload ignores its stop signal (an ignored signal stays ignored
    // across `exec`), so startup's graceful stop runs out its grace and
    // `cgroup.kill` finishes the job (#3086).
    deploy(
        &sender,
        &format!(
            "[app.{app}]\nscript = \"trap '' TERM; echo $PPID > {}; exec sleep 600\"\n",
            owner_marker.display()
        ),
    )
    .await;
    until("the owner's pid on disk", || {
        std::fs::read_to_string(&owner_marker).is_ok_and(|pid| pid.ends_with('\n'))
    })
    .await;
    let owner: u32 = std::fs::read_to_string(&owner_marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let members = std::fs::read_to_string(cgroup.0.join("cgroup.procs")).unwrap();
    let workload: u32 = members.lines().next().unwrap().trim().parse().unwrap();

    // Bun and the owner die together; the workload runs on.
    task.abort();
    let _ = task.await;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(owner as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    until("the owner's exit", || !process_alive(owner)).await;
    assert!(process_alive(workload), "the workload died with its owner");

    let mut agent = recovery_agent(directory.path());
    let events = std::sync::Arc::new(tokio::sync::RwLock::new(
        reliaburger::bun::events::EventStore::new(),
    ));
    agent.set_event_store(std::sync::Arc::clone(&events));
    let adopted = agent.adopt_recorded_instances().await;
    let workload_gone = !process_alive(workload);

    assert_eq!(adopted.unwrap(), 0, "Bun's startup refused");
    assert!(workload_gone, "the orphaned workload still runs");
    assert!(!cgroup.0.exists(), "the workload's cgroup was left behind");
    // The kill is a cluster event, not only a journal line (#3102).
    let recorded = events.read().await.recent(100, None, None);
    let orphan = recorded
        .iter()
        .find(|event| event.kind == reliaburger::bun::events::EventKind::OrphanedWorkload)
        .unwrap_or_else(|| panic!("no orphaned-workload event in {recorded:?}"));
    assert_eq!(orphan.app.as_deref(), Some(app.as_str()));
    assert_eq!(orphan.details["instance"], format!("default__{app}-0"));
    assert_eq!(orphan.details["outcome"], "killed");
    assert_eq!(orphan.details["stop"], "graceful");
    assert_eq!(orphan.details["process_group"], workload.to_string());
    let owners: Vec<_> = std::fs::read_dir(directory.path().join("process-owners"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(&app))
        .collect();
    owners_forgotten(
        directory.path(),
        &owners.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;
}

/// An executable script that exits at once, for a test to remove or make
/// unexecutable between `create` and `start` (#905).
fn installed_tool(directory: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let tool = directory.join("vanishing-tool");
    std::fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    tool
}

/// Why the runtime refused a launch, or a panic naming what it did instead.
fn refused(error: reliaburger::grill::GrillError) -> reliaburger::grill::LaunchProblem {
    match error.launch_problem() {
        Some(problem) => problem.clone(),
        None => panic!("expected a refused launch, got {error:?}"),
    }
}

/// #905: the binary passes `create`'s check, then disappears before the
/// owner gate's `exec`. The gate's ENOENT comes back through the owner's
/// record, so `start` reports "binary not found" and the generation retires.
#[tokio::test]
async fn an_owned_start_refuses_a_binary_deleted_before_exec_as_binary_not_found() {
    let directory = tempfile::tempdir().unwrap();
    let tool = installed_tool(directory.path());
    let id = InstanceId("default__vanishing-0".into());
    let grill = runtime(directory.path());
    let mut launch = spec("unused");
    launch.process.args = vec![tool.display().to_string()];
    grill.create(&id, &launch).await.unwrap();
    std::fs::remove_file(&tool).unwrap();

    let problem = refused(grill.start(&id).await.unwrap_err());
    assert_eq!(
        problem.to_string(),
        format!("binary not found: {}", tool.display())
    );
    stopped(&grill, &id).await;
}

/// #905: a binary that loses its execute bit before the gate's `exec` is
/// refused as "binary not executable".
#[tokio::test]
async fn an_owned_start_refuses_a_binary_made_unexecutable_before_exec() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let tool = installed_tool(directory.path());
    let id = InstanceId("default__unexecutable-0".into());
    let grill = runtime(directory.path());
    let mut launch = spec("unused");
    launch.process.args = vec![tool.display().to_string()];
    grill.create(&id, &launch).await.unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();

    let problem = refused(grill.start(&id).await.unwrap_err());
    assert_eq!(
        problem.to_string(),
        format!("binary not executable: {}", tool.display())
    );
    stopped(&grill, &id).await;
}

/// #905: a running app whose binary is deleted, and which then exits, fails
/// its restart at once with "binary not found" instead of spending its
/// restart budget and ending `Failed` without a reason.
#[tokio::test]
async fn a_restart_after_the_binary_vanished_ends_failed_with_binary_not_found() {
    let directory = tempfile::tempdir().unwrap();
    let tool = directory.path().join("self-deleting-tool");
    // It runs until the test has seen the deploy finish, then removes its
    // own name and exits, so the restart finds no binary. It used to sleep
    // one second instead, and a deploy that took longer than that to record
    // the running process failed with "runtime process identity is
    // unavailable" (#1130). A shared, already-launched script (#582) keeps
    // macOS's first-launch assessment out of the deploy as well.
    first_launch::install_script(
        &tool,
        "#!/bin/sh\ndir=${0%/*}\ndeadline=$(( $(date +%s) + 60 ))\nwhile [ ! -f \"$dir/vanish\" ]; do [ $(date +%s) -lt $deadline ] || exit 71; sleep 0.05; done\nrm -f \"$0\"\nexit 1\n",
    );
    let (sender, shutdown, task) = running_agent(directory.path(), &[&tool]);
    deploy(
        &sender,
        &format!("[app.ghost]\nexec = {:?}\n", tool.display().to_string()),
    )
    .await;
    std::fs::write(directory.path().join("vanish"), b"").unwrap();

    let reason = format!("binary not found: {}", tool.display());
    let failed = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (response, result) = tokio::sync::oneshot::channel();
            sender
                .send(reliaburger::bun::agent::AgentCommand::Status { response })
                .await
                .unwrap();
            let instances = result.await.unwrap();
            if let Some(ghost) = instances
                .into_iter()
                .find(|instance| instance.app_name == "ghost" && instance.state == "failed")
            {
                break ghost;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the restart never failed");
    shutdown.cancel();
    task.await.unwrap();
    assert_eq!(failed.reason.as_deref(), Some(reason.as_str()));
    assert_eq!(failed.restart_count, 1, "one attempt, not the whole budget");
}

/// An executor pool forgets each retired executor as it goes idle, so
/// several forgets of different generations run at once while the agent
/// reads the inventory. The forgets share one garbage directory, and each
/// sweeps the others' leftovers: one finishing another's deletion is not a
/// failure (#924). A spurious error left the mixed runtime's route and lock
/// files behind until the next restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_forgets_of_retired_generations_all_succeed() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(&directory.path().join("instances"));
    // Without the fix, one round failed about one run in six on macOS and
    // four rounds failed most runs.
    for round in 0..4 {
        let ids: Vec<_> = (0..16)
            .map(|index| InstanceId(format!("default__executor-{round}-{index}")))
            .collect();
        for id in &ids {
            grill.create(id, &spec("exit 0")).await.unwrap();
            grill.start(id).await.unwrap();
        }
        for id in &ids {
            stopped(&grill, id).await;
        }
        let forgets = ids.iter().map(|id| {
            let grill = grill.clone();
            let id = id.clone();
            tokio::spawn(async move { grill.forget_retired(&id).await })
        });
        // The agent reads the inventory meanwhile. A launch forgotten while
        // it reads has left, and is no reason to fail the read.
        let reader = grill.clone();
        let reads = tokio::spawn(async move {
            loop {
                if reader
                    .launch_inventory()
                    .await?
                    .unwrap_or_default()
                    .is_empty()
                {
                    return Ok::<_, reliaburger::grill::GrillError>(());
                }
            }
        });
        for (id, forget) in ids
            .iter()
            .zip(futures_util::future::join_all(forgets).await)
        {
            forget
                .unwrap()
                .unwrap_or_else(|error| panic!("{}: {error}", id.0));
        }
        reads.await.unwrap().unwrap();
    }
    let garbage = directory.path().join("instances/forgotten-process-owners");
    let kept: Vec<_> = std::fs::read_dir(&garbage)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(kept.is_empty(), "{kept:?}");
}

/// The values a launch gets that must not outlive it: one a secret provider
/// resolved and one decrypted from `ENC[...]`.
const PROVIDER_VALUE: &str = "provider-value-7f3a";
const DECRYPTED_VALUE: &str = "decrypted-value-91c2";

/// The spec the runtime gets: `spec(script)` with the resolved values.
fn resolved_spec(script: &str) -> OciSpec {
    let mut spec = spec(script);
    spec.process.env = vec![
        format!("DB_PASSWORD={PROVIDER_VALUE}"),
        format!("API_KEY={DECRYPTED_VALUE}"),
    ];
    spec
}

/// The adoption record Bun keeps for that launch: the provider's variable
/// as its reference, the decrypted value as it was launched (#2334).
fn adoption_record(id: &InstanceId, script: &str) -> reliaburger::grill::records::InstanceRecord {
    use reliaburger::grill::records;
    let mut oci_spec = spec(script);
    oci_spec.process.env = vec![
        "DB_PASSWORD=PROVIDER[script:db#password]".into(),
        format!("API_KEY={DECRYPTED_VALUE}"),
    ];
    oci_spec.process.provider_env = vec!["DB_PASSWORD".into()];
    records::InstanceRecord {
        schema: records::RECORD_SCHEMA,
        instance_id: id.0.clone(),
        namespace: "default".into(),
        app_name: "secrets".into(),
        replica_index: 0,
        image: String::new(),
        runtime: records::RuntimeKind::Process,
        pid: 1,
        pid_started_at: 0,
        boot_id: records::current_boot(),
        runc_container_id: None,
        log_stem: None,
        host_port: None,
        app_spec: None,
        oci_spec,
        rootless_network: None,
        sidecar_restarts: None,
    }
}

/// The owner record on disk, as text, and its mode.
fn owner_file(directory: &Path, id: &InstanceId) -> (String, u32) {
    use std::os::unix::fs::PermissionsExt;
    let path = directory
        .join("process-owners")
        .join(&id.0)
        .join("owner.json");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    (std::fs::read_to_string(path).unwrap(), mode)
}

fn assert_values_gone(raw: &str) {
    for value in [PROVIDER_VALUE, DECRYPTED_VALUE] {
        assert!(
            !raw.contains(value),
            "retired owner record kept {value}: {raw}"
        );
    }
    for name in ["DB_PASSWORD", "API_KEY"] {
        assert!(
            raw.contains(name),
            "retired owner record lost {name}: {raw}"
        );
    }
}

/// A launch that exited keeps only its variable names, and a restarted Bun
/// still reads its outcome and adopts nothing from it, as before.
#[tokio::test]
async fn a_retired_launch_keeps_only_the_names_of_its_environment() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__secrets-0".into());
    // The values reach the workload by its environment, never its command.
    let script = "echo \"$DB_PASSWORD $API_KEY\"; exit 23".to_string();
    let first = runtime(directory.path());
    first.create(&id, &resolved_spec(&script)).await.unwrap();
    first.start(&id).await.unwrap();
    stopped(&first, &id).await;
    assert_eq!(first.exit_code(&id).await.unwrap(), Some(23));
    let (raw, mode) = owner_file(directory.path(), &id);
    assert_values_gone(&raw);
    assert_eq!(mode, 0o600);
    drop(first);

    let recovered = runtime(directory.path());
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Stopped);
    assert_eq!(recovered.exit_code(&id).await.unwrap(), Some(23));
    assert_eq!(
        recovered.logs(&id).await.unwrap().trim(),
        format!("{PROVIDER_VALUE} {DECRYPTED_VALUE}")
    );
    let inventory = recovered.launch_inventory().await.unwrap().unwrap();
    assert_eq!(
        inventory[0].spec,
        resolved_spec(&script).without_environment_values()
    );
    assert!(
        !recovered
            .adopt(&id, &adoption_record(&id, &script))
            .await
            .unwrap()
    );
    // Another request is still refused, retired or not.
    assert!(
        recovered
            .adopt(&id, &adoption_record(&id, "exit 0"))
            .await
            .is_err()
    );
}

/// A running launch keeps its values, since an exec inherits them, and
/// adopts as before; once it is killed, its record keeps only the names.
#[tokio::test]
async fn a_live_launch_keeps_its_environment_until_it_retires() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__secrets-0".into());
    let first = runtime(directory.path());
    first.create(&id, &resolved_spec("sleep 30")).await.unwrap();
    first.start(&id).await.unwrap();
    let (raw, _) = owner_file(directory.path(), &id);
    assert!(raw.contains(PROVIDER_VALUE) && raw.contains(DECRYPTED_VALUE));
    drop(first);

    let recovered = runtime(directory.path());
    let adopted = recovered
        .adopt(&id, &adoption_record(&id, "sleep 30"))
        .await;
    let exec = recovered
        .exec(
            &id,
            &[
                "/bin/sh".into(),
                "-c".into(),
                "echo \"$DB_PASSWORD\"".into(),
            ],
        )
        .await;
    recovered.kill(&id).await.unwrap();
    stopped(&recovered, &id).await;
    assert!(adopted.unwrap());
    assert_eq!(exec.unwrap().output.trim(), PROVIDER_VALUE);
    let (raw, mode) = owner_file(directory.path(), &id);
    assert_values_gone(&raw);
    assert_eq!(mode, 0o600);
    assert!(
        !runtime(directory.path())
            .adopt(&id, &adoption_record(&id, "sleep 30"))
            .await
            .unwrap()
    );
}

/// Leave in `owner`, an instance's owner directory, what a crash or power
/// loss can: an exec helper directory whose record was never written, and
/// the temporary of an atomic write that never got its rename (#2363).
fn leave_crash_leftovers(owner: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(owner.join("exec-crashed"))
        .unwrap();
    std::fs::write(owner.join(".reliaburger-crashed"), b"{").unwrap();
}

/// The names in `owner` a crash can leave behind.
fn owner_leftovers(owner: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(owner)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("exec-") || name.starts_with(".reliaburger-"))
        .collect();
    names.sort();
    names
}

/// Take `owner`'s owner lock, which its owner process holds until it
/// exits, so this waits for that exit.
fn owner_lock(owner: &Path) -> reliaburger::file_lock::FileLock {
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(owner.join("owner.lock"))
        .unwrap();
    reliaburger::file_lock::FileLock::lock_within(lock, Duration::from_secs(10)).unwrap()
}

/// A live launch and its running exec keep every file; its retirement
/// removes what an earlier crash left, and so does a later startup.
#[tokio::test]
async fn retirement_and_startup_remove_what_a_crash_left_behind() {
    let directory = tempfile::tempdir().unwrap();
    let owners = directory.path().join("process-owners");
    let id = InstanceId("default__leftovers-0".into());
    let owner = owners.join(&id.0);
    let grill = std::sync::Arc::new(runtime(directory.path()));
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let marker = directory.path().join("exec-pid");
    let command = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!("echo $$ > '{}'; exec sleep 60", marker.display()),
    ];
    let exec = {
        let grill = grill.clone();
        let id = id.clone();
        tokio::spawn(async move { grill.exec(&id, &command).await })
    };
    let exec_pid = read_exec_pid(&marker).await;
    leave_crash_leftovers(&owner);
    let live = owner_leftovers(&owner);
    assert_eq!(live.len(), 3, "{live:?}");

    // Startup while the launch and its exec run touches none of it.
    runtime(directory.path())
        .remove_owner_leftovers()
        .await
        .unwrap();
    assert_eq!(owner_leftovers(&owner), live);
    let helper = live
        .iter()
        .find(|name| name.starts_with("exec-") && *name != "exec-crashed")
        .unwrap();
    assert!(owner.join(helper).join("owner.json").exists());
    assert!(reliaburger::grill::records::process_start_time(exec_pid).is_some());

    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    // The kill interrupts the exec; its answer doesn't matter here.
    let _ = exec.await;
    assert!(exec_process_is_gone(exec_pid).await);
    assert_eq!(owner_leftovers(&owner), Vec::<String>::new());

    // A power cut after retirement: startup recovery tidies it, and an
    // unpublished preparation abandoned long ago, but keeps the record.
    // Retired is published before the owner exits, and a startup that
    // finds the owner lock still held leaves the launch to its owner, as
    // it should: that owner has tidied already (#3065). So first wait for
    // the owner to exit, then stand in for one that hasn't.
    let exiting_owner = owner_lock(&owner);
    leave_crash_leftovers(&owner);
    let staging = owners.join(".preparing-crashed");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .unwrap();
    }
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::open(&staging)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    let recovered = runtime(directory.path());
    recovered.remove_owner_leftovers().await.unwrap();
    assert_eq!(
        owner_leftovers(&owner),
        [".reliaburger-crashed", "exec-crashed"]
    );
    drop(exiting_owner);
    recovered.remove_owner_leftovers().await.unwrap();
    assert_eq!(owner_leftovers(&owner), Vec::<String>::new());
    assert!(!staging.exists());
    assert_eq!(recovered.state(&id).await.unwrap(), ContainerState::Stopped);
    assert_eq!(
        recovered.launch_inventory().await.unwrap().unwrap()[0].instance_id,
        id
    );
}

/// The writer lease (#2114): a workload whose spec runs under one, as
/// replica `default/{app}-0`.
fn leased(app: &str, script: &str) -> (InstanceId, OciSpec) {
    let mut spec = spec(script);
    spec.writer_lease = true;
    (InstanceId(format!("default__{app}-0")), spec)
}

/// Grant `default/{app}-0` a writer lease that runs out `seconds` from now,
/// in this process's lease book, as the leader's answer would. Returns its
/// expiry on the boot clock.
fn grant_lease(app: &str, seconds: u64) -> u64 {
    use reliaburger::moves::writer_lease::{LEASE, book};
    let replica = reliaburger::moves::Replica {
        app: reliaburger::meat::types::AppId::new(app, "default"),
        ordinal: 0,
    };
    let now = reliaburger::onion::lease::boot_clock_ns();
    book().place(&[(replica.clone(), 0)].into_iter().collect(), now);
    let sent = (now + seconds * 1_000_000_000).saturating_sub(LEASE.as_nanos() as u64);
    book().grant(&replica, 0, sent).unwrap().expires_ns
}

/// The lease at epoch 0, the epoch every replica [`grant_lease`] grants
/// starts at, running out at `expires_ns`.
fn at_epoch_0(expires_ns: u64) -> reliaburger::moves::writer_lease::WriterLease {
    reliaburger::moves::writer_lease::WriterLease {
        epoch: 0,
        expires_ns,
        recovery_epoch: 0,
    }
}

/// Wait for `id` to stop, reading it through a fresh runtime as a
/// restarted Bun would, and return the boot-clock time it was first seen
/// stopped.
async fn seen_stopped_at(directory: &Path, id: &InstanceId, within: Duration) -> u64 {
    tokio::time::timeout(within, async {
        loop {
            let observer = runtime(directory);
            if matches!(observer.state(id).await, Ok(ContainerState::Stopped)) {
                return reliaburger::onion::lease::boot_clock_ns();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the workload outlived its writer lease")
}

/// #2114, F1's first condition: with Bun gone, the workload owner stops a
/// workload before its writer lease runs out, by its stop signal.
#[tokio::test]
async fn the_owner_stops_a_workload_before_its_writer_lease_runs_out_without_bun() {
    let directory = tempfile::tempdir().unwrap();
    let (id, spec) = leased("stops", "trap 'exit 0' TERM; while :; do sleep 0.1; done");
    let grill = runtime(directory.path());
    grill.create(&id, &spec).await.unwrap();
    let expires = grant_lease("stops", 13);
    grill.start(&id).await.unwrap();
    // Bun goes away: nothing renews, nothing stops it but its owner.
    drop(grill);
    let stopped = seen_stopped_at(directory.path(), &id, Duration::from_secs(20)).await;
    assert!(
        stopped < expires,
        "seen running {} ms past its lease",
        (stopped - expires) / 1_000_000
    );
    let observer = runtime(directory.path());
    assert_eq!(observer.exit_code(&id).await.unwrap(), Some(0));
}

/// #2114: a workload that ignores its stop signal is killed before its
/// lease runs out, not after.
#[tokio::test]
async fn the_owner_kills_a_workload_that_ignores_its_stop_before_the_lease_runs_out() {
    let directory = tempfile::tempdir().unwrap();
    let (id, spec) = leased("stubborn", "trap '' TERM; while :; do sleep 0.1; done");
    let grill = runtime(directory.path());
    grill.create(&id, &spec).await.unwrap();
    let expires = grant_lease("stubborn", 13);
    grill.start(&id).await.unwrap();
    drop(grill);
    let stopped = seen_stopped_at(directory.path(), &id, Duration::from_secs(20)).await;
    assert!(stopped < expires, "seen running past its lease");
}

/// #3347: an exec runs inside its workload, under the workload's lease,
/// not one of its own. The exec helper's record kept the workload's
/// `writer_lease`, so its owner refused it for want of a lease and every
/// exec into a standby-protected app answered "interrupted".
#[tokio::test]
async fn an_exec_into_a_leased_workload_runs_and_answers_with_its_exit_code() {
    let directory = tempfile::tempdir().unwrap();
    let (id, spec) = leased("exec-leased", "while :; do sleep 0.1; done");
    let grill = runtime(directory.path());
    grill.create(&id, &spec).await.unwrap();
    grant_lease("exec-leased", 60);
    grill.start(&id).await.unwrap();
    let output = grill
        .exec(
            &id,
            &["/bin/sh".into(), "-c".into(), "printf hi; exit 3".into()],
        )
        .await;
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
    assert_eq!(
        output.unwrap(),
        reliaburger::grill::ExecOutput {
            output: "hi".into(),
            exit_code: 3,
            start_failure: None,
        }
    );
}

/// #3347: an exec lives and dies with its leased workload. When the lease
/// runs out with Bun gone, the exec'd command goes too, before the lease
/// does: a standby taking over must find nothing of the old home writing.
#[tokio::test]
async fn an_exec_into_a_leased_workload_ends_before_the_lease_does() {
    let directory = tempfile::tempdir().unwrap();
    let (id, spec) = leased("exec-expiring", "while :; do sleep 0.1; done");
    let grill = std::sync::Arc::new(runtime(directory.path()));
    grill.create(&id, &spec).await.unwrap();
    let expires = grant_lease("exec-expiring", 13);
    grill.start(&id).await.unwrap();
    let marker = directory.path().join("exec-pid");
    let command = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!(
            "trap '' TERM; echo $$ > '{}'; while :; do sleep 0.1; done",
            marker.display()
        ),
    ];
    let task = {
        let grill = grill.clone();
        let id = id.clone();
        tokio::spawn(async move { grill.exec(&id, &command).await })
    };
    let pid = read_exec_pid(&marker).await;
    // Nothing renews the lease: the owner alone must end both.
    let gone = exec_process_is_gone(pid).await;
    let seen_gone = reliaburger::onion::lease::boot_clock_ns();
    if !gone {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    task.abort();
    let _ = task.await;
    assert!(gone, "the exec'd command outlived its workload's lease");
    assert!(
        seen_gone < expires,
        "the exec'd command was seen {} ms past the lease",
        (seen_gone - expires) / 1_000_000
    );
    seen_stopped_at(directory.path(), &id, Duration::from_secs(10)).await;
}

/// #2114: no lease, or one too short to run under, and the workload never
/// starts: Bun refuses, naming why.
#[tokio::test]
async fn a_workload_under_a_writer_lease_never_starts_without_one() {
    let directory = tempfile::tempdir().unwrap();
    let grill = runtime(directory.path());
    let mut unleased = spec("sleep 60");
    unleased.writer_lease = true;
    let id = InstanceId("default__unleased-0".into());
    grill.create(&id, &unleased).await.unwrap();
    let error = grill.start(&id).await.unwrap_err().to_string();
    assert!(error.contains("standby-protected"), "{error}");
    assert!(!matches!(
        grill.state(&id).await,
        Ok(ContainerState::Running)
    ));

    // Five seconds left is inside the owner's stop budget: too short.
    let (short, spec) = leased("short", "sleep 60");
    grill.create(&short, &spec).await.unwrap();
    grant_lease("short", 5);
    let error = grill.start(&short).await.unwrap_err().to_string();
    assert!(error.contains("runs out too soon"), "{error}");
}

/// #2114: renewing keeps a workload past its first lease; revoking it,
/// when the leader says the council moved it on, kills it at once.
#[tokio::test]
async fn a_renewed_lease_keeps_the_workload_and_a_revoked_one_kills_it() {
    let directory = tempfile::tempdir().unwrap();
    let (id, spec) = leased("renewed", "while :; do sleep 0.1; done");
    let grill = runtime(directory.path());
    grill.create(&id, &spec).await.unwrap();
    let expires = grant_lease("renewed", 13);
    grill.start(&id).await.unwrap();
    let held = grill
        .renew_writer_lease(&id, at_epoch_0(expires + 60_000_000_000))
        .await
        .unwrap();
    assert_eq!(held, expires + 60_000_000_000);
    // An older expiry never shortens it.
    assert_eq!(
        grill
            .renew_writer_lease(&id, at_epoch_0(expires))
            .await
            .unwrap(),
        held
    );
    // A grant at another epoch is for another instance of the replica.
    let other_epoch = reliaburger::moves::writer_lease::WriterLease {
        epoch: 1,
        expires_ns: u64::MAX,
        recovery_epoch: 0,
    };
    let refused = grill
        .renew_writer_lease(&id, other_epoch)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("runs at epoch 0"), "{refused}");
    // Past where the first lease would have stopped it.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(matches!(
        grill.state(&id).await,
        Ok(ContainerState::Running)
    ));
    grill.revoke_writer_lease(&id).await.unwrap();
    let revoked = reliaburger::onion::lease::boot_clock_ns();
    let stopped = seen_stopped_at(directory.path(), &id, Duration::from_secs(5)).await;
    assert!(stopped - revoked < 3_000_000_000);
    // No grant revives a revoked lease: its owner holds 0, or has gone.
    assert!(
        grill
            .renew_writer_lease(&id, at_epoch_0(u64::MAX))
            .await
            .is_ok_and(|held| held == 0)
            || matches!(grill.state(&id).await, Ok(ContainerState::Stopped))
    );
}

/// A leased start of `default/{app}-0` whose owner is held at its launch,
/// after the start has read its lease from the book, until `between` has
/// run: what a renewal answer or a placement poll does in that gap
/// (#3359). Returns the runtime, the instance and the start's result.
async fn leased_start_with_a_gap(
    directory: &Path,
    app: &str,
    between: impl FnOnce(&reliaburger::moves::Replica),
) -> (
    ProcessGrill,
    InstanceId,
    Result<(), reliaburger::grill::GrillError>,
) {
    let launched = directory.join("helper-started");
    let release = directory.join("release-helper");
    let _release_on_failure = ReleaseOwnedHelper(release.clone());
    let wrapper = directory.join("delayed-bun");
    first_launch::install_script(
        &wrapper,
        &format!(
            "#!/bin/sh\ndir=${{0%/*}}\ntouch \"$dir/helper-started\"\ndeadline=$(( $(date +%s) + 15 ))\nwhile [ ! -f \"$dir/release-helper\" ]; do [ $(date +%s) -lt $deadline ] || exit 71; sleep 0.05; done\nexec '{}' \"$@\"\n",
            env!("CARGO_BIN_EXE_bun")
        ),
    );
    first_launch_bun();
    let grill = ProcessGrill::with_owner(directory.to_path_buf(), wrapper);
    let (id, spec) = leased(app, "while :; do sleep 0.1; done");
    grill.create(&id, &spec).await.unwrap();
    grant_lease(app, 60);
    let starting = tokio::spawn({
        let grill = grill.clone();
        let id = id.clone();
        async move { grill.start(&id).await }
    });
    tokio::time::timeout(Duration::from_secs(15), async {
        while !launched.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the owner's launch never began");
    between(&reliaburger::moves::Replica {
        app: reliaburger::meat::types::AppId::new(app, "default"),
        ordinal: 0,
    });
    std::fs::write(&release, b"release").unwrap();
    let started = starting.await.unwrap();
    (grill, id, started)
}

/// #3359: the start reads its lease from the book, then launches the
/// owner. A failover's revoke that lands in between finds no owner to
/// tell, so the start reads the book again once the owner runs: the
/// revoked lease ends there, the workload stops at once, and the start
/// fails saying why.
#[tokio::test]
async fn a_lease_revoked_while_its_owner_launches_stops_the_workload_and_fails_the_start() {
    let directory = tempfile::tempdir().unwrap();
    let (_grill, id, started) = leased_start_with_a_gap(directory.path(), "raced", |replica| {
        reliaburger::moves::writer_lease::book().revoke(replica);
    })
    .await;
    let refused = started.unwrap_err().to_string();
    assert!(refused.contains("ended as it started"), "{refused}");
    let revoked = reliaburger::onion::lease::boot_clock_ns();
    let stopped = seen_stopped_at(directory.path(), &id, Duration::from_secs(10)).await;
    assert!(
        stopped - revoked < 5_000_000_000,
        "it ran {} ms past the revoke",
        (stopped - revoked) / 1_000_000
    );
}

/// #3359: a placement poll that leaves the replica out for a pass, while
/// the leader still grants it, isn't a revoke: the start goes on.
#[tokio::test]
async fn a_pass_that_leaves_the_replica_out_while_its_owner_launches_ends_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let (grill, id, started) = leased_start_with_a_gap(directory.path(), "left-out", |_| {
        reliaburger::moves::writer_lease::book().place(
            &std::collections::BTreeMap::new(),
            reliaburger::onion::lease::boot_clock_ns(),
        );
    })
    .await;
    started.unwrap();
    assert!(matches!(
        grill.state(&id).await,
        Ok(ContainerState::Running)
    ));
    grill.kill(&id).await.unwrap();
    stopped(&grill, &id).await;
}

/// #3294: a workload started under a lease from a council at recovery
/// epoch 2 takes no extension from one at recovery epoch 1, the council an
/// operator replaced with `relish council recover --force` while its
/// majority was only cut off. The owner remembers even if Bun restarts.
#[tokio::test]
async fn an_owner_takes_no_extension_from_an_older_council() {
    use reliaburger::moves::node::ReplicaGrant;
    use reliaburger::moves::writer_lease::{WriterLease, WriterRenewAnswer, book};
    let directory = tempfile::tempdir().unwrap();
    let (id, spec) = leased("recovered", "while :; do sleep 0.1; done");
    let grill = runtime(directory.path());
    grill.create(&id, &spec).await.unwrap();
    let replica = reliaburger::moves::Replica {
        app: reliaburger::meat::types::AppId::new("recovered", "default"),
        ordinal: 0,
    };
    let now = reliaburger::onion::lease::boot_clock_ns();
    book().place(&[(replica.clone(), 0)].into_iter().collect(), now);
    // The new council answers: the book, and the lease it hands the owner
    // at the start, are at its recovery epoch.
    let pushes = book().apply(
        &WriterRenewAnswer {
            granted: vec![ReplicaGrant { replica, epoch: 0 }],
            refused: Vec::new(),
            recovery_epoch: 2,
        },
        now,
    );
    assert_eq!(pushes.len(), 1);
    grill.start(&id).await.unwrap();
    // The owner started at recovery epoch 2: an older council extends
    // nothing, before or after a newer one's extension.
    let refused = grill
        .renew_writer_lease(
            &id,
            WriterLease {
                epoch: 0,
                expires_ns: u64::MAX,
                recovery_epoch: 1,
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("recovery epoch 1"), "{refused}");
    let held = grill
        .renew_writer_lease(
            &id,
            WriterLease {
                epoch: 0,
                expires_ns: now + 120_000_000_000,
                recovery_epoch: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(held, now + 120_000_000_000);
    let refused = grill
        .renew_writer_lease(
            &id,
            WriterLease {
                epoch: 0,
                expires_ns: u64::MAX,
                recovery_epoch: 1,
            },
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("recovery epoch 1"), "{refused}");
    // A newer council's grant is taken.
    let held = grill
        .renew_writer_lease(
            &id,
            WriterLease {
                epoch: 0,
                expires_ns: now + 180_000_000_000,
                recovery_epoch: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!(held, now + 180_000_000_000);
    grill.revoke_writer_lease(&id).await.unwrap();
}

/// #2114: a workload started without a writer lease can't be put under
/// one later: its owner refuses, so the leader can never count it fenced.
#[tokio::test]
async fn a_workload_started_without_a_lease_refuses_one() {
    let directory = tempfile::tempdir().unwrap();
    let id = InstanceId("default__plain-0".into());
    let grill = runtime(directory.path());
    grill.create(&id, &spec("sleep 60")).await.unwrap();
    grill.start(&id).await.unwrap();
    let error = grill
        .renew_writer_lease(&id, at_epoch_0(u64::MAX))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("doesn't run under a writer lease"),
        "{error}"
    );
    grill.kill(&id).await.unwrap();
    // Its owner retires before the directory goes, or it writes into a
    // removed one.
    stopped(&grill, &id).await;
}

/// Review of #3263: a runtime command whose record says it runs under a
/// writer lease (a runc launcher for a protected app) never starts without
/// one, whoever starts it; with one, its owner enforces it.
#[tokio::test]
async fn a_command_marked_for_a_writer_lease_never_starts_without_one() {
    use reliaburger::grill::command::OwnedCommands;
    first_launch_bun();
    let directory = tempfile::tempdir().unwrap();
    let commands = OwnedCommands::new(
        directory.path().to_path_buf(),
        env!("CARGO_BIN_EXE_bun").into(),
    );
    let environment = std::collections::BTreeMap::new();
    let arguments = ["-c".to_string(), "sleep 60".to_string()];
    let unleased = commands
        .prepare_leased(Path::new("/bin/sh"), &arguments, &environment, true)
        .await
        .unwrap();
    let error = commands.start(&unleased).await.unwrap_err().to_string();
    assert!(error.contains("writer lease"), "{error}");
    assert!(matches!(
        commands.state(&unleased).await.unwrap(),
        reliaburger::grill::command::CommandState::Prepared
    ));

    let leased = commands
        .prepare_leased(Path::new("/bin/sh"), &arguments, &environment, true)
        .await
        .unwrap();
    let lease = at_epoch_0(reliaburger::onion::lease::boot_clock_ns() + 60_000_000_000);
    commands
        .start_leased(&leased, Some(lease.into()))
        .await
        .unwrap();
    commands.revoke_writer_lease(&leased).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            commands.state(&leased).await,
            Ok(reliaburger::grill::command::CommandState::Retired { .. })
        ) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a revoked command kept running");
    assert!(commands.cancel_unstarted(&unleased).await.unwrap());
}

/// Review of #3263: if the owner itself dies (the OOM killer, say), the
/// kernel kills a workload under a writer lease with it, since nothing
/// else would stop it before its lease runs out. Linux only: macOS has no
/// parent-death signal.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_leased_workload_dies_with_its_owner() {
    let directory = tempfile::tempdir().unwrap();
    let (id, spec) = leased("orphan", "while :; do sleep 0.1; done");
    let grill = runtime(directory.path());
    grill.create(&id, &spec).await.unwrap();
    grant_lease("orphan", 60);
    grill.start(&id).await.unwrap();
    let pid = grill.pid(&id).await.unwrap().unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    // The parent PID is the second field after the command in parentheses.
    let owner: i32 = stat
        .rsplit_once(") ")
        .unwrap()
        .1
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(owner),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the workload outlived its owner");
    let _ = grill.kill(&id).await;
}
