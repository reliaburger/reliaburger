"""Tests for the netboot installer's leave-disk, which runs when the installer
leaves a used disk alone: relish netboot's operator said no, nobody answered,
or reliaburger.wipe=1 met a node's data (#3023). A disk that holds Reliaburger
OS boots again, so a node a netboot run reached by mistake comes straight
back; any other disk powers the machine off, as before. They run the real
scripts with fake lsblk, efibootmgr, systemctl, sleep and uname on PATH:

    python3 -m unittest discover -s image/tests
"""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

LIBEXEC = (
    Path(__file__).resolve().parents[1]
    / "mkosi.images/installer/mkosi.extra/usr/lib/reliaburger"
)
SCRIPT = LIBEXEC / "leave-disk"
BOOT_ENTRY = LIBEXEC / "boot-entry"
INSTALLER = LIBEXEC / "install"

# Firmware that network-boots first, as a Wyse does after relish netboot.
FIRMWARE = (
    "BootCurrent: 0001\n"
    "BootOrder: 0001,0000\n"
    "Boot0000* Reliaburger OS\tHD(1,GPT,...)/File(\\EFI\\systemd\\systemd-bootx64.efi)\n"
    "Boot0001* UEFI PXE IPv4\n"
)

# A fake efibootmgr: no arguments lists $EFI_STATE; -c adds Boot0007
# (unless $EFI_FAIL is set), -b <n> -B deletes Boot<n>. Every call is logged.
EFIBOOTMGR = r"""#!/bin/bash
echo "$*" >> "$EFI_LOG"
if [ $# -eq 0 ]; then cat "$EFI_STATE"; exit 0; fi
num=
while [ $# -gt 0 ]; do
    case $1 in
        -b) num=$2; shift ;;
        -B) grep -v "^Boot$num" "$EFI_STATE" > "$EFI_STATE.new"; mv "$EFI_STATE.new" "$EFI_STATE" ;;
        -c) [ -z "${EFI_FAIL:-}" ] || exit 5; printf 'Boot0007* Reliaburger OS\tHD(...)\n' >> "$EFI_STATE" ;;
    esac
    shift
done
"""


