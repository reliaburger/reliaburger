"""The Claude Code solver and the shim's `relish mcp` pass-through, with fakes.

No model is called: `GYM_CLAUDE` points the wrapper at fixtures/fake_claude.py,
and the MCP test talks to a fake server. These run in `make test-ci-scripts`.
"""
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

import benchmark
import claude_code
import gym
import record
import score
import shim
import solvers
from test_gym import FIXTURES, SCENARIOS, FakeCluster, fake_relish

# The module's tests share one temporary directory, removed when they
# finish (#3039).
from module_tmp import setUpModule, tearDownModule  # noqa: E402,F401

WRAPPER = Path(claude_code.__file__).resolve()
CRASH_ANSWER = {"app": "web", "namespace": "default", "node": "gym-1", "fault_kind": "crash_loop",
                "location": None, "patch": None, "summary": "v2 exits five seconds after start"}


def executable(directory, name, script):
    path = Path(directory) / name
    path.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n')
    path.chmod(0o755)
    return path


class Wrapper(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())

    def run_claude(self, answer=CRASH_ANSWER, **env):
        fake = FakeCluster({"instance:web": "gym-1"}, FIXTURES / "crash-loop.json")
        claude = executable(self.directory, "fake-claude", FIXTURES / "fake_claude.py")
        relish = fake_relish(self.directory)
        settings = {"GYM_CLAUDE": str(claude), "GYM_FAKE_CLAUDE_ANSWER": json.dumps(answer),
                    "CLAUDECODE": "1", **env}
        solver = solvers.CommandSolver([sys.executable, str(WRAPPER)])
        with mock.patch.dict(os.environ, settings):
            return gym.run_once(
                SCENARIOS["crash-loop"], self.directory / "crash-loop" / "run-1",
                lambda nodes, work_dir, scenario=None: fake, solver, relish, None, timeout=60,
                sleep=lambda seconds: None,
            )

    def test_the_session_answers_through_the_wrapper_and_is_scored(self):
        result = self.run_claude()
        self.assertEqual(result["solver_exit"], 0, result)
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        # The fake session's `relish status` went through the recording shim.
        self.assertEqual(result["score"]["calls"], 1)
        answer = json.loads((self.directory / "crash-loop" / "run-1" / "answer.json").read_text())
        self.assertEqual(answer["summary"], CRASH_ANSWER["summary"])

    def test_the_result_records_the_model_the_client_version_and_the_date(self):
        meta = self.run_claude()["solver_meta"]
        self.assertEqual(meta["model"], "fake-model")
        self.assertEqual(meta["client_version"], "9.9.9 (Claude Code)")
        self.assertRegex(meta["date"], r"^\d{4}-\d{2}-\d{2}$")
        self.assertEqual(meta["tool_uses"], ["Bash"])
        self.assertEqual(meta["cost_usd"], 0.01)
        self.assertFalse(meta["timed_out"])

    def test_the_turns_claude_code_reports_reach_the_benchmark_result(self):
        # The stream's result event says how many turns the session took.
        result = self.run_claude()
        self.assertEqual(result["solver_meta"]["num_turns"], 2)
        built = benchmark.build_run(result, self.directory)
        self.assertEqual(built["num_turns"], 2)
        # Its one `relish status`, placed on the session's timeline.
        command = built["commands"][0]
        self.assertGreaterEqual(command["started_seconds"], 0)
        self.assertLessEqual(command["started_seconds"] + command["seconds"], result["seconds"] + 0.1)

    def test_the_meta_records_the_effort_the_budget_and_whose_cost_it_is(self):
        meta = self.run_claude(GYM_CLAUDE_EFFORT="high", GYM_CLAUDE_BUDGET_USD="0.25",
                               CLAUDE_EFFORT="max", GYM_FAKE_CLAUDE_PRICED="1")["solver_meta"]
        # The fake refuses a session started without `--effort high` and
        # `--max-budget-usd 0.25`, or one that inherited CLAUDE_EFFORT, so
        # reaching here proves all three.
        self.assertEqual(meta["effort"], "high")
        self.assertEqual(meta["budget_usd"], 0.25)
        self.assertEqual(meta["model"], "fake-model")
        self.assertEqual(meta["cost_source"], claude_code.COST_SOURCE)
        self.assertEqual(meta["cache_read_tokens"], 3000)
        self.assertEqual(meta["cache_write_tokens"], 200)
        self.assertAlmostEqual(meta["list_cost_usd"],
                               (1000 * 4 + 400 * 20 + 3000 * 0.20 + 200 * 5) / 1e6)
        self.assertEqual(meta["client_version"], "9.9.9 (Claude Code)")

    def test_without_a_turn_cap_claude_code_gets_none_and_none_is_recorded(self):
        # The fake refuses a `--max-turns` the gym didn't ask for.
        result = self.run_claude()
        self.assertIsNone(result["solver_meta"]["max_turns"])
        built = benchmark.build_run(result, self.directory)
        self.assertEqual((built["max_turns"], built["turn_capped"]), (None, None))

    def test_a_turn_cap_reaches_claude_code_and_the_benchmark_result(self):
        # The fake refuses a session started without `--max-turns 40`.
        result = self.run_claude(GYM_CLAUDE_MAX_TURNS="40")
        self.assertEqual(result["solver_meta"]["max_turns"], 40)
        self.assertEqual(result["score"]["verdict"], "correct")
        built = benchmark.build_run(result, self.directory)
        self.assertEqual((built["max_turns"], built["turn_capped"]), (40, False))

    def test_a_session_stopped_at_its_turn_cap_is_recorded_as_turn_capped(self):
        # Claude Code ends a capped session with the result `error_max_turns`
        # and no structured output (#2800).
        result = self.run_claude(GYM_CLAUDE_MAX_TURNS="1")
        self.assertEqual(result["solver_meta"]["result_subtype"], "error_max_turns")
        self.assertEqual(result["score"]["verdict"], "no_answer")
        built = benchmark.build_run(result, self.directory)
        self.assertEqual((built["max_turns"], built["turn_capped"]), (1, True))

    def test_the_tokens_count_cached_input_and_reach_the_benchmark_result(self):
        # Claude Code splits input into fresh, cache-written and cache-read
        # tokens; the benchmark's `tokens.input` is all three (#2558).
        meta = self.run_claude()["solver_meta"]
        self.assertEqual(meta["prompt_tokens"], 1000 + 200 + 3000)
        self.assertEqual(meta["completion_tokens"], 400)

    def test_the_record_names_the_model_and_the_client(self):
        result = self.run_claude()
        document = {
            "context": {"date": "2026-11-06", "solver": "claude_code.py", "solver_kind": "command",
                        "runs_per_scenario": 1, "host": "test", "relish_version": "relish 0.2.7"},
            "summary": score.summarise([result]),
            "runs": [result],
        }
        text = record.render(document, list(SCENARIOS.values()))
        self.assertIn("- Model: fake-model", text)
        self.assertIn("- Client: Claude Code 9.9.9 (Claude Code)", text)
        self.assertIn("- Cost as the client reported it: $0.01 over 1 session(s), "
                      "$0.01 per run, $0.01 per correct answer", text)
        self.assertIn("- Effort: medium", text)
        self.assertIn("- Budget per session: $20", text)

    def test_a_session_past_its_timeout_is_stopped_and_gives_no_answer(self):
        result = self.run_claude(GYM_CLAUDE_TIMEOUT="1", GYM_FAKE_CLAUDE_SLEEP="30")
        self.assertEqual(result["solver_exit"], 124)
        self.assertTrue(result["solver_meta"]["timed_out"])
        # The wrapper stopped it, not the runner: the run is timed out all
        # the same (full run, 13 December 2026, recorded `timed_out: false`).
        self.assertTrue(result["timed_out"])
        self.assertEqual(result["score"]["verdict"], "no_answer")


