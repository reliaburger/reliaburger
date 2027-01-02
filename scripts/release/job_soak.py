#!/usr/bin/env python3
"""Bounded, resumable public job campaign and its independent effect verifier.

Only the release harness starts this on its disposable cluster. Work is admitted
through the common API with stable request IDs. No runtime PID is signalled here.

Two loads: `calibration` (the V02 release soak's conservative mix) and `target`
(#668 and D18-C: the shared and host short runs become 1,048,576-task arrays
sized for at least 1,158 accepted successes a second plus headroom, and the
campaign fails unless its accepted rate meets the target). Either load writes
jobs/report.json with the accepted rate, retry causes, audited effects and the
September plan's M8 measurements, which are recorded, never gated.
"""
import argparse
import contextlib
import copy
import hashlib
from concurrent.futures import ThreadPoolExecutor
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import random
import re
import signal
import socketserver
import sqlite3
import subprocess
import sys
import tempfile
import time
import threading
import urllib.parse
import uuid

MODES = ("runc", "shared-runc", "process")
CAPS = {"runc": 2, "shared-runc": 3, "process": 3}
IMAGE = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
HOST_EXEC = "/var/lib/reliaburger/soak-jobs/busybox"
PURPOSES = ("audit", "failure", "timeout", "limit", "cancel")
REQUIRED = (*PURPOSES, "reuse", "profiles", "unknown", "cron", "hook", "published-job", "drain")
# The most runs the campaign holds at once (#989). A run counts from its
# admission until the candidate would have pruned it: TERMINAL_RETENTION_SECS
# (src/meat/task_array_store.rs) after the controller saw it drained. That
# bounds the controller's state and the candidate's run store however long
# the soak lasts, so a 12-hour final can't run out the way a fixed count of
# submissions did at 10.5 hours.
RETAINED_RUNS = 256
RETENTION_SECS = 3600
# The 12-hour jobs final for 0.2.0 prepared about 25 runs an hour; plan for
# twice that.
PLANNED_RUNS_PER_HOUR = 50
# One intent per runtime and profile.
SLOTS = 6
MAX_RESPONSE = 2 << 20
# 100 million accepted successes a day is 1,157.4 a second (#668).
TARGET_FLOOR = 1158
# The floor plus 20% headroom: the default #668 rate.
DEFAULT_TARGET_RATE = 1390
# Starting per-node caps for the target load; calibrate on the rig. Fresh
# containers can't approach the target, so their runs keep the calibration mix.
# Five shared-runc executors at 56 MiB each (#1958) reserve less than 0.2.8's
# eight at 40 MiB did, leaving the soak's apps room to be re-placed after a
# quorum loss or power-off. Eight process executors, not sixteen: at sixteen
# the campaign held every MiB a soak node's apps didn't, and a rolling
# replacement, which doesn't make job work yield, had no room and rolled back
# (6 December 2026's fast tier; test_soak_admission_budget.py keeps the sum).
# Five since 0.4.3: 0.4.2's soaks left a node with about 40 containers 151 to
# 226 MiB available, at about 20 MiB a container, and the executors are the
# largest group. With eight those soaks accepted 7,200 to 7,800 tasks a second
# in all, faults included. Scaled down, not measured, five gives about 4,900
# against the 1,390 target: the record's rate during faults has to show it, or
# this goes back to eight.
TARGET_CAPS = {"shared-runc": 5, "process": 5}
MILLION = 1 << 20
# The day run (#1032): 2 billion accepted host-job tasks in one real day on
# three nodes is 23,148.1 a second, so 23,149; a billion, the floor, is 11,575.
DAY_DEFAULT_RATE = 23149
DAY_FLOOR = 11575
# Day work runs as the biggest arrays the API accepts (MAX_TASK_COUNT in
# src/meat/task_array.rs), about 120 a day, so the tail of each array, where
# fewer than all nodes have work, is a small part of the day.
DAY_ARRAY_TASKS = 1 << 24
# relish bench's default host-job concurrency.
DAY_CONCURRENCY = 27
# How far a node's share of the host-job successes may exceed its
# slot-weighted fair share, as a percentage of it: relish bench's
# NODE_SHARE_TOLERANCE_PERCENT (#1362). 40% of three equal nodes' work passes.
NODE_SHARE_TOLERANCE_PERCENT = 20
# How much slower the last full hour may run than the first.
DAY_SLOWDOWN_PERCENT = 10
# Hour marks the campaign keeps: more than a week, and a bounded state file.
MAX_HOUR_MARKS = 200
LOADS = ("calibration", "target", "day")
# Why retried attempts failed: the fields of the product's `RetryCauses`
# (src/meat/task_array_state.rs), the one list validation, progress totals,
# the regression check and the record all read. test_job_soak.py fails when
# the two disagree; a summary naming a cause missing here is refused by name.
CAUSES = ("exit_code", "signal", "timeout", "unknown", "launch", "unrecorded")
FAULT_KINDS = ("leader-kill", "follower-kill", "power-off")
# Node-level faults the job qualification adds (#686, D19-B).
NODE_FAULT_KINDS = ("delay", "disk-full", "slow-fsync")
# The fault kinds the coverage gate owes an overlap with every mode, and so
# the ones a mark waits for (#2105). The harness holds such a fault at most
# OVERLAP_WAIT_SECS for a run of every mode on its node, reading the
# controller's snapshot every OVERLAP_POLL_SECS (it refreshes about that
# often). The wait fits inside the compressed schedule's 100 s slot.
GATED_KINDS = FAULT_KINDS + NODE_FAULT_KINDS
# Faults on the campaign's own runs, through `relish fault` (the soak coverage
# plan's chunk E, #2646): the jobs tiers kill two running attempts of a long
# work run, or pause one for 30 s, a cycle at a time, in this order.
JOB_FAULT_KINDS = ("kill", "pause")
# The runtimes whose long work run each kind hits, first choice first. A kill
# hits a command in a reusable executor, which is a failed attempt and retries
# under max_attempts; a runc long run killed would become Unknown and wait for
# the operator replay that power-offs already cover. A pause freezes a whole
# container first.
JOB_FAULT_MODES = {"kill": ("shared-runc", "process"), "pause": ("runc", "process", "shared-runc")}
# A faulted run this small has every result read and checked, not a sample.
JOB_FAULT_FULL_CHECK_TASKS = 4096
# MAX_RESULT_ROWS in src/bun/task_array_node.rs: the most rows a results page holds.
RESULT_PAGE = 1000
# The job-fault problems the campaign keeps (they are on probation: recorded, not gated).
JOB_FAULT_PROBLEMS = 32
OVERLAP_WAIT_SECS = 90
OVERLAP_POLL_SECS = 2
# How long a drained fixture's result may stay on an unreachable node. A
# killed or powered-off node is back within the soak's longest settle budget
# (600 s); a result still missing after that is lost, not late (V02 candidate
# 6, run 15, #954).
RESULT_UNREACHABLE_GRACE = 600
# Chunks of a drained run's results checked for exactly-once completion,
# beyond its first and last (#1415). Each costs one results read of at most
# a chunk's rows.
CHUNK_SAMPLE = 6
# Final-attempt and start-lag bucket upper bounds in milliseconds; None is +Inf.
BUCKETS = [1 << i for i in range(15)] + [None]


class InvalidEvidence(ValueError):
    pass


class Unavailable(RuntimeError):
    pass


class Gone(InvalidEvidence):
    """The candidate answered 404: it doesn't have this run (any more)."""


class BudgetExhausted(InvalidEvidence):
    pass


