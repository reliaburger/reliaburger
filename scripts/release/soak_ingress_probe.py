#!/usr/bin/env python3
"""The soak's ingress probe (stdlib only): traffic through node 1's ingress
from the host, for the ingress soak feature (sustained/features/ingress.sh,
soak_features/ingress.py; the soak coverage plan's chunk D, #2646).

One process on the Mac, beside the harness, with three threads:

- a WebSocket to podinfo's /ws/echo on ws.soak.localhost: a counter a
  second, each echo checked in order; a socket that echoes nothing for
  --echo-timeout seconds is a hang, and is closed and reconnected;
- GET / on bg.soak.localhost, every second, or every 200 ms while the
  harness switches soak-bluegreen (the file fast-until holds an epoch);
  each answer is the version that served it;
- every --stream-every seconds, podinfo's /chunked/N on ws.soak.localhost,
  which sends its headers and then waits N seconds for the body.

It writes only to its directory: events.jsonl (each disruption, version
change, reconnect and stream, never one line per request), status.json
(counters, every --status-every seconds), pid.json, and its own log on
stderr. Each event carries the fault window open at that moment, the
seconds since the last one closed, and whether the checker has seen the
ingress host forward cut, all read from the soak's state.json, so the
checker can excuse what a fault explains.

It stops on SIGTERM, when the harness process (--parent) has gone, or after
--max-seconds, whichever is first, so a harness that dies can't leave it
running. Memory is bounded: no per-request history, and events.jsonl stops
growing at EVENT_LIMIT_BYTES (counted as dropped).

Subcommands:
  run --dir D --port P --evidence E --parent PID [...]   the probe itself
  alive --dir D                exit 0 when D's probe is running
  stop --dir D                 SIGTERM D's probe by its PID, SIGKILL after 10 s
  drain --dir D --out SNAPSHOT [--harness PID]
                               copy the events and actions not yet drained,
                               and the status, into the snapshot
  action --dir D --kind K --id I --start T --end T --outcome O [--from V]
         [--to V] [--direction forward|rollback] [--bad V] [--detail TEXT]
                               record one harness action (a roll, a switch)
  version --dir D              print the blue-green version the probe sees
  wait-version --dir D (--is V | --not V) [--stable S] [--timeout S]
                               wait until the version matches for S seconds
                               and print it; exit 1 on timeout
"""
import argparse
import base64
import collections
import hashlib
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
EVENT_LIMIT_BYTES = 16 * 1024 * 1024
MAX_MESSAGE_BYTES = 1024 * 1024
STATE_CACHE_SECONDS = 1.0
# While the WebSocket can't connect, a `down` event this often, so a check
# sees an outage that hasn't ended yet.
DOWN_EVERY = 30
# A run of failed blue-green requests is one event, split this often.
FAILURE_CHUNK = 30
BG_PREFIX = "soak-bluegreen "


class ProtocolError(Exception):
    """The other end broke the WebSocket or HTTP protocol."""


# --- events and counters ------------------------------------------------------

class Recorder:
    """events.jsonl and the counters status.json shows, shared by the threads."""

    def __init__(self, directory, evidence, port):
        self.directory = Path(directory)
        self.evidence = Path(evidence) if evidence else None
        self.port = port
        self.lock = threading.Lock()
        path = self.directory / "events.jsonl"
        self.events = open(path, "a")
        self.size = path.stat().st_size
        self.written = 0
        self.dropped = 0
        self.counters = {"ws": {}, "bg": {}, "stream": {}}
        self.cached_at = -STATE_CACHE_SECONDS
        self.cached = {}

    def context(self):
        """The fault window, seconds since the last closed, and the cut forward."""
        now = time.monotonic()
        with self.lock:
            if now - self.cached_at >= STATE_CACHE_SECONDS:
                self.cached_at = now
                self.cached = self.read_state()
            state = self.cached
        closed = state.get("window_closed_at")
        forwards = state.get("host_forward") or {}
        return {"window": state.get("window"),
                "since_close": round(time.time() - closed, 1) if isinstance(closed, (int, float)) else None,
                "cut": any(str(key).endswith(f" {self.port}") for key in forwards)}

    def read_state(self):
        if self.evidence is None:
            return {}
        try:
            value = json.loads((self.evidence / "state.json").read_text())
        except (OSError, ValueError):
            return {}
        return value if isinstance(value, dict) else {}

    def emit(self, probe, kind, context=None, **fields):
        record = dict(fields, ts=round(time.time(), 3), probe=probe, kind=kind)
        record.update(context if context is not None else self.context())
        line = json.dumps(record, sort_keys=True) + "\n"
        with self.lock:
            if self.size + len(line) > EVENT_LIMIT_BYTES:
                self.dropped += 1
                return
            self.events.write(line)
            self.events.flush()
            self.size += len(line)
            self.written += 1

    def add(self, probe, key, by=1):
        with self.lock:
            self.counters[probe][key] = self.counters[probe].get(key, 0) + by

    def put(self, probe, **values):
        with self.lock:
            self.counters[probe].update(values)

    def get(self, probe, key, default=None):
        with self.lock:
            return self.counters[probe].get(key, default)

    def snapshot(self):
        with self.lock:
            counters = json.loads(json.dumps(self.counters))
            counters["events"] = {"written": self.written, "dropped": self.dropped}
            return counters


