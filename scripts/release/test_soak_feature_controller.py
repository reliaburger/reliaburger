"""The controllers soak feature (the soak coverage plan's chunk O, #2646):
your own controller, a host `script` app with a namespace-scoped token.

The controller runs for real against a stub API on a loopback port; the
checks run on snapshot fixtures, and the shell hooks with the harness's
helpers stubbed, so nothing here needs a VM."""
import http.server
import json
import os
from pathlib import Path
import shutil
import socketserver
import subprocess
import tempfile
import threading
import time
import tomllib
import unittest

import soak_controller
import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
FEATURE_SH = RELEASE / "sustained" / "features" / "controller.sh"
FEATURE_TOML = RELEASE / "sustained" / "features" / "controller.toml"
NOW = 1_790_000_000


def controller():
    return checker.feature_modules()["controller"]


def snapshot(directory, files):
    path = Path(directory)
    path.mkdir(parents=True, exist_ok=True)
    for name, value in files.items():
        if isinstance(value, list):
            value = "".join(json.dumps(item) + "\n" for item in value)
        (path / name).write_text(value if isinstance(value, str) else json.dumps(value))
    return path


def wait_for(predicate, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.05)
    return False


class StubApi(http.server.ThreadingHTTPServer):
    """The calls the controller makes: desired apps, apply and the event
    stream, which sends one event about soak-ctl and closes."""

    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), StubHandler)
        self.apps = []
        self.applied = []
        self.streams = 0
        # Seconds the event stream stays silent after its headers, as a node
        # that died without closing the connection does; 0 sends an event.
        self.silent = 0
        self.tokens = set()
        self.apply_answer = 'data: {"type": "Complete", "created": 1, "instances": []}\n\n'

    def server_bind(self):
        # HTTPServer's own looks the address up with getfqdn, which can take
        # half a minute on a Mac with no reverse DNS for 127.0.0.1.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "127.0.0.1", self.server_address[1]


class StubHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.server.tokens.add(self.headers.get("Authorization"))
        if self.path == "/v1/diagnostics/apps":
            body = json.dumps(self.server.apps).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/v1/events?follow=true":
            self.server.streams += 1
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if self.server.silent:
                self.wfile.flush()
                time.sleep(self.server.silent)
                return
            self.wfile.write(b'data: {"kind": "deploy", "namespace": "soak-ctl", "app": "soak-owned"}\n\n')
            self.wfile.flush()
            time.sleep(0.3)
        else:
            self.send_error(404)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode()
        self.server.applied.append(body)
        config = tomllib.loads(body)["app"]["soak-owned"]
        self.server.apps = [dict(app="soak-owned", namespace="soak-ctl", desired_replicas=config["replicas"],
                                 owner=config["owner"])]
        answer = self.server.apply_answer.encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(answer)))
        self.end_headers()
        self.wfile.write(answer)


