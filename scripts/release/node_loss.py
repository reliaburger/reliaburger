#!/usr/bin/env python3
"""What the soak's 0.4.2 lanes share: the write ledger, the standby's
evidence, failover records and the resilience assessment, read and judged
without a cluster (the 0.4.2 plan's group 8, "What 0.4.2 adds to the gate").

Four soak features use it: `standby` (#2114, the copy and its alert),
`failover` (#2114, a dead home serves again from the standby, with no second
writer), `rehearsal` (#632) and `resilience` (#631). Their hooks are
sustained/features/NAME.sh, their checks soak_features/NAME.py, and their
shared shell helpers sustained/node-loss.sh, which calls this file as a
script (`python3 node_loss.py COMMAND ...`) to turn what the cluster said
into the lines the checks read.

The ledger is the soak-standby app's file, /data/ledger: one line a second,

    SEQ BOOT RUN EPOCH

SEQ counting up from 1 with no gap, BOOT the kernel's boot id of the node
that wrote it (containers share it with their host, so it names the node),
RUN a nonce the writer draws each time it starts, and EPOCH the node's clock
in seconds (ten digits: a line cut short in its last field isn't whole). Each start drops a torn last line and carries on from the last
whole one, so a ledger has one RUN at a time: a RUN that writes again after
another started, or two RUNs whose times overlap, is two writers on one
volume. A failover's loss is read from it too: the last line the old home
wrote that the new home holds.

`LEDGER_SUMMARY` is the awk program that sums a ledger up where it lives
(inside the container, or on a node's disk for a copy kept aside), so a
check moves a few lines instead of the whole file.
"""
import json
import sys

# Guest clocks follow the Mac's within a second or two (Lima syncs them);
# this much skew is never a finding.
CLOCK_SKEW = 5
# The writer appends a line a second, so the last line before any moment is
# at most this old.
LINE_EVERY = 2
# The instance states that serve: `ready` for an app with a health check,
# `running` for one without.
SERVING = ("ready", "running")

LEDGER_SUMMARY = r"""
NF != 4 || length($4) != 10 { torn++; next }
{
    if (prev != "" && $1 != prev + 1) {
        if ($1 <= prev) dups++; else gaps++
        if (first_bad == "") first_bad = NR ":" prev "->" $1
    }
    if ($3 != run) {
        if (run != "") print "RUN", run, boot, first, prev, first_t, last_t, count
        run = $3; boot = $2; first = $1; first_t = $4; count = 0
    }
    prev = $1; last_t = $4; count++
}
END {
    if (run != "") print "RUN", run, boot, first, prev, first_t, last_t, count
    print "LINES", NR + 0, "TORN", torn + 0, "GAPS", gaps + 0, "DUPS", dups + 0
    if (first_bad != "") print "BAD", first_bad
}
"""


