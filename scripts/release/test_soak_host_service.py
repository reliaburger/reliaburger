"""soak_host_service.py: the supervisor the 0.4.1 soak features run their
host servers under (a Git server, an S3 server), so a harness that dies
can't leave one running."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

import soak_host_service as service

SCRIPT = Path(__file__).resolve().parent / "soak_host_service.py"


def wait_for(predicate, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.1)
    return False


def gone(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    # A zombie still answers kill 0; ps says Z.
    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout.strip()
    return state == "" or state.startswith("Z")


class Supervisor(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.dir = str(self.root / "server")
        self.processes = []

    def tearDown(self):
        for process in self.processes:
            if process.poll() is None:
                process.kill()
                process.wait()
        info = service.read_json(Path(self.dir) / "pid.json")
        if isinstance(info, dict) and isinstance(info.get("child"), int):
            try:
                os.killpg(info["child"], signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        self.temporary.cleanup()

    def start(self, *extra, parent=None, command=("sleep", "300")):
        arguments = [sys.executable, str(SCRIPT), "run", "--dir", self.dir, "--max-seconds", "120", "--grace", "2",
                     *extra]
        if parent is not None:
            arguments += ["--parent", str(parent)]
        process = subprocess.Popen(arguments + ["--", *command], stdin=subprocess.DEVNULL,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.processes.append(process)
        self.assertTrue(wait_for(lambda: service.server_alive(self.dir) or process.poll() is not None))
        return process

    def child(self):
        return service.read_json(Path(self.dir) / "pid.json")["child"]

    def cli(self, *arguments):
        return subprocess.run([sys.executable, str(SCRIPT), *arguments], capture_output=True, text=True)

    def test_alive_while_the_server_runs_and_stop_takes_it_down(self):
        process = self.start()
        child = self.child()
        self.assertEqual(self.cli("alive", "--dir", self.dir).returncode, 0)
        self.assertEqual(self.cli("stop", "--dir", self.dir).returncode, 0)
        self.assertEqual(process.wait(timeout=20), 0)
        self.assertTrue(wait_for(lambda: gone(child)))
        self.assertNotEqual(self.cli("alive", "--dir", self.dir).returncode, 0)
        status = service.read_json(Path(self.dir) / "status.json")
        self.assertEqual(status["reason"], "stopped (SIGTERM)")
        self.assertFalse((Path(self.dir) / "pid.json").exists())

    def test_the_server_stops_when_the_harness_goes(self):
        harness = subprocess.Popen(["sleep", "300"])
        self.processes.append(harness)
        process = self.start(parent=harness.pid)
        child = self.child()
        harness.kill()
        harness.wait()
        self.assertEqual(process.wait(timeout=20), 0)
        self.assertTrue(wait_for(lambda: gone(child)))
        status = service.read_json(Path(self.dir) / "status.json")
        self.assertEqual((status["reason"], status["parent"]), ("the harness has gone", harness.pid))

    def test_the_server_stops_after_its_bound(self):
        arguments = [sys.executable, str(SCRIPT), "run", "--dir", self.dir, "--max-seconds", "1", "--", "sleep", "300"]
        process = subprocess.Popen(arguments, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.processes.append(process)
        self.assertEqual(process.wait(timeout=20), 0)
        self.assertEqual(service.read_json(Path(self.dir) / "status.json")["reason"], "over 1.0 s")

    def test_a_server_that_ignores_sigterm_is_killed_with_its_whole_group(self):
        process = self.start(command=("sh", "-c", "trap '' TERM; sleep 300 & wait"))
        child = self.child()
        self.assertEqual(self.cli("stop", "--dir", self.dir).returncode, 0)
        self.assertEqual(process.wait(timeout=30), 0)
        self.assertTrue(wait_for(lambda: gone(child)))
        leftover = subprocess.run(["pgrep", "-g", str(child)], capture_output=True, text=True).stdout.split()
        self.assertEqual(leftover, [])

    def test_a_server_that_exits_by_itself_is_recorded_and_its_data_removed(self):
        data = self.root / "data"
        data.mkdir()
        (data / "object").write_text("x")
        arguments = [sys.executable, str(SCRIPT), "run", "--dir", self.dir, "--max-seconds", "60",
                     "--remove", str(data), "--", "sh", "-c", "echo hello; exit 3"]
        process = subprocess.Popen(arguments, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.processes.append(process)
        self.assertEqual(process.wait(timeout=20), 0)
        status = service.read_json(Path(self.dir) / "status.json")
        self.assertEqual((status["reason"], status["exit"]), ("the server exited with status 3", 3))
        self.assertFalse(data.exists())
        self.assertIn("hello", (Path(self.dir) / "log").read_text())

    def test_stop_with_nothing_running_does_nothing(self):
        self.assertEqual(self.cli("stop", "--dir", self.dir).returncode, 0)
        self.assertNotEqual(self.cli("alive", "--dir", self.dir).returncode, 0)

    def test_a_reused_pid_is_not_taken_for_the_supervisor(self):
        Path(self.dir).mkdir()
        stranger = subprocess.Popen(["sleep", "300"])
        self.processes.append(stranger)
        service.write_json(Path(self.dir) / "pid.json", {"pid": stranger.pid, "child": stranger.pid})
        self.assertNotEqual(self.cli("alive", "--dir", self.dir).returncode, 0)
        self.assertEqual(self.cli("stop", "--dir", self.dir).returncode, 0)
        self.assertIsNone(stranger.poll())


class Actions(unittest.TestCase):
    def test_actions_drain_once_each_with_the_server_state(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory, out1, out2 = (Path(temporary) / name for name in ("dir", "s1", "s2"))
            out1.mkdir()
            out2.mkdir()
            self.assertEqual(service.main(["action", "--dir", str(directory), "--kind", "commit", "--id", "c0",
                                           "--start", "10", "--end", "20", "--outcome", "ok",
                                           "--field", "seconds=10", "--field", "sha=abc", "--detail", "d"]), 0)
            self.assertEqual(service.main(["drain", "--dir", str(directory), "--out", str(out1),
                                           "--name", "gitops", "--harness", "7"]), 0)
            service.main(["action", "--dir", str(directory), "--kind", "delete", "--id", "c1",
                          "--start", "30", "--end", "40", "--outcome", "failed"])
            service.main(["drain", "--dir", str(directory), "--out", str(out2), "--name", "gitops"])
            first = [json.loads(line) for line in (out1 / "gitops-actions.jsonl").read_text().splitlines()]
            second = [json.loads(line) for line in (out2 / "gitops-actions.jsonl").read_text().splitlines()]
            self.assertEqual(first, [dict(kind="commit", id="c0", start=10, end=20, outcome="ok", seconds=10,
                                          sha="abc", detail="d")])
            self.assertEqual([action["id"] for action in second], ["c1"])
            server = json.loads((out1 / "gitops-server.json").read_text())
            self.assertEqual((server["alive"], server["harness"]), (False, 7))

    def test_a_field_must_be_key_equals_value(self):
        with tempfile.TemporaryDirectory() as temporary:
            self.assertEqual(service.main(["action", "--dir", temporary, "--kind", "k", "--id", "i", "--start", "1",
                                           "--end", "2", "--outcome", "ok", "--field", "novalue"]), 2)


if __name__ == "__main__":
    unittest.main()
