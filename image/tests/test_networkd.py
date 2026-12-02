"""The appliance's networkd leaves Bun's veths alone (#2620).

`80-wired.network` gives DHCP to the machine's wired NIC. Matching only
`Type=ether` also caught every container veth, since a veth is an Ethernet
link too: on a Wyse 3040, 45 s of jobs gave 762 networkd lines, DHCP errors
on the `vtc-*` peer as Bun moved it into the container, and a second
manager on links Bun owns. Each `.network` file that matches Ethernet links
must exclude veths, in the main image and in the installer.

This reads the files' [Match] sections and applies systemd.network(5)'s
rules for `Type=` and `Kind=`: a list prefixed with `!` is inverted, and a
link with no kind (a physical NIC) passes a list of only inverted globs. A
booted image's `networkctl list` is what shows the veths `unmanaged`.

    python3 -m unittest discover -s image/tests -p 'test_networkd.py'
"""

import fnmatch
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
IMAGE = ROOT / "image"
WIRED = [
    IMAGE / "mkosi.extra" / "usr" / "lib" / "systemd" / "network" / "80-wired.network",
    IMAGE / "mkosi.images" / "installer" / "mkosi.extra" / "usr" / "lib" / "systemd"
    / "network" / "80-wired.network",
]


def match_section(path):
    """The [Match] settings, each key's values split on whitespace."""
    found = {}
    section = None
    for raw in path.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith(("#", ";")):
            continue
        if line.startswith("["):
            section = line
            continue
        if section != "[Match]" or "=" not in line:
            continue
        key, value = line.split("=", 1)
        found.setdefault(key.strip(), []).extend(value.split())
    return found


def list_matches(patterns, value):
    """systemd's net_condition_test_strv: `!` inverts, an absent value
    matches no glob, and a list of only inverted globs passes it."""
    if not patterns:
        return True
    matched = False
    has_positive = False
    for pattern in patterns:
        invert = pattern.startswith("!")
        glob = pattern[1:] if invert else pattern
        if not invert:
            has_positive = True
        if value is not None and fnmatch.fnmatchcase(value, glob):
            if invert:
                return False
            matched = True
    return matched if has_positive else True


def manages(path, link_type, kind):
    match = match_section(path)
    return (list_matches(match.get("Type", []), link_type)
            and list_matches(match.get("Kind", []), kind))


def network_files():
    return sorted(IMAGE.rglob("*.network"))


class WiredNetworkTest(unittest.TestCase):
    def test_both_images_ship_the_wired_file(self):
        for path in WIRED:
            self.assertTrue(path.is_file(), path)

    def test_a_physical_nic_gets_dhcp(self):
        for path in WIRED:
            with self.subTest(path=path.relative_to(ROOT)):
                self.assertTrue(manages(path, "ether", None))
                self.assertIn("DHCP=yes", path.read_text())

    def test_a_veth_is_not_matched(self):
        for path in WIRED:
            with self.subTest(path=path.relative_to(ROOT)):
                self.assertFalse(manages(path, "ether", "veth"))

    def test_no_network_file_matches_a_veth(self):
        files = network_files()
        self.assertTrue(files)
        for path in files:
            with self.subTest(path=path.relative_to(ROOT)):
                self.assertFalse(manages(path, "ether", "veth"))


class ListMatchTest(unittest.TestCase):
    def test_inverted_list_rejects_its_glob(self):
        self.assertFalse(list_matches(["!veth"], "veth"))

    def test_inverted_list_passes_other_kinds_and_none(self):
        self.assertTrue(list_matches(["!veth"], "bridge"))
        self.assertTrue(list_matches(["!veth"], None))

    def test_positive_list_needs_a_match(self):
        self.assertTrue(list_matches(["ether"], "ether"))
        self.assertFalse(list_matches(["ether"], "wlan"))
        self.assertFalse(list_matches(["ether"], None))


if __name__ == "__main__":
    unittest.main()
