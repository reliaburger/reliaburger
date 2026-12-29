//! Streaming exec (#710) on the production process runtime: an owned
//! `ProcessGrill`, whose workloads and exec commands each run under a real
//! `bun` process owner.
//!
//! These drive `Grill::attach` directly. `relish_exec.rs` drives the same
//! path end to end, through a real node's API and the `relish` binary.

use std::path::Path;
use std::time::{Duration, Instant};

use reliaburger::bun::agent::{InstanceStop, stop_runtime_instance};
use reliaburger::grill::exec_stream::{
    AttachRequest, ExecEvent, ExecExit, ExecSession, OutputStream, TerminalSize,
};
use reliaburger::grill::oci::{OciLinux, OciProcess, OciRoot, OciSpec, OciUser};
use reliaburger::grill::process::ProcessGrill;
use reliaburger::grill::{Grill, InstanceId, StartFailure};

/// Longest any one session in these tests may take.
const SESSION_BOUND: Duration = Duration::from_secs(30);

fn runtime(directory: &Path) -> ProcessGrill {
    // Every owned start runs a `bun` owner that gets 15 s to answer, so its
    // first launch mustn't land inside that (#1149).
    crate::first_launch::first_launch(&[(Path::new(env!("CARGO_BIN_EXE_bun")), &["--version"])]);
    ProcessGrill::with_owner(directory.to_path_buf(), env!("CARGO_BIN_EXE_bun").into())
}

