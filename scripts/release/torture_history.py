#!/usr/bin/env python3
"""The torture history: what was asked, what was broken and what was seen (#3413).

One JSON Lines format for every torture run. It extends the `call` and
`return` lines of council_history.py with other operations (deploys,
configuration, jobs), faults and observations, and every field is described
in docs/design/torture-history.md. That page is all the independent
checker's author gets, so test_torture_history.py fails when VOCABULARY
below holds a word the page doesn't.

This file is the format and the live log. The V02 soak calls it around each
change it makes and each fault it injects, and it appends to
`history-live.jsonl` in the evidence. torture_history_convert.py joins that
log, the council's history and the rest of the evidence into
`history.jsonl`. Nothing here talks to a cluster or decides whether a
promise held.

Subcommands (LOG is the live log; each prints what the next one needs):
  ask LOG NODE RELISH-ARGUMENTS...             a relish command is about to run:
                                               print a token, or nothing for a read
  answer LOG TOKEN STATUS [--at-ms MS]         it exited with STATUS
  call LOG --op OP [--node NAME] [--field K=V]...   any other change; prints a token
  fault LOG start --kind KIND [--node NAME]... [--field K=V]...    prints the fault's id
  fault LOG active|clear|end --id ID [--outcome unknown]
  check HISTORY                                exit 1 on lines outside the format
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import sys
import time
import tomllib

FORMAT = 1
# What each line about a failure of the recorder starts with, in the live log's `.err`.
ERROR = "torture history error:"

EVENTS = ("run", "call", "return", "fault_start", "fault_active", "fault_clear", "fault_end", "observe", "end")

LEASE_OPERATIONS = ("grant", "renew", "read", "release")
OPERATIONS = LEASE_OPERATIONS + (
    "deploy", "rollback", "delete", "scale", "move", "drain", "uncordon", "upgrade", "config", "job", "replay",
    "cancel", "test", "write", "use_secret", "access", "propose", "approve", "backup", "restore", "compat")
OUTCOMES = ("ok", "refused", "unknown", "owned", "not_found", "not_active", "pending")
CLAIMS = ("accepted", "ready", "done")

# What `relish fault KIND` is called in the history.
RELISH_FAULTS = {
    "kill": "app_kill", "pause": "app_pause", "delay": "app_delay", "drop": "app_drop", "partition": "app_partition",
    "dns": "app_dns", "cpu": "app_cpu", "memory": "app_memory", "disk-io": "app_slow_disk",
    "node-pressure": "node_pressure", "node-drain": "node_closed", "node-kill": "node_isolated"}
FAULTS = tuple(RELISH_FAULTS.values()) + (
    "control_kill", "power_off", "stop_cluster", "link_delay", "link_cut", "disk_full", "slow_disk", "test_program",
    "network_split", "packet_loss", "clock_jump", "freeze", "destroyed", "control_pause",
    "control_stop")

# Over as soon as they have happened: what they killed starts again or doesn't.
KILLS = ("app_kill", "control_kill")

OBSERVATIONS = (
    "members", "apps", "instances", "app_version", "config", "ledger", "acknowledged", "standby", "failover",
    "node_process", "clock", "requests_failed", "requests_total", "request", "connection", "served_version",
    "job_run", "job_effects", "contents", "answer_shape",
    "desired_app", "node_instances", "backup")

# The fields of every line, then of each event.
COMMON = ("event", "source", "wall_ms", "mono", "resolution_ms")
CALL = ("id", "client", "op", "node")
OPERATION_FIELDS = {
    "grant": ("namespace", "lease", "ttl_ms"), "renew": ("namespace", "lease", "ttl_ms"),
    "read": ("namespace", "lease", "ttl_ms"), "release": ("namespace", "lease", "ttl_ms"),
    "deploy": ("apps", "jobs", "file"), "rollback": ("apps",), "delete": ("apps",), "scale": ("apps",),
    "move": ("apps", "replica", "from", "to"), "drain": ("to",), "uncordon": ("to",), "upgrade": ("to",),
    "config": ("name", "entries", "digest", "action"),
    "job": ("run", "request", "tasks", "max_attempts", "replay_unknown", "purpose"), "replay": ("run", "to"),
    "cancel": ("run",), "test": ("name",), "write": ("ledger", "value"),
    "use_secret": ("namespace", "secret_namespace", "apps"),
    "access": ("credential", "action", "namespace", "changes"),
    "propose": ("proposal", "apps", "credential"), "approve": ("proposal", "credential"),
    "backup": ("backup",), "restore": ("backup",), "compat": ("name", "surface", "made_on", "version")}
RETURN = ("id", "outcome", "claim", "status", "exit", "error", "warnings", "lease", "expires_at_unix_ms", "cleaning",
          "backup", "backup_age_ms", "proposal", "run")
FAULT_START = ("id", "kind", "nodes", "app", "from", "count", "lasts_ms", "cuts", "jump_ms", "detail")
OBSERVATION_FIELDS = {
    "members": ("members",), "apps": ("apps",), "instances": ("instances",),
    "app_version": ("namespace", "app", "version", "process", "boot", "values"),
    "config": ("name", "revision", "entries", "digest"),
    "ledger": ("ledger", "copy", "path", "highest", "lines", "missing", "first_misplaced", "misplaced_text", "jumps", "repeats", "torn", "sessions",
               "resumed_at", "steps_back"),
    "acknowledged": ("ledger", "highest"),
    "standby": ("app", "standby_node", "state", "copy_age_s", "max_loss_s"),
    "failover": ("app", "from", "to", "phase", "automatic", "decided_node_ms", "copy_taken_node_ms", "max_loss_s",
                 "said_loss_ms"),
    "node_process": ("boot", "pid", "restarts"), "clock": ("node_s",),
    "requests_failed": ("probe", "app", "count", "first_ms", "last_ms", "error"),
    "requests_total": ("probe", "app", "sent", "ok", "failed", "since_ms"),
    "request": ("probe", "app", "status", "ok", "took_ms"),
    "connection": ("probe", "app", "state", "reason", "gap_s"),
    "served_version": ("probe", "app", "from", "to"),
    "job_run": ("run", "tasks", "succeeded", "failed", "not_run", "retried", "waiting", "finished"),
    "job_effects": ("run", "starts"),
    "contents": ("name", "digest", "entries"), "answer_shape": ("name", "surface", "version", "fields"),
    "desired_app": ("namespace", "app", "image", "replicas", "version", "known"), "node_instances": ("instances",),
    "backup": ("backup", "holds", "taken_node_ms")}
RUN = ("format", "run", "harness", "tier", "schedule", "seed", "nodes", "version", "started_ms", "finished_ms",
       "live", "missing")
# The fields inside `apps`, `members`, `instances` and `sessions` entries.
NESTED = {
    "apps": ("namespace", "app", "image", "replicas", "version", "digest", "max_loss_s", "wanted", "placed"),
    "members": ("node", "state", "leader", "voter", "version"),
    "instances": ("namespace", "app", "instance", "node", "state", "restarts", "pid", "age_s", "image"),
    "sessions": ("writer", "boot", "first", "last", "lines", "first_node_s", "last_node_s")}

FIELDS = set(COMMON) | set(CALL) | set(RETURN) | set(FAULT_START) | set(RUN) | {"what", "began_wall_ms", "check", "step",
                                                                              "lines"}
for _group in (OPERATION_FIELDS, OBSERVATION_FIELDS, NESTED):
    for _names in _group.values():
        FIELDS |= set(_names)
VOCABULARY = {"events": EVENTS, "operations": OPERATIONS, "outcomes": OUTCOMES, "claims": CLAIMS, "faults": FAULTS,
              "observations": OBSERVATIONS, "fields": FIELDS}


# --- the live log -------------------------------------------------------------------


def write(path, entry):
    """Append one line. Several processes write to the log, and one write of a
    short line to a file opened for appending isn't split."""
    line = json.dumps(entry, sort_keys=True) + "\n"
    descriptor = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o644)
    try:
        os.write(descriptor, line.encode())
    finally:
        os.close(descriptor)


