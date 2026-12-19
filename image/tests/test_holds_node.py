"""Tests for the netboot installer's holds-node, which tells whether a disk
holds a prepared Reliaburger node's data volume (#2885). The installer
won't wipe such a disk with reliaburger.wipe=1 alone. They run the real
script with a fake lsblk on PATH:

    python3 -m unittest discover -s image/tests
"""

import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LIBEXEC = ROOT / "image/mkosi.images/installer/mkosi.extra/usr/lib/reliaburger"
SCRIPT = LIBEXEC / "holds-node"
INSTALLER = LIBEXEC / "install"
PREPARE = ROOT / "src/appliance/prepare.rs"


class HoldsNode(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        bin_dir = Path(self.tmp.name) / "bin"
        bin_dir.mkdir()
        lsblk = bin_dir / "lsblk"
        lsblk.write_text(
            '#!/bin/sh\necho "$*" > "$LSBLK_ARGS"\nprintf %s "$LSBLK_OUT"\nexit "${LSBLK_EXIT:-0}"\n'
        )
        lsblk.chmod(0o755)
        self.path = f"{bin_dir}:{os.environ['PATH']}"
        self.args = Path(self.tmp.name) / "lsblk-args"

    def tearDown(self):
        self.tmp.cleanup()

    def run_script(self, labels, lsblk_exit=0):
        env = dict(
            os.environ,
            PATH=self.path,
            LSBLK_OUT="".join(f"{label}\n" for label in labels),
            LSBLK_ARGS=str(self.args),
            LSBLK_EXIT=str(lsblk_exit),
        )
        return subprocess.run(
            ["bash", str(SCRIPT), "/dev/mmcblk0"],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_a_disk_whose_data_volume_has_the_node_label_holds_a_node(self):
        done = self.run_script(["", "ESP", "", "", "reliaburger-node"])
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        args = self.args.read_text()
        self.assertIn("LABEL", args)
        self.assertIn("/dev/mmcblk0", args)

    def test_an_installed_node_that_was_never_claimed_holds_nothing(self):
        done = self.run_script(["", "ESP", "", "", "reliaburger-data"])
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)

    def test_another_systems_disk_holds_no_node(self):
        done = self.run_script(["", "EFI", "ThinOS", "", ""])
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)

    def test_a_label_that_only_contains_the_node_label_is_not_it(self):
        done = self.run_script(["old-reliaburger-node", "reliaburger-node-2"])
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)

    def test_a_disk_it_cannot_read_counts_as_holding_a_node(self):
        # Not knowing mustn't let reliaburger.wipe=1 through.
        done = self.run_script([], lsblk_exit=32)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_the_label_is_the_one_prepare_writes(self):
        constant = re.search(
            r'pub const NODE_DATA_LABEL: &str = "([^"]+)";', PREPARE.read_text()
        )
        self.assertIsNotNone(constant)
        self.assertIn(f"-qx {constant.group(1)}", SCRIPT.read_text())

    def test_the_installer_checks_before_reliaburger_wipe_wipes(self):
        text = INSTALLER.read_text()
        branch = text.index('if [ "$(arg reliaburger.wipe)" = 1 ]; then')
        check = text.index("/usr/lib/reliaburger/holds-node", branch)
        wiping = text.index('say "wiping $disk"', branch)
        self.assertLess(check, wiping)
        self.assertTrue(os.access(SCRIPT, os.X_OK))


if __name__ == "__main__":
    unittest.main()
