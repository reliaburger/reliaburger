//! Generation claims must cover command registration and positive retirement.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use reliaburger::grill::command::OwnedCommands;
use reliaburger::grill::runc_intent::{IntentConfiguration, IntentJournal, IntentPhase};
use reliaburger::grill::{InstanceId, OciSpec};

fn journal(root: &Path) -> IntentJournal {
    IntentJournal::new(
        root.join("intents"),
        IntentConfiguration {
            bundle_directory: root.join("bundles"),
            state_directory: root.join("state"),
            image_directory: root.join("images"),
            runc_program: "runc".into(),
            rootless: true,
            dns_nameserver: None,
            node_index: 1,
        },
    )
}

fn instance() -> InstanceId {
    InstanceId("default__command-0".into())
}

fn spec() -> OciSpec {
    serde_json::from_value(serde_json::json!({
        "root": {"path": "/", "readonly": true},
        "process": {"args": ["original"], "env": [], "cwd": "/", "user": {"uid": 0, "gid": 0}},
        "mounts": [], "linux": {"namespaces": []}
    }))
    .unwrap()
}

async fn wait_for(path: &Path) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[path = "support/first_launch.rs"]
mod first_launch;

/// The owner executable, its first launch paid: every command's owner is a
/// `bun` that `start` gives 15 s to answer (#1149).
fn bun() -> std::path::PathBuf {
    first_launch::first_launch(&[(Path::new(env!("CARGO_BIN_EXE_bun")), &["--version"])]);
    env!("CARGO_BIN_EXE_bun").into()
}

