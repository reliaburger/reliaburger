"""The proving-a-fix lane (qualify-agent-patch.sh) and its helper
agent_patch.py: the canned change, and how each `relish agent patch` answer
is judged."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import agent_patch

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
SCRIPT = HERE / "qualify-agent-patch.sh"
BUN = ROOT / "src" / "bin" / "bun.rs"
MARKER = "rb-agent-patch-0123abcd"


def envelope(data, ok=True, error=None):
    return json.dumps({"schema": "relish.agent/v2", "command": "agent patch", "ok": ok,
                       "data": data, "error": error, "next": [], "warnings": []})


class DiffTests(unittest.TestCase):
    def test_the_change_adds_one_line_after_diagnostics_start(self):
        diff = agent_patch.make_diff(BUN.read_text(), "src/bin/bun.rs", MARKER)
        added = [line for line in diff.splitlines() if line.startswith("+") and not line.startswith("+++")]
        removed = [line for line in diff.splitlines() if line.startswith("-") and not line.startswith("---")]
        self.assertEqual(len(added), 1)
        self.assertEqual(removed, [])
        self.assertIn(f'reliaburger::diag!("bun: {MARKER}");', added[0])
        self.assertIn("--- a/src/bin/bun.rs", diff)
        self.assertIn("+++ b/src/bin/bun.rs", diff)

    def test_the_diff_applies_with_git_apply(self):
        with tempfile.TemporaryDirectory() as directory:
            tree = Path(directory)
            (tree / "src" / "bin").mkdir(parents=True)
            (tree / "src" / "bin" / "bun.rs").write_text(BUN.read_text())
            (tree / "fix.diff").write_text(agent_patch.make_diff(BUN.read_text(), "src/bin/bun.rs", MARKER))
            result = subprocess.run(["git", "apply", "--check", "fix.diff"], cwd=tree,
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_source_without_the_anchor_is_refused_by_name(self):
        with self.assertRaisesRegex(ValueError, "diag::start"):
            agent_patch.make_diff("fn main() {}\n", "src/bin/bun.rs", MARKER)

    def test_the_marker_must_be_plain(self):
        with self.assertRaises(ValueError):
            agent_patch.make_diff(BUN.read_text(), "src/bin/bun.rs", 'x"); evil("')


class AnswerTests(unittest.TestCase):
    def test_init_needs_a_dir_and_a_branch(self):
        self.assertEqual(agent_patch.problems("init", envelope({"dir": "/w", "branch": "patch", "files": 10})), [])
        self.assertTrue(agent_patch.problems("init", envelope({}, ok=False, error={"code": "usage"})))

    def test_apply_must_have_changed_the_file(self):
        good = envelope({"checked_only": False, "files": [{"path": "src/bin/bun.rs", "status": "modified",
                                                            "hunks": [{"hunk": 1}]}]})
        self.assertEqual(agent_patch.problems("apply", good), [])
        self.assertTrue(agent_patch.problems("apply", envelope({"checked_only": True, "files": []})))

    def test_test_reads_data_ok_not_the_exit_code(self):
        self.assertEqual(agent_patch.problems("test", envelope({"ok": True, "passed": 1, "failed": 0})), [])
        self.assertEqual(agent_patch.problems("test", envelope({"ok": False, "passed": 3, "failed": 1,
                                                                 "failures": [{"name": "t"}]})),
                         ["data.ok is false: 3 passed, 1 failed"])
        self.assertEqual(agent_patch.problems("test", envelope({"ok": True, "passed": 0, "failed": 0})),
                         ["no test ran: the filter matched nothing"])

    def test_build_needs_bun_among_its_binaries(self):
        good = envelope({"ok": True, "binaries": [{"name": "bun"}, {"name": "relish"}], "errors": []})
        self.assertEqual(agent_patch.problems("build", good), [])
        self.assertEqual(agent_patch.problems("build", envelope({"ok": True, "binaries": [{"name": "relish"}]})),
                         ["no bun among the binaries"])
        self.assertTrue(agent_patch.problems("build", envelope({"ok": False, "binaries": [], "total_errors": 2})))

    def test_try_must_be_ready(self):
        self.assertEqual(agent_patch.problems("try", envelope({"ready": True, "home": "/h"})), [])
        self.assertEqual(agent_patch.problems("try", envelope({"ready": False, "home": "/h", "log_tail": "boom"})),
                         ["the throwaway cluster isn't ready: boom"])

    def test_diff_must_carry_the_marker(self):
        self.assertEqual(agent_patch.problems("diff", envelope({"diff": f"+ {MARKER}"}), MARKER), [])
        self.assertEqual(agent_patch.problems("diff", envelope({"diff": ""}), MARKER),
                         [f"the diff doesn't carry {MARKER}"])

    def test_destroy_must_remove_every_cluster(self):
        good = envelope({"clusters": [{"cluster": "c", "home": "/h", "removed": True}], "kept": ["/w"]})
        self.assertEqual(agent_patch.problems("destroy", good), [])
        bad = envelope({"clusters": [{"cluster": "c", "home": "/h", "removed": False, "reason": "busy"}]})
        self.assertEqual(agent_patch.problems("destroy", bad), ["c not removed: busy"])
        self.assertEqual(agent_patch.problems("destroy", envelope({"clusters": []})), ["no cluster to destroy"])

    def test_an_answer_that_isnt_an_envelope_is_a_problem(self):
        self.assertEqual(agent_patch.problems("init", "cargo: not found"), ["not a relish.agent envelope"])

    def test_get_reads_a_dotted_field(self):
        self.assertEqual(agent_patch.get(envelope({"home": "/h", "binaries": [{"name": "bun"}]}), "home"), "/h")


class ScriptTests(unittest.TestCase):
    def run_script(self, *arguments):
        environment = dict(os.environ, PATH="/usr/bin:/bin")
        return subprocess.run(["bash", str(SCRIPT), *arguments], capture_output=True, text=True,
                              env=environment, timeout=30)

    def test_it_refuses_without_a_quiet_host(self):
        result = self.run_script("--relish", "/bin/sh", "--record", "/tmp/rb-agent-patch-not-there.md")
        self.assertEqual(result.returncode, 2)
        self.assertIn("--quiet-host", result.stderr)

    def test_it_never_overwrites_a_record(self):
        with tempfile.NamedTemporaryFile(suffix=".md") as existing:
            result = self.run_script("--quiet-host", "--relish", "/bin/sh", "--record", existing.name)
        self.assertEqual(result.returncode, 2)
        self.assertIn("never overwritten", result.stderr)

    def test_it_builds_in_a_lima_home_of_its_own(self):
        # The build VM `relish agent patch build` makes on macOS is named
        # reliaburger-test: in the default LIMA_HOME that's the shared VM.
        script = SCRIPT.read_text()
        self.assertIn("export LIMA_HOME", script)
        self.assertIn("LIMA_HOME=$lima_home limactl delete --force reliaburger-test", script)

    def test_it_runs_every_patch_command(self):
        script = SCRIPT.read_text()
        for command in ("init", "apply", "test", "build", "try", "diff", "destroy"):
            self.assertIn(f'patch_step {command} ', script)

    def test_shellcheck_is_clean(self):
        shellcheck = subprocess.run(["sh", "-c", "command -v shellcheck"], capture_output=True, text=True)
        if shellcheck.returncode != 0:
            self.skipTest("shellcheck isn't installed")
        result = subprocess.run(["shellcheck", str(SCRIPT)], capture_output=True, text=True, cwd=HERE)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
