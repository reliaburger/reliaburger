"""Every Python HTTP server the repository starts binds without a reverse
DNS lookup (#3051).

`http.server.HTTPServer.server_bind` asks `socket.getfqdn` for the name of
the address it has bound, before it calls `listen`. On one Mac that lookup
took 35 seconds, so every server listened 35 seconds late. Each test here
makes `socket.getfqdn` raise, so a server that still looks its address up
fails at once instead of only on a slow host.
"""
import contextlib
import io
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(ROOT / "scripts" / "test-images"))

import job_soak  # noqa: E402
import mirror  # noqa: E402
import no_lookup_http  # noqa: E402
import require_fast_lookup  # noqa: E402
import soak_alert_receiver  # noqa: E402


def no_lookup(*_):
    raise AssertionError("socket.getfqdn was called: the server looked up its own name")


@contextlib.contextmanager
def serving(server):
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join(5)


class Ok(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"ok")


def fetch(port, path="/", host="127.0.0.1"):
    with urllib.request.urlopen(f"http://{host}:{port}{path}", timeout=5) as response:
        return response.read()


@mock.patch("socket.getfqdn", no_lookup)
class ServersBindWithoutLookup(unittest.TestCase):
    def test_the_http_server_binds_and_serves_without_a_lookup(self):
        server = no_lookup_http.HTTPServer(("127.0.0.1", 0), Ok)
        self.assertEqual(server.server_name, "127.0.0.1")
        self.assertEqual(server.server_port, server.server_address[1])
        with serving(server):
            self.assertEqual(fetch(server.server_port), b"ok")

    def test_the_threading_http_server_binds_and_serves_without_a_lookup(self):
        server = no_lookup_http.ThreadingHTTPServer(("127.0.0.1", 0), Ok)
        self.assertTrue(server.daemon_threads)
        with serving(server):
            self.assertEqual(fetch(server.server_port), b"ok")

    def test_the_command_line_server_serves_its_directory_without_a_lookup(self):
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "version").write_text("v1\n")
            server = no_lookup_http.make_server(0, "127.0.0.1", directory)
            with serving(server), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(fetch(server.server_port, "/version"), b"v1\n")

    def test_the_command_line_server_with_no_bind_listens_on_every_address(self):
        # As `python3 -m http.server` does: dual-stack where there is IPv6.
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "version").write_text("v1\n")
            server = no_lookup_http.make_server(0, None, directory)
            with serving(server), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(fetch(server.server_port, "/version"), b"v1\n")

    def test_the_job_soak_ledger_server_binds_without_a_lookup(self):
        server = job_soak.LedgerServer(("127.0.0.1", 0), Ok)
        with serving(server):
            self.assertEqual(fetch(server.server_port), b"ok")

    def test_the_alert_receiver_binds_without_a_lookup(self):
        with tempfile.TemporaryDirectory() as directory:
            server = soak_alert_receiver.make_server("127.0.0.1", 0, b"secret", Path(directory, "log"))
            with serving(server):
                self.assertEqual(server.server_name, "127.0.0.1")

    def test_the_test_image_mirror_binds_without_a_lookup(self):
        with tempfile.TemporaryDirectory() as directory:
            server = mirror.start_server(directory, "127.0.0.1:0")
            try:
                self.assertEqual(server.server_name, "127.0.0.1")
            finally:
                server.shutdown()
                server.server_close()


