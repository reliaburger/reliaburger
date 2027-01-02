#!/usr/bin/env python3
"""The power-cut run in the torture history's format (docs/design/torture-history.md, #3413).

  write --evidence DIR     history.jsonl from everything the run has kept so far; the harness
                           calls it after every cut and when it stops
  fault --evidence DIR --id ID --step start|active|clear|end [--kind KIND] [--node NAME]... [--failed]
                           note one step of a fault that isn't a cut, as it happens

It reads run.json, cuts.jsonl, live.jsonl and each cut's directory, copies what was read
into the format's words, and judges nothing. It writes the whole file again each time, so
a run that's paused and resumed has one history.

live.jsonl holds what was asked for outside the cuts' own lines, as it happened: the
changes, the disk faults, and the cluster's orderly stops. A later line with the same id
adds to the earlier one, so a harness that died in the middle left what it knew.
"""
import argparse
import calendar
import json
import os
from pathlib import Path
import sys
import time

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]

import endurance  # noqa: E402
import three_nodes  # noqa: E402
import torture_changes  # noqa: E402
import torture_history  # noqa: E402
from torture_history_convert import Converter, present  # noqa: E402

LIVE = "live.jsonl"
MISSING = (
    "the setup, and the first deploy of the soak's own apps, which comes before the first line",
    "the last number an app printed before a cut, only a lower one read shortly before it",
    "the times of the readings after a cut, other than within a minute or so",
)
MISSING_ONE = ("what each machine's own software and clock said", "any change to an app during the run")


def note(evidence, **entry):
    """Append to live.jsonl."""
    torture_history.write(Path(evidence) / LIVE, entry)


def merged(evidence):
    """live.jsonl, one entry for each id, in the order they began."""
    found = {}
    for entry in torture_history.read_log(Path(evidence) / LIVE):
        found.setdefault(entry["id"], {}).update(entry)
    return list(found.values())


def unix_ms(text):
    try:
        return calendar.timegm(time.strptime(text, "%Y-%m-%dT%H:%M:%SZ")) * 1000
    except (TypeError, ValueError):
        return None


class History:
    """The lines so far."""

    def __init__(self, evidence):
        self.evidence = Path(evidence)
        self.entries = []

    def line(self, event, at_ms, **fields):
        if at_ms is not None:
            self.entries.append(dict(present(**fields), event=event, source="evidence", wall_ms=at_ms))

    def see(self, what, began_ms, ended_ms, **fields):
        if began_ms is not None:
            self.line("observe", ended_ms, what=what, began_wall_ms=began_ms, **fields)

    def fault(self, identity, kind, nodes, start, active=None, ok=True, clear=None, end=None):
        self.line("fault_start", start, id=identity, kind=kind, nodes=nodes or None)
        self.line("fault_active", active, id=identity, outcome="ok" if ok else "unknown")
        self.line("fault_clear", clear, id=identity)
        self.line("fault_end", end, id=identity)

    def change(self, entry):
        op = entry.get("op", "deploy")
        app = torture_changes.entry(entry["app"], **({} if op == "delete" else dict(
            version=entry["version"], replicas=1, image=torture_changes.IMAGE)))
        self.line("call", entry["asked_ms"], id=entry["id"], client="soak", op=op, node=entry["node"], apps=[app])
        outcome = entry.get("outcome")
        # With no answer there's no `return`: the run was stopped while it waited.
        self.line("return", entry.get("answered_ms"), id=entry["id"], outcome=outcome, status=entry.get("status"),
                  claim="accepted" if outcome == "ok" else None, error=entry.get("error"))

    def power(self, cut, power):
        """One node's cut. Lima sometimes needs a second stop of a guest that had booted, which is a cut too."""
        identity, node = f"power_off-{cut}-{power['node']}", [power["node"]]
        again = power.get("again_asked_ms")
        # A start that failed leaves no `fault_end`: nobody knows that the power came back.
        on = power.get("on_ms") if power.get("started", True) else None
        self.fault(identity, "power_off", node, power["asked_ms"], power.get("off_ms"), power.get("ok", True),
                   clear=power.get("first_on_ms") or power.get("on_asked_ms"), end=again or on)
        if again:
            self.fault(identity + "-again", "power_off", node, again, power.get("again_off_ms"),
                       clear=power.get("on_asked_ms"), end=on)

    def text(self, cut, name):
        path = self.evidence / "cuts" / f"{cut:05d}" / name
        return endurance.read_text(path) if path.exists() else None

    def document(self, cut, name):
        try:
            return json.loads(self.text(cut, name) or "null")
        except ValueError:
            return None

    def starts(self, cut, kind, suffix=""):
        values, _ = endurance.parse_resumes(self.text(cut, f"resumes-{kind}{suffix}.txt") or "")
        return values or None

    def cut(self, line):
        """Everything one line of cuts.jsonl and its directory say."""
        number, homes = line["cut"], line.get("homes") or {}
        for kind, ledger in (("writer", "soak-writer"), ("redis", "soak-redis")):
            reading = (line.get("readings") or {}).get(kind) or {}
            self.see("acknowledged", reading.get("began_ms"), reading.get("read_ms"), ledger=ledger,
                     highest=reading.get("value"), node=homes.get(kind))
        for power in line["power"]:
            self.power(number, power)
        settled = line.get("settled") or {}
        rows = Converter.instances(self.document(number, "settled.json"))
        if rows is not None:
            self.see("instances", settled.get("began_ms"), settled.get("ended_ms"), instances=rows)
        began, ended = line["verified"]["began_ms"], line["verified"]["ended_ms"]
        Converter.writer_file(self.text(number, "seq.txt"),
                              lambda what, **fields: self.see(what, began, ended, node=homes.get("writer"), **fields))
        starts = self.starts(number, "writer")
        if starts:
            self.see("ledger", began, ended, ledger="soak-writer", copy="live", node=homes.get("writer"),
                     resumed_at=starts)
        # Only when the text is what Redis answered: an error ends in something else.
        counter = (self.text(number, "counter.txt") or "").strip()
        steps_back = three_nodes.regressions_in(self.text(number, "regressions.txt") or "?")
        if self.text(number, "regressions.txt") == "":
            steps_back = []
        redis = present(highest=int(counter) if counter.isdigit() else None, resumed_at=self.starts(number, "redis"),
                        steps_back=steps_back)
        if redis:
            self.see("ledger", began, ended, ledger="soak-redis", copy="live", node=homes.get("redis"), **redis)
        rows = Converter.instances(self.document(number, "instances.json"))
        if rows is not None:
            self.see("instances", began, ended, instances=rows)
        observed = line.get("observed") or {}
        desired = observed.get("desired") or {}
        for node, version in (desired.get("seen") or {}).items():
            self.see("desired_app", desired["began_ms"], desired["ended_ms"], node=node, known=version is not False,
                     **torture_changes.entry(desired["app"], version=version or None))
        for reading in observed.get("members") or ():
            self.see("members", reading["began_ms"], reading["ended_ms"], members=[present(
                node=row.get("node_id"), state=row.get("state"), leader=row.get("is_leader"),
                voter=row.get("is_council")) for row in reading["rows"]])
        for reading in observed.get("machines") or ():
            self.see("node_process", reading["began_ms"], reading["ended_ms"], node=reading["node"],
                     boot=reading["boot"], pid=reading["pid"], restarts=reading["restarts"])
            self.see("clock", reading["began_ms"], reading["ended_ms"], node=reading["node"], node_s=reading["node_s"])


