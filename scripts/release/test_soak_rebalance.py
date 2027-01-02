"""The quiet tail's rebalance plan (#3223): which replicas to move so the
leak and alert checks don't arm on a cluster the faults left on one node."""
import json
import math
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import soak_rebalance

NODES = ["rb-a-1", "rb-a-2", "rb-a-3"]


def app(name, placements, namespace="default", **extra):
    """One entry of /v1/diagnostics/apps."""
    replicas = sum(placements.values())
    entry = dict(app=name, namespace=namespace, desired_replicas=replicas, scheduled_replicas=replicas,
                 placements=dict(placements), service_port=None,
                 volume_home_problem=dict(status="none"))
    entry.update(extra)
    return entry


def instances_for(apps):
    """`relish apps --instances` rows matching the council's placements,
    ordinals counted from 0 per app across the cluster."""
    rows = []
    for entry in apps:
        ordinal = 0
        for node, count in sorted(entry["placements"].items()):
            for _ in range(count):
                rows.append(dict(node=node, namespace=entry["namespace"], app_name=entry["app"],
                                 id=f"{entry['namespace']}__{entry['app']}-{ordinal}", state="ready",
                                 restart_count=0))
                ordinal += 1
    return rows


def skewed_cluster():
    """The 0.4.1 rehearsal's skew after the whole-cluster restart: 33/13/15
    replicas. Two daemons on every node, a volume app each on nodes 2 and 3,
    and 24 + 6 + 8 single-replica apps."""
    apps = [app("soak-identity", {node: 1 for node in NODES}),
            app("soak-slo", {node: 1 for node in NODES}),
            app("frontend", {node: 1 for node in NODES}),
            app("soak-writer", {"rb-a-2": 1}, managed_volumes=["/data"], volume_homes=["rb-a-2"]),
            app("soak-redis", {"rb-a-3": 1}, managed_volumes=["/data"], volume_homes=["rb-a-3"])]
    for node, count in (("rb-a-1", 30), ("rb-a-2", 9), ("rb-a-3", 11)):
        apps += [app(f"{node[-1]}-app-{index:02d}", {node: 1}) for index in range(count)]
    return apps


def loads(apps):
    totals = {node: 0 for node in NODES}
    for entry in apps:
        for node, count in entry["placements"].items():
            totals[node] += count
    return totals


