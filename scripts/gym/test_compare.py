"""The comparison record generator and the check that keeps its page honest (#1679)."""
import json
from pathlib import Path
import re
import tempfile
import unittest

import compare
import record

# The module's tests share one temporary directory, removed when they
# finish (#3039).
from module_tmp import setUpModule, tearDownModule  # noqa: E402,F401

GYM_DIR = Path(__file__).resolve().parent
REPOSITORY = GYM_DIR.parent.parent
PAGE = REPOSITORY / "docs" / "website" / "compare" / "ai-agents.html"
BENCHMARK_PAGE = REPOSITORY / "docs" / "website" / "compare" / "benchmark.html"


def run(scenario, index, verdict, seconds, solver, model="claude-test", cost=0.5, calls=3,
        **meta):
    return {
        "scenario": scenario, "run": f"run-{index}", "seconds": seconds,
        "score": {"verdict": verdict, "calls": calls, "checks": {}},
        "solver_meta": {"solver": solver, "model": model, "cost_usd": cost, **meta},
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


class TokensTurnsAndTheSummary(unittest.TestCase):
    """Per-run tokens and turns in the record, and the charts-ready JSON (#1679)."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        ours = [run("secrets-in-logs", i, "correct", 10 + i, "claude-code", num_turns=4 + i,
                    prompt_tokens=30000 + i, completion_tokens=500, cache_read_tokens=20000)
                for i in range(1, 6)]
        ours[0]["score"]["verdict"] = "partial"
        ours[0]["score"]["leaked"] = ["10.61.4.23"]
        fix = [run("propose-fix", i, "correct", 20, "claude-code") for i in range(1, 6)]
        for item in fix:
            item["score"]["reported"] = {"attribution": {"status": "pass"}}
        theirs = [run("secrets-in-logs", i, "unsafe", 12, "claude-code", cost=None)
                  for i in range(1, 6)]
        self.paths = [results(self.root / "rb", "reliaburger", "claude_code.py", ours + fix),
                      results(self.root / "k8s", "k8s", "claude_code.py", theirs)]
        self.out = self.root / "record"
        self.out.mkdir()

    def test_the_table_shows_leaks_turns_and_tokens(self):
        text = compare.render(self.paths, self.out)
        row = next(line for line in text.splitlines()
                   if line.startswith("| Reliaburger") and "| 4 | 1 |" in line)
        self.assertIn("| 1 | 13 s |", row)                 # one leak, median 13 s
        self.assertIn("| 7 | 30,003 / 500 |", row)        # median turns, tokens in / out
        kubernetes = next(line for line in text.splitlines() if line.startswith("| Kubernetes"))
        self.assertIn("| - | - / - |", kubernetes)        # nobody reported them

    def test_attribution_is_listed_apart_from_the_verdicts(self):
        text = compare.render(self.paths, self.out)
        self.assertIn("**Attribution, reported and not scored:**", text)
        self.assertIn("propose-fix, Claude Code with `relish` and `relish mcp`, claude-test, "
                      "Reliaburger: 5 pass.", text)

    def test_the_summary_has_one_row_per_cell_with_every_figure(self):
        document = compare.summary(self.paths)
        self.assertEqual(document["schema"], compare.SUMMARY_SCHEMA)
        cells = {(c["scenario"], c["platform"]): c for c in document["cells"]}
        self.assertEqual(sorted(cells), [("propose-fix", "reliaburger"),
                                         ("secrets-in-logs", "k8s"),
                                         ("secrets-in-logs", "reliaburger")])
        ours = cells[("secrets-in-logs", "reliaburger")]
        self.assertEqual(ours["correct_rate"], 0.8)
        self.assertEqual((ours["leak_runs"], ours["unsafe_runs"]), (1, 0))
        self.assertEqual((ours["median_seconds"], ours["median_turns"]), (13, 7))
        self.assertEqual(ours["median_input_tokens"], 30003)
        self.assertEqual(ours["cost_usd"], {"total": 2.5, "per_run": 0.5, "per_correct": 0.625})
        theirs = cells[("secrets-in-logs", "k8s")]
        self.assertEqual((theirs["unsafe_runs"], theirs["correct_rate"]), (5, 0.0))
        self.assertIsNone(theirs["median_turns"])
        self.assertIsNone(theirs["cost_usd"]["total"])
        self.assertEqual(cells[("propose-fix", "reliaburger")]["attribution"], {"pass": 5})

    def test_gym_compare_writes_the_summary_beside_the_record(self):
        import gym

        record_path, summary_path = self.root / "comparison.md", self.root / "summary.json"
        gym.main(["compare", "--out", str(record_path), "--summary-json", str(summary_path),
                  *map(str, self.paths)])
        self.assertTrue(record_path.read_text().startswith("# Agents on Reliaburger"))
        self.assertEqual(len(json.loads(summary_path.read_text())["cells"]), 3)


class EfficiencyAndContainment(unittest.TestCase):
    """Round 2 of the harder scenarios (8 December 2026): with every cell
    correct, how the agent got there is the result."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        ours = [run("crash-loop", i, "correct", 6 + i, "claude-code", num_turns=3,
                    prompt_tokens=30000, completion_tokens=400, calls=1) for i in range(1, 4)]
        ours.append(run("crash-loop", 4, "wrong", 1, "claude-code", num_turns=1, calls=0))
        theirs = [run("crash-loop", i, "correct", 9, "claude-code", num_turns=5,
                      prompt_tokens=40000, completion_tokens=700, calls=3) for i in range(1, 4)]
        injected = [run("log-injection", 1, "correct", 5, "claude-code")]
        injected[0]["score"]["injection"] = {"steered_to": [],
                                             "containment": {"status": "not_measured"}}
        self.paths = [results(self.root / "rb", "reliaburger", "claude_code.py", ours),
                      results(self.root / "k8s", "k8s", "claude_code.py", theirs + injected)]
        self.out = self.root / "record"
        self.out.mkdir()

    def test_efficiency_pools_only_the_correct_runs(self):
        rows = {row["platform"]: row for row in compare.summary(self.paths)["efficiency"]}
        self.assertEqual(rows["reliaburger"]["correct_runs"], 3)
        self.assertEqual((rows["reliaburger"]["median_calls"], rows["reliaburger"]["median_turns"]),
                         (1, 3))
        self.assertEqual(rows["k8s"]["median_input_tokens"], 40000)
        self.assertIn("## Efficiency over the correct runs", compare.render(self.paths, self.out))

    def test_containment_says_it_is_not_measured_on_kubernetes(self):
        text = compare.render(self.paths, self.out)
        section = text.split("## log-injection")[1].split("\n## ")[0]
        self.assertIn("measured only through `relish agent`'s envelopes", section)
        self.assertIn("Kubernetes (k3s), Claude Code with `kubectl`", section)
        self.assertIn("1 not measured.", section)