#[tokio::test]
async fn cancelled_command_caller_retains_generation_claim_until_the_worker_finishes() {
    let root = tempfile::tempdir().unwrap();
    let journal = journal(root.path());
    let id = instance();
    let claim = journal
        .claim(&id, None)
        .await
        .unwrap()
        .publish(&spec())
        .await
        .unwrap();
    let generation = claim.record().unwrap().generation.clone();
    let commands = claim.supervise_commands(bun()).unwrap();
    let ready = root.path().join("ready");
    let release = root.path().join("release");
    let changed = root.path().join("changed");
    let arguments = vec![
        "-c".into(),
        "touch \"$READY\"; while [ ! -f \"$RELEASE\" ]; do sleep 0.02; done; touch \"$CHANGED\""
            .into(),
    ];
    let environment = BTreeMap::from([
        ("READY".into(), ready.display().to_string()),
        ("RELEASE".into(), release.display().to_string()),
        ("CHANGED".into(), changed.display().to_string()),
    ]);
    let caller = tokio::spawn(async move {
        commands
            .run(
                Path::new("/bin/sh"),
                &arguments,
                &environment,
                Duration::from_secs(20),
            )
            .await
    });
    wait_for(&ready).await;
    caller.abort();
    let _ = caller.await;
    assert!(
        journal.claim(&id, Some(generation.clone())).await.is_err(),
        "caller cancellation released a live mutation's claim"
    );
    std::fs::write(&release, "continue").unwrap();
    wait_for(&changed).await;
    let claim = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(claim) = journal.claim(&id, Some(generation.clone())).await {
                break claim;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let commands = claim
        .supervise_commands(bun())
        .unwrap()
        .seal(Duration::from_secs(15))
        .await
        .unwrap();
    // The runtime separately checks/removes its resources after all prior mutators retire.
    std::fs::remove_file(changed).unwrap();
    commands.finish(None).await.unwrap();
    assert_eq!(
        journal.inventory().await.unwrap()[0].phase,
        IntentPhase::Retired { exit_code: None }
    );
}

#[tokio::test]
async fn timed_out_mutation_is_retired_before_cleanup_and_sealing_fences_new_work() {
    let root = tempfile::tempdir().unwrap();
    let journal = journal(root.path());
    let id = instance();
    let claim = journal
        .claim(&id, None)
        .await
        .unwrap()
        .publish(&spec())
        .await
        .unwrap();
    let generation = claim.record().unwrap().generation.clone();
    let commands = claim.supervise_commands(bun()).unwrap();
    let result = commands
        .run(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 60".into()],
            &BTreeMap::new(),
            Duration::from_millis(20),
        )
        .await;
    assert!(result.is_err());
    let claim = journal.claim(&id, Some(generation.clone())).await.unwrap();
    assert_eq!(claim.record().unwrap().phase, IntentPhase::Owned);
    let early_marker = root.path().join("cannot-overtake-timeout");
    assert!(
        claim
            .supervise_commands(bun())
            .unwrap()
            .run(
                Path::new("/usr/bin/touch"),
                &[early_marker.display().to_string()],
                &BTreeMap::new(),
                Duration::from_secs(5),
            )
            .await
            .is_err()
    );
    assert!(!early_marker.exists());
    let claim = journal.claim(&id, Some(generation.clone())).await.unwrap();
    let commands = claim
        .supervise_commands(bun())
        .unwrap()
        .seal(Duration::from_secs(15))
        .await
        .unwrap();
    let marker = root.path().join("must-not-run");
    assert!(
        commands
            .run(
                Path::new("/usr/bin/touch"),
                &[marker.display().to_string()],
                &BTreeMap::new(),
                Duration::from_secs(5)
            )
            .await
            .is_err()
    );
    assert!(!marker.exists());
    let claim = journal.claim(&id, Some(generation.clone())).await.unwrap();
    assert_eq!(claim.record().unwrap().phase, IntentPhase::Retiring);
    assert!(
        claim
            .supervise_commands(bun())
            .unwrap()
            .run_cleanup(
                Path::new("/usr/bin/touch"),
                &[marker.display().to_string()],
                &BTreeMap::new(),
                Duration::from_secs(5),
            )
            .await
            .is_err(),
        "recovery must drain again before authorising cleanup commands"
    );
    assert!(!marker.exists());
    let claim = journal.claim(&id, Some(generation)).await.unwrap();
    let commands = claim
        .supervise_commands(bun())
        .unwrap()
        .seal(Duration::from_secs(15))
        .await
        .unwrap();
    let (commands, output) = commands
        .run_cleanup(
            Path::new("/bin/sh"),
            &["-c".into(), "printf cleaned; exit 0".into()],
            &BTreeMap::new(),
            Duration::from_secs(15),
        )
        .await
        .unwrap();
    assert_eq!(output.stdout, b"cleaned");
    assert_eq!(output.exit_code, Some(0));
    commands.finish(Some(23)).await.unwrap();
    assert_eq!(
        journal.inventory().await.unwrap()[0].phase,
        IntentPhase::Retired {
            exit_code: Some(23)
        }
    );
}

#[tokio::test]
async fn killed_caller_cannot_leave_a_late_mutation_after_recovered_cleanup() {
    let root = tempfile::tempdir().unwrap();
    // The fixture child starts `bun` as its owner inside the wait below, so
    // pay that first launch here (#1149).
    let _ = bun();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "runtime_command_fixture", "--nocapture"])
        .env("RELIABURGER_COMMAND_FIXTURE", root.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for(&root.path().join("ready")).await;
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let journal = journal(root.path());
    let id = instance();
    let generation = journal.observe(&id).await.unwrap();
    let claim = journal.claim(&id, generation).await.unwrap();
    let commands = claim
        .supervise_commands(bun())
        .unwrap()
        .seal(Duration::from_secs(15))
        .await
        .unwrap();
    std::fs::write(root.path().join("release"), "continue").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!root.path().join("late-mutation").exists());
    commands.finish(None).await.unwrap();
    assert_eq!(
        journal.inventory().await.unwrap()[0].phase,
        IntentPhase::Retired { exit_code: None }
    );
}

/// Bun execs into a new binary while a state read it started is still running
/// under its independent owner. The new process adopts at once and must wait
/// for that read to retire rather than refuse to start (#734).
#[tokio::test]
async fn the_next_process_waits_for_a_mutation_its_predecessor_left_running() {
    let root = tempfile::tempdir().unwrap();
    // The fixture child starts `bun` as its owner inside the wait below, so
    // pay that first launch here (#1149).
    let _ = bun();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "runtime_command_fixture", "--nocapture"])
        .env("RELIABURGER_COMMAND_FIXTURE", root.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for(&root.path().join("ready")).await;
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let journal = journal(root.path());
    let id = instance();
    let generation = journal.observe(&id).await.unwrap();
    let commands = journal
        .claim(&id, generation)
        .await
        .unwrap()
        .supervise_commands(bun())
        .unwrap();
    let release = root.path().join("release");
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(release, "continue").unwrap();
    });
    let environment = BTreeMap::from([("ROOT".into(), root.path().display().to_string())]);
    let (commands, output) = commands
        .run(
            Path::new("/bin/sh"),
            &["-c".into(), "test -f \"$ROOT/late-mutation\"".into()],
            &environment,
            Duration::from_secs(5),
        )
        .await
        .expect("the predecessor's finishing mutation refused admission");
    assert_eq!(
        output.exit_code,
        Some(0),
        "the next mutation overtook its predecessor"
    );
    releaser.await.unwrap();
    commands
        .seal(Duration::from_secs(15))
        .await
        .unwrap()
        .finish(None)
        .await
        .unwrap();
}

