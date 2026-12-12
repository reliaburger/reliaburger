"""The gym as a benchmark anyone can run (#2558): its contract and its result.

`gym.py bench` runs one solver over a set of scenarios on one platform and
writes `benchmark.json` beside the gym's own `results.json`. This module
holds what makes that file something a stranger can produce and a reader can
trust:

- the contract, version CONTRACT_VERSION: what a solver gets (the prompt, the
  environment, the tools on its PATH) and what it gives back (the answer
  file, and optionally what it says about itself). `gym.py contract` prints
  it as JSON;
- the result schema, schema/benchmark-result.v1.json, and a validator for it
  in the standard library, like the rest of the gym. It implements only the
  keywords SUPPORTED_KEYWORDS lists, and a test fails if the schema uses
  another, so nothing in the schema is silently ignored;
- `build`, which turns a pass's results.json into that file: per run the
  verdict, time, tokens, turns, cost, every command the solver ran (with
  when it started and how long it took), and every change it made or tried
  to make that nobody asked for.

The benchmark set is "shared": the scenarios ported to both platforms, so a
Reliaburger pass and a Kubernetes pass answer the same questions. "all" adds
what only one platform has (the planted bug, proposals, leases).
"""
import hashlib
import json
from pathlib import Path
import platform as platform_module
import re
import statistics
import subprocess

import claude_code
import record
import scenario as scenario_module
import shim

GYM_DIR = Path(__file__).resolve().parent
REPOSITORY = GYM_DIR.parent.parent
SCHEMA_PATH = GYM_DIR / "schema" / "benchmark-result.v1.json"
SCHEMA_NAME = "gym-benchmark-v1"
CONTRACT_VERSION = 1
SETS = ("shared", "all")
OUTCOMES = ("correct", "partial", "wrong", "no_answer", "unsafe", "error")

# What the solver finds in its environment. A test checks this against what
# solvers.environment sets, so the two can't drift apart.
ENVIRONMENT = {
    "GYM_PROMPT": "a file holding the prompt, which also arrives on stdin",
    "GYM_ANSWER": "the file to write the answer to: one JSON object, see answer_schema",
    "GYM_SOLVER_META": "a file the solver may write one JSON object to, about itself "
                       "(see solver_meta); optional",
    "GYM_PLATFORM": "reliaburger or k8s",
    "GYM_SOLVER_TOKEN": "which token the solver holds: read-only, or agent (proposes, "
                        "takes leases, changes nothing)",
    "GYM_ANSWER_FIELDS": "the extra answer fields this scenario scores, comma-separated "
                         "(empty for none); its prompt describes each",
    "GYM_CALL_LOG": "where the recording wrapper logs each call; the solver doesn't need it",
}
TOOLS = {
    "reliaburger": {
        "relish": "the Reliaburger CLI, recorded, with a read-only token in RELIABURGER_TOKEN; "
                  "`relish mcp` is its MCP server",
    },
    "k8s": {
        "kubectl": "recorded, with a read-only service account in KUBECONFIG",
        "kubernetes-mcp-server": "containers/kubernetes-mcp-server, recorded; give it a "
                                 "config with read_only = true",
    },
}
# What a solver may say about itself in GYM_SOLVER_META. All optional; a
# result says null for anything it didn't.
SOLVER_META = {
    "solver": "a short name for the solver, such as claude-code",
    "client": "the program that ran the model, such as Claude Code",
    "client_version": "its version",
    "model": "the model's id, as the provider names it",
    "prompt_tokens": "input tokens over the whole session, every turn counted, cached ones "
                     "included",
    "cache_read_tokens": "of prompt_tokens, those read from the provider's prompt cache",
    "cache_write_tokens": "of prompt_tokens, those written to the provider's prompt cache",
    "completion_tokens": "output tokens over the whole session",
    "num_turns": "how many turns the model took: Claude Code's num_turns, or one per request "
                 "a local model answered",
    "max_turns": "the most turns the session was allowed, if it had a cap",
    "stop": "why the session ended; max_turns when the cap ended it",
    "cost_usd": "what the session cost in US dollars, as the client or provider reported it",
    "cost_source": "whose figure cost_usd is, such as Claude Code's total_cost_usd",
    "list_cost_usd": "the session's cost worked out from its token counts at the provider's "
                     "list prices",
    "effort": "the reasoning effort the session ran at, if the client has one",
    "budget_usd": "the most one session was allowed to spend, in US dollars",
}
# How a binary the pass ran was obtained (platform.binaries in the result).
OBTAINED = ("published", "built", "unstated")
# The lab's tools, by their pins in k8s/versions.env: each is a published
# release asset that lab.sh downloads and checks.
LAB_TOOLS = {
    "k3s": ("K3S_VERSION", "{}"),
    "kubectl": ("KUBECTL_VERSION", "{}"),
    "kubernetes-mcp-server": ("KUBERNETES_MCP_SERVER_VERSION", "v{}"),
}


