"""Tests for shop_calibrate.py, the knee sweep (#1679, design 2): the
staircase schedule, the same change made to both platforms' manifests, and
the per-step figures read back from loadgen's records. Nothing here needs a
VM; the sweeps themselves run on the labs.
"""
from pathlib import Path
import sys
import tomllib
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import shop_calibrate

GYM_DIR = Path(__file__).resolve().parent
SHOP_TOML = (GYM_DIR / "apps/shop/v1-pool-shop.toml").read_text()
SHOP_YAML = (GYM_DIR / "k8s/manifests/shop/v1-pool-shop.yaml").read_text()


def record(at, target, sent, ok, err, latency_us):
    return (f"loadgen: 1s at={at} target={target} sent={sent} ok={ok} err={err} "
            f"err_503=0 err_other=0 err_timeout={err} err_connect=0 lat_us={latency_us}:{ok + err}")


class Staircase(unittest.TestCase):
    def test_each_step_is_its_total_split_over_the_instances(self):
        self.assertEqual(shop_calibrate.staircase([60, 100], 4, 40), "15rps; hold 40s; 25rps")


class Settings(unittest.TestCase):
    def test_replicas_env_and_placement_change_on_reliaburger(self):
        text = shop_calibrate.set_rb(SHOP_TOML, "web", "replicas", "4")
        text = shop_calibrate.set_rb(text, "web", "POOL_SIZE", "10")
        text = shop_calibrate.set_rb(text, "db", "placement", "gym-3")
        apps = tomllib.loads(text)["app"]
        self.assertEqual(apps["web"]["replicas"], 4)
        self.assertEqual(apps["web"]["env"]["POOL_SIZE"], "10")
        self.assertEqual(apps["db"]["placement"]["required"], ["gym_node=gym-3"])
        self.assertEqual(apps["loadgen"]["replicas"], 4)

    def test_the_same_changes_on_kubernetes(self):
        text = shop_calibrate.set_k8s(SHOP_YAML, "web", "replicas", "4")
        text = shop_calibrate.set_k8s(text, "web", "POOL_SIZE", "10")
        text = shop_calibrate.set_k8s(text, "db", "placement", "gym-3")
        self.assertEqual(shop_calibrate.replicas_of(text, "web", "k8s"), 4)
        self.assertIn('- {name: POOL_SIZE, value: "10"}', text)
        self.assertEqual(text.count("kubernetes.io/hostname: gym-3"), 2)  # db's and web's

    def test_an_unknown_app_is_refused(self):
        with self.assertRaises(ValueError):
            shop_calibrate.set_rb(SHOP_TOML, "cache", "replicas", "2")
        with self.assertRaises(ValueError):
            shop_calibrate.set_k8s(SHOP_YAML, "cache", "replicas", "2")


class Steps(unittest.TestCase):
    def test_each_steps_warmup_is_skipped_and_instances_add_up(self):
        lines = []
        for instance in ("a", "b"):
            text = [record(100 + s, 30, 30, 30, 0, 60000) for s in range(10)]
            text += [record(110 + s, 50, 50, 40, 10, 2000000) for s in range(10)]
            lines.append((instance, "\n".join(text)))
        windows = shop_calibrate.steps_from(lines, [60, 100], 2, warmup=4)
        self.assertEqual(windows[60].seconds, 6)
        self.assertEqual(windows[60].sent, 2 * 6 * 30)
        self.assertEqual(windows[100].errors, 2 * 6 * 10)
        self.assertGreater(windows[100].quantile_ms(0.99), 1000)

    def test_records_from_before_the_deployment_are_ignored(self):
        old = ("a", record(90, 30, 30, 0, 30, 5000000))
        new = ("a", record(100, 30, 30, 30, 0, 60000))
        windows = shop_calibrate.steps_from([old, new], [60], 2, warmup=0, since=95)
        self.assertEqual(windows[60].errors, 0)


if __name__ == "__main__":
    unittest.main()
