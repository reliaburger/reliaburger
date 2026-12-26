#!/usr/bin/env python3
"""The soak's alert webhook receiver, and what its logs say (stdlib only).

The `observe` soak feature (sustained/features/observe.sh) runs `serve` on
every guest as a systemd unit, on the node's private address. Each node's
`[[alerts.destinations]]` lists all three receivers, its own first, with the
run's HMAC secret. Every POST becomes one line of the receiver's log: when it
arrived, the address it came from, whether its `X-Mayo-Signature-256`
verified, and the payload. A delivery that doesn't verify gets a 401, so Bun
retries it, as it would a real receiver's refusal. The secret itself is never
logged.

The checker (soak_features/observe.py) reads the three logs with the
functions below: `parse_log`, `transitions` and `unresolved`. The harness's
final heavy check also runs `unresolved` as a command while it waits for the
last resolves.

Subcommands:
  serve --address A --port P --secret-file F --log F
  unresolved LOG...     print each metric alert whose last word is `firing`;
                        exit 1 when there is one
"""
import argparse
import hashlib
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socketserver
import sys
import threading
import time

SIGNATURE_HEADER = "X-Mayo-Signature-256"
# A Mayo payload is a few hundred bytes; anything far bigger isn't one.
MAX_BODY = 64 * 1024
# The built-in job notifications fire once per run and never resolve
# (src/mayo/webhook.rs, JobRunAlert); every other alert is a metric rule's,
# and resolves when its reading comes back in range.
JOB_ALERTS = ("job_run_failed", "job_run_unknown_outcome")


def signature(secret, body):
    """The header value Mayo sends for BODY: `sha256=` and the HMAC's hex."""
    return "sha256=" + hmac.new(secret, body, hashlib.sha256).hexdigest()


def record(body, header, peer, secret, now):
    """One log line for one POST: its arrival, sender, signature and payload."""
    entry = {"received": round(now, 3), "peer": peer, "signed": header is not None,
             "valid": header is not None and hmac.compare_digest(signature(secret, body), header),
             "size": len(body)}
    try:
        entry["payload"] = json.loads(body)
    except (ValueError, UnicodeError):
        entry["error"] = "the body is not JSON"
    return entry


def make_server(address, port, secret, log):
    """The receiver's HTTP server, bound and ready for serve_forever."""
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def reply(self, code):
            self.send_response(code)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def do_GET(self):
            self.reply(200 if self.path == "/health" else 404)

        def do_POST(self):
            try:
                length = int(self.headers.get("Content-Length", ""))
            except ValueError:
                self.reply(411)
                return
            if not 0 <= length <= MAX_BODY:
                self.reply(413)
                return
            body = self.rfile.read(length)
            entry = record(body, self.headers.get(SIGNATURE_HEADER), self.client_address[0], secret, time.time())
            line = (json.dumps(entry, sort_keys=True) + "\n").encode()
            # One line at a time, on disk before the answer: a power cut must
            # not lose a delivery Bun was told had arrived.
            with lock, open(log, "ab") as output:
                output.write(line)
                output.flush()
                os.fsync(output.fileno())
            self.reply(204 if entry["valid"] else 401)

    class Server(ThreadingHTTPServer):
        daemon_threads = True

        def server_bind(self):
            # HTTPServer's own looks up the address's name before it listens,
            # which took 35 s on one host (#3051). This file is copied alone
            # into the guests, so it can't import no_lookup_http.py.
            socketserver.TCPServer.server_bind(self)
            self.server_name, self.server_port = self.server_address[:2]

        def get_request(self):
            connection, peer = super().get_request()
            connection.settimeout(5)
            return connection, peer

    return Server((address, port), Handler)


def parse_log(text):
    """The records in a receiver's log. A line a power cut tore is skipped."""
    records = []
    for line in text.splitlines():
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict):
            records.append(value)
    return records


def alert_of(entry):
    """(name, status, labels, timestamp) of a verified Mayo delivery, or None."""
    payload = entry.get("payload")
    if not entry.get("valid") or not isinstance(payload, dict) or not isinstance(payload.get("alert"), dict):
        return None
    alert = payload["alert"]
    if not isinstance(alert.get("name"), str) or alert.get("status") not in ("firing", "resolved"):
        return None
    labels = alert.get("labels") if isinstance(alert.get("labels"), dict) else {}
    timestamp = payload.get("timestamp") if isinstance(payload.get("timestamp"), (int, float)) else entry.get("received", 0)
    return alert["name"], alert["status"], labels, timestamp


def transitions(logs):
    """Each alert instance's transitions across every receiver's records.

    LOGS maps a receiver to its records. An instance is one sender's rule and
    label set. Each transition reaches up to three receivers, and a refused
    post is retried, so the copies collapse: the transitions are the changes
    of status in the order the sender stamped them. Returns
    {(sender, name, labels as JSON): [(timestamp, status, first arrival)]}."""
    seen = {}
    for records in logs.values():
        for entry in records:
            alert = alert_of(entry)
            if alert is None:
                continue
            name, status, labels, timestamp = alert
            key = (entry.get("peer", "?"), name, json.dumps(labels, sort_keys=True))
            seen.setdefault(key, []).append((timestamp, 0 if status == "firing" else 1, entry.get("received", 0)))
    result = {}
    for key, copies in seen.items():
        changes = []
        for timestamp, status, received in sorted(copies):
            word = "firing" if status == 0 else "resolved"
            if changes and changes[-1][1] == word:
                changes[-1] = (changes[-1][0], word, min(changes[-1][2], received))
                continue
            changes.append((timestamp, word, received))
        result[key] = changes
    return result


def unresolved(logs):
    """The metric alert instances whose last transition is a firing, sorted."""
    return sorted(key for key, changes in transitions(logs).items()
                  if key[1] not in JOB_ALERTS and changes and changes[-1][1] == "firing")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    run = commands.add_parser("serve")
    run.add_argument("--address", required=True)
    run.add_argument("--port", type=int, required=True)
    run.add_argument("--secret-file", type=Path, required=True)
    run.add_argument("--log", type=Path, required=True)
    left = commands.add_parser("unresolved")
    left.add_argument("logs", nargs="*", type=Path)
    args = parser.parse_args(argv)
    if args.command == "serve":
        make_server(args.address, args.port, args.secret_file.read_text().strip().encode(), args.log).serve_forever()
        return 0
    logs = {str(path): parse_log(path.read_text()) for path in args.logs if path.is_file()}
    remaining = unresolved(logs)
    for sender, name, labels in remaining:
        print(f"{name} from {sender} {labels}")
    return 1 if remaining else 0


if __name__ == "__main__":
    sys.exit(main())
