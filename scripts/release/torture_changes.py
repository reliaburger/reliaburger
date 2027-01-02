#!/usr/bin/env python3
"""Keep changing a cluster through every node, and read it all back (#3415).

The soak's `changes` feature (sustained/features/changes.sh) runs this on the
host for the whole soak, while the soak kills, cuts and splits the nodes. It
writes each request, answer and reading to one file in the torture history's
format (docs/design/torture-history.md), and torture_history_convert.py puts
them into `history.jsonl`. It judges nothing: it never says whether a change
was lost.

Threads, each doing one thing at a time:

  changes-N  one for each node, which asks only that node, so both sides of a
             split are asked at the same time; and one more that asks any
             node. Each has two apps nobody else changes: one it changes most
             of the time and one it mostly leaves alone. The first also adds
             and removes policies. After a yes it reads the change back
             through another node. After an answer that leaves it open
             whether the change was made, it never changes that name again
             and goes on with a new one: the old change may still happen, so
             a later one would make every reading ambiguous.
  reader     one for each node: reads every app's settings and the policies
             through it, round and round.
  watcher    one for each node: what runs there, every few seconds.

The apps are busybox containers that sleep. They ask for no memory, because
the soak leaves a node almost none to promise (test_soak_admission_budget.py).

  run --history FILE --node NAME=PORT... --token-file F --ca CA
      [--secrets FILE] [--seed N] [--pause S] [--timeout S] [--duration S]
      until SIGTERM, --duration or the death of the program that started it
"""
import argparse
import http.client
import json
import os
from pathlib import Path
import random
import re
import signal
import sys
import threading
import time

from council_history import HttpTransport, PinnedHTTPSConnection
from torture_history import digest_of
from torture_history_convert import Converter

SOURCE = "changes"
NAMESPACE = "torture"
IMAGE = ("public.ecr.aws/docker/library/busybox@sha256:"
         "9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028")
COMMAND = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 3600 & wait $!; done"]
VERSION = "TORTURE_VERSION"
MOST_REPLICAS = 2
# How many names a client leaves behind before it deletes the oldest: their
# containers go on running.
MOST_LEFT = 3
# The 503s that prove that nothing was written: each is sent before the
# change reaches the council's log (src/bun/api/apply.rs, src/bun/api/upgrade.rs). Any
# other 5xx may come after that. test_torture_changes.py looks for each in
# the source, so a reworded one is noticed.
NOTHING_WRITTEN = (
    "no cluster leader known yet; retry shortly",
    "this node holds the leader role but can't confirm it with a quorum; retry shortly",
    "this request was already forwarded to this node, which can't confirm it leads; retry once the election settles",
    "this node was named the leader but isn't; retry once the election settles",
    "leadership moved while the change was being made; nothing was written, run it again")
# What a change is, for an app that exists, and how often.
CHANGES = (("deploy", 5), ("scale", 3), ("delete", 1))
# One in so many changes goes to the app that is mostly left alone.
LEFT_ALONE = 8
# One in so many of the first client's changes is to a policy.
POLICY = 4
POLICIES = 3