fn workload(script: &str) -> OciSpec {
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
            env: vec!["GREETING=from-the-workload".into()],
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

/// A running workload that sleeps, under an owner in a fresh directory.
struct Workload {
    _directory: crate::root_processes::OwnedTempDir,
    scratch: std::path::PathBuf,
    grill: ProcessGrill,
    id: InstanceId,
}

impl Workload {
    async fn start(name: &str) -> Workload {
        // Short paths: the owner's socket path must fit in `sun_path`.
        let directory = crate::root_processes::tempdir_in("/tmp");
        let scratch = directory.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let grill = runtime(&directory.path().join("owners"));
        let id = InstanceId(format!("default__{name}-0"));
        grill
            .create(&id, &workload("exec sleep 300"))
            .await
            .unwrap();
        grill.start(&id).await.unwrap();
        Workload {
            _directory: directory,
            scratch,
            grill,
            id,
        }
    }

    async fn attach(
        &self,
        command: &str,
        terminal: Option<TerminalSize>,
        stdin: bool,
    ) -> ExecSession {
        let request = AttachRequest {
            command: vec!["/bin/sh".into(), "-c".into(), command.into()],
            terminal,
            stdin,
        };
        tokio::time::timeout(SESSION_BOUND, self.grill.attach(&self.id, &request))
            .await
            .expect("attach never answered")
            .unwrap()
    }

    async fn stop(self) {
        let stop = InstanceStop::for_policy(None, Duration::from_secs(10));
        tokio::time::timeout(
            SESSION_BOUND,
            stop_runtime_instance(&self.grill, &self.id, &stop, Duration::from_secs(10)),
        )
        .await
        .expect("the stop never finished")
        .unwrap();
    }
}

/// Everything a session printed on each stream, and how it ended.
#[derive(Debug, Default)]
struct Transcript {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    last: Option<ExecEvent>,
}

impl Transcript {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

async fn finish(session: &mut ExecSession) -> Transcript {
    tokio::time::timeout(SESSION_BOUND, async {
        let mut transcript = Transcript::default();
        while let Some(event) = session.events.recv().await {
            match event {
                ExecEvent::Output {
                    stream: OutputStream::Stdout,
                    bytes,
                } => transcript.stdout.extend(bytes),
                ExecEvent::Output {
                    stream: OutputStream::Stderr,
                    bytes,
                } => transcript.stderr.extend(bytes),
                last => {
                    transcript.last = Some(last);
                    break;
                }
            }
        }
        transcript
    })
    .await
    .expect("the session never ended")
}

/// Read stdout until it contains `wanted`, and return all of it.
async fn read_until(session: &mut ExecSession, wanted: &str) -> String {
    let mut seen = Vec::new();
    tokio::time::timeout(SESSION_BOUND, async {
        while !String::from_utf8_lossy(&seen).contains(wanted) {
            match session.events.recv().await {
                Some(ExecEvent::Output { bytes, .. }) => seen.extend(bytes),
                other => panic!(
                    "the session ended before printing {wanted:?}: {other:?}, after {:?}",
                    String::from_utf8_lossy(&seen)
                ),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "never saw {wanted:?}, only {:?}",
            String::from_utf8_lossy(&seen)
        )
    });
    String::from_utf8_lossy(&seen).into_owned()
}

fn exit(code: i32) -> Option<ExecEvent> {
    Some(ExecEvent::Exit(ExecExit::exited(Some(code))))
}

#[tokio::test]
async fn streaming_exec_runs_through_the_owner_with_the_workloads_environment() {
    let workload = Workload::start("attach-env").await;
    let mut session = workload
        .attach("echo \"$GREETING\"; echo oops >&2; exit 4", None, false)
        .await;
    let transcript = finish(&mut session).await;
    assert_eq!(transcript.stdout(), "from-the-workload\n");
    assert_eq!(transcript.stderr, b"oops\n");
    assert_eq!(transcript.last, exit(4));
    workload.stop().await;
}

#[tokio::test]
async fn output_streams_before_the_command_exits() {
    let workload = Workload::start("attach-stream").await;
    let mut session = workload
        .attach("echo first; sleep 30; echo never", None, false)
        .await;
    let started = Instant::now();
    let seen = read_until(&mut session, "first").await;
    assert_eq!(seen, "first\n");
    assert!(started.elapsed() < Duration::from_secs(20));
    drop(session);
    workload.stop().await;
}

#[tokio::test]
async fn piped_stdin_reaches_the_command_and_closing_it_ends_input() {
    let workload = Workload::start("attach-stdin").await;
    let mut session = workload.attach("tr a-z A-Z", None, true).await;
    let stdin = session.stdin.take().expect("asked for stdin");
    stdin.send(b"piped ".to_vec()).await.unwrap();
    stdin.send(b"through\n".to_vec()).await.unwrap();
    drop(stdin);
    let transcript = finish(&mut session).await;
    assert_eq!(transcript.stdout(), "PIPED THROUGH\n");
    assert_eq!(transcript.last, exit(0));
    workload.stop().await;
}

#[tokio::test]
async fn an_interactive_shell_round_trips_through_a_terminal() {
    let workload = Workload::start("attach-tty").await;
    let mut session = workload
        .attach(
            "exec /bin/sh -i",
            Some(TerminalSize { rows: 30, cols: 90 }),
            true,
        )
        .await;
    let stdin = session.stdin.clone().expect("a terminal has stdin");
    stdin
        .send(b"tty >/dev/null && echo is-a-tty; stty size; echo \"term=$TERM\"\n".to_vec())
        .await
        .unwrap();
    let seen = read_until(&mut session, "term=xterm").await;
    assert!(seen.contains("is-a-tty"), "{seen:?}");
    assert!(seen.contains("30 90"), "{seen:?}");

    // A resize reaches the terminal the shell reads its size from.
    session
        .resize
        .as_ref()
        .expect("a terminal session resizes")
        .send(TerminalSize {
            rows: 40,
            cols: 120,
        })
        .await
        .unwrap();
    // Give the resize a moment to land before asking again.
    tokio::time::sleep(Duration::from_millis(200)).await;
    stdin.send(b"stty size\n".to_vec()).await.unwrap();
    read_until(&mut session, "40 120").await;

    // Ctrl-C reaches the foreground job through the terminal, not the
    // shell: `sleep` dies, the shell carries on.
    stdin
        .send(b"sleep 30; echo after-sleep\n".to_vec())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    stdin.send(vec![0x03]).await.unwrap();
    stdin.send(b"echo still-here\n".to_vec()).await.unwrap();
    read_until(&mut session, "still-here").await;

    // The shell's own exit code is the session's.
    stdin.send(b"exit 9\n".to_vec()).await.unwrap();
    let transcript = finish(&mut session).await;
    assert_eq!(transcript.last, exit(9), "{transcript:?}");
    workload.stop().await;
}

#[tokio::test]
async fn ctrl_d_ends_an_interactive_shell() {
    let workload = Workload::start("attach-eof").await;
    let mut session = workload
        .attach("exec /bin/sh -i", Some(TerminalSize::DEFAULT), true)
        .await;
    let stdin = session.stdin.clone().expect("a terminal has stdin");
    stdin.send(b"echo ready\n".to_vec()).await.unwrap();
    read_until(&mut session, "ready").await;
    stdin.send(vec![0x04]).await.unwrap();
    let transcript = finish(&mut session).await;
    assert_eq!(transcript.last, exit(0), "{transcript:?}");
    workload.stop().await;
}

#[tokio::test]
async fn ending_the_session_kills_the_command() {
    let workload = Workload::start("attach-cancel").await;
    let pid_file = workload.scratch.join("pid");
    let mut session = workload
        .attach(
            &format!(
                "echo $$ > {}; echo started; exec sleep 300",
                pid_file.display()
            ),
            None,
            false,
        )
        .await;
    read_until(&mut session, "started").await;
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    drop(session);
    let deadline = Instant::now() + SESSION_BOUND;
    while reliaburger::grill::records::process_start_time(pid as u32).is_some() {
        assert!(
            Instant::now() < deadline,
            "the command outlived its session"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    workload.stop().await;
}

/// A program that isn't there never starts, and the session says so with
/// the `exec`'s errno, not as the command's own exit (#2830).
#[tokio::test]
async fn a_missing_program_ends_the_session_as_not_started_with_enoent() {
    let workload = Workload::start("attach-missing").await;
    let request = AttachRequest {
        command: vec!["/nonexistent/program".into()],
        terminal: None,
        stdin: false,
    };
    let mut session = workload.grill.attach(&workload.id, &request).await.unwrap();
    let transcript = finish(&mut session).await;
    match transcript.last {
        Some(ExecEvent::Exit(ExecExit {
            start_failure: Some(failure),
            ..
        })) => {
            assert_eq!(failure, StartFailure::from_errno(nix::libc::ENOENT));
            assert_eq!(failure.reason, "No such file or directory");
            assert_eq!(failure.shell_exit_code(), 127);
        }
        other => panic!("expected a start failure, got {other:?}"),
    }
    workload.stop().await;
}

/// The one-shot exec reports a program that isn't there as a start
/// failure too, with ENOENT, while a command that ran and failed has none
/// (#2830).
#[tokio::test]
async fn a_one_shot_exec_of_a_missing_program_reports_enoent_not_an_exit() {
    let workload = Workload::start("oneshot-missing").await;
    let missing = workload
        .grill
        .exec(&workload.id, &["/nonexistent/program".to_string()])
        .await
        .unwrap();
    let failed = workload
        .grill
        .exec(
            &workload.id,
            &[
                "/bin/sh".to_string(),
                "-c".to_string(),
                "exit 1".to_string(),
            ],
        )
        .await
        .unwrap();
    workload.stop().await;
    assert_eq!(
        missing.start_failure,
        Some(StartFailure::from_errno(nix::libc::ENOENT)),
        "{missing:?}"
    );
    assert_eq!(failed.exit_code, 1, "{failed:?}");
    assert_eq!(failed.start_failure, None, "{failed:?}");
}

/// A file that's there but can't be executed is a start failure with
/// EACCES, which a shell reports as 126 (#2830, #2816).
#[tokio::test]
async fn a_one_shot_exec_of_a_file_without_execute_permission_reports_eacces() {
    let workload = Workload::start("oneshot-noexec").await;
    let script = workload.scratch.join("not-executable");
    std::fs::write(&script, "#!/bin/sh\necho ran\n").unwrap();
    let answer = workload
        .grill
        .exec(&workload.id, &[script.to_str().unwrap().to_string()])
        .await
        .unwrap();
    workload.stop().await;
    let failure = answer.start_failure.expect("a start failure");
    assert_eq!(failure.errno, Some(nix::libc::EACCES), "{failure:?}");
    assert_eq!(failure.shell_exit_code(), 126);
}
