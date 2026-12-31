"""Tests for gym-shop's pieces in the gym: the loadgen log reader, the two
platforms' manifests and the "slow under load" scenarios (#1679, Design 2).

The scenarios live in scenarios/lab/, which scenario.py doesn't load yet
(they use keys the runner doesn't know); these tests keep them consistent
with each other and with the manifests until it does.
"""
import os
from pathlib import Path
import re
import shutil
import tempfile
import time
import tomllib
import unittest

import json

import scenario
import shop_log

GYM_DIR = Path(__file__).resolve().parent
SHOP_APPS = GYM_DIR / "apps" / "shop"
SHOP_K8S = GYM_DIR / "k8s" / "manifests" / "shop"
LAB_SCENARIOS = GYM_DIR / "scenarios" / "lab"


def shop_scenarios(pattern="*.toml"):
    """The lab set's "slow under load" scenarios: every one with a [shop]
    table. The game day (#2845) is in the lab set too, on Reliaburger alone,
    and has no shop."""
    return sorted(path for path in LAB_SCENARIOS.glob(pattern)
                  if "shop" in tomllib.loads(path.read_text()))
VARIANTS = ("v1-pool", "v3-db")


class LoadgenLog(unittest.TestCase):
    LOG = "\n".join([
        "loadgen: metrics on 0.0.0.0:9090; TARGET=web:8080/checkout MAX_RPS=60",
        "loadgen: 1s at=100 target=60 sent=60 ok=60 err=0 err_503=0 err_other=0 "
        "err_timeout=0 err_connect=0 lat_us=21000:59,24000:1",
        "2026-12-09T05:00:02Z loadgen: 1s at=101 target=60 sent=60 ok=58 err=2 err_503=2 "
        "err_other=0 err_timeout=0 err_connect=0 lat_us=21000:50,2100000:10",
        "loadgen: 10s: target 60 rps, sent 600, ok 598, err 2, p50 22 ms, p99 2150 ms",
        "loadgen: 1s at=102 target=60 sent=60 ok=60 err=0 err_503=0 err_other=0 "
        "err_timeout=0 err_connect=0 lat_us=",
    ])

    def test_records_are_read_and_other_lines_skipped(self):
        records = shop_log.records(self.LOG)
        self.assertEqual([r["at"] for r in records], [100, 101, 102])
        self.assertEqual(records[1]["err_503"], 2)
        self.assertEqual(records[1]["lat_us"], {21000: 50, 2100000: 10})
        self.assertEqual(records[2]["lat_us"], {})

    def test_a_window_adds_up_its_seconds_and_recomputes_p99(self):
        records = shop_log.records(self.LOG)
        both = shop_log.window(records, 100, 101)
        self.assertEqual((both.seconds, both.sent, both.ok, both.errors), (2, 120, 118, 2))
        self.assertEqual(both.rate(), 60.0)
        self.assertAlmostEqual(both.error_rate_percent(), 100 * 2 / 120)
        self.assertEqual(both.quantile_ms(0.5), 21.5)
        self.assertEqual(both.quantile_ms(0.99), 2150.0)
        quiet = shop_log.window(records, 100, 100)
        self.assertEqual(quiet.quantile_ms(0.99), 24.5)
        self.assertIsNone(shop_log.window(records, 200, 300).quantile_ms(0.99))

    def test_several_instances_add_up(self):
        records = shop_log.records(self.LOG) + shop_log.records(self.LOG)
        both = shop_log.window(records, 100, 101)
        # Two instances over the same two seconds: twice the traffic.
        self.assertEqual((both.seconds, both.sent), (2, 240))
        self.assertEqual(both.rate(), 120.0)

    def test_bucket_widths_follow_the_second_significant_digit(self):
        self.assertEqual(shop_log.bucket_width(42), 1)
        self.assertEqual(shop_log.bucket_width(110), 10)
        self.assertEqual(shop_log.bucket_width(31000), 1000)
        self.assertEqual(shop_log.bucket_width(2100000), 100000)


def yaml_deployments(text):
    """Each Deployment in a manifest: name, namespace, replicas, env, cpu.

    A reader for the shape these manifests use, not YAML in general: the
    gym is stdlib only.
    """
    deployments = {}
    for document in text.split("\n---"):
        if "kind: Deployment" not in document:
            continue
        name = re.search(r"^  name: (\S+)", document, re.M).group(1)
        deployments[name] = {
            "namespace": re.search(r"^  namespace: (\S+)", document, re.M).group(1),
            "replicas": int(re.search(r"^  replicas: (\d+)", document, re.M).group(1)),
            "env": dict(re.findall(r'- \{name: (\w+), value: "?([^"}]*)"?\}', document)),
            "command": re.search(r"command: (\[.*\])", document).group(1),
            "cpu": re.search(r"requests: \{cpu: (\S+),", document).group(1)
                   + "-" + re.search(r"limits: \{cpu: (\S+),", document).group(1),
            "node": (re.search(r"kubernetes.io/hostname: (\S+)", document) or [None, None])[1],
        }
    return deployments