class Plan(unittest.TestCase):
    def test_the_skew_is_the_issues(self):
        self.assertEqual(loads(skewed_cluster()), {"rb-a-1": 33, "rb-a-2": 13, "rb-a-3": 15})

    def test_a_skewed_cluster_gets_moves_that_bring_its_busiest_node_within_the_bound(self):
        apps = skewed_cluster()
        plan = soak_rebalance.plan(apps, instances_for(apps), NODES)
        self.assertEqual(plan["before"], {"rb-a-1": 33, "rb-a-2": 13, "rb-a-3": 15})
        movable = 30 + 9 + 11
        bound = math.ceil(movable / 3)
        # Three per-node apps everywhere, plus each node's volume app.
        self.assertEqual(plan["cap"], {"rb-a-1": bound + 3, "rb-a-2": bound + 4, "rb-a-3": bound + 4})
        self.assertTrue(plan["moves"])
        self.assertTrue(all(move["source"] == "rb-a-1" for move in plan["moves"]))
        self.assertEqual(plan["after"]["rb-a-1"], bound + 3)
        for node in NODES:
            self.assertLessEqual(plan["after"][node], plan["cap"][node])
        self.assertEqual(sum(plan["after"].values()), 61)

    def test_each_move_names_a_replica_on_its_source(self):
        apps = skewed_cluster()
        rows = instances_for(apps)
        plan = soak_rebalance.plan(apps, rows, NODES)
        where = {(row["namespace"], row["app_name"], int(row["id"].rsplit("-", 1)[1])): row["node"] for row in rows}
        for move in plan["moves"]:
            self.assertEqual(where[(move["namespace"], move["app"], move["ordinal"])], move["source"])
            self.assertNotEqual(move["source"], move["target"])

    def test_a_balanced_cluster_gets_no_moves(self):
        apps = [app("frontend", {node: 1 for node in NODES})]
        apps += [app(f"app-{index}", {NODES[index % 3]: 1}) for index in range(30)]
        plan = soak_rebalance.plan(apps, instances_for(apps), NODES)
        self.assertEqual(plan["moves"], [])
        self.assertEqual(plan["before"], plan["after"])

    def test_volume_apps_are_never_moved(self):
        apps = [app(f"data-{index}", {"rb-a-1": 1}, managed_volumes=["/data"]) for index in range(10)]
        apps += [app(f"homed-{index}", {"rb-a-1": 1}, volume_homes=["rb-a-1"]) for index in range(10)]
        apps += [app(f"app-{index}", {"rb-a-1": 1}) for index in range(6)]
        plan = soak_rebalance.plan(apps, instances_for(apps), NODES)
        self.assertEqual({move["app"] for move in plan["moves"]}, {f"app-{index}" for index in range(4)})
        self.assertEqual(plan["cap"]["rb-a-1"], 22)
        self.assertEqual(plan["after"], {"rb-a-1": 22, "rb-a-2": 2, "rb-a-3": 2})

    def test_an_app_whose_volume_home_may_have_a_problem_is_busy(self):
        self.assertFalse(soak_rebalance.busy(app("db", {"rb-a-1": 1})))
        for answer in (dict(status="problem", node="rb-a-1", code="away"), dict(status="unknown"),
                       dict(status="a-later-word"), None):
            self.assertTrue(soak_rebalance.busy(app("db", {"rb-a-1": 1}, volume_home_problem=answer)), answer)

    def test_daemon_and_per_node_apps_are_never_moved(self):
        # A daemon has a replica on every node, so no node lacks one.
        apps = [app(f"daemon-{index}", {node: 1 for node in NODES}) for index in range(5)]
        apps += [app(f"app-{index}", {"rb-a-1": 1}) for index in range(6)]
        plan = soak_rebalance.plan(apps, instances_for(apps), NODES)
        self.assertFalse([move for move in plan["moves"] if move["app"].startswith("daemon-")])
        self.assertEqual(plan["after"], {"rb-a-1": 7, "rb-a-2": 7, "rb-a-3": 7})

    def test_a_move_never_piles_an_apps_replicas_onto_one_node(self):
        # Two replicas on node 1, one on node 2: the one that moves goes to
        # node 3, never to node 2.
        apps = [app("web", {"rb-a-1": 2, "rb-a-2": 1})]
        apps += [app(f"app-{index}", {"rb-a-1": 1}) for index in range(4)]
        plan = soak_rebalance.plan(apps, instances_for(apps), NODES)
        for move in plan["moves"]:
            if move["app"] == "web":
                self.assertEqual(move["target"], "rb-a-3")
        self.assertLessEqual(max(plan["after"].values()), math.ceil(7 / 3))

    def test_apps_the_scheduler_is_busy_with_are_left_alone(self):
        unsettled = [app("stopped", {"rb-a-1": 1}, stopped=True),
                     app("short", {"rb-a-1": 1}, desired_replicas=2),
                     app("blocked", {"rb-a-1": 1}, blocked={"MaxReplicasExceeded": {}}),
                     app("rolling", {"rb-a-1": 1}, rollout_waiting_on=[{"node": "rb-a-2"}]),
                     app("failed", {"rb-a-1": 1}, rollout_failed={"node": "rb-a-2"}),
                     app("moving", {"rb-a-1": 1}, moving_copies=["rb-a-1"])]
        apps = unsettled + [app(f"app-{index}", {"rb-a-1": 1}) for index in range(6)]
        plan = soak_rebalance.plan(apps, instances_for(apps), NODES)
        self.assertTrue(plan["moves"])
        self.assertFalse({move["app"] for move in plan["moves"]} & {entry["app"] for entry in unsettled})

    def test_a_replica_with_no_ready_instance_or_a_canary_isnt_moved(self):
        apps = [app(f"app-{index}", {"rb-a-1": 1}) for index in range(6)]
        rows = instances_for(apps)
        rows[0]["state"] = "starting"
        rows[1]["id"] = "default__app-1-g4-0"
        plan = soak_rebalance.plan(apps, rows, NODES)
        moved = {move["app"] for move in plan["moves"]}
        self.assertNotIn("app-0", moved)
        self.assertNotIn("app-1", moved)

    def test_skipped_replicas_are_left_where_they_are(self):
        apps = [app(f"app-{index}", {"rb-a-1": 1}) for index in range(6)]
        skip = {("default", "app-0", 0), ("default", "app-1", 0)}
        plan = soak_rebalance.plan(apps, instances_for(apps), NODES, skip=skip)
        moved = {move["app"] for move in plan["moves"]}
        self.assertFalse(moved & {"app-0", "app-1"})
        self.assertEqual(plan["after"], {"rb-a-1": 2, "rb-a-2": 2, "rb-a-3": 2})

    def test_only_live_nodes_take_replicas(self):
        apps = [app(f"app-{index}", {"rb-a-1": 1}) for index in range(6)]
        plan = soak_rebalance.plan(apps, instances_for(apps), ["rb-a-1", "rb-a-2"])
        self.assertEqual({move["target"] for move in plan["moves"]}, {"rb-a-2"})
        self.assertEqual(plan["after"], {"rb-a-1": 3, "rb-a-2": 3})

    def test_the_plan_is_deterministic(self):
        apps = skewed_cluster()
        first = soak_rebalance.plan(apps, instances_for(apps), NODES)
        second = soak_rebalance.plan(list(reversed(apps)), list(reversed(instances_for(apps))), NODES)
        self.assertEqual(first, second)