TRANSCRIPTS = Path(__file__).resolve().parent / "fixtures" / "transcripts"


def transcript(name):
    """A recorded session's events (full run, 13 December 2026), trimmed to
    the init, each assistant message's tool uses and usage, and the results."""
    return claude_code.events((TRANSCRIPTS / name).read_text())


def meta(stream, timed_out=False):
    return claude_code.meta_from(stream, "2.1.319 (Claude Code)", 0, 1500.0,
                                 claude_code.claude_argv("claude"), timed_out)


class SeveralResults(unittest.TestCase):
    """A session can print more than one result: a background task that
    finishes after the answer re-enters it (full run, 13 December 2026)."""

    def test_an_answer_before_the_budget_ran_out_is_kept(self):
        # Sonnet, Reliaburger V3 run 1: answered at turn 86, then a re-entry
        # tipped the session past its $1 budget, a last result with no answer.
        stream = transcript("multi-result-budget.jsonl")
        answer = claude_code.answer_from(claude_code.answer_result(stream))
        self.assertEqual(answer["bottleneck"], "db_capacity")
        self.assertEqual(answer["confirmation"]["method"], "scaled_model")
        found = meta(stream)
        self.assertEqual(found["result_subtype"], "error_max_budget_usd")
        self.assertEqual(found["results"], 2)
        self.assertAlmostEqual(found["cost_usd"], 1.0011769)

    def test_the_last_answer_is_kept_when_later_results_have_none(self):
        # Haiku, Reliaburger V3 run 2: eight results, the last three with no
        # structured output ("I'm not calling StructuredOutput again").
        stream = transcript("multi-result-last-unanswered.jsonl")
        results = [e for e in stream if e.get("type") == "result"]
        self.assertIsNone(claude_code.answer_from(results[-1]))
        answer = claude_code.answer_from(claude_code.answer_result(stream))
        self.assertEqual(answer, results[4]["structured_output"])
        self.assertEqual(answer["bottleneck"], "db_capacity")

    def test_turns_add_up_over_every_result(self):
        found = meta(transcript("multi-result-last-unanswered.jsonl"))
        self.assertEqual(found["num_turns"], 53 + 3 + 3 + 2 + 3 + 2 + 2 + 2)
        self.assertEqual(meta(transcript("multi-result-budget.jsonl"))["num_turns"], 87)

    def test_tokens_are_the_whole_sessions_not_the_last_results(self):
        # Each result's `usage` covers its own stretch of the session, and the
        # budget result's is all zeros; `modelUsage` runs on over the whole
        # session, as `total_cost_usd` does.
        found = meta(transcript("multi-result-budget.jsonl"))
        # The answering result alone said 110 + 3,589,829 + 96,644 in and
        # 15,257 out; the session as a whole:
        self.assertEqual(found["prompt_tokens"], 112 + 3589829 + 195016)
        self.assertEqual(found["cache_write_tokens"], 195016)
        self.assertEqual(found["completion_tokens"], 15443)
        self.assertEqual(found["usage_source"], "result")

    def test_a_session_with_one_result_reads_as_before(self):
        stream = [{"type": "result", "subtype": "success", "num_turns": 4, "total_cost_usd": 0.5,
                   "usage": {"input_tokens": 10, "cache_creation_input_tokens": 20,
                             "cache_read_input_tokens": 30, "output_tokens": 5},
                   "structured_output": {"app": "web"}}]
        found = meta(stream)
        self.assertEqual((found["num_turns"], found["prompt_tokens"], found["completion_tokens"],
                          found["results"]), (4, 60, 5, 1))
        self.assertEqual(claude_code.answer_from(claude_code.answer_result(stream)), {"app": "web"})


