"""The ingress soak feature (the soak coverage plan's chunk D, #2646): the
checks in soak_features/ingress.py, the host probe soak_ingress_probe.py
against a fake ingress on loopback, and the harness hooks in
sustained/features/ingress.sh with relish stubbed out. Nothing here needs a
cluster or a VM."""
import contextlib
import importlib.util
import json
import os
from pathlib import Path
import signal
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
PROBE = RELEASE / "soak_ingress_probe.py"
HOOKS = RELEASE / "sustained" / "features" / "ingress.sh"
NOW = 1_790_000_000


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ingress = load_module("soak_feature_ingress_under_test", RELEASE / "soak_features" / "ingress.py")
probe = load_module("soak_ingress_probe_under_test", PROBE)


def until(predicate, timeout=8.0, step=0.05):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(step)
    return predicate()


def events_of(directory):
    path = Path(directory) / "events.jsonl"
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


# --- the checks -------------------------------------------------------------------

QUIET = {"window": None, "since_close": 600, "cut": False}


class Snapshots:
    """A snapshot directory per check, with the probe's files in it."""

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.count = 0
        self.state = {}

    def snapshot(self, events=(), actions=(), status=None, forwards=None, drains=None):
        self.count += 1
        directory = Path(self.temporary.name) / f"snap-{self.count}"
        directory.mkdir()
        status = status if status is not None else {
            "pid": 4242, "parent": 100, "harness": 100, "alive": True, "updated": NOW,
            "ws": {"echoed": 50, "sent": 50}, "bg": {"polls": 300, "version": "g1"}}
        (directory / "ingress-probe.json").write_text(json.dumps(status))
        if events:
            (directory / "ingress-events.jsonl").write_text("".join(json.dumps(dict(QUIET, **event)) + "\n"
                                                                    for event in events))
        if actions:
            (directory / "ingress-actions.jsonl").write_text("".join(json.dumps(action) + "\n" for action in actions))
        if forwards is not None:
            (directory / "forwards.json").write_text(json.dumps(forwards))
        if drains is not None:
            (directory / "drain-drains.txt").write_text(drains)
        return directory

    def check(self, **files):
        return ingress.findings(self.state, self.snapshot(**files), NOW, False)

    def fails(self, found):
        return [item for item in found if item["severity"] == "fail"]

    def rows(self, tier="fast"):
        return {row["check"]: row for row in ingress.gates(self.state, {"tier": tier}, 3600)}


def roll(start=NOW - 300, end=NOW - 260, outcome="ok", identifier="c0-ws"):
    return {"kind": "ws-roll", "id": identifier, "start": start, "end": end, "outcome": outcome, "to": "g1"}


def switch(start=NOW - 200, end=NOW - 170, outcome="ok", identifier="c0-bg", direction="forward",
           old="g0", new="g1"):
    return {"kind": "bg-switch", "id": identifier, "start": start, "end": end, "outcome": outcome,
            "direction": direction, "from": old, "to": new}