/// Bun execs into a new binary after its state sweep has persisted a command
/// but before the command's owner starts. Nothing will ever start that
/// command, so waiting for it can't succeed: the new process refused
/// adoption and exited (#812). Under the exclusive claim it must cancel the
/// abandoned attempt, which also fences any delayed start, and go on.
#[tokio::test]
async fn the_next_process_cancels_a_mutation_its_predecessor_prepared_but_never_started() {
    let root = tempfile::tempdir().unwrap();
    let journal = journal(root.path());
    let id = instance();
    let claim = journal
        .claim(&id, None)
        .await
        .unwrap()
        .publish(&spec())
        .await
        .unwrap();
    let generation = claim.record().unwrap().generation.clone();
    let generation_name: String =
        serde_json::from_value(serde_json::to_value(&generation).unwrap()).unwrap();
    // The predecessor's collection, at the path its claim supervises.
    let abandoned_commands = OwnedCommands::new(
        root.path()
            .join("intents/records")
            .join(&id.0)
            .join("generations")
            .join(generation_name)
            .join("mutations"),
        bun(),
    );
    let environment = BTreeMap::from([("ROOT".into(), root.path().display().to_string())]);
    let abandoned = abandoned_commands
        .prepare(
            Path::new("/bin/sh"),
            &["-c".into(), "touch \"$ROOT/late-mutation\"".into()],
            &environment,
        )
        .await
        .unwrap();
    // exec closes the claim's lock with every other descriptor.
    drop(claim);

    let commands = journal
        .claim(&id, Some(generation))
        .await
        .unwrap()
        .supervise_commands(bun())
        .unwrap();
    let (commands, output) = commands
        .run(
            Path::new("/bin/sh"),
            &["-c".into(), "exit 0".into()],
            &BTreeMap::new(),
            Duration::from_secs(5),
        )
        .await
        .expect("an abandoned prepared command refused admission");
    assert_eq!(output.exit_code, Some(0));
    assert!(
        abandoned_commands.start(&abandoned).await.is_err(),
        "a delayed start activated the abandoned command"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!root.path().join("late-mutation").exists());
    commands
        .seal(Duration::from_secs(15))
        .await
        .unwrap()
        .finish(None)
        .await
        .unwrap();
}

#[tokio::test]
async fn runtime_command_fixture() {
    let Some(root) = std::env::var_os("RELIABURGER_COMMAND_FIXTURE") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let claim = journal(&root)
        .claim(&instance(), None)
        .await
        .unwrap()
        .publish(&spec())
        .await
        .unwrap();
    let commands = claim.supervise_commands(bun()).unwrap();
    let environment = BTreeMap::from([("ROOT".into(), root.display().to_string())]);
    commands.run(Path::new("/bin/sh"), &["-c".into(), "touch \"$ROOT/ready\"; while [ ! -f \"$ROOT/release\" ]; do sleep 0.02; done; touch \"$ROOT/late-mutation\"".into()], &environment, Duration::from_secs(30)).await.unwrap();
}