def write_json(path, value):
    """Write VALUE to PATH whole or not at all."""
    path = Path(path)
    temporary = path.with_name(path.name + ".tmp")
    temporary.write_text(json.dumps(value, indent=1, sort_keys=True))
    os.replace(temporary, path)


def read_json(path):
    try:
        value = json.loads(Path(path).read_text())
    except (OSError, ValueError):
        return None
    return value if isinstance(value, dict) else None


def describe(error):
    """A short, stable name for a connection error."""
    if isinstance(error, (socket.timeout, TimeoutError)):
        return "timeout"
    if isinstance(error, ConnectionRefusedError):
        return "refused"
    if isinstance(error, ConnectionResetError):
        return "reset"
    return f"{type(error).__name__}: {error}"[:200]


# --- WebSocket ----------------------------------------------------------------

def build_frame(opcode, payload, mask=None):
    """A client frame (always masked, as RFC 6455 requires of a client)."""
    mask = mask if mask is not None else os.urandom(4)
    length = len(payload)
    if length < 126:
        header = struct.pack("!BB", 0x80 | opcode, 0x80 | length)
    elif length < 65536:
        header = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, length)
    else:
        header = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, length)
    return header + mask + bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))


def parse_frame(buffer):
    """(fin, opcode, payload) for the first whole frame in BUFFER, removed
    from it, or None until one has arrived."""
    if len(buffer) < 2:
        return None
    fin = bool(buffer[0] & 0x80)
    opcode = buffer[0] & 0x0F
    masked = bool(buffer[1] & 0x80)
    length = buffer[1] & 0x7F
    offset = 2
    if length == 126:
        if len(buffer) < 4:
            return None
        length = struct.unpack("!H", bytes(buffer[2:4]))[0]
        offset = 4
    elif length == 127:
        if len(buffer) < 10:
            return None
        length = struct.unpack("!Q", bytes(buffer[2:10]))[0]
        offset = 10
    if length > MAX_MESSAGE_BYTES:
        raise ProtocolError(f"a {length}-byte frame")
    mask = None
    if masked:
        if len(buffer) < offset + 4:
            return None
        mask = bytes(buffer[offset:offset + 4])
        offset += 4
    if len(buffer) < offset + length:
        return None
    payload = bytes(buffer[offset:offset + length])
    if mask:
        payload = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
    del buffer[:offset + length]
    return fin, opcode, payload


