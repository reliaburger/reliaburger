"""What the failover profile notes in the torture history (#3416), without a
cluster: the hooks run for real, with stand-ins for the machines."""
import json
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

import failover_history
import failover_recovery as profile
from test_failover_recovery import BOOT_A, BOOT_A_AGAIN, CUT_AT, DECIDED, NOW, TAKEN, TOMBSTONE, record
import torture_history as history

RELEASE = Path(__file__).resolve().parent
SCRIPT = RELEASE / "qualify-failover-recovery.sh"
APP = f"default/{profile.APP}"


class Hooks(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.evidence = Path(directory.name)

    def shell(self, script, here=RELEASE):
        prelude = f"""set -euo pipefail
here={here} evidence={self.evidence} started=2027-01-04T00:00:00Z seed=7 app={profile.APP}
vm=(none n1 n2 n3) down=(0 0 0 0)
history_tool=$here/torture_history.py history_log={self.evidence}/history.jsonl
with_timeout() {{ shift; "$@"; }}
standby_json() {{ echo '{{"node":"n3","state":"current","copy_age_secs":12,"max_loss_secs":180}}'; }}
writing_nodes() {{ echo n1; }}
gsh() {{ echo 1790000000.25; }}
. {RELEASE}/sustained/history.sh
. {RELEASE}/failover_history.sh
"""
        run = subprocess.run(["/bin/bash", "-c", prelude + script], capture_output=True, text=True)
        self.assertEqual(run.returncode, 0, run.stderr)
        return run.stdout

    def lines(self):
        return [json.loads(line) for line in (self.evidence / "history.jsonl").read_text().splitlines()]

    def test_a_scenario_follows_the_format(self):
        (self.evidence / "scenarios.jsonl").write_text(json.dumps(record()) + "\n")
        self.shell("""fh_open
token=$(fh_deploy 3m ready); history_answer "$token" 0
fh_standby; fh_clocks
fh_begin power_off 1; fh_active power_off 1 0
fh_clear power_off 1; fh_end power_off 1 0
fh_scenario "$(fh_now)"
fh_close""")
        found = self.lines()
        self.assertEqual(history.problems(found), [])
        self.assertEqual((found[0]["harness"], found[0]["nodes"]), ("failover-recovery", ["n1", "n2", "n3"]))
        self.assertEqual((found[-1]["event"], found[-1]["lines"]), ("end", len(found)))
        call = next(entry for entry in found if entry["event"] == "call")
        self.assertEqual(call["apps"][0]["max_loss_s"], 180)
        self.assertEqual([entry["event"] for entry in found if entry["event"].startswith("fault")],
                         ["fault_start", "fault_active", "fault_clear", "fault_end"])
        self.assertEqual([entry["node"] for entry in found if entry.get("what") == "clock"], ["n1", "n2", "n3"])
        standby = next(entry for entry in found if entry.get("what") == "standby")
        self.assertEqual((standby["node"], standby["standby_node"], standby["copy_age_s"]), ("n1", "n3", 12))

    def test_a_split_lists_every_connection_both_ways(self):
        self.shell('fh_begin network_split 2 "cuts=$(fh_cuts 2)"')
        self.assertEqual(self.lines()[0]["cuts"], [["n2", "n1"], ["n1", "n2"], ["n2", "n3"], ["n3", "n2"]])

    def test_a_fault_that_wasnt_removed_has_no_end(self):
        self.shell("fh_begin power_off 1; fh_active power_off 1 0; fh_clear power_off 1; fh_end power_off 1 1")
        self.assertNotIn("fault_end", [entry["event"] for entry in self.lines()])

    def test_a_broken_recorder_never_fails_the_profile(self):
        self.shell("""fh_open; token=$(fh_deploy 3m ready); history_answer "$token" 0
fh_standby; fh_clocks; fh_scenario 1
fh_begin power_off 1; fh_active power_off 1 0; fh_clear power_off 1; fh_end power_off 1 0
fh_close""", here="/nonexistent")

    def test_every_hook_the_profile_calls_exists(self):
        called = set(re.findall(r"\bfh_[a-z_]+\b", SCRIPT.read_text()))
        defined = set(re.findall(r"(?m)^(fh_[a-z_]+)\(\)", (RELEASE / "failover_history.sh").read_text()))
        self.assertTrue(called)
        self.assertEqual(called - defined, set())


class Scenario(unittest.TestCase):
    def observed(self, entry, settled_ms=(CUT_AT + 400) * 1000):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory, "history.jsonl")
            failover_history.scenario(log, entry, settled_ms)
            return history.read_log(log)

    def test_the_ledger_is_noted_before_the_fault_after_it_and_as_kept_aside(self):
        ledgers = [entry for entry in self.observed(record()) if entry["what"] == "ledger"]
        self.assertEqual([(entry["copy"], entry["node"]) for entry in ledgers],
                         [("live", "n1"), ("live", "n3"), ("kept_aside", "n1")])
        self.assertEqual({entry["ledger"] for entry in ledgers}, {APP})
        before, after, kept = ledgers
        # The first reading was over before the fault began.
        self.assertEqual((before["began_wall_ms"], before["wall_ms"]), (NOW * 1000, CUT_AT * 1000))
        self.assertEqual([part["last_node_s"] for part in after["sessions"]][0], TAKEN)
        self.assertEqual((kept["path"], kept["sessions"][0]["last_node_s"]), (TOMBSTONE, CUT_AT))

    def test_a_copy_on_a_machine_that_doesnt_serve_is_called_that(self):
        live = TOMBSTONE.replace(".move-tombstone-m7-e0", "")
        found = self.observed(record(copies={live: record()["ledger_before"]},
                                     standby_copies={live: record()["ledger"]}))
        # The serving machine's own copy is there once.
        self.assertEqual([(entry["copy"], entry["node"]) for entry in found if entry["what"] == "ledger"],
                         [("live", "n1"), ("live", "n3"), ("not_serving", "n1")])

    def test_the_failover_and_the_reboot_are_noted(self):
        found = self.observed(record())
        failover = next(entry for entry in found if entry["what"] == "failover")
        self.assertEqual((failover["app"], failover["decided_node_ms"], failover["max_loss_s"]),
                         (APP, DECIDED * 1000, 180))
        self.assertEqual([entry["boot"] for entry in found if entry["what"] == "node_process" and entry["node"] == "n1"],
                         [BOOT_A, BOOT_A_AGAIN])

    def test_a_scenario_that_never_started_leaves_only_what_was_read(self):
        found = self.observed(record(error="no current standby", cut_at=None, fault={}, move=None, ledger="",
                                     ledger_before="", copies={}, boots={}, serving_end=[]))
        self.assertEqual(found, [])


if __name__ == "__main__":
    unittest.main()
