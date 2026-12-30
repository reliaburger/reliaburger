"""The drain fault kind's soak lane (#661, #656): its hooks and its checks,
without a cluster.

sustained/features/drain.sh drains one node a cycle and collects what
soak_features/drain.py checks."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
HOOKS = RELEASE / "sustained" / "features" / "drain.sh"
NOW = 1_790_000_000

drain = checker.feature_modules()["drain"]


def drain_line(at=NOW - 600, node="rb-a-1", done="12", uncordoned="1", left="blocked:1", dips="none",
               verdict="ok", detail="drained through the planner and uncordoned, no app below its count"):
    return f"{at} drain node={node} done={done} uncordoned={uncordoned} left={left} dips={dips} {verdict} {detail}\n"


# A stand-in cluster for feature_drain_cycle. `rel drain NODE --no-wait`
# starts the drain, and each `rel -o json drain status NODE` reads the next
# answer from $evidence/answers (one JSON line each; the last repeats),
# until `rel uncordon` ends it, after which the status fails as bun's 404
# does. `instances_json` reads the next reading of web's ready count from
# $evidence/ready (one number a line; the last repeats).
STUBS = r"""
vm=(x rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 0)
sleep() { :; }
event() { echo "event $*"; }
feature_done() { echo "done $*"; }
next_line() {
    local file=$1 count=$evidence/$(basename "$1").n line
    local n; n=$(cat "$count" 2>/dev/null || echo 1)
    line=$(sed -n "${n}p" "$file")
    [ -n "$line" ] || line=$(tail -1 "$file")
    echo $(( n + 1 )) > "$count"
    echo "$line"
}
instances_json() {
    local ready; ready=$(next_line "$evidence/ready")
    python3 -c 'import json, sys
print(json.dumps([{"app_name": "web", "namespace": "default", "state": "ready", "node": "rb-a-2"}] * int(sys.argv[1])))' "$ready"
}
rel() {
    case "$*" in
        "drain "*"--no-wait"*) [ "${DRAIN_START:-ok}" = ok ] || { echo 'error: refused' >&2; return 1; }; touch "$evidence/draining" ;;
        "--output json drain status "*) [ -f "$evidence/draining" ] || return 1; next_line "$evidence/answers" ;;
        "uncordon "*) [ "${UNCORDON:-ok}" = ok ] && rm -f "$evidence/draining" ;;
        *) return 1 ;;
    esac
}
"""


def status(phase="draining", moving=0, stopping=0, blocked=0, awaiting=False, waiting=()):
    entry = {"app": {"name": "web", "namespace": "default"}, "ordinal": 0}
    return json.dumps({"node": "rb-a-1", "phase": phase, "moving": [entry] * moving, "stopping": [entry] * stopping,
                       "waiting": [dict(entry, reason=reason, required=["soak=yes"] if reason == "no_label_match" else [])
                                   for reason in waiting],
                       "blocked": [dict(entry, blocker="managed_volume")] * blocked, "stays": [], "jobs": [],
                       "stopped": [], "awaiting_report": awaiting})


class Cycle(unittest.TestCase):
    """feature_drain_cycle against the stand-in."""

    def cycle(self, answers, ready=("3",), index=0, stubs="", **env):
        with tempfile.TemporaryDirectory() as evidence:
            (Path(evidence) / "answers").write_text("\n".join(answers) + "\n")
            (Path(evidence) / "ready").write_text("\n".join(ready) + "\n")
            result = subprocess.run(
                ["bash", "-c", f'. "{HOOKS}"; {STUBS} {stubs} feature_drain_cycle {index}'],
                capture_output=True, text=True, timeout=60,
                env={"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "evidence": evidence, **env})
            self.assertEqual(result.returncode, 0, result.stderr)
            path = Path(evidence) / "drain" / "drains.txt"
            drains = path.read_text() if path.exists() else ""
        return result.stdout, drains

    def test_a_drain_that_finishes_with_only_blocked_work_left_is_done_and_uncordoned(self):
        stdout, drains = self.cycle([status(moving=1, blocked=1), status(stopping=1, blocked=1),
                                     status(blocked=1)])
        self.assertIn("done drain drain cycle 0: rb-a-1 drained", stdout)
        self.assertRegex(drains, r"drain node=rb-a-1 done=\d+ uncordoned=\d+ left=blocked:1 dips=none ok ")

    def test_a_replica_pinned_by_a_label_only_this_node_has_may_stay(self):
        # #3218: the soak pins an app to one node by a required label. Its
        # replicas wait for a node that can take them, and none ever can.
        stdout, drains = self.cycle([status(moving=1, waiting=["no_label_match"]),
                                     status(waiting=["no_label_match", "no_label_match"])])
        self.assertIn("done drain drain cycle 0: rb-a-1 drained", stdout)
        self.assertRegex(drains, r"done=\d+ uncordoned=\d+ left=waiting:2 dips=none ok ")

    def test_a_replica_waiting_for_any_other_reason_is_work_left_and_fails_by_name(self):
        stdout, drains = self.cycle([status(waiting=["no_label_match", "no_room"])], stubs="drain_wait_budget=1;")
        self.assertIn("feature:drain:drain --verdict fail", stdout)
        self.assertIn("done=- ", drains)
        self.assertIn("left=waiting:2 ", drains)
        self.assertIn("a replica still waits for a node that can take it after 1 s (waiting:2: no_room)", drains)

    def test_a_budget_spent_before_the_first_status_still_reads_one(self):
        # The flake of 28 Dec 2026: with a 1 s budget, a second that began
        # between the drain's start and the loop's first deadline check left
        # the loop unrun, so the line said "work still moving" with nothing
        # left. A budget of 0 spends it every time.
        stdout, drains = self.cycle([status(waiting=["no_label_match", "no_room"])], stubs="drain_wait_budget=0;")
        self.assertIn("feature:drain:drain --verdict fail", stdout)
        self.assertIn("left=waiting:2 ", drains)
        self.assertIn("a replica still waits for a node that can take it after 0 s (waiting:2: no_room)", drains)

    def test_no_fresh_report_keeps_it_waiting(self):
        stdout, drains = self.cycle([status(awaiting=True), status(phase="drained")])
        self.assertIn("left=nothing", drains)
        self.assertIn("done drain drain", stdout)

    def test_an_app_below_its_count_before_the_drain_fails_it(self):
        stdout, drains = self.cycle([status(moving=1), status(phase="drained")], ready=("3", "3", "2", "3"))
        self.assertIn("feature:drain:drain --verdict fail", stdout)
        self.assertIn("dips=default/web:2/3 fail an app fell below", drains)

    def test_a_surge_above_the_count_is_no_dip(self):
        _, drains = self.cycle([status(moving=1), status(phase="drained")], ready=("3", "4", "3"))
        self.assertIn("dips=none ok", drains)

    def test_a_drain_that_never_finishes_fails_and_is_still_uncordoned(self):
        stdout, drains = self.cycle([status(moving=1)], stubs="drain_wait_budget=0;")
        self.assertIn("feature:drain:drain --verdict fail", stdout)
        self.assertIn("done=- uncordoned=", drains)
        self.assertIn("left=moving:1 ", drains)
        self.assertIn("work still moving after 0 s (moving:1)", drains)

    def test_a_drain_that_wont_start_fails(self):
        stdout, drains = self.cycle([status()], DRAIN_START="refused")
        self.assertIn("relish drain didn't start: error: refused", drains)
        self.assertIn("--verdict fail", stdout)

    def test_an_uncordon_that_leaves_the_drain_fails(self):
        _, drains = self.cycle([status(phase="drained")], UNCORDON="broken")
        self.assertIn("uncordoned=- ", drains)
        self.assertIn("the drain didn't end on uncordon", drains)

    def test_a_down_node_is_skipped(self):
        stdout, drains = self.cycle([status()], index=1, stubs="down=(0 0 1 0);")
        self.assertIn("--verdict skip --detail cycle 1: rb-a-2 is down", stdout)
        self.assertEqual(drains, "")

    def test_the_hooks_are_valid_bash(self):
        result = subprocess.run(["bash", "-n", str(HOOKS)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


class Snapshots(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.state = {}
        self.count = 0

    def check(self, text):
        self.count += 1
        directory = Path(self.temp.name) / str(self.count)
        directory.mkdir()
        (directory / "drain-drains.txt").write_text(text)
        return [item["check"] for item in drain.findings(self.state, directory, NOW, False)
                if item["severity"] == "fail"]

    def test_a_clean_drain_counts_once(self):
        self.assertEqual(self.check(drain_line()), [])
        self.check(drain_line())
        self.assertEqual(self.state["drains_ok"], 1)
        self.assertEqual(self.state["done_max"], 12)

    def test_a_dip_fails_even_if_marked_ok(self):
        self.assertEqual(self.check(drain_line(dips="default/web:2/3")), ["drain"])
        self.assertEqual(self.state["dips"], 1)

    def test_a_failed_drain_fails(self):
        self.assertEqual(self.check(drain_line(done="-", verdict="fail", detail="work still moving")), ["drain"])


class Gates(unittest.TestCase):
    def test_the_lane_is_on_probation_and_owes_half_the_cycles(self):
        self.assertTrue(drain.PROBATION)
        self.assertEqual(drain.required({"tier": "final"}), {"feature:drain:drain": 4})
        self.assertEqual(drain.required({"schedule": "compressed"}), {"feature:drain:drain": 2})

    def test_enough_clean_drains_pass_and_any_dip_fails(self):
        metadata = {"schedule": "compressed"}
        self.assertEqual(drain.gates({"drains_ok": 2}, metadata, 0)[0]["verdict"], "PASS")
        self.assertEqual(drain.gates({"drains_ok": 1}, metadata, 0)[0]["verdict"], "FAIL")
        self.assertEqual(drain.gates({"drains_ok": 2, "dips": 1}, metadata, 0)[0]["verdict"], "FAIL")


if __name__ == "__main__":
    unittest.main()
