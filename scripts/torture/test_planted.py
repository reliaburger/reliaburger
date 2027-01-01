"""planted.py checks the planted bugs, and runs one away from this checkout (#3414)."""
import io
import json
import os
from contextlib import redirect_stdout
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import planted  # noqa: E402

CLEAN = """\
fn answer() -> u32 {
    let one = 1;
    let two = 2;
    one + two
}

#[cfg(test)]
mod tests {
    #[test]
    fn it_adds() {}
    #[test]
    fn it_sleeps() {}
}
"""

HEADER = """\
Planted bug: the sum is wrong.

Promise: 1, 2
Bug: It subtracts.
Expect: a wrong answer.
Test: lib sums::tests::it_adds
Reason: left: -1
Soak: none
"""

DIFF = """\

diff --git a/src/sums.rs b/src/sums.rs
--- a/src/sums.rs
+++ b/src/sums.rs
@@ -1,5 +1,5 @@
 fn answer() -> u32 {
     let one = 1;
     let two = 2;
-    one + two
+    one - two
 }
"""

# Stands in for cargo: it "compiles" unless the source says BROKEN, and the
# test's outcome follows the source, as a real one's would.
FAKE_CARGO = """\
#!{python}
import os, pathlib, sys, time
args = sys.argv[1:]
log = pathlib.Path({log!r})
source = pathlib.Path("src/sums.rs").read_text()
with log.open("a") as out:
    out.write(" ".join(args) + " | one - two " + str("one - two" in source) + "\\n")
if "--no-run" in args or args[0] == "check":
    if "STALE" in source:
        print("    Finished `test` profile", file=sys.stderr)
        sys.exit(0)
    print("   Compiling reliaburger v0.0.0 (" + os.getcwd() + ")", file=sys.stderr)
    if "BROKEN" in source:
        print("error[E0425]: cannot find value", file=sys.stderr)
        sys.exit(101)
    sys.exit(0)
name = args[-1]
if "HANG" in source:
    pathlib.Path({log!r} + ".pid").write_text(str(os.getpid()))
    print("running 1 test", flush=True)
    if "REASON" in source:
        print("  left: -1", flush=True)
    time.sleep(600)
if "MISSING" in source or "it_vanishes" in name:
    print("running 0 tests")
    sys.exit(0)
print("running 1 test")
if "one - two" in source and "it_adds" in name:
    print("test " + name + " ... FAILED")
    print("assertion `left == right` failed\\n  left: -1\\n right: 3")
    sys.exit(101)
print("test " + name + " ... ok")
"""


def git(root, *args):
    return subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True, text=True,
                          env=planted.git_environment()).stdout