class WebSocket:
    """A client WebSocket over a plain socket: just what the probe needs."""

    def __init__(self, sock, leftover=b""):
        self.sock = sock
        self.buffer = bytearray(leftover)
        self.fragments = None

    @classmethod
    def open(cls, address, host, path, timeout):
        sock = socket.create_connection(address, timeout=timeout)
        try:
            key = base64.b64encode(os.urandom(16)).decode()
            sock.sendall((f"GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\n"
                          f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                          "Sec-WebSocket-Version: 13\r\n\r\n").encode())
            data = b""
            while b"\r\n\r\n" not in data:
                chunk = sock.recv(4096)
                if not chunk:
                    raise ProtocolError("closed during the handshake")
                data += chunk
                if len(data) > 16384:
                    raise ProtocolError("a handshake answer over 16 KiB")
            head, leftover = data.split(b"\r\n\r\n", 1)
            lines = head.decode("latin-1").split("\r\n")
            status = lines[0].split(" ", 2)
            if len(status) < 2 or status[1] != "101":
                raise ProtocolError(f"the handshake answered {lines[0][:80]!r}")
            headers = {name.strip().lower(): value.strip()
                       for name, value in (line.split(":", 1) for line in lines[1:] if ":" in line)}
            accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
            if headers.get("sec-websocket-accept") != accept:
                raise ProtocolError("a wrong Sec-WebSocket-Accept")
        except BaseException:
            sock.close()
            raise
        return cls(sock, leftover)

    def send(self, opcode, payload):
        self.sock.sendall(build_frame(opcode, payload))

    def receive(self, timeout):
        """The next message as (opcode, payload), or None after TIMEOUT
        seconds without one. Raises EOFError when the peer closes the TCP
        connection without a Close frame."""
        deadline = time.monotonic() + timeout
        while True:
            frame = parse_frame(self.buffer)
            if frame is not None:
                fin, opcode, payload = frame
                if opcode == 0x0:
                    if self.fragments is None:
                        raise ProtocolError("a continuation frame with nothing to continue")
                    self.fragments[1].extend(payload)
                    if len(self.fragments[1]) > MAX_MESSAGE_BYTES:
                        raise ProtocolError("a fragmented message over 1 MiB")
                    if fin:
                        opcode, whole = self.fragments
                        self.fragments = None
                        return opcode, bytes(whole)
                    continue
                if opcode in (0x1, 0x2) and not fin:
                    self.fragments = (opcode, bytearray(payload))
                    continue
                return opcode, payload
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return None
            self.sock.settimeout(remaining)
            try:
                chunk = self.sock.recv(65536)
            except socket.timeout:
                return None
            if not chunk:
                raise EOFError("the connection closed without a Close frame")
            self.buffer.extend(chunk)
            if len(self.buffer) > 2 * MAX_MESSAGE_BYTES:
                raise ProtocolError("over 2 MiB unread")

    def close(self, code=1000):
        try:
            self.sock.settimeout(1)
            self.send(0x8, struct.pack("!H", code))
        except OSError:
            pass
        self.sock.close()


def echoed_text(payload):
    """What a podinfo /ws/echo message says: ('echo', text) for an echo
    (podinfo wraps it as {"ts": ..., "msg": ...}; a plain echo server
    sends it back as it is), ('server', name) for podinfo's periodic note
    of which instance holds the socket, or ('other', None) for any other
    JSON, which is no echo and no error."""
    text = payload.decode("utf-8", "replace")
    try:
        value = json.loads(text)
    except ValueError:
        return "echo", text
    if not isinstance(value, dict):
        return "other", None
    if "msg" in value:
        return "echo", str(value["msg"])
    if "server" in value or "host" in value:
        return "server", str(value.get("server") or value.get("host"))
    return "other", None


