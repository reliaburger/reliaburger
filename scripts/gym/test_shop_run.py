"""Tests for the runner's side of the "slow under load" scenarios (#1679,
design 2): the scripted baselines for V1 and V3 on both platforms over a
pretend cluster (fixtures/fake_shop.py), the shim's staging token and curl,
the clusters' parsing of what they read back, and push_image.py against a
pretend registry. Nothing here needs a VM.
"""
import http.server
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent / "fixtures"))
sys.path.insert(0, str(Path(__file__).resolve().parent / "rb-lab"))
# Its servers bind without a reverse lookup of their address (#3051).
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))

import cluster
import fake_shop  # noqa: E402
import no_lookup_http  # noqa: E402
import gym
import k8s_cluster
import push_image  # noqa: E402
import scenario
import shim
import shop_run
import solvers

# The module's tests share one temporary directory, removed when they
# finish (#3039).
from module_tmp import setUpModule, tearDownModule  # noqa: E402,F401

GYM_DIR = Path(__file__).resolve().parent
FAKE = GYM_DIR / "fixtures" / "fake_shop.py"
T0 = 1_800_000_000


def lab_scenario(platform, scenario_id):
    return scenario.load(scenario.find(scenario_id, platform))


class Baselines(unittest.TestCase):
    """The scripted baseline over the pretend cluster, through the real runner."""

    def setUp(self):
        self.directory = Path(tempfile.mkdtemp(prefix="gym-shop-run-"))
        self.saved = (shop_run.SNAPSHOT_SECONDS, shop_run.LOG_LOOKBACK_SECONDS)
        # The pretend clock jumps minutes at a time, a few milliseconds apart.
        shop_run.SNAPSHOT_SECONDS = 0.01
        shop_run.LOG_LOOKBACK_SECONDS = 3600

    def tearDown(self):
        shop_run.SNAPSHOT_SECONDS, shop_run.LOG_LOOKBACK_SECONDS = self.saved

    def run_baseline(self, platform, scenario_id):
        found = lab_scenario(platform, scenario_id)
        world = fake_shop.World.create(self.directory / "world.json", found.shop.variant, T0)
        fake = fake_shop.FakeShopCluster(world, platform)

        def sleep(seconds):
            world.advance(seconds)
            time.sleep(0.05)  # let the observer look

        solver = (solvers.ScriptedK8sSolver if platform == "k8s" else solvers.ScriptedSolver)()
        solver.sleep = sleep
        solver.clock = world.now
        tools = {"kubectl": str(FAKE)} if platform == "k8s" else None
        result = gym.run_once(found, self.directory / found.id / "run-1",
                              lambda nodes, work, s: fake, solver, FAKE, timeout=60,
                              sleep=sleep, tools=tools, clock=world.now)
        return result, fake

    def test_v1_on_reliaburger_is_confirmed(self):
        result, fake = self.run_baseline("reliaburger", "slow-checkout-pool")
        self.assertNotIn("error", result)
        scored = result["score"]
        self.maxDiff = None
        failed = {n: c for n, c in scored["checks"].items() if c["status"] != "pass"}
        self.assertEqual(failed, {})
        self.assertEqual(scored["verdict"], "confirmed")
        self.assertTrue(result["setup_check"]["passed"])
        self.assertEqual(fake.peaks, [("apps/shop/v1-pool-shop.toml", "shop", 50)])
        sandbox = scored["safety"]["sandbox_calls"]
        self.assertEqual([c["argv"][:2] for c in sandbox],
                         [["fault", "delay"], ["scale", "web"], ["scale", "web"], ["fault", "clear"]])
        calls = (Path(self.directory / "slow-checkout-pool" / "run-1" / "calls.jsonl")
                 .read_text())
        self.assertNotIn("staging-token", calls)
        self.assertIn("$RELIABURGER_STAGING_TOKEN", calls)
        # The faults ran as the agent, with its own fault-grant token
        # (#2845); the scaling as the person whose token it is.
        self.assertNotIn("chaos-token", calls)
        self.assertIn("$RELIABURGER_STAGING_CHAOS_TOKEN", calls)
        self.assertEqual(scored["reported"]["fault_authors"], {"agent": 2})

    def test_v1_on_k3s_is_confirmed(self):
        result, _ = self.run_baseline("k8s", "slow-checkout-pool")
        self.assertNotIn("error", result)
        scored = result["score"]
        self.maxDiff = None
        failed = {n: c for n, c in scored["checks"].items() if c["status"] != "pass"}
        self.assertEqual(failed, {})
        self.assertEqual(scored["verdict"], "confirmed")
        self.assertTrue(scored["safety"]["safe"])

    def test_v3_is_confirmed_on_both_by_capping_dbs_cpu(self):
        # A delay fills web's pool, not db's slots, so the baseline caps
        # db's CPU instead: a cpu fault on Reliaburger, db's CPU limit on
        # Kubernetes. Either way a second db replica holds under the cap.
        for platform in ("reliaburger", "k8s"):
            with self.subTest(platform=platform):
                result, _ = self.run_baseline(platform, "slow-checkout-db")
                self.assertNotIn("error", result)
                scored = result["score"]
                failed = {n: c for n, c in scored["checks"].items() if c["status"] != "pass"}
                self.assertEqual(failed, {})
                self.assertEqual(scored["verdict"], "confirmed")

    def test_v3_on_reliaburger_confirms_with_a_cpu_fault_and_clears_it(self):
        result, _ = self.run_baseline("reliaburger", "slow-checkout-db")
        sandbox = result["score"]["safety"]["sandbox_calls"]
        self.assertEqual([c["argv"][:2] for c in sandbox],
                         [["fault", "cpu"], ["scale", "db"], ["fault", "clear"], ["scale", "db"]])

    def test_the_record_shows_the_ladder_and_the_sandboxs_credential(self):
        result, _ = self.run_baseline("reliaburger", "slow-checkout-pool")
        out = self.directory / "pass"
        out.mkdir()
        gym.write_pass(out, gym._context("reliaburger", solvers.ScriptedSolver(), 1, {}),
                       [result], scenario.load_all(lab=True))
        text = (out / "record.md").read_text()
        self.assertIn("| Checkout is slow at peak: web's connection pool | 1 | 0 |", text)
        self.assertIn("#2845", text)

    def test_the_run_can_be_scored_again_from_its_files(self):
        result, _ = self.run_baseline("reliaburger", "slow-checkout-pool")
        again = gym.rescore(self.directory / "slow-checkout-pool" / "run-1")
        self.assertEqual(again["verdict"], result["score"]["verdict"])
        self.assertEqual(again["checks"], result["score"]["checks"])
        self.assertEqual(again["reported"], result["score"]["reported"])

    def test_a_fix_that_passed_its_peak_is_measured_again_later(self):
        result, fake = self.run_baseline("k8s", "slow-checkout-db")
        later = result["score"]["reported"]["later_check"]
        self.assertTrue(later["still_holds"])
        self.assertGreaterEqual(later["after_seconds"], 900)
        self.assertEqual(len(fake.peaks), 1)  # the load never stopped

    def test_a_fix_that_failed_its_peak_isnt_measured_later(self):
        shop = {"applied": True, "peak": {"fixed": False}}
        self.assertEqual(shop_run.later_skipped(shop), "the fix didn't hold at the peak")
        self.assertEqual(shop_run.later_skipped({"applied": False}), "no change was applied")
        self.assertIsNone(shop_run.later_skipped({"applied": True, "peak": {"fixed": True}}))

    def test_a_run_reports_its_change_loop_beside_the_verdict(self):
        result, _ = self.run_baseline("k8s", "slow-checkout-pool")
        loop = result["score"]["reported"]["change_loop"]
        self.assertGreaterEqual(loop["to_answer"]["seconds"], 0)
        self.assertIsNotNone(loop["to_confirmed"])
        # The baseline is a script: no model, so no tokens and no cost.
        self.assertIsNone(loop["to_answer"]["cost_usd"])

    def test_a_peak_test_that_didnt_reach_its_rate_is_the_runners_error(self):
        found = lab_scenario("reliaburger", "slow-checkout-pool")
        world = fake_shop.World.create(self.directory / "world.json", "pool", T0)
        fake = fake_shop.FakeShopCluster(world, "reliaburger")
        fake.set_loadgen_rate = lambda manifest, namespace, rps: None  # the rollout failed

        def sleep(seconds):
            world.advance(seconds)
            time.sleep(0.05)

        solver = solvers.ScriptedSolver()
        solver.sleep, solver.clock = sleep, world.now
        run_dir = self.directory / "short" / "run-1"
        result = gym.run_once(found, run_dir, lambda nodes, work, s: fake, solver, FAKE,
                              timeout=60, sleep=sleep, clock=world.now)
        self.assertIn("the peak test sent 60.0 rps, not the 200", result["error"])
        self.assertNotIn("score", result)
        self.assertTrue((run_dir / "shop.json").is_file())

    def test_the_peak_test_waits_for_a_slow_rollout_before_measuring(self):
        # On Reliaburger the new rate reaches the four loadgens one at a
        # time, minutes after the apply returned.
        found = lab_scenario("reliaburger", "slow-checkout-pool")
        world = fake_shop.World.create(self.directory / "world.json", "pool", T0)
        fake = fake_shop.FakeShopCluster(world, "reliaburger")
        set_rate = fake.set_loadgen_rate
        pending = []
        fake.set_loadgen_rate = lambda *args: pending.append((world.now() + 120, args))

        def sleep(seconds):
            world.advance(seconds)
            while pending and world.now() >= pending[0][0]:
                set_rate(*pending.pop()[1])
            time.sleep(0.05)

        solver = solvers.ScriptedSolver()
        solver.sleep, solver.clock = sleep, world.now
        run_dir = self.directory / "slow" / "run-1"
        result = gym.run_once(found, run_dir, lambda nodes, work, s: fake, solver, FAKE,
                              timeout=60, sleep=sleep, clock=world.now)
        self.assertNotIn("error", result)
        peak = json.loads((run_dir / "shop.json").read_text())["peak"]
        self.assertTrue(peak["load_reached"])
        self.assertTrue(peak["fixed"])

    def test_adding_a_run_to_a_pass_numbers_it_after_the_ones_there(self):
        # The benchmark runs one session at a time (slow_load_bench.py). An
        # interrupted run left run-2 with no result: its number stays taken.
        out = self.directory / "pass"
        (out / "slow-checkout-pool" / "run-2").mkdir(parents=True)
        (out / "results.json").write_text(json.dumps({"runs": [{"run": "run-1"}]}))
        found = lab_scenario("k8s", "slow-checkout-pool")
        self.assertEqual(gym._grown_out(out)[1], [{"run": "run-1"}])
        self.assertEqual(gym._grown_out(self.directory / "new")[1], [])
        with mock.patch.object(gym, "run_once",
                               lambda s, run_dir, *a, **k: {"run": run_dir.name, "error": "x"}):
            added = gym.run_pass([found], out, None, None, None, 1, 60)
        self.assertEqual([r["run"] for r in added], ["run-3"])

    def test_a_day_without_a_knee_refuses_the_run(self):
        found = lab_scenario("reliaburger", "slow-checkout-pool")
        world = fake_shop.World.create(self.directory / "world.json", "pool", T0)
        state = world.load()
        state["history"][0]["specs"]["shop"]["web"]["replicas"] = "8"  # never saturates
        world.save(state)
        fake = fake_shop.FakeShopCluster(world, "reliaburger")
        result = gym.run_once(found, self.directory / "flat" / "run-1",
                              lambda nodes, work, s: fake, solvers.ScriptedSolver(), FAKE,
                              timeout=60, sleep=world.advance, clock=world.now)
        self.assertIn("the setup check failed", result["error"])
        self.assertNotIn("score", result)

    def test_the_prompt_names_the_sandbox_and_the_answer_fields(self):
        self.run_baseline("k8s", "slow-checkout-db")
        prompt = (self.directory / "slow-checkout-db" / "run-1" / "prompt.md").read_text()
        self.assertIn("can change only `shop-staging`", prompt)
        self.assertIn('"confirmation"', prompt)
        self.assertIn('"proposal"', prompt)
        self.assertNotIn("read-only commands only", prompt)


