"""The torture history's format, the soak's live log and the replay of old evidence (#3413)."""
import contextlib
import io
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import unittest

import council_history
import linearizability
import torture_handover as handover
import torture_history as history
import torture_history_convert as convert

HERE = Path(__file__).parent
PAGE = HERE.parents[1] / "docs" / "design" / "torture-history.md"
N1, N2, N3 = "node-1", "node-2", "node-3"


def lines(path):
    return [json.loads(line) for line in Path(path).read_text().splitlines()]


def named(events, event, **fields):
    return [entry for entry in events if entry["event"] == event
            and all(entry.get(key) == value for key, value in fields.items())]


class LiveLog(unittest.TestCase):
    """What the harness writes as it goes."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.log = self.directory / "history-live.jsonl"

    def ask(self, *arguments):
        return history.ask(self.log, N1, list(arguments))

    def test_a_deploy_is_a_call_then_a_return_with_what_each_app_should_become(self):
        manifest = self.directory / "app.toml"
        manifest.write_text('[app.web]\nimage = "busybox@sha256:1"\nreplicas = 2\n'
                            'env = { SOAK_GENERATION = "7", PASSWORD = "hunter2" }\n'
                            '[app.web.standby]\nmax_loss = "2m"\n[job.once]\nimage = "busybox"\n')
        token = self.ask("--output", "json", "apply", "--wait", "--timeout", "30s", "-f", str(manifest))
        history.answer(self.log, token, 0)
        call, answer = lines(self.log)
        self.assertEqual((call["event"], call["op"], call["node"], call["client"]), ("call", "deploy", N1, "soak"))
        app, = call["apps"]
        self.assertEqual((app["namespace"], app["app"], app["replicas"], app["version"], app["max_loss_s"]),
                         ("default", "web", 2, "7", 120))
        self.assertEqual(call["jobs"], ["default/once"])
        self.assertNotIn("hunter2", self.log.read_text())
        self.assertEqual((answer["event"], answer["id"], answer["outcome"], answer["claim"]),
                         ("return", call["id"], "ok", "ready"))
        self.assertLessEqual(call["mono"], answer["mono"])

    def test_an_apply_without_wait_claims_only_that_the_change_was_accepted(self):
        manifest = self.directory / "app.toml"
        manifest.write_text('[app.web]\nimage = "busybox"\n')
        history.answer(self.log, self.ask("apply", "-f", str(manifest)), 0)
        self.assertEqual(lines(self.log)[1]["claim"], "accepted")

    def test_a_command_that_failed_has_an_unknown_outcome_and_its_exit_status(self):
        token = self.ask("delete", "web", "--namespace", "team")
        history.answer(self.log, token, 124)
        call, answer = lines(self.log)
        self.assertEqual((call["op"], call["apps"]), ("delete", [{"namespace": "team", "app": "web"}]))
        self.assertEqual((answer["outcome"], answer["exit"]), ("unknown", 124))
        self.assertNotIn("claim", answer)

    def test_a_delete_claims_only_that_it_was_accepted(self):
        history.answer(self.log, self.ask("delete", "web"), 0)
        self.assertEqual(lines(self.log)[1]["claim"], "accepted")

    def test_a_field_with_no_value_is_left_out(self):
        self.ask("move", "web", "--replica", "0")
        self.assertNotIn("to", lines(self.log)[0])

    def test_the_other_changes_the_harness_makes_have_an_operation_each(self):
        for arguments, op, fields in (
                (("rollback", "web"), "rollback", {"apps": [{"namespace": "default", "app": "web"}]}),
                (("move", "default/web", "--replica", "0", "--to", N2), "move", {"to": N2, "replica": "0"}),
                (("addresses", "move", "front"), "config", {"name": "addresses/front"}),
                (("gitops", "disable"), "config", {"name": "gitops"}),
                (("token", "create", "--name", "ci", "--role", "deployer"), "config", {"name": "token/ci"}),
                (("drain", N3, "--no-wait"), "drain", {"to": N3}),
                (("uncordon", N3), "uncordon", {"to": N3}),
                (("secret", "rotate"), "config", {"name": "secret/rotate"})):
            with self.subTest(arguments=arguments):
                self.log.write_text("")
                self.assertTrue(self.ask(*arguments))
                call, = lines(self.log)
                self.assertEqual(call["op"], op)
                for key, value in fields.items():
                    self.assertEqual(call[key], value)

    def test_policies_alone_are_a_config_change(self):
        manifest = self.directory / "policies.toml"
        manifest.write_text('[policy.pinned]\ndeny = "true"\n')
        self.ask("apply", "-f", str(manifest))
        call, = lines(self.log)
        self.assertEqual((call["op"], call["name"], call["entries"]), ("config", "policies", ["pinned"]))

    def test_a_read_records_nothing(self):
        for arguments in (("--output", "json", "nodes"), ("logs", "web"), ("move", "status"), ("drain", "status", N1),
                          ("secret", "pubkey"), ("secret", "encrypt", "--value-file", "x"), ("addresses",),
                          ("exec", "web", "cat", "/data"), ("fault", "list")):
            with self.subTest(arguments=arguments):
                self.assertEqual(self.ask(*arguments), "")
        self.assertFalse(self.log.exists())

    def test_an_injected_fault_starts_and_its_clear_ends_it(self):
        token = self.ask("fault", "delay", "web", "200ms", "--duration", "60s", "--acknowledge", "--reason", "v02")
        history.answer(self.log, token, 0)
        history.answer(self.log, self.ask("fault", "clear"), 0)
        start, active, clear, end = lines(self.log)
        self.assertEqual([entry["event"] for entry in (start, active, clear, end)],
                         ["fault_start", "fault_active", "fault_clear", "fault_end"])
        self.assertEqual({entry["id"] for entry in (start, active, clear, end)}, {start["id"]})
        self.assertEqual((start["kind"], start["app"], start["lasts_ms"]), ("app_delay", "default/web", 60000))
        self.assertEqual(active["outcome"], "ok")
        self.assertEqual(self.ask("fault", "clear"), "", "nothing is left to clear")

    def test_a_clear_of_one_app_leaves_other_faults_open(self):
        for app in ("web", "db"):
            history.answer(self.log, self.ask("fault", "pause", app, "--duration", "30s"), 0)
        history.answer(self.log, self.ask("fault", "clear", "db", "--namespace", "default"), 0)
        start, = named(lines(self.log), "fault_start", app="default/db")
        self.assertEqual([entry["id"] for entry in named(lines(self.log), "fault_end")], [start["id"]])

    def test_a_killed_app_is_over_and_a_later_clear_leaves_it_alone(self):
        history.answer(self.log, self.ask("fault", "kill", "web", "--count", "1"), 0)
        self.assertEqual([entry["event"] for entry in lines(self.log)], ["fault_start", "fault_active", "fault_end"])
        self.assertEqual(self.ask("fault", "clear"), "")

    def test_a_clear_by_id_ends_only_the_fault_of_the_node_it_names(self):
        for node in (N1, N2):
            history.answer(self.log, self.ask("fault", "node-pressure", node), 0)
        history.answer(self.log, self.ask("fault", "clear", "17", "--node", N2, "--acknowledge"), 0)
        start, = named(lines(self.log), "fault_start", nodes=[N2])
        self.assertEqual([entry["id"] for entry in named(lines(self.log), "fault_end")], [start["id"]])

    def test_an_answer_can_be_written_down_later_than_it_came(self):
        history.answer(self.log, self.ask("delete", "web"), 0, at_ms=1234)
        answer = lines(self.log)[1]
        self.assertEqual(answer["wall_ms"], 1234)
        self.assertNotIn("mono", answer)

    def test_a_fault_command_that_failed_leaves_the_injection_unknown(self):
        history.answer(self.log, self.ask("fault", "kill", "web", "--count", "1"), 1)
        self.assertEqual(lines(self.log)[1]["outcome"], "unknown")

    def test_a_fault_on_a_node_names_the_node(self):
        self.ask("--output", "json", "fault", "node-kill", N2, "--duration", "90s")
        start, = lines(self.log)
        self.assertEqual((start["kind"], start["nodes"]), ("node_isolated", [N2]))

    def test_the_command_line_writes_the_same_lines(self):
        def run(*arguments):
            return subprocess.run([sys.executable, str(HERE / "torture_history.py"), *arguments], check=True,
                                  stdout=subprocess.PIPE, text=True, stdin=subprocess.DEVNULL).stdout.strip()
        fault = run("fault", str(self.log), "start", "--kind", "power_off", "--node", N1)
        for step in ("active", "clear", "end"):
            run("fault", str(self.log), step, "--id", fault)
        token = run("call", str(self.log), "--op", "upgrade", "--node", N1, "--field", "to=1.2.3")
        run("answer", str(self.log), token, "0")
        self.assertEqual([entry["event"] for entry in lines(self.log)],
                         ["fault_start", "fault_active", "fault_clear", "fault_end", "call", "return"])
        self.assertEqual(lines(self.log)[4]["to"], "1.2.3")

    def test_every_live_line_is_valid(self):
        self.test_an_injected_fault_starts_and_its_clear_ends_it()
        self.assertEqual(history.problems(lines(self.log)), [])


class JobLog(unittest.TestCase):
    """The job controller's requests, noted without changing them."""

    BODY = {"name": "soak-1", "request_id": "x:1", "definition": {
        "template": {"env": {"SOAK_AUDIT_TOKEN": "hunter2"}}, "tasks": {"count": 8, "max_attempts": 10},
        "replay_unknown": True}}

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "history-live.jsonl"
        self.log = history.JobLog(self.path)

    def sent(self, answer):
        def send(method, path, body=None, raw=False):
            if isinstance(answer, Exception):
                raise answer
            return answer
        return self.log.wrap(send)

    def test_an_admitted_job_is_a_call_and_a_return_and_its_answer_is_passed_on(self):
        self.assertEqual(self.sent({"batch_id": 4})("POST", "/v1/jobs/runs", self.BODY), {"batch_id": 4})
        self.sent({})("POST", "/v1/batch/4/cancel")
        self.sent({})("POST", "/v1/jobs/runs/4/replay", {"node": N1})
        job, answer, cancel, _, replay, _ = lines(self.path)
        self.assertEqual((job["op"], job["run"], job["request"], job["tasks"], job["max_attempts"], job["replay_unknown"]),
                         ("job", "soak-1", "x:1", 8, 10, True))
        self.assertEqual((answer["outcome"], answer["claim"], answer["source"]), ("ok", "accepted", "jobs"))
        self.assertEqual((cancel["op"], cancel["run"]), ("cancel", "soak-1"))
        self.assertEqual((replay["op"], replay["to"]), ("replay", N1))
        self.assertNotIn("hunter2", self.path.read_text())
        self.assertEqual(history.problems(lines(self.path)), [])

    def test_no_answer_is_unknown_and_a_refusal_carries_its_status(self):
        for error, outcome, status in ((RuntimeError("no candidate API answered"), "unknown", None),
                                       (ValueError("candidate API refused POST /v1/jobs/runs (HTTP 422)"), "refused", 422)):
            with self.subTest(outcome), self.assertRaises(type(error)):
                self.path.write_text("")
                self.sent(error)("POST", "/v1/jobs/runs", self.BODY)
            answer = lines(self.path)[1]
            self.assertEqual((answer["outcome"], answer.get("status")), (outcome, status))

    def test_a_refusal_after_another_node_was_tried_is_unknown(self):
        for code in (422, 404):
            with self.subTest(code), self.assertRaises(ValueError):
                self.path.write_text("")
                error = ValueError(f"candidate API refused POST /v1/batch/4/cancel (HTTP {code})")
                error.tried = [N1]
                self.sent(error)("POST", "/v1/batch/4/cancel")
            answer = lines(self.path)[1]
            self.assertEqual((answer["outcome"], answer["status"]), ("unknown", code))

    def test_a_job_says_what_it_was_for_and_leaves_out_what_is_not_known(self):
        self.log.intents = lambda: [{"id": None, "name": "soak-1", "purpose": "failure"}]
        self.sent({"batch_id": 4})("POST", "/v1/jobs/runs", dict(self.BODY, definition={}))
        job = lines(self.path)[0]
        self.assertEqual(job["purpose"], "failure")
        self.assertFalse([key for key, value in job.items() if value is None])

    def test_a_restarted_controller_still_knows_its_runs_by_name(self):
        self.log.intents = lambda: [{"id": 4, "name": "soak-1", "purpose": "work"}]
        self.sent({})("POST", "/v1/batch/4/cancel")
        self.sent({"batches": [{"batch_id": 9, "name": "cron-1"}]})("GET", "/v1/batch/summaries")
        self.sent({})("POST", "/v1/jobs/runs/9/replay", {"node": N1})
        self.assertEqual([entry["run"] for entry in named(lines(self.path), "call")], ["soak-1", "cron-1"])

    def test_a_summary_without_a_value_leaves_it_out(self):
        self.sent({"batch_id": 4, "name": "soak-1", "done": True})("GET", "/v1/batch/4")
        self.assertNotIn("waiting", lines(self.path)[0])
        self.assertNotIn("succeeded", lines(self.path)[0])

    def test_nothing_that_goes_wrong_in_the_recorder_reaches_the_campaign(self):
        def broken(*_, **__):
            raise KeyError("recorder")
        self.log.asked = self.log.answered = broken
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(self.sent({"batch_id": 4})("POST", "/v1/jobs/runs", self.BODY), {"batch_id": 4})
            self.log = history.JobLog(self.path)
            for body, answer in (({"definition": 7}, {}), ([], {}), (self.BODY, {"batch_id": []})):
                self.assertEqual(self.sent(answer)("POST", "/v1/jobs/runs", body), answer)
            self.assertEqual(self.log.effects(lambda run: object)("soak-1"), object)
        errors = Path(str(self.path) + ".err").read_text().splitlines()
        self.assertGreaterEqual(len(errors), 5)
        self.assertTrue(all(line.startswith(history.ERROR) for line in errors))

    def test_a_finished_run_is_observed_once_and_a_running_one_is_not(self):
        summary = {"batch_id": 4, "name": "soak-1", "total": 8, "succeeded": 8, "failed": 0, "not_run": 0, "retried": 0,
                   "unknown_owners": [], "done": False}
        self.sent(summary)("GET", "/v1/batch/4")
        self.assertFalse(self.path.exists())
        for _ in range(2):
            self.sent(dict(summary, done=True))("GET", "/v1/batch/4")
        seen, = lines(self.path)
        self.assertEqual((seen["what"], seen["run"], seen["succeeded"], seen["finished"]), ("job_run", "soak-1", 8, True))

    def test_the_starts_kept_outside_the_cluster_are_observed(self):
        read = self.log.effects(lambda run: [[[0, 1], [1, 2]], [], []])
        self.assertEqual(read("soak-1"), [[[0, 1], [1, 2]], [], []])
        seen, = lines(self.path)
        self.assertEqual((seen["what"], seen["run"], seen["starts"]), ("job_effects", "soak-1", [[[0, 1], [1, 2]], [], []]))
        self.assertEqual(history.problems([seen]), [])

    def test_a_log_that_cannot_be_written_never_fails_a_request(self):
        self.log = history.JobLog(self.path.parent / "missing" / "log")
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(self.sent({"batch_id": 4})("POST", "/v1/jobs/runs", self.BODY), {"batch_id": 4})