class WebSocketProbe(threading.Thread):
    """Holds one WebSocket open, sends a counter every interval and checks
    each echo comes back in order. Records each connect, each close (with
    its code, or eof, reset or hang), each wrong echo and each outage."""

    def __init__(self, recorder, address, host, path, interval, echo_timeout, stop):
        super().__init__(name="websocket", daemon=True)
        self.recorder, self.address, self.host, self.path = recorder, address, host, path
        self.interval, self.echo_timeout, self.stop = interval, echo_timeout, stop
        self.connections = 0

    def run(self):
        recorder = self.recorder
        recorder.put("ws", state="down", since=time.time())
        down_since = None
        close_context = None
        attempts = 0
        last_down = None
        while not self.stop.is_set():
            try:
                websocket = WebSocket.open(self.address, self.host, self.path, timeout=5)
            except (OSError, ProtocolError) as error:
                attempts += 1
                now = time.time()
                started = down_since if down_since is not None else recorder.get("ws", "since", now)
                if last_down is None or now - last_down >= DOWN_EVERY:
                    last_down = now
                    recorder.emit("ws", "down", down_for=round(now - started, 1), attempts=attempts,
                                  error=describe(error), close_context=close_context)
                self.stop.wait(1)
                continue
            now = time.time()
            self.connections += 1
            recorder.add("ws", "connections")
            recorder.put("ws", state="open", since=now)
            recorder.emit("ws", "connected", gap=round(now - down_since, 1) if down_since is not None else None,
                          attempts=attempts + 1, close_context=close_context)
            reason, server, opened = self.converse(websocket)
            if reason is None:
                break
            down_since = time.time()
            close_context = recorder.context()
            attempts = 0
            last_down = None
            recorder.add("ws", "closes")
            if reason == "hang":
                recorder.add("ws", "hangs")
            recorder.put("ws", state="down", since=down_since)
            recorder.emit("ws", "closed", context=close_context, reason=reason, server=server,
                          open_for=round(down_since - opened, 1))
        recorder.put("ws", state="stopped")

    def converse(self, websocket):
        """Talk until the socket ends; (reason, last server, opened at).
        Reason None means the probe is stopping."""
        recorder = self.recorder
        opened = time.time()
        pending = collections.deque()
        counter = 0
        server = None
        next_send = time.monotonic()
        tag = f"soak-{os.getpid()}-{self.connections}"
        try:
            while not self.stop.is_set():
                now = time.monotonic()
                if now >= next_send:
                    counter += 1
                    text = f"{tag}-{counter}"
                    websocket.send(0x1, text.encode())
                    pending.append((text, now))
                    recorder.add("ws", "sent")
                    next_send = now + self.interval
                if pending and now - pending[0][1] > self.echo_timeout:
                    websocket.close(1000)
                    return "hang", server, opened
                message = websocket.receive(min(0.25, max(0.01, next_send - time.monotonic())))
                if message is None:
                    continue
                opcode, payload = message
                if opcode == 0x8:
                    code = struct.unpack("!H", payload[:2])[0] if len(payload) >= 2 else None
                    websocket.close(code or 1000)
                    return f"close:{code if code is not None else 'none'}", server, opened
                if opcode == 0x9:
                    websocket.send(0xA, payload)
                    continue
                if opcode not in (0x1, 0x2):
                    continue
                kind, text = echoed_text(payload)
                if kind == "other":
                    continue
                if kind == "server":
                    if text != server:
                        server = text
                        recorder.put("ws", server=server)
                    continue
                if pending and text == pending[0][0]:
                    _, sent_at = pending.popleft()
                    recorder.add("ws", "echoed")
                    milliseconds = round((time.monotonic() - sent_at) * 1000)
                    if milliseconds > recorder.get("ws", "max_echo_ms", 0):
                        recorder.put("ws", max_echo_ms=milliseconds)
                else:
                    recorder.add("ws", "wrong")
                    recorder.emit("ws", "wrong-echo", expected=pending[0][0] if pending else None, got=text[:200])
        except EOFError:
            websocket.sock.close()
            return "eof", server, opened
        except (OSError, ProtocolError) as error:
            websocket.sock.close()
            return describe(error), server, opened
        websocket.close(1000)
        return None, server, opened


# --- blue-green ---------------------------------------------------------------