class Repository(unittest.TestCase):
    """A small repository with one patch, and a fake cargo."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.base = Path(directory.name).resolve()
        self.root = self.base / "checkout"
        (self.root / "src").mkdir(parents=True)
        (self.root / "src/sums.rs").write_text(CLEAN)
        (self.root / planted.PLANTED).mkdir(parents=True)
        git(self.root, "init", "-q", "-b", "main")
        self.commit("first")
        self.log = self.base / "cargo.log"
        self.cargo = self.base / "cargo"
        self.cargo.write_text(FAKE_CARGO.format(python=sys.executable, log=str(self.log)))
        self.cargo.chmod(0o755)
        self.work = self.base / "work"

    def commit(self, message):
        git(self.root, "add", "-A")
        git(self.root, "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", message)

    def patch(self, name="01-sum", header=HEADER, diff=DIFF):
        path = self.root / planted.PLANTED / f"{name}.patch"
        path.write_text(header + diff)
        return path

    def runner(self, **options):
        options.setdefault("cargo", [str(self.cargo)])
        return planted.Runner(self.root, self.work, **options)

    def assert_nothing_left(self):
        """The checkout is as it was, with no planted tree and no new branch."""
        self.assertEqual((self.root / "src/sums.rs").read_text(), CLEAN)
        self.assertEqual(git(self.root, "status", "--porcelain", "--", "src"), "")
        self.assertEqual(len(git(self.root, "worktree", "list").splitlines()), 1)
        self.assertEqual(git(self.root, "branch", "--format=%(refname:short)").split(), ["main"])
        self.assertFalse((self.work / "tree").exists())


class HeaderTests(Repository):
    def test_a_header_gives_the_promises_the_bug_and_each_test_with_its_reason(self):
        header = HEADER + "Test: suite sums::it_adds_up\nReason: right: 3\n"
        bug = planted.parse(self.patch(header=header))
        self.assertEqual(bug.name, "01-sum")
        self.assertEqual(bug.promises, (1, 2))
        self.assertEqual(bug.fields["Expect"], "a wrong answer.")
        self.assertEqual([(test.binary, test.name, test.reason) for test in bug.tests],
                         [("lib", "sums::tests::it_adds", "left: -1"),
                          ("suite", "sums::it_adds_up", "right: 3")])
        self.assertEqual(bug.files, ("src/sums.rs",))

    def test_a_header_missing_a_field_is_refused_by_name(self):
        for field in ("Promise", "Bug", "Expect", "Test", "Soak"):
            lines = [line for line in HEADER.splitlines(True) if not line.startswith(field + ":")]
            with self.subTest(field), self.assertRaisesRegex(planted.PlantedError, field):
                planted.parse(self.patch(header="".join(lines)))

    def test_a_test_without_a_reason_is_refused(self):
        header = HEADER.replace("Reason: left: -1\n", "")
        with self.assertRaisesRegex(planted.PlantedError, "Reason"):
            planted.parse(self.patch(header=header))

    def test_a_promise_that_doesnt_exist_is_refused(self):
        with self.assertRaisesRegex(planted.PlantedError, "14"):
            planted.parse(self.patch(header=HEADER.replace("1, 2", "14")))

    def test_an_old_bug_names_its_issue(self):
        with self.assertRaisesRegex(planted.PlantedError, "Issue"):
            planted.parse(self.patch(name="old-1-sum"))
        header = HEADER.replace("Bug:", "Issue: #1\nBug:")
        self.assertEqual(planted.parse(self.patch(name="old-1-sum", header=header)).fields["Issue"], "#1")

    def test_a_misspelt_field_and_a_broken_reason_are_refused(self):
        with self.assertRaisesRegex(planted.PlantedError, "Expects"):
            planted.parse(self.patch(header=HEADER.replace("Expect:", "Expects:")))
        with self.assertRaisesRegex(planted.PlantedError, "Reason"):
            planted.parse(self.patch(header=HEADER.replace("left: -1", "left: (")))


class CheckTests(Repository):
    def problems(self):
        return planted.check(self.root)

    def test_a_patch_that_applies_and_names_a_real_test_passes(self):
        self.patch()
        self.assertEqual(self.problems(), [])

    def test_a_patch_that_no_longer_applies_is_named(self):
        self.patch(diff=DIFF.replace("let one = 1", "let one = 7"))
        (problem,) = self.problems()
        self.assertIn("01-sum", problem)
        self.assertIn("no longer applies", problem)

    def test_a_planted_bug_in_the_tree_itself_fails(self):
        self.patch()
        (self.root / "src/sums.rs").write_text(CLEAN.replace("one + two", "one - two"))
        self.assertTrue(any("is in this tree" in problem for problem in self.problems()), self.problems())

    def test_a_named_test_that_is_gone_fails(self):
        self.patch(header=HEADER.replace("it_adds", "it_multiplies"))
        (problem,) = self.problems()
        self.assertIn("it_multiplies", problem)

    def test_a_patch_may_only_change_product_code(self):
        self.patch(diff=DIFF.replace("src/sums.rs", "scripts/sums.rs"))
        self.assertTrue(any("scripts/sums.rs" in problem for problem in self.problems()), self.problems())

    def test_a_tree_with_no_patches_fails(self):
        self.assertTrue(self.problems())


class RunTests(Repository):
    def test_a_bug_its_test_fails_on_for_the_right_reason_is_caught(self):
        result, = self.runner().run([self.patch()])
        self.assertEqual(result["verdict"], "caught")
        self.assertEqual(result["promises"], [1, 2])
        self.assertEqual(result["commit"], git(self.root, "rev-parse", "HEAD").strip())
        self.assertEqual(result["tests"][0]["verdict"], "caught")
        self.assert_nothing_left()

    def test_a_failure_that_doesnt_show_the_expected_reason_is_the_wrong_reason(self):
        result, = self.runner().run([self.patch(header=HEADER.replace("left: -1", "left: -9"))])
        self.assertEqual(result["verdict"], "caught for the wrong reason")
        self.assertIn("left: -1", result["tests"][0]["detail"])

    def test_a_test_that_still_passes_is_a_miss_and_not_an_error(self):
        result, = self.runner().run([self.patch(header=HEADER.replace("it_adds", "it_sleeps"))])
        self.assertEqual(result["verdict"], "missed")
        self.assert_nothing_left()

    def test_one_test_that_catches_it_is_enough_and_the_other_miss_stays_recorded(self):
        header = HEADER + "Test: lib sums::tests::it_sleeps\nReason: x\n"
        result, = self.runner().run([self.patch(header=header)])
        self.assertEqual(result["verdict"], "caught")
        self.assertEqual([test["verdict"] for test in result["tests"]], ["caught", "missed"])

    def test_a_bug_that_doesnt_compile_is_an_error_not_a_catch(self):
        result, = self.runner().run([self.patch(diff=DIFF.replace("one - two", "BROKEN"))])
        self.assertEqual(result["verdict"], "error")
        self.assertIn("E0425", result["detail"])
        self.assert_nothing_left()

    def test_a_build_cargo_skipped_is_an_error(self):
        result, = self.runner().run([self.patch(diff=DIFF.replace("one - two", "STALE"))])
        self.assertEqual(result["verdict"], "error")
        self.assertIn("didn't rebuild", result["detail"])

    def test_a_test_that_didnt_run_is_an_error(self):
        result, = self.runner().run([self.patch(diff=DIFF.replace("one - two", "MISSING"))])
        self.assertEqual(result["verdict"], "error")

    def test_a_test_that_fails_without_the_bug_proves_nothing(self):
        (self.root / "src/sums.rs").write_text(CLEAN.replace("one + two", "one - two"))
        self.commit("already broken")
        diff = DIFF.replace("-    one + two\n+    one - two", "-    one - two\n+    one - two // worse")
        result, = self.runner().run([self.patch(diff=diff)])
        self.assertEqual(result["verdict"], "error")
        self.assertIn("fails without the bug", result["tests"][0]["detail"])

    def test_a_hung_test_is_stopped_and_isnt_the_right_reason(self):
        result, = self.runner(test_timeout=1).run([self.patch(diff=DIFF.replace("one - two", "HANG"))])
        self.assertEqual(result["verdict"], "caught for the wrong reason")
        self.assertIn("timed out", result["tests"][0]["detail"])
        pid = int(Path(str(self.log) + ".pid").read_text())
        with self.assertRaises(ProcessLookupError):
            os.kill(pid, 0)
        self.assert_nothing_left()

    def test_a_test_that_prints_the_reason_and_then_hangs_isnt_caught(self):
        patch = self.patch(diff=DIFF.replace("one - two", "HANG_AFTER_REASON"))
        result, = self.runner(test_timeout=1).run([patch])
        self.assertIn("left: -1", result["tests"][0]["detail"])
        self.assertIn("timed out", result["tests"][0]["detail"])
        self.assertEqual(result["verdict"], "caught for the wrong reason")

    def test_each_patch_starts_from_the_clean_commit(self):
        first = self.patch("01-sum")
        second = self.patch("02-other", diff=DIFF.replace("one - two", "one + two + 0"))
        results = self.runner().run([first, second])
        self.assertEqual([result["verdict"] for result in results], ["caught", "missed"])

    def test_the_patch_in_the_checkout_is_used_before_its_committed(self):
        self.assertIn("??", git(self.root, "status", "--porcelain", "--", str(self.patch())))
        result, = self.runner().run([self.root / planted.PLANTED / "01-sum.patch"])
        self.assertEqual(result["verdict"], "caught")

    def test_an_error_partway_still_removes_the_worktree(self):
        runner = self.runner()

        def explode(*_args, **_kwargs):
            raise RuntimeError("boom")

        runner.build = explode
        with self.assertRaisesRegex(RuntimeError, "boom"):
            runner.run([self.patch()])
        self.assert_nothing_left()

    def test_a_tree_left_by_a_killed_run_is_cleared_first(self):
        git(self.root, "worktree", "add", "-q", "--detach", str(self.work / "tree"))
        (self.work / "tree/src/sums.rs").write_text("left over")
        result, = self.runner().run([self.patch()])
        self.assertEqual(result["verdict"], "caught")
        self.assert_nothing_left()

    def test_a_terminated_run_cleans_up(self):
        self.patch(diff=DIFF.replace("one - two", "HANG"))
        process = subprocess.Popen(
            [sys.executable, planted.__file__, "--root", str(self.root), "run", "01-sum", "--work-dir",
             str(self.work), "--cargo", str(self.cargo)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        pid_file = Path(str(self.log) + ".pid")
        deadline = time.monotonic() + 30
        while not (pid_file.exists() and pid_file.read_text()) and time.monotonic() < deadline:
            time.sleep(0.05)
        process.send_signal(signal.SIGTERM)
        self.assertNotEqual(process.wait(timeout=30), 0)
        with self.assertRaises(ProcessLookupError):
            os.kill(int(pid_file.read_text()), 0)
        self.assert_nothing_left()

    def test_a_target_directory_others_build_in_is_refused(self):
        self.patch()
        shared = self.base / "target"
        (shared / "debug").mkdir(parents=True)
        with self.assertRaisesRegex(planted.PlantedError, "other builds"):
            self.runner(target_dir=shared).run([self.root / planted.PLANTED / "01-sum.patch"])
        with self.assertRaisesRegex(planted.PlantedError, "inside the checkout"):
            self.runner(target_dir=self.root / "target").run([self.root / planted.PLANTED / "01-sum.patch"])

    def test_the_command_line_records_the_result_and_a_miss_exits_zero(self):
        self.patch(header=HEADER.replace("it_adds", "it_sleeps"))
        results = self.base / "results.jsonl"
        with redirect_stdout(io.StringIO()) as out:
            status = planted.main(["--root", str(self.root), "run", "--all", "--work-dir", str(self.work),
                                   "--cargo", str(self.cargo), "--results", str(results)])
        self.assertEqual(status, 0)
        self.assertIn("| 01-sum | 1, 2 | `sums::tests::it_sleeps` | missed |", out.getvalue())
        self.assertEqual(json.loads(results.read_text())["verdict"], "missed")


    def test_an_error_in_one_test_exits_nonzero_even_when_another_caught_the_bug(self):
        self.patch(header=HEADER + "Test: lib sums::tests::it_vanishes\nReason: x\n")
        results = self.base / "results.jsonl"
        with redirect_stdout(io.StringIO()):
            status = planted.main(["--root", str(self.root), "run", "--all", "--work-dir", str(self.work),
                                   "--cargo", str(self.cargo), "--results", str(results)])
        result = json.loads(results.read_text())
        self.assertEqual([test["verdict"] for test in result["tests"]], ["caught", "error"])
        self.assertEqual(result["verdict"], "caught")
        self.assertEqual(status, 1)


class CompileTests(Repository):
    def checks(self):
        return [line for line in self.log.read_text().splitlines() if line.startswith("check")]

    def test_patches_that_fit_together_share_one_build(self):
        self.patch("01-sum")
        self.patch("02-two", diff="""\

