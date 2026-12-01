"""The appliance arms the hardware watchdog (#2582).

A counted boot uses up its try only when the machine resets. The boot
check and its 180 s deadline both reboot through a working PID 1, so a
kernel or PID 1 that hangs left the node on the trial version for good.
systemd's RuntimeWatchdogSec= makes the hardware reset it. This checks the
settings against the boot deadline and S5's 10 minutes, and that the
image takes the two drivers off Ubuntu's blacklist;
`image/tests/watchdog-check.sh` checks a booted image.

    python3 -m unittest discover -s image/tests -p 'test_watchdog.py'
"""

import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

import test_boot_deadline
import test_fallback_limit

ROOT = Path(__file__).resolve().parents[2]
IMAGE = ROOT / "image"
DROP_IN = (IMAGE / "mkosi.extra" / "usr" / "lib" / "systemd" / "system.conf.d"
           / "50-reliaburger-watchdog.conf")
FINALIZE = IMAGE / "mkosi.finalize"
WORKFLOW = ROOT / ".github" / "workflows" / "appliance.yml"
# systemd-shutdown gives processes this long after SIGTERM before SIGKILL.
SHUTDOWN_KILL_WAIT = 90
# systemd's own RebootWatchdogSec=.
DEFAULT_REBOOT_WATCHDOG = 600
# A part of Ubuntu 26.04's blacklist_linux_7.0.0-44-generic.conf.
UBUNTU_BLACKLIST = """\
# Kernel supplied blacklist for linux 7.0.0-44-generic amd64
blacklist acquirewdt
blacklist i6300esb
blacklist iTCO_vendor_support
blacklist iTCO_wdt
blacklist sp5100_tco
blacklist wdat_wdt
"""


def seconds(value):
    match = re.fullmatch(r"(\d+)(s|min)", value)
    if match is None:
        raise AssertionError(f"{value} isn't in seconds or minutes")
    return int(match.group(1)) * (60 if match.group(2) == "min" else 1)


def manager_settings():
    text = DROP_IN.read_text()
    section = text.split("[Manager]", 1)[1]
    return dict(line.split("=", 1) for line in section.splitlines()
                if line and not line.startswith("#"))


class WatchdogSettings(unittest.TestCase):
    def test_the_runtime_watchdog_is_armed(self):
        value = manager_settings().get("RuntimeWatchdogSec")
        self.assertIsNotNone(value, "the drop-in leaves the hardware watchdog off")
        self.assertGreater(seconds(value), 0)

    def test_two_tries_that_hang_just_before_the_deadline_fall_back_within_the_limit(self):
        # A PID 1 or kernel that hangs a moment before the deadline would
        # have rebooted is reset a whole timeout later.
        reset = test_boot_deadline.deadline_seconds() + seconds(manager_settings()["RuntimeWatchdogSec"])
        total = test_fallback_limit.wyse_fallback(reset, test_fallback_limit.tries())
        self.assertLessEqual(total, 600, f"a Wyse would take {total} s to fall back")

    def test_pid_1_has_time_to_ping_on_a_busy_machine(self):
        # PID 1 pings at half the timeout: 10 s or more between pings, so a
        # short stall on a loaded 2 GB machine doesn't reset it.
        self.assertGreaterEqual(seconds(manager_settings()["RuntimeWatchdogSec"]), 20)

    def test_a_stuck_reboot_resets_sooner_than_systemd_s_default(self):
        reboot = seconds(manager_settings().get("RebootWatchdogSec", "10min"))
        self.assertLess(reboot, DEFAULT_REBOOT_WATCHDOG)

    def test_a_reboot_has_time_to_stop_its_processes_and_sync(self):
        reboot = seconds(manager_settings()["RebootWatchdogSec"])
        self.assertGreaterEqual(reboot, SHUTDOWN_KILL_WAIT + 30)

    def test_the_drop_in_uses_the_first_watchdog_device(self):
        # The default, /dev/watchdog0: the first driver that loads.
        self.assertNotIn("WatchdogDevice", manager_settings())


class WatchdogDrivers(unittest.TestCase):
    def finalize(self, blacklist=UBUNTU_BLACKLIST):
        with tempfile.TemporaryDirectory() as root:
            modprobe = Path(root, "usr", "lib", "modprobe.d")
            modprobe.mkdir(parents=True)
            Path(root, "etc").mkdir()
            Path(root, "etc", "hostname").write_text("reliaburger\n")
            path = modprobe / "blacklist_linux_7.0.0-44-generic.conf"
            if blacklist is not None:
                path.write_text(blacklist)
            done = subprocess.run(["sh", str(FINALIZE)], capture_output=True, text=True,
                                  env={**os.environ, "BUILDROOT": root})
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            left = path.read_text() if path.exists() else None
            return left, done.stdout, sorted(p.name for p in modprobe.iterdir())

    def test_the_image_lets_the_wyse_and_qemu_drivers_load(self):
        left, _, _ = self.finalize()
        self.assertNotIn("blacklist iTCO_wdt\n", left)
        self.assertNotIn("blacklist i6300esb\n", left)

    def test_every_other_line_of_the_blacklist_stays(self):
        left, _, files = self.finalize()
        self.assertEqual(left, "".join(
            line + "\n" for line in UBUNTU_BLACKLIST.splitlines()
            if line not in ("blacklist iTCO_wdt", "blacklist i6300esb")))
        self.assertEqual(files, ["blacklist_linux_7.0.0-44-generic.conf"])

    def test_the_build_log_says_so(self):
        _, out, _ = self.finalize()
        self.assertIn("no longer blacklists iTCO_wdt or i6300esb", out)

    def test_a_kernel_with_no_blacklist_builds(self):
        left, out, _ = self.finalize(blacklist=None)
        self.assertIsNone(left)
        self.assertNotIn("no longer blacklists", out)

    def test_finalize_still_ships_the_factory_etc(self):
        with tempfile.TemporaryDirectory() as root:
            Path(root, "etc").mkdir()
            Path(root, "etc", "hostname").write_text("reliaburger\n")
            subprocess.run(["sh", str(FINALIZE)], check=True, capture_output=True,
                           env={**os.environ, "BUILDROOT": root})
            self.assertEqual(Path(root, "usr", "share", "factory", "etc", "hostname").read_text(),
                             "reliaburger\n")


class WatchdogCheckInCi(unittest.TestCase):
    def test_ci_boots_the_image_with_a_watchdog_without_one_and_hung(self):
        workflow = WORKFLOW.read_text()
        for mode in ("", " --no-device", " --hang"):
            with self.subTest(mode=mode or "armed"):
                pattern = rf'image/tests/watchdog-check\.sh "[^"\n]*" "\$IMAGE_VERSION"{re.escape(mode)}\n'
                self.assertTrue(re.search(pattern, workflow),
                                f"appliance.yml doesn't run watchdog-check.sh{mode}")


if __name__ == "__main__":
    unittest.main()