class CommandLineServer(unittest.TestCase):
    def test_it_takes_the_arguments_of_python_m_http_server(self):
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "version").write_text("v2\n")
            with socket.socket() as probe:
                probe.bind(("127.0.0.1", 0))
                port = probe.getsockname()[1]
            # A lookup that would hang shows up as a server too slow to answer.
            process = subprocess.Popen(
                [sys.executable, str(HERE / "no_lookup_http.py"), str(port),
                 "--bind", "127.0.0.1", "--directory", directory],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            try:
                deadline = time.monotonic() + 5
                while True:
                    try:
                        self.assertEqual(fetch(port, "/version"), b"v2\n")
                        break
                    except OSError:
                        if time.monotonic() > deadline:
                            raise
                        time.sleep(0.05)
            finally:
                process.terminate()
                process.wait(5)


class FastLookupPreflight(unittest.TestCase):
    def test_a_prompt_lookup_passes(self):
        self.assertTrue(require_fast_lookup.lookups_are_prompt(lambda _: "localhost", limit=1.0))

    def test_a_slow_lookup_fails_within_the_limit(self):
        started = time.monotonic()
        prompt = require_fast_lookup.lookups_are_prompt(lambda _: time.sleep(2), limit=0.2)
        self.assertFalse(prompt)
        # One deadline for both addresses, not one each.
        self.assertLess(time.monotonic() - started, 0.35)

    def test_it_checks_both_loopback_addresses(self):
        asked = []
        require_fast_lookup.lookups_are_prompt(asked.append, limit=1.0)
        self.assertEqual(sorted(asked), ["127.0.0.1", "::1"])

    def test_a_failing_lookup_counts_as_prompt(self):
        # No name for ::1 on a host without IPv6 is an answer, not a delay.
        def refuse(_):
            raise OSError("no name")
        self.assertTrue(require_fast_lookup.lookups_are_prompt(refuse, limit=1.0))

    def test_a_slow_host_gets_a_message_naming_the_cause(self):
        with mock.patch.object(require_fast_lookup, "lookups_are_prompt", return_value=False), \
                mock.patch("sys.stderr") as stderr:
            with self.assertRaises(SystemExit) as stopped:
                require_fast_lookup.main()
        self.assertEqual(stopped.exception.code, 1)
        message = "".join(call.args[0] for call in stderr.write.call_args_list)
        self.assertIn("127.0.0.1", message)
        self.assertIn("#3051", message)


OWN_FILES = {"no_lookup_http.py", "test_no_lookup_http.py"}

# Where the repository starts HTTP servers: scripts, the image's tests, the
# lab's scripts, the Makefile and the workflows. no_lookup_http.py is the one
# place that makes them from the standard library's (the lab's stall server,
# run with `python3 -I`, binds as it does).
SCANNED = ["scripts", "image/tests", "image/lab", "Makefile", ".github/workflows"]
# The lab VM's cloud-init serves files from the Ubuntu guest's own python3,
# not the Mac's, and has no copy of the repository to import from.
EXEMPT = {"image/lab/seed/user-data.in"}
FORBIDDEN = [
    (re.compile(r"-m\s+http\.server|\"-m\",\s*\"http\.server\""), "`python3 -m http.server`"),
    (re.compile(r"(?<!no_lookup_http\.)\b(?:http\.server\.)?(?:Threading)?HTTPServer\s*\("),
     "a standard-library HTTPServer"),
]


class NoServerLooksUpItsName(unittest.TestCase):
    def test_nothing_starts_a_standard_library_http_server(self):
        found = []
        for name in SCANNED:
            path = ROOT / name
            files = [path] if path.is_file() else sorted(p for p in path.rglob("*") if p.is_file())
            for file in files:
                if file.suffix not in {"", ".py", ".sh", ".yml", ".yaml", ".in"} or file.name in OWN_FILES \
                        or str(file.relative_to(ROOT)) in EXEMPT:
                    continue
                try:
                    text = file.read_text()
                except (UnicodeDecodeError, OSError):
                    continue
                for number, line in enumerate(text.splitlines(), 1):
                    for pattern, what in FORBIDDEN:
                        if pattern.search(line):
                            found.append(f"{file.relative_to(ROOT)}:{number}: {what}: {line.strip()}")
        self.assertEqual(found, [], "start it with scripts/release/no_lookup_http.py instead (#3051)")


if __name__ == "__main__":
    unittest.main()
