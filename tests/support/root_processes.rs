//! Teardown that kills only the processes a test started under its root.
//!
//! Tests that run real Bun nodes leave detached owners, Runc commands and
//! helpers behind when they fail, so their teardown scans `/proc` for
//! processes that name the test's root and kills them. The scan sees every
//! process on the host, including whatever runs the tests (a CI runner, a
//! shell, an editor), so the decision of what to signal must stay inside
//! what the test owns (#800):
//!
//! - A process whose command line names one of the test's unique paths was
//!   started for this test.
//! - A process that only holds a file under those paths counts only if it
//!   descends from the test process: anything can open a file in `/tmp`.
//! - A whole process group is killed only when an owned process leads it,
//!   as Bun's detached owners do. Any other owned process is killed alone.
//!
//! Everything else is left running, however it matched.
//!
//! [`stop_named`] is the gentler, portable teardown a Bun fixture uses on
//! every host (#3017): it asks first, so an owner stops its workload too.
#![allow(dead_code)]

use std::path::Path;
use std::time::{Duration, Instant};

use nix::unistd::Pid;

/// One process the scan found naming, or holding a file under, a needle.
#[derive(Debug, Clone)]
pub struct Matched {
    /// The process.
    pub pid: Pid,
    /// Its process group, if it could still be read.
    pub group: Option<Pid>,
    /// Whether its command line names a needle.
    pub names_needle: bool,
    /// Whether it is a descendant of the test process.
    pub descends_from_test: bool,
}

/// What teardown does to one matched process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Teardown {
    /// SIGKILL the whole group the process leads.
    Group(Pid),
    /// SIGKILL only this process.
    Process(Pid),
    /// Leave it alone: the test didn't start it.
    Spare,
}

/// Decide what to do with one matched process, given the test's own group.
pub fn decide(process: &Matched, test_group: Pid) -> Teardown {
    if process.pid.as_raw() <= 1 {
        return Teardown::Spare;
    }
    if !process.names_needle && !process.descends_from_test {
        return Teardown::Spare;
    }
    match process.group {
        // An owner leads its own group, so killing the group takes the Runc
        // child it is waiting on too. Bun shares the test's group, and
        // signalling that group would kill the test binary itself.
        Some(group) if group == process.pid && group != test_group => Teardown::Group(group),
        _ => Teardown::Process(process.pid),
    }
}

/// Every process (other than this one) whose command line, or any of whose
/// open files, contains one of `needles`.
#[cfg(target_os = "linux")]
pub fn matching(needles: &[Vec<u8>]) -> Vec<Matched> {
    let me = std::process::id() as i32;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let names = |bytes: &[u8]| {
        needles
            .iter()
            .any(|needle| bytes.windows(needle.len()).any(|part| part == needle))
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
            // The test itself may hold a file under the root as it unwinds.
            if pid == me {
                return None;
            }
            // A Bun already dying from its `Child`'s kill-on-drop has dropped
            // its memory, so its command line reads empty, but its threads
            // keep its files (the kernel ownership lock among them) a moment
            // longer. Those files still name the root, so match on them too
            // and wait for the exact lock owner (#673).
            let command = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
            let names_needle = names(&command);
            if !names_needle && !holds_file_under(&entry.path(), &names) {
                return None;
            }
            let pid = Pid::from_raw(pid);
            Some(Matched {
                pid,
                group: nix::unistd::getpgid(Some(pid)).ok(),
                names_needle,
                descends_from_test: descends_from(pid, Pid::from_raw(me)),
            })
        })
        .collect()
}

/// SIGKILL what the test owns among `matched`. Returns the processes it
/// signalled, for the caller to wait on.
pub fn kill_owned(matched: &[Matched]) -> Vec<Pid> {
    use nix::sys::signal::{Signal, kill, killpg};
    let test_group = nix::unistd::getpgrp();
    let mut signalled = Vec::new();
    for process in matched {
        match decide(process, test_group) {
            Teardown::Group(group) => {
                let _ = killpg(group, Signal::SIGKILL);
                signalled.push(process.pid);
            }
            Teardown::Process(pid) => {
                let _ = kill(pid, Signal::SIGKILL);
                signalled.push(pid);
            }
            Teardown::Spare => {
                eprintln!(
                    "test cleanup: sparing process {} outside this test that holds a file under its root",
                    process.pid
                );
            }
        }
    }
    signalled
}