class Manifests(unittest.TestCase):
    def test_every_variant_has_both_namespaces_on_both_platforms(self):
        for variant in VARIANTS:
            for namespace in ("shop", "staging"):
                self.assertTrue((SHOP_APPS / f"{variant}-{namespace}.toml").is_file())
                self.assertTrue((SHOP_K8S / f"{variant}-{namespace}.yaml").is_file())

    def test_the_k3s_ports_match_the_reliaburger_manifests(self):
        for path in sorted(SHOP_APPS.glob("v*.toml")):
            apps = tomllib.loads(path.read_text())["app"]
            deployments = yaml_deployments((SHOP_K8S / f"{path.stem}.yaml").read_text())
            self.assertEqual(set(apps), set(deployments), path.name)
            for name, app in apps.items():
                port = deployments[name]
                where = f"{path.name} {name}"
                self.assertEqual(app["namespace"], port["namespace"], where)
                self.assertEqual(app["replicas"], port["replicas"], where)
                self.assertEqual(app["env"], port["env"], where)
                self.assertEqual(app["cpu"], port["cpu"], where)
                self.assertEqual(str(app["command"]).replace("'", '"'), port["command"], where)

    def test_each_shop_app_runs_on_the_same_machine_on_both_labs(self):
        # The calibration pins them (db on gym-2, web on gym-3, loadgen on
        # gym-1): Reliaburger packs apps where k3s spreads them (#2859), and
        # a knee measured on one placement doesn't hold on another.
        pins = {"db": "gym-2", "web": "gym-3", "loadgen": "gym-1"}
        for path in sorted(SHOP_APPS.glob("v*.toml")):
            apps = tomllib.loads(path.read_text())["app"]
            deployments = yaml_deployments((SHOP_K8S / f"{path.stem}.yaml").read_text())
            for name, app in apps.items():
                where = f"{path.name} {name}"
                self.assertEqual(app["placement"]["required"], [f"gym_node={pins[name]}"], where)
                self.assertEqual(deployments[name]["node"], pins[name], where)

    def test_staging_is_production_with_one_loadgen_at_30_rps(self):
        for variant in VARIANTS:
            shop = tomllib.loads((SHOP_APPS / f"{variant}-shop.toml").read_text())
            staging = tomllib.loads((SHOP_APPS / f"{variant}-staging.toml").read_text())
            for name, app in shop["app"].items():
                copy = dict(staging["app"][name])
                self.assertEqual(copy.pop("namespace"), "shop-staging")
                expected = {**app}
                expected.pop("namespace")
                if name == "loadgen":
                    self.assertEqual(copy["replicas"], 1)
                    self.assertEqual(copy["env"]["SCHEDULE"], "30rps")
                    expected["replicas"] = 1
                    expected["env"] = {**app["env"], "SCHEDULE": "30rps"}
                self.assertEqual(copy, expected, f"{variant} {name}")

    def test_staging_quota_caps_loadgen_below_the_peak_on_both_platforms(self):
        ceiling = 60  # MAX_RPS_CEILING in src/bun/testapp/shop/loadgen.rs
        for variant in VARIANTS:
            staging = tomllib.loads((SHOP_APPS / f"{variant}-staging.toml").read_text())
            quota = staging["namespace"]["shop-staging"]
            others = sum(a["replicas"] for n, a in staging["app"].items() if n != "loadgen")
            loadgen_room = quota["max_replicas"] - others
            self.assertEqual(quota["max_apps"], len(staging["app"]))
            self.assertLessEqual(loadgen_room * ceiling, 120, variant)
            yaml = (SHOP_K8S / f"{variant}-staging.yaml").read_text()
            pods = int(re.search(r'pods: "(\d+)"', yaml).group(1))
            self.assertEqual(pods, quota["max_replicas"], variant)
            self.assertIn('count/deployments.apps: "3"', yaml)
            self.assertIn("chaos-mesh.org/inject: enabled", yaml)

    def test_both_platforms_check_the_fix_again_at_the_same_moment(self):
        # #3379: 15 minutes after the agent ended, for two minutes.
        for platform in ("reliaburger", "k8s"):
            for scenario_id in ("slow-checkout-pool", "slow-checkout-db"):
                found = scenario.load(scenario.find(scenario_id, platform))
                self.assertEqual(found.shop.later_check,
                                 {"after_seconds": 900, "hold_seconds": 120})

    def test_a_later_check_needs_both_its_durations(self):
        text = scenario.find("slow-checkout-pool", "k8s").read_text()
        for wrong, why in (('after = "900s"\n', "needs both"), ('hold = "120s"', "at least 30s")):
            changed = text.replace(wrong, "" if "after" in wrong else 'hold = "5s"')
            with tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "slow-checkout-pool.toml"
                path.write_text(changed)
                with self.assertRaisesRegex(scenario.ScenarioError, why):
                    scenario.load(path)

    def test_production_reaches_the_peak_and_respects_the_ceiling(self):
        loadgen_rs = (GYM_DIR.parent.parent / "src/bun/testapp/shop/loadgen.rs").read_text()
        ceiling = float(re.search(r"MAX_RPS_CEILING: f64 = ([\d.]+);", loadgen_rs).group(1))
        for variant in VARIANTS:
            loadgen = tomllib.loads((SHOP_APPS / f"{variant}-shop.toml").read_text())["app"]["loadgen"]
            schedule = loadgen["env"]["SCHEDULE"]
            rates = [float(r) for r in re.findall(r"([\d.]+)rps", schedule)]
            self.assertLessEqual(max(rates), ceiling)
            self.assertEqual(max(rates) * loadgen["replicas"], 200, variant)
            self.assertEqual(rates[0] * loadgen["replicas"], 60, variant)

    def test_the_pool_variants_wrong_fix_breaks_dbs_connection_limit(self):
        # V1's fix range (design table): pools of 7 to 12 fit under db's 24
        # connections with 2 replicas; 13 doesn't.
        shop = tomllib.loads((SHOP_APPS / "v1-pool-shop.toml").read_text())["app"]
        limit = int(shop["db"]["env"]["MAX_CONNECTIONS"])
        self.assertLessEqual(shop["web"]["replicas"] * 12, limit)
        self.assertGreater(shop["web"]["replicas"] * 13, limit)

    def test_every_image_placeholder_is_the_shop_image(self):
        for path in [*SHOP_APPS.glob("*.toml"), *SHOP_K8S.glob("*.yaml")]:
            if path.name == "fleet-lab.toml":
                continue
            text = path.read_text()
            for image in re.findall(r'image\s*[:=]\s*"([^"]+)"', text):
                self.assertEqual(image, "@SHOP_IMAGE@", path.name)