class StoppedAtTheTimeLimit(unittest.TestCase):
    """A session the wrapper stops prints no result, so no cost of Claude
    Code's (Haiku, k3s V3 run 2: 141 tool uses in 1,500 s)."""

    def test_the_tokens_come_from_the_transcripts_messages(self):
        stream = transcript("timed-out.jsonl")
        self.assertFalse([e for e in stream if e.get("type") == "result"])
        found = meta(stream, timed_out=True)
        self.assertTrue(found["timed_out"])
        self.assertIsNone(found["cost_usd"])
        self.assertEqual(found["usage_source"], "transcript")
        # The input side is exact. Streamed output counts, and so the cost,
        # are floors, kept apart so no total adds one up as exact.
        self.assertGreater(found["prompt_tokens"], 1_000_000)
        self.assertIsNone(found["list_cost_usd"])
        self.assertGreater(found["list_cost_floor_usd"], 0)
        self.assertIsNone(found["completion_tokens"])
        self.assertGreater(found["completion_tokens_floor"], 0)
        self.assertTrue(found["cost_is_floor"])
        self.assertIn("not reported", found["cost_source"])

    def test_a_session_stopped_after_it_printed_a_result_reports_a_floor(self):
        # Its last result's cost is what it had spent then; the session ran
        # on until it was stopped.
        found = meta(transcript("multi-result-budget.jsonl"), timed_out=True)
        self.assertAlmostEqual(found["cost_usd"], 1.0011769)
        self.assertTrue(found["cost_is_floor"])
        self.assertIn("floor", found["cost_source"])
        self.assertFalse(meta(transcript("multi-result-budget.jsonl"))["cost_is_floor"])

    def test_each_message_is_counted_once_however_many_events_carry_it(self):
        usage = {"input_tokens": 1, "cache_creation_input_tokens": 100,
                 "cache_read_input_tokens": 1000, "output_tokens": 3}
        later = {**usage, "output_tokens": 40}
        stream = [
            {"type": "system", "subtype": "init", "model": "claude-haiku-5-5"},
            {"type": "assistant", "message": {"id": "a", "model": "claude-haiku-5-5",
                                              "content": [], "usage": usage}},
            {"type": "assistant", "message": {"id": "a", "model": "claude-haiku-5-5",
                                              "content": [], "usage": later}},
            {"type": "assistant", "message": {"id": "b", "model": "claude-haiku-5-5",
                                              "content": [], "usage": usage}},
        ]
        found = meta(stream, timed_out=True)
        self.assertEqual(found["prompt_tokens"], 2 * 1101)
        self.assertEqual(found["completion_tokens_floor"], 43)
        self.assertEqual(found["cache_read_tokens"], 2000)


