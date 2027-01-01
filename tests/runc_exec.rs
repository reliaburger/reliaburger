//! Streaming exec into a runc container (#710): `runc exec` under the
//! launcher's process owner, with a terminal of the container's own or with
//! pipes. Gated: run with `make test-linux`.
#![cfg(target_os = "linux")]

#[path = "support/runc_residue.rs"]
mod runc_residue;

use reliaburger::grill::runc::RuncGrill;
use reliaburger::grill::{ImageStore, OciSpec};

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

fn instance(root: &Path) -> InstanceId {
    InstanceId(format!(
        "rbtest-runc-exec-{}",
        root.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .trim_start_matches('.')
    ))
}

fn spec(root: &Path, script: &str) -> OciSpec {
    let mut spec: OciSpec = serde_json::from_value(serde_json::json!({
        "root": {"path": "/empty-fixture", "readonly": true},
        "process": {"args": ["/bin/busybox", "sh", "-c", script], "env": ["PATH=/bin"], "cwd": "/", "user": {"uid": 0, "gid": 0}},
        "mounts": [], "linux": {"namespaces": []}
    })).unwrap();
    spec.mounts = reliaburger::grill::oci::standard_mounts();
    spec.linux.namespaces = reliaburger::grill::oci::standard_namespaces(None);
    std::fs::create_dir_all(root.join("shared")).unwrap();
    spec.mounts.push(reliaburger::grill::oci::OciMount {
        destination: "/work".into(),
        source: Some(root.join("shared")),
        mount_type: Some("bind".into()),
        options: vec!["bind".into(), "rw".into()],
    });
    spec
}

fn install_fixture(root: &Path, id: &InstanceId) {
    let rootfs = root.join("bundles").join(&id.0).join("rootfs");
    std::fs::create_dir_all(rootfs.join("bin")).unwrap();
    std::fs::create_dir_all(rootfs.join("work")).unwrap();
    std::fs::copy("/usr/bin/busybox", rootfs.join("bin/busybox")).unwrap();
}

use std::path::Path;
use std::time::{Duration, Instant};

use reliaburger::grill::exec_stream::{
    AttachRequest, ExecEvent, ExecExit, ExecSession, TerminalSize,
};
use reliaburger::grill::{Grill, InstanceId};

const BOUND: Duration = Duration::from_secs(30);

/// A running busybox container that sleeps, and its runtime.
async fn container(root: &Path) -> (reliaburger::grill::runc::RuncGrill, InstanceId) {
    container_running(root, "exec /bin/busybox sleep 120").await
}

/// A running busybox container running `script`, and its runtime.
async fn container_running(
    root: &Path,
    script: &str,
) -> (reliaburger::grill::runc::RuncGrill, InstanceId) {
    let runtime = runtime(root);
    let id = instance(root);
    runtime.create(&id, &spec(root, script)).await.unwrap();
    install_fixture(root, &id);
    runtime.start(&id).await.unwrap();
    (runtime, id)
}

fn busybox(script: &str) -> Vec<String> {
    vec![
        "/bin/busybox".into(),
        "sh".into(),
        "-c".into(),
        script.into(),
    ]
}

/// Read output until it contains `wanted`; returns all of it.
async fn read_until(session: &mut ExecSession, wanted: &str) -> String {
    let mut seen = Vec::new();
    let read = tokio::time::timeout(BOUND, async {
        while !String::from_utf8_lossy(&seen).contains(wanted) {
            match session.events.recv().await {
                Some(ExecEvent::Output { bytes, .. }) => seen.extend(bytes),
                other => return Err(format!("{other:?}")),
            }
        }
        Ok(())
    })
    .await;
    let text = String::from_utf8_lossy(&seen).into_owned();
    match read {
        Ok(Ok(())) => text,
        Ok(Err(ended)) => panic!("ended with {ended} before {wanted:?}: {text:?}"),
        Err(_) => panic!("never saw {wanted:?}: {text:?}"),
    }
}

/// Everything left, and the last event.
async fn finish(session: &mut ExecSession) -> (String, Option<ExecEvent>) {
    let mut seen = Vec::new();
    let last = tokio::time::timeout(BOUND, async {
        while let Some(event) = session.events.recv().await {
            match event {
                ExecEvent::Output { bytes, .. } => seen.extend(bytes),
                last => return Some(last),
            }
        }
        None
    })
    .await
    .expect("the session never ended");
    (String::from_utf8_lossy(&seen).into_owned(), last)
}

