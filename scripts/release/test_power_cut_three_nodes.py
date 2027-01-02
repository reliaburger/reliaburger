#!/usr/bin/env python3
"""The three-node power cuts choose, check and write down what they say they do (#2067).

`qualify-power-cut-endurance.sh --nodes 3` drives real VMs, so only a real run shows what
a cut does to a cluster. These tests cover power_cut/three_nodes.py against a stand-in
for the cluster, and power_cut/history.py, which turns a run of either size into the
torture history's format.
"""
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE / "power_cut"), str(HERE)]

import endurance  # noqa: E402
import history  # noqa: E402
import three_nodes  # noqa: E402
import torture_history  # noqa: E402

NAMES = [None, "one", "two", "three"]
JOURNAL = "2026-11-18T10:00:01+00:00 n systemd[1]: Started reliaburger.service - x.\n"


def view(leader="one", me="one", term=3, applied=50, voters=("one", "two", "three")):
    return {"role": "leader" if leader == me else "follower", "leader": leader, "term": term, "applied": applied,
            "voters": sorted(voters)}


def whole(**fields):
    return {name: view(me=name, **fields) for name in NAMES[1:]}


class Choices(unittest.TestCase):
    def test_a_seed_and_a_cut_always_give_the_same_choices(self):
        self.assertEqual(three_nodes.choose(7, 12), three_nodes.choose(7, 12))
        self.assertNotEqual([three_nodes.choose(7, cut) for cut in range(9)],
                            [three_nodes.choose(8, cut) for cut in range(9)])

    def test_every_kind_and_both_disk_faults_come_up(self):
        chosen = [three_nodes.choose(1, cut) for cut in range(1, 300)]
        self.assertEqual({one["kind"] for one in chosen}, {"site", "staggered", "node"})
        self.assertEqual({one["disk"] for one in chosen}, {None, "disk_full", "slow_disk"})
        self.assertEqual({one["nodes"][0] for one in chosen if one["kind"] == "node"}, {1, 2, 3})
        soon = sum(one["soon"] for one in chosen)
        self.assertTrue(100 < soon < 200, soon)

    def test_a_choice_hangs_together(self):
        for cut in range(1, 300):
            one = three_nodes.choose(2, cut)
            self.assertEqual(sorted(one["back"]), one["nodes"])
            times = sorted(one["back"].values())
            gaps = [later - earlier for earlier, later in zip(times, times[1:])]
            if one["kind"] == "staggered":
                self.assertTrue(all(30 <= gap <= 180 for gap in gaps), one)
            else:
                self.assertEqual(len(set(times)), 1, one)
            self.assertEqual(one["disk"] is None, one["disk_node"] is None)
            if one["disk"]:
                self.assertIn(one["disk_node"], one["nodes"])
            self.assertLessEqual(one["pause"], three_nodes.SOON)