def build(evidence):
    """The whole history, its first and last line included."""
    evidence = Path(evidence)
    run = json.loads((evidence / "run.json").read_text())
    lines, unreadable = endurance.read_lines(evidence / "cuts.jsonl")
    history = History(evidence)
    missing = list(MISSING) + (list(MISSING_ONE) if run.get("nodes", 1) == 1 else [])
    untimed = [line.get("cut") for line in lines if "power" not in line or "verified" not in line]
    for line in lines:
        if line.get("cut") not in untimed:
            history.cut(line)
    for entry in merged(evidence):
        if "app" in entry:
            history.change(entry)
        else:
            history.fault(entry["id"], entry["kind"], entry.get("nodes"), entry.get("start"), entry.get("active"),
                          entry.get("ok", True), entry.get("clear"), entry.get("end"))
    if untimed:
        missing.append(f"cuts {untimed}, which an older harness made without noting their times")
    if unreadable:
        missing.append(f"{unreadable} cuts whose line can't be read")
    made = run.get("cuts_started", 0)
    if made > len(lines) + unreadable:
        missing.append(f"cut {made}, in the middle of which the run was stopped: a power cut and its effects")
    # The order the format asks for; lines of one moment stay as they were written.
    history.entries.sort(key=lambda entry: entry["wall_ms"])
    ended = None if run.get("aborted") or run.get("paused_at") else unix_ms(run.get("ended"))
    first = dict(present(run=f"power-cut-{run.get('seed')}-{run.get('started')}", tier=run.get("tier"),
                         seed=run.get("seed"), nodes=run.get("node_names"), version=run.get("release"),
                         started_ms=run.get("cutting_since_ms"),
                         finished_ms=ended),
                 event="run", source="evidence", format=torture_history.FORMAT, harness="power-cut-endurance",
                 live=False, missing=missing)
    return [first, *history.entries, {"event": "end", "source": "evidence", "lines": len(history.entries) + 2}]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("write", "fault"):
        commands.add_parser(name).add_argument("--evidence", required=True)
    fault = commands.choices["fault"]
    fault.add_argument("--id", required=True)
    fault.add_argument("--step", required=True, choices=("start", "active", "clear", "end"))
    fault.add_argument("--kind", choices=torture_history.FAULTS)
    fault.add_argument("--node", action="append")
    fault.add_argument("--failed", action="store_true")
    args = parser.parse_args(argv)
    if args.command == "fault":
        entry = {"id": args.id, args.step: int(time.time() * 1000)}
        entry.update(present(kind=args.kind, nodes=args.node, ok=False if args.failed else None))
        note(args.evidence, **entry)
        return 0
    entries = build(args.evidence)
    path = Path(args.evidence) / "history.jsonl"
    partial = path.with_suffix(".tmp")
    partial.write_text("".join(json.dumps(entry, sort_keys=True) + "\n" for entry in entries))
    os.replace(partial, path)
    found = torture_history.problems(entries)
    for problem in found:
        print(f"power-cut history: {problem}", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
