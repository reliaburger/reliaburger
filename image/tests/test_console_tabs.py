"""The console's keys on a VM, as `console_tabs.py` checks them (#2150).

`seeded-pair.sh` presses every tab's key on node 1 through QEMU's monitor
and reads tty1 after each. These tests run the helper against a stand-in
monitor (a Unix socket that answers like QEMU's HMP monitor, banner,
echo and prompt included, and redraws a fake screen file for each key) and `cat` of that file as the screen command, so they
need neither QEMU nor a VM.

    python3 -m unittest discover -s image/tests -p 'test_console_tabs.py'
"""

import contextlib
import io
import os
import shutil
import socket
import sys
import tempfile
import threading
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import console_tabs  # noqa: E402

TITLES = console_tabs.TABS


def tab_bar(selected):
    """The console's tab bar with `selected` marked, as view.rs draws it."""
    return "".join(
        f"[{number} {title}]" if number == selected else f" {number} {title} "
        for number, title in TITLES.items()
    )


# What QEMU 11's HMP monitor sends when a client connects, and the prompt
# it prints again after each command's output (checked against a real
# `qemu-system-aarch64 -monitor unix:...`).
BANNER = b"QEMU 11.1.3 monitor - type 'help' for more information\r\n(qemu) "
PROMPT = b"(qemu) "


class FakeMonitor:
    """A QEMU monitor socket whose `sendkey` redraws a screen file: number
    keys pick their tab, `right` steps, and a key in `dead` does nothing,
    as on a console that reads no keys. Like QEMU it greets each client
    with its banner and prompt, echoes the command, prints an error for a
    key in `refused`, then prompts again; `mute` stops it answering any
    command, so only the banner arrives."""

    def __init__(self, directory, dead=(), refused=(), mute=False):
        self.path = os.path.join(directory, "monitor")
        self.screen = Path(directory) / "screen"
        self.keys = []
        self.tab = 1
        self.dead = set(dead)
        self.refused = set(refused)
        self.mute = mute
        self.extra = {}
        self.stopping = False
        self.draw()
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(self.path)
        self.server.listen()
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def draw(self):
        self.screen.write_text(" Reliaburger OS\n" + tab_bar(self.tab) + "\n" + self.extra.get(self.tab, ""))

    def serve(self):
        while True:
            try:
                connection, _ = self.server.accept()
            except OSError:
                return
            if self.stopping:
                connection.close()
                return
            with connection:
                connection.sendall(BANNER)
                line = b""
                while not line.endswith(b"\n"):
                    chunk = connection.recv(4096)
                    if not chunk:
                        break
                    line += chunk
                command = line.decode().strip()
                key = command.removeprefix("sendkey ")
                self.keys.append(key)
                if self.mute:
                    # Hold the connection until the client gives up.
                    connection.recv(4096)
                    continue
                reply = command.encode() + b"\x1b[K\r\n"
                if key in self.refused:
                    reply += f"invalid parameter: {key}\r\n".encode()
                elif key not in self.dead:
                    if key.isdigit():
                        self.tab = int(key)
                    elif key == "right":
                        self.tab = self.tab % len(TITLES) + 1
                    self.draw()
                connection.sendall(reply + PROMPT)

    def close(self):
        """Stop serving, then close the socket. Closing it under a thread
        blocked in `accept` doesn't wake the thread on Linux, and the
        descriptor goes back to the pool: the next test's socket can take
        its number, and a thread still about to call `accept` then serves
        that test from this one's deleted directory (#2778). So wake the
        thread with a connection of its own, wait for it to return, and
        only then free the descriptor."""
        if self.thread.is_alive():
            self.stopping = True
            with contextlib.suppress(OSError), socket.socket(socket.AF_UNIX) as wake:
                wake.connect(self.path)
            self.thread.join(timeout=5)
        self.server.close()


