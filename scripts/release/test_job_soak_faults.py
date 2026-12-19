"""Faults on the job campaign's own runs leave every task accounted for
exactly once (the soak coverage plan's chunk E, #2646): the harness kills
two attempts of a long work run or pauses one, and the controller checks
that run task by task when it drains."""
import contextlib
import io
import json
from pathlib import Path
import shutil
import sys
import tempfile
import unittest

import job_soak as jobs
from test_job_soak import FakeAPI, rows, summary


def intent(mode, identity, profile="long", purpose="work", **previous):
    last = summary(identity, total=512, **previous) if previous else None
    return dict(mode=mode, profile=profile, purpose=purpose, id=identity, name=f"soak-c-{identity}", previous=last)


class Target(unittest.TestCase):
    """The harness picks the run each fault hits from the controller's snapshot."""

    def test_a_kill_hits_a_reusable_executor_first(self):
        snapshot = dict(active=[intent("runc", 1, held=2), intent("process", 2, held=2),
                                intent("shared-runc", 3, held=2)])
        self.assertEqual(jobs.job_fault_target(snapshot, "kill")["id"], 3)
        snapshot["active"].pop()
        self.assertEqual(jobs.job_fault_target(snapshot, "kill")["id"], 2)

    def test_a_kill_never_hits_a_runc_long_run(self):
        # Its killed attempts would wait for an operator replay instead of retrying.
        self.assertIsNone(jobs.job_fault_target(dict(active=[intent("runc", 1, held=2)]), "kill"))

    def test_a_pause_freezes_a_container_first(self):
        snapshot = dict(active=[intent("shared-runc", 3, held=2), intent("runc", 1, held=2)])
        self.assertEqual(jobs.job_fault_target(snapshot, "pause")["id"], 1)

    def test_only_an_admitted_unfinished_long_work_run_with_attempts_running_qualifies(self):
        for candidate in (intent("process", 2, profile="short", held=2), intent("process", 2, purpose="audit", held=2),
                          intent("process", 2), dict(intent("process", 2, held=2), id=None),
                          intent("process", 2, held=0, active_commands=0),
                          intent("process", 2, succeeded=512, held=0, done=True)):
            with self.subTest(candidate=candidate):
                self.assertIsNone(jobs.job_fault_target(dict(active=[candidate]), "pause"))
        self.assertIsNone(jobs.job_fault_target({}, "kill"))
        self.assertIsNone(jobs.job_fault_target(None, "kill"))

    def test_within_a_mode_a_run_with_commands_running_comes_before_one_only_holding_executors(self):
        # A held executor between commands has nothing to pause or kill.
        snapshot = dict(active=[intent("runc", 1, held=2, active_commands=0), intent("runc", 2, held=1, active_commands=1)])
        self.assertEqual(jobs.job_fault_target(snapshot, "pause")["id"], 2)

    def test_a_run_the_fault_already_found_ended_is_not_picked_again(self):
        snapshot = dict(active=[intent("runc", 1, held=2), intent("runc", 2, held=2), intent("process", 3, held=2)])
        self.assertEqual(jobs.job_fault_target(snapshot, "pause", exclude={"soak-c-1"})["id"], 2)
        self.assertEqual(jobs.job_fault_target(snapshot, "pause", exclude={"soak-c-1", "soak-c-2"})["id"], 3)
        self.assertIsNone(jobs.job_fault_target(snapshot, "pause", exclude={"soak-c-1", "soak-c-2", "soak-c-3"}))

    def test_the_command_line_skips_the_excluded_runs(self):
        directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, directory)
        (directory / "snapshot.json").write_text(json.dumps(dict(active=[intent("runc", 8, held=1),
                                                                         intent("process", 9, held=1)])))
        saved = sys.argv
        try:
            sys.argv = ["job_soak.py", "fault-target", str(directory), "pause", "--exclude", "soak-c-8"]
            with contextlib.redirect_stdout(io.StringIO()) as out:
                code = jobs.main()
            self.assertEqual((code, out.getvalue()), (0, "soak-c-9 9 process\n"))
            sys.argv = ["job_soak.py", "fault-target", str(directory), "pause", "--exclude", "soak-c-8",
                        "--exclude", "soak-c-9"]
            self.assertEqual(jobs.main(), 3)
        finally:
            sys.argv = saved

    def test_the_command_line_prints_the_run_or_exits_3(self):
        directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, directory)
        (directory / "snapshot.json").write_text(json.dumps(dict(active=[intent("process", 9, held=1)])))
        saved = sys.argv
        try:
            for kind, expected in (("kill", (0, "soak-c-9 9 process\n")), ("pause", (0, "soak-c-9 9 process\n"))):
                sys.argv = ["job_soak.py", "fault-target", str(directory), kind]
                with contextlib.redirect_stdout(io.StringIO()) as out:
                    code = jobs.main()
                self.assertEqual((code, out.getvalue()), expected)
            (directory / "snapshot.json").write_text("{}")
            sys.argv = ["job_soak.py", "fault-target", str(directory), "kill"]
            self.assertEqual(jobs.main(), 3)
        finally:
            sys.argv = saved