def losses_owed(metadata):
    """The node losses a run owes (node_loss_cycle in sustained/node-loss.sh):
    one on every odd cycle of the full schedule, and on cycles 1, 5, ... of
    the compressed one, whose ten-minute cycles a failover slot of up to half
    an hour would otherwise push back every other cycle (maintainer, 27
    December 2026)."""
    if metadata.get("tier") == "final":
        return 4
    if metadata.get("schedule") == "compressed":
        return 1
    return max(max(int(metadata.get("duration_target") or 0) // 3600, 1) // 2, 1)


def parse_summary(text):
    """LEDGER_SUMMARY's output as {"runs": [...], "lines", "torn", "gaps",
    "dups", "bad"}, or None when it holds no LINES line (nothing answered)."""
    runs, totals = [], None
    bad = None
    for line in (text or "").splitlines():
        parts = line.split()
        if len(parts) == 8 and parts[0] == "RUN" and all(part.lstrip("-").isdigit() for part in parts[3:]):
            runs.append(dict(run=parts[1], boot=parts[2], first=int(parts[3]), last=int(parts[4]),
                             first_t=int(parts[5]), last_t=int(parts[6]), count=int(parts[7])))
        elif len(parts) == 8 and parts[0] == "LINES" and all(parts[index].isdigit() for index in (1, 3, 5, 7)):
            totals = dict(lines=int(parts[1]), torn=int(parts[3]), gaps=int(parts[5]), dups=int(parts[7]))
        elif len(parts) == 2 and parts[0] == "BAD":
            bad = parts[1]
    if totals is None:
        return None
    return dict(runs=runs, bad=bad, **totals)


def complete_to(summary, kept, kept_t):
    """The latest second at which a copy ending at line `kept`, written at
    `kept_t`, still held every line of `summary`, the whole ledger. An app
    that's down writes nothing, so a copy that ends where one run does is
    complete until the next run's first line, however long that took."""
    runs = summary["runs"] if summary else []
    for run, later in zip(runs, runs[1:]):
        if run["last"] == kept and run["last_t"] == kept_t:
            return max(kept_t, later["first_t"] - 1)
    return kept_t


def ledger_problems(summary):
    """What's wrong with one ledger, as sentences: lost or repeated lines,
    more than a torn last line, and two writers (a RUN that comes back after
    another started, or RUNs whose times overlap)."""
    problems = []
    if summary["gaps"] or summary["dups"]:
        problems.append(f"the ledger skips or repeats lines ({summary['gaps']} gaps, {summary['dups']} repeats, "
                        f"first at {summary['bad'] or '?'})")
    if summary["torn"] > 1:
        problems.append(f"{summary['torn']} torn lines: only the last line may be half-written")
    seen = []
    for earlier, later in zip(summary["runs"], summary["runs"][1:]):
        if later["first_t"] < earlier["last_t"] - CLOCK_SKEW:
            problems.append(f"two writers: run {later['run']} (boot {later['boot'][:8]}) started at "
                            f"{later['first_t']}, before run {earlier['run']} wrote its last line at "
                            f"{earlier['last_t']}")
    for entry in summary["runs"]:
        if entry["run"] in seen and seen[-1] != entry["run"]:
            problems.append(f"two writers: run {entry['run']} wrote again at {entry['first_t']} after another run")
        seen.append(entry["run"])
    return problems


def standby_evidence(diagnostics, app="soak-standby", namespace="default"):
    """The app's `standby` from `GET /v1/diagnostics/apps` (a list of
    DesiredAppEvidence, or {"apps": [...]}), or None."""
    rows = diagnostics.get("apps", []) if isinstance(diagnostics, dict) else diagnostics
    for row in rows if isinstance(rows, list) else ():
        if not isinstance(row, dict):
            continue
        name = row.get("app") or row.get("name")
        if isinstance(name, dict):
            name, row_namespace = name.get("name"), name.get("namespace")
        else:
            row_namespace = row.get("namespace", "default")
        if name == app and (row_namespace or "default") == namespace:
            standby = row.get("standby")
            return standby if isinstance(standby, dict) else None
    return None


def alert_state(alerts, rule="standby_stale", app="default/soak-standby"):
    """The rule's state for the app in `GET /v1/alerts`, `firing`, `pending`
    or `inactive`; `inactive` when the rule isn't listed for it."""
    rows = alerts.get("alerts", []) if isinstance(alerts, dict) else []
    states = [row.get("state") for row in rows if isinstance(row, dict) and row.get("rule_name") == rule
              and (row.get("labels") or {}).get("app", app) == app]
    for state in ("firing", "pending"):
        if state in states:
            return state
    return "inactive"


def failover_moves(moves):
    """The failover records in `relish move status -o json` ({"moves": [...]}
    or a list), oldest first."""
    rows = moves.get("moves", []) if isinstance(moves, dict) else moves
    found = [row for row in rows if isinstance(row, dict) and row.get("mode") == "failover"
             and isinstance(row.get("failover"), dict)]
    return sorted(found, key=lambda row: row.get("requested_at_unix_ms") or 0)


def ready_counts(instances, exclude=()):
    """Serving instances (SERVING states) by NAMESPACE/APP in `relish apps --instances -o json`,
    leaving out those on the nodes in EXCLUDE (a powered-off node's last
    report still says ready)."""
    counts = {}
    for row in instances if isinstance(instances, list) else ():
        if not isinstance(row, dict) or row.get("node") in exclude:
            continue
        key = f"{row.get('namespace') or 'default'}/{row.get('app_name')}"
        counts.setdefault(key, 0)
        if row.get("state") in SERVING:
            counts[key] += 1
    return counts


def instance_of(instances, app, namespace="default", exclude=()):
    """`NODE ID PID` of the app's first serving instance not on a node in
    EXCLUDE (a powered-off node's last report still lists its own), or None."""
    for row in instances if isinstance(instances, list) else ():
        if (isinstance(row, dict) and row.get("app_name") == app and row.get("node") not in exclude and (row.get("namespace") or "default") == namespace
                and row.get("state") in SERVING):
            return f"{row.get('node')} {row.get('id')} {row.get('pid')}"
    return None


def main(arguments):
    """The shell helpers' side: `summary-awk` prints the awk program;
    `standby FILE` the app's standby evidence as one JSON line; `alert FILE`
    the stale alert's state; `ready [--exclude NODE]...` (instances on stdin)
    serving counts as JSON; `instance APP [NODE]...` (instances on stdin) the app's
    `NODE ID PID`, on none of the NODEs; `failovers FILE` the failover records as JSON
    lines."""
    command = arguments[0] if arguments else ""
    if command == "summary-awk":
        print(LEDGER_SUMMARY)
        return 0
    if command == "instance" and len(arguments) >= 2:
        try:
            instances = json.load(sys.stdin)
        except ValueError:
            instances = []
        found = instance_of(instances, arguments[1], exclude=arguments[2:])
        if found is None:
            return 1
        print(found)
        return 0
    if command == "ready":
        exclude = [arguments[index + 1] for index, word in enumerate(arguments) if word == "--exclude"]
        try:
            instances = json.load(sys.stdin)
        except ValueError:
            instances = []
        print(json.dumps(ready_counts(instances, exclude), sort_keys=True))
        return 0
    if command in ("standby", "alert", "failovers") and len(arguments) == 2:
        try:
            with open(arguments[1]) as handle:
                document = json.load(handle)
        except (OSError, ValueError):
            document = None
        if command == "standby":
            print(json.dumps(standby_evidence(document or [])))
        elif command == "alert":
            print(alert_state(document) if document is not None else "unknown")
        else:
            for row in failover_moves(document or []):
                print(json.dumps(row, sort_keys=True))
        return 0
    print("usage: node_loss.py summary-awk | ready [--exclude NODE]... | instance APP [NODE]... | standby FILE | alert FILE | failovers FILE",
          file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