class Controller(unittest.TestCase):
    """soak_controller.py keeps soak-owned at the count, owned by itself."""

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.directory = Path(self.temporary.name)
        self.server = StubApi()
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.log = soak_controller.Log(self.directory / "log.jsonl")
        self.controller = soak_controller.Controller(self.directory, endpoint, self.log)
        self.runner = None

    def tearDown(self):
        # Every thread that writes log.jsonl ends before the directory goes:
        # a stream thread still writing its last line failed the cleanup
        # (flakes.md, #3279's CI).
        self.controller.shutdown()
        if self.runner is not None:
            self.runner.join(10)
            self.assertFalse(self.runner.is_alive(), "the controller outlived its shutdown")
        self.server.shutdown()
        self.server.server_close()
        self.temporary.cleanup()

    def records(self):
        path = self.directory / "log.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def start(self):
        self.runner = threading.Thread(target=self.controller.run, kwargs=dict(check_every=0.1, alive_every=0.2),
                                       daemon=True)
        self.runner.start()

    def test_it_waits_for_its_token_and_then_applies_the_count_with_its_owner(self):
        (self.directory / "replicas").write_text("2\n")
        self.start()
        self.assertTrue(wait_for(lambda: any(r["kind"] == "waiting" for r in self.records())))
        self.assertEqual(self.server.applied, [])
        (self.directory / "token").write_text("rbrg_secret\n")
        self.assertTrue(wait_for(lambda: any(r["kind"] == "converged" for r in self.records())))
        manifest = tomllib.loads(self.server.applied[0])["app"]["soak-owned"]
        self.assertEqual((manifest["owner"], manifest["namespace"], manifest["replicas"]),
                         ("soak-controller", "soak-ctl", 2))
        self.assertEqual(len(self.server.applied), 1)
        self.assertEqual(self.server.tokens, {"Bearer rbrg_secret"})

    def test_a_new_count_is_applied_again(self):
        (self.directory / "token").write_text("t\n")
        (self.directory / "replicas").write_text("1\n")
        self.start()
        self.assertTrue(wait_for(lambda: len(self.server.applied) == 1))
        (self.directory / "replicas").write_text("3\n")
        self.assertTrue(wait_for(lambda: len(self.server.applied) == 2))
        self.assertEqual(tomllib.loads(self.server.applied[1])["app"]["soak-owned"]["replicas"], 3)

    def test_an_app_someone_else_owns_is_claimed_back(self):
        (self.directory / "token").write_text("t\n")
        (self.directory / "replicas").write_text("2\n")
        self.server.apps = [dict(app="soak-owned", namespace="soak-ctl", desired_replicas=2, owner="someone")]
        self.start()
        self.assertTrue(wait_for(lambda: len(self.server.applied) == 1))

    def test_the_stream_is_opened_again_after_it_drops_and_each_is_logged(self):
        (self.directory / "token").write_text("t\n")
        self.start()
        self.assertTrue(wait_for(lambda: self.server.streams >= 2))
        self.assertTrue(wait_for(lambda: [r["kind"] for r in self.records()].count("stream-closed") >= 1))
        kinds = [r["kind"] for r in self.records()]
        self.assertLess(kinds.index("stream-open"), kinds.index("stream-closed"))
        self.assertTrue(wait_for(lambda: any(r["kind"] == "alive" for r in self.records())))
        sequence = [r["seq"] for r in self.records()]
        self.assertEqual(sequence, sorted(sequence))

    def test_a_silent_stream_is_closed_and_opened_again(self):
        # #3220: Bun sends a keep-alive comment every 15 s, so a stream with
        # nothing on it for STREAM_IDLE is dead, not quiet. It waited 600 s.
        self.assertLessEqual(soak_controller.STREAM_IDLE, 60)
        (self.directory / "token").write_text("t\n")
        self.server.silent = 5
        self.controller.stream_idle = 0.5
        self.start()
        self.assertTrue(wait_for(lambda: self.server.streams >= 2, seconds=4))
        closed = [r for r in self.records() if r["kind"] == "stream-closed"]
        self.assertTrue(closed and "timed out" in closed[0]["reason"], closed)

    def test_shutdown_ends_a_stream_blocked_on_a_silent_node_and_writes_last(self):
        # The stream thread sat in a read for up to STREAM_IDLE after the
        # controller stopped, then logged stream-closed into a directory the
        # test had already removed.
        (self.directory / "token").write_text("t\n")
        self.server.silent = 30
        self.start()
        self.assertTrue(wait_for(lambda: any(r["kind"] == "stream-open" for r in self.records())))
        started = time.monotonic()
        self.controller.shutdown()
        self.runner.join(5)
        self.assertFalse(self.runner.is_alive())
        self.assertLess(time.monotonic() - started, 3)
        size = (self.directory / "log.jsonl").stat().st_size
        time.sleep(0.5)
        self.assertEqual((self.directory / "log.jsonl").stat().st_size, size, "a line after stopped")
        self.assertEqual(self.records()[-1]["kind"], "stopped")

    def test_a_refused_apply_is_logged_as_an_error(self):
        (self.directory / "token").write_text("t\n")
        (self.directory / "replicas").write_text("1\n")
        self.server.apply_answer = 'data: {"type": "Error", "message": "policy denied", "status": 422}\n\n'
        self.start()
        self.assertTrue(wait_for(lambda: any(r["kind"] == "error" and r.get("detail") == "policy denied"
                                             for r in self.records())))

    def test_the_log_rotates_past_its_limit(self):
        log = soak_controller.Log(self.directory / "small.jsonl", limit=200)
        for _ in range(20):
            log.write("alive", stream=True)
        self.assertTrue((self.directory / "small.jsonl.1").exists())
        self.assertLess((self.directory / "small.jsonl").stat().st_size, 400)

    def test_the_manifest_is_soak_owned_claimed_by_the_controller(self):
        app = tomllib.loads(soak_controller.manifest(3))["app"]["soak-owned"]
        self.assertEqual((app["owner"], app["replicas"]), ("soak-controller", 3))
        self.assertIn("@sha256:", app["image"])