class WebSocketChecks(Snapshots, unittest.TestCase):
    def test_no_probe_status_means_nothing_to_judge(self):
        directory = Path(self.temporary.name) / "light"
        directory.mkdir()
        self.assertEqual(ingress.findings(self.state, directory, NOW, False), [])

    def test_a_roll_drained_with_1001_and_a_quick_reconnect_passes(self):
        found = self.check(actions=[roll()], events=[
            {"probe": "ws", "kind": "closed", "ts": NOW - 270, "reason": "close:1001", "open_for": 600},
            {"probe": "ws", "kind": "connected", "ts": NOW - 269, "gap": 1.2, "attempts": 1}])
        self.assertEqual(self.fails(found), [])
        row = self.rows()["each soak-ws roll drains with Close 1001 and reconnects within 10 s"]
        self.assertEqual(row["verdict"], "PASS", row)
        self.assertIn("1 of 1 rolls", row["observed"])

    def test_a_drain_may_close_the_socket_after_the_apply_returns(self):
        # A node drains a socket to another node's retired instance for up to 30 s.
        found = self.check(actions=[roll(end=NOW - 260)], events=[
            {"probe": "ws", "kind": "closed", "ts": NOW - 230, "reason": "close:1001"}])
        self.assertEqual(self.fails(found), [])

    def test_a_close_without_a_roll_or_a_fault_fails(self):
        found = self.check(events=[{"probe": "ws", "kind": "closed", "ts": NOW - 10, "reason": "close:1001",
                                    "server": "default__soak-ws-1"}])
        self.assertEqual(len(self.fails(found)), 1)
        self.assertIn("no roll or fault", found[0]["detail"])
        self.assertEqual(self.rows()["echoes intact; no hang or unexplained drop"]["verdict"], "FAIL")

    def test_a_roll_that_ends_the_socket_without_1001_fails(self):
        for reason in ("eof", "reset", "hang", "close:1006"):
            with self.subTest(reason=reason):
                self.state = {}
                found = self.check(actions=[roll()], events=[
                    {"probe": "ws", "kind": "closed", "ts": NOW - 280, "reason": reason}])
                self.assertEqual(len(self.fails(found)), 1)
                self.assertIn("not a Close 1001", found[0]["detail"])
                row = self.rows()["each soak-ws roll drains with Close 1001 and reconnects within 10 s"]
                self.assertEqual(row["verdict"], "FAIL")

    def test_a_node_drain_that_closes_the_socket_with_1001_is_explained(self):
        # #3221: both fast passes' first "unexplained" drop was the drain
        # lane moving soak-ws off node 1, 24 s into a 36 s drain.
        drains = f"{NOW - 100} drain node=rb-a-1 done=36 uncordoned=1 left=stays:12 dips=none ok drained\n"
        found = self.check(drains=drains, events=[
            {"probe": "ws", "kind": "closed", "ts": NOW - 76, "reason": "close:1001", "open_for": 1008},
            {"probe": "ws", "kind": "connected", "ts": NOW - 75, "gap": 1.1, "attempts": 1}])
        self.assertEqual(self.fails(found), [])
        self.assertEqual(self.state["counts"]["ws_node_drains"], 1)
        row = self.rows()["echoes intact; no hang or unexplained drop"]
        self.assertEqual(row["verdict"], "PASS", row)
        self.assertIn("1 closed by a node drain", row["observed"])

    def test_a_node_drain_that_ends_the_socket_without_1001_fails(self):
        # #3221: the drain of the backend's node ended the socket with a bare
        # EOF, and the next handshake got a 502. A drain explains a Close
        # 1001, never a drop.
        drains = f"{NOW - 100} drain node=rb-a-2 done=37 uncordoned=0 left=blocked:1,stays:12 dips=none ok drained\n"
        found = self.check(drains=drains, events=[
            {"probe": "ws", "kind": "closed", "ts": NOW - 77, "reason": "eof", "open_for": 132}])
        self.assertEqual(len(self.fails(found)), 1)
        self.assertIn("during the drain of rb-a-2", found[0]["detail"])
        self.assertEqual(self.rows()["echoes intact; no hang or unexplained drop"]["verdict"], "FAIL")

    def test_a_drain_that_timed_out_covers_its_whole_budget(self):
        drains = f"{NOW - 700} drain node=rb-a-3 done=- uncordoned=0 left=moving:2 dips=none fail work still moving\n"
        found = self.check(drains=drains, events=[
            {"probe": "ws", "kind": "closed", "ts": NOW - 150, "reason": "close:1001"}])
        self.assertEqual(self.fails(found), [])

    def test_a_close_long_after_a_drain_is_not_its(self):
        drains = f"{NOW - 300} drain node=rb-a-1 done=36 uncordoned=1 left=stays:12 dips=none ok drained\n"
        found = self.check(drains=drains, events=[
            {"probe": "ws", "kind": "closed", "ts": NOW - 10, "reason": "close:1001"}])
        self.assertEqual(len(self.fails(found)), 1)
        self.assertIn("no roll or fault", found[0]["detail"])

    def test_a_fault_window_its_aftermath_or_a_cut_forward_excuse_a_drop(self):
        cases = {
            "window": ({"window": "power-off"}, None),
            "just after": ({"since_close": 12}, None),
            "probe saw the cut": ({"cut": True}, None),
            "check saw the cut": ({}, [{"node": "rb-a-1", "name": "ingress", "port": 28080, "host": "timeout",
                                        "guest": "ok"}]),
        }
        for name, (context, forwards) in cases.items():
            with self.subTest(name):
                self.state = {}
                found = self.check(forwards=forwards, events=[
                    dict({"probe": "ws", "kind": "closed", "ts": NOW - 10, "reason": "eof"}, **context),
                    dict({"probe": "ws", "kind": "connected", "ts": NOW - 5, "gap": 95}, **context)])
                self.assertEqual(self.fails(found), [])
                self.assertEqual(self.state["counts"]["ws_excused"], 1)

    def test_a_slow_reconnect_fails_unless_its_close_was_excused(self):
        found = self.check(events=[{"probe": "ws", "kind": "connected", "ts": NOW, "gap": 25, "attempts": 20}])
        self.assertEqual(len(self.fails(found)), 1)
        self.assertIn("25 s", found[0]["detail"])
        self.state = {}
        found = self.check(events=[{"probe": "ws", "kind": "connected", "ts": NOW, "gap": 25,
                                    "close_context": {"window": "chaos-kill"}}])
        self.assertEqual(self.fails(found), [])

    def test_an_outage_that_outlasts_its_window_fails(self):
        found = self.check(events=[{"probe": "ws", "kind": "down", "ts": NOW, "down_for": 70, "error": "refused",
                                    "close_context": {"window": "power-off"}}])
        self.assertEqual(len(self.fails(found)), 1)
        found = self.check(events=[{"probe": "ws", "kind": "down", "ts": NOW, "down_for": 70, "window": "power-off"}])
        self.assertEqual(self.fails(found), [])

    def test_nothing_excuses_a_wrong_echo(self):
        found = self.check(events=[{"probe": "ws", "kind": "wrong-echo", "ts": NOW, "expected": "a-1", "got": "a-2",
                                    "window": "power-off"}])
        self.assertEqual(len(self.fails(found)), 1)

    def test_streams_whole_pass_and_broken_ones_fail_outside_windows(self):
        found = self.check(events=[
            {"probe": "stream", "kind": "result", "ts": NOW - 20, "ok": True, "delay": 5},
            {"probe": "stream", "kind": "result", "ts": NOW - 10, "ok": False, "delay": 5, "error": "timeout",
             "window": "pulse"}])
        self.assertEqual(self.fails(found), [])
        self.assertEqual(self.rows()["podinfo's chunked stream arrives whole and unbuffered"]["verdict"], "PASS")
        found = self.check(events=[{"probe": "stream", "kind": "result", "ts": NOW, "ok": False, "delay": 5,
                                    "error": "the headers came after 5.1 s, with the body: buffered, not streamed"}])
        self.assertIn("buffered", self.fails(found)[0]["detail"])
        self.assertEqual(self.rows()["podinfo's chunked stream arrives whole and unbuffered"]["verdict"], "FAIL")