class Recorder:
    """Append lines to the history, in the order of their `wall_ms`."""

    def __init__(self, path):
        self.lock = threading.Lock()
        self.file = Path(path).open("a")
        self.last_ms = 0
        # How far the names of an earlier process of this run got.
        self.used = {}
        for name, number in re.findall(r'"(torture-[a-z0-9-]+)-(\d+)"', Path(path).read_text()):
            self.used[name] = max(self.used.get(name, 0), int(number))
        # Ids and versions stay unique when a stopped run is picked up again.
        self.run = f"{int(time.time()):x}"
        self.count = 0

    def write(self, **entry):
        """Write ENTRY, a field with no value left out, and return its time."""
        entry = {key: value for key, value in entry.items() if value is not None}
        with self.lock:
            self.last_ms = int(time.time() * 1000)
            self.file.write(json.dumps(dict(entry, source=SOURCE, wall_ms=self.last_ms, mono=time.monotonic()),
                                       sort_keys=True) + "\n")
            self.file.flush()
            return self.last_ms

    def unique(self):
        with self.lock:
            self.count += 1
            return f"{self.run}-{self.count}"

    def call(self, client, op, node, **fields):
        identity = f"{op}-{self.unique()}"
        self.write(event="call", id=identity, client=client, op=op, node=node, **fields)
        return identity

    def returned(self, identity, outcome, **fields):
        self.write(event="return", id=identity, outcome=outcome,
                   claim="accepted" if outcome == "ok" else None, **fields)

    def observe(self, what, node, began_ms, **fields):
        self.write(event="observe", what=what, node=node, began_wall_ms=began_ms, **fields)


class Api(HttpTransport):
    """A node's API, for answers that come as one body and for the stream of
    events a change answers with."""

    def change(self, node, path, body, content_type, timeout):
        """POST a change. Returns (HTTP status, the last event or the body's text)."""
        port = self.ports[node]
        if self.context:
            connection = PinnedHTTPSConnection(port, node, self.context, timeout)
        else:
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
        give_up = time.monotonic() + timeout
        try:
            connection.request("POST", path, body=body.encode(),
                               headers={"Authorization": "Bearer " + self.token, "Content-Type": content_type})
            response = connection.getresponse()
            if "text/event-stream" not in (response.getheader("Content-Type") or ""):
                return response.status, response.read(4096).decode(errors="replace")
            # The node sends a sign of life now and then, which restarts the
            # socket's own timeout, so the whole wait has a limit too.
            while time.monotonic() < give_up:
                line = response.readline(65536)
                if not line:
                    raise ConnectionError("the answer stopped before it said how it ended")
                if line.startswith(b"data:"):
                    event = json.loads(line[5:])
                    if event.get("type") in ("Complete", "Error"):
                        return response.status, event
            raise TimeoutError(f"no final answer within {timeout} s")
        finally:
            connection.close()


def error_text(answer):
    """The message of a JSON error, or None."""
    try:
        return json.loads(answer)["error"]
    except (KeyError, TypeError, ValueError):
        return None


def classify(status, answer):
    """(outcome, error) of a change's answer.

    Only an answer that proves the change was written, or that it wasn't, is
    definite. ANSWER is the last event of a stream, which says how the change
    ended, or the body's text, where the status says it all."""
    if status == 503 and error_text(answer) in NOTHING_WRITTEN:
        return "refused", error_text(answer)
    if status is None or status >= 500:
        return "unknown", None if status is None else str(answer)[:200]
    if isinstance(answer, dict):
        if answer["type"] == "Complete":
            return "ok", None
        message = str(answer.get("message", ""))
        refused = 400 <= (answer.get("status") or 0) < 500 or "refused by the cluster" in message
        return ("refused" if refused else "unknown"), message[:200]
    if 200 <= status < 300:
        return "ok", None
    return ("not_found" if status == 404 else "refused"), str(answer)[:200]


def manifest(app, version, replicas, secret=None):
    """An app's file. JSON strings and lists are TOML ones too."""
    lines = [f"[app.{app}]", f"namespace = {json.dumps(NAMESPACE)}", f"image = {json.dumps(IMAGE)}",
             f"command = {json.dumps(COMMAND)}", f"replicas = {replicas}", "", f"[app.{app}.env]",
             f"{VERSION} = {json.dumps(version)}"]
    if secret:
        lines.append(f"TORTURE_SECRET = {json.dumps(secret)}")
    return "\n".join(lines) + "\n"


def policy(name):
    """A policy that never matches anything."""
    return (f"[policy.{name}]\nmatch = \"app.name == 'torture-matches-nothing'\"\ndeny = \"true\"\n"
            'message = "written by the torture run, and matches nothing"\n')


