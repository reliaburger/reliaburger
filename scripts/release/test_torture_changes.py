"""The torture run's change clients and its network faults (#3415).

A fake API answers the clients, and a fake shell stands in for the nodes, so
none of this needs a cluster."""
import json
from pathlib import Path
import random
import re
import subprocess
import tempfile
import threading
import time
import tomllib
import unittest

import torture_changes as changes
import torture_history as history
import torture_history_convert as convert

RELEASE = Path(__file__).resolve().parent
LAYER = RELEASE / "sustained" / "feature-layer.sh"
FEATURES = RELEASE / "sustained" / "features"
N1, N2, N3 = NODES = ["node-1", "node-2", "node-3"]
COMPLETE = {"type": "Complete", "created": 1, "instances": []}


def lines(path):
    return [json.loads(line) for line in Path(path).read_text().splitlines()]


class FakeApi:
    """One cluster's desired state. `answers` holds (status, answer) pairs or
    exceptions to give instead of a yes, next one first."""

    def __init__(self, answers=()):
        self.apps, self.policies, self.generation = {}, {}, 0
        self.answers = list(answers)
        self.asked, self.down = [], set()

    def change(self, node, path, body, content_type, timeout):
        self.asked.append((node, path, body))
        if self.answers:
            answer = self.answers.pop(0)
            if isinstance(answer, Exception):
                raise answer
            return answer
        kind, _, rest = path.removeprefix("/v1/").partition("/")
        if kind == "apply":
            config = tomllib.loads(body)
            for name, spec in config.get("app", {}).items():
                self.apps[name] = dict(spec)
            self.policies.update(config.get("policy", {}))
            return 200, COMPLETE
        if kind == "scale":
            self.apps[rest.split("/")[0]]["replicas"] = json.loads(body)["replicas"]
            return 200, COMPLETE
        if kind == "policies":
            self.policies.pop(rest.split("/")[0], None)
            return 200, '{"status":"deleted"}'
        self.apps.pop(rest.split("/")[0], None)
        return 202, '{"status":"deleting"}'

    def request(self, node, method, path, body=None, timeout=10):
        if node in self.down:
            raise ConnectionError("down")
        if path == "/v1/policies":
            return 200, json.dumps({"policies": self.policies, "generation": self.generation})
        if path == "/v1/status":
            return 200, json.dumps([{"id": "torture-1-busy-0", "app_name": "torture-1-busy", "namespace": "torture",
                                     "state": "ready", "restart_count": 0, "pid": 9, "age_seconds": 3}])
        app = path.split("/")[3]
        if app not in self.apps:
            return 404, '{"error":"no app"}'
        return 200, json.dumps({"app": app, "namespace": "torture", "spec": self.apps[app]})