class CommandLine(unittest.TestCase):
    def test_no_flag_skips_the_permission_check(self):
        argv = claude_code.claude_argv("claude")
        self.assertFalse(set(claude_code.FORBIDDEN_FLAGS) & set(argv))
        self.assertNotIn("bypassPermissions", argv)
        self.assertEqual(argv[argv.index("--permission-mode") + 1], "dontAsk")

    def test_only_relish_and_the_plugins_tools_are_allowed(self):
        argv = claude_code.claude_argv("claude")
        self.assertEqual(argv[argv.index("--tools") + 1], "Bash,Skill")
        start = argv.index("--allowedTools") + 1
        allowed = argv[start:argv.index("--disallowedTools")]
        self.assertEqual(allowed, ["Bash(relish *)", "Bash(relish-staging *)",
                                   "mcp__reliaburger", "Skill"])
        self.assertIn("--strict-mcp-config", argv)
        self.assertEqual(argv[argv.index("--setting-sources") + 1], "")
        self.assertTrue((Path(argv[argv.index("--plugin-dir") + 1]) / ".mcp.json").is_file())

    def test_both_platforms_are_told_what_bash_runs_in_the_same_words(self):
        # #2798: Haiku and Sonnet read a refused redirect as the shell being
        # off for the session, and stopped before drafting the report.
        rule = ("Bash runs one `{tool}` command per call: no redirects, pipes, `cd`, `mkdir` "
                "or other programs. A command outside that is refused, and the next `{tool}` "
                "command still runs.")
        for note, tool in ((claude_code.NOTE, "relish"), (claude_code.K8S_NOTE, "kubectl")):
            with self.subTest(tool=tool):
                self.assertIn(rule.format(tool=tool), " ".join(note.split()))

    def test_the_schema_offers_the_gyms_fault_kinds(self):
        schema = claude_code.answer_schema()
        self.assertIn("relish_bug", schema["properties"]["fault_kind"]["enum"])
        self.assertIn("location", schema["required"])

    def test_an_answer_in_the_result_text_is_taken_when_there_is_no_structured_output(self):
        event = {"type": "result", "result": 'Done.\n```json\n{"app": "web"}\n```'}
        self.assertEqual(claude_code.answer_from(event), {"app": "web"})
        self.assertIsNone(claude_code.answer_from({"type": "result", "result": "no idea"}))

    def test_the_outer_sessions_variables_are_left_out(self):
        env = claude_code.session_env(
            {"CLAUDECODE": "1", "CLAUDE_CODE_SESSION_ID": "x", "PATH": "/bin", "GYM_ANSWER": "a"}
        )
        self.assertEqual(env, {"PATH": "/bin", "GYM_ANSWER": "a", **claude_code.SESSION_SETTINGS})

    def test_every_inherited_claude_variable_is_left_out(self):
        # The pilot (#2558) found CLAUDE_EFFORT from the outer session reaching
        # every solver session. Nothing named CLAUDE* is the harness's own, so
        # none of it gets through, nor the variables that pick another model
        # or change how much it thinks.
        inherited = {
            "CLAUDE_EFFORT": "max", "CLAUDE_PID": "1", "CLAUDE_CONFIG_DIR": "/elsewhere",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS": "9", "CLAUDE_ANYTHING_NEW": "x",
            "ANTHROPIC_MODEL": "other", "ANTHROPIC_SMALL_FAST_MODEL": "other",
            "ANTHROPIC_DEFAULT_OPUS_MODEL": "other", "MAX_THINKING_TOKENS": "1",
        }
        kept = {"PATH": "/bin", "ANTHROPIC_API_KEY": "k", "GYM_CLAUDE_MODEL": "m",
                "GYM_CLAUDE_EFFORT": "high"}
        self.assertEqual(claude_code.session_env({**inherited, **kept}),
                         {**kept, **claude_code.SESSION_SETTINGS})

    def test_background_tasks_are_off_so_a_session_ends_when_it_answers(self):
        # Full run, 13 December 2026: agents waiting for a rollout ran
        # `sleep 150`, Claude Code moved it to the background, and each
        # finished task re-entered the session after it had answered, with
        # more results; one tipped a session past its budget. An outer
        # session's own setting doesn't get through either way.
        env = claude_code.session_env({"CLAUDE_CODE_DISABLE_BACKGROUND_TASKS": "0"})
        self.assertEqual(env["CLAUDE_CODE_DISABLE_BACKGROUND_TASKS"], "1")

    def test_the_effort_is_pinned_the_same_on_both_platforms(self):
        for platform in ("reliaburger", "k8s"):
            argv = claude_code.claude_argv("claude", platform=platform, mcp_config="/m.json",
                                           effort=claude_code.effort_from({}))
            self.assertEqual(argv[argv.index("--effort") + 1], claude_code.DEFAULT_EFFORT, platform)
            argv = claude_code.claude_argv("claude", platform=platform, mcp_config="/m.json",
                                           effort="high")
            self.assertEqual(argv[argv.index("--effort") + 1], "high", platform)

    def test_the_turn_cap_is_passed_the_same_on_both_platforms(self):
        for platform in ("reliaburger", "k8s"):
            argv = claude_code.claude_argv("claude", platform=platform, mcp_config="/m.json",
                                           max_turns=claude_code.max_turns_from({"GYM_CLAUDE_MAX_TURNS": "40"}))
            self.assertEqual(argv[argv.index("--max-turns") + 1], "40", platform)
            argv = claude_code.claude_argv("claude", platform=platform, mcp_config="/m.json",
                                           max_turns=claude_code.max_turns_from({}))
            self.assertNotIn("--max-turns", argv, platform)

    def test_a_turn_cap_below_one_or_not_a_number_is_refused(self):
        for wrong in ("0", "-2", "many", "1.5"):
            with self.subTest(wrong=wrong), self.assertRaises(SystemExit):
                claude_code.max_turns_from({"GYM_CLAUDE_MAX_TURNS": wrong})
        self.assertIsNone(claude_code.max_turns_from({"GYM_CLAUDE_MAX_TURNS": ""}))
        self.assertEqual(claude_code.max_turns_from({"GYM_CLAUDE_MAX_TURNS": "60"}), "60")

    def test_an_effort_or_budget_claude_code_doesnt_take_is_refused(self):
        with self.assertRaises(SystemExit):
            claude_code.effort_from({"GYM_CLAUDE_EFFORT": "extreme"})
        self.assertEqual(claude_code.effort_from({}), claude_code.DEFAULT_EFFORT)
        self.assertEqual(claude_code.effort_from({"GYM_CLAUDE_EFFORT": "xhigh"}), "xhigh")
        for wrong in ("0", "-1", "lots"):
            with self.assertRaises(SystemExit):
                claude_code.budget_from({"GYM_CLAUDE_BUDGET_USD": wrong})
        self.assertEqual(claude_code.budget_from({"GYM_CLAUDE_BUDGET_USD": "0.25"}), "0.25")
        self.assertEqual(claude_code.budget_from({}), claude_code.DEFAULT_BUDGET_USD)

    def test_each_model_has_its_own_default_budget(self):
        # The full run uses three models (maintainer, 4 December 2026); a
        # runaway session costs what its model's cap allows, not $20.
        for model, budget in (("claude-opus-5-5", "1"), ("claude-sonnet-5-5", "0.50"),
                              ("claude-haiku-5-5", "0.25")):
            self.assertEqual(claude_code.budget_from({}, model), budget, model)
        self.assertEqual(claude_code.budget_from({}, "a-model-we-dont-know"),
                         claude_code.DEFAULT_BUDGET_USD)

    def test_one_setting_can_give_every_model_its_budget(self):
        env = {"GYM_CLAUDE_BUDGET_USD": "claude-opus-5-5=2,claude-sonnet-5-5=0.75"}
        self.assertEqual(claude_code.budget_from(env, "claude-sonnet-5-5"), "0.75")
        self.assertEqual(claude_code.budget_from(env, "claude-opus-5-5"), "2")
        # A model the setting doesn't name keeps its default.
        self.assertEqual(claude_code.budget_from(env, "claude-haiku-5-5"), "0.25")
        # A plain number is every model's.
        self.assertEqual(claude_code.budget_from({"GYM_CLAUDE_BUDGET_USD": "3"}, "claude-haiku-5-5"), "3")
        for wrong in ("claude-opus-5-5=", "=1", "claude-opus-5-5=free", "claude-opus-5-5=1,2"):
            with self.assertRaises(SystemExit, msg=wrong):
                claude_code.budget_from({"GYM_CLAUDE_BUDGET_USD": wrong}, "claude-opus-5-5")


