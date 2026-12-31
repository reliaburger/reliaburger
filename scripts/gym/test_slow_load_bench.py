"""The "slow under load" benchmark's one command (#3379): its plan, its
budget, what it refuses to start on, and how it resumes. Nothing runs: the
commands go to a pretend `execute`."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

import gym
import slow_load_bench as bench

from module_tmp import setUpModule, tearDownModule  # noqa: E402,F401

SONNET, HAIKU = "claude-sonnet-5-5", "claude-haiku-5-5"


class Host:
    """A pretend Studio: records each command, and plays gym.py's part."""

    def __init__(self, cost=0.4, verdict="wrong"):
        self.commands = []
        self.cost = cost
        self.verdict = verdict
        self.baseline = {"reliaburger": "confirmed", "k8s": "confirmed"}
        self.key_source = "ANTHROPIC_API_KEY"

    def __call__(self, argv, env, log, timeout=None):
        self.commands.append((argv, env))
        if "gym.py" not in str(argv[1]) or argv[2] != "run":
            return 0
        out = Path(argv[argv.index("--out") + 1])
        platform = "k8s" if "k8s" in argv else "reliaburger"
        scenario = argv[argv.index("--scenario") + 1]
        document = (json.loads((out / "results.json").read_text())
                    if (out / "results.json").is_file() else {"runs": []})
        number = len(document["runs"]) + 1
        run_dir = out / scenario / f"run-{number}"
        run_dir.mkdir(parents=True)
        run = {"scenario": scenario, "run": run_dir.name}
        if "scripted" in argv:
            run["score"] = {"verdict": self.baseline[platform],
                            "reported": {"later_check": {"still_holds": True}}}
        else:
            (run_dir / "prompt.md").write_text("x")
            meta = {"cost_usd": self.cost, "cost_is_floor": self.cost is None}
            (run_dir / "solver-meta.json").write_text(json.dumps(meta))
            (run_dir / "solver.stdout").write_text(json.dumps(
                {"type": "system", "subtype": "init", "apiKeySource": self.key_source}) + "\n")
            if self.verdict is None:
                run["error"] = "the cluster is gone"
            else:
                run["score"] = {"verdict": self.verdict}
        document["runs"].append(run)
        (out / "results.json").write_text(json.dumps(document))
        return 1 if "error" in run else 0

    def sessions(self):
        return [(argv, env) for argv, env in self.commands
                if "run" in argv and "scripted" not in argv]


