//! Leased loopback ports for tests (#2261, #3030).
//!
//! A port from `bind(0)` is free only until the test drops the listener. Hand
//! it to anything that binds it later, a child process or a server started a
//! moment afterwards, and the port can be someone else's by then. On macOS
//! it's worse than "Address already in use": a wildcard bind, `0.0.0.0:P`
//! with `SO_REUSEADDR` as tokio sets it, succeeds beside another process's
//! `127.0.0.1:P` listener, and the kernel then sends every loopback
//! connection to the more specific one. The test talks to a stranger.
//!
//! Ports here come from [`TEST_PORTS`], below every ephemeral range, so the
//! kernel never hands them to `bind(0)` or `connect()`. A file lease per port,
//! `$TMPDIR/reliaburger-test-ports-$EUID/<port>` (`$RELIABURGER_SHARED_TMPDIR`
//! when a run's `$TMPDIR` is its own), keeps two tests (in any
//! process, Rust or the Python scripts' helper) from taking the same one.
//!
//! The functions return errors instead of panicking because this module
//! ships in `relish` with the rest of the test kit; the integration tests'
//! `tests/support/bun_process.rs` wraps them in the panicking helpers tests
//! want.

use std::io;
use std::net::{TcpListener, UdpSocket};
use std::ops::Range;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

use crate::file_lock::{FileLock, FileLockError};

/// Where test ports come from: below every ephemeral range the runners use
/// (Linux 32768–60999, macOS 49152–65535) and clear of the fixed ports the
/// in-process cluster suites hard-code (15000–26999, 30000 and up).
///
/// Ports the OS hands out with `bind(0)` are the wrong source. macOS assigns
/// ephemeral ports sequentially to `bind(0)` and `connect()` alike, so the
/// released port, and the next few after it, are exactly what the next
/// outgoing connections anywhere on the host receive. On a busy runner one of
/// them usually has before Bun binds, and Bun exits with "Address already in
/// use" however often the harness retries.
///
/// A port in this range is safe only while its lease is held, and only from
/// processes that take leases: every fixture's port comes from here, and no
/// test Bun hands a workload a port from here.
pub const TEST_PORTS: Range<u16> = 27000..30000;

/// Where every test node's workload host ports come from: a test Bun's
/// `[network] port_range` and the in-process wired nodes' agents alike, so
/// the host ports they hand workloads never land on a port another test
/// holds a lease for (#2261). Bun's default, 10000–32767, covers all of
/// [`TEST_PORTS`]: a workload could take a leased port while its owner's Bun
/// was down between a kill and a restart, and the restart then failed with
/// "Address already in use". The wired nodes' agents took theirs from inside
/// [`TEST_PORTS`] too, and their allocator's free-port probe binds each
/// candidate, so it could hold another test's leased port as that test's
/// node bound it (#3079). This range lies below the fixed ports the
/// in-process suites use (15000–26999) and below every ephemeral range.
pub const TEST_WORKLOAD_PORTS: Range<u16> = 10000..15000;

/// How many random blocks [`reserve_port_block_lease`] tries before it gives
/// up.
const ATTEMPTS: usize = 1_000;

/// Leases taken by [`reserve_port_block`], held until this test process
/// exits (#2261). nextest runs every test in a process of its own, so that's
/// the test's lifetime: long enough for whatever binds the ports to start,
/// restart and stop. Dropping the lease as the helper returned let a leasing
/// fixture in another test take the same port before this test's server
/// bound it, and whichever bound second failed.
///
/// A `std` mutex, not tokio's: callers are synchronous, and nothing holds it
/// across an `.await`.
static HELD_FOR_THE_PROCESS: std::sync::Mutex<Vec<PortBlockReservation>> =
    std::sync::Mutex::new(Vec::new());

/// A block of consecutive ports, leased until dropped.
#[derive(Debug)]
pub struct PortBlockReservation {
    /// The block's first port.
    pub base: u16,
    _leases: Vec<FileLock>,
}

impl PortBlockReservation {
    /// Claim the block of `count` ports at `base` inside [`TEST_PORTS`], if
    /// no other test holds a lease on any of them and each is free for TCP
    /// and UDP on loopback. `Ok(None)` means "taken, try another block".
    ///
    /// The check binds and closes every port, and on macOS a child this
    /// process spawns meanwhile can inherit one of those sockets and hold
    /// the port until it exits (#2597). A fixture that binds the block at
    /// once should treat `AddrInUse` as "lease another block", as
    /// `cluster_failover` does with `cluster::is_port_taken`.
    pub fn try_reserve(base: u16, count: u16) -> io::Result<Option<Self>> {
        let Some(end) = base.checked_add(count) else {
            return Ok(None);
        };
        if count == 0 || base < TEST_PORTS.start || end > TEST_PORTS.end {
            return Ok(None);
        }
        Self::try_lease(base, count)
    }

