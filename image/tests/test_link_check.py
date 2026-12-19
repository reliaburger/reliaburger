"""A boot with no network link says why, and tries twice to bring it up (#2583).

On 23 November 2026 wyse-1 came back from a warm reboot with its link LED
off and stayed that way for 20 minutes (#2245). Replugging the cable didn't
help; a power cycle did. The boot deadline now reboots a counted boot that
gets stuck like that, but nothing said what the NIC looked like, and an
uncounted boot had no way back at all.

`/usr/lib/reliaburger/link-check` waits for a wired interface to get a
carrier. Every boot logs when it did. If none has one a minute after
systemd-networkd started, it logs what the kernel sees of each wired NIC,
takes them down and up, then unbinds and binds their drivers, and says
which step (if any) brought the link up. On a Wyse that tells the next
failure's layer apart: the link negotiation, the driver's state, or
something only a power cycle clears.

The tests run the script against a stand-in sysfs (`LINK_CHECK_SYSFS`) and
uptime (`LINK_CHECK_UPTIME`), with stub `ip`, `dmesg` and `sleep`. The
`sleep` stub plays the hardware: it raises the carrier after a number of
seconds, after a down and up, or after a rebind, as each test asks.

    python3 -m unittest discover -s image/tests -p 'test_link_check.py'
"""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXTRA = ROOT / "image" / "mkosi.extra"
LIB = EXTRA / "usr" / "lib"
UNITS = LIB / "systemd" / "system"
UNIT = UNITS / "reliaburger-link-check.service"
SCRIPT = LIB / "reliaburger" / "link-check"
WORKFLOW = ROOT / ".github" / "workflows" / "appliance.yml"

PCI = "0000:01:00.0"
NIC = "enp1s0"

STUBS = {
    # Logs each call; `link set dev X up` raises X's carrier when
    # FIXED_BY=bounce.
    "ip": 'echo "ip $*" >> "$STUB_DIR/calls"\n'
          'case "$*" in\n'
          '  *"link set dev "*" up")\n'
          '    dev=$(echo "$*" | sed "s/.*link set dev \\([^ ]*\\) up/\\1/")\n'
          '    [ "${FIXED_BY:-}" = bounce ] && echo 1 > "$SYSFS/class/net/$dev/carrier"\n'
          '    ;;\n'
          '  *"link show"*) echo "2: $NIC: <NO-CARRIER,BROADCAST,MULTICAST,UP> mtu 1500 state DOWN" ;;\n'
          "esac\n"
          "exit 0\n",
    "dmesg": "echo '[    0.2] pci 0000:01:00.0: BAR 0 [io  0xe000-0xe0ff]'\n"
             "echo '[    2.1] r8169 0000:01:00.0 eth0: RTL8168h/8111h, 3c:22:fb:00:00:01, XID 541'\n"
             "echo '[    2.3] Generic FE-GE Realtek PHY r8169-0-100:00: attached PHY driver'\n"
             "echo '[    2.4] pcieport 0000:00:1c.0: AER: Corrected error message received'\n"
             "echo '[   31.2] r8169 0000:01:00.0 enp1s0: Link is Down'\n"
             "echo '[   31.3] usb 1-1: new high-speed USB device'\n",
    # One call is one second. AFTER=N raises every wired NIC's carrier on
    # the Nth second; FIXED_BY=rebind raises it once the driver's bind file
    # has been written.
    "sleep": 'n=$(cat "$STUB_DIR/seconds" 2>/dev/null || echo 0)\n'
             "n=$((n + 1))\n"
             'echo "$n" > "$STUB_DIR/seconds"\n'
             'if [ -n "${AFTER:-}" ] && [ "$n" -ge "$AFTER" ]; then\n'
             '  for c in "$SYSFS"/class/net/*/carrier; do echo 1 > "$c"; done\n'
             "fi\n"
             'if [ "${FIXED_BY:-}" = rebind ] && [ -s "$SYSFS/bus/pci/drivers/r8169/bind" ]; then\n'
             '  for c in "$SYSFS"/class/net/*/carrier; do echo 1 > "$c"; done\n'
             "fi\n"
             "exit 0\n",
}