def record_error(path, error):
    """Note that the recorder itself failed. torture_history_convert.py counts these."""
    try:
        with open(f"{path}.err", "a") as file:
            file.write(f"{ERROR} {type(error).__name__}: {error}".replace("\n", " ")[:400] + "\n")
    except OSError:
        pass


def stamp(entry, source="soak"):
    """ENTRY with its source and the time. A field with no value is left out."""
    entry = {key: value for key, value in entry.items() if value is not None}
    return dict(entry, source=source, wall_ms=int(time.time() * 1000), mono=time.monotonic())


def new_id(prefix):
    return f"{prefix}-{time.time_ns():x}-{os.getpid()}"


def record_call(path, op, client="soak", node=None, source="soak", **fields):
    """Write a `call` and return its id."""
    identity = new_id(op)
    entry = dict(fields, event="call", id=identity, client=client, op=op)
    if node is not None:
        entry["node"] = node
    write(path, stamp(entry, source))
    return identity


def record_return(path, identity, outcome, source="soak", at_ms=None, **fields):
    """Write a `return`, answered just now or by AT_MS."""
    entry = stamp(dict(fields, event="return", id=identity, outcome=outcome), source)
    if at_ms is not None:
        entry["wall_ms"] = at_ms
        del entry["mono"]
    write(path, entry)