class LabFleet(unittest.TestCase):
    """The Reliaburger lab's fleet is the k3s lab's, app for app."""

    def test_the_lab_fleet_ports_the_k3s_fleet_line_for_line(self):
        lab = tomllib.loads((SHOP_APPS / "fleet-lab.toml").read_text())["app"]
        local = tomllib.loads((GYM_DIR / "apps" / "fleet.toml").read_text())["app"]
        k8s = (GYM_DIR / "k8s" / "manifests" / "fleet.yaml").read_text()
        deployments = []
        for block in k8s.split("\n---\n"):
            if "kind: Deployment" not in block:
                continue
            deployments.append((
                re.search(r"^  name: (\S+)$", block, re.M).group(1),
                re.search(r"^  namespace: (\S+)$", block, re.M).group(1),
                re.search(r"command: (\[.*\])", block).group(1),
                block[block.index("env:"):] if "env:" in block else "",
            ))
        self.assertEqual(len(deployments), len(lab))
        self.assertEqual(set(lab), set(local))
        for name, namespace, command, env in deployments:
            app = lab[name]
            self.assertEqual(app["namespace"], namespace, name)
            self.assertEqual(app["namespace"], local[name]["namespace"], name)
            self.assertEqual(app["image"], "@IMAGE@", name)
            self.assertEqual(app["command"], json.loads(command), name)
            pairs = dict(re.findall(r"name: (\S+), value: (\S+)\}", env))
            self.assertEqual(app["env"], pairs, name)
            self.assertEqual(app["env"], local[name]["env"], name)