class BlueGreenProbe(threading.Thread):
    """Asks bg.soak.localhost which version serves it, every interval (or
    every fast interval while fast-until is in the future). Records each
    change of version and each run of failed requests."""

    def __init__(self, recorder, address, host, interval, fast_interval, directory, stop):
        super().__init__(name="bluegreen", daemon=True)
        self.recorder, self.address, self.host = recorder, address, host
        self.interval, self.fast_interval = interval, fast_interval
        self.fast_file = Path(directory) / "fast-until"
        self.stop = stop
        self.connection = None

    def fast(self):
        try:
            return float(self.fast_file.read_text().strip() or 0) > time.time()
        except (OSError, ValueError):
            return False

    def request(self):
        """(status, body) from one GET, on a kept-alive connection. A reused
        connection the ingress has closed is retried once on a new one; only
        the new one's failure counts."""
        for attempt in (0, 1):
            fresh = self.connection is None
            if fresh:
                self.connection = http.client.HTTPConnection(*self.address, timeout=2)
            try:
                self.connection.request("GET", "/", headers={"Host": self.host})
                response = self.connection.getresponse()
                body = response.read(65536)
                if response.will_close or not response.isclosed():
                    self.connection.close()
                    self.connection = None
                return response.status, body
            except (OSError, http.client.HTTPException):
                self.connection.close()
                self.connection = None
                if fresh or attempt == 1:
                    raise
        raise ProtocolError("unreachable")

    def poll(self):
        """(version, None) or (None, error)."""
        try:
            status, body = self.request()
        except (OSError, http.client.HTTPException, ProtocolError) as error:
            return None, describe(error)
        text = body.decode("utf-8", "replace").strip()
        if status != 200:
            return None, f"status {status}"
        if not text.startswith(BG_PREFIX):
            return None, f"unexpected body {text[:60]!r}"
        return text[len(BG_PREFIX):].strip(), None

    def run(self):
        recorder = self.recorder
        version = None
        failures = None
        while not self.stop.is_set():
            answer, error = self.poll()
            now = time.time()
            recorder.add("bg", "polls")
            if error is not None:
                recorder.add("bg", "failed")
                if failures is None:
                    failures = {"first": now, "count": 0, "first_error": error, "context": recorder.context()}
                failures["count"] += 1
                failures["last"] = now
                failures["last_error"] = error
                if now - failures["first"] >= FAILURE_CHUNK:
                    self.report(failures)
                    failures = None
            else:
                recorder.add("bg", "ok")
                if failures is not None:
                    self.report(failures)
                    failures = None
                if answer != version:
                    recorder.emit("bg", "version", **{"from": version, "to": answer})
                    version = answer
                    recorder.put("bg", version=version, version_since=now)
            self.stop.wait(self.fast_interval if self.fast() else self.interval)
        if failures is not None:
            self.report(failures)
        if self.connection is not None:
            self.connection.close()

    def report(self, failures):
        """One event for a run of failed requests, excused if a fault window
        covered its first or its last request."""
        last = self.recorder.context()
        first = failures["context"]
        context = {"window": first["window"] or last["window"],
                   "since_close": min((value for value in (first["since_close"], last["since_close"])
                                       if value is not None), default=None),
                   "cut": first["cut"] or last["cut"]}
        self.recorder.emit("bg", "failed", context=context, count=failures["count"],
                           first=round(failures["first"], 3), last=round(failures["last"], 3),
                           first_error=failures["first_error"], last_error=failures["last_error"])


# --- streaming ----------------------------------------------------------------

def stream_once(address, host, delay, timeout=None):
    """GET podinfo's /chunked/DELAY: it sends its headers, waits DELAY
    seconds, then sends {"delay": DELAY}. A stream is whole when the body
    arrives and parses; it streamed when the headers came well before it."""
    timeout = timeout if timeout is not None else delay + 15
    started = time.monotonic()
    result = {"delay": delay}
    connection = http.client.HTTPConnection(*address, timeout=timeout)
    try:
        connection.request("GET", f"/chunked/{delay}", headers={"Host": host, "Connection": "close"})
        response = connection.getresponse()
        result["status"] = response.status
        result["header_s"] = round(time.monotonic() - started, 2)
        body = response.read(65536)
        result["total_s"] = round(time.monotonic() - started, 2)
    except (OSError, http.client.HTTPException) as error:
        result["error"] = describe(error)
        result["total_s"] = round(time.monotonic() - started, 2)
        result.update(whole=False, streamed=False)
        return result
    finally:
        connection.close()
    try:
        value = json.loads(body.decode("utf-8", "replace"))
    except ValueError:
        value = None
    result["whole"] = (result["status"] == 200 and isinstance(value, dict) and value.get("delay") == delay
                       and result["total_s"] >= delay - 0.5)
    result["streamed"] = result["header_s"] < max(delay - 1, 0.5)
    if not result["whole"]:
        result["error"] = f"status {result['status']}, body {body[:80]!r}"
    elif not result["streamed"]:
        result["error"] = f"the headers came after {result['header_s']} s, with the body: buffered, not streamed"
    return result


class StreamProbe(threading.Thread):
    def __init__(self, recorder, address, host, every, delay, stop):
        super().__init__(name="stream", daemon=True)
        self.recorder, self.address, self.host = recorder, address, host
        self.every, self.delay, self.stop = every, delay, stop

    def run(self):
        while not self.stop.wait(self.every):
            context = self.recorder.context()
            result = stream_once(self.address, self.host, self.delay)
            ok = result.get("whole") and result.get("streamed")
            self.recorder.add("stream", "runs")
            self.recorder.add("stream", "ok" if ok else "broken")
            later = self.recorder.context()
            # Excused if a fault window covered its start or its end.
            context = {"window": context["window"] or later["window"],
                       "since_close": later["since_close"], "cut": context["cut"] or later["cut"]}
            self.recorder.emit("stream", "result", context=context, ok=bool(ok), **result)


