"""The standby failover lane (#2114, the 0.4.2 plan's "Standby failover"
fault kind): its hooks and its checks, without a cluster.

sustained/features/failover.sh powers soak-standby's home off on odd
cycles and records each failover; soak_features/failover.py judges them
from the app's own write ledger."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import sustained_check as checker
from test_node_loss import BOOT_A, BOOT_B, ledger, summarise

RELEASE = Path(__file__).resolve().parent
HOOKS = RELEASE / "sustained" / "features" / "failover.sh"
NOW = 1_790_000_000

failover = checker.feature_modules()["failover"]

CUT_AT = NOW + 600          # the power went
TAKEN = CUT_AT - 50         # the cut the standby holds was taken 50 s before
DECIDED = CUT_AT + 130      # the leader decided


def move(cut_age=None, max_loss=180, taken=TAKEN, decided=DECIDED, move_id=7, loss_bound=None, automatic=True):
    return {"id": move_id, "mode": "failover", "source": "rb-a-1", "target": "rb-a-3",
            "replica": {"app": {"name": "soak-standby", "namespace": "default"}, "ordinal": 0},
            "requested_at_unix_ms": decided * 1000,
            "failover": {"cut": {"name": "g1-9", "taken_at_unix_ms": taken * 1000},
                         "cut_age_ms": (decided - taken if cut_age is None else cut_age) * 1000,
                         "loss_bound_ms": (CUT_AT - taken + 60 if loss_bound is None else loss_bound) * 1000,
                         "max_loss_ms": max_loss * 1000, "automatic": automatic, "generation": 1}}


def good_ledger(old_last_t=TAKEN, new_first_t=DECIDED + 20):
    """The old home's writes up to the cut (one a second from NOW), then the
    new home's from where the cut ended."""
    last = old_last_t - NOW + 1
    return summarise(ledger((1, last, BOOT_A, "r1", NOW), (last + 1, last + 60, BOOT_B, "r2", new_first_t)))


def slot(**fields):
    record = dict(t=NOW, cycle=1, **{"from": "rb-a-1"}, to="rb-a-3", cut_at=CUT_AT,
                  pre={"seq": TAKEN - NOW - 20, "t": TAKEN - 20}, serving_after=170, rejoined_after=90,
                  boots={"rb-a-1": BOOT_A, "rb-a-3": BOOT_B}, move=move(), ledger=good_ledger(), tombstones={})
    record.update(fields)
    return json.dumps(record) + "\n"


class Slots(unittest.TestCase):
    def setUp(self):
        self.state = {}

    def judge(self, text):
        found = failover.judge_slots(self.state, text)
        return [item["detail"] for item in found if item["severity"] == "fail"]

    def test_a_failover_within_every_bound_passes_once(self):
        self.assertEqual(self.judge(slot()), [])
        self.assertEqual(self.judge(slot()), [])
        self.assertEqual(self.state["slots_ok"], 1)
        self.assertEqual(self.state["serving_max"], 170)
        self.assertEqual(self.state["loss_max"], CUT_AT - TAKEN)

    def test_serving_late_or_never_fails(self):
        self.assertIn("over the 300 s bound", self.judge(slot(serving_after=301))[0])
        self.assertIn("wasn't serving again", self.judge(slot(t=NOW + 1, serving_after=None))[0])

    def test_a_loss_past_max_loss_by_the_ledger_fails(self):
        # The ledger ends 200 s before the power went: 200 s lost, past 180.
        details = self.judge(slot(ledger=good_ledger(old_last_t=CUT_AT - 200), move=move(cut_age=330)))
        self.assertTrue(any("lost 200 s of writes, past the app's 180 s max_loss" in detail for detail in details),
                        details)

    def test_an_automatic_failover_whose_record_allows_more_than_max_loss_fails(self):
        # #3385: the lease's last minute counts, even if the ledger lost less.
        details = self.judge(slot(move=move(loss_bound=181)))
        self.assertEqual(len(details), 1, details)
        self.assertIn("with up to 181 s of writes to lose, past the app's 180 s max_loss", details[0])
        self.assertEqual(self.judge(slot(t=NOW + 1, move=move(loss_bound=180))), [])
        self.assertEqual(self.judge(slot(t=NOW + 2, move=move(loss_bound=400, automatic=False))), [])

    def test_a_loss_larger_than_the_recorded_window_fails(self):
        # The record says the cut was 20 s old at activation; the ledger
        # shows 50 s lost.
        details = self.judge(slot(move=move(cut_age=20)))
        self.assertIn("more than the 20 s its record names", details[0])

    def test_a_cut_that_misses_writes_from_before_it_was_taken_fails(self):
        details = self.judge(slot(ledger=good_ledger(old_last_t=TAKEN - 30)))
        self.assertIn(f"holds writes only up to {TAKEN - 30}", details[0])

    def test_a_write_read_before_the_cut_but_missing_after_fails(self):
        details = self.judge(slot(pre={"seq": TAKEN - NOW + 40, "t": TAKEN - 10}))
        self.assertIn("isn't on the new home", details[0])

    def test_a_write_read_after_the_cut_may_be_lost(self):
        self.assertEqual(self.judge(slot(pre={"seq": TAKEN - NOW + 40, "t": TAKEN + 40})), [])

    def test_a_copy_kept_aside_with_a_write_after_the_decision_is_a_second_writer(self):
        tombstone = summarise(ledger((1, 10, BOOT_A, "r1", DECIDED + 5)))
        details = self.judge(slot(tombstones={"/v/default/soak-standby/data.move-tombstone-m7-e0/ledger": tombstone}))
        self.assertIn("two writers", details[0])
        self.assertEqual(self.judge(slot(t=NOW + 1, tombstones={"x": summarise(ledger((1, 10, BOOT_A, "r1", NOW)))})),
                         [])

    def test_interleaved_writers_in_the_new_homes_ledger_fail(self):
        text = summarise(ledger((1, 600, BOOT_A, "r1", NOW), (601, 610, BOOT_B, "r2", DECIDED + 20),
                                (611, 620, BOOT_A, "r1", DECIDED + 30)))
        details = self.judge(slot(ledger=text))
        self.assertIn("two writers: run r1 wrote again", details[0])

    def test_an_old_home_that_never_rejoins_fails(self):
        self.assertIn("didn't come back as the standby", self.judge(slot(rejoined_after=None))[0])

    def test_no_failover_record_fails(self):
        self.assertIn("no failover record", self.judge(slot(move=None))[0])

    def test_a_skipped_slot_counts_as_skipped(self):
        self.assertEqual(self.judge(json.dumps({"t": NOW, "skip": "no current copy to fail over to"})), [])
        self.assertEqual(self.state["skipped"], 1)


