"""Tests for edit_to_verdict.py: what it sends, watches and records (#3373)."""
import contextlib
import http.server
import io
import json
import tempfile
import threading
import time
import tomllib
import unittest
import unittest.mock
from pathlib import Path

import edit_to_verdict as verdict
import no_lookup_http  # binds without a reverse lookup (#3051)


class Manifests(unittest.TestCase):
    def test_only_the_edit_differs_between_two_process_manifests(self):
        first = tomllib.loads(verdict.process_manifest("/x/testapp", 4000, "1"))
        second = tomllib.loads(verdict.process_manifest("/x/testapp", 4000, "2"))
        self.assertEqual(first["app"]["verdict"]["env"].pop("EDIT"), "1")
        self.assertEqual(second["app"]["verdict"]["env"].pop("EDIT"), "2")
        self.assertEqual(first, second)

    def test_the_wrong_health_path_changes_the_path_alone(self):
        good = tomllib.loads(verdict.process_manifest("/x/testapp", 4000, "1"))["app"]["verdict"]
        bad = tomllib.loads(verdict.process_manifest("/x/testapp", 4000, "1",
                                                     wrong_health=True))["app"]["verdict"]
        self.assertNotEqual(good["health"].pop("path"), bad["health"].pop("path"))
        self.assertEqual(good, bad)

    def test_runc_and_k3s_run_the_same_image_command_and_check(self):
        app = tomllib.loads(verdict.container_manifest("busybox:1.37.0", "7"))["app"]["verdict"]
        text = verdict.k3s_manifest("busybox:1.37.0", "7")
        self.assertIn('image: "busybox:1.37.0"', text)
        self.assertIn(json.dumps(app["command"]), text)
        self.assertIn(f"path: {app['health']['path']}", text)
        self.assertIn(f"periodSeconds: {app['health']['interval']}", text)
        self.assertIn(f"replicas: {app['replicas']}", text)
        self.assertIn('{name: EDIT, value: "7"}', text)
        # It serves the value, so an answer says which version gave it.
        self.assertIn("echo $EDIT >/tmp/index.html", app["command"][2])

    def test_the_built_app_runs_the_image_the_build_pushes(self):
        document = tomllib.loads(verdict.container_manifest("verdict:dev", "7", build="/work/b"))
        # Relative: the node checks an absolute path on its own disk.
        self.assertEqual(document["build"]["verdict"]["context"], "./b")
        self.assertEqual(document["build"]["verdict"]["destination"], "pickle://verdict:dev")
        self.assertEqual(document["app"]["verdict"]["image"], "verdict:dev")


class WithABuild(unittest.TestCase):
    def edits(self, work, stages, build):
        """One edit's times, and what relish was asked to do."""
        answer = json.dumps({"data": {"stages": stages}}, indent=2).split("\n")
        lines = [[0, line] for line in ["building linux/arm64", *answer, "a late note"]]
        target = unittest.mock.Mock()
        target.run.return_value = (100.0, 130.0, 0, lines)
        edits = verdict.Edits(target, work, None, None, build)
        return edits.apply(), target.run.call_args_list

    def test_a_built_edit_is_one_command_split_by_what_it_says_it_took(self):
        took = [{"stage": "build", "took_ms": 20000}, {"stage": "apply", "took_ms": 500},
                {"stage": "wait", "took_ms": 7500}]
        with tempfile.TemporaryDirectory() as work:
            (started, begun, ended, _, _), calls = self.edits(work, {"took": took}, "/work/b")
            file = str(Path(work) / "app.toml")
            self.assertEqual((started, begun, ended), (100.0, 122.0, 130.0))
            self.assertEqual(calls, [unittest.mock.call("apply", file, "--build", "--wait", "-o", "json")])

    def test_an_edit_without_a_build_starts_at_its_apply(self):
        with tempfile.TemporaryDirectory() as work:
            (started, begun, _, _, _), calls = self.edits(work, {}, None)
            self.assertEqual(started, begun)
            self.assertNotIn("--build", calls[0].args)

    def test_an_answer_without_stages_is_an_error(self):
        with tempfile.TemporaryDirectory() as work, self.assertRaises(verdict.VerdictError):
            self.edits(work, {}, "/work/b")