def run_budget(duration, runs_per_hour=PLANNED_RUNS_PER_HOUR, limit=None):
    """Whether a soak of `duration` seconds fits the retained-run limit.

    `expected_runs` is how many runs the campaign may prepare in all;
    `peak_retained` is how many it may hold at once: every slot's active run
    plus those finished within the candidate's retention window."""
    limit = RETAINED_RUNS if limit is None else limit
    expected = -(-duration * runs_per_hour // 3600)
    peak = -(-min(duration, RETENTION_SECS) * runs_per_hour // 3600) + SLOTS
    return dict(expected_runs=expected, peak_retained=peak, limit=limit, fits=peak <= limit)


def atomic(path, value):
    path = Path(path)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".new")
    with temporary.open("w") as file:
        os.chmod(temporary, 0o600)
        json.dump(value, file, separators=(",", ":"), sort_keys=True)
        file.flush(); os.fsync(file.fileno())
    os.replace(temporary, path)
    descriptor = os.open(path.parent, os.O_RDONLY)
    try: os.fsync(descriptor)
    finally: os.close(descriptor)


def number(value, key):
    item = value.get(key)
    if type(item) is not int or item < 0:
        raise InvalidEvidence("missing or invalid " + key)
    return item


def validate_summary(value, previous=None, concurrency=None):
    if not isinstance(value, dict) or type(value.get("done")) is not bool:
        raise InvalidEvidence("missing terminal status")
    identity = number(value, "batch_id")
    if not identity: raise InvalidEvidence("nonpositive run identity")
    counts = {key: number(value, key) for key in
              ("total", "succeeded", "failed", "not_run", "retried", "queued", "held")}
    if not counts["total"] or sum(counts[key] for key in ("succeeded", "failed", "not_run", "queued", "held")) != counts["total"]:
        raise InvalidEvidence("accepted counts do not conserve submitted indexes")
    active = value.get("active_commands")
    if active is not None and (type(active) is not int or not 0 <= active <= counts["held"]):
        raise InvalidEvidence("invalid verified active commands")
    causes = value.get("retry_causes")
    if causes is not None:
        if not isinstance(causes, dict):
            raise InvalidEvidence("invalid retry causes")
        unknown = sorted(set(causes) - set(CAUSES))
        if unknown:
            # A new product cause the harness can't count: say which, so the
            # fix is obvious instead of a sum that never matches (#942).
            raise InvalidEvidence("unknown retry cause " + ", ".join(unknown)
                                  + "; add it to job_soak.CAUSES")
        if sum(number(causes, key) for key in CAUSES) != counts["retried"]:
            raise InvalidEvidence("retry causes do not sum to accepted retries")
    if previous:
        if value["batch_id"] != previous["batch_id"] or value["total"] != previous["total"]:
            raise InvalidEvidence("run identity or total changed")
        if any(value[key] < previous[key] for key in ("succeeded", "failed", "not_run", "retried")):
            raise InvalidEvidence("accepted counters regressed")
        before = previous.get("retry_causes")
        if causes is not None and before is not None and any(causes[key] < before[key] for key in CAUSES):
            raise InvalidEvidence("retry causes regressed")
        if previous["done"] and not value["done"]:
            raise InvalidEvidence("terminal run became active")
    if value.get("nodes_truncated"):
        raise InvalidEvidence("node activity inventory truncated")
    for node in value.get("nodes", []):
        callers = number(node["counters"], "running")
        verified = node["counters"].get("active_commands")
        if verified is not None and (type(verified) is not int or verified < 0 or verified > callers
                                     or concurrency is not None and verified > concurrency):
            raise InvalidEvidence(f'verified activity exceeds callers/profile cap on {node.get("node")}: '
                                  f"{verified} verified, {callers} callers, cap {concurrency}")
    return counts


def drained(value):
    return (value.get("done") is True and value.get("held") == 0
            and value.get("active_commands") == 0 and value.get("status") != "Unknown")


def judge_terminal(purpose, value, rows):
    if not drained(value): raise InvalidEvidence("terminal run lacks positive drain")
    if purpose in ("work", "audit"):
        if value["succeeded"] != value["total"] or value["failed"] or value["not_run"]:
            raise InvalidEvidence("ordinary work did not succeed completely")
    elif purpose == "cancel":
        if value["failed"] or not value["not_run"]:
            raise InvalidEvidence("cancellation has no cancelled indexes or has failures")
    else:
        if value["total"] != 1 or value["failed"] != 1 or value["succeeded"] or value["not_run"]:
            raise InvalidEvidence("expected failure did not fail exactly its fixture")
        if len(rows) != 1 or rows[0].get("index") != 0:
            raise InvalidEvidence("expected failure has no exact terminal result")
        row = rows[0]
        if purpose == "failure" and (row.get("exit_code") != 7 or row.get("attempts") != 2):
            raise InvalidEvidence("nonzero fixture did not execute both attempts with exit 7")
        if purpose == "timeout" and (row.get("exit_code") is not None or row.get("attempts") != 1 or row.get("run_ms",0) < 3000 or row.get("started_effect") is not True):
            raise InvalidEvidence("deadline fixture did not report its timeout")
        if purpose == "limit" and (row.get("exit_code") not in (-9,137) or row.get("attempts") != 1):
            raise InvalidEvidence("memory fixture did not report the expected limit kill")


class API:
    """Curl keeps the candidate's TLS hostname while using its local forwards."""
    def __init__(self, nodes, api_port, ca, header):
        self.nodes, self.api_port, self.ca, self.header = nodes, api_port, ca, header
        self.deadline = None
        # Requests a node missed and the node that answered them instead
        # (#987): a leak-rss on the node that took the load traces back here.
        self.fallbacks = dict(missed={}, answered={})
        self.fallback_lock = threading.Lock()
        self.identity = hashlib.sha256(Path(ca).read_bytes()+json.dumps(nodes,sort_keys=True).encode()+str(api_port).encode()).hexdigest()
    def fell_back(self, missed, answered):
        if not missed: return
        with self.fallback_lock:
            for name in missed: self.fallbacks["missed"][name] = self.fallbacks["missed"].get(name, 0) + 1
            self.fallbacks["answered"][answered] = self.fallbacks["answered"].get(answered, 0) + 1
    def remaining(self, maximum):
        remaining = maximum if self.deadline is None else min(maximum, self.deadline-time.monotonic())
        if remaining <= 0: raise Unavailable("job drain request budget exhausted")
        return remaining
    def request(self, method, path, body=None, raw=False):
        missed = []
        for index, node in enumerate(self.nodes):
            if index: missed.append(self.nodes[index-1]["name"])
            timeout = self.remaining(7)
            with tempfile.TemporaryFile() as output:
                command = ["curl", "--silent", "--show-error", "--write-out", "\n%{http_code}", "--max-time", str(min(5,timeout)),
                           "--max-filesize", str(MAX_RESPONSE), "--cacert", str(self.ca),
                           "--header", "@" + str(self.header), "--connect-to",
                           f'{node["name"]}:9117:127.0.0.1:{self.api_port + index}',
                           "--request", method]
                if body is not None:
                    command += ["--header", "Content-Type: application/json", "--data-binary", "@-"]
                command += [f'https://{node["name"]}:9117{path}']
                try:
                    result = subprocess.run(command, input=json.dumps(body).encode() if body is not None else None,
                                            stdout=output, stderr=subprocess.DEVNULL, timeout=timeout)
                except subprocess.TimeoutExpired:
                    continue
                if result.returncode: continue
                if output.tell() > MAX_RESPONSE: raise InvalidEvidence("public response exceeded evidence bound")
                output.seek(0)
                payload, _, code = output.read().rpartition(b"\n")
                if code in (b"408",b"409",b"429") or code.startswith(b"5"): continue
                self.fell_back(missed, node["name"])
                if not code.startswith(b"2"):
                    # Reads and cancels forward to the leader, so a 404 is authoritative.
                    refusal = (Gone if code == b"404" else InvalidEvidence)(
                        "candidate API refused "+method+" "+path+" (HTTP "+code.decode("ascii",errors="replace")+")")
                    # The torture history needs to know that another node may have acted.
                    refusal.tried = missed
                    raise refusal
                try: return payload.decode() if raw else json.loads(payload)
                except (ValueError, UnicodeError) as error: raise InvalidEvidence("invalid public response") from error
        raise Unavailable("no candidate API answered " + method + " " + path)


class EffectLedger:
    """An independent durable logical effect; repeated execution is counted."""
    def __init__(self, path, limit=4096):
        self.path, self.limit = Path(path), limit
        self.path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with self.connect() as db:
            db.execute("CREATE TABLE IF NOT EXISTS effects (run TEXT, idx INTEGER, attempts INTEGER, ts INTEGER, boot TEXT, ticks INTEGER, PRIMARY KEY(run,idx))")
    @contextlib.contextmanager
    def connect(self):
        """A connection that commits (or rolls back) and then closes.
        sqlite3's own `with connection:` never closes, and an unclosed
        connection lives until the cyclic collector finds it, holding SQLite's
        memory, which the collector can't see: the verifier's cgroup ran out
        every 18 minutes (#3224)."""
        with contextlib.closing(sqlite3.connect(self.path, timeout=2)) as db, db:
            db.execute("PRAGMA synchronous=FULL")
            yield db
    def accept(self, run, index, now, boot="", ticks=0):
        if not re.fullmatch(r"[a-z0-9-]{1,63}", run) or type(index) is not int or not 0 <= index < 512:
            raise InvalidEvidence("invalid effect identity")
        with self.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            if not db.execute("SELECT 1 FROM effects WHERE run=? AND idx=?", (run, index)).fetchone():
                if db.execute("SELECT COUNT(*) FROM effects").fetchone()[0] >= self.limit:
                    raise InvalidEvidence("effect ledger capacity exhausted")
            db.execute("INSERT INTO effects VALUES (?,?,1,?,?,?) ON CONFLICT(run,idx) DO UPDATE SET attempts=attempts+1,ts=excluded.ts,boot=excluded.boot,ticks=excluded.ticks", (run,index,now,boot,ticks))
    def rows(self, run):
        with self.connect() as db:
            return [list(row) for row in db.execute("SELECT idx,attempts FROM effects WHERE run=? ORDER BY idx", (run,))]
    def starts(self, run):
        with self.connect() as db:
            return [dict(index=i,boot=b,ticks=t,ts=ts) for i,b,t,ts in db.execute("SELECT idx,boot,ticks,ts FROM effects WHERE run=? ORDER BY idx",(run,))]
    def expire(self, now, retention=900):
        with self.connect() as db: db.execute("DELETE FROM effects WHERE ts<?", (now-retention,))


def audit_effects(count, ledgers):
    seen, attempts = set(), 0
    for ledger in ledgers:
        local = set()
        for index, executions in ledger:
            if type(index) is not int or not 0 <= index < count or index in local or type(executions) is not int or executions < 1:
                raise InvalidEvidence("invalid independent effect receipt")
            local.add(index); seen.add(index); attempts += executions
    if seen != set(range(count)): raise InvalidEvidence("accepted successes lack exact independent effects")
    return dict(effects=len(seen), attempts=attempts, repeated_attempts=attempts-len(seen))


def sampled_chunks(count, chunk_size, seed):
    """The chunks a drained run's history check reads (#1415): all of a small
    run, otherwise the first, the last and CHUNK_SAMPLE more picked by a
    generator seeded with the run's name, so a rerun reads the same ones."""
    chunks = -(-count // chunk_size)
    if chunks <= CHUNK_SAMPLE + 2: return list(range(chunks))
    middle = random.Random(seed).sample(range(1, chunks - 1), CHUNK_SAMPLE)
    return sorted({0, chunks - 1, *middle})


def check_chunk(chunk, chunk_size, count, rows):
    """A chunk's accepted results: each of its tasks exactly once, every one from
    the same grant. Two grants in one chunk mean the council accepted the chunk
    twice. Returns that grant's attempt."""
    start = chunk * chunk_size
    if [row.get("index") for row in rows] != list(range(start, min(start + chunk_size, count))):
        raise InvalidEvidence(f"chunk {chunk} results do not hold each task exactly once")
    grants = {row.get("grant_attempt") for row in rows}
    if len(grants) != 1: raise InvalidEvidence(f"chunk {chunk} was accepted from more than one grant: {sorted(map(str, grants))}")
    grant = grants.pop()
    if type(grant) is not int or grant < 1: raise InvalidEvidence(f"chunk {chunk} has no valid grant attempt")
    return grant


def explain_effects(rows, ledgers):
    """A task whose chunk was granted only once ran no more often than its
    accepted attempts. Running it again needs a re-grant, after a lost node."""
    executions = {}
    for ledger in ledgers:
        for index, count in ledger: executions[index] = executions.get(index, 0) + count
    for row in rows:
        ran = executions.get(row["index"], 0)
        if row["grant_attempt"] == 1 and ran > row["attempts"]:
            raise InvalidEvidence(f'task {row["index"]} ran {ran} times but its only grant accepted {row["attempts"]} attempts')


def serve(path, token, address, port):
    ledger = EffectLedger(path)
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_): pass
        def do_GET(self):
            if self.path != "/health" or not hmac.compare_digest(self.headers.get("Authorization", ""), "Bearer "+token):
                self.send_error(403); return
            self.send_response(200); self.send_header("Content-Length", "0"); self.end_headers()
        def do_POST(self):
            if not hmac.compare_digest(self.headers.get("Authorization", ""), "Bearer " + token):
                self.send_error(403); return
            pieces = self.path.split("/")
            try:
                if len(pieces) != 4 or pieces[1] != "effect" or self.headers.get("Content-Length") != "0":
                    raise InvalidEvidence("invalid effect request")
                boot=self.headers.get("X-Soak-Boot",""); ticks=int(self.headers.get("X-Soak-Ticks","0"))
                if not re.fullmatch(r"[a-f0-9-]{36}",boot) or ticks<=0: raise InvalidEvidence("missing start identity")
                now = int(time.time()); ledger.expire(now); ledger.accept(pieces[2], int(pieces[3]), now,boot,ticks)
            except (ValueError, sqlite3.Error): self.send_error(409); return
            self.send_response(200); self.send_header("Content-Length", "0"); self.end_headers()
    LedgerServer((address, port), Handler).serve_forever()


# Each operation has a strict socket deadline; threads cannot linger indefinitely.
class LedgerServer(ThreadingHTTPServer):
    daemon_threads = True
    slots = threading.BoundedSemaphore(32)
    def server_bind(self):
        # HTTPServer's own looks up the address's name before it listens, which
        # took 35 s on one host (#3051). This file is copied alone into the
        # guests, so it can't import no_lookup_http.py.
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]
    def process_request(self, request, peer):
        if not self.slots.acquire(blocking=False):
            self.shutdown_request(request); return
        try: super().process_request(request, peer)
        except BaseException:
            self.slots.release(); raise
    def process_request_thread(self, request, peer):
        try: super().process_request_thread(request, peer)
        finally: self.slots.release()
    def get_request(self):
        connection, peer = super().get_request(); connection.settimeout(3); return connection, peer


