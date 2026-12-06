#!/usr/bin/env python3
"""Helpers for repro-node-ca-routing.sh, the reproduction of #2713 (stdlib only).

#2713: on the fourth fast soak pass of 6 December 2026, node 1's ingress
answered 503 for backends on another node for minutes, starting about a
minute after a Node CA rotation was finalised. The shell script builds the
cluster and drives the rotation; this file holds the parts it needs in
Python:

  probe      GET / on the ingress host RATE times a second, one JSON line a
             request: ts, status, latency_ms, hostname (podinfo's answer),
             node, error, and the first bytes of any non-2xx body
  record     append one sampler line (a command's exit, duration, and its
             stdout as JSON when it parses, else as text) to a JSONL file
  event      append one harness event (rotate, finalise, ...) to a JSONL file
  summarise  read the probe's JSONL and the events, print the runs of non-2xx
             answers and the verdict, write summary.json; exit 2 when
             reproduced, 0 when not

A run is a stretch of non-2xx answers in which no two consecutive failures
are more than GAP seconds apart. Successes between them don't end it, so a
route that fails one request in two (one of two backends cut off) is one run,
not hundreds.
"""
import argparse
import json
import os
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import sys
import threading
import time
import urllib.error
import urllib.request

BODY_LIMIT = 300


def iso(ts):
    """Epoch seconds as an ISO 8601 UTC time with milliseconds."""
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(ts)) + f".{int(ts * 1000) % 1000:03d}Z"


def ok(status):
    return 200 <= status < 300


def read_jsonl(path):
    """Every JSON object in a JSONL file; a torn last line is skipped."""
    rows = []
    try:
        text = Path(path).read_text(errors="replace")
    except FileNotFoundError:
        return rows
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            rows.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return rows


# --- the summary ------------------------------------------------------------------


def failure_runs(samples, gap):
    """The runs of non-2xx samples, oldest first.

    Each run has start, end, failures, statuses ({code: count}; 0 is a
    transport error), errors ({message: count}), failed_nodes (the nodes that
    gave a non-2xx answer themselves, when the answer said which), ok_between
    (successes between its first and last failure) and ok_nodes ({node:
    count} of those successes).
    """
    runs = []
    current = None
    pending = []
    for sample in sorted(samples, key=lambda row: row["ts"]):
        status = int(sample.get("status") or 0)
        if ok(status):
            if current is not None:
                pending.append(sample)
            continue
        if current is not None and sample["ts"] - current["end"] > gap:
            runs.append(current)
            current = None
        if current is None:
            current = dict(start=sample["ts"], end=sample["ts"], failures=0, statuses={}, errors={},
                           failed_nodes={}, ok_between=0, ok_nodes={})
        else:
            for success in pending:
                current["ok_between"] += 1
                node = success.get("node") or success.get("hostname") or "unknown"
                current["ok_nodes"][node] = current["ok_nodes"].get(node, 0) + 1
        pending = []
        current["end"] = sample["ts"]
        current["failures"] += 1
        code = str(status)
        current["statuses"][code] = current["statuses"].get(code, 0) + 1
        if sample.get("error"):
            current["errors"][sample["error"]] = current["errors"].get(sample["error"], 0) + 1
        node = sample.get("node") or sample.get("hostname")
        if node:
            current["failed_nodes"][node] = current["failed_nodes"].get(node, 0) + 1
    if current is not None:
        runs.append(current)
    return runs


def attribute(run, events):
    """The last rotate or finalise at or before RUN's start, as (event, seconds
    after it), or (None, None) for a run before the first rotation."""
    before = [event for event in events
              if event.get("kind") in ("rotate", "finalise") and event["ts"] <= run["start"]]
    if not before:
        return None, None
    last = max(before, key=lambda event: event["ts"])
    return last, run["start"] - last["ts"]


def verdict(runs, events, min_failures):
    """REPRODUCED when a run of at least MIN_FAILURES non-2xx answers starts
    once a rotation has begun; else NOT REPRODUCED."""
    for run in runs:
        event, _ = attribute(run, events)
        if event is not None and run["failures"] >= min_failures:
            return "REPRODUCED"
    return "NOT REPRODUCED"


def counts(mapping):
    return ", ".join(f"{key} x{value}" for key, value in sorted(mapping.items(), key=lambda item: -item[1])) or "-"