class Readers(unittest.TestCase):
    def test_a_rollout_row_is_its_fingerprint_and_whether_it_is_done(self):
        read = verdict.read_rollouts("verdict")
        self.assertEqual(read([{"app": "other", "fingerprint": "x", "rolled_out": True},
                               {"app": "verdict", "fingerprint": "f", "rolled_out": False}]),
                         ["f", False])
        self.assertIsNone(read([]))

    def test_status_keeps_the_apps_instances_only(self):
        read = verdict.read_status("verdict")
        self.assertEqual(read([{"id": "verdict-0", "app_name": "verdict", "state": "ready"},
                               {"id": "web-0", "app_name": "web", "state": "ready"}]),
                         [{"verdict-0": "ready"}])

    def test_an_instance_still_stopping_with_no_process_has_exited(self):
        # The state says "stopping" until the whole deploy ends.
        read = verdict.read_status("verdict")
        row = {"id": "verdict-0", "app_name": "verdict", "state": "stopping"}
        self.assertEqual(read([{**row, "pid": 7}]), [{"verdict-0": "stopping"}])
        self.assertEqual(read([{**row, "pid": None}]), [{"verdict-0": "exited"}])

    def test_operations_are_active_or_finished_for_this_app(self):
        def operation(name, app):
            return {"id": name, "targets": [{"kind": "app", "name": app}]}
        read = verdict.read_operations("verdict")
        self.assertEqual(read({"active_deploys": [operation("deploy-2", "verdict")],
                               "history": [operation("deploy-1", "verdict"),
                                           operation("deploy-0", "web")]}),
                         [{"deploy-2": False, "deploy-1": True}])

    def test_routes_name_each_backend_and_its_health(self):
        read = verdict.read_routes("verdict")
        self.assertEqual(read([{"app_name": "verdict", "backends": [
            {"instance_id": "verdict-0", "healthy": True}]}]), [{"verdict-0": True}])
        self.assertEqual(read([]), [{}])

    def test_a_reports_arrival_comes_from_its_age(self):
        arrivals = verdict.Arrivals()
        arrivals.see(100.0, {"nodes": [{"node": "gym-1", "report_age_ms": 2_000}]})
        arrivals.see(100.5, {"nodes": [{"node": "gym-1", "report_age_ms": 2_500}]})
        arrivals.see(103.1, {"nodes": [{"node": "gym-1", "report_age_ms": 100}]})
        self.assertEqual([round(at, 3) for at in arrivals.seen["gym-1"]], [98.0, 103.0])
        self.assertTrue(arrivals.known)

    def test_a_leader_that_does_not_say_leaves_the_arrivals_unknown(self):
        arrivals = verdict.Arrivals()
        arrivals.see(100.0, {"nodes": [{"node": "gym-1"}]})
        self.assertEqual(arrivals.seen, {})
        self.assertFalse(arrivals.known)


class WrongHealth(unittest.TestCase):
    def test_the_caller_is_told_when_a_line_says_why(self):
        lines = [[1.0, "applied 1 app(s); waiting up to 5m for them to run"],
                 [2.0, "[   1s] verdict: starting"],
                 [61.0, "verdict-g1-0 failed its health check (Unhealthy, http ...)"]]
        self.assertEqual(verdict.told_why(lines), 61.0)
        self.assertIsNone(verdict.told_why(lines[:2]))

    def test_a_not_ready_line_alone_does_not_say_why(self):
        self.assertIsNone(verdict.told_why([[1.0, "0 of 1 updated replicas are available"]]))


class Kubernetes(unittest.TestCase):
    def test_the_guests_own_clock_times_both_commands(self):
        timed = verdict.read_k3s_times("noise\nT start 1000000000\nT applied 1200000000\n"
                                       "T done 3500000000 0\n")
        self.assertEqual(timed, {"start": 1.0, "apply": 0.2, "seconds": 2.5, "exit": 0})

    def test_the_labs_other_nodes_need_no_shells_named(self):
        options = verdict.parse(["k3s", "--out", "x", "--nodes", "3"])
        self.assertEqual([shell[2] for shell in verdict.k3s_shells(options, 3)],
                         ["gymk8s-1", "gymk8s-2", "gymk8s-3"])

    def test_another_cluster_names_a_shell_for_each_node(self):
        options = verdict.parse(["k3s", "--out", "x", "--nodes", "2", "--guest", "ssh server"])
        with self.assertRaisesRegex(verdict.VerdictError, "--node-shell"):
            verdict.k3s_shells(options, 2)
        options.node_shell = ["ssh agent"]
        self.assertEqual(verdict.k3s_shells(options, 2), [["ssh", "server"], ["ssh", "agent"]])

    def test_a_run_cut_short_is_an_error(self):
        with self.assertRaisesRegex(verdict.VerdictError, "done"):
            verdict.read_k3s_times("T start 1\nT applied 2\n")