class Checks(unittest.TestCase):
    def test_a_whole_council_passes_and_each_way_to_be_broken_does_not(self):
        self.assertTrue(three_nodes.council_check(whole(), whole(term=4, applied=60))["pass"])
        two_leaders = whole()
        two_leaders["two"] = view(leader="two", me="two")
        missing = whole()
        del missing["three"]
        for after, said in ((missing, "only 2 of 3"), (two_leaders, "no one leader"),
                            (whole(leader=None), "no one leader"), (whole(voters=("one", "two")), "not three voters"),
                            (whole(term=2), "term went back"), (whole(applied=49), "applied index went back")):
            result = three_nodes.council_check(whole(), after)
            self.assertIs(result["pass"], False, said)
            self.assertIn(said, result["reason"])

    def test_the_acknowledged_change_must_be_seen_through_every_node(self):
        seen = {"one": "9", "two": "9", "three": "9"}
        self.assertTrue(three_nodes.change_check("9", seen)["pass"])
        lost = three_nodes.change_check("9", dict(seen, two="8"))
        self.assertIs(lost["pass"], False)
        self.assertIn("asked through two, the cluster says 8", lost["reason"])
        gone = three_nodes.change_check("9", dict(seen, three=False))
        self.assertIn("through three, the cluster says there is no such app", gone["reason"])
        # A node that didn't answer isn't a lost change.
        self.assertIsNone(three_nodes.change_check("9", {"one": "9"})["pass"])
        self.assertIs(three_nodes.change_check("9", {"one": "8"})["pass"], False)
        self.assertIsNone(three_nodes.change_check("9", {})["pass"])
        self.assertIsNone(three_nodes.change_check(None, {})["pass"])

    def test_a_counter_that_went_back_under_a_living_client_is_a_loss(self):
        good = {"pass": True, "counter": 90}
        self.assertTrue(three_nodes.went_back(good, three_nodes.regressions_in("\n"))["pass"])
        lost = three_nodes.went_back(good, three_nodes.regressions_in("80 72\n"))
        self.assertIs(lost["pass"], False)
        self.assertIn("from 80 to 72", lost["reason"])
        self.assertIsNone(three_nodes.went_back(good, three_nodes.regressions_in("Could not connect\n"))["pass"])

    def test_one_bad_node_fails_the_lot_and_an_unread_one_leaves_it_open(self):
        good, bad, open_ = {"pass": True}, {"pass": False, "reason": "x"}, {"pass": None, "reason": "y"}
        self.assertTrue(three_nodes.every({"a": good, "b": good})["pass"])
        self.assertIs(three_nodes.every({"a": bad, "b": open_})["pass"], False)
        self.assertIsNone(three_nodes.every({"a": good, "b": open_})["pass"])

    def test_bun_on_a_node_that_kept_its_power_must_not_start_again(self):
        self.assertTrue(endurance.journal_check("nothing new\n", 0)["pass"])
        result = endurance.journal_check(JOURNAL, 0)
        self.assertIs(result["pass"], False)
        self.assertIn("1 times since the cut, not at all", result["reason"])

    def test_an_app_whose_node_kept_its_power_needs_no_new_start_but_any_is_held(self):
        self.assertIs(endurance.resume_check("0\n", 50, 1)["pass"], False)
        self.assertTrue(endurance.resume_check("0\n", 50, 1, must_start=False)["pass"])
        self.assertIs(endurance.resume_check("0\n40\n", 50, 1, must_start=False)["pass"], False)

    def test_the_council_has_120_seconds_to_find_a_leader(self):
        recovery = {"api_seconds": 20, "settled_seconds": 90}
        self.assertTrue(endurance.timing_check(recovery)["pass"])
        self.assertTrue(endurance.timing_check(dict(recovery, quorum_seconds=120))["pass"])
        for quorum in (121, None):
            self.assertIs(endurance.timing_check(dict(recovery, quorum_seconds=quorum))["pass"], False)