/// Every process (other than this one) whose command line contains one of
/// `needles`. macOS has no `/proc`, so this reads `ps`, which shows command
/// lines but not open files.
#[cfg(not(target_os = "linux"))]
pub fn matching(needles: &[Vec<u8>]) -> Vec<Matched> {
    let me = std::process::id() as i32;
    let table = process_table();
    table
        .iter()
        .filter(|row| row.pid != me)
        .filter(|row| {
            needles.iter().any(|needle| {
                row.command
                    .windows(needle.len())
                    .any(|part| part == needle.as_slice())
            })
        })
        .map(|row| Matched {
            pid: Pid::from_raw(row.pid),
            group: Some(Pid::from_raw(row.group)),
            names_needle: true,
            descends_from_test: descends_in(&table, row.pid, me),
        })
        .collect()
}

/// One process on the host.
#[derive(Debug, Clone)]
struct Row {
    pid: i32,
    parent: i32,
    group: i32,
    command: Vec<u8>,
}

/// Every process on the host, as `ps` lists it. An unreadable listing is
/// empty: teardown then signals nothing, which is the safe failure.
fn process_table() -> Vec<Row> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,ppid=,pgid=,command="])
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let parent = fields.next()?.parse().ok()?;
            let group = fields.next()?.parse().ok()?;
            let command = fields.collect::<Vec<_>>().join(" ").into_bytes();
            Some(Row {
                pid,
                parent,
                group,
                command,
            })
        })
        .collect()
}

/// Whether `ancestor` appears in the parent chain of `pid` in `table`.
fn descends_in(table: &[Row], pid: i32, ancestor: i32) -> bool {
    let parent_of = |pid: i32| {
        table
            .iter()
            .find(|row| row.pid == pid)
            .map(|row| row.parent)
    };
    let mut current = pid;
    for _ in 0..256 {
        let Some(parent) = parent_of(current) else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        if parent <= 1 {
            return false;
        }
        current = parent;
    }
    false
}

/// Stop every process whose command line names a path under `root`: a
/// Bun that runs from it and the detached process owners it launched there,
/// which name their directory under Bun's data directory (#3017).
///
/// An owner outlives Bun on purpose, so a Bun killed before its shutdown
/// leaves its owners, and their workloads, running for good. Each process
/// gets SIGTERM first: an owner's SIGTERM is its cancellation, which kills
/// its workload's process group and retires. Whatever is still there after
/// `patience` gets SIGKILL (as [`kill_owned`] decides), and so does each
/// owner's workload group, noted beforehand: it leads a group of its own,
/// which a SIGKILL of the owner doesn't reach. Returns the processes that
/// needed SIGKILL, so a caller can say what didn't stop when asked.
pub fn stop_named(root: &Path, patience: Duration) -> Vec<Pid> {
    use nix::sys::signal::{Signal, kill, killpg};
    let named: Vec<Matched> = matching(&root_needles(root))
        .into_iter()
        .filter(|process| process.names_needle && process.pid.as_raw() > 1)
        .collect();
    if named.is_empty() {
        return Vec::new();
    }
    let workloads = group_leading_children(&named);
    for process in &named {
        let _ = kill(process.pid, Signal::SIGTERM);
    }
    let deadline = Instant::now() + patience;
    while named.iter().any(|process| running(process.pid)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let stubborn: Vec<Matched> = named
        .into_iter()
        .filter(|process| running(process.pid))
        .collect();
    let killed = kill_owned(&stubborn);
    for group in workloads {
        // Only a group whose leader still runs: the owner's SIGTERM
        // normally took it already.
        if running(group) {
            let _ = killpg(group, Signal::SIGKILL);
        }
    }
    killed
}

/// How long a test's leftover owners get to stop their workloads after
/// SIGTERM before they're killed.
const PATIENCE: Duration = Duration::from_secs(10);

/// A temporary directory for a test that starts process owners under it.
/// Dropping it, as the test ends or unwinds from a failure, stops every
/// process that names it before removing it (#3017). An owner outlives the
/// runtime that launched it on purpose, so a test that fails before it
/// stops its workloads would otherwise leave them running for good.
pub struct OwnedTempDir {
    directory: tempfile::TempDir,
}

impl OwnedTempDir {
    /// The directory's path.
    pub fn path(&self) -> &Path {
        self.directory.path()
    }
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        let killed = stop_named(self.directory.path(), PATIENCE);
        if !killed.is_empty() {
            eprintln!("test cleanup: SIGKILLed {killed:?}, which ignored SIGTERM");
        }
    }
}

