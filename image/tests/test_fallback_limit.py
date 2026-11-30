"""Tests for image/tests/fallback.sh, the Wyse exit test's limit on a broken
OS update's fallback (S5): back on the old version within 10 minutes of the
reboot into the broken one. `os-update.sh --fallback` fails past it, so CI
can't pass on a fallback the hardware run would fail.

    python3 -m unittest discover -s image/tests -p 'test_fallback_limit.py'
"""

import re
import subprocess
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
FALLBACK = HERE / "fallback.sh"
LIB = HERE.parent / "mkosi.extra" / "usr" / "lib" / "reliaburger"

# A Wyse 3040's broken-update fallback, measured in the 0.3.2 lab (#2245,
# 23 Nov 2026, image 2026.47.270 to the broken 2026.47.272): 698 s, with
# three tries of a 90 s check that waited for the network first.
WYSE_MEASURED_FALLBACK = 698
WYSE_MEASURED_TRIES = 3
# The reboot into the broken version, to that try's first journal line.
WYSE_REBOOT = 49
# Between one try's last journal line and the next try's first: the reboot
# and the firmware.
WYSE_FIRMWARE = 46
# Kernel start to the check's start, when the check waited for the network
# (wait-online alone was 23 s of it).
WYSE_KERNEL_TO_NETWORK_CHECK = 66
WYSE_MEASURED_CHECK = 90
# The fallback boot, first journal line to `bun healthy`.
WYSE_LAST_BOOT = 58

# The 0.3.0 lab's run (#2143, 20 Nov 2026, image 2026.47.226 to the broken
# 2026.47.228): 628 s, three tries of a 120 s check that started before the
# network. Each try was about 3 min 5 s start to start, so with the same
# firmware it booted about 19 s before its check started.
WYSE_NOV20_FALLBACK = 628
WYSE_NOV20_REBOOT = 41
WYSE_NOV20_CHECK = 120
WYSE_NOV20_KERNEL_TO_CHECK = 185 - 120 - WYSE_FIRMWARE
WYSE_NOV20_LAST_BOOT = 38

# The check's last look can end past its budget: two `curl --max-time 2`
# and a `sleep 2`.
CHECK_LAST_LOOK = 6
# What the model must leave inside the 10 minutes on a broken update. The
# budget bounds the tries, so only the boots outside it can come in slower
# than modelled: the reboot, the firmware between tries and the fallback
# boot, 199 s on the model. The two lab runs differed by 8 s on the reboot
# and 20 s on the fallback boot; 60 s is about 30 % of those 199 s.
WYSE_MARGIN = 60


def counted_boot_budget():
    """Seconds after the kernel starts by which a counted boot must be
    healthy."""
    match = re.search(r"^if counted; then limit=(\d+); else limit=\d+; fi$",
                      (LIB / "boot-check").read_text(), re.MULTILINE)
    if match is None:
        raise AssertionError("boot-check no longer sets its limits on one line")
    return int(match.group(1))


def tries():
    match = re.search(r"^TriesLeft=(\d+)$",
                      (LIB / "sysupdate.d" / "10-uki.transfer").read_text(), re.MULTILINE)
    if match is None:
        raise AssertionError("10-uki.transfer no longer sets TriesLeft=")
    return int(match.group(1))


def wyse_fallback(budget_since_boot, tries_left, reboot=WYSE_REBOOT, last_boot=WYSE_LAST_BOOT):
    """Seconds from the reboot into a broken version to bun healthy on the
    old one, on a Wyse 3040 whose broken version never gets healthy. Each
    try runs from its kernel start to the budget, then the firmware."""
    return (reboot + tries_left * budget_since_boot
            + (tries_left - 1) * WYSE_FIRMWARE + WYSE_FIRMWARE + last_boot)


def wyse_broken_update(budget_since_boot, tries_left):
    """A broken update on the check's path: each try ends when the check's
    last look does, and the check reboots it at once."""
    return wyse_fallback(budget_since_boot + CHECK_LAST_LOOK, tries_left)