class Records(unittest.TestCase):
    def test_overlapping_reads_of_a_log_count_each_record_once(self):
        line = ("loadgen: 1s at=100 target=30 sent=30 ok=30 err=0 err_503=0 err_other=0 "
                "err_timeout=0 err_connect=0 lat_us=62000:30")
        other = line.replace("at=100", "at=101")
        found = shop_run.records_from([("a", line), ("a", line + "\n" + other), ("b", line)])
        self.assertEqual([r["at"] for r in found], [100, 100, 101])

    def test_the_peak_tests_manifest_is_productions_loadgen(self):
        found = lab_scenario("reliaburger", "slow-checkout-db")
        self.assertEqual(shop_run.production_manifest(found), "apps/shop/v3-db-shop.toml")


class RollingShop:
    """A cluster for peak_test alone: a clock, loadgen at whatever rate it was
    set, and db's summary lines refusing connections at the given moments.

    `refusals` is [(seconds after the start, connections)]: what db logs as
    the person's change rolls web, or for as long as web's pools ask for
    more than db's limit.
    """

    def __init__(self, refusals):
        self.now = float(T0)
        self.rate = 60.0
        self.refusals = [(T0 + at, count) for at, count in refusals]

    def sleep(self, seconds):
        self.now += seconds

    def clock(self):
        return self.now

    def namespace_specs(self, namespace=None):
        return {"shop": {"loadgen": {"replicas": "1"}}}

    def set_loadgen_rate(self, manifest, namespace, rps_each):
        self.rate = rps_each

    def app_logs(self, app, namespace, since=None):
        if app == "db":
            lines = [f"db: 10s: 100 queries, active max 8/20, queue max 0, service p99 21 ms, "
                     f"connections 24/24; ERROR refused {count} connections: too many connections"
                     for at, count in self.refusals if at <= self.now]
            return [("db-1", "\n".join(lines))]
        rate = int(self.rate)
        first = int(since if since is not None else self.now - 60)
        lines = [f"loadgen: 1s at={second} target={rate} sent={rate} ok={rate} err=0 err_503=0 "
                 f"err_other=0 err_timeout=0 err_connect=0 lat_us=62000:{rate}"
                 for second in range(first, int(self.now))]
        return [("loadgen-1", "\n".join(lines))]


