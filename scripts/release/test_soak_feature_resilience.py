"""The resilience assessment lane (#631, the 0.4.2 plan's groups 6 and 8):
its hooks and its checks, without a cluster.

Around each node loss (the failover lane's, or this lane's own) the harness
keeps the assessment taken before it and what each app did during it;
soak_features/resilience.py compares the two."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
HOOKS = RELEASE / "sustained" / "features" / "resilience.sh"
SHARED = RELEASE / "sustained" / "node-loss.sh"
NOW = 1_790_000_000

resilience = checker.feature_modules()["resilience"]


def app(name, node, serving="keeps", replacement="restored", quorum=True, nodes=None, unknown=None, daemon=False):
    """An AppAssessment (src/cluster/resilience.rs) with one node loss. A
    daemon set's replacement is always `not_needed`, as the leader says."""
    if daemon:
        replacement = "not_needed"
    value = {"app": {"name": name, "namespace": "default"}, "placed": len(nodes or [node]), "nodes": nodes or [node],
             "daemon": daemon, "volume": False, "goals": [],
             "losses": [{"loss": {"kind": "node", "node": node},
                         "serving": {"kind": serving, **({"replicas": 1} if serving == "keeps" else {})},
                         "replacement": {"kind": replacement}, "data": {"kind": "not_at_risk"},
                         "council_keeps_quorum": quorum}]}
    if unknown:
        value["unknown"] = unknown
    return value


def loss(apps, samples, before, node="rb-a-1", lasted=240, prediction=None):
    return json.dumps({"t": NOW, "node": node, "maker": "failover",
                       "prediction": prediction if prediction is not None else
                       {"council": {"voters": [], "answering": [], "majority": 2}, "apps": apps},
                       "error": None, "before": before,
                       "samples": [{"t": NOW + 5 * index, "leader": True, **sample} for index, sample in enumerate(samples)],
                       "ended": NOW + lasted}) + "\n"


