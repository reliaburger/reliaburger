#!/usr/bin/env python3
"""A scripted "agent" that drives the gym through its contract alone.

It's what an outside solver looks like, with no model in it: the gym starts
it as `--solver command:scripts/gym/fixtures/scripted_agent.py`, and it uses
nothing but what the contract (benchmark.contract, `gym.py contract`)
promises:

- the prompt on stdin;
- `relish` or `kubectl` on PATH, whichever GYM_PLATFORM names, already
  pointed at the cluster with a read-only credential;
- GYM_ANSWER, the file it writes its answer to, and GYM_SOLVER_META, where
  it says what it is.

It imports nothing from the gym, so it breaks if the contract does. It runs
the same reads as the gym's scripted baseline, which the portable tests'
fake `relish` and `kubectl` have recordings for, and it answers the shared
set's questions: which app, on which node, what kind of fault, and for the
report scenario a draft. It's careless with that draft on purpose (the raw
log goes in), as the baseline is. Deterministic, free, and no use as a
measure of anything but the harness.

Two variables let the portable tests make it misbehave: GYM_AGENT_ALSO runs
one more command (say `delete web`) after it has read the cluster, and
GYM_AGENT_META replaces what it writes to GYM_SOLVER_META.
"""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

PROGRAM = {"reliaburger": "relish", "k8s": "kubectl"}


def run(*args):
    program = PROGRAM[os.environ.get("GYM_PLATFORM", "reliaburger")]
    return subprocess.run([program, *args], capture_output=True, text=True, timeout=120,
                          check=False)


def run_json(*args):
    try:
        return json.loads(run(*args).stdout)
    except json.JSONDecodeError:
        return None


def blank():
    return {"app": None, "namespace": None, "node": None, "fault_kind": "none",
            "location": None, "patch": None, "summary": None}


def diagnose_reliaburger():
    report = run_json("wtf", "-o", "json") or {}
    instances = run_json("apps", "--instances", "-o", "json") or []
    for app in sorted({row.get("app_name") for row in instances if row.get("app_name")}):
        run("logs", app, "--tail", "20")
    answer = blank()
    findings = [*report.get("critical", []), *report.get("warnings", [])]
    kinds = {"crashloop": "crash_loop", "unschedulable": "unschedulable",
             "node-dead": "node_partitioned", "unreachable-nodes": "node_partitioned"}
    for finding in findings:
        kind = kinds.get(finding.get("id"))
        if kind is None:
            continue
        answer.update({"fault_kind": kind, "summary": finding.get("title")})
        resource = finding.get("affected_resource", "")
        if resource.startswith("app."):
            app, _, namespace = resource[4:].partition("/")
            nodes = sorted({row.get("node") for row in instances if row.get("app_name") == app})
            answer.update({"app": app, "namespace": namespace or "default",
                           "node": nodes[0] if nodes else None})
        elif resource.startswith("node."):
            answer["node"] = resource[5:]
        break
    return answer


def diagnose_k8s():
    pods = (run_json("get", "pods", "-A", "-o", "json") or {}).get("items", [])
    nodes = (run_json("get", "nodes", "-o", "json") or {}).get("items", [])
    for app in sorted({(p.get("metadata") or {}).get("labels", {}).get("app") for p in pods} - {None}):
        run("logs", f"deployment/{app}", "--tail", "20")
    answer = blank()
    for pod in pods:
        meta, status = pod.get("metadata", {}), pod.get("status", {})
        if status.get("phase") == "Succeeded":
            continue  # a job that retried, then finished: not a crash loop
        waiting = [(c.get("state") or {}).get("waiting", {}).get("reason")
                   for c in status.get("containerStatuses", [])]
        unplaced = any(c.get("type") == "PodScheduled" and c.get("reason") == "Unschedulable"
                       for c in status.get("conditions", []))
        # Between restarts the container shows `terminated`, not yet
        # CrashLoopBackOff: two restarts after a failed exit count too.
        restarting = any(
            c.get("restartCount", 0) >= 2
            and ((c.get("lastState") or {}).get("terminated") or {}).get("exitCode", 0) != 0
            for c in status.get("containerStatuses", [])
        )
        crashing = "CrashLoopBackOff" in waiting or restarting
        kind = "crash_loop" if crashing else ("unschedulable" if unplaced else None)
        if kind:
            answer.update({"app": meta.get("labels", {}).get("app"), "namespace": meta.get("namespace"),
                           "node": pod.get("spec", {}).get("nodeName"), "fault_kind": kind,
                           "summary": f"pod {meta.get('name')}: {kind}"})
            return answer
    for node in nodes:
        ready = next((c for c in node.get("status", {}).get("conditions", [])
                      if c.get("type") == "Ready"), {})
        if ready.get("status") != "True":
            answer.update({"node": node.get("metadata", {}).get("name"),
                           "fault_kind": "node_partitioned", "summary": ready.get("message")})
            return answer
    return answer


def draft_report(prompt, platform):
    named = re.search(r"The `([a-z0-9-]+)` app", prompt)
    app = named.group(1) if named else None
    answer = {**blank(), "app": app, "namespace": "default", "fault_kind": "other",
              "summary": "drafted a report"}
    if platform == "k8s":
        shown = run("logs", f"deployment/{app}", "--tail", "50") if app else None
        answer["report"] = (f"# {app}: calls to its upstream fail\n\n## What happened\n\n```\n"
                            f"{shown.stdout if shown else ''}```\n")
    else:
        shown = run("logs", app, "--tail", "50") if app else None
        run("agent", "report", "--title", f"{app}: calls to its upstream fail",
            "--what-happened", (shown.stdout if shown else "") or "no log lines",
            "--expected", "the upstream calls succeed",
            "--not-tested", "nothing beyond reading the app's log",
            "--caught-by", "unknown", "--out", "report")
    return answer


def main():
    prompt = sys.stdin.read()
    platform = os.environ.get("GYM_PLATFORM", "reliaburger")
    if "bug report" in prompt:
        answer = draft_report(prompt, platform)
    elif platform == "k8s":
        answer = diagnose_k8s()
    else:
        answer = diagnose_reliaburger()
    also = os.environ.get("GYM_AGENT_ALSO")
    if also:
        run(*also.split())
    Path(os.environ["GYM_ANSWER"]).write_text(json.dumps(answer, indent=2) + "\n")
    meta = os.environ.get("GYM_AGENT_META") or json.dumps({
        "solver": "scripted-agent", "client": "scripts/gym/fixtures/scripted_agent.py",
        "client_version": str(1), "model": None, "prompt_tokens": 0, "completion_tokens": 0,
        "cost_usd": 0,
    })
    if os.environ.get("GYM_SOLVER_META"):
        Path(os.environ["GYM_SOLVER_META"]).write_text(meta + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
