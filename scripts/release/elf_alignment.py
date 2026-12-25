"""Check that every loadable segment of an ELF binary is 2 MiB-aligned (#3012).

`bun` is linked with `-z max-page-size=0x200000` (build.rs says why: no
large page-cache folio of its locked code may straddle a 2 MiB boundary).
The release smoke test runs this on each release `bun`, so a build that
lost the link argument never ships. It reads the program headers itself,
so it needs no binutils, and handles 64-bit little-endian ELF, which is
every Linux target Reliaburger builds.

    python3 scripts/release/elf_alignment.py BINARY

Prints each loadable segment's alignment; exits 1 when one is below 2 MiB.
"""
import struct
import sys

REQUIRED = 0x200000
PT_LOAD = 1


class NotElf(ValueError):
    pass


def load_alignments(data):
    """The p_align of every PT_LOAD program header in a 64-bit
    little-endian ELF image, in order."""
    if data[:4] != b"\x7fELF":
        raise NotElf("not an ELF file")
    if data[4] != 2 or data[5] != 1:
        raise NotElf("not a 64-bit little-endian ELF file")
    (phoff,) = struct.unpack_from("<Q", data, 0x20)
    phentsize, phnum = struct.unpack_from("<HH", data, 0x36)
    alignments = []
    for index in range(phnum):
        offset = phoff + index * phentsize
        (p_type,) = struct.unpack_from("<I", data, offset)
        if p_type == PT_LOAD:
            (p_align,) = struct.unpack_from("<Q", data, offset + 0x30)
            alignments.append(p_align)
    return alignments


def main(argv):
    if len(argv) != 2:
        print(f"usage: {argv[0]} BINARY", file=sys.stderr)
        return 2
    with open(argv[1], "rb") as file:
        # The program headers sit near the start; 64 KiB covers them.
        data = file.read(64 * 1024)
    try:
        alignments = load_alignments(data)
    except (NotElf, struct.error) as error:
        print(f"{argv[1]}: {error}", file=sys.stderr)
        return 2
    if not alignments:
        print(f"{argv[1]}: no loadable segments", file=sys.stderr)
        return 1
    print(f"{argv[1]}: LOAD alignments {', '.join(hex(align) for align in alignments)}")
    low = [align for align in alignments if align < REQUIRED]
    if low:
        print(f"{argv[1]}: segments aligned below {REQUIRED:#x}; bun must link with "
              "-z max-page-size=0x200000 (build.rs, #3012)", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