class Cluster:
    """A stand-in for World: three nodes that are on or off, and two apps that count.

    LOSE is how many of the writer's last numbers its node's next cut loses."""

    def __init__(self, clock):
        self.names, self.off, self.clock = NAMES, set(), clock
        self.writer, self.redis, self.starts = 500, 400, {"writer": [0], "redis": [0]}
        self.apps, self.regressions, self.lose, self.forget = {}, [], 0, False
        self.answers_change = (200, {"type": "Complete"})
        self.writing, self.deleted, self.no_token = True, [], set()
        self.scripts, self.terms, self.stops = [], 3, []
        self.api = mock.Mock(change=self.change)

    def change(self, node, path, body, content_type, timeout):
        if path.startswith("/v1/delete/"):
            self.deleted.append(path.split("/")[3])
            return 200, "{}"
        app = re.search(r"\[app\.([a-z0-9-]+)\]", body)[1]
        if self.answers_change[0] == 200:
            self.apps[app] = tomllib.loads(body)["app"][app]["env"]["TORTURE_VERSION"]
        return self.answers_change

    def answers(self, node):
        return node not in self.off

    def read(self, node, path, timeout=10):
        if node in self.off:
            return None
        if path == "/v1/cluster/council":
            leader = next((name for place, name in enumerate(NAMES) if place and place not in self.off), None) \
                if len(self.off) < 2 else None
            return {"role": "leader" if NAMES[node] == leader else "follower", "leader": leader, "term": self.terms,
                    "last_applied_log": 50, "members": [{"name": name, "voter": True} for name in NAMES[1:]]}
        if path == "/v1/status":
            return [] if len(self.off) < 2 and node not in self.no_token else None
        app = path.split("/")[3]
        return {"spec": {"env": {"TORTURE_VERSION": self.apps[app]}}} if app in self.apps else False

    def relish(self, *arguments, timeout=120):
        said = " ".join(arguments)
        if said.startswith("logs ") and self.writing:
            self.writer, self.redis = self.writer + 10, self.redis + 1
        if said.startswith("logs soak-writer"):
            return 0, f"ACK {self.writer}\n", ""
        if said.startswith("logs soak-redis-client"):
            return 0, f"INCR {self.redis}\n", ""
        if "awk" in arguments:
            return 0, f"MAX {self.writer + 50}\nLAST {self.writer + 50}\n", ""
        if "/data/resumes" in said:
            return 0, "".join(f"{value}\n" for value in self.starts["writer"]), ""
        if "soak:starts" in said:
            return 0, "".join(f"{value}\n" for value in self.starts["redis"]), ""
        if "GET soak:counter" in said:
            return 0, f"{self.redis + 5}\n", ""
        if "soak:regressions" in said:
            return 0, "".join(f"{last} {now}\n" for last, now in self.regressions) or "\n", ""
        if said.endswith("apps --instances"):
            rows = [("soak-writer", "two"), ("soak-redis", "three"), ("soak-redis-client", "one")]
            rows += [(app, "one") for app in self.apps]
            return 0, json.dumps([{"app_name": app, "node": node, "state": "ready", "id": f"{app}-0",
                                   "namespace": "default"} for app, node in rows]), ""
        if said.endswith(" nodes"):
            return 0, json.dumps([{"node_id": name, "state": "alive", "is_leader": name == "one", "is_council": True}
                                  for name in NAMES[1:]]), ""
        raise AssertionError(f"unexpected relish {said}")

    def guest(self, node, script, timeout=120):
        self.scripts.append((node, script))
        if script.startswith("journalctl"):
            return 0, JOURNAL if " -b " in script else ""
        if "boot_id" in script:
            return 0, f"boot-{node}\nMainPID=7\nNRestarts=0\n1700000000.5\n"
        return 0, ""

    def stop(self, node):
        self.off.add(node)
        self.stops.append(node)
        if node == 2:
            self.starts["writer"].append(self.writer - self.lose)
        if node == 1:
            self.starts["redis"].append(self.redis)
        if self.forget:
            self.apps = {app: "old" for app in self.apps}
        now = three_nodes.now_ms()
        return now, now + 5, True

    def start(self, node):
        self.off.discard(node)
        now = three_nodes.now_ms()
        return {"first_on_ms": now, "on_asked_ms": now, "on_ms": now + 9, "start_retries": 0, "forwarder_retries": 0,
                "started": True}


