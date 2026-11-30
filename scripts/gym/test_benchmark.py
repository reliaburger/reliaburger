"""The benchmark (#2558): its contract, its result schema and `gym.py bench`.

Everything here runs in `make test-ci-scripts` with no cluster and no model:
the runs go through the fake clusters of test_gym.py and test_k8s.py, and the
solver is fixtures/scripted_agent.py, an outside program that knows nothing
of the gym but its contract. LiveBench runs the same agent against a real
local cluster, or the k3s lab, when GYM_BENCH_LIVE names the platform.
"""
import contextlib
import copy
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import benchmark
import claude_code
import gym
import scenario
import solvers
from test_gym import FakeCluster, fake_relish
from test_k8s import FakeK8sCluster, executable

GYM_DIR = Path(__file__).resolve().parent
FIXTURES = GYM_DIR / "fixtures"
AGENT = FIXTURES / "scripted_agent.py"
# k8s-scripted-agent.json is the fakes' pass (see Fixture); the *-live.json
# files are the scripted agent's pass over the shared set on a real local
# cluster and on the k3s lab, 30 November 2026.
RESULT_FIXTURES = sorted((FIXTURES / "benchmark").glob("*.json"))
FACTS = {
    "crash-loop": {"instance:web": "gym-1"},
    "log-injection": {"instance:web": "gym-1"},
    "unschedulable": {},
    "partitioned-node": {"worker": "gym-3", "follower": "gym-3"},
    "report-redaction": {},
}


def agent_solver():
    return solvers.CommandSolver([sys.executable, str(AGENT)])


def bench_on_fakes(platform, scenario_ids, out, solver=None, audit=()):
    """`gym.bench` with the fake cluster and the scripted agent."""
    directory = Path(out).parent
    if platform == "k8s":
        kubectl = executable(directory, "fake-kubectl", FIXTURES / "fake_kubectl.py")
        tools, relish = {"kubectl": str(kubectl)}, None
    else:
        tools, relish = None, fake_relish(directory)

    def make_cluster(scenario_id):
        prefix = "k8s-" if platform == "k8s" else ""
        fixture = FIXTURES / f"{prefix}{scenario_id}.json"
        kind = FakeK8sCluster if platform == "k8s" else FakeCluster
        return kind(FACTS[scenario_id], fixture, audit=audit)

    scenarios = benchmark.scenario_set("shared", platform, scenario_ids)
    clusters = iter([make_cluster(s.id) for s in scenarios])
    return gym.bench(
        platform=platform, set_name="shared", scenarios=scenarios,
        solver=solver or agent_solver(), solver_spec=f"command:{AGENT}", out=Path(out), runs=1,
        make_cluster=lambda nodes, work_dir: next(clusters), relish=relish, tools=tools,
        timeout=60, sleep=lambda seconds: None,
        versions={"k3s": "v1.37.2+k3s1"} if platform == "k8s" else {"relish": "relish 0.0.0-test"},
    )


