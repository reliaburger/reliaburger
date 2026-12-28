//! The guardian: empties a leased workload's cgroup if its owner dies
//! (#3269).
//!
//! The workload owner enforces a writer lease (#2114), so if the owner
//! itself dies (the OOM killer, say) while Bun is gone, nothing stops the
//! workload before the lease runs out. For a host process, a parent-death
//! signal kills the owner's own child. For a container it doesn't help:
//! the owner's child is `runc run`, and the container's init outlives it.
//!
//! So before it starts a leased workload, the owner forks a guardian. The
//! two share a pipe whose only writer is the owner. When the owner dies,
//! however it dies, the kernel closes its end and the guardian's `read`
//! returns end of file; the guardian then writes `1` to the workload's
//! `cgroup.kill`, which SIGKILLs every process in the cgroup and below it,
//! and exits. No process the container started can escape a cgroup, and no
//! signal the owner gets can skip the end of file.
//!
//! What keeps the guardian itself alive:
//!
//! - **Its own cgroup.** A detached owner stays in Bun's systemd unit's
//!   cgroup (`KillMode=process` keeps it alive when the unit stops), so
//!   anything that kills that cgroup as a unit (`systemctl kill`,
//!   `memory.oom.group`, an operator's `cgroup.kill`) would take the owner
//!   and a guardian beside it together. The owner moves the guardian into
//!   the root cgroup before any user code runs, which no such kill reaches,
//!   and refuses to start the workload if it can't.
//! - **Its own session**, so a signal to the owner's process group misses
//!   it, and an OOM score that makes it the OOM killer's last choice.
//! - **Its owner watches it.** The owner is its parent and a subreaper. If
//!   the guardian dies while the workload runs, the owner forks a new one
//!   at once, and stops the workload if it can't.
//!
//! When the workload goes the ordinary way, the owner's retirement kills
//! every child it has, the guardian included, before it publishes the
//! workload as retired. The container's cgroup path names the instance,
//! not its generation (`grill::cgroup::instance_cgroup_path`), so a
//! guardian left over from a dead owner would kill a successor that reused
//! the path. It can't in practice: a guardian fires within milliseconds of
//! its owner's death, and Bun starts a successor only after it has found
//! that owner gone and retired its generation, seconds later. Only a
//! guardian frozen across that whole window (SIGSTOP from root, say) could.

use std::io;
use std::path::Path;

/// Where a process writes a PID to move it into the root cgroup, which no
/// unit's kill reaches.
#[cfg(target_os = "linux")]
const ROOT_CGROUP_PROCS: &str = "/sys/fs/cgroup/cgroup.procs";

/// A running guardian: its PID, and the owner's end of their pipe. The end
/// is dropped only when the owner exits or forks a replacement.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct Guardian {
    pid: nix::unistd::Pid,
    _owner_end: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
impl Guardian {
    /// Whether the guardian has gone. It reaps it if so: only the owner,
    /// its parent, waits for it, and the owner's other reaping may already
    /// have taken it, which counts as gone too.
    pub(super) fn gone(&self) -> bool {
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
        !matches!(
            waitpid(self.pid, Some(WaitPidFlag::WNOHANG)),
            Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::EINTR)
        )
    }
}

/// Fork a guardian for `cgroup` and move it into the root cgroup.
///
/// The child makes only raw system calls after the fork and leaves with
/// `_exit`, so the fork is safe even if the owner had other threads.
#[cfg(target_os = "linux")]
pub(super) fn spawn(cgroup: &Path) -> io::Result<Guardian> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    // Everything the child needs is made before the fork.
    let kill_file = CString::new(cgroup.join("cgroup.kill").as_os_str().as_bytes())
        .map_err(|_| io::Error::other("a cgroup path holds a NUL byte"))?;
    let oom_file = CString::new("/proc/self/oom_score_adj")
        .map_err(|_| io::Error::other("a constant path holds a NUL byte"))?;
    // The owner's end is close-on-exec, so `runc` and everything it starts
    // never hold it. A child forked without an exec would, though, and the
    // guardian would then wait on a pipe the owner's death doesn't close:
    // every fork after this point either execs or is a guardian, which
    // closes every descriptor but its own end first.
    let (guardian_end, owner_end) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
    // SAFETY: the child runs only `watch`, which makes raw system calls on
    // memory allocated before the fork and leaves with `_exit`.
    match unsafe { nix::unistd::fork() }? {
        nix::unistd::ForkResult::Child => watch(guardian_end.as_raw_fd(), &kill_file, &oom_file),
        nix::unistd::ForkResult::Parent { child } => {
            drop(guardian_end);
            let guardian = Guardian {
                pid: child,
                _owner_end: owner_end,
            };
            if let Err(error) = std::fs::write(ROOT_CGROUP_PROCS, child.as_raw().to_string()) {
                // A guardian in the owner's cgroup could die with it: no
                // fence is better said than a fence that isn't one.
                let _ = nix::sys::signal::kill(child, nix::sys::signal::Signal::SIGKILL);
                let _ = nix::sys::wait::waitpid(child, None);
                return Err(io::Error::other(format!(
                    "the writer lease's guardian can't leave its owner's cgroup ({error})"
                )));
            }
            Ok(guardian)
        }
    }
}

