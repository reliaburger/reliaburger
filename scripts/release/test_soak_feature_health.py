"""The health lifecycle's soak lane (#634): its workloads, its hooks and its
checks, without a cluster.

sustained/features/health.toml declares the three apps; health.sh flips one
a cycle and collects what soak_features/health.py checks."""
import json
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
FEATURES = RELEASE / "sustained" / "features"
TOML = FEATURES / "health.toml"
HOOKS = FEATURES / "health.sh"
NOW = 1_790_000_000

health = checker.feature_modules()["health"]


def flip_line(at=NOW - 600, instance="default__soak-health-flip-0", verdict="ok", before=0, after=0,
              withdrawn="6", routed_out="9", restored="5", detail="withdrawn and restored without a restart"):
    return (f"{at} flip node=rb-a-1 instance={instance} withdrawn={withdrawn} routed_out={routed_out} "
            f"restored={restored} restarts={before}->{after} {verdict} {detail}\n")


def instance(app, phase=None, state="running", for_seconds=None, node="rb-a-1", restarts=0):
    row = {"node": node, "id": f"default__{app}-0", "app_name": app, "namespace": "default",
           "state": state, "restart_count": restarts}
    if phase:
        row["health"] = {"phase": phase, "probe": "x"}
        if for_seconds is not None:
            row["health"]["for_seconds"] = for_seconds
    return row


def ps_answer(*lines):
    return json.dumps({"output": "PID   COMMAND\n" + "".join(line + "\n" for line in lines), "exit_code": 0})