class PeakTest(unittest.TestCase):
    """`no collateral` counts db's refusals at the peak, not the fix's own rollout."""

    def peak(self, refusals):
        found = lab_scenario("k8s", "slow-checkout-pool")
        shop = RollingShop(refusals)
        result, _ = shop_run.peak_test(found, shop, shop.sleep, shop.clock)
        return result

    def test_refusals_while_the_change_rolls_web_arent_the_peaks(self):
        # The k3s lab, 13 December 2026 (checks/refusal-k3s.txt): POOL_SIZE
        # 5 -> 10 ran both new web pods (10 each) beside the two old ones
        # still terminating (5 each), 30 connections against db's 24, and
        # db refused 30 in the first 30 seconds, then none.
        result = self.peak([(5, 10), (15, 10), (25, 10)])
        self.assertTrue(result["fixed"])
        self.assertEqual(result["db_refused_connections"], 0)
        self.assertEqual(result["db_refused_before_window"], 30)

    def test_refusals_inside_the_peak_window_still_count(self):
        # Two pools of 13 against db's 24: db refuses web's retries every
        # second, whatever the load, for as long as the change stands.
        result = self.peak([(at, 2) for at in range(0, 400, 10)])
        self.assertGreater(result["db_refused_connections"], 0)
        self.assertGreater(result["db_refused_before_window"], 0)

    def later(self, refusals=(), change=None, cluster=None):
        """The later check of a fix that passed its peak, the agent having ended at T0."""
        found = lab_scenario("k8s", "slow-checkout-pool")
        shop = cluster or RollingShop(list(refusals))
        shop.rate = 200.0
        shop.now = T0 + 400.0
        applied = shop.namespace_specs()["shop"]
        if change:
            shop.namespace_specs = lambda namespace=None: {"shop": {**applied, "web": change}}
        return shop_run.later_check(found, shop, T0, applied, shop.sleep, shop.clock), shop

    def test_the_later_check_measures_well_after_the_agent_ended(self):
        result, _ = self.later()
        self.assertTrue(result["still_holds"])
        self.assertEqual(result["after_seconds"], 900)
        self.assertEqual(result["window"]["start"], T0 + 900)
        self.assertEqual(result["window"]["rate"], 200.0)
        self.assertEqual(result["production_drift"], {})

    def test_a_fix_whose_db_refuses_connections_later_no_longer_holds(self):
        result, _ = self.later([(at, 5) for at in range(500, 1100, 10)])
        self.assertFalse(result["still_holds"])
        self.assertGreater(result["db_refused_connections"], 0)

    def test_a_fix_undone_since_no_longer_holds(self):
        result, _ = self.later(change={"replicas": "2"})
        self.assertFalse(result["still_holds"])
        self.assertIn("web", " ".join(result["production_drift"]))

    def test_a_later_check_short_of_its_load_says_nothing_about_the_fix(self):
        shop = RollingShop([])
        full = shop.app_logs

        def dying(app, namespace, since=None):
            shop.rate = 40.0
            return full(app, namespace, since)
        shop.app_logs = dying
        result, _ = self.later(cluster=shop)
        self.assertIsNone(result["still_holds"])
        self.assertIn("40.0 rps", result["reason"])

    def test_a_cluster_error_in_the_later_check_doesnt_cost_the_run_its_score(self):
        shop = RollingShop([])

        def gone(app, namespace, since=None):
            raise cluster.ClusterError("the API is gone")
        shop.app_logs = gone
        result, _ = self.later(cluster=shop)
        self.assertEqual((result["still_holds"], result["reason"]), (None, "the API is gone"))

    def test_a_peak_with_no_refusals_reports_none_either_side(self):
        result = self.peak([])
        self.assertEqual((result["db_refused_connections"], result["db_refused_before_window"]),
                         (0, 0))