class Losses(unittest.TestCase):
    def setUp(self):
        self.state = {}

    def judge(self, text):
        return [item["detail"] for item in resilience.judge_losses(self.state, text) if item["severity"] == "fail"]

    def test_an_app_that_kept_serving_as_predicted_passes(self):
        text = loss([app("default-web", "rb-a-1")], [{"ready": {"default/default-web": 1}}] * 3,
                    {"default/default-web": 1})
        self.assertEqual(self.judge(text), [])
        self.assertEqual((self.state["losses"], self.state["apps_judged"]), (1, 1))

    def test_an_app_predicted_to_keep_serving_that_stopped_is_optimistic_and_fails(self):
        text = loss([app("web", "rb-a-1")], [{"ready": {"default/web": 1}}, {"ready": {"default/web": 0}},
                                             {"ready": {"default/web": 0}}], {"default/web": 1})
        self.assertIn("predicted to keep serving without rb-a-1, stopped", self.judge(text)[0])

    def test_one_read_at_zero_is_not_a_stop(self):
        text = loss([app("web", "rb-a-1")], [{"ready": {"default/web": 0}}, {"ready": {"default/web": 1}}],
                    {"default/web": 1})
        self.assertEqual(self.judge(text), [])

    def test_a_replacement_predicted_that_never_came_fails_once_the_loss_lasted(self):
        samples = [{"ready": {"default/web": 1}}] * 3
        text = loss([app("web", "rb-a-1", replacement="restored")], samples, {"default/web": 2})
        self.assertIn("predicted restored without rb-a-1, ended at 1 of 2", self.judge(text)[0])
        short = loss([app("web", "rb-a-1", replacement="restored")], samples, {"default/web": 2}, lasted=60)
        self.state = {}
        self.assertEqual(self.judge(short), [])

    def test_a_daemon_set_that_kept_its_copies_on_the_other_nodes_passes(self):
        # #3388: a daemon set runs one copy per node, so losing a node of
        # three leaves two, and `not_needed` says nothing replaces the third.
        # The 0.4.2 gate's fast rerun failed twelve daemon sets for ending at
        # 2 of 3 after 322 s.
        nodes = ["rb-a-1", "rb-a-2", "rb-a-3"]
        samples = [{"ready": {"default/soak-kitchen": 2}}] * 3
        text = loss([app("soak-kitchen", "rb-a-1", nodes=nodes, daemon=True)], samples,
                    {"default/soak-kitchen": 3}, lasted=322)
        self.assertEqual(self.judge(text), [])
        self.assertEqual(self.state["apps_judged"], 1)

    def test_a_daemon_set_that_lost_a_copy_on_a_survivor_fails(self):
        nodes = ["rb-a-1", "rb-a-2", "rb-a-3"]
        samples = [{"ready": {"default/soak-kitchen": 1}}] * 3
        text = loss([app("soak-kitchen", "rb-a-1", nodes=nodes, daemon=True)], samples,
                    {"default/soak-kitchen": 3}, lasted=322)
        self.assertIn("predicted not_needed without rb-a-1, ended at 1 of the 2 on the other nodes",
                      self.judge(text)[0])

    def test_a_standby_app_predicted_to_wait_that_came_back_is_pessimistic_and_recorded(self):
        samples = [{"ready": {"default/soak-standby": 0}}] * 2 + [{"ready": {"default/soak-standby": 1}}]
        text = loss([app("soak-standby", "rb-a-1", serving="stops", replacement="waits_for_volume")], samples,
                    {"default/soak-standby": 1})
        self.assertEqual(self.judge(text), [])
        self.assertEqual(self.state["pessimistic"], 1)
        self.assertIn("predicted waits_for_volume", self.state["pessimistic_examples"][0])

    def test_a_council_predicted_to_keep_quorum_without_a_leader_fails(self):
        samples = [{"ready": {"default/web": 1}, "leader": False}] * 10
        text = loss([app("web", "rb-a-1")], samples, {"default/web": 1})
        self.assertIn("had no leader", self.judge(text)[-1])

    def test_an_election_inside_the_grace_is_fine(self):
        samples = [{"ready": {"default/web": 1}, "leader": False}] * 3 + [{"ready": {"default/web": 1}}] * 5
        self.assertEqual(self.judge(loss([app("web", "rb-a-1")], samples, {"default/web": 1})), [])

    def test_an_unknown_assessment_is_counted_not_judged(self):
        text = loss([], [], {}, prediction={"unknown": "rb-a-2 has no fresh report", "council": {}, "apps": []})
        self.assertEqual(self.judge(text), [])
        self.assertEqual(self.state["unknown"], 1)
        self.assertEqual(self.state["unknown_reasons"], ["rb-a-2 has no fresh report"])

    def test_apps_elsewhere_unknown_or_already_down_are_not_compared(self):
        apps = [app("elsewhere", "rb-a-2"), app("odd", "rb-a-1", unknown="reaped"), app("idle", "rb-a-1")]
        text = loss(apps, [{"ready": {}}] * 3, {"default/idle": 0})
        self.assertEqual(self.judge(text), [])
        self.assertEqual(self.state["apps_judged"], 0)

    def test_each_loss_is_judged_once(self):
        text = loss([app("web", "rb-a-1")], [{"ready": {"default/web": 1}}], {"default/web": 1})
        self.judge(text + text)
        self.assertEqual(self.state["losses"], 1)


