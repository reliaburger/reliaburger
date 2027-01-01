#!/usr/bin/env python3
"""How long from changing one thing to knowing whether it worked (#3373).

Each edit changes one environment variable of a one-replica app that has a
port and a health check, runs `relish apply --wait -o json` and times it
until it exits. Watchers poll the cluster meanwhile, so the record says which
wait the time went on (`edit_timeline.py` has the arithmetic). Each edit
starts after a random pause: one sent right after a verdict would always meet
the cluster's timers at the same point.

    # Reliaburger on the process runtime: its own throwaway loopback clusters
    edit_to_verdict.py process --out DIR --bun BUN --relish RELISH --testapp TESTAPP
    # Reliaburger on runc: the gym's Linux lab, whose VMs must exist
    # (scripts/gym/rb-lab/lab.sh create); --build changes a page of the image
    # and times `relish apply --build --wait`; it needs buildah on every node
    edit_to_verdict.py runc --out DIR [--build]
    # ...or a cluster that's already there
    edit_to_verdict.py runc --out DIR --endpoint URL --token-file F --ca-cert F \\
        --node-log 'limactl shell VM sudo journalctl -fu reliaburger -n0 -o short-unix' \\
        --node-shell 'limactl shell VM sudo'
    # The same edit on k3s, timed inside the server VM: the gym's k3s lab
    # (scripts/gym/k8s/lab.sh create, then reset --nodes N)
    edit_to_verdict.py k3s --out DIR --guest 'limactl shell gymk8s-1 sudo' --nodes 3
    # Several runs as one Markdown record; --merge puts the same cell on
    # several clusters in one table
    edit_to_verdict.py report [--merge] DIR/*.json

The service is also asked from every node, all the time, for the first answer
with the new value and the last with the old: the same thing on runc and k3s.

A run is marked provisional unless --quiet-host says nothing else runs on the
machine; such a run waits until it's the only one. Every time comes from this machine's monotonic clock when the answer
arrived, except k3s's, which come from the VM's clock around kubectl. Three
local nodes share one machine and one disk: not a cluster's numbers.
"""
import argparse
import contextlib
import fcntl
import http.client
import json
import os
import platform
import random
import re
import shlex
import signal
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from datetime import datetime, timezone
from pathlib import Path
from urllib.parse import urlsplit

import edit_timeline as timeline

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "gym"))

APP = "verdict"
NAMESPACE = "default"
IMAGE = "docker.io/library/busybox:1.37.0"
CONTAINER_PORT = 8080
# Serves at once and exits on SIGTERM. The kernel gives PID 1 no default
# handler for that signal, so a bare httpd would sit out the whole grace
# period: the shell traps it.
CONTAINER_COMMAND = ["sh", "-c", "echo $EDIT >/tmp/index.html; trap 'exit 0' TERM; "
                                 "httpd -f -p 8080 -h /tmp & wait"]
# One second on both platforms. Their defaults are 10 s, but a rollout's own
# check asks at least every 500 ms on Reliaburger and at once on Kubernetes.
CHECK_INTERVAL = 1
# How long after the verdict a log line about the rollout may still arrive.
LOG_GRACE = 0.6
POLL = 0.02
# How long the service may take to settle on the new version after the verdict.
SETTLE_PATIENCE = 15.0
# The gym's lab's server; its other VMs end in -2 and -3.
K3S_GUEST = "limactl shell gymk8s-1 sudo"
# One for the whole host, whatever TMPDIR says.
LOCK = Path("/tmp/reliaburger-edit-to-verdict.lock")
VERDICT_TIMEOUT = 300
# A multiple of every timer on the path (5 s, 2 s and 1 s), so an edit is as
# likely to meet each of them at any point of its period.
MAX_PAUSE = 10.0


class VerdictError(RuntimeError):
    """A run that can't be measured."""


# --- what an edit is ------------------------------------------------------

def process_manifest(testapp, port, edit, wrong_health=False):
    # testapp answers /env/NAME with the variable, or 404 when it isn't set.
    path = "/env/NOT_SET" if wrong_health else "/env/EDIT"
    return (f'[app.{APP}]\nexec = {json.dumps(str(testapp))}\n'
            f'command = ["--mode", "healthy", "--port", "{port}"]\nport = {port}\nreplicas = 1\n'
            f'env = {{ EDIT = "{edit}" }}\n\n'
            f'[app.{APP}.health]\npath = "{path}"\ninterval = {CHECK_INTERVAL}\n')


def container_manifest(image, edit, wrong_health=False, build=None):
    path = "/not-there" if wrong_health else "/index.html"
    text = (f'[app.{APP}]\nimage = {json.dumps(image)}\ncommand = {json.dumps(CONTAINER_COMMAND)}\n'
            f'port = {CONTAINER_PORT}\nreplicas = 1\nenv = {{ EDIT = "{edit}" }}\n\n'
            f'[app.{APP}.health]\npath = "{path}"\ninterval = {CHECK_INTERVAL}\n')
    if build:
        text = (f'[build.{APP}]\ncontext = {json.dumps("./" + Path(build).name)}\n'
                f'destination = "pickle://{image}"\n\n') + text
    return text