class Summary(unittest.TestCase):
    def test_the_records_line_says_what_moved(self):
        line = soak_rebalance.summary(dict(before={"rb-a-1": 33, "rb-a-2": 13, "rb-a-3": 15},
                                           after={"rb-a-1": 20, "rb-a-2": 21, "rb-a-3": 20},
                                           planned=13, moved=12, failed=["default/x-0: refused"],
                                           seconds=410))
        self.assertEqual(line, "Before the quiet tail the harness moved 12 of 13 planned replicas in 410 s "
                               "(replicas per node 33/13/15 → 20/21/20); 1 failed: default/x-0: refused.")

    def test_an_unsettled_cluster_and_a_recovery_required_move_are_said_apart_from_failures(self):
        line = soak_rebalance.summary(dict(before={"rb-a-1": 6, "rb-a-2": 0, "rb-a-3": 0},
                                           after={"rb-a-1": 3, "rb-a-2": 2, "rb-a-3": 1},
                                           planned=4, moved=3, failed=[], recovery=["default/db-0 (m4)"],
                                           settled=False, settle_deadline=600, seconds=700))
        self.assertEqual(line, "Before the quiet tail the harness moved 3 of 4 planned replicas in 700 s "
                               "(replicas per node 6/0/0 → 3/2/1); 1 left recovery-required for a person to "
                               "resolve (`relish move resolve`): default/db-0 (m4); the cluster didn't settle "
                               "within 600 s after the moves: recorded on probation, and the quiet tail "
                               "started anyway.")

    def test_a_balanced_cluster_says_nothing_moved(self):
        line = soak_rebalance.summary(dict(before={"rb-a-1": 20, "rb-a-2": 21, "rb-a-3": 20},
                                           after={"rb-a-1": 20, "rb-a-2": 21, "rb-a-3": 20},
                                           planned=0, moved=0, failed=[], seconds=3))
        self.assertEqual(line, "Before the quiet tail the replicas were already spread (20/21/20); "
                               "the harness moved none.")