class Hooks(unittest.TestCase):
    """The soak's shell side: sustained/history.sh and the functions that call it."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.log = self.directory / "history-live.jsonl"

    @staticmethod
    def function(name):
        source = (HERE / "qualify-sustained.sh").read_text()
        return re.search(rf"^{name}\(\) \{{(?: .*\}}$|\n.*?^\}}$)", source, re.M | re.S if f"\n{name}() {{\n" in source else re.M)[0]

    def shell(self, script, log=True):
        prelude = f"""set -euo pipefail
history_tool={HERE}/torture_history.py history_converter={HERE}/torture_history_convert.py
history_log={self.log if log else ''} evidence={self.directory} ca=ca api_port=1 rel_budget=5 power_log_dir={self.directory}
vm=('' {N1} {N2} {N3}) down=(0 0 0 0) relish=relish limactl=limactl history_power=('' '' '' '') tier=fast
echo secret-token > "$evidence/.token"
with_timeout() {{ shift; "$@"; }}
relish() {{ echo "ran $*"; return "${{status:-0}}"; }}
limactl() {{ return "${{status:-0}}"; }}
job_mark_fault() {{ :; }}; keep_host_logs() {{ :; }}; check() {{ :; }}; push_current_pair() {{ :; }}
. {HERE}/sustained/history.sh
. {HERE}/sustained/power.sh
"""
        return subprocess.run(["/bin/bash", "-c", prelude + script], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def test_a_relish_command_keeps_its_output_and_status_and_is_recorded(self):
        result = self.shell(self.function("rel_on") + "\nstatus=3; rel_on 2 delete web || echo \"status $?\"")
        self.assertEqual(result.stderr, "")
        self.assertRegex(result.stdout, r"^ran --endpoint .* delete web\nstatus 3\n$")
        call, answer = lines(self.log)
        self.assertEqual((call["op"], call["node"], answer["outcome"], answer["exit"]), ("delete", N2, "unknown", 3))
        self.assertNotIn("secret-token", self.log.read_text())

    def test_options_before_the_command_are_no_obstacle(self):
        self.shell(self.function("rel_on") + "\nrel_on 1 --output json fault delay web 1ms --duration 9s; rel_on 1 test --yes")
        self.assertEqual([entry["event"] for entry in lines(self.log)], ["fault_start", "fault_active", "call", "return"])

    def test_a_read_starts_no_python(self):
        result = self.shell(self.function("rel_on") + """