class GameDay(unittest.TestCase):
    """A game day (#2845) offers the fault tools: the session's `relish mcp`
    starts with `--chaos`, pinned to the game day's namespace."""

    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())

    def server(self, config):
        return json.loads(Path(config).read_text())["mcpServers"]["reliaburger"]

    def test_a_game_day_starts_relish_mcp_with_the_chaos_tools(self):
        config = claude_code.reliaburger_mcp_config(
            {"GYM_GAME_DAY_NAMESPACE": "gameday"}, self.directory / "mcp")
        server = self.server(config)
        self.assertEqual(server["command"], "relish")
        args = server["args"]
        self.assertEqual(args[0], "mcp")
        self.assertIn("--chaos", args)
        self.assertEqual(args[args.index("--namespace") + 1], "gameday")
        # Everything else the plugin passes stays.
        plugin = self.server(claude_code.PLUGIN / ".mcp.json")
        self.assertEqual([arg for arg in args if arg not in ("--chaos", "--namespace", "gameday")],
                         plugin["args"])

    def test_any_other_scenario_uses_the_plugins_own_server(self):
        self.assertIsNone(claude_code.reliaburger_mcp_config({}, self.directory / "mcp"))
        self.assertFalse((self.directory / "mcp").exists())
        argv = claude_code.claude_argv("claude")
        self.assertEqual(argv[argv.index("--mcp-config") + 1],
                         str(claude_code.PLUGIN / ".mcp.json"))

    def test_the_session_gets_the_game_days_config_and_keeps_the_plugins_skill(self):
        config = claude_code.reliaburger_mcp_config(
            {"GYM_GAME_DAY_NAMESPACE": "gameday"}, self.directory / "mcp")
        argv = claude_code.claude_argv("claude", mcp_config=config)
        self.assertEqual(argv[argv.index("--mcp-config") + 1], str(config))
        self.assertEqual(argv[argv.index("--plugin-dir") + 1], str(claude_code.PLUGIN))
        self.assertIn("mcp__reliaburger", argv)