class Moves(unittest.TestCase):
    def test_every_failover_is_counted_once_and_an_automatic_one_past_max_loss_fails(self):
        state = {}
        text = "".join(json.dumps(line) + "\n" for line in (
            move(), move(move_id=8, loss_bound=181), move(move_id=9, loss_bound=400, automatic=False)))
        found = failover.judge_moves(state, text)
        self.assertEqual([item["check"] for item in found], ["max-loss"])
        self.assertIn("move 8", found[0]["detail"])
        self.assertEqual(failover.judge_moves(state, text), [])
        self.assertEqual((state["failovers"], state["automatic"], state["over_window"]), (3, 2, 2))
        self.assertEqual(state["window_problems"], 1)
        self.assertEqual(state["moves_seen"]["7"], DECIDED)

    def test_a_copy_kept_aside_is_judged_against_its_own_failover(self):
        state = {}
        failover.judge_moves(state, json.dumps(move()) + "\n")
        late = summarise(ledger((1, 10, BOOT_A, "r1", DECIDED + 60)))
        text = f"@@ /v/data.move-tombstone-m7-e0/ledger\n{late}@@ /v/data.move-tombstone-m99-e3/ledger\n{late}"
        found = failover.judge_tombstones(state, text)
        self.assertEqual(len(found), 1)
        self.assertIn("m7", found[0]["detail"])
        self.assertEqual(failover.judge_tombstones(state, text), [])

    def test_the_live_ledgers_problems_are_reported_once(self):
        state = {}
        text = summarise(ledger((1, 10, BOOT_A, "r1", NOW), (11, 20, BOOT_B, "r2", NOW + 20),
                                (21, 30, BOOT_A, "r1", NOW + 40)))
        self.assertEqual(len(failover.judge_ledger(state, text)), 1)
        self.assertEqual(failover.judge_ledger(state, text), [])
        self.assertEqual(state["ledger_reads"], 2)


class Gates(unittest.TestCase):
    def test_the_lane_is_on_probation_and_owes_the_odd_cycles_of_a_final_and_one_compressed(self):
        self.assertTrue(failover.PROBATION)
        self.assertEqual(failover.required({"tier": "final"}), {"feature:failover:failover": 4})
        self.assertEqual(failover.required({"schedule": "compressed"}), {"feature:failover:failover": 1})

    def test_rows(self):
        metadata = {"schedule": "compressed"}

        def verdicts(state, metadata=metadata):
            return [row["verdict"] for row in failover.gates(state, metadata, 0)]

        self.assertEqual(verdicts({"slots_ok": 1}), ["PASS", "PASS", "PASS"])
        self.assertEqual(verdicts({"slots_ok": 1, "writer_problems": 1}), ["PASS", "FAIL", "PASS"])
        self.assertEqual(verdicts({"slots_ok": 1, "window_problems": 1}), ["PASS", "PASS", "FAIL"])
        self.assertEqual(verdicts({"slots_ok": 3}, {"tier": "final"}), ["FAIL", "PASS", "PASS"])