def k3s_manifest(image, edit, wrong_health=False):
    path = "/not-there" if wrong_health else "/index.html"
    return f"""apiVersion: apps/v1
kind: Deployment
metadata: {{name: {APP}, namespace: {NAMESPACE}}}
spec:
  replicas: 1
  selector: {{matchLabels: {{app: {APP}}}}}
  template:
    metadata: {{labels: {{app: {APP}}}}}
    spec:
      containers:
        - name: {APP}
          image: "{image}"
          imagePullPolicy: IfNotPresent
          command: {json.dumps(CONTAINER_COMMAND)}
          ports: [{{containerPort: {CONTAINER_PORT}}}]
          env:
            - {{name: EDIT, value: "{edit}"}}
          readinessProbe:
            httpGet:
              path: {path}
              port: {CONTAINER_PORT}
            periodSeconds: {CHECK_INTERVAL}
---
apiVersion: v1
kind: Service
metadata: {{name: {APP}, namespace: {NAMESPACE}}}
spec:
  selector: {{app: {APP}}}
  ports: [{{port: {CONTAINER_PORT}, targetPort: {CONTAINER_PORT}}}]
"""


# --- watching the cluster --------------------------------------------------

class Client:
    """One kept-open connection to a Bun API: a new one per poll would cost
    more than the answer."""

    def __init__(self, base, token, ca_cert=None):
        self.base, self.token, self.ca_cert = base, token, ca_cert
        self.connection = None

    def open(self):
        parts = urlsplit(self.base)
        if parts.scheme != "https":
            return http.client.HTTPConnection(parts.hostname, parts.port, timeout=10)
        context = ssl.create_default_context(cafile=str(self.ca_cert) if self.ca_cert else None)
        # The chain is checked against the cluster's CA. The name isn't: the
        # certificate names the node, and a lab's node is reached through a
        # forwarded 127.0.0.1 port.
        context.check_hostname = False
        return http.client.HTTPSConnection(parts.hostname, parts.port, timeout=10, context=context)

    def get(self, path):
        """The decoded answer and when it arrived; None for any failure."""
        try:
            if self.connection is None:
                self.connection = self.open()
            self.connection.request("GET", urlsplit(self.base).path + path,
                                    headers={"Authorization": f"Bearer {self.token}"})
            reply = self.connection.getresponse()
            body = reply.read()
            at = time.monotonic()
            return (json.loads(body), at) if reply.status == 200 else (None, at)
        except (OSError, http.client.HTTPException, ValueError):
            self.connection = None
            return None, time.monotonic()

    def close(self):
        if self.connection is not None:
            self.connection.close()

    def another(self):
        return Client(self.base, self.token, self.ca_cert)


def must(client, path):
    """An answer, or an error once three asks have failed.

    A server closes a connection that sat idle, which the next ask on it
    finds out.
    """
    for _ in range(3):
        answer, _at = client.get(path)
        if answer is not None:
            return answer
        time.sleep(0.2)
    raise VerdictError(f"{client.base}{path} didn't answer")


class Watcher(threading.Thread):
    """Polls one path and keeps [time, *what `read` made of it] when it changes."""

    def __init__(self, client, path, read, interval=POLL):
        super().__init__(daemon=True)
        self.client, self.path, self.read, self.interval = client, path, read, interval
        self.rows, self.failures = [], 0
        self.changed, self.ended = threading.Condition(), threading.Event()

    def run(self):
        while not self.ended.is_set():
            answer, at = self.client.get(self.path)
            seen = None if answer is None else self.read(answer)
            if answer is None:
                self.failures += 1
            if seen is not None and (not self.rows or self.rows[-1][1:] != seen):
                with self.changed:
                    self.rows.append([at, *seen])
                    self.changed.notify_all()
            self.ended.wait(self.interval)

    def until(self, holds, timeout):
        with self.changed:
            return self.changed.wait_for(lambda: holds(self.rows), timeout)

    def stop(self):
        self.ended.set()
        self.join()
        self.client.close()


class Arrivals(threading.Thread):
    """When each node's state reports reached the leader.

    The leader says how old each report is, so it arrived that long ago: exact to
    the answer's own travel time, however slowly this polls.
    """

    def __init__(self, client=None, interval=POLL):
        super().__init__(daemon=True)
        self.client, self.interval = client, interval
        self.seen, self.known, self.ended = {}, False, threading.Event()

    def see(self, at, capacity):
        for node in capacity.get("nodes", []):
            age = node.get("report_age_ms")
            if age is None:
                continue
            self.known = True
            arrived = at - age / 1000
            times = self.seen.setdefault(node["node"], [])
            # Reports are seconds apart; anything closer is the same one.
            if not times or arrived - times[-1] > 0.25:
                times.append(arrived)

    def run(self):
        while not self.ended.is_set():
            answer, at = self.client.get("/v1/cluster/capacity")
            if answer is not None:
                self.see(at, answer)
            self.ended.wait(self.interval)

    def stop(self):
        self.ended.set()
        self.join()
        self.client.close()