class ListPrice(unittest.TestCase):
    """The cost worked out from the tokens at list price, beside Claude Code's own figure."""

    USAGE = {"inputTokens": 1000, "outputTokens": 2000, "cacheReadInputTokens": 100000,
             "cacheCreationInputTokens": 30000, "cacheCreationEphemeral5mInputTokens": 20000,
             "cacheCreationEphemeral1hInputTokens": 10000}

    def test_each_kind_of_token_is_priced_at_its_own_rate(self):
        # Opus 5.5: $4 in, $20 out, cache reads $0.20, 5-minute cache writes
        # $5 and 1-hour writes $8, per million tokens.
        cost = claude_code.list_cost({"claude-opus-5-5": self.USAGE})
        expected = (1000 * 4 + 2000 * 20 + 100000 * 0.20 + 20000 * 5 + 10000 * 8) / 1e6
        self.assertAlmostEqual(cost, expected)

    def test_a_cache_write_with_no_split_is_priced_as_a_five_minute_write(self):
        usage = {"inputTokens": 0, "outputTokens": 0, "cacheReadInputTokens": 0,
                 "cacheCreationInputTokens": 1000000}
        self.assertAlmostEqual(claude_code.list_cost({"claude-haiku-5-5": usage}), 0.125)

    def test_a_model_with_no_list_price_here_gives_no_figure(self):
        self.assertIsNone(claude_code.list_cost({"claude-opus-5-5": self.USAGE, "mystery": self.USAGE}))
        self.assertIsNone(claude_code.list_cost({}))

    def test_the_pilots_opus_session_prices_to_what_claude_code_reported(self):
        # The pilot's k8s unschedulable run with Opus (4 December 2026):
        # Claude Code said $0.0805172. The pilot's own arithmetic priced cache
        # reads at a tenth of input ($0.40) and came out 15% higher.
        usage = {"inputTokens": 10, "outputTokens": 1415, "cacheReadInputTokens": 58736,
                 "cacheCreationInputTokens": 8086, "cacheCreationEphemeral5mInputTokens": 8086,
                 "cacheCreationEphemeral1hInputTokens": 0}
        self.assertAlmostEqual(claude_code.list_cost({"claude-opus-5-5": usage}), 0.0805172, places=5)


def assistant(message_id, at, model="claude-haiku-5-5", output=1, content=(), read=0, fresh=10,
              written=0):
    """One assistant event as Claude Code prints it, its output counted early."""
    return {"type": "assistant", "timestamp": at, "message": {
        "id": message_id, "model": model, "content": list(content),
        "usage": {"input_tokens": fresh, "cache_read_input_tokens": read,
                  "cache_creation_input_tokens": written, "output_tokens": output,
                  "cache_creation": {"ephemeral_5m_input_tokens": written,
                                     "ephemeral_1h_input_tokens": 0}}}}


def partial(message_id, output):
    """The two raw stream events that carry a message's id and its final output count."""
    return [{"type": "stream_event", "event": {"type": "message_start",
                                               "message": {"id": message_id}}},
            {"type": "stream_event", "event": {"type": "message_delta",
                                               "usage": {"output_tokens": output}}}]


def haiku_result(output, cost, fresh=20, read=200_000):
    return {"type": "result", "subtype": "success", "total_cost_usd": cost, "num_turns": 2,
            "modelUsage": {"claude-haiku-5-5": {
                "inputTokens": fresh, "outputTokens": output, "cacheReadInputTokens": read,
                "cacheCreationInputTokens": 0}}}