class Campaign:
    def __init__(self, directory, api, auditors, token, ledger_reader=None, activity_reader=None,
                 load="calibration", target_rate=None):
        if load not in LOADS: raise InvalidEvidence("unknown job load")
        if load == "target" and (target_rate is None or target_rate < TARGET_FLOOR):
            raise InvalidEvidence("the target load needs a rate of at least %d/s" % TARGET_FLOOR)
        if load == "day" and (target_rate is None or target_rate < DAY_FLOOR):
            raise InvalidEvidence("the day load needs a rate of at least %d/s (a billion host-job tasks a day)" % DAY_FLOOR)
        self.directory, self.api, self.auditors, self.token = Path(directory), api, auditors, token
        self.ledger_reader = ledger_reader
        self.activity_reader = activity_reader
        self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.path = self.directory / "state.json"
        if self.path.exists():
            self.state = json.loads(self.path.read_text())
            if self.state["auditors"] != auditors or self.state.get("schema") != 2 or self.state.get("cluster") != getattr(api,"identity","test") or self.state.get("verifier") != hashlib.sha256(token.encode()).hexdigest() \
                    or self.state.get("load","calibration") != load or self.state.get("target_rate") != target_rate:
                raise InvalidEvidence("campaign configuration changed on resume")
            if self.state.get("stopped"): raise InvalidEvidence("cannot resume a drained job campaign")
            self.state["resume_grace_until"] = int(time.time())+180
            if hasattr(api, "fallbacks") and self.state.get("api_fallbacks"):
                api.fallbacks = json.loads(json.dumps(self.state["api_fallbacks"]))
        else:
            self.state = dict(schema=2, cluster=getattr(api,"identity","test"), verifier=hashlib.sha256(token.encode()).hexdigest(), campaign=uuid.uuid4().hex[:12], auditors=auditors,
                              sequence=0, active={}, coverage={m:{} for m in MODES},
                              progress={m:{"succeeded":0,"retried":0,"last_progress":int(time.time())} for m in MODES},
                              errors=[], totals={}, stopped=False, cron_registered=False, discovered={}, fault_offset=0,
                              load=load, target_rate=target_rate, started=int(time.time()),
                              metrics=dict(million_wall_seconds=[], start_lag_ms_counts=[0]*16, quiet_start_lag_ms_counts=[0]*16,
                                           state_bytes_max=0, raft=None))
            self.save()
    def save(self): atomic(self.path, self.state)
    def error(self, message, refused=None):
        """Record a campaign error once. `refused` is the summary body the
        controller refused, kept next to the error so the refusal can be
        diagnosed afterwards (#968)."""
        message=message[:400]
        if message not in self.state["errors"]:
            self.state["errors"].append(message); self.state["errors"] = self.state["errors"][-32:]
            if refused is not None:
                folder=self.directory/"refused"; folder.mkdir(mode=0o700,exist_ok=True)
                saved=sorted(folder.iterdir())
                if len(saved)<32:
                    atomic(folder/("%02d.json" % len(saved)),dict(error=message,ts=int(time.time()),summary=refused))
        self.save()
    def prepare(self, mode, profile, purpose, now):
        key = mode + ":" + profile
        if key in self.state["active"]: raise InvalidEvidence("profile already has a pending intent")
        if self.retained(now) >= RETAINED_RUNS:
            raise BudgetExhausted(f"retained run budget exhausted ({RETAINED_RUNS} runs active or finished "
                                  f"within the candidate's {RETENTION_SECS} s retention)")
        self.state["sequence"] += 1
        intent = dict(mode=mode, profile=profile, purpose=purpose, created=now,
                      name=f'soak-{self.state["campaign"]}-{self.state["sequence"]}',
                      request_id=f'{self.state["campaign"]}:{self.state["sequence"]}', id=None, previous=None)
        self.state["active"][key] = intent; self.save()
        return intent
    def retained(self, now):
        """Runs the campaign holds: active ones, and drained ones the candidate still keeps."""
        finished = [ts for ts in self.state.setdefault("finished", []) if now - ts < RETENTION_SECS]
        self.state["finished"] = finished
        return len(self.state["active"]) + len(finished)
    def targeted(self, intent):
        """Whether this intent is a throughput run: the target load's fast
        short runs, or the day load's host-job work."""
        load = self.state.get("load")
        modes = TARGET_CAPS if load == "target" else ("process",) if load == "day" else ()
        return intent["mode"] in modes and intent["profile"] == "short" and intent["purpose"] == "work"
    def body(self, intent):
        mode, profile, purpose = (intent[key] for key in ("mode", "profile", "purpose"))
        count = 512 if profile == "long" else 262144
        chunk = 1 if profile == "long" else 64
        script = "sleep 20" if profile == "long" else "sleep 0.02"
        # Two resource profiles a runtime, so each runtime runs two executor
        # shapes side by side. Long runs asked 64 MiB until the soak node's
        # admission budget ran out (test_soak_admission_budget.py); their
        # `sleep 20` needs no more than 32, and runc init fits in that (#1957).
        template = dict(runtime=mode, cpu="25m-1", memory="40Mi" if profile == "long" else "32Mi", namespace="default")
        tasks = dict(count=count, chunk_size=chunk, max_attempts=3, task_timeout_secs=60,
                     per_node_concurrency=CAPS[mode]-1 if profile == "long" else 1)
        if self.targeted(intent):
            # The bench's no-op command, in million-task arrays: the wall time
            # of each one is an M8 measurement.
            script = "true"
            if self.state.get("load") == "day":
                tasks.update(count=DAY_ARRAY_TASKS, chunk_size=1000, per_node_concurrency=DAY_CONCURRENCY)
            else:
                tasks.update(count=MILLION, chunk_size=1000, per_node_concurrency=TARGET_CAPS[mode])
        if purpose != "work":
            count = 8 if purpose in ("audit", "cancel") else 1
            tasks.update(count=count,chunk_size=1,max_attempts=1,per_node_concurrency=1)
        effect_script = 'SOAK_BOOT=$(cat /proc/sys/kernel/random/boot_id); SOAK_TICKS=$("$SOAK_BUSYBOX" awk "{print \\$22}" /proc/$$/stat); ack_effect() { for url in $SOAK_AUDIT_URLS; do "$SOAK_BUSYBOX" wget -q -T 1 --header "Authorization: Bearer $SOAK_AUDIT_TOKEN" --header "X-Soak-Boot: $SOAK_BOOT" --header "X-Soak-Ticks: $SOAK_TICKS" --post-data="" -O /dev/null "$url/effect/$SOAK_EFFECT_RUN/$1" && return 0; done; return 8; }; ack_effect "$1" || exit 8; '
        if purpose in ("audit","timeout","cancel") or mode=="runc" and profile=="long":
            template["env"] = dict(SOAK_AUDIT_URLS=" ".join(self.auditors), SOAK_AUDIT_TOKEN=self.token, SOAK_EFFECT_RUN=intent["name"])
        if purpose == "audit":
            script = effect_script + "exit 0"
            tasks["max_attempts"] = 10
        elif purpose == "failure": script = "exit 7"; tasks["max_attempts"] = 2
        elif purpose == "timeout":
            # Output from a killed helper is not dependable launch evidence.
            # A committed independent start effect distinguishes a real deadline
            # from a failed/slow launch that happened to produce no exit code.
            script = effect_script + "sleep 30 & wait"; tasks["task_timeout_secs"] = 3
        elif purpose == "limit":
            script = "exec \"$SOAK_BUSYBOX\" awk 'BEGIN { for(i=0;;i++) a[i]=sprintf(\"%01024d\",i) }'"
            # The awk grows until the limit kills it. A fresh runc job's limit
            # covers runc init too, which needs up to 12.7 MiB with Ubuntu
            # 26.04's runc 1.4, so 8 MiB never got the fixture started (#1957).
            template["memory"] = "32Mi"; tasks["task_timeout_secs"] = 15
        elif purpose == "cancel": script = effect_script+"sleep 20"
        elif mode=="runc" and profile=="long": script=effect_script+script
        if mode != "process":
            template["image"] = IMAGE
            # /tmp is fresh per command for both container contracts.
            if purpose == "work" and profile == "short":
                script = "test ! -e /tmp/soak-task-leak || exit 9; touch /tmp/soak-task-leak; " + script
            template["command"] = ["/bin/busybox", "sh", "-c", script, "soak", "{index}"]
        else:
            template["exec"] = HOST_EXEC
            template["command"] = ["sh", "-c", script, "soak", "{index}"]
        template.setdefault("env",{})["SOAK_BUSYBOX"]=HOST_EXEC if mode=="process" else "/bin/busybox"
        return dict(name=intent["name"],namespace="default",request_id=intent["request_id"],
                    definition=dict(template=template,tasks=tasks,replay_unknown=profile!="long"))
    def admit(self, intent):
        result = self.api.request("POST", "/v1/jobs/runs", self.body(intent))
        identity = number(result,"batch_id")
        if not identity: raise InvalidEvidence("admission returned no positive identity")
        intent["id"] = identity; self.save()
    def replay_decisions(self, intent, summary):
        owners = summary.get("unknown_owners", [])
        if owners and intent["profile"] != "long": raise InvalidEvidence("replayable fixture became unknown")
        for row in owners:
            if not re.fullmatch(r"[a-f0-9]{64}",row.get("grant_digest", "")) or not row.get("node"):
                raise InvalidEvidence("unknown owner lacks bound fingerprint")
        before = intent.get("fenced_owners")
        intent["fenced_owners"] = copy.deepcopy(owners); self.save()
        return owners if owners and before == owners else []
    def acknowledge(self, identity, owner, reason, now):
        key=str(identity)+":"+owner["node"]+":"+owner["grant_digest"]
        decisions=self.state.setdefault("replay_decisions",{})
        if key not in decisions:
            if len(decisions)>=512: raise InvalidEvidence("operator decision evidence bound exhausted")
            decisions[key]=dict(run=identity,node=owner["node"],grant_digest=owner["grant_digest"],reason=reason,ts=now,accepted=False)
            self.save() # Intent before sending; a lost reply reuses this fence.
        self.api.request("POST",f'/v1/jobs/runs/{identity}/replay',dict(node=owner["node"],grant_digest=owner["grant_digest"],acknowledged=True))
        decisions[key]["accepted"]=True
        self.state["totals"]["operator_replay_decisions"]=sum(row["accepted"] for row in decisions.values())
        self.save()
    def fallbacks(self):
        """The API's fallback counts, kept in state so a resumed controller adds to them."""
        counts = getattr(self.api, "fallbacks", None)
        if counts is None: return self.state.get("api_fallbacks", dict(missed={}, answered={}))
        with self.api.fallback_lock:
            self.state["api_fallbacks"] = json.loads(json.dumps(counts))
        return self.state["api_fallbacks"]
    def publish(self, now, fault=False):
        atomic(self.directory / "snapshot.json",dict(heartbeat=now,errors=self.state["errors"],
               active=list(self.state["active"].values()),progress=self.state["progress"],coverage=self.state["coverage"],
               totals=self.state["totals"],stopped=self.state["stopped"],fault_window=fault,
               load=self.state.get("load","calibration"),target_rate=self.state.get("target_rate"),
               started=self.state.get("started"),metrics=self.state.get("metrics",{}),
               fresh_activity=self.state.get("fresh_activity",[]),discovered=self.state["discovered"],
               per_node=self.state.get("per_node",{}),hour_marks=self.state.get("hour_marks",[]),
               api_fallbacks=self.fallbacks(),stop_requested_at=self.state.get("stop_requested_at"),last_fault=self.state.get("last_fault",0),resume_grace_until=self.state.get("resume_grace_until",0)))
    def step(self, now, fault=False, stop=False):
        if fault: self.state["last_fault"]=now
        self.publish(now, fault)
        if fault:
            # A run that lived through any part of a fault window doesn't
            # count towards the quiet-cluster job-start SLO (#1438).
            for intent in self.state["active"].values(): intent["fault_overlap"]=True
        if not stop:
            try:
                for mode in MODES:
                    for profile in ("short", "long"):
                        if mode+":"+profile not in self.state["active"]:
                            coverage = self.state["coverage"][mode]
                            purpose = "work" if profile == "long" else next((p for p in PURPOSES if not coverage.get(p)), "work")
                            self.prepare(mode, profile, purpose, now)
            except BudgetExhausted as error:
                # Keep polling the runs already admitted: they still drain and
                # free their slots, and a run left unpolled for an hour is
                # pruned before the drain can see it (#989).
                self.error(str(error))
        intents = list(self.state["active"].values())
        if self.activity_reader is not None:
            try:
                activity=self.activity_reader(intents)
                self.state["fresh_activity"]=activity
                for intent in intents:
                    if intent["mode"]=="runc" and intent["purpose"]=="cancel" and any(row["id"]==intent["id"] for row in activity):
                        intent["verified_start"]=True
            except Unavailable: self.state["fresh_activity"]=[]
        def poll(intent):
            if intent["id"] is None:
                if stop:
                    # Resolve the original request even during drain. Its effect may already exist.
                    return ("admit", self.api.request("POST","/v1/jobs/runs",self.body(intent)))
                return ("admit", self.api.request("POST","/v1/jobs/runs",self.body(intent)))
            if stop or intent["purpose"] == "cancel" and ((intent.get("previous") or {}).get("active_commands",0) or intent.get("verified_start")):
                self.api.request("POST",f'/v1/batch/{intent["id"]}/cancel')
            return ("summary",self.api.request("GET",f'/v1/batch/{intent["id"]}'))
        with ThreadPoolExecutor(max_workers=6) as workers:
            answers = list(workers.map(lambda intent: self.attempt(poll,intent),intents))
        for intent, answer in zip(intents, answers):
            if answer is None: continue
            kind, value = answer
            try:
                if kind == "error": raise InvalidEvidence(value)
                if kind == "gone":
                    # Pruned after it finished (an hour on, or sooner when
                    # newer runs push it out) or lost: the candidate can't
                    # tell us which. Polling it again can't either, so it
                    # leaves the campaign. Only a drain the controller saw
                    # counts; anything else is an unknown outcome (#989).
                    last=intent["previous"]
                    del self.state["active"][intent["mode"]+":"+intent["profile"]]
                    if last is not None and drained(last) and stop:
                        self.state["coverage"][intent["mode"]]["drain"]=True; self.save(); continue
                    seen=("never observed" if last is None else
                          f'last seen {last["succeeded"]}/{last["total"]} succeeded, '
                          +("drained before its verdict was read" if drained(last) else "not drained"))
                    raise InvalidEvidence(f"the candidate no longer has this run ({value}); {seen}, so its outcome is unknown")
                if kind == "admit":
                    identity=number(value,"batch_id")
                    if not identity: raise InvalidEvidence("admission returned no positive identity")
                    intent["id"]=identity; self.save(); continue
                old=intent["previous"]
                validate_summary(value,old,self.body(intent)["definition"]["tasks"]["per_node_concurrency"])
                template=self.body(intent)["definition"]["template"]
                if value.get("runtime")!=intent["mode"] or value.get("cpu_request_millicores")!=25 or value.get("memory_request_bytes")!=int(template["memory"][:-2])*(1<<20):
                    raise InvalidEvidence("candidate changed the admitted runtime or resource profile")
                if value["batch_id"] != intent["id"] or value.get("name") != intent["name"]:
                    raise InvalidEvidence("summary is for another admitted job")
                if intent["purpose"] in ("work","audit","cancel") and value["failed"] and not intent.get("failed_at"):
                    # Reported once, with the first failed task's cause, and
                    # the run stays in the campaign until it drains: raising
                    # on every poll kept it there forever, so the final drain
                    # could never finish (V02 candidate 3, run 26).
                    intent["failed_at"]=now
                    self.error(f'{intent["mode"]} {intent["profile"]} {intent["purpose"]} ({intent["id"]}): '
                               "unexpected terminal failure in ordinary campaign work"+self.failure_cause(intent["id"]))
                progress=self.state["progress"][intent["mode"]]
                delta=value["succeeded"]-(old["succeeded"] if old else 0)
                progress["succeeded"]+=delta
                progress["retried"]+=value["retried"]-(old["retried"] if old else 0)
                if value.get("retry_causes") is not None:
                    before=(old or {}).get("retry_causes") or {}
                    totals=progress.setdefault("retry_causes",{key:0 for key in CAUSES})
                    for key in CAUSES: totals[key]=totals.get(key,0)+value["retry_causes"][key]-before.get(key,0)
                if delta:
                    progress.setdefault("first_progress",now)
                    progress["latest_success"]=now
                    coverage=self.state["coverage"][intent["mode"]]
                    coverage["profile:"+intent["profile"]]=True
                    coverage["profiles"]=all(coverage.get("profile:"+p) for p in ("short","long"))
                    if intent["purpose"]=="work" and intent["profile"]=="short" and value["succeeded"]>=2:
                        coverage["reuse"]=True
                if delta or fault: progress["last_progress"]=now
                if self.state.get("load")=="day" and intent["mode"]=="process": self.count_nodes(intent,value)
                intent["previous"]=value
                intent["observed_at"]=int(time.time())
                for owner in self.replay_decisions(intent,value):
                    # Deliberate operator action for the known replay-safe long fixture,
                    # only after two observations of the same fenced grant. Never general replay.
                    self.acknowledge(intent["id"],owner,"known replay-safe long fixture, two identical fenced observations",now)
                    self.state["coverage"][intent["mode"]]["unknown"]=True
                if not drained(value): continue
                self.record_metrics(value,quiet=not intent.get("fault_overlap"))
                rows=[]
                if intent["purpose"] in ("failure","timeout","limit") and not stop:
                    page=self.api.request("GET",f'/v1/batch/{intent["id"]}/results?limit=1&index=0')
                    if page.get("truncated"): raise InvalidEvidence("failure result incomplete")
                    if page.get("unreachable"):
                        # The node holding the row may be restarting after a
                        # fault: read it again on a later poll, within a bound.
                        since=intent.setdefault("result_unreachable_since",now); self.save()
                        if now-since<RESULT_UNREACHABLE_GRACE: continue
                        raise InvalidEvidence("failure result incomplete: "+", ".join(map(str,page["unreachable"]))
                                              +f" unreachable for {now-since} s")
                    rows=page["rows"]
                    if intent["purpose"] == "timeout" and len(rows)==1:
                        if self.ledger_reader is None: raise InvalidEvidence("deadline start verifier unavailable")
                        audit_effects(1,self.ledger_reader(intent["name"]))
                        rows[0]["started_effect"]=True
                if not stop and not intent.get("failed_at"):
                    judge_terminal(intent["purpose"],value,rows)
                    history=None
                    if intent["purpose"] in ("work","audit"):
                        history=self.read_chunks(intent,value,now)
                        if history is None: continue
                    if intent["purpose"] == "audit":
                        if self.ledger_reader is None: raise InvalidEvidence("independent ledger unavailable")
                        receipts=self.ledger_reader(intent["name"])
                        proof=audit_effects(value["total"],receipts)
                        explain_effects([row for _,_,chunk_rows in history for row in chunk_rows],receipts)
                    if intent.get("job_faults") and not account_job_faults(self,intent,value,now): continue
                    if history is not None: self.record_chunks(intent,history)
                    if intent["purpose"] == "audit":
                        self.state["totals"]["audit_attempts"]=self.state["totals"].get("audit_attempts",0)+proof["attempts"]
                    coverage=self.state["coverage"][intent["mode"]]
                    coverage[intent["purpose"] if intent["purpose"]!="work" else "reuse"]=True
                    coverage["profile:"+intent["profile"]]=True
                    coverage["profiles"]=all(coverage.get("profile:"+p) for p in ("short","long"))
                self.state["coverage"][intent["mode"]]["drain"]=True
                del self.state["active"][intent["mode"]+":"+intent["profile"]]
                self.state.setdefault("finished",[]).append(now)
                self.save()
            except Unavailable: pass
            except (InvalidEvidence,KeyError,TypeError) as error:
                self.error(f'{intent["mode"]} {intent["profile"]} {intent["purpose"]} ({intent["id"]}): {error}',
                           value if kind=="summary" else None)
        if self.state.get("load")=="day": self.mark_hours(now)
        self.save(); self.publish(int(time.time()),fault)
        return not self.state["active"]
    def read_chunks(self, intent, value, now):
        """The sampled chunks of a drained run, each checked for exactly-once
        completion from one grant (#1415), as (chunk, grant, rows). None while
        a chunk's node is unreachable within RESULT_UNREACHABLE_GRACE."""
        size=self.body(intent)["definition"]["tasks"]["chunk_size"]; count=value["total"]
        history=[]
        for chunk in sampled_chunks(count,size,intent["name"]):
            start=chunk*size
            query=f"limit={min(size,count-start)}"+(f"&after={start-1}" if start else "")
            page=self.api.request("GET",f'/v1/batch/{intent["id"]}/results?{query}')
            if page.get("unreachable"):
                since=intent.setdefault("result_unreachable_since",now); self.save()
                if now-since<RESULT_UNREACHABLE_GRACE: return None
                raise InvalidEvidence(f"chunk {chunk} results incomplete: "+", ".join(map(str,page["unreachable"]))
                                      +f" unreachable for {now-since} s")
            history.append((chunk,check_chunk(chunk,size,count,page["rows"]),page["rows"]))
        return history
    def record_chunks(self, intent, history):
        """Keep each checked chunk's grant as evidence, and count the re-granted ones."""
        totals=self.state["totals"]
        totals["chunks_checked"]=totals.get("chunks_checked",0)+len(history)
        totals["chunks_regranted"]=totals.get("chunks_regranted",0)+sum(grant>1 for _,grant,_ in history)
        with open(self.directory/"chunk-history.jsonl","a") as evidence:
            for chunk,grant,chunk_rows in history:
                evidence.write(json.dumps(dict(run=intent["name"],id=intent["id"],mode=intent["mode"],profile=intent["profile"],
                                               purpose=intent["purpose"],chunk=chunk,grant_attempt=grant,tasks=len(chunk_rows)))+"\n")
    def count_nodes(self, intent, value):
        """Add each node's new host-job successes in this run (#1032), the
        way relish bench counts them (#1362): a counter that went backwards
        means the node restarted and reopened the run, so all of it is new.
        The last value seen lives on the intent, which goes when the run
        drains, so the state stays bounded however many runs a day has."""
        nodes=self.state.setdefault("per_node",{})
        seen=intent.setdefault("node_succeeded",{})
        for view in value.get("nodes",[]):
            name=view.get("node"); succeeded=(view.get("counters") or {}).get("succeeded")
            if not isinstance(name,str) or type(succeeded) is not int or succeeded<0: continue
            entry=nodes.setdefault(name,dict(succeeded=0,slots=0,restarted=False))
            before=seen.get(name,0)
            if succeeded<before:
                entry["restarted"]=True; delta=succeeded
            else:
                delta=succeeded-before
            entry["succeeded"]+=delta
            if type(view.get("slots")) is int: entry["slots"]=max(entry["slots"],view["slots"])
            seen[name]=succeeded
    def mark_hours(self, now):
        """Note the host-job successes on each hour from the campaign's start,
        for the day run's hourly rates and its slowdown check."""
        marks=self.state.setdefault("hour_marks",[])
        started=self.state.get("started") or now
        if len(marks)<MAX_HOUR_MARKS and now>=started+len(marks)*3600:
            marks.append([now,self.state["progress"]["process"]["succeeded"]])
    def failure_cause(self, identity):
        """The first failed task's attempts, exit code and first output line,
        as a suffix for the campaign error, or nothing when the candidate
        can't say. The cause is gone once the run's details expire."""
        try:
            page=self.api.request("GET",f"/v1/batch/{identity}/results?failed=true&limit=1")
            row=page["rows"][0]
            index=int(row["index"])
            exit_code=row.get("exit_code")
            cause=f': task {index} after {int(row["attempts"])} attempt(s), '+("no exit code" if exit_code is None else f"exit {exit_code}")
        except (Unavailable,InvalidEvidence,KeyError,IndexError,TypeError,ValueError):
            return ""
        try:
            output=self.api.request("GET",f"/v1/batch/{identity}/tasks/{index}/logs",raw=True)
        except (Unavailable,InvalidEvidence):
            return cause
        first=next((line.strip() for line in output.splitlines() if line.strip()),"")
        return cause+(": "+first[:200] if first else "")
    def record_metrics(self, value, quiet=True):
        """Fold one drained run's M8 measurements into the bounded campaign record.

        Every run's start lag counts for M8; only a `quiet` run's, one no
        fault window overlapped, counts for the job-start SLO (#1438)."""
        metrics=self.state.setdefault("metrics",dict(million_wall_seconds=[],start_lag_ms_counts=[0]*16,quiet_start_lag_ms_counts=[0]*16,state_bytes_max=0,raft=None))
        if value["total"]==MILLION and value["succeeded"]==MILLION and type(value.get("elapsed_seconds")) is int:
            metrics["million_wall_seconds"]=(metrics["million_wall_seconds"]+[value["elapsed_seconds"]])[-64:]
        for node in value.get("nodes",[]):
            counts=node.get("counters",{}).get("start_lag_ms_counts")
            if isinstance(counts,list) and len(counts)==16 and all(type(c) is int and c>=0 for c in counts):
                metrics["start_lag_ms_counts"]=[a+b for a,b in zip(metrics["start_lag_ms_counts"],counts)]
                if quiet:
                    quiet_counts=metrics.setdefault("quiet_start_lag_ms_counts",[0]*16)
                    metrics["quiet_start_lag_ms_counts"]=[a+b for a,b in zip(quiet_counts,counts)]
        if type(value.get("state_bytes")) is int:
            metrics["state_bytes_max"]=max(metrics["state_bytes_max"],value["state_bytes"])
    def sample_raft(self, council, now):
        """Keep the first and latest Raft log index the cluster reported."""
        index=council.get("last_log_index") if isinstance(council,dict) else None
        if type(index) is not int: return
        metrics=self.state.setdefault("metrics",dict(million_wall_seconds=[],start_lag_ms_counts=[0]*16,quiet_start_lag_ms_counts=[0]*16,state_bytes_max=0,raft=None))
        raft=metrics.get("raft") or dict(first=[now,index],leaders=[])
        raft["last"]=[now,index]
        leader=council.get("leader")
        if leader and leader not in raft["leaders"]: raft["leaders"]=(raft["leaders"]+[leader])[-16:]
        metrics["raft"]=raft
    def attempt(self, callback, intent):
        try: return callback(intent)
        except Unavailable: return None
        except Gone as error: return ("gone", str(error))
        except (InvalidEvidence,KeyError,TypeError) as error:
            return ("error", str(error))


