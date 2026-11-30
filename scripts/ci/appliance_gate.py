#!/usr/bin/env python3
"""Hold a train's gate PR into main until the appliance's QEMU tests pass (#2484).

appliance.yml boots, netboot-installs, claims and OS-updates QEMU appliances
built from the PR's own bun and relish. It runs on pull requests that touch
its path list, never in the merge queue (a run takes 60 to 90 minutes), and
no ruleset requires it. So the gate PR, where a whole train reaches main,
carries the requirement instead:

    appliance_gate.py touches --workflow .github/workflows/appliance.yml < changed-files

prints `true` when any changed file matches appliance.yml's own
`pull_request` paths (select-jobs.sh calls it for a ready gate PR), and

    appliance_gate.py wait --repository OWNER/REPO --sha HEAD_SHA --timeout-minutes 150

polls that commit's `pull_request` runs of appliance.yml and exits 0 only
once the newest has succeeded. It fails as soon as that run fails, or at the
deadline. ci.yml's `appliance` job runs it, and the final gate needs that job.
After a red appliance run is re-run green, re-run the failed jobs of the gate
PR's CI run too.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import time

WORKFLOW_FILE = "appliance.yml"


def workflow_paths(text):
    """The `paths` list of the workflow's `pull_request` trigger."""
    triggers = text.split("\njobs:", 1)[0] + "\n"
    if "\n  pull_request:" not in triggers:
        raise ValueError("the workflow has no pull_request trigger")
    pull_request = triggers.split("\n  pull_request:", 1)[1]
    block = re.search(r"\n    paths:\n((?:      (?:- .*|#.*)\n|\s*\n)+)", pull_request)
    if block is None:
        raise ValueError("the workflow's pull_request trigger has no paths list")
    patterns = [item.strip().strip('"').strip("'")
                for item in re.findall(r"(?m)^      - (.+)$", block.group(1))]
    negated = [pattern for pattern in patterns if pattern.startswith("!")]
    if negated:
        raise ValueError(f"negated path patterns aren't supported: {negated}")
    if not patterns:
        raise ValueError("the workflow's paths list is empty")
    return patterns


def _pattern_regex(pattern):
    """GitHub's path-filter glob as a regex: `**` crosses `/`, `*` and `?` don't."""
    out, index = [], 0
    while index < len(pattern):
        if pattern.startswith("**", index):
            out.append(".*")
            index += 2
        elif pattern[index] == "*":
            out.append("[^/]*")
            index += 1
        elif pattern[index] == "?":
            out.append("[^/]")
            index += 1
        else:
            out.append(re.escape(pattern[index]))
            index += 1
    return re.compile("".join(out) + r"\Z")


def matches(path, pattern):
    """Whether one changed file matches one path-filter pattern."""
    return _pattern_regex(pattern).match(path) is not None


def touches(files, patterns):
    """Whether any of the changed files matches any pattern."""
    return any(matches(path, pattern) for path in files for pattern in patterns)


def fetch_runs(repository, sha):
    """The `pull_request` runs of appliance.yml on `sha`, as the API lists them."""
    endpoint = (f"repos/{repository}/actions/workflows/{WORKFLOW_FILE}/runs"
                f"?head_sha={sha}&event=pull_request&per_page=50")
    result = subprocess.run(["gh", "api", endpoint], check=True, capture_output=True, text=True,
                            timeout=60)
    return json.loads(result.stdout).get("workflow_runs", [])


def verdict(runs):
    """(`wait`, `pass` or `fail`, why) for the newest run in `runs`."""
    if not runs:
        return "wait", "no Appliance image run on this commit yet"
    newest = max(runs, key=lambda run: run["id"])
    where = newest.get("html_url", f"run {newest['id']}")
    if newest.get("status") != "completed":
        return "wait", f"Appliance image is {newest.get('status')}: {where}"
    if newest.get("conclusion") == "success":
        return "pass", f"Appliance image passed: {where}"
    return "fail", f"Appliance image finished as {newest.get('conclusion')}: {where}"


def wait(repository, sha, timeout_minutes, interval_seconds,
         fetch=fetch_runs, sleep=time.sleep, clock=time.monotonic):
    """Poll until the newest run passes (0) or fails, or the deadline passes (1)."""
    deadline = clock() + timeout_minutes * 60
    last = None
    while True:
        try:
            state, message = verdict(fetch(repository, sha))
        except (subprocess.SubprocessError, OSError, ValueError, RuntimeError) as error:
            # An API hiccup says nothing about the run; ask again.
            state, message = "wait", f"couldn't read the runs: {error}"
        if message != last:
            print(message, flush=True)
            last = message
        if state == "pass":
            return 0
        if state == "fail":
            print(f"error: the gate PR needs a green appliance run on {sha}. {message}. "
                  "Fix it, or re-run it and then re-run this job.", file=sys.stderr)
            return 1
        if clock() >= deadline:
            print(f"error: no finished Appliance image run on {sha} after {timeout_minutes} minutes. "
                  f"{message}", file=sys.stderr)
            return 1
        sleep(interval_seconds)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    touches_command = commands.add_parser("touches", help="whether the files on stdin touch the appliance")
    touches_command.add_argument("--workflow", required=True, type=Path)
    wait_command = commands.add_parser("wait", help="wait for the commit's appliance run to pass")
    wait_command.add_argument("--repository", required=True)
    wait_command.add_argument("--sha", required=True)
    wait_command.add_argument("--timeout-minutes", type=int, default=150)
    wait_command.add_argument("--interval-seconds", type=int, default=60)
    args = parser.parse_args(argv)
    if args.command == "touches":
        files = [line.strip() for line in sys.stdin if line.strip()]
        print("true" if touches(files, workflow_paths(args.workflow.read_text())) else "false")
        return 0
    return wait(args.repository, args.sha, args.timeout_minutes, args.interval_seconds)


if __name__ == "__main__":
    raise SystemExit(main())