class Converged(unittest.TestCase):
    def apps(self, replicas=2, owner="soak-controller"):
        return [dict(app="soak-owned", namespace="soak-ctl", desired_replicas=replicas, owner=owner),
                dict(app="soak-owned", namespace="default", desired_replicas=9)]

    def ready(self, count, namespace="soak-ctl"):
        return [dict(app_name="soak-owned", namespace=namespace, state="ready") for _ in range(count)]

    def test_the_count_owned_and_ready_has_converged(self):
        self.assertTrue(controller().converged(self.apps(), self.ready(2), 2)[0])

    def test_each_way_it_has_not(self):
        cases = [(self.apps(owner=None), self.ready(2), "owned by None"),
                 (self.apps(replicas=3), self.ready(2), "wants 3"),
                 (self.apps(), self.ready(1), "1 ready"),
                 (self.apps(), self.ready(3), "3 ready"),
                 (self.apps(), self.ready(2, "default"), "0 ready"),
                 ([], self.ready(2), "isn't declared"),
                 (None, self.ready(2), "no desired-apps answer")]
        for apps, instances, words in cases:
            with self.subTest(words=words):
                done, reason = controller().converged(apps, instances, 2)
                self.assertFalse(done)
                self.assertIn(words, reason)


class Pull(unittest.TestCase):
    def test_whole_lines_are_kept_with_their_node_and_a_torn_one_waits(self):
        raw = b'100\n{"ts": 1, "kind": "alive"}\n{"ts": 2, "kind": "stream-open"}\n{"ts": 3, "ki'
        lines, offset = controller().pull(raw, "rb-a-2", 100)
        self.assertEqual([(line["kind"], line["node"]) for line in lines], [("alive", "rb-a-2"), ("stream-open", "rb-a-2")])
        self.assertEqual(offset, 100 + len(b'{"ts": 1, "kind": "alive"}\n{"ts": 2, "kind": "stream-open"}\n'))

    def test_no_log_yet_reads_nothing(self):
        self.assertEqual(controller().pull(b"0\n", "rb-a-1", 0), ([], 0))
        self.assertEqual(controller().pull(b"", "rb-a-1", 7), ([], 0))


