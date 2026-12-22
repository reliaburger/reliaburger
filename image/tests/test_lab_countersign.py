"""Tests for image/lab/countersign-bun.sh (#3101).

The lab's claim (run-lab.sh) puts the public half of the lab's operator key
into every node's `[upgrades] external_signing_key`. countersign-bun.sh adds
that key's signature to a release-signed bun's envelope, so the lab can run
`relish upgrade start --binary`. These run it against a fake relish in the
lab folder that logs what it was asked.

    python3 -m unittest discover -s image/tests -p 'test_lab_countersign.py'
"""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "lab" / "countersign-bun.sh"

RELISH = """#!/usr/bin/env bash
printf '%s\\n' "$*" >> "$FAKE_LOG"
if [ "$1 $2" = "dev countersign-binary" ]; then
    while [ $# -gt 0 ]; do [ "$1" = --out ] && echo countersigned > "$2"; shift; done
fi
exit "${FAKE_RC:-0}"
"""


class Countersign(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.lab = root / "lab"
        self.lab.mkdir()
        relish = self.lab / "relish"
        relish.write_text(RELISH)
        relish.chmod(relish.stat().st_mode | stat.S_IXUSR)
        self.log = root / "calls.log"
        self.log.write_text("")
        self.bun = root / "bun-linux-x86_64"
        self.bun.write_text("bun")
        (root / "bun-linux-x86_64.sig").write_text("release envelope")

    def tearDown(self):
        self.tmp.cleanup()

    def operator_key(self):
        keys = self.lab / "operator-key"
        keys.mkdir()
        (keys / "release.key").write_text("private")
        (keys / "release.pub").write_text("ed25519:lab-operator\n")

    def run_script(self, *args, **env):
        environment = {"PATH": os.environ["PATH"], "FAKE_LOG": str(self.log), **env}
        return subprocess.run(["bash", str(SCRIPT), *args], capture_output=True, text=True,
                              env=environment, timeout=30)

    def calls(self):
        return self.log.read_text().splitlines()

    def test_it_countersigns_with_the_operator_key_beside_the_release_envelope(self):
        self.operator_key()
        done = self.run_script(str(self.lab), str(self.bun))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.calls(), [
            f"dev countersign-binary --external-key {self.lab}/operator-key/release.key "
            f"--sig {self.bun}.sig --out {self.bun}.lab.sig {self.bun}"])
        # The release envelope is left as it came.
        self.assertEqual(Path(f"{self.bun}.sig").read_text(), "release envelope")
        self.assertIn(f"relish upgrade start --binary {self.bun} --sig {self.bun}.lab.sig",
                      done.stdout)

    def test_it_takes_the_release_envelope_from_elsewhere(self):
        self.operator_key()
        other = Path(self.tmp.name) / "SIGS" / "bun.sig"
        other.parent.mkdir()
        other.write_text("release envelope")
        done = self.run_script(str(self.lab), str(self.bun), str(other))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn(f"--sig {other} --out {self.bun}.lab.sig", self.calls()[0])

    def test_without_the_claims_operator_key_it_says_to_claim_first(self):
        done = self.run_script(str(self.lab), str(self.bun))
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("run-lab.sh", done.stderr)
        self.assertIn("claim", done.stderr)
        self.assertEqual(self.calls(), [])

    def test_a_missing_binary_or_envelope_is_refused_before_signing(self):
        self.operator_key()
        done = self.run_script(str(self.lab), str(self.bun) + "-nothing")
        self.assertNotEqual(done.returncode, 0)
        Path(f"{self.bun}.sig").unlink()
        again = self.run_script(str(self.lab), str(self.bun))
        self.assertNotEqual(again.returncode, 0)
        self.assertIn(".sig", again.stderr)
        self.assertEqual(self.calls(), [])

    def test_a_failed_countersignature_fails_the_script(self):
        self.operator_key()
        done = self.run_script(str(self.lab), str(self.bun), FAKE_RC="1")
        self.assertNotEqual(done.returncode, 0)
        self.assertNotIn("relish upgrade start", done.stdout)

    def test_without_arguments_it_prints_its_usage(self):
        done = self.run_script()
        self.assertEqual(done.returncode, 2)
        self.assertIn("usage", done.stderr)


if __name__ == "__main__":
    unittest.main()