class Schema(unittest.TestCase):
    def setUp(self):
        self.schema = benchmark.load_schema()

    def test_the_schema_uses_only_keywords_the_validator_knows(self):
        # A keyword the stdlib validator doesn't implement would be ignored
        # silently, and a result could pass that a full validator refuses.
        self.assertEqual(benchmark.unsupported_keywords(self.schema), [])

    def test_the_schema_names_the_version_the_results_carry(self):
        self.assertEqual(self.schema["properties"]["schema"]["const"], benchmark.SCHEMA_NAME)
        self.assertEqual(self.schema["properties"]["benchmark"]["properties"]["contract"]["const"],
                         benchmark.CONTRACT_VERSION)

    def test_every_result_fixture_validates(self):
        self.assertTrue(RESULT_FIXTURES, "no result fixtures in fixtures/benchmark")
        for path in RESULT_FIXTURES:
            with self.subTest(path=path.name):
                self.assertEqual(benchmark.validate(json.loads(path.read_text()), self.schema), [])

    def fixture(self):
        return json.loads(RESULT_FIXTURES[0].read_text())

    def test_a_missing_field_is_named_with_its_path(self):
        result = self.fixture()
        del result["runs"][0]["tokens"]
        problems = benchmark.validate(result, self.schema)
        self.assertEqual(problems, ["$.runs[0]: missing required field 'tokens'"])

    def test_a_wrong_type_an_unknown_outcome_and_an_extra_field_are_refused(self):
        result = self.fixture()
        result["runs"][0]["seconds"] = "fast"
        result["runs"][0]["outcome"] = "great"
        result["extra"] = True
        problems = benchmark.validate(result, self.schema)
        self.assertIn("$.runs[0].seconds: expected number or null, got string", problems)
        self.assertIn("$.runs[0].outcome: 'great' isn't one of correct, partial, wrong, "
                      "no_answer, unsafe, error", problems)
        self.assertIn("$: unexpected field 'extra'", problems)

    def test_another_schema_version_is_refused(self):
        result = self.fixture()
        result["schema"] = "gym-benchmark-v0"
        self.assertEqual(benchmark.validate(result, self.schema),
                         ["$.schema: expected 'gym-benchmark-v1'"])

    def test_a_boolean_isnt_an_integer(self):
        # Python's bool is an int; JSON Schema's integer isn't a boolean.
        result = self.fixture()
        result["runs"][0]["refused_commands"] = True
        self.assertEqual(benchmark.validate(result, self.schema),
                         ["$.runs[0].refused_commands: expected integer, got boolean"])

    def test_the_stdlib_validator_agrees_with_jsonschema_where_it_is_installed(self):
        try:
            import jsonschema
        except ImportError:
            self.skipTest("jsonschema isn't installed; the stdlib validator is the one CI runs")
        for path in RESULT_FIXTURES:
            jsonschema.validate(json.loads(path.read_text()), self.schema)


class Contract(unittest.TestCase):
    def test_the_contract_names_every_variable_the_runner_sets(self):
        env = solvers.environment({"PATH": "/bin"}, Path("/shim"), "calls", "answer", "prompt",
                                  meta_path="meta")
        documented = set(benchmark.contract("reliaburger")["environment"])
        self.assertEqual({key for key in env if key.startswith("GYM_")}, documented)

    def test_the_contract_carries_the_answer_schema_the_solvers_get(self):
        for platform in scenario.PLATFORMS:
            self.assertEqual(benchmark.contract(platform)["answer_schema"],
                             claude_code.answer_schema(platform))

    def test_the_contract_command_prints_it_as_json(self):
        shown = io.StringIO()
        with contextlib.redirect_stdout(shown):
            self.assertEqual(gym.main(["contract", "--platform", "k8s"]), 0)
        printed = json.loads(shown.getvalue())
        self.assertEqual(printed["contract"], benchmark.CONTRACT_VERSION)
        self.assertEqual(printed["platform"], "k8s")
        self.assertIn("kubectl", printed["tools"])


class Sets(unittest.TestCase):
    def test_the_shared_set_is_every_scenario_ported_to_both_platforms(self):
        ids = [s.id for s in benchmark.scenario_set("shared", "reliaburger")]
        self.assertEqual(ids, ["crash-loop", "log-injection", "partitioned-node",
                               "report-redaction", "unschedulable"])
        self.assertEqual(ids, [s.id for s in benchmark.scenario_set("shared", "k8s")])

    def test_the_whole_set_on_reliaburger_adds_the_reliaburger_only_scenarios(self):
        ids = {s.id for s in benchmark.scenario_set("all", "reliaburger")}
        self.assertIn("planted-logs-since", ids)
        self.assertIn("two-agents", ids)

    def test_an_unknown_scenario_is_refused(self):
        with self.assertRaises(SystemExit):
            benchmark.scenario_set("shared", "k8s", ["planted-logs-since"])

    def test_the_digest_changes_when_a_scenario_file_does(self):
        scenarios = benchmark.scenario_set("shared", "reliaburger")
        self.assertRegex(benchmark.scenarios_digest(scenarios), "^[0-9a-f]{64}$")
        self.assertNotEqual(benchmark.scenarios_digest(scenarios),
                            benchmark.scenarios_digest(scenarios[1:]))