class Findings(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.state = {}

    def tearDown(self):
        self.temp.cleanup()

    def check(self, name, files, now=NOW):
        return controller().findings(self.state, snapshot(self.root / name, files), now, False)

    def test_a_stream_open_after_a_leader_kill_resumes_it(self):
        self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW, target="rb-a-1")]})
        found = self.check("s2", {"controller-log.jsonl": [dict(ts=NOW + 2, kind="stream-closed"),
                                                           dict(ts=NOW + 20, kind="stream-open"),
                                                           dict(ts=NOW + 80, kind="alive", stream=True),
                                                           dict(ts=NOW + 200, kind="alive", stream=True)]},
                           now=NOW + 300)
        self.assertEqual(found, [])
        self.assertEqual((self.state["resumed"], self.state["drops"], self.state["longest_gap"]), (1, 1, 18))

    def test_a_stream_that_opens_and_drops_again_in_the_window_did_not_resume(self):
        # 0.4.0 on a node whose Bun crash-looped every two seconds: the stream
        # opened in each second Bun was up.
        records = [dict(ts=NOW + 1, kind="stream-closed")]
        for second in range(30, 125, 4):
            records += [dict(ts=NOW + second, kind="stream-open"), dict(ts=NOW + second + 1, kind="stream-closed")]
        records += [dict(ts=NOW + 61, kind="alive", stream=True), dict(ts=NOW + 130, kind="alive", stream=False)]
        found = self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW, target="rb-a-1")],
                                  "controller-log.jsonl": records}, now=NOW + 140)
        self.assertEqual([item["check"] for item in found], ["controller-stream"])

    def test_a_stream_that_never_dropped_resumed_too(self):
        self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW, target="rb-a-2")],
                          "controller-log.jsonl": [dict(ts=NOW + 61, kind="alive", stream=True),
                                                   dict(ts=NOW + 121, kind="alive", stream=True),
                                                   dict(ts=NOW + 181, kind="alive", stream=True)]}, now=NOW + 200)
        self.assertEqual(self.state["resumed"], 1)

    def test_a_stream_still_closed_after_the_limit_fails(self):
        found = self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW, target="rb-a-1")],
                                  "controller-log.jsonl": [dict(ts=NOW + 1, kind="stream-closed"),
                                                           dict(ts=NOW + 60, kind="alive", stream=False),
                                                           dict(ts=NOW + 125, kind="alive", stream=False)]},
                           now=NOW + 130)
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("controller-stream", "fail")])

    def test_a_kill_with_no_lines_yet_waits_and_is_left_unjudged_in_the_end(self):
        self.assertEqual(self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW)]}, now=NOW + 200), [])
        self.assertEqual(len(self.state["kills"]), 1)
        self.check("s2", {}, now=NOW + 2000)
        self.assertEqual((self.state["kills"], self.state["unjudged"]), ([], 1))

    def test_a_line_right_after_the_kill_proves_nothing(self):
        found = self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW)],
                                  "controller-log.jsonl": [dict(ts=NOW + 5, kind="alive", stream=True),
                                                           dict(ts=NOW + 130, kind="alive", stream=False)]},
                           now=NOW + 140)
        self.assertEqual([item["check"] for item in found], ["controller-stream"])

    def test_a_drop_a_later_fault_causes_does_not_fail_the_kill(self):
        # #3220, from the 0.4.1 rehearsal's V02 fast: the stream was open 7 s
        # after the leader kill and stayed open, then a deploy-kill of the
        # controller's own node 102 s after it dropped the stream for 7 s.
        # That drop is the deploy-kill's, not the leader kill's.
        found = self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW, target="rb-a-3")],
                                  "controller-log.jsonl": [
                                      dict(ts=NOW + 7, kind="stream-open", pid=1),
                                      dict(ts=NOW + 28, kind="alive", stream=True, pid=1),
                                      dict(ts=NOW + 89, kind="alive", stream=True, pid=1),
                                      dict(ts=NOW + 102, kind="stream-closed", pid=1),
                                      dict(ts=NOW + 109, kind="stream-open", pid=1),
                                      dict(ts=NOW + 150, kind="alive", stream=True, pid=1)]},
                           now=NOW + 400)
        self.assertEqual(found, [])
        self.assertEqual((self.state.get("resumed"), self.state.get("not_resumed", 0)), (1, 0))

    def test_an_open_stream_that_closes_after_the_settle_time_was_open_long_enough(self):
        found = self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW)],
                                  "controller-log.jsonl": [dict(ts=NOW + 3, kind="stream-closed", pid=1),
                                                           dict(ts=NOW + 10, kind="stream-open", pid=1),
                                                           dict(ts=NOW + 50, kind="stream-closed", pid=1),
                                                           dict(ts=NOW + 400, kind="alive", stream=False, pid=1)]},
                           now=NOW + 400)
        self.assertEqual(found, [])
        self.assertEqual(self.state["resumed"], 1)

    def test_an_open_line_from_another_process_does_not_vouch_for_this_one(self):
        # The controller moved: the old process's last lines and the new
        # one's interleave, and only a process's own lines say its stream
        # stayed open.
        found = self.check("s1", {"controller-kills.jsonl": [dict(ts=NOW)],
                                  "controller-log.jsonl": [dict(ts=NOW + 10, kind="stream-open", pid=1),
                                                           dict(ts=NOW + 12, kind="stream-closed", pid=1),
                                                           dict(ts=NOW + 50, kind="alive", stream=True, pid=2),
                                                           dict(ts=NOW + 51, kind="stream-closed", pid=2),
                                                           dict(ts=NOW + 400, kind="alive", stream=False, pid=2)]},
                           now=NOW + 400)
        self.assertEqual([item["check"] for item in found], ["controller-stream"])

    def test_a_failed_or_slow_scale_fails_once(self):
        failed = dict(kind="scale", id="c1-scale", start=NOW, end=NOW + 120, outcome="failed", want=3,
                      detail="not at 3 after 120 s: soak-owned wants 2, not 3")
        slow = dict(kind="scale", id="c2-scale", start=NOW, end=NOW + 130, outcome="ok", want=1, seconds=125)
        found = self.check("s1", {"controller-actions.jsonl": [failed, slow]})
        self.assertEqual([item["severity"] for item in found], ["fail", "fail"])
        self.assertEqual(self.check("s2", {"controller-actions.jsonl": [failed]}), [])


