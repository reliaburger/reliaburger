"""Smoker's node and disk faults and the job faults in the soak (the soak
coverage plan's chunk E, #2646): the slots inject what they say, read back
what each fault did, clear it and settle; the checker owes each kind on
probation and records the job faults' accounting."""
import contextlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import job_soak
import sustained_check as checker
import test_sustained_check

RELEASE = Path(__file__).resolve().parent
SLOTS = RELEASE / "sustained" / "smoker-faults.sh"
NODES = ["rb-a-1", "rb-a-2", "rb-a-3"]
LISTING = [dict(id="soak-writer-0", app_name="soak-writer", node="rb-a-2", state="running"),
           dict(id="frontend-1", app_name="frontend", node="rb-a-2", state="running"),
           dict(id="frontend-0", app_name="frontend", node="rb-a-1", state="running")]


class Schedule(unittest.TestCase):
    """What the checker owes matches what the harness plans."""

    def test_every_run_with_cycles_owes_each_smoker_kind_it_reaches(self):
        compressed = checker.required_execution(dict(tier="fast", schedule="compressed", duration_target=3600))
        for kind in checker.SMOKER_KINDS:
            self.assertEqual(compressed["fault:smoker-" + kind], 1, kind)
        final = checker.required_execution(dict(tier="final"))
        self.assertEqual({item for item in final if item.startswith("fault:smoker-")},
                         {"fault:smoker-" + kind for kind in checker.SMOKER_KINDS})
        # A two-hour custom run on the hourly schedule reaches the first two.
        short = checker.required_execution(dict(schedule="full", duration_target=7200))
        self.assertEqual(sorted(item for item in short if item.startswith("fault:smoker-")),
                         ["fault:smoker-disk-io", "fault:smoker-node-pressure"])

    def test_only_the_jobs_tiers_owe_the_job_faults(self):
        self.assertFalse([item for item in checker.required_execution(dict(tier="final")) if item.startswith("fault:job-")])
        required = checker.required_execution(dict(tier="final", node_faults=True))
        self.assertEqual(required["fault:job-kill"], 1)
        self.assertEqual(required["fault:job-pause"], 1)

    def test_the_day_tier_owes_none(self):
        self.assertFalse([item for item in checker.required_execution(dict(tier="day", node_faults=True))
                          if item.startswith(("fault:smoker-", "fault:job-"))])

    def test_the_new_kinds_are_on_probation(self):
        items = checker.new_fault_probation_items(dict(tier="final", node_faults=True))
        self.assertEqual(items, {"fault:smoker-" + kind for kind in checker.SMOKER_KINDS}
                         | {"fault:job-" + kind for kind in checker.JOB_FAULT_KINDS})
        saved = checker.NEW_FAULTS_ON_PROBATION
        checker.NEW_FAULTS_ON_PROBATION = False
        try:
            self.assertEqual(checker.new_fault_probation_items(dict(tier="final", node_faults=True)), set())
        finally:
            checker.NEW_FAULTS_ON_PROBATION = saved

    def test_the_fast_plans_smoker_and_job_faults_match_what_the_checker_owes(self):
        for script, node_faults in (("qualify-sustained.sh", False), ("qualify-jobs-sustained.sh", True)):
            with self.subTest(script=script):
                result = subprocess.run([str(RELEASE / script), "--tier", "fast", "--plan"], capture_output=True,
                                        text=True, timeout=60, env=test_sustained_check_env())
                self.assertEqual(result.returncode, 0, result.stderr)
                planned = {}
                for line in result.stdout.splitlines():
                    words = line.split()
                    if line.startswith("plan: cycle ") and words[3] in ("smoker", "job-fault"):
                        name = ("fault:smoker-" if words[3] == "smoker" else "fault:job-") + words[4]
                        planned[name] = planned.get(name, 0) + 1
                required = checker.required_execution(dict(tier="fast", schedule="compressed", duration_target=3600,
                                                           node_faults=node_faults))
                owed = {item for item in required if item.startswith(("fault:smoker-", "fault:job-"))}
                self.assertEqual(set(planned) & owed, owed)
                self.assertEqual(any(item.startswith("fault:job-") for item in planned), node_faults)

    def test_the_smoker_slot_follows_chaos_and_the_job_fault_the_node_fault(self):
        body = (RELEASE / "qualify-sustained.sh").read_text()
        cycle = body[body.index("run_cycle() {"):body.index("\n}\n", body.index("run_cycle() {"))]
        self.assertLess(cycle.rindex("run_slot slot_chaos"), cycle.index("run_slot slot_smoker"))
        self.assertLess(cycle.index("run_slot slot_smoker"), cycle.index("run_slot slot_node_fault"))
        self.assertLess(cycle.index("run_slot slot_node_fault"), cycle.index("run_slot slot_job_fault"))


