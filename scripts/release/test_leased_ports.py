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
    def setUp(self):
        # A private lease directory, so these tests neither see nor block
        # another test's leases.
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        patch = mock.patch.dict(os.environ, TMPDIR=self.directory.name)
        patch.start()
        self.addCleanup(patch.stop)
        # Under make's leak guard the shared directory is set; these tests
        # lease in their own.
        os.environ.pop("RELIABURGER_SHARED_TMPDIR", None)

    def test_the_shared_temporary_directory_wins_over_a_private_tmpdir(self):
        os.environ["RELIABURGER_SHARED_TMPDIR"] = "/shared"
        self.assertEqual(leased_ports.lease_directory(),
                         f"/shared/reliaburger-test-ports-{os.geteuid()}")

    def test_a_leased_port_is_below_every_ephemeral_range(self):
        port = leased_ports.lease_port()
        self.assertIn(port, leased_ports.TEST_PORTS)
        self.assertLess(port, 32768)

    def test_the_lease_is_the_rust_fixtures_file_lock(self):
        port = leased_ports.lease_port()
        path = Path(self.directory.name) / f"reliaburger-test-ports-{os.geteuid()}" / str(port)
        descriptor = os.open(path, os.O_RDWR)
        self.addCleanup(os.close, descriptor)
        with self.assertRaises(BlockingIOError):
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_another_process_cannot_lease_a_held_port(self):
        port = leased_ports.lease_port()
        script = f"import leased_ports; print(leased_ports.try_lease({port}))"
        result = subprocess.run([sys.executable, "-c", script], cwd=HERE, capture_output=True, text=True,
                                check=True, env=dict(os.environ, PYTHONPATH=str(HERE)))
        self.assertEqual(result.stdout.strip(), "False")

    def test_the_range_matches_the_rust_fixtures(self):
        source = (HERE.parent.parent / "src" / "testkit" / "ports.rs").read_text()
        rust = f"pub const TEST_PORTS: Range<u16> = {leased_ports.TEST_PORTS.start}..{leased_ports.TEST_PORTS.stop};"
        self.assertIn(rust, source)


if __name__ == "__main__":
    unittest.main()
