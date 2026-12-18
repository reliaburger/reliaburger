"""The capacity soak feature (the soak coverage plan's chunk A2, #2646):
namespace quotas and autoscaling.

The judges are tested on hand-written timelines, the hooks against stubs of
the harness's helpers (no cluster), and the whole feature through
sustained_check's evaluate and render, as the gate runs it."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import tomllib
import unittest

import sustained_check as checker
import test_soak_feature_layer as layer
import test_sustained_check

RELEASE = Path(__file__).resolve().parent
FEATURES = RELEASE / "sustained" / "features"
HOOKS = FEATURES / "capacity.sh"
MODULE_PATH = RELEASE / "soak_features" / "capacity.py"
NOW = 1_790_000_000
NODES = layer.NODES

spec = importlib.util.spec_from_file_location("soak_features.capacity", MODULE_PATH)
capacity = importlib.util.module_from_spec(spec)
spec.loader.exec_module(capacity)


def autoscale_timeline(counts, start=NOW, every=15, events=()):
    """A burn at START, then one sample of COUNTS every EVERY seconds."""
    entries = [dict(t=start - 5, sample="autoscale", scheduled=1, running=1),
               dict(t=start, event="burn-start")]
    entries += [dict(t=start + every * (index + 1), sample="autoscale", scheduled=count, running=count)
                for index, count in enumerate(counts)]
    entries += [dict(event) for event in events]
    return entries


def view(present=True, scheduled=0, blocked=None, instances=0, running=0):
    return dict(present=present, scheduled=scheduled, blocked=blocked, instances=instances, running=running)


def quota_sample(t, over, fits=None, namespace_running=1):
    return dict(t=t, sample="quota", over=over, fits=fits or view(scheduled=1, instances=1, running=1),
                namespace_running=namespace_running)


BLOCKED = view(blocked="MaxReplicasExceeded")
GONE = view(present=False, scheduled=None)


def quota_timeline(apply_exit=0, delete_exit=0, before=(BLOCKED, BLOCKED), after=(GONE,), **sample_fields):
    entries = [dict(t=NOW, event="apply", exit=apply_exit)]
    entries += [quota_sample(NOW + 5 * (index + 1), over, **sample_fields) for index, over in enumerate(before)]
    entries.append(dict(t=NOW + 60, event="delete", exit=delete_exit))
    entries += [quota_sample(NOW + 65 + 5 * index, over, **sample_fields) for index, over in enumerate(after)]
    return entries


def diagnostics(autoscale=1, over=None, fits_blocked=None):
    """The council's /v1/diagnostics/apps for the feature's apps."""
    apps = [dict(app="soak-autoscale", namespace="default", desired_replicas=1, scheduled_replicas=autoscale),
            dict(app="soak-quota-fits", namespace="soak-quota", desired_replicas=1, scheduled_replicas=1,
                 **({"blocked": {fits_blocked: {}}} if fits_blocked else {}))]
    if over is not None:
        apps.append(dict(app="soak-quota-over", namespace="soak-quota", desired_replicas=3, scheduled_replicas=over,
                         **({"blocked": {"MaxReplicasExceeded": {"namespace": "soak-quota", "current": 1,
                                                                 "requested": 3, "limit": 2}}} if over == 0 else {})))
    return apps


def instances(autoscale=1, fits=1, over=0, node="rb-a-1"):
    rows = []
    for app, namespace, count in (("soak-autoscale", "default", autoscale), ("soak-quota-fits", "soak-quota", fits),
                                  ("soak-quota-over", "soak-quota", over)):
        rows += [dict(node=node, id=f"{app}-{index}", app_name=app, namespace=namespace, state="ready")
                 for index in range(count)]
    return rows


class AutoscaleJudge(unittest.TestCase):
    """An episode passes when the app goes up within five minutes of the
    burn's start and back to one within fifteen of its end, once."""

    def test_up_and_back_down_passes(self):
        verdict = capacity.judge_autoscale(autoscale_timeline([1, 1, 1, 1, 2, 2] + [2] * 12 + [1, 1, 1, 1]))
        self.assertEqual(verdict["problems"], [])
        self.assertEqual((verdict["up"], verdict["peak"]), (75, 2))
        # Back at one 285 s in: 45 s after the 240 s burn.
        self.assertEqual(verdict["down"], 45)

    def test_up_too_late_fails(self):
        verdict = capacity.judge_autoscale(autoscale_timeline([1] * 21 + [2]))
        self.assertEqual(len(verdict["problems"]), 1)
        self.assertIn("not scaled up within 300 s", verdict["problems"][0])

    def test_never_back_to_one_fails(self):
        verdict = capacity.judge_autoscale(autoscale_timeline([2] * 80))
        self.assertIn("not back to 1 within 900 s of the burn's end (last 2)", verdict["problems"][0])
        self.assertIsNone(verdict["down"])

    def test_one_while_it_burns_does_not_count_as_down(self):
        # Down at 45 s, up again, then down after the burn: a flap, and the
        # down that counts is the one after 240 s.
        verdict = capacity.judge_autoscale(autoscale_timeline([2, 2, 1, 2] + [2] * 14 + [1]))
        self.assertEqual(verdict["down"], 45)
        self.assertEqual(len(verdict["problems"]), 1)
        self.assertIn("flapped: scaled up again 1 time(s)", verdict["problems"][0])

    def test_up_again_after_coming_down_is_a_flap(self):
        verdict = capacity.judge_autoscale(autoscale_timeline([2] * 18 + [1, 1, 2, 1]))
        self.assertIn("flapped", " ".join(verdict["problems"]))

    def test_outside_its_bounds_fails(self):
        verdict = capacity.judge_autoscale(autoscale_timeline([2, 4] + [2] * 16 + [1]))
        self.assertIn("replicas outside 1–3: [4]", verdict["problems"])

    def test_three_is_within_bounds(self):
        verdict = capacity.judge_autoscale(autoscale_timeline([2, 3, 3] + [3] * 15 + [2, 1]))
        self.assertEqual(verdict["problems"], [])
        self.assertEqual(verdict["peak"], 3)

    def test_not_at_its_minimum_before_the_load_fails(self):
        entries = [dict(t=NOW, sample="autoscale", scheduled=2, running=2), dict(t=NOW, event="not-at-min")]
        verdict = capacity.judge_autoscale(entries)
        self.assertEqual(verdict["problems"], ["soak-autoscale had 2 replicas before any load, not its minimum 1"])

    def test_a_burn_the_harness_could_not_start_fails(self):
        entries = [dict(t=NOW, sample="autoscale", scheduled=1, running=1), dict(t=NOW, event="burn-refused", exit=1)]
        self.assertIn("could not start the burn", capacity.judge_autoscale(entries)["problems"][0])

    def test_unknown_samples_are_skipped(self):
        entries = autoscale_timeline([2] * 17 + [1])
        entries.insert(3, dict(t=NOW + 16, sample="autoscale", unknown=True))
        self.assertEqual(capacity.judge_autoscale(entries)["problems"], [])

    def test_rises_after_a_fall(self):
        self.assertEqual(capacity.rises_after_a_fall([1, 2, 2, 1, 1]), 0)
        self.assertEqual(capacity.rises_after_a_fall([1, 2, 3, 2, 1]), 0)
        self.assertEqual(capacity.rises_after_a_fall([1, 2, 1, 2, 1, 2, 1]), 2)


