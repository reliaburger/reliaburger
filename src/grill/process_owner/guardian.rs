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
//! While the owner lives, the guardian only waits. When the workload has
//! gone, the owner's retirement kills every child it has, the guardian
//! included, before it publishes the workload as retired, so a guardian
//! never outlives its generation to kill the next one's cgroup.

use std::io;
use std::path::Path;

/// The owner's end of the guardian's pipe. Dropped only when the owner
/// exits: the guardian acts on that end of file.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct Guardian {
    _owner_end: std::os::fd::OwnedFd,
}

/// Fork a guardian for `cgroup`. The owner must be single-threaded, which
/// it is: it runs before any runtime starts.
#[cfg(target_os = "linux")]
pub(super) fn spawn(cgroup: &Path) -> io::Result<Guardian> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    // Everything the child needs is made before the fork: after it, the
    // child only makes system calls.
    let kill_file = CString::new(cgroup.join("cgroup.kill").as_os_str().as_bytes())
        .map_err(|_| io::Error::other("a cgroup path holds a NUL byte"))?;
    let oom_file = CString::new("/proc/self/oom_score_adj")
        .map_err(|_| io::Error::other("a constant path holds a NUL byte"))?;
    let (guardian_end, owner_end) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
    // SAFETY: the owner is single-threaded, so the child can't inherit a
    // lock some other thread held at the fork. The child runs only
    // `watch`, which makes raw system calls and leaves with `_exit`.
    match unsafe { nix::unistd::fork() }? {
        nix::unistd::ForkResult::Child => {
            drop(owner_end);
            watch(guardian_end.as_raw_fd(), &kill_file, &oom_file)
        }
        nix::unistd::ForkResult::Parent { .. } => {
            drop(guardian_end);
            Ok(Guardian {
                _owner_end: owner_end,
            })
        }
    }
}

/// The guardian's whole life: wait for the owner's end of the pipe to
/// close, then kill the cgroup and leave.
#[cfg(target_os = "linux")]
fn watch(pipe: std::os::fd::RawFd, kill_file: &std::ffi::CStr, oom_file: &std::ffi::CStr) -> ! {
    use nix::libc;
    // SAFETY: plain system calls on descriptors and C strings this process
    // owns; nothing here allocates or takes a lock.
    unsafe {
        // Its own session, so a signal to the owner's process group
        // doesn't take the guardian with it.
        libc::setsid();
        // The OOM killer takes the guardian last (root only; a rootless
        // owner can't lower it, and the guardian stays tiny anyway).
        let oom = libc::open(oom_file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if oom >= 0 {
            libc::write(oom, b"-1000".as_ptr().cast(), 5);
            libc::close(oom);
        }
        // Hold nothing of the owner's: its lock, its socket and its log
        // must go when the owner does.
        let limit = libc::sysconf(libc::_SC_OPEN_MAX).clamp(64, 65_536) as i32;
        for fd in 3..limit {
            if fd != pipe {
                libc::close(fd);
            }
        }
        let mut byte = 0u8;
        loop {
            let read = libc::read(pipe, (&mut byte as *mut u8).cast(), 1);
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
pub(super) fn spawn(_cgroup: &Path) -> io::Result<Guardian> {
    Ok(Guardian)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// The guardian kills nothing while its owner lives, and empties the
    /// cgroup the moment the owner's end closes. It runs here against a
    /// directory standing in for the cgroup: the write lands in a plain
    /// file, which is what the test reads.
    #[test]
    fn the_guardian_waits_for_its_owner_then_kills_the_cgroup() {
        let cgroup = tempfile::tempdir().unwrap();
        let kill = cgroup.path().join("cgroup.kill");
        std::fs::write(&kill, "").unwrap();
        // A child process plays the owner, so its exit is a real one.
        // SAFETY: the test thread forks a child that only spawns a
        // guardian, sleeps and exits; nothing in it takes a lock other
        // threads could hold, since the child has only this thread.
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
}