class Clients(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "changes.jsonl"
        self.api = FakeApi()
        self.recorder = changes.Recorder(self.path)
        self.addCleanup(lambda: self.recorder.file.close())
        self.session = changes.Session(self.recorder, self.api, NODES, ["ENC[AGE:a]", "ENC[AGE:b]"], 10, threading.Event())

    def changer(self, node=None, policies=False, seed=1):
        return changes.Changer(1, self.session, random.Random(seed), node, policies)

    def test_a_deploy_is_noted_before_it_is_asked_and_read_back_through_another_node(self):
        changer = self.changer(N1)
        changer.change_app(changer.busy)
        call, answer, seen = lines(self.path)
        self.assertEqual((call["event"], call["op"], call["client"], call["node"]), ("call", "deploy", "changes-1", N1))
        self.assertEqual((answer["id"], answer["outcome"], answer["claim"]), (call["id"], "ok", "accepted"))
        self.assertEqual((seen["what"], seen["known"]), ("desired_app", True))
        self.assertNotEqual(seen["node"], N1)
        asked, = call["apps"]
        for field in ("namespace", "app", "image", "version", "replicas"):
            self.assertEqual(seen[field], asked[field], field)

    def test_what_an_app_carries_as_a_secret_stays_out_of_the_history(self):
        changer = self.changer(N1)
        changer.deploy(changer.busy.now)
        self.assertIn("TORTURE_SECRET", self.api.asked[0][2])
        self.assertNotIn("ENC[", self.path.read_text())

    def test_no_answer_is_unknown_and_nothing_is_read_back(self):
        self.api.answers = [TimeoutError("timed out")]
        changer = self.changer(N1)
        changer.change_app(changer.busy)
        call, answer = lines(self.path)
        self.assertEqual((answer["outcome"], "claim" in answer, "status" in answer), ("unknown", False, False))
        self.assertIn("TimeoutError", answer["error"])

    def test_a_name_that_may_still_change_is_never_used_again_and_still_read(self):
        changer = self.changer(N1)
        changer.change_app(changer.busy)
        self.api.answers = [TimeoutError("timed out")]
        changer.change_app(changer.busy)
        changer.change_app(changer.busy)
        calls = [entry for entry in lines(self.path) if entry["event"] == "call"]
        self.assertEqual([entry["apps"][0]["app"] for entry in calls],
                         ["torture-1-busy-1", "torture-1-busy-1", "torture-1-busy-2"])
        self.assertEqual(calls[-1]["op"], "deploy")
        self.assertIn("torture-1-busy-1", self.session.readable(0))

    def test_a_refused_change_keeps_its_name(self):
        self.api.answers = [(503, json.dumps({"error": changes.NOTHING_WRITTEN[0]}))]
        changer = self.changer(N1)
        changer.change_app(changer.busy)
        self.assertEqual(lines(self.path)[1]["outcome"], "refused")
        self.assertEqual(changer.busy.now, "torture-1-busy-1")

    def test_too_many_names_left_behind_are_deleted_oldest_first_and_once(self):
        changer = self.changer(N1)
        for _ in range(changes.MOST_LEFT + 1):
            changer.busy.leave()
        self.api.answers = [TimeoutError("timed out")]
        changer.step()
        call, answer = lines(self.path)
        self.assertEqual((call["op"], call["apps"][0]["app"], answer["outcome"]), ("delete", "torture-1-busy-1", "unknown"))
        self.assertFalse(changer.tidy())
        # It's read now and then, and at the end.
        self.assertIn("torture-1-busy-1", self.session.readable(0))
        self.assertIn("torture-1-busy-1", self.session.every_app())

    def test_a_run_picked_up_again_goes_on_with_new_names(self):
        changer = self.changer(N1)
        changer.change_app(changer.busy)
        again = changes.Recorder(self.path)
        self.addCleanup(again.file.close)
        later = changes.Changer(1, changes.Session(again, self.api, NODES, [], 10, threading.Event()), random.Random(1), N1)
        self.assertEqual((later.busy.now, later.busy.left), ("torture-1-busy-2", ["torture-1-busy-1"]))
        self.assertEqual(later.calm.now, "torture-1-calm-1")

    def test_a_policy_that_may_still_change_is_never_used_again(self):
        changer = self.changer(N1, policies=True)
        self.api.answers = [TimeoutError("timed out")]
        changer.change_policy()
        used, = lines(self.path)[0]["entries"]
        for _ in range(30):
            changer.change_policy()
        later = {name for entry in lines(self.path)[2:] if entry["event"] == "call" for name in entry["entries"]}
        self.assertNotIn(used, later)

    def test_a_node_of_its_own_is_the_only_one_a_client_asks(self):
        changer = self.changer(N2, policies=True)
        for _ in range(60):
            changer.step()
        self.assertEqual({node for node, _, _ in self.api.asked}, {N2})

    def test_a_client_changes_only_its_own_apps_and_uses_every_change(self):
        changer = self.changer(policies=True)
        for _ in range(200):
            changer.step()
        calls = [entry for entry in lines(self.path) if entry["event"] == "call"]
        self.assertEqual({entry["op"] for entry in calls}, {"deploy", "scale", "delete", "config"})
        self.assertEqual({entry["action"] for entry in calls if entry["op"] == "config"}, {"add", "remove"})
        self.assertEqual({app["app"] for entry in calls for app in entry.get("apps", ())},
                         {"torture-1-busy-1", "torture-1-calm-1"})
        self.assertEqual({entry["node"] for entry in calls}, set(NODES))

    def test_every_line_follows_the_format(self):
        changer = self.changer(policies=True)
        self.api.answers = [ConnectionError("gone"), (503, "no leader"), (409, "owned")]
        for _ in range(100):
            changer.step()
        self.session.read_instances(N1)
        self.assertEqual(history.problems(lines(self.path)), [])

    def test_versions_and_ids_are_never_used_twice(self):
        changer = self.changer()
        for _ in range(100):
            changer.step()
        calls = [entry for entry in lines(self.path) if entry["event"] == "call"]
        versions = [app["version"] for entry in calls for app in entry.get("apps", ()) if "version" in app]
        self.assertEqual(len(versions), len(set(versions)))
        self.assertEqual(len(calls), len({entry["id"] for entry in calls}))

    def test_a_removed_app_is_seen_as_unknown_to_the_cluster(self):
        changer = self.changer(N1)
        changer.change_app(changer.busy)
        changer.delete(changer.busy.now)
        self.session.read_app(N3, changer.busy.now)
        self.assertIs(lines(self.path)[-1]["known"], False)
        # The next change creates it again.
        changer.change_app(changer.busy)
        self.assertEqual([entry["op"] for entry in lines(self.path) if entry["event"] == "call"],
                         ["deploy", "delete", "deploy"])

    def test_a_node_that_does_not_answer_leaves_no_reading(self):
        self.api.down = {N1}
        self.session.read_app(N1, "torture-1-busy")
        self.session.read_policies(N1)
        self.session.read_instances(N1)
        self.assertEqual(lines(self.path), [])

    def test_the_last_round_reads_every_app_through_every_node(self):
        self.session.stop.set()
        changes.run_clients(self.session, 1, 0.01, 0.01)
        seen = {(entry["node"], entry["app"]) for entry in lines(self.path) if entry.get("what") == "desired_app"}
        apps = [f"torture-{number}-{kind}-1" for number in range(1, 5) for kind in ("busy", "calm")]
        self.assertEqual(seen, {(node, app) for node in NODES for app in apps})


class Answers(unittest.TestCase):
    def test_only_a_definite_answer_is_definite(self):
        for status, answer, outcome in (
                (200, COMPLETE, "ok"),
                (202, '{"status":"deleting"}', "ok"),
                (200, {"type": "Error", "message": "app web: refused by the cluster: quota"}, "refused"),
                (200, {"type": "Error", "message": "no such image", "status": 404}, "refused"),
                (200, {"type": "Error", "message": "outcome unknown: the write didn't commit within 60s"}, "unknown"),
                (200, {"type": "Error", "message": "raft write failed: no quorum"}, "unknown"),
                (200, {"type": "Error", "message": "unreachable", "status": 502}, "unknown"),
                (409, "changed meanwhile", "refused"), (404, "no app", "not_found"),
                *((503, json.dumps({"error": text}), "refused") for text in changes.NOTHING_WRITTEN),
                (503, '{"error":"failed to update desired state: raft write outcome unknown"}', "unknown"),
                (500, json.dumps({"error": changes.NOTHING_WRITTEN[0]}), "unknown"),
                (503, "no leader", "unknown"), (504, "timed out", "unknown"), (None, None, "unknown")):
            with self.subTest(status=status, answer=answer):
                self.assertEqual(changes.classify(status, answer)[0], outcome)

    def test_the_answers_that_prove_nothing_was_written_are_the_ones_bun_sends(self):
        sources = "".join((RELEASE.parents[1] / "src" / "bun" / "api" / name).read_text()
                          for name in ("apply.rs", "upgrade.rs"))
        # Rust's line continuation leaves out the newline and the indent.
        sources = re.sub(r"\\\n\s*", "", sources)
        for text in changes.NOTHING_WRITTEN:
            with self.subTest(text):
                self.assertIn(text, sources)

    def test_the_files_sent_are_toml(self):
        app = tomllib.loads(changes.manifest("web", "v1", 2, "ENC[AGE:x]"))["app"]["web"]
        self.assertEqual((app["namespace"], app["replicas"], app["env"]),
                         ("torture", 2, {"TORTURE_VERSION": "v1", "TORTURE_SECRET": "ENC[AGE:x]"}))
        # The soak's nodes have no memory to spare, so the apps ask for none.
        self.assertNotIn("memory", app)
        self.assertIn("deny", tomllib.loads(changes.policy("torture-1"))["policy"]["torture-1"])


class History(unittest.TestCase):
    def convert(self, *rows, live=()):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "metadata.json").write_text(json.dumps({"tier": "fast", "started_at": 1, "finished_at": 9}))
            (evidence / "state.json").write_text(json.dumps({"nodes": NODES}))
            for name, entries in (("changes.jsonl", rows), ("history-live.jsonl", live)):
                if entries:
                    (evidence / name).write_text("".join(json.dumps(entry) + "\n" for entry in entries))
            convert.convert(evidence, evidence / "history.jsonl")
            return lines(evidence / "history.jsonl")

    def test_the_clients_lines_are_merged_in_time_order(self):
        row = dict(event="observe", what="desired_app", source="changes", node=N1, app="a", namespace="torture", known=False)
        fault = dict(event="fault_start", source="soak", kind="network_split", nodes=[N1], id="s", wall_ms=2000)
        found = self.convert(dict(row, began_wall_ms=900, wall_ms=1000), dict(row, began_wall_ms=2900, wall_ms=3000), live=[fault])
        self.assertEqual([entry.get("wall_ms") for entry in found[1:-1]], [1000, 2000, 3000])
        self.assertEqual(history.problems(found), [])
        self.assertNotIn(convert.NO_SPLIT, found[0]["missing"])
        self.assertNotIn(convert.NO_CHANGES, found[0]["missing"])

    def test_a_run_without_them_says_so(self):
        missing = self.convert()[0]["missing"]
        self.assertIn(convert.NO_SPLIT, missing)
        self.assertIn(convert.NO_CHANGES, missing)