def match_activity(samples, now):
    receipts=[(name,row) for sample in samples for name,rows in sample["starts"].items() for row in rows]
    result=[]
    for sample in samples:
        if not 0<=now-sample.get("ts",now)<=15: continue
        for owner in sample["owners"]:
            if any(name==owner["name"] and row["index"]==owner["index"] and row["boot"]==owner["boot"]
                   and row["ticks"] in owner["ticks"] for name,row in receipts):
                result.append(dict(node=sample["node"],id=owner["run"],instance=owner["id"],generation=owner["generation"],
                                   boot=owner["boot"],ticks=owner["ticks"],observed_at=sample.get("ts",now)))
    return result


def findings(snapshot, now, fault_window):
    if not isinstance(snapshot,dict): return ["job controller evidence missing"]
    if snapshot.get("stopped") is not True and now-snapshot.get("heartbeat",0)>90:
        return ["job controller heartbeat stale"]
    problems=list(snapshot.get("errors",[]))
    if not fault_window and snapshot.get("stopped") is not True and now>=snapshot.get("resume_grace_until",0):
        for mode in MODES:
            progress=snapshot.get("progress",{}).get(mode)
            if not progress or now-progress.get("last_progress",0)>180:
                problems.append(mode+" has no accepted progress in a healthy recovery interval")
            if progress and progress.get("last_cron_progress") and now-max(progress["last_cron_progress"],snapshot.get("last_fault",0))>300:
                problems.append(mode+" cron has no new accepted occurrence in a healthy recovery interval")
    return problems


