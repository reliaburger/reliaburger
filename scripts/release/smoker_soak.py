#!/usr/bin/env python3
"""What the soak's Smoker faults read back from the cluster (stdlib only).

The soak coverage plan's chunk E (#2646) adds Smoker's node and disk faults
to the soak: once a cycle, `relish fault disk-io`, `node-pressure`,
`node-drain` or `node-kill`, in turn (sustained/smoker-faults.sh). This turns
what the harness reads during each fault into the few facts the slot needs:
the fault's id, so it can be cleared, which node runs an app, what gossip
calls a node, and whether anything was placed on a drained node.

Subcommands:
  fault-id FILE                 the id of the fault a `relish -o json fault ...` injected
  app-node FILE APP             the node a running instance of APP is on
  instances-on FILE NODE        the ids of the instances on NODE, one a line
  node-state FILE NODE          NODE's gossip state in `relish -o json nodes`
  placed BEFORE AFTER NODE      instances in AFTER that BEFORE didn't have:
                                "on-node N elsewhere M" and the ids on NODE;
                                exit 1 when any landed on NODE
"""
import argparse
import json
from pathlib import Path
import sys

# The kinds in the order the slot takes them, one a cycle.
SMOKER_KINDS = ("disk-io", "node-pressure", "node-drain", "node-kill")


def payload(text):
    """The JSON a relish command printed, with or without an {ok, data} envelope."""
    value = json.loads(text)
    if isinstance(value, dict) and "data" in value and "ok" in value:
        return value["data"]
    return value


def fault_id(text):
    """The id of the fault an injection made; None when it made none."""
    try:
        value = payload(text)
    except ValueError:
        return None
    identity = value.get("id") if isinstance(value, dict) else None
    return identity if type(identity) is int else None


def instances(text):
    value = payload(text)
    if not isinstance(value, list):
        raise ValueError("an instance listing is a list")
    return value


def app_node(listing, app):
    """The node of APP's first running instance, by id, or None."""
    running = sorted((item["id"], item["node"]) for item in listing
                     if item.get("app_name") == app and item.get("state") == "running")
    return running[0][1] if running else None


def instances_on(listing, node):
    return sorted(item["id"] for item in listing if item.get("node") == node)


def node_state(listing, node):
    """What gossip calls NODE; `missing` when the listing doesn't name it."""
    return next((item.get("state", "unknown") for item in listing if item.get("node_id") == node), "missing")


def placed(before, after, node):
    """The instances AFTER has that BEFORE didn't: (ids on NODE, how many elsewhere).

    A restart keeps its instance id, so only a placement shows up here."""
    known = {item["id"] for item in before}
    new = [item for item in after if item["id"] not in known]
    on_node = sorted(item["id"] for item in new if item.get("node") == node)
    return on_node, len(new) - len(on_node)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("fault-id")
    command.add_argument("file", type=Path)
    command = commands.add_parser("app-node")
    command.add_argument("file", type=Path)
    command.add_argument("app")
    command = commands.add_parser("instances-on")
    command.add_argument("file", type=Path)
    command.add_argument("node")
    command = commands.add_parser("node-state")
    command.add_argument("file", type=Path)
    command.add_argument("node")
    command = commands.add_parser("placed")
    command.add_argument("before", type=Path)
    command.add_argument("after", type=Path)
    command.add_argument("node")
    args = parser.parse_args(argv)

    if args.command == "fault-id":
        identity = fault_id(args.file.read_text())
        if identity is None:
            print("no fault id in the injection's output", file=sys.stderr)
            return 1
        print(identity)
        return 0
    if args.command == "node-state":
        print(node_state(payload(args.file.read_text()), args.node))
        return 0
    if args.command == "placed":
        on_node, elsewhere = placed(instances(args.before.read_text()), instances(args.after.read_text()), args.node)
        print(f"on-node {len(on_node)} elsewhere {elsewhere}" + "".join(" " + item for item in on_node))
        return 1 if on_node else 0
    listing = instances(args.file.read_text())
    if args.command == "app-node":
        node = app_node(listing, args.app)
        if node is None:
            return 1
        print(node)
        return 0
    print("\n".join(instances_on(listing, args.node)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
