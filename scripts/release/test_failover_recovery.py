"""The failover-recovery profile (#2114, the 0.4.2 plan's gate row
"`failover-recovery` profile"): its scenarios and its checks, without a
cluster.

qualify-failover-recovery.sh breaks a three-node quickstart cluster in one
way per scenario while a standby-protected app writes its ledger, and
writes one JSON line per scenario; failover_recovery.py judges each line
from the ledger, the failover record and what the cluster said."""
import json
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

import failover_recovery as profile
from test_node_loss import BOOT_A, BOOT_B, ledger, summarise

RELEASE = Path(__file__).resolve().parent
REPOSITORY = RELEASE.parent.parent
SCRIPT = RELEASE / "qualify-failover-recovery.sh"
NOW = 1_790_000_000
BOOT_A_AGAIN = "c" * 36

CUT_AT = NOW + 600          # the fault began
TAKEN = CUT_AT - 50         # the cut the standby holds was taken 50 s before
DECIDED = CUT_AT + 130      # the leader decided


def move(decided=DECIDED, taken=TAKEN, move_id=7, phase="completed", dead_for=124):
    return {"id": move_id, "mode": "failover", "source": "n1", "target": "n3", "phase": phase,
            "replica": {"app": {"name": profile.APP, "namespace": "default"}, "ordinal": 0},
            "requested_at_unix_ms": decided * 1000,
            "failover": {"cut": {"name": "g1-9", "taken_at_unix_ms": taken * 1000},
                         "cut_age_ms": (decided - taken) * 1000, "max_loss_ms": 180_000, "automatic": True,
                         "loss_bound_ms": (CUT_AT - taken + 60) * 1000,
                         "generation": 1, "home_dead_for_ms": dead_for * 1000}}


def new_home_ledger(old_last_t=TAKEN, new_first_t=DECIDED + 20, new_boot=BOOT_B):
    """The old home's writes up to the cut (one a second from NOW), then the
    new home's from where the cut ended."""
    last = old_last_t - NOW + 1
    return summarise(ledger((1, last, BOOT_A, "r1", NOW), (last + 1, last + 60, new_boot, "r2", new_first_t)))


def old_copy(last_t=CUT_AT, boot=BOOT_A):
    """The copy the old home kept aside: its writes up to LAST_T."""
    return summarise(ledger((1, last_t - NOW + 1, boot, "r1", NOW)))


TOMBSTONE = f"/v/default/{profile.APP}/data.move-tombstone-m7-e0/ledger"


def record(scenario="power-off", **fields):
    entry = dict(scenario=scenario, t=NOW, home="n1", standby="n3", bystander="n2", leader="n2", cut_at=CUT_AT,
                 pre={"seq": TAKEN - NOW - 20, "t": TAKEN - 20}, serving_after=170, rejoined_after=90,
                 serving_end=["n3"], boots={"n1": BOOT_A, "n3": BOOT_B, "n1+": BOOT_A_AGAIN},
                 move=move(), failovers=1, ledger_before=old_copy(last_t=CUT_AT - 5), ledger=new_home_ledger(),
                 copies={TOMBSTONE: old_copy()},
                 fault={"kind": "power-off", "node": "n1", "at": CUT_AT})
    entry.update(fields)
    return entry