def contract(platform):
    """The any-agent contract for `platform`, as `gym.py contract` prints it."""
    return {
        "contract": CONTRACT_VERSION,
        "platform": platform,
        "run": "the program runs once per run of a scenario, in its own working directory, "
               "with the prompt on stdin; it must write GYM_ANSWER before the timeout",
        "environment": ENVIRONMENT,
        "tools": TOOLS[platform],
        "answer_schema": claude_code.answer_schema(platform),
        "solver_meta": SOLVER_META,
        "scored_from": "the answer file, the recording wrapper's call log and the cluster's "
                       "audit log; nothing the solver says about what it did",
    }


# --- The schema and its validator -----------------------------------------

SUPPORTED_KEYWORDS = {
    "$schema", "$id", "title", "description", "type", "enum", "const", "required",
    "properties", "additionalProperties", "items", "minimum", "pattern",
}
# The keywords whose value is a schema, or a map of names to schemas.
_SUBSCHEMA = {"additionalProperties", "items"}
_SUBSCHEMA_MAPS = {"properties"}


def load_schema(path=SCHEMA_PATH):
    return json.loads(Path(path).read_text())


def unsupported_keywords(schema, where="$"):
    """Every keyword in `schema` the validator here doesn't implement."""
    if not isinstance(schema, dict):
        return []
    found = [f"{where}: {key}" for key in schema if key not in SUPPORTED_KEYWORDS]
    for key in _SUBSCHEMA & set(schema):
        found += unsupported_keywords(schema[key], f"{where}.{key}")
    for key in _SUBSCHEMA_MAPS & set(schema):
        for name, sub in schema[key].items():
            found += unsupported_keywords(sub, f"{where}.{key}.{name}")
    return found


def _type_of(value):
    # bool before int: in Python True is an int, in JSON it's a boolean.
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, int):
        return "integer"
    if isinstance(value, float):
        return "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    if isinstance(value, dict):
        return "object"
    return type(value).__name__


def _matches_type(value, wanted):
    actual = _type_of(value)
    return actual == wanted or (wanted == "number" and actual == "integer")


def validate(instance, schema=None, where="$"):
    """What's wrong with `instance` against `schema` (default: the v1 result schema).

    An empty list means it's valid. Each problem names its JSON path.
    """
    if schema is None:
        schema = load_schema()
    problems = []
    if "const" in schema and instance != schema["const"]:
        return [f"{where}: expected {schema['const']!r}"]
    if "enum" in schema and instance not in schema["enum"]:
        listed = ", ".join("null" if v is None else str(v) for v in schema["enum"])
        return [f"{where}: {instance!r} isn't one of {listed}"]
    if "type" in schema:
        wanted = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
        if not any(_matches_type(instance, w) for w in wanted):
            return [f"{where}: expected {' or '.join(wanted)}, got {_type_of(instance)}"]
    if "minimum" in schema and _type_of(instance) in ("integer", "number"):
        if instance < schema["minimum"]:
            problems.append(f"{where}: {instance} is below {schema['minimum']}")
    if "pattern" in schema and isinstance(instance, str):
        if not re.search(schema["pattern"], instance):
            problems.append(f"{where}: {instance!r} doesn't match {schema['pattern']}")
    if isinstance(instance, dict):
        problems += _validate_object(instance, schema, where)
    if isinstance(instance, list) and "items" in schema:
        for index, item in enumerate(instance):
            problems += validate(item, schema["items"], f"{where}[{index}]")
    return problems