class BlueGreenChecks(Snapshots, unittest.TestCase):
    def test_a_switch_with_a_short_overlap_is_clean(self):
        found = self.check(actions=[switch()], events=[
            {"probe": "bg", "kind": "version", "ts": NOW - 190, "from": "g0", "to": "g1"},
            {"probe": "bg", "kind": "version", "ts": NOW - 189.8, "from": "g1", "to": "g0"},
            {"probe": "bg", "kind": "version", "ts": NOW - 189.6, "from": "g0", "to": "g1"}])
        self.assertEqual(self.fails(found), [])
        row = self.rows()["switches with no failed request and no flip-back"]
        self.assertEqual(row["verdict"], "PASS", row)
        self.assertIn("overlap up to 0.4 s with 1 answers from blue", row["observed"])

    def test_the_old_version_answering_after_the_switch_fails(self):
        self.check(actions=[switch()], events=[{"probe": "bg", "kind": "version", "ts": NOW - 190, "from": "g0",
                                                 "to": "g1"}])
        found = self.check(events=[{"probe": "bg", "kind": "version", "ts": NOW - 100, "from": "g1", "to": "g0"}])
        self.assertEqual(len(self.fails(found)), 1)
        self.assertIn("no switch in progress", found[0]["detail"])

    def test_a_version_the_switch_does_not_name_fails(self):
        found = self.check(actions=[switch()], events=[{"probe": "bg", "kind": "version", "ts": NOW - 190,
                                                         "from": "g0", "to": "g7"}])
        self.assertEqual(len(self.fails(found)), 1)
        self.assertEqual(self.rows()["switches with no failed request and no flip-back"]["verdict"], "FAIL")

    def test_a_failed_request_during_a_switch_fails_it(self):
        found = self.check(actions=[switch()], events=[{"probe": "bg", "kind": "failed", "ts": NOW - 185, "count": 2,
                                                         "first": NOW - 186, "last": NOW - 185.8,
                                                         "first_error": "status 502", "last_error": "status 502"}])
        self.assertIn("during c0-bg", self.fails(found)[0]["detail"])
        row = self.rows()["switches with no failed request and no flip-back"]
        self.assertEqual(row["verdict"], "FAIL")
        self.assertIn("0 of 1 switches clean", row["observed"])

    def test_failed_requests_outside_any_switch_are_counted_apart(self):
        # The fourth fast pass's 297 mixed switch failures with a 5-minute
        # outage no switch was running in; the row tells them apart.
        found = self.check(actions=[switch()], events=[
            {"probe": "bg", "kind": "failed", "ts": NOW - 185, "count": 2, "first": NOW - 186, "last": NOW - 185.8,
             "first_error": "status 502", "last_error": "status 502"},
            {"probe": "bg", "kind": "failed", "ts": NOW - 20, "count": 31, "first": NOW - 50, "last": NOW - 20,
             "first_error": "status 503", "last_error": "status 503"}])
        self.assertNotIn("during", self.fails(found)[1]["detail"])
        row = self.rows()["switches with no failed request and no flip-back"]
        self.assertEqual(row["verdict"], "FAIL")
        self.assertIn("33 failed requests (2 during a switch, 31 outside any)", row["observed"])

    def test_failed_requests_in_a_fault_window_are_excused(self):
        found = self.check(events=[{"probe": "bg", "kind": "failed", "ts": NOW, "count": 40, "first_error": "refused",
                                    "window": "node-delay"}])
        self.assertEqual(self.fails(found), [])

    def test_a_bad_green_taking_traffic_always_fails(self):
        found = self.check(events=[{"probe": "bg", "kind": "version", "ts": NOW, "from": "g2", "to": "g3-bad",
                                    "window": "power-off"}])
        self.assertIn("took traffic", self.fails(found)[0]["detail"])

    def test_the_first_answer_a_probe_sees_is_not_a_change(self):
        self.assertEqual(self.check(events=[{"probe": "bg", "kind": "version", "ts": NOW, "from": None,
                                             "to": "g4"}]), [])

    def test_a_failed_action_fails_and_is_kept_once(self):
        action = switch(outcome="failed", direction="rollback")
        action["detail"] = "the ingress still answered g1 120 s after the rollback"
        found = self.check(actions=[action])
        self.assertIn("rollback", self.fails(found)[0]["detail"])
        self.assertEqual(self.check(actions=[action]), [])
        self.assertEqual(len(self.state["actions"]), 1)

    def test_a_refused_bad_green_passes_its_row(self):
        self.check(actions=[{"kind": "bad-green", "id": "c2-bad", "start": NOW - 100, "end": NOW - 40,
                             "outcome": "ok", "bad": "g2-bad", "from": "g0", "to": "g0"}])
        row = self.rows()["a green that fails its health check never takes traffic"]
        self.assertEqual(row["verdict"], "PASS", row)


