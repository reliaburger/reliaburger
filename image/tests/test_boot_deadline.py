"""A counted boot that never completes reboots anyway (#2245).

A counted boot, a new OS version on trial, only uses up a try when it
reboots: systemd-boot takes the try off before it starts the kernel, and
falls back once none are left. `boot-check` reboots when bun or the address
is missing after its 150 s, but nothing else did. The check is
`Type=oneshot`, which systemd never times out, so a check stuck in a call
that never returns (a netlink dump behind a wedged NIC driver, say), a check
killed, or a `systemctl reboot` that failed left the node up on the trial
version for good. In the 0.3.2 Wyse lab a node sat like that for 20 minutes
until someone power-cycled it.

`reliaburger-boot-deadline.timer` fires 180 s after the kernel starts, only
on a counted boot, and its service forces a reboot unless
`boot-complete.target` is active by then, or the boot is out of tries (#2581).
These tests check the units (they run anywhere), then run the service's
command, `boot-check deadline`, with a stub `systemctl`.

    python3 -m unittest discover -s image/tests -p 'test_boot_deadline.py'
"""

import os
import re
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

import test_boot_check

ROOT = Path(__file__).resolve().parents[2]
SYSTEM = ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "systemd" / "system"
TIMER = SYSTEM / "reliaburger-boot-deadline.timer"
SERVICE = SYSTEM / "reliaburger-boot-deadline.service"
BOOT_CHECK = ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "reliaburger" / "boot-check"
# systemd-boot sets this EFI variable on every counted boot, even of an
# entry with no tries left (#2581).
COUNTED = ("/sys/firmware/efi/efivars/"
           "LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f")


def settings(path):
    """The unit's `key=value` lines, as {key: [values]}."""
    found = {}
    for line in path.read_text().splitlines():
        if line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        found.setdefault(key, []).append(value)
    return found


def counted_boot_budget():
    match = re.search(r"^if counted; then limit=(\d+); else limit=\d+; fi$",
                      BOOT_CHECK.read_text(), re.MULTILINE)
    if match is None:
        raise AssertionError("boot-check no longer sets its limits on one line")
    return int(match.group(1))


def deadline_seconds():
    (value,) = settings(TIMER)["OnBootSec"]
    match = re.fullmatch(r"(\d+)s", value)
    if match is None:
        raise AssertionError(f"OnBootSec={value} isn't in seconds")
    return int(match.group(1))


class DeadlineUnits(unittest.TestCase):
    def test_the_deadline_counts_from_the_kernel_like_the_check(self):
        # OnBootSec= is the monotonic clock since the kernel started, as the
        # check's /proc/uptime is, so a clock that jumps at its first NTP
        # sync can't fire it early.
        self.assertIn("OnBootSec", settings(TIMER))
        self.assertNotIn("OnCalendar", settings(TIMER))
        self.assertEqual(settings(TIMER)["AccuracySec"], ["1s"])

    def test_the_deadline_leaves_the_check_its_budget_and_its_own_reboot(self):
        # The check gives up at 150 s and then reports and reboots by
        # itself, which takes a few seconds; the deadline is only for a
        # check that never got that far.
        self.assertGreaterEqual(deadline_seconds(), counted_boot_budget() + 30)

    def test_only_a_counted_boot_has_a_deadline(self):
        # Nothing falls back from an ordinary boot, and a machine enrolling
        # or waiting for its claim can take as long as it needs.
        for unit in (TIMER, SERVICE):
            with self.subTest(unit=unit.name):
                self.assertEqual(settings(unit).get("ConditionPathExists"), [COUNTED])

    def test_the_timer_is_enabled_from_usr(self):
        # An OS update changes /usr, not /etc, where a preset's symlink
        # would live: a node installed from an older image must still get
        # its deadline on the first boot of the new one.
        link = SYSTEM / "timers.target.wants" / TIMER.name
        self.assertTrue(link.is_symlink(), f"{link} isn't a symlink")
        self.assertEqual(os.readlink(link), f"../{TIMER.name}")
        self.assertEqual(settings(TIMER)["Unit"], [SERVICE.name])

    def test_the_deadline_never_waits_for_the_network(self):
        # The point is a boot whose network never comes up.
        ordering = " ".join(value for key, values in settings(TIMER).items()
                            for value in values if key in ("After", "Requires", "BindsTo"))
        ordering += " " + " ".join(value for key, values in settings(SERVICE).items()
                                   for value in values if key in ("After", "Requires", "BindsTo"))
        for network in ("network-online.target", "network.target",
                        "systemd-networkd-wait-online.service", "reliaburger-netlog.service"):
            self.assertNotIn(network, ordering)

    def test_the_service_says_why_on_the_console(self):
        self.assertEqual(settings(SERVICE)["StandardOutput"], ["journal+console"])
        self.assertEqual(settings(SERVICE)["Type"], ["oneshot"])


