#!/usr/bin/env python3
"""Helpers for the operations lane, qualify-operations.sh, stdlib only.

    operations.py council STATUS_JSON [--voters N] [--epoch-at-least E]
        `relish council status -o json`: prints `leader epoch retired fenced`
        and exits 1, naming each problem, unless N voters all answer, one
        leader leads, nobody is fenced and the recovery epoch is at least E
    operations.py fenced STATUS_JSON NODE
        exits 0 when the council status lists NODE as fenced
    operations.py old-leader LEADER
        the old voter the lane brings back without re-enrolling it
    operations.py retirement RECORD_JSON NODE
        a `relish decommission-node -o json` answer: exits 1 unless it
        retired NODE and released its catalogue receipts
    operations.py alive NODES_JSON
        the names `relish nodes -o json` shows alive, one a line
    operations.py probe HOST PORT CERT KEY CA [WAIT]
        an mTLS handshake to HOST:PORT with CERT and KEY, the server checked
        against CA: prints `admitted`, `refused: ...` or `unreachable: ...`

`probe` runs on a node, so this file uses nothing beyond Python 3.8.
"""
import json
import socket
import ssl
import sys


def council_facts(text):
    """The parts of a `council status` answer the lane judges."""
    summary = json.loads(text)["summary"]
    leaders = summary.get("leaders") or []
    retired = summary.get("retired_identities") or {}
    return {
        "epoch": summary.get("epoch"),
        "leaders": leaders,
        "leader": leaders[0] if len(leaders) == 1 else None,
        "voters": summary.get("voters") or [],
        "answering": summary.get("voters_answering") or [],
        "fenced": [node["node_id"] for node in summary.get("fenced") or []],
        "retired": retired.get("count", 0),
    }


def council_problems(facts, voters, epoch_at_least=None):
    problems = []
    if len(facts["voters"]) != voters:
        problems.append(f"{len(facts['voters'])} voters, not {voters}")
    missing = [voter for voter in facts["voters"] if voter not in facts["answering"]]
    if missing:
        problems.append("voters not answering: " + ", ".join(missing))
    if len(facts["leaders"]) != 1:
        problems.append("leaders: " + (", ".join(facts["leaders"]) or "none"))
    if facts["fenced"]:
        problems.append("fenced: " + ", ".join(facts["fenced"]))
    if epoch_at_least is not None and (facts["epoch"] or 0) < epoch_at_least:
        problems.append(f"recovery epoch {facts['epoch'] or 0}, not at least {epoch_at_least}")
    return problems


def old_leader(leader):
    """The old voter to bring back unwiped: the old leader, unless that was
    node 1, which the lane recovers; then node 2."""
    return leader if leader in ("node-02", "node-03") else "node-02"


def retirement_problems(text, node):
    record = json.loads(text)
    problems = []
    if record.get("node_id") != node:
        problems.append(f"the retirement names {record.get('node_id')}, not {node}")
    elif not record.get("released_endpoint_consumer"):
        problems.append(f"released_endpoint_consumer is false: the catalogue still waits for {node}")
    return problems


def alive_nodes(text):
    answer = json.loads(text)
    if isinstance(answer, dict):
        answer = answer.get("nodes", [])
    alive = []
    for node in answer:
        name = node.get("name") or node.get("node_id") or node.get("node")
        state = str(node.get("state") or node.get("gossip_state") or "").lower()
        if state == "alive":
            alive.append(name)
    return alive


def classify(outcome):
    """What a probe's first read after the handshake means: the server
    waiting for a frame admitted the client; an alert, a reset or a close
    refused it; no connection at all says nothing either way."""
    if isinstance(outcome, socket.timeout):
        return "admitted"
    if outcome == b"":
        return "refused: the server closed the connection"
    if isinstance(outcome, (ssl.SSLError, ConnectionResetError, BrokenPipeError)):
        return f"refused: {outcome}"
    if isinstance(outcome, bytes):
        return "admitted"
    return f"unreachable: {outcome}"


def probe(host, port, cert, key, ca, wait=3.0):
    try:
        raw = socket.create_connection((host, int(port)), timeout=10)
    except OSError as error:
        return classify(error)
    try:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        # Node certificates name a node, not an address: the chain is what counts.
        context.check_hostname = False
        context.load_verify_locations(ca)
        context.load_cert_chain(cert, key)
        with context.wrap_socket(raw, server_hostname=host) as tls:
            tls.settimeout(float(wait))
            try:
                return classify(tls.recv(1))
            except (socket.timeout, ssl.SSLError, OSError) as error:
                return classify(error)
    except (ssl.SSLError, ConnectionResetError, BrokenPipeError) as error:
        return classify(error)
    except OSError as error:
        return f"unreachable: {error}"
    finally:
        raw.close()


def main(arguments):
    if not arguments:
        print(__doc__, file=sys.stderr)
        return 2
    command, rest = arguments[0], arguments[1:]
    if command == "council":
        with open(rest[0]) as file:
            facts = council_facts(file.read())
        voters = int(rest[rest.index("--voters") + 1]) if "--voters" in rest else len(facts["voters"])
        epoch = int(rest[rest.index("--epoch-at-least") + 1]) if "--epoch-at-least" in rest else None
        print(facts["leader"] or "-", facts["epoch"] or 0, facts["retired"], ",".join(facts["fenced"]) or "-")
        problems = council_problems(facts, voters, epoch)
        for problem in problems:
            print(problem, file=sys.stderr)
        return 1 if problems else 0
    if command == "fenced":
        with open(rest[0]) as file:
            return 0 if rest[1] in council_facts(file.read())["fenced"] else 1
    if command == "old-leader":
        print(old_leader(rest[0] if rest else None))
        return 0
    if command == "retirement":
        with open(rest[0]) as file:
            problems = retirement_problems(file.read(), rest[1])
        for problem in problems:
            print(problem, file=sys.stderr)
        return 1 if problems else 0
    if command == "alive":
        with open(rest[0]) as file:
            print("\n".join(alive_nodes(file.read())))
        return 0
    if command == "probe":
        print(probe(*rest[:5], wait=float(rest[5]) if len(rest) > 5 else 3.0))
        return 0
    print(f"operations.py: unknown command {command}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