class Watching(unittest.TestCase):
    def test_a_watcher_keeps_only_changes_and_the_time_it_saw_them(self):
        answers = [[{"id": "verdict-0", "app_name": "verdict", "state": "ready"}]] * 3 + [[]]

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self):  # noqa: N802
                body = json.dumps(answers.pop(0) if len(answers) > 1 else answers[0]).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args):
                pass

        server = no_lookup_http.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.daemon_threads = True
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        client = verdict.Client(f"http://127.0.0.1:{server.server_port}", "token")
        watcher = verdict.Watcher(client, "/v1/status", verdict.read_status("verdict"), 0.005)
        watcher.start()
        self.assertTrue(watcher.until(lambda rows: len(rows) == 2, 5))
        watcher.stop()
        self.assertEqual([row[1:] for row in watcher.rows], [[{"verdict-0": "ready"}], [{}]])
        self.assertLess(watcher.rows[0][0], watcher.rows[1][0])


class Clients(unittest.TestCase):
    def test_a_connection_the_server_closed_while_idle_is_opened_again(self):
        client = verdict.Client("http://127.0.0.1:1", "token")
        answers = [(None, 1.0), ({"up": True}, 2.0)]
        client.get = lambda path: answers.pop(0)
        self.assertEqual(verdict.must(client, "/v1/version"), {"up": True})

    def test_a_server_that_never_answers_is_an_error(self):
        client = verdict.Client("http://127.0.0.1:1", "token")
        with self.assertRaisesRegex(verdict.VerdictError, "didn't answer"):
            verdict.must(client, "/v1/version")


class ServiceProbes(unittest.TestCase):
    def serve(self, answers):
        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                status, body = answers["now"]
                self.send_response(status)
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args):
                pass

        server = no_lookup_http.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.daemon_threads = True
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}/"

    def until(self, probe, answer):
        deadline = time.monotonic() + 10
        while answer not in probe.seen() and time.monotonic() < deadline:
            time.sleep(0.02)
        return probe.seen()

    def test_each_answer_has_its_first_and_last_time_by_this_machines_clock(self):
        answers = {"now": (200, b"6\n")}
        probe = verdict.ServiceProbe([], self.serve(answers))
        self.addCleanup(probe.stop)
        begun = time.monotonic()
        probe.go()
        self.until(probe, "6")
        changed = time.monotonic()
        answers["now"] = (200, b"7\n")
        seen = self.until(probe, "7")
        answers["now"] = (503, b"")
        seen = self.until(probe, "status 503")
        slack = probe.error + 0.05
        self.assertGreaterEqual(seen["6"][0], begun - slack)
        self.assertGreaterEqual(seen["7"][0], changed - slack)
        self.assertLessEqual(seen["6"][1], seen["7"][0] + slack)
        self.assertGreaterEqual(seen["6"][2], 1)
        self.assertIn("status 503", seen)

    def test_it_asks_nothing_while_paused_and_forgets_when_it_goes_again(self):
        answers = {"now": (200, b"6")}
        probe = verdict.ServiceProbe([], self.serve(answers))
        self.addCleanup(probe.stop)
        probe.go()
        self.until(probe, "6")
        probe.pause()
        count = probe.seen()["6"][2]
        time.sleep(0.2)
        self.assertEqual(probe.seen()["6"][2], count)
        answers["now"] = (200, b"7")
        probe.go()
        self.assertNotIn("6", self.until(probe, "7"))

    def test_it_waits_for_the_new_answer_as_well_as_the_end_of_the_old(self):
        # k3s can say "done", and the old pod be gone, before the Service
        # leads to the new one.
        class Probe:
            error, asked = 0.0, 0

            def seen(self):
                self.asked += 1
                answers = {"6": [0.0, time.monotonic() - 5, 9]}
                if self.asked > 3:
                    answers["7"] = [time.monotonic(), time.monotonic(), 1]
                return answers

            def pause(self):
                pass

        service = verdict.Service([])
        service.probes = {"node 1": Probe()}
        self.assertIsNotNone(service.times(0.0, "7", "6")["new_everywhere"])

    def test_a_probe_whose_shell_fails_is_an_error(self):
        with self.assertRaisesRegex(verdict.VerdictError, "never started"):
            verdict.ServiceProbe(["false"], "http://127.0.0.1:1/")


