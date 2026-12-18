"""elf_alignment.py reads each loadable segment's alignment from the ELF
program headers, so the release smoke test refuses a `bun` that wasn't
linked with 2 MiB-aligned segments (#3012).
"""
import struct
import tempfile
import unittest
from pathlib import Path

from elf_alignment import NotElf, load_alignments, main

PHOFF = 64
PHENTSIZE = 56


def elf(segments):
    """A minimal 64-bit little-endian ELF image with these (p_type, p_align)
    program headers."""
    header = bytearray(PHOFF)
    header[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<Q", header, 0x20, PHOFF)
    struct.pack_into("<HH", header, 0x36, PHENTSIZE, len(segments))
    for p_type, p_align in segments:
        entry = bytearray(PHENTSIZE)
        struct.pack_into("<I", entry, 0, p_type)
        struct.pack_into("<Q", entry, 0x30, p_align)
        header += entry
    return bytes(header)


PT_LOAD, PT_DYNAMIC, PT_GNU_STACK = 1, 2, 0x6474E551


class LoadAlignments(unittest.TestCase):
    def test_only_loadable_segments_are_read(self):
        image = elf([(6, 8), (PT_LOAD, 0x200000), (PT_LOAD, 0x200000), (PT_DYNAMIC, 8), (PT_GNU_STACK, 16)])
        self.assertEqual(load_alignments(image), [0x200000, 0x200000])

    def test_a_non_elf_file_is_refused(self):
        with self.assertRaises(NotElf):
            load_alignments(b"#!/bin/sh\necho hi\n" + bytes(64))

    def test_a_32_bit_elf_is_refused(self):
        image = bytearray(elf([(PT_LOAD, 0x1000)]))
        image[4] = 1
        with self.assertRaises(NotElf):
            load_alignments(bytes(image))


class Command(unittest.TestCase):
    def run_on(self, image):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "bun"
            path.write_bytes(image)
            return main(["elf_alignment.py", str(path)])

    def test_2_mib_segments_pass(self):
        self.assertEqual(self.run_on(elf([(PT_LOAD, 0x200000), (PT_LOAD, 0x200000)])), 0)

    def test_the_linkers_64_kib_default_fails(self):
        # What the 0.4.0 candidate's bun had.
        self.assertEqual(self.run_on(elf([(PT_LOAD, 0x10000), (PT_LOAD, 0x10000)])), 1)

    def test_one_low_segment_fails(self):
        self.assertEqual(self.run_on(elf([(PT_LOAD, 0x200000), (PT_LOAD, 0x1000)])), 1)

    def test_no_loadable_segment_fails(self):
        self.assertEqual(self.run_on(elf([(PT_DYNAMIC, 8)])), 1)


if __name__ == "__main__":
    unittest.main()
