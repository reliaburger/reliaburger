#!/usr/bin/env python3
"""Spread the soak's apps back out before a final's quiet tail (#3223).

Nothing moves a replica back when a node returns (docs/design/scheduler-meat.md,
"nothing moves back"), so the fault schedule can leave most of the cluster on one
node: the 0.4.1 rehearsal's whole-cluster stop and start left 33, 13 and 15
replicas on nodes 1 to 3, and node 1's 2 GiB VM sat above the 85% memory
alert for the whole quiet tail. The tail's checks then judged a cluster no
operator would run.

`plan` reads what the harness already collects, the council's apps
(`/v1/diagnostics/apps`), every instance (`relish apps --instances`) and the
members (`relish nodes`), and picks moves that bring every node down to
ceil(movable / nodes) replicas plus the ones it holds that can't move:

- a replica is movable when its app keeps no managed volume (a cold move
  would carry it, and the soak's volume apps are pinned by label anyway), the
  scheduler isn't busy with it (stopped, short of replicas, quota-blocked,
  rolling out or already moving) and a ready instance on its node names its
  ordinal;
- an app with a replica on every live node (a daemon, or one spread already)
  never moves;
- a replica only goes to a node holding fewer of its app's replicas than its
  source does, so a move never piles an app onto one node.

The harness runs the moves with `relish move`, one at a time, and plans again
after each round, skipping the replicas whose move failed.

Subcommands:
  plan APPS INSTANCES NODES [--skip FILE] [--json OUT]
        print one move a line, `NAMESPACE/APP ORDINAL SOURCE TARGET`, and
        write the whole plan (loads before and after, each node's cap) to OUT
  summary STATE
        print the record's line for a rebalance the harness ran
"""
import argparse
import json
import math
from pathlib import Path
import sys


def home_trouble(entry):
    """Whether a node holding this app's volume has a problem, or may have
    one: only a plain "none" says it hasn't."""
    return (entry.get("volume_home_problem") or {}).get("status") != "none"


def busy(entry):
    """Whether the scheduler is in the middle of something with this app."""
    return bool(entry.get("stopped") or entry.get("blocked") or entry.get("unschedulable")
                or entry.get("rollout_failed") or entry.get("rollout_waiting_on") or entry.get("moving_copies")
                or home_trouble(entry)
                or entry.get("desired_replicas") != entry.get("scheduled_replicas"))


def keeps_data(entry):
    return bool(entry.get("managed_volumes") or entry.get("volume_homes"))


def ready_ordinals(instances):
    """{(namespace, app, node): sorted ordinals} of ready steady-state
    instances. An instance id is `{namespace}__{app}-{ordinal}`; a canary's
    is `{namespace}__{app}-g{generation}-{ordinal}` and is left out."""
    found = {}
    for row in instances if isinstance(instances, list) else ():
        namespace, name, node = row.get("namespace"), row.get("app_name"), row.get("node")
        if row.get("state") != "ready" or None in (namespace, name, node):
            continue
        prefix = f"{namespace}__{name}-"
        suffix = str(row.get("id", ""))
        if not suffix.startswith(prefix) or not suffix[len(prefix):].isdigit():
            continue
        found.setdefault((namespace, name, node), []).append(int(suffix[len(prefix):]))
    return {key: sorted(ordinals) for key, ordinals in found.items()}


def plan(apps, instances, nodes, skip=()):
    """The moves that spread `apps` over the live `nodes`, as a dict with
    `before`, `cap`, `after` (replicas per node) and `moves` (in order, each
    {namespace, app, ordinal, source, target})."""
    nodes = sorted(set(nodes))
    skip = set(skip)
    apps = sorted((entry for entry in apps if isinstance(entry, dict)),
                  key=lambda entry: (entry.get("namespace", ""), entry.get("app", "")))
    ordinals = ready_ordinals(instances)
    load = {node: 0 for node in nodes}
    fixed = {node: 0 for node in nodes}
    # (namespace, app) -> {node: replicas}, for the apps that may move.
    spread = {}
    # (namespace, app, node) -> ordinals that may move from that node.
    candidates = {}
    for entry in apps:
        key = (entry.get("namespace", "default"), entry.get("app", ""))
        placements = {node: int(count) for node, count in (entry.get("placements") or {}).items()
                      if node in load and int(count) > 0}
        for node, count in placements.items():
            load[node] += count
        if keeps_data(entry) or busy(entry) or set(placements) == set(nodes):
            for node, count in placements.items():
                fixed[node] += count
            continue
        spread[key] = dict(placements)
        for node in placements:
            movable = [ordinal for ordinal in ordinals.get((*key, node), []) if (*key, ordinal) not in skip]
            candidates[(*key, node)] = movable[:placements[node]]
    movable_total = sum(load.values()) - sum(fixed.values())
    bound = math.ceil(movable_total / len(nodes)) if nodes else 0
    cap = {node: fixed[node] + bound for node in nodes}
    before = dict(load)
    moves = []
    blocked = set()
    while True:
        over = sorted((node for node in nodes if load[node] > cap[node] and node not in blocked),
                      key=lambda node: (cap[node] - load[node], node))
        if not over:
            break
        source = over[0]
        move = next_move(source, spread, candidates, load, cap, nodes)
        if move is None:
            blocked.add(source)
            continue
        key = (move["namespace"], move["app"])
        candidates[(*key, source)].remove(move["ordinal"])
        spread[key][source] -= 1
        spread[key][move["target"]] = spread[key].get(move["target"], 0) + 1
        load[source] -= 1
        load[move["target"]] += 1
        moves.append(move)
    return dict(before=before, cap=cap, after=load, moves=moves)