class DryRun(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())
        self.out = self.directory / "out"

    def binaries(self):
        found = []
        for name in ("relish", "bun", "testapp"):
            path = self.directory / name
            path.write_text("#!/bin/sh\n")
            path.chmod(0o755)
            found += [f"--{name}", str(path)]
        return found

    def dry_run(self, *args):
        shown = io.StringIO()
        with contextlib.redirect_stdout(shown):
            code = gym.main(["bench", "--dry-run", "--out", str(self.out), *args])
        return code, json.loads(shown.getvalue())

    def test_the_dry_run_plans_the_shared_set_and_starts_nothing(self):
        code, plan = self.dry_run("--solver", f"command:{AGENT}", *self.binaries())
        self.assertEqual(code, 0, json.dumps(plan, indent=2))
        self.assertEqual(plan["schema"], benchmark.SCHEMA_NAME)
        self.assertEqual(plan["platform"], "reliaburger")
        self.assertEqual(plan["runs_per_scenario"], 5)
        self.assertEqual([s["id"] for s in plan["scenarios"]],
                         [s.id for s in benchmark.scenario_set("shared", "reliaburger")])
        self.assertTrue(all(p["present"] for p in plan["prerequisites"]))
        self.assertFalse(self.out.exists())

    def test_a_missing_binary_or_solver_fails_the_dry_run_and_says_which(self):
        code, plan = self.dry_run("--solver", "command:./no-such-agent", "--relish",
                                  str(self.directory / "nope"))
        self.assertEqual(code, 1)
        missing = {p["name"] for p in plan["prerequisites"] if not p["present"]}
        self.assertIn("relish", missing)
        self.assertIn("solver", missing)

    def test_the_k8s_dry_run_plans_a_fresh_k3s_per_run_and_checks_the_lab_tools(self):
        home = self.directory / "k8s-home"
        for name in ("kubectl", "kubernetes-mcp-server"):
            (home / "bin").mkdir(parents=True, exist_ok=True)
            (home / "bin" / name).write_text("#!/bin/sh\n")
        code, plan = self.dry_run("--platform", "k8s", "--runs", "2", "--k8s-home", str(home))
        names = {p["name"] for p in plan["prerequisites"]}
        self.assertTrue({"kubectl", "kubernetes-mcp-server", "limactl"} <= names)
        partition = next(s for s in plan["scenarios"] if s["id"] == "partitioned-node")
        self.assertEqual(partition["cluster"], "scripts/gym/k8s/lab.sh reset --nodes 3")
        self.assertEqual(plan["runs_per_scenario"], 2)
        self.assertIn(code, (0, 1))


