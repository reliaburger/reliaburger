"""resident_code.py finds locked code whose pages the kernel has dropped
(#3012): a locked mapping keeps its `lo` flag after compaction and reclaim
have taken its pages, so only Rss against Size shows the loss.
"""
import tempfile
import unittest
from pathlib import Path

from resident_code import describe, locked_mappings, main, short


def block(header, size, rss, flags):
    return (f"{header}\nSize:{size:>16} kB\nRss:{rss:>17} kB\nPss:{rss:>17} kB\n"
            f"Locked:{rss:>14} kB\nVmFlags: {flags}\n")


BUN_TEXT = "aaaab0000000-aaaab8000000 r-xp 00000000 fd:01 1048601                    /usr/local/bin/bun"
BUN_RODATA = "aaaab8000000-aaaab9000000 r--p 08000000 fd:01 1048601                    /usr/local/bin/bun"
BUN_DATA = "aaaab9000000-aaaab9100000 rw-p 09000000 fd:01 1048601                    /usr/local/bin/bun"
HEAP = "aaaac0000000-aaaac2000000 rw-p 00000000 00:00 0                          [heap]"
VDSO = "ffffb8000000-ffffb8002000 r-xp 00000000 00:00 0                          [vdso]"


class LockedMappings(unittest.TestCase):
    def test_only_locked_file_mappings_count(self):
        smaps = (block(BUN_TEXT, 131072, 131072, "rd ex mr mw me lo dw")
                 + block(BUN_RODATA, 16384, 16384, "rd mr mw me lo dw")
                 + block(BUN_DATA, 1024, 512, "rd wr mr mw me ac")
                 # A pseudo-mapping is never a file, locked or not.
                 + block(VDSO, 8, 8, "rd ex mr mw me de lo")
                 + block(HEAP, 32768, 1024, "rd wr mr mw me ac"))
        found = locked_mappings(smaps)
        self.assertEqual([m["range"] for m in found], ["aaaab0000000-aaaab8000000", "aaaab8000000-aaaab9000000"])
        self.assertEqual(found[0]["path"], "/usr/local/bin/bun")
        self.assertEqual((found[0]["size_kb"], found[0]["rss_kb"]), (131072, 131072))
        self.assertFalse(any(short(m) for m in found))

    def test_a_locked_mapping_that_lost_pages_is_short_though_still_flagged(self):
        # The #3012 picture: 129,392 kB of text fell to 74,068 kB, `lo` intact.
        smaps = block(BUN_TEXT, 129392, 74068, "rd ex mr mw me lo dw")
        (text,) = locked_mappings(smaps)
        self.assertTrue(short(text))
        self.assertIn("SHORT by 55324 kB", describe(text))
        self.assertTrue(short(text, allow_kb=512))
        self.assertFalse(short(text, allow_kb=55324))
        self.assertIn("resident but for 55324 kB", describe(text, allow_kb=60000))

    def test_a_flag_named_like_lo_is_not_lo(self):
        # VmFlags are two-letter words; "lo" must be a whole one.
        smaps = block(BUN_TEXT, 4096, 4096, "rd ex mr mw me dw lf")
        self.assertEqual(locked_mappings(smaps), [])

    def test_a_path_with_spaces_is_kept_whole(self):
        header = "00400000-00800000 r-xp 00000000 fd:01 77 /usr/local/bin/bun (deleted)"
        (text,) = locked_mappings(block(header, 4096, 4096, "rd ex lo"))
        self.assertEqual(text["path"], "/usr/local/bin/bun (deleted)")


class Command(unittest.TestCase):
    def run_on(self, smaps):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "smaps"
            path.write_text(smaps)
            return main(["resident_code.py", str(path)])

    def test_all_resident_passes(self):
        self.assertEqual(self.run_on(block(BUN_TEXT, 4096, 4096, "rd ex lo")), 0)

    def test_a_short_mapping_fails(self):
        self.assertEqual(self.run_on(block(BUN_TEXT, 4096, 4000, "rd ex lo")), 1)

    def test_a_shortfall_within_the_allowance_passes(self):
        # The edge folios the kernel never counts as locked (#3012): 160 kB
        # at the end of a 2 MiB-aligned release Bun's text.
        smaps = block(BUN_TEXT, 129440, 129280, "rd ex lo")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "smaps"
            path.write_text(smaps)
            self.assertEqual(main(["resident_code.py", "--allow-kb", "512", str(path)]), 0)
            self.assertEqual(main(["resident_code.py", "--allow-kb", "100", str(path)]), 1)
            self.assertEqual(main(["resident_code.py", str(path)]), 1)

    def test_a_bad_allowance_is_a_usage_error(self):
        self.assertEqual(main(["resident_code.py", "--allow-kb", "lots", "/proc/1/smaps"]), 2)

    def test_no_lock_at_all_is_not_a_pass(self):
        self.assertEqual(self.run_on(block(BUN_TEXT, 4096, 4096, "rd ex")), 2)


if __name__ == "__main__":
    unittest.main()