    /// [`try_reserve`](Self::try_reserve) for a block anywhere, for the
    /// harnesses whose fleets need more ports than [`TEST_PORTS`] has (the
    /// hollow nodes). The caller keeps the block out of [`TEST_PORTS`] and
    /// out of the ephemeral ranges.
    pub fn try_lease(base: u16, count: u16) -> io::Result<Option<Self>> {
        let Some(end) = base.checked_add(count) else {
            return Ok(None);
        };
        if count == 0 {
            return Ok(None);
        }
        let directory = lease_directory();
        match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let mut leases = Vec::with_capacity(usize::from(count));
        for port in base..end {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(directory.join(port.to_string()))?;
            match FileLock::try_lock(file) {
                Ok(lease) => leases.push(lease),
                Err(FileLockError::Busy) => return Ok(None),
                Err(FileLockError::Io(error)) => return Err(error),
            }
        }
        // Held together, so the check sees the whole block free at once.
        let held: Option<Vec<_>> = (base..end)
            .map(|port| {
                let tcp = TcpListener::bind(("127.0.0.1", port)).ok()?;
                let udp = UdpSocket::bind(("127.0.0.1", port)).ok()?;
                Some((tcp, udp))
            })
            .collect();
        if held.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            base,
            _leases: leases,
        }))
    }
}

/// The lease files' directory, one per user so two users on a host can't
/// lock each other out.
fn lease_directory() -> PathBuf {
    lease_directory_in(
        std::env::var_os("RELIABURGER_SHARED_TMPDIR"),
        std::env::temp_dir(),
    )
}

/// The lease directory under `shared`, the temporary directory every run
/// shares, or `temp` without one. `make test` gives each run a private
/// `$TMPDIR` (`scripts/ci/tmp_leaks.py`, #3039) and names the caller's in
/// `RELIABURGER_SHARED_TMPDIR`: leases under the private one would let two
/// runs take the same port.
fn lease_directory_in(shared: Option<std::ffi::OsString>, temp: PathBuf) -> PathBuf {
    shared
        .filter(|directory| !directory.is_empty())
        .map(PathBuf::from)
        .unwrap_or(temp)
        .join(format!("reliaburger-test-ports-{}", nix::unistd::geteuid()))
}

/// Lease a random free block of `count` ports from [`TEST_PORTS`] until the
/// returned guard is dropped, including while whatever binds them is down.
pub fn reserve_port_block_lease(count: u16) -> io::Result<PortBlockReservation> {
    use rand::RngExt;
    if count == 0 || count >= TEST_PORTS.end - TEST_PORTS.start {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot lease {count} ports from {TEST_PORTS:?}"),
        ));
    }
    let mut random = rand::rng();
    for _ in 0..ATTEMPTS {
        let base = random.random_range(TEST_PORTS.start..TEST_PORTS.end - count);
        if let Some(reservation) = PortBlockReservation::try_reserve(base, count)? {
            return Ok(reservation);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        format!("no free block of {count} test ports in {TEST_PORTS:?}"),
    ))
}

/// Lease a free block of `count` ports from [`TEST_PORTS`] and keep the
/// lease until this test process exits. Returns the block's first port.
pub fn reserve_port_block(count: u16) -> io::Result<u16> {
    let reservation = reserve_port_block_lease(count)?;
    let base = reservation.base;
    HELD_FOR_THE_PROCESS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(reservation);
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_live_in_the_shared_temporary_directory_when_there_is_one() {
        let user = format!("reliaburger-test-ports-{}", nix::unistd::geteuid());
        assert_eq!(
            lease_directory_in(Some("/shared".into()), "/private".into()),
            PathBuf::from("/shared").join(&user)
        );
        assert_eq!(
            lease_directory_in(None, "/private".into()),
            PathBuf::from("/private").join(&user)
        );
        assert_eq!(
            lease_directory_in(Some("".into()), "/private".into()),
            PathBuf::from("/private").join(&user)
        );
    }

    #[test]
    fn a_leased_port_is_in_the_test_range() {
        let port = reserve_port_block(3).unwrap();
        assert!(TEST_PORTS.contains(&port) && TEST_PORTS.contains(&(port + 2)));
    }

    #[test]
    fn a_held_lease_keeps_its_block_from_anyone_else() {
        let held = reserve_port_block_lease(2).unwrap();
        assert!(
            PortBlockReservation::try_reserve(held.base, 2)
                .unwrap()
                .is_none()
        );
        assert!(
            PortBlockReservation::try_reserve(held.base + 1, 1)
                .unwrap()
                .is_none()
        );
        let base = held.base;
        drop(held);
        // Free again once dropped, unless a parallel test took it meanwhile.
        let again = PortBlockReservation::try_reserve(base, 2).unwrap();
        assert!(again.is_none_or(|block| block.base == base));
    }

    #[test]
    fn a_block_outside_the_test_range_is_refused() {
        assert!(
            PortBlockReservation::try_reserve(TEST_PORTS.end - 1, 2)
                .unwrap()
                .is_none()
        );
        assert!(
            PortBlockReservation::try_reserve(TEST_PORTS.start - 1, 1)
                .unwrap()
                .is_none()
        );
        assert!(reserve_port_block_lease(0).is_err());
    }
}
