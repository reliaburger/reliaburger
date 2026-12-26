//! `relish exec` end to end (#710): the compiled `relish` against a real
//! Bun on the process runtime, through the API, the agent and the
//! workload's process owner.

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::bun_process;
use bun_process::{
    BunProcess, reserve_address, run_relish, spawn_bun_with_port_retry, wait_for_relish,
    wait_for_relish_output, write_portable_node_config,
};

/// Longest any one `relish exec` here may take.
const BOUND: Duration = Duration::from_secs(60);

/// A node running `shell`, a process app that sleeps, and its endpoint.
struct Node {
    // Fields drop in declaration order: Bun must stop before its data
    // directory goes, or the directory is removed under a running Bun (#3119).
    bun: BunProcess,
    root: tempfile::TempDir,
    endpoint: String,
}

impl Node {
    fn start() -> Node {
        // Short paths: owners' sockets live under the data directory.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let (mut bun, address) = spawn_bun_with_port_retry(false, || {
            let config = write_portable_node_config(root.path());
            let mut text = std::fs::read_to_string(&config).unwrap();
            text.push_str(
                "\n[process_workloads]\nallowed_binaries = [\"/bin/sh\"]\nmount_isolation = false\n",
            );
            std::fs::write(&config, text).unwrap();
            (config, reserve_address(), root.path().join("bun.log"))
        });
        let endpoint = format!("http://{address}");
        wait_for_relish(&mut bun, &["--endpoint", &endpoint, "status"]);
        let manifest = root.path().join("shell.toml");
        std::fs::write(
            &manifest,
            "[app.shell]\nexec = \"/bin/sh\"\ncommand = [\"-c\", \"exec sleep 600\"]\n\
             env = { GREETING = \"hello from the app\" }\n",
        )
        .unwrap();
        let apply = run_relish(&["--endpoint", &endpoint, "apply", manifest.to_str().unwrap()]);
        bun_process::assert_success(&apply, "relish apply");
        wait_for_relish_output(
            &mut bun,
            &["--endpoint", &endpoint, "apps", "--instances"],
            "ready",
        );
        Node {
            root,
            bun,
            endpoint,
        }
    }

    /// `relish --endpoint … ARGS`, isolated from the developer's own setup.
    fn relish(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_relish"));
        crate::isolated_relish::isolate_relish(&mut command, self.root.path());
        command.arg("--endpoint").arg(&self.endpoint).args(args);
        command
    }
}