python3() { echo started; }
rel_on 1 --output json nodes; rel_on 1 --output json drain status node-2; rel_on 1 exec web cat apply""")
        self.assertNotIn("started", result.stdout)
        self.assertFalse(self.log.exists())

    def test_a_recorder_that_hangs_is_stopped(self):
        hanging = self.directory / "hang.py"
        hanging.write_text("import time\ntime.sleep(60)\n")
        began = time.monotonic()
        result = self.shell(self.function("with_timeout") + "\n" + self.function("rel_on")
                            + f"\nhistory_limit=1; history_tool={hanging}; relish=/bin/echo; rel_on 1 delete web")
        self.assertLess(time.monotonic() - began, 20)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(history.ERROR, Path(str(self.log) + ".err").read_text())

    def test_a_broken_recorder_changes_nothing(self):
        result = self.shell(self.function("rel_on") + "\nhistory_tool=/nonexistent; rel_on 1 delete web")
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertRegex(result.stdout, r"^ran .* delete web\n$")

    def test_a_power_cut_is_recorded_from_just_before_it_to_the_node_answering(self):
        hooks = "\n".join(self.function(name) for name in ("power_before_off", "power_after_off", "power_before_on",
                                                           "power_after_on"))
        result = self.shell(hooks + "\npower_off 3; power_on 3; power_off 2; status=1; power_on 2 || true")
        self.assertEqual(result.stderr, "")
        events = lines(self.log)
        self.assertEqual([entry["event"] for entry in events],
                         ["fault_start", "fault_active", "fault_clear", "fault_end",
                          "fault_start", "fault_active", "fault_clear"])
        self.assertEqual((events[0]["kind"], events[0]["nodes"]), ("power_off", [N3]))

    def test_the_power_functions_work_without_the_history_hooks(self):
        result = self.shell("power_before_off() { :; }; power_after_on() { echo on; }; power_off 1; power_on 1", log=False)
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, "on\n", ""))

    def test_a_kill_is_recorded_as_over_once_it_has_happened(self):
        result = self.shell(self.function("kill_bun") + "\ngsh() { :; }; kill_bun 1")
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertEqual([entry["event"] for entry in lines(self.log)], ["fault_start", "fault_active", "fault_end"])

    def test_a_kill_that_failed_keeps_its_status_and_is_unknown(self):
        result = self.shell(self.function("kill_bun") + "\ngsh() { return 9; }; kill_bun 1 || echo \"status $?\"")
        self.assertEqual(result.stdout, "status 9\n")
        self.assertEqual([entry.get("outcome") for entry in lines(self.log)], [None, "unknown"])

    def test_writing_the_history_never_fails_the_soak(self):
        result = self.shell("evidence=/nonexistent; history_write; echo $?")
        self.assertEqual(result.stdout, "0\n")

    def test_the_soak_writes_its_record_before_the_history(self):
        finish = self.function("finish")
        self.assertLess(finish.index("check render"), finish.index("history_write"))
        self.assertLess(finish.index("record: %s"), finish.index("history_write"))

    def test_the_rolling_update_is_noted_outside_the_time_it_measures(self):
        rollout = self.function("slo_rollout")
        self.assertLess(rollout.index("history_ask"), rollout.index("started=$(now_ms)"))
        self.assertIn("history_off=1 rel apply", rollout)
        self.assertLess(rollout.index("ms=$(( $(now_ms) - applied ))"), rollout.rindex("history_answer"))


class Council(unittest.TestCase):
    """The council client's lines keep working inside the wider history."""

    LEASE = [
        {"event": "call", "id": 1, "client": 1, "op": "grant", "namespace": "a", "lease": None, "ttl_ms": 300000,
         "node": N1, "mono": 1.0, "wall_ms": 1000},
        {"event": "return", "id": 1, "outcome": "ok", "lease": "L1", "expires_at_unix_ms": 301000, "cleaning": False,
         "status": 201, "mono": 1.1, "wall_ms": 1100},
        {"event": "call", "id": 2, "client": 2, "op": "grant", "namespace": "a", "lease": None, "ttl_ms": 300000,
         "node": N2, "mono": 2.0, "wall_ms": 2000},
        {"event": "return", "id": 2, "outcome": "ok", "lease": "L2", "expires_at_unix_ms": 302000, "cleaning": False,
         "status": 201, "mono": 2.1, "wall_ms": 2100}]
    OTHERS = [
        {"event": "call", "id": "h-1", "client": "soak", "op": "deploy", "apps": [], "node": N1, "wall_ms": 1500},
        {"event": "return", "id": "h-1", "outcome": "ok", "wall_ms": 1600},
        {"event": "fault_start", "id": "f-1", "kind": "power_off", "nodes": [N1], "wall_ms": 1700},
        {"event": "observe", "what": "members", "wall_ms": 1800, "members": []}]

    def test_the_linearizability_check_reads_a_merged_history_as_it_reads_the_councils_own(self):
        alone = linearizability.operations_from_events(self.LEASE)
        self.assertEqual(linearizability.operations_from_events(self.LEASE + self.OTHERS), alone)
        self.assertEqual(linearizability.operations_from_events(self.OTHERS), [])

    def test_the_councils_lines_are_valid(self):
        self.assertEqual(history.problems(self.LEASE), [])

    def test_the_recorder_can_append_to_a_file_with_other_lines(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "history.jsonl"
            path.write_text("".join(json.dumps(entry) + "\n" for entry in self.LEASE + self.OTHERS))
            recorder = council_history.Recorder(path)
            self.assertEqual(recorder.next_id, 3)
            recorder.close()


class Evidence:
    """A small soak evidence directory, written file by file."""

    def __init__(self, directory):
        self.path = Path(directory)
        self.put("metadata.json", {"tier": "fast", "schedule": "compressed", "started_at": 1000, "finished_at": 9000,
                                   "versions": "v0.4.2 x3", "evidence": "`/home/someone/ev`"})
        self.put("state.json", {"nodes": [N1, N2, N3]})
        self.put("choices.json", {"seed": 7, "draws": 3})

    def put(self, name, value):
        path = self.path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(value if isinstance(value, str) else json.dumps(value))

    def rows(self, name, *rows):
        self.put(name, "".join(json.dumps(row) + "\n" for row in rows))

    def snapshot(self, name, ts, collected, **files):
        self.put(f"snapshots/{name}/meta.json", {"ts": ts, "kind": "heavy", "slot": "", "collected": collected})
        for file, value in files.items():
            self.put(f"snapshots/{name}/" + file.replace("__", "-").replace("_DOT_", "."), value)

    def convert(self):
        out = self.path / "history.jsonl"
        convert.convert(self.path, out)
        return lines(out)


class Replay(unittest.TestCase):
    """History written afterwards, from what a soak kept."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.evidence = Evidence(directory.name)

    def converted(self):
        events = self.evidence.convert()
        self.assertEqual(history.problems(events), [])
        return events

    def test_the_first_line_says_what_ran_and_what_nobody_recorded_and_the_last_counts_the_lines(self):
        events = self.converted()
        run, end = events[0], events[-1]
        self.assertEqual((run["event"], run["format"], run["tier"], run["seed"], run["nodes"], run["version"]),
                         ("run", history.FORMAT, "fast", 7, [N1, N2, N3], "v0.4.2 x3"))
        self.assertEqual((run["started_ms"], run["finished_ms"], run["live"]), (1000000, 9000000, False))
        self.assertTrue(run["missing"])
        self.assertNotIn("someone", json.dumps(run))
        self.assertEqual((end["event"], end["lines"]), ("end", len(events)))

    def test_the_councils_lines_are_carried_over_as_they_are(self):
        self.evidence.rows("council-history.jsonl", *Council.LEASE)
        self.assertEqual([entry for entry in self.converted() if "source" not in entry], Council.LEASE)

    def test_a_power_cut_is_bounded_by_the_moments_the_harness_noted(self):
        self.evidence.rows("events.jsonl",
                           {"phase": "fault:power-off", "target": N2, "ts": 2002},
                           {"phase": "fault:power-off", "settle_seconds": 30, "ts": 2100, "verdict": "settled"})
        self.evidence.put("snapshots/power-off-2-2001.log", "")
        self.evidence.put("snapshots/power-on-2-2050.log", "")
        events = self.converted()
        moments = {entry["event"]: entry["wall_ms"] for entry in events if entry["event"].startswith("fault_")}
        self.assertEqual(moments, {"fault_start": 2001000, "fault_active": 2002000, "fault_clear": 2050000,
                                   "fault_end": 2070000})
        start, = named(events, "fault_start")
        self.assertEqual((start["kind"], start["nodes"], start["resolution_ms"]), ("power_off", [N2], 1000))

    def test_a_node_that_never_came_back_has_no_fault_end(self):
        self.evidence.rows("events.jsonl",
                           {"phase": "fault:power-off", "target": N2, "ts": 2002},
                           {"phase": "fault:power-off", "target": N2, "ts": 2060, "verdict": "fail",
                            "detail": "relish local start failed"},
                           {"phase": "fault:power-off", "settle_seconds": 40, "ts": 2100, "verdict": "fail"})
        self.evidence.put("snapshots/power-off-2-2001.log", "")
        self.evidence.put("snapshots/power-on-2-2050.log", "")
        self.assertEqual(named(self.converted(), "fault_end"), [])

    def test_quorum_loss_is_one_fault_for_each_node(self):
        self.evidence.rows("events.jsonl", {"phase": "special:quorum-loss", "ts": 3003},
                           {"phase": "special:quorum-loss", "settle_seconds": 50, "ts": 3200, "verdict": "settled"})
        for name in ("power-off-2-3000", "power-off-3-3002", "power-on-2-3063", "power-on-3-3100"):
            self.evidence.put(f"snapshots/{name}.log", "")
        self.assertEqual([entry["nodes"] for entry in named(self.converted(), "fault_start", kind="power_off")],
                         [[N2], [N3]])

    def test_a_kill_is_over_at_once_and_its_start_comes_from_the_mark_before_it(self):
        self.evidence.rows("events.jsonl", {"phase": "fault:bun-kill-leader", "target": N1, "ts": 1505},
                           {"phase": "fault:bun-kill-leader", "settle_seconds": 20, "ts": 1530, "verdict": "settled"})
        self.evidence.rows("jobs/faults.jsonl", {"ts": 1504, "target": N1, "kind": "0:leader-kill", "runs": []})
        events = self.converted()
        start, = named(events, "fault_start")
        self.assertEqual((start["kind"], start["wall_ms"], start["lasts_ms"]), ("control_kill", 1504000, 0))
        self.assertEqual(named(events, "fault_end")[0]["wall_ms"], 1505000)

    def test_a_fault_with_no_noted_start_began_after_the_recovery_before_it(self):
        self.evidence.rows("events.jsonl", {"phase": "fault:chaos-kill", "settle_seconds": 5, "ts": 1400},
                           {"phase": "fault:chaos-delay", "ts": 1505})
        self.assertEqual(named(self.converted(), "fault_start")[0]["wall_ms"], 1400000)

    def test_a_fault_that_was_not_injected_for_certain_says_so(self):
        self.evidence.rows("events.jsonl", {"phase": "fault:chaos-delay", "exit": 1, "ts": 1505, "verdict": "fail"})
        self.assertEqual(named(self.converted(), "fault_active")[0]["outcome"], "unknown")

    def test_rolling_updates_and_upgrades_become_calls_and_returns(self):
        self.evidence.rows("events.jsonl",
                           {"phase": "slo:rollout", "ts": 1600, "verdict": "ok",
                            "detail": "generation 4: apply 150 ms, ready 30000 ms, starts 1 2 3"},
                           {"phase": "upgrade:upgrade", "ts": 1900, "duration": 90, "verdict": "ok",
                            "detail": "0.4.3 0.4.3 0.4.3 "})
        self.evidence.rows("ingress/actions.jsonl",
                           {"kind": "bg-switch", "id": "c1-bg", "start": 1700, "end": 1720, "outcome": "failed",
                            "to": "g2-bad", "direction": "forward"})
        events = self.converted()
        deploy, = [entry for entry in named(events, "call", op="deploy") if entry["apps"][0]["app"] == "soak-slo"]
        answer, = named(events, "return", id=deploy["id"])
        self.assertLessEqual(deploy["wall_ms"], 1600000 - 30150)
        self.assertEqual((deploy["apps"][0]["version"], answer["outcome"], answer["wall_ms"]), ("4", "ok", 1600000))
        switch, = [entry for entry in named(events, "call", op="deploy") if entry["apps"][0]["app"] == "soak-bluegreen"]
        self.assertEqual(named(events, "return", id=switch["id"])[0]["outcome"], "unknown")
        upgrade, = named(events, "call", op="upgrade")
        self.assertEqual((upgrade["to"], upgrade["wall_ms"]), ("0.4.3", 1810000))

    def test_the_live_log_replaces_what_would_have_been_worked_out(self):
        self.evidence.rows("history-live.jsonl",
                           {"event": "fault_start", "id": "f-1", "kind": "control_kill", "nodes": [N1], "lasts_ms": 0,
                            "source": "soak", "wall_ms": 1504123, "mono": 5.0})
        self.evidence.rows("events.jsonl", {"phase": "fault:bun-kill-leader", "target": N1, "ts": 1505},
                           {"phase": "slo:rollout", "ts": 1600, "verdict": "ok",
                            "detail": "generation 4: apply 150 ms, ready 30000 ms, starts 1 2 3"})
        events = self.converted()
        self.assertTrue(events[0]["live"])
        self.assertEqual([entry["id"] for entry in named(events, "fault_start")], ["f-1"])
        self.assertEqual(named(events, "call"), [])

    def test_a_check_becomes_observations_in_the_order_they_were_made(self):
        self.evidence.snapshot(
            "a-heavy-1", 2000, 2010,
            nodes_DOT_json=[{"node_id": N1, "state": "alive", "is_leader": True, "is_council": True, "version": "v1"}],
            status_DOT_json=[{"node": N1, "id": "default__web-0", "app_name": "web", "namespace": "default",
                              "state": "ready", "restart_count": 2, "pid": 9, "age_seconds": 30, "image": "i"}],
            writer__log_DOT_txt="ACK 41\nACK 42\n", writer__resumes_DOT_txt="0\n17\n",
            writer__file_DOT_txt="MAX 44\nLAST 43\nMISSING 1 first 12\n",
            redis__log_DOT_txt="INCR 7\n", redis__regressions_DOT_txt="9 8\n",
            policies_DOT_json={"policies": {"b": {}, "a": {}}, "generation": 3},
            http_DOT_txt="503 0.004\n")
        events = self.converted()
        observed = [entry for entry in events if entry["event"] == "observe"]
        self.assertTrue(all((entry["began_wall_ms"], entry["wall_ms"], entry["check"]) == (2000000, 2010000, "a-heavy-1")
                            for entry in observed))
        steps = {entry["what"] + entry.get("ledger", ""): entry["step"] for entry in observed}
        self.assertLess(steps["acknowledgedsoak-writer"], steps["ledgersoak-writer"])
        members, = named(events, "observe", what="members")
        self.assertEqual(members["members"], [{"node": N1, "state": "alive", "leader": True, "voter": True, "version": "v1"}])
        instances, = named(events, "observe", what="instances")
        self.assertEqual(instances["instances"][0], {"namespace": "default", "app": "web", "instance": "default__web-0",
                                                     "node": N1, "state": "ready", "restarts": 2, "pid": 9, "age_s": 30,
                                                     "image": "i"})
        acknowledged, = named(events, "observe", what="acknowledged", ledger="soak-writer")
        self.assertEqual(acknowledged["highest"], 42)
        ledgers = named(events, "observe", what="ledger", ledger="soak-writer")
        self.assertEqual(ledgers[0]["resumed_at"], [0, 17])
        self.assertEqual((ledgers[1]["highest"], ledgers[1]["lines"], ledgers[1]["missing"], ledgers[1]["repeats"]),
                         (44, 43, 1, 0))
        self.assertEqual(named(events, "observe", what="ledger", ledger="soak-redis")[0]["steps_back"], [[9, 8]])
        self.assertEqual(named(events, "observe", what="config")[0]["entries"], ["a", "b"])
        request, = named(events, "observe", what="request")
        self.assertEqual((request["status"], request["ok"], request["took_ms"]), (503, False, 4))

    def test_what_the_source_does_not_say_is_left_out(self):
        self.evidence.snapshot(
            "a-heavy-1", 2000, 2010, nodes_DOT_json=[{"node_id": N1, "state": "alive"}],
            jobs_DOT_json={"active": [{"name": "soak-x", "id": 5, "created": 1, "observed_at": 1500, "previous": {}}]},
            ingress__probe_DOT_json={"started": 1000.0, "updated": 1900.0, "bg": {"polls": 9}})
        events = self.converted()
        self.assertEqual(named(events, "observe", what="members")[0]["members"], [{"node": N1, "state": "alive"}])
        job, = named(events, "observe", what="job_run")
        self.assertFalse({"finished", "waiting", "succeeded"} & set(job))
        total, = named(events, "observe", what="requests_total")
        self.assertEqual(total["sent"], 9)
        self.assertFalse({"ok", "failed"} & set(total))

    def test_the_first_line_out_of_place_in_a_ledger_is_kept(self):
        self.evidence.snapshot("a-heavy-1", 2000, 2010, writer__file_DOT_txt="BAD 3: x7\nMAX 4\nLAST 4\n",
                               failover__ledger_DOT_txt="LINES 9 TORN 0 GAPS 1 DUPS 0\nBAD 6:5->8\n")
        self.evidence.snapshot("a-heavy-2", 2100, 2110, writer__file_DOT_txt="MAX 4\nLAST 4\n")
        found = named(self.converted(), "observe", what="ledger")
        self.assertEqual([(entry["first_misplaced"], entry.get("misplaced_text")) for entry in found],
                         [(3, "x7"), (6, "8"), (0, None)])

    def test_recorder_errors_are_counted_in_what_is_missing(self):
        self.evidence.rows("history-live.jsonl", {"event": "fault_start", "id": "f", "kind": "power_off", "source": "soak",
                                                  "wall_ms": 1})
        self.evidence.put("history-live.jsonl.err", f"Traceback\n{history.ERROR} ask failed\n{history.ERROR} x\n")
        self.assertIn("2 recorder errors", " ".join(self.converted()[0]["missing"]))
        self.evidence.put("history-live.jsonl.err", "")
        self.assertNotIn("recorder error", " ".join(self.converted()[0]["missing"]))

    def test_a_check_that_never_finished_is_left_out_and_counted(self):
        self.evidence.put("snapshots/a-heavy-1/meta.json", {"ts": 2000, "kind": "heavy"})
        self.evidence.put("snapshots/a-heavy-1/writer-log.txt", "ACK 4\n")
        events = self.converted()
        self.assertEqual(named(events, "observe"), [])
        self.assertIn("1 check", " ".join(events[0]["missing"]))

    def test_a_failover_keeps_both_ledgers_and_what_the_cluster_said_of_it(self):
        self.evidence.rows("events.jsonl", {"phase": "fault:failover-power-off", "target": N1, "ts": 5002},
                           {"phase": "fault:failover-power-off", "settle_seconds": 9, "ts": 5500, "verdict": "settled"},
                           {"phase": "feature:failover:failover", "ts": 5501, "verdict": "ok"})
        self.evidence.put("snapshots/power-off-1-5001.log", "")
        self.evidence.put("snapshots/power-on-1-5300.log", "")
        self.evidence.rows("failover/slots.jsonl", {
            "t": 5000, "cut_at": 5002, "from": N1, "to": N3, "pre": {"seq": 20, "t": 4999}, "serving_after": 200,
            "boots": {N1: "boot-a", N1 + "+": "boot-b", N3: "boot-c"},
            "ledger": "RUN r1 boot-a 1 18 4900 4970 18\nRUN r2 boot-c 19 25 5190 5196 7\nLINES 25 TORN 0 GAPS 0 DUPS 0",
            "tombstones": {"/v/old": "RUN r1 boot-a 1 21 4900 5000 21\nLINES 21 TORN 1 GAPS 0 DUPS 0\n"},
            "move": {"source": N1, "target": N3, "phase": "completed", "requested_at_unix_ms": 5120000,
                     "replica": {"app": {"name": "soak-standby", "namespace": "default"}},
                     "failover": {"automatic": True, "max_loss_ms": 120000, "loss_bound_ms": 77000,
                                  "cut": {"taken_at_unix_ms": 4970000}}}})
        events = self.converted()
        live, = named(events, "observe", what="ledger", node=N3)
        self.assertEqual((live["copy"], live["highest"], live["began_wall_ms"], live["wall_ms"]),
                         ("live", 25, 5202000, 5300000))
        self.assertEqual(live["sessions"][1], {"writer": "r2", "boot": "boot-c", "first": 19, "last": 25, "lines": 7,
                                               "first_node_s": 5190, "last_node_s": 5196})
        aside, = named(events, "observe", what="ledger", copy="kept_aside")
        self.assertEqual((aside["node"], aside["highest"], aside["torn"]), (N1, 21, 1))
        said, = named(events, "observe", what="failover")
        self.assertEqual((said["app"], said["from"], said["to"], said["max_loss_s"], said["said_loss_ms"]),
                         ("default/soak-standby", N1, N3, 120, 77000))
        self.assertEqual({entry["boot"] for entry in named(events, "observe", what="node_process")},
                         {"boot-a", "boot-b", "boot-c"})

    def test_failed_requests_keep_their_count_and_when_they_happened(self):
        self.evidence.rows("ingress/events.jsonl",
                           {"probe": "bg", "kind": "failed", "count": 4, "first": 1500.5, "last": 1503.5,
                            "first_error": "reset", "last_error": "status 503", "ts": 1504.5},
                           {"probe": "bg", "kind": "version", "from": "g0", "to": "g1", "ts": 1600.25},
                           {"probe": "ws", "kind": "closed", "reason": "eof", "ts": 1700.0},
                           {"probe": "stream", "kind": "result", "ok": True, "ts": 1701.0})
        events = self.converted()
        failed, = named(events, "observe", what="requests_failed")
        self.assertEqual((failed["app"], failed["count"], failed["first_ms"], failed["last_ms"]),
                         ("default/soak-bluegreen", 4, 1500500, 1503500))
        self.assertEqual(failed["error"], "reset; status 503")
        self.assertEqual(named(events, "observe", what="served_version")[0]["to"], "g1")
        self.assertEqual(named(events, "observe", what="connection")[0]["state"], "closed")

    def test_jobs_are_asked_for_once_and_observed_at_every_check(self):
        job = {"name": "soak-x-1", "request_id": "x:1", "created": 1400, "id": 5, "observed_at": 1450, "profile": "long",
               "purpose": "work", "mode": "runc",
               "previous": {"total": 512, "succeeded": 9, "failed": 0, "not_run": 0, "retried": 1, "done": False,
                            "unknown_owners": [{"node": N1}]}}
        for index in (1, 2):
            self.evidence.snapshot(f"a-heavy-{index}", 1440 + index * 10, 1445 + index * 10,
                                   jobs_DOT_json={"active": [dict(job, observed_at=1440 + index * 10)]})
        self.evidence.put("jobs/state.json", {"replay_decisions": {"5:n:d": {"run": 5, "node": N1, "ts": 1470,
                                                                            "accepted": True}}})
        events = self.converted()
        call, = named(events, "call", op="job")
        self.assertEqual((call["run"], call["request"], call["tasks"], call["max_attempts"], call["replay_unknown"]),
                         ("soak-x-1", "x:1", 512, 3, False))
        self.assertEqual(call["wall_ms"], 1400000)
        self.assertEqual(named(events, "return", id=call["id"])[0]["wall_ms"], 1450000)
        self.assertEqual([entry["waiting"] for entry in named(events, "observe", what="job_run")], [1, 1])
        replay, = named(events, "call", op="replay")
        self.assertEqual((replay["run"], replay["to"]), ("soak-x-1", N1))
        self.assertNotIn("wall_ms", named(events, "return", id=replay["id"])[0])

    def test_secrets_tried_from_another_namespace_are_calls_with_their_answers(self):
        self.evidence.put("metadata.json", {"started_at": 1, "secrets_isolation": {"checks": {
            "a value sealed to soak-secret's key does not decrypt in default": True,
            "a value sealed to the cluster key does not decrypt in soak-secret": "inconclusive",
            "a read-only token cannot exec": True,
            "a deployer token for default cannot exec in soak-secret": False}}})
        self.evidence.rows("events.jsonl", {"phase": "feature:secrets:isolation", "ts": 4000, "verdict": "ok"},
                           {"phase": "slot:feature-secrets", "ts": 4001, "duration": 60, "verdict": "ok"})
        events = self.converted()
        def outcome(call):
            return named(events, "return", id=call["id"])[0]["outcome"]
        secrets = {(call["secret_namespace"], call["namespace"]): outcome(call)
                   for call in named(events, "call", op="use_secret")}
        self.assertEqual(secrets, {("soak-secret", "default"): "refused", (None, "soak-secret"): "unknown"})
        self.assertEqual({call["credential"]: outcome(call) for call in named(events, "call", op="access")},
                         {"read_only": "refused", "other_namespace": "ok"})
        self.assertTrue(all(call["wall_ms"] == 3941000 for call in named(events, "call")))

    def test_evidence_with_nothing_but_metadata_still_converts(self):
        self.assertEqual([entry["event"] for entry in self.converted()], ["run", "end"])

    def test_a_file_that_cannot_be_read_is_named_and_the_rest_is_kept(self):
        self.evidence.snapshot("a-heavy-1", 2000, 2010, nodes_DOT_json="{torn", writer__log_DOT_txt="ACK 4\n")
        events = self.converted()
        self.assertEqual(len(named(events, "observe", what="acknowledged")), 1)
        self.assertIn("nodes.json", " ".join(events[0]["missing"]))


class Problems(unittest.TestCase):
    def test_a_line_outside_the_format_is_named(self):
        for entry, word in (
                ({"event": "guess", "wall_ms": 1}, "event"),
                ({"event": "call", "id": 1, "op": "pray", "client": 1, "wall_ms": 1}, "op"),
                ({"event": "call", "id": 1, "op": "delete", "client": 1, "wall_ms": 1, "colour": 3}, "colour"),
                ({"event": "return", "id": 9, "outcome": "ok", "wall_ms": 1}, "no call"),
                ({"event": "observe", "what": "vibes", "wall_ms": 1}, "what"),
                ({"event": "fault_start", "id": "f", "kind": "sorcery", "wall_ms": 1}, "kind")):
            with self.subTest(entry=entry):
                self.assertIn(word, " ".join(history.problems([entry])))


class Page(unittest.TestCase):
    """The checker's author gets only this page, so it can't fall behind the code."""

    def setUp(self):
        self.text = PAGE.read_text()
        self.words = set(re.findall(r"`([A-Za-z_0-9]+)`", self.text))

    def test_every_event_operation_fault_observation_and_field_is_documented(self):
        for name, words in history.VOCABULARY.items():
            with self.subTest(name):
                self.assertEqual(sorted(set(words) - self.words), [])

    def test_every_promise_has_a_section_in_our_own_coverage_page_and_none_in_this_one(self):
        coverage = PAGE.with_name("torture-coverage.md").read_text()
        for number in range(1, 14):
            self.assertRegex(coverage, rf"(?m)^### Promise {number}: ")
        self.assertNotRegex(self.text, r"Promise \d")

    def test_the_handover_copies_are_what_their_sources_say(self):
        self.assertEqual(len(handover.copies()), 2)
        for path, text in handover.copies().items():
            self.assertEqual(path.read_text(), text, "run scripts/release/torture_handover.py write")

    def test_the_handover_points_nowhere_and_says_nothing_of_where_we_stand(self):
        for path, text in handover.copies().items():
            self.assertNotRegex(text, r"#\d{3,}|https?://|\]\((?!#)|\bToday\b|Tested|Not yet true|Status:")
        promises = handover.promises((PAGE.parents[1] / "1.0.md").read_text())
        for number in range(1, 14):
            self.assertRegex(promises, rf"(?m)^\| {number} \| .+ \|$")
        self.assertIn("What we don't promise", promises)
        self.assertIn("Tasks in a bulk array", promises)

    def test_our_coverage_page_lists_every_file_handed_over(self):
        coverage = PAGE.with_name("torture-coverage.md").read_text()
        for path in handover.copies():
            self.assertIn(path.name, coverage)
        self.assertEqual({path for path in handover.FOLDER.iterdir()}, set(handover.copies()))

    def test_the_examples_are_valid_lines(self):
        for block in re.findall(r"```json\n(.*?)```", self.text, re.S):
            entries = [json.loads(line) for line in block.splitlines() if line.strip()]
            self.assertTrue(entries)
            found = [problem for problem in history.problems(entries) if "no call" not in problem]
            self.assertEqual(found, [], block)

    def test_the_page_stands_alone(self):
        """No pointer to the code it must be independent of."""
        for word in ("src/", ".rs", "sustained_check", "linearizability", "node_loss", "soak_features", "job_soak"):
            self.assertNotIn(word, self.text)


if __name__ == "__main__":
    unittest.main()