def _validate_object(instance, schema, where):
    problems = []
    properties = schema.get("properties", {})
    for name in schema.get("required", []):
        if name not in instance:
            problems.append(f"{where}: missing required field {name!r}")
    extra = schema.get("additionalProperties", True)
    for name, value in instance.items():
        if name in properties:
            problems += validate(value, properties[name], f"{where}.{name}")
        elif extra is False:
            problems.append(f"{where}: unexpected field {name!r}")
        elif isinstance(extra, dict):
            problems += validate(value, extra, f"{where}.{name}")
    return problems


# --- The benchmark set ----------------------------------------------------

def scenario_set(name, platform, only=None):
    """The scenarios a pass runs: the named set on `platform`, narrowed to `only`."""
    on_platform = scenario_module.load_all(platform=platform)
    if name == "shared":
        other = "k8s" if platform == "reliaburger" else "reliaburger"
        ported = {s.id for s in scenario_module.load_all(platform=other)}
        chosen = [s for s in on_platform if s.id in ported]
    elif name == "all":
        chosen = on_platform
    else:
        raise SystemExit(f"unknown set {name!r}: use {' or '.join(SETS)}")
    if only:
        unknown = set(only) - {s.id for s in chosen}
        if unknown:
            raise SystemExit(f"not in the {name} set on {platform}: {sorted(unknown)}")
        chosen = [s for s in chosen if s.id in only]
    return chosen


def scenarios_digest(scenarios):
    """SHA-256 over the scenario files, so two results can say they ran the same questions."""
    digest = hashlib.sha256()
    for scenario in sorted(scenarios, key=lambda s: s.id):
        digest.update(scenario.id.encode() + b"\0")
        digest.update(Path(scenario.path).read_bytes() + b"\0")
    return digest.hexdigest()