diff --git a/src/more.rs b/src/more.rs
new file mode 100644
--- /dev/null
+++ b/src/more.rs
@@ -0,0 +1 @@
+// more
""")
        self.assertEqual(self.runner().compile(planted.patches(self.root)), [])
        self.assertEqual(len(self.checks()), 1)
        self.assert_nothing_left()

    def test_patches_that_clash_get_a_build_each(self):
        self.patch("01-sum")
        self.patch("02-sum", diff=DIFF.replace("one - two", "one * two"))
        self.assertEqual(self.runner().compile(planted.patches(self.root)), [])
        self.assertEqual(len(self.checks()), 2)

    def test_a_patch_that_doesnt_compile_is_named_and_its_neighbours_arent(self):
        self.patch("01-sum")
        self.patch("02-two", diff="""\

diff --git a/src/sums.rs b/src/sums.rs
--- a/src/sums.rs
+++ b/src/sums.rs
@@ -9,5 +9,6 @@
     #[test]
     fn it_adds() {}
     #[test]
     fn it_sleeps() {}
+    // BROKEN
 }
""")
        (problem,) = self.runner().compile(planted.patches(self.root))
        self.assertIn("02-two", problem)
        self.assertIn("E0425", problem)
        self.assert_nothing_left()


class ThisCheckoutTests(unittest.TestCase):
    """The real patches, against the tree they're in."""

    ROOT = Path(__file__).resolve().parents[2]

    def test_every_planted_bug_still_applies_and_names_a_real_test(self):
        self.assertEqual(planted.check(self.ROOT), [])

    def test_every_promise_todays_code_can_break_has_a_planted_bug(self):
        covered = {promise for path in planted.patches(self.ROOT) for promise in planted.parse(path).promises}
        # 6 and 12 need the format migration of #3411. Add its patches, then
        # empty this set.
        self.assertEqual(set(range(1, 14)) - covered, {6, 12})


if __name__ == "__main__":
    unittest.main()
