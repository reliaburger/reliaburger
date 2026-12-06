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

`verify RECORD NAME FILE` checks FILE against the asset RECORD (a
candidate.json) names NAME. `identity RECORD` prints its version and commit.
`summary REPORT` prints its counts, and `verdict REPORT` judges a `relish test --profile process-grill -o json`
report: see `verdict`.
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


def verdict(report):
    """(ok, lines) for a `relish test -o json` report of the process-grill profile.

    It passes when nothing failed or is unknown, every cleanup is confirmed,
    something passed, and every required case passed, or was skipped only
    for a capability one host can't have. The lines name those cases, so the
    record says what didn't run instead of counting it as passed.
    """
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
            if outcome["capability"] in ONE_HOST_GAPS:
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
            case ["verify", record, name, file]:
                verify_asset(record, name, file)
                print(f"{name}: matches the candidate")
            case ["identity", record]:
                print(*identity(record))
            case ["summary", report]:
                print(summary(json.loads(Path(report).read_text())))
            case ["verdict", report]:
                ok, lines = verdict(json.loads(Path(report).read_text()))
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