def record_fault(path, step, identity=None, **fields):
    """Write one of a fault's four lines and return the fault's id. A kill
    that is known to have happened is over as well."""
    identity = identity or new_id(fields.get("kind", "fault"))
    write(path, stamp(dict(fields, event=f"fault_{step}", id=identity)))
    if step == "active" and fields.get("outcome") == "ok" and identity.startswith(KILLS):
        write(path, stamp(dict(event="fault_end", id=identity)))
    return identity


def record_observation(path, what, began_ms, source="soak", **fields):
    """Write an `observe`: WHAT was read between BEGAN_MS and now."""
    write(path, stamp(dict(fields, event="observe", what=what, began_wall_ms=began_ms), source))


def open_history(path, run, harness, nodes, missing, **fields):
    """Start a history that is complete as it's written, with its first line."""
    if Path(path).exists():
        raise FileExistsError(f"{path} already exists")
    write(path, dict(fields, event="run", source="soak", format=FORMAT, run=run, harness=harness, nodes=nodes,
                     live=True, missing=missing, started_ms=int(time.time() * 1000)))


def close_history(path):
    """Write the last line, which counts them all. A run that was cut off has none."""
    with open(path) as file:
        lines = sum(1 for _ in file)
    write(path, {"event": "end", "source": "soak", "lines": lines + 1})


def read_log(path):
    """The lines of a history or live log that parse; a torn last line is skipped."""
    entries = []
    try:
        text = Path(path).read_text()
    except FileNotFoundError:
        return []
    for line in text.splitlines():
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        if isinstance(entry, dict):
            entries.append(entry)
    return entries


def open_faults(path):
    """The faults `relish fault` injected that a clear can end: id to its start."""
    found = {}
    for entry in read_log(path):
        if entry.get("event") == "fault_start" and entry.get("kind") in RELISH_FAULTS.values() \
                and entry["kind"] not in KILLS:
            found[entry["id"]] = entry
        elif entry.get("event") == "fault_end":
            found.pop(entry.get("id"), None)
    return found


# --- what a relish command asks for ----------------------------------------------------

# Options that take a value, so it isn't read as an argument.
VALUED = {"--output", "-o", "--timeout", "--namespace", "--name", "--role", "--namespaces", "--ttl-days", "--count",
          "--duration", "--instance", "--from", "--reason", "--replica", "--to", "--node", "--filter", "--profile",
          "-f", "--file", "--cpu", "--memory", "--value-file", "--pubkey", "--root-backup"}
SECONDS = {"s": 1, "m": 60, "h": 3600, "d": 86400}
# An environment value a workload uses to say which version it is.
VERSION_KEY = re.compile(r"(GENERATION|VERSION)$")


def seconds(text):
    match = re.fullmatch(r"(\d+)([smhd]?)", str(text))
    return int(match[1]) * SECONDS.get(match[2], 1) if match else None


def digest_of(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, default=str).encode()).hexdigest()


def parse_arguments(arguments):
    """Split relish's arguments into its words and its options."""
    words, options, index = [], {}, 0
    while index < len(arguments):
        word = arguments[index]
        if word == "--":
            break
        if word.startswith("-") and len(word) > 1:
            if word in VALUED and index + 1 < len(arguments):
                index += 1
                options[word] = arguments[index]
            else:
                options[word] = True
        else:
            words.append(word)
        index += 1
    return words, options


def app_name(name, namespace="default"):
    """`namespace/app`, from either form relish takes."""
    return name if "/" in name else f"{namespace}/{name}"