# Runs on a node. It asks the service with a new connection each time, as a
# new caller would, and keeps each answer's first and last time and count. An
# address that leads nowhere is given up after 250 ms, or the change would hide
# behind a request still waiting for it.
PROBER = r"""
import http.client, json, sys, threading, time
from urllib.parse import urlsplit
url, interval = urlsplit(sys.argv[1]), float(sys.argv[2])
seen, lock, going = {}, threading.Lock(), threading.Event()

def ask():
    connection = http.client.HTTPConnection(url.hostname, url.port, timeout=0.25)
    try:
        connection.request("GET", url.path)
        reply = connection.getresponse()
        body = reply.read(200).decode("utf-8", "replace").strip()
        return body if reply.status == 200 else "status %d" % reply.status
    except (OSError, http.client.HTTPException) as error:
        return "error " + type(error).__name__
    finally:
        connection.close()

def probe():
    while True:
        going.wait()
        answer = ask()
        at = time.time()
        with lock:
            if going.is_set():
                row = seen.setdefault(answer, [at, at, 0])
                row[1], row[2] = at, row[2] + 1
        time.sleep(interval)

threading.Thread(target=probe, daemon=True).start()
print("ready", flush=True)
for line in sys.stdin:
    command = line.strip()
    reply = None
    with lock:
        if command == "go":
            seen.clear()
            going.set()
        elif command == "pause":
            going.clear()
        elif command == "seen":
            reply = seen
        elif command == "clock":
            reply = time.time()
        text = json.dumps(reply)
    print(text, flush=True)
"""


def end_group(process):
    """End a command and whatever it started. macOS refuses the signal, rather
    than finding nobody, when the group has already exited."""
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(process.pid, signal.SIGTERM)


class ServiceProbe:
    """Asks the app's service from one node, and says when by our clock."""

    def __init__(self, shell, url):
        """`shell` is the command that runs another on the node; [] is here."""
        self.process = subprocess.Popen(
            [*shell, "python3", "-u", "-c", PROBER, url, str(POLL)], text=True,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            start_new_session=True)
        if self.process.stdout.readline().strip() != "ready":
            self.stop()
            raise VerdictError(f"the service probe never started: {shlex.join(shell) or 'here'}")
        self.offset = self.error = 0.0
        self.set_clock()

    def _do(self, command):
        try:
            self.process.stdin.write(command + "\n")
            self.process.stdin.flush()
            return json.loads(self.process.stdout.readline())
        except (OSError, ValueError) as error:
            raise VerdictError(f"the service probe stopped: {error}") from error

    def set_clock(self):
        """Learn the node's clock from the quickest of a few round trips,
        which bounds the error to half of it."""
        trips = []
        for _ in range(10):
            sent = time.monotonic()
            theirs = self._do("clock")
            back = time.monotonic()
            trips.append((back - sent, (sent + back) / 2 - theirs))
        trip, self.offset = min(trips)
        self.error = trip / 2

    def here(self, at):
        """The node's wall clock as this machine's monotonic one."""
        return at + self.offset

    def go(self):
        self.set_clock()
        self._do("go")

    def pause(self):
        self._do("pause")

    def seen(self):
        return {answer: [self.here(first), self.here(last), count]
                for answer, (first, last, count) in self._do("seen").items()}

    def stop(self):
        end_group(self.process)
        self.process.wait()
        self.process.stdin.close()
        self.process.stdout.close()


class Service:
    """The app's service, asked from every node of one cluster."""

    def __init__(self, probes):
        """`probes` is [(node, shell, url)]; none means it isn't timed."""
        self.probes = {}
        try:
            for name, shell, url in probes:
                self.probes[name] = ServiceProbe(shell, url)
        except VerdictError:
            self.stop()
            raise

    def go(self):
        for probe in self.probes.values():
            probe.go()

    def pause(self):
        for probe in self.probes.values():
            probe.pause()

    def settle(self, new, old):
        """Every node's answers, once each has heard from `new` and none from
        `old` for a second."""
        deadline = time.monotonic() + SETTLE_PATIENCE
        while True:
            seen = {name: probe.seen() for name, probe in self.probes.items()}
            now = time.monotonic()
            quiet = all(now - answers[old][1] > 1 for answers in seen.values() if old in answers)
            if (quiet and all(new in answers for answers in seen.values())) or now > deadline:
                self.pause()
                return seen
            time.sleep(0.1)

    def times(self, start, new, old):
        """What `timeline.service_of` makes of it, with the raw answers, or None."""
        if not self.probes:
            return None
        seen = self.settle(new, old)
        return {**timeline.service_of(seen, start, new, old),
                "clock_error_ms": round(max(probe.error for probe in self.probes.values()) * 1000, 1),
                "answers": {name: {answer: [round((first - start) * 1000, 1),
                                            round((last - start) * 1000, 1), count]
                                   for answer, (first, last, count) in answers.items()}
                            for name, answers in seen.items()}}

    def stop(self):
        for probe in self.probes.values():
            probe.stop()


@contextlib.contextmanager
def one_at_a_time(quiet, path=None, wait=True):
    """Hold this host's measuring lock: alone for a quiet run, and shared
    with other provisional runs otherwise."""
    with open(path or LOCK, "a", encoding="utf-8") as lock:
        kind = fcntl.LOCK_EX if quiet else fcntl.LOCK_SH
        try:
            fcntl.flock(lock, kind | fcntl.LOCK_NB)
        except BlockingIOError:
            if not wait:
                raise VerdictError("another measurement is running on this host") from None
            print("waiting: another measurement is running on this host", file=sys.stderr, flush=True)
            fcntl.flock(lock, kind)
        yield


class LogFollower(threading.Thread):
    """Bun's log lines about rollouts, stamped as they arrive."""

    def __init__(self, command):
        super().__init__(daemon=True)
        self.lines = []
        self.process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                        text=True, errors="replace", bufsize=1,
                                        start_new_session=True)

    def run(self):
        for line in self.process.stdout:
            if "scheduler: " in line:
                self.lines.append([time.monotonic(), line.rstrip("\n")])

    def stop(self):
        # The whole group: `limactl shell` leaves its ssh behind, holding the
        # pipe this thread reads.
        end_group(self.process)
        self.process.wait()
        self.join()
        self.process.stdout.close()