#[tokio::test]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn runc_exec_with_tty_reports_a_terminal() {
    let root = crate::runc_residue::RuncRoot::new();
    let (runtime, id) = container(root.path()).await;
    let mut session = runtime
        .attach(
            &id,
            &AttachRequest {
                // The terminal has its size from the start (#3334): no
                // waiting for runc to copy it over.
                command: busybox(
                    "/bin/busybox tty && /bin/busybox stty size && echo \"term=$TERM\"; exit 6",
                ),
                terminal: Some(TerminalSize { rows: 30, cols: 90 }),
                stdin: true,
            },
        )
        .await
        .unwrap();
    let (output, last) = finish(&mut session).await;
    assert!(output.contains("/dev/pts/"), "{output:?}");
    assert!(output.contains("30 90"), "{output:?}");
    assert!(output.contains("term=xterm"), "{output:?}");
    assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(6)))));
    runtime.kill(&id).await.unwrap();
}

/// #3334: the command's terminal has the asked size from its very first
/// moment, not only once runc copies it over after the start. That was a
/// race before the fix, which a loaded machine loses more often, so the
/// container keeps six CPUs busy (its spinners die with it) and the test
/// runs many sessions, each reading its size before anything else. They
/// run one after another: starting several side by side can fail an attach
/// with a broken pipe, a separate problem.
#[tokio::test]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn runc_exec_with_tty_starts_at_the_asked_size() {
    const SESSIONS: usize = 100;
    let root = crate::runc_residue::RuncRoot::new();
    let (runtime, id) = container_running(
        root.path(),
        "for spinner in 1 2 3 4 5 6; do while :; do :; done & done; \
         exec /bin/busybox sleep 300",
    )
    .await;
    let mut wrong = Vec::new();
    for _ in 0..SESSIONS {
        let mut session = runtime
            .attach(
                &id,
                &AttachRequest {
                    command: busybox("/bin/busybox stty size 2>&1"),
                    terminal: Some(TerminalSize { rows: 30, cols: 90 }),
                    stdin: true,
                },
            )
            .await
            .unwrap();
        let (output, last) = finish(&mut session).await;
        assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(0)))));
        if output.trim() != "30 90" {
            wrong.push(output);
        }
    }
    assert!(wrong.is_empty(), "{} of {SESSIONS}: {wrong:?}", wrong.len());
    // Each session's process spec goes with it, on the blocking pool, a
    // moment after the session.
    let bundle = root.path().join("bundles").join(&id.0);
    let deadline = Instant::now() + BOUND;
    loop {
        let left: Vec<_> = std::fs::read_dir(&bundle)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with("exec-process-"))
            .collect();
        if left.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "{left:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    runtime.kill(&id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn runc_exec_resize_reaches_the_container() {
    let root = crate::runc_residue::RuncRoot::new();
    let (runtime, id) = container(root.path()).await;
    let mut session = runtime
        .attach(
            &id,
            &AttachRequest {
                // The resize reaches the container's terminal through runc's
                // SIGWINCH, a moment after Bun's, so the shell waits for it.
                command: busybox(
                    "/bin/busybox stty size; read line; \
                     until [ \"$(/bin/busybox stty size)\" = \"44 132\" ]; \
                     do /bin/busybox sleep 0.05; done; /bin/busybox stty size",
                ),
                terminal: Some(TerminalSize { rows: 30, cols: 90 }),
                stdin: true,
            },
        )
        .await
        .unwrap();
    read_until(&mut session, "30 90").await;
    session
        .resize
        .as_ref()
        .unwrap()
        .send(TerminalSize {
            rows: 44,
            cols: 132,
        })
        .await
        .unwrap();
    session
        .stdin
        .as_ref()
        .unwrap()
        .send(b"go\n".to_vec())
        .await
        .unwrap();
    read_until(&mut session, "44 132").await;
    let (_, last) = finish(&mut session).await;
    assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(0)))));
    runtime.kill(&id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn runc_exec_pipes_stdin_and_passes_the_exit_code() {
    let root = crate::runc_residue::RuncRoot::new();
    let (runtime, id) = container(root.path()).await;
    let mut session = runtime
        .attach(
            &id,
            &AttachRequest {
                command: busybox("/bin/busybox tr a-z A-Z; echo oops >&2; exit 4"),
                terminal: None,
                stdin: true,
            },
        )
        .await
        .unwrap();
    let stdin = session.stdin.take().unwrap();
    stdin.send(b"into the container\n".to_vec()).await.unwrap();
    drop(stdin);
    let (output, last) = finish(&mut session).await;
    assert!(output.contains("INTO THE CONTAINER\n"), "{output:?}");
    assert!(output.contains("oops\n"), "{output:?}");
    assert_eq!(last, Some(ExecEvent::Exit(ExecExit::exited(Some(4)))));
    runtime.kill(&id).await.unwrap();
}

/// The command beats a heartbeat into a shared file; once the session
/// is dropped, the heartbeat must stop.
async fn assert_heartbeat_stops(root: &Path) {
    let heartbeat = root.join("shared/heartbeat");
    let deadline = Instant::now() + BOUND;
    loop {
        let before = std::fs::read_to_string(&heartbeat).unwrap_or_default();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let after = std::fs::read_to_string(&heartbeat).unwrap_or_default();
        if before == after {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the command outlived its session"
        );
    }
}

const HEARTBEAT: &str = "echo started; i=0; while true; do i=$((i+1)); \
                         echo $i > /work/heartbeat; /bin/busybox sleep 0.1; done";

#[tokio::test]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn closing_a_runc_session_kills_the_command() {
    let root = crate::runc_residue::RuncRoot::new();
    let (runtime, id) = container(root.path()).await;
    for terminal in [None, Some(TerminalSize::DEFAULT)] {
        let mut session = runtime
            .attach(
                &id,
                &AttachRequest {
                    command: busybox(HEARTBEAT),
                    terminal,
                    stdin: terminal.is_some(),
                },
            )
            .await
            .unwrap();
        read_until(&mut session, "started").await;
        drop(session);
        assert_heartbeat_stops(root.path()).await;
    }
    runtime.kill(&id).await.unwrap();
}