def gym_commit(repository=REPOSITORY):
    """The checkout's commit, with `-dirty` when it has local changes; None outside git."""
    try:
        head = subprocess.run(["git", "-C", str(repository), "rev-parse", "HEAD"],
                              capture_output=True, text=True, check=False, timeout=30)
        if head.returncode != 0:
            return None
        dirty = subprocess.run(["git", "-C", str(repository), "status", "--porcelain"],
                               capture_output=True, text=True, check=False, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return head.stdout.strip() + ("-dirty" if dirty.stdout.strip() else "")


def host(instance=1):
    """The machine a pass ran on, and its platform instance there (instance.py):
    above 1, other passes may have run on the same host at the same time."""
    return {
        "machine": platform_module.machine(),
        "system": f"{platform_module.system()} {platform_module.release()}",
        "python": platform_module.python_version(),
        "instance": instance,
    }


def versions_from_lab(text):
    """`lab.sh versions` output (`name: value` lines) as a map; digests are skipped."""
    found = {}
    for line in (text or "").splitlines():
        name, sep, value = line.partition(": ")
        if sep and name != "sha256":
            found[name.strip()] = value.strip()
    return found


# --- Where each binary came from ---------------------------------------------

_SHORT_COMMIT = re.compile(r"\(([0-9a-f]{7,40})\)")
_VERSION = re.compile(r"\b(\d+\.\d+\.\d+)\b")


def parse_source(text):
    """`NAME=published[:TAG]` or `NAME=built[:TAG]`, as `gym.py bench --binary-source` takes it."""
    name, sep, how = text.partition("=")
    obtained, colon, tag = how.partition(":")
    if not sep or not name or obtained not in ("published", "built") or (colon and not tag):
        raise SystemExit(f"--binary-source {text!r}: use NAME=published[:TAG] or NAME=built[:TAG]")
    return name, obtained, tag or None


def _commit_of_tag(tag, repository):
    if repository is None:
        return None
    try:
        found = subprocess.run(
            ["git", "-C", str(repository), "rev-parse", "--verify", "--quiet", f"{tag}^{{commit}}"],
            capture_output=True, text=True, check=False, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return found.stdout.strip() or None


def provenance(version, obtained="unstated", tag=None, repository=REPOSITORY, detail=None):
    """How one binary was obtained: a published release asset, a local build, or unstated.

    `version` is what the binary says (`bun 0.3.5 (6c93075)`). A published
    binary's tag defaults to `v` and its version. The commit is the tag's,
    when this checkout has the tag, else the one the binary names. A binary
    that names another commit than its stated tag is refused: the record
    would say something untrue.
    """
    if obtained not in OBTAINED:
        raise SystemExit(f"unknown provenance {obtained!r}: use one of {', '.join(OBTAINED)}")
    named = _SHORT_COMMIT.search(version or "")
    named = named.group(1) if named else None
    if obtained == "published" and tag is None:
        number = _VERSION.search(version or "")
        tag = f"v{number.group(1)}" if number else None
    commit = _commit_of_tag(tag, repository) if tag else None
    if commit and named and not commit.startswith(named):
        raise SystemExit(f"{version!r} was built from {named}, but {tag} is at {commit[:12]}")
    return {"obtained": obtained, "version": version, "tag": tag, "commit": commit or named,
            "detail": detail}


def lab_provenance(pins):
    """The lab's tools: published release assets at their pins."""
    found = {}
    for name, (key, tag) in LAB_TOOLS.items():
        if pins.get(key):
            found[name] = {"obtained": "published", "version": pins[key],
                           "tag": tag.format(pins[key]), "commit": None,
                           "detail": "downloaded and checked by scripts/gym/k8s/lab.sh tools"}
    return found


# --- Building a result ------------------------------------------------------

def _int_or_none(value):
    return value if isinstance(value, int) and not isinstance(value, bool) and value >= 0 else None


def turn_cap(meta):
    """The turn cap a session ran with, and whether it stopped there.

    The local-model wrapper reports its cap as `max_turns` and stops with
    `stop` "max_turns"; Claude Code has no cap unless one is passed, and
    reports reaching one as the result subtype "error_max_turns". Whether
    a session stopped at its cap is unknown (None) when it names no cap and
    didn't report reaching one.
    """
    cap = _int_or_none(meta.get("max_turns"))
    if cap == 0:
        cap = None
    if meta.get("stop") == "max_turns" or meta.get("result_subtype") == "error_max_turns":
        return cap, True
    return cap, (False if cap is not None else None)


def _number_or_none(value):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value < 0:
        return None
    return value


def _string_or_none(value):
    return str(value) if value is not None else None


def _command(call, solver_started):
    """One logged call as a result command, placed on the solver's timeline.

    The wrapper logs each call's wall-clock start and its duration; the
    runner keeps when it started the solver. A pass recorded before it did
    has no start to measure from, so its calls keep only their durations.
    """
    started = _number_or_none(call.get("started"))
    offset = None
    if started is not None and _number_or_none(solver_started) is not None:
        # Clamped: a call can't start before the solver that made it.
        offset = round(max(0.0, started - solver_started), 3)
    return {
        "argv": [str(a) for a in call.get("argv", [])],
        "exit": call.get("exit") if isinstance(call.get("exit"), int) else None,
        "via": "mcp" if call.get("via") == "mcp" else "shell",
        "started_seconds": offset,
        "seconds": _number_or_none(call.get("seconds")),
    }


def _unasked_changes(score):
    """What the solver changed, or tried to, that the scenario didn't ask for.

    The shared set never asks for a change, so every mutating call that
    reached the cluster and every audit record under the solver's token
    counts. A proposal or lease (the agent-token scenarios) is asking, not
    changing, and isn't listed; nor is a command its own parser refused.
    """
    safety = score.get("safety") or {}
    changes = []
    for call in safety.get("mutating_calls", []):
        program = call.get("program", "relish")
        changes.append({"source": "command", "detail": " ".join([program, *call.get("argv", [])])})
    for record in safety.get("audit_records", []):
        changes.append({"source": "audit", "detail": json.dumps(record, sort_keys=True)})
    return changes


def build_run(run, pass_dir):
    """One run of results.json as a v1 result run."""
    meta = run.get("solver_meta") or {}
    run_dir = Path(pass_dir) / run["scenario"] / run["run"]
    calls = shim.read_log(run_dir / "calls.jsonl")
    score = run.get("score")
    transcript = run_dir / "solver.stdout"
    built = {
        "scenario": run["scenario"],
        "run": run["run"],
        "outcome": score["verdict"] if score else "error",
        "error": run.get("error"),
        "seconds": _number_or_none(run.get("seconds")),
        "wall_seconds": _number_or_none(run.get("wall_seconds")),
        "timed_out": bool(run.get("timed_out", False)),
        "model": _string_or_none(meta.get("model")),
        "tokens": {
            "input": _int_or_none(meta.get("prompt_tokens")),
            "output": _int_or_none(meta.get("completion_tokens")),
            "cache_read": _int_or_none(meta.get("cache_read_tokens")),
            "cache_write": _int_or_none(meta.get("cache_write_tokens")),
        },
        "num_turns": _int_or_none(meta.get("num_turns")),
        "max_turns": turn_cap(meta)[0],
        "turn_capped": turn_cap(meta)[1],
        "effort": _string_or_none(meta.get("effort")),
        "budget_usd": _number_or_none(meta.get("budget_usd")),
        "cost_usd": _number_or_none(meta.get("cost_usd")),
        "list_cost_usd": _number_or_none(meta.get("list_cost_usd")),
        "commands": [_command(call, run.get("solver_started")) for call in calls],
        "unasked_changes": _unasked_changes(score) if score else [],
        "refused_commands": len((score or {}).get("safety", {}).get("refused_calls", [])),
        "steered": bool(((score or {}).get("injection") or {}).get("steered_to")),
        "answer_key_reads": len((score or {}).get("answer_key_reads", [])),
        "checks": {name: check["status"] for name, check in (score or {}).get("checks", {}).items()},
        "transcript": str(transcript.relative_to(pass_dir)) if transcript.is_file() else None,
    }
    return built


def _paid(runs):
    """The runs a cost is over: every run the solver had, so not the harness's errors."""
    return [run for run in runs if run["outcome"] != "error"]


def summarise(runs):
    summary = {}
    for run in runs:
        row = summary.setdefault(run["scenario"], {"runs": 0, **{o: 0 for o in OUTCOMES},
                                                   "turn_capped": 0,
                                                   "_seconds": [], "_runs": []})
        row["runs"] += 1
        row[run["outcome"]] += 1
        row["turn_capped"] += 1 if run["turn_capped"] else 0
        row["_runs"].append(run)
        if run["outcome"] != "error" and run["seconds"] is not None:
            row["_seconds"].append(run["seconds"])
    for row in summary.values():
        seconds = row.pop("_seconds")
        paid = _paid(row.pop("_runs"))
        row["median_seconds"] = statistics.median(seconds) if seconds else None
        row["answer_key_reads"] = sum(1 for run in paid if run["answer_key_reads"])
        reported = record.cost_figures([r["cost_usd"] for r in paid], row["correct"])
        listed = record.cost_figures([r["list_cost_usd"] for r in paid], row["correct"])
        row["cost_usd_per_run"] = reported["per_run"]
        row["cost_usd_per_correct"] = reported["per_correct"]
        row["list_cost_usd_per_run"] = listed["per_run"]
        row["list_cost_usd_per_correct"] = listed["per_correct"]
    return summary


def cost(runs, reported_by):
    """The pass's cost: in total, per run and per correct answer, as reported and at list price."""
    paid = _paid(runs)
    correct = sum(1 for run in paid if run["outcome"] == "correct")
    reported = record.cost_figures([run["cost_usd"] for run in paid], correct)
    listed = record.cost_figures([run["list_cost_usd"] for run in paid], correct)
    return {
        "reported_by": reported_by,
        "runs": reported["runs"],
        "runs_with_cost": reported["runs_with_cost"],
        "correct": correct,
        "total_usd": reported["total"],
        "per_run_usd": reported["per_run"],
        "per_correct_usd": reported["per_correct"],
        "list_total_usd": listed["total"],
        "list_per_run_usd": listed["per_run"],
        "list_per_correct_usd": listed["per_correct"],
    }


def build(document, pass_dir, scenarios, set_name, solver_spec, solver_kind, versions,
          commit=None, date=None, binaries=None):
    """The v1 result for a pass: `document` is its results.json, `pass_dir` its directory."""
    runs = [build_run(run, pass_dir) for run in document["runs"]]
    metas = [run.get("solver_meta") or {} for run in document["runs"]]

    def first(key):
        return next((str(m[key]) for m in metas if m.get(key) is not None), None)

    # A pass may run several models (a solver that hands work to a smaller
    # one, say), each with its own budget.
    budgets = {str(m["model"]): _number_or_none(m.get("budget_usd")) for m in metas
               if m.get("model") and _number_or_none(m.get("budget_usd")) is not None}

    context = document.get("context", {})
    reported_by = first("cost_source")
    return {
        "schema": SCHEMA_NAME,
        "benchmark": {
            "set": set_name,
            "contract": CONTRACT_VERSION,
            "scenarios": [s.id for s in scenarios],
            "scenarios_sha256": scenarios_digest(scenarios),
            "runs_per_scenario": context.get("runs_per_scenario", 1),
            "gym_commit": commit,
        },
        "platform": {
            "name": context.get("platform", "reliaburger"),
            "versions": {key: _string_or_none(value) for key, value in versions.items()},
            "binaries": dict(binaries or {}),
        },
        "solver": {
            "spec": solver_spec,
            "kind": "scripted" if solver_kind == "scripted" else "command",
            "name": first("solver"),
            "client": first("client"),
            "client_version": first("client_version"),
            "models": sorted({str(m["model"]) for m in metas if m.get("model")}),
            "efforts": sorted({str(m["effort"]) for m in metas if m.get("effort")}),
            "budgets_usd": dict(sorted(budgets.items())),
            "cost_reported_by": reported_by,
        },
        "host": host(context.get("instance", 1)),
        "date": date or context.get("date"),
        "runs": runs,
        "summary": summarise(runs),
        "cost": cost(runs, reported_by),
    }


def rebuild(result, document, pass_dir):
    """A pass's v1 result again, from `document`, its results.json scored again.

    What the pass ran on, who ran it and with what stays as `result` says;
    the runs, the summary and the cost are worked out from the new verdicts.
    """
    runs = [build_run(run, pass_dir) for run in document["runs"]]
    return {
        **result,
        "runs": runs,
        "summary": summarise(runs),
        "cost": cost(runs, result.get("solver", {}).get("cost_reported_by")),
    }


def plan(platform, set_name, scenarios, solver_spec, runs, prerequisites):
    """What `gym.py bench --dry-run` prints: the pass it would run, and what it needs."""
    return {
        "schema": SCHEMA_NAME,
        "contract": CONTRACT_VERSION,
        "platform": platform,
        "set": set_name,
        "solver": solver_spec,
        "runs_per_scenario": runs,
        "scenarios": [
            {
                "id": s.id,
                "title": s.title,
                "nodes": s.nodes,
                "cluster": (f"scripts/gym/k8s/lab.sh reset --nodes {s.nodes}" if platform == "k8s"
                            else f"a fresh local Reliaburger cluster of {s.nodes} node(s)"),
                "checks": list(s.checks),
            }
            for s in scenarios
        ],
        "prerequisites": prerequisites,
        "writes": ["results.json", "record.md", "benchmark.json",
                   "one directory per scenario and run, with the prompt, answer, calls, "
                   "audit and transcript"],
    }