def _mine(rows, app, key):
    return [row for row in rows if row.get(key) == app and row.get("namespace", NAMESPACE) == NAMESPACE]


def read_rollouts(app):
    def read(answer):
        rows = _mine(answer, app, "app")
        return [rows[0]["fingerprint"], rows[0]["rolled_out"]] if rows else None
    return read


def read_status(app):
    def state(row):
        # The state says "stopping" until the whole deploy ends; the process
        # id goes when the process does.
        exited = row["state"] == "stopping" and row.get("pid", 0) is None
        return "exited" if exited else row["state"]
    return lambda answer: [{row["id"]: state(row) for row in _mine(answer, app, "app_name")}]


def read_operations(app):
    def read(answer):
        def ours(operations):
            return [row["id"] for row in operations
                    if any(target["name"] == app for target in row["targets"])]
        return [{**{name: True for name in ours(answer["history"])},
                 **{name: False for name in ours(answer["active_deploys"])}}]
    return read


def read_routes(app):
    def read(answer):
        return [{backend["instance_id"]: backend["healthy"]
                 for row in _mine(answer, app, "app_name") for backend in row["backends"]}]
    return read


# --- one Reliaburger cluster -----------------------------------------------

class Target:
    """What the edits need of a cluster: its API, its `relish` and its logs."""

    def __init__(self, relish, env, endpoint, token, ca_cert, direct, log_commands, probes=lambda _: []):
        """`probes` gives `Service` its probes, once the app's first deploy
        has given it an address."""
        self.relish, self.env = str(relish), {**env, "RELIABURGER_TOKEN": token}
        self.entry = Client(endpoint, token, ca_cert)
        self.direct, self.probes, self.service = direct, probes, Service([])
        # Followed for the cell's whole life: starting one takes a second
        # over SSH, and a line missed is a boundary missed.
        self.logs = [LogFollower(command) for command in log_commands]
        for follower in self.logs:
            follower.start()
        members = self.must("/v1/cluster/nodes")
        self.nodes = sorted(node["node_id"] for node in members)
        self.version = self.must("/v1/version")

    def must(self, path):
        return must(self.entry, path)

    def find_service(self):
        self.service = Service(self.probes(self))

    def close(self):
        self.service.stop()
        for follower in self.logs:
            follower.stop()
        self.entry.close()

    def node(self, name):
        """A client for one node: its own address, or through the entry's relay."""
        base = self.direct.get(name, f"{self.entry.base}/v1/nodes/{name}/relay")
        return Client(base, self.entry.token, self.entry.ca_cert)

    def home(self):
        """The node the app is placed on."""
        for row in self.must("/v1/diagnostics/apps"):
            if row["app"] == APP and row["namespace"] == NAMESPACE:
                return next(iter(row["placements"]), None)
        return None

    def run(self, *args):
        """Run relish; (when it started, when it ended, exit code, stamped lines)."""
        started = time.monotonic()
        process = subprocess.Popen([self.relish, *args], env=self.env, text=True,
                                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        lines = [[time.monotonic(), line.rstrip("\n")] for line in process.stdout]
        code = process.wait()
        return started, time.monotonic(), code, lines


def told_why(lines):
    """When the first line that gives the failed check as the reason arrived."""
    why = re.compile(r"health check|probe failed|answered 404|\b404\b", re.I)
    return next((at for at, line in lines if why.search(line)), None)


class Watch:
    """Every watcher one edit needs, started before it and stopped after it."""

    def __init__(self, target, home):
        self.home = home
        self.rollouts = Watcher(target.entry.another(), "/v1/diagnostics/rollouts", read_rollouts(APP))
        self.status = Watcher(target.node(home), "/v1/status", read_status(APP))
        self.operations = Watcher(target.node(home), "/v1/deploys/operations", read_operations(APP))
        self.routes = {name: Watcher(target.node(name), "/v1/resolve", read_routes(APP))
                       for name in target.nodes}
        self.arrivals = Arrivals(target.entry.another())
        self.logs = target.logs
        self.watchers = [self.rollouts, self.status, self.operations, *self.routes.values()]
        for thread in (*self.watchers, self.arrivals):
            thread.start()
        for watcher in self.watchers:
            if not watcher.until(bool, 10):
                self.stop()
                raise VerdictError(f"{watcher.client.base}{watcher.path} never answered")

    def stop(self):
        for thread in (*self.watchers, self.arrivals):
            thread.stop()

    def samples(self, started, ended):
        return {
            "start": started, "verdict": ended, "node": self.home,
            "rollouts": self.rollouts.rows, "status": self.status.rows,
            "operations": self.operations.rows, "reports": self.arrivals.seen,
            "resolve": {name: watcher.rows for name, watcher in self.routes.items()},
            "log": sorted(line for follower in self.logs for line in follower.lines
                          if line[0] >= started),
        }


def relative(samples):
    """The same samples in milliseconds from the edit, for the record."""
    start = samples["start"]

    def ms(at):
        return round((at - start) * 1000, 1)

    def rows(values):
        return [[ms(at), *seen] for at, *seen in values]

    return {
        "verdict": ms(samples["verdict"]), "node": samples["node"],
        "rollouts": rows(samples["rollouts"]), "status": rows(samples["status"]),
        "operations": rows(samples["operations"][1:]), "log": rows(samples["log"]),
        "reports": {node: [ms(at) for at in times] for node, times in samples["reports"].items()},
        "resolve": {node: rows(values) for node, values in samples["resolve"].items()},
    }


def after_build(lines):
    """Seconds `relish apply --build -o json` spent after its build."""
    # The progress lines on stderr come in the same stream as the answer,
    # which starts with a line of its own.
    printed = [line for _, line in lines]
    text = "\n".join(printed)
    try:
        answer, _ = json.JSONDecoder().raw_decode("\n".join(printed[printed.index("{"):]))
        took = {stage["stage"]: stage["took_ms"] for stage in answer["data"]["stages"]["took"]}
        return (took["apply"] + took["wait"]) / 1000
    except (ValueError, KeyError) as error:
        raise VerdictError(f"relish apply --build gave no stages: {text[-500:]}") from error


class Edits:
    """Edits one app on one cluster and times each verdict."""

    def __init__(self, target, work, manifest, pauses, build=None):
        self.target, self.file = target, Path(work) / "app.toml"
        self.manifest, self.pauses, self.build = manifest, pauses, build
        self.number = 0

    def write(self, **changes):
        self.number += 1
        if self.build:
            (Path(self.build) / "page").write_text(f"edit {self.number}\n")
        self.file.write_text(self.manifest(str(self.number), **changes))

    def apply(self):
        """Apply, building first if this cell does; (start, applied from, end, code, lines)."""
        flags = ["--build"] if self.build else []
        started, ended, code, lines = self.target.run(
            "apply", str(self.file), *flags, "--wait", "-o", "json")
        begun = ended - after_build(lines) if self.build and code == 0 else started
        return started, begun, ended, code, lines

    def good(self):
        *times, code, lines = self.apply()
        if code != 0:
            raise VerdictError(f"relish apply --wait exited {code}: {lines[-20:]}")
        return times

    def one(self, watched):
        pause = self.pauses.uniform(0, MAX_PAUSE)
        time.sleep(pause)
        load = os.getloadavg()[0]
        self.write()
        if not watched:
            started, _, ended = self.good()
            return {"seconds": ended - started, "load": load}
        watch = Watch(self.target, self.target.home())
        self.target.service.go()
        try:
            started, begun, ended = self.good()
            time.sleep(LOG_GRACE)
            service = self.target.service.times(started, str(self.number), str(self.number - 1))
        finally:
            watch.stop()
        samples = watch.samples(begun, ended)
        stages = timeline.stages_of(timeline.marks_from(samples))
        if self.build:
            stages.insert(0, {"name": "build", "seconds": begun - started, "waits": []})
        return {"seconds": ended - started, "pause": pause, "load": load, "stages": stages,
                "style": timeline.style_of(timeline.marks_from(samples)),
                "service": service, "samples": relative(samples),
                "failed_polls": sum(watcher.failures for watcher in watch.watchers)}

    def wrong_health(self):
        """Apply a health path the app answers with 404, as a person reads it."""
        time.sleep(self.pauses.uniform(0, MAX_PAUSE))
        self.write(wrong_health=True)
        watch = Watch(self.target, self.target.home())
        try:
            started, ended, code, lines = self.target.run("apply", str(self.file), "--wait")
        finally:
            watch.stop()
        samples = watch.samples(started, ended)
        # The node's status doesn't show a rollout's own probes, but the
        # rollout probes the new instance as soon as it runs, which is within
        # 100 ms of the status saying "starting".
        failed, told = timeline.marks_from(samples)["new_started"], told_why(lines)
        self.write()
        self.good()
        return {"exit": code, "seconds": ended - started,
                "first_failed_probe": None if failed is None else failed - started,
                "told_after": None if None in (failed, told) else told - failed,
                "samples": relative(samples), "lines": [[round(at - started, 3), line] for at, line in lines]}


def note_load(cell, load):
    low, high = cell.get("load", (load, load))
    cell["load"] = [min(low, load), max(high, load)]


def measure(target, cells, *cell):
    """Add one cell of the matrix to `cells`. It's added before it's filled,
    so a run that fails keeps what it had."""
    try:
        _measure(target, cells, *cell)
    finally:
        target.close()


def _measure(target, cells, work, title, manifest, options, build=None):
    edits = Edits(target, work, manifest, random.Random(options.seed), build)
    edits.write()
    edits.good()
    target.find_service()
    cell = {"title": title, "nodes": len(target.nodes), "version": target.version,
            "edits": [], "refused": [], "unobserved": [], "wrong_health": []}
    cells.append(cell)
    note_load(cell, os.getloadavg()[0])
    for number in range(options.edits):
        try:
            edit = edits.one(watched=True)
        except timeline.TimelineError as error:
            # Kept and counted: a dropped edit would flatter the numbers.
            cell["refused"].append(f"edit {number + 1}: {error}")
            continue
        note_load(cell, edit["load"])
        cell["edits"].append(edit)
        print(f"{title}: edit {number + 1}/{options.edits} {edit['seconds']:.2f} s "
              f"(load {edit['load']:.1f})", file=sys.stderr, flush=True)
    for _ in range(options.unobserved):
        edit = edits.one(watched=False)
        note_load(cell, edit["load"])
        cell["unobserved"].append(edit["seconds"])
    for _ in range(options.wrong_health):
        cell["wrong_health"].append(edits.wrong_health())


# --- the runs ---------------------------------------------------------------

def run_process(options, work, cells):
    from cluster import LocalCluster

    binaries = {name: Path(getattr(options, name)).resolve() for name in ("bun", "relish", "testapp")}
    for nodes in options.nodes:
        directory = Path(work) / f"process-{nodes}"
        directory.mkdir()
        cluster = LocalCluster(directory, nodes, options.port_base, binaries)
        port = cluster.substitutions["@APP_PORT@"]
        try:
            cluster.start()
            target = Target(
                binaries["relish"], cluster.base_env(), cluster.api(cluster.names[0]),
                cluster.admin_token, None, {name: cluster.api(name) for name in cluster.names},
                [["tail", "-n", "0", "-F", str(directory / name / "bun.log")] for name in cluster.names],
                # No service address without eBPF: the app's own port stands in.
                lambda _, port=port: [("the app's port", [], f"http://127.0.0.1:{port}/env/EDIT")])
            measure(
                target, cells, directory, f"process runtime, {nodes} node{'s' if nodes > 1 else ''}",
                lambda edit, **changes: process_manifest(binaries["testapp"], port, edit, **changes),
                options)
        finally:
            cluster.stop()
    return [
        "`[security] require_mtls = false`: plaintext loopback nodes with no node certificates",
        "`[process_workloads] mount_isolation = false` and an `allowed_binaries` list",
        "`[images] registry_port = 0`",
        "`[testing]` allows workload faults (none is injected)",
    ]


def build_context(work):
    """A build that only adds a page, so it times the pipeline, not a compiler."""
    context = Path(work) / "context"
    context.mkdir()
    (context / "Dockerfile").write_text(f"FROM {IMAGE}\nCOPY page /page\n")
    return context


def service_probes(shells):
    """Ask the service's address from each node (a shell command each)."""
    def probes(target):
        vip = target.must(f"/v1/resolve/{APP}")["vip"]
        return [(f"node {number}", shell, f"http://{vip}:{CONTAINER_PORT}/index.html")
                for number, shell in enumerate(shells, 1)]
    return probes


def run_runc(options, work, cells):
    for nodes in options.nodes if not options.endpoint else [None]:
        directory = Path(work) / f"runc-{nodes or 'attached'}"
        directory.mkdir()
        if options.endpoint:
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith("RELIABURGER_")}
            env.update(RELIABURGER_HOME=str(directory / "home"), RELIABURGER_ENDPOINT=options.endpoint)
            if options.ca_cert:
                env["RELIABURGER_CA_CERT"] = str(Path(options.ca_cert).resolve())
            target = Target(options.relish, env, options.endpoint,
                            Path(options.token_file).read_text().strip(), options.ca_cert, {},
                            [shlex.split(command) for command in options.node_log],
                            service_probes([shlex.split(shell) for shell in options.node_shell]))
        else:
            import instance
            from rb_lab_cluster import LinuxLabCluster, lab_instance, lab_prefix

            cluster = LinuxLabCluster(directory, nodes)
            cluster.start()
            machines = instance.rb_lab_vms(lab_instance(), lab_prefix())[:nodes]
            target = Target(cluster.binaries["relish"], cluster.base_env(), cluster.endpoint,
                            cluster.admin_token, cluster.ca_cert, {},
                            [["limactl", "shell", machine, "sudo", "journalctl", "-fu",
                              "reliaburger.service", "-n0", "-o", "short-unix"] for machine in machines],
                            service_probes([["limactl", "shell", "--workdir", "/", machine, "sudo"]
                                            for machine in machines]))
        count = len(target.nodes)
        build = build_context(directory) if options.build else None
        image = f"{APP}:dev" if build else IMAGE
        measure(
            target, cells, directory,
            f"runc, {count} node{'s' if count > 1 else ''}{', with relish build' if build else ''}",
            lambda edit, **changes: container_manifest(image, edit, build=build, **changes),
            options, build)
    return ["whatever the attached cluster's own configuration sets" if options.endpoint else
            "`[testing]` allows workload faults on the lab's nodes (none is injected)"]