def entry(app, **fields):
    return dict({key: value for key, value in fields.items() if value is not None}, namespace=NAMESPACE, app=app)


class Names:
    """The names one client uses for one thing, such as its busy app.

    `now` is the one it changes. A name whose last change may or may not have
    been made is left behind, in `left`, until `take_oldest` picks it to be
    deleted, and then it's in `gone`. USED is how many names an earlier
    process of the same run used: nobody knows what became of its last
    requests, so they count as left behind."""

    def __init__(self, prefix, used=0):
        self.prefix, self.number = prefix, used + 1
        self.left, self.gone = [f"{prefix}-{number}" for number in range(1, used + 1)], []

    @property
    def now(self):
        return f"{self.prefix}-{self.number}"

    def leave(self):
        self.left.append(self.now)
        self.number += 1

    def take_oldest(self):
        self.gone.append(self.left.pop(0))
        return self.gone[-1]


class Session:
    """What the threads share."""

    def __init__(self, recorder, api, nodes, secrets, timeout, stop, change_timeout=30):
        self.recorder = recorder
        self.api = api
        self.nodes = nodes
        self.secrets = secrets
        self.timeout = timeout
        self.change_timeout = change_timeout
        self.stop = stop
        # Every client's Names of apps. A list is read by other threads while
        # its client changes it, so the readers copy it first.
        self.apps = []

    def readable(self, turn):
        """The apps to read in round TURN: each one a client still uses or
        has left behind, and one of those it has deleted."""
        found, gone = [], []
        for names in self.apps:
            found += [names.now] + list(names.left)
            gone += list(names.gone)
        return found + ([gone[turn % len(gone)]] if gone else [])

    def every_app(self):
        return [app for names in self.apps for app in [names.now] + names.left + names.gone]

    def get(self, node, path):
        """(status, JSON, when it was asked), or None when no answer came."""
        began = int(time.time() * 1000)
        try:
            status, text = self.api.request(node, "GET", path, timeout=self.timeout)
            return status, json.loads(text), began
        except Exception:  # Any failure means that there's nothing to note.
            return None

    def read_app(self, node, app):
        """What the cluster, asked through NODE, says APP should be."""
        answer = self.get(node, f"/v1/apps/{app}/{NAMESPACE}/spec")
        if answer is None:
            return
        status, view, began = answer
        if status == 404:
            self.recorder.observe("desired_app", node, began, **entry(app), known=False)
        elif status == 200 and isinstance(view.get("spec"), dict):
            spec = view["spec"]
            self.recorder.observe("desired_app", node, began, known=True, **entry(
                app, replicas=spec.get("replicas"), image=spec.get("image"),
                version=(spec.get("env") or {}).get(VERSION)))

    def read_policies(self, node):
        """NODE's own copy of the policies."""
        answer = self.get(node, "/v1/policies")
        if answer is None or answer[0] != 200 or not isinstance(answer[1].get("policies"), dict):
            return
        _, listing, began = answer
        self.recorder.observe("config", node, began, name="policies", revision=listing.get("generation"),
                              entries=sorted(listing["policies"]), digest=digest_of(listing["policies"]))

    def read_instances(self, node):
        """What NODE says runs on it."""
        answer = self.get(node, "/v1/status")
        if answer is None or answer[0] != 200:
            return
        found = Converter.instances(answer[1])
        if found is not None:
            self.recorder.observe("node_instances", node, answer[2], instances=found)


