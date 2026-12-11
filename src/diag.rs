//! Bun's diagnostics, written by a thread of their own (#2592).
//!
//! The project's diagnostics are lines on stderr (and a few on stdout),
//! with no logging crate. `eprintln!` writes its line there and then, on
//! the thread that calls it, and in Bun that is usually a tokio worker. A
//! write to stderr is cheap until stderr is slow: a file on a busy disk, a
//! journal that's behind, a pipe nobody reads. Then the worker waits in
//! `write(2)` with it, and so does whatever task is queued there, the
//! agent loop and the runtime's timer included. Profiling #1412 on a
//! loaded Mac Studio found each line blocking a worker for tens of
//! milliseconds, and whole-process stalls of up to 5 s.
//!
//! [`diag!`](crate::diag) and [`diag_stdout!`](crate::diag_stdout) are
//! `eprintln!` and `println!` for Bun's code. Once Bun calls [`start`],
//! they format the line where they're called, which is only memory, and
//! hand it over a bounded channel to one writer thread, which does the
//! writing. A full channel means the writer is stuck behind a slow stream:
//! the line is dropped and counted rather than waited for, and the writer
//! says how many it dropped, where they were missing, once it gets going
//! again. Losing a diagnostic is better than stalling the node it
//! describes.
//!
//! Before [`start`], and in any process that never calls it (`relish`, the
//! tests, Bun's own pre-runtime helper commands), the macros are plain
//! `eprintln!` and `println!`. So shared library code can use them without
//! changing what `relish` prints, and a test's output is still captured.
//!
//! Lines still queued when the process ends would be lost, so Bun calls
//! [`flush`] before it returns from `main` and [`exit`] instead of
//! `std::process::exit`. A panic flushes too, then reports itself on
//! stderr directly, as it always has.

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Write a diagnostic line to stderr, like `eprintln!`, without waiting
/// for stderr once Bun has called [`diag::start`](crate::diag::start).
#[macro_export]
macro_rules! diag {
    () => {
        $crate::diag::emit($crate::diag::Stream::Stderr, format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::diag::emit($crate::diag::Stream::Stderr, format_args!($($arg)*))
    };
}

/// Write a line to stdout, like `println!`, without waiting for stdout
/// once Bun has called [`diag::start`](crate::diag::start).
#[macro_export]
macro_rules! diag_stdout {
    () => {
        $crate::diag::emit($crate::diag::Stream::Stdout, format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::diag::emit($crate::diag::Stream::Stdout, format_args!($($arg)*))
    };
}

/// Which of the process's streams a line goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stderr,
    Stdout,
}

/// How many lines may wait for the writer before new ones are dropped.
/// A few seconds of a busy node's output, and well under a megabyte.
pub const QUEUE_LINES: usize = 8192;

/// How long [`flush`] waits for the writer at shutdown or in a panic. A
/// stream that's stuck for longer loses what's queued; the process doesn't
/// wait on it.
pub const FLUSH_PATIENCE: Duration = Duration::from_secs(2);

/// The writer thread's name, so a panic on it doesn't wait for itself.
const WRITER_THREAD: &str = "diag-writer";

/// What the writer thread is handed.
enum Message {
    /// A formatted line, newline included, and how many lines were dropped
    /// just before it.
    Line {
        stream: Stream,
        text: String,
        dropped_before: u64,
    },
    /// Write everything queued before this, then answer.
    Flush {
        dropped_before: u64,
        done: mpsc::Sender<()>,
    },
}

/// A diagnostics writer: a bounded queue in front of one thread that
/// writes to the two streams it was given.
#[derive(Debug)]
pub struct Diagnostics {
    sender: SyncSender<Message>,
    /// Lines dropped since the last one that got into the queue.
    dropped: Arc<AtomicU64>,
}

impl Diagnostics {
    /// Start a writer thread for `stderr` and `stdout`, with room for
    /// `capacity` waiting lines.
    pub fn spawn<E, O>(stderr: E, stdout: O, capacity: usize) -> std::io::Result<Self>
    where
        E: Write + Send + 'static,
        O: Write + Send + 'static,
    {
        let (sender, receiver) = mpsc::sync_channel(capacity);
        std::thread::Builder::new()
            .name(WRITER_THREAD.to_string())
            .spawn(move || write_lines(receiver, stderr, stdout))?;
        Ok(Self {
            sender,
            dropped: Arc::new(AtomicU64::new(0)),
        })
    }

    /// Queue one line, formatted here. Never waits: `false` means the queue
    /// was full, or the writer gone, and the line was dropped.
    pub fn emit(&self, stream: Stream, args: fmt::Arguments<'_>) -> bool {
        let mut text = fmt::format(args);
        text.push('\n');
        // Take the count of lines dropped so far, so the writer reports them
        // where they're missing: just before this line.
        let dropped_before = self.dropped.swap(0, Ordering::Relaxed);
        let line = Message::Line {
            stream,
            text,
            dropped_before,
        };
        match self.sender.try_send(line) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped
                    .fetch_add(dropped_before + 1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Wait up to `patience` for the writer to write every line queued so
    /// far, and to report any dropped ones. `false` means it didn't in time.
    pub fn flush(&self, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        let (done, finished) = mpsc::channel();
        let mut message = Message::Flush {
            dropped_before: self.dropped.swap(0, Ordering::Relaxed),
            done,
        };
        // `SyncSender` has no send with a timeout, so a full queue is
        // retried until the deadline.
        loop {
            match self.sender.try_send(message) {
                Ok(()) => break,
                Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                    message = back;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Full(back) | TrySendError::Disconnected(back)) => {
                    if let Message::Flush { dropped_before, .. } = back {
                        self.dropped.fetch_add(dropped_before, Ordering::Relaxed);
                    }
                    return false;
                }
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        finished.recv_timeout(left).is_ok()
    }
}

/// The writer thread's loop: write each line to its stream, reporting the
/// lines dropped before it, until every sender is gone. Write errors are
/// ignored: there's nowhere left to report them.
fn write_lines<E: Write, O: Write>(receiver: Receiver<Message>, mut stderr: E, mut stdout: O) {
    for message in receiver {
        match message {
            Message::Line {
                stream,
                text,
                dropped_before,
            } => {
                report_dropped(&mut stderr, dropped_before);
                let _ = match stream {
                    Stream::Stderr => stderr.write_all(text.as_bytes()),
                    Stream::Stdout => stdout.write_all(text.as_bytes()),
                };
            }
            Message::Flush {
                dropped_before,
                done,
            } => {
                report_dropped(&mut stderr, dropped_before);
                let _ = stderr.flush();
                let _ = stdout.flush();
                let _ = done.send(());
            }
        }
    }
}

fn report_dropped<E: Write>(stderr: &mut E, dropped: u64) {
    if dropped > 0 {
        let _ = writeln!(
            stderr,
            "bun: {dropped} diagnostic line(s) dropped here: the output stream was too slow"
        );
    }
}

/// The process's writer, once [`start`] has made one, with the process it
/// was made in. A child forked without an exec has no writer thread, so it
/// writes directly.
static WRITER: OnceLock<(u32, Diagnostics)> = OnceLock::new();

/// Route this process's [`diag!`](crate::diag) and
/// [`diag_stdout!`](crate::diag_stdout) lines through a writer thread, and
/// make a panic flush them before it reports itself. Bun calls this once,
/// before it starts its runtime; a second call does nothing.
pub fn start() -> std::io::Result<()> {
    if WRITER.get().is_some() {
        return Ok(());
    }
    let writer = Diagnostics::spawn(std::io::stderr(), std::io::stdout(), QUEUE_LINES)?;
    if WRITER.set((std::process::id(), writer)).is_err() {
        return Ok(());
    }
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The panic message comes after the lines that led up to it. The
        // writer itself can't wait for itself.
        if std::thread::current().name() != Some(WRITER_THREAD) {
            flush(FLUSH_PATIENCE);
        }
        report(info);
    }));
    Ok(())
}

/// This process's writer, if [`start`] made one in this process.
fn writer() -> Option<&'static Diagnostics> {
    WRITER
        .get()
        .filter(|(pid, _)| *pid == std::process::id())
        .map(|(_, writer)| writer)
}

