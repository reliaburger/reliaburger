"""The appliance stops memory compaction moving Bun's locked code (#3012).

Bun locks its code in memory so the agent loop never waits on the disk for
an instruction. With the kernel's default `vm.compact_unevictable_allowed
= 1`, compaction split large page-cache folios of that code, the split
unmapped them despite the lock, and reclaim took them: the next instruction
fetch read them back from the disk. The image's sysctl.d file sets it to 0,
and the quickstart VM's provisioning writes the same file. This checks the
two agree.

    python3 -m unittest discover -s image/tests -p 'test_sysctl.py'
"""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
NAME = "60-reliaburger-memory.conf"
DROP_IN = ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "sysctl.d" / NAME
PROVISION = ROOT / "src" / "relish" / "quickstart" / "provision.rs"
SETTING = "vm.compact_unevictable_allowed = 0"


def settings(text):
    return [line.strip() for line in text.splitlines() if line.strip() and not line.startswith("#")]


class MemorySysctl(unittest.TestCase):
    def test_the_appliance_leaves_locked_pages_where_they_are(self):
        self.assertEqual(settings(DROP_IN.read_text()), [SETTING])

    def test_the_quickstart_guest_writes_the_same_file(self):
        source = PROVISION.read_text()
        match = re.search(r"const KEEP_LOCKED_CODE_MAPPED: &str = \"echo '([^']*)' \| tee (\S+) ", source)
        self.assertIsNotNone(match, "provision.rs no longer writes the memory sysctl file with tee")
        self.assertEqual(match.group(1), SETTING)
        self.assertEqual(Path(match.group(2)), Path("/etc/sysctl.d") / NAME)


if __name__ == "__main__":
    unittest.main()