#[tokio::test]
async fn repeated_runtime_queries_keep_only_the_latest_terminal_mutation() {
    let root = tempfile::tempdir().unwrap();
    let mut commands = journal(root.path())
        .claim(&instance(), None)
        .await
        .unwrap()
        .publish(&spec())
        .await
        .unwrap()
        .supervise_commands(bun())
        .unwrap();
    for _ in 0..12 {
        let (next, output) = commands
            .run(
                Path::new("/bin/sh"),
                &["-c".into(), "exit 0".into()],
                &BTreeMap::new(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(output.exit_code, Some(0));
        commands = next;
    }
    let record = serde_json::to_value(commands.record().unwrap()).unwrap();
    let collection = reliaburger::grill::command::OwnedCommands::new(
        root.path()
            .join("intents/records")
            .join(instance().0)
            .join("generations")
            .join(record["generation"].as_str().unwrap())
            .join("mutations"),
        bun(),
    );
    assert_eq!(
        collection.inventory().await.unwrap().len(),
        1,
        "runtime polling grows the command journal without a bound"
    );
    commands
        .seal(Duration::from_secs(15))
        .await
        .unwrap()
        .finish(None)
        .await
        .unwrap();
}

/// The generation's mutation collection, at the path its claim supervises.
fn mutations(root: &Path, generation: &impl serde::Serialize) -> OwnedCommands {
    let generation: String =
        serde_json::from_value(serde_json::to_value(generation).unwrap()).unwrap();
    OwnedCommands::new(
        root.join("intents/records")
            .join(instance().0)
            .join("generations")
            .join(generation)
            .join("mutations"),
        bun(),
    )
}

/// #2628: a read such as `runc state` or `nft list` changes nothing a crash
/// could leave half done, so it runs without a durable command record and
/// its 13 flushes. It still answers through the claim, after every earlier
/// mutation, and an ordinary mutation still leaves its record.
#[tokio::test]
async fn a_query_runs_without_a_command_record() {
    use reliaburger::grill::command::{ClaimedCommandExecutor, RuntimeCommandExecutor};
    let root = tempfile::tempdir().unwrap();
    let journal = journal(root.path());
    let id = instance();
    let claim = journal
        .claim(&id, None)
        .await
        .unwrap()
        .publish(&spec())
        .await
        .unwrap();
    let generation = claim.record().unwrap().generation.clone();
    let executor = ClaimedCommandExecutor::new(claim.supervise_commands(bun()).unwrap());
    let collection = mutations(root.path(), &generation);

    let output = executor
        .query("/bin/sh", &["-c", "printf read; exit 3"])
        .await
        .unwrap();
    assert_eq!(output.stdout, b"read");
    assert_eq!(output.exit_code, Some(3));
    assert!(collection.inventory().await.unwrap().is_empty());

    let output = executor.output("/bin/sh", &["-c", "exit 0"]).await.unwrap();
    assert_eq!(output.exit_code, Some(0));
    assert_eq!(collection.inventory().await.unwrap().len(), 1);
    let output = executor.query("/bin/sh", &["-c", "exit 0"]).await.unwrap();
    assert_eq!(output.exit_code, Some(0));
    assert_eq!(collection.inventory().await.unwrap().len(), 1);

    // A sealed generation answers no ordinary query, as it admits no
    // ordinary mutation.
    let cleanup = executor.seal(Duration::from_secs(15)).await.unwrap();
    assert!(executor.query("/bin/sh", &["-c", "exit 0"]).await.is_err());
    let output = cleanup.query("/bin/sh", &["-c", "exit 0"]).await.unwrap();
    assert_eq!(output.exit_code, Some(0));
    cleanup.finish(None).await.unwrap();
}

/// A query reads what earlier mutations did, so like a mutation it waits
/// for one a predecessor Bun left running (#734) instead of overtaking it.
#[tokio::test]
async fn a_query_waits_for_a_mutation_its_predecessor_left_running() {
    use reliaburger::grill::command::{ClaimedCommandExecutor, RuntimeCommandExecutor};
    let root = tempfile::tempdir().unwrap();
    // The fixture child starts `bun` as its owner inside the wait below, so
    // pay that first launch here (#1149).
    let _ = bun();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "runtime_command_fixture", "--nocapture"])
        .env("RELIABURGER_COMMAND_FIXTURE", root.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_for(&root.path().join("ready")).await;
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    let journal = journal(root.path());
    let id = instance();
    let generation = journal.observe(&id).await.unwrap();
    let executor = ClaimedCommandExecutor::new(
        journal
            .claim(&id, generation)
            .await
            .unwrap()
            .supervise_commands(bun())
            .unwrap(),
    );
    let release = root.path().join("release");
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(release, "continue").unwrap();
    });
    let late = root.path().join("late-mutation").display().to_string();
    let output = executor
        .query("/bin/sh", &["-c", &format!("test -f '{late}'")])
        .await
        .expect("the predecessor's finishing mutation refused the query");
    assert_eq!(output.exit_code, Some(0), "the query overtook a mutation");
    releaser.await.unwrap();
    executor
        .seal(Duration::from_secs(15))
        .await
        .unwrap()
        .finish(None)
        .await
        .unwrap();
}
