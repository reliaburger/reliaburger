#!/usr/bin/env python3
"""The soak's controller (stdlib only): the controllers soak feature's app
(sustained/features/controller.sh, soak_features/controller.py; the soak
coverage plan's chunk O, #2646).

It runs as a host `script` app, soak-controller in namespace soak-ctl, on
whichever node the cluster places it, and uses nothing but the contract in
the manual's "Writing a controller": a deployer token scoped to soak-ctl,
named soak-controller, and the documented calls. It keeps the app soak-owned
at the replica count the harness writes to every node, applying it with
`owner = "soak-controller"`:

- it follows GET /v1/events?follow=true, and any event about soak-ctl
  wakes it; a stream that drops, or carries nothing (not even Bun's
  keep-alive) for STREAM_IDLE seconds, is opened again, a second later at
  first;
- every CHECK_EVERY seconds, or when woken, it reads GET /v1/diagnostics/apps
  and applies soak-owned (POST /v1/apply) unless the cluster already wants
  the count, owned by soak-controller.

Its directory (SOAK_CONTROLLER_DIR, /var/lib/reliaburger/soak-controller)
holds what the harness gives it: `token`, `ca.pem`, `node-name` (the name in
the node's API certificate) and `replicas`. It writes `log.jsonl` there, one
JSON object a line: stream-open, stream-closed, applied, converged, error,
waiting and, every ALIVE_EVERY seconds, alive (with whether the stream is
open). Each line carries the time, the process and a sequence number. The
file is rotated to log.jsonl.1 past LOG_LIMIT bytes.
"""
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import ssl
import sys
import threading
import time
import urllib.parse

NAME = "soak-controller"
NAMESPACE = "soak-ctl"
APP = "soak-owned"
CHECK_EVERY = 5
ALIVE_EVERY = 60
LOG_LIMIT = 4 * 1024 * 1024
REQUEST_TIMEOUT = 30
# Bun sends a keep-alive comment on the stream every 15 s, so a stream
# silent for three of them is dead (its node went without closing it), not
# quiet, and is opened again (#3220).
STREAM_IDLE = 45
BUSYBOX = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"


def manifest(replicas):
    """soak-owned at REPLICAS, claimed by this controller."""
    return f"""[app.{APP}]
namespace = "{NAMESPACE}"
owner = "{NAME}"
image = "{BUSYBOX}"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 5; done"]
replicas = {int(replicas)}
memory = "2Mi-16Mi"
"""


class Log:
    """log.jsonl: whole lines, flushed one at a time, rotated past a limit."""

    def __init__(self, path, limit=LOG_LIMIT):
        self.path = Path(path)
        self.limit = limit
        self.lock = threading.Lock()
        self.seq = 0

    def write(self, kind, **fields):
        with self.lock:
            self.seq += 1
            record = dict(ts=round(time.time(), 3), pid=os.getpid(), seq=self.seq, kind=kind, **fields)
            try:
                if self.path.exists() and self.path.stat().st_size > self.limit:
                    os.replace(self.path, str(self.path) + ".1")
                with open(self.path, "a") as log:
                    log.write(json.dumps(record, sort_keys=True) + "\n")
            except OSError as error:
                print(f"soak-controller: can't write {self.path}: {error}", file=sys.stderr, flush=True)


class NodeConnection(http.client.HTTPSConnection):
    """HTTPS to ADDRESS, checking the certificate against NAME: the node's API
    certificate names the node, not 127.0.0.1."""

    def __init__(self, address, port, name, context, timeout):
        super().__init__(address, port, context=context, timeout=timeout)
        self.certificate_name = name
        self.tls = context

    def connect(self):
        raw = socket.create_connection((self.host, self.port), self.timeout)
        self.sock = self.tls.wrap_socket(raw, server_hostname=self.certificate_name)


class Api:
    """The node's API: ENDPOINT (https://127.0.0.1:9117 by default) and the
    files the harness wrote."""

    def __init__(self, directory, endpoint):
        self.directory = Path(directory)
        self.endpoint = urllib.parse.urlsplit(endpoint)

    def ready(self):
        return (self.directory / "token").exists() and (
            self.endpoint.scheme == "http" or (self.directory / "ca.pem").exists())

    def token(self):
        return (self.directory / "token").read_text().strip()

    def connection(self, timeout):
        host, port = self.endpoint.hostname, self.endpoint.port
        if self.endpoint.scheme == "http":
            return http.client.HTTPConnection(host, port or 80, timeout=timeout)
        context = ssl.create_default_context(cafile=str(self.directory / "ca.pem"))
        name = (self.directory / "node-name").read_text().strip()
        return NodeConnection(host, port or 9117, name, context, timeout)

    def request(self, method, path, body=None, timeout=REQUEST_TIMEOUT):
        """(status, body text)."""
        connection = self.connection(timeout)
        try:
            connection.request(method, path, body=body.encode() if body is not None else None,
                               headers={"Authorization": f"Bearer {self.token()}"})
            response = connection.getresponse()
            return response.status, response.read().decode(errors="replace")
        finally:
            connection.close()

    def stream(self, timeout=STREAM_IDLE):
        """An open GET /v1/events?follow=true: (connection, response, socket).
        The socket is the one the response reads from: http.client hands it
        to a response that ends at close and drops its own reference."""
        connection = self.connection(timeout)
        connection.request("GET", "/v1/events?follow=true", headers={
            "Authorization": f"Bearer {self.token()}", "Accept": "text/event-stream"})
        sock = connection.sock
        return connection, connection.getresponse(), sock