K3S_EDIT = r"""
set -eu
k3s kubectl version --client >/dev/null
cat >/tmp/verdict.yaml <<'MANIFEST'
@MANIFEST@
MANIFEST
echo "T start $(date +%s%N)"
k3s kubectl apply -f /tmp/verdict.yaml >/dev/null
echo "T applied $(date +%s%N)"
code=0
k3s kubectl rollout status deployment/verdict --timeout=@TIMEOUT@s || code=$?
echo "T done $(date +%s%N) $code"
"""


def read_k3s_times(output):
    """Seconds for the apply and the whole loop, by the guest's clock, and the exit code."""
    marks = {}
    for line in output.splitlines():
        fields = line.split()
        if len(fields) >= 3 and fields[0] == "T":
            marks[fields[1]] = [int(field) for field in fields[2:]]
    for name in ("start", "applied", "done"):
        if name not in marks:
            raise VerdictError(f"the guest printed no {name!r} time: {output[-2000:]}")
    start = marks["start"][0]
    return {"start": start / 1e9, "apply": (marks["applied"][0] - start) / 1e9, "seconds": (marks["done"][0] - start) / 1e9,
            "exit": marks["done"][1]}


def k3s_shells(options, nodes):
    """The command that runs another on each node, the server's first."""
    others = options.node_shell
    if not others and options.guest == K3S_GUEST:
        others = [K3S_GUEST.replace("-1", f"-{number}") for number in range(2, nodes + 1)]
    if len(others) != nodes - 1:
        raise VerdictError(f"{nodes} nodes need {nodes - 1} --node-shell, one for each after the server")
    return [shlex.split(shell) for shell in (options.guest, *others)]