/// Run `command` to the end with `input` on stdin, within [`BOUND`].
fn run(mut command: Command, input: &[u8]) -> std::process::Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Input goes in on a thread of its own while the output is read, as a
    // shell pipeline would, so a big input can't wait on unread output.
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let pid = child.id();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(child.wait_with_output().unwrap());
    });
    let output = finished.recv_timeout(BOUND).unwrap_or_else(|_| {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
        panic!("relish exec never finished")
    });
    writer.join().unwrap();
    output
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn exec_into_a_process_app_streams_pipes_and_passes_the_exit_code() {
    let node = Node::start();

    // Output arrives on the stream it was written to, and the command's exit
    // code is relish's.
    let output = run(
        node.relish(&[
            "exec",
            "shell",
            "--",
            "sh",
            "-c",
            "echo \"$GREETING\"; echo oops >&2; exit 5",
        ]),
        b"",
    );
    assert_eq!(text(&output.stdout), "hello from the app\n", "{output:?}");
    // Before the command's own stderr, one line says where it ran (#2682).
    let stderr = text(&output.stderr);
    let (banner, rest) = stderr.split_once('\n').unwrap_or_default();
    assert!(
        banner.starts_with("exec: default__shell-0 on ") && rest == "oops\n",
        "{output:?}"
    );
    assert_eq!(output.status.code(), Some(5), "{output:?}");

    // `-i` pipes stdin through, and its end is the command's end of input.
    let output = run(
        node.relish(&["exec", "-i", "shell", "--", "tr", "a-z", "A-Z"]),
        b"piped through\n",
    );
    assert_eq!(text(&output.stdout), "PIPED THROUGH\n", "{output:?}");
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    // `-o json` is still the one-shot answer agents rely on, in the agent
    // envelope (#2815): a command that ran is `ok`, whatever its code.
    let output = run(
        node.relish(&[
            "-o",
            "json",
            "exec",
            "shell",
            "--",
            "sh",
            "-c",
            "echo hi; exit 3",
        ]),
        b"",
    );
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["data"]["exit_code"], 3, "{answer}");
    assert_eq!(answer["data"]["command"][0], "sh", "{answer}");
    assert_eq!(answer["data"]["instance"], "default__shell-0", "{answer}");
    assert!(
        answer["data"]["node"]
            .as_str()
            .is_some_and(|node| !node.is_empty()),
        "{answer}"
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    // A command that isn't in the instance never ran (#2830). relish says
    // so in a shell's words and exits 127 (#2816), in a session and in the
    // one-shot envelope, which is `ok: false`, not an answer with exit 1.
    let output = run(node.relish(&["exec", "shell", "--", "nosuchcmd"]), b"");
    assert_eq!(output.status.code(), Some(127), "{output:?}");
    assert!(
        text(&output.stderr).contains("relish: command not found in the instance: nosuchcmd"),
        "{output:?}"
    );
    let output = run(
        node.relish(&["-o", "json", "exec", "shell", "--", "nosuchcmd"]),
        b"",
    );
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(answer["ok"], false, "{answer}");
    assert_eq!(answer["error"]["code"], "command_not_found", "{answer}");
    assert_eq!(
        answer["error"]["message"], "command not found in the instance: nosuchcmd",
        "{answer}"
    );
    assert_eq!(output.status.code(), Some(127), "{output:?}");
    // And it refuses a session's flags rather than ignoring them.
    let output = run(
        node.relish(&["-o", "json", "exec", "-it", "shell", "--", "sh"]),
        b"",
    );
    assert_ne!(output.status.code(), Some(0), "{output:?}");

    // Output streams while the command runs, and Ctrl-C ends the session
    // and kills the command.
    let pid_file = node.root.path().join("streamed.pid");
    let script = format!(
        "echo $$ > {}; echo first; exec sleep 300",
        pid_file.display()
    );
    let mut child = KillOnDrop(
        node.relish(&["exec", "shell", "--", "sh", "-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut first = [0u8; 6];
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_exact(&mut first)
        .unwrap();
    assert_eq!(&first, b"first\n");
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.0.id() as i32),
        nix::sys::signal::Signal::SIGINT,
    )
    .unwrap();
    let deadline = Instant::now() + BOUND;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "relish ignored Ctrl-C");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(130));
    let deadline = Instant::now() + BOUND;
    while reliaburger::grill::records::process_start_time(pid).is_some() {
        assert!(Instant::now() < deadline, "the command outlived relish");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(node.bun);
}

/// Megabytes of stdin through a filter come back whole: neither end stops
/// reading output while its input waits, so neither waits for the other.
#[test]
fn megabytes_piped_through_cat_come_back_whole() {
    let node = Node::start();
    // Lines, so a lost or doubled chunk shows; 8 MiB, past the pipes.
    let input: Vec<u8> = (0..)
        .map(|line: u32| format!("{line:08}\n"))
        .take(8 * 1024 * 1024 / 9)
        .collect::<String>()
        .into_bytes();
    let output = run(node.relish(&["exec", "-i", "shell", "--", "cat"]), &input);
    assert_eq!(output.status.code(), Some(0), "{:?}", text(&output.stderr));
    assert_eq!(output.stdout.len(), input.len());
    assert!(output.stdout == input, "the round trip changed the bytes");
    drop(node.bun);
}

/// What the remote side has written to the local terminal so far, read
/// by a thread of its own so a quiet terminal never blocks the test.
struct Screen {
    chunks: std::sync::mpsc::Receiver<Vec<u8>>,
    seen: Vec<u8>,
}