class Catalogue(unittest.TestCase):
    def test_the_profile_covers_what_the_plan_and_the_spike_ask_for(self):
        names = [scenario["name"] for scenario in profile.SCENARIOS]
        # The plan's gate row: Bun crashes at each phase, a leader change,
        # the zombie home, the home returning mid-failover; spike F1's m3: a
        # grant landing late.
        for name in ("power-off", "standby-crash-waiting", "standby-crash-activating", "leader-crash-waiting",
                     "leader-crash-committing", "new-home-crash-serving", "old-home-crash-rejoining",
                     "home-returns-waiting", "home-returns-committing", "zombie-partitioned",
                     "zombie-hung-bun", "late-grant",
                     # Review of #3385: the home leading, and a leader lost
                     # while it waits, at the shortest window.
                     "home-leads", "leader-lost-waiting"):
            self.assertIn(name, names)
        self.assertEqual(len(names), len(set(names)))
        for scenario in profile.SCENARIOS:
            self.assertTrue(scenario["proves"].strip(), scenario["name"])
            self.assertIn(scenario["fault"], profile.FAULTS, scenario["name"])

    def test_the_lease_constants_are_the_products(self):
        source = (REPOSITORY / "src" / "moves" / "writer_lease.rs").read_text()

        def seconds(name):
            found = re.search(rf"pub const {name}: Duration = Duration::from_secs\((\d+)\);", source)
            self.assertIsNotNone(found, name)
            return int(found.group(1))

        self.assertEqual(profile.LEASE, seconds("LEASE"))
        self.assertEqual(profile.FAILOVER_AFTER, seconds("FAILOVER_AFTER"))
        self.assertEqual(profile.SILENCE, seconds("LEASE") + seconds("MARGIN"))

    def test_the_script_runs_every_scenario_the_checker_knows_and_no_other(self):
        text = SCRIPT.read_text()
        found = re.findall(r"^scenario_([a-z_]+)\(\)", text, flags=re.MULTILINE)
        self.assertEqual(sorted(name.replace("_", "-") for name in found),
                         sorted(scenario["name"] for scenario in profile.SCENARIOS))

    def test_the_script_is_valid_bash_and_explains_itself(self):
        subprocess.run(["bash", "-n", str(SCRIPT)], check=True)

    def test_each_scenario_keeps_the_failover_and_council_lines_of_every_node_that_is_up(self):
        source = SCRIPT.read_text()
        start = source.index("save_failover_log() {")
        function = source[start:source.index("\n}\n", start) + 3]
        with tempfile.TemporaryDirectory() as evidence:
            stubs = r"""
evidence=$1 s_run=home-leads-2 s_t=1000
vm=(none node-1 node-2 node-3) down=(0 0 1 0)
council_of() { echo '{"role": "leader", "term": 7}' >"$evidence/.council-$1.json"; }
journalctl() {
    [[ $* == *"--since @995"* ]] || echo "bun[1]: failover: no start time"
    printf 'bun[1]: %s\n' "failover: counting how long node-2 has been dead, from now" \
        "council: joined a council at recovery epoch 1" "recovery: skipping backup x" \
        "raft: appending 1 log entry took 1000 ms" "scheduler: default/a waits for node-2" \
        "mustard: dropping an old datagram" "pickle: registry cleanup resumed" "bun: a failover: no"
}
gsh() { [[ $1 != 3 ]] || return 1; eval "$2"; }
"""
            subprocess.run(["bash", "-euo", "pipefail", "-c", stubs + function + "save_failover_log", "bash", evidence],
                           check=True)
            log = Path(evidence, "home-leads-2-failover.log").read_text()
        council = 'council now: {"role": "leader", "term": 7}'
        self.assertEqual(log.splitlines(), [
            "node-1: bun[1]: failover: counting how long node-2 has been dead, from now",
            "node-1: bun[1]: council: joined a council at recovery epoch 1",
            "node-1: bun[1]: recovery: skipping backup x",
            "node-1: bun[1]: raft: appending 1 log entry took 1000 ms",
            "node-1: bun[1]: scheduler: default/a waits for node-2",
            "node-1: bun[1]: mustard: dropping an old datagram",
            f"node-1: {council}",
            "node-2: off, its log wasn't read",
            "node-3: its log couldn't be read",
            f"node-3: {council}"])
        result = subprocess.run(["bash", str(SCRIPT), "--help"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("failover-recovery", result.stdout)

    def test_the_script_refuses_an_unknown_scenario_before_it_builds_anything(self):
        with tempfile.TemporaryDirectory() as directory:
            result = subprocess.run(["bash", str(SCRIPT), "--record", f"{directory}/r.md", "--only", "nonsense"],
                                    capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown scenario nonsense", result.stderr)


class Failovers(unittest.TestCase):
    def test_a_failover_within_every_bound_passes(self):
        self.assertEqual(profile.problems(record()), [])

    def test_two_serving_copies_at_the_end_fail(self):
        problems = profile.problems(record(serving_end=["n1", "n3"]))
        self.assertTrue(any("served from 2 nodes" in problem for problem in problems), problems)

    def test_no_serving_copy_at_the_end_fails(self):
        problems = profile.problems(record(serving_end=[]))
        self.assertTrue(any("served from 0 nodes" in problem for problem in problems), problems)

    def test_a_second_failover_of_the_same_loss_fails(self):
        problems = profile.problems(record(failovers=2))
        self.assertTrue(any("2 failovers" in problem for problem in problems), problems)

    def test_interleaved_writers_fail(self):
        text = summarise(ledger((1, 550, BOOT_A, "r1", NOW), (551, 560, BOOT_B, "r2", DECIDED + 20),
                                (561, 570, BOOT_A, "r1", DECIDED + 30)))
        problems = profile.problems(record(ledger=text))
        self.assertTrue(any("two writers" in problem for problem in problems), problems)

    def test_a_loss_past_max_loss_fails(self):
        problems = profile.problems(record(ledger=new_home_ledger(old_last_t=CUT_AT - 200),
                                           move=move(taken=CUT_AT - 200)))
        self.assertTrue(any("past the app's 180 s max_loss" in problem for problem in problems), problems)

    def test_a_record_that_allows_more_than_max_loss_fails(self):
        entry = record()
        entry["move"]["failover"]["loss_bound_ms"] = 181_000
        problems = profile.problems(entry)
        self.assertTrue(any("with up to 181 s of writes to lose" in problem for problem in problems), problems)

    def test_each_scenario_has_a_window_the_product_takes(self):
        # The shortest window, except where the fault makes a new leader
        # while the old one waits.
        manifest = (RELEASE / "sustained/node-loss.sh").read_text()
        self.assertIn(f'max_loss = "{profile.MAX_LOSS}"', manifest)
        spec = (REPOSITORY / "src/standby/spec.rs").read_text()
        self.assertIn("assert_eq!(MIN_MAX_LOSS, Duration::from_secs(180));", spec)
        wide = {scenario["name"] for scenario in profile.SCENARIOS if scenario.get("max_loss")}
        self.assertEqual(wide, {"standby-crash-waiting", "leader-crash-waiting"})
        for name, window in (("power-off", "3m"), ("home-leads", "3m"), ("leader-lost-waiting", "3m"),
                             ("leader-crash-waiting", "10m")):
            said = subprocess.run(["python3", str(RELEASE / "failover_recovery.py"), "window", name],
                                  capture_output=True, text=True, check=True)
            self.assertEqual(said.stdout.strip(), window)

    def test_a_copy_kept_aside_with_a_write_after_the_decision_fails(self):
        problems = profile.problems(record(copies={TOMBSTONE: old_copy(last_t=DECIDED + 10)}))
        self.assertTrue(any("two writers" in problem for problem in problems), problems)

    def test_an_old_home_that_never_rejoins_fails(self):
        problems = profile.problems(record(rejoined_after=None))
        self.assertTrue(any("didn't come back as the standby" in problem for problem in problems), problems)

    def test_the_problems_name_the_profiles_app(self):
        problems = profile.problems(record(serving_after=None))
        self.assertTrue(any(profile.APP in problem for problem in problems), problems)
        self.assertFalse(any("soak-standby" in problem for problem in problems), problems)


class Phases(unittest.TestCase):
    def test_a_crash_that_landed_in_its_phase_passes(self):
        entry = record("standby-crash-activating",
                       fault={"kind": "bun-kill", "node": "n3", "at": DECIDED + 1,
                              "phase": "activation-authorised"})
        self.assertEqual(profile.problems(entry), [])

    def test_a_crash_that_missed_its_phase_says_so(self):
        entry = record("standby-crash-activating",
                       fault={"kind": "bun-kill", "node": "n3", "at": DECIDED + 40, "phase": "completed"})
        problems = profile.problems(entry)
        self.assertTrue(any("missed its phase" in problem and "completed" in problem for problem in problems),
                        problems)

    def test_a_crash_while_the_leader_waits_must_land_before_the_decision(self):
        entry = record("standby-crash-waiting", fault={"kind": "bun-kill", "node": "n3", "at": DECIDED + 3})
        problems = profile.problems(entry)
        self.assertTrue(any("missed its phase" in problem for problem in problems), problems)
        entry = record("standby-crash-waiting", fault={"kind": "bun-kill", "node": "n3", "at": CUT_AT + 60})
        self.assertEqual(profile.problems(entry), [])

    def test_a_new_leader_counts_the_whole_wait_from_its_own_takeover(self):
        kill = CUT_AT + 100
        # The decision came 120 s after the kill, with the new leader's own
        # count: the wait started again.
        ok = record("leader-crash-waiting", leader="n2", serving_after=260,
                    fault={"kind": "bun-kill", "node": "n2", "at": kill},
                    move=move(decided=kill + 124, dead_for=122), ledger=new_home_ledger(new_first_t=kill + 140))
        self.assertEqual(profile.problems(ok), [])
        # One that trusted the old leader's count decided too soon.
        early = record("leader-crash-waiting", leader="n2",
                       fault={"kind": "bun-kill", "node": "n2", "at": kill},
                       move=move(decided=kill + 30), ledger=new_home_ledger(new_first_t=kill + 50))
        problems = profile.problems(early)
        self.assertTrue(any("trusted a silence it didn't see" in problem for problem in problems), problems)

    def test_a_leader_crash_while_committing_must_land_on_the_record(self):
        entry = record("leader-crash-committing", fault={"kind": "bun-kill", "node": "n2", "at": DECIDED + 1,
                                                         "phase": "active"})
        self.assertEqual(profile.problems(entry), [])

    def test_a_crash_of_the_old_home_while_rejoining_needs_the_rejoin_in_flight(self):
        entry = record("old-home-crash-rejoining",
                       fault={"kind": "bun-kill", "node": "n1", "at": DECIDED + 200, "phase": "seeding"})
        self.assertEqual(profile.problems(entry), [])
        entry = record("old-home-crash-rejoining",
                       fault={"kind": "bun-kill", "node": "n1", "at": DECIDED + 200, "phase": "current"})
        problems = profile.problems(entry)
        self.assertTrue(any("missed its phase" in problem for problem in problems), problems)


class HomeReturns(unittest.TestCase):
    def test_a_home_back_before_failover_after_keeps_its_app_and_nothing_fails_over(self):
        text = summarise(ledger((1, 600, BOOT_A, "r1", NOW), (601, 700, BOOT_A_AGAIN, "r2", CUT_AT + 50)))
        entry = record("home-returns-waiting", move=None, failovers=0, serving_end=["n1"], ledger=text,
                       copies={}, rejoined_after=None, serving_after=50)
        self.assertEqual(profile.problems(entry), [])

    def test_failing_over_a_home_that_came_back_in_time_fails(self):
        entry = record("home-returns-waiting", failovers=1)
        problems = profile.problems(entry)
        self.assertTrue(any("failed over a home that was back" in problem for problem in problems), problems)

    def test_without_the_old_homes_new_boot_the_check_fails_rather_than_passes(self):
        entry = record("home-returns-committing", boots={"n1": BOOT_A, "n3": BOOT_B},
                       fault={"kind": "power-on", "node": "n1", "at": DECIDED + 1, "phase": "activation-authorised"})
        problems = profile.problems(entry)
        self.assertTrue(any("boot id after it came back" in problem for problem in problems), problems)

    def test_an_old_home_back_mid_failover_never_runs_the_app_again(self):
        entry = record("home-returns-committing",
                       fault={"kind": "power-on", "node": "n1", "at": DECIDED + 1, "phase": "activation-authorised"})
        self.assertEqual(profile.problems(entry), [])
        text = new_home_ledger() + ""
        restarted = summarise(ledger((1, 551, BOOT_A, "r1", NOW), (552, 560, BOOT_A_AGAIN, "r3", DECIDED + 10),
                                     (561, 600, BOOT_B, "r2", DECIDED + 25)))
        entry = record("home-returns-committing", ledger=restarted,
                       fault={"kind": "power-on", "node": "n1", "at": DECIDED + 1, "phase": "activation-authorised"})
        problems = profile.problems(entry)
        self.assertTrue(any("ran the app again after it came back" in problem for problem in problems), problems)
        self.assertEqual(text.count("RUN"), 2)


class Overlap(unittest.TestCase):
    """Review of #3344: every scenario checks, across every ledger the
    profile read (the serving copy, the old home's copies and the other
    node's), that no two writers' runs overlap in time."""

    def test_a_second_writer_on_the_standby_while_the_home_was_back_fails(self):
        home = summarise(ledger((1, 600, BOOT_A, "r1", NOW), (601, 700, BOOT_A_AGAIN, "r2", CUT_AT + 50)))
        stray = summarise(ledger((601, 640, BOOT_B, "r7", CUT_AT + 60)))
        entry = record("home-returns-waiting", move=None, failovers=0, serving_end=["n1"], ledger=home,
                       copies={}, rejoined_after=None, serving_after=50,
                       standby_copies={f"/v/default/{profile.APP}/data/ledger": stray})
        problems = profile.problems(entry)
        self.assertTrue(any("overlap" in problem for problem in problems), problems)

    def test_a_crash_scenario_whose_old_home_wrote_on_after_the_new_one_started_fails(self):
        # The new home's run starts at DECIDED + 20; the old home's copy has
        # its own run writing on to DECIDED + 40, over the new run.
        aside = summarise(ledger((1, DECIDED + 40 - NOW + 1, BOOT_A, "r1", NOW)))
        entry = record("new-home-crash-serving", fault={"kind": "bun-kill", "node": "n3", "at": DECIDED + 40,
                                                         "phase": "completed"},
                       copies={TOMBSTONE: aside})
        problems = profile.problems(entry)
        self.assertTrue(any("overlap" in problem for problem in problems), problems)

    def test_one_run_seen_in_two_copies_is_one_writer(self):
        self.assertEqual(profile.problems(record(standby_copies={"/v/x/ledger": new_home_ledger()})), [])


REASON = ("its copy was 2m 28s old when its node was last heard from (or this leader took over), and the node may "
          "have gone on writing for 1m more under its writer lease: up to 3m 28s of writes, past its max_loss of 3m")


class ShortestWindow(unittest.TestCase):
    """Review of #3385: at 3m the sum has room for a new leader to take over
    from a home that led, and none for a leader lost during the wait."""

    def left_alone(self, **fields):
        text = summarise(ledger((1, 600, BOOT_A, "r1", NOW), (601, 700, BOOT_A_AGAIN, "r2", CUT_AT + 360)))
        entry = record("leader-lost-waiting", move=None, failovers=0, serving_end=["n1"], ledger=text, copies={},
                       rejoined_after=None, serving_after=360,
                       fault={"kind": "bun-kill", "node": "n2", "at": CUT_AT + 100},
                       takeovers=[{"node": "n2", "at": CUT_AT + 100, "after": 6.5}],
                       withheld={"watched_until": CUT_AT + 340, "wtf": [REASON],
                                 "inspect": f"  Failover:  by hand only now: {REASON}"})
        entry.update(fields)
        return entry

    def test_an_app_left_to_a_person_with_the_reason_and_the_sum_passes(self):
        self.assertEqual(profile.problems(self.left_alone()), [])

    def test_a_failover_past_the_window_fails(self):
        problems = profile.problems(self.left_alone(failovers=1, move=move()))
        self.assertTrue(any("the leader failed it over" in problem for problem in problems), problems)

    def test_a_notice_without_the_sum_or_none_at_all_fails(self):
        for where in ("wtf", "inspect"):
            entry = self.left_alone()
            entry["withheld"][where] = "the app says failover = \"manual\""
            problems = profile.problems(entry)
            self.assertTrue(any(f"relish {where}" in problem and "max_loss of 3m" in problem
                                for problem in problems), problems)
        problems = profile.problems(self.left_alone(withheld=None))
        self.assertTrue(any("relish wtf" in problem for problem in problems), problems)

    def test_watching_for_less_than_the_new_leaders_wait_proves_nothing(self):
        entry = self.left_alone()
        entry["withheld"]["watched_until"] = CUT_AT + 200
        problems = profile.problems(entry)
        self.assertTrue(any("watched for" in problem for problem in problems), problems)

    def test_the_home_must_really_have_led(self):
        entry = record("home-leads", leader="n1", takeovers=[{"node": "n1", "at": CUT_AT, "after": 4.0}])
        self.assertEqual(profile.problems(entry), [])
        problems = profile.problems(dict(entry, leader="n2"))
        self.assertTrue(any("missed its phase" in problem and "n2 led" in problem for problem in problems), problems)

    def test_each_takeover_is_noted_with_what_the_sum_counted(self):
        # The record's bound is the cut to the takeover, and the lease.
        entry = record("home-leads", leader="n1", takeovers=[{"node": "n1", "at": CUT_AT, "after": 4.0}],
                       move=move())
        entry["move"]["failover"]["loss_bound_ms"] = (CUT_AT + 6 - TAKEN + 60) * 1000
        notes = " ".join(profile.notes(entry))
        self.assertIn("a new leader 4.0 s after n1 was lost", notes)
        self.assertIn("counted what may be lost to 6 s after", notes)
        self.assertNotIn("longer than", notes)
        entry["takeovers"][0]["after"] = 13.0
        self.assertIn("longer than the 10 s", " ".join(profile.notes(entry)))
        entry["takeovers"][0]["after"] = None
        self.assertIn("no new leader seen", " ".join(profile.notes(entry)))

    def test_the_takeover_allowance_is_the_products(self):
        spec = (REPOSITORY / "src/standby/spec.rs").read_text()
        self.assertIn(f"pub const LEADER_TAKEOVER: Duration = Duration::from_secs({profile.LEADER_TAKEOVER});", spec)


# The 0.4.3 batch run of 1 January 2027 whose last scenario came back on a new,
# empty volume, and passed (#3454): its first six scenarios, as recorded.
RECORDED = RELEASE / "fixtures" / "failover-recovery-empty-volume.jsonl"


class Continuity(unittest.TestCase):
    """#3454: an app started on a new, empty volume serves and writes too, so
    every scenario checks that the ledger continues the earlier one."""

    def judge(self, text):
        return [(verdict["scenario"], verdict["verdict"], verdict["detail"]) for verdict in profile.judge_lines(text)]

    def left_alone(self, **fields):
        return ShortestWindow().left_alone(**fields)

    def test_the_recorded_empty_volume_fails_and_the_scenarios_before_it_pass(self):
        verdicts = self.judge(RECORDED.read_text())
        # The first one has no earlier scenario to read its ledger from.
        self.assertIn("before the fault couldn't be read", verdicts[0][2])
        self.assertEqual([verdict[1:] for verdict in verdicts[1:5]], [("PASS", "")] * 4)
        scenario, verdict, detail = verdicts[5]
        self.assertEqual((scenario, verdict), ("leader-lost-waiting", "FAIL"))
        self.assertIn("the app lost its data", detail)
        self.assertIn("not on rb-3139f8de65d2-3, where its data is", detail)

    def test_the_recorded_empty_volume_fails_judged_alone(self):
        # The script judges each scenario's line by itself.
        line = RECORDED.read_text().splitlines()[5]
        self.assertIn("though nothing failed it over", self.judge(line)[0][2])

    def test_a_new_ledger_after_a_failover_fails(self):
        empty = summarise(ledger((1, 60, BOOT_B, "r9", DECIDED + 20)))
        problems = profile.problems(record(ledger=empty))
        self.assertTrue(any("the app lost its data" in problem for problem in problems), problems)

    def test_a_new_ledger_on_the_old_home_fails_too(self):
        empty = summarise(ledger((1, 100, BOOT_A_AGAIN, "r9", CUT_AT + 360)))
        problems = profile.problems(self.left_alone(ledger=empty))
        self.assertTrue(any("the app lost its data" in problem for problem in problems), problems)

    def test_an_app_that_comes_back_elsewhere_without_a_failover_fails(self):
        for name in ("leader-lost-waiting", "home-returns-waiting"):
            problems = profile.problems(self.left_alone(scenario=name, serving_end=["n3"]))
            self.assertTrue(any("came back on n3, not on n1" in problem for problem in problems), problems)

    def test_going_back_further_than_the_cut_fails(self):
        # The cut was taken at TAKEN; the new home starts a minute before it.
        problems = profile.problems(record(ledger=new_home_ledger(old_last_t=TAKEN - 60)))
        self.assertTrue(any("holds later writes than that" in problem for problem in problems), problems)

    def after_downtime(self, back_at, kept=71):
        """The home was off for over five minutes, then the app wrote again
        from BACK_AT until the power went. The cut ends at line KEPT of the 71
        from before: 9b481a14f's leader-crash-committing, 1 January 2027."""
        off = CUT_AT - 344
        text = summarise(ledger((1, 71, BOOT_A, "r1", off - 70),
                                (72, 72 + CUT_AT - 2 - back_at, BOOT_A_AGAIN, "r2", back_at)))
        served = summarise(ledger((1, kept, BOOT_A, "r1", off - 70), (kept + 1, kept + 23, BOOT_B, "r3", DECIDED + 20)))
        return profile.problems(record(
            ledger_before=text, ledger=served, move=move(taken=CUT_AT - 15),
            pre={"seq": 72 + CUT_AT - 2 - back_at, "t": CUT_AT - 2}))

    def test_time_the_app_was_down_before_the_cut_isnt_lost(self):
        # The cut was taken 2 s before the app wrote again, so it held every line.
        self.assertEqual(self.after_downtime(back_at=CUT_AT - 13), [])

    def test_a_cut_that_misses_lines_written_since_the_app_came_back_fails(self):
        problems = self.after_downtime(back_at=CUT_AT - 60)
        self.assertTrue(any("holds later writes than that" in problem for problem in problems), problems)
        self.assertTrue(any("holds writes only up to" in problem for problem in problems), problems)

    def test_a_cut_that_misses_the_last_lines_before_the_downtime_fails(self):
        problems = self.after_downtime(back_at=CUT_AT - 13, kept=70)
        self.assertTrue(any("holds later writes than that" in problem for problem in problems), problems)
        self.assertTrue(any("past the app's 180 s max_loss" in problem for problem in problems), problems)

    def test_going_back_at_all_without_a_failover_fails(self):
        text = summarise(ledger((1, 500, BOOT_A, "r1", NOW), (501, 700, BOOT_A_AGAIN, "r2", CUT_AT + 360)))
        problems = profile.problems(self.left_alone(ledger=text))
        self.assertTrue(any("goes back to line 500" in problem and "no failover explains that" in problem
                            for problem in problems), problems)

    def test_a_ledger_that_couldnt_be_read_before_the_fault_proves_nothing(self):
        for before in ("", None):
            problems = profile.problems(record(ledger_before=before))
            self.assertTrue(any("before the fault couldn't be read" in problem for problem in problems), problems)

    def test_the_race_is_run_three_times_in_a_full_run_and_as_often_as_asked(self):
        source = SCRIPT.read_text()
        start = source.index("choose_scenarios() {")
        function = source[start:source.index("\n}\n", start) + 3]
        prelude = f"here='{RELEASE}'" + """
refuse() { echo "$*" >&2; exit 2; }
helper() { python3 "$here/failover_recovery.py" "$@"; }
"""

        def chosen(only, rounds=1):
            return subprocess.run(["bash", "-euo", "pipefail", "-c",
                                   f"rounds={rounds}\n" + prelude + function + 'choose_scenarios "$1"; printf "%s\\n" "${scenarios[@]}"',
                                   "bash", only], capture_output=True, text=True)
        names = chosen("").stdout.split()
        self.assertEqual(names.count("leader-lost-waiting"), 3)
        self.assertEqual(len(names), len(profile.SCENARIOS) + 2)
        self.assertEqual(chosen("", rounds=3).stdout.split(), [scenario["name"] for scenario in profile.SCENARIOS])
        self.assertEqual(chosen("leader-lost-waiting").stdout.split(), ["leader-lost-waiting"])
        self.assertEqual(chosen("leader-lost-waiting:2,power-off").stdout.split(),
                         ["power-off", "leader-lost-waiting", "leader-lost-waiting"])
        for wrong in ("nonsense", "power-off:0", "power-off:x", "power-off:"):
            self.assertEqual(chosen(wrong).returncode, 2, wrong)


class Zombies(unittest.TestCase):
    def zombie(self, scenario="zombie-partitioned", old_last_t=CUT_AT + 52, decided=DECIDED, **fields):
        entry = record(scenario, fault={"kind": "partition", "node": "n1", "at": CUT_AT},
                       move=move(decided=decided), copies={TOMBSTONE: old_copy(last_t=old_last_t)})
        entry.update(fields)
        return entry

    def test_a_zombie_that_stops_by_its_lease_passes(self):
        self.assertEqual(profile.problems(self.zombie()), [])
        self.assertEqual(profile.problems(self.zombie("zombie-hung-bun")), [])

    def test_a_zombie_that_writes_past_its_lease_fails_even_before_the_failover(self):
        problems = profile.problems(self.zombie(old_last_t=CUT_AT + profile.LEASE + 20))
        self.assertTrue(any("past its writer lease" in problem for problem in problems), problems)

    def test_a_failover_before_the_lease_and_margin_ran_out_fails(self):
        problems = profile.problems(self.zombie(decided=CUT_AT + 70, old_last_t=CUT_AT + 50,
                                                ledger=new_home_ledger(new_first_t=CUT_AT + 75)))
        self.assertTrue(any("before the lease and its margin" in problem for problem in problems), problems)

    def test_a_zombies_last_write_is_read_from_its_live_copy_too(self):
        live = f"/v/default/{profile.APP}/data/ledger"
        problems = profile.problems(self.zombie(copies={live: old_copy(last_t=CUT_AT + 90)}))
        self.assertTrue(any("past its writer lease" in problem for problem in problems), problems)

    def test_a_zombie_whose_writes_cant_be_read_fails(self):
        problems = profile.problems(self.zombie(copies={}))
        self.assertTrue(any("no copy of the old home's" in problem for problem in problems), problems)


class LateGrant(unittest.TestCase):
    def late(self, **fields):
        entry = record("late-grant", fault={"kind": "freeze", "node": "n1", "at": CUT_AT, "in_flight": True,
                                            "resumed_at": DECIDED + 2},
                       copies={TOMBSTONE: old_copy(last_t=CUT_AT + 50)})
        entry.update(fields)
        return entry

    def test_a_grant_that_lands_after_the_failover_restarts_nothing(self):
        self.assertEqual(profile.problems(self.late()), [])

    def test_a_home_that_writes_again_once_its_bun_resumes_fails(self):
        problems = profile.problems(self.late(copies={TOMBSTONE: summarise(
            ledger((1, 650, BOOT_A, "r1", NOW), (651, 660, BOOT_A, "r9", DECIDED + 5)))}))
        self.assertTrue(any("past its writer lease" in problem for problem in problems), problems)

    def test_no_renewal_in_flight_is_a_note_not_a_failure(self):
        entry = self.late(fault={"kind": "freeze", "node": "n1", "at": CUT_AT, "in_flight": False,
                                 "resumed_at": DECIDED + 2})
        self.assertEqual(profile.problems(entry), [])
        self.assertTrue(any("no renewal" in note for note in profile.notes(entry)), profile.notes(entry))

    def test_a_request_caught_in_flight_is_noted(self):
        self.assertTrue(any("in flight" in note for note in profile.notes(self.late())), profile.notes(self.late()))

    def test_a_home_resumed_before_the_failover_missed_its_phase(self):
        entry = self.late(fault={"kind": "freeze", "node": "n1", "at": CUT_AT, "in_flight": True,
                                 "resumed_at": DECIDED - 10})
        problems = profile.problems(entry)
        self.assertTrue(any("missed its phase" in problem for problem in problems), problems)


class Verdicts(unittest.TestCase):
    def test_judge_reads_one_line_per_scenario_and_says_pass_or_fail(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "scenarios.jsonl"
            path.write_text(json.dumps(record()) + "\n" + json.dumps(record("zombie-partitioned", failovers=2))
                            + "\nnot json\n")
            result = subprocess.run(["python3", str(RELEASE / "failover_recovery.py"), "judge", str(path)],
                                    capture_output=True, text=True)
        self.assertEqual(result.returncode, 1, result.stderr)
        lines = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual([(line["scenario"], line["verdict"]) for line in lines],
                         [("power-off", "PASS"), ("zombie-partitioned", "FAIL")])
        self.assertIn("2 failovers", lines[1]["detail"])

    def test_an_unknown_scenario_fails(self):
        self.assertIn("unknown scenario", profile.problems(record("made-up"))[0])

    def test_a_scenario_that_errored_fails_with_its_reason(self):
        self.assertEqual(profile.problems({"scenario": "power-off", "error": "no current copy"}),
                         ["the scenario couldn't run: no current copy"])

    def test_the_copies_on_a_node_are_split_by_path(self):
        text = f"@@ /v/a/ledger\nLINES 0 TORN 0 GAPS 0 DUPS 0\n@@ {TOMBSTONE}\nLINES 1 TORN 0 GAPS 0 DUPS 0\n"
        self.assertEqual(sorted(profile.parse_copies(text)), ["/v/a/ledger", TOMBSTONE])


class Readers(unittest.TestCase):
    def run_helper(self, *arguments, document=None):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "document.json"
            path.write_text(json.dumps(document))
            return subprocess.run(["python3", str(RELEASE / "failover_recovery.py"),
                                   *[str(path) if argument == "FILE" else argument for argument in arguments]],
                                  capture_output=True, text=True)

    def test_the_leader_is_the_one_node_that_says_so(self):
        nodes = [{"node_id": "n1", "is_leader": False}, {"node_id": "n2", "is_leader": True}]
        self.assertEqual(self.run_helper("leader", "FILE", document=nodes).stdout.strip(), "n2")
        self.assertEqual(self.run_helper("leader", "FILE", document=[{"node_id": "n1"}]).returncode, 1)

    def test_a_takeover_is_a_leader_of_a_later_term(self):
        council = {"role": "leader", "term": 7}
        self.assertEqual(self.run_helper("term", "FILE", document=council).stdout.strip(), "7")
        self.assertEqual(self.run_helper("leads-after", "FILE", "6", document=council).returncode, 0)
        self.assertEqual(self.run_helper("leads-after", "FILE", "7", document=council).returncode, 1)
        follower = {"role": "follower", "term": 8}
        self.assertEqual(self.run_helper("leads-after", "FILE", "6", document=follower).returncode, 1)

    def test_the_withheld_notice_is_the_apps_own(self):
        report = {"critical": [], "warnings": [
            {"id": "failover-withheld", "title": "app other/default isn't running", "details": ["no"]},
            {"id": "failover-withheld", "title": f"app {profile.APP}/default isn't running", "details": [REASON]}]}
        self.assertEqual(json.loads(self.run_helper("withheld", "FILE", document=report).stdout), [REASON])
        self.assertEqual(json.loads(self.run_helper("withheld", "FILE", document={}).stdout), [])

    def test_the_apps_failovers_since_a_moment_are_picked_out(self):
        moves = {"moves": [move(decided=NOW - 10, move_id=1), move(decided=NOW + 10, move_id=2),
                           dict(move(decided=NOW + 20, move_id=3),
                                replica={"app": {"name": "other", "namespace": "default"}, "ordinal": 0})]}
        found = self.run_helper("failover", "FILE", str(NOW * 1000), document=moves)
        self.assertEqual(json.loads(found.stdout)["id"], 2)
        self.assertEqual(self.run_helper("failovers", "FILE", str(NOW * 1000), document=moves).stdout.strip(), "1")
        self.assertEqual(self.run_helper("failover", "FILE", str((NOW + 60) * 1000), document=moves).stdout.strip(),
                         "null")

    def test_the_serving_nodes_leave_out_the_ones_named(self):
        instances = [{"node": "n1", "app_name": profile.APP, "state": "running"},
                     {"node": "n3", "app_name": profile.APP, "state": "ready"},
                     {"node": "n2", "app_name": profile.APP, "state": "starting"},
                     {"node": "n2", "app_name": "other", "state": "running"}]
        self.assertEqual(self.run_helper("serving", "FILE", document=instances).stdout.strip(), "n1 n3")
        self.assertEqual(self.run_helper("serving", "FILE", "n1", document=instances).stdout.strip(), "n3")

    def test_the_apps_standby_is_read_by_its_name(self):
        rows = [{"app": profile.APP, "namespace": "default", "standby": {"node": "n3", "state": "current"}}]
        self.assertEqual(json.loads(self.run_helper("standby", "FILE", document=rows).stdout)["node"], "n3")



class TheHomeIsMadeToLead(unittest.TestCase):
    def test_a_leader_stays_down_until_another_node_leads(self):
        """A Bun that's only killed is back within seconds and goes on leading
        in the same term, so no number of kills gives the home its turn."""
        source = SCRIPT.read_text()
        start = source.index("# Stop whoever else leads") if "# Stop whoever else leads" in source else \
            source.index("# Crash whoever else leads")
        functions = source[start:source.index("# Left by the last copy")]
        if "another_leads()" in source:
            functions = source[source.index("another_leads()"):start] + functions
        stubs = """
s_home=n3 down=(0 0 0 0) lead=n1
say() { echo "$1"; }
sleep() { :; }
leader() { echo "$lead"; }
index_of() { echo "${1#n}"; }
bun_kill() { :; }
wait_until() { shift; "$@" >/dev/null; }
fh_begin() { :; }; fh_active() { :; }; fh_clear() { :; }; fh_end() { :; }
gsh() { # only a stop costs a node the lead: n1, then n2, then n1 ...
    [[ $2 == *"systemctl stop"* ]] || return 0
    echo "stopped n$1"
    case $1-${turn:-0} in 1-0) lead=n2 turn=1 ;; 2-1) lead=n1 turn=2 ;; *) lead=n3 ;; esac
}
"""
        done = subprocess.run(["bash", "-c", f"{stubs}\n{functions}\nmake_home_lead && echo \"down ${{down[*]}}\""],
                              capture_output=True, text=True, timeout=30)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(done.stdout.split("\n")[:3], ["stopped n1", "stopped n2", "stopped n1"])
        self.assertIn("n3 leads after 3 elections", done.stdout)
        self.assertIn("down 0 0 0 0", done.stdout)


class Rounds(unittest.TestCase):
    def test_every_round_has_every_scenario_in_an_order_the_seed_repeats(self):
        names = [scenario["name"] for scenario in profile.SCENARIOS]
        order = profile.rounds_of(names, 3, "7")
        for start in range(0, len(order), len(names)):
            self.assertEqual(sorted(order[start:start + len(names)]), sorted(names))
        self.assertEqual(order, profile.rounds_of(names, 3, "7"))
        self.assertNotEqual(order, profile.rounds_of(names, 3, "8"))
        self.assertNotEqual(order[:len(names)], order[len(names):2 * len(names)])

    def test_the_writes_lost_are_counted_on_the_old_homes_clock(self):
        # The cut was taken 50 s before the fault, and the old home wrote until the fault.
        self.assertEqual(profile.lost_seconds(record()), CUT_AT - TAKEN)
        self.assertIsNone(profile.lost_seconds(record(copies={})))

    def test_the_record_says_the_worst_and_what_cant_be_told(self):
        lines = [record(), record(serving_after=200, copies={}), record("home-returns-waiting", failovers=0)]
        said = profile.totals("\n".join(json.dumps(line) for line in lines) + "\n")
        self.assertIn("2 failovers in 2 scenarios", said)
        self.assertIn("Slowest to serve again: 200 s", said)
        self.assertIn(f"Most writes lost: {CUT_AT - TAKEN} s, and 1 that can't be told", said)
        self.assertEqual(profile.totals(""), "No failover happened.")

    def test_bad_rounds_and_seeds_are_refused_before_anything_is_built(self):
        for wrong in (("--rounds", "0"), ("--rounds", "many"), ("--seed", "x")):
            with tempfile.TemporaryDirectory() as directory:
                result = subprocess.run(["bash", str(SCRIPT), "--record", f"{directory}/r.md", *wrong],
                                        capture_output=True, text=True)
            self.assertEqual(result.returncode, 2, wrong)

    def test_a_stop_doesnt_cut_a_wait_short(self):
        source = SCRIPT.read_text()
        start = source.index("wait_out() {")
        function = source[start:source.index("\n}\n", start) + 3]
        done = subprocess.run(["/bin/bash", "-euo", "pipefail", "-c", function + """
trap 'echo asked' TERM
(sleep 1; exit 3) & slow=$!
(sleep 0.3; kill -TERM $$) &
if wait_out "$slow"; then echo 0; else echo "$?"; fi"""], capture_output=True, text=True, timeout=30)
        self.assertEqual(done.stdout.split(), ["asked", "3"], done.stderr)


if __name__ == "__main__":
    unittest.main()
