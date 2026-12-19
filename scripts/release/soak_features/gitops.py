"""The gitops feature's checks (the soak coverage plan's chunk M, #2646):
Sync from Git, while the soak's faults run.

The harness side is sustained/features/gitops.sh. It runs `git daemon` on
the Mac (under soak_host_service.py, so it can't outlive the harness), with
one repository the guests reach at git://host.lima.internal:PORT/soak.git,
and points the cluster at it with `relish gitops set`. The repository
declares the namespace soak-gitops and two busybox apps, soak-git-a and
soak-git-b. Each cycle slot commits a new step (soak-git-a's env changes),
every third deletes soak-git-b (the next puts it back), and every third,
offset by one, commits an app with a `script` and no signature, which the
cluster must refuse, then reverts it. Each step's outcome is an action:

  gitops-actions.jsonl  kind initial, commit or unsigned; its sha and step,
                        `seconds` until the cluster ran it (None if never),
                        `deletes` for a commit that removed soak-git-b,
                        `refused_after` for the unsigned one
  gitops-server.json    whether the Git server was running at the check
  gitops-status.json    GET /v1/gitops at heavy checks, for the record

Run as a script, it's the harness's helper: `converged` judges whether the
cluster runs a commit, and `refused` whether the cluster refused one.
"""
import argparse
import json
import sys
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import sustained_check  # noqa: E402

# Every check here is new in 0.4.1's gate (question 11 of the 0.4.1 plan).
PROBATION = True

NAMESPACE = "soak-gitops"
# Outside fault windows the cluster runs the repository's HEAD within this
# many seconds of the push, deletions included (the soak coverage plan).
LIMIT = 120
# The first sync after `relish gitops set` clones the repository and creates
# the namespace and both apps, image pulls included.
INITIAL_LIMIT = 300
# How long a refusal of the unsigned commit may take to show.
REFUSE_LIMIT = 90
ACTIONS_KEPT = 80
# An instance in one of these states no longer runs.
GONE = ("stopped", "failed")


def need(metadata):
    return 4 if metadata.get("tier") == "final" else 1


def need_delete(metadata):
    """Deletions run in cycles 2 and 5; a custom tier may stop before."""
    return {"final": 2, "fast": 1}.get(metadata.get("tier"), 0)


def need_unsigned(metadata):
    """Unsigned commits run in cycles 1, 4 and 7."""
    return {"final": 2, "fast": 1}.get(metadata.get("tier"), 0)


def required(metadata):
    items = {"feature:gitops:commit": need(metadata)}
    if need_delete(metadata):
        items["feature:gitops:delete"] = need_delete(metadata)
    if need_unsigned(metadata):
        items["feature:gitops:unsigned"] = need_unsigned(metadata)
    return items


# --- the harness's helper ---------------------------------------------------------

def applied_sha(status):
    sync = (status or {}).get("sync") or {}
    commit = sync.get("last_applied_commit") or {}
    return commit.get("sha")


def running(instances, app):
    return [row for row in instances or () if isinstance(row, dict) and row.get("app_name") == app
            and row.get("namespace") == NAMESPACE]


def declared(apps, app):
    return any(isinstance(row, dict) and row.get("app") == app and row.get("namespace") == NAMESPACE
               for row in apps)


def converged(status, spec_a, apps, instances, sha, step, b):
    """(True, reason) when the cluster runs commit SHA: applied, soak-git-a's
    spec at STEP with a ready instance, and soak-git-b declared and ready
    (B "present") or gone from the desired apps and every node (B "absent").
    APPS is GET /v1/diagnostics/apps; without it nothing has converged, so a
    failed read is never taken for a deletion."""
    applied = applied_sha(status)
    if applied != sha:
        return False, f"applied {str(applied)[:12]}, want {sha[:12]}"
    env = ((spec_a or {}).get("spec") or {}).get("env") or {}
    if str(env.get("SOAK_GITOPS_STEP")) != str(step):
        return False, f"soak-git-a's spec is at step {env.get('SOAK_GITOPS_STEP')}, want {step}"
    if not any(row.get("state") == "ready" for row in running(instances, "soak-git-a")):
        return False, "soak-git-a has no ready instance"
    if not isinstance(apps, list):
        return False, "no desired-apps answer"
    if b == "present":
        if not declared(apps, "soak-git-b"):
            return False, "soak-git-b isn't declared"
        if not any(row.get("state") == "ready" for row in running(instances, "soak-git-b")):
            return False, "soak-git-b has no ready instance"
    else:
        if declared(apps, "soak-git-b"):
            return False, "soak-git-b is still declared"
        left = [row.get("state") for row in running(instances, "soak-git-b") if row.get("state") not in GONE]
        if left:
            return False, f"soak-git-b still has {len(left)} instance(s): {', '.join(map(str, left))}"
    return True, f"running {sha[:12]}"


def refused(status, sha):
    """Whether the cluster refused commit SHA for its unsigned script."""
    error = str(((status or {}).get("sync") or {}).get("last_error") or "")
    return applied_sha(status) != sha and sha in error and "signature" in error


# --- findings ----------------------------------------------------------------------

def json_lines(snapshot, name):
    rows = []
    for line in (sustained_check.read(snapshot, name) or "").splitlines():
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict):
            rows.append(value)
    return rows