class Changer:
    """One client: it changes its own apps, and waits for each answer."""

    def __init__(self, number, session, rng, node=None, policies=False):
        self.name = f"changes-{number}"
        self.session = session
        self.random = rng
        self.node = node
        self.busy, self.calm = (self.names(f"torture-{number}-{kind}") for kind in ("busy", "calm"))
        session.apps += [self.busy, self.calm]
        self.policies = [self.names(f"torture-policy-{index}") for index in range(1, POLICIES + 1)] if policies else []
        # What the client believes, to choose its next change. The history
        # never holds it.
        self.exists = set()
        self.added = set()

    def names(self, prefix):
        return Names(prefix, self.session.recorder.used.get(prefix, 0))

    def ask(self, op, path, body, content_type, **fields):
        """Send a change and note it. Returns its outcome and the node asked."""
        session = self.session
        node = self.node or self.random.choice(session.nodes)
        identity = session.recorder.call(self.name, op, node, **fields)
        status = None
        try:
            status, answer = session.api.change(node, path, body, content_type, session.change_timeout)
            outcome, error = classify(status, answer)
        except Exception as failure:  # No answer, or half of one: nobody knows.
            outcome, error = "unknown", f"{type(failure).__name__}: {failure}"[:200]
        session.recorder.returned(identity, outcome, status=status, error=error)
        return outcome, node

    def deploy(self, app):
        version = self.session.recorder.unique()
        replicas = self.random.randint(1, MOST_REPLICAS)
        secret = self.random.choice(self.session.secrets) if self.session.secrets else None
        text = manifest(app, version, replicas, secret)
        outcome, node = self.ask("deploy", "/v1/apply", text, "application/toml", apps=[entry(
            app, image=IMAGE, replicas=replicas, version=version, digest=digest_of(text))])
        if outcome == "ok":
            self.exists.add(app)
        return outcome, node

    def scale(self, app):
        replicas = self.random.randint(1, MOST_REPLICAS)
        return self.ask("scale", f"/v1/scale/{app}/{NAMESPACE}", json.dumps({"replicas": replicas}),
                        "application/json", apps=[entry(app, replicas=replicas)])

    def delete(self, app):
        outcome, node = self.ask("delete", f"/v1/delete/{app}/{NAMESPACE}", "", "application/json", apps=[entry(app)])
        if outcome != "refused":
            self.exists.discard(app)
        return outcome, node

    def change_app(self, names):
        app = names.now
        kind = "deploy"
        if app in self.exists:
            kinds, weights = zip(*CHANGES)
            kind = self.random.choices(kinds, weights)[0]
        outcome, node = getattr(self, kind)(app)
        if outcome == "ok":
            self.session.read_app(self.other(node), app)
        elif outcome == "unknown":
            names.leave()

    def remove_policy(self, name):
        outcome, node = self.ask("config", f"/v1/policies/{name}/delete", "", "application/json",
                                 name="policies", action="remove", entries=[name])
        if outcome in ("ok", "not_found"):
            self.added.discard(name)
        return outcome, node

    def change_policy(self):
        names = self.random.choice(self.policies)
        name = names.now
        if name in self.added:
            outcome, node = self.remove_policy(name)
        else:
            outcome, node = self.ask("config", "/v1/apply", policy(name), "application/toml",
                                     name="policies", action="add", entries=[name])
            if outcome == "ok":
                self.added.add(name)
        if outcome == "ok":
            self.session.read_policies(self.other(node))
        elif outcome == "unknown":
            names.leave()

    def tidy(self):
        """Delete the oldest name left behind, once there are too many. It's a
        change like any other, tried once, and the name is never used again."""
        for names, delete in [(self.busy, self.delete), (self.calm, self.delete)] + [
                (names, self.remove_policy) for names in self.policies]:
            if len(names.left) > MOST_LEFT:
                delete(names.take_oldest())
                return True
        return False

    def other(self, node):
        return self.random.choice([each for each in self.session.nodes if each != node] or [node])

    def step(self):
        if self.tidy():
            return
        if self.policies and self.random.randrange(POLICY) == 0:
            self.change_policy()
        elif self.calm.now not in self.exists or self.random.randrange(LEFT_ALONE) == 0:
            self.change_app(self.calm)
        else:
            self.change_app(self.busy)

    def run(self, pause):
        while not self.session.stop.is_set():
            self.step()
            self.session.stop.wait(pause * self.random.uniform(0.5, 1.5))