class ConsoleTabsTest(unittest.TestCase):
    def setUp(self):
        # A short directory: a Unix socket's path has a length limit.
        self.directory = tempfile.mkdtemp(dir="/tmp")
        self.addCleanup(lambda: shutil.rmtree(self.directory, ignore_errors=True))

    def run_helper(self, monitor, *options):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = console_tabs.main(
                [monitor.path, "--wait", "2", *options, "--", "cat", str(monitor.screen)]
            )
        return code, out.getvalue()

    def test_every_tab_comes_up_and_it_ends_on_status(self):
        monitor = FakeMonitor(self.directory)
        self.addCleanup(monitor.close)
        code, out = self.run_helper(monitor)
        self.assertEqual(code, 0, out)
        self.assertEqual(monitor.keys, ["2", "3", "4", "5", "6", "1", "right", "1"])
        self.assertEqual(monitor.tab, 1)
        self.assertIn("key right shows [2 Metrics]", out)

    def test_a_key_the_console_ignores_fails_and_prints_the_screen(self):
        monitor = FakeMonitor(self.directory, dead={"4"})
        self.addCleanup(monitor.close)
        code, out = self.run_helper(monitor)
        self.assertEqual(code, 1)
        self.assertIn("key 4 didn't bring up [4 Cluster]", out)
        self.assertIn("[3 Workloads]", out)

    def test_a_key_qemu_refuses_fails_with_its_message(self):
        monitor = FakeMonitor(self.directory, refused={"3"})
        self.addCleanup(monitor.close)
        code, out = self.run_helper(monitor)
        self.assertEqual(code, 1)
        self.assertIn("QEMU refused sendkey 3: invalid parameter: 3", out)

    def test_the_banner_alone_is_not_an_answer(self):
        # QEMU's banner arrives before it has read the command, so taking
        # it as the reply would let the helper close the socket too early.
        monitor = FakeMonitor(self.directory, mute=True)
        self.addCleanup(monitor.close)
        with self.assertRaises(socket.timeout):
            console_tabs.sendkey(monitor.path, "2", timeout_s=0.5)

    def test_a_closed_monitor_serves_no_one(self):
        # A serving thread that outlived its test once accepted on the next
        # test's socket, which had taken the closed one's descriptor, and
        # died drawing into a deleted directory (#2778).
        monitor = FakeMonitor(self.directory)
        self.addCleanup(monitor.close)
        console_tabs.sendkey(monitor.path, "2")
        monitor.close()
        self.assertFalse(monitor.thread.is_alive())

    def test_sendkey_returns_once_qemu_prompts_after_the_command(self):
        monitor = FakeMonitor(self.directory)
        self.addCleanup(monitor.close)
        self.assertEqual(console_tabs.sendkey(monitor.path, "4"), "")
        self.assertEqual(monitor.tab, 4)

    def test_expected_text_must_be_on_its_tab(self):
        monitor = FakeMonitor(self.directory)
        self.addCleanup(monitor.close)
        monitor.extra = {4: "Raft       leader node-1\n"}
        code, out = self.run_helper(monitor, "--expect", "4=Raft", "--expect", "5=Kernel")
        self.assertEqual(code, 1)
        self.assertIn("key 5 didn't bring up [5 Versions] and Kernel", out)

    def test_expect_names_a_tab_and_some_text(self):
        self.assertEqual(console_tabs.parse_expect(["4=Raft", "4=Gossip", "5=up = down"]),
                         {4: ["Raft", "Gossip"], 5: ["up = down"]})
        for bad in ["Raft", "7=Invaders", "x=Raft", "4="]:
            with self.assertRaises(ValueError, msg=bad):
                console_tabs.parse_expect([bad])

    def test_no_screen_command_is_a_usage_error(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            console_tabs.main(["monitor"])

    def test_a_screen_read_that_hangs_counts_as_not_yet(self):
        import subprocess

        reads = iter([subprocess.TimeoutExpired("ssh", 30), " " + tab_bar(3)])

        def read(_command):
            value = next(reads)
            if isinstance(value, Exception):
                raise value
            return value

        ok, screen = console_tabs.wait_for(3, {}, ["ssh"], 10, read=read, nap=lambda _s: None)
        self.assertTrue(ok)
        self.assertIn("[3 Workloads]", screen)


if __name__ == "__main__":
    unittest.main()