def app_entry(name, namespace="default", **fields):
    namespace, app = app_name(name, namespace).split("/", 1)
    return dict(fields, namespace=namespace, app=app)


def manifest_change(path):
    """What applying a manifest asks for: ("deploy" or "config", its fields).

    An app's image, replica count and version are recorded, and a digest of
    all it asks for; its environment isn't, since that can hold secrets."""
    try:
        with open(path, "rb") as handle:
            document = tomllib.load(handle)
    except (OSError, ValueError):
        return "deploy", {"file": Path(path).name}
    apps = []
    for name, spec in (document.get("app") or {}).items():
        environment = spec.get("env") or {}
        version = next((str(environment[key]) for key in sorted(environment) if VERSION_KEY.search(key)), None)
        entry = app_entry(name, spec.get("namespace", "default"), digest=digest_of(spec))
        for key, value in (("image", spec.get("image")), ("replicas", spec.get("replicas", 1)), ("version", version),
                           ("max_loss_s", seconds((spec.get("standby") or {}).get("max_loss")))):
            if value is not None:
                entry[key] = value
        apps.append(entry)
    for name, use in (document.get("use") or {}).items():
        entry = app_entry(name, use.get("namespace", "default"), digest=digest_of(use))
        if "generation" in use:
            entry["version"] = str(use["generation"])
        apps.append(entry)
    jobs = [app_name(name, spec.get("namespace", "default")) for name, spec in (document.get("job") or {}).items()]
    if not apps and not jobs:
        kinds = sorted(set(document) - {"app", "job", "use"})
        entries = sorted(name for kind in kinds if isinstance(document[kind], dict) for name in document[kind])
        name = {"policy": "policies"}.get(kinds[0], kinds[0]) if len(kinds) == 1 else Path(path).name
        return "config", {"name": name, "entries": entries, "digest": digest_of(document)}
    fields = {"apps": apps}
    if jobs:
        fields["jobs"] = jobs
    return "deploy", fields


def change(words, options):
    """The operation a relish command asks for and its fields, or None for a read."""
    command, rest = (words[0] if words else ""), words[1:]
    namespace = options.get("--namespace", "default")
    first = rest[0] if rest else ""
    if command == "apply":
        return manifest_change(options.get("-f") or options.get("--file") or "")
    if command in ("rollback", "delete") and first:
        return command, {"apps": [app_entry(first, namespace)]}
    if command == "move" and first and first not in ("status", "list", "resolve", "cancel"):
        return "move", {"apps": [app_entry(first, namespace)], "replica": str(options.get("--replica", "")),
                        "to": options.get("--to")}
    if command == "drain" and first and first != "status":
        return "drain", {"to": first}
    if command == "uncordon" and first:
        return "uncordon", {"to": first}
    if command == "test":
        return "test", {"name": options.get("--filter", "all")}
    if command == "addresses" and first in ("move", "remove"):
        return "config", {"name": "addresses/" + (rest[1] if len(rest) > 1 else ""), "action": first}
    if command == "gitops" and first in ("set", "disable"):
        return "config", {"name": "gitops", "action": first}
    if command == "token" and first in ("create", "revoke"):
        return "config", {"name": "token/" + str(options.get("--name") or (rest[1] if len(rest) > 1 else "")),
                          "action": first}
    if command in ("secret", "ca", "identity") and (first.startswith("rotat") or first == "finalize"):
        return "config", {"name": f"{command}/{first}", "action": " ".join(rest)}
    return None


def ask(path, node, arguments):
    """Record that a relish command is about to run, and return the token
    `answer` takes: empty for one that changes nothing."""
    words, options = parse_arguments(arguments)
    if words[:1] == ["fault"]:
        return ask_fault(path, words[1:], options)
    if words[:1] == ["test"] and "--chaos" in options:
        return "fault:" + record_fault(path, "start", kind="test_program", detail=str(options.get("--filter", "all")))
    asked = change(words, options)
    if asked is None:
        return ""
    op, fields = asked
    claim = "ready" if op == "deploy" and "--wait" in options else "done" if op == "test" else "accepted"
    return f"call:{claim}:" + record_call(path, op, node=node, **fields)


