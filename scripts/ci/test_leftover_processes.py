"""leftover_processes.py finds the test run's own processes that outlived it (#3017)."""
from pathlib import Path
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import leftover_processes  # noqa: E402

SCRIPT = Path(__file__).resolve().parent / "leftover_processes.py"
UNDER = "/work/target"


def by_argv(_pid, command):
    return command.split(" ", 1)[0]


class ParseTests(unittest.TestCase):
    def test_elapsed_takes_every_form_ps_prints(self):
        self.assertEqual(leftover_processes.parse_elapsed("00:07"), 7)
        self.assertEqual(leftover_processes.parse_elapsed("12:07"), 727)
        self.assertEqual(leftover_processes.parse_elapsed("01:00:00"), 3600)
        self.assertEqual(leftover_processes.parse_elapsed("2-00:00:01"), 172801)

    def test_ps_lines_keep_the_whole_command(self):
        output = "  42     1   01:02 /work/target/debug/bun __process-owner --directory /tmp/a b\n"
        self.assertEqual(
            leftover_processes.parse_ps(output),
            [(42, 1, 62, "/work/target/debug/bun __process-owner --directory /tmp/a b")],
        )

    def test_a_malformed_line_is_skipped(self):
        self.assertEqual(leftover_processes.parse_ps("PID PPID ELAPSED COMMAND\n\n"), [])


class SelectionTests(unittest.TestCase):
    NOW = 10_000

    def select(self, processes, spare=()):
        return leftover_processes.leftovers(
            processes, since=9_000, now=self.NOW, under=UNDER, spare=set(spare), resolve=by_argv,
        )

    def test_an_owner_from_the_run_is_a_leftover(self):
        owner = (7, 1, 600, f"{UNDER}/debug/bun __process-owner --directory /tmp/x")
        self.assertEqual(self.select([owner]), [owner])

    def test_a_test_app_from_the_run_is_a_leftover(self):
        app = (8, 1, 30, f"{UNDER}/debug/testapp --port 10001")
        self.assertEqual(self.select([app]), [app])

    def test_a_process_older_than_the_run_is_left_alone(self):
        old = (9, 1, 5_000, f"{UNDER}/debug/bun --config /tmp/node.toml")
        self.assertEqual(self.select([old]), [])

    def test_another_target_directory_is_left_alone(self):
        other = (10, 1, 30, "/work/target-other/debug/bun --config x")
        prefix = (11, 1, 30, f"{UNDER}-2/debug/bun --config x")
        self.assertEqual(self.select([other, prefix]), [])

    def test_a_build_script_is_left_alone(self):
        build = (12, 50, 30, f"{UNDER}/debug/build/ring-1/build-script-build")
        self.assertEqual(self.select([build]), [])

    def test_a_spared_process_is_left_alone(self):
        runner = (13, 1, 30, f"{UNDER}/debug/deps/suite-abc --exact x")
        self.assertEqual(self.select([runner], spare=[13]), [])

    def test_a_shell_workload_is_not_attributed(self):
        shell = (14, 1, 30, "/bin/sh -c while :; do sleep 1; done")
        self.assertEqual(self.select([shell]), [])


class AttributionTests(unittest.TestCase):
    RUN = "/tmp/rbt.abc123"

    def attribute(self, found):
        return leftover_processes.attribute(found, [self.RUN])

    def test_an_owner_under_the_run_tmpdir_is_the_runs(self):
        owner = (7, 1, 60, f"{UNDER}/debug/bun __process-owner --directory {self.RUN}/.tmpX/data")
        self.assertEqual(self.attribute([owner]), ([owner], []))

    def test_a_bun_whose_config_is_under_the_run_tmpdir_is_the_runs(self):
        bun = (8, 1, 60, f"{UNDER}/debug/bun --config {self.RUN}/.tmpY/node.toml")
        self.assertEqual(self.attribute([bun]), ([bun], []))

    def test_a_hand_started_bun_is_not_the_runs(self):
        bun = (9, 1, 60, f"{UNDER}/debug/bun --config examples/node/process-runtime.toml")
        self.assertEqual(self.attribute([bun]), ([], [bun]))

    def test_another_runs_tmpdir_is_not_this_runs(self):
        other = (10, 1, 60, f"{UNDER}/debug/bun --config {self.RUN}9/.tmpZ/node.toml")
        self.assertEqual(self.attribute([other]), ([], [other]))

    def test_with_no_run_tmpdir_nothing_is_the_runs(self):
        owner = (11, 1, 60, f"{UNDER}/debug/bun __process-owner --directory {self.RUN}/x")
        self.assertEqual(leftover_processes.attribute([owner], []), ([], [owner]))


def place_binary(path, program):
    """Put `program` at `path` as the run's binary. Linux names a process's
    executable by its real path in /proc, so a link would point the check at
    /bin/sh: copy it there. On macOS a copy would wait for the system to
    assess a new binary, and the check reads argv[0], so link it."""
    source = shutil.which(program)
    if sys.platform.startswith("linux"):
        shutil.copy2(source, path)
    else:
        path.symlink_to(source)