class LinkCheckScript(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.stubs = self.dir / "stubs"
        self.stubs.mkdir()
        for name, body in STUBS.items():
            path = self.stubs / name
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(path.stat().st_mode | stat.S_IXUSR)
        self.sysfs = self.dir / "sys"
        self.uptime = self.dir / "uptime"
        self.uptime.write_text("34.50 60.00\n")
        lo = self.sysfs / "class" / "net" / "lo"
        lo.mkdir(parents=True)
        (lo / "type").write_text("772\n")
        (lo / "carrier").write_text("1\n")

    def tearDown(self):
        self.tmp.cleanup()

    def add_nic(self, name=NIC, pci=PCI, driver="r8169", carrier="0", wireless=False):
        device = self.sysfs / "devices" / "pci0000:00" / pci
        device.mkdir(parents=True)
        (device / "power_state").write_text("D0\n")
        drivers = self.sysfs / "bus" / "pci" / "drivers" / driver
        drivers.mkdir(parents=True, exist_ok=True)
        (drivers / "bind").touch()
        (drivers / "unbind").touch()
        (device / "driver").symlink_to(drivers)
        net = self.sysfs / "class" / "net" / name
        net.mkdir(parents=True)
        (net / "device").symlink_to(device)
        (net / "type").write_text("1\n")
        (net / "carrier").write_text(carrier + "\n")
        (net / "operstate").write_text("down\n" if carrier == "0" else "up\n")
        (net / "speed").write_text("-1\n")
        if wireless:
            (net / "wireless").mkdir()
        return drivers

    def add_bridge(self, name="rb0"):
        # A bridge or veth: no `device`, so not a NIC to check.
        net = self.sysfs / "class" / "net" / name
        net.mkdir(parents=True)
        (net / "type").write_text("1\n")
        (net / "carrier").write_text("0\n")

    def run_check(self, **extra_env):
        env = dict(
            os.environ,
            PATH=f"{self.stubs}:{os.environ['PATH']}",
            STUB_DIR=str(self.stubs),
            SYSFS=str(self.sysfs),
            NIC=NIC,
            LINK_CHECK_SYSFS=str(self.sysfs),
            LINK_CHECK_UPTIME=str(self.uptime),
            **extra_env,
        )
        result = subprocess.run(["bash", str(SCRIPT)], env=env, capture_output=True,
                                text=True, timeout=30)
        calls = self.stubs / "calls"
        self.calls = calls.read_text().splitlines() if calls.exists() else []
        seconds = self.stubs / "seconds"
        self.seconds = int(seconds.read_text()) if seconds.exists() else 0
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout + result.stderr

    def test_a_link_that_is_up_is_logged_and_nothing_is_touched(self):
        drivers = self.add_nic(carrier="1")
        out = self.run_check()
        self.assertIn(f"reliaburger-link-check: link up on {NIC} (r8169), 34 s after the kernel started",
                      out)
        self.assertEqual(self.calls, [])
        self.assertEqual((drivers / "unbind").read_text(), "")

    def test_a_link_that_comes_up_while_it_waits_is_logged_when_it_did(self):
        self.add_nic()
        out = self.run_check(AFTER="5")
        self.assertIn(f"link up on {NIC} (r8169)", out)
        self.assertEqual(self.seconds, 5)
        self.assertNotIn("no link", out)

    def test_a_machine_with_no_wired_nic_has_nothing_to_check(self):
        self.add_bridge()
        self.add_nic(name="wlp2s0", pci="0000:02:00.0", driver="iwlwifi", wireless=True)
        out = self.run_check()
        self.assertIn("no wired network interface; nothing to check", out)
        self.assertEqual(self.seconds, 0)

    def test_one_wired_nic_with_a_link_is_enough(self):
        # A mini PC with two ports and one cable: the empty port isn't a fault.
        self.add_nic(carrier="1")
        spare = self.add_nic(name="enp2s0", pci="0000:02:00.0", driver="igb")
        out = self.run_check()
        self.assertIn(f"link up on {NIC} (r8169)", out)
        self.assertEqual(self.calls, [])
        self.assertEqual((spare / "unbind").read_text(), "")

    def test_no_link_logs_what_the_kernel_sees_of_the_nic(self):
        self.add_nic()
        out = self.run_check()
        self.assertIn(f"no link on any wired interface 60 s after systemd-networkd started", out)
        # Enough to tell the layers apart on the next failure.
        self.assertIn(f"{NIC}: driver r8169 at {PCI}, operstate down, carrier 0, speed -1, power D0", out)
        self.assertIn(f"ip -d -s link show dev {NIC}", self.calls)
        self.assertIn("Link is Down", out)
        self.assertIn("attached PHY driver", out)
        self.assertIn("AER: Corrected error", out)
        self.assertNotIn("new high-speed USB device", out, "only the NIC's kernel lines")
        self.assertNotIn("BAR 0", out, "not the PCI bus's resource lines")

    def test_a_down_and_up_that_brings_the_link_back_says_so(self):
        drivers = self.add_nic()
        out = self.run_check(FIXED_BY="bounce")
        self.assertIn(f"ip link set dev {NIC} down", self.calls)
        self.assertIn(f"ip link set dev {NIC} up", self.calls)
        self.assertIn(f"link up on {NIC} (r8169) after taking it down and up", out)
        self.assertEqual((drivers / "unbind").read_text(), "", "no rebind once the link is back")

    def test_a_rebind_that_brings_the_link_back_says_so(self):
        drivers = self.add_nic()
        out = self.run_check(FIXED_BY="rebind")
        self.assertEqual((drivers / "unbind").read_text().strip(), PCI)
        self.assertEqual((drivers / "bind").read_text().strip(), PCI)
        self.assertIn(f"binding r8169 to {PCI} again", out)
        self.assertIn(f"link up on {NIC} (r8169) after binding its driver again", out)

    def test_a_link_that_stays_down_ends_with_the_known_remedy(self):
        drivers = self.add_nic()
        out = self.run_check()
        self.assertEqual((drivers / "bind").read_text().strip(), PCI)
        self.assertIn("still no link after binding the drivers again", out)
        self.assertIn("power cycle", out)
        # Done well inside the boot deadline's 180 s, so a counted boot's
        # check can still pass if the rebind worked.
        self.assertLessEqual(self.seconds, 110)

    def test_every_wired_nic_is_tried_when_none_has_a_link(self):
        first = self.add_nic()
        second = self.add_nic(name="enp2s0", pci="0000:02:00.0", driver="igb")
        self.run_check()
        self.assertEqual((first / "bind").read_text().strip(), PCI)
        self.assertEqual((second / "bind").read_text().strip(), "0000:02:00.0")


def unit_settings():
    found = {}
    for line in UNIT.read_text().splitlines():
        if line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        found.setdefault(key, []).append(value)
    return found


class LinkCheckUnit(unittest.TestCase):
    def test_it_starts_once_networkd_has_the_links(self):
        settings = unit_settings()
        self.assertIn("systemd-networkd.service", " ".join(settings["After"]))

    def test_it_never_holds_the_boot_up_or_fails_it(self):
        # Not a oneshot: multi-user.target would wait for it, up to two
        # minutes on a boot with no link.
        settings = unit_settings()
        self.assertEqual(settings["Type"], ["exec"])
        (command,) = settings["ExecStart"]
        self.assertTrue(command.startswith("-"), "a failed check must never fail the boot")
        self.assertEqual(Path(command[1:]), Path("/") / SCRIPT.relative_to(EXTRA))
        self.assertTrue(SCRIPT.stat().st_mode & stat.S_IXUSR)

    def test_its_test_overrides_never_come_from_the_manager(self):
        unset = " ".join(unit_settings()["UnsetEnvironment"]).split()
        self.assertEqual(sorted(unset), ["LINK_CHECK_SYSFS", "LINK_CHECK_UPTIME"])

    def test_it_is_enabled_from_usr(self):
        # As the other boot units: an OS update doesn't change /etc, so a
        # preset would never enable it on a node installed from an older image.
        link = UNITS / "multi-user.target.wants" / UNIT.name
        self.assertTrue(link.is_symlink())
        self.assertEqual(Path(os.readlink(link)), Path("..") / UNIT.name)

    def test_its_lines_reach_the_console_and_the_journal(self):
        self.assertEqual(unit_settings()["StandardOutput"], ["journal+console"])

    def test_the_ci_boot_test_waits_for_its_link_up_line(self):
        # The line the script prints when a link is up, as the CI boot test
        # greps it from the serial console.
        self.assertIn('say "link up on $nic', SCRIPT.read_text())
        self.assertIn('linked="reliaburger-link-check: link up on "', WORKFLOW.read_text())


if __name__ == "__main__":
    unittest.main()