class DeadlineCommand(unittest.TestCase):
    """The service runs `boot-check deadline`, here with a stub `systemctl`.

    It's the check's script, so the two read a counted boot, and one with
    no tries left, the same way (#2581)."""

    def test_the_service_runs_the_check_s_deadline(self):
        self.assertEqual(settings(SERVICE)["ExecStart"], [f"/usr/lib/reliaburger/{BOOT_CHECK.name} deadline"])
        # The test overrides below, never from the manager's environment.
        check_unit = settings(SYSTEM / "reliaburger-boot-check.service")
        self.assertEqual(settings(SERVICE)["UnsetEnvironment"], check_unit["UnsetEnvironment"])

    def run_deadline(self, complete=False, entry=test_boot_check.SECOND_TRY,
                     others=(test_boot_check.PREVIOUS,), sync_hangs=False, start_late=False):
        with tempfile.TemporaryDirectory() as stub_dir:
            try:
                return self.run_in(stub_dir, complete, entry, others, sync_hangs, start_late)
            finally:
                test_boot_check.end_hung(stub_dir)

    def run_in(self, stub_dir, complete, entry, others, sync_hangs, start_late):
        stub = Path(stub_dir) / "systemctl"
        stub.write_text(
            "#!/bin/sh\n" + test_boot_check.START_LATE +
            'echo "$*" >> "$STUB_DIR/systemctl.log"\n'
            'case "$*" in\n'
            '  "is-active -q boot-complete.target") [ -n "${COMPLETE:-}" ] ;;\n'
            "esac\n")
        stub.chmod(stub.stat().st_mode | stat.S_IXUSR)
        # The check's stand-ins for sync and sleep (each sleep moves the
        # uptime on 10 s, once the check's background steps have returned
        # or hung), so a wait for a hung sync takes no time here.
        for name in ("sync", "sleep"):
            path = Path(stub_dir) / name
            path.write_text("#!/bin/sh\n" + test_boot_check.STUBS[name])
            path.chmod(path.stat().st_mode | stat.S_IXUSR)
        efivars = Path(stub_dir) / "efivars"
        efivars.mkdir()
        (efivars / test_boot_check.COUNTED_VARIABLE).write_bytes(
            test_boot_check.boot_count_path(entry))
        # The timer fires at OnBootSec=, give or take its AccuracySec=.
        uptime = Path(stub_dir) / "uptime"
        uptime.write_text(f"{deadline_seconds()}.21 300.05\n")
        run_dir = Path(stub_dir) / "run"
        run_dir.mkdir()
        esp = test_boot_check.esp_with(stub_dir, [entry, *others])
        sysrq = Path(stub_dir) / "sysrq-trigger"
        env = dict(os.environ, PATH=f"{stub_dir}:{os.environ['PATH']}", STUB_DIR=stub_dir,
                   BOOT_CHECK_EFIVARS=str(efivars), BOOT_CHECK_UPTIME=str(uptime),
                   BOOT_CHECK_RUN=str(run_dir), BOOT_CHECK_ESP=str(esp),
                   BOOT_CHECK_SYSRQ=str(sysrq))
        if complete:
            env["COMPLETE"] = "1"
        if sync_hangs:
            env["SYNC_HANGS"] = "1"
        if start_late:
            env["START_LATE"] = "1"
        result = test_boot_check.run_script(["sh", str(BOOT_CHECK), "deadline"], env,
                                            stub_dir)
        log = Path(stub_dir) / "systemctl.log"
        calls = log.read_text().splitlines() if log.exists() else []
        if sysrq.exists():
            calls.append(f"sysrq {sysrq.read_text().strip()}")
        return result, calls

    def test_a_completed_boot_is_left_alone(self):
        result, calls = self.run_deadline(complete=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, ["is-active -q boot-complete.target"])
        self.assertEqual(result.stdout, "")

    def test_a_boot_still_not_complete_syncs_and_reboots_at_once(self):
        # At once, as the check's own failed try does (#2143): the boot has
        # failed, an orderly stop may be what's stuck, and even `--force`
        # waits 90 s for a process that ignores SIGTERM. The disks are
        # synced first.
        result, calls = self.run_deadline()
        # The stub systemctl returns, as a reboot that failed would.
        self.assertEqual(calls, ["is-active -q boot-complete.target", "sync",
                                 "reboot --force --force", "sysrq b"])
        self.assertIn(f"reliaburger: counted boot not complete {deadline_seconds()} s after "
                      "the kernel started, forcing a reboot", result.stdout)

    def test_a_boot_with_no_tries_left_is_not_rebooted(self):
        # The check has already marked it failed; with nothing to fall back
        # to, a reboot would only boot the same entry again, every three
        # minutes, for good (#2581).
        result, calls = self.run_deadline(entry="reliaburger-os_2026.49.0+0-3.efi", others=())
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(calls, [])
        self.assertIn("is out of tries (reliaburger-os_2026.49.0+0-3.efi)", result.stdout)
        self.assertIn("not rebooting", result.stdout)

    def test_the_last_try_is_still_forced_to_reboot(self):
        result, calls = self.run_deadline(entry="reliaburger-os_2026.49.0+0-2.efi")
        self.assertEqual(calls, ["is-active -q boot-complete.target", "sync",
                                 "reboot --force --force", "sysrq b"])

    def test_a_third_try_staged_by_0_3_2_is_forced_to_reboot(self):
        # 0.3.0 to 0.3.2 gave an update three tries, so its third reads
        # +0-3, with the old version still on the ESP to fall back to.
        result, calls = self.run_deadline(entry="reliaburger-os_2026.50.0+0-3.efi")
        self.assertNotIn("out of tries", result.stdout)
        self.assertEqual(calls[-2:], ["reboot --force --force", "sysrq b"])

    def test_steps_slow_to_start_still_get_their_bound(self):
        # Each sleep here moves the uptime on 10 s at once, so a step that
        # a loaded host is slow to start would otherwise lose its 10 s, and
        # the check would go on to sysrq without its call (#2742, #2870).
        result, calls = self.run_deadline(start_late=True)
        self.assertEqual(calls, ["is-active -q boot-complete.target", "sync",
                                 "reboot --force --force", "sysrq b"])
        self.assertNotIn("hasn't returned", result.stdout)

    def test_a_hung_sync_doesn_t_hold_the_deadline_up(self):
        # The deadline is for a boot stuck in a call that doesn't return,
        # and a stuck disk is one: sync gets 10 s, then the reboot goes on.
        result, calls = self.run_deadline(sync_hangs=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("sync hasn't returned after 10 s", result.stdout)
        self.assertEqual(calls[-2:], ["reboot --force --force", "sysrq b"])


class DeadlineFallbackTime(unittest.TestCase):
    """A Wyse 3040 whose tries both hang still falls back within S5's 10
    minutes, on the model test_fallback_limit.py checks against the lab."""

    def test_two_hung_tries_fall_back_within_the_limit(self):
        import test_fallback_limit as limit

        seconds = limit.wyse_fallback(deadline_seconds(), limit.tries())
        self.assertLessEqual(seconds, 600, f"a Wyse would take {seconds} s to fall back")


if __name__ == "__main__":
    unittest.main()
