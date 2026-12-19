#!/usr/bin/env python3
"""Write the hardware lane's qualification record (#2656).

    record.py LAB_DIR RECORD_DIR --lab NAME --steps "STEP ..." [--relish "relish 0.4.1 ..."]
              [--release 0.4.1] [--os "NOW NEXT BROKEN"] [--date YYYY-MM-DD]

run-lab.sh's record step calls it. It reads LAB_DIR/results: the step
markers (.done-<step>) and verdicts.tsv, the one line per check that the
steps write. It writes RECORD_DIR/DATE-vX.Y.Z-hardware.md, a record in the
shape of the other files in docs/qualification/, with the lane's verdict at
the top: passed when every step but the optional console check is done and
no check failed, failed when a check failed, incomplete otherwise.

Running it again rewrites the record from the results, and keeps what a
person wrote under its "## Notes" heading. It prints no MAC or address:
the verdict lines name machines by name.
"""

import argparse
import datetime
import re
import sys
from pathlib import Path

OPTIONAL = {"console", "record"}
NOTES = "## Notes"
VERSION = re.compile(r"(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)")


def read_verdicts(results):
    """(time, step, verdict, text) for each line of verdicts.tsv."""
    path = results / "verdicts.tsv"
    if not path.exists():
        return []
    out = []
    for line in path.read_text().splitlines():
        fields = line.split("\t", 3)
        if len(fields) == 4:
            out.append(tuple(fields))
    return out


def done_steps(results, steps):
    """{step: UTC time its marker was left} for the steps that finished."""
    out = {}
    for step in steps:
        marker = results / f".done-{step}"
        if marker.exists():
            when = datetime.datetime.fromtimestamp(marker.stat().st_mtime, datetime.timezone.utc)
            out[step] = when.strftime("%Y-%m-%dT%H:%M:%SZ")
    return out


def lane_status(steps, done, verdicts):
    """passed, failed or incomplete, and the reason."""
    failed = [v for v in verdicts if v[2] == "fail"]
    if failed:
        return "failed", f"{len(failed)} check{'s' if len(failed) != 1 else ''} failed"
    missing = [s for s in steps if s not in done and s not in OPTIONAL]
    if missing:
        return "incomplete", "not run yet: " + ", ".join(missing)
    return "passed", "every step ran and no check failed"


def render(lab, release, date, relish, os_versions, steps, done, verdicts, notes):
    status, why = lane_status(steps, done, verdicts)
    counts = {k: sum(1 for v in verdicts if v[2] == k) for k in ("pass", "fail", "skip", "note")}
    out = [
        f"# Hardware lane: v{release} on the {lab} lab",
        "",
        f"{date}. Written by the record step of `image/lab/run-lab.sh`, the release",
        "gate's hardware lane, from the lab folder's `results/`. The files named",
        "below are in that folder.",
        "",
        f"> **Status: {status}.** {why.capitalize()}. {counts['pass']} passed, "
        f"{counts['fail']} failed, {counts['skip']} skipped, {counts['note']} noted.",
        "",
        "## Setup",
        "",
        f"- **relish:** `{relish or 'unknown'}`",
    ]
    if os_versions:
        names = ("installed", "next", "broken")
        out.append("- **OS:** " + ", ".join(f"{n} {v}" for n, v in zip(names, os_versions.split()) if v != "-"))
    out += ["", "## Checks", "", "| Step | Result | Check | Time (UTC) |", "|---|---|---|---|"]
    for when, step, result, text in verdicts:
        out.append(f"| {step} | {result} | {text.replace('|', '/')} | {when} |")
    if not verdicts:
        out.append("| | | no checks recorded | |")
    out += ["", "## Steps", "", "| Step | Finished (UTC) |", "|---|---|"]
    for step in steps:
        if step == "record":
            continue
        out.append(f"| {step} | {done.get(step, 'not run' + (' (optional)' if step in OPTIONAL else ''))} |")
    out += ["", NOTES, "", notes.strip() or "What the lane can't show by itself goes here.", ""]
    return "\n".join(out)


def kept_notes(path):
    if not path.exists():
        return ""
    text = path.read_text()
    _, found, rest = text.partition("\n" + NOTES + "\n")
    return rest if found else ""


def main(argv):
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("lab_dir")
    a.add_argument("record_dir")
    a.add_argument("--lab", required=True)
    a.add_argument("--steps", required=True)
    a.add_argument("--relish", default="")
    a.add_argument("--release")
    a.add_argument("--os", default="")
    a.add_argument("--date")
    args = a.parse_args(argv)
    release = args.release
    if not release:
        found = VERSION.search(args.relish)
        if not found:
            print("record.py: can't tell the release from relish's version: pass --release", file=sys.stderr)
            return 2
        release = found.group(1)
    release = release.removeprefix("v")
    date = args.date or datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d")
    results = Path(args.lab_dir) / "results"
    steps = args.steps.split()
    verdicts = read_verdicts(results)
    done = done_steps(results, steps)
    record_dir = Path(args.record_dir)
    record_dir.mkdir(parents=True, exist_ok=True)
    path = record_dir / f"{date}-v{release}-hardware.md"
    text = render(args.lab, release, date, args.relish, args.os, steps, done, verdicts, kept_notes(path))
    path.write_text(text)
    print(f"record: {path} ({lane_status(steps, done, verdicts)[0]})")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