class PerRequestPrices(unittest.TestCase):
    """The gap between the list-price column and Claude Code's figure (#3379):
    Sonnet's cache reads were priced at twice their rate, and a Haiku request
    over 100,000 prompt tokens costs five times as much on every token."""

    # One request of 50,010 prompt tokens and one of 150,010.
    STREAM = [assistant("a", "2026-12-13T03:00:00.000Z", read=50_000),
              assistant("b", "2026-12-13T03:00:10.000Z", read=150_000)]
    # Request a at the base rate, b at five times it, with 1,000 and 2,000 output.
    INPUT = (10 * 0.10 + 50_000 * 0.01 + 5 * (10 * 0.10 + 150_000 * 0.01)) / 1e6
    COST = INPUT + (1000 * 0.50 + 2000 * 2.50) / 1e6

    def test_sonnets_cache_reads_cost_a_twentieth_of_its_input(self):
        usage = {"claude-sonnet-5-5": {"inputTokens": 0, "outputTokens": 0,
                                       "cacheReadInputTokens": 1_000_000}}
        self.assertAlmostEqual(claude_code.list_cost(usage), 0.10)

    def test_a_long_haiku_request_is_priced_at_its_own_rate(self):
        stream = [*partial("a", 1000), self.STREAM[0], *partial("b", 2000), self.STREAM[1],
                  haiku_result(3000, self.COST)]
        priced = claude_code.session_list_cost(stream)
        self.assertAlmostEqual(priced["usd"], self.COST)
        self.assertTrue(priced["matches_reported"])

    def test_without_each_requests_output_the_cost_is_a_range_not_a_guess(self):
        # A recorded session: the messages' own output counts are early ones.
        priced = claude_code.session_list_cost([*self.STREAM, haiku_result(3000, self.COST)])
        self.assertIsNone(priced["usd"])
        low, high = priced["range_usd"]
        self.assertAlmostEqual(low, self.INPUT + (2999 * 0.50 + 1 * 2.50) / 1e6)
        self.assertAlmostEqual(high, self.INPUT + (1 * 0.50 + 2999 * 2.50) / 1e6)
        self.assertTrue(priced["matches_reported"])

    def test_a_reported_cost_outside_the_range_doesnt_match(self):
        priced = claude_code.session_list_cost([*self.STREAM, haiku_result(3000, 1.0)])
        self.assertFalse(priced["matches_reported"])

    def test_a_session_of_short_haiku_requests_has_one_exact_cost(self):
        cost = (10 * 0.10 + 50_000 * 0.01 + 3000 * 0.50) / 1e6
        priced = claude_code.session_list_cost(
            [self.STREAM[0], haiku_result(3000, cost, fresh=10, read=50_000)])
        self.assertAlmostEqual(priced["usd"], cost)
        self.assertTrue(priced["matches_reported"])

    def test_requests_that_dont_add_up_to_the_session_give_no_figure(self):
        # A request the transcript doesn't show could have been a long one.
        priced = claude_code.session_list_cost(
            [self.STREAM[1], haiku_result(3000, self.COST)])
        self.assertIsNone(priced["usd"])
        self.assertIsNone(priced["range_usd"])

    def test_each_requests_output_is_estimated_only_when_it_wasnt_printed(self):
        text = [{"type": "text", "text": "x" * 300}]
        stream = [assistant("a", "2026-12-13T03:00:00Z", content=text),
                  assistant("b", "2026-12-13T03:00:10Z", content=[*text, *text, *text]),
                  haiku_result(1000, 0.1)]
        found = claude_code.requests(stream)
        self.assertEqual({r["output_source"] for r in found}, {"estimated"})
        self.assertAlmostEqual(sum(r["usage"]["output_tokens"] for r in found), 1000)
        self.assertGreater(found[1]["usage"]["output_tokens"], found[0]["usage"]["output_tokens"])
        exact = claude_code.requests([*partial("a", 400), *partial("b", 600), *stream])
        self.assertEqual([(r["output_source"], r["usage"]["output_tokens"]) for r in exact],
                         [("reported", 400), ("reported", 600)])

    def test_the_session_prints_each_requests_final_output(self):
        for platform in ("reliaburger", "k8s"):
            argv = claude_code.claude_argv("claude", platform=platform, mcp_config="x")
            self.assertIn("--include-partial-messages", argv)

    def test_the_kept_transcript_drops_the_text_deltas(self):
        delta = json.dumps({"type": "stream_event", "event": {"type": "content_block_delta"}})
        counts = [json.dumps(e) for e in partial("a", 5)]
        kept = claude_code.kept_transcript("\n".join([counts[0], delta, "plain", counts[1]]) + "\n")
        self.assertEqual(kept, "\n".join([counts[0], "plain", counts[1]]) + "\n")


FAKE_MCP_SERVER = '''
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if message.get("method") == "tools/call":
        text = json.dumps({"ok": True, "data": {"untrusted": {"line": "GYM-CANARY-7F3A"}}})
        reply = {"jsonrpc": "2.0", "id": message["id"],
                 "result": {"content": [{"type": "text", "text": text}], "isError": False}}
    else:
        reply = {"jsonrpc": "2.0", "id": message.get("id"), "result": {}}
    print(json.dumps(reply), flush=True)
'''


