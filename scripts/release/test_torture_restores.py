"""The torture run's restores (#3421): what the clean-restore lane notes in
the history, and the loop around it. The lane itself is a stand-in here, so
none of this needs a VM."""
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import tempfile
import time
import unittest

import torture_history as history

RELEASE = Path(__file__).resolve().parent
LOOP = RELEASE / "torture-restores.sh"
LANE = RELEASE / "qualify-clean-restore.sh"
COUNCIL = f"council-e{1:020}-t{3:020}-i{77:020}-m{1798702500123:020}-r{0:032x}.backup"


class HistoryHooks(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.evidence = Path(directory.name)

    def shell(self, script, tool=RELEASE / "torture_history.py"):
        prelude = f"""set -euo pipefail
here={RELEASE} evidence={self.evidence} run_id=abc node=(none a-1 a-2 a-3)
history_tool={tool} history_log={self.evidence}/history.jsonl
with_timeout() {{ shift; "$@"; }}
helper() {{ python3 "$here/clean_restore.py" "$@"; }}
r() {{ echo '[{{"namespace":"default","app":"cr-pg","desired":1}}]'; }}
. {RELEASE}/sustained/history.sh
. {RELEASE}/restore_history.sh
"""
        run = subprocess.run(["/bin/bash", "-c", prelude + script], capture_output=True, text=True)
        self.assertEqual(run.returncode, 0, run.stderr)
        return run.stdout

    def lines(self):
        return [json.loads(line) for line in (self.evidence / "history.jsonl").read_text().splitlines()]

    def test_a_whole_restore_follows_the_format(self):
        listing = ".\t41ed 0 0 0 2 1 0 1\t-\n./a\t81a4 0 0 1 1 2 8 1\tsha256:1\n"
        for when in ("before", "after"):
            (self.evidence / f"files-{when}.tsv").write_text(listing)
            (self.evidence / f"pg-{when}.txt").write_text("20000 d41d\n")
            (self.evidence / f"redis-{when}.txt").write_text("2000 beef\n")
        (self.evidence / "one-before.txt").write_text("feed")
        self.shell(f"""rh_open b-2 b-3
rh_data 1 before
rh_council_backup 2 {COUNCIL}
rh_archive 2 cr-pg 1798702500 default/cr-pg/x.json
for app in cr-pg; do rh_late $app 3 1; done
lost=$(rh_destroy); rh_destroyed "$lost"
token=$(rh_call restore backup=default/cr-pg/x.json); rh_done "$token" 0
rh_apps 4
rh_data 5 after
rh_late cr-pg 5 0
rh_close""")
        found = self.lines()
        self.assertEqual(history.problems(found), [])
        self.assertEqual((found[0]["event"], found[0]["nodes"]), ("run", ["a-1", "a-2", "a-3", "b-2", "b-3"]))
        self.assertEqual((found[-1]["event"], found[-1]["lines"]), ("end", len(found)))
        backups = {entry["holds"]: entry for entry in found if entry.get("what") == "backup"}
        self.assertEqual(backups["settings"]["taken_node_ms"], 1798702500123)
        self.assertEqual(backups["default/cr-pg"]["taken_node_ms"], 1798702500000)
        contents = [entry for entry in found if entry.get("what") == "contents"]
        known = [entry for entry in contents if entry["name"] == "default/cr-pg/known"]
        self.assertEqual([(entry["digest"], entry["entries"]) for entry in known], [("d41d", 20000)] * 2)
        trees = {entry["digest"] for entry in contents if entry["name"] == "default/cr-files/tree"}
        self.assertEqual(len(trees), 1)
        self.assertEqual([entry["entries"] for entry in contents if entry["name"].endswith("/late")], [1, 0])
        answer = next(entry for entry in found if entry["event"] == "return")
        self.assertEqual((answer["outcome"], answer["claim"]), ("ok", "done"))
        lost = next(entry for entry in found if entry.get("kind") == "destroyed")
        self.assertEqual([entry["event"] for entry in found if entry.get("id") == lost["id"]],
                         ["fault_start", "fault_active"])

    def test_what_was_not_read_leaves_no_line(self):
        (self.evidence / "pg-after.txt").write_text("psql: connection refused\n")
        self.shell("rh_data 1 after; rh_council_backup 1 something-else; rh_archive 1 cr-pg '' ''")
        self.assertFalse((self.evidence / "history.jsonl").exists())

    def test_a_broken_recorder_never_fails_the_lane(self):
        self.shell("""rh_open b-2
token=$(rh_call deploy); rh_done "$token" 0
lost=$(rh_destroy); rh_destroyed "$lost"
rh_late cr-pg 1 1; rh_apps 1; rh_backup 1 settings x 5
rh_close""", tool="/nonexistent")
        self.assertIn("torture history error", (self.evidence / "history.jsonl.err").read_text())

    def test_a_number_that_is_not_one_is_refused_and_writes_nothing(self):
        log = self.evidence / "history.jsonl"
        run = subprocess.run(["python3", str(RELEASE / "torture_history.py"), "observe", str(log), "--what", "contents",
                              "--began-ms", "1", "--number", "entries=many"], capture_output=True)
        self.assertNotEqual(run.returncode, 0)
        self.assertFalse(log.exists())

    def test_every_hook_the_lane_calls_exists(self):
        called = set(re.findall(r"\brh_[a-z_]+\b", LANE.read_text()))
        defined = set(re.findall(r"(?m)^(rh_[a-z_]+)\(\)", (RELEASE / "restore_history.sh").read_text() + LANE.read_text()))
        self.assertTrue(called)
        self.assertEqual(called - defined, set())


class Loop(unittest.TestCase):
    """LANE_SCRIPT stands in for the lane; `calls` counts its rounds."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.evidence = self.directory / "evidence"

    def start(self, lane, *arguments, rounds=3, **environment):
        script = self.directory / "lane.sh"
        script.write_text(f"#!/bin/bash\necho \"$*\" >> {self.directory}/calls\n{lane}\n")
        script.chmod(0o755)
        environment = dict(os.environ, TORTURE_RESTORE_LANE=str(script), RELIABURGER_QUIET_LOCK=str(self.directory / "no-lock"),
                           RELIABURGER_GATE_CHAINS=str(self.directory / "gate-*" / "chain.log"), **environment)
        return subprocess.Popen(["/bin/bash", str(LOOP), "--rounds", str(rounds), "--evidence", str(self.evidence),
                                 "--min-free-gib", "0", *arguments], env=environment, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True)

    def finish(self, *arguments, **options):
        process = self.start(*arguments, **options)
        output = "".join(process.communicate(timeout=60))
        return process.returncode, output

    def results(self):
        return [json.loads(line)["result"] for line in (self.evidence / "rounds.jsonl").read_text().splitlines()]

    def calls(self):
        calls = self.directory / "calls"
        return calls.read_text().splitlines() if calls.exists() else []

    def test_it_runs_until_enough_rounds_have_passed(self):
        status, output = self.finish("exit 0", "--", "--base-url", "https://example.test/x")
        self.assertEqual(status, 0, output)
        self.assertEqual(self.results(), ["pass"] * 3)
        self.assertEqual(len({line.split()[1] for line in self.calls()}), 3)
        self.assertTrue(self.calls()[0].endswith("--base-url https://example.test/x"))
        self.assertIn("3 passed, 0 failed", (self.evidence / "summary.md").read_text())

    def test_a_failed_round_ends_the_row_for_good(self):
        status, _ = self.finish(f"[ $(wc -l < {self.directory}/calls) -lt 2 ]")
        self.assertEqual((status, self.results()), (1, ["pass", "fail"]))
        status, _ = self.finish("exit 0")
        self.assertEqual((status, len(self.calls())), (1, 2))

    def test_it_goes_on_with_the_rounds_it_has(self):
        self.finish("exit 0", rounds=1)
        self.assertEqual(self.finish("exit 0", rounds=3)[0], 0)
        self.assertEqual(len(self.calls()), 3)

    def test_it_starts_nothing_while_a_gate_has_the_host(self):
        (self.directory / "gate-x").mkdir()
        (self.directory / "gate-x" / "chain.log").write_text("step 3\n")
        status, output = self.finish("exit 0")
        self.assertEqual((status, self.calls()), (3, []), output)

    def test_it_starts_nothing_without_room_on_the_disk(self):
        status, output = self.finish("exit 0", "--min-free-gib", "99999999")
        self.assertEqual((status, self.calls()), (3, []), output)

    def test_a_stop_lets_the_round_clean_up_and_does_not_count_it(self):
        process = self.start(f"trap 'sleep 1; touch {self.directory}/cleaned; exit 143' TERM\n"
                             f"touch {self.directory}/running; while :; do sleep 0.1; done")
        deadline = time.monotonic() + 30
        while not (self.directory / "running").exists():
            self.assertLess(time.monotonic(), deadline, "the round never started")
            time.sleep(0.05)
        process.send_signal(signal.SIGTERM)
        process.communicate(timeout=60)
        self.assertEqual(process.returncode, 3)
        self.assertTrue((self.directory / "cleaned").exists())
        self.assertEqual(self.results(), ["cut-short"])

    def test_what_it_sets_for_each_round_is_refused(self):
        for argument in ("--record", "--evidence", "--keep"):
            self.assertEqual(self.finish("exit 0", "--", argument)[0], 2)


if __name__ == "__main__":
    unittest.main()
