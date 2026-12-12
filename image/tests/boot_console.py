#!/usr/bin/env python3
"""boot_console.py gaps|early <serial log>: read hung-check.sh's console.

hung-check.sh boots one VM through several boots and keeps its serial
console. This reads that console boot by boot, each boot starting at the
kernel's "Linux version" line.

`gaps` prints, for each boot the check failed and that another boot
followed, the kernel seconds from the check's "counted boot failed" to the
last line that boot printed, space-separated. The last line is usually the
kernel's "reboot: Restarting system", but not always: the reset can land
before the console has printed the last lines, and on 6 December 2026 one
try's "Restarting system" never reached it (#2626). A reboot held up by an
orderly shutdown or by systemd-shutdown prints lines of its own well after
the failure, so the last line it did print still bounds the reboot.

`early` prints how many boots that another followed printed no
"reliaburger:" or "hung-check:" line: each reset before Reliaburger's units
ran, so before the boot check could, and on a counted boot spent a try the
test didn't mean to (#2626: systemd-validatefs@sysroot failing in the
initrd).
"""

import re
import sys
from pathlib import Path

BOOT = "Linux version"
FAILED = "reliaburger: counted boot failed, rebooting"
CHECK = ("reliaburger:", "hung-check:")
# The kernel's timestamp; the serial log can put escape sequences first.
STAMP = re.compile(r"\[\s*(\d+\.\d+)\]")


def boots(text):
    """The console's lines, one list per boot, without what came before the
    first kernel (the firmware's)."""
    found = []
    for line in text.splitlines():
        if BOOT in line:
            found.append([])
        if found:
            found[-1].append(line)
    return found


def stamp(line):
    match = STAMP.search(line)
    return float(match.group(1)) if match else None


def ended(text):
    """Every boot but the last, which the test stopped rather than
    rebooted."""
    return boots(text)[:-1]


def reboot_gaps(text):
    gaps = []
    for boot in ended(text):
        failed = next((stamp(line) for line in boot if FAILED in line), None)
        if failed is None:
            continue
        last = max(t for t in map(stamp, boot) if t is not None)
        gaps.append(int(last - failed))
    return gaps


def early_resets(text):
    return sum(1 for boot in ended(text)
               if not any(mark in line for line in boot for mark in CHECK))


def main(what, path):
    text = Path(path).read_text(errors="replace")
    if what == "gaps":
        print(" ".join(str(gap) for gap in reboot_gaps(text)))
    elif what == "early":
        print(early_resets(text))
    else:
        sys.exit(__doc__.splitlines()[0])
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__.splitlines()[0])
    sys.exit(main(sys.argv[1], sys.argv[2]))