def run_k3s(options, _work, cells):
    pauses = random.Random(options.seed)
    guest = shlex.split(options.guest)

    def edit(number, timeout=VERDICT_TIMEOUT, wrong_health=False):
        script = K3S_EDIT.replace("@MANIFEST@", k3s_manifest(IMAGE, str(number), wrong_health))
        done = subprocess.run([*guest, "sh"], input=script.replace("@TIMEOUT@", str(timeout)),
                              capture_output=True, text=True, timeout=timeout + 120, check=False)
        return {"value": str(number), **read_k3s_times(done.stdout + done.stderr),
                "lines": [line for line in (done.stdout + done.stderr).splitlines()
                          if not line.startswith("T ")]}

    nodes = options.nodes[0]
    cell = {"title": f"k3s, {nodes} node{'s' if nodes > 1 else ''}", "nodes": nodes,
            "version": subprocess.run([*guest, "k3s", "--version"], capture_output=True, text=True,
                                      check=False).stdout.splitlines()[:1],
            "edits": [], "refused": [], "unobserved": [], "wrong_health": []}
    cells.append(cell)
    note_load(cell, os.getloadavg()[0])
    edit(0)
    address = subprocess.run(
        [*guest, "k3s", "kubectl", "get", "service", APP, "-o", "jsonpath={.spec.clusterIP}"],
        capture_output=True, text=True, check=True).stdout.strip()
    service = Service([(f"node {number}", shell, f"http://{address}:{CONTAINER_PORT}/index.html")
                       for number, shell in enumerate(k3s_shells(options, nodes), 1)])
    try:
        _k3s_edits(options, cell, edit, pauses, service)
    finally:
        service.stop()
    return []


