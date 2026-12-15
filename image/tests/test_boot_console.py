"""hung-check.sh's reading of a recorded serial console (#2626).

The KVM boot checks in appliance.yml failed now and then on PRs that didn't
touch the image, for two reasons:

- The kernel's last line before a reset doesn't always reach the console.
  On 6 December 2026 (run 47632829592) both tries of `--failing` were
  rebooted by the check, but the second one's "reboot: Restarting system"
  never showed, so the test measured one reboot, not two, and failed.
  `gaps` now bounds each reboot by the last line its boot printed.
- systemd-validatefs@sysroot raced systemd-repart in the initrd of an
  image's first boot and reset it about 9 s in, before any of Reliaburger's
  units ran (runs 46762260348 and 47648495237). That spent a try of the
  counted entry. The image now orders the two
  (image/mkosi.initrd.conf/); `early` counts such resets so a failure says
  so.

The consoles below are the lines hung-check.sh printed from those runs.

    python3 -m unittest discover -s image/tests -p 'test_boot_console.py'
"""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import boot_console

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "image" / "tests" / "boot_console.py"
HUNG_CHECK = ROOT / "image" / "tests" / "hung-check.sh"
DROPIN = (ROOT / "image" / "mkosi.initrd.conf" / "mkosi.extra" / "usr" / "lib" / "systemd"
          / "system" / "systemd-validatefs@sysroot.service.d" / "50-reliaburger-after-repart.conf")

KERNEL = "[    0.000000] Linux version 7.0.0-44-generic (buildd@lcy02-amd64-068) #44-Ubuntu SMP"

# Run 47632829592, attempt 1: the second try's "Restarting system" is missing.
LOST_RESTART_LINE = f"""\
BdsDxe: loading Boot0001 "UEFI Misc Device" from PciRoot(0x0)/Pci(0x3,0x0)
{KERNEL}
[    5.641787] etc-sync[369]: reliaburger: etc-sync: 0 updated, 0 added, 0 removed, 0 changed on this node and kept
[  151.505448] sh[1464]: reliaburger: bun not healthy after 150 s on OS 2026.49.430
[  151.513869] sh[1472]: reliaburger: counted boot failed, rebooting (systemd-boot falls back after the last try)
[  152.804366] reboot: Restarting system
{KERNEL}
[  150.529590] sh[1420]: reliaburger: bun not healthy after 150 s on OS 2026.49.430
[  150.538359] sh[1428]: reliaburger: counted boot failed, rebooting (systemd-boot falls back after the last try)
{KERNEL}
[    0.007861] secureboot: Secure boot disabled
"""

# Run 47648495237, attempt 1: the first counted boot resets in the initrd.
EARLY_RESET = f"""\
{KERNEL}
[    0.006591] secureboot: Secure boot disabled
\x1b[0;1;31m  !!  \x1b[0m] Rebooting immediately: unit systemd…t.service failed, proceeding in 5s
[    8.975684] reboot: Restarting system
{KERNEL}
[    5.911884] etc-sync[370]: reliaburger: etc-sync: 0 updated, 0 added, 0 removed, 0 changed on this node and kept
[  151.687887] sh[1463]: reliaburger: bun not healthy after 150 s on OS 2026.49.432
[  151.697377] sh[1471]: reliaburger: counted boot failed, rebooting (systemd-boot falls back after the last try)
[  153.074826] reboot: Restarting system
{KERNEL}
[    0.006836] secureboot: Secure boot disabled
"""

# The regression --failing is there for: a stuck unit holds the reboot up
# for systemd-shutdown's 90 s, and the "Restarting system" line is lost too.
HELD_UP = f"""\
{KERNEL}
[  151.513869] sh[1472]: reliaburger: counted boot failed, rebooting (systemd-boot falls back after the last try)
[  152.000000] systemd-shutdown[1]: Sending SIGTERM to remaining processes...
[  242.100000] systemd-shutdown[1]: Sending SIGKILL to remaining processes...
{KERNEL}
"""


class BootConsoleTest(unittest.TestCase):
    def test_a_lost_restart_line_still_bounds_both_reboots(self):
        self.assertEqual(boot_console.reboot_gaps(LOST_RESTART_LINE), [1, 0])

    def test_a_reboot_held_up_by_shutdown_shows_in_its_gap(self):
        self.assertEqual(boot_console.reboot_gaps(HELD_UP), [90])

    def test_the_boot_the_test_stopped_has_no_gap(self):
        stopped = f"{KERNEL}\n[  150.5] sh[1]: reliaburger: counted boot failed, rebooting\n"
        self.assertEqual(boot_console.reboot_gaps(stopped), [])

    def test_a_reset_before_reliaburger_ran_counts_as_early(self):
        self.assertEqual(boot_console.early_resets(EARLY_RESET), 1)
        self.assertEqual(boot_console.reboot_gaps(EARLY_RESET), [1])

    def test_tries_the_check_rebooted_are_not_early(self):
        self.assertEqual(boot_console.early_resets(LOST_RESTART_LINE), 0)

    def test_firmware_lines_before_the_first_kernel_are_ignored(self):
        self.assertEqual(len(boot_console.boots(LOST_RESTART_LINE)), 3)

    def test_the_command_prints_what_hung_check_reads(self):
        with tempfile.NamedTemporaryFile("w", suffix=".log") as log:
            log.write(EARLY_RESET)
            log.flush()
            gaps = subprocess.run([sys.executable, SCRIPT, "gaps", log.name],
                                  capture_output=True, text=True, check=True)
            early = subprocess.run([sys.executable, SCRIPT, "early", log.name],
                                   capture_output=True, text=True, check=True)
        self.assertEqual(gaps.stdout.strip(), "1")
        self.assertEqual(early.stdout.strip(), "1")

    def test_hung_check_reads_the_console_with_this(self):
        script = HUNG_CHECK.read_text()
        self.assertIn('boot_console.py" gaps "$log"', script)
        self.assertIn('boot_console.py" early "$log"', script)


class ValidatefsOrderTest(unittest.TestCase):
    def test_the_initrd_orders_validatefs_after_repart(self):
        lines = [line.strip() for line in DROPIN.read_text().splitlines()
                 if line.strip() and not line.startswith("#")]
        self.assertEqual(lines, ["[Unit]", "After=systemd-repart.service"])


if __name__ == "__main__":
    unittest.main()
