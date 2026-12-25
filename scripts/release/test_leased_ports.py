"""leased_ports: ports below the ephemeral ranges, under the Rust fixtures'
file lease (#3030)."""
import fcntl
import os
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path

import leased_ports

HERE = Path(__file__).resolve().parent


class LeasedPorts(unittest.TestCase):
    def test_the_lease_directory_ignores_the_runs_temporary_directory(self):
        # Every run keeps its leases in one place, whatever its $TMPDIR, or
        # two runs side by side hand out the same ports (#3141).
        with mock.patch.dict(os.environ, TMPDIR="/elsewhere", RELIABURGER_SHARED_TMPDIR="/shared"):
            self.assertEqual(leased_ports.lease_directory(),
                             f"/tmp/reliaburger-test-ports-{os.geteuid()}")

    def test_the_parent_matches_the_rust_fixtures(self):
        source = (HERE.parent.parent / "src" / "testkit" / "ports.rs").read_text()
        self.assertIn(f'const LEASE_PARENT: &str = "{leased_ports.LEASE_PARENT}";', source)

    def test_a_leased_port_is_below_every_ephemeral_range(self):
        port = leased_ports.lease_port()
        self.assertIn(port, leased_ports.TEST_PORTS)
        self.assertLess(port, 32768)

    def test_the_lease_is_the_rust_fixtures_file_lock(self):
        port = leased_ports.lease_port()
        path = Path(leased_ports.lease_directory()) / str(port)
        descriptor = os.open(path, os.O_RDWR)
        self.addCleanup(os.close, descriptor)
        with self.assertRaises(BlockingIOError):
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_another_process_cannot_lease_a_held_port(self):
        port = leased_ports.lease_port()
        script = f"import leased_ports; print(leased_ports.try_lease({port}))"
        # Under a $TMPDIR of its own, as another run's process is (#3141).
        with tempfile.TemporaryDirectory() as other:
            result = subprocess.run([sys.executable, "-c", script], cwd=HERE, capture_output=True, text=True,
                                    check=True, env=dict(os.environ, PYTHONPATH=str(HERE), TMPDIR=other))
        self.assertEqual(result.stdout.strip(), "False")

    def test_the_range_matches_the_rust_fixtures(self):
        source = (HERE.parent.parent / "src" / "testkit" / "ports.rs").read_text()
        rust = f"pub const TEST_PORTS: Range<u16> = {leased_ports.TEST_PORTS.start}..{leased_ports.TEST_PORTS.stop};"
        self.assertIn(rust, source)


if __name__ == "__main__":
    unittest.main()