# --- the process --------------------------------------------------------------

def parent_alive(pid):
    if pid is None:
        return True
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def run(args):
    directory = Path(args.dir)
    directory.mkdir(parents=True, exist_ok=True)
    stop = threading.Event()
    for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(signum, lambda *_: stop.set())
    started = time.time()
    write_json(directory / "pid.json", {"pid": os.getpid(), "parent": args.parent, "started": started})
    recorder = Recorder(directory, args.evidence, args.port)
    address = (args.address, args.port)
    threads = [
        WebSocketProbe(recorder, address, args.ws_host, "/ws/echo", args.ws_interval, args.echo_timeout, stop),
        BlueGreenProbe(recorder, address, args.bg_host, args.bg_interval, args.bg_fast_interval, directory, stop),
    ]
    if args.stream_every > 0:
        threads.append(StreamProbe(recorder, address, args.ws_host, args.stream_every, args.stream_delay, stop))
    recorder.emit("probe", "started", pid=os.getpid(), parent=args.parent)
    print(f"{time.strftime('%H:%M:%S')} ingress probe {os.getpid()} started on port {args.port}", file=sys.stderr,
          flush=True)
    for thread in threads:
        thread.start()
    reason = "stopped"

    def status(**extra):
        write_json(directory / "status.json", dict(recorder.snapshot(), pid=os.getpid(), parent=args.parent,
                                                   started=started, updated=time.time(), **extra))

    while not stop.wait(args.status_every):
        status()
        if not parent_alive(args.parent):
            reason = "the harness has gone"
            break
        if time.time() - started > args.max_seconds:
            reason = f"over {args.max_seconds} s"
            break
    stop.set()
    for thread in threads:
        thread.join(timeout=args.join_timeout)
    recorder.emit("probe", "stopped", reason=reason)
    status(stopped=time.time(), reason=reason)
    with recorder.lock:
        recorder.events.close()
    try:
        info = read_json(directory / "pid.json")
        if info and info.get("pid") == os.getpid():
            (directory / "pid.json").unlink()
    except OSError:
        pass
    print(f"{time.strftime('%H:%M:%S')} ingress probe {os.getpid()} stopped: {reason}", file=sys.stderr, flush=True)
    return 0


def probe_pid(directory):
    """The PID of DIRECTORY's probe if that process is running and is the
    probe (a reused PID is never taken for it), else None."""
    info = read_json(Path(directory) / "pid.json")
    pid = info.get("pid") if info else None
    if not isinstance(pid, int) or pid <= 1:
        return None
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return None
    except PermissionError:
        return None
    try:
        command = subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True,
                                 timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    if "soak_ingress_probe.py" not in command or str(directory) not in command:
        return None
    return pid