class ProbeHealth(Snapshots, unittest.TestCase):
    def test_a_dead_probe_fails(self):
        found = self.check(status={"pid": 7, "parent": 100, "harness": 100, "alive": False, "updated": NOW - 900})
        self.assertEqual(self.fails(found)[0]["check"], "ingress-probe")

    def test_a_probe_from_an_earlier_harness_process_is_a_warning(self):
        found = self.check(status={"pid": 7, "parent": 99, "harness": 100, "alive": False})
        self.assertEqual([item["severity"] for item in found], ["warn"])

    def test_a_probe_that_stopped_writing_fails(self):
        found = self.check(status={"pid": 7, "parent": 100, "harness": 100, "alive": True, "updated": NOW - 300})
        self.assertIn("300 s", self.fails(found)[0]["detail"])

    def test_echoes_add_up_across_probe_processes(self):
        self.check(status={"pid": 7, "alive": True, "updated": NOW, "ws": {"echoed": 30}})
        self.check(status={"pid": 7, "alive": True, "updated": NOW, "ws": {"echoed": 40}})
        self.check(status={"pid": 8, "alive": True, "updated": NOW, "ws": {"echoed": 5}})
        self.assertIn("45 echoes", self.rows()["echoes intact; no hang or unexplained drop"]["observed"])


class RecordAndInventory(Snapshots, unittest.TestCase):
    def test_a_final_owes_four_rolls_and_switches_and_one_bad_green(self):
        self.assertEqual(ingress.required({"tier": "final"}), {
            "feature:ingress:ws-roll": 4, "feature:ingress:bg-switch": 4, "feature:ingress:bad-green": 1})
        self.assertEqual(ingress.required({"tier": "fast"})["feature:ingress:ws-roll"], 1)
        self.assertNotIn("feature:ingress:bad-green", ingress.required({"tier": "custom"}))

    def test_one_roll_passes_a_fast_tier_but_not_a_final(self):
        self.check(actions=[roll()], events=[{"probe": "ws", "kind": "closed", "ts": NOW - 270,
                                              "reason": "close:1001"}])
        check = "each soak-ws roll drains with Close 1001 and reconnects within 10 s"
        self.assertEqual(self.rows("fast")[check]["verdict"], "PASS")
        self.assertEqual(self.rows("final")[check]["verdict"], "FAIL")

    def test_an_empty_run_fails_every_row(self):
        self.assertEqual({row["verdict"] for row in ingress.gates({}, {"tier": "final"}, 0)}, {"FAIL"})

    def test_the_checker_keeps_its_failures_on_probation(self):
        self.assertIs(ingress.PROBATION, True)
        snapshot = self.snapshot(events=[{"probe": "ws", "kind": "wrong-echo", "ts": NOW, "expected": "a",
                                          "got": "b"}])
        checker.forget_feature_modules()
        self.addCleanup(checker.forget_feature_modules)
        state = {}
        found = checker.feature_findings(state, {"features": ["ingress"]}, snapshot, NOW, False)
        self.assertEqual([item["severity"] for item in found], ["warn"])
        self.assertTrue(found[0]["detail"].startswith("probation: "))
        self.assertIn("ingress", state["feature_probation"])


# --- the probe --------------------------------------------------------------------

def server_frame(opcode, payload):
    return struct.pack("!BB", 0x80 | opcode, len(payload)) + payload


