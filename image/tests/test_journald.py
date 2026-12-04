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
import stat
import subprocess
import tempfile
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


class JournalSyncScript(unittest.TestCase):
    def run_script(self, states, timeout=20):
        with tempfile.TemporaryDirectory() as stub_dir:
            for name, body in STUBS.items():
                path = Path(stub_dir) / name
                path.write_text("#!/bin/sh\n" + body)
                path.chmod(0o755)
            (Path(stub_dir) / "states.txt").write_text("\n".join(states) + "\n")
            env = dict(os.environ, STUB_DIR=stub_dir, PATH=f"{stub_dir}:{os.environ['PATH']}")
            result = subprocess.run(["sh", str(SCRIPT)], env=env, capture_output=True,
                                    text=True, timeout=timeout)
            calls = (Path(stub_dir) / "calls.log").read_text().splitlines()
        return result, calls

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
        # That's the boot whose journal matters.
        with self.assertRaises(subprocess.TimeoutExpired):
            self.run_script(["activating"], timeout=2)


if __name__ == "__main__":
    unittest.main()