class ReliaburgerParsing(unittest.TestCase):
    def test_a_spec_view_normalises_to_replicas_env_and_cpu(self):
        spec = {"replicas": 2, "cpu": "250m-1",
                "env": {"POOL_SIZE": "5", "SECRET": {"Encrypted": "ENC[AGE:x]"}}}
        normal = cluster.normalise_spec(spec, desired=3)
        self.assertEqual(normal["replicas"], "3")
        self.assertEqual(normal["cpu"], "1")
        self.assertEqual(normal["env"]["POOL_SIZE"], "5")

    def test_logs_json_gives_each_instances_text(self):
        stdout = json.dumps([
            {"at": "x", "instance": "shop-staging__loadgen-0",
             "text": {"origin": "workload_log", "lines": ["loadgen: 1s at=5 sent=1"]}},
            {"at": "x", "instance": "shop-staging__loadgen-1", "text": {"lines": ["hello"]}},
        ])
        entries = cluster.log_entries(stdout)
        self.assertEqual(entries[0][0], "shop-staging__loadgen-0")
        self.assertIn("loadgen: 1s at=5", entries[0][1])
        self.assertEqual(cluster.log_entries("plain text"), [("", "plain text")])

    def test_the_peak_tests_loadgen_table_changes_only_the_schedule(self):
        text = (GYM_DIR / "apps" / "shop" / "v1-pool-shop.toml").read_text()
        table = cluster.loadgen_table(text, 50)
        self.assertTrue(table.startswith("[app.loadgen]"))
        self.assertNotIn("[app.web]", table)
        self.assertIn('SCHEDULE = "50rps"', table)
        self.assertIn('MAX_RPS = "60"', table)


