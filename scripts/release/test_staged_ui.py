"""Tests for the staged install's UI step (soak-coverage chunk H2):
staged_ui.py's screen text, missing names and source verdict, and that
staged/30-ui.sh drives each feature the way the plan says."""

import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

RELEASE = Path(__file__).resolve().parent
sys.path.insert(0, str(RELEASE))

import staged_ui  # noqa: E402

STEP = RELEASE / "staged" / "30-ui.sh"
COMMIT = "6c930754e4c0d8edccf2bd7850bc7fe81e85abec"
DIGEST = "sha256:3b25a3a0db33734c95e710567c62f907931938b86a5a42a36f08f9d147df9436"
CANDIDATE = {"commit": COMMIT, "source_digest": DIGEST, "version": "v0.3.5"}
NODES = [{"node_id": "node-1"}, {"node_id": "node-2"}, {"node_id": "node-3"}]


def version(**changes):
    data = {
        "commit": COMMIT,
        "digest": DIGEST,
        "dirty": False,
        "files": 2301,
        "cluster": {
            "state": "checked",
            "nodes": [{"node": n["node_id"], "matches": True, "commit": COMMIT} for n in NODES],
        },
    }
    data.update(changes)
    return {"ok": True, "data": data}


def grep(*paths):
    return {"ok": True, "data": {"matches": [{"path": path, "line": 1} for path in paths]}}


class ScreenTest(unittest.TestCase):
    def test_escapes_become_spaces_so_moved_text_stays_apart(self):
        raw = b"\x1b[?1049h\x1b[2;5Hfrontend\x1b[3;5Hnode-1\x1b[0m\x1b(B\x1b]0;title\x07end"
        text = staged_ui.screen(raw)
        self.assertNotIn("\x1b", text)
        self.assertIn("frontend", text)
        self.assertIn("node-1", text)
        self.assertNotIn("frontendnode-1", text.replace(" ", "x"))

    def test_a_name_a_redraw_wrote_in_pieces_reads_whole(self):
        # #2921: frame one writes rb-ec01-1 at row 2; frame two moves to row 2
        # col 1 and rewrites only the changed cells, skipping the unchanged
        # "e" at col 4, as ratatui does.
        raw = (b"\x1b[?1049h\x1b[2;1Hrb-ec01-1\x1b[3;1Hrb-ec01-2"
               b"\x1b[2;1Hrb-\x1b[2;5Hc01-3\x1b[?1049l")
        text = staged_ui.screen(raw)
        self.assertIn("rb-ec01-3", text)
        self.assertIn("rb-ec01-1", text)
        self.assertEqual(staged_ui.missing(text, [{"node_id": "rb-ec01-3"}], []), [])

    def test_bytes_that_are_not_utf8_do_not_stop_it(self):
        self.assertIn("ok", staged_ui.screen(b"\xffok"))


class MissingTest(unittest.TestCase):
    def test_nothing_is_missing_when_the_app_and_every_node_show(self):
        self.assertEqual(staged_ui.missing("frontend node-1 node-2 node-3", NODES, ["frontend"]), [])

    def test_names_each_word_and_node_the_screen_lacks(self):
        self.assertEqual(staged_ui.missing("node-1 node-3", NODES, ["frontend"]), ["frontend", "node-2"])

    def test_a_screen_that_drew_nothing_lacks_everything(self):
        self.assertEqual(len(staged_ui.missing("", NODES, ["frontend"])), 4)


class SourceVerdictTest(unittest.TestCase):
    def verdict(self, version_answer=None, grep_answer=None):
        return staged_ui.source_verdict(
            version_answer or version(), grep_answer or grep(staged_ui.GREP_FILE), CANDIDATE
        )

    def test_the_candidates_source_on_every_node_passes(self):
        ok, detail = self.verdict()
        self.assertTrue(ok, detail)
        self.assertIn("3 nodes match", detail)

    def test_another_commit_fails(self):
        ok, detail = self.verdict(version(commit="0" * 40))
        self.assertFalse(ok)
        self.assertIn("not the candidate's", detail)

    def test_another_source_digest_fails(self):
        self.assertFalse(self.verdict(version(digest="sha256:" + "0" * 64))[0])

    def test_a_dirty_tree_fails(self):
        self.assertFalse(self.verdict(version(dirty=True))[0])

    def test_a_node_on_other_source_fails_and_is_named(self):
        answer = version()
        answer["data"]["cluster"]["nodes"][1]["matches"] = False
        ok, detail = self.verdict(answer)
        self.assertFalse(ok)
        self.assertIn("node-2", detail)

    def test_a_cluster_it_could_not_check_fails(self):
        self.assertFalse(self.verdict(version(cluster={"state": "unreachable", "nodes": []}))[0])

    def test_a_grep_that_misses_the_dashboard_fails(self):
        self.assertFalse(self.verdict(grep_answer=grep("docs/manual/04_observability.md"))[0])

    def test_an_answer_that_is_not_ok_fails(self):
        self.assertFalse(self.verdict(version_answer={"ok": False, "error": {"code": "x"}})[0])

    def test_the_command_line_says_fail_for_an_empty_answer(self):
        with tempfile.TemporaryDirectory() as directory:
            paths = [Path(directory) / name for name in ("version.json", "grep.json", "candidate.json")]
            paths[0].write_text("")
            paths[1].write_text(json.dumps(grep(staged_ui.GREP_FILE)))
            paths[2].write_text(json.dumps(CANDIDATE))
            result = subprocess.run(
                [sys.executable, str(RELEASE / "staged_ui.py"), "source", *map(str, paths)],
                capture_output=True, text=True, check=True,
            )
        self.assertTrue(result.stdout.startswith("FAIL: unreadable answer"), result.stdout)


