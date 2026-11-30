"""appliance_gate.py: a train's gate PR into main waits for the appliance's QEMU tests (#2484)."""
from pathlib import Path
import io
import json
import unittest
from unittest import mock

import appliance_gate as gate

REPO = Path(__file__).resolve().parents[2]
WORKFLOW = REPO / ".github" / "workflows" / "appliance.yml"


def run(run_id, status="completed", conclusion="success"):
    return {"id": run_id, "status": status, "conclusion": conclusion,
            "html_url": f"https://github.com/o/r/actions/runs/{run_id}"}


class Paths(unittest.TestCase):
    def test_the_patterns_are_appliance_ymls_pull_request_paths(self):
        patterns = gate.workflow_paths(WORKFLOW.read_text())
        for pattern in ("image/**", "src/**", "ebpf/**", "build.rs", "Cargo.lock"):
            self.assertIn(pattern, patterns)

    def test_all_of_src_is_one_entry_not_a_list_of_corners(self):
        # The image carries the PR's own bun, which links nearly all of src/,
        # so src/** replaced the narrower src/os, src/bun, ... entries.
        patterns = gate.workflow_paths(WORKFLOW.read_text())
        self.assertEqual([p for p in patterns if p.startswith("src/")], ["src/**"])

    def test_a_workflow_without_a_path_list_is_refused(self):
        with self.assertRaises(ValueError):
            gate.workflow_paths("on:\n  pull_request:\n    branches: [main]\njobs:\n")

    def test_a_negated_pattern_is_refused_rather_than_misread(self):
        text = 'on:\n  pull_request:\n    paths:\n      - "image/**"\n      - "!image/README.md"\njobs:\n'
        with self.assertRaises(ValueError):
            gate.workflow_paths(text)

    def test_double_star_crosses_directories_and_single_star_does_not(self):
        self.assertTrue(gate.matches("src/bun/api/os.rs", "src/bun/**"))
        self.assertTrue(gate.matches("image/tests/test_disk.py", "image/**"))
        self.assertFalse(gate.matches("src/bunny.rs", "src/bun/**"))
        self.assertTrue(gate.matches("src/os.rs", "src/*.rs"))
        self.assertFalse(gate.matches("src/bun/os.rs", "src/*.rs"))
        self.assertTrue(gate.matches("Cargo.lock", "Cargo.lock"))
        self.assertFalse(gate.matches("tests/Cargo.lock", "Cargo.lock"))

    def test_a_change_touches_the_appliance_when_any_file_matches(self):
        patterns = gate.workflow_paths(WORKFLOW.read_text())
        self.assertTrue(gate.touches(["docs/roadmap.md", "src/bun/api/os.rs"], patterns))
        self.assertTrue(gate.touches(["Cargo.toml"], patterns))
        self.assertFalse(gate.touches(["docs/roadmap.md", "tests/suite/main.rs"], patterns))
        self.assertFalse(gate.touches([], patterns))

    def test_any_code_bun_links_touches_the_appliance(self):
        # The image's bun is built from the whole crate, its eBPF programs
        # and build.rs, so a change to any of them can break what boots.
        patterns = gate.workflow_paths(WORKFLOW.read_text())
        for path in ("src/council/raft.rs", "src/mustard/gossip.rs", "src/main.rs",
                     "ebpf/onion_connect.bpf.c", "build.rs"):
            with self.subTest(path=path):
                self.assertTrue(gate.touches(["docs/roadmap.md", path], patterns))

    def test_the_touches_command_reads_files_from_stdin(self):
        out = io.StringIO()
        with mock.patch("sys.stdin", io.StringIO("docs/a.md\nsrc/os/update.rs\n")), \
                mock.patch("sys.stdout", out):
            self.assertEqual(gate.main(["touches", "--workflow", str(WORKFLOW)]), 0)
        self.assertEqual(out.getvalue().strip(), "true")


class Verdict(unittest.TestCase):
    def test_no_run_yet_means_wait(self):
        self.assertEqual(gate.verdict([])[0], "wait")

    def test_a_run_in_progress_means_wait(self):
        self.assertEqual(gate.verdict([run(1, status="in_progress", conclusion=None)])[0], "wait")

    def test_the_newest_run_decides(self):
        # A run cancelled when the PR went back to draft, then a new one on
        # the same commit once it was ready again.
        self.assertEqual(gate.verdict([run(1, conclusion="cancelled"), run(2)])[0], "pass")
        self.assertEqual(gate.verdict([run(2, conclusion="failure"), run(1)])[0], "fail")

    def test_anything_but_success_fails_and_names_the_run(self):
        for conclusion in ("failure", "cancelled", "skipped", "timed_out"):
            with self.subTest(conclusion=conclusion):
                state, message = gate.verdict([run(7, conclusion=conclusion)])
                self.assertEqual(state, "fail")
                self.assertIn("actions/runs/7", message)


class Wait(unittest.TestCase):
    def wait(self, answers, timeout_minutes=10, interval_seconds=60):
        calls, slept = [], []

        def fetch(repository, sha):
            calls.append((repository, sha))
            answer = answers[min(len(calls), len(answers)) - 1]
            if isinstance(answer, Exception):
                raise answer
            return answer

        clock = {"now": 0.0}

        def sleep(seconds):
            slept.append(seconds)
            clock["now"] += seconds

        with mock.patch("sys.stdout", io.StringIO()), mock.patch("sys.stderr", io.StringIO()):
            status = gate.wait("o/r", "abc", timeout_minutes, interval_seconds,
                               fetch=fetch, sleep=sleep, clock=lambda: clock["now"])
        return status, calls, slept

    def test_it_passes_once_the_run_succeeds(self):
        status, calls, slept = self.wait([[], [run(1, "in_progress", None)], [run(1)]])
        self.assertEqual(status, 0)
        self.assertEqual(len(calls), 3)
        self.assertEqual(slept, [60, 60])
        self.assertEqual(calls[0], ("o/r", "abc"))

    def test_it_fails_at_once_when_the_run_fails(self):
        status, calls, _ = self.wait([[run(1, conclusion="failure")]])
        self.assertEqual(status, 1)
        self.assertEqual(len(calls), 1)

    def test_it_gives_up_at_the_deadline(self):
        status, calls, _ = self.wait([[]], timeout_minutes=5)
        self.assertEqual(status, 1)
        self.assertEqual(len(calls), 6)

    def test_an_api_error_is_retried_not_trusted(self):
        status, _, _ = self.wait([RuntimeError("502"), [run(3)]])
        self.assertEqual(status, 0)


class Fetch(unittest.TestCase):
    def test_it_asks_for_this_commits_pull_request_runs_of_appliance_yml(self):
        answer = mock.Mock(stdout=json.dumps({"workflow_runs": [run(5)]}))
        with mock.patch("subprocess.run", return_value=answer) as called:
            self.assertEqual(gate.fetch_runs("o/r", "abc")[0]["id"], 5)
        command = called.call_args.args[0]
        self.assertEqual(command[:2], ["gh", "api"])
        self.assertIn("repos/o/r/actions/workflows/appliance.yml/runs?head_sha=abc&event=pull_request",
                      command[2])


if __name__ == "__main__":
    unittest.main()