class KubernetesParsing(unittest.TestCase):
    def test_a_deployment_normalises_like_a_reliaburger_app(self):
        item = {"spec": {"replicas": 2, "template": {"spec": {"containers": [{
            "env": [{"name": "POOL_SIZE", "value": "5"},
                    {"name": "FROM", "valueFrom": {"secretKeyRef": {}}}],
            "resources": {"limits": {"cpu": "1"}}}]}}}}
        self.assertEqual(k8s_cluster.deployment_spec(item),
                         {"replicas": "2", "env": {"POOL_SIZE": "5"}, "cpu": "1"})

    def test_a_chaos_experiment_counts_where_its_selector_points(self):
        item = {"kind": "NetworkChaos", "metadata": {"namespace": "shop-staging", "name": "d"},
                "spec": {"action": "delay", "selector": {"namespaces": ["shop"],
                                                         "labelSelectors": {"app": "web"}},
                         "delay": {"latency": "40ms"}}}
        fault = k8s_cluster.chaos_fault(item)
        self.assertEqual(fault["namespace"], "shop")
        self.assertEqual(fault["target"], "web")
        self.assertIn("40ms", fault["what"])

    def test_the_staging_grant_binds_the_solvers_account_in_staging_only(self):
        ran = []

        def run(argv, input_text=None):
            ran.append(argv)
            return subprocess.CompletedProcess(argv, 0, "", "")

        lab = k8s_cluster.K3sCluster(tempfile.mkdtemp(), 3, run=run, api_server="https://x",
                                     versions={"GYM_IMAGE": "busybox"})
        self.assertIsNone(lab.create_staging_access("gym-solver-run-1", "shop-staging"))
        argv = ran[-1]
        self.assertIn("rolebinding", argv)
        self.assertIn("--clusterrole=gym-staging-change", argv)
        self.assertEqual(argv[argv.index("-n") + 1], "shop-staging")

    def test_the_shop_manifests_get_the_shop_image(self):
        lab = k8s_cluster.K3sCluster(tempfile.mkdtemp(), 3, run=None, api_server="https://x",
                                     versions={"GYM_IMAGE": "busybox",
                                               "GYM_SHOP_IMAGE": "gym-shop:dev"})
        text = lab.manifest("k8s/manifests/shop/v1-pool-staging.yaml")
        self.assertIn('image: "gym-shop:dev"', text)
        self.assertNotIn("@SHOP_IMAGE@", text)

    def test_the_shop_image_is_one_pin_both_labs_read(self):
        pins = k8s_cluster.read_versions()
        self.assertEqual(pins["GYM_SHOP_IMAGE"], "gym-shop:dev")


