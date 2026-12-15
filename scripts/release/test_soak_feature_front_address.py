"""The failover ingress address's soak lane and staged install step (#2109):
its hooks, its checks and the helpers both call, without a cluster.

sustained/features/front_address.sh declares the address and moves it once
a cycle; soak_features/front_address.py checks what it collects and is the
helper; staged/40-front-address.sh is the staged install's step. Only a run
on real VMs shows the address moving between guests: a throwaway pair of
Lima VMs on user-v2 did, on 15 December 2026 (the soak lane's premise)."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import sustained_check as checker
from test_soak_feature_layer import bash, define, shell_functions

RELEASE = Path(__file__).resolve().parent
HOOKS = RELEASE / "sustained" / "features" / "front_address.sh"
HELPER = RELEASE / "soak_features" / "front_address.py"
STAGED_STEP = RELEASE / "staged" / "40-front-address.sh"
NOW = 1_790_000_000

front = checker.feature_modules()["front_address"]


def helper(*arguments):
    return subprocess.run([sys.executable, str(HELPER), *arguments], capture_output=True, text=True)


def move_line(at=NOW - 600, kind="move", old="rb-a-1", new="rb-a-2", answered=150, gap=2600, holders=1,
              verdict="ok", detail="answered again after the move"):
    return (f"{at} move kind={kind} from={old} to={new} prober=rb-a-3 requests=160 answered={answered} "
            f"gap_ms={gap} holders={holders} {verdict} {detail}\n")


def listing(holder="rb-a-2", intruders=(), name="soak-front"):
    return {"addresses": [{"name": name, "network": "192.168.104.200/24", "holder": holder,
                           "unheld": None if holder else "no eligible node", "intruders": list(intruders)}],
            "from_leader": True}


class Helpers(unittest.TestCase):
    """`pick`, `probe`, `holder` and `declared`, which the lane and the
    staged step both run."""

    def test_the_address_is_two_hundred_hosts_into_the_first_nodes_segment(self):
        self.assertEqual(front.pick(["192.168.104.1/24", "192.168.104.3/24"]), "192.168.104.200/24")

    def test_a_node_that_has_that_address_pushes_it_up_one(self):
        self.assertEqual(front.pick(["10.0.0.200/24", "10.0.0.3/24"]), "10.0.0.201/24")

    def test_a_node_whose_guest_did_not_answer_is_skipped(self):
        self.assertEqual(front.pick(["", "192.168.104.3/24"]), "192.168.104.200/24")

    def test_no_node_or_no_room_is_an_error(self):
        with self.assertRaises(ValueError):
            front.pick([])
        with self.assertRaises(ValueError):
            front.pick(["", " "])
        with self.assertRaises(ValueError):
            front.pick(["10.0.0.5/26"])
        result = helper("pick", "10.0.0.5/26")
        self.assertEqual(result.returncode, 1)
        self.assertIn("no room", result.stderr)

    def test_every_answer_on_time_has_a_small_gap(self):
        text = "".join(f"{1000 + 250 * index} 404\n" for index in range(20))
        self.assertEqual(front.probe(text), (20, 20, 250))

    def test_the_longest_silence_is_the_gap(self):
        text = "1000 200\n1250 000\n1500 000\n4250 000\n4500 200\n4750 200\n"
        self.assertEqual(front.probe(text), (6, 3, 3500))

    def test_silence_at_either_end_counts(self):
        self.assertEqual(front.probe("1000 000\n9000 200\n9250 200\n"), (3, 2, 8000))
        self.assertEqual(front.probe("1000 200\n1250 200\n9000 000\n"), (3, 2, 7750))

    def test_nothing_answered_has_no_gap_and_noise_is_skipped(self):
        self.assertEqual(front.probe("1000 000\nssh: warning\n1250 000\n"), (2, 0, None))
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "probe.txt"
            path.write_text("1000 000\n")
            self.assertEqual(helper("probe", str(path)).stdout.split(), ["1", "0", "-"])

    def test_holder_and_declared_read_a_listing_by_name(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "addresses.json"
            path.write_text(json.dumps(listing(name="staged-front")))
            self.assertEqual(helper("holder", "--name", "staged-front", str(path)).stdout.strip(), "rb-a-2")
            self.assertEqual(helper("holder", str(path)).stdout.strip(), "")
            self.assertEqual(helper("declared", "--name", "staged-front", str(path)).returncode, 0)
            self.assertEqual(helper("declared", str(path)).returncode, 1)
            path.write_text("not json")
            self.assertEqual(helper("declared", "--name", "staged-front", str(path)).returncode, 1)


# A stand-in cluster for feature_front_address_cycle: three nodes, the
# holder in $evidence/holder (a node index), `relish addresses move` and a
# kill handing it to the next node unless STAY is set, `ip addr show to`
# answering for the holder (and for node 3 too with TWO_HOLDERS), and a
# guest prober whose answers ANSWERS picks (`all` or `none`).
STUBS = r"""
vm=(x rb-a-1 rb-a-2 rb-a-3); address=(x 192.168.104.1 192.168.104.3 192.168.104.4); down=(0 0 0 0); avoid=0
feature_checks_dir=__CHECKS__
sleep() { :; }
event() { echo "event $*"; }
feature_done() { echo "done $*"; }
meta() { :; }
open_window() { echo "window $*"; }
settle() { echo "settle $*"; }
main_pid() { echo 42; }
node_index() { local i; for i in 1 2 3; do [ "${vm[i]}" != "$1" ] || { echo "$i"; return 0; }; done; return 1; }
holder() { cat "$evidence/holder"; }
hand_on() { [ -n "${STAY:-}" ] || echo $(( $(holder) % 3 + 1 )) > "$evidence/holder"; }
kill_bun() { echo "kill $1"; hand_on; }
rel() { echo "rel $*" >> "$evidence/calls"; case $* in "addresses move soak-front") hand_on ;; esac; }
api_get() {
    printf '{"addresses": [{"name": "soak-front", "holder": "%s"}], "from_leader": true}' "${vm[$(holder)]}"
}
gsh() {
    local node=$1; shift
    case $* in
        *"ip -o addr show to"*)
            if [ "$node" = "$(holder)" ] || { [ -n "${TWO_HOLDERS:-}" ] && [ "$node" = 3 ]; }; then
                echo "2: lima0 inet 192.168.104.200/24"
            fi ;;
        *"while ["*)
            echo "prober $node" >> "$evidence/calls"
            local code=200 index
            [ "${ANSWERS:-all}" = all ] || code=000
            for index in $(seq 0 39); do echo "$(( 1000 + 250 * index )) $code"; done ;;
    esac
}
"""


class Cycle(unittest.TestCase):
    """feature_front_address_cycle against the stand-in."""

    def cycle(self, index, **env):
        with tempfile.TemporaryDirectory() as evidence:
            root = Path(evidence)
            (root / "front_address").mkdir()
            (root / "front_address" / "network").write_text("192.168.104.200/24\n")
            (root / "holder").write_text("1\n")
            stubs = STUBS.replace("__CHECKS__", str(HELPER.parent))
            result = subprocess.run(
                ["bash", "-c", f'. "{HOOKS}"; {stubs} feature_front_address_cycle {index}'],
                capture_output=True, text=True, timeout=60,
                env={"PATH": os.environ["PATH"], "evidence": evidence, **env})
            self.assertEqual(result.returncode, 0, result.stderr)
            moves = (root / "front_address" / "moves.txt").read_text()
            calls = (root / "calls").read_text() if (root / "calls").exists() else ""
        return result.stdout, moves, calls

    def failing(self, moves):
        return [item["check"] for item in front.judge_moves({}, moves) if item["severity"] == "fail"]

    def test_an_even_cycle_moves_it_by_hand_and_a_prober_elsewhere_sees_it_answer(self):
        stdout, moves, calls = self.cycle(0)
        self.assertIn("rel addresses move soak-front", calls)
        self.assertIn("prober 2", calls, "the prober is a node that doesn't hold the address")
        self.assertIn("done front_address move", stdout)
        self.assertRegex(moves, r"kind=move from=rb-a-1 to=rb-a-2 prober=rb-a-2 requests=40 answered=40 "
                                r"gap_ms=250 holders=1 ok ")
        self.assertEqual(self.failing(moves), [])

    def test_an_odd_cycle_kills_the_holders_bun_inside_a_window_and_settles(self):
        stdout, moves, calls = self.cycle(1)
        self.assertNotIn("addresses move", calls)
        self.assertIn("window front-address-kill", stdout)
        self.assertIn("kill 1", stdout)
        self.assertIn("settle feature:front_address:kill 300", stdout)
        self.assertIn("done front_address kill", stdout)
        self.assertRegex(moves, r"kind=kill from=rb-a-1 to=rb-a-2 .* holders=1 ok ")

    def test_a_move_that_leaves_it_where_it_was_fails(self):
        stdout, moves, _ = self.cycle(0, STAY="1")
        self.assertIn("feature:front_address:move --verdict fail", stdout)
        self.assertIn("fail the address stayed on rb-a-1", moves)
        self.assertEqual(self.failing(moves), ["front-address-move"])

    def test_a_kill_after_which_the_same_node_holds_it_again_is_fine(self):
        stdout, moves, _ = self.cycle(1, STAY="1")
        self.assertIn("done front_address kill", stdout)
        self.assertIn("to=rb-a-1", moves)

    def test_an_address_nobody_answers_fails(self):
        _, moves, _ = self.cycle(0, ANSWERS="none")
        self.assertIn("answered=0 gap_ms=- holders=1 fail nothing answered the prober", moves)

    def test_two_nodes_with_the_address_fail(self):
        _, moves, _ = self.cycle(0, TWO_HOLDERS="1")
        self.assertIn("holders=2 fail 2 nodes have the address on an interface", moves)

    def test_the_plan_alternates_move_and_kill(self):
        result = bash(f'. "{HOOKS}"; for i in 0 1 2 3; do feature_front_address_plan $i; done')
        self.assertEqual(result.stdout.split(), ["feature:front_address:move", "feature:front_address:kill"] * 2)

    def test_the_hooks_and_the_staged_step_are_valid_bash(self):
        for path in (HOOKS, STAGED_STEP):
            result = subprocess.run(["bash", "-n", str(path)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)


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
        return [item["check"] for item in front.findings(self.state, directory, NOW, fault_window)
                if item["severity"] == "fail"]

    def test_a_move_counts_once_with_its_gap(self):
        moves = move_line() + move_line(at=NOW - 300, kind="kill", gap=9100)
        self.assertEqual(self.check({"front-address-moves.txt": moves}), [])
        self.check({"front-address-moves.txt": moves})
        self.assertEqual((self.state["move_ok"], self.state["kill_ok"]), (1, 1))
        self.assertEqual((self.state["move_gap_max"], self.state["kill_gap_max"]), (2600, 9100))

    def test_a_gap_over_budget_fails_even_if_the_line_says_ok(self):
        self.assertEqual(self.check({"front-address-moves.txt": move_line(gap=10_500)}), ["front-address-move"])
        self.assertEqual(self.check({"front-address-moves.txt": move_line(at=NOW - 1, kind="kill", gap=15_500)}),
                         ["front-address-move"])
        self.assertEqual(self.state["kill_failed"], 1)

    def test_no_holder_outside_a_fault_window_fails_and_inside_one_does_not(self):
        self.assertEqual(self.check({"front-address.json": listing(holder=None)}), ["front-address-holder"])
        self.assertEqual(self.check({"front-address.json": listing(holder=None)}, fault_window=True), [])
        self.assertEqual(self.check({"front-address.json": listing()}), [])
        self.assertEqual(self.state["listing_reads"], 3)

    def test_another_device_answering_fails(self):
        intruder = {"seen_by": "rb-a-3", "mac": "52:55:55:00:00:01", "at_unix_ms": 1}
        self.assertEqual(self.check({"front-address.json": listing(intruders=[intruder])}),
                         ["front-address-holder"])

    def test_two_nodes_with_the_address_fail_even_in_a_fault_window(self):
        two = "rb-a-1 yes\nrb-a-2 yes\nrb-a-3 no\n"
        self.assertEqual(self.check({"front-address-holders.txt": two}, fault_window=True),
                         ["front-address-holder"])
        self.assertEqual(self.check({"front-address-holders.txt": "rb-a-1 no\nrb-a-2 yes\n"}), [])
        self.assertEqual((self.state["interface_reads"], self.state["double_holders"]), (2, 1))


class Gates(unittest.TestCase):
    def test_a_clean_run_passes_both_rows(self):
        state = dict(move_ok=2, kill_ok=2, move_gap_max=2600, kill_gap_max=9100, listing_reads=9,
                     interface_reads=9)
        rows = front.gates(state, {"tier": "final"}, 0)
        self.assertEqual([row["verdict"] for row in rows], ["PASS", "PASS"])
        self.assertEqual({row["feature"] for row in rows}, {"Failover ingress address"})

    def test_a_failed_move_too_few_or_two_holders_fail(self):
        clean = dict(move_ok=2, kill_ok=2, listing_reads=9)
        self.assertEqual(front.gates(dict(clean, kill_failed=1), {"tier": "final"}, 0)[0]["verdict"], "FAIL")
        self.assertEqual(front.gates(dict(clean, kill_ok=1), {"tier": "final"}, 0)[0]["verdict"], "FAIL")
        self.assertEqual(front.gates(dict(clean, double_holders=1), {"tier": "final"}, 0)[1]["verdict"], "FAIL")

    def test_the_run_owes_half_the_moves_of_each_kind_it_tries(self):
        self.assertEqual(front.required({"tier": "final"}),
                         {"feature:front_address:move": 2, "feature:front_address:kill": 2})
        self.assertEqual(front.required({"schedule": "compressed"}),
                         {"feature:front_address:move": 1, "feature:front_address:kill": 1})

    def test_the_lane_is_on_probation(self):
        self.assertTrue(front.PROBATION)


class StagedStep(unittest.TestCase):
    """staged/40-front-address.sh against a fake relish and limactl: the
    address goes in beside the nodes' own, comes up, moves and goes."""

    bodies = shell_functions("qualify-staged-install.sh")

    def run_step(self, move_moves=True, state=True, guests_answer=True):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            home = root / "home"
            home.mkdir()
            if state:
                (home / "clusters" / "laptop").mkdir(parents=True)
                (home / "clusters" / "laptop" / "state.json").write_text(json.dumps(
                    {"nodes": [{"name": "rb-a-1", "address": "192.168.104.1"},
                               {"name": "rb-a-2", "address": "192.168.104.3"}]}))
            (home / "tools" / "lima" / "bin").mkdir(parents=True)
            limactl = home / "tools" / "lima" / "bin" / "limactl"
            limactl.write_text(f"""#!/bin/sh
echo "limactl $*" >> {root}/calls
{'' if guests_answer else 'exit 255'}
case "$*" in
    *"shell --workdir / rb-a-1 "*"ip -o -4 addr show"*) echo "2: lima0    inet 192.168.104.1/24 brd x" ;;
    *"shell --workdir / rb-a-2 "*"ip -o -4 addr show"*) echo "2: lima0    inet 192.168.104.3/24 brd x" ;;
    *curl*) exit 0 ;;
esac
""")
            limactl.chmod(0o755)
            relish = root / "relish"
            relish.write_text(f"""#!/bin/sh
echo "relish $*" >> {root}/calls
state={root}/holder
case "$*" in
    "apply -f "*) echo rb-a-1 > "$state" ;;
    "addresses move staged-front") {'echo rb-a-2 > "$state"' if move_moves else ':'} ;;
    "addresses remove staged-front") echo gone > "$state" ;;
    "-o json addresses")
        holder=$(cat "$state")
        if [ "$holder" = gone ]; then echo '{{"addresses": []}}'
        else printf '{{"addresses": [{{"name": "staged-front", "holder": "%s"}}]}}' "$holder"; fi ;;
esac
""")
            relish.chmod(0o755)
            steps = root / "staged"
            steps.mkdir()
            shutil.copy(STAGED_STEP, steps)
            script = f"""set -euo pipefail
evidence={root}; home={home}; relish={relish}; staged_steps_dir={steps}; repository={RELEASE.parent.parent}
tour_rows=; feature_rows=; stage=; agent=false; result=PASS; record={root}/record.md
base_url=https://example.invalid; bootstrap=install.sh; install_seconds=1; teardown=kept; setup_args=()
fail() {{ printf 'qualify: %s\\n' "$*" >&2; exit 1; }}
# A clock that only sleep moves, so the step's waits run out at once.
echo 1000 > {root}/clock
sleep() {{ echo $(( $(cat {root}/clock) + ${{1%.*}} )) > {root}/clock; }}
date() {{ cat {root}/clock; }}
{define(self.bodies, "step", "feature_check", "staged_step_files", "run_staged_steps", "host_details",
        "write_record")}
run_staged_steps
write_record
"""
            result = bash(script, timeout=120)
            self.assertEqual(result.returncode, 0, result.stderr)
            calls = (root / "calls").read_text() if (root / "calls").exists() else ""
            toml_path = root / "front-address.toml"
            toml = toml_path.read_text() if toml_path.exists() else None
            return (root / "record.md").read_text(), calls, toml

    def test_it_comes_up_moves_and_is_removed(self):
        record, calls, toml = self.run_step()
        self.assertIn('network = "192.168.104.200/24"', toml)
        row = "| Failover ingress address |"
        self.assertIn(f"{row} a declared address comes up and answers | PASS |", record)
        self.assertIn(f"{row} `relish addresses move` hands it to another node, which answers | PASS |", record)
        self.assertIn(f"{row} `relish addresses remove` takes it away | PASS |", record)
        # Each request comes from the VM that doesn't hold the address.
        curls = [line for line in calls.splitlines() if "curl" in line]
        self.assertTrue(curls[0].startswith("limactl shell --workdir / rb-a-2 "), curls)
        self.assertTrue(curls[-1].startswith("limactl shell --workdir / rb-a-1 "), curls)

    def test_an_address_that_does_not_move_is_recorded_on_probation_and_still_removed(self):
        record, calls, _ = self.run_step(move_moves=False)
        self.assertIn("hands it to another node, which answers | FAIL (probation) |", record)
        self.assertIn("relish addresses remove staged-front", calls)

    def test_no_cluster_state_or_no_guest_is_recorded_on_probation_and_the_tour_goes_on(self):
        for options in (dict(state=False), dict(guests_answer=False)):
            with self.subTest(**options):
                record, calls, toml = self.run_step(**options)
                self.assertIn("| Failover ingress address | a declared address comes up and answers "
                              "| FAIL (probation) |", record)
                self.assertIsNone(toml)
                self.assertNotIn("relish apply", calls)


if __name__ == "__main__":
    unittest.main()
