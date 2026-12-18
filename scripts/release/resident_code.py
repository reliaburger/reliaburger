"""Is Bun's locked code still in memory? (#3012), stdlib only.

Bun locks its code in memory at startup (src/bun/resident_code.rs), and the
kernel keeps the lock's marks even after it has dropped the pages: a locked
mapping still has `lo` in its VmFlags and a `Locked:` total, while its Rss
falls below its Size. That is what compaction did to Bun's code on a node
with `vm.compact_unevictable_allowed = 1`, and why a check made only at
startup can't see it. This reads a /proc/PID/smaps and names every locked
file mapping whose pages aren't all resident.

    python3 scripts/release/resident_code.py [--allow-kb N] /proc/PID/smaps

It prints one line per locked file mapping and exits 1 when any of them is
short by more than N kB (default 0), 2 when there's no locked file mapping
at all.

Some shortfall is out of Bun's hands. The kernel counts a large folio as
locked only when the whole folio is mapped in the locked range, so a folio
that runs past the end of a mapping, or one of whose pages a process has
copied on write (the RELRO data), is never locked and can be reclaimed. On
a 2 MiB-aligned release Bun that came to 32 to 180 kB under 15 minutes of
pressure, none of it touched; qualify-resident-code.sh allows 512 kB a
mapping and judges by major faults as well.
"""
import re
import sys

HEADER = re.compile(r"^([0-9a-f]+)-([0-9a-f]+) (\S{4}) \S+ \S+ \S+\s*(.*)$")


def locked_mappings(smaps):
    """Every locked file mapping in a smaps text, as dicts with `range`,
    `permissions`, `path`, `size_kb` and `rss_kb`, in the file's order."""
    found = []
    current = None
    for line in smaps.splitlines():
        header = HEADER.match(line)
        if header:
            start, end, permissions, path = header.groups()
            current = {"range": f"{start}-{end}", "permissions": permissions, "path": path.strip(),
                       "size_kb": None, "rss_kb": None}
            continue
        if current is None or ":" not in line:
            continue
        name, value = line.split(":", 1)
        if name in ("Size", "Rss"):
            current[f"{name.lower()}_kb"] = int(value.split()[0])
        elif name == "VmFlags":
            if "lo" in value.split() and current["path"].startswith("/"):
                found.append(current)
            current = None
    return found


def missing_kb(mapping):
    """How much of a locked mapping isn't resident, in kB."""
    return (mapping["size_kb"] or 0) - (mapping["rss_kb"] or 0)


def short(mapping, allow_kb=0):
    """Whether more than `allow_kb` of a locked mapping isn't resident, or
    its block lacked a size."""
    if mapping["rss_kb"] is None or mapping["size_kb"] is None:
        return True
    return missing_kb(mapping) > allow_kb


def describe(mapping, allow_kb=0):
    missing = missing_kb(mapping)
    if short(mapping, allow_kb):
        verdict = f"SHORT by {missing} kB"
    elif missing > 0:
        verdict = f"resident but for {missing} kB (allowed {allow_kb})"
    else:
        verdict = "resident"
    return (f"{mapping['range']} {mapping['permissions']} {mapping['path']} "
            f"size={mapping['size_kb']} kB rss={mapping['rss_kb']} kB {verdict}")


def main(argv):
    allow_kb = 0
    if len(argv) == 4 and argv[1] == "--allow-kb" and argv[2].isdigit():
        allow_kb = int(argv[2])
        argv = [argv[0], argv[3]]
    if len(argv) != 2:
        print(f"usage: {argv[0]} [--allow-kb N] /proc/PID/smaps", file=sys.stderr)
        return 2
    with open(argv[1]) as file:
        mappings = locked_mappings(file.read())
    if not mappings:
        print("no locked file mappings: is the lock on?", file=sys.stderr)
        return 2
    for mapping in mappings:
        print(describe(mapping, allow_kb))
    return 1 if any(short(mapping, allow_kb) for mapping in mappings) else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