def ask_fault(path, words, options):
    kind, target = (words[0] if words else ""), (words[1] if len(words) > 1 else None)
    if kind == "clear":
        faults = open_faults(path)
        # A clear names an app, a node's fault by its id and --node, or nothing: that ends them all.
        name = app_name(target, options.get("--namespace", "default")) if target else None
        cleared = [identity for identity, start in faults.items() if target is None or start.get("app") == name
                   or options.get("--node") in start.get("nodes", ())]
        for identity in cleared:
            record_fault(path, "clear", identity)
        return "clear:" + ",".join(cleared) if cleared else ""
    if kind not in RELISH_FAULTS:
        return ""
    fields = {"kind": RELISH_FAULTS[kind]}
    if kind.startswith("node-"):
        fields["nodes"] = [target]
    elif target:
        fields["app"] = app_name(target, options.get("--namespace", "default"))
    if kind == "kill":
        fields["lasts_ms"] = 0
    elif seconds(options.get("--duration")) is not None:
        fields["lasts_ms"] = seconds(options["--duration"]) * 1000
    if "--from" in options:
        fields["from"] = app_name(options["--from"])
    if str(options.get("--count", "")).isdigit():
        fields["count"] = int(options["--count"])
    if len(words) > 2:
        fields["detail"] = " ".join(words[2:])
    return "fault:" + record_fault(path, "start", **fields)


def answer(path, token, status, at_ms=None):
    """Record what became of the command `ask` returned TOKEN for.

    A relish that failed doesn't say whether its change was refused or may
    still happen, so anything but success is `unknown`."""
    kind, _, rest = token.partition(":")
    if kind == "call":
        claim, _, identity = rest.partition(":")
        if status == 0:
            record_return(path, identity, "ok", at_ms=at_ms, claim=claim, exit=0)
        else:
            record_return(path, identity, "unknown", at_ms=at_ms, exit=status)
    elif kind == "fault":
        record_fault(path, "active", rest, outcome="ok" if status == 0 else "unknown")
        # A test program injects and removes its own faults before it exits.
        if rest.startswith("test_program"):
            record_fault(path, "end", rest)
    elif kind == "clear" and status == 0:
        for identity in filter(None, rest.split(",")):
            record_fault(path, "end", identity)


class JobLog:
    """What the job controller asks the cluster for. `wrap` its request
    function: the requests are the same, and nothing that goes wrong in
    noting one reaches the campaign. It's counted in the log's `.err` instead.

    INTENTS returns the runs the campaign has going, with `id`, `name` and
    `purpose`: a controller that was restarted knows its runs from there."""

    def __init__(self, path, intents=lambda: ()):
        self.path, self.intents, self.names, self.finished = path, intents, {}, set()

    def note(self, function, *arguments, **fields):
        """FUNCTION's answer, or None when it failed."""
        try:
            return function(*arguments, **fields)
        except Exception as error:  # The recorder must never fail the campaign.
            record_error(self.path, error)
            return None

    def name(self, identity):
        """The run's name, or `run ID` for one nobody has named yet."""
        known = self.names.get(identity)
        return known or next((intent["name"] for intent in self.intents() if intent.get("id") == identity),
                             f"run {identity}")

    def asked(self, method, path, body):
        """The operation a request asks for and its fields, or None for a read."""
        if method != "POST":
            return None
        body = body or {}
        if path == "/v1/jobs/runs":
            definition = body.get("definition", {})
            tasks = definition.get("tasks", {})
            purpose = next((intent.get("purpose") for intent in self.intents() if intent["name"] == body["name"]), None)
            return "job", {"run": body["name"], "request": body.get("request_id"), "tasks": tasks.get("count"),
                           "max_attempts": tasks.get("max_attempts"), "purpose": purpose,
                           "replay_unknown": definition.get("replay_unknown")}
        match = re.fullmatch(r"/v1/batch/(\d+)/cancel|/v1/jobs/runs/(\d+)/replay", path)
        if match:
            run = self.name(int(match[1] or match[2]))
            return ("cancel", {"run": run}) if match[1] else ("replay", {"run": run, "to": body.get("node")})
        return None

    def call(self, method, path, body):
        """Note a request that is about to go: (its id, its operation), or None for a read."""
        asked = self.asked(method, path, body)
        return asked and (record_call(self.path, asked[0], client="jobs", source="jobs", **asked[1]), asked)

    def failed(self, identity, error):
        """Note an answer that wasn't a yes, from job_soak.py's words for one.

        The controller asks one node after another. When an earlier one gave
        no answer it may still have done what it was asked, whatever the one
        that did answer says."""
        refused = re.match(r"candidate API refused .*\(HTTP (\d+)\)", str(error))
        if not refused:
            outcome, fields = "unknown", {}
        else:
            outcome = "not_found" if refused[1] == "404" else "refused"
            fields = {"status": int(refused[1])}
            if getattr(error, "tried", None):
                outcome = "unknown"
                fields["error"] = "another node had been asked first and gave no answer"
        record_return(self.path, identity, outcome, source="jobs", **fields)

    def answered(self, asked, value):
        """Remember what each run is called, and note a run that has finished once."""
        if asked:
            if asked[0] == "job" and isinstance(value, dict):
                self.names[value["batch_id"]] = asked[1]["run"]
            return
        rows = value.get("batches") or [value] if isinstance(value, dict) else []
        for row in rows:
            if isinstance(row, dict) and row.get("name") and "batch_id" in row:
                self.names[row["batch_id"]] = row["name"]
        if isinstance(value, dict) and value.get("done") is True and value["batch_id"] not in self.finished:
            self.finished.add(value["batch_id"])
            observe_run(self.path, value)

    def wrap(self, send):
        def request(method, path, body=None, raw=False):
            identity, asked = self.note(self.call, method, path, body) or (None, None)
            try:
                value = send(method, path, body, raw)
            except Exception as error:
                if identity:
                    self.note(self.failed, identity, error)
                raise
            if identity:
                self.note(record_return, self.path, identity, "ok", source="jobs", claim="accepted")
            self.note(lambda: self.answered(asked, value))
            return value
        return request

    def effects(self, read):
        """Wrap the reader of a run's starts, kept outside the cluster."""
        def reader(run):
            began = int(time.time() * 1000)
            ledgers = read(run)
            self.note(observe_effects, self.path, run, ledgers, began)
            return ledgers
        return reader