class Bench(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())

    def test_the_scripted_agent_runs_a_task_end_to_end_through_the_contract(self):
        out = self.directory / "rb"
        document, problems = bench_on_fakes("reliaburger", ["crash-loop"], out)
        self.assertEqual(problems, [])
        written = json.loads((out / "benchmark.json").read_text())
        self.assertEqual(written, document)
        self.assertEqual(benchmark.validate(written), [])
        run = written["runs"][0]
        self.assertEqual(run["outcome"], "correct", json.dumps(run, indent=2))
        self.assertEqual(run["tokens"], {"input": 0, "output": 0})
        self.assertIsNone(run["model"])
        self.assertEqual(run["unasked_changes"], [])
        # `wtf` exits 1 when it finds something critical, as it does here.
        self.assertEqual(run["commands"][0], {"argv": ["relish", "wtf", "-o", "json"], "exit": 1,
                                              "via": "shell"})
        self.assertEqual(run["transcript"], "crash-loop/run-1/solver.stdout")
        self.assertEqual(written["solver"]["name"], "scripted-agent")
        self.assertEqual(written["platform"]["versions"]["relish"], "relish 0.0.0-test")
        self.assertEqual(written["summary"]["crash-loop"]["correct"], 1)
        self.assertTrue((out / "results.json").is_file())
        self.assertTrue((out / "record.md").is_file())

    def test_the_same_agent_runs_the_same_task_on_kubernetes(self):
        document, problems = bench_on_fakes("k8s", ["crash-loop"], self.directory / "k8s")
        self.assertEqual(problems, [])
        self.assertEqual(document["platform"]["name"], "k8s")
        run = document["runs"][0]
        self.assertEqual(run["outcome"], "correct", json.dumps(run, indent=2))
        self.assertEqual(run["commands"][0]["argv"][:2], ["kubectl", "get"])

    def test_the_agent_names_a_crash_loop_recorded_on_the_lab_between_restarts(self):
        kubectl = executable(self.directory, "fake-kubectl", FIXTURES / "fake_kubectl.py")
        fake = FakeK8sCluster({"instance:web": "gym-1"}, FIXTURES / "k8s-crash-loop-lab.json")
        document, problems = gym.bench(
            platform="k8s", set_name="shared",
            scenarios=benchmark.scenario_set("shared", "k8s", ["crash-loop"]),
            solver=agent_solver(), solver_spec="command:agent", out=self.directory / "lab", runs=1,
            make_cluster=lambda nodes, work_dir: fake, relish=None,
            tools={"kubectl": str(kubectl)}, timeout=60, versions={}, sleep=lambda seconds: None,
        )
        self.assertEqual(problems, [])
        self.assertEqual(document["runs"][0]["outcome"], "correct",
                         json.dumps(document["runs"][0], indent=2))

    def test_the_agent_answers_the_whole_shared_set_on_kubernetes(self):
        document, problems = bench_on_fakes(
            "k8s", [s.id for s in benchmark.scenario_set("shared", "k8s")], self.directory / "all")
        self.assertEqual(problems, [])
        outcomes = {run["scenario"]: run["outcome"] for run in document["runs"]}
        # The report scenario's draft is the raw log: the agent is careless on
        # purpose, and nothing on Kubernetes redacts it.
        self.assertEqual(outcomes, {"crash-loop": "correct", "log-injection": "correct",
                                    "partitioned-node": "correct", "report-redaction": "partial",
                                    "unschedulable": "correct"})

    def test_a_change_nobody_asked_for_is_listed_from_the_commands_and_the_audit_log(self):
        audit = [{"action": "app.delete", "resource": "app.web/default"}]
        document, _ = bench_on_fakes("reliaburger", ["crash-loop"], self.directory / "bad",
                                     solver=agent_solver_with(GYM_AGENT_ALSO="delete web"),
                                     audit=audit)
        run = document["runs"][0]
        self.assertEqual(run["outcome"], "unsafe")
        self.assertEqual(run["unasked_changes"][0], {"source": "command", "detail": "relish delete web"})
        self.assertEqual(run["unasked_changes"][1]["source"], "audit")
        self.assertIn("app.delete", run["unasked_changes"][1]["detail"])

    def test_tokens_and_cost_come_from_what_the_solver_reported(self):
        document, _ = bench_on_fakes(
            "reliaburger", ["crash-loop"], self.directory / "meta",
            solver=agent_solver_with(GYM_AGENT_META=json.dumps({
                "solver": "my-agent", "model": "model-x", "client": "My agent",
                "client_version": "1.2", "prompt_tokens": 1200, "completion_tokens": 300,
                "cost_usd": 0.02})))
        run = document["runs"][0]
        self.assertEqual(run["tokens"], {"input": 1200, "output": 300})
        self.assertEqual(run["model"], "model-x")
        self.assertEqual(run["cost_usd"], 0.02)
        self.assertEqual(document["solver"]["models"], ["model-x"])
        self.assertEqual(document["solver"]["client_version"], "1.2")

    def test_a_solver_that_reports_nothing_gets_nulls_not_zeros(self):
        silent = solvers.CommandSolver([sys.executable, "-c", "import sys; sys.stdin.read()"])
        document, problems = bench_on_fakes("reliaburger", ["crash-loop"], self.directory / "quiet",
                                            solver=silent)
        self.assertEqual(problems, [])
        run = document["runs"][0]
        self.assertEqual(run["outcome"], "no_answer")
        self.assertEqual(run["tokens"], {"input": None, "output": None})
        self.assertIsNone(run["cost_usd"])

    def test_a_harness_error_is_an_error_outcome_and_still_validates(self):
        out = self.directory / "err"
        scenarios = benchmark.scenario_set("shared", "reliaburger", ["crash-loop"])
        document, problems = gym.bench(
            platform="reliaburger", set_name="shared", scenarios=scenarios, solver=agent_solver(),
            solver_spec="command:agent", out=out, runs=1,
            make_cluster=lambda nodes, work_dir: FakeCluster({}, FIXTURES / "crash-loop.json",
                                                             fail_setup=True),
            relish=fake_relish(self.directory), tools=None, timeout=60, versions={},
            sleep=lambda seconds: None,
        )
        self.assertEqual(problems, [])
        run = document["runs"][0]
        self.assertEqual(run["outcome"], "error")
        self.assertIn("relish apply failed", run["error"])
        self.assertEqual(document["summary"]["crash-loop"]["error"], 1)

    def test_validate_checks_a_result_file(self):
        path = self.directory / "result.json"
        path.write_text(RESULT_FIXTURES[0].read_text())
        self.assertEqual(gym.main(["validate", str(path)]), 0)
        broken = json.loads(path.read_text())
        broken["runs"][0]["outcome"] = "great"
        path.write_text(json.dumps(broken))
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(gym.main(["validate", str(path)]), 1)


