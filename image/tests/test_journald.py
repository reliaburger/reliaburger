"""The appliance keeps a hung boot's journal on its disk (#2583).

wyse-1's journal stopped 12 s into a boot that hung for 20 minutes, and a
reset 90 s into a hung QEMU boot of the 0.3.4 image kept only its first 35
s. journald syncs its files every 5 minutes by default; before that, what
reaches the disk is up to the kernel's writeback and Btrfs's commits. The
image's drop-in brings that down to 10 s, but journald drops a timer sync
whenever a line comes in as it starts, which a boot that logs steadily
makes likely, so until the boot check has finished
reliaburger-journal-sync asks journald for a sync every second.
`image/tests/hung-check.sh --journal` checks the result on a booted image,
and the CI boot test waits for the script's last line; this checks the
settings, the unit and the script, with a stub `systemctl`.

    python3 -m unittest discover -s image/tests -p 'test_journald.py'
"""

import os
import re
import signal
import stat
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXTRA = ROOT / "image" / "mkosi.extra"
LIB = EXTRA / "usr" / "lib"
DROP_IN = LIB / "systemd" / "journald.conf.d" / "50-reliaburger.conf"
UNITS = LIB / "systemd" / "system"
UNIT = UNITS / "reliaburger-journal-sync.service"
SCRIPT = LIB / "reliaburger" / "journal-sync"
HUNG_CHECK = ROOT / "image" / "tests" / "hung-check.sh"
WORKFLOW = ROOT / ".github" / "workflows" / "appliance.yml"
# journald's own timer, which syncs once the boot check has finished: what
# the idle-node measurement backed (docs/design/appliance.md).
TIMER_SECONDS = 10


def journal_settings(path):
    text = path.read_text()
    section = text.split("[Journal]", 1)[1]
    return dict(line.split("=", 1) for line in section.splitlines()
                if line and not line.startswith("#"))


def unit_settings():
    found = {}
    for line in UNIT.read_text().splitlines():
        if line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        found.setdefault(key, []).append(value)
    return found


def sync_every_seconds():
    match = re.search(r"^    sleep (\d+)$", SCRIPT.read_text(), re.MULTILINE)
    if match is None:
        raise AssertionError("journal-sync no longer sleeps a whole number of seconds")
    return int(match.group(1))


def last_line():
    match = re.search(r'^echo "(reliaburger: [^"]*)"$', SCRIPT.read_text(), re.MULTILINE)
    if match is None:
        raise AssertionError("journal-sync no longer ends with its line")
    return match.group(1)


class JournaldSettings(unittest.TestCase):
    def test_journald_syncs_10_s_after_a_line_on_its_own(self):
        value = journal_settings(DROP_IN).get("SyncIntervalSec")
        self.assertIsNotNone(value, "the drop-in leaves SyncIntervalSec= at its 5 minutes")
        self.assertEqual(value, f"{TIMER_SECONDS}s")

    def test_the_journal_stays_on_the_disk(self):
        # Storage= defaults to auto: persistent, since the image has
        # /var/log/journal. volatile or none would keep nothing at all.
        self.assertIn(journal_settings(DROP_IN).get("Storage", "auto"), ("auto", "persistent"))

    def test_the_hung_boot_test_allows_what_the_syncs_promise(self):
        # Two syncs apart (journald drops one), plus a second for a reset
        # that lands during the next fsync.
        text = HUNG_CHECK.read_text()
        match = re.search(r'kept" -lt \$\(\(heard - (\d+)\)\)', text)
        self.assertIsNotNone(match, "hung-check.sh --journal no longer compares kept with heard")
        self.assertEqual(int(match.group(1)), 2 * sync_every_seconds() + 1)
        heartbeat = text.split('cat >"$work/heartbeat.service"', 1)[1].split("\nEOF", 1)[0]
        self.assertIn(f"sleep {sync_every_seconds()};", heartbeat,
                      "the heartbeat must be as fine as the syncs it's measured against")

    def test_the_hung_boot_test_hands_an_old_image_the_checkouts_sync(self):
        text = HUNG_CHECK.read_text()
        self.assertIn('add reliaburger.journal-sync "$extra/reliaburger/journal-sync"', text)
        self.assertIn("systemd.extra-unit.reliaburger-journal-sync.service", text)
        self.assertIn("Wants=reliaburger-journal-sync.service", text)