def describe_run(index, run, events):
    event, after = attribute(run, events)
    if event is None:
        when = "before the first rotation (baseline)"
    else:
        when = f"{after:.0f} s after the {event['kind']} of round {event.get('round', '?')}"
    lines = [
        f"  {index}. {iso(run['start'])} to {iso(run['end'])} ({run['end'] - run['start']:.1f} s), {when}",
        f"     {run['failures']} non-2xx: {counts(run['statuses'])}",
    ]
    if run["errors"]:
        lines.append(f"     errors: {counts(run['errors'])}")
    lines.append(f"     non-2xx answered by: {counts(run['failed_nodes'])}")
    lines.append(f"     {run['ok_between']} 2xx in between, answered by: {counts(run['ok_nodes'])}")
    return lines


def summarise(samples, events, gap, min_failures):
    """The summary as (text lines, a JSON-ready dict)."""
    runs = failure_runs(samples, gap)
    result = verdict(runs, events, min_failures)
    total = len(samples)
    good = sum(1 for sample in samples if ok(int(sample.get("status") or 0)))
    by_node = {}
    for sample in samples:
        if ok(int(sample.get("status") or 0)):
            node = sample.get("node") or sample.get("hostname") or "unknown"
            by_node[node] = by_node.get(node, 0) + 1
    lines = [f"probe: {total} requests, {good} 2xx, {total - good} other"]
    if samples:
        first = min(sample["ts"] for sample in samples)
        last = max(sample["ts"] for sample in samples)
        lines.append(f"probed {iso(first)} to {iso(last)}; 2xx answered by: {counts(by_node)}")
    for event in sorted(events, key=lambda row: row["ts"]):
        if event.get("kind") in ("rotate", "finalise"):
            lines.append(f"{event['kind']} (round {event.get('round', '?')}) at {iso(event['ts'])}")
    if runs:
        lines.append(f"runs of non-2xx (failures under {gap:g} s apart are one run):")
        for index, run in enumerate(runs, 1):
            lines.extend(describe_run(index, run, events))
    else:
        lines.append("no non-2xx answers")
    if any(attribute(run, events)[0] is None for run in runs):
        lines.append("note: the baseline already had non-2xx answers, so the route was not clean before any rotation")
    lines.append(f"verdict: {result} (a run of at least {min_failures} non-2xx after a rotation began counts)")
    data = dict(verdict=result, requests=total, ok=good, ok_by_node=by_node, gap_seconds=gap,
                min_failures=min_failures,
                runs=[dict(run, start_iso=iso(run["start"]), end_iso=iso(run["end"]),
                           after_kind=(attribute(run, events)[0] or {}).get("kind"),
                           after_round=(attribute(run, events)[0] or {}).get("round"),
                           after_seconds=attribute(run, events)[1]) for run in runs])
    return lines, data


# --- the probe --------------------------------------------------------------------


class NodeNames:
    """Which node an answer came from, from podinfo's hostname: the VM's name,
    Lima's `lima-NAME` hostname, or an instance id from the sampler's
    instances file (a JSON list of {"id", "node"})."""

    def __init__(self, names, instances_path):
        self.names = set(names)
        self.instances_path = instances_path
        self.instances = {}
        self.loaded = 0.0

    def node(self, hostname):
        if not hostname:
            return None
        if hostname in self.names:
            return hostname
        if hostname.startswith("lima-") and hostname[5:] in self.names:
            return hostname[5:]
        self.refresh()
        return self.instances.get(hostname)

    def refresh(self):
        if not self.instances_path or time.time() - self.loaded < 5:
            return
        self.loaded = time.time()
        try:
            rows = json.loads(Path(self.instances_path).read_text())
            self.instances = {row["id"]: row.get("node") for row in rows if isinstance(row, dict) and "id" in row}
        except (OSError, ValueError, TypeError, KeyError):
            pass


def one_request(url, host, timeout, names):
    started = time.time()
    row = dict(ts=started, status=0, latency_ms=None, hostname=None, node=None, error=None)
    request = urllib.request.Request(url, headers={"Host": host, "Accept": "application/json"})
    body = b""
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            row["status"] = response.status
            body = response.read(65536)
    except urllib.error.HTTPError as error:
        row["status"] = error.code
        try:
            body = error.read(BODY_LIMIT)
        except OSError:
            body = b""
    except Exception as error:  # noqa: BLE001 - every transport failure is a sample
        row["error"] = f"{type(error).__name__}: {error}"[:200]
    row["latency_ms"] = round((time.time() - started) * 1000, 1)
    if ok(row["status"]):
        try:
            row["hostname"] = json.loads(body).get("hostname")
        except (ValueError, AttributeError):
            row["error"] = "2xx without podinfo's JSON"
        row["node"] = names.node(row["hostname"])
    elif body:
        row["body"] = body[:BODY_LIMIT].decode("utf-8", "replace")
    row["iso"] = iso(started)
    return row


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def run_probe(arguments):
    names = NodeNames(arguments.node or [], arguments.instances)
    url = f"http://127.0.0.1:{arguments.port}/"
    lock = threading.Lock()
    output = open(arguments.out, "a", buffering=1)

    def fire():
        row = one_request(url, arguments.host, arguments.timeout, names)
        with lock:
            output.write(json.dumps(row, sort_keys=True) + "\n")

    interval = 1.0 / arguments.rate
    started = time.time()
    tick = 0
    with ThreadPoolExecutor(max_workers=max(4, int(arguments.rate * arguments.timeout) + 2)) as pool:
        while True:
            now = time.time()
            if arguments.stop_file and Path(arguments.stop_file).exists():
                break
            if arguments.parent and not alive(arguments.parent):
                break
            if now - started > arguments.max_seconds:
                break
            pool.submit(fire)
            tick += 1
            time.sleep(max(0.0, started + tick * interval - time.time()))
    output.close()
    return 0