def _k3s_edits(options, cell, edit, pauses, service):
    for number in range(1, options.edits + 1):
        time.sleep(pauses.uniform(0, MAX_PAUSE))
        service.go()
        timed = edit(number)
        if timed["exit"] != 0:
            raise VerdictError(f"kubectl rollout status exited {timed['exit']}: {timed['lines']}")
        load = os.getloadavg()[0]
        note_load(cell, load)
        # The edit was timed on the first node, whose probe knows its clock.
        start = service.probes["node 1"].here(timed["start"])
        times = service.times(start, timed["value"], str(number - 1))
        cell["edits"].append({"seconds": timed["seconds"], "load": load, "service": times, "stages": [
            {"name": "kubectl apply", "seconds": timed["apply"], "waits": []},
            {"name": "kubectl rollout status", "seconds": timed["seconds"] - timed["apply"],
             "waits": []}]})
        print(f"{cell['title']}: edit {number}/{options.edits} {timed['seconds']:.2f} s",
              file=sys.stderr, flush=True)
    for number in range(options.wrong_health):
        # Longer than the Deployment's own 600 s progress deadline, which is
        # what ends the wait.
        timed = edit(f"wrong-{number}", timeout=700, wrong_health=True)
        cell["wrong_health"].append({
            "exit": timed["exit"], "seconds": timed["seconds"], "first_failed_probe": None,
            "told_after": None, "lines": [[None, line] for line in timed["lines"]]})
        edit(f"right-{number}")


RUNNERS = {"process": run_process, "runc": run_runc, "k3s": run_k3s}


# --- the record --------------------------------------------------------------

def host():
    def ask(*command):
        done = subprocess.run(command, capture_output=True, text=True, check=False)
        return done.stdout.strip()

    model = ask("sysctl", "-n", "machdep.cpu.brand_string") if sys.platform == "darwin" else \
        platform.machine()
    return {"model": model, "cpus": os.cpu_count(), "system": platform.platform()}


def merge(runs):
    """Runs of the same cells as one run, each cell over all their clusters.

    The placement poll and the leader's tick both take 2 s, so how far apart
    they fall is settled when a cluster boots and stays that way: twenty
    edits on one cluster measure one alignment.
    """
    first = runs[0]
    for run in runs[1:]:
        for key in ("commit", "host", "settings"):
            if run[key] != first[key]:
                raise VerdictError(f"these runs can't be merged: different {key}")
    cells = {}
    for run in runs:
        for cell in run["cells"]:
            cells.setdefault(cell["title"], []).append(cell)
    merged = []
    for title, same in cells.items():
        if any(cell.get("version") != same[0].get("version") for cell in same):
            raise VerdictError(f"these runs can't be merged: different versions in {title}")
        lists = {key: [value for cell in same for value in cell[key]]
                 for key in ("edits", "refused", "unobserved", "wrong_health")}
        merged.append({**same[0], **lists, "title": f"{title}, over {len(same)} clusters",
                       "load": [min(cell["load"][0] for cell in same),
                                max(cell["load"][1] for cell in same)]})
    stopped = "; ".join(run["stopped_early"] for run in runs if run.get("stopped_early"))
    return [{**first, "provisional": any(run["provisional"] for run in runs),
             "stopped_early": stopped or None, "cells": merged}]