class Gates(unittest.TestCase):
    def test_a_clean_final_passes_and_a_short_one_fails(self):
        state = dict(actions=[dict(id=f"c{i}-scale", kind="scale", seconds=10 + i, clean=True) for i in range(8)]
                     + [dict(id=f"c{i}-owner", kind="owner", clean=True) for i in (0, 3, 6)],
                     resumed=8, not_resumed=0, drops=3, longest_gap=4.5)
        rows = {row["check"]: row for row in controller().gates(state, {"tier": "final"}, 3600)}
        self.assertEqual({row["verdict"] for row in rows.values()}, {"PASS"}, rows)
        scale = rows["soak-owned follows the count the harness sets, owned by the controller, within 120 s"]
        self.assertEqual(scale["observed"], "8 of 8 changes, slowest 17 s")
        rows = {row["check"]: row["verdict"] for row in controller().gates({}, {"tier": "final"}, 3600)}
        self.assertEqual(set(rows.values()), {"FAIL"})

    def test_one_stream_that_did_not_resume_fails_its_row(self):
        state = dict(resumed=7, not_resumed=1)
        rows = controller().gates(state, {"tier": "final"}, 3600)
        self.assertEqual(rows[2]["verdict"], "FAIL")

    def test_the_items_owed_follow_the_tier(self):
        self.assertEqual(controller().required({"tier": "final"}),
                         {"feature:controller:scale": 4, "feature:controller:owner": 2})
        self.assertEqual(controller().required({"tier": "custom"}), {"feature:controller:scale": 1})

    def test_on_probation(self):
        self.assertIs(controller().PROBATION, True)


def bash(script):
    return subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=120)