def run(script):
    return subprocess.run(["bash", "-c", f'set -euo pipefail; . "{FALLBACK}"; {script}'],
                          capture_output=True, text=True)


class FallbackLimit(unittest.TestCase):
    def test_the_limit_is_the_exit_tests_10_minutes(self):
        self.assertEqual(run('echo "$FALLBACK_LIMIT_S"').stdout.strip(), "600")

    def test_a_fallback_within_the_limit_passes(self):
        for seconds in (0, 420, 600):
            with self.subTest(seconds=seconds):
                done = run(f"fallback_within_limit {seconds}")
                self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
                self.assertEqual(done.stdout, "")

    def test_a_fallback_past_the_limit_fails_and_says_why(self):
        done = run("fallback_within_limit 601")
        self.assertEqual(done.returncode, 1)
        self.assertIn("::error::the fallback took 601 s", done.stdout)
        self.assertIn("10 minutes", done.stdout)

    def test_os_update_fails_on_a_slow_fallback_rather_than_warning(self):
        script = (HERE / "os-update.sh").read_text()
        self.assertIn('. "$(dirname "$0")/fallback.sh"', script)
        self.assertIn("fallback_within_limit", script)
        self.assertNotIn("::warning::the fallback took", script)



class WyseFallback(unittest.TestCase):
    """The S5 limit on the hardware it's for. CI's VMs boot in 9 s, so only
    this arithmetic, from the Wyse's own timings, stands in for the lab
    between hardware runs."""

    def test_the_model_matches_the_wyse_run_it_came_from(self):
        old_budget = WYSE_KERNEL_TO_NETWORK_CHECK + WYSE_MEASURED_CHECK
        self.assertAlmostEqual(wyse_fallback(old_budget, WYSE_MEASURED_TRIES),
                               WYSE_MEASURED_FALLBACK, delta=15)

    def test_the_model_matches_the_wyse_run_before_it(self):
        # The 20 Nov run, on its own reboot and fallback boot: the firmware
        # between tries fits both runs.
        old_budget = WYSE_NOV20_KERNEL_TO_CHECK + WYSE_NOV20_CHECK
        self.assertAlmostEqual(
            wyse_fallback(old_budget, WYSE_MEASURED_TRIES, reboot=WYSE_NOV20_REBOOT,
                          last_boot=WYSE_NOV20_LAST_BOOT),
            WYSE_NOV20_FALLBACK, delta=15)

    def test_the_model_takes_each_boot_at_its_slowest_measured_time(self):
        self.assertEqual(WYSE_REBOOT, max(WYSE_REBOOT, WYSE_NOV20_REBOOT))
        self.assertEqual(WYSE_LAST_BOOT, max(WYSE_LAST_BOOT, WYSE_NOV20_LAST_BOOT))

    def test_two_tries_so_one_transient_failure_does_not_roll_back(self):
        # Three tries couldn't fit in 10 minutes on a Wyse and still leave a
        # slow healthy boot its time; the maintainer chose two (#2245,
        # 24 Nov 2026). One bad boot still doesn't roll a good update back.
        self.assertEqual(tries(), 2)

    def test_a_wyse_falls_back_within_the_limit(self):
        limit = int(run('echo "$FALLBACK_LIMIT_S"').stdout)
        seconds = wyse_broken_update(counted_boot_budget(), tries())
        self.assertLessEqual(seconds, limit, f"a Wyse would take {seconds} s to fall back")

    def test_a_wyse_falls_back_with_a_minute_to_spare(self):
        # About 8 min 31 s: 49 s reboot, two tries of 156 s, 46 s of
        # firmware after each, and the 58 s fallback boot.
        limit = int(run('echo "$FALLBACK_LIMIT_S"').stdout)
        seconds = wyse_broken_update(counted_boot_budget(), tries())
        self.assertLessEqual(seconds, limit - WYSE_MARGIN,
                             f"a Wyse would take {seconds} s to fall back, "
                             f"less than {WYSE_MARGIN} s inside {limit}")


if __name__ == "__main__":
    unittest.main()