class QuotaJudge(unittest.TestCase):
    """A probe passes when the over-quota app is accepted, blocked, never
    placed and deleted, with the in-quota app running throughout."""

    def test_accepted_blocked_and_deleted_passes(self):
        verdict = capacity.judge_quota(quota_timeline())
        self.assertEqual(verdict["problems"], [])
        self.assertEqual((verdict["blocked"], verdict["kind"]), (5, "MaxReplicasExceeded"))

    def test_a_refused_apply_fails(self):
        verdict = capacity.judge_quota(quota_timeline(apply_exit=1))
        self.assertEqual(len(verdict["problems"]), 1)
        self.assertIn("`relish apply` refused soak-quota-over (exit 1)", verdict["problems"][0])

    def test_never_blocked_fails(self):
        verdict = capacity.judge_quota(quota_timeline(before=(view(),)))
        self.assertEqual(verdict["problems"], ["soak-quota-over was never blocked by the quota"])

    def test_placed_over_the_quota_fails(self):
        verdict = capacity.judge_quota(quota_timeline(before=(view(scheduled=2, instances=2, running=2),),
                                                      namespace_running=3))
        problems = " ".join(verdict["problems"])
        self.assertIn("placed despite the quota: 2 scheduled, 2 instance(s)", problems)
        self.assertIn("3 instances running in soak-quota, over its 2", problems)

    def test_the_in_quota_app_not_running_fails(self):
        verdict = capacity.judge_quota(quota_timeline(fits=view(scheduled=1, instances=1, running=0)))
        self.assertIn("soak-quota-fits, inside the quota, wasn't running", verdict["problems"][0])

    def test_a_failed_delete_or_a_leftover_app_fails(self):
        self.assertIn("`relish delete soak-quota-over` failed (exit 1)",
                      capacity.judge_quota(quota_timeline(delete_exit=1))["problems"])
        self.assertIn("soak-quota-over was still there after its delete",
                      capacity.judge_quota(quota_timeline(after=(BLOCKED,)))["problems"])
        self.assertIn("soak-quota-over was still there after its delete",
                      capacity.judge_quota(quota_timeline(after=()))["problems"])