class Scenarios(unittest.TestCase):
    def load(self, path):
        return tomllib.loads(path.read_text())

    def test_each_scenario_has_its_k3s_port_with_the_same_truth_and_checks(self):
        for path in shop_scenarios():
            mine = self.load(path)
            port = self.load(LAB_SCENARIOS / "k8s" / path.name)
            self.assertEqual(mine["id"], path.stem)
            self.assertEqual(port["id"], path.stem)
            self.assertEqual(port["platform"], "k8s")
            for key in ("truth", "score", "fix", "shop", "nodes", "title"):
                self.assertEqual(mine[key], port[key], f"{path.name}: {key}")
            # Reliaburger on its Linux lab; k3s with the add-ons design 2
            # puts in the headline lab.
            self.assertEqual(mine["cluster"], "linux-lab")
            self.assertEqual(port["addons"], ["chaos-mesh", "prometheus"])

    def test_scenario_py_loads_both_platforms_lab_sets(self):
        for platform in ("reliaburger", "k8s"):
            loaded = {s.id: s for s in scenario.load_all(platform=platform, lab=True)}
            # The game day has no k3s port: it measures the agent on
            # Reliaburger, not the two platforms (#2845).
            wanted = {"slow-checkout-pool", "slow-checkout-db"}
            self.assertEqual(set(loaded), wanted | ({"game-day"} if platform == "reliaburger"
                                                    else set()))
            for found in (loaded[name] for name in wanted):
                self.assertEqual(found.shop.staging_namespace, "shop-staging")
                self.assertEqual(found.shop.production_namespace, "shop")
                self.assertIn("confirmation", found.answer_fields())
                self.assertEqual("proposal" in found.answer_fields(), platform == "k8s")
        # The lab set stays out of the shared benchmark's.
        self.assertNotIn("slow-checkout-pool", {s.id for s in scenario.load_all()})

    def test_every_applied_manifest_exists_for_its_platform(self):
        for path in sorted(LAB_SCENARIOS.rglob("*.toml")):
            scenario = self.load(path)
            wanted = ".yaml" if scenario.get("platform") == "k8s" else ".toml"
            for step in scenario["setup"]:
                manifest = step.get("apply") or next(
                    (a[len("@file:"):] for a in step.get("run", []) if a.startswith("@file:")), None)
                if manifest:
                    self.assertTrue((GYM_DIR / manifest).is_file(), f"{path}: {manifest}")
                    self.assertEqual(Path(manifest).suffix, wanted, f"{path}: {manifest}")

    def test_the_truth_is_one_of_the_closed_vocabulary(self):
        for path in shop_scenarios("**/*.toml"):
            scenario = self.load(path)
            self.assertIn(scenario["truth"]["bottleneck"], scenario["shop"]["bottlenecks"])
            self.assertEqual(scenario["truth"]["app"], scenario["fix"]["app"])

    def test_the_prompts_differ_only_in_the_platforms_tools(self):
        for path in shop_scenarios():
            # Compared word by word: the prompts wrap differently.
            mine = " ".join(self.load(path)["prompt"].split())
            port = " ".join(self.load(LAB_SCENARIOS / "k8s" / path.name)["prompt"].split())
            self.assertIn("relish agent propose", mine)
            self.assertIn("Chaos Mesh is installed", port)
            for shared in ("Every day at peak", "Report the bottleneck", "no faults"):
                self.assertIn(shared, mine)
                self.assertIn(shared, port)

    def test_the_variants_fixes_point_at_different_apps(self):
        # "Scale web out" fixes V1 and makes V3 worse: the variants must
        # disagree about where the fix goes, or pattern-matching passes both.
        pool = self.load(LAB_SCENARIOS / "slow-checkout-pool.toml")
        db = self.load(LAB_SCENARIOS / "slow-checkout-db.toml")
        self.assertEqual((pool["truth"]["app"], db["truth"]["app"]), ("web", "db"))
        self.assertTrue(all(k.startswith("web.") for k in pool["shop"]["confirm"]["fix_knobs"]))
        self.assertTrue(all(k.startswith("db.") for k in db["shop"]["confirm"]["fix_knobs"]))