class LeaveDisk(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        tmp = Path(self.tmp.name)
        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        self.log = tmp / "calls"
        self.efi_log = tmp / "efibootmgr"
        self.efi_state = tmp / "efivars"
        self.efi_state.write_text(FIRMWARE)
        fakes = {
            "lsblk": 'printf %s "$LSBLK_OUT"\nexit "${LSBLK_EXIT:-0}"\n',
            "efibootmgr": None,
            "systemctl": 'echo "systemctl $*" >> "$CALLS"\n',
            "sleep": 'echo "sleep $*" >> "$CALLS"\n',
            "uname": "echo x86_64\n",
        }
        for name, body in fakes.items():
            fake = bin_dir / name
            fake.write_text(EFIBOOTMGR if body is None else "#!/bin/sh\n" + body)
            fake.chmod(0o755)
        self.path = f"{bin_dir}:{os.environ['PATH']}"
        self.screen = tmp / "tty1"

    def tearDown(self):
        self.tmp.cleanup()

    def run_script(self, partlabels, lsblk_exit=0, efi_fail=False):
        env = dict(
            os.environ,
            PATH=self.path,
            LSBLK_OUT="".join(f"{label}\n" for label in partlabels),
            LSBLK_EXIT=str(lsblk_exit),
            CALLS=str(self.log),
            EFI_LOG=str(self.efi_log),
            EFI_STATE=str(self.efi_state),
            RELIABURGER_SCREEN=str(self.screen),
        )
        if efi_fail:
            env["EFI_FAIL"] = "1"
        return subprocess.run(
            ["bash", str(SCRIPT), "/dev/mmcblk0"],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def calls(self):
        return self.log.read_text().splitlines() if self.log.exists() else []

    def efi_calls(self):
        return self.efi_log.read_text().splitlines() if self.efi_log.exists() else []

    def assert_powered_off(self, done):
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.calls(), ["sleep 60", "systemctl poweroff"])
        self.assertNotIn("-n 0007", self.efi_calls())

    def test_a_declined_node_disk_boots_instead_of_powering_off(self):
        done = self.run_script(["", "", "reliaburger-data", "reliaburger-data"])
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.calls(), ["systemctl reboot"])
        efi = self.efi_calls()
        # The disk's entry is made, put first and booted next.
        self.assertIn(
            "-q -c -d /dev/mmcblk0 -p 1 -L Reliaburger OS"
            " -l \\EFI\\systemd\\systemd-bootx64.efi",
            efi,
        )
        self.assertTrue(
            any(call.startswith("-q -o 0007,") for call in efi), efi
        )
        self.assertIn("-q -n 0007", efi)
        self.assertIn("booting it", done.stdout)
        self.assertIn("booting it", self.screen.read_text())

    def test_a_declined_foreign_disk_still_powers_off(self):
        done = self.run_script(["", "EFI system partition", "Basic data partition"])
        self.assert_powered_off(done)
        self.assertEqual(self.efi_calls(), [])
        self.assertIn("powering off in 60 s", done.stdout)

    def test_a_blank_partition_table_powers_off(self):
        done = self.run_script(["", "", ""])
        self.assert_powered_off(done)

    def test_only_the_exact_partition_name_counts_as_reliaburger_os(self):
        done = self.run_script(["", "old-reliaburger-data", "reliaburger-data-2"])
        self.assert_powered_off(done)

    def test_a_disk_it_cannot_read_powers_off(self):
        # Without lsblk it can't tell the disk holds Reliaburger OS, and
        # booting something unknown is no better than switching it off.
        done = self.run_script(["reliaburger-data"], lsblk_exit=32)
        self.assert_powered_off(done)

    def test_no_boot_entry_falls_back_to_powering_off(self):
        # Rebooting without BootNext would only network-boot the installer
        # again, and ask again.
        done = self.run_script(["", "reliaburger-data"], efi_fail=True)
        self.assert_powered_off(done)
        self.assertIn("no boot entry", done.stdout)


class Installer(unittest.TestCase):
    """The installer hands every disk it leaves alone to leave-disk."""

    def setUp(self):
        self.text = INSTALLER.read_text()

    def test_a_declined_wipe_goes_to_leave_disk(self):
        ask = self.text.index('/usr/lib/reliaburger/ask-to-wipe "$ask" "$disk"')
        wiping = self.text.index('say "wiping $disk"')
        leave = self.text.index('exec /usr/lib/reliaburger/leave-disk "$disk"', ask)
        self.assertLess(leave, wiping)

    def test_a_node_disk_under_reliaburger_wipe_goes_to_leave_disk(self):
        check = self.text.index('if /usr/lib/reliaburger/holds-node "$disk"; then')
        ask = self.text.index("elif [ -n \"$ask\" ]; then", check)
        branch = self.text[check:ask]
        self.assertIn('exec /usr/lib/reliaburger/leave-disk "$disk"', branch)
        self.assertNotIn("fail ", branch)

    def test_the_installer_no_longer_powers_off_itself(self):
        self.assertNotIn("systemctl poweroff", self.text)

    def test_the_installer_and_leave_disk_make_boot_entries_the_same_way(self):
        self.assertNotIn("boot_disk_first() {", self.text)
        self.assertEqual(self.text.count("/usr/lib/reliaburger/boot-entry"), 2)
        self.assertIn("boot-entry", SCRIPT.read_text())

    def test_the_scripts_are_executable_and_say_things_the_same_way(self):
        def say_lines(script):
            return [
                line
                for line in script.read_text().splitlines()
                if line.startswith(("say()", "screen="))
            ]

        for script in (SCRIPT, BOOT_ENTRY):
            self.assertTrue(os.access(script, os.X_OK), script)
        self.assertEqual(say_lines(SCRIPT), say_lines(INSTALLER))
        self.assertEqual(len(say_lines(SCRIPT)), 2)


if __name__ == "__main__":
    unittest.main()
