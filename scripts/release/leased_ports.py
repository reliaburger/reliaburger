"""Leased loopback ports for the scripts' tests and smoke checks (#3030).

A port from bind(0) is free only until the probe socket closes. Hand it to a
process that binds it later and it can be someone else's by then; on macOS a
wildcard bind with SO_REUSEADDR even succeeds beside another process's
127.0.0.1 listener on the same port, which then takes every loopback
connection, so the test talks to a stranger.

These ports come from the range the Rust fixtures lease from
(reliaburger::testkit::ports::TEST_PORTS), below every ephemeral range, and
take the same lease: an flock on $TMPDIR/reliaburger-test-ports-$EUID/<port>
($RELIABURGER_SHARED_TMPDIR when a run's $TMPDIR is its own).
So a Python test and a Rust test running side by side never get the same
port. A lease is held until this process exits.
"""
import fcntl
import os
import random
import socket

# Keep in step with TEST_PORTS in src/testkit/ports.rs.
TEST_PORTS = range(27000, 30000)
ATTEMPTS = 1000

# The lease descriptors, held for the life of the process.
_held = []


def lease_directory():
    """Where the leases live, as src/testkit/ports.rs puts them: in
    $RELIABURGER_SHARED_TMPDIR, which scripts/ci/tmp_leaks.py sets to the
    temporary directory every run shares when it gives a run its own (#3039),
    else where Rust's std::env::temp_dir() looks: TMPDIR, then /tmp
    (tempfile.gettempdir() may not)."""
    base = os.environ.get("RELIABURGER_SHARED_TMPDIR") or os.environ.get("TMPDIR") or "/tmp"
    return os.path.join(base, f"reliaburger-test-ports-{os.geteuid()}")


def _free(port):
    """Is PORT free for TCP and UDP on loopback right now?"""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as tcp, \
                socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            tcp.bind(("127.0.0.1", port))
            udp.bind(("127.0.0.1", port))
    except OSError:
        return False
    return True


def try_lease(port):
    """Lease PORT if no one else holds it and it's free; True on success."""
    directory = lease_directory()
    os.makedirs(directory, mode=0o700, exist_ok=True)
    descriptor = os.open(os.path.join(directory, str(port)), os.O_RDWR | os.O_CREAT | os.O_CLOEXEC, 0o600)
    try:
        fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(descriptor)
        return False
    if not _free(port):
        fcntl.flock(descriptor, fcntl.LOCK_UN)
        os.close(descriptor)
        return False
    _held.append(descriptor)
    return True


def lease_port():
    """A free loopback port from TEST_PORTS, leased until this process exits."""
    for _ in range(ATTEMPTS):
        port = random.choice(TEST_PORTS)
        if try_lease(port):
            return port
    raise RuntimeError(f"no free test port in {TEST_PORTS.start}-{TEST_PORTS.stop - 1}")