def apply_outcome(status, text):
    """(ok, detail) for a POST /v1/apply answer: the outcome is the last event."""
    if status != 200:
        return False, f"{status}: {text.strip()[:300]}"
    last = None
    for line in text.splitlines():
        if line.startswith("data:"):
            try:
                last = json.loads(line[5:].strip())
            except ValueError:
                continue
    if isinstance(last, dict) and last.get("type") == "Complete":
        return True, f"created {last.get('created')}"
    message = last.get("message") if isinstance(last, dict) else None
    return False, message or "the apply stream ended without a Complete event"


class Controller:
    def __init__(self, directory, endpoint, log):
        self.directory = Path(directory)
        self.api = Api(directory, endpoint)
        self.log = log
        self.wake = threading.Event()
        self.stop = threading.Event()
        self.stream_open = False
        self.events = 0
        self.converged = None
        self.stream_idle = STREAM_IDLE
        # The open stream's socket, so shutdown can end a read that's
        # waiting on a silent node.
        self.stream_socket = None
        self.connection_lock = threading.Lock()

    def want(self):
        try:
            value = int((self.directory / "replicas").read_text().strip())
        except (OSError, ValueError):
            return None
        return value if 0 <= value <= 10 else None

    def follow(self):
        """The event stream, opened again whenever it drops, until stopped."""
        backoff = 1
        while not self.stop.is_set():
            if not self.api.ready():
                self.stop.wait(2)
                continue
            connection = response = None
            try:
                connection, response, sock = self.api.stream(self.stream_idle)
                with self.connection_lock:
                    self.stream_socket = sock
                if self.stop.is_set():
                    break
                if response.status != 200:
                    raise OSError(f"status {response.status}")
                self.stream_open = True
                backoff = 1
                self.log.write("stream-open")
                self.wake.set()
                reason = "the server closed it"
                while not self.stop.is_set():
                    line = response.fp.readline()
                    if not line:
                        break
                    if not line.startswith(b"data:"):
                        continue
                    self.events += 1
                    try:
                        event = json.loads(line[5:])
                    except ValueError:
                        continue
                    if isinstance(event, dict) and event.get("namespace") == NAMESPACE:
                        self.wake.set()
            except (OSError, http.client.HTTPException, ssl.SSLError) as error:
                reason = f"{type(error).__name__}: {error}"
            finally:
                with self.connection_lock:
                    self.stream_socket = None
                if response is not None:
                    response.close()
                if connection is not None:
                    connection.close()
            if self.stream_open:
                self.stream_open = False
                self.log.write("stream-closed", reason=reason)
            self.stop.wait(backoff)
            backoff = min(backoff * 2, 5)

    def reconcile(self):
        want = self.want()
        if want is None or not self.api.ready():
            return
        status, text = self.api.request("GET", "/v1/diagnostics/apps")
        if status != 200:
            self.log.write("error", detail=f"GET /v1/diagnostics/apps answered {status}: {text.strip()[:200]}")
            return
        mine = [app for app in json.loads(text) if app.get("app") == APP and app.get("namespace") == NAMESPACE]
        current = mine[0] if mine else None
        if current and current.get("desired_replicas") == want and current.get("owner") == NAME:
            if self.converged != want:
                self.converged = want
                self.log.write("converged", want=want)
            return
        self.converged = None
        ok, detail = apply_outcome(*self.api.request("POST", "/v1/apply", manifest(want), timeout=120))
        self.log.write("applied" if ok else "error", want=want, detail=detail,
                       was=current.get("desired_replicas") if current else None,
                       owner=current.get("owner") if current else None)

    def shutdown(self):
        """Stop: run() returns once the stream thread has ended, so
        "stopped" is the last line either writes."""
        self.stop.set()
        self.wake.set()
        with self.connection_lock:
            sock = self.stream_socket
        if sock is not None:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def run(self, check_every=CHECK_EVERY, alive_every=ALIVE_EVERY):
        stream = threading.Thread(target=self.follow, daemon=True)
        stream.start()
        self.log.write("started", node=self.node_name())
        waited = False
        next_alive = time.monotonic()
        while not self.stop.is_set():
            if not self.api.ready() and not waited:
                waited = True
                self.log.write("waiting", detail="no token yet")
            try:
                self.reconcile()
            except (OSError, ValueError, http.client.HTTPException, ssl.SSLError) as error:
                self.log.write("error", detail=f"{type(error).__name__}: {error}")
            if time.monotonic() >= next_alive:
                next_alive = time.monotonic() + alive_every
                self.log.write("alive", stream=self.stream_open, events=self.events)
            self.wake.wait(check_every)
            self.wake.clear()
        stream.join(self.stream_idle + REQUEST_TIMEOUT)
        self.log.write("stopped")

    def node_name(self):
        try:
            return (self.directory / "node-name").read_text().strip()
        except OSError:
            return None


def main():
    directory = os.environ.get("SOAK_CONTROLLER_DIR", "/var/lib/reliaburger/soak-controller")
    endpoint = os.environ.get("SOAK_CONTROLLER_ENDPOINT", "https://127.0.0.1:9117")
    controller = Controller(directory, endpoint, Log(Path(directory) / "log.jsonl"))
    for signum in (signal.SIGTERM, signal.SIGINT):
        signal.signal(signum, lambda *_: controller.shutdown())
    controller.run(float(os.environ.get("SOAK_CONTROLLER_CHECK_EVERY", CHECK_EVERY)),
                   float(os.environ.get("SOAK_CONTROLLER_ALIVE_EVERY", ALIVE_EVERY)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