class JournalSyncUnit(unittest.TestCase):
    def test_it_starts_once_the_journal_is_on_the_disk(self):
        settings = unit_settings()
        # Before that, the journal is in /run, and a hang in sysinit counts
        # too, so not after basic.target as a default service would be.
        self.assertEqual(settings["DefaultDependencies"], ["no"])
        self.assertIn("systemd-journal-flush.service", " ".join(settings["After"]))
        self.assertEqual(settings["Conflicts"], ["shutdown.target"])

    def test_it_never_holds_the_boot_up(self):
        # sysinit.target waits for the units it wants to start; a oneshot
        # would hold it until the check had finished, which is after it.
        self.assertIn(unit_settings()["Type"], (["exec"], ["simple"]))
        self.assertEqual(unit_settings()["Before"], ["shutdown.target"])

    def test_it_is_enabled_from_usr(self):
        link = UNITS / "sysinit.target.wants" / UNIT.name
        self.assertTrue(link.is_symlink())
        self.assertEqual(Path(os.readlink(link)), Path("..") / UNIT.name)

    def test_it_runs_the_script(self):
        (command,) = unit_settings()["ExecStart"]
        self.assertEqual(Path(command), Path("/") / SCRIPT.relative_to(EXTRA))
        self.assertTrue(SCRIPT.stat().st_mode & stat.S_IXUSR)

    def test_the_ci_boot_test_waits_for_its_line(self):
        self.assertTrue(f'"{last_line()}"' in WORKFLOW.read_text(),
                        f"appliance.yml doesn't wait for {last_line()!r}")


STUBS = {
    # `show` answers the next state in states.txt (the last one for good);
    # `kill` logs what it was asked.
    "systemctl": '''case "$1" in
    show)
        state=$(head -n 1 "$STUB_DIR/states.txt")
        [ "$(wc -l <"$STUB_DIR/states.txt")" -gt 1 ] && sed -i.bak 1d "$STUB_DIR/states.txt"
        echo "$state"
        echo "show $state" >>"$STUB_DIR/calls.log" ;;
    *) echo "$*" >>"$STUB_DIR/calls.log" ;;
esac
''',
    "sleep": 'echo "sleep $*" >>"$STUB_DIR/calls.log"\n',
}


# How long a run may take before the test calls it hung: a guard against a
# wedged script, not a bound on how fast it runs, which on a shared CI
# runner under load can be seconds (#2804).
HANG_GUARD_SECONDS = 30
# How long a killed script's group may take to empty before the stub
# directory is removed anyway (see kill_group).
ZOMBIE_GRACE_SECONDS = 5