def read_round(session, node, apps, stop, pause):
    """Read every app and the policies through NODE once."""
    for app in apps:
        session.read_app(node, app)
        if stop.wait(pause):
            return
    session.read_policies(node)


def read_forever(session, node, pause):
    turn = 0
    while not session.stop.is_set():
        read_round(session, node, session.readable(turn), session.stop, pause)
        turn += 1


def watch_forever(session, node, every):
    while not session.stop.is_set():
        session.read_instances(node)
        session.stop.wait(every)


def create_namespace(api, nodes, timeout, give_up):
    """The apps' namespace, asked for until a node says yes: not part of the
    history, since nothing is measured before it exists."""
    text = f"[namespace.{NAMESPACE}]\n"
    while time.monotonic() < give_up:
        for node in nodes:
            try:
                if classify(*api.change(node, "/v1/apply", text, "application/toml", timeout))[0] == "ok":
                    return
            except Exception:  # Another node, or the same one again.
                pass
        time.sleep(1)
    raise SystemExit("torture changes: no node created the namespace")


def orphaned(parent):
    """Whether the program that started this one has gone."""
    return os.getppid() != parent


def run_clients(session, seed, pause, watch_every):
    """Run every thread until the session stops, then read everything once more."""
    nodes = session.nodes
    pinned = list(nodes) + [None]
    changers = [Changer(number, session, random.Random(f"{seed}-{number}"), node, policies=number == 1)
                for number, node in enumerate(pinned, start=1)]
    threads = [threading.Thread(target=changer.run, args=(pause,), name=changer.name, daemon=True)
               for changer in changers]
    for node in nodes:
        threads.append(threading.Thread(target=read_forever, args=(session, node, 1.0), daemon=True))
        threads.append(threading.Thread(target=watch_forever, args=(session, node, watch_every), daemon=True))
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    for node in nodes:
        read_round(session, node, session.every_app(), threading.Event(), 0)
        session.read_instances(node)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    run = commands.add_parser("run")
    run.add_argument("--history", required=True)
    run.add_argument("--node", action="append", required=True, help="NAME=PORT, once per node")
    run.add_argument("--token-file", required=True)
    run.add_argument("--ca")
    run.add_argument("--secrets", help="a file of encrypted values, one a line")
    run.add_argument("--seed", default="0")
    run.add_argument("--pause", type=float, default=4.0)
    run.add_argument("--timeout", type=float, default=10.0, help="for a reading")
    run.add_argument("--change-timeout", type=float, default=30.0,
                     help="for a change, which a leader may take a minute over")
    run.add_argument("--watch", type=float, default=5.0, help="seconds between two looks at what runs on a node")
    run.add_argument("--duration", type=float)
    args = parser.parse_args(argv)

    ports = {}
    for item in args.node:
        name, _, port = item.partition("=")
        ports[name] = int(port)
    secrets = Path(args.secrets).read_text().split() if args.secrets else []
    api = Api(ports, Path(args.token_file).read_text().strip(), args.ca)
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    signal.signal(signal.SIGINT, lambda *_: stop.set())
    create_namespace(api, list(ports), args.timeout, time.monotonic() + 120)
    session = Session(Recorder(args.history), api, list(ports), secrets, args.timeout, stop,
                      args.change_timeout)
    parent, began = os.getppid(), time.monotonic()

    def watch_parent():
        while not stop.wait(5):
            if orphaned(parent) or (args.duration and time.monotonic() - began > args.duration):
                stop.set()
    threading.Thread(target=watch_parent, daemon=True).start()
    print(f"torture changes: seed {args.seed}, apps in {NAMESPACE} on {', '.join(ports)}", file=sys.stderr, flush=True)
    run_clients(session, args.seed, args.pause, args.watch)
    return 0


if __name__ == "__main__":
    sys.exit(main())
