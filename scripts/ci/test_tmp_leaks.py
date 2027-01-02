"""tmp_leaks.py runs a suite under its own $TMPDIR and fails when the suite leaves anything there (#3039)."""
from pathlib import Path
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import unittest

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "tmp_leaks.py"
REPO = HERE.parent.parent


def alive(pid):
    """Whether `pid` runs and isn't a zombie."""
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return state != "" and not state.startswith("Z")


class TmpLeaksTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.parent = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def guard(self, *command, extra=()):
        # This suite itself runs under the guard in `make test-ci-scripts`,
        # whose shared directory would otherwise carry over.
        env = {key: value for key, value in os.environ.items()
               if key != "RELIABURGER_SHARED_TMPDIR"}
        env["TMPDIR"] = str(self.parent)
        return subprocess.run([sys.executable, str(SCRIPT), *extra, "--", *command],
                              env=env, capture_output=True, text=True)

    def shell(self, script, extra=()):
        return self.guard("sh", "-c", script, extra=extra)

    def test_a_suite_that_cleans_up_passes_and_leaves_nothing(self):
        result = self.shell('d=$(mktemp -d "$TMPDIR/x.XXXXXX"); touch "$d/x"; rm -r "$d"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_the_suite_sees_a_private_tmpdir_inside_the_callers(self):
        result = self.shell('echo "$TMPDIR"; echo "$TMP"; echo "$TEMP"')
        self.assertEqual(result.returncode, 0, result.stderr)
        private = result.stdout.splitlines()
        self.assertEqual(len(set(private)), 1, private)
        self.assertEqual(Path(private[0]).resolve().parent, self.parent.resolve())

    def test_the_shared_directory_is_the_callers(self):
        result = self.shell('echo "$RELIABURGER_SHARED_TMPDIR"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(Path(result.stdout.strip()).resolve(), self.parent.resolve())

    def test_a_nested_guard_keeps_the_outermost_shared_directory(self):
        result = self.guard(sys.executable, str(SCRIPT), "--", "sh", "-c",
                            'echo "$RELIABURGER_SHARED_TMPDIR"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(Path(result.stdout.strip()).resolve(), self.parent.resolve())

    def test_a_leak_fails_names_what_leaked_and_is_still_removed(self):
        result = self.shell('mkdir "$TMPDIR/gym-shop-run-a1b2c3d4" "$TMPDIR/gym-shop-run-e5f6g7h8"; '
                            'mktemp -d "$TMPDIR/tmp.XXXXXX" >/dev/null; touch "$TMPDIR/stray.log"')
        self.assertEqual(result.returncode, 1)
        self.assertIn("left 4 entries", result.stderr)
        self.assertRegex(result.stderr, r"2\s+gym-shop-run-\*")
        self.assertRegex(result.stderr, r"1\s+stray\.log")
        self.assertIn("#3039", result.stderr)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_a_leak_shows_what_is_inside_so_its_writer_can_be_found(self):
        result = self.shell('mkdir -p "$TMPDIR/.tmpAbC123/uploads"; touch "$TMPDIR/.tmpAbC123/uploads/x"')
        self.assertEqual(result.returncode, 1)
        self.assertIn(".tmpAbC123: .tmpAbC123/uploads/x", result.stderr)

    def test_the_suites_own_failure_wins_over_a_leak(self):
        result = self.shell('mkdir "$TMPDIR/leak"; exit 7')
        self.assertEqual(result.returncode, 7)
        self.assertIn("left 1 entry", result.stderr)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_unwritable_leftovers_are_still_removed(self):
        result = self.shell('mkdir -p "$TMPDIR/locked/inner"; touch "$TMPDIR/locked/inner/f"; '
                            'chmod 0500 "$TMPDIR/locked/inner" "$TMPDIR/locked"')
        self.assertEqual(result.returncode, 1)
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_a_leftover_link_to_a_directory_outside_is_not_opened_up(self):
        # A leaked container rootfs holds var/run -> /run; opening up every
        # directory os.walk lists followed that link and set the host's /run
        # to 0700 when the guard ran as root (#3150).
        outside = self.parent / "outside"
        outside.mkdir(mode=0o755)
        os.chmod(outside, 0o755)
        result = self.shell(f'mkdir -p "$TMPDIR/rootfs/var"; ln -s {outside} "$TMPDIR/rootfs/var/run"')
        self.assertEqual(result.returncode, 1)
        self.assertEqual(oct(outside.stat().st_mode & 0o777), oct(0o755))
        self.assertEqual(sorted(path.name for path in self.parent.iterdir()), ["outside"])

    def test_keep_leaves_the_leftovers_for_a_look(self):
        result = self.shell('mkdir "$TMPDIR/evidence"', extra=("--keep",))
        self.assertEqual(result.returncode, 1)
        kept = list(self.parent.iterdir())
        self.assertEqual(len(kept), 1)
        self.assertTrue((kept[0] / "evidence").is_dir())
        self.assertIn(str(kept[0].name), result.stderr)

    def test_the_private_directory_can_live_under_another_parent_and_be_named_in_a_file(self):
        # make test puts it under /tmp, short so an owner's socket path
        # fits, and leftover_processes.py reads its name from a file (#3017).
        other = tempfile.TemporaryDirectory()
        self.addCleanup(other.cleanup)
        named = self.parent / "test-run-tmpdir"
        result = self.shell('echo "$TMPDIR"; echo "$RELIABURGER_SHARED_TMPDIR"',
                            extra=("--parent", other.name, "--root-file", str(named)))
        self.assertEqual(result.returncode, 0, result.stderr)
        private, shared = result.stdout.splitlines()
        self.assertEqual(Path(private).parent.resolve(), Path(other.name).resolve())
        self.assertEqual(named.read_text().strip(), private)
        # Shared things stay in the caller's own directory.
        self.assertEqual(Path(shared).resolve(), self.parent.resolve())
        self.assertEqual(list(Path(other.name).iterdir()), [])

    def test_sticky_makes_the_private_directory_world_writable_like_tmp(self):
        # A root-run gated suite's containers run as other users and must
        # reach what the suite holds there, as they would under /tmp.
        result = self.shell('ls -ld "$TMPDIR" | cut -c1-10',
                            extra=("--sticky",))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "drwxrwxrwt")
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_without_sticky_the_private_directory_is_the_owners_alone(self):
        result = self.shell('ls -ld "$TMPDIR" | cut -c1-10')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "drwx------")

    def start(self, script, extra=()):
        env = {key: value for key, value in os.environ.items()
               if key != "RELIABURGER_SHARED_TMPDIR"}
        env["TMPDIR"] = str(self.parent)
        named = self.parent / "named"
        # Not a pipe: the suite's `sleep` would hold it open after the guard.
        log = tempfile.TemporaryFile(mode="w+")
        self.addCleanup(log.close)
        guard = subprocess.Popen([sys.executable, str(SCRIPT), "--root-file", str(named), *extra,
                                  "--", "sh", "-c", script],
                                 env=env, stdout=subprocess.DEVNULL, stderr=log, text=True,
                                 start_new_session=True)
        guard.log = log
        # The suite's `sleep` outlives a guard killed outright.
        self.addCleanup(self.kill_group, guard)
        deadline = time.monotonic() + 10
        while not (named.exists() and named.read_text().strip()
                   and (Path(named.read_text().strip()) / "started").exists()):
            self.assertLess(time.monotonic(), deadline, "the suite never started")
            time.sleep(0.02)
        root = Path(named.read_text().strip())
        named.unlink()
        return guard, root

    @staticmethod
    def kill_group(guard):
        try:
            os.killpg(guard.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        guard.wait()

    def test_a_guard_stopped_by_sigterm_or_sighup_still_removes_its_directory(self):
        # An agent's tool timeout or a closed terminal ends `make` with
        # SIGTERM or SIGHUP; the guard used to die on the spot and leave the
        # suite's whole directory behind (#3039).
        for signum in (signal.SIGTERM, signal.SIGHUP):
            with self.subTest(signal=signum.name):
                guard, root = self.start('mkdir "$TMPDIR/half-done"; touch "$TMPDIR/started"; sleep 60')
                guard.send_signal(signum)
                guard.wait(timeout=20)
                guard.log.seek(0)
                stderr = guard.log.read()
                self.assertEqual(guard.returncode, 128 + signum, stderr)
                self.assertFalse(root.exists(), stderr)
                self.assertEqual(list(self.parent.iterdir()), [])

    def test_the_next_guard_removes_what_a_killed_guard_left(self):
        # SIGKILL can't be caught: the next guard in the same parent removes
        # the directory of one whose lock nobody holds any more.
        guard, root = self.start('mkdir "$TMPDIR/half-done"; touch "$TMPDIR/started"; sleep 60')
        self.kill_group(guard)
        self.assertTrue((root / "half-done").is_dir())
        result = self.shell("true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(root.exists())
        self.assertEqual(list(self.parent.iterdir()), [])

    def test_a_suite_that_outlives_its_killed_guard_keeps_its_directory(self):
        # The suite inherits the lock, so a guard killed alone leaves the
        # lock held while the suite still runs in its directory; a sweep
        # then would delete files from under live tests.
        guard, root = self.start('touch "$TMPDIR/started"; exec sleep 60')
        guard.kill()
        guard.wait(timeout=10)
        result = self.shell("true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((root / "started").exists())
        self.kill_group(guard)
        result = self.shell("true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(root.exists())

    def test_a_stopped_guard_stops_the_suites_descendants_too(self):
        # nextest's test processes are the command's children, not the
        # command: killing only the command orphaned them, still writing
        # into the directory the guard was removing.
        pid_file = self.parent / "grandchild"
        guard, root = self.start(f'sleep 60 & echo $! > "{pid_file}"; '
                                 'touch "$TMPDIR/started"; wait')
        while not pid_file.exists() or not pid_file.read_text().strip():
            time.sleep(0.02)
        grandchild = int(pid_file.read_text())
        guard.send_signal(signal.SIGTERM)
        guard.wait(timeout=20)
        deadline = time.monotonic() + 10
        while alive(grandchild):
            self.assertLess(time.monotonic(), deadline, "the suite's child outlived the guard")
            time.sleep(0.05)
        self.assertFalse(root.exists())

    def test_a_running_guards_directory_is_left_alone(self):
        guard, root = self.start('touch "$TMPDIR/started"; sleep 60')
        result = self.shell("true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((root / "started").exists())
        guard.terminate()
        guard.wait(timeout=20)
        self.assertFalse(root.exists())

    def test_directories_the_guard_did_not_make_are_left_alone(self):
        # A guard removes only a directory it can prove a guard made: one
        # with a lock file beside it. Nothing else in a shared /tmp.
        stranger = self.parent / "rb-abcd1234"
        stranger.mkdir()
        (self.parent / "rb-unlocked.guard").write_text("")
        result = self.shell("true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(stranger.is_dir())

    def test_a_missing_command_is_a_usage_error(self):
        result = subprocess.run([sys.executable, str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)

    def test_the_portable_suites_run_under_the_guard(self):
        # make ci is where a new leak shows first; the guard wraps every
        # portable test recipe, so a leak fails the run that made it.
        makefile = (REPO / "Makefile").read_text()
        self.assertRegex(makefile, r"(?m)^TMP_GUARD = python3 scripts/ci/tmp_leaks\.py --$")
        for target in ("test", "test-doc", "test-ci-scripts"):
            recipe = re.search(rf"^{re.escape(target)}:.*\n((?:\t.*\n)+)", makefile, re.M)
            self.assertIsNotNone(recipe, target)
            runs = [line for line in recipe.group(1).splitlines()
                    if any(word in line for word in ("$(NEXTEST)", "$(CARGO) test --doc", "unittest"))]
            self.assertTrue(runs, target)
            for line in runs:
                self.assertIn("$(TMP_GUARD", line, f"{target}: {line}")

    def test_the_gated_suites_run_under_the_guard_too(self):
        # The gated suites leak as the portable ones do, and nothing cleans
        # $TMPDIR on macOS (#3039). Those that start Buns, owners or test
        # apps run under TMP_GUARD_RUN, beside the leftover-process check
        # (#3017); the rest under the plain guard.
        makefile = (REPO / "Makefile").read_text()
        for target in ("test-slow", "test-linux", "test-rootless-runc", "test-cluster",
                       "test-failover-bridge", "test-acme", "test-hollow", "test-upgrade",
                       "test-upgrade-node", "test-upgrade-cluster", "test-standard-clients",
                       "test-apple", "test-gpu", "test-s3"):
            recipe = re.search(rf"^{re.escape(target)}:.*\n((?:\t.*\n)+)", makefile, re.M)
            self.assertIsNotNone(recipe, target)
            [line] = [line for line in recipe.group(1).splitlines() if "$(NEXTEST)" in line]
            self.assertIn("$(TMP_GUARD", line.split("$(NEXTEST)")[0], f"{target}: {line}")
        guard_run = next(line for line in makefile.splitlines() if line.startswith("TMP_GUARD_RUN ="))
        self.assertIn("--sticky", guard_run)


if __name__ == "__main__":
    unittest.main()