/// The guardian's whole life: wait for the owner's end of the pipe to
/// close, then kill the cgroup and leave.
#[cfg(target_os = "linux")]
fn watch(pipe: std::os::fd::RawFd, kill_file: &std::ffi::CStr, oom_file: &std::ffi::CStr) -> ! {
    use nix::libc;
    const PIPE: i32 = 3;
    // SAFETY: plain system calls on descriptors and C strings this process
    // owns; nothing here allocates or takes a lock.
    unsafe {
        // Its own session, so a signal to the owner's process group
        // doesn't take the guardian with it.
        libc::setsid();
        // The OOM killer takes the guardian last (root only; it stays tiny
        // anyway).
        let oom = libc::open(oom_file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if oom >= 0 {
            libc::write(oom, b"-1000".as_ptr().cast(), 5);
            libc::close(oom);
        }
        // Hold nothing of the owner's but stdin, stdout and stderr (0 to
        // 2, harmless): its lock, its socket and its pipe's other end must
        // go when the owner does. The pipe moves to 3 and everything above
        // it closes.
        if pipe != PIPE && libc::dup2(pipe, PIPE) != PIPE {
            libc::_exit(1);
        }
        if libc::syscall(libc::SYS_close_range, PIPE as u32 + 1, u32::MAX, 0) != 0 {
            // Linux before 5.9 has no close_range; the fence needs 5.14.
            libc::_exit(1);
        }
        let mut byte = 0u8;
        loop {
            let read = libc::read(PIPE, (&mut byte as *mut u8).cast(), 1);
            if read == 0 {
                break;
            }
            if read < 0 && *libc::__errno_location() == libc::EINTR {
                continue;
            }
            if read < 0 {
                break;
            }
        }
        let kill = libc::open(kill_file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if kill >= 0 {
            libc::write(kill, b"1".as_ptr().cast(), 1);
            libc::close(kill);
        }
        libc::_exit(0)
    }
}

/// No cgroups off Linux: the lease there rests on the owner alone.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub(super) struct Guardian;

#[cfg(not(target_os = "linux"))]
impl Guardian {
    pub(super) fn gone(&self) -> bool {
        false
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn spawn(_cgroup: &Path) -> io::Result<Guardian> {
    Ok(Guardian)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// The guardian kills nothing while its owner lives, and empties the
    /// cgroup the moment the owner's end closes. It runs here against a
    /// directory standing in for the cgroup: the write lands in a plain
    /// file, which is what the test reads. Root only, for the move into
    /// the root cgroup.
    #[test]
    fn the_guardian_waits_for_its_owner_then_kills_the_cgroup() {
        if !nix::unistd::geteuid().is_root() {
            return;
        }
        let cgroup = tempfile::tempdir().unwrap();
        let kill = cgroup.path().join("cgroup.kill");
        std::fs::write(&kill, "").unwrap();
        // A child process plays the owner, so its exit is a real one.
        // SAFETY: the forked child only spawns a guardian, sleeps and
        // leaves with `_exit`; it has only this thread.
        match unsafe { nix::unistd::fork() }.unwrap() {
            nix::unistd::ForkResult::Child => {
                let guardian = super::spawn(cgroup.path());
                std::thread::sleep(std::time::Duration::from_millis(300));
                drop(guardian);
                // SAFETY: leaving the forked child without running the
                // test harness's destructors.
                unsafe { nix::libc::_exit(0) }
            }
            nix::unistd::ForkResult::Parent { child } => {
                std::thread::sleep(std::time::Duration::from_millis(150));
                assert_eq!(std::fs::read_to_string(&kill).unwrap(), "");
                nix::sys::wait::waitpid(child, None).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while std::fs::read_to_string(&kill).unwrap() != "1" {
                    assert!(std::time::Instant::now() < deadline, "never killed");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    /// The guardian leaves its owner's cgroup for the root one, and the
    /// owner sees it go.
    #[test]
    fn a_guardian_lives_in_the_root_cgroup_and_is_seen_gone() {
        if !nix::unistd::geteuid().is_root() {
            return;
        }
        let cgroup = tempfile::tempdir().unwrap();
        let guardian = super::spawn(cgroup.path()).unwrap();
        assert!(!guardian.gone());
        let procs = std::fs::read_to_string(format!("/proc/{}/cgroup", guardian.pid)).unwrap();
        assert_eq!(procs.trim(), "0::/", "the guardian left its owner's cgroup");
        nix::sys::signal::kill(guardian.pid, nix::sys::signal::Signal::SIGKILL).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !guardian.gone() {
            assert!(std::time::Instant::now() < deadline, "never seen gone");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