class FaultedRun(unittest.TestCase):
    """A run a job fault hit is checked task by task once it drains."""

    def test_a_clean_run_has_no_problem(self):
        faults = [dict(kind="kill", ts=1, retried_before=0)]
        value = summary(1, total=8, succeeded=8, done=True, retried=2)
        self.assertEqual(jobs.job_fault_problems(faults, value, rows(0, 8), 1), [])

    def test_a_lost_or_repeated_task_is_a_problem(self):
        value = summary(1, total=8, succeeded=8, done=True, retried=2)
        faults = [dict(kind="pause", ts=1, retried_before=0)]
        self.assertEqual(jobs.job_fault_problems(faults, value, rows(0, 7), 1), ["results hold 7 of 8 tasks, 0 of them twice"])
        self.assertEqual(jobs.job_fault_problems(faults, value, rows(0, 8) + rows(3, 4), 1),
                         ["results hold 8 of 8 tasks, 1 of them twice"])

    def test_a_chunk_accepted_from_two_grants_is_a_problem(self):
        value = summary(1, total=8, succeeded=8, done=True)
        problems = jobs.job_fault_problems([dict(kind="pause", ts=1, retried_before=0)], value,
                                           rows(0, 2, grant=1) + rows(2, 4, grant=2) + rows(4, 8), 4)
        self.assertEqual(len(problems), 1)
        self.assertIn("chunk 0 was accepted from more than one grant", problems[0])

    def test_a_task_that_failed_or_never_ran_is_a_problem(self):
        value = summary(1, total=8, succeeded=7, done=True, failed=1, queued=0)
        problems = jobs.job_fault_problems([dict(kind="pause", ts=1, retried_before=0)], value, rows(0, 8), 1)
        self.assertEqual(problems, ["7 of 8 tasks succeeded, 1 failed, 0 never ran"])

    def test_a_kill_that_no_retry_followed_is_a_problem_and_a_pause_owes_none(self):
        value = summary(1, total=8, succeeded=8, done=True, retried=3)
        kill = [dict(kind="kill", ts=1, retried_before=3)]
        self.assertEqual(jobs.job_fault_problems(kill, value, rows(0, 8), 1),
                         ["a kill left no retry: 3 retries, as before it"])
        self.assertEqual(jobs.job_fault_problems([dict(kind="pause", ts=1, retried_before=3)], value, rows(0, 8), 1), [])