class Samples(unittest.TestCase):
    """The word each sample gives the hook's loop."""

    def test_autoscale_says_the_scheduled_replicas(self):
        entry, status = capacity.take_sample("autoscale", diagnostics(autoscale=2), instances(autoscale=1), NOW)
        self.assertEqual(status, "2")
        self.assertEqual(entry, dict(t=NOW, sample="autoscale", scheduled=2, running=1))

    def test_quota_says_blocked_placed_waiting_and_gone(self):
        cases = [(diagnostics(over=0), instances(), "blocked"),
                 (diagnostics(over=3), instances(over=2), "placed"),
                 ([app for app in diagnostics(over=3) if app["app"] != "soak-quota-over"] +
                  [dict(app="soak-quota-over", namespace="soak-quota", scheduled_replicas=0)], instances(), "waiting"),
                 (diagnostics(), instances(), "gone"),
                 (diagnostics(), instances(over=1), "stopping")]
        for apps, rows, word in cases:
            with self.subTest(word=word):
                self.assertEqual(capacity.take_sample("quota", apps, rows, NOW)[1], word)

    def test_an_unreadable_answer_is_unknown(self):
        entry, status = capacity.take_sample("quota", None, instances(), NOW)
        self.assertEqual((entry, status), (dict(t=NOW, sample="quota", unknown=True), "unknown"))

    def test_the_script_appends_a_sample(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            (directory / "apps.json").write_text(json.dumps(diagnostics(over=0)))
            (directory / "instances.json").write_text(json.dumps(instances()))
            timeline = directory / "quota.jsonl"
            for _ in range(2):
                result = subprocess.run(["python3", str(MODULE_PATH), "sample", "quota", str(timeline),
                                         str(directory / "apps.json"), str(directory / "instances.json")],
                                        capture_output=True, text=True, cwd=directory)
                self.assertEqual((result.returncode, result.stdout), (0, "blocked\n"), result.stderr)
            entries, bad = capacity.parse_timeline(timeline.read_text())
            self.assertEqual((len(entries), bad), (2, 0))
            self.assertEqual(entries[0]["over"]["blocked"], "MaxReplicasExceeded")


class Steady(unittest.TestCase):
    """What holds at every settle and heavy check."""

    def judge(self, apps, rows, episode="none", fault_window=False):
        return capacity.judge_steady(apps, rows, episode, fault_window)

    def test_a_quiet_cluster_has_nothing_to_say(self):
        self.assertEqual(self.judge(diagnostics(), instances()), [])

    def test_scaled_up_with_no_load_fails_outside_a_window(self):
        self.assertEqual(self.judge(diagnostics(autoscale=2), instances(autoscale=2)),
                         [("capacity-autoscale", "fail", "soak-autoscale holds 2 replicas with no load")])
        self.assertEqual(self.judge(diagnostics(autoscale=2), instances(autoscale=2), episode="autoscale"), [])
        self.assertEqual(self.judge(diagnostics(autoscale=2), instances(autoscale=2), fault_window=True)[0][1], "info")

    def test_outside_the_bounds_fails_even_in_a_window(self):
        found = self.judge(diagnostics(autoscale=4), instances(), episode="autoscale", fault_window=True)
        self.assertEqual(found, [("capacity-autoscale", "fail", "soak-autoscale holds 4 replicas, outside 1–3")])

    def test_the_in_quota_app_must_run_outside_a_window(self):
        found = self.judge(diagnostics(), instances(fits=0))
        self.assertEqual([(check, severity) for check, severity, _ in found], [("capacity-quota", "fail")])
        found = self.judge(diagnostics(fits_blocked="MaxAppsExceeded"), instances(), fault_window=True)
        self.assertEqual([(check, severity) for check, severity, _ in found], [("capacity-quota", "info")])

    def test_an_over_quota_instance_fails_even_in_a_window(self):
        found = self.judge(diagnostics(over=1), instances(over=1), episode="quota", fault_window=True)
        self.assertEqual(found, [("capacity-quota", "fail",
                                  "soak-quota-over is placed despite the quota: 1 scheduled, 1 instance(s)")])

    def test_the_over_quota_app_left_behind_fails(self):
        self.assertEqual(self.judge(diagnostics(over=0), instances(), episode="quota"), [])
        self.assertEqual(self.judge(diagnostics(over=0), instances()),
                         [("capacity-quota", "fail", "soak-quota-over is still there with no probe running")])

    def test_too_many_instances_in_the_namespace_fails(self):
        found = self.judge(diagnostics(), instances(fits=3))
        self.assertIn(("capacity-quota", "fail", "3 instances running in soak-quota, over its 2"), found)


class Numbers(unittest.TestCase):
    """The workloads, the hooks and the checks agree on every number."""

    def setUp(self):
        self.workloads = tomllib.loads(FEATURES.joinpath("capacity.toml").read_text())
        self.hooks = HOOKS.read_text()

    def hook_number(self, name):
        return int(re.search(rf"^{name}=(\d+)$", self.hooks, re.MULTILINE).group(1))

    def test_the_burn_lasts_as_long_everywhere(self):
        command = self.workloads["app"]["soak-autoscale"]["command"][2]
        self.assertIn(f"$(date +%s) + {capacity.BURN_SECONDS} ))", command)
        self.assertEqual(self.hook_number("CAPACITY_BURN_SECONDS"), capacity.BURN_SECONDS)
        self.assertEqual(self.hook_number("CAPACITY_UP_SECONDS"), capacity.UP_SECONDS)
        self.assertEqual(self.hook_number("CAPACITY_DOWN_SECONDS"), capacity.DOWN_SECONDS)

    def test_the_burn_spins_in_the_instances_own_process(self):
        # The autoscaler reads process_cpu_percent of each instance's main
        # process only (mayo::collector), not its cgroup: a spin in a child
        # (`timeout 240 sh -c ...`, the fourth fast pass) never scaled it.
        command = self.workloads["app"]["soak-autoscale"]["command"][2]
        self.assertNotIn("timeout", command)
        self.assertNotIn("sh -c", command)
        self.assertRegex(command, r'while \[ "\$i" -lt \d+ \]; do i=\$\(\( i \+ 1 \)\); done')

    def test_the_burn_runs_in_the_main_shell_and_ends(self):
        # The command under the host's sh, with /tmp/burn in a temporary
        # directory and the burn shortened to 4 s: it spins in its own PID
        # (no child is running the loop) and stops. The burn counts whole
        # seconds of `date +%s`, so "+ 4" lasts at least 3 s; at "+ 2" it
        # could end after just over 1 s and leave the loop's `sleep 1` as the
        # child the check below saw (the 0.4.0 merge queue, 16 December 2026).
        command = self.workloads["app"]["soak-autoscale"]["command"][2]
        self.assertIn(f"+ {capacity.BURN_SECONDS} ))", command)
        with tempfile.TemporaryDirectory() as directory:
            script = command.replace("/tmp/burn", f"{directory}/burn").replace(
                f"+ {capacity.BURN_SECONDS} ))", "+ 4 ))")
            Path(directory, "burn").touch()
            process = subprocess.Popen(["/bin/sh", "-c", script], stdout=subprocess.PIPE, text=True)
            try:
                time.sleep(1)
                # Only the clock check forks, for a moment each round.
                children = subprocess.run(["pgrep", "-l", "-P", str(process.pid)], capture_output=True, text=True)
                spinners = [line for line in children.stdout.splitlines() if not line.endswith(" date")]
                self.assertEqual(spinners, [], "the spin must not run in a child process")
                time.sleep(5)
            finally:
                process.terminate()
                output, _ = process.communicate(timeout=10)
            self.assertEqual(output.split("\n")[:2], ["BURN start", "BURN end"])

    def test_the_autoscale_bounds_and_the_quota_match(self):
        autoscale = self.workloads["app"]["soak-autoscale"]["autoscale"]
        self.assertEqual((autoscale["min"], autoscale["max"]), (capacity.AUTOSCALE_MIN, capacity.AUTOSCALE_MAX))
        self.assertEqual(self.workloads["namespace"]["soak-quota"]["max_replicas"], capacity.QUOTA_MAX_REPLICAS)
        fits = self.workloads["app"]["soak-quota-fits"]
        self.assertEqual((fits["namespace"], fits["replicas"]), capacity.FITS[:1] + (1,))
        self.assertLessEqual(fits["replicas"], capacity.QUOTA_MAX_REPLICAS)

    def test_one_burner_holds_two_replicas_steady(self):
        # The burner runs at its request: 100% with one replica, 50% with two.
        # Two must neither scale up (over the target) nor down (under 80% of it).
        autoscale = self.workloads["app"]["soak-autoscale"]["autoscale"]
        target = int(autoscale["target"].rstrip("%")) / 100
        self.assertGreater(1.0, target)
        self.assertLessEqual(0.5, target)
        self.assertGreaterEqual(0.5, target * 0.8)

    def test_the_over_quota_app_does_not_fit(self):
        manifest = subprocess.run(["bash", "-c", f'. "{HOOKS}"; capacity_over_manifest'],
                                  capture_output=True, text=True, check=True).stdout
        over = tomllib.loads(manifest)["app"]["soak-quota-over"]
        fits = self.workloads["app"]["soak-quota-fits"]
        self.assertEqual(over["namespace"], capacity.OVER[0])
        self.assertGreater(over["replicas"] + fits["replicas"], capacity.QUOTA_MAX_REPLICAS)
        self.assertEqual((over["image"], over["memory"]), (fits["image"], fits["memory"]))

    def test_every_app_is_pinned_and_rolls_with_the_soak(self):
        for name, app in self.workloads["app"].items():
            with self.subTest(app=name):
                self.assertTrue(name.startswith("soak-"))
                self.assertIn("@sha256:", app["image"])
                self.assertIn("memory", app)
                self.assertEqual(app["env"]["SOAK_GENERATION"], "0")


# The harness's helpers, stubbed: `rel` logs its arguments and answers 0;
# api_get answers the next line of $script for /v1/diagnostics/apps, which
# is how many replicas the council holds for soak-autoscale, or the over-quota
# app's state (blocked, placed, gone).
STUBS = r"""
set -euo pipefail
. "$layer"
. "$hooks"
event() { echo "event $*" >> "$log"; }
rel() { echo "rel $*" >> "$log"; [ "${1:-}" != "${REL_FAILS:-none}" ]; }
api_node() { echo 1; }
wait_until() { :; }
answer() {
    local line
    line=$(head -n 1 "$script"); [ "$(wc -l < "$script")" -le 1 ] || sed -i.bak 1d "$script"
    printf '%s\n' "$line"
}
api_get() {
    local state over= fits='{"app": "soak-quota-fits", "namespace": "soak-quota", "scheduled_replicas": 1}'
    state=$(answer)
    case $state in
        blocked) over=', {"app": "soak-quota-over", "namespace": "soak-quota", "scheduled_replicas": 0, "blocked": {"MaxReplicasExceeded": {}}}' ;;
        placed) over=', {"app": "soak-quota-over", "namespace": "soak-quota", "scheduled_replicas": 3}' ;;
        gone) ;;
        *) printf '[{"app": "soak-autoscale", "namespace": "default", "scheduled_replicas": %s}, %s]\n' "$state" "$fits"; return ;;
    esac
    printf '[%s%s]\n' "$fits" "$over"
}
instances_json() { echo '[{"node": "rb-a-1", "id": "f-0", "app_name": "soak-quota-fits", "namespace": "soak-quota", "state": "ready"}]'; }
"""


class Hooks(unittest.TestCase):
    """The hooks drive the probes and record what they saw, without a cluster."""

    def run_hooks(self, body, script=(), schedule="compressed", extra=""):
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            log = directory / "log"
            log.touch()
            (directory / "script").write_text("".join(f"{line}\n" for line in script) or "1\n")
            env = dict(os.environ, layer=str(RELEASE / "sustained" / "feature-layer.sh"), hooks=str(HOOKS),
                       log=str(log), script=str(directory / "script"))
            result = subprocess.run(
                ["bash", "-c", f"{STUBS}\nevidence={directory}; feature_checks_dir={RELEASE / 'soak_features'}; "
                               f"schedule={schedule}\n{extra}\n{body}"],
                capture_output=True, text=True, env=env, timeout=120)
            files = {str(path.relative_to(directory)): path.read_text()
                     for path in directory.rglob("*") if path.is_file() and "feature-capacity" in str(path)
                     or path.parent.name == "snapshot"}
            return result, log.read_text(), files

    def timeline(self, files, name):
        entries, bad = capacity.parse_timeline(files[f"feature-capacity/pending/{name}"])
        self.assertEqual(bad, 0)
        return entries

    def test_the_quota_probe_applies_blocks_and_deletes(self):
        result, log, files = self.run_hooks("capacity_quota_probe 3", ["blocked", "blocked", "gone"])
        self.assertEqual(result.returncode, 0, result.stderr)
        rel = [line for line in log.splitlines() if line.startswith("rel ")]
        self.assertTrue(rel[0].startswith("rel apply -f ") and rel[0].endswith("/feature-capacity/quota-over.toml"))
        self.assertEqual(rel[1], "rel delete soak-quota-over --namespace soak-quota")
        self.assertIn("event --phase feature:capacity:quota-probe --verdict ok --detail cycle 3: blocked, never placed, deleted",
                      log)
        verdict = capacity.judge_quota(self.timeline(files, "quota-3.jsonl"))
        self.assertEqual(verdict["problems"], [])

    def test_a_quota_that_never_blocks_completes_nothing(self):
        result, log, files = self.run_hooks("CAPACITY_QUOTA_SECONDS=0; capacity_quota_probe 0", ["placed", "placed", "gone"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("feature:capacity:quota-probe", log)
        problems = capacity.judge_quota(self.timeline(files, "quota-0.jsonl"))["problems"]
        self.assertIn("soak-quota-over was never blocked by the quota", problems)

    def test_the_autoscale_episode_burns_waits_up_then_down(self):
        timings = "CAPACITY_BURN_SECONDS=0; CAPACITY_HOLD_SECONDS=0"
        result, log, files = self.run_hooks(f"{timings}; capacity_autoscale_episode 2", ["1", "1", "2", "2", "1", "1"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("rel exec soak-autoscale touch /tmp/burn", log)
        events = [line.split()[2] for line in log.splitlines() if line.startswith("event")]
        self.assertEqual(events, ["feature:capacity:autoscale-up", "feature:capacity:autoscale-down"])
        entries = self.timeline(files, "autoscale-2.jsonl")
        self.assertEqual([entry.get("event") or entry["scheduled"] for entry in entries], [1, "burn-start", 1, 2, 2, 1])

    def test_an_app_not_at_its_minimum_gets_no_burn(self):
        result, log, files = self.run_hooks("capacity_autoscale_episode 0", ["2"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("exec", log)
        self.assertEqual(self.timeline(files, "autoscale-0.jsonl")[-1]["event"], "not-at-min")

    def test_a_refused_burn_is_a_harness_error_and_a_timeline(self):
        result, log, files = self.run_hooks("REL_FAILS=exec; capacity_autoscale_episode 0 || echo failed $?", ["1"])
        self.assertIn("failed 1", result.stdout)
        last = self.timeline(files, "autoscale-0.jsonl")[-1]
        self.assertEqual((last["event"], last["exit"]), ("burn-refused", 1))

    def test_no_scale_up_stops_at_the_deadline(self):
        result, log, files = self.run_hooks("CAPACITY_UP_SECONDS=0; capacity_autoscale_episode 1", ["1"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("feature:capacity", log)
        problems = capacity.judge_autoscale(self.timeline(files, "autoscale-1.jsonl"))["problems"]
        self.assertIn("not scaled up within 300 s", problems[0])

    def test_the_cycle_runs_autoscale_on_every_other_compressed_cycle(self):
        timings = "CAPACITY_UP_SECONDS=0"
        for schedule, index, expected in (("compressed", 0, True), ("compressed", 1, False), ("full", 1, True)):
            with self.subTest(schedule=schedule, index=index):
                result, log, files = self.run_hooks(f"{timings}; feature_capacity_cycle {index}",
                                                    ["blocked", "blocked", "gone", "1"], schedule=schedule)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(f"feature-capacity/pending/autoscale-{index}.jsonl" in files, expected)
                self.assertIn(f"feature-capacity/pending/quota-{index}.jsonl", files)
                plan = subprocess.run(["bash", "-c", f'. "{HOOKS}"; schedule={schedule}; feature_capacity_plan {index}'],
                                      capture_output=True, text=True, check=True).stdout.split()
                self.assertEqual("feature:capacity:autoscale-up" in plan, expected)
                self.assertEqual(plan[0], "feature:capacity:quota-probe")

    def test_samples_go_through_the_harnesss_own_api_node(self):
        # The stubbed api_node hid it: capacity.sh's `local ... down=''` hid
        # the harness's `down` array, the real api_node died on `down[i]:
        # unbound variable` in every sample, and the episode read "unknown
        # replicas before any load" (6 December's fast tier).
        api_node = layer.define(layer.shell_functions("qualify-sustained.sh"), "api_node")
        extra = (f"down=(0 0 0 0); avoid=0; vm=(none rb-a-1 rb-a-2 rb-a-3); ca=/dev/null; api_port=29117\n"
                 f"curl() {{ return 7; }}\n{api_node}")
        timings = "CAPACITY_BURN_SECONDS=0; CAPACITY_HOLD_SECONDS=0"
        result, log, files = self.run_hooks(f"{timings}; capacity_autoscale_episode 2", ["1", "1", "2", "2", "1", "1"],
                                            extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("unbound variable", result.stderr)
        events = [line.split()[2] for line in log.splitlines() if line.startswith("event")]
        self.assertEqual(events, ["feature:capacity:autoscale-up", "feature:capacity:autoscale-down"])

    def test_an_unreadable_answer_is_asked_again_before_it_counts(self):
        result, log, files = self.run_hooks("CAPACITY_UP_SECONDS=0; capacity_autoscale_episode 0", ["junk", "junk", "1"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("rel exec soak-autoscale touch /tmp/burn", log)
        result, log, files = self.run_hooks("capacity_autoscale_episode 0", ["junk"] * 5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("exec", log)
        entries = self.timeline(files, "autoscale-0.jsonl")
        self.assertEqual(entries[-1]["event"], "unreadable")
        self.assertEqual(sum(1 for entry in entries if entry.get("unknown")), 4)
        self.assertEqual(capacity.judge_autoscale(entries)["problems"],
                         ["the council's replicas for soak-autoscale couldn't be read before the burn"])

    def test_an_episode_gives_up_when_its_slot_runs_out_of_time(self):
        result, log, files = self.run_hooks('feature_deadline=$(date +%s); capacity_autoscale_episode 0', ["1"])
        self.assertEqual(result.returncode, 0, result.stderr)
        entries = self.timeline(files, "autoscale-0.jsonl")
        self.assertEqual(entries[-1]["event"], "gave-up")
        problems = capacity.judge_autoscale(entries)["problems"]
        self.assertTrue(problems[0].startswith("not scaled up when the slot ran out of time"), problems)

    def test_a_compressed_run_owes_one_episode_and_skips_the_rest(self):
        result, log, files = self.run_hooks('mkdir -p "$evidence/feature-capacity"; '
                                            'touch "$evidence/feature-capacity/autoscale.passed"; '
                                            'feature_capacity_budget 2; feature_capacity_cycle 2',
                                            ["blocked", "blocked", "gone"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("feature-capacity/pending/autoscale-2.jsonl", files)
        self.assertIn("event --phase feature:capacity --verdict skipped --detail cycle 2: autoscaling already passed", log)
        self.assertEqual(result.stdout.split()[0], "300")

    def test_the_slot_budget_covers_a_typical_episode(self):
        result, _, _ = self.run_hooks("feature_capacity_budget 0; feature_capacity_budget 1")
        self.assertEqual(result.stdout.split(), ["600", "300"])

    def test_collect_writes_the_councils_view_and_moves_each_timeline_once(self):
        body = """mkdir -p "$evidence/snapshot" "$evidence/feature-capacity/pending"
echo '{}' > "$evidence/feature-capacity/pending/quota-4.jsonl"
capacity_episode=autoscale
feature_capacity_collect "$evidence/snapshot" heavy
feature_capacity_collect "$evidence/snapshot" heavy
ls "$evidence/feature-capacity/pending" | wc -l | tr -d ' '"""
        result, log, files = self.run_hooks(body, ["1"])
        self.assertEqual((result.returncode, result.stdout), (0, "0\n"), result.stderr)
        self.assertEqual(files["snapshot/capacity-quota-4.jsonl"], "{}\n")
        self.assertEqual(files["snapshot/capacity-episode.txt"], "autoscale\n")
        self.assertEqual(json.loads(files["snapshot/capacity-apps.json"])[0]["app"], "soak-autoscale")

    def test_want_finish_and_applied(self):
        result, log, _ = self.run_hooks('want=(); feature_capacity_want; echo "${want[*]}"; '
                                        'feature_capacity_applied; feature_capacity_finish')
        self.assertEqual(result.stdout, "soak-quota-fits=1 soak-autoscale=1\n")
        self.assertEqual(log.count("rel delete soak-quota-over --namespace soak-quota"), 2)

    def test_notes_are_json(self):
        result, _, files = self.run_hooks('f=$evidence/feature-capacity/n.jsonl; mkdir -p "${f%/*}"; '
                                          'capacity_note "$f" apply 0; capacity_note "$f" burn-start')
        self.assertEqual(result.returncode, 0, result.stderr)
        entries, bad = capacity.parse_timeline(files["feature-capacity/n.jsonl"])
        self.assertEqual(bad, 0)
        self.assertEqual([(entry["event"], entry.get("exit")) for entry in entries], [("apply", 0), ("burn-start", None)])

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck is not installed")
    def test_shellcheck_is_clean(self):
        result = subprocess.run(["shellcheck", "-x", str(HOOKS)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)


class Checker(unittest.TestCase):
    """Through sustained_check, as the gate runs it: findings on probation,
    the inventory and the record's rows."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.evidence = Path(self.temp.name)
        checker.save_state(self.evidence, {"nodes": NODES})
        test_sustained_check.quiet_slo_samples(self.evidence)
        self.count = 0
        context = layer.feature_checks(RELEASE / "soak_features")
        context.__enter__()
        self.addCleanup(context.__exit__, None, None, None)

    def metadata(self, **fields):
        metadata = dict(schedule="compressed", started_at=NOW, finished_at=NOW + 1200, duration_target=3600,
                        cycles=6, features=["capacity"], soak_bun="not supplied: upgrade slots skipped")
        metadata.update(fields)
        (self.evidence / "metadata.json").write_text(json.dumps(metadata))

    def snapshot(self, kind="heavy", apps=None, rows=None, timelines=None, episode="none"):
        self.count += 1
        directory = self.evidence / "snapshots" / str(self.count)
        directory.mkdir(parents=True)
        (directory / "meta.json").write_text(json.dumps({"ts": NOW + self.count, "kind": kind}))
        (directory / "capacity-apps.json").write_text(json.dumps(diagnostics() if apps is None else apps))
        (directory / "status.json").write_text(json.dumps(instances() if rows is None else rows))
        (directory / "capacity-episode.txt").write_text(episode + "\n")
        for name, entries in (timelines or {}).items():
            (directory / name).write_text("".join(json.dumps(entry) + "\n" for entry in entries))
        return directory

    def evaluate(self, directory):
        with contextlib.redirect_stdout(io.StringIO()):
            checker.evaluate(self.evidence, directory)
        return [item for item in json.loads((directory / "verdict.json").read_text())["findings"]
                if item.get("feature") == "capacity"]

    def render(self):
        self.count += 1
        record = self.evidence / f"out-{self.count}" / "record.md"
        with contextlib.redirect_stdout(io.StringIO()):
            code = checker.render(self.evidence, record)
        return code, record.read_text()

    def good_run(self):
        self.evaluate(self.snapshot(timelines={
            "capacity-quota-0.jsonl": quota_timeline(), "capacity-quota-1.jsonl": quota_timeline(),
            "capacity-autoscale-0.jsonl": autoscale_timeline([2] * 17 + [1])}))

    def test_a_good_run_passes_every_row(self):
        self.metadata()
        self.good_run()
        state = checker.load_state(self.evidence)["features"]["capacity"]
        self.assertEqual(state["quota"], dict(probes=2, held=2, failed=0))
        self.assertEqual((state["autoscale"]["up"], state["autoscale"]["down"]), (1, 1))
        _, text = self.render()
        self.assertIn("| Autoscaling | up within 300 s of a CPU burn, back to 1 within 900 s after it, within 1–3, "
                      "no flapping | 1 up (max 15 s), 1 down (max 30 s), 0 failed of 1 | ≥ 1 each, 0 failed | PASS |",
                      text)
        self.assertIn("| Namespace quotas | an over-quota app accepted, blocked and never placed; the in-quota app "
                      "running | 2 of 2 probes held | ≥ 2, 0 failed | PASS |", text)
        self.assertIn("| Namespace quotas | in-quota app running, nothing over quota placed, at every check | "
                      "0 violations in 1 checks | 0, ≥ 1 check | PASS |", text)
        rows = [line for line in text.splitlines() if line.startswith(("| Autoscaling |", "| Namespace quotas |"))]
        self.assertEqual([row.rsplit("|", 2)[1].strip() for row in rows], ["PASS"] * 4)

    def test_each_timeline_is_judged_once(self):
        self.metadata()
        directory = self.snapshot(timelines={"capacity-quota-0.jsonl": quota_timeline()})
        self.evaluate(directory)
        self.evaluate(directory)
        self.assertEqual(checker.load_state(self.evidence)["features"]["capacity"]["quota"]["probes"], 1)

    def test_a_failed_probe_is_a_warning_on_probation_and_a_fail_row(self):
        self.metadata()
        found = self.evaluate(self.snapshot(timelines={"capacity-quota-0.jsonl": quota_timeline(before=(view(),))}))
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("capacity-quota", "warn")])
        self.assertIn("probation: capacity-quota-0.jsonl: soak-quota-over was never blocked", found[0]["detail"])
        code, text = self.render()
        self.assertIn("| 0 of 1 probes held | ≥ 2, 0 failed | FAIL (probation) |", text)
        self.assertIn("- capacity (probation): `capacity-quota`", text)
        self.assertEqual(code, 0, text)

    def test_light_snapshots_have_no_steady_check(self):
        self.metadata()
        self.assertEqual(self.evaluate(self.snapshot(kind="light", rows=instances(fits=0))), [])

    def test_a_steady_violation_counts(self):
        self.metadata()
        found = self.evaluate(self.snapshot(apps=diagnostics(autoscale=2), rows=instances(autoscale=2)))
        self.assertEqual([item["check"] for item in found], ["capacity-autoscale"])
        _, text = self.render()
        self.assertIn("| Autoscaling | at its minimum with no load, within its bounds, at every check | "
                      "1 violations in 1 checks | 0, ≥ 1 check | FAIL (probation) |", text)

    def test_a_final_owes_four_of_each_and_on_probation_holds_nothing_up(self):
        self.metadata(tier="final", schedule="full", duration_target=8 * 3600)
        required = checker.required_execution(json.loads((self.evidence / "metadata.json").read_text()))
        self.assertEqual({item: need for item, need in required.items() if item.startswith("feature:")},
                         {"feature:capacity:autoscale-up": 4, "feature:capacity:autoscale-down": 4,
                          "feature:capacity:quota-probe": 4})
        _, text = self.render()
        self.assertIn("| feature:capacity:quota-probe | 4 | 0 | MISSING (probation) |", text)


class Plan(unittest.TestCase):
    """--plan's feature slots owe at least what the checker requires."""

    def test_the_plan_owes_every_inventory_item(self):
        for tier in ("fast", "final"):
            with self.subTest(tier=tier), tempfile.TemporaryDirectory() as directory:
                release = layer.release_tree(directory)
                (release / "sustained" / "features").mkdir()
                (release / "soak_features").mkdir()
                for name in ("capacity.toml", "capacity.sh"):
                    (release / "sustained" / "features" / name).write_text((FEATURES / name).read_text())
                (release / "soak_features" / "capacity.py").write_text(MODULE_PATH.read_text())
                result = subprocess.run([str(release / "qualify-jobs-sustained.sh"), "--tier", tier, "--plan"],
                                        capture_output=True, text=True, timeout=60, env=layer.SOAK_ENV)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("plan: features capacity\n", result.stdout)
                planned = layer.FeaturePlan.planned_items(None, result.stdout)
                needs = capacity.required(dict(tier=tier))
                for item, need in needs.items():
                    self.assertGreaterEqual(planned.get(item, 0), need, item)


class Teardown(unittest.TestCase):
    """Dropped at setup, capacity deletes its two apps and the over-quota one."""

    def test_teardown_deletes_every_app_capacity_applies(self):
        deleted, result = layer.teardown_deletes("capacity")
        self.assertEqual(result.returncode, 0, result.stderr)
        over = subprocess.run(["bash", "-c", f'. "{HOOKS}"; capacity_over_manifest'], capture_output=True, text=True)
        applied = layer.workloads_in((FEATURES / "capacity.toml").read_text()) | layer.workloads_in(over.stdout)
        self.assertEqual(len(applied), 3)
        self.assertEqual(deleted, applied)


if __name__ == "__main__":
    unittest.main()