class JournalSyncScript(unittest.TestCase):
    def start_script(self, states):
        """Start the script against fresh stubs; return the process and its stub directory.

        The script runs in its own process group, and a cleanup kills that
        whole group before the stub directory is removed, so a script still
        running, or a stub it started, can neither write into the directory
        while it's deleted nor outlive the test (#2804). Cleanups run last in,
        first out: the kill is registered after the directory's removal, so
        it runs first.
        """
        stub_dir = tempfile.TemporaryDirectory()
        self.addCleanup(stub_dir.cleanup)
        stubs = Path(stub_dir.name)
        for name, body in STUBS.items():
            path = stubs / name
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(0o755)
        (stubs / "states.txt").write_text("\n".join(states) + "\n")
        (stubs / "calls.log").touch()
        env = dict(os.environ, STUB_DIR=str(stubs), PATH=f"{stubs}:{os.environ['PATH']}")
        process = subprocess.Popen(["sh", str(SCRIPT)], env=env, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True, start_new_session=True)
        self.addCleanup(kill_group, process)
        return process, stubs

    def run_script(self, states):
        process, stubs = self.start_script(states)
        try:
            stdout, stderr = process.communicate(timeout=HANG_GUARD_SECONDS)
        except subprocess.TimeoutExpired:
            self.fail(f"journal-sync hadn't finished after {HANG_GUARD_SECONDS} s")
        result = subprocess.CompletedProcess(process.args, process.returncode, stdout, stderr)
        return result, (stubs / "calls.log").read_text().splitlines()

    def test_it_syncs_every_second_until_the_check_passes(self):
        result, calls = self.run_script(["inactive", "activating", "activating", "active"])
        self.assertEqual(result.returncode, 0, result.stderr)
        sync = "kill --kill-whom=main --signal=SIGRTMIN+1 systemd-journald.service"
        self.assertEqual(calls, [
            "show inactive", sync, "sleep 1",
            "show activating", sync, "sleep 1",
            "show activating", sync, "sleep 1",
            # Once more after the check, for its last lines, then done.
            "show active", sync,
        ])
        self.assertEqual(result.stdout.strip(), last_line())

    def test_a_failed_check_ends_it_too(self):
        # Otherwise a node whose check failed would sync every second for
        # as long as it ran.
        result, calls = self.run_script(["activating", "failed"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual([c for c in calls if c.startswith("show")], ["show activating", "show failed"])
        self.assertEqual(calls[-1].split()[0], "kill")

    def test_it_says_nothing_while_it_syncs(self):
        # It runs every second and its output goes to the console.
        result, _ = self.run_script(["activating", "activating", "active"])
        self.assertEqual(result.stdout.strip().splitlines(), [last_line()])
        self.assertEqual(result.stderr, "")

    def test_a_check_that_never_finishes_keeps_it_syncing(self):
        # That's the boot whose journal matters. The stub sleep returns at
        # once, so the rounds come as fast as the runner allows: wait for a
        # few whole ones, however long they take, rather than for a time.
        process, stubs = self.start_script(["activating"])
        sync = "kill --kill-whom=main --signal=SIGRTMIN+1 systemd-journald.service"
        rounds = ["show activating", sync, "sleep 1"]
        deadline = time.monotonic() + HANG_GUARD_SECONDS
        calls = []
        while calls[:3 * len(rounds)] != 3 * rounds:
            self.assertIsNone(process.poll(), "journal-sync stopped while the check still ran")
            if time.monotonic() > deadline:
                self.fail(f"journal-sync made {len(calls)} calls in {HANG_GUARD_SECONDS} s: {calls[:9]}")
            time.sleep(0.05)
            calls = (stubs / "calls.log").read_text().splitlines()
        self.assertIsNone(process.poll(), "journal-sync stopped while the check still ran")

    def test_a_script_still_running_when_its_test_ends_leaves_nothing_behind(self):
        # The cleanup that #2804 found racing a running script: its stubs
        # wrote into the directory while it was removed.
        process, stubs = self.start_script(["activating"])
        deadline = time.monotonic() + HANG_GUARD_SECONDS
        while not (stubs / "calls.log").read_text():
            self.assertIsNone(process.poll())
            self.assertLess(time.monotonic(), deadline, "journal-sync never called systemctl")
            time.sleep(0.01)
        self.doCleanups()
        self.assertFalse(stubs.exists())
        self.assertIsNotNone(process.returncode)


def kill_group(process):
    """Kill the process group `process` leads, and wait until it's gone."""
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        # Already gone (EPERM: macOS, for a group of zombies).
        pass
    process.communicate()
    # The script's own stubs are in its group too, and may outlive it by a
    # moment; once the group is empty nothing can write into the stub
    # directory. A killed process is gone in milliseconds, but Linux still
    # counts a zombie stub until init reaps it, which in a container without
    # a reaping init is never, hence the bound; macOS answers EPERM for a
    # group left with only zombies. A zombie writes nothing.
    deadline = time.monotonic() + ZOMBIE_GRACE_SECONDS
    while time.monotonic() < deadline:
        try:
            os.killpg(process.pid, 0)
        except (ProcessLookupError, PermissionError):
            return
        time.sleep(0.01)


if __name__ == "__main__":
    unittest.main()
