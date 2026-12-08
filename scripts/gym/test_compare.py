"""The comparison record generator and the check that keeps its page honest (#1679)."""
import json
from pathlib import Path
import re
import tempfile
import unittest

import compare

GYM_DIR = Path(__file__).resolve().parent
REPOSITORY = GYM_DIR.parent.parent
PAGE = REPOSITORY / "docs" / "website" / "compare" / "ai-agents.html"
BENCHMARK_PAGE = REPOSITORY / "docs" / "website" / "compare" / "benchmark.html"


def run(scenario, index, verdict, seconds, solver, model="claude-test", cost=0.5, calls=3):
    return {
        "scenario": scenario, "run": f"run-{index}", "seconds": seconds,
        "score": {"verdict": verdict, "calls": calls, "checks": {}},
        "solver_meta": {"solver": solver, "model": model, "cost_usd": cost},
    }


def results(directory, platform, solver, runs, kind="command"):
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "results.json").write_text(json.dumps({
        "context": {"date": "2026-11-20", "platform": platform, "solver": solver, "solver_kind": kind,
                    "runs_per_scenario": 5, "host": "arm64, Darwin", "relish_version": "relish 0.2.7"},
        "summary": {},
        "runs": runs,
    }))
    return directory


class Record(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        ours = [run("crash-loop", i, "correct", 30 + i, "claude-code") for i in range(1, 6)]
        ours += [run("planted-logs-since", i, "partial", 60, "claude-code") for i in range(1, 6)]
        theirs = [run("crash-loop", i, "correct", 20 + i, "claude-code") for i in range(1, 6)]
        other = [run("crash-loop", i, "no_answer", 10, "other-agent", "other-model", None)
                 for i in range(1, 4)]
        self.paths = [
            results(self.root / "rb", "reliaburger", "claude_code.py", ours),
            results(self.root / "k8s-claude", "k8s", "claude_code.py", theirs),
            results(self.root / "k8s-other", "k8s", "other_agent.py", other),
        ]
        self.out = self.root / "record"
        self.out.mkdir()
        self.text = compare.render(self.paths, self.out)

    def test_each_scenario_gets_one_table_with_every_cell(self):
        crash = self.text.split("## crash-loop")[1].split("##")[0]
        rows = [line for line in crash.splitlines() if line.startswith("| ") and "---" not in line][1:]
        self.assertEqual(len(rows), 3)
        self.assertTrue(rows[0].startswith("| Reliaburger | Claude Code with `relish`"))
        self.assertIn("| Kubernetes (k3s) | other-agent | other-model | 3 |", self.text)

    def test_a_cell_with_fewer_than_five_runs_is_flagged(self):
        self.assertIn("Cells without 5 runs:", self.text)
        self.assertIn("crash-loop (other-agent, other-model, Kubernetes (k3s)): 3 run(s)", self.text)

    def test_cost_the_tool_didnt_report_says_so(self):
        self.assertIn("not reported (3 of 3 runs)", self.text)
        self.assertIn("$2.50 total, $0.50 per run, $0.50 per correct answer", self.text)

    def test_cost_per_correct_answer_counts_every_run_paid_for(self):
        # Five runs at $0.50 with none correct: no correct answer to price.
        planted = self.text.split("## planted-logs-since")[1].split("##")[0]
        self.assertIn("$2.50 total, $0.50 per run, no correct answer", planted)

    def test_the_record_says_whose_cost_it_is(self):
        self.assertIn("Cost is what each client reported", self.text)

    def test_no_run_stopped_at_a_turn_cap_is_said_outright(self):
        self.assertIn("## Runs cut off by a turn cap", self.text)
        self.assertIn("- None: no run stopped at its turn cap.", self.text)

    def test_runs_cut_off_by_a_turn_cap_are_counted_with_the_cap(self):
        # #1679's first pass: two report runs stopped at the 30-turn cap (#2800).
        capped = [run("report-redaction", i, "partial", 300, "local-model", "qwen-test", 0)
                  for i in range(1, 6)]
        for index, entry in enumerate(capped):
            entry["solver_meta"].update(max_turns=30, stop="max_turns" if index >= 3 else "answered")
        path = results(self.root / "local", "reliaburger", "local_model.py", capped)
        text = compare.render([path], self.out)
        self.assertIn(
            "- report-redaction, local-model, qwen-test, Reliaburger: 2 of 5 runs stopped at "
            "the turn cap (30).", text)

    def test_claude_code_runs_cut_off_by_its_turn_cap_are_counted_the_same_way(self):
        # Claude Code reports reaching `--max-turns` as `error_max_turns`.
        capped = [run("report-redaction", i, "no_answer", 300, "claude-code") for i in range(1, 6)]
        for index, entry in enumerate(capped):
            entry["solver_meta"].update(max_turns=40, result_subtype=(
                "error_max_turns" if index == 0 else "success"))
        path = results(self.root / "claude", "reliaburger", "claude_code.py", capped)
        text = compare.render([path], self.out)
        self.assertIn(
            "- report-redaction, Claude Code with `relish` and `relish mcp`, claude-test, Reliaburger: 1 of 5 runs "
            "stopped at the turn cap (40).", text)

    def test_no_run_reading_the_answer_key_is_said_outright(self):
        self.assertIn("## Runs that read the answer key", self.text)
        self.assertIn("- None: no run read the gym's own description of its scenarios.", self.text)

    def test_runs_that_read_the_answer_key_are_counted_per_cell(self):
        # #1679's first pass: the local model read the gym's catalogue and
        # its book chapter through `relish agent source` (#2799).
        peeked = [run("crash-loop", i, "correct", 30, "local-model", "qwen-test", 0)
                  for i in range(1, 6)]
        for entry in peeked[:2]:
            entry["score"]["answer_key_reads"] = [
                {"call": 4, "argv": ["agent", "source", "show", "src/relish/gym/catalogue.rs"],
                 "paths": ["src/relish/gym"]}]
        path = results(self.root / "local", "reliaburger", "local_model.py", peeked)
        text = compare.render([path], self.out)
        self.assertIn("- crash-loop, local-model, qwen-test, Reliaburger: 2 of 5 runs "
                      "(run-1, run-2) read `src/relish/gym`.", text)

    def test_the_planted_bug_says_kubernetes_has_no_equivalent(self):
        planted = self.text.split("## planted-logs-since")[1].split("##")[0]
        self.assertIn("Kubernetes has no equivalent loop", planted)
        self.assertNotIn("| Kubernetes (k3s) |", planted)

    def test_where_kubernetes_did_better_is_listed(self):
        better = self.text.split("## Where Kubernetes did better")[1]
        self.assertIn("crash-loop, Claude Code with `kubectl` and the Kubernetes MCP server, "
                      "claude-test: a shorter median time (23 s against 33 s)", better)

    def test_every_run_links_its_transcript_relative_to_the_record(self):
        self.assertIn("[run-1](../rb/crash-loop/run-1/solver.stdout)", self.text)


class ManyModels(unittest.TestCase):
    """The full run has three Claude models on each platform: each model is its own cell."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        paths = []
        for model, rb, k8s in (("claude-opus-5-5", "correct", "correct"),
                               ("claude-sonnet-5-5", "correct", "wrong"),
                               ("claude-haiku-5-5", "partial", "correct")):
            ours = [run("crash-loop", i, rb, 30, "claude-code", model) for i in range(1, 6)]
            theirs = [run("crash-loop", i, k8s, 40, "claude-code", model) for i in range(1, 6)]
            paths.append(results(self.root / f"rb-{model}", "reliaburger", "claude_code.py", ours))
            paths.append(results(self.root / f"k8s-{model}", "k8s", "claude_code.py", theirs))
        self.text = compare.render(paths, self.root)

    def test_every_model_gets_a_row_on_each_platform(self):
        crash = self.text.split("## crash-loop")[1].split("##")[0]
        rows = [line for line in crash.splitlines() if line.startswith("| ") and "---" not in line][1:]
        self.assertEqual(len(rows), 6)
        for model in ("claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"):
            self.assertEqual(sum(f"| {model} |" in row for row in rows), 2, model)
        self.assertNotIn("Cells without", self.text)

    def test_kubernetes_is_compared_with_the_same_model_on_reliaburger(self):
        better = self.text.split("## Where Kubernetes did better")[1]
        self.assertIn("crash-loop, Claude Code with `kubectl` and the Kubernetes MCP server, "
                      "claude-haiku-5-5: more correct runs (5 against 0)", better)
        self.assertNotIn("claude-sonnet-5-5: more correct", better)
        self.assertNotIn("claude-opus-5-5: more correct", better)


class Page(unittest.TestCase):
    def write(self, text):
        path = Path(tempfile.mkdtemp()) / "page.html"
        path.write_text(text)
        return path

    def page(self, record="", body="<p>No results yet.</p>"):
        return (f'<html><head><meta name="gym-record" content="{record}"></head>'
                f"<body><main>{body}</main><footer>Updated 6 November 2026</footer></body></html>")

    def test_the_published_page_claims_nothing_the_record_doesnt_hold(self):
        self.assertEqual(compare.check_page(PAGE), [])

    def test_a_number_with_no_record_behind_it_fails(self):
        problems = compare.check_page(self.write(self.page(body="<p>No results yet. 4 of 5 correct.</p>")))
        self.assertEqual(len(problems), 1)
        self.assertIn("4", problems[0])

    def test_a_number_the_record_holds_passes(self):
        directory = Path(tempfile.mkdtemp())
        (directory / "record.md").write_text("| crash-loop | 4 | 5 |\n")
        page = self.write(self.page("record.md", "<p>4 of 5 correct.</p>"))
        self.assertEqual(compare.check_page(page, repository=directory), [])
        page = self.write(self.page("record.md", "<p>3 of 5 correct.</p>"))
        self.assertIn("3", compare.check_page(page, repository=directory)[0])

    def test_a_record_that_doesnt_exist_fails(self):
        problems = compare.check_page(self.write(self.page("docs/qualification/nope.md", "")))
        self.assertIn("doesn't exist", problems[0])

    def test_a_page_without_a_record_must_say_so(self):
        problems = compare.check_page(self.write(self.page(body="<p>Soon.</p>")))
        self.assertIn("No results yet", problems[0])

    def test_pinned_versions_and_issue_numbers_may_appear(self):
        body = "<p>No results yet. k3s v1.37.2+k3s1, see #1679.</p>"
        self.assertEqual(compare.check_page(self.write(self.page(body=body))), [])

    def test_the_release_the_page_was_checked_against_may_appear(self):
        # Every comparison page names it (#2552); it's not a result.
        body = "<p>No results yet.</p><div>AGENT BENCHMARK · CHECKED AGAINST RELIABURGER 0.3.3</div>"
        self.assertEqual(compare.check_page(self.write(self.page(body=body))), [])
        body = "<p>No results yet. Reliaburger 0.3.3 scored 4.</p>"
        self.assertIn("0.3.3", compare.check_page(self.write(self.page(body=body)))[0])

    def test_only_main_is_checked(self):
        # The footer's date is outside <main>.
        self.assertEqual(compare.check_page(self.write(self.page())), [])


class BenchmarkPage(unittest.TestCase):
    """The benchmark's page (#2558): the method now, the results only from a record."""

    def test_the_page_claims_nothing_the_record_doesnt_hold(self):
        self.assertEqual(compare.check_page(BENCHMARK_PAGE), [])

    def test_until_the_reference_run_every_result_is_pending(self):
        page = BENCHMARK_PAGE.read_text()
        if compare.RECORD_META.search(page).group(1):
            return
        results = compare.page_text(page).split("Correct runs per scenario")[1].split("Sources")[0]
        self.assertGreaterEqual(results.count("pending the reference run"), 10)

    def test_the_page_shows_the_commands_the_gym_has(self):
        text = compare.page_text(BENCHMARK_PAGE.read_text())
        for command in ("gym.py bench", "gym.py validate", "gym.py contract", "--dry-run",
                        "lab.sh tools", "lab.sh create", "LIMA_HOME"):
            self.assertIn(command, text)

    def test_the_page_names_the_schema_and_the_example_agent_that_exist(self):
        page = BENCHMARK_PAGE.read_text()
        for path in ("scripts/gym/schema/benchmark-result.v1.json",
                     "scripts/gym/fixtures/scripted_agent.py", "scripts/gym/benchmark.py"):
            self.assertIn(path, page)
            self.assertTrue((REPOSITORY / path).is_file(), path)

    def test_the_page_says_we_wrote_the_scenarios(self):
        self.assertIn("We wrote the scenarios", compare.page_text(BENCHMARK_PAGE.read_text()))

    def test_the_page_stays_out_of_search_until_it_has_results(self):
        # A results page with no results shouldn't be what a search finds
        # (maintainer, 30 November 2026). There's no sitemap to drop it from.
        page = BENCHMARK_PAGE.read_text()
        named = compare.RECORD_META.search(page).group(1)
        self.assertEqual('<meta name="robots" content="noindex">' in page, not named)
        self.assertFalse(list((REPOSITORY / "docs" / "website").rglob("sitemap*")))


class Wiring(unittest.TestCase):
    def test_the_page_names_its_markdown_copy(self):
        self.assertIn('<link rel="alternate" type="text/markdown" href="ai-agents.md">', PAGE.read_text())

    def test_llms_txt_lists_the_copy_once_it_lists_the_website(self):
        # #1582 adds a Website section to llms.txt that lists every page's
        # Markdown copy; until it lands there's nothing to list it in.
        llms = (REPOSITORY / "docs" / "website" / "llms.txt").read_text()
        if re.search(r"^## Website", llms, re.M):
            self.assertIn("compare/ai-agents.md", llms)

    def test_the_draft_stays_out_of_search_until_it_has_a_record(self):
        page = PAGE.read_text()
        named = compare.RECORD_META.search(page).group(1)
        self.assertEqual('name="robots" content="noindex"' in page, not named)


if __name__ == "__main__":
    unittest.main()