def stop_probe(directory, timeout=10):
    pid = probe_pid(directory)
    if pid is None:
        return 0
    os.kill(pid, signal.SIGTERM)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if probe_pid(directory) != pid:
            return 0
        time.sleep(0.1)
    try:
        os.kill(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    print(f"ingress probe {pid} ignored SIGTERM for {timeout} s; killed", file=sys.stderr)
    return 0


def drain(directory, out, harness=None):
    """Copy the whole lines added to events.jsonl and actions.jsonl since the
    last drain into OUT, with the status, so each snapshot holds what
    happened since the one before."""
    directory, out = Path(directory), Path(out)
    offsets = read_json(directory / "drain.json") or {}
    for name, target in (("events.jsonl", "ingress-events.jsonl"), ("actions.jsonl", "ingress-actions.jsonl")):
        path = directory / name
        if not path.exists():
            continue
        start = offsets.get(name, 0)
        size = path.stat().st_size
        if size < start:
            start = 0
        with open(path, "rb") as source:
            source.seek(start)
            data = source.read(size - start)
        whole = data[:data.rfind(b"\n") + 1]
        if whole:
            (out / target).write_bytes(whole)
        offsets[name] = start + len(whole)
    status = read_json(directory / "status.json") or {}
    status.update(alive=probe_pid(directory) is not None, drained=time.time(), harness=harness)
    write_json(out / "ingress-probe.json", status)
    write_json(directory / "drain.json", offsets)
    return 0


def record_action(args):
    record = {"kind": args.kind, "id": args.id, "start": args.start, "end": args.end, "outcome": args.outcome}
    for key in ("from", "to", "direction", "bad", "detail"):
        value = getattr(args, key)
        if value is not None:
            record[key] = value
    with open(Path(args.dir) / "actions.jsonl", "a") as actions:
        actions.write(json.dumps(record, sort_keys=True) + "\n")
    return 0


def current_version(directory):
    status = read_json(Path(directory) / "status.json") or {}
    return (status.get("bg") or {}).get("version")


def wait_version(args):
    """Wait until the version the probe sees matches and has held for
    --stable seconds; print it."""
    deadline = time.monotonic() + args.timeout
    held, since = None, None
    while True:
        version = current_version(args.dir)
        matches = version is not None and (version == args.is_ if args.is_ is not None else version != args.not_)
        if not matches:
            held, since = None, None
        elif version != held:
            held, since = version, time.monotonic()
        if held is not None and time.monotonic() - since >= args.stable:
            print(held)
            return 0
        if time.monotonic() >= deadline:
            print(version or "")
            return 1
        time.sleep(args.poll)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    start = commands.add_parser("run")
    start.add_argument("--dir", required=True)
    start.add_argument("--port", type=int, required=True)
    start.add_argument("--address", default="127.0.0.1")
    start.add_argument("--evidence")
    start.add_argument("--parent", type=int)
    start.add_argument("--max-seconds", type=float, default=36 * 3600)
    start.add_argument("--ws-host", default="ws.soak.localhost")
    start.add_argument("--bg-host", default="bg.soak.localhost")
    start.add_argument("--ws-interval", type=float, default=1.0)
    start.add_argument("--echo-timeout", type=float, default=10.0)
    start.add_argument("--bg-interval", type=float, default=1.0)
    start.add_argument("--bg-fast-interval", type=float, default=0.2)
    start.add_argument("--stream-every", type=float, default=120.0)
    start.add_argument("--stream-delay", type=int, default=5)
    start.add_argument("--status-every", type=float, default=1.0)
    start.add_argument("--join-timeout", type=float, default=5.0, help="how long stopping waits for each thread")
    for name in ("alive", "stop", "version"):
        commands.add_parser(name).add_argument("--dir", required=True)
    drained = commands.add_parser("drain")
    drained.add_argument("--dir", required=True)
    drained.add_argument("--out", required=True)
    drained.add_argument("--harness", type=int)
    action = commands.add_parser("action")
    action.add_argument("--dir", required=True)
    action.add_argument("--kind", required=True, choices=("ws-roll", "bg-switch", "bad-green"))
    action.add_argument("--id", required=True)
    action.add_argument("--start", type=int, required=True)
    action.add_argument("--end", type=int, required=True)
    action.add_argument("--outcome", required=True, choices=("ok", "failed"))
    action.add_argument("--from", dest="from")
    action.add_argument("--to")
    action.add_argument("--direction", choices=("forward", "rollback"))
    action.add_argument("--bad")
    action.add_argument("--detail")
    waiting = commands.add_parser("wait-version")
    waiting.add_argument("--dir", required=True)
    target = waiting.add_mutually_exclusive_group(required=True)
    target.add_argument("--is", dest="is_")
    target.add_argument("--not", dest="not_")
    waiting.add_argument("--stable", type=float, default=3.0)
    waiting.add_argument("--timeout", type=float, default=60.0)
    waiting.add_argument("--poll", type=float, default=0.5)
    args = parser.parse_args(argv)
    if args.command == "run":
        return run(args)
    if args.command == "alive":
        return 0 if probe_pid(args.dir) is not None else 1
    if args.command == "stop":
        return stop_probe(args.dir)
    if args.command == "drain":
        return drain(args.dir, args.out, args.harness)
    if args.command == "action":
        return record_action(args)
    if args.command == "version":
        print(current_version(args.dir) or "")
        return 0
    if args.command == "wait-version":
        return wait_version(args)
    return 2


if __name__ == "__main__":
    sys.exit(main())