class Campaign(unittest.TestCase):
    """The controller attaches a fault to its run and accounts for the run when it drains."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        test = self

        class API(FakeAPI):
            def __init__(self):
                super().__init__()
                self.finished = set()
                self.retried = {}
                self.results = lambda identity, start, limit: dict(rows=rows(start, start + limit))
                self.reads = []

            def request(self, method, path, body=None, raw=False):
                if path == "/v1/jobs/runs":
                    return super().request(method, path, body)
                identity = int(path.split("/")[3])
                if "/results?" in path:
                    query = dict(part.split("=") for part in path.split("?")[1].split("&"))
                    self.reads.append((identity, query))
                    return self.results(identity, int(query.get("after", -1)) + 1, int(query["limit"]))
                request = next(v for v in self.posts if self.runs[(v["name"], v["request_id"])] == identity)
                count = request["definition"]["tasks"]["count"]
                template = request["definition"]["template"]
                done = identity in self.finished
                value = summary(identity, total=count, succeeded=count if done else 0, done=done,
                                held=0 if done else 2, queued=0 if done else count - 2,
                                active_commands=0 if done else 2, retried=self.retried.get(identity, 0),
                                retry_causes=dict(exit_code=0, signal=self.retried.get(identity, 0), timeout=0,
                                                  unknown=0, launch=0, unrecorded=0),
                                name=request["name"], runtime=template["runtime"], cpu_request_millicores=25,
                                memory_request_bytes=int(template["memory"][:-2]) << 20)
                test.assertLessEqual(value["held"], value["total"])
                return value

        self.api = API()
        self.campaign = jobs.Campaign(self.directory, self.api, [], "token",
                                      ledger_reader=lambda name: [[[i, 1] for i in range(8)]])
        # Admit every run, then read each one's first summary.
        self.campaign.step(100)
        self.campaign.step(101)

    def snapshot(self):
        return json.loads((self.directory / "snapshot.json").read_text())

    def unsampled_task(self, key):
        """A task of the run at `key` in a chunk its sampled check doesn't read."""
        intent = self.campaign.state["active"][key]
        tasks = self.campaign.body(intent)["definition"]["tasks"]
        sampled = jobs.sampled_chunks(tasks["count"], tasks["chunk_size"], intent["name"])
        return next(index for index in range(tasks["count"]) if index // tasks["chunk_size"] not in sampled)

    def strike(self, kind, now=102):
        target = jobs.job_fault_target(self.snapshot(), kind)
        self.assertIsNotNone(target)
        jobs.mark_job_fault(self.directory, kind, target["name"], target["id"], target["mode"], now)
        jobs.consume_job_faults(self.campaign)
        return target

    def test_a_killed_run_that_retried_and_drained_is_counted_with_its_retries(self):
        target = self.strike("kill")
        self.assertEqual(target["mode"], "shared-runc")
        self.api.retried[target["id"]] = 2
        self.api.finished.add(target["id"])
        self.campaign.step(103)
        totals = self.campaign.state["totals"]
        self.assertEqual(self.campaign.state["errors"], [])
        self.assertNotIn("shared-runc:long", self.campaign.state["active"])
        self.assertEqual((totals["job_faults"], totals["job_fault_runs"], totals["job_fault_retries"]),
                         ({"kill": 1, "pause": 0}, 1, 2))
        self.assertNotIn("job_fault_problems", totals)
        # Every one of its 512 tasks was read, not just the sampled chunks.
        self.assertIn((target["id"], {"limit": "512"}), self.api.reads)
        self.campaign.state.update(stopped=True, stop_requested_at=103)
        self.campaign.publish(103)
        report = jobs.report(self.snapshot())["job_faults"]
        self.assertEqual(report, dict(injected={"kill": 1, "pause": 0}, runs_checked=1, retries=2, unchecked=0,
                                      problems=[]))

    def test_a_problem_is_recorded_on_probation_not_raised(self):
        target = self.strike("kill")
        # One task is missing from a chunk no sampled check reads, so only the
        # faulted run's whole read finds it. The sample is seeded by the run's
        # name, which holds the campaign's random identity: a fixed task 5
        # sat in a sampled chunk about once in 85 runs, the sampled check
        # raised first and the problem was never recorded (#2744).
        missing = self.unsampled_task("shared-runc:long")
        self.api.results = lambda identity, start, limit: dict(
            rows=[row for row in rows(start, start + limit) if identity != target["id"] or row["index"] != missing])
        self.api.finished.add(target["id"])
        self.campaign.step(103)
        problems = self.campaign.state["totals"]["job_fault_problems"]
        self.assertTrue(any("results hold 511 of 512 tasks" in problem for problem in problems), problems)
        self.assertTrue(any("a kill left no retry" in problem for problem in problems), problems)
        self.assertNotIn("shared-runc:long", self.campaign.state["active"])

    def test_a_paused_run_owes_no_retry(self):
        target = self.strike("pause")
        self.assertEqual(target["mode"], "runc")
        self.api.finished.add(target["id"])
        self.campaign.step(103)
        self.assertEqual(self.campaign.state["totals"]["job_fault_runs"], 1)
        self.assertNotIn("job_fault_problems", self.campaign.state["totals"])

    def test_unreachable_results_wait_for_the_grace_then_are_a_problem(self):
        target = self.strike("pause")
        reachable = self.api.results
        self.api.results = lambda identity, start, limit: (
            dict(rows=[], unreachable=["rb-a-2"]) if identity == target["id"] and limit == 512
            else reachable(identity, start, limit))
        self.api.finished.add(target["id"])
        self.campaign.step(103)
        self.assertIn("runc:long", self.campaign.state["active"])
        self.campaign.step(103 + jobs.RESULT_UNREACHABLE_GRACE)
        self.assertNotIn("runc:long", self.campaign.state["active"])
        problems = self.campaign.state["totals"]["job_fault_problems"]
        self.assertTrue(any("unreachable on rb-a-2" in problem for problem in problems), problems)
        self.assertEqual(self.campaign.state["errors"], [])

    def test_a_fault_on_a_run_already_gone_is_counted_unchecked(self):
        jobs.mark_job_fault(self.directory, "pause", "soak-gone", 999, "runc", 102)
        jobs.consume_job_faults(self.campaign)
        totals = self.campaign.state["totals"]
        self.assertEqual((totals["job_faults"]["pause"], totals["job_faults_unchecked"]), (1, 1))
        # Each line is read once.
        jobs.consume_job_faults(self.campaign)
        self.assertEqual(totals["job_faults"]["pause"], 1)


if __name__ == "__main__":
    unittest.main()