def test_sustained_check_env():
    import os
    return dict(os.environ, RELIABURGER_SOAK_CAFFEINATED="1")


class Slots(unittest.TestCase):
    """The slots' calls, with the harness's helpers stubbed."""

    def run_slot(self, body, rel_answers=None, nodes_state="alive", seen="", hold=0, listing_after=None,
                 snapshot=None):
        """Run BODY after sourcing the slots; return the call log and the shell's result."""
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            (directory / "snapshots").mkdir()
            (directory / "jobs").mkdir()
            (directory / "listing.json").write_text(json.dumps(LISTING))
            (directory / "after.json").write_text(json.dumps(listing_after or LISTING))
            (directory / "jobs" / "snapshot.json").write_text(json.dumps(snapshot or {}))
            log = directory / "log"
            log.touch()
            answers = rel_answers or {}
            injected = answers.get("inject", json.dumps(dict(id=7, node="rb-a-2", routed=[])))
            (directory / "inject.json").write_text(injected)
            script = f"""set -uo pipefail
evidence={directory}; LOG={log}
smoker_tool={RELEASE / "smoker_soak.py"}; job_controller={RELEASE / "job_soak.py"}
vm=(none rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 0); avoid=0; hold_min={hold}; hold_max={hold}
current_slot=3:smoker; last_snapshot=
. "{SLOTS}"
log() {{ printf '%s\\n' "$*" >> "$LOG"; }}
say() {{ :; }}
event() {{ log "event $*"; }}
check() {{ log "check $*"; }}
open_window() {{ log "open_window $*"; }}
settle() {{ log "settle $* avoid=$avoid"; }}
wait_until() {{ sleep 0.4; }}
random_between() {{ echo {hold}; }}
random_follower() {{ echo 2; }}
node_index() {{ case $1 in rb-a-1) echo 1 ;; rb-a-2) echo 2 ;; rb-a-3) echo 3 ;; *) return 1 ;; esac; }}
record_failure() {{ log "record_failure $1 | $2 | disposition=${{6:-open}}"; }}
job_mark_fault() {{ log "job_mark_fault $*"; }}
instances_json() {{ if [ -f "$evidence/.injected" ]; then cat "$evidence/after.json"; else cat "$evidence/listing.json"; fi; }}
gsh() {{ log "gsh $1"; printf '%s' {json.dumps(seen)}; }}
rel() {{
    log "rel $*"
    case "$*" in
        *"fault clear"*) {"return 1" if answers.get("clear") == "fail" else "return 0"} ;;
        *" nodes") echo '[{{"node_id": "rb-a-2", "state": "{nodes_state}"}}]' ;;
        *"fault "*) touch "$evidence/.injected"
                    for ended in {" ".join(answers.get("ended", [])) or "none"}; do
                        case " $* " in *" $ended "*)
                            echo "error: API error (status 400): {{\"error\":\"fault rejected: no running instances of $ended\"}}"
                            return 1 ;;
                        esac
                    done
                    {"echo 'Error: refused'; return 1" if answers.get("inject") == "refused" else 'cat "$evidence/inject.json"'} ;;
    esac
}}
{body}
"""
            result = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=60)
            jobs = (directory / "jobs" / "job-faults.jsonl")
            marks = jobs.read_text() if jobs.exists() else ""
            return log.read_text().splitlines(), result, marks

    def test_disk_io_throttles_the_writer_where_it_runs_and_reads_io_max(self):
        log, result, _ = self.run_slot("slot_smoker", seen="/sys/fs/cgroup/x/io.max:253:0 rbps=125000 wbps=125000")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("open_window smoker-disk-io 0 rb-a-2", log)
        self.assertIn("rel --output json fault disk-io soak-writer 1mbps --duration 60s --acknowledge --reason v02", log)
        self.assertIn("event --phase fault:smoker-disk-io --target rb-a-2 --exit 0 --command disk-io "
                      "--detail held 0 s --verdict ok", log)
        effect = next(line for line in log if line.startswith("event --phase effect:smoker-disk-io"))
        self.assertIn("--verdict ok", effect)
        self.assertIn("wbps=125000", effect)
        self.assertIn("rel fault clear soak-writer --namespace default", log)
        self.assertEqual(log[-1], "settle fault:smoker-disk-io 300 avoid=2")
        self.assertFalse([line for line in log if line.startswith("record_failure")])

    def test_an_unthrottled_disk_is_a_failure_on_probation(self):
        log, result, _ = self.run_slot("slot_smoker", seen="")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--verdict fail", next(line for line in log if line.startswith("event --phase effect:smoker-disk-io")))
        self.assertTrue(any(line.startswith("record_failure smoker-disk-io") and line.endswith("disposition=probation")
                            for line in log), log)

    def test_node_pressure_aims_at_a_follower_within_the_nodes_budget(self):
        log, result, _ = self.run_slot("smoker_index=1\nslot_smoker",
                                       seen="fault-7 cpu.max 80000 100000 memory.max 1400000000\nMemAvailable: 700000 kB")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("job_mark_fault 2 3:smoker-node-pressure", log)
        self.assertIn("rel --output json fault node-pressure rb-a-2 --cpu 40% --memory 70% --duration 60s "
                      "--acknowledge --reason v02", log)
        self.assertIn("--verdict ok", next(line for line in log if line.startswith("event --phase effect:smoker-node-pressure")))
        self.assertIn("rel fault clear 7 --node rb-a-2 --acknowledge", log)

    def test_the_pressure_budget_is_what_the_nodes_allow(self):
        body = (RELEASE / "qualify-sustained.sh").read_text()
        self.assertIn('"saturate_capacity"]', body)
        self.assertIn('"testing.max_node_pressure_cpu_percent=$smoker_pressure_cpu"', body)
        self.assertIn('"testing.max_node_pressure_memory_percent=$smoker_pressure_memory"', body)

    def test_node_kill_registers_the_restarts_it_may_cause_and_must_be_seen_to_fail(self):
        log, result, _ = self.run_slot("smoker_index=3\nslot_smoker", nodes_state="dead", hold=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        expects = [line.split()[-1] for line in log if line.startswith("check expect")]
        self.assertEqual(expects, ["frontend-1", "soak-writer-0"])
        self.assertIn("rel --output json fault node-kill rb-a-2 --duration 61s --acknowledge --reason v02", log)
        self.assertIn("rel --output json nodes", log)
        effect = next(line for line in log if line.startswith("event --phase effect:smoker-node-kill"))
        self.assertIn("--verdict ok --detail seen as rb-a-2 dead after", effect)
        self.assertIn("rel fault clear 7 --node rb-a-2 --acknowledge", log)
        self.assertEqual(log[-1], "settle fault:smoker-node-kill 300 avoid=2")

    def test_a_killed_node_never_seen_to_fail_is_a_failure_on_probation(self):
        log, result, _ = self.run_slot("smoker_index=3\nslot_smoker", nodes_state="alive", hold=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--verdict fail", next(line for line in log if line.startswith("event --phase effect:smoker-node-kill")))
        self.assertTrue(any("never seen other than alive" in line and line.endswith("disposition=probation")
                            for line in log), log)

    def test_a_drained_node_that_takes_a_new_instance_is_a_failure_on_probation(self):
        after = LISTING + [dict(id="frontend-9", app_name="frontend", node="rb-a-2", state="running")]
        log, result, _ = self.run_slot("smoker_index=2\nslot_smoker", hold=1,
                                       listing_after=after)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("rel --output json fault node-drain rb-a-2 --duration 61s --acknowledge --reason v02", log)
        effect = next(line for line in log if line.startswith("event --phase effect:smoker-node-drain"))
        self.assertIn("--verdict fail", effect)
        self.assertIn("frontend-9", effect)
        self.assertTrue(any(line.startswith("record_failure smoker-node-drain") for line in log), log)

    def test_a_drain_with_nothing_new_on_the_node_passes(self):
        after = LISTING + [dict(id="frontend-9", app_name="frontend", node="rb-a-1", state="running")]
        log, result, _ = self.run_slot("smoker_index=2\nslot_smoker", hold=1,
                                       listing_after=after)
        self.assertEqual(result.returncode, 0, result.stderr)
        effect = next(line for line in log if line.startswith("event --phase effect:smoker-node-drain"))
        self.assertIn("--verdict ok --detail no new instance on rb-a-2", effect)
        self.assertIn("elsewhere 1", effect)

    def test_a_hold_that_has_already_run_out_still_watches_once(self):
        # The hold ends at a whole second after the injection, so a clock tick between the two
        # once ended it before the first watch: "no listing" (flaked in make ci). Hold 0 always did.
        after = LISTING + [dict(id="frontend-9", app_name="frontend", node="rb-a-1", state="running")]
        log, result, _ = self.run_slot("smoker_index=2\nslot_smoker", hold=0, listing_after=after)
        self.assertEqual(result.returncode, 0, result.stderr)
        effect = next(line for line in log if line.startswith("event --phase effect:smoker-node-drain"))
        self.assertIn("--verdict ok --detail no new instance on rb-a-2", effect)
        self.assertNotIn("no listing", effect)

    def test_a_refused_injection_is_recorded_and_nothing_is_cleared(self):
        log, result, _ = self.run_slot("smoker_index=3\nslot_smoker", rel_answers=dict(inject="refused"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("event --phase fault:smoker-node-kill --target rb-a-2 --exit 1 --command node-kill "
                      "--detail held 0 s --verdict fail", log)
        self.assertTrue(any(line.startswith("record_failure smoker-node-kill | could not inject node-kill on rb-a-2: Error: refused")
                            and line.endswith("disposition=probation") for line in log), log)
        self.assertFalse([line for line in log if "fault clear" in line])
        self.assertEqual(log[-1], "settle fault:smoker-node-kill 300 avoid=2")

    def test_a_failed_clear_is_a_failure_on_probation(self):
        log, result, _ = self.run_slot("smoker_index=2\nslot_smoker", rel_answers=dict(clear="fail"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any(line.startswith("record_failure smoker-node-drain | could not clear") for line in log), log)

    def test_the_kinds_take_turns(self):
        log, result, _ = self.run_slot('for i in 0 1 2 3 4; do smoker_kind "$i" >> "$LOG"; job_fault_kind "$i" >> "$LOG"; done')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log, ["disk-io", "kill", "node-pressure", "pause", "node-drain", "kill", "node-kill", "pause",
                               "disk-io", "kill"])
        self.assertEqual(tuple(log[0::2][:4]), checker.SMOKER_KINDS)
        self.assertEqual(tuple(log[1::2][:2]), checker.JOB_FAULT_KINDS)

    def snapshot(self):
        previous = dict(batch_id=11, total=512, succeeded=40, failed=0, not_run=0, retried=0, queued=470, held=2,
                        active_commands=2, done=False)
        return dict(active=[dict(mode="shared-runc", profile="long", purpose="work", id=11, name="soak-c-11",
                                 previous=previous),
                            dict(mode="runc", profile="long", purpose="work", id=12, name="soak-c-12",
                                 previous=dict(previous, batch_id=12))])

    def test_a_job_kill_hits_two_attempts_and_tells_the_controller(self):
        log, result, marks = self.run_slot("slot_job_fault", snapshot=self.snapshot())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("open_window job-kill", log)
        self.assertIn("rel --output json fault kill soak-c-11 --count 2 --acknowledge --reason v02", log)
        self.assertIn("event --phase fault:job-kill --target soak-c-11 --exit 0 --command kill "
                      "--detail shared-runc run 11 --verdict ok", log)
        mark = json.loads(marks)
        self.assertEqual((mark["kind"], mark["run"], mark["id"], mark["mode"]), ("kill", "soak-c-11", 11, "shared-runc"))
        self.assertIn("rel fault clear soak-c-11", log)
        self.assertEqual(log[-1], "settle fault:job-kill 300 avoid=0")

    def test_a_job_pause_freezes_a_container_for_30_s(self):
        log, result, marks = self.run_slot("job_fault_index=1\nslot_job_fault", snapshot=self.snapshot())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("rel --output json fault pause soak-c-12 --duration 30s --acknowledge --reason v02", log)
        self.assertEqual(json.loads(marks)["kind"], "pause")

    def test_a_refused_job_fault_is_not_marked(self):
        log, result, marks = self.run_slot("slot_job_fault", snapshot=self.snapshot(), rel_answers=dict(inject="refused"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(marks, "")
        self.assertTrue(any(line.startswith("record_failure job-kill") and line.endswith("disposition=probation")
                            for line in log), log)

    def runc_runs(self):
        snapshot = self.snapshot()
        snapshot["active"].append(dict(snapshot["active"][1], id=13, name="soak-c-13"))
        return snapshot

    def test_a_job_fault_on_a_run_that_ended_moves_to_another_run(self):
        log, result, marks = self.run_slot("job_fault_index=1\nslot_job_fault", snapshot=self.runc_runs(),
                                           rel_answers=dict(ended=["soak-c-12"]))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([line for line in log if line.startswith("rel --output json fault")],
                         ["rel --output json fault pause soak-c-12 --duration 30s --acknowledge --reason v02",
                          "rel --output json fault pause soak-c-13 --duration 30s --acknowledge --reason v02"])
        self.assertIn("event --phase fault:job-pause --target soak-c-13 --exit 0 --command pause "
                      "--detail runc run 13 (soak-c-12 had no commands running) --verdict ok", log)
        self.assertEqual([json.loads(line)["run"] for line in marks.splitlines()], ["soak-c-13"])
        self.assertFalse([line for line in log if line.startswith("record_failure")])
        self.assertEqual(log.count("open_window job-pause"), 1)

    def test_a_job_fault_that_finds_every_run_it_tries_ended_is_skipped(self):
        log, result, marks = self.run_slot("job_fault_index=1\nslot_job_fault", snapshot=self.runc_runs(),
                                           rel_answers=dict(ended=["soak-c-11", "soak-c-12", "soak-c-13"]))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len([line for line in log if line.startswith("rel --output json fault")]), 3)
        self.assertIn("event --phase fault:job-pause --verdict skipped --detail every run it tried had no "
                      "commands running when the fault landed: soak-c-12 soak-c-13 soak-c-11", log)
        self.assertEqual(marks, "")
        self.assertFalse([line for line in log if line.startswith("record_failure")])

    def test_a_refusal_of_a_run_still_running_is_not_retried(self):
        log, result, marks = self.run_slot("job_fault_index=1\nslot_job_fault", snapshot=self.runc_runs(),
                                           rel_answers=dict(inject="refused"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len([line for line in log if line.startswith("rel --output json fault")]), 1)
        self.assertEqual(marks, "")
        self.assertTrue(any(line.startswith("record_failure job-pause") for line in log), log)

    def test_no_run_to_hit_skips_the_job_fault(self):
        log, result, marks = self.run_slot("slot_job_fault")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log, ["event --phase fault:job-kill --verdict skipped --detail no long work run had attempts running"])
        self.assertEqual(marks, "")


class Record(unittest.TestCase):
    """The record shows the new faults' failures and the job faults' accounting without failing on them."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.evidence = Path(self.temp.name)
        checker.save_state(self.evidence, {"nodes": NODES})
        test_sustained_check.quiet_slo_samples(self.evidence)
        (self.evidence / "metadata.json").write_text(json.dumps(dict(
            schedule="compressed", started_at=1_790_000_000, finished_at=1_790_001_200, duration_target=3600,
            cycles=4, soak_bun="not supplied: upgrade slots skipped")))

    def render(self):
        record = self.evidence / "out" / "record.md"
        with contextlib.redirect_stdout(io.StringIO()):
            code = checker.render(self.evidence, record)
        return code, record.read_text()

    def failure(self, number, disposition):
        directory = self.evidence / "failures" / str(number)
        directory.mkdir(parents=True)
        summary = dict(ts=1_790_000_100, check="smoker-node-drain", detail="placed on the drained rb-a-2: frontend-9",
                       slot="2:smoker", snapshot="", cause="open", action="open", disposition="open",
                       **{"class": "unclassified"})
        if disposition == "probation":
            summary.update({"class": "probation", "action": "recorded on probation", "disposition": "probation"})
        (directory / "summary.json").write_text(json.dumps(summary))

    def test_a_probation_failure_is_listed_and_fails_nothing(self):
        self.failure(1, "probation")
        code, text = self.render()
        self.assertEqual(code, 0, text)
        self.assertIn("| smoker-node-drain | placed on the drained rb-a-2: frontend-9 | probation |", text)
        self.assertIn("A failure of class `probation` is a new check's", text)

    def test_the_same_failure_open_fails_the_run(self):
        self.failure(1, "open")
        code, text = self.render()
        self.assertEqual(code, 1, text)

    def test_the_job_faults_line(self):
        report = dict(injected={"kill": 2, "pause": 2}, runs_checked=3, retries=4, unchecked=1, problems=[])
        lines = checker.job_fault_lines(report, dict(node_faults=True))
        self.assertEqual(lines, ["- Job faults (probation: recorded, not gated): 2 kill, 2 pause; 3 faulted runs "
                                 "checked task by task, retries caused by job faults 4; 1 hit a run that had already "
                                 "drained; every task accounted for exactly once"])
        report.update(problems=["shared-runc soak-c-11 (11): a kill left no retry: 3 retries, as before it"])
        lines = checker.job_fault_lines(report, dict(node_faults=True))
        self.assertEqual(lines[1], "  - shared-runc soak-c-11 (11): a kill left no retry: 3 retries, as before it")
        self.assertNotIn("exactly once", lines[0])
        self.assertEqual(checker.job_fault_lines(job_soak.job_fault_report({}), {}), [])


if __name__ == "__main__":
    unittest.main()