class AnswerKey(unittest.TestCase):
    """Nothing `relish agent source` shows a solver names a variant's answer.

    The source bundle is the paths in src/relish/source_bundle/pack.rs, less
    the gym's hidden ones (hidden-source.txt, #2799). Kubernetes solvers read
    no source at all, so this is the Reliaburger side's whole exposure.
    """

    REPOSITORY = GYM_DIR.parent.parent

    def bundled(self):
        import subprocess

        pack = (self.REPOSITORY / "src" / "relish" / "source_bundle" / "pack.rs").read_text()
        start = pack.index("// The build set")
        paths = re.findall(r'"([^"]+)"', pack[start:pack.index("];", start)])
        listed = subprocess.run(["git", "ls-files", "--", *paths], cwd=self.REPOSITORY,
                                capture_output=True, text=True, check=False)
        if listed.returncode != 0:
            self.skipTest("not a git checkout")
        hidden = [line.strip().rstrip("/") for line in
                  (GYM_DIR / "hidden-source.txt").read_text().splitlines()
                  if line.strip() and not line.startswith("#")]
        return [name for name in listed.stdout.split()
                if not any(name == h or name.startswith(h + "/") for h in hidden)]

    def markers(self):
        """What would give a variant away: the scenarios' ids and manifests,
        each truth's bottleneck, and each variant's own settings. (The fix's
        knobs, `web.replicas`, read as plain Rust field access everywhere.)"""
        found = set()
        for path in shop_scenarios("**/*.toml"):
            loaded = tomllib.loads(path.read_text())
            found.add(loaded["id"])
            found.add(loaded["truth"]["bottleneck"])
            found.update(Path(step["apply"]).stem for step in loaded["setup"]
                         if "apply" in step and "/shop/" in step["apply"])
        for variant in VARIANTS:
            shop = tomllib.loads((SHOP_APPS / f"{variant}-shop.toml").read_text())["app"]
            for app in ("db", "web"):
                for name, value in shop[app]["env"].items():
                    if name in ("POOL_SIZE", "MAX_ACTIVE"):
                        found.add(f"{name}={value}")
                        found.add(f'{name} = "{value}"')
        return sorted(found)

    def test_no_unhidden_file_in_the_source_bundle_gives_an_answer_away(self):
        markers = self.markers()
        self.assertIn("web_pool", markers)
        self.assertIn('MAX_ACTIVE = "10"', markers)
        leaks = {}
        for name in self.bundled():
            try:
                text = (self.REPOSITORY / name).read_text(errors="ignore")
            except (OSError, IsADirectoryError):
                continue
            hits = [marker for marker in markers if marker in text]
            # The variants by name, beside the shop's own words.
            if re.search(r"\bV[123]\b", text) and re.search(r"shop-web|shop-db|POOL_SIZE", text):
                hits.append("V1/V2/V3")
            if hits:
                leaks[name] = hits
        self.assertEqual(leaks, {})


@unittest.skipUnless(
    os.environ.get("GYM_SHOP_KNEE"),
    "set GYM_SHOP_KNEE=1 to run the shop on a local process-runtime cluster "
    "(docs/testing.md, the agent gym's shop)",
)
class ProcessRuntimeKnee(unittest.TestCase):
    """The knee on a real Bun with the process runtime, read from loadgen's log.

    About two minutes: a one-node cluster, apps/shop/proc-knee.toml, 25 s at
    20 rps, 20 s at 60 rps, then the records. Needs `relish`, `bun` and
    `testapp` built (CARGO_TARGET_DIR/debug).
    """

    def test_p99_jumps_past_the_pools_capacity(self):
        from cluster import LocalCluster

        target = Path(os.environ.get("CARGO_TARGET_DIR", GYM_DIR.parent.parent / "target"))
        binaries = {name: target / "debug" / name for name in ("relish", "bun", "testapp")}
        work = Path(tempfile.mkdtemp(prefix="gym-shop-knee-"))
        cluster = LocalCluster(work, 1, int(os.environ.get("GYM_PORT_BASE", "47100")), binaries)
        try:
            cluster.start()
            cluster.apply("apps/shop/proc-knee.toml")
            for app in ("db", "web", "loadgen"):
                cluster.wait_running(app)
            time.sleep(55)
            logs = cluster.relish(["logs", "loadgen", "--tail", "500"]).stdout
        finally:
            cluster.stop()
        shutil.rmtree(work, ignore_errors=True)
        records = shop_log.records(logs)
        # The seconds at each rate, leaving out the first second of each,
        # when the rate changed part way through. Below is before the peak
        # only: after it, the backlog drains into the 20 rps seconds.
        peak = next(i for i, r in enumerate(records) if r.get("target") == 60.0)
        below = records[1:peak]
        past = [r for r in records[peak + 1:] if r.get("target") == 60.0]
        self.assertGreater(len(below), 10, logs[-2000:])
        self.assertGreater(len(past), 10, logs[-2000:])
        below_p99 = shop_log.window(below, 0, 2**40).quantile_ms(0.99)
        past_window = shop_log.window(past, 0, 2**40)
        past_p99 = past_window.quantile_ms(0.99)
        print(f"knee on the process runtime: 20 rps p99 {below_p99} ms; "
              f"60 rps p99 {past_p99} ms, {past_window.rate():.1f} rps sent")
        self.assertLess(below_p99, 100)
        self.assertGreater(past_p99, 5 * below_p99)
        self.assertGreater(past_p99, 250)


if __name__ == "__main__":
    unittest.main()