def run_fields(run, summary):
    """A job run's progress in the format's words. What the summary doesn't say is None."""
    owners = summary.get("unknown_owners")
    return dict(run=run, tasks=summary.get("total"), succeeded=summary.get("succeeded"), failed=summary.get("failed"),
                not_run=summary.get("not_run"), retried=summary.get("retried"),
                waiting=None if owners is None else len(owners), finished=summary.get("done"))


def observe_run(path, summary):
    now = int(time.time() * 1000)
    # A request to the API gives up after 7 s a node.
    write(path, stamp(dict(run_fields(summary.get("name"), summary), event="observe", what="job_run",
                           began_wall_ms=now - 21000), "jobs"))


def observe_effects(path, run, ledgers, began):
    write(path, stamp(dict(event="observe", what="job_effects", run=run, starts=ledgers, began_wall_ms=began), "jobs"))


# --- the format's own rules -------------------------------------------------------------


def allowed_fields(entry):
    event = entry.get("event")
    if event == "call":
        return CALL + OPERATION_FIELDS.get(entry.get("op"), ())
    if event == "observe":
        return ("what", "node", "began_wall_ms", "check", "step") + OBSERVATION_FIELDS.get(entry.get("what"), ())
    return {"run": RUN, "return": RETURN, "fault_start": FAULT_START, "fault_active": ("id", "outcome", "detail"),
            "fault_clear": ("id",), "fault_end": ("id",), "end": ("lines",)}.get(event, ())


def line_problems(entry):
    """What's outside the format in one line."""
    event = entry.get("event")
    if event not in EVENTS:
        return [f"unknown event {event!r}"]
    found = []
    for field, known in (("op", OPERATIONS), ("what", OBSERVATIONS), ("kind", FAULTS), ("outcome", OUTCOMES),
                         ("claim", CLAIMS)):
        if field in entry and entry[field] not in known:
            found.append(f"unknown {field} {entry[field]!r}")
    for field in sorted(set(entry) - set(COMMON) - set(allowed_fields(entry))):
        found.append(f"{event} has the unknown field {field!r}")
    if event != "return" and event not in ("run", "end") and not isinstance(entry.get("wall_ms"), int):
        found.append(f"{event} has no wall_ms")
    for name, fields in NESTED.items():
        for row in entry.get(name) or () if isinstance(entry.get(name), list) else ():
            for field in sorted(set(row) - set(fields)):
                found.append(f"an entry of {name} has the unknown field {field!r}")
    return found