class Faults(unittest.TestCase):
    """sustained/features/changes.sh, with the nodes faked."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        (self.directory / "changes").mkdir()

    def shell(self, script):
        prelude = f"""set -euo pipefail
repository={RELEASE.parents[1]} evidence={self.directory} features_dir={FEATURES} feature_checks_dir={RELEASE}/soak_features
history_tool={RELEASE}/torture_history.py history_log={self.directory}/history-live.jsonl smoker_tool=/nonexistent
vm=('' {N1} {N2} {N3}) address=('' 10.0.0.1 10.0.0.2 10.0.0.3) down=(0 0 0 0) current_slot=3:x
schedule=compressed hold_min=20 hold_max=40 seed=1 avoid=0 dropped=7
with_timeout() {{ shift; "$@"; }}
. {LAYER}
. {RELEASE}/sustained/history.sh
. {FEATURES}/changes.sh
say() {{ :; }}; job_mark_fault() {{ :; }}; instances_json() {{ return 1; }}; wait_until() {{ echo "wait avoid=$avoid"; }}
check() {{ :; }}; random_between() {{ echo "$2"; }}; current_leader() {{ echo 2; }}; random_follower() {{ echo 3; }}
open_window() {{ echo "window $*"; }}; settle() {{ echo "settle $1"; }}; event() {{ echo "event $*"; }}
record_failure() {{ echo "FAILURE $1: $2"; }}
gsh() {{ echo "counter packets $dropped bytes 9 drop"; }}
gsh_in() {{ echo "node $1" >> "$evidence/guest"; cat >> "$evidence/guest"; }}
"""
        result = subprocess.run(["/bin/bash", "-c", prelude + script], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def cuts(self, kind):
        return json.loads(self.shell(f"changes_cuts {kind} 2 3 1"))

    def test_the_cuts_noted_are_the_ones_the_filter_makes(self):
        address = {"10.0.0.1": N1, "10.0.0.3": N3}
        for kind in ("isolate", "deaf", "mute", "bridge"):
            with self.subTest(kind):
                made = set()
                for way, names in re.findall(r"ip (saddr|daddr) \{? ?([\d., ]+?) \}? ?counter drop", self.shell(f"changes_rules {kind} 2 3 1").replace("  ", " ")):
                    for name in names.replace(" ", "").split(","):
                        made.add((address[name], N2) if way == "saddr" else (N2, address[name]))
                self.assertTrue(made)
                self.assertEqual({tuple(cut) for cut in self.cuts(kind)}, made)

    def test_each_kind_cuts_what_it_says(self):
        self.assertEqual(len(self.cuts("isolate")), 4)
        self.assertEqual({cut[1] for cut in self.cuts("deaf")}, {N2})
        self.assertEqual({cut[0] for cut in self.cuts("mute")}, {N2})
        self.assertEqual(sorted(self.cuts("bridge")), [[N2, N3], [N3, N2]])

    def test_loss_drops_a_part_of_both_directions(self):
        rules = self.shell("changes_rules loss 2 3 1")
        self.assertEqual(rules.count("numgen random mod 100 < 33 counter drop"), 2)

    def test_a_fault_is_noted_held_removed_and_settled(self):
        output = self.shell("changes_one isolate leader")
        self.assertNotIn("FAILURE", output)
        # The soak's own requests keep off the node while it's cut off.
        self.assertIn("wait avoid=2", output)
        self.assertLess(output.index("window changes-isolate"), output.index("settle fault:changes-isolate"))
        self.assertIn("feature:changes:isolate:leader", output)
        events = lines(self.directory / "history-live.jsonl")
        self.assertEqual([entry["event"] for entry in events], ["fault_start", "fault_active", "fault_clear", "fault_end"])
        self.assertEqual((events[0]["kind"], events[0]["nodes"], len(events[0]["cuts"])), ("network_split", [N2], 4))
        self.assertEqual(history.problems(events), [])
        guest = (self.directory / "guest").read_text()
        self.assertEqual(guest.count("node 2"), 2)
        self.assertTrue(guest.rstrip().endswith("delete table inet torture_changes\nRULES"))

    def test_a_fault_that_dropped_nothing_is_a_failure(self):
        output = self.shell("dropped=0; changes_one isolate leader")
        self.assertIn("FAILURE changes-isolate", output)
        self.assertNotIn("feature:changes:", output)

    def test_a_failed_injection_is_unknown_and_still_removed(self):
        output = self.shell('gsh_in() { cat > /dev/null; echo call >> "$evidence/calls"; [ "$(wc -l < "$evidence/calls")" -gt 1 ]; }\n'
                            "changes_one loss follower")
        self.assertIn("could not inject loss", output)
        events = lines(self.directory / "history-live.jsonl")
        self.assertEqual((events[0]["kind"], events[1]["outcome"], events[-1]["event"]), ("packet_loss", "unknown", "fault_end"))

    def test_a_fault_that_could_not_be_removed_has_no_end(self):
        self.shell('gsh_in() { cat > /dev/null; echo call >> "$evidence/calls"; [ "$(wc -l < "$evidence/calls")" -eq 1 ]; }\n'
                   "changes_one mute leader")
        self.assertEqual(lines(self.directory / "history-live.jsonl")[-1]["event"], "fault_clear")

    def test_an_hour_has_every_fault(self):
        planned = self.shell("for cycle in 0 1 2 3; do feature_changes_plan $cycle; done").split()
        self.assertEqual(len(planned), 8)
        self.assertEqual(len(set(planned)), 8)
        self.assertEqual({item.split(":")[2] for item in planned}, {"isolate", "deaf", "mute", "bridge", "loss"})

    def test_a_slot_runs_its_planned_faults_and_starts_stopped_clients_again(self):
        output = self.shell("changes_start() { echo started; changes_pid=$$; }; changes_one() { echo \"fault $1:$2\"; }\n"
                            ": > \"$evidence/events.jsonl\"; feature_changes_cycle 0; feature_changes_cycle 1")
        self.assertEqual(output.count("started"), 1)
        planned = self.shell("feature_changes_plan 0; feature_changes_plan 1").replace("feature:changes:", "fault ")
        self.assertEqual(re.findall(r"fault \S+", output), planned.splitlines())


class ByRequest(unittest.TestCase):
    def ask(self, names):
        script = (f'. "{LAYER}"; soak_features=(changes kitchen); feature_ask "{names}" || exit 3; '
                  'echo "${soak_features[*]}"')
        result = subprocess.run(["/bin/bash", "-c", script], capture_output=True, text=True)
        return result.returncode, result.stdout.split()

    def test_the_feature_runs_only_when_asked_for(self):
        self.assertEqual(self.ask(""), (0, ["kitchen"]))
        self.assertEqual(self.ask("changes"), (0, ["changes", "kitchen"]))

    def test_only_a_by_request_feature_can_be_asked_for(self):
        self.assertEqual(self.ask("kitchen")[0], 3)
        self.assertEqual(self.ask("chagnes")[0], 3)

    def test_the_gates_plan_does_not_change(self):
        for tier in ("fast", "final"):
            with self.subTest(tier):
                plans = [subprocess.run([str(RELEASE / "qualify-jobs-sustained.sh"), "--tier", tier, "--plan", "--seed", "1",
                                         *extra], capture_output=True, text=True, timeout=60) for extra in ((), ("--with-features", "changes"))]
                self.assertEqual([plan.returncode for plan in plans], [0, 0], plans[0].stderr + plans[1].stderr)
                without, with_changes = (plan.stdout for plan in plans)
                self.assertNotIn("changes", without)
                self.assertEqual([line for line in with_changes.splitlines()
                                  if " feature changes" not in line and not line.startswith("plan: features ")],
                                 [line for line in without.splitlines() if not line.startswith("plan: features ")])
                self.assertIn("plan: cycle 0 feature changes feature:changes:isolate:leader", with_changes)


if __name__ == "__main__":
    unittest.main()