class Hooks(unittest.TestCase):
    """controller.sh's hooks with the harness's helpers stubbed."""

    def run_hooks(self, body, extra=""):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "metadata.json").write_text("{}")
            (evidence / "ca.crt").write_text("-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n")
            log = evidence / "log"
            log.touch()
            script = f"""set -euo pipefail
evidence={evidence}; repository={RELEASE.parent.parent}; feature_checks_dir={RELEASE / "soak_features"}
ca={evidence}/ca.crt
LOG={log}
vm=('' rb-a-1 rb-a-2 rb-a-3); down=('' 0 0 0)
meta() {{ echo "meta $1 $2" >> "$LOG"; }}
event() {{ echo "event $*" >> "$LOG"; }}
feature_done() {{ echo "done $*" >> "$LOG"; }}
feature_wait() {{ echo "$1"; }}
feature_delete() {{ echo "feature_delete $*" >> "$LOG"; }}
gsh() {{ echo "gsh $1 $2" >> "$LOG"; }}
gsh_in() {{ echo "gsh_in $1" >> "$LOG"; cat > "$evidence/guest-$1.sh"; }}
rel() {{ echo "rel $*" >> "$LOG"; }}
api_node() {{ echo 1; }}
api_get() {{ echo '[]'; }}
instances_json() {{ echo '[]'; }}
say() {{ :; }}
. "{FEATURE_SH}"
{extra}
{body}
"""
            result = bash(script)
            files = {str(path.relative_to(evidence)): path.read_text(errors="replace")
                     for path in evidence.rglob("*") if path.is_file()}
            return result, log.read_text(), files

    def test_configure_installs_the_controller_and_adds_bin_sh_to_the_allowlist(self):
        result, log, files = self.run_hooks("""settings=('process_workloads.allowed_binaries=["/var/lib/reliaburger/soak-jobs/busybox"]')
feature_controller_configure 2
feature_controller_configure 3
printf '%s\\n' "${settings[@]}" > "$evidence/settings" """)
        self.assertEqual(result.returncode, 0, result.stderr + log)
        last = files["settings"].splitlines()[-1]
        self.assertEqual(last, 'process_workloads.allowed_binaries=["/var/lib/reliaburger/soak-jobs/busybox", "/bin/sh"]')
        guest = files["guest-2.sh"]
        self.assertIn((RELEASE / "soak_controller.py").read_text(), guest)
        self.assertIn("rb-a-2", guest)
        self.assertIn("-----BEGIN CERTIFICATE-----", guest)
        self.assertIn("command -v python3", guest)
        self.assertEqual(sum(line.startswith("meta deviations+") for line in log.splitlines()), 1)

    def test_the_guest_script_writes_what_the_controller_reads(self):
        result, log, files = self.run_hooks('settings=()\nfeature_controller_configure 1')
        self.assertEqual(result.returncode, 0, result.stderr + log)
        with tempfile.TemporaryDirectory() as root:
            script = files["guest-1.sh"].replace("/var/lib/reliaburger/soak-controller", root + "/c")
            run = subprocess.run(["bash", "-c", script], capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, run.stderr)
            written = Path(root) / "c"
            self.assertEqual((written / "soak_controller.py").read_text(),
                             (RELEASE / "soak_controller.py").read_text().replace(
                                 "/var/lib/reliaburger/soak-controller", root + "/c"))
            self.assertEqual((written / "node-name").read_text(), "rb-a-1\n")
            self.assertEqual((written / "replicas").read_text(), "1\n")
            self.assertIn("CA", (written / "ca.pem").read_text())

    def test_an_allowlist_that_already_has_bin_sh_is_left_alone(self):
        result, _, _ = self.run_hooks("""settings=('process_workloads.allowed_binaries=["/bin/sh"]')
controller_allowlist; settings=(); controller_allowlist""")
        self.assertEqual(result.stdout.splitlines(), ['process_workloads.allowed_binaries=["/bin/sh"]'] * 2)

    def test_the_toml_declares_the_namespace_and_a_script_app_with_nothing_secret(self):
        config = tomllib.loads(FEATURE_TOML.read_text())
        self.assertIn("soak-ctl", config["namespace"])
        app = config["app"]["soak-controller"]
        self.assertEqual((app["namespace"], app["replicas"]), ("soak-ctl", 1))
        self.assertIn("/var/lib/reliaburger/soak-controller/soak_controller.py", app["script"])
        self.assertNotIn("env", app)

    def test_applied_makes_the_token_once_puts_it_on_every_node_and_waits(self):
        result, log, files = self.run_hooks("""feature_controller_applied; feature_controller_applied""", extra="""
rel() { echo "rel $*" >> "$LOG"; echo rbrg_token; }
controller_wait() { echo "wait $*" >> "$LOG"; echo 20; }""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertEqual(log.count("rel token create --name soak-controller --role deployer --namespaces soak-ctl"), 1)
        self.assertEqual([line for line in log.splitlines() if line.startswith("gsh_in")], ["gsh_in 1", "gsh_in 2", "gsh_in 3"] * 2)
        self.assertIn("rbrg_token", files["guest-3.sh"])
        self.assertIn("wait 1 300", log)
        self.assertEqual(json.loads(files["controller/actions.jsonl"].splitlines()[0])["kind"], "initial")

    def test_a_cycle_sets_the_count_everywhere_and_waits(self):
        result, log, files = self.run_hooks("feature_controller_cycle 1", extra="""
controller_wait() { echo "wait $*" >> "$LOG"; echo 11; }""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        sets = [line for line in log.splitlines() if line.startswith("gsh ")]
        self.assertEqual([line.split()[1] for line in sets], ["1", "2", "3"])
        self.assertIn("echo 1 > /var/lib/reliaburger/soak-controller/replicas.new", sets[0])
        self.assertIn("wait 1 120", log)
        self.assertIn("done controller scale c1", log)
        self.assertNotIn("owner", log)

    def test_the_counts_alternate_between_two_and_one(self):
        result, _, _ = self.run_hooks('for i in 0 1 2 3 4 5; do controller_count "$i"; done')
        self.assertEqual(result.stdout.split(), ["2", "1", "2", "1", "2", "1"])

    def test_the_owner_check_applies_without_the_owner_and_expects_a_skip(self):
        result, log, files = self.run_hooks("feature_controller_cycle 0", extra="""
controller_wait() { echo "wait $*" >> "$LOG"; echo 5; }
sleep() { :; }
rel() { echo "rel $*" >> "$LOG"; echo "app 'soak-owned' in namespace 'soak-ctl' is owned by 'soak-controller'; skipped, so this apply doesn't fight it"; }""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        unowned = tomllib.loads(files["controller/unowned.toml"])["app"]["soak-owned"]
        self.assertNotIn("owner", unowned)
        self.assertEqual(unowned["replicas"], 1)
        self.assertIn("wait 2 30", log)
        self.assertIn("done controller owner c0", log)

    def test_an_owner_apply_that_was_not_skipped_fails(self):
        result, log, files = self.run_hooks("feature_controller_cycle 3 || echo failed", extra="""
controller_wait() { echo 5; }
rel() { echo "app 'soak-owned' in namespace 'soak-ctl' updated"; }""")
        self.assertEqual(result.stdout.strip(), "failed", result.stderr + log)
        actions = [json.loads(line) for line in files["controller/actions.jsonl"].splitlines()]
        self.assertEqual([(a["kind"], a["outcome"]) for a in actions], [("scale", "ok"), ("owner", "failed")])

    def test_the_plan_names_each_cycles_items(self):
        result, _, _ = self.run_hooks('for i in 0 1 2 3 4 5 6 7; do echo "$i $(feature_controller_plan "$i" | tr "\\n" " ")"; done')
        lines = dict(line.split(" ", 1) for line in result.stdout.splitlines())
        planned = " ".join(lines.values()).split()
        for item, count in controller().required({"tier": "final"}).items():
            self.assertGreaterEqual(planned.count(item), count, item)
        fast = " ".join(lines[str(i)] for i in range(6)).split()
        for item, count in controller().required({"tier": "fast"}).items():
            self.assertGreaterEqual(fast.count(item), count, item)

    def test_collect_pulls_each_nodes_new_lines_once_and_the_leader_kills(self):
        events = [dict(ts=NOW, phase="fault:bun-kill-leader", target="rb-a-2"),
                  dict(ts=NOW + 1, phase="fault:bun-kill-follower", target="rb-a-3")]
        lines = "".join(json.dumps(event) + "\\n" for event in events)
        result, log, files = self.run_hooks(f"""printf '{lines}' > "$evidence/events.jsonl"
mkdir -p "$evidence/s1" "$evidence/s2"
feature_controller_collect "$evidence/s1" settle
feature_controller_collect "$evidence/s2" heavy""", extra="""
gsh() {
    if [ "$1" = 3 ]; then return 1; fi
    case $2 in *"jsonl; o=0;"*) printf '0\\n{"ts": 5, "kind": "alive", "stream": true}\\n' ;; *) printf '43\\n' ;; esac
}""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        first = [json.loads(line) for line in files["s1/controller-log.jsonl"].splitlines()]
        self.assertEqual(sorted(line["node"] for line in first), ["rb-a-1", "rb-a-2"])
        self.assertNotIn("s2/controller-log.jsonl", files)
        kills = [json.loads(line) for line in files["s1/controller-kills.jsonl"].splitlines()]
        self.assertEqual(kills, [dict(ts=NOW, target="rb-a-2")])
        self.assertNotIn("s2/controller-kills.jsonl", files)
        self.assertEqual(files["controller/offset-1"].strip(), str(len('{"ts": 5, "kind": "alive", "stream": true}\n')))

    def test_a_leader_kill_counts_once_not_again_when_it_settles(self):
        # #3220: the harness logs a fault twice under one phase, when it's
        # injected and when the cluster settles after it. Counting the settle
        # line too doubled the kills, and judged each drop twice.
        events = [dict(ts=NOW, phase="fault:bun-kill-leader", target="rb-a-2", command="kill -9 MainPID"),
                  dict(ts=NOW + 40, phase="fault:bun-kill-leader", verdict="settled", settle_seconds=40),
                  dict(ts=NOW + 400, phase="fault:bun-kill-leader", target="rb-a-1"),
                  dict(ts=NOW + 700, phase="fault:bun-kill-leader", verdict="fail", settle_seconds=300)]
        lines = "".join(json.dumps(event) + "\\n" for event in events)
        result, log, files = self.run_hooks(f"""printf '{lines}' > "$evidence/events.jsonl"
mkdir -p "$evidence/s1" "$evidence/controller"
controller_kills "$evidence/s1/controller-kills.jsonl"
""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        kills = [json.loads(line) for line in files["s1/controller-kills.jsonl"].splitlines()]
        self.assertEqual(kills, [dict(ts=NOW, target="rb-a-2"), dict(ts=NOW + 400, target="rb-a-1")])

    def test_teardown_deletes_the_controller_before_what_it_owns(self):
        result, log, _ = self.run_hooks("feature_controller_teardown")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("feature_delete controller soak-ctl/soak-controller soak-ctl/soak-owned", log)
        self.assertIn("rel token revoke soak-controller", log)

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck is not installed")
    def test_the_hooks_pass_shellcheck(self):
        result = subprocess.run(["shellcheck", "-x", str(FEATURE_SH)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    unittest.main()