class FakeIngress:
    """Loopback stand-in for node 1's ingress: podinfo's /ws/echo and
    /chunked/N on ws.soak.localhost, and the blue-green app on
    bg.soak.localhost. Tests flip its attributes to misbehave."""

    def __init__(self):
        self.version = "g0"
        self.bg_status = 200
        self.echo = True
        self.buffer_stream = False
        self.sockets = []
        self.lock = threading.Lock()
        fake = self

        class Handler(socketserver.BaseRequestHandler):
            def handle(self):
                fake.handle(self.request)

        class Server(socketserver.ThreadingTCPServer):
            daemon_threads = True
            allow_reuse_address = True

        self.server = Server(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    @property
    def port(self):
        return self.server.server_address[1]

    def shutdown(self):
        self.server.shutdown()
        self.server.server_close()
        with self.lock:
            for sock in self.sockets:
                with contextlib.suppress(OSError):
                    sock.close()

    def close_websockets(self, code):
        with self.lock:
            sockets, self.sockets = self.sockets, []
        for sock in sockets:
            with contextlib.suppress(OSError):
                sock.sendall(server_frame(0x8, struct.pack("!H", code)))
                sock.shutdown(socket.SHUT_WR)

    def handle(self, sock):
        data = b""
        while True:
            while b"\r\n\r\n" not in data:
                chunk = sock.recv(4096)
                if not chunk:
                    return
                data += chunk
            head, data = data.split(b"\r\n\r\n", 1)
            lines = head.decode().split("\r\n")
            path = lines[0].split()[1]
            headers = {name.strip().lower(): value.strip() for name, value in
                       (line.split(":", 1) for line in lines[1:])}
            if headers.get("upgrade", "").lower() == "websocket":
                return self.websocket(sock, headers, data)
            if path.startswith("/chunked/"):
                return self.chunked(sock, int(path.rsplit("/", 1)[1]))
            body = f"soak-bluegreen {self.version}\n".encode()
            status = self.bg_status
            sock.sendall(f"HTTP/1.1 {status} X\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body)

    def websocket(self, sock, headers, leftover):
        import base64
        import hashlib
        accept = base64.b64encode(hashlib.sha1((headers["sec-websocket-key"] + probe.GUID).encode()).digest())
        sock.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                     b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        with self.lock:
            self.sockets.append(sock)
        buffer = bytearray(leftover)
        sock.sendall(server_frame(0x1, json.dumps({"ts": "now", "server": "fake-0"}).encode()))
        while True:
            frame = probe.parse_frame(buffer)
            if frame is None:
                try:
                    chunk = sock.recv(4096)
                except OSError:
                    return
                if not chunk:
                    return
                buffer.extend(chunk)
                continue
            _, opcode, payload = frame
            if opcode == 0x8:
                with contextlib.suppress(OSError):
                    sock.sendall(server_frame(0x8, payload[:2]))
                return
            if opcode == 0x1 and self.echo:
                sock.sendall(server_frame(0x1, json.dumps({"ts": "now", "msg": payload.decode()}).encode()))

    def chunked(self, sock, delay):
        head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n"
        body = json.dumps({"delay": delay}).encode()
        tail = f"{len(body):x}\r\n".encode() + body + b"\r\n0\r\n\r\n"
        if self.buffer_stream:
            time.sleep(delay)
            sock.sendall(head + tail)
        else:
            sock.sendall(head)
            time.sleep(delay)
            sock.sendall(tail)
        sock.close()


class Probe(unittest.TestCase):
    """The probe as the harness runs it, against FakeIngress."""

    def setUp(self):
        self.fake = FakeIngress()
        self.addCleanup(self.fake.shutdown)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.evidence = Path(temporary.name)
        self.directory = self.evidence / "ingress"
        self.directory.mkdir()

    def start(self, parent=None, *extra):
        log = open(self.directory / "probe.log", "a")
        self.addCleanup(log.close)
        process = subprocess.Popen(
            [sys.executable, str(PROBE), "run", "--dir", str(self.directory), "--port", str(self.fake.port),
             "--evidence", str(self.evidence), "--parent", str(parent or os.getpid()), "--ws-interval", "0.1",
             "--echo-timeout", "1", "--bg-interval", "0.05", "--stream-every", "0.3", "--stream-delay", "1",
             "--status-every", "0.1", "--join-timeout", "2", *extra],
            stdout=subprocess.DEVNULL, stderr=log)
        self.addCleanup(self.stop, process)
        self.assertTrue(until(lambda: probe.probe_pid(self.directory) == process.pid), "the probe never started")
        return process

    def stop(self, process):
        if process.poll() is None:
            process.kill()
            process.wait()

    def status(self):
        return probe.read_json(self.directory / "status.json") or {}

    def kinds(self):
        return [(event["probe"], event["kind"]) for event in events_of(self.directory)]

    def test_it_echoes_reads_versions_and_streams_until_stopped(self):
        process = self.start()
        self.assertTrue(until(lambda: self.status().get("ws", {}).get("echoed", 0) >= 5), self.status())
        self.assertEqual(self.status()["ws"].get("wrong", 0), 0)
        self.assertEqual(self.status()["ws"]["server"], "fake-0")
        self.assertTrue(until(lambda: self.status().get("bg", {}).get("version") == "g0"))
        self.fake.version = "g1"
        self.assertTrue(until(lambda: ("bg", "version") in self.kinds()
                              and any(e.get("to") == "g1" for e in events_of(self.directory))))
        streams = until(lambda: [e for e in events_of(self.directory) if e["probe"] == "stream"], timeout=10)
        self.assertTrue(streams[0]["ok"], streams[0])
        self.assertEqual(subprocess.run([sys.executable, str(PROBE), "stop", "--dir", str(self.directory)]).returncode, 0)
        self.assertEqual(process.wait(timeout=10), 0)
        self.assertFalse((self.directory / "pid.json").exists())
        self.assertEqual(events_of(self.directory)[-1]["kind"], "stopped")

    def test_a_1001_close_is_recorded_and_the_socket_reconnects(self):
        self.start()
        self.assertTrue(until(lambda: self.status().get("ws", {}).get("echoed", 0) >= 2))
        self.fake.close_websockets(1001)
        closed = until(lambda: [e for e in events_of(self.directory) if e["kind"] == "closed"])
        self.assertEqual(closed[0]["reason"], "close:1001")
        connected = until(lambda: [e for e in events_of(self.directory) if e["kind"] == "connected"
                                   and e.get("gap") is not None])
        self.assertLess(connected[0]["gap"], 3)

    def test_a_socket_that_stops_echoing_is_a_hang(self):
        self.start()
        self.assertTrue(until(lambda: self.status().get("ws", {}).get("echoed", 0) >= 2))
        self.fake.echo = False
        closed = until(lambda: [e for e in events_of(self.directory) if e["kind"] == "closed"])
        self.assertEqual(closed[0]["reason"], "hang")

    def test_failures_carry_the_fault_window_from_the_soak_state(self):
        (self.evidence / "state.json").write_text(json.dumps({"window": "power-off", "window_closed_at": 1,
                                                              "host_forward": {"rb-a-1 28080": {}}}))
        self.start()
        self.fake.bg_status = 502
        time.sleep(0.5)
        self.fake.bg_status = 200
        failed = until(lambda: [e for e in events_of(self.directory) if e["kind"] == "failed"])
        self.assertEqual(failed[0]["window"], "power-off")
        self.assertEqual(failed[0]["first_error"], "status 502")
        self.assertGreater(failed[0]["count"], 1)

    def test_a_buffered_stream_is_not_streamed(self):
        self.fake.buffer_stream = True
        self.start()
        stream = until(lambda: [e for e in events_of(self.directory) if e["probe"] == "stream"], timeout=10)
        self.assertFalse(stream[0]["ok"])
        self.assertTrue(stream[0]["whole"])
        self.assertIn("buffered", stream[0]["error"])

    def test_it_stops_when_the_harness_process_goes(self):
        parent = subprocess.Popen(["sleep", "60"])
        process = self.start(parent.pid)
        parent.kill()
        parent.wait()
        self.assertEqual(process.wait(timeout=10), 0)
        self.assertEqual(events_of(self.directory)[-1]["reason"], "the harness has gone")

    def test_alive_and_stop_never_touch_a_reused_pid(self):
        stranger = subprocess.Popen(["sleep", "60"])
        self.addCleanup(stranger.wait)
        self.addCleanup(stranger.kill)
        probe.write_json(self.directory / "pid.json", {"pid": stranger.pid})
        self.assertEqual(probe.main(["alive", "--dir", str(self.directory)]), 1)
        self.assertEqual(probe.main(["stop", "--dir", str(self.directory)]), 0)
        self.assertIsNone(stranger.poll())


class ProbeFiles(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name) / "ingress"
        self.directory.mkdir()
        self.out = Path(temporary.name) / "snap"
        self.out.mkdir()

    def test_drain_copies_each_whole_line_once(self):
        events = self.directory / "events.jsonl"
        events.write_text('{"n": 1}\n{"n": 2}\n{"n": 3')
        probe.drain(self.directory, self.out, harness=5)
        self.assertEqual((self.out / "ingress-events.jsonl").read_text(), '{"n": 1}\n{"n": 2}\n')
        status = json.loads((self.out / "ingress-probe.json").read_text())
        self.assertEqual((status["alive"], status["harness"]), (False, 5))
        with open(events, "a") as file:
            file.write('}\n{"n": 4}\n')
        (self.out / "ingress-events.jsonl").unlink()
        probe.drain(self.directory, self.out)
        self.assertEqual((self.out / "ingress-events.jsonl").read_text(), '{"n": 3}\n{"n": 4}\n')
        (self.out / "ingress-events.jsonl").unlink()
        probe.drain(self.directory, self.out)
        self.assertFalse((self.out / "ingress-events.jsonl").exists())

    def test_actions_are_recorded_for_the_next_drain(self):
        probe.main(["action", "--dir", str(self.directory), "--kind", "bg-switch", "--id", "c1-bg", "--start", "10",
                    "--end", "20", "--outcome", "ok", "--direction", "rollback", "--from", "g1", "--to", "g0"])
        probe.drain(self.directory, self.out)
        action = json.loads((self.out / "ingress-actions.jsonl").read_text())
        self.assertEqual(action, {"kind": "bg-switch", "id": "c1-bg", "start": 10, "end": 20, "outcome": "ok",
                                  "direction": "rollback", "from": "g1", "to": "g0"})

    def test_wait_version_waits_for_a_steady_answer(self):
        status = self.directory / "status.json"
        probe.write_json(status, {"bg": {"version": "g1"}})

        def flip():
            time.sleep(0.3)
            probe.write_json(status, {"bg": {"version": "g2"}})

        threading.Thread(target=flip).start()
        output = subprocess.run([sys.executable, str(PROBE), "wait-version", "--dir", str(self.directory), "--not", "g1",
                                 "--stable", "0.3", "--timeout", "5", "--poll", "0.05"], capture_output=True, text=True)
        self.assertEqual((output.returncode, output.stdout), (0, "g2\n"))
        output = subprocess.run([sys.executable, str(PROBE), "wait-version", "--dir", str(self.directory), "--is", "g3",
                                 "--timeout", "0.3", "--poll", "0.05"], capture_output=True, text=True)
        self.assertEqual((output.returncode, output.stdout), (1, "g2\n"))

    def test_events_stop_growing_at_the_limit(self):
        recorder = probe.Recorder(self.directory, None, 28080)
        recorder.size = probe.EVENT_LIMIT_BYTES - 10
        recorder.emit("bg", "version", **{"from": "g0", "to": "g1"})
        recorder.events.close()
        self.assertEqual(recorder.snapshot()["events"], {"written": 0, "dropped": 1})

    def test_frames_round_trip_and_oversized_ones_are_refused(self):
        buffer = bytearray(probe.build_frame(0x1, b"x" * 300, mask=b"abcd"))
        self.assertEqual(probe.parse_frame(buffer), (True, 0x1, b"x" * 300))
        self.assertEqual(buffer, bytearray())
        self.assertIsNone(probe.parse_frame(bytearray(probe.build_frame(0x1, b"hello")[:4])))
        with self.assertRaises(probe.ProtocolError):
            probe.parse_frame(bytearray(struct.pack("!BBQ", 0x81, 127, 1 << 30)))

    def test_podinfo_echoes_and_server_notes_are_told_apart(self):
        self.assertEqual(probe.echoed_text(b'{"ts": "t", "msg": "soak-1-1"}'), ("echo", "soak-1-1"))
        self.assertEqual(probe.echoed_text(b'{"ts": "t", "server": "default__soak-ws-0"}'),
                         ("server", "default__soak-ws-0"))
        self.assertEqual(probe.echoed_text(b"soak-1-2"), ("echo", "soak-1-2"))
        self.assertEqual(probe.echoed_text(b'{"ts": "t", "something": "else"}'), ("other", None))


# --- the harness hooks ------------------------------------------------------------

def hooks(body, extra=""):
    """Run BODY with ingress.sh sourced and relish, the metadata and the
    harness's helpers stubbed; returns (log, result)."""
    with tempfile.TemporaryDirectory() as directory:
        log = Path(directory) / "log"
        log.touch()
        script = f"""set -euo pipefail
evidence={directory}; repository={RELEASE.parent.parent}; ingress_port=1; LOG={log}
mkdir -p "$evidence/ingress"
. "{RELEASE / "sustained" / "feature-layer.sh"}"
. "{HOOKS}"
mkdir -p "$evidence/meta"
meta() {{ echo "meta $*" >> "$LOG"; echo "${{2#json:}}" > "$evidence/meta/$1"; }}
meta_get() {{ cat "$evidence/meta/$1" 2> /dev/null || true; }}
feature_done() {{ echo "done $*" >> "$LOG"; }}
rel() {{ echo "rel $*" >> "$LOG"; rel_status "$@"; }}
rel_status() {{ return 0; }}
instances_json() {{ echo '[{{"app_name": "soak-bluegreen", "state": "ready"}}, {{"app_name": "soak-bluegreen", "state": "ready"}}]'; }}
ingress_probe() {{
    echo "probe $*" >> "$LOG"
    case $1 in
        version) echo g0 ;;
        wait-version) echo g1 ;;
    esac
}}
sleep() {{ :; }}
{extra}
{body}
"""
        result = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=60)
        return log.read_text(), result


class Hooks(unittest.TestCase):
    def manifest(self, app, version):
        log, result = hooks(f"ingress_{app}_manifest {version}")
        self.assertEqual(result.returncode, 0, result.stderr)
        return tomllib.loads(result.stdout)

    def test_the_manifests_parse_and_keep_to_the_soak_policies(self):
        for app, name, version in (("ws", "soak-ws", "g3"), ("bg", "soak-bluegreen", "g4"),
                                   ("bg", "soak-bluegreen", "g5-bad")):
            with self.subTest(version=version):
                spec = self.manifest(app, version)["app"][name]
                self.assertIn("@sha256:", spec["image"])
                self.assertIn("memory", spec)
                self.assertEqual(spec["replicas"], 2)
                self.assertIn(version, json.dumps(spec["env"]))
        ws = self.manifest("ws", "g0")["app"]["soak-ws"]
        # podinfo's image has no Entrypoint, so `args` alone replaces its Cmd
        # and runc is asked to run `--port=9898` (#2689): name the binary.
        self.assertEqual(ws["command"][0], "./podinfo")
        self.assertNotIn("args", ws)
        self.assertTrue(ws["ingress"]["websocket"])
        self.assertEqual(ws["ingress"]["host"], "ws.soak.localhost")
        bg = self.manifest("bg", "g0")["app"]["soak-bluegreen"]
        self.assertEqual(bg["deploy"]["strategy"], "blue-green")
        self.assertEqual(bg["placement"]["required"], ["soak-bluegreen=yes"])
        self.assertEqual(bg["ingress"]["host"], "bg.soak.localhost")
        self.assertIn("*-bad) ;;", bg["command"][2])

    def test_a_version_that_is_not_one_is_refused(self):
        for call in ("ingress_ws_manifest g1-bad", "ingress_bg_manifest 3", "ingress_bg_manifest 'g1; rm'"):
            with self.subTest(call=call):
                self.assertNotEqual(hooks(call)[1].returncode, 0)

    def test_only_node_3_gets_the_label(self):
        log, result = hooks('settings=()\nfor n in 1 2 3; do feature_ingress_configure "$n"; done\n'
                            'echo "settings ${settings[*]}" >> "$LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('settings node.labels.soak-bluegreen="yes"', log)
        self.assertEqual(log.count("meta deviations+"), 1)

    def test_the_plan_names_each_cycles_items(self):
        log, result = hooks('for i in 0 1 2 3 4 5 6 7; do echo "$i $(feature_ingress_plan "$i" | tr "\\n" " ")"; done')
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = result.stdout.splitlines()
        self.assertEqual(lines[0], "0 feature:ingress:ws-roll feature:ingress:bg-switch ")
        self.assertEqual(lines[2], "2 feature:ingress:ws-roll feature:ingress:bad-green ")
        self.assertEqual(sum("bg-switch" in line for line in lines), 7)
        self.assertEqual(log, "")

    def test_a_cycle_rolls_soak_ws_and_switches_soak_bluegreen(self):
        log, result = hooks("feature_ingress_cycle 0")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("rel apply --wait --timeout 180s -f", log)
        self.assertTrue((log.index("ws-g1.toml") < log.index("bg-g1.toml")), log)
        self.assertIn("probe action --dir", log)
        self.assertIn("--kind ws-roll --id c0-ws", log)
        self.assertIn("--kind bg-switch --id c0-bg", log)
        self.assertIn("--direction forward --from g0 --to g1", log)
        self.assertIn("done ingress ws-roll c0-ws", log)
        self.assertIn("done ingress bg-switch c0-bg", log)

    def test_an_odd_cycle_rolls_back(self):
        log, result = hooks("feature_ingress_cycle 1")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("rel rollback soak-bluegreen", log)
        self.assertIn("--direction rollback --from g0 --to g1", log)

    def test_a_bad_green_must_fail_its_rollout_and_is_rolled_back(self):
        refused = 'rel_status() { case "$*" in *bg-g1-bad.toml*) return 1 ;; esac; }'
        log, result = hooks("feature_ingress_cycle 2", extra=refused)
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("rel rollback soak-bluegreen", log)
        self.assertIn("--kind bad-green --id c2-bad", log)
        self.assertIn("--outcome ok", log)
        self.assertIn("done ingress bad-green c2-bad", log)
        log, result = hooks("feature_ingress_cycle 2")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--outcome failed --detail the bad green g1-bad rolled out", log)
        self.assertNotIn("done ingress bad-green", log)

    def test_a_failed_roll_is_recorded_and_fails_the_slot(self):
        failing = 'rel_status() { case "$*" in *ws-g1.toml*) return 1 ;; esac; }'
        log, result = hooks("feature_ingress_cycle 4", extra=failing)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--kind ws-roll --id c4-ws", log)
        self.assertIn("--outcome failed --detail relish apply --wait exited 1", log)
        self.assertIn("done ingress bg-switch c4-bg", log)

    def test_versions_carry_on_from_the_metadata(self):
        log, result = hooks("meta ingress_ws_version 6\nmeta ingress_bg_version 6\nfeature_ingress_cycle 4")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("ws-g7.toml", log)
        self.assertIn("bg-g7.toml", log)
        self.assertIn("meta ingress_bg_version json:7", log)

    def test_the_setup_applies_the_current_versions_and_starts_the_probe(self):
        log, result = hooks("meta ingress_bg_version 3\nfeature_ingress_applied")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("ws-g0.toml", log)
        self.assertIn("bg-g3.toml", log)
        self.assertIn("--timeout 300s", log)
        self.assertIn("probe alive --dir", log)

    def test_the_real_probe_starts_once_and_finish_stops_it(self):
        script = ('unset -f ingress_probe sleep\n'
                  'ingress_probe() { python3 "$repository/scripts/release/soak_ingress_probe.py" "$@"; }\n'
                  'duration=60; quiet_tail=0\n'
                  'ingress_probe_ensure\n'
                  'first=$(cat "$evidence/ingress/pid.json")\n'
                  'ingress_probe_ensure\n'
                  '[ "$first" = "$(cat "$evidence/ingress/pid.json")" ] || { echo "started twice" >&2; exit 3; }\n'
                  'feature_ingress_finish\n'
                  'if ingress_probe alive --dir "$evidence/ingress"; then echo "still alive" >&2; exit 4; fi\n')
        log, result = hooks(script)
        self.assertEqual(result.returncode, 0, result.stderr)


class Teardown(unittest.TestCase):
    """Dropped at setup, ingress deletes both apps its manifests apply."""

    def test_teardown_deletes_every_app_ingress_applies(self):
        import test_soak_feature_layer as layer
        deleted, result = layer.teardown_deletes("ingress")
        self.assertEqual(result.returncode, 0, result.stderr)
        applied = set()
        for manifest in ("ingress_ws_manifest g1", "ingress_bg_manifest g1"):
            text = subprocess.run(["bash", "-c", f'. "{HOOKS}"; {manifest}'], capture_output=True, text=True,
                                  check=True).stdout
            applied |= layer.workloads_in(text)
        self.assertEqual(applied, {("default", "soak-ws"), ("default", "soak-bluegreen")})
        self.assertEqual(deleted, applied)


if __name__ == "__main__":
    unittest.main()
