//! Stop hooks (#1121) through the production process runtime: an owned
//! `ProcessGrill`, whose workloads each run under their own `bun` owner
//! process. The owner reads the stop signal from the spec it was launched
//! with, and runs the pre-stop command beside the workload.

use std::path::Path;
use std::time::{Duration, Instant};

use reliaburger::bun::agent::{InstanceStop, stop_runtime_instance};
use reliaburger::grill::oci::{OciLinux, OciProcess, OciRoot, OciSpec, OciUser};
use reliaburger::grill::process::ProcessGrill;
use reliaburger::grill::state::ContainerState;
use reliaburger::grill::stop::{PreStop, StopPolicy, StopSignal};
use reliaburger::grill::{Grill, InstanceId};

/// How long the runtime may take to accept a stop or a kill and report the
/// exit. Each request goes through an owner process that makes durable
/// writes, and on macOS every `sync_all` is an `F_FULLFSYNC`. With hundreds
/// of other writers flushing at once, as in a full `make ci`, one stop took
/// 16 s (#1794). These tests check order and outcome, not speed, so the
/// bounds leave a loaded host room.
const CONFIRMATION: Duration = Duration::from_secs(30);

/// The pre-stop command's bound, for the same reason. The hook runs
/// through a fresh owner and exec gate, two `bun` processes, and under that
/// load it ran past a 10 s bound, so the stop went ahead without it and
/// the workload logged only `INT` (#1794). What a bound does when a hook
/// overruns it is tested without a host in the way, in
/// `bun::agent::tests::stop_hooks::a_pre_stop_that_overruns_costs_only_its_own_bound`.
const PRE_STOP_BOUND: Duration = Duration::from_secs(30);

fn runtime(directory: &Path) -> ProcessGrill {
    // Every owned start runs a `bun` owner that gets 15 s to answer, so its
    // first launch mustn't land inside that (#1149).
    crate::first_launch::first_launch(&[(Path::new(env!("CARGO_BIN_EXE_bun")), &["--version"])]);
    ProcessGrill::with_owner(directory.to_path_buf(), env!("CARGO_BIN_EXE_bun").into())
}

fn workload(script: &str, stop: StopPolicy) -> OciSpec {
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
            env: Vec::new(),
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
        stop: Some(stop),
        runtime_knobs: None,
    }
}

async fn started(grill: &ProcessGrill, id: &InstanceId, spec: &OciSpec, ready: &Path) {
    grill.create(id, spec).await.unwrap();
    grill.start(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the workload never got ready");
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn an_owned_workload_gets_its_own_signal_after_its_pre_stop() {
    let dir = crate::root_processes::tempdir_in("/tmp");
    let (log, ready) = (dir.path().join("log"), dir.path().join("ready"));
    // Written first thing by the hook, so a failure says whether it ever
    // started (#1794).
    let began = dir.path().join("pre-stop-began");
    let grill = runtime(&dir.path().join("owners"));
    let id = InstanceId("default__owned-hooks-0".into());
    let bound = PRE_STOP_BOUND;
    let policy = StopPolicy {
        signal: Some(StopSignal::Int),
        grace: Some(Duration::from_secs(10)),
        pre_stop: Some(PreStop {
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "touch {}; echo pre-stop >> {}",
                    began.display(),
                    log.display()
                ),
            ],
            timeout: bound,
        }),
    };
    let script = format!(
        "for s in TERM INT; do trap \"echo $s >> {log}; exit 0\" $s; done; touch {ready}; \
         while :; do sleep 0.05; done",
        log = log.display(),
        ready = ready.display()
    );
    started(&grill, &id, &workload(&script, policy.clone()), &ready).await;

    let stop = InstanceStop::for_policy(Some(&policy), Duration::from_secs(30));
    let stopping = Instant::now();
    stop_runtime_instance(&grill, &id, &stop, CONFIRMATION)
        .await
        .unwrap();
    let took = stopping.elapsed();

    // `run_pre_stop` reports a hook that failed only on stderr, which
    // nextest prints under a failure; this says which way it went (#1794).
    assert_eq!(
        lines(&log),
        ["pre-stop", "INT"],
        "the stop took {took:?} against a {bound:?} pre-stop bound, and the hook {}; \
         see the `bun: {}: pre_stop` line on stderr",
        if began.exists() {
            "started"
        } else {
            "never started"
        },
        id.0
    );
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Stopped);
}

#[tokio::test]
async fn an_owned_workload_that_ignores_its_signal_is_killed_after_its_grace() {
    let dir = crate::root_processes::tempdir_in("/tmp");
    let ready = dir.path().join("ready");
    let grill = runtime(&dir.path().join("owners"));
    let id = InstanceId("default__owned-stubborn-0".into());
    let grace = Duration::from_secs(1);
    let policy = StopPolicy {
        signal: Some(StopSignal::Usr1),
        grace: Some(grace),
        pre_stop: None,
    };
    let script = format!(
        "trap '' USR1; touch {}; while :; do sleep 0.05; done",
        ready.display()
    );
    started(&grill, &id, &workload(&script, policy.clone()), &ready).await;

    // A default far past the bound, so a busy host, whose execs have taken
    // 12 s (#1794), can't blur the app's grace with the default (#2955).
    let begun = Instant::now();
    let stop = InstanceStop::for_policy(Some(&policy), Duration::from_secs(120));
    stop_runtime_instance(&grill, &id, &stop, CONFIRMATION)
        .await
        .unwrap();
    let took = begun.elapsed();

    assert!(took >= grace, "killed before its grace ran out: {took:?}");
    assert!(
        took < Duration::from_secs(60),
        "the app's grace, not the 120s default, must apply: {took:?}"
    );
    assert_eq!(grill.state(&id).await.unwrap(), ContainerState::Stopped);
}