class OneCut(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.evidence = Path(directory.name)
        (self.evidence / "logs").mkdir()
        self.seconds = 1_800_000_000.0
        for target, fake in ((three_nodes, "now_ms"),):
            patch = mock.patch.object(target, fake, self.now_ms)
            patch.start()
            self.addCleanup(patch.stop)
        self.cluster = Cluster(lambda: self.seconds)
        self.run = {"seed": 5, "writer_starts": 1, "redis_starts": 1, "nodes": 3, "node_names": NAMES[1:],
                    "started": "2027-01-04T20:00:00Z", "release": "0.4.2", "tier": "quick", "cuts_started": 0,
                    "cutting_since_ms": int(self.seconds * 1000)}

    def now_ms(self):
        self.seconds += 0.001
        return int(self.seconds * 1000)

    def sleep(self, seconds):
        self.seconds += seconds

    def cut(self, number=1, **choice):
        """Make cut NUMBER and record it. The waits are added to the clock at once."""
        chosen = dict({"kind": "site", "nodes": [1, 2, 3], "back": {1: 10, 2: 10, 3: 10}, "work": 100, "disk": None,
                       "disk_node": None, "soon": True, "pause": 1}, **choice)
        cut = three_nodes.Cut(self.evidence, number, self.run, self.cluster, self.sleep, lambda: self.seconds)
        # One node after another: threads would share the fake clock.
        cut.each = lambda nodes, action: {node: action(node) for node in nodes}
        cut.watch_for_leader = lambda term, off, found: found.update(
            majority_ms=1000, leader_ms=3000, token_ms={node: self.now_ms() + 10**6 for node in off})
        detail = cut.make(chosen)
        with mock.patch("sys.stdout"):
            endurance.main(["record", "--evidence", str(self.evidence), "--cut", str(number),
                            "--detail", json.dumps(detail)])
        return json.loads((self.evidence / "cuts.jsonl").read_text().splitlines()[-1])

    def test_a_cut_of_every_node_that_loses_nothing_passes(self):
        line = self.cut()
        self.assertEqual((line["violations"], line["undecided"]), ([], []), line["invariants"])
        self.assertEqual(sorted(line["invariants"]), ["I1", "I2", "I3", "I4", "I5", "I6", "I7"])
        self.assertEqual(line["must_start"], {"writer": True, "redis": True})
        self.assertEqual(line["recovery"]["quorum_seconds"], 2.0)
        self.assertEqual(self.run["cuts_started"], 1)

    def test_lost_writes_are_found_by_where_the_writer_went_on(self):
        self.cluster.lose = 3
        line = self.cut()
        self.assertEqual(line["violations"], ["I1"])
        last = line["acked"]["writer"]
        self.assertIn(f"resumed at {last - 3}, below the acknowledged {last}", line["invariants"]["I1"]["reason"])

    def test_a_forgotten_change_is_found(self):
        self.cluster.forget = True
        self.assertEqual(self.cut()["violations"], ["I3"])

    def test_a_cut_of_one_node_expects_a_start_only_there(self):
        line = self.cut(kind="node", nodes=[3], back={3: 10})
        self.assertEqual(line["violations"], [], line["invariants"])
        self.assertEqual(line["must_start"], {"writer": False, "redis": False})
        self.assertEqual([node for node, script in self.cluster.scripts if " -b " in script], [3])
        self.assertEqual([node for node, script in self.cluster.scripts if "--since=@" in script], [1, 2])

    def test_a_counter_that_went_back_while_its_client_lived_is_found(self):
        self.cluster.regressions = [[400, 398]]
        self.assertEqual(self.cut(kind="node", nodes=[3], back={3: 10})["violations"], ["I2"])

    def test_every_cut_says_how_long_before_it_the_last_writes_were(self):
        line = self.cut(soon=True, pause=2)
        self.assertTrue(2 <= line["seconds_since"]["change"] < 4, line["seconds_since"])
        self.assertTrue(2 <= line["seconds_since"]["writer"] < 4, line["seconds_since"])
        line = self.cut(number=2, soon=False, pause=0)
        self.assertGreaterEqual(line["seconds_since"]["change"], 100)

    def test_an_app_that_writes_nothing_has_no_fresh_write_to_lose(self):
        self.cluster.writing = False
        line = self.cut(disk="disk_full", disk_node=2)
        self.assertIsNone(line["seconds_since"]["writer"])
        self.assertTrue(line["readings"]["writer"]["still"])

    def test_a_number_is_dated_by_the_last_reading_without_it(self):
        cut = three_nodes.Cut(self.evidence, 1, self.run, self.cluster, self.sleep, lambda: self.seconds)
        seen = iter([(5, 100), (5, 200), (6, 300)])
        cut.ledger = lambda kind: dict(zip(("value", "began_ms"), next(seen)))
        self.assertEqual(cut.fresh("redis"), {"value": 6, "began_ms": 300, "after_ms": 200, "still": False})

    def test_the_watcher_times_the_leader_and_each_cut_nodes_first_read_with_a_token(self):
        cut = three_nodes.Cut(self.evidence, 1, self.run, self.cluster, lambda _: self.cluster.off.clear(),
                              lambda: self.seconds)
        self.cluster.off = {1, 2}
        found = {"cut_ms": 1, "token_ms": {}}
        cut.watch_for_leader(3, [1, 2], found)
        self.assertEqual(sorted(found["token_ms"]), [1, 2])
        self.assertLessEqual(found["majority_ms"], found["leader_ms"])
        # A majority that never left was there from the cut on. A node whose token read never
        # works has no time.
        self.cluster.no_token = {3}
        found = {"cut_ms": 1, "token_ms": {}}
        cut.sleep = lambda _: found.update(stop=True)
        cut.watch_for_leader(3, [3], found)
        self.assertEqual((found["majority_ms"], found["token_ms"]), (1, {}))

    def test_dropped_apps_are_deleted_once_there_are_more_than_a_few(self):
        self.cluster.answers_change = (500, "broken")
        self.cut()
        self.assertEqual(self.cluster.deleted, [])
        self.cut(number=2)
        self.assertEqual(self.run["change_left"], [f"torture-cut-{number}" for number in range(1, 6)])
        self.cut(number=3)
        self.assertEqual(self.cluster.deleted, ["torture-cut-1"])

    def test_a_change_nobody_knows_the_end_of_is_never_held_against_the_cluster(self):
        self.cluster.answers_change = (500, "broken")
        line = self.cut()
        self.assertEqual(line["violations"], [])
        self.assertEqual(line["undecided"], ["I3"])
        # The cut still counts for everything else.
        summary = endurance.summarise({"cuts_started": 1}, [line])
        self.assertEqual(summary["pooled"]["bound95"], endurance.bound95(1))
        self.assertEqual(summary["topologies"]["3"]["undecided_by_check"], {"I3": 1})
        self.assertEqual(summary["topologies"]["3"]["unclear_changes_cuts"], [1])
        # Each try used a name of its own, and the next one does too.
        self.assertEqual([change["app"] for change in line["changes"]],
                         ["torture-cut-1", "torture-cut-2", "torture-cut-3"])
        self.cluster.answers_change = (200, {"type": "Complete"})
        self.assertEqual(self.cut(number=2)["changes"][0]["app"], "torture-cut-4")

    def test_a_change_the_harness_died_in_counts_as_unknown(self):
        self.run.update(change_app=2, change_count=4, change_version="3", change_open=True)
        change = self.cut()["changes"][0]
        self.assertEqual((change["app"], change["version"]), ("torture-cut-3", "5"))

    def test_a_refused_change_leaves_the_last_one_standing(self):
        self.cut()
        self.cluster.answers_change = (400, "no")
        line = self.cut(number=2)
        self.assertEqual(line["undecided"], [])
        self.assertEqual(line["invariants"]["I3"]["version"], "1")

    def test_without_a_last_number_the_cut_is_not_made_and_the_disk_is_mended(self):
        self.cluster.writer, self.cluster.writing = 0, False
        with self.assertRaises(three_nodes.NotMade):
            self.cut(disk="disk_full", disk_node=2)
        self.assertEqual(self.cluster.stops, [])
        self.assertEqual(self.run["cuts_started"], 0)
        self.assertIn((2, three_nodes.UNFILL), self.cluster.scripts)
        self.assertIsNone(self.run["disk_open"])

    def test_a_full_disk_is_emptied_once_its_node_is_back(self):
        self.cut(disk="disk_full", disk_node=2)
        scripts = [script for node, script in self.cluster.scripts if node == 2]
        self.assertLess(scripts.index(three_nodes.FILL), scripts.index(three_nodes.UNFILL))
        self.assertIsNone(self.run["disk_open"])

    def test_what_a_stopped_run_left_on_a_disk_is_taken_away_first(self):
        self.run["disk_open"] = {"id": "disk_full-1-1", "kind": "disk_full", "node": 3}
        self.cut()
        self.assertEqual(self.cluster.scripts[0], (3, three_nodes.UNFILL))

    def test_the_run_is_written_in_the_format_of_the_torture_history(self):
        self.cut(disk="slow_disk", disk_node=2)
        self.cut(number=2, kind="staggered", back={1: 10, 2: 70, 3: 150}, soon=False)
        (self.evidence / "run.json").write_text(json.dumps(self.run))
        entries = history.build(self.evidence)
        self.assertEqual(torture_history.problems(entries), [])
        self.assertEqual((entries[0]["nodes"], entries[0]["live"]), (NAMES[1:], False))
        self.assertEqual(entries[-1], {"event": "end", "source": "evidence", "lines": len(entries)})
        times = [entry["wall_ms"] for entry in entries[1:-1]]
        self.assertEqual(times, sorted(times))
        kinds = [entry["kind"] for entry in entries if entry["event"] == "fault_start"]
        self.assertEqual((kinds.count("power_off"), kinds.count("slow_disk")), (6, 1))
        seen = {entry["what"] for entry in entries if entry["event"] == "observe"}
        self.assertEqual(seen, {"acknowledged", "ledger", "instances", "desired_app", "members", "node_process",
                                "clock"})
        calls = [entry for entry in entries if entry["event"] == "call"]
        returns = {entry["id"]: entry["outcome"] for entry in entries if entry["event"] == "return"}
        self.assertEqual([returns[call["id"]] for call in calls], ["ok", "ok"])
        last = [entry for entry in entries if entry.get("what") == "desired_app"][-1]
        self.assertEqual((last["version"], last["known"]), (calls[-1]["apps"][0]["version"], True))


class OlderAndBrokenRuns(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.evidence = Path(directory.name)

    def build(self, run, lines=(), live=()):
        (self.evidence / "run.json").write_text(json.dumps(dict({"seed": 1, "node_names": ["one"]}, **run)))
        (self.evidence / "cuts.jsonl").write_text("".join(json.dumps(line) + "\n" for line in lines))
        for entry in live:
            history.note(self.evidence, **entry)
        entries = history.build(self.evidence)
        self.assertEqual(torture_history.problems(entries), [])
        return entries

    def test_a_cut_without_its_line_and_one_without_times_are_named_as_missing(self):
        missing = " ".join(self.build({"cuts_started": 2}, [{"cut": 1, "topology": "1"}])[0]["missing"])
        self.assertIn("cuts [1], which an older harness made", missing)
        self.assertIn("cut 2, in the middle of which the run was stopped", missing)

    def test_an_unanswered_change_has_a_call_and_no_return(self):
        entries = self.build({}, live=[{"id": "deploy-1", "app": "torture-cut-1", "version": "1", "node": "one",
                                        "asked_ms": 5}])
        self.assertEqual([entry["event"] for entry in entries], ["run", "call", "end"])

    def test_a_second_stop_of_a_booted_guest_is_a_cut_of_its_own(self):
        line = {"cut": 1, "verified": {"began_ms": 90, "ended_ms": 95},
                "power": [{"node": "one", "asked_ms": 10, "off_ms": 11, "first_on_ms": 20, "again_asked_ms": 50,
                           "again_off_ms": 51, "on_asked_ms": 52, "on_ms": 70, "started": True}]}
        entries = self.build({"cuts_started": 1}, [line])
        ends = {entry["id"]: entry["wall_ms"] for entry in entries if entry["event"] == "fault_end"}
        self.assertEqual(ends, {"power_off-1-one": 50, "power_off-1-one-again": 70})

    def test_power_that_never_came_back_has_no_end(self):
        line = {"cut": 1, "verified": {"began_ms": 90, "ended_ms": 95},
                "power": [{"node": "one", "asked_ms": 10, "off_ms": 11, "first_on_ms": 20, "on_asked_ms": 20,
                           "started": False}]}
        self.assertNotIn("fault_end", [entry["event"] for entry in self.build({"cuts_started": 1}, [line])])

    def test_an_orderly_stop_is_put_together_from_its_steps(self):
        (self.evidence / "run.json").write_text("{}")
        for step in ("start", "active", "clear", "end"):
            extra = ["--kind", "stop_cluster"] if step == "start" else []
            self.assertEqual(history.main(["fault", "--evidence", str(self.evidence), "--id", "stop-1", "--step", step,
                                           *extra]), 0)
        events = [entry["event"] for entry in self.build({})[1:-1]]
        self.assertEqual(events, ["fault_start", "fault_active", "fault_clear", "fault_end"])


class Files(unittest.TestCase):
    def test_the_soaks_redis_client_and_its_labels_are_used(self):
        workloads = tomllib.loads((HERE / "power_cut/workloads.toml").read_text()
                                  + (HERE / "power_cut/workloads-three.toml").read_text())["app"]
        soak = tomllib.loads((HERE / "sustained/soak-workloads.toml").read_text())["app"]
        for app in ("soak-writer", "soak-redis"):
            self.assertEqual(workloads[app]["placement"], soak[app]["placement"])
        self.assertEqual(workloads["soak-redis-client"]["command"], soak["soak-redis-client"]["command"])
        labels = {workloads[app]["placement"]["required"][0].split("=")[1] for app in ("soak-writer", "soak-redis")}
        self.assertEqual(labels, set(three_nodes.LABELS.values()))

    def test_the_harness_takes_one_or_three_nodes(self):
        script = HERE / "qualify-power-cut-endurance.sh"
        result = subprocess.run(["bash", str(script), "--nodes", "2", "--duration", "1h", "--plan"],
                                capture_output=True, text=True, timeout=60)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--nodes takes 1 or 3", result.stderr)
        result = subprocess.run(["bash", str(script), "--nodes", "3", "--duration", "1h", "--plan", "--seed", "4"],
                                capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(result.stdout.splitlines()), 20)


if __name__ == "__main__":
    unittest.main()