def server_findings(server, check="gitops-server", what="the Git server", log="gitops/log", target="git-daemon"):
    """A server that wasn't running fails, unless an earlier harness process
    (a resumed run) started it: it stopped with that one."""
    if server is None or server.get("alive"):
        return []
    stopped = server.get("stopped") or {}
    parent = stopped.get("parent")
    if parent is not None and server.get("harness") is not None and parent != server.get("harness"):
        return [sustained_check.finding(check, "warn", f"{what} stopped with an earlier harness process; restarted",
                                        target)]
    reason = stopped.get("reason") or "no reason recorded"
    return [sustained_check.finding(check, "fail", f"{what} wasn't running ({reason}); restarted (see {log})",
                                    target)]


def limit_for(kind):
    return INITIAL_LIMIT if kind == "initial" else LIMIT


def action_findings(state, action):
    actions = state.setdefault("actions", [])
    if any(known.get("id") == action.get("id") for known in actions):
        return []
    kind = action.get("kind")
    seconds = action.get("seconds")
    slow = isinstance(seconds, (int, float)) and seconds > limit_for(kind)
    clean = action.get("outcome") == "ok" and not slow
    actions.append({key: action.get(key) for key in ("id", "kind", "seconds", "deletes", "refused_after")}
                   | {"clean": clean})
    del actions[:-ACTIONS_KEPT]
    if clean:
        return []
    what = {"initial": "the first sync", "commit": f"commit {str(action.get('sha'))[:12]}",
            "unsigned": "the unsigned script commit"}.get(kind, kind)
    detail = action.get("detail") or (f"took {seconds} s, over {limit_for(kind)} s" if slow else "failed")
    return [sustained_check.finding("gitops-sync", "fail", f"{what} ({action.get('id')}): {detail}", NAMESPACE)]


def findings(state, snapshot, now, fault_window):
    found = server_findings(sustained_check.read_json(snapshot, "gitops-server.json"))
    for action in json_lines(snapshot, "gitops-actions.jsonl"):
        found += action_findings(state, action)
    gitops_status = sustained_check.read_json(snapshot, "gitops-status.json")
    if isinstance(gitops_status, dict):
        sync = gitops_status.get("sync") or {}
        state["last_status"] = {"applied": applied_sha(gitops_status), "error": sync.get("last_error"),
                                "failures": sync.get("consecutive_failures")}
    return found


# --- the record ----------------------------------------------------------------------

def gates(state, metadata, elapsed):
    actions = state.get("actions", [])
    commits = [action for action in actions if action.get("kind") == "commit"]
    clean = [action for action in commits if action.get("clean")]
    slowest = max((action["seconds"] for action in clean if isinstance(action.get("seconds"), (int, float))),
                  default=0)
    deletes = [action for action in commits if action.get("deletes")]
    deletes_clean = [action for action in deletes if action.get("clean")]
    unsigned = [action for action in actions if action.get("kind") == "unsigned"]
    unsigned_clean = [action for action in unsigned if action.get("clean")]
    count, count_delete, count_unsigned = need(metadata), need_delete(metadata), need_unsigned(metadata)
    return [
        dict(feature="Sync from Git", check=f"each commit runs within {LIMIT} s, outside fault windows",
             observed=f"{len(clean)} of {len(commits)} commits, slowest {slowest:g} s",
             required=f"≥ {count}, every commit",
             verdict="PASS" if len(clean) >= count and len(clean) == len(commits) else "FAIL"),
        dict(feature="Sync from Git", check=f"each deletion removes its app within {LIMIT} s",
             observed=f"{len(deletes_clean)} of {len(deletes)} deletions",
             required=f"≥ {count_delete}, every deletion",
             verdict="PASS" if len(deletes_clean) >= count_delete and len(deletes_clean) == len(deletes)
             else "FAIL"),
        dict(feature="Sync from Git", check="an unsigned commit that adds a script is refused",
             observed=f"{len(unsigned_clean)} of {len(unsigned)} refused, the applied commit held; reverted each time"
             if unsigned_clean == unsigned else
             f"{len(unsigned_clean)} of {len(unsigned)} refused and reverted cleanly",
             required=f"≥ {count_unsigned}, every one",
             verdict="PASS" if len(unsigned_clean) >= count_unsigned and len(unsigned_clean) == len(unsigned)
             else "FAIL"),
    ]


# --- command line --------------------------------------------------------------------

def load(path):
    """A file's JSON, or None when it's empty or isn't JSON (a 404)."""
    try:
        text = Path(path).read_text()
    except OSError:
        return None
    try:
        return json.loads(text) if text.strip() else None
    except ValueError:
        return None


def main(argv=None):
    parser = argparse.ArgumentParser(description="the gitops soak feature's helper")
    commands = parser.add_subparsers(dest="command", required=True)
    judge = commands.add_parser("converged", help="exit 0 when the cluster runs --sha")
    judge.add_argument("--status", required=True)
    judge.add_argument("--spec-a", required=True)
    judge.add_argument("--apps", required=True)
    judge.add_argument("--instances", required=True)
    judge.add_argument("--sha", required=True)
    judge.add_argument("--step", required=True)
    judge.add_argument("--b", choices=("present", "absent"), required=True)
    refusal = commands.add_parser("refused", help="exit 0 when the cluster refused --sha")
    refusal.add_argument("--status", required=True)
    refusal.add_argument("--sha", required=True)
    args = parser.parse_args(argv)
    if args.command == "converged":
        instances = load(args.instances)
        done, reason = converged(load(args.status), load(args.spec_a), load(args.apps),
                                 instances if isinstance(instances, list) else [], args.sha, args.step, args.b)
        print(reason)
        return 0 if done else 1
    return 0 if refused(load(args.status), args.sha) else 1


if __name__ == "__main__":
    sys.exit(main())
