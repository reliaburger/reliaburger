"""The appliance keeps a hung boot's journal on its disk (#2583).

wyse-1's journal stopped 12 s into a boot that hung for 20 minutes, and a
reset 90 s into a hung QEMU boot of the 0.3.4 image kept only its first 35
s. journald syncs its files every 5 minutes by default; before that, what
reaches the disk is up to the kernel. The image's drop-in makes journald
sync soon after it writes. `image/tests/hung-check.sh --journal` checks the
result on a booted image; this checks the setting.

    python3 -m unittest discover -s image/tests -p 'test_journald.py'
"""

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DROP_IN = (ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "systemd" / "journald.conf.d"
           / "50-reliaburger.conf")
# hung-check.sh --journal allows 15 s between the console's last heartbeat
# and the journal's; heartbeats are 5 s apart.
MOST_LOST_SECONDS = 10


def journal_settings():
    text = DROP_IN.read_text()
    section = text.split("[Journal]", 1)[1]
    return dict(line.split("=", 1) for line in section.splitlines()
                if line and not line.startswith("#"))


class JournaldSettings(unittest.TestCase):
    def test_journald_syncs_soon_after_it_writes(self):
        value = journal_settings().get("SyncIntervalSec")
        self.assertIsNotNone(value, "the drop-in leaves SyncIntervalSec= at its 5 minutes")
        match = re.fullmatch(r"(\d+)s", value)
        self.assertIsNotNone(match, f"SyncIntervalSec={value} isn't in seconds")
        self.assertLessEqual(int(match.group(1)), MOST_LOST_SECONDS)

    def test_the_journal_stays_on_the_disk(self):
        # Storage= defaults to auto: persistent, since the image has
        # /var/log/journal. volatile or none would keep nothing at all.
        self.assertIn(journal_settings().get("Storage", "auto"), ("auto", "persistent"))


if __name__ == "__main__":
    unittest.main()