class Case(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        self.claude = self.root / "claude-src"
        self.claude.write_text("#!/bin/sh\necho 9.9.9\n")
        self.claude.chmod(0o755)

    def runner(self, host, runs=None, budget=25.0, **more):
        plan = bench.Plan(version="0.4.2", out=self.root / "out", work=self.root / "work",
                          runs=runs or {SONNET: 2, HAIKU: 1}, budget=budget,
                          claude=self.claude, **more)
        return bench.Runner(plan, execute=host, read_key=lambda: "sk-secret",
                            say=lambda text: None)


class Order(Case):
    def test_the_two_platforms_take_turns_so_both_see_the_same_day(self):
        host = Host()
        self.assertEqual(self.runner(host).run(), 0)
        seen = [("k8s" if "k8s" in argv else "reliaburger", argv[argv.index("--scenario") + 1],
                 env["GYM_CLAUDE_MODEL"]) for argv, env in host.sessions()]
        self.assertEqual(len(seen), 12)
        self.assertEqual(seen[:4], [
            ("reliaburger", "slow-checkout-pool", SONNET), ("k8s", "slow-checkout-pool", SONNET),
            ("reliaburger", "slow-checkout-db", SONNET), ("k8s", "slow-checkout-db", SONNET)])
        # The second round starts with the other platform.
        self.assertEqual(seen[8][0], "k8s")
        self.assertEqual({m for *_, m in seen[8:]}, {SONNET})

    def test_the_baselines_run_first_and_the_labs_go_at_the_end(self):
        host = Host()
        self.runner(host).run()
        steps = [" ".join(map(str, argv)) for argv, _ in host.commands]
        self.assertTrue(steps[0].endswith("rb-lab/lab.sh tools"))
        self.assertTrue(steps[1].endswith("k8s/lab.sh tools"))
        first_model = next(i for i, s in enumerate(steps) if "claude_code.py" in s)
        baselines = [i for i, s in enumerate(steps) if "scripted" in s]
        self.assertEqual(len(baselines), 2)
        self.assertLess(max(baselines), first_model)
        self.assertTrue(all("slow-checkout-db" in steps[i] for i in baselines))
        self.assertTrue(steps[-1].endswith("k8s/lab.sh delete"))
        self.assertTrue(any("gym.py compare" in s for s in steps))

    def test_a_baseline_that_isnt_confirmed_stops_before_any_session(self):
        host = Host()
        host.baseline["k8s"] = "partial"
        self.assertEqual(self.runner(host).run(), bench.BASELINE_FAILED)
        self.assertEqual(host.sessions(), [])
        # The labs stay up, to look into.
        self.assertFalse(any("delete" in argv for argv, _ in host.commands))

    def test_the_baseline_alone_needs_no_key(self):
        host = Host()
        runner = self.runner(host)
        runner.read_key = lambda: self.fail("read the key")
        self.assertEqual(runner.run(baseline_only=True), 0)
        self.assertEqual(host.sessions(), [])


class Commands(Case):
    def test_gym_py_takes_every_command_it_is_given(self):
        host = Host()
        self.runner(host).run()
        taken = []
        with mock.patch.object(gym, "command_run", taken.append), \
                mock.patch.object(gym, "command_compare", taken.append):
            for argv, _ in host.commands:
                if "gym.py" in str(argv[1]):
                    gym.main([str(a) for a in argv[2:]])
        self.assertEqual(len(taken), 2 + 12 + 1)
        self.assertTrue(all(args.lab and args.add for args in taken[:-1]))


class Money(Case):
    def test_no_session_starts_that_could_pass_the_budget(self):
        # $0.40 a session with a $1 cap: the sixth would start at $2.00 of $2.90.
        host = Host()
        self.assertEqual(self.runner(host, budget=2.9).run(), bench.BUDGET_REACHED)
        self.assertEqual(len(host.sessions()), 5)

    def test_a_session_that_reported_no_cost_counts_at_its_cap(self):
        host = Host(cost=None)
        self.runner(host, budget=3.0).run()
        self.assertEqual(len(host.sessions()), 3)

    def test_a_session_billed_elsewhere_stops_the_runs(self):
        host = Host()
        host.key_source = "none"
        self.assertEqual(self.runner(host).run(), bench.STOPPED)
        self.assertEqual(len(host.sessions()), 1)

    def test_the_key_reaches_only_the_sessions_and_no_file(self):
        host = Host()
        self.runner(host).run()
        for argv, env in host.commands:
            self.assertEqual("ANTHROPIC_API_KEY" in env, "claude_code.py" in " ".join(map(str, argv)))
            self.assertNotIn("sk-secret", " ".join(map(str, argv)))
        for path in (self.root / "out").rglob("*"):
            if path.is_file():
                self.assertNotIn("sk-secret", path.read_text())


class Resuming(Case):
    def test_the_same_command_goes_on_where_it_stopped(self):
        host = Host()
        self.runner(host, budget=2.9).run()
        self.assertEqual(self.runner(host).run(), 0)
        self.assertEqual(len(host.sessions()), 12)
        self.assertEqual(sum("scripted" in argv for argv, _ in host.commands), 2)

    def test_another_versions_results_arent_added_to(self):
        self.runner(Host()).run()
        runner = self.runner(Host())
        runner.plan.version = "0.4.3"
        with self.assertRaisesRegex(SystemExit, "0.4.2"):
            runner.run()

    def test_a_stop_file_ends_it_after_the_session_that_is_running(self):
        host = Host()
        runner = self.runner(host)
        (self.root / "out").mkdir()
        (self.root / "out" / "stop").write_text("")
        self.assertEqual(runner.run(), bench.STOPPED)
        self.assertEqual(host.sessions(), [])

    def test_two_harness_errors_in_a_row_stop_it(self):
        host = Host(verdict=None)
        self.assertEqual(self.runner(host).run(), bench.STOPPED)
        self.assertEqual(len(host.sessions()), 2)


class Settings(Case):
    def test_every_session_runs_with_the_same_settings_on_both_platforms(self):
        host = Host()
        os.environ["CLAUDE_EFFORT"] = "max"
        os.environ["GYM_CLAUDE_MAX_TURNS"] = "3"
        try:
            self.runner(host).run()
        finally:
            del os.environ["CLAUDE_EFFORT"], os.environ["GYM_CLAUDE_MAX_TURNS"]
        settings = set()
        for argv, env in host.sessions():
            self.assertNotIn("CLAUDE_EFFORT", env)
            self.assertNotIn("GYM_CLAUDE_MAX_TURNS", env)
            settings.add((env["GYM_CLAUDE"], env["GYM_CLAUDE_EFFORT"], env["GYM_CLAUDE_BUDGET_USD"],
                          env["GYM_CLAUDE_TIMEOUT"], env["GYM_RELIABURGER_VERSION"]))
        self.assertEqual(settings, {(str(self.root / "out" / "bin" / "claude"), "medium", "1",
                                     "1500", "0.4.2")})

    def test_the_pinned_client_is_a_copy_an_update_cant_remove(self):
        self.runner(Host()).run()
        self.assertEqual((self.root / "out" / "bin" / "claude").read_text(),
                         self.claude.read_text())

    def test_runs_are_given_per_model(self):
        self.assertEqual(bench.parse_runs("claude-sonnet-5-5=5,claude-haiku-5-5=3"),
                         {SONNET: 5, HAIKU: 3})
        for wrong in ("5", "claude-sonnet-5-5=0", "claude-sonnet-5-5=x", ""):
            with self.assertRaises(SystemExit):
                bench.parse_runs(wrong)


class Preflight(unittest.TestCase):
    READY = {"python": (3, 13), "load": 1.2, "disk_gib": 280, "busy": [], "lock": True,
             "image": "sha256:a", "pin": "sha256:a", "claude": "2.1.358 (Claude Code)",
             "key": True, "lima": "limactl version 2.2.1", "lima_pin": "2.2.1", "changes": ""}

    def failed(self, **changed):
        return [name for name, ok, _ in bench.judge({**self.READY, **changed}) if not ok]

    def test_a_quiet_studio_with_everything_in_place_passes(self):
        self.assertEqual(self.failed(), [])

    def test_each_thing_that_would_spoil_the_runs_is_refused(self):
        for changed, name in (
                ({"python": (3, 9)}, "python"), ({"load": 9.0}, "load"),
                ({"disk_gib": 60}, "disk"), ({"busy": ["cargo"]}, "builds"),
                ({"lock": False}, "quiet lock"), ({"image": "sha256:b"}, "shop image"),
                ({"image": None}, "shop image"), ({"claude": None}, "claude"),
                ({"key": False}, "api key"), ({"lima": None}, "lima"),
                ({"changes": " M x"}, "worktree")):
            with self.subTest(name=name):
                self.assertEqual(self.failed(**changed), [name])


    def test_builds_and_soaks_are_seen_and_the_loop_that_pauses_isnt(self):
        self.assertEqual(bench.busy([
            "/Users/x/.cargo/bin/cargo nextest run", "bash scripts/release/qualify-sustained.sh --tier",
            "bash scripts/release/qualify-power-cut-endurance.sh", "vim cargo.md",
            "/t/debug/deps/bun-0123456789abcdef --exact"]),
            ["a test binary", "cargo", "qualify-sustained.sh"])

    def test_it_waits_for_other_work_to_end_but_not_for_a_missing_key(self):
        states = [{"load": 9.0}, {"load": 5.0, "busy": ["cargo"]}, {}]
        slept = []
        checks = bench.settle(lambda: bench.judge({**self.READY, **states[len(slept)]}), 60,
                              slept.append, lambda text: None)
        self.assertTrue(all(ok for _, ok, _ in checks))
        self.assertEqual(len(slept), 2)
        slept.clear()
        bench.settle(lambda: bench.judge({**self.READY, "load": 9.0}), 0, slept.append)
        self.assertEqual(slept, [])  # `check` only looks
        checks = bench.settle(lambda: bench.judge({**self.READY, "load": 9.0, "key": False}), 60,
                              slept.append, lambda text: None)
        self.assertEqual(slept, [])
        self.assertFalse(all(ok for _, ok, _ in checks))


class LabVersion(unittest.TestCase):
    def test_the_lab_takes_the_release_the_command_names(self):
        with tempfile.TemporaryDirectory() as home:
            shown = subprocess.run(
                ["bash", str(bench.GYM_DIR / "rb-lab" / "lab.sh"), "tools"],
                capture_output=True, text=True, check=True,
                env={"PATH": "/usr/bin:/bin:/usr/sbin", "HOME": home, "GYM_LAB_DRY_RUN": "1",
                     "GYM_RELIABURGER_VERSION": "9.8.7"}).stdout
        self.assertIn("/download/v9.8.7/", shown)


if __name__ == "__main__":
    unittest.main()