def next_move(source, spread, candidates, load, cap, nodes):
    """The best single move off `source`, or None: the app with the most
    replicas there first, to the node holding fewest of its replicas, then
    the one furthest under its cap."""
    choices = sorted(((-counts.get(source, 0), key) for key, counts in spread.items()
                      if candidates.get((*key, source))))
    for _, key in choices:
        counts = spread[key]
        targets = sorted((node for node in nodes if node != source and load[node] + 1 <= cap[node]
                          and counts.get(node, 0) < counts.get(source, 0)),
                         key=lambda node: (counts.get(node, 0), load[node] - cap[node], node))
        if targets:
            return dict(namespace=key[0], app=key[1], ordinal=candidates[(*key, source)][0],
                        source=source, target=targets[0])
    return None


def per_node(loads):
    return "/".join(str(loads[node]) for node in sorted(loads))


def summary(state):
    """The record's line for a rebalance: what moved and how the load changed,
    the moves that ended `recovery-required` (left for a person), and whether
    the cluster settled after them (a settle that timed out is on probation)."""
    before, after = state.get("before") or {}, state.get("after") or {}
    planned, moved, failed = state.get("planned", 0), state.get("moved", 0), state.get("failed") or []
    recovery = state.get("recovery") or []
    if not before:
        return "Before the quiet tail the harness couldn't read the placements, so it moved nothing."
    if planned == 0 and not failed and not recovery:
        line = (f"Before the quiet tail the replicas were already spread ({per_node(before)}); "
                "the harness moved none")
    else:
        line = (f"Before the quiet tail the harness moved {moved} of {planned} planned replicas in "
                f"{state.get('seconds', 0)} s (replicas per node {per_node(before)} → {per_node(after)})")
    if failed:
        line += f"; {len(failed)} failed: " + "; ".join(failed)
    if recovery:
        line += (f"; {len(recovery)} left recovery-required for a person to resolve (`relish move resolve`): "
                 + ", ".join(recovery))
    if state.get("settled") is False:
        line += (f"; the cluster didn't settle within {state.get('settle_deadline', 0)} s after the moves: "
                 "recorded on probation, and the quiet tail started anyway")
    return line + "."


def read_skip(path):
    skip = set()
    if not path or not Path(path).exists():
        return skip
    for line in Path(path).read_text().splitlines():
        parts = line.split()
        if len(parts) == 2 and "/" in parts[0] and parts[1].isdigit():
            namespace, name = parts[0].split("/", 1)
            skip.add((namespace, name, int(parts[1])))
    return skip


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    planner = commands.add_parser("plan")
    planner.add_argument("apps")
    planner.add_argument("instances")
    planner.add_argument("nodes")
    planner.add_argument("--skip")
    planner.add_argument("--json")
    summariser = commands.add_parser("summary")
    summariser.add_argument("state")
    args = parser.parse_args(argv)
    if args.command == "summary":
        print(summary(json.loads(Path(args.state).read_text())))
        return 0
    try:
        apps = json.loads(Path(args.apps).read_text())
        instances = json.loads(Path(args.instances).read_text())
        members = json.loads(Path(args.nodes).read_text())
    except (OSError, ValueError) as error:
        print(f"soak_rebalance: {error}", file=sys.stderr)
        return 1
    if not isinstance(apps, list) or not isinstance(instances, list) or not isinstance(members, list):
        print("soak_rebalance: expected JSON lists of apps, instances and nodes", file=sys.stderr)
        return 1
    live = [node["node_id"] for node in members if isinstance(node, dict) and node.get("state") == "alive"]
    result = plan(apps, instances, live, read_skip(args.skip))
    if args.json:
        Path(args.json).write_text(json.dumps(result, indent=1))
    for move in result["moves"]:
        print(f"{move['namespace']}/{move['app']} {move['ordinal']} {move['source']} {move['target']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
