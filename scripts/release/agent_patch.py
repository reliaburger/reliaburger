#!/usr/bin/env python3
"""Helpers for the proving-a-fix lane, qualify-agent-patch.sh, stdlib only.

    agent_patch.py diff SOURCE PATH MARKER
        a unified diff that adds `diag!("bun: MARKER")` to SOURCE (the
        workspace's src/bin/bun.rs, named PATH in the diff) just after Bun
        starts its diagnostics writer, so every Bun the patched build starts
        logs MARKER once
    agent_patch.py check STEP ANSWER [MARKER]
        judge a `relish agent patch STEP -o json` answer; exits 1 naming each
        problem
    agent_patch.py get ANSWER FIELD
        print data.FIELD of an answer
"""
import json
import re
import sys

ANCHOR = "reliaburger::diag::start()"


def make_diff(source, path, marker):
    """Add one line after the `if` block that starts Bun's diagnostics."""
    if not re.fullmatch(r"[A-Za-z0-9-]+", marker):
        raise ValueError("the marker must be letters, digits and dashes")
    lines = source.splitlines()
    starts = [index for index, line in enumerate(lines) if ANCHOR in line]
    if len(starts) != 1:
        raise ValueError(f"src/bin/bun.rs must call {ANCHOR} exactly once, found {len(starts)}")
    start = starts[0]
    indent = lines[start][:len(lines[start]) - len(lines[start].lstrip())]
    close = next((index for index in range(start + 1, len(lines)) if lines[index] == indent + "}"), None)
    if close is None:
        raise ValueError(f"no closing brace for the if around {ANCHOR}")
    added = f'{indent}reliaburger::diag!("bun: {marker}");'
    before = lines[max(0, close - 2):close + 1]
    after = lines[close + 1:close + 4]
    first = close - len(before) + 2  # 1-based line number of the hunk's first line
    hunk = [f"@@ -{first},{len(before) + len(after)} +{first},{len(before) + len(after) + 1} @@"]
    hunk += [" " + line for line in before] + ["+" + added] + [" " + line for line in after]
    return f"--- a/{path}\n+++ b/{path}\n" + "\n".join(hunk) + "\n"


def envelope(text):
    try:
        answer = json.loads(text)
    except ValueError:
        return None
    return answer if isinstance(answer, dict) and "ok" in answer and "data" in answer else None


def problems(step, text, marker=None):
    answer = envelope(text)
    if answer is None:
        return ["not a relish.agent envelope"]
    if not answer["ok"]:
        error = answer.get("error") or {}
        return [f"ok is false: {error.get('code')}: {error.get('message', '')}".strip()]
    data = answer.get("data") or {}
    found = []
    if step == "init" and not (data.get("dir") and data.get("branch")):
        found.append("no workspace dir or branch")
    elif step == "apply":
        if data.get("checked_only") or not data.get("files"):
            found.append("nothing was written")
    elif step == "test":
        if not data.get("ok"):
            found.append(f"data.ok is false: {data.get('passed', 0)} passed, {data.get('failed', 0)} failed")
        elif not data.get("passed"):
            found.append("no test ran: the filter matched nothing")
    elif step == "build":
        if not data.get("ok"):
            found.append(f"data.ok is false: {data.get('total_errors', 0)} errors")
        elif not any(binary.get("name") == "bun" for binary in data.get("binaries", [])):
            found.append("no bun among the binaries")
    elif step == "try":
        if not data.get("ready"):
            found.append(f"the throwaway cluster isn't ready: {(data.get('log_tail') or '').strip()}")
    elif step == "diff":
        if marker and marker not in data.get("diff", ""):
            found.append(f"the diff doesn't carry {marker}")
    elif step == "destroy":
        clusters = data.get("clusters") or []
        if not clusters:
            found.append("no cluster to destroy")
        for cluster in clusters:
            if not cluster.get("removed"):
                found.append(f"{cluster.get('cluster')} not removed: {cluster.get('reason')}")
    return found


def get(text, field):
    value = (envelope(text) or {}).get("data") or {}
    for part in field.split("."):
        value = value.get(part) if isinstance(value, dict) else None
    return value


def main(arguments):
    if not arguments:
        print(__doc__, file=sys.stderr)
        return 2
    command, rest = arguments[0], arguments[1:]
    if command == "diff":
        with open(rest[0]) as file:
            sys.stdout.write(make_diff(file.read(), rest[1], rest[2]))
        return 0
    if command == "check":
        with open(rest[1]) as file:
            found = problems(rest[0], file.read(), rest[2] if len(rest) > 2 else None)
        for problem in found:
            print(problem)
        return 1 if found else 0
    if command == "get":
        with open(rest[0]) as file:
            value = get(file.read(), rest[1])
        print("" if value is None else value)
        return 0
    print(f"agent_patch.py: unknown command {command}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