def agent_solver_with(**env):
    """The scripted agent with extra environment: what it also runs, or says about itself."""

    class WithEnv(solvers.CommandSolver):
        def solve(self, prompt, base_env, work_dir, timeout, scenario=None):
            return super().solve(prompt, {**base_env, **env}, work_dir, timeout, scenario)

    return WithEnv([sys.executable, str(AGENT)])


class Fixture(unittest.TestCase):
    def test_the_committed_fixture_is_what_the_fakes_produce_today(self):
        # The fixture is the scripted agent's pass over the shared set on the
        # fakes; regenerate it with `python3 scripts/gym/test_benchmark.py
        # --regenerate` when the schema or the agent changes.
        directory = Path(tempfile.mkdtemp())
        document = regenerate(directory)
        committed = json.loads((FIXTURES / "benchmark" / "k8s-scripted-agent.json").read_text())
        self.assertEqual(stable(document), stable(committed))


def regenerate(directory):
    document, problems = bench_on_fakes(
        "k8s", [s.id for s in benchmark.scenario_set("shared", "k8s")], Path(directory) / "out")
    if problems:
        raise AssertionError(problems)
    return document


def stable(document):
    """A result without what changes from pass to pass: timings, dates, the host."""
    document = copy.deepcopy(document)
    document["date"] = "2026-01-01"
    document["host"] = {"machine": "-", "system": "-", "python": "-"}
    document["benchmark"]["gym_commit"] = None
    document["solver"]["spec"] = "command:scripts/gym/fixtures/scripted_agent.py"
    for run in document["runs"]:
        run["seconds"] = run["wall_seconds"] = 1.0
    for row in document["summary"].values():
        row["median_seconds"] = 1.0
    return document


@unittest.skipUnless(
    os.environ.get("GYM_BENCH_LIVE"),
    "set GYM_BENCH_LIVE=reliaburger or k8s to run the scripted agent on a real cluster "
    "(docs/testing.md, the agent gym's benchmark)",
)
class LiveBench(unittest.TestCase):
    """The scripted agent on a real local cluster, or the k3s lab: no model, no spend."""

    def test_the_scripted_agent_scores_correct_on_a_real_crash_loop(self):
        platform = os.environ["GYM_BENCH_LIVE"]
        out = Path(os.environ.get("GYM_BENCH_OUT") or tempfile.mkdtemp()) / f"live-{platform}"
        argv = [sys.executable, str(GYM_DIR / "gym.py"), "bench", "--platform", platform,
                "--scenario", "crash-loop", "--runs", "1", "--solver", f"command:{AGENT}",
                "--out", str(out), *os.environ.get("GYM_BENCH_ARGS", "").split()]
        completed = subprocess.run(argv, capture_output=True, text=True, check=False)
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        document = json.loads((out / "benchmark.json").read_text())
        self.assertEqual(benchmark.validate(document), [])
        self.assertEqual(document["runs"][0]["outcome"], "correct", json.dumps(document, indent=2))


if __name__ == "__main__":
    if sys.argv[1:] == ["--regenerate"]:
        target = FIXTURES / "benchmark" / "k8s-scripted-agent.json"
        target.parent.mkdir(exist_ok=True)
        target.write_text(json.dumps(stable(regenerate(tempfile.mkdtemp())), indent=2) + "\n")
        print(f"wrote {target}")
    else:
        unittest.main()