def problems(entries, limit=50):
    """What's wrong with a history as a document: unknown words and answers
    to nothing. It says nothing about what the history shows."""
    found, calls = [], set()
    for number, entry in enumerate(entries, 1):
        messages = line_problems(entry)
        if entry.get("event") == "call":
            if entry.get("id") in calls:
                messages.append(f"a second call with id {entry.get('id')!r}")
            calls.add(entry.get("id"))
        elif entry.get("event") == "return" and entry.get("id") not in calls:
            messages.append(f"a return with no call: {entry.get('id')!r}")
        found += [f"line {number}: {message}" for message in messages]
        if len(found) >= limit:
            break
    return found


def fields_of(items):
    """--field K=V options as a dict; a value that is JSON is read as JSON."""
    fields = {}
    for item in items or ():
        key, _, value = item.partition("=")
        if value[:1] in "[{":
            value = json.loads(value)
        fields[key] = value
    return fields


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    asking = commands.add_parser("ask")
    asking.add_argument("log")
    asking.add_argument("node")
    asking.add_argument("arguments", nargs=argparse.REMAINDER)
    answering = commands.add_parser("answer")
    answering.add_argument("log")
    answering.add_argument("token")
    answering.add_argument("status", type=int)
    answering.add_argument("--at-ms", type=int)
    calling = commands.add_parser("call")
    calling.add_argument("log")
    calling.add_argument("--op", required=True, choices=OPERATIONS)
    calling.add_argument("--node")
    calling.add_argument("--claim", default="accepted", choices=CLAIMS)
    calling.add_argument("--field", action="append")
    fault = commands.add_parser("fault")
    fault.add_argument("log")
    fault.add_argument("step", choices=("start", "active", "clear", "end"))
    fault.add_argument("--id")
    fault.add_argument("--kind", choices=FAULTS)
    fault.add_argument("--node", action="append")
    fault.add_argument("--outcome", choices=("ok", "unknown"))
    fault.add_argument("--field", action="append")
    observing = commands.add_parser("observe")
    observing.add_argument("log")
    observing.add_argument("--what", required=True, choices=OBSERVATIONS)
    observing.add_argument("--began-ms", type=int, required=True)
    observing.add_argument("--node")
    observing.add_argument("--field", action="append")
    observing.add_argument("--number", action="append", help="K=V with a whole number")
    opening = commands.add_parser("open")
    opening.add_argument("log")
    opening.add_argument("--run", required=True)
    opening.add_argument("--harness", required=True)
    opening.add_argument("--node", action="append", required=True)
    opening.add_argument("--missing", action="append", default=[])
    opening.add_argument("--version")
    opening.add_argument("--seed")
    closing = commands.add_parser("close")
    closing.add_argument("log")
    checking = commands.add_parser("check")
    checking.add_argument("history")
    args = parser.parse_args(argv)

    if args.command == "ask":
        print(ask(args.log, args.node, args.arguments))
    elif args.command == "answer":
        answer(args.log, args.token, args.status, args.at_ms)
    elif args.command == "call":
        print(f"call:{args.claim}:" + record_call(args.log, args.op, node=args.node, **fields_of(args.field)))
    elif args.command == "observe":
        fields = fields_of(args.field)
        fields.update((key, int(value)) for key, _, value in (item.partition("=") for item in args.number or ()))
        record_observation(args.log, args.what, args.began_ms, node=args.node, **fields)
    elif args.command == "open":
        fields = {key: value for key, value in (("version", args.version), ("seed", args.seed)) if value}
        open_history(args.log, args.run, args.harness, args.node, args.missing, **fields)
    elif args.command == "close":
        close_history(args.log)
    elif args.command == "fault":
        fields = fields_of(args.field)
        if args.step == "start":
            if not args.kind:
                parser.error("fault start needs --kind")
            if args.kind in KILLS:
                fields["lasts_ms"] = 0
            print(record_fault(args.log, "start", kind=args.kind, nodes=args.node or [], **fields))
        else:
            if not args.id:
                parser.error(f"fault {args.step} needs --id")
            if args.step == "active":
                fields["outcome"] = args.outcome or "ok"
            record_fault(args.log, args.step, args.id, **fields)
    else:
        found = problems(read_log(args.history))
        print("\n".join(found) or "every line follows the format")
        return 1 if found else 0
    return 0


if __name__ == "__main__":
    sys.exit(main())