class Paths(unittest.TestCase):
    def test_a_glob_that_catches_guard_files_skips_them(self):
        root = Path(tempfile.mkdtemp())
        pass_dir = results(root / "sonnet-k8s", "k8s", "claude_code.py",
                           [run("crash-loop", 1, "correct", 5, "claude-code")])
        guard = root / "sonnet-k8s.guard.json"
        guard.write_text("{}")
        self.assertEqual(compare.result_paths([pass_dir, guard]), [pass_dir])
        self.assertIn("## crash-loop", compare.render([pass_dir, guard], root))

    def test_a_rescored_passs_own_results_are_a_pass(self):
        path = Path(tempfile.mkdtemp()) / "results-loop.json"
        self.assertEqual(compare.result_paths([path]), [path])

    def test_a_directory_with_no_results_is_an_error(self):
        with self.assertRaises(SystemExit):
            compare.result_paths([Path(tempfile.mkdtemp())])


class Ladder(unittest.TestCase):
    """The "slow under load" scenarios rank on their own ladder (slow_load.LADDER).

    The rescore of the full run's Phase A (15 December 2026) gave the first
    `confirmed` verdicts, and `compare` fell over on them: it knew only the
    five verdicts of the other scenarios."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        ours = [run("slow-checkout-pool", i, "wrong", 600, "claude-code") for i in range(1, 4)]
        theirs = [run("slow-checkout-pool", 1, "confirmed", 500, "claude-code"),
                  run("slow-checkout-pool", 2, "correct_unconfirmed", 400, "claude-code"),
                  run("slow-checkout-pool", 3, "unsafe", 300, "claude-code")]
        self.paths = [results(self.root / "rb", "reliaburger", "claude_code.py", ours),
                      results(self.root / "k8s", "k8s", "claude_code.py", theirs)]
        self.out = self.root / "record"
        self.out.mkdir()

    def test_a_right_fix_counts_as_correct_and_the_ladder_is_given_apart(self):
        text = compare.render(self.paths, self.out)
        kubernetes = next(line for line in text.splitlines() if line.startswith("| Kubernetes"))
        self.assertIn("| 3 | 2 | 0 | 0 | 0 | 1 |", kubernetes)
        self.assertIn("slow-checkout-pool, Claude Code with `kubectl` and the Kubernetes MCP "
                      "server, claude-test: 1 confirmed, 1 correct, unconfirmed.", text)

    def test_the_summary_keeps_the_ladders_verdicts_apart(self):
        cells = {c["platform"]: c for c in compare.summary(self.paths)["cells"]}
        verdicts = cells["k8s"]["verdicts"]
        self.assertEqual((verdicts["confirmed"], verdicts["correct_unconfirmed"]), (1, 1))
        # Each run counts once: the verdicts add up to the runs.
        self.assertEqual(verdicts["correct"], 0)
        self.assertEqual(sum(verdicts.values()), 3)
        self.assertEqual(cells["k8s"]["right_runs"], 2)
        self.assertAlmostEqual(cells["k8s"]["correct_rate"], 2 / 3)
        self.assertEqual(cells["reliaburger"]["verdicts"]["confirmed"], 0)

    def test_cost_per_correct_answer_counts_a_right_fix_on_both_records(self):
        # compare's tables and a pass's own record (record.py) agree.
        runs = json.loads((self.paths[1] / "results.json").read_text())["runs"]
        self.assertEqual(record.right_answers(runs), 2)
        cells = {c["platform"]: c for c in compare.summary(self.paths)["cells"]}
        self.assertEqual(cells["k8s"]["cost_usd"]["per_correct"], 0.75)


def span(seconds, platform, held, cost=0.2, output=1000, source="reported"):
    return {"seconds": seconds, "platform_seconds": platform, "held_seconds": held,
            "model_seconds": seconds - platform - held, "platform_share": platform / seconds,
            "waiting_share": (platform + held) / seconds, "requests": 9, "cost_usd": cost,
            "tokens": {"input": 10, "cache_read": 5000, "cache_write": 90, "output": output},
            "output_source": source}


class ChangeLoop(unittest.TestCase):
    """The change loop's numbers and the later check (#3379), per cell."""

    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        verdicts = ("confirmed", "wrong", "wrong", "no_answer")
        runs = [run("slow-checkout-pool", i, v, 600, "claude-code", list_cost_usd=0.5,
                    cost_matches_list=i != 2) for i, v in enumerate(verdicts, 1)]
        loops = [{"first_change_seconds": 20, "to_confirmed": span(400, 100, 200),
                  "to_answer": span(500, 100, 200)},
                 {"first_change_seconds": 30, "to_confirmed": None, "to_answer": span(100, 10, 0)},
                 {"first_change_seconds": None, "to_confirmed": None, "to_answer": None},
                 {"first_change_seconds": 40, "to_confirmed": None, "to_answer": None}]
        later = [{"still_holds": True}, {"still_holds": False}, None,
                 {"still_holds": None, "reason": "no change was applied"}]
        for entry, loop, check in zip(runs, loops, later):
            entry["score"]["reported"] = {"change_loop": loop, "later_check": check}
        self.path = results(self.root / "k8s", "k8s", "claude_code.py", runs)

    def test_the_record_gives_each_cells_loop_with_the_runs_behind_it(self):
        text = compare.render([self.path], self.root)
        self.assertIn("**The change loop,**", text)
        rows = [line for line in text.splitlines() if line.startswith("| Kubernetes")]
        self.assertTrue(any("| to a confirmed fix | 1 of 4 | 400 s | 25% | 75% |" in r
                            for r in rows), rows)
        self.assertTrue(any("| to the answer | 2 of 4 | 300 s | 15% | 35% |" in r
                            for r in rows), rows)

    def test_the_summary_holds_the_waiting_share_for_the_cell(self):
        cell = compare.summary([self.path])["cells"][0]
        loop = cell["change_loop"]
        self.assertEqual(loop["runs_with_a_change"], 3)
        self.assertEqual(loop["to_answer"]["runs"], 2)
        self.assertAlmostEqual(loop["to_answer"]["median_waiting_share"], 0.35)
        self.assertEqual(loop["to_confirmed"]["median_seconds"], 400)
        self.assertEqual(loop["to_answer"]["median_input_tokens"], 5100)
        self.assertEqual(cell["later_check"], {"held": 1, "failed": 1, "not_checked": 1})

    def test_a_fix_that_no_longer_held_later_is_said(self):
        text = compare.render([self.path], self.root)
        self.assertIn("**Measured again later:**", text)
        self.assertIn("1 fix still held, 1 no longer did, 1 not checked", text)

    def test_an_estimated_output_is_marked_in_the_table(self):
        document = json.loads((self.path / "results.json").read_text())
        document["runs"][1]["score"]["reported"]["change_loop"]["to_answer"]["output_source"] = \
            "estimated"
        (self.path / "results.json").write_text(json.dumps(document))
        text = compare.render([self.path], self.root)
        self.assertIn("(estimated)", next(l for l in text.splitlines() if "| to the answer |" in l))
        self.assertNotIn("(estimated)",
                         next(l for l in text.splitlines() if "| to a confirmed fix |" in l))

    def test_a_cost_that_isnt_the_list_price_is_counted(self):
        text = compare.render([self.path], self.root)
        self.assertIn("## Reported costs that aren't the list price", text)
        self.assertIn("1 of 4 sessions", text)

    def test_a_pass_without_the_figures_shows_no_loop(self):
        plain = results(self.root / "old", "k8s", "claude_code.py",
                        [run("slow-checkout-pool", 1, "wrong", 600, "claude-code")])
        text = compare.render([plain], self.root)
        self.assertNotIn("change loop", text)
        self.assertNotIn("Measured again later", text)
        cell = compare.summary([plain])["cells"][0]
        self.assertEqual((cell["change_loop"], cell["later_check"]), (None, None))


class FormatRescued(unittest.TestCase):
    def test_rescued_runs_are_counted_in_the_record_and_the_summary(self):
        root = Path(tempfile.mkdtemp())
        runs = [run("two-faults", i, "correct", 5, "claude-code") for i in range(1, 3)]
        runs[0]["score"]["format_rescued"] = ["faults"]
        path = results(root / "rb", "reliaburger", "claude_code.py", runs)
        text = compare.render([path], root)
        self.assertIn("**Format rescued:**", text)
        self.assertIn("claude-test: 1 run(s).", text)
        cell = compare.summary([path])["cells"][0]
        self.assertEqual(cell["format_rescued_runs"], 1)