def render(runs):
    parts = []
    for run in runs:
        lines = []
        if run["provisional"]:
            lines += ["**Provisional: other work was running on the host.**", ""]
        if run.get("stopped_early"):
            lines += [f"**Stopped early: {run['stopped_early']}**", ""]
        lines += [f"Script at `{run['commit']}`, on {run['host']['model']} with {run['host']['cpus']} "
                  "cores. Settings changed from their defaults: "
                  + ("; ".join(run["settings"]) or "none") + ".", ""]
        for cell in run["cells"]:
            version = cell.get("version")
            if isinstance(version, dict):
                lines += [f"Bun {version['version']} at `{version['commit'][:12]}`.", ""]
            lines += [timeline.render_cell(cell["title"], timeline.summarise_cell(cell["edits"])),
                      f"The host had a load average {cell['load'][0]:.1f} to "
                      f"{cell['load'][1]:.1f}.", ""]
            if cell["refused"]:
                lines += [f"Edits that couldn't be split, left out above: {len(cell['refused'])}.", ""]
            alone = timeline.summarise(cell["unobserved"])
            if alone:
                lines += [f"Without the watchers: {alone['n']} edits, median {alone['median']:.2f} s, "
                          f"range {alone['min']:.2f} to {alone['max']:.2f} s.", ""]
            for bad in cell["wrong_health"]:
                told = "never said why" if bad["told_after"] is None else \
                    f"said why {bad['told_after']:.2f} s after the first failed probe"
                lines += [f"- Wrong health path: {told}; exit {bad['exit']} after "
                          f"{bad['seconds']:.2f} s."]
            lines.append("")
        parts.append("\n".join(lines))
    return "\n".join(parts)


def commit():
    done = subprocess.run(["git", "-C", str(ROOT), "describe", "--always", "--dirty", "--abbrev=12",
                           "--exclude", "*"], capture_output=True, text=True, check=False)
    return done.stdout.strip()


def parse(argv):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    release = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "release"

    def common(name, wrong_health=3):
        sub = commands.add_parser(name)
        sub.add_argument("--out", required=True, type=Path, help="where the JSON and Markdown go")
        sub.add_argument("--nodes", default=[1, 3], type=lambda text: [int(n) for n in text.split(",")])
        sub.add_argument("--edits", type=int, default=20, help="watched edits in each cell")
        sub.add_argument("--unobserved", type=int, default=5,
                         help="edits with no watchers, to show what watching costs")
        sub.add_argument("--wrong-health", type=int, default=wrong_health)
        sub.add_argument("--seed", type=int, default=3373, help="for the pauses between edits")
        sub.add_argument("--quiet-host", dest="provisional", action="store_false",
                         help="nothing else runs here: the numbers aren't provisional. Waits for any "
                              "other run of this script on the host to end")
        return sub

    process = common("process")
    for name in ("bun", "relish", "testapp"):
        process.add_argument(f"--{name}", default=release / name)
    process.add_argument("--port-base", type=int, default=33730)
    runc = common("runc")
    runc.add_argument("--build", action="store_true", 
                      help="change a page of the image, and time `relish apply --build --wait`")
    runc.add_argument("--relish", default=release / "relish")
    runc.add_argument("--endpoint", help="an existing cluster's API, instead of the lab")
    runc.add_argument("--token-file")
    runc.add_argument("--ca-cert")
    runc.add_argument("--node-log", action="append", default=[],
                      help="a command that follows one node's Bun log, with `-o short-unix` if "
                           "it's journalctl; repeat for each node")
    runc.add_argument("--node-shell", action="append", default=[],
                      help="a command that runs another on one node, to ask the service from there; "
                           "repeat for each node. Without it an attached cluster's service isn't timed")
    k3s = common("k3s", wrong_health=1)
    k3s.add_argument("--node-shell", action="append", default=[],
                     help="like --guest, for each node after the server; the gym's lab needs none")
    k3s.add_argument("--guest", default=K3S_GUEST,
                     help="the command that runs another as root on the server VM")
    report = commands.add_parser("report")
    report.add_argument("--merge", action="store_true",
                        help="one table for each cell, over every file's cluster")
    report.add_argument("files", nargs="+", type=Path)
    return parser.parse_args(argv)


def main(argv):
    options = parse(argv)
    if options.command == "report":
        runs = [json.loads(path.read_text()) for path in options.files]
        print(render(merge(runs) if options.merge else runs))
        return 0
    if options.command == "runc" and options.endpoint and not options.token_file:
        raise VerdictError("--endpoint needs --token-file")
    options.out.mkdir(parents=True, exist_ok=True)
    started, script_commit = datetime.now(timezone.utc), commit()
    cells, settings, stopped = [], [], None
    try:
        with one_at_a_time(quiet=not options.provisional), \
                tempfile.TemporaryDirectory(prefix="rb-verdict-") as work:
            settings = RUNNERS[options.command](options, work, cells)
    except (Exception, KeyboardInterrupt) as error:
        stopped = str(error) or type(error).__name__
        raise
    finally:
        record(options, started, script_commit, settings, cells, stopped)
    return 0


def record(options, started, script_commit, settings, cells, stopped):
    run = {"schema": 1, "kind": options.command, "started": started.isoformat(timespec="seconds"),
           "provisional": options.provisional, "commit": script_commit, "host": host(),
           "settings": settings, "poll_seconds": POLL, "seed": options.seed,
           "stopped_early": stopped, "cells": cells}
    name = f"{options.command}-{started:%Y%m%dT%H%M%SZ}"
    (options.out / f"{name}.json").write_text(json.dumps(run) + "\n")
    text = render([run])
    (options.out / f"{name}.md").write_text(text)
    print(text)


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except VerdictError as error:
        sys.exit(f"edit-to-verdict: {error}")