/// [`OwnedTempDir`] in the system's temporary directory.
pub fn tempdir() -> OwnedTempDir {
    OwnedTempDir {
        directory: tempfile::tempdir().unwrap(),
    }
}

/// [`OwnedTempDir`] under `parent`.
pub fn tempdir_in(parent: impl AsRef<Path>) -> OwnedTempDir {
    OwnedTempDir {
        directory: tempfile::tempdir_in(parent).unwrap(),
    }
}

/// `root` as it appears on a command line, as given and with its links
/// resolved (macOS's `/tmp` and `/var` are links into `/private`). Each is
/// followed by `/` (a path under it) or by what ends an argument (a NUL in
/// Linux's `cmdline`, a space in `ps`), so a sibling sharing its prefix
/// doesn't match.
fn root_needles(root: &Path) -> Vec<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let mut needles = Vec::new();
    for path in [Some(root.to_path_buf()), std::fs::canonicalize(root).ok()]
        .into_iter()
        .flatten()
    {
        for end in *b"/\0 " {
            let mut needle = path.as_os_str().as_bytes().to_vec();
            needle.push(end);
            if !needles.contains(&needle) {
                needles.push(needle);
            }
        }
    }
    needles
}

/// The children of `parents` that lead a process group of their own: an
/// owner's workload and its exec helpers.
fn group_leading_children(parents: &[Matched]) -> Vec<Pid> {
    process_table()
        .into_iter()
        .filter(|row| row.group == row.pid && row.pid > 1)
        .filter(|row| {
            parents
                .iter()
                .any(|parent| parent.pid.as_raw() == row.parent)
        })
        .map(|row| Pid::from_raw(row.pid))
        .collect()
}

/// Whether `pid` still runs: present and not a zombie waiting for its
/// parent to reap it.
fn running(pid: Pid) -> bool {
    if nix::sys::signal::kill(pid, None).is_err() {
        return false;
    }
    let Ok(output) = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return true;
    };
    let state = String::from_utf8_lossy(&output.stdout);
    !state.trim().is_empty() && !state.trim_start().starts_with('Z')
}

/// Does any thread of the process at `/proc/<pid>` hold an open file whose
/// path matches? Threads share one file table, but once the main thread has
/// exited only the others still show it.
#[cfg(target_os = "linux")]
fn holds_file_under(process: &Path, matches: &dyn Fn(&[u8]) -> bool) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::fs::read_dir(process.join("task"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|thread| {
            std::fs::read_dir(thread.path().join("fd"))
                .into_iter()
                .flatten()
        })
        .flatten()
        .filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .any(|target| matches(target.as_os_str().as_bytes()))
}

/// Whether `ancestor` appears in the parent chain of `pid`.
#[cfg(target_os = "linux")]
fn descends_from(pid: Pid, ancestor: Pid) -> bool {
    let mut current = pid.as_raw();
    // A chain longer than this is a loop read from a racing /proc.
    for _ in 0..256 {
        let Some(parent) = parent_of(current) else {
            return false;
        };
        if parent == ancestor.as_raw() {
            return true;
        }
        if parent <= 1 {
            return false;
        }
        current = parent;
    }
    false
}

/// The parent PID from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn parent_of(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may itself hold ") ", so split after the last one.
    let (_, rest) = stat.rsplit_once(") ")?;
    rest.split_whitespace().nth(1)?.parse().ok()
}
