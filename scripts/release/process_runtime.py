#!/usr/bin/env python3
"""Helpers for the process-runtime lane (#2646), qualify-process-runtime.sh.

`config FILE ROOT BINARY...` rewrites the node config `relish init` wrote, in
place, so one node can run `bun --cluster --runtime process` and pass
`relish test --profile process-grill`:

- storage under ROOT/state, not /var/lib/reliaburger;
- `[process_workloads]` allows the BINARY list, plus `/usr/local/bin/bun`
  (the workload cases run `bun testapp`) and `/bin/sh` (the job cases), with
  mount isolation off, since host workloads can't run under it yet (#714);
- `[images] redundancy = 1`, as one node holds one copy of each image;
- `[testing]` lets `relish test` lease isolated workloads, and nothing more.

`cluster FILE OUT NAME ADDRESS ROOT [SEED]` writes OUT, one node of the
three-node lane, from FILE, the config `config` rewrote for node 1: see
`cluster_config`.

`verify RECORD NAME FILE` checks FILE against the asset RECORD (a
candidate.json) names NAME. `identity RECORD` prints its version and commit.
`summary REPORT` prints its counts, and `verdict REPORT [--nodes 1|3]` judges a
`relish test --profile process-grill -o json` report: see `verdict`.
"""
import hashlib
import json
from pathlib import Path
import re
import sys
import tomllib

STORAGE_KEYS = ("data", "images", "logs", "metrics", "volumes")
LANE_BINARIES = ("/usr/local/bin/bun", "/bin/sh")


def toml_list(values):
    return "[" + ", ".join(json.dumps(value) for value in values) + "]"


def section(text, header):
    """The (start, end) of a table's own lines: from its header to the next one."""
    match = re.search(rf"(?m)^\[{re.escape(header)}\]\n", text)
    if match is None:
        raise ValueError(f"the config has no [{header}] table")
    following = re.compile(r"(?m)^\[").search(text, match.end())
    return match.start(), following.start() if following else len(text)


def replace_section(text, header, body):
    start, end = section(text, header)
    return text[:start] + f"[{header}]\n{body}\n" + text[end:]


def set_key(text, header, key, value):
    start, end = section(text, header)
    table = text[start:end]
    line = re.compile(rf"(?m)^{re.escape(key)} = .*$")
    if line.search(table) is None:
        raise ValueError(f"[{header}] has no {key}")
    return text[:start] + line.sub(f"{key} = {value}", table, count=1) + text[end:]


def node_config(text, root, binaries):
    """`relish init`'s node config, rewritten for the lane; raises ValueError."""
    for key in STORAGE_KEYS:
        text = set_key(text, "storage", key, json.dumps(str(Path(root) / "state" / key)))
    allowed = list(dict.fromkeys([*binaries, *LANE_BINARIES]))
    text = replace_section(text, "process_workloads",
                           f"allowed_binaries = {toml_list(allowed)}\nmount_isolation = false")
    text = set_key(text, "images", "redundancy", "1")
    text = replace_section(text, "testing", 'safety_class = "development"\nallowed_operations = '
                           + toml_list(["read_diagnostics", "provision_isolated_workloads"]))
    tomllib.loads(text)
    return text


def cluster_config(text, name, address, root, seed=None, label=False):
    """Node config for one member of the three-node lane, from node 1's.

    Every node advertises its namespace's ADDRESS. Node 1 (no SEED) keeps
    its bootstrap state and, with LABEL, carries the label
    `schedule_respects_required_placement_label` targets. A joining node
    gets its own name, storage and identity under ROOT, joins through SEED
    (node 1's gossip address) and has no bootstrap state: it enrols with a
    join token instead. All three share the master key.
    """
    text = re.sub(r'(?m)^name = ".*"$', f"name = {json.dumps(name)}", text, count=1)
    text = replace_section(text, "node.labels", 'lane = "labelled"' if label else "")
    text = text.rstrip("\n") + f"\n\n[network]\nadvertise_address = {json.dumps(address)}\n"
    if seed is not None:
        text = set_key(text, "cluster", "join", toml_list([seed]))
        for key in STORAGE_KEYS:
            text = set_key(text, "storage", key, json.dumps(str(Path(root) / "state" / key)))
        text = set_key(text, "security", "identity_dir", json.dumps(str(Path(root) / "identity")))
        start, end = section(text, "security")
        table = re.sub(r"(?m)^bootstrap_path = .*\n", "", text[start:end])
        text = text[:start] + table + text[end:]
    tomllib.loads(text)
    return text