class UnreadSummary(unittest.TestCase):
    def test_a_rebalance_that_never_read_the_placements_says_so(self):
        line = soak_rebalance.summary(dict(before={}, after={}, planned=0, moved=0, failed=[], seconds=40))
        self.assertEqual(line, "Before the quiet tail the harness couldn't read the placements, so it moved nothing.")


class Record(unittest.TestCase):
    def test_the_exposure_section_carries_the_rebalance_line(self):
        import sustained_check
        line = "Before the quiet tail the harness moved 1 of 1 planned replicas in 30 s (replicas per node 3/1/1 → 2/2/1)."
        text = "\n".join(sustained_check.exposure_lines(dict(nodes=NODES), gated=True, rebalance=line))
        self.assertIn("## Leak-checker exposure (gated)", text)
        self.assertIn(f"- {line}", text)

    def test_a_run_without_a_rebalance_says_nothing_about_one(self):
        import sustained_check
        text = "\n".join(sustained_check.exposure_lines(dict(nodes=NODES), gated=True))
        self.assertNotIn("Before the quiet tail", text)


class CommandLine(unittest.TestCase):
    """What qualify-sustained.sh runs."""

    tool = Path(__file__).parent / "soak_rebalance.py"

    def run_tool(self, *arguments):
        return subprocess.run([sys.executable, str(self.tool), *arguments], stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True, timeout=60)

    def test_plan_prints_one_move_a_line_for_the_shell_and_keeps_the_json(self):
        apps = skewed_cluster()
        with tempfile.TemporaryDirectory() as scratch:
            scratch = Path(scratch)
            (scratch / "apps.json").write_text(json.dumps(apps))
            (scratch / "instances.json").write_text(json.dumps(instances_for(apps)))
            (scratch / "nodes.json").write_text(json.dumps(
                [dict(node_id=node, state="alive", is_leader=node == "rb-a-1") for node in NODES]
                + [dict(node_id="rb-a-9", state="dead")]))
            (scratch / "skip.txt").write_text("default/1-app-00 0\n")
            result = self.run_tool("plan", str(scratch / "apps.json"), str(scratch / "instances.json"),
                                   str(scratch / "nodes.json"), "--skip", str(scratch / "skip.txt"),
                                   "--json", str(scratch / "plan.json"))
            self.assertEqual(result.returncode, 0, result.stderr)
            plan = json.loads((scratch / "plan.json").read_text())
        lines = result.stdout.splitlines()
        self.assertEqual(len(lines), len(plan["moves"]))
        target, ordinal, source, to = lines[0].split()
        first = plan["moves"][0]
        self.assertEqual((target, int(ordinal), source, to),
                         (f"{first['namespace']}/{first['app']}", first["ordinal"], first["source"], first["target"]))
        self.assertNotIn("default/1-app-00", result.stdout)
        self.assertNotIn("rb-a-9", result.stdout)

    def test_unreadable_evidence_plans_nothing_and_fails(self):
        with tempfile.TemporaryDirectory() as scratch:
            missing = str(Path(scratch) / "missing.json")
            result = self.run_tool("plan", missing, missing, missing)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")


