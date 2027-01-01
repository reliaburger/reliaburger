"""The standby lane (#2114, the 0.4.2 plan's group 8): its hooks and its
checks, without a cluster.

sustained/features/standby.sh probes the copy's alert every fourth cycle and
samples the copy at every check; soak_features/standby.py judges them."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
HOOKS = RELEASE / "sustained" / "features" / "standby.sh"
NOW = 1_790_000_000

standby = checker.feature_modules()["standby"]


def sample(at, age=30, state="current", window=False, alert="inactive", home="rb-a-1"):
    evidence = None if state is None else {"node": "rb-a-3", "state": state, "copy_age_secs": age, "max_loss_secs": 180}
    return json.dumps({"t": at, "window": window, "home": home, "standby": evidence, "alert": alert}) + "\n"


def probe_line(at=NOW, fired="95", cleared="40", verdict="ok", detail="fired while cut off, cleared once healed"):
    return f"{at} probe home=rb-a-1 standby=rb-a-3 fired={fired} cleared={cleared} {verdict} {detail}\n"


class Samples(unittest.TestCase):
    def setUp(self):
        self.state = {}

    def judge(self, text):
        return [item["check"] for item in standby.judge_samples(self.state, text) if item["severity"] == "fail"]

    def test_a_current_copy_passes(self):
        self.assertEqual(self.judge(sample(NOW) + sample(NOW + 60, age=50)), [])
        self.assertEqual(self.state["samples"], 2)
        self.assertEqual(self.state["quiet_age_max"], 50)

    def test_a_stale_copy_in_a_fault_window_is_no_finding(self):
        text = "".join(sample(NOW + step * 60, age=200 + step * 60, window=True, alert="firing") for step in range(10))
        self.assertEqual(self.judge(text), [])

    def test_a_copy_stale_outside_windows_past_the_grace_fails_once(self):
        text = "".join(sample(NOW + step * 60, age=130 + step * 60, alert="firing") for step in range(10))
        self.assertEqual(self.judge(text), ["standby-stale"])
        self.assertEqual(self.state["stale_failures"], 1)

    def test_a_copy_back_in_its_window_ends_the_streak(self):
        text = (sample(NOW, age=150, alert="pending") + sample(NOW + 300, age=40)
                + sample(NOW + 400, age=130, alert="pending") + sample(NOW + 700, age=30))
        self.assertEqual(self.judge(text), [])

    def test_samples_are_judged_once_however_often_they_are_collected(self):
        text = "".join(sample(NOW + step * 60, age=130 + step * 60, alert="firing") for step in range(10))
        self.judge(text)
        self.assertEqual(self.judge(text), [])
        self.assertEqual(self.state["samples"], 10)

    def test_a_copy_past_its_window_and_the_lag_without_the_alert_fails(self):
        self.assertEqual(self.judge(sample(NOW, age=120 + standby.ALERT_LAG + 1, window=True, alert="inactive")),
                         ["standby-alert"])
        self.assertEqual(self.judge(sample(NOW + 10, age=120 + standby.ALERT_LAG - 1, alert="pending")), [])

    def test_an_alert_that_cant_be_read_is_no_finding(self):
        self.assertEqual(self.judge(sample(NOW, age=900, window=True, alert="unknown")), [])

    def test_an_alert_still_firing_after_the_copy_is_back_fails_after_the_lag(self):
        text = sample(NOW, age=40, alert="firing") + sample(NOW + standby.ALERT_LAG + 1, age=50, alert="firing")
        self.assertEqual(self.judge(text), ["standby-alert"])
        self.assertEqual(self.state["alert_stuck"], 1)

    def test_no_standby_evidence_resets_the_streaks(self):
        text = (sample(NOW, age=400, alert="firing") + sample(NOW + 100, state=None)
                + sample(NOW + 500, age=400, alert="firing"))
        self.assertEqual(self.judge(text), [])


class Late(unittest.TestCase):
    def test_a_copy_is_late_when_the_product_says_so(self):
        # src/standby/spec.rs's test asserts the same table for late_copy_ms.
        spec = (RELEASE.parent.parent / "src/standby/spec.rs").read_text()
        for max_loss, late in ((180, 120), (300, 170), (600, 420), (3600, 2670)):
            self.assertEqual(standby.late_after(max_loss), late)
            self.assertIn(f"late_copy_ms({max_loss * 1000:_}), {late * 1000:_})", spec)

    def test_the_lanes_window_is_the_apps_and_the_hooks(self):
        hooks = HOOKS.read_text()
        self.assertIn(f"standby_max_loss={standby.MAX_LOSS}\n", hooks)


class Probes(unittest.TestCase):
    def test_a_probe_that_fired_and_cleared_passes_once(self):
        state = {}
        self.assertEqual(standby.judge_probes(state, probe_line() + probe_line()), [])
        self.assertEqual(state["probes_ok"], 1)

    def test_a_probe_whose_alert_never_fired_fails(self):
        state = {}
        found = standby.judge_probes(state, probe_line(fired="-", cleared="-", verdict="fail",
                                                       detail="standby_stale didn't fire within 270 s of the cut"))
        self.assertEqual([item["check"] for item in found], ["standby-probe"])
        self.assertIn("didn't fire", found[0]["detail"])

    def test_an_unreadable_line_is_skipped(self):
        self.assertEqual(standby.judge_probes({}, "garbage\n1 probe home=x\n"), [])


class Gates(unittest.TestCase):
    def test_the_lane_is_on_probation_and_owns_the_apps_wtf_entries(self):
        self.assertTrue(standby.PROBATION)
        self.assertEqual(standby.WTF_RESOURCES, ("app.soak-standby/default",))

    def test_the_products_findings_are_held_to_the_cores_limits_outside_fault_windows(self):
        state = {}
        entry = {"id": "standby-stale", "affected_resource": "app.soak-standby/default", "title": "stale"}
        entries = {"critical": [], "warnings": [entry]}
        self.assertEqual(standby.wtf_findings(state, entries, NOW, False), [])
        found = standby.wtf_findings(state, entries, NOW + checker.WTF_WARNING_LIMIT + 1, False)
        self.assertEqual([item["check"] for item in found], ["standby-wtf"])
        self.assertEqual(standby.wtf_findings({}, entries, NOW, True), [])

    def test_probes_owed_every_fourth_cycle(self):
        self.assertEqual(standby.required({"tier": "final"}), {"feature:standby:probe": 2})
        self.assertEqual(standby.required({"schedule": "compressed"}), {"feature:standby:probe": 1})

    def test_rows_pass_only_with_samples_probes_and_no_failures(self):
        metadata = {"schedule": "compressed"}
        verdicts = [row["verdict"] for row in standby.gates({"samples": 3, "probes_ok": 1}, metadata, 0)]
        self.assertEqual(verdicts, ["PASS", "PASS"])
        verdicts = [row["verdict"] for row in standby.gates({"samples": 3, "stale_failures": 1, "probes_ok": 1,
                                                             "alert_missing": 1}, metadata, 0)]
        self.assertEqual(verdicts, ["FAIL", "FAIL"])
        self.assertEqual([row["verdict"] for row in standby.gates({}, metadata, 0)], ["FAIL", "FAIL"])


# A stand-in cluster for feature_standby_cycle: soak-standby on node 1, its
# standby on node 3. `gsh` records the nft commands; the alert's states come
# from $evidence/alerts, one a line (the last repeats).
STUBS = r"""
vm=(x rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 0); address=(x 10.0.0.1 10.0.0.2 10.0.0.3)
sleep() { :; }
event() { echo "event $*"; }
feature_done() { echo "done $*"; }
open_window() { echo "open $*"; }
close_window() { echo "close $*"; }
feature_wait() { echo "$1"; }
node_index() { case $1 in rb-a-1) echo 1 ;; rb-a-2) echo 2 ;; rb-a-3) echo 3 ;; *) return 1 ;; esac; }
node_loss_node_of() { echo "${HOME_NODE:-1}"; }
node_loss_standby_json() { echo '{"node": "rb-a-3", "state": "current", "copy_age_secs": 30}'; }
gsh() { echo "gsh $1: $2" >> "$evidence/gsh.log"; [ "${CUT:-ok}" = ok ]; }
standby_alert() {
    local n; n=$(cat "$evidence/alerts.n" 2>/dev/null || echo 1)
    line=$(sed -n "${n}p" "$evidence/alerts"); [ -n "$line" ] || line=$(tail -1 "$evidence/alerts")
    echo $(( n + 1 )) > "$evidence/alerts.n"; echo "$line"
}
"""


class Cycle(unittest.TestCase):
    def cycle(self, alerts, index=0, stubs="", **env):
        with tempfile.TemporaryDirectory() as evidence:
            (Path(evidence) / "standby").mkdir()
            (Path(evidence) / "alerts").write_text("\n".join(alerts) + "\n")
            result = subprocess.run(
                ["bash", "-c", f'repository="{RELEASE.parent.parent}"; . "{HOOKS}"; {STUBS} {stubs} feature_standby_cycle {index}'],
                capture_output=True, text=True, timeout=60,
                env={"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "evidence": evidence, **env})
            self.assertEqual(result.returncode, 0, result.stderr)
            probes = Path(evidence) / "standby" / "probes.txt"
            gsh = Path(evidence) / "gsh.log"
            return result.stdout, probes.read_text() if probes.exists() else "", gsh.read_text() if gsh.exists() else ""

    def test_a_probe_cuts_the_standby_off_the_home_and_sees_the_alert_fire_and_clear(self):
        stdout, probes, gsh = self.cycle(["inactive", "pending", "firing", "firing", "inactive"])
        self.assertIn("gsh 3: nft add table inet soak_standby_probe", gsh)
        self.assertIn("ip daddr 10.0.0.1 tcp dport 9117 drop", gsh)
        self.assertIn("gsh 3: nft delete table inet soak_standby_probe", gsh)
        self.assertRegex(probes, r"probe home=rb-a-1 standby=rb-a-3 fired=\d+ cleared=\d+ ok ")
        self.assertIn("done standby probe cycle 0", stdout)
        self.assertIn("open standby-probe 0 3", stdout)

    def test_an_alert_that_never_fires_fails_the_probe_and_still_heals(self):
        stdout, probes, gsh = self.cycle(["inactive"], stubs="standby_cut_seconds=0;")
        self.assertIn("nft delete table", gsh)
        self.assertIn("fired=- cleared=- fail standby_stale didn't fire", probes)
        self.assertIn("feature:standby:probe --verdict fail", stdout)

    def test_a_cut_that_cant_be_made_fails_by_name(self):
        _, probes, _ = self.cycle(["firing"], CUT="broken")
        self.assertIn("couldn't cut rb-a-3 off rb-a-1", probes)

    def test_other_cycles_do_nothing(self):
        stdout, probes, gsh = self.cycle(["firing"], index=1)
        self.assertEqual((stdout, probes, gsh), ("", "", ""))

    def test_the_hooks_are_valid_bash(self):
        result = subprocess.run(["bash", "-n", str(HOOKS)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