def percentile(counts, fraction):
    """Upper bound of the bucket holding the given fraction; None if empty or +Inf."""
    total=sum(counts)
    if not total: return None
    seen=0
    for bound,count in zip(BUCKETS,counts):
        seen+=count
        if seen>=fraction*total: return bound
    return None


def report(snapshot):
    """The job qualification report: rates, retry causes, audited effects and M8 metrics.

    M8 measurements are recorded, never gated (D18-C). The accepted rate gates
    only the target load."""
    if not isinstance(snapshot,dict): return dict(schema=1,complete=False)
    progress=snapshot.get("progress",{})
    started=snapshot.get("started") or snapshot.get("heartbeat",0)
    ended=snapshot.get("stop_requested_at") or snapshot.get("heartbeat",started)
    elapsed=max(1,ended-started)
    accepted={mode:progress.get(mode,{}).get("succeeded",0) for mode in MODES}
    retries={mode:progress.get(mode,{}).get("retried",0) for mode in MODES}
    causes={mode:progress.get(mode,{}).get("retry_causes") for mode in MODES}
    totals=snapshot.get("totals",{})
    metrics=snapshot.get("metrics") or {}
    raft=metrics.get("raft") or {}
    raft_rate=None
    if raft.get("first") and raft.get("last") and raft["last"][0]>raft["first"][0]:
        raft_rate=(raft["last"][1]-raft["first"][1])/(raft["last"][0]-raft["first"][0])
    lag=metrics.get("start_lag_ms_counts") or [0]*16
    quiet_lag=metrics.get("quiet_start_lag_ms_counts") or [0]*16
    rate=sum(accepted.values())/elapsed
    target=snapshot.get("target_rate")
    walls=metrics.get("million_wall_seconds") or []
    day=day_report(snapshot,elapsed,accepted["process"]) if snapshot.get("load")=="day" else None
    target_met=None if target is None else day["target_met"] if day else rate>=target
    return dict(schema=1,complete=snapshot.get("stopped") is True,load=snapshot.get("load","calibration"),
        target_rate=target,elapsed_seconds=elapsed,accepted_successes=accepted,day=day,
        accepted_successes_per_second=rate,target_met=target_met,
        retries=retries,retry_causes=causes,
        audited_attempts=totals.get("audit_attempts",0),
        chunks_checked=totals.get("chunks_checked",0),chunks_regranted=totals.get("chunks_regranted",0),
        api_fallbacks=snapshot.get("api_fallbacks") or dict(missed={},answered={}),
        operator_replay_decisions=totals.get("operator_replay_decisions",0),
        fault_markers=totals.get("fault_markers",0),errors=list(snapshot.get("errors",[])),
        job_faults=job_fault_report(snapshot),
        m8=dict(
            million_task_array_wall_seconds=dict(runs=len(walls),max=max(walls) if walls else None,
                                                 median=sorted(walls)[len(walls)//2] if walls else None),
            p99_start_lag_ms=percentile(lag,0.99),start_lag_samples=sum(lag),
            quiet_p99_start_lag_ms=percentile(quiet_lag,0.99) if sum(quiet_lag) else None,
            quiet_start_lag_samples=sum(quiet_lag),
            raft_entries_per_second=raft_rate,raft_leaders=raft.get("leaders",[]),
            raft_state_bytes_max=metrics.get("state_bytes_max") or None,
            targets=dict(million_task_array_wall_seconds=600,p99_start_lag_ms=1000,
                         raft_entries_per_second="recorded only; the batch target counts only task-array writes",
                         raft_state_bytes_per_million_tasks=256*1024,
                         bun_steady_rss_mib=dict(api_node=512,other_nodes=384),
                         leader_cpu_cores=1,executor_overhead_cores_per_node=0.5,
                         node_ledger_mib_per_million_tasks=64,retained_log_mb=50)))


def node_breakdown(per_node):
    """Each node's part of the host-job successes against its slot-weighted
    fair share, as relish bench reports it (#1362)."""
    total=sum(entry.get("succeeded",0) for entry in per_node.values())
    slots=sum(entry.get("slots",0) for entry in per_node.values())
    rows=[]
    for name,entry in sorted(per_node.items()):
        succeeded,own=entry.get("succeeded",0),entry.get("slots",0)
        rows.append(dict(node=name,successes=succeeded,slots=own,restarted=entry.get("restarted") is True,
                         share_percent=100*succeeded/total if total else 0.0,
                         fair_share_percent=100*own/slots if slots else 0.0,
                         # In whole numbers, so exactly 40% of three equal nodes' work is at the limit.
                         over_fair_share=succeeded*slots*100>own*total*(100+NODE_SHARE_TOLERANCE_PERCENT)))
    return dict(tolerance_percent=NODE_SHARE_TOLERANCE_PERCENT,nodes=rows,
                balanced=total>0 and not any(row["over_fair_share"] for row in rows))


def day_report(snapshot, elapsed, host):
    """The day run's numbers (#1032): accepted host-job successes against
    the target and the floor, each node's share, the rate in every full hour
    from the campaign's start, and the last hour against the first. The first
    hour includes the campaign's start and its host-job probes."""
    target=snapshot.get("target_rate") or DAY_DEFAULT_RATE
    rate=host/elapsed
    marks=snapshot.get("hour_marks") or []
    hourly=[(later[1]-earlier[1])/(later[0]-earlier[0]) for earlier,later in zip(marks,marks[1:]) if later[0]>earlier[0]]
    first=hourly[0] if hourly else None
    last=hourly[-1] if hourly else None
    slowdown_ok=(len(hourly)>=2 and last*100>=first*(100-DAY_SLOWDOWN_PERCENT)) if hourly else False
    return dict(host_successes=host,host_successes_per_second=rate,elapsed_seconds=elapsed,target_rate=target,floor_rate=DAY_FLOOR,
                day_equivalent=int(rate*86400),target_met=rate>=target,floor_met=rate>=DAY_FLOOR,
                per_node=node_breakdown(snapshot.get("per_node") or {}),hourly=hourly,first_hour=first,last_hour=last,
                slowdown_percent=DAY_SLOWDOWN_PERCENT,slowdown_ok=slowdown_ok)


def day_failures(day):
    """What fails a day run, beyond the campaign's own coverage and drain."""
    problems=[]
    if not day["target_met"]:
        problems.append("host-job rate %s/s is below the %s/s target (%s: %s a day)"
                        % (format(day["host_successes_per_second"],",.1f"),day["target_rate"],
                           "the billion-a-day floor holds" if day["floor_met"] else "below the billion-a-day floor too",
                           format(day["day_equivalent"],",")))
    if not day["per_node"]["nodes"]:
        problems.append("no per-node host-job successes recorded")
    for row in day["per_node"]["nodes"]:
        if row["over_fair_share"]:
            problems.append("%s took %.1f%% of the host-job successes, over its fair share of %.1f%% plus %d%%"
                            % (row["node"],row["share_percent"],row["fair_share_percent"],day["per_node"]["tolerance_percent"]))
    if len(day["hourly"])<2:
        problems.append("fewer than two full hours of host-job rates, so no slowdown check")
    elif not day["slowdown_ok"]:
        problems.append("the last hour ran at %s/s, more than %d%% below the first hour's %s/s"
                        % (format(day["last_hour"],",.1f"),day["slowdown_percent"],format(day["first_hour"],",.1f")))
    return problems


def coverage_failures(snapshot, nodes=(), kinds=FAULT_KINDS):
    if not isinstance(snapshot,dict): return ["job qualification evidence missing"]
    problems=list(snapshot.get("errors",[]))
    day=snapshot.get("load")=="day"
    # A day run injects no faults, so it owes no fault overlap, no node is
    # lost and nothing becomes an unknown outcome to replay.
    if day: nodes,kinds=(),()
    required=[item for item in REQUIRED if not (day and item=="unknown")]
    for mode in MODES:
        coverage=snapshot.get("coverage",{}).get(mode,{})
        missing=[item for item in required if not coverage.get(item)]
        for node in nodes:
            if not coverage.get("fault:"+node): missing.append("active fault overlap on "+node)
        for kind in kinds:
            if not coverage.get("fault-kind:"+kind): missing.append("active "+kind+" overlap")
        if missing: problems.append(mode+" missing coverage: "+", ".join(missing))
    if snapshot.get("stopped") is not True or snapshot.get("active"):
        problems.append("job campaign did not positively drain before teardown")
    if snapshot.get("load")=="target":
        result=report(snapshot)
        if not result["target_met"]:
            problems.append("accepted rate %.1f/s is below the %s/s target" % (result["accepted_successes_per_second"],result["target_rate"]))
    if day:
        problems+=day_failures(report(snapshot)["day"])
    return problems


def active_runs(directory, target, now):
    """The runs the controller's snapshot shows active on `target` in the
    last 15 s: a summary's live commands there, or a fresh runc start."""
    try: snapshot=json.loads(Path(directory).joinpath("snapshot.json").read_text())
    except (OSError,ValueError): snapshot={}
    runs=[]
    if now-snapshot.get("heartbeat",0)<=15:
        for intent in snapshot.get("active",[]):
            summary=intent.get("previous") or {}
            if now-intent.get("observed_at",0)>15: continue
            for node in summary.get("nodes",[]):
                if node.get("node")==target and (node.get("counters",{}).get("active_commands") or 0)>0:
                    runs.append(dict(mode=intent["mode"],id=intent["id"]))
        for row in snapshot.get("fresh_activity",[]):
            if row.get("node")==target and 0<=now-row.get("observed_at",0)<=15:
                runs.append(dict(mode="runc",id=row["id"],instance=row["instance"],generation=row["generation"],boot=row["boot"],ticks=row["ticks"]))
    return runs


def mark(directory, target, kind, now, wait=0, clock=time.time, pause=time.sleep):
    """Record which runs were active on `target` as a fault of `kind` hit it,
    and return the modes that had none.

    A fault of a kind the coverage gate owes (GATED_KINDS) first waits up to
    `wait` seconds for a run of every mode on its node (#2105). Whether one
    runs at the instant of a fault is chance: a runc task on a node is often
    between commands, and 0.3.0 candidate 4 cut power three times with no
    runc run on the node, so its fast tier failed with nothing wrong. Any
    other label (a deploy-kill, an upgrade walk, a special) marks at once."""
    directory=Path(directory)
    started=now
    deadline=now+wait if kind.split(":")[-1] in GATED_KINDS else now
    while True:
        runs=active_runs(directory,target,now)
        missing=[mode for mode in MODES if mode not in {run["mode"] for run in runs}]
        if not missing or now>=deadline: break
        pause(min(OVERLAP_POLL_SECS,deadline-now))
        now=int(clock())
    with directory.joinpath("faults.jsonl").open("a") as file:
        file.write(json.dumps(dict(ts=now,target=target,kind=kind,runs=runs,waited=now-started))+"\n")
    return missing


def consume_faults(campaign):
    path=campaign.directory/"faults.jsonl"
    if not path.exists(): return
    with path.open() as file:
        file.seek(campaign.state["fault_offset"])
        for line in file.readlines():
            row=json.loads(line)
            for run in row["runs"]:
                campaign.state["coverage"][run["mode"]]["fault:"+row["target"]]=True
                label=row["kind"].split(":")[-1]
                campaign.state["coverage"][run["mode"]]["fault-kind:"+label]=True
            campaign.state["totals"]["fault_markers"]=campaign.state["totals"].get("fault_markers",0)+1
        campaign.state["fault_offset"]=file.tell()
    campaign.save()


# --- faults on the campaign's runs (the soak coverage plan's chunk E) ---------

def job_fault_target(snapshot, kind, exclude=()):
    """The long work run a job fault of `kind` should hit, from the
    controller's snapshot: admitted, not finished, with attempts running, in
    JOB_FAULT_MODES order, and within a mode one with commands running before
    one only holding executors. Runs named in `exclude` (ones the fault found
    already ended) are passed over. None when no run qualifies."""
    candidates={}
    for intent in (snapshot or {}).get("active",[]):
        last=intent.get("previous") or {}
        if intent.get("purpose")!="work" or intent.get("profile")!="long" or type(intent.get("id")) is not int: continue
        if last.get("done") is not False or not (last.get("active_commands") or last.get("held")): continue
        if intent.get("name") in exclude: continue
        chosen=candidates.get(intent.get("mode"))
        if chosen is None or (last.get("active_commands") and not (chosen.get("previous") or {}).get("active_commands")):
            candidates[intent.get("mode")]=intent
    return next((candidates[mode] for mode in JOB_FAULT_MODES[kind] if mode in candidates),None)


def mark_job_fault(directory, kind, run, identity, mode, now):
    """Tell the controller a job fault of `kind` hit run `identity`."""
    with Path(directory).joinpath("job-faults.jsonl").open("a") as file:
        file.write(json.dumps(dict(ts=now,kind=kind,run=run,id=identity,mode=mode))+"\n")


def note_job_fault_problem(totals, problem):
    problems=totals.setdefault("job_fault_problems",[])
    if len(problems)<JOB_FAULT_PROBLEMS: problems.append(problem[:300])


def consume_job_faults(campaign):
    """Attach each new job fault to the run it hit, with the retries that run
    had before it, so the run's accounting is checked when it drains."""
    path=campaign.directory/"job-faults.jsonl"
    if not path.exists(): return
    totals=campaign.state["totals"]
    with path.open() as file:
        file.seek(campaign.state.get("job_fault_offset",0))
        for line in file.readlines():
            row=json.loads(line)
            faults=totals.setdefault("job_faults",{kind:0 for kind in JOB_FAULT_KINDS})
            faults[row["kind"]]=faults.get(row["kind"],0)+1
            intent=next((intent for intent in campaign.state["active"].values() if intent.get("id")==row["id"]),None)
            if intent is None:
                # It drained between the harness's choice and this read: its
                # ordinary checks ran, but not the fault's.
                totals["job_faults_unchecked"]=totals.get("job_faults_unchecked",0)+1
                continue
            retried=(intent.get("previous") or {}).get("retried",0)
            intent.setdefault("job_faults",[]).append(dict(kind=row["kind"],ts=row["ts"],retried_before=retried))
        campaign.state["job_fault_offset"]=file.tell()
    campaign.save()


def job_fault_problems(faults, value, rows, chunk_size):
    """What a drained run that job faults hit got wrong: a task missing from
    its results or there twice, a chunk accepted from two grants, a task that
    failed or never ran, or a kill that no retry followed."""
    count=value["total"]
    indexes=[row.get("index") for row in rows]
    problems=[]
    if indexes!=list(range(count)):
        valid=[index for index in indexes if type(index) is int and 0<=index<count]
        problems.append(f"results hold {len(set(valid))} of {count} tasks, {len(valid)-len(set(valid))} of them twice"
                        +(f" and {len(indexes)-len(valid)} rows that are no task" if len(indexes)!=len(valid) else ""))
    else:
        for chunk in range(-(-count//chunk_size)):
            try: check_chunk(chunk,chunk_size,count,rows[chunk*chunk_size:(chunk+1)*chunk_size])
            except InvalidEvidence as error: problems.append(str(error))
    if value["succeeded"]!=count or value["failed"] or value["not_run"]:
        problems.append(f'{value["succeeded"]} of {count} tasks succeeded, {value["failed"]} failed, {value["not_run"]} never ran')
    kills=[fault["retried_before"] for fault in faults if fault["kind"]=="kill"]
    if kills and value["retried"]<=min(kills):
        problems.append(f'a kill left no retry: {value["retried"]} retries, as before it')
    return problems


def account_job_faults(campaign, intent, value, now):
    """Check a drained run that job faults hit, task by task, and count it.

    Returns False while a node holding its results is unreachable, within
    RESULT_UNREACHABLE_GRACE, so a later poll reads them again. A problem is
    recorded, not raised: these checks are on probation for 0.4.0's gate
    (maintainer decision, 5 December 2026), so they fail nothing yet."""
    faults=intent["job_faults"]; totals=campaign.state["totals"]
    count=value["total"]; size=campaign.body(intent)["definition"]["tasks"]["chunk_size"]
    rows=[]; problems=[]
    if count>JOB_FAULT_FULL_CHECK_TASKS:
        problems.append(f"{count} tasks is too many to read every result; only the sampled chunks were checked")
    while not problems and len(rows)<count:
        query=f"limit={min(RESULT_PAGE,count-len(rows))}"+(f'&after={rows[-1]["index"]}' if rows else "")
        page=campaign.api.request("GET",f'/v1/batch/{intent["id"]}/results?{query}')
        if page.get("unreachable"):
            since=intent.setdefault("job_fault_unreachable_since",now); campaign.save()
            if now-since<RESULT_UNREACHABLE_GRACE: return False
            problems.append("results unreachable on "+", ".join(map(str,page["unreachable"]))+f" for {now-since} s")
            break
        if not page.get("rows") or type(page["rows"][-1].get("index")) is not int: break
        rows+=page["rows"]
    if not problems: problems=job_fault_problems(faults,value,rows,size)
    totals["job_fault_runs"]=totals.get("job_fault_runs",0)+1
    totals["job_fault_retries"]=totals.get("job_fault_retries",0)+value["retried"]-min(f["retried_before"] for f in faults)
    for problem in problems:
        note_job_fault_problem(totals,f'{intent["mode"]} {intent["name"]} ({intent["id"]}): {problem}')
    campaign.save()
    return True


def job_fault_report(snapshot):
    """The job faults' part of the record: how many hit, how many runs were
    checked task by task, the retries after them and any problem."""
    totals=(snapshot or {}).get("totals",{})
    faults=totals.get("job_faults") or {}
    return dict(injected={kind:faults.get(kind,0) for kind in JOB_FAULT_KINDS},
                runs_checked=totals.get("job_fault_runs",0),retries=totals.get("job_fault_retries",0),
                unchecked=totals.get("job_faults_unchecked",0),problems=list(totals.get("job_fault_problems",[])))


NAMED_FIXTURES = {f"soak-job-{kind}-{mode}": (mode, cover) for mode in MODES
                  for kind, cover in (("cron", "cron"), ("hook", "hook"), ("after", "published-job"))}
OUTCOME_STATUSES = ("Succeeded", "CompletedWithFailures", "Failed", "Cancelled")
# Definitions keep their history across re-applies, so on a cluster adopted
# with --home a hook's history can hold an earlier campaign's runs. Only
# outcomes that started after this campaign did count, give or take this much
# clock skew between the host and the cluster.
HOOK_HISTORY_SKEW = 300


def named_fixture_coverage(rows, definitions, state, now=0, acknowledge=None):
    """Record what one scan shows of the named cron, hook and after fixtures in
    `state`, and return the fixture rows it saw.

    `rows` are `/v1/batch/summaries` rows and `definitions` the
    `/v1/jobs/definitions` rows. The store keeps only 20 terminal runs a
    namespace, so on the day tier, which never redeploys, more than 20 runs
    finish in `default` before the first scan and a deploy hook's own row is
    gone. A `run_before` definition stays, with its last 10 outcomes, so a hook
    counts from either (#1935). A failed fixture, seen either way, fails the
    campaign. Cron progress still comes from the rows only, and a one-off after
    job has no definition, so it still needs its row."""
    named = []
    for value in rows:
        label = value.get("name", "")
        if label not in NAMED_FIXTURES or value.get("kind") == "schedule": continue
        named.append(value)
        key = str(value["batch_id"])
        previous = state["discovered"].get(key)
        validate_summary(value, previous)
        if not drained(value):
            state["discovered"][key] = copy.deepcopy(value)
            if len(state["discovered"]) > 32: raise InvalidEvidence("unresolved named run budget exhausted")
        if not value.get("unknown_owners") and drained(value):
            state["discovered"].pop(key, None)
        if value["failed"]: raise InvalidEvidence("release job fixture failed: " + label)
        if value["done"] and value["succeeded"] == value["total"]:
            mode, cover = NAMED_FIXTURES[label]
            state["coverage"][mode][cover] = True
            if cover == "cron":
                progress = state["progress"][mode]
                if value["batch_id"] > progress.get("last_cron_id", 0):
                    progress.update(last_cron_id=value["batch_id"], last_cron_progress=now)
        elif value.get("unknown_owners"):
            # These named hook/cron fixtures only execute true. Acknowledgement
            # is recorded as a test-operator action after observing the fence twice.
            previous = previous or {}
            if previous.get("unknown_owners") == value["unknown_owners"]:
                for owner in value["unknown_owners"]:
                    if not re.fullmatch(r"[a-f0-9]{64}", owner.get("grant_digest", "")) or not owner.get("node"):
                        raise InvalidEvidence("named run lacks exact replay fence")
                    if acknowledge: acknowledge(value["batch_id"], owner, "named true fixture, two identical fenced observations", now)
        else:
            state["discovered"].pop(key, None)
    if not isinstance(definitions, list): raise InvalidEvidence("invalid job definitions")
    for definition in definitions:
        if not isinstance(definition, dict): raise InvalidEvidence("invalid job definition")
        label = definition.get("name")
        if definition.get("namespace") != "default" or NAMED_FIXTURES.get(label, (None, None))[1] != "hook": continue
        history = definition.get("history", [])
        if not isinstance(history, list): raise InvalidEvidence("invalid history for " + label)
        for outcome in history:
            if not isinstance(outcome, dict) or outcome.get("status") not in OUTCOME_STATUSES:
                raise InvalidEvidence("invalid run outcome for " + label)
            number(outcome, "succeeded"); failed = number(outcome, "failed")
            if not number(outcome, "run"): raise InvalidEvidence("nonpositive run identity")
            # An adopted cluster (--home) keeps an earlier campaign's history.
            if number(outcome, "started_at_epoch_secs") < state["started"] - HOOK_HISTORY_SKEW: continue
            if failed or outcome["status"] in ("CompletedWithFailures", "Failed"):
                raise InvalidEvidence("release job fixture failed: " + label)
            if outcome["status"] == "Succeeded":
                state["coverage"][NAMED_FIXTURES[label][0]]["hook"] = True
    return named


# Jobs that soak features apply (sustained/features/*.toml) outside the
# campaign: it neither admits nor judges their runs. The `observe` feature's
# soak-observe-fail fails on purpose every 15 minutes, so the alert webhooks
# have a job_run_failed to deliver. Each is disabled with the campaign's own
# cron fixtures when the drain starts, so none of them runs once it has begun
# and the drained cluster's owner inventory finds none of theirs.
FEATURE_FIXTURES = ("soak-observe-fail",)


def disable_feature_fixtures(api):
    """Disable each of FEATURE_FIXTURES that the cluster has. The day tier
    runs no features, so a definition that isn't there is no error."""
    for name in FEATURE_FIXTURES:
        try: api.request("POST", f"/v1/jobs/definitions/{name}/default/disable")
        except Gone: pass


def run(options):
    evidence=options.evidence
    nodes=json.loads(evidence.joinpath("jobs/nodes.json").read_text())
    urls=[f'http://{node["address"]}:8189' for node in nodes]
    api=API(nodes,options.api_port,options.ca,evidence/".auth-header")
    def receipts(name):
        def read(node):
            command=[options.limactl,"shell","--workdir","/",node["name"],"sudo","python3",
                     "/var/lib/reliaburger/soak-jobs/job_soak.py","effects",
                     "--database","/var/lib/reliaburger/soak-jobs/effects.sqlite","--run",name]
            result=subprocess.run(command,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,timeout=api.remaining(15),check=True)
            if len(result.stdout)>32768: raise InvalidEvidence("effect response exceeds bound")
            return json.loads(result.stdout)
        try:
            with ThreadPoolExecutor(max_workers=3) as workers: return list(workers.map(read,nodes))
        except (subprocess.SubprocessError,ValueError): raise Unavailable("independent effects unavailable")
    def activity(intents):
        names=[i["name"] for i in intents if i["mode"]=="runc" and (i["profile"]=="long" or i["purpose"]=="cancel")]
        def read(node):
            command=[options.limactl,"shell","--workdir","/",node["name"],"sudo","python3",
                     "/var/lib/reliaburger/soak-jobs/job_soak.py","activity","--database",
                     "/var/lib/reliaburger/soak-jobs/effects.sqlite","--node",node["name"]]
            for name in names: command += ["--run",name]
            try: result=subprocess.run(command,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,timeout=api.remaining(7),check=True)
            except (subprocess.SubprocessError,Unavailable): return None
            if len(result.stdout)>65536: raise InvalidEvidence("fresh activity exceeded bound")
            return json.loads(result.stdout)
        with ThreadPoolExecutor(max_workers=3) as workers: samples=list(workers.map(read,nodes))
        return match_activity([s for s in samples if s],int(time.time()))
    # The torture history's record of what this controller asks for. Imported
    # here because the guests get a copy of this file alone.
    import torture_history
    log=torture_history.JobLog(evidence/"history-live.jsonl")
    api.request=log.wrap(api.request)
    receipts=log.effects(receipts)
    target_rate={"target":options.target_rate or DEFAULT_TARGET_RATE,
                 "day":options.target_rate or DAY_DEFAULT_RATE}.get(options.load)
    campaign=Campaign(evidence/"jobs",api,urls,evidence.joinpath("jobs/.token").read_text().strip(),receipts,activity,
                      options.load,target_rate)
    log.intents=lambda: list(campaign.state["active"].values())
    stop_signal=False
    def stop(*_):
        nonlocal stop_signal
        stop_signal=True
    signal.signal(signal.SIGTERM,stop); signal.signal(signal.SIGINT,stop)
    deadline=None; last_scan=0
    while True:
        now=int(time.time())
        metadata=json.loads(evidence.joinpath("metadata.json").read_text())
        kinds=FAULT_KINDS+(NODE_FAULT_KINDS if metadata.get("node_faults") is True else ())
        scheduled_stop=metadata.get("job_stop_at")
        stop_requested=stop_signal or evidence.joinpath("jobs/stop").exists() or scheduled_stop is not None and now>=scheduled_stop
        if stop_requested and deadline is None:
            deadline=time.monotonic()+110
            api.deadline=deadline
            campaign.state["stop_requested_at"]=now; campaign.save()
        try:
            state=json.loads(evidence.joinpath("state.json").read_text())
            fault=bool(state.get("window"))
            finished=campaign.step(now,fault,stop_requested)
            consume_faults(campaign)
            consume_job_faults(campaign)
            if now-last_scan>=30 or stop_requested:
                # Disable first, then enumerate; otherwise a cron occurrence can
                # be admitted between the scan and disabling its definition.
                if stop_requested:
                    for mode in MODES: api.request("POST",f"/v1/jobs/definitions/soak-job-cron-{mode}/default/disable")
                    disable_feature_fixtures(api)
                try: campaign.sample_raft(api.request("GET","/v1/cluster/council"),now)
                except InvalidEvidence: pass
                rows=api.request("GET","/v1/batch/summaries")["batches"]
                definitions=api.request("GET","/v1/jobs/definitions")["definitions"]
                named=named_fixture_coverage(rows,definitions,campaign.state,now,campaign.acknowledge)
                if stop_requested:
                    for value in named:
                        if not drained(value): api.request("POST",f'/v1/batch/{value["batch_id"]}/cancel')
                    finished=finished and all(drained(v) for v in named)
                last_scan=now
            if stop_requested and finished:
                campaign.state["stopped"]=True; campaign.save(); campaign.publish(now,fault)
                final=json.loads(campaign.directory.joinpath("snapshot.json").read_text())
                atomic(campaign.directory/"report.json",report(final))
                return 1 if coverage_failures(final,[n["name"] for n in nodes],kinds) else 0
        except (Unavailable,OSError,ValueError,KeyError,TypeError) as error:
            if not isinstance(error,(Unavailable,OSError,json.JSONDecodeError)): campaign.error(str(error))
            campaign.publish(int(time.time()))
        if deadline is not None and time.monotonic()>=deadline:
            campaign.error("job campaign drain deadline exceeded"); campaign.publish(int(time.time())); return 1
        time.sleep(2)


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    commands=parser.add_subparsers(dest="command",required=True)
    controller=commands.add_parser("run")
    controller.add_argument("--evidence",type=Path,required=True); controller.add_argument("--api-port",type=int,required=True)
    controller.add_argument("--ca",type=Path,required=True); controller.add_argument("--limactl",required=True)
    controller.add_argument("--load",choices=LOADS,default="calibration")
    controller.add_argument("--target-rate",type=float,help="accepted successes a second for --load target (default %d) "
                            "or host-job successes for --load day (default %d)" % (DEFAULT_TARGET_RATE,DAY_DEFAULT_RATE))
    server=commands.add_parser("serve")
    server.add_argument("--database",type=Path,required=True); server.add_argument("--token-file",type=Path,required=True)
    server.add_argument("--address",required=True); server.add_argument("--port",type=int,default=8189)
    effects=commands.add_parser("effects")
    effects.add_argument("--database",type=Path,required=True); effects.add_argument("--run",required=True)
    activity=commands.add_parser("activity")
    activity.add_argument("--database",type=Path,required=True); activity.add_argument("--node",required=True)
    activity.add_argument("--root",type=Path,default=Path("/var/lib/reliaburger/data"))
    activity.add_argument("--run",action="append",default=[])
    budget=commands.add_parser("budget",help="check a soak's length against the retained-run limit")
    budget.add_argument("--duration",type=int,required=True,help="soak length in seconds")
    budget.add_argument("--runs-per-hour",type=int,default=PLANNED_RUNS_PER_HOUR)
    marker=commands.add_parser("mark")
    marker.add_argument("directory",type=Path); marker.add_argument("target"); marker.add_argument("kind")
    marker.add_argument("--wait",type=int,nargs="?",const=OVERLAP_WAIT_SECS,help="hold a gated fault up to this many seconds (default %d) for a run of "
                        "every mode on its node; exit 3, naming the modes still missing, if the wait runs out" % OVERLAP_WAIT_SECS)
    target=commands.add_parser("fault-target",help="print the long work run a job fault should hit as NAME ID MODE; exit 3 when none")
    target.add_argument("directory",type=Path); target.add_argument("kind",choices=JOB_FAULT_KINDS)
    target.add_argument("--exclude",action="append",default=[],metavar="NAME",
                        help="pass over this run, which the fault found already ended (repeatable)")
    fault=commands.add_parser("fault-mark",help="tell the controller a job fault hit a run")
    fault.add_argument("directory",type=Path); fault.add_argument("kind",choices=JOB_FAULT_KINDS)
    fault.add_argument("run"); fault.add_argument("id",type=int); fault.add_argument("mode",choices=MODES)
    options=parser.parse_args()
    if options.command=="run":
        # The harness reads this instead of `wait`: macOS bash 3.2 can forget
        # a reaped background child once its pid is reused (#1035). A crash
        # records 1; only SIGKILL leaves no file, which the harness fails.
        status=1
        try: status=run(options)
        finally: atomic(options.evidence/"jobs/exit-status",status)
        return status
    if options.command=="budget":
        plan=run_budget(options.duration,options.runs_per_hour)
        print("job-runs expected %(expected_runs)d retained-peak %(peak_retained)d limit %(limit)d" % plan)
        if not plan["fits"]:
            print("job_soak: up to %(peak_retained)d runs held at once won't fit the retained-run limit %(limit)d" % plan,
                  file=sys.stderr)
            return 1
        return 0
    if options.command=="fault-target":
        try: snapshot=json.loads(options.directory.joinpath("snapshot.json").read_text())
        except (OSError,ValueError): snapshot={}
        intent=job_fault_target(snapshot,options.kind,set(options.exclude))
        if intent is None: return 3
        print(intent["name"],intent["id"],intent["mode"]); return 0
    if options.command=="fault-mark":
        mark_job_fault(options.directory,options.kind,options.run,options.id,options.mode,int(time.time())); return 0
    if options.command=="serve": serve(options.database,options.token_file.read_text().strip(),options.address,options.port)
    elif options.command=="activity":
        import job_soak_inventory
        print(json.dumps(dict(node=options.node,ts=int(time.time()),owners=job_soak_inventory.fresh_activity(options.root),
                              starts={name:EffectLedger(options.database).starts(name) for name in options.run})))
    elif options.command=="effects": print(json.dumps(EffectLedger(options.database).rows(options.run)))
    else:
        missing=mark(options.directory,options.target,options.kind,int(time.time()),wait=options.wait or 0)
        if options.wait is not None and options.kind.split(":")[-1] in GATED_KINDS and missing:
            print(" ".join(missing)); return 3
    return 0


if __name__=="__main__": raise SystemExit(main())