FAKE_CLUSTER = r"""
import json, sys
path, *args = sys.argv[1:]
state = json.load(open(path))
replicas = state["replicas"]
if args[:2] == ["--output", "json"]:
    args = args[2:]
def save():
    json.dump(state, open(path, "w"))
if args == ["nodes"]:
    print(json.dumps([dict(node_id=node, state="alive") for node in state["nodes"]]))
elif args == ["diagnostics"]:
    apps = {}
    for replica in replicas:
        entry = apps.setdefault((replica["namespace"], replica["app"]), dict(
            app=replica["app"], namespace=replica["namespace"], desired_replicas=0, scheduled_replicas=0, volume_home_problem=dict(status="none"),
            placements={}, managed_volumes=["/data"] if replica.get("volume") else []))
        entry["desired_replicas"] += 1
        entry["scheduled_replicas"] += 1
        entry["placements"][replica["node"]] = entry["placements"].get(replica["node"], 0) + 1
    print(json.dumps(list(apps.values())))
elif args == ["apps", "--instances"]:
    print(json.dumps([dict(node=r["node"], namespace=r["namespace"], app_name=r["app"], state="ready",
                           id=f"{r['namespace']}__{r['app']}-{r['ordinal']}") for r in replicas]))
elif args[:2] == ["move", "status"]:
    # A move of an app whose name has `stuck` needs a person (recovery-required).
    stuck = state.get("stuck", {})
    print(json.dumps(dict(id=int(args[2]), phase="recovery-required" if args[2] in stuck else "completed")))
elif args[0] == "move":
    namespace, name = args[1].split("/")
    ordinal, target = int(args[args.index("--replica") + 1]), args[args.index("--to") + 1]
    if "pinned" in name:
        print("error: app doesn't fit the target", file=sys.stderr)
        sys.exit(1)
    state["moves"] = state.get("moves", 0) + 1
    if "stuck" in name:
        state.setdefault("stuck", {})[str(state["moves"])] = name
    else:
        for replica in replicas:
            if (replica["namespace"], replica["app"], replica["ordinal"]) == (namespace, name, ordinal):
                replica["node"] = target
    state.setdefault("log", []).append(" ".join(args))
    save()
    print(json.dumps(dict(id=state["moves"], phase="requested")))
else:
    sys.exit(2)
"""