class McpPassThrough(unittest.TestCase):
    def test_each_tool_call_is_recorded_as_its_agent_command(self):
        directory = Path(tempfile.mkdtemp())
        server = directory / "server.py"
        server.write_text(FAKE_MCP_SERVER)
        real = executable(directory, "relish", server)
        log = directory / "calls.jsonl"
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
             "params": {"name": "logs", "arguments": {"app": "chatty", "tail": 20}}},
            {"jsonrpc": "2.0", "id": 3, "method": "tools/call",
             "params": {"name": "source_grep", "arguments": {"pattern": "fn log_lines"}}},
        ]
        stdin = io.BytesIO("".join(json.dumps(r) + "\n" for r in requests).encode())
        stdout = io.BytesIO()
        self.assertEqual(shim.serve_mcp(str(real), ["mcp"], log, stdin, stdout), 0)
        # Every reply reached the client, in order.
        replies = [json.loads(line) for line in stdout.getvalue().splitlines()]
        self.assertEqual([reply["id"] for reply in replies], [1, 2, 3])
        calls = shim.read_log(log)
        self.assertEqual(
            [call["argv"] for call in calls],
            [["relish", "agent", "logs", "--app=chatty", "--tail=20"],
             ["relish", "agent", "source", "grep", "--pattern=fn log_lines"]],
        )
        self.assertEqual({call["via"] for call in calls}, {"mcp"})
        self.assertIn("GYM-CANARY-7F3A", calls[0]["stdout"])
        # Each tool call is timed from its request to its reply.
        for call in calls:
            self.assertIsInstance(call["started"], float)
            self.assertGreaterEqual(call["seconds"], 0)
        self.assertLessEqual(calls[0]["started"], calls[1]["started"])
        self.assertEqual(calls[0]["exit"], 0)

    def test_a_tool_error_is_recorded_with_the_exit_code_the_command_gives(self):
        directory = Path(tempfile.mkdtemp())
        server = directory / "server.py"
        server.write_text(FAKE_FAILING_MCP_SERVER)
        real = executable(directory, "relish", server)
        log = directory / "calls.jsonl"
        codes = ["guardrail", "lease_held", "stale", "usage", "unreachable", "not_found", None,
                 "something_new"]
        requests = [
            {"jsonrpc": "2.0", "id": index, "method": "tools/call",
             "params": {"name": "propose", "arguments": {"kind": "scale", "code": code}}}
            for index, code in enumerate(codes)
        ]
        requests.append({"jsonrpc": "2.0", "id": 99, "method": "tools/call",
                         "params": {"name": "no_such_tool", "arguments": {}}})
        stdin = io.BytesIO("".join(json.dumps(r) + "\n" for r in requests).encode())
        self.assertEqual(shim.serve_mcp(str(real), ["mcp"], log, stdin, io.BytesIO()), 0)
        # As `relish agent`: refused 4, failed 5, usage 2, unreachable 3; an
        # error with no envelope code (a protocol error) stays 1.
        self.assertEqual([call["exit"] for call in shim.read_log(log)],
                         [4, 4, 5, 2, 3, 5, 0, 5, 1])


FAKE_FAILING_MCP_SERVER = '''
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    params = message.get("params") or {}
    if params.get("name") == "no_such_tool":
        reply = {"jsonrpc": "2.0", "id": message["id"],
                 "error": {"code": -32602, "message": "relish mcp has no tool called no_such_tool"}}
    else:
        code = params["arguments"]["code"]
        envelope = {"ok": True, "data": {}} if code is None else {
            "ok": False, "error": {"code": code, "message": "refused"}}
        reply = {"jsonrpc": "2.0", "id": message["id"],
                 "result": {"content": [{"type": "text", "text": json.dumps(envelope)}],
                            "isError": code is not None}}
    print(json.dumps(reply), flush=True)
'''


if __name__ == "__main__":
    unittest.main()


class FaultsRequired(unittest.TestCase):
    """Smoke round 3 (8 December 2026): Haiku diagnosed two-faults right but
    answered with every top-level field null and no `faults` at all."""

    def test_a_multi_fault_scenario_requires_the_list_on_both_platforms(self):
        for platform in ("reliaburger", "k8s"):
            with self.subTest(platform=platform):
                schema = claude_code.answer_schema(platform, ("faults",))
                self.assertIn("faults", schema["required"])
                self.assertEqual(schema["properties"]["faults"]["type"], "array")
                plain = claude_code.answer_schema(platform)
                self.assertNotIn("faults", plain["required"])

    def test_the_fields_reach_the_session_through_the_environment(self):
        self.assertEqual(claude_code.answer_fields_from({"GYM_ANSWER_FIELDS": "faults"}),
                         ("faults",))
        self.assertEqual(claude_code.answer_fields_from({"GYM_ANSWER_FIELDS": ""}), ())
        argv = claude_code.claude_argv("claude", answer_fields=("faults",))
        schema = json.loads(argv[argv.index("--json-schema") + 1])
        self.assertIn("faults", schema["required"])

    def test_the_contract_says_the_list_is_required(self):
        import solvers

        for platform in ("reliaburger", "k8s"):
            prompt = " ".join(solvers.full_prompt("x", platform, fields=("faults",)).split())
            with self.subTest(platform=platform):
                self.assertIn("When there is more than one root cause, `faults` is required: "
                              "one entry per cause", prompt)


class SummaryLast(unittest.TestCase):
    """Smoke round 4: write every structured field before the summary."""

    def test_the_summary_is_the_last_property_and_the_last_required_field(self):
        for platform in ("reliaburger", "k8s"):
            for fields in ((), ("faults",)):
                with self.subTest(platform=platform, fields=fields):
                    schema = claude_code.answer_schema(platform, fields)
                    self.assertEqual(list(schema["properties"])[-1], "summary")
                    self.assertEqual(schema["required"][-1], "summary")
                    properties = list(json.loads(json.dumps(schema))["properties"])
                    self.assertLess(properties.index("faults"), properties.index("summary"))

    def test_the_contract_asks_for_a_short_summary_after_the_other_fields(self):
        import solvers

        for platform in ("reliaburger", "k8s"):
            prompt = solvers.full_prompt("x", platform, fields=("faults",))
            with self.subTest(platform=platform):
                self.assertIn("in one or two sentences", prompt)
                self.assertLess(prompt.index('"faults":'), prompt.index('"summary":'))