class Workloads(unittest.TestCase):
    """health.toml: a tcp, an exec and an http check, each one per node."""

    def test_each_app_runs_on_every_node_with_its_kind_of_check(self):
        apps = tomllib.loads(TOML.read_text())["app"]
        kinds = {name: app["health"].get("protocol", "http") for name, app in apps.items()}
        self.assertEqual(kinds, {"soak-health-cache": "tcp", "soak-health-db": "exec", "soak-health-flip": "http"})
        for app in apps.values():
            self.assertEqual(app["replicas"], "*")
            self.assertIn("@sha256:", app["image"])

    def test_the_slow_starter_starts_well_inside_its_window(self):
        db = tomllib.loads(TOML.read_text())["app"]["soak-health-db"]
        self.assertEqual(db["health"]["startup_timeout"], health.DB_STARTUP_TIMEOUT)
        self.assertIn("sleep 20", db["command"][-1])
        self.assertGreaterEqual(db["health"]["interval"], 5, "exec checks run at most every 5 s")
        self.assertIn(health.DB_PROBE, " ".join(db["health"]["command"]))

    def test_a_flip_is_shorter_than_restart_after(self):
        flip = tomllib.loads(TOML.read_text())["app"]["soak-health-flip"]["health"]
        # health.sh's three waits, each at most its budget.
        budget = int(next(line.split("=")[1] for line in HOOKS.read_text().splitlines()
                          if line.startswith("health_wait_budget=")))
        self.assertGreater(flip["restart_after"], 3 * budget)

    def test_the_hooks_are_valid_bash(self):
        result = subprocess.run(["bash", "-n", str(HOOKS)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_setup_waits_for_all_three_on_every_node(self):
        result = subprocess.run(["bash", "-c", f'. "{HOOKS}"; want=(); feature_health_want; echo "${{want[@]}}"'],
                                capture_output=True, text=True)
        self.assertEqual(result.stdout.split(), ["soak-health-cache=3", "soak-health-db=3", "soak-health-flip=3"])


class Snapshots(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.state = {}
        self.count = 0

    def check(self, files, fault_window=False):
        self.count += 1
        directory = Path(self.temp.name) / str(self.count)
        directory.mkdir()
        for name, text in files.items():
            (directory / name).write_text(text if isinstance(text, str) else json.dumps(text))
        return health.findings(self.state, directory, NOW, fault_window)

    def failing(self, found):
        return [item["check"] for item in found if item["severity"] == "fail"]

    def test_a_clean_flip_counts_once(self):
        flips = flip_line()
        self.assertEqual(self.failing(self.check({"health-flips.txt": flips})), [])
        self.check({"health-flips.txt": flips})
        self.assertEqual(self.state["flips_ok"], 1)
        self.assertEqual(self.state["routed_out_max"], 9)

    def test_a_flip_that_restarted_the_instance_fails(self):
        found = self.check({"health-flips.txt": flip_line(verdict="fail", before=0, after=1,
                                                          detail="restarted while it was flipped")})
        self.assertEqual(self.failing(found), ["health-flip"])
        self.assertEqual(self.state["flip_restarts"], 1)

    def test_a_flip_never_withdrawn_fails(self):
        found = self.check({"health-flips.txt": flip_line(verdict="fail", routed_out="-",
                                                          detail="not withdrawn everywhere within 90 s")})
        self.assertEqual(self.failing(found), ["health-flip"])

    def test_the_slow_starter_given_up_or_starting_past_its_window_fails_outside_faults(self):
        given_up = [instance("soak-health-db", state="failed")]
        self.assertEqual(self.failing(self.check({"status.json": given_up})), ["health-exec"])
        late = [instance("soak-health-db", phase="starting", state="health-wait", for_seconds=400)]
        self.assertEqual(self.failing(self.check({"status.json": late})), ["health-exec"])
        self.assertEqual(self.failing(self.check({"status.json": late}, fault_window=True)), [])
        on_time = [instance("soak-health-db", phase="starting", state="health-wait", for_seconds=15)]
        self.assertEqual(self.failing(self.check({"status.json": on_time})), [])

    def test_ready_reads_are_counted_for_both_checks(self):
        self.check({"status.json": [instance("soak-health-db", phase="ready"),
                                    instance("soak-health-cache", phase="ready")]})
        self.assertEqual((self.state["exec_ready_reads"], self.state["tcp_ready_reads"]), (1, 1))

    def test_more_than_one_probe_in_flight_is_a_leak(self):
        probe = "  41 wget -q -T 2 -O /dev/null http://127.0.0.1:5433/ready"
        one = {"health-procs-rb-a-1.json": ps_answer("1 /bin/sh -c ...", probe, "50 ps -o pid,args")}
        self.assertEqual(self.failing(self.check(one)), [])
        two = {"health-procs-rb-a-1.json": ps_answer(probe, probe.replace("41", "42"))}
        self.assertEqual(self.failing(self.check(two)), ["health-exec"])
        self.assertEqual(self.state["process_leaks"], 1)

    def test_an_unreadable_process_answer_is_skipped(self):
        self.assertEqual(self.check({"health-procs-rb-a-1.json": "not json"}), [])
        self.assertNotIn("process_reads", self.state)


class Gates(unittest.TestCase):
    def test_a_clean_run_passes_every_row(self):
        state = dict(flips_ok=4, exec_ready_reads=9, tcp_ready_reads=9, process_reads=9)
        rows = health.gates(state, {"tier": "final"}, 0)
        self.assertEqual([row["verdict"] for row in rows], ["PASS", "PASS", "PASS"])
        self.assertEqual(rows[0]["feature"], "Health lifecycle")

    def test_a_failed_flip_or_too_few_fail_the_lifecycle_row(self):
        self.assertEqual(health.gates(dict(flips_ok=4, flips_failed=1), {"tier": "final"}, 0)[0]["verdict"], "FAIL")
        self.assertEqual(health.gates(dict(flips_ok=1), {"tier": "final"}, 0)[0]["verdict"], "FAIL")

    def test_the_run_owes_a_flip_for_every_other_cycle(self):
        self.assertEqual(health.required({"tier": "final"}), {"feature:health:flip": 4})
        self.assertEqual(health.required({"schedule": "compressed"}), {"feature:health:flip": 2})

    def test_the_lane_is_on_probation(self):
        self.assertTrue(health.PROBATION)


if __name__ == "__main__":
    unittest.main()