/// Write one line to `stream`: queued for the writer thread after
/// [`start`], and directly before it. What the macros call.
pub fn emit(stream: Stream, args: fmt::Arguments<'_>) {
    match (writer(), stream) {
        (Some(writer), _) => {
            writer.emit(stream, args);
        }
        (None, Stream::Stderr) => eprintln!("{args}"),
        (None, Stream::Stdout) => println!("{args}"),
    }
}

/// Wait up to `patience` for every queued line to be written. Returns at
/// once when there's no writer.
pub fn flush(patience: Duration) {
    if let Some(writer) = writer() {
        writer.flush(patience);
    }
}

/// Flush, then exit with `code`: `std::process::exit` for code that may
/// have queued lines.
pub fn exit(code: i32) -> ! {
    flush(FLUSH_PATIENCE);
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A stream that keeps what it's given, for the test to read.
    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Vec<u8>>>);

    impl Kept {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Kept {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A stream whose first write says it has started, then waits until
    /// the test opens it, the way a write to a pipe nobody reads waits.
    struct Gated {
        entered: mpsc::Sender<()>,
        open: Receiver<()>,
        opened: bool,
        kept: Kept,
    }

    impl Write for Gated {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if !self.opened {
                let _ = self.entered.send(());
                let _ = self.open.recv();
                self.opened = true;
            }
            self.kept.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn lines_reach_their_streams_in_order() {
        let (stderr, stdout) = (Kept::default(), Kept::default());
        let writer = Diagnostics::spawn(stderr.clone(), stdout.clone(), 16).unwrap();
        let answer = 42;
        assert!(writer.emit(Stream::Stderr, format_args!("bun: one {answer}")));
        assert!(writer.emit(Stream::Stdout, format_args!("bun: two")));
        assert!(writer.emit(Stream::Stderr, format_args!("bun: three")));
        assert!(writer.flush(FLUSH_PATIENCE));
        assert_eq!(stderr.text(), "bun: one 42\nbun: three\n");
        assert_eq!(stdout.text(), "bun: two\n");
    }

    #[test]
    fn a_stuck_stream_drops_lines_instead_of_blocking_and_reports_them_where_they_were() {
        let (entered, started_writing) = mpsc::channel();
        let (open, gate) = mpsc::channel();
        let stderr = Kept::default();
        let gated = Gated {
            entered,
            open: gate,
            opened: false,
            kept: stderr.clone(),
        };
        let writer = Diagnostics::spawn(gated, Kept::default(), 2).unwrap();
        assert!(writer.emit(Stream::Stderr, format_args!("line 0")));
        // The writer has taken line 0 and is stuck writing it.
        started_writing.recv().unwrap();

        let started = Instant::now();
        let queued: Vec<bool> = (1..10)
            .map(|line| writer.emit(Stream::Stderr, format_args!("line {line}")))
            .collect();
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "emitting to a stuck stream took {:?}",
            started.elapsed()
        );
        // Two fill the queue; the other seven are dropped.
        assert_eq!(
            queued,
            [true, true, false, false, false, false, false, false, false]
        );
        assert!(
            !writer.flush(Duration::from_millis(50)),
            "a stuck writer flushed"
        );

        open.send(()).unwrap();
        assert!(writer.flush(FLUSH_PATIENCE));
        assert!(writer.emit(Stream::Stderr, format_args!("after")));
        assert!(writer.flush(FLUSH_PATIENCE));
        assert_eq!(
            stderr.text(),
            "line 0\nline 1\nline 2\n\
             bun: 7 diagnostic line(s) dropped here: the output stream was too slow\n\
             after\n"
        );
    }

    /// Which printing the fixture uses, in its environment.
    const FIXTURE: &str = "RELIABURGER_DIAG_FIXTURE";

    /// How long the fixture's timer task asks to sleep.
    const NAP: Duration = Duration::from_millis(100);

    /// How long the fixture watches the control's nap, which never ends.
    const CONTROL_WATCH: Duration = Duration::from_secs(3);

    /// How long the fixture waits for the `diag!` nap before it calls the
    /// worker stuck. Not a bound on how long the nap may take: a nap that
    /// ends at all proves the worker wasn't stuck in `write(2)` (#2680).
    const HANG_GUARD: Duration = Duration::from_secs(30);

    /// Fill this process's stderr, a pipe nobody reads, until not one
    /// more byte fits, so the next write to it waits for good. Without
    /// this, the fixture's nap raced the printing: a loaded host could
    /// leave the worker short of a full pipe for the whole nap, and the
    /// control's nap ended on time.
    fn fill_stderr() {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        use std::os::fd::AsFd;
        let stderr = std::io::stderr();
        let fd = stderr.as_fd();
        let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL).unwrap());
        fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).unwrap();
        let block = [b'.'; 4096];
        // Large writes fill it fast; single bytes fill the last gap, which
        // a large write that doesn't fit leaves.
        for size in [block.len(), 1] {
            loop {
                match nix::unistd::write(fd, &block[..size]) {
                    Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
                    Err(nix::errno::Errno::EAGAIN) => break,
                    Err(error) => panic!("filling stderr: {error}"),
                }
            }
        }
        fcntl(fd, FcntlArg::F_SETFL(flags)).unwrap();
    }

    /// A Bun-sized runtime worker printing to a stderr nobody reads: a pipe
    /// already full before the runtime starts, so the first `write(2)` to
    /// it waits for good. On a runtime with one worker, the printing task
    /// holds that worker, so the only thread that could fire the timer is
    /// the one stuck. Prints how long a [`NAP`] took, or that it never
    /// ended.
    #[test]
    #[ignore = "subprocess fixture for a stderr nobody reads"]
    fn stderr_nobody_reads_fixture() {
        let Ok(mode) = std::env::var(FIXTURE) else {
            return;
        };
        fill_stderr();
        if mode == "diag" {
            start().unwrap();
        }
        // The control's worker is stuck for good, so watching it for
        // [`CONTROL_WATCH`] is enough. With `diag!` the nap ends; however
        // late a loaded host makes it, it isn't counted as stuck until
        // [`HANG_GUARD`] has passed.
        let patience = if mode == "diag" {
            HANG_GUARD
        } else {
            CONTROL_WATCH
        };
        let (slept, nap) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let printing = tokio::spawn(async move {
                    // The pipe is full, so the first `eprintln!` waits
                    // for good. `diag!` drops what its queue can't hold.
                    for line in 0..20_000 {
                        if mode == "diag" {
                            crate::diag!("bun: diagnostic {line} {:>80}", "padding");
                        } else {
                            eprintln!("bun: diagnostic {line} {:>80}", "padding");
                        }
                        tokio::task::yield_now().await;
                    }
                });
                let napping = tokio::spawn(async move {
                    let asked = Instant::now();
                    tokio::time::sleep(NAP).await;
                    let _ = slept.send(asked.elapsed());
                });
                let _ = tokio::join!(printing, napping);
            });
        });
        match nap.recv_timeout(patience) {
            Ok(took) => println!("diag-fixture nap_ms={}", took.as_millis()),
            Err(_) => println!("diag-fixture nap_ms=never"),
        }
        let _ = std::io::stdout().flush();
        // The printing thread may be stuck in a write for good: exit
        // without waiting for it, or for the test harness's report.
        std::process::exit(0);
    }

    /// Run the fixture with `mode`, its stderr a pipe this test never
    /// reads, and return how long its nap took, `None` if it never ended.
    fn nap_with_stderr_unread(mode: &str) -> Option<u128> {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "diag::tests::stderr_nobody_reads_fixture",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(FIXTURE, mode)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // Held, never read, until the child is gone.
        let _stderr = child.stderr.take();
        let mut stdout = child.stdout.take().unwrap();
        let (read, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
            let _ = read.send(text);
        });
        let text = output.recv_timeout(Duration::from_secs(60));
        let _ = child.kill();
        let _ = child.wait();
        let text = text.expect("the fixture didn't exit");
        // libtest prints "test <name> ... " without a newline before the
        // fixture's own output, so the marker can start mid-line.
        let nap = text
            .lines()
            .find_map(|line| {
                line.split_once("diag-fixture nap_ms=")
                    .map(|(_, rest)| rest)
            })
            .unwrap_or_else(|| panic!("the fixture printed no nap: {text}"));
        nap.trim().parse().ok()
    }

    #[test]
    fn printing_to_a_stderr_nobody_reads_holds_the_runtime_but_diag_does_not() {
        // The control: `eprintln!` on the worker waits in `write(2)` for
        // good, so the timer never fires. Without it, a passing `diag`
        // run could mean the write never blocked.
        let printed = nap_with_stderr_unread("eprintln");
        assert!(
            printed.is_none(),
            "eprintln! to a full pipe let a {NAP:?} nap end in {printed:?} ms"
        );
        // With `diag!` the same nap ends. How late isn't the question: a
        // loaded host can stretch a 100 ms sleep past a second, and a
        // fixed bound measured the host (#2680). A worker stuck in
        // `write(2)` never fires the timer at all, as the control shows.
        let queued = nap_with_stderr_unread("diag");
        assert!(
            queued.is_some(),
            "with diag! to a full pipe a {NAP:?} nap never ended in {HANG_GUARD:?}"
        );
    }
}