class OneAtATime(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "lock"

    def test_a_quiet_run_waits_for_every_other_and_they_for_it(self):
        for first, second in ((True, True), (True, False), (False, True)):
            with verdict.one_at_a_time(first, self.path, wait=False):
                with self.assertRaisesRegex(verdict.VerdictError, "another measurement"):
                    with verdict.one_at_a_time(second, self.path, wait=False):
                        pass
            with verdict.one_at_a_time(second, self.path, wait=False):
                pass

    def test_provisional_runs_may_overlap(self):
        with verdict.one_at_a_time(False, self.path, wait=False), \
                verdict.one_at_a_time(False, self.path, wait=False):
            pass


class LogFollowers(unittest.TestCase):
    def test_a_follower_stops_when_its_command_left_a_child_behind(self):
        # limactl shell runs ssh, which outlives it and holds the pipe open.
        follower = verdict.LogFollower(
            ["sh", "-c", "sleep 60 & echo 'scheduler: rollout 1 started'; wait"])
        follower.start()
        deadline = time.monotonic() + 5
        while not follower.lines and time.monotonic() < deadline:
            time.sleep(0.01)
        begun = time.monotonic()
        follower.stop()
        self.assertLess(time.monotonic() - begun, 5)
        self.assertEqual(len(follower.lines), 1)


class Records(unittest.TestCase):
    def test_a_run_that_fails_half_way_keeps_what_it_measured(self):
        def runner(_options, _work, cells):
            cells.append({"title": "runc, 1 node", "load": [1.0, 2.0], "refused": [], "edits": [
                {"seconds": 6.0, "stages": []}], "unobserved": [], "wrong_health": []})
            raise verdict.VerdictError("it didn't answer")

        with tempfile.TemporaryDirectory() as out, \
                unittest.mock.patch.dict(verdict.RUNNERS, {"runc": runner}), \
                unittest.mock.patch.object(verdict, "LOCK", Path(out) / "lock"), \
                contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(verdict.VerdictError):
                verdict.main(["runc", "--out", out])
            run = json.loads(next(Path(out).glob("*.json")).read_text())
        self.assertEqual(len(run["cells"]), 1)
        self.assertEqual(run["stopped_early"], "it didn't answer")
        self.assertIn("Stopped early", verdict.render([run]))

    def test_the_pause_covers_whole_periods_of_every_timer(self):
        for period in (5, 2, 1):
            self.assertEqual(verdict.MAX_PAUSE % period, 0)

    def test_a_run_is_provisional_unless_the_host_is_said_to_be_quiet(self):
        self.assertTrue(verdict.parse(["process", "--out", "x"]).provisional)
        self.assertFalse(verdict.parse(["process", "--out", "x", "--quiet-host"]).provisional)

    def test_the_report_says_provisional_and_the_load(self):
        run = {"provisional": True, "commit": "abc", "host": {"model": "m", "cpus": 18},
               "settings": ["require_mtls = false"], "cells": [{
                   "title": "process, 1 node", "load": [4.0, 9.5], "refused": [],
                   "unobserved": [5.0], "wrong_health": [],
                   "edits": [{"seconds": 6.0, "stages": [
                       {"name": "client", "seconds": 6.0, "waits": [9]}]}]}]}
        text = verdict.render([run])
        self.assertIn("**Provisional", text)
        self.assertIn("load average 4.0 to 9.5", text)
        self.assertIn("require_mtls = false", text)
        self.assertIn("Without the watchers: 1 edits, median 5.00 s", text)

    def test_the_same_cell_on_several_clusters_is_one_table(self):
        def run(seconds, load, commit="abc", quiet=True):
            return {"provisional": not quiet, "commit": commit, "host": {"model": "m", "cpus": 18},
                    "settings": [], "cells": [{
                        "title": "runc, 3 nodes", "load": load, "refused": [], "unobserved": [seconds],
                        "wrong_health": [], "edits": [{"seconds": seconds, "stages": []}]}]}

        merged = verdict.merge([run(1.0, [2.0, 3.0]), run(3.0, [1.0, 2.5], quiet=False)])
        self.assertEqual(len(merged), 1)
        cell = merged[0]["cells"][0]
        self.assertEqual(cell["title"], "runc, 3 nodes, over 2 clusters")
        self.assertEqual([edit["seconds"] for edit in cell["edits"]], [1.0, 3.0])
        self.assertEqual((cell["unobserved"], cell["load"]), ([1.0, 3.0], [1.0, 3.0]))
        self.assertTrue(merged[0]["provisional"])
        with self.assertRaisesRegex(verdict.VerdictError, "different"):
            verdict.merge([run(1.0, [1, 1]), run(1.0, [1, 1], commit="def")])

    def test_twenty_edits_is_the_least_a_cell_takes_by_default(self):
        self.assertGreaterEqual(verdict.parse(["process", "--out", "x"]).edits, 20)


if __name__ == "__main__":
    unittest.main()