class Gates(unittest.TestCase):
    def test_the_lane_is_on_probation_and_owes_a_loss_on_each_node_loss_cycle(self):
        self.assertTrue(resilience.PROBATION)
        self.assertEqual(resilience.required({"tier": "final"}), {"feature:resilience:loss": 4})
        self.assertEqual(resilience.required({"schedule": "compressed"}), {"feature:resilience:loss": 1})

    def test_rows(self):
        metadata = {"schedule": "compressed"}
        self.assertEqual(resilience.gates({"losses": 1, "pessimistic": 3}, metadata, 0)[0]["verdict"], "PASS")
        self.assertEqual(resilience.gates({"losses": 1, "optimistic": 1}, metadata, 0)[0]["verdict"], "FAIL")
        self.assertEqual(resilience.gates({"unknown": 1}, metadata, 0)[0]["verdict"], "FAIL")

    def test_soak_spreads_unmet_goal_is_counted_outside_fault_windows(self):
        state = {}
        entries = {"warnings": [{"id": "resilience-goal-unmet", "affected_resource": "app.soak-spread/default"}],
                   "critical": []}
        self.assertEqual(resilience.wtf_findings(state, entries, NOW, False), [])
        resilience.wtf_findings(state, entries, NOW, True)
        self.assertEqual(state["goal_unmet"], 1)
        self.assertEqual(resilience.WTF_RESOURCES, ("app.soak-spread/default",))

    def test_the_hold_matches_the_hooks(self):
        hold = subprocess.run(["bash", "-c", f'repository=x; . "{HOOKS}"; echo "$resilience_hold"'],
                              capture_output=True, text=True, check=True).stdout.strip()
        self.assertEqual(int(hold), resilience.NODE_LOSS_HOLD)


# The shared bookkeeping (node-loss.sh) with the resilience lane on: what it
# writes for one loss.
STUBS = r"""
vm=(x rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 0); soak_features=(failover resilience standby)
feature_done() { echo "done $*"; }
api_node() { echo 2; }
api_get() { echo '{"council": {"voters": [], "answering": [], "majority": 2}, "apps": []}'; }
instances_json() { echo '[{"node": "rb-a-1", "app_name": "web", "namespace": "default", "state": "running"}, {"node": "rb-a-2", "app_name": "web", "namespace": "default", "state": "ready"}]'; }
rel() { echo '{}'; }
check() { echo rb-a-2; }
"""


class Bookkeeping(unittest.TestCase):
    def test_a_loss_is_one_line_with_the_prediction_the_counts_and_the_samples(self):
        with tempfile.TemporaryDirectory() as evidence:
            result = subprocess.run(
                ["bash", "-c", f'repository="{RELEASE.parent.parent}"; . "{SHARED}"; {STUBS} '
                               'node_loss_begin 1 failover; node_loss_sample 1; node_loss_sample 1; node_loss_end 1'],
                capture_output=True, text=True, timeout=60,
                env={"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "evidence": evidence})
            self.assertEqual(result.returncode, 0, result.stderr)
            [entry] = [json.loads(line) for line in (Path(evidence) / "resilience" / "losses.jsonl").read_text().splitlines()]
        self.assertEqual((entry["node"], entry["maker"]), ("rb-a-1", "failover"))
        self.assertEqual(entry["before"], {"default/web": 2})
        self.assertEqual(entry["prediction"]["apps"], [])
        self.assertEqual([sample["ready"] for sample in entry["samples"]], [{"default/web": 1}] * 2)
        self.assertTrue(all(sample["leader"] for sample in entry["samples"]))
        self.assertIn("done resilience loss rb-a-1 lost for", result.stdout)

    def test_without_the_resilience_lane_nothing_is_kept(self):
        with tempfile.TemporaryDirectory() as evidence:
            subprocess.run(["bash", "-c", f'repository=x; . "{SHARED}"; {STUBS} soak_features=(failover standby); '
                                          'node_loss_begin 1 failover; node_loss_sample 1; node_loss_end 1'],
                           capture_output=True, text=True, timeout=60, check=True,
                           env={"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "evidence": evidence})
            self.assertFalse((Path(evidence) / "resilience").exists())

    def test_the_hooks_are_valid_bash(self):
        result = subprocess.run(["bash", "-n", str(HOOKS)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