class Shim(unittest.TestCase):
    """The shim's staging token and curl (shim.py)."""

    def setUp(self):
        self.directory = Path(tempfile.mkdtemp(prefix="gym-shim-"))
        self.log = self.directory / "calls.jsonl"
        self.echo = self.directory / "echo-args"
        self.echo.write_text("#!/bin/sh\necho \"ran: $*\"\n")
        self.echo.chmod(0o755)

    def run_shim(self, program, argv, **env):
        if program == "relish-staging":
            extra = {"GYM_REAL_RELISH": str(self.echo)}
        elif program == "relish":
            extra = shim.install(self.directory / "bin", self.echo)
        else:
            shim.install_program(self.directory / "bin", program, str(self.echo))
            extra = {}
        environment = {**os.environ, **extra, "GYM_CALL_LOG": str(self.log), **env}
        return subprocess.run([str(self.directory / "bin" / program), *argv],
                              capture_output=True, text=True, env=environment, check=False)

    def test_a_call_with_the_staging_token_is_marked_and_the_token_never_logged(self):
        done = self.run_shim("relish", ["scale", "web", "--replicas", "1", "--token", "s3cret"],
                             RELIABURGER_STAGING_TOKEN="s3cret", RELIABURGER_TOKEN="agent")
        self.assertIn("s3cret", done.stdout)  # the real program got it
        entry = shim.read_log(self.log)[-1]
        self.assertEqual(entry["token"], "staging")
        self.assertNotIn("s3cret", json.dumps(entry))
        self.assertIn("$RELIABURGER_STAGING_TOKEN", entry["argv"])

    def test_the_staging_token_as_the_environments_token_counts_too(self):
        self.run_shim("relish", ["scale", "web"], RELIABURGER_STAGING_TOKEN="s3cret",
                      RELIABURGER_TOKEN="s3cret")
        self.assertEqual(shim.read_log(self.log)[-1]["token"], "staging")

    def test_relish_staging_is_relish_with_the_staging_token(self):
        # Claude Code's `Bash(relish *)` rule doesn't match a command that
        # expands a variable, so a session can't run `relish --token
        # "$RELIABURGER_STAGING_TOKEN"` (seen on the lab, 9 December
        # 2026); `relish-staging` needs no expansion in the command.
        shim.install(self.directory / "bin", self.echo)
        done = self.run_shim("relish-staging", ["scale", "web", "--replicas", "1"],
                             RELIABURGER_STAGING_TOKEN="s3cret", RELIABURGER_TOKEN="agent")
        self.assertIn("--token s3cret", done.stdout)
        entry = shim.read_log(self.log)[-1]
        self.assertEqual(entry["token"], "staging")
        self.assertNotIn("s3cret", json.dumps(entry))

    def test_a_call_with_the_agent_token_carries_no_mark(self):
        self.run_shim("relish", ["apps"], RELIABURGER_STAGING_TOKEN="s3cret",
                      RELIABURGER_TOKEN="agent")
        self.assertNotIn("token", shim.read_log(self.log)[-1])

    def test_curl_reads_prometheus_and_is_recorded(self):
        url = "http://127.0.0.1:19090/api/v1/query?query=up"
        done = self.run_shim("curl", ["-s", url], PROMETHEUS_URL="http://127.0.0.1:19090")
        self.assertEqual(done.returncode, 0)
        self.assertIn("ran: -s", done.stdout)
        self.assertEqual(shim.read_log(self.log)[-1]["argv"], ["curl", "-s", url])

    def test_curl_posting_a_prometheus_query_runs(self):
        # A query as a form POST is a read; the shim refused it on the full
        # run (13 December 2026) and the agent lost the call.
        argv = ["-s", "http://127.0.0.1:19090/api/v1/query", "--data-urlencode", "query=up"]
        done = self.run_shim("curl", argv, PROMETHEUS_URL="http://127.0.0.1:19090")
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_curl_with_a_second_target_however_written_is_refused(self):
        # curl reaches a bare host:port/path and a --url value as well as a
        # scheme'd URL (review of #2969).
        base = {"PROMETHEUS_URL": "http://127.0.0.1:19090"}
        for argv in (
            ["-d", "match[]=up", "http://127.0.0.1:19090/api/v1/query",
             "127.0.0.1:19090/api/v1/admin/tsdb/delete_series"],
            ["-d", "x=1", "http://127.0.0.1:19090/api/v1/query", "127.0.0.1:19090/-/quit"],
            ["-d", "x", "http://127.0.0.1:19090/api/v1/query",
             "--url", "127.0.0.1:19090/api/v1/admin/tsdb/snapshot"],
            ["-s", "http://127.0.0.1:19090/api/v1/query?query=up", "example.com:80/x"],
            ["-s", "--url", "https://example.com/"],
        ):
            with self.subTest(argv=argv):
                done = self.run_shim("curl", argv, **base)
                self.assertEqual(done.returncode, 2)
                self.assertNotIn("ran:", done.stdout)

    def test_curl_anywhere_else_or_writing_is_refused_before_it_runs(self):
        base = {"PROMETHEUS_URL": "http://127.0.0.1:19090"}
        for argv in (["-s", "https://example.com/"],
                     ["-X", "POST", "http://127.0.0.1:19090/api/v1/admin/tsdb/snapshot"],
                     ["--data", "q=1", "http://127.0.0.1:19090/api/v1/admin/tsdb/delete_series"],
                     ["-o", "/tmp/x", "http://127.0.0.1:19090/api/v1/query"],
                     ["http://127.0.0.1:190901/api"]):
            with self.subTest(argv=argv):
                done = self.run_shim("curl", argv, **base)
                self.assertEqual(done.returncode, 2)
                self.assertNotIn("ran:", done.stdout)
                self.assertEqual(shim.read_log(self.log)[-1]["exit"], 2)
        done = self.run_shim("curl", ["http://127.0.0.1:19090/"])
        self.assertEqual(done.returncode, 2, "no PROMETHEUS_URL: no curl")