def identity(record):
    candidate = json.loads(Path(record).read_text())
    return candidate["version"], candidate["commit"]


def verify_asset(record, name, path):
    """Raise ValueError unless PATH is the asset the candidate record names NAME."""
    assets = json.loads(Path(record).read_text()).get("assets", {})
    if name not in assets:
        raise ValueError(f"{record} names no {name}")
    data = Path(path).read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    if digest != assets[name]["sha256"]:
        raise ValueError(f"{name}: SHA-256 {digest}, but the candidate records {assets[name]['sha256']}")
    if len(data) != assets[name]["size"]:
        raise ValueError(f"{name}: {len(data)} bytes, but the candidate records {assets[name]['size']}")


# The one capability a required case may lack: one host can't hold the
# cluster the multi-node cases need.
ONE_HOST_GAPS = ("multi_node",)


def verdict(report, one_host=True):
    """(ok, lines) for a `relish test -o json` report of the process-grill profile.

    It passes when nothing failed or is unknown, every cleanup is confirmed,
    something passed, and every required case passed. On one host a required
    case may also be skipped for a capability one host can't have; the lines
    name those cases, so the record says what didn't run instead of counting
    it as passed. Three nodes (ONE_HOST=False) may skip nothing required.
    """
    gaps = ONE_HOST_GAPS if one_host else ()
    lines = []
    ok = True
    if report.get("profile") != "process-grill":
        return False, [f"profile {report.get('profile')}, not process-grill"]
    passed = 0
    for result in report["results"]:
        name, outcome = result["name"], result["outcome"]
        status = outcome["status"]
        if status == "pass":
            passed += 1
        elif status in ("fail", "unknown"):
            ok = False
            lines.append(f"{status}: {name}: {outcome.get('reason', '')}")
        elif status == "skipped" and result["required"]:
            if outcome["capability"] in gaps:
                lines.append(f"not run on one host: {name}")
            else:
                ok = False
                lines.append(f"required but skipped: {name} ({outcome['capability']})")
        cleanup = result["cleanup"]["status"]
        if cleanup not in ("confirmed", "not_required"):
            ok = False
            lines.append(f"cleanup {cleanup}: {name}")
    if passed == 0:
        ok = False
        lines.append("no case passed")
    return ok, lines


def summary(report):
    """One line of counts, as `relish test` prints them."""
    return (f"{report['total']} cases: {report['passed']} passed, {report['failed']} failed, "
            f"{report['skipped']} skipped, {report['unknown']} unknown")


def main(arguments):
    try:
        match arguments:
            case ["config", file, root, *binaries]:
                path = Path(file)
                path.write_text(node_config(path.read_text(), root, binaries))
            case ["cluster", file, out, name, address, root, *seed]:
                Path(out).write_text(cluster_config(
                    Path(file).read_text(), name, address, root,
                    seed=seed[0] if seed else None, label=not seed))
            case ["verify", record, name, file]:
                verify_asset(record, name, file)
                print(f"{name}: matches the candidate")
            case ["identity", record]:
                print(*identity(record))
            case ["summary", report]:
                print(summary(json.loads(Path(report).read_text())))
            case ["verdict", report, *nodes] if nodes in ([], ["--nodes", "1"], ["--nodes", "3"]):
                ok, lines = verdict(json.loads(Path(report).read_text()),
                                    one_host=nodes != ["--nodes", "3"])
                print(*lines, sep="\n")
                return 0 if ok else 1
            case _:
                print(__doc__, file=sys.stderr)
                return 2
    except (ValueError, KeyError, OSError, tomllib.TOMLDecodeError) as error:
        print(f"process-runtime: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