/// Sessions opened side by side in each round of
/// [`parallel_runc_sessions_into_one_container_are_independent`].
const PARALLEL_SESSIONS: usize = 8;

/// Rounds of that test; `RELIABURGER_PARALLEL_EXEC_ROUNDS` raises it for a
/// longer hunt.
const PARALLEL_ROUNDS: usize = 25;

/// Busy threads that load the host while sessions open, at most six (the
/// project's bound on load generators), stopped when this drops. They are
/// threads of the test process, so they can't outlive it.
struct Spinners {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Spinners {
    fn start() -> Self {
        use std::sync::atomic::Ordering;
        let count = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(6);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads = (0..count)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut spin = 0_u64;
                    while !stop.load(Ordering::Relaxed) {
                        spin = std::hint::black_box(spin.wrapping_add(1));
                    }
                })
            })
            .collect();
        Self { stop, threads }
    }
}

impl Drop for Spinners {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// One session of a round: open it, read its marker, hear its exit.
async fn one_parallel_session(
    runtime: &RuncGrill,
    id: &InstanceId,
    round: usize,
    index: usize,
) -> Result<(), String> {
    let terminal = index.is_multiple_of(2).then_some(TerminalSize::DEFAULT);
    let marker = format!("session-{round}-{index}");
    let code = (index % 7) as i32 + 1;
    let mut session = runtime
        .attach(
            id,
            &AttachRequest {
                command: busybox(&format!("echo {marker}; exit {code}")),
                terminal,
                stdin: terminal.is_some(),
            },
        )
        .await
        .map_err(|error| format!("{marker} (tty {}): {error}", terminal.is_some()))?;
    let (output, last) = finish(&mut session).await;
    if !output.contains(&marker) {
        return Err(format!("{marker}: output {output:?}, last {last:?}"));
    }
    if last != Some(ExecEvent::Exit(ExecExit::exited(Some(code)))) {
        return Err(format!("{marker}: ended with {last:?}, output {output:?}"));
    }
    Ok(())
}

/// #3401: sessions opened side by side into one container, with and
/// without a terminal, on a loaded host, each get their own command,
/// output and exit. One of eight used to fail with "Broken pipe" or
/// "Connection reset by peer".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires root, runc, static /usr/bin/busybox, ip and nft; run with make test-linux"]
async fn parallel_runc_sessions_into_one_container_are_independent() {
    let root = crate::runc_residue::RuncRoot::new();
    let runtime = runtime(root.path());
    let id = instance(root.path());
    // Long enough for a loaded host's longest run.
    runtime
        .create(&id, &spec(root.path(), "exec /bin/busybox sleep 3600"))
        .await
        .unwrap();
    install_fixture(root.path(), &id);
    runtime.start(&id).await.unwrap();
    let rounds = std::env::var("RELIABURGER_PARALLEL_EXEC_ROUNDS")
        .ok()
        .and_then(|rounds| rounds.parse().ok())
        .unwrap_or(PARALLEL_ROUNDS);
    let spinners = Spinners::start();
    let mut failures = Vec::new();
    for round in 0..rounds {
        let sessions =
            (0..PARALLEL_SESSIONS).map(|index| one_parallel_session(&runtime, &id, round, index));
        for result in futures_util::future::join_all(sessions).await {
            if let Err(failure) = result {
                failures.push(failure);
            }
        }
    }
    drop(spinners);
    runtime.kill(&id).await.unwrap();
    assert!(
        failures.is_empty(),
        "{} of {} sessions failed: {failures:#?}",
        failures.len(),
        rounds * PARALLEL_SESSIONS
    );
}