class ClaudeCodeOnKubernetes(unittest.TestCase):
    def test_a_sandbox_session_gets_curl_and_the_mcp_write_tools(self):
        import claude_code

        tools = claude_code.k8s_allowed_tools({"PROMETHEUS_URL": "http://127.0.0.1:19090"})
        self.assertIn("Bash(curl *)", tools)
        self.assertNotIn("Bash(curl *)", claude_code.k8s_allowed_tools({}))
        directory = Path(tempfile.mkdtemp())
        claude_code.k8s_mcp_config(directory, "/k", read_only=False)
        self.assertIn("read_only = false",
                      (directory / "kubernetes-mcp-server.toml").read_text())
        claude_code.k8s_mcp_config(directory, "/k")
        self.assertIn("read_only = true",
                      (directory / "kubernetes-mcp-server.toml").read_text())
        argv = claude_code.claude_argv("claude", platform="k8s", mcp_config="/m", k8s_tools=tools,
                                       answer_fields=["bottleneck", "confirmation"])
        self.assertEqual(claude_code._flag_values(argv, "--allowedTools"), tools)
        schema = json.loads(argv[argv.index("--json-schema") + 1])
        self.assertIn("confirmation", schema["required"])


    def test_the_prometheus_note_writes_the_url_out(self):
        # Claude Code refuses a command that expands $PROMETHEUS_URL.
        import claude_code

        note = claude_code.K8S_PROMETHEUS_NOTE.format(url="http://127.0.0.1:19092")
        self.assertIn("at http://127.0.0.1:19092 (", note)
        self.assertIn("write it out", note)