class EndToEndTests(unittest.TestCase):
    def run_check(self, since, under, run_tmpdir=None):
        command = [sys.executable, str(SCRIPT), "--since", str(since), "--under", str(under),
                   "--grace", "1"]
        if run_tmpdir is not None:
            command += ["--run-tmpdir", str(run_tmpdir)]
        return subprocess.run(command, capture_output=True, text=True, timeout=60)

    @staticmethod
    def stop_group(process):
        if process.poll() is None:
            process.kill()
            process.wait()
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except OSError:
            pass

    def test_a_leftover_from_the_run_is_named_stopped_and_fails_the_check(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "target"
            (target / "debug").mkdir(parents=True)
            run_tmpdir = Path(directory) / "run-tmp"
            run_tmpdir.mkdir()
            # `sh` stands in for a leaked test app whose command line names
            # the run's TMPDIR, as a test Bun's config does. The `; :`
            # keeps the shell from exec'ing `sleep` in its place.
            binary = target / "debug" / "testapp"
            place_binary(binary, "sh")
            since = int(time.time())
            leaked = subprocess.Popen(
                [str(binary), "-c", "sleep 300; :", f"{run_tmpdir}/node.toml"],
                start_new_session=True,
            )
            try:
                result = self.run_check(since, target, run_tmpdir)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(f"pid {leaked.pid} ", result.stderr)
                self.assertIsNotNone(leaked.wait(timeout=10), "the leftover was not stopped")
            finally:
                self.stop_group(leaked)

    def test_a_hand_started_bun_from_the_same_target_dir_is_reported_not_killed(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "target"
            (target / "debug").mkdir(parents=True)
            run_tmpdir = Path(directory) / "run-tmp"
            run_tmpdir.mkdir()
            # A developer's own `target/debug/bun`, started while the run
            # was going: same target directory, but nothing of the run's.
            binary = target / "debug" / "bun"
            place_binary(binary, "sleep")
            since = int(time.time())
            mine = subprocess.Popen([str(binary), "300"], start_new_session=True)
            try:
                result = self.run_check(since, target, run_tmpdir)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f"pid {mine.pid} ", result.stderr)
                self.assertIn("left running", result.stderr)
                self.assertIsNone(mine.poll(), "the developer's own bun was stopped")
            finally:
                self.stop_group(mine)

    def test_a_clean_run_passes(self):
        with tempfile.TemporaryDirectory() as directory:
            result = self.run_check(int(time.time()), directory)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stderr, "")

    def test_the_start_and_the_run_tmpdir_can_come_from_files(self):
        with tempfile.TemporaryDirectory() as directory:
            started = Path(directory) / "test-run-started"
            started.write_text(f"{int(time.time())}\n")
            run_tmpdir = Path(directory) / "test-run-tmpdir"
            run_tmpdir.write_text(f"{directory}/rbt.abc123\n")
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--since-file", str(started),
                 "--under", directory, "--run-tmpdir-file", str(run_tmpdir), "--grace", "1"],
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)


MAKEFILE = Path(__file__).resolve().parents[2] / "Makefile"
# Targets that run nextest but start no Bun, owner or test app: lib tests,
# fuzz bodies, a separate contract crate, and relish's own macOS selection.
NO_PROCESSES = {
    "test-apple", "test-gpu", "test-s3", "test-macos",
    "fuzz-corpus-check", "fuzz-corpus-seed", "test-contract-boundaries",
}


def recipes(text):
    """Each Makefile target's recipe lines, by target name."""
    found, current = {}, None
    for line in text.splitlines():
        if line.startswith("\t"):
            if current is not None:
                found[current].append(line)
            continue
        head = line.split(":", 1)[0]
        if ":" in line and head and " " not in head and "=" not in head and not line.startswith("#"):
            current = head
            found.setdefault(current, [])
        elif line.strip() and not line.startswith("#"):
            current = None
    return found


class MakefileTests(unittest.TestCase):
    """The gated suites start Buns, owners and test apps too, and one killed
    by a nextest timeout leaks just as in `make test` (#3017)."""

    def test_every_suite_that_starts_processes_checks_for_leftovers(self):
        targets = recipes(MAKEFILE.read_text())
        checked = []
        for target, lines in sorted(targets.items()):
            recipe = "\n".join(lines)
            if "$(NEXTEST)" not in recipe or target in NO_PROCESSES:
                continue
            checked.append(target)
            with self.subTest(target=target):
                if target == "test":
                    # The portable suite's directory comes from the leak
                    # guard (#3039), which writes it to the same file.
                    self.assertIn('date +%s > "$(TARGET_DIR)/test-run-$@-started"', recipe)
                    self.assertIn("$(TMP_GUARD_RUN) $(NEXTEST)", recipe)
                else:
                    self.assertIn("$(RUN_STARTED)", recipe)
                    self.assertIn("$(RUN_TMPDIR)", recipe)
                self.assertIn("|| { $(LEFTOVER_CHECK); exit 1; }", recipe)
                self.assertEqual(lines[-1].strip(), "$(LEFTOVER_CHECK)")
        for gated in ("test", "test-slow", "test-linux", "test-cluster", "test-upgrade",
                      "test-rootless-runc", "test-hollow"):
            self.assertIn(gated, checked)

    def test_each_target_keeps_its_own_run_files(self):
        # `make test` and `make test-cluster` side by side in one checkout
        # mustn't read each other's start time or temporary directory.
        text = MAKEFILE.read_text()
        for variable in ("RUN_STARTED", "LEFTOVER_CHECK", "TMP_GUARD_RUN"):
            definition = next(line for line in text.splitlines()
                              if line.startswith(f"{variable} ="))
            self.assertIn("$@", definition)


    def test_the_run_directory_can_move_off_a_tmpfs_tmp(self):
        # Ubuntu 26.04 mounts /tmp as tmpfs, where the disk-io fault test
        # finds no block device; `make test-linux RUN_TMP_PARENT=/var/tmp`
        # puts the run's directory on disk instead.
        text = MAKEFILE.read_text()
        self.assertIn("RUN_TMP_PARENT ?= /tmp", text.splitlines())
        started = next(line for line in text.splitlines() if line.startswith("RUN_STARTED ="))
        self.assertIn('mktemp -d "$(RUN_TMP_PARENT)/rbt.XXXXXX"', started)


if __name__ == "__main__":
    unittest.main()