class StepFileTest(unittest.TestCase):
    """What 30-ui.sh runs, read from the file: the plan's rows for chunk H2."""

    source = STEP.read_text()

    def test_it_is_a_numbered_step_the_staged_install_sources(self):
        self.assertRegex(STEP.name, r"^[0-9][0-9]-[a-z-]+\.sh$")
        self.assertTrue(self.source.startswith("# shellcheck shell=bash"))

    def test_it_is_not_on_probation(self):
        self.assertNotIn("probation=true", self.source)

    def test_each_feature_gets_its_rows(self):
        for feature in ("Terminal UI", "Web dashboard", "Manual and source inside the binary"):
            self.assertIn(f"feature_check '{feature}'", self.source)

    def test_the_tui_runs_five_seconds_then_shows_apps_and_nodes_and_quits(self):
        keys = re.search(r"ui_terminal \"\$evidence/tui.raw\" '([^']*)' 'relish tui'", self.source)
        self.assertIsNotNone(keys)
        words = keys.group(1).split()
        self.assertEqual(words[0], "5")
        self.assertLess(words.index("a"), words.index("n"))
        self.assertEqual(words[-1], "q")
        self.assertIn("missing \"$evidence/tui.txt\" \"$evidence/ui-nodes.json\" frontend", self.source)

    def test_a_terminal_gets_a_size_before_the_program_draws(self):
        self.assertIn("stty rows 40 cols 160; exec", self.source)

    def test_the_dashboard_runs_without_a_browser_and_is_stopped(self):
        self.assertIn('"$relish" dashboard --no-open --port 0', self.source)
        self.assertLess(self.source.index('kill "$dashboard_pid"'), self.source.index("feature_check 'Web dashboard'"))
        self.assertIn("'open 303, page 200, apps 200, reused link 403'", self.source)
        self.assertIn("grep -q '\"resource\":\"app.frontend\"' \"$evidence/dashboard-apps.json\"", self.source)

    def test_the_manual_is_searched_then_quit(self):
        keys = re.search(r"ui_terminal \"\$evidence/manual.raw\" '([^']*)' 'relish manual'", self.source)
        self.assertIsNotNone(keys)
        words = keys.group(1).split()
        self.assertLess(words.index("/"), words.index("rollback"))
        self.assertEqual(words[-1], "q")

    def test_the_source_is_checked_against_the_candidate(self):
        self.assertIn("agent source version -o json", self.source)
        self.assertIn("agent source grep 'read-only browser session' -o json", self.source)
        self.assertIn('"$base_url/candidate.json"', self.source)

    def test_shell_syntax(self):
        subprocess.run(["bash", "-n", str(STEP)], check=True)

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck is not installed")
    def test_shellcheck_is_clean(self):
        result = subprocess.run(["shellcheck", "-x", str(STEP)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    unittest.main()


class InTerminalTest(unittest.TestCase):
    """qualify-staged-install.sh's in_terminal, the --agent path's pseudo-terminal."""

    def test_the_command_gets_a_window_it_can_draw_in(self):
        from test_soak_feature_layer import define, shell_functions

        with tempfile.TemporaryDirectory() as home:
            script = f"home={home}\n" + define(shell_functions("qualify-staged-install.sh"), "in_terminal")
            result = subprocess.run(
                ["bash", "-c", script + "in_terminal 'stty size'"],
                capture_output=True, text=True, check=True,
            )
        self.assertIn("40 160", result.stdout)