# A stand-in cluster for feature_failover_cycle: soak-standby on node 1 with
# a current copy on node 3. power_off/power_on keep `down`; once node 1 is
# off, soak-standby is on node 3 after FAIL_AFTER reads; the standby is
# node 1 again once it's back.
STUBS = r"""
vm=(x rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 0)
sleep() { :; }
say() { :; }
event() { echo "event $*"; }
feature_done() { echo "done $*"; }
open_window() { echo "open $*"; }
settle() { echo "settle $*"; }
node_index() { case $1 in rb-a-1) echo 1 ;; rb-a-2) echo 2 ;; rb-a-3) echo 3 ;; *) return 1 ;; esac; }
node_loss_boot() { echo "boot-$1-${down[$1]}"; }
power_off() { down[$1]=1; echo "power off $1"; }
power_on() { down[$1]=0; touch "$evidence/back"; echo "power on $1"; }
node_loss_node_of() {
    if [ "${down[1]}" = 0 ] && [ ! -f "$evidence/back" ]; then echo 1; return 0; fi
    echo x >> "$evidence/reads"
    [ "$(wc -l < "$evidence/reads")" -gt "${FAIL_AFTER:-2}" ] && echo 3 || return 1
}
node_loss_standby_json() {
    if [ -f "$evidence/back" ]; then echo '{"node": "rb-a-1", "state": "current", "copy_age_secs": 5}';
    else echo '{"node": "rb-a-3", "state": "'"${STATE:-current}"'", "copy_age_secs": 30}'; fi
}
node_loss_ledger_tail() { echo "40 1790000040"; }
node_loss_ledger_summary() { echo "RUN r1 a 1 50 1790000000 1790000049 50"; echo "LINES 50 TORN 0 GAPS 0 DUPS 0"; }
node_loss_tombstones() { echo "@@ /v/data.move-tombstone-m7-e0/ledger"; echo "LINES 0 TORN 0 GAPS 0 DUPS 0"; }
failover_move_after() { echo '{"id": 7, "mode": "failover"}'; }
"""


class Cycle(unittest.TestCase):
    def cycle(self, index=1, stubs="", **env):
        with tempfile.TemporaryDirectory() as evidence:
            result = subprocess.run(
                ["bash", "-c", f'repository="{RELEASE.parent.parent}"; . "{HOOKS}"; {STUBS} {stubs} '
                               f'feature_failover_cycle {index}'],
                capture_output=True, text=True, timeout=60,
                env={"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "evidence": evidence, **env})
            self.assertEqual(result.returncode, 0, result.stderr)
            path = Path(evidence) / "failover" / "slots.jsonl"
            records = [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []
        return result.stdout, records

    def test_a_failover_is_recorded_whole(self):
        stdout, [record] = self.cycle()
        self.assertIn("power off 1", stdout)
        self.assertIn("open failover-power-off 1 1", stdout)
        self.assertIn("power on 1", stdout)
        self.assertIn("settle fault:failover-power-off 480 probation", stdout)
        self.assertIn("done failover failover cycle 1: rb-a-1 -> rb-a-3", stdout)
        self.assertEqual((record["from"], record["to"]), ("rb-a-1", "rb-a-3"))
        self.assertEqual(record["pre"], {"seq": 40, "t": 1790000040})
        self.assertIsInstance(record["serving_after"], int)
        self.assertIsInstance(record["rejoined_after"], int)
        self.assertEqual(record["move"]["id"], 7)
        self.assertIn("RUN r1", record["ledger"])
        self.assertEqual(list(record["tombstones"]), ["/v/data.move-tombstone-m7-e0/ledger"])
        self.assertEqual(record["boots"]["rb-a-1"], "boot-1-0")
        self.assertIn("rb-a-1+", record["boots"])

    def test_no_failover_within_the_wait_is_recorded_and_the_node_comes_back(self):
        stdout, [record] = self.cycle(stubs="failover_serve_wait=0;")
        self.assertIsNone(record["serving_after"])
        self.assertIn("power on 1", stdout)
        self.assertIn("feature:failover:failover --verdict fail", stdout)

    def test_no_current_copy_skips_without_a_power_off(self):
        stdout, [record] = self.cycle(STATE="seeding")
        self.assertEqual(record["skip"], "no current copy to fail over to")
        self.assertNotIn("power off", stdout)

    def test_even_cycles_do_nothing(self):
        self.assertEqual(self.cycle(index=2), ("", []))

    def test_the_compressed_schedule_loses_a_node_on_cycles_1_and_5_only(self):
        self.assertEqual(self.cycle(index=3, stubs="schedule=compressed;"), ("", []))
        stdout, [record] = self.cycle(index=5, stubs="schedule=compressed;")
        self.assertIn("power off 1", stdout)

    def test_the_hooks_are_valid_bash(self):
        result = subprocess.run(["bash", "-n", str(HOOKS)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