# --- the shell's small writers ----------------------------------------------------


def append(path, row):
    with open(path, "a") as file:
        file.write(json.dumps(row, sort_keys=True) + "\n")


def run_record(arguments):
    try:
        text = Path(arguments.stdout).read_text(errors="replace")
    except FileNotFoundError:
        text = ""
    try:
        stderr = Path(arguments.stderr).read_text(errors="replace")[-2000:] if arguments.stderr else ""
    except FileNotFoundError:
        stderr = ""
    row = dict(ts=arguments.ts, iso=iso(arguments.ts), node=arguments.node, what=arguments.what,
               exit=arguments.exit, seconds=arguments.seconds)
    try:
        row["data"] = json.loads(text)
    except ValueError:
        row["text"] = text[-4000:]
    if stderr.strip():
        row["stderr"] = stderr
    append(arguments.out, row)
    if arguments.instances_out and arguments.exit == 0 and isinstance(row.get("data"), list):
        Path(arguments.instances_out + ".new").write_text(json.dumps(row["data"]))
        os.replace(arguments.instances_out + ".new", arguments.instances_out)
    return 0


def run_event(arguments):
    now = time.time()
    row = dict(ts=now, iso=iso(now), kind=arguments.kind)
    if arguments.round is not None:
        row["round"] = arguments.round
    if arguments.detail:
        row["detail"] = arguments.detail[-2000:]
    append(arguments.out, row)
    return 0


def run_summarise(arguments):
    samples = [row for row in read_jsonl(arguments.probe) if isinstance(row.get("ts"), (int, float))]
    events = [row for row in read_jsonl(arguments.events) if isinstance(row.get("ts"), (int, float))]
    lines, data = summarise(samples, events, arguments.gap, arguments.min_failures)
    print("\n".join(lines))
    if arguments.json:
        Path(arguments.json).write_text(json.dumps(data, indent=1, sort_keys=True) + "\n")
    return 2 if data["verdict"] == "REPRODUCED" else 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)

    probe = commands.add_parser("probe")
    probe.add_argument("--out", required=True)
    probe.add_argument("--port", type=int, required=True)
    probe.add_argument("--host", required=True)
    probe.add_argument("--rate", type=float, default=5.0)
    probe.add_argument("--timeout", type=float, default=3.0)
    probe.add_argument("--node", action="append", help="a node (VM) name; repeat for each")
    probe.add_argument("--instances", help="the sampler's latest instance list (JSON)")
    probe.add_argument("--stop-file")
    probe.add_argument("--parent", type=int)
    probe.add_argument("--max-seconds", type=float, default=21600)

    record = commands.add_parser("record")
    record.add_argument("--out", required=True)
    record.add_argument("--ts", type=float, required=True)
    record.add_argument("--node")
    record.add_argument("--what", required=True)
    record.add_argument("--exit", type=int, required=True)
    record.add_argument("--seconds", type=float, required=True)
    record.add_argument("--stdout", required=True)
    record.add_argument("--stderr")
    record.add_argument("--instances-out", help="also keep a successful JSON list here, for the probe")

    event = commands.add_parser("event")
    event.add_argument("--out", required=True)
    event.add_argument("--kind", required=True)
    event.add_argument("--round", type=int)
    event.add_argument("--detail")

    summary = commands.add_parser("summarise")
    summary.add_argument("--probe", required=True)
    summary.add_argument("--events", required=True)
    summary.add_argument("--gap", type=float, default=5.0)
    summary.add_argument("--min-failures", type=int, default=25)
    summary.add_argument("--json")

    arguments = parser.parse_args(argv)
    return dict(probe=run_probe, record=run_record, event=run_event, summarise=run_summarise)[arguments.command](arguments)


if __name__ == "__main__":
    sys.exit(main())