class Harness(unittest.TestCase):
    """qualify-sustained.sh spreads the apps out before the quiet tail starts."""

    def setUp(self):
        self.script = (Path(__file__).parent / "qualify-sustained.sh").read_text()

    def function(self, name):
        text = self.script[self.script.index(f"{name}() {{"):]
        return text[:text.index("\n}\n") + 3]

    def run_rebalance(self, replicas, settles=True):
        """Run rebalance_before_quiet against a fake cluster, with power.sh's
        real `settle` and the harness's real `settle_timed_out`. A clock in a
        file stands in for `date +%s`; when the cluster never settles, each
        settle probe moves it on 100 s, so the 600 s deadline passes at once.
        Returns the cluster, the calls the function made, and the record's
        line."""
        power = (Path(__file__).parent / "sustained" / "power.sh").read_text()
        settle = power[power.index("settle() {"):]
        settle = settle[:settle.index("\n}\n") + 3]
        with tempfile.TemporaryDirectory() as scratch:
            scratch = Path(scratch)
            (scratch / "cluster.json").write_text(json.dumps(dict(nodes=NODES, replicas=replicas)))
            (scratch / "fake.py").write_text(FAKE_CLUSTER)
            (scratch / "clock").write_text("1000000\n")
            fake = f'python3 {scratch / "fake.py"} {scratch / "cluster.json"}'
            probe = ("return 0" if settles else
                     'echo $(( $(cat "$evidence/clock") + 100 )) > "$evidence/clock"; return 1')
            program = "\n".join([
                "set -euo pipefail",
                f"evidence={scratch}",
                f"rebalance_tool={Path(__file__).parent / 'soak_rebalance.py'}",
                "rebalance_budget=120 rebalance_move_budget=10 rebalance_settle=600",
                f'rel() {{ {fake} "$@"; }}',
                f"api_get() {{ {fake} diagnostics; }}",
                f"instances_json() {{ {fake} apps --instances; }}",
                "api_node() { echo 1; }",
                'date() { cat "$evidence/clock"; }',
                "open_window() { :; }",
                'close_window() { echo "close_window $*" >> "$evidence/calls"; }',
                f"settle_probe() {{ {probe}; }}",
                "settle_between() { :; }",
                'settle_succeeded() { echo "settle_succeeded $*" >> "$evidence/calls"; }',
                'record_failure() { echo "record_failure $1 $2 disposition=${6:-open}" >> "$evidence/calls"; }',
                'event() { echo "event $*" >> "$evidence/calls"; }',
                'meta() { echo "$2" > "$evidence/meta-$1"; }',
                "say() { :; }",
                "sleep() { :; }",
                settle.replace("settle() {", "real_settle() {", 1),
                'settle() { echo "settle $*" >> "$evidence/calls"; real_settle "$@"; }',
                self.function("settle_timed_out"),
                self.function("rebalance_plan"),
                self.function("rebalance_before_quiet"),
                "rebalance_before_quiet",
                'echo "after the rebalance" >> "$evidence/calls"',
            ])
            result = subprocess.run(["bash", "-c", program], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    text=True, timeout=120)
            self.assertEqual(result.returncode, 0, result.stderr)
            cluster = json.loads((scratch / "cluster.json").read_text())
            calls = (scratch / "calls").read_text()
            self.assertTrue(calls.endswith("after the rebalance\n"), calls)
            return (cluster, calls, (scratch / "meta-quiet_rebalance").read_text().strip())

    def test_the_quiet_tail_entry_moves_a_skewed_cluster_within_the_bound(self):
        replicas = [dict(namespace="default", app=f"daemon-{index}", ordinal=ordinal, node=node)
                    for index in range(2) for ordinal, node in enumerate(NODES)]
        replicas.append(dict(namespace="default", app="data", ordinal=0, node="rb-a-1", volume=True))
        replicas += [dict(namespace="default", app="a-pinned", ordinal=0, node="rb-a-1")]
        replicas += [dict(namespace="default", app=f"app-{index:02d}", ordinal=0, node="rb-a-1") for index in range(11)]
        replicas += [dict(namespace="default", app="other", ordinal=0, node="rb-a-2")]
        cluster, calls, line = self.run_rebalance(replicas)
        per_node = {node: sum(1 for replica in cluster["replicas"] if replica["node"] == node) for node in NODES}
        # 13 movable (the pinned one among them), bound ceil(13 / 3) = 5;
        # node 1 also keeps two daemons and the volume app.
        self.assertLessEqual(per_node["rb-a-1"], 5 + 3)
        self.assertLessEqual(max(per_node["rb-a-2"], per_node["rb-a-3"]), 5 + 2)
        self.assertEqual(next(r for r in cluster["replicas"] if r["app"] == "data")["node"], "rb-a-1")
        self.assertEqual(next(r for r in cluster["replicas"] if r["app"] == "a-pinned")["node"], "rb-a-1")
        self.assertFalse([move for move in cluster["log"] if "daemon" in move])
        self.assertIn("settle quiet-rebalance 600 probation", calls)
        self.assertIn("settle_succeeded quiet-rebalance", calls)
        self.assertNotIn("record_failure", calls)
        self.assertIn("--phase quiet-rebalance:move --target default/a-pinned-0 --verdict fail", calls)
        self.assertIn("--phase quiet-rebalance:move --target default/app-", calls)
        self.assertRegex(line, r"^Before the quiet tail the harness moved \d+ of \d+ planned replicas in \d+ s "
                               r"\(replicas per node 15/3/2 → \d+/\d+/\d+\); 1 failed: default/a-pinned-0: ")

    def test_a_spread_cluster_moves_nothing_and_still_says_so(self):
        replicas = [dict(namespace="default", app=f"app-{index}", ordinal=0, node=NODES[index % 3]) for index in range(6)]
        cluster, calls, line = self.run_rebalance(replicas)
        self.assertNotIn("moves", cluster)
        self.assertEqual(line, "Before the quiet tail the replicas were already spread (2/2/2); the harness moved none.")
        self.assertIn("--phase quiet-rebalance --verdict ok", calls)

    def test_a_cluster_that_doesnt_settle_after_the_moves_is_a_probation_finding_and_the_tail_starts(self):
        # Maintainer decision, 25 December 2026: the settle after the moves
        # is on probation, so it's recorded (an event, a failure of class
        # `probation`, the record's line) and the run isn't failed.
        replicas = [dict(namespace="default", app=f"app-{index}", ordinal=0, node="rb-a-1") for index in range(6)]
        cluster, calls, line = self.run_rebalance(replicas, settles=False)
        self.assertTrue(cluster["moves"])
        self.assertIn("settle quiet-rebalance 600 probation", calls)
        self.assertNotIn("settle_succeeded", calls)
        failures = [call for call in calls.splitlines() if call.startswith("record_failure")]
        self.assertEqual(failures, ["record_failure settle quiet-rebalance did not settle within 600 s "
                                    "disposition=probation"])
        self.assertIn("event --phase quiet-rebalance:settle --verdict probation", calls)
        self.assertIn("didn't settle within 600 s after the moves: recorded on probation, "
                      "and the quiet tail started anyway", line)
        self.assertTrue(line.startswith("Before the quiet tail the harness moved "), line)

    def test_a_spread_cluster_that_doesnt_settle_still_says_so(self):
        replicas = [dict(namespace="default", app=f"app-{index}", ordinal=0, node=NODES[index % 3]) for index in range(6)]
        _, calls, line = self.run_rebalance(replicas, settles=False)
        self.assertIn("disposition=probation", calls)
        self.assertEqual(line, "Before the quiet tail the replicas were already spread (2/2/2); the harness moved "
                               "none; the cluster didn't settle within 600 s after the moves: recorded on "
                               "probation, and the quiet tail started anyway.")

    def test_a_recovery_required_move_is_logged_and_left_for_a_person(self):
        replicas = [dict(namespace="default", app="a-stuck-db", ordinal=0, node="rb-a-1")]
        replicas += [dict(namespace="default", app=f"app-{index}", ordinal=0, node="rb-a-1") for index in range(5)]
        cluster, calls, line = self.run_rebalance(replicas)
        # Asked once, never retried, cancelled or resolved by the harness.
        self.assertEqual([move for move in cluster["log"] if "a-stuck-db" in move],
                         ["move default/a-stuck-db --replica 0 --to rb-a-2"])
        self.assertFalse([move for move in cluster["log"] if "resolve" in move or "cancel" in move])
        self.assertRegex(calls, r"event --phase quiet-rebalance:move --target default/a-stuck-db-0 --verdict fail "
                                r"--duration \d+ --detail m1 rb-a-1 -> rb-a-2 ended recovery-required: "
                                r"left for a person \(relish move resolve m1\)")
        self.assertIn("--phase quiet-rebalance:move --target default/app-", calls)
        self.assertIn("1 left recovery-required for a person to resolve "
                      "(`relish move resolve`): default/a-stuck-db-0 (m1)", line)
        self.assertNotIn("failed", line)
        self.assertNotIn("record_failure", calls)

    def test_the_rebalance_runs_before_the_quiet_tail_starts(self):
        tail = self.script[self.script.index('if [ "$quiet_tail" -gt 0 ]; then\n    # The tail starts'):]
        self.assertLess(tail.index("rebalance_before_quiet"), tail.index("quiet_started=$(date +%s)"))

    def test_the_rebalance_is_bounded_and_settles(self):
        function = self.script[self.script.index("rebalance_before_quiet() {"):]
        function = function[:function.index("\n}\n")]
        self.assertIn("deadline", function)
        self.assertIn('settle quiet-rebalance "$rebalance_settle" probation', function)
        self.assertIn("\nrebalance_settle=600\n", self.script)
        self.assertIn("open_window quiet-rebalance", function)
        self.assertIn("move status", function)
        self.assertIn("meta quiet_rebalance", function)


if __name__ == "__main__":
    unittest.main()
