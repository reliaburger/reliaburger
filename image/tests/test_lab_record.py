"""Tests for the hardware lane's record and sampler (#2656):
image/lab/hardware/record.py, which turns a lab folder's results into the
qualification record, and image/lab/hardware/sample.sh, the soak's
per-minute resource sampler.

    python3 -m unittest discover -s image/tests -p 'test_lab_record.py'
"""

import contextlib
import importlib.util
import io
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

HARDWARE = Path(__file__).resolve().parents[1] / "lab/hardware"
spec = importlib.util.spec_from_file_location("record", HARDWARE / "record.py")
record = importlib.util.module_from_spec(spec)
spec.loader.exec_module(record)

STEPS = "stopsoak netboot console power pf record"


class Record(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.lab = Path(self.tmp.name) / "lab"
        self.results = self.lab / "results"
        self.results.mkdir(parents=True)
        self.out = Path(self.tmp.name) / "qualification"

    def tearDown(self):
        self.tmp.cleanup()

    def done(self, *steps):
        for step in steps:
            (self.results / f".done-{step}").touch()

    def verdicts(self, *lines):
        with open(self.results / "verdicts.tsv", "a") as f:
            for step, result, text in lines:
                f.write(f"2026-12-18T10:00:00Z\t{step}\t{result}\t{text}\n")

    def write(self, *extra):
        with contextlib.redirect_stdout(io.StringIO()):
            code = record.main([str(self.lab), str(self.out), "--lab", "wyse", "--steps", STEPS,
                                "--relish", "relish 0.4.1 (abc1234)", "--date", "2026-12-18", *extra])
        self.assertEqual(code, 0)
        return (self.out / "2026-12-18-v0.4.1-hardware.md").read_text()

    def test_every_step_done_and_no_failure_passes_without_the_console(self):
        self.done("stopsoak", "netboot", "power", "pf")
        self.verdicts(("power", "pass", "wyse-1 back in 98 s"), ("pf", "pass", "wyse-1 alive"))
        text = self.write()
        self.assertIn("**Status: passed.**", text)
        self.assertIn("| power | pass | wyse-1 back in 98 s | 2026-12-18T10:00:00Z |", text)
        self.assertIn("| console | not run (optional) |", text)

    def test_a_failed_check_fails_the_lane(self):
        self.done("stopsoak", "netboot", "power", "pf")
        self.verdicts(("power", "pass", "ok"), ("pf", "fail", "wyse-1 not alive | 10 min"))
        text = self.write()
        self.assertIn("**Status: failed.** 1 check failed.", text)
        self.assertIn("wyse-1 not alive / 10 min", text, "a | in a verdict must not break the table")

    def test_a_step_not_run_leaves_it_incomplete(self):
        self.done("stopsoak", "netboot")
        self.assertIn("**Status: incomplete.** Not run yet: power, pf.", self.write())

    def test_the_release_comes_from_relish_or_from_the_flag(self):
        base = [str(self.lab), str(self.out), "--lab", "wyse", "--steps", STEPS, "--date", "2026-12-18"]
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(record.main([*base, "--relish", "relish 0.4.1", "--release", "v0.4.2"]), 0)
        self.assertTrue((self.out / "2026-12-18-v0.4.2-hardware.md").exists())
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(record.main([*base, "--relish", "relish"]), 2)

    def test_a_rewrite_keeps_what_a_person_wrote_under_notes(self):
        first = self.write()
        path = self.out / "2026-12-18-v0.4.1-hardware.md"
        path.write_text(first.split("## Notes")[0] + "## Notes\n\nThe switch's plug was slow.\n")
        self.done("stopsoak")
        second = self.write()
        self.assertIn("The switch's plug was slow.", second)
        self.assertIn("| stopsoak | 20", second)

    def test_the_os_versions_are_named(self):
        text = self.write("--os", "2026.50.10 2026.50.11 -")
        self.assertIn("- **OS:** installed 2026.50.10, next 2026.50.11", text)


class Sampler(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.bin = root / "bin"
        self.bin.mkdir()
        ssh = self.bin / "ssh"
        # Answers for 10.77.0.11, and is unreachable for anything else.
        ssh.write_text('#!/usr/bin/env bash\ncase " $* " in *root@10.77.0.11*) echo "2026-12-18T10:00:00Z,10.77.0.11,600";; *) exit 255;; esac\n')
        ssh.chmod(ssh.stat().st_mode | stat.S_IXUSR)
        self.csv = root / "soak.csv"

    def tearDown(self):
        self.tmp.cleanup()

    def sample(self, *args):
        return subprocess.run(["bash", str(HARDWARE / "sample.sh"), *args], capture_output=True, text=True,
                              env={**os.environ, "PATH": f"{self.bin}:/usr/bin:/bin"}, timeout=30)

    def test_one_row_per_node_and_unreachable_ones_stay_visible(self):
        done = self.sample(str(self.csv), "60", "1", "10.77.0.11", "10.77.0.12")
        self.assertEqual(done.returncode, 0, done.stderr)
        lines = self.csv.read_text().splitlines()
        self.assertTrue(lines[0].startswith("ts,node,uptime_s,memavail_kb"))
        self.assertEqual(lines[1], "2026-12-18T10:00:00Z,10.77.0.11,600")
        self.assertRegex(lines[2], r"^\d{4}-\d\d-\d\dT[\d:]+Z,10\.77\.0\.12,UNREACHABLE$")

    def test_a_second_run_appends_without_a_second_header(self):
        self.sample(str(self.csv), "60", "1", "10.77.0.11")
        self.sample(str(self.csv), "60", "1", "10.77.0.11")
        self.assertEqual(self.csv.read_text().count("ts,node"), 1)

    def test_no_address_is_a_usage_error(self):
        self.assertEqual(self.sample(str(self.csv), "60", "1").returncode, 2)


if __name__ == "__main__":
    unittest.main()