impl Screen {
    fn new(mut master: std::fs::File) -> Screen {
        let (sender, chunks) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(read) = master.read(&mut buffer) {
                if read == 0 || sender.send(buffer[..read].to_vec()).is_err() {
                    return;
                }
            }
        });
        Screen {
            chunks,
            seen: Vec::new(),
        }
    }

    /// Wait until the screen shows `wanted`.
    fn wait_for(&mut self, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !text(&self.seen).contains(wanted) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) if !left.is_zero() => {
                    self.seen.extend(chunk);
                    assert!(
                        self.seen.len() < 64 * 1024,
                        "runaway terminal output, starting {:?}",
                        String::from_utf8_lossy(&self.seen[..2000.min(self.seen.len())])
                    );
                }
                _ => {
                    let shown = self.text();
                    let tail: String = shown
                        .chars()
                        .rev()
                        .take(2000)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    panic!(
                        "never saw {wanted:?}; {} bytes, ending {tail:?}",
                        shown.len()
                    )
                }
            }
        }
    }

    fn drain(&mut self) {
        while let Ok(chunk) = self.chunks.try_recv() {
            self.seen.extend(chunk);
        }
    }

    fn text(&self) -> String {
        text(&self.seen)
    }
}

/// A `relish` that a failed test mustn't leave running.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whether the terminal `fd` is a side of is in its ordinary, cooked mode.
fn cooked(fd: &OwnedFd) -> bool {
    use nix::sys::termios::{LocalFlags, tcgetattr};
    let attributes = tcgetattr(fd).unwrap();
    attributes
        .local_flags
        .contains(LocalFlags::ICANON | LocalFlags::ECHO)
}

#[test]
fn interactive_exec_into_a_process_app_echoes_stdin() {
    let node = Node::start();
    let size = nix::pty::Winsize {
        ws_row: 33,
        ws_col: 99,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = nix::pty::openpty(Some(&size), None).unwrap();
    assert!(cooked(&pty.slave));
    let mut command = node.relish(&["exec", "-it", "shell", "--", "sh", "-i"]);
    command
        .stdin(Stdio::from(pty.slave.try_clone().unwrap()))
        .stdout(Stdio::from(pty.slave.try_clone().unwrap()))
        .stderr(Stdio::from(pty.slave.try_clone().unwrap()));
    // No controlling terminal: when its leader exits, a session's terminal
    // is hung up, and the check below couldn't read the terminal's modes.
    // `relish` sets them on its stdin, which is the terminal.
    let mut child = KillOnDrop(command.spawn().unwrap());
    let mut master = std::fs::File::from(pty.master);
    let mut screen = Screen::new(master.try_clone().unwrap());

    // The remote shell has a terminal of the local one's size, and echoes
    // what's typed: the round trip of a real interactive shell.
    master
        .write_all(b"tty >/dev/null && echo is-a-tty; stty size; echo \"$((40 + 2))-echoed\"\n")
        .unwrap();
    screen.wait_for("42-echoed");
    let transcript = screen.text();
    // The line naming the instance comes before the session's output, and
    // ends in `\r\n`: the terminal was still cooked (its `\n` translated)
    // when relish wrote it, so raw mode never mangles it (#2682).
    let banner = transcript
        .find("exec: default__shell-0 on ")
        .unwrap_or_else(|| panic!("no exec line: {transcript:?}"));
    let banner_end = banner
        + transcript[banner..]
            .find("\r\n")
            .unwrap_or_else(|| panic!("the exec line isn't a whole line: {transcript:?}"));
    assert!(
        transcript
            .find("33 99")
            .is_some_and(|output| output > banner_end),
        "{transcript:?}"
    );
    assert!(transcript.contains("is-a-tty"), "{transcript:?}");
    assert!(transcript.contains("33 99"), "{transcript:?}");
    // While the session runs, the local terminal is raw: relish passes keys
    // through and the remote terminal echoes them.
    assert!(!cooked(&pty.slave), "the local terminal isn't raw");

    // Ctrl-C interrupts the remote foreground job, not relish.
    // Each marker is quoted apart, so the terminal's echo of the typed
    // line never matches what only the command's output says.
    master.write_all(b"echo sle\"\"eping; sleep 30\n").unwrap();
    screen.wait_for("sleeping");
    std::thread::sleep(Duration::from_millis(300));
    master.write_all(&[0x03]).unwrap();
    master.write_all(b"echo still\"\"-here\n").unwrap();
    screen.wait_for("still-here");

    // The shell's exit code is relish's, and the local terminal is put back.
    master.write_all(b"exit 7\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        screen.drain();
        assert!(
            Instant::now() < deadline,
            "relish never exited: {:?}",
            screen.text()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    screen.drain();
    assert_eq!(status.code(), Some(7), "{:?}", screen.text());
    assert!(cooked(&pty.slave), "relish left the terminal raw");
    drop(node.bun);
}