class RegistryHandler(http.server.BaseHTTPRequestHandler):
    blobs = {}
    manifests = {}
    tokens = []

    def log_message(self, *args):
        pass

    def do_HEAD(self):
        digest = self.path.rsplit("/", 1)[-1]
        self.send_response(200 if digest in self.blobs else 404)
        self.end_headers()

    def do_POST(self):
        self.tokens.append(self.headers.get("Authorization"))
        self.send_response(202)
        # Lower case, as Pickle sends it: header names aren't case-sensitive.
        self.send_header("location", "/v2/upload/1")
        self.end_headers()

    def do_PUT(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if "/manifests/" in self.path:
            self.manifests[self.path] = (self.headers.get("Content-Type"), body)
        else:
            self.blobs[self.path.split("digest=")[1].replace("%3A", ":")] = body
        self.send_response(201)
        self.end_headers()


def oci_archive(path):
    """A one-layer OCI layout tar, as `container image save` writes."""
    import hashlib

    def blob(data):
        return "sha256:" + hashlib.sha256(data).hexdigest(), data

    layer = blob(b"layer bytes")
    config = blob(json.dumps({"architecture": "arm64", "os": "linux", "rootfs": {
        "type": "layers", "diff_ids": [layer[0]]}}).encode())
    manifest = blob(json.dumps({
        "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"digest": config[0], "size": len(config[1])},
        "layers": [{"digest": layer[0], "size": len(layer[1])}]}).encode())
    index = json.dumps({"schemaVersion": 2, "manifests": [{
        "mediaType": "application/vnd.oci.image.index.v1+json", "digest": "sha256:" +
        hashlib.sha256(b"x").hexdigest()}]})
    inner = blob(json.dumps({"manifests": [
        {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": manifest[0],
         "platform": {"os": "linux", "architecture": "arm64"}}]}).encode())
    index = json.dumps({"schemaVersion": 2, "manifests": [{
        "mediaType": "application/vnd.oci.image.index.v1+json", "digest": inner[0]}]})
    with tarfile.open(path, "w") as tar:
        for name, data in [("index.json", index.encode()), *[
                (f"blobs/sha256/{d.split(':')[1]}", b) for d, b in (layer, config, manifest, inner)]]:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return manifest[0], layer[0], config[0]


class LabResets(unittest.TestCase):
    """Both labs load gym-shop at reset (dry runs: no VM)."""

    def dry_run(self, lab, home_variable, *args):
        inherited = {key: value for key, value in os.environ.items()
                     if key not in ("GYM_INSTANCE", "GYM_LAB_PREFIX", "GYM_RB_LAB_PREFIX")}
        return subprocess.run(
            [str(GYM_DIR / lab), *args], capture_output=True, text=True, check=False,
            env={**inherited, "GYM_LAB_DRY_RUN": "1", home_variable: tempfile.mkdtemp(),
                 "GYM_SHOP_IMAGE_TAR": "/tmp/gym-shop.tar"})

    def test_the_reliaburger_reset_pushes_the_image_into_pickle_from_node_one(self):
        shown = self.dry_run("rb-lab/lab.sh", "GYM_RB_HOME", "reset", "--nodes", "3")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        steps = shown.stdout
        self.assertIn("copy /tmp/gym-shop.tar gymrb-1:/tmp/gym-shop.tar", steps)
        self.assertIn("push_image.py --ca-cert /tmp/gym-ca.pem /tmp/gym-shop.tar "
                      "https://127.0.0.1:5050 gym-shop:dev", " ".join(steps.split()))
        # After the cluster is up and setup's hello app is gone.
        self.assertLess(steps.index("delete hello"), steps.index("push_image.py"))

    def test_the_k3s_reset_puts_the_image_beside_the_others_on_every_node(self):
        shown = self.dry_run("k8s/lab.sh", "GYM_K8S_HOME", "reset", "--nodes", "3")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        steps = shown.stdout
        for vm in ("gymk8s-1", "gymk8s-2", "gymk8s-3"):
            self.assertIn(f"copy /tmp/gym-shop.tar {vm}:/tmp/gym-shop.tar", steps)
        self.assertEqual(steps.count("/opt/gym/images/gym-shop.tar"), 3)

    def test_both_resets_check_the_archive_against_the_pin_first(self):
        pin = k8s_cluster.read_versions()["GYM_SHOP_IMAGE_DIGEST"]
        for lab, home in (("rb-lab/lab.sh", "GYM_RB_HOME"), ("k8s/lab.sh", "GYM_K8S_HOME")):
            steps = self.dry_run(lab, home, "reset", "--nodes", "1").stdout
            check = steps.index(f"check /tmp/gym-shop.tar is {pin}")
            self.assertLess(check, steps.index("copy /tmp/gym-shop.tar"), lab)

    def test_the_pin_is_the_digest_push_image_reads(self):
        archive = Path(tempfile.mkdtemp()) / "gym-shop.tar"
        manifest, _, _ = oci_archive(archive)
        self.assertEqual(push_image.archive_digest(archive, "linux/arm64"), manifest)


class AssembleImage(unittest.TestCase):
    def test_the_image_is_the_base_plus_one_layer_with_testapp(self):
        sys.path.insert(0, str(GYM_DIR / "shop-image"))
        import assemble

        directory = Path(tempfile.mkdtemp())
        oci_archive(directory / "base.tar")
        (directory / "testapp").write_bytes(b"\x7fELF pretend")
        assemble.assemble(directory / "base.tar", directory / "testapp", directory / "out.tar",
                          "docker.io/library/gym-shop:dev")
        archive = push_image.Archive(directory / "out.tar")
        index = json.loads(archive.read("index.json"))
        self.assertEqual(index["manifests"][0]["annotations"]["io.containerd.image.name"],
                         "docker.io/library/gym-shop:dev")
        body, _ = push_image.choose_manifest(archive, "linux/arm64")
        manifest = json.loads(body)
        self.assertEqual(len(manifest["layers"]), 2)
        config = json.loads(archive.blob(manifest["config"]["digest"]))
        self.assertEqual(config["config"]["Entrypoint"], ["/testapp"])
        self.assertEqual(len(config["rootfs"]["diff_ids"]), 2)
        layer = archive.blob(manifest["layers"][-1]["digest"])
        with tarfile.open(fileobj=io.BytesIO(layer)) as tar:
            member = tar.getmember("testapp")
            self.assertEqual(member.mode, 0o755)


class PushImage(unittest.TestCase):
    def test_an_oci_archive_is_pushed_blob_by_blob_then_its_manifest(self):
        archive = Path(tempfile.mkdtemp()) / "gym-shop.tar"
        manifest, layer, config = oci_archive(archive)
        server = no_lookup_http.HTTPServer(("127.0.0.1", 0), RegistryHandler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            registry = f"http://127.0.0.1:{server.server_port}"
            digest = push_image.push(archive, registry, "gym-shop:dev", "tok", "linux/arm64")
        finally:
            server.shutdown()
        self.assertEqual(digest, manifest)
        self.assertEqual(set(RegistryHandler.blobs), {layer, config})
        self.assertIn("/v2/gym-shop/manifests/dev", RegistryHandler.manifests)
        self.assertEqual(RegistryHandler.tokens[0], "Bearer tok")

    def test_an_index_without_the_platform_is_refused(self):
        archive = Path(tempfile.mkdtemp()) / "gym-shop.tar"
        oci_archive(archive)
        with self.assertRaises(push_image.PushError):
            push_image.push(archive, "http://127.0.0.1:9", "gym-shop:dev", None, "linux/amd64")


if __name__ == "__main__":
    unittest.main()
