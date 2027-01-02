#!/usr/bin/env python3
"""The failover profile's readings in the torture history's format (#3416).

failover_history.sh calls it. It copies what qualify-failover-recovery.sh read
into the words of docs/design/torture-history.md, and judges nothing.

  scenario LOG --began-ms MS --file LINE     one line of scenarios.jsonl
  standby LOG --began-ms MS --file JSON --node HOME
  clock LOG --began-ms MS --node NODE --clock SECONDS
"""
import argparse
import json
from pathlib import Path
import sys

import failover_recovery
import node_loss
import torture_history as history
from torture_history_convert import failover, ledger_fields, present

APP = f"default/{failover_recovery.APP}"


def observe(log, what, began_ms, ended_ms=None, **fields):
    """An observation. With ENDED_MS its two times are whole seconds."""
    entry = history.stamp(dict(fields, event="observe", what=what, began_wall_ms=began_ms))
    if ended_ms is not None:
        entry.update(wall_ms=ended_ms, resolution_ms=1000)
        del entry["mono"]
    history.write(log, entry)


def scenario(log, record, settled_ms):
    """The ledger before the fault and every copy of it afterwards, the
    failover's own record and the machines' boots."""
    home, standby = record.get("home") or None, record.get("standby") or None
    began = record["t"] * 1000
    # Read before the fault: cut_at is from just after it.
    fault = record.get("fault") or {}
    times = [at for at in (record.get("cut_at"), fault.get("at")) if isinstance(at, int)]
    until = min(times) * 1000 if times else settled_ms

    def ledger(text, node, copy, first, last=None, path=None):
        summary = node_loss.parse_summary(text)
        if summary is not None:
            observe(log, "ledger", first, last, node=node, copy=copy, path=path, **ledger_fields(summary, APP))

    if until >= began:
        ledger(record.get("ledger_before"), home, "live", began, until)
    serving = record.get("serving_end") or []
    ledger(record.get("ledger"), serving[0] if serving else None, "live", settled_ms)
    for node, copies in ((home, record.get("copies")), (standby, record.get("standby_copies"))):
        for path, text in (copies or {}).items():
            # The serving copy is above. A copy in use that doesn't serve is a
            # standby's, and only the product knows what it's for.
            if ".move-tombstone-" in path:
                ledger(text, node, "kept_aside", settled_ms, path=path)
            elif not (serving and node == serving[0]):
                ledger(text, node, "not_serving", settled_ms, path=path)
    if isinstance(record.get("move"), dict):
        observe(log, "failover", settled_ms, **failover(record["move"]))
    for name, boot in (record.get("boots") or {}).items():
        if boot and name.endswith("+"):
            observe(log, "node_process", until, node=name[:-1], boot=boot)
        elif boot and until >= began:
            observe(log, "node_process", began, until, node=name, boot=boot)


def standby(log, evidence, began_ms, node):
    if isinstance(evidence, dict):
        observe(log, "standby", began_ms, node=node, app=APP, **present(
            state=evidence.get("state"), standby_node=evidence.get("node"),
            copy_age_s=evidence.get("copy_age_secs"), max_loss_s=evidence.get("max_loss_secs")))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=("scenario", "standby", "clock"))
    parser.add_argument("log")
    parser.add_argument("--began-ms", type=int, required=True)
    parser.add_argument("--file")
    parser.add_argument("--node")
    parser.add_argument("--clock", type=float)
    args = parser.parse_args(argv)
    # Two names mean that two machines were writing: the ledgers show that.
    node = args.node if args.node and " " not in args.node else None
    if args.command == "clock":
        observe(args.log, "clock", args.began_ms, node=node, node_s=args.clock)
        return 0
    document = json.loads(Path(args.file).read_text())
    if args.command == "scenario":
        scenario(args.log, document, args.began_ms)
    else:
        standby(args.log, document, args.began_ms, node)
    return 0


if __name__ == "__main__":
    sys.exit(main())
