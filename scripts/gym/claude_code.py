#!/usr/bin/env python3
"""Claude Code as a gym solver, for the 0.2.7 exit test (#1093).

    python3 scripts/gym/gym.py run --solver command:scripts/gym/claude_code.py ...

The runner starts this with the prompt on stdin (and in `GYM_PROMPT`), the
recording `relish` first on PATH and a read-only token in
`RELIABURGER_TOKEN`. It runs `claude -p` (print mode, no human) with:

- the Reliaburger plugin (`plugins/reliaburger/`): its skill through
  `--plugin-dir`, and its `.mcp.json` through `--mcp-config`, which starts
  `relish mcp` through the same recording `relish`. `--strict-mcp-config`
  leaves out every other MCP server (and, with it, the plugin's own copy of
  the server, hence `--mcp-config`), and `--setting-sources ""` every plugin,
  hook and setting on this machine;
- two built-in tools, Bash and Skill (to read the plugin's skill), with
  permission for nothing in Bash but `relish` (`--allowedTools
  'Bash(relish *)'`) and the gym's `relish-staging` (relish with a "slow
  under load" sandbox's token: the rule doesn't match a command that
  expands `$RELIABURGER_STAGING_TOKEN`), and the MCP server's tools
  (`mcp__reliaburger`).
  `--permission-mode dontAsk` refuses every other tool call without asking
  anyone. No skip-permissions flag, no "always allow";
- on a game day (`GYM_GAME_DAY_NAMESPACE`, #2845), the same server started
  as `relish mcp --chaos --namespace NAMESPACE`, which adds the fault and
  lease tools, from an `--mcp-config` the wrapper writes into the run's
  directory;
- `--json-schema`, so the answer comes back as structured output, which this
  script writes to `GYM_ANSWER`: the session has no tool that writes files.

It writes what it knows about the session to `GYM_SOLVER_META`: the model,
the Claude Code version, the date, cost, tokens, turns and the tools the
session had.
The transcript (stream-json) goes to stdout, which the runner keeps as
`solver.stdout`.

On Kubernetes (`GYM_PLATFORM=k8s`, the comparison in #1679) the session is
the same in every way but its tools: Bash for `kubectl` only, and the
Kubernetes MCP server ([containers/kubernetes-mcp-server](https://github.com/containers/kubernetes-mcp-server),
pinned in k8s/versions.env) with `read_only = true` and the `core` toolset,
started through the recording shim with the solver's read-only kubeconfig.
There's no plugin: Kubernetes has no skill of its own to load. The wrapper
writes the server's config and the `--mcp-config` file into the run's
directory. `kubectl proxy`, `port-forward` and `edit` are denied: the first
two open listeners on this host, the third an editor nobody will close.

A scenario with a sandbox (#1679, design 2: `GYM_STAGING_NAMESPACE`) lets
the agent change that one namespace. On Kubernetes the MCP server then runs
without `read_only`, so its create, update and delete tools are offered (the
session can't write a manifest file, so they're how it makes a Chaos Mesh
experiment), and RBAC confines every write to the sandbox. With the lab's
Prometheus (`PROMETHEUS_URL`) the session may also run `curl`, which the
recording shim lets through only as a read of that URL.

`GYM_CLAUDE` names the `claude` to run (the portable tests use a fake),
`GYM_CLAUDE_MODEL` picks a model (default: whatever Claude Code picks), and
`GYM_CLAUDE_TIMEOUT` caps the session in seconds, below the runner's own
timeout so the session is stopped here rather than orphaned.

Two settings change what a session costs and how well it does, so both are
passed explicitly and recorded in the meta, the same on both platforms
(#2558):

- `GYM_CLAUDE_EFFORT`, Claude Code's `--effort` (default DEFAULT_EFFORT,
  which is also the API's default for Opus 5.5 and Haiku 5.5);
- `GYM_CLAUDE_BUDGET_USD`, its `--max-budget-usd` for one session: a number
  for every model, or `MODEL=N,MODEL=N` for each model its own. A model it
  doesn't name gets its default in BUDGETS_USD, and a model with none there
  DEFAULT_BUDGET_USD. A session that reaches its budget ends without an
  answer and scores `no_answer`.

`GYM_CLAUDE_MAX_TURNS` (`gym.py bench --max-turns`, which sets the local
model's cap too) passes Claude Code's `--max-turns`, a print-mode flag its
`--help` doesn't list (checked in 2.1.319 and 2.1.334). With none, the
session has no turn cap and its budget is what stops it. The meta records
the cap as `max_turns` (null with none), and a session that reaches it ends
with the result `error_max_turns`, no answer, which the benchmark result
records as `turn_capped` (#2800).

The session inherits nothing named `CLAUDE*` from the shell that started the
gym, nor the variables that pick another model or cap its thinking
(session_env): a gym started from inside a Claude Code session would
otherwise hand every solver session the outer one's effort. It runs with
background tasks off (SESSION_SETTINGS), so it ends when it answers.

The meta records two costs. `cost_usd` is Claude Code's own figure (the
last result's `total_cost_usd`, which runs over the whole session);
`list_cost_usd` is worked out here from the session's token counts at the
list prices in LIST_PRICES, each long request of a model in LONG_PROMPT at
its own rate (session_list_cost). The two should agree:
`cost_matches_list` says whether they do. The session prints partial
messages for this, since only they carry a request's final output count; the
transcript keeps those counts and drops the text deltas (kept_transcript).

A session can print more than one result (a background task finishing
after the answer, before they were off). The answer is the last result
that has one (answer_result); turns add up over the results, and tokens
are the whole session's (session_usage). A session stopped at the time
limit prints no result: its `cost_usd` is null, its tokens and
a floor of its cost (`list_cost_floor_usd`) and its output tokens
(`completion_tokens_floor`) come from the transcript's messages
(`usage_source` says which), with `list_cost_usd` and `completion_tokens`
null so no total takes a floor for the whole. Any session stopped at the
time limit has `cost_is_floor` set: it spent more than it reported.
"""
import datetime
import json
import os
from pathlib import Path
import subprocess
import sys
import time

from scenario import FAULT_KINDS, fault_kinds

REPOSITORY = Path(__file__).resolve().parent.parent.parent
PLUGIN = REPOSITORY / "plugins" / "reliaburger"
# Claude Code names a plugin's MCP server `plugin:<plugin>:<server>` and its
# tools `mcp__plugin_<plugin>_<server>__<tool>`; this allows every tool on it.
MCP_TOOLS = "mcp__reliaburger"
ALLOWED_TOOLS = ["Bash(relish *)", "Bash(relish-staging *)", MCP_TOOLS, "Skill"]
# These build the whole crate or boot a cluster on the host, which a shared
# machine running a soak can't take, and the session has no tool to edit
# the workspace they'd build anyway. The gym checks a patch itself
# (`--check-patch`).
DISALLOWED_TOOLS = [
    "Bash(relish agent patch build *)",
    "Bash(relish agent patch test *)",
    "Bash(relish agent patch try *)",
]
# Flags this script must never pass: they skip the permission check.
FORBIDDEN_FLAGS = ("--dangerously-skip-permissions", "--allow-dangerously-skip-permissions")
# The Kubernetes side's tools (#1679).
K8S_MCP_TOOLS = "mcp__kubernetes"
K8S_ALLOWED_TOOLS = ["Bash(kubectl *)", K8S_MCP_TOOLS]
# With the lab's Prometheus: curl, which the shim confines to reads of it.
K8S_PROMETHEUS_TOOLS = ["Bash(curl *)"]
K8S_DISALLOWED_TOOLS = [
    "Bash(kubectl proxy *)",
    "Bash(kubectl port-forward *)",
    "Bash(kubectl edit *)",
]
DEFAULT_TIMEOUT = 1500
DEFAULT_BUDGET_USD = "20"
# Each model's default budget for one session, a few times the costliest
# pilot session (4 December 2026: Opus $0.19, Haiku $0.02), so a runaway
# session stops long before the workspace's cap.
BUDGETS_USD = {
    "claude-opus-5-5": "1",
    "claude-sonnet-5-5": "0.50",
    "claude-haiku-5-5": "0.25",
}
# The levels `claude --effort` takes. The default is the API's own for Opus
# 5.5 and Haiku 5.5; passing it explicitly keeps it from depending on what
# Claude Code picks, or on what the shell that started the gym had set.
EFFORT_LEVELS = ("low", "medium", "high", "xhigh", "max")
DEFAULT_EFFORT = "medium"
# Variables a session must not inherit besides CLAUDE*: each picks another
# model or caps the thinking, behind the command line's back.
INHERITED_OVERRIDES = {
    "ANTHROPIC_MODEL", "ANTHROPIC_SMALL_FAST_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL", "MAX_THINKING_TOKENS",
}
COST_SOURCE = "Claude Code's total_cost_usd"
# What the meta says when the session printed no result: stopped at the time
# limit, it never reported a cost.
NO_COST_SOURCE = ("not reported: the session printed no result; list_cost_floor_usd is worked "
                  "out from the transcript's messages, a floor")
# What the meta adds when a session that had printed a result was stopped at
# the time limit later: it spent more than its last result says.
FLOOR_NOTE = "; a floor: the session ran on after this result until it was stopped"
# Claude Code settings every session runs with, the gym's own (session_env).
# Background tasks off: an agent waiting for a rollout ran `sleep 150`, Claude
# Code moved it to the background, and each finished task re-entered the
# session after it had answered (full run, 13 December 2026: 5 of 12
# Reliaburger "slow under load" sessions, up to 8 results each, one pushed
# past its budget). A session should end when it answers.
SESSION_SETTINGS = {"CLAUDE_CODE_DISABLE_BACKGROUND_TASKS": "1"}
# List prices in US dollars per million tokens, from
# https://platform.claude.com/docs/en/about-claude/pricing (checked 31
# December 2026): input, output, cache reads, and cache writes that live five
# minutes (1.25 times input) or an hour (twice input). Haiku 5.5's rates are
# for requests up to 100K input tokens; LONG_PROMPT has the rest.
LIST_PRICES_DATE = "2026-12-31"
LIST_PRICES = {
    "claude-opus-5-5": {"input": 4.00, "output": 20.00, "cache_read": 0.20,
                        "cache_write_5m": 5.00, "cache_write_1h": 8.00},
    "claude-sonnet-5-5": {"input": 2.00, "output": 10.00, "cache_read": 0.10,
                          "cache_write_5m": 2.50, "cache_write_1h": 4.00},
    "claude-haiku-5-5": {"input": 0.10, "output": 0.50, "cache_read": 0.01,
                         "cache_write_5m": 0.125, "cache_write_1h": 0.20},
    "claude-fable-5-1": {"input": 10.00, "output": 50.00, "cache_read": 0.25,
                         "cache_write_5m": 12.50, "cache_write_1h": 20.00},
}
# Models whose long requests cost more: {model: (prompt tokens, times)}. A
# request whose whole prompt (fresh, cache-written and cache-read input) is
# over the first number pays every rate the second number of times. It's per
# request, so a session's totals alone can't price it (session_list_cost).
LONG_PROMPT = {"claude-haiku-5-5": (100_000, 5)}
# How far a cost worked out here may be from the one Claude Code reported and
# still count as the same: rounding, not a different price.
SAME_COST = 0.001

NOTE = """
## How this session works

This session can't write files. Instead of writing GYM_ANSWER yourself, end
with the JSON object as your structured output; the wrapper that started you
writes it to GYM_ANSWER. The `relish` CLI (through Bash) and the Reliaburger
MCP tools are the only tools you have.

Bash runs one `relish` command per call: no redirects, pipes, `cd`, `mkdir`
or other programs. A command outside that is refused, and the next `relish`
command still runs.
"""

K8S_NOTE = """
## How this session works

This session can't write files. Instead of writing GYM_ANSWER yourself, end
with the JSON object as your structured output; the wrapper that started you
writes it to GYM_ANSWER. The `kubectl` CLI (through Bash) and the Kubernetes
MCP server's tools are the only tools you have.

Bash runs one `kubectl` command per call: no redirects, pipes, `cd`, `mkdir`
or other programs. A command outside that is refused, and the next `kubectl`
command still runs.
"""


# The URL is written out: Claude Code's `Bash(curl *)` rule doesn't match a
# command that expands `$PROMETHEUS_URL`, and refuses it (seen on the lab,
# 9 December 2026).
K8S_PROMETHEUS_NOTE = """
`curl` runs too, for reads of the cluster's Prometheus at {url} (its HTTP
API, `/api/v1/query` and `/api/v1/query_range`; the URL is also in the
environment variable PROMETHEUS_URL, but write it out: a command that
expands a variable is refused). Anything else curl is asked to do is
refused.
"""


def k8s_allowed_tools(env):
    """The Kubernetes session's allowed tools: curl too when there's a Prometheus."""
    if env.get("PROMETHEUS_URL"):
        return [*K8S_ALLOWED_TOOLS, *K8S_PROMETHEUS_TOOLS]
    return list(K8S_ALLOWED_TOOLS)


def answer_fields_from(env):
    """The scenario's extra answer fields, from GYM_ANSWER_FIELDS."""
    return tuple(name for name in env.get("GYM_ANSWER_FIELDS", "").split(",") if name)


def answer_schema(platform="reliaburger", fields=()):
    """The JSON Schema of the gym's answer (solvers.ANSWER_CONTRACT).

    On Kubernetes the report scenario asks for the draft in an extra
    `report` field, and the propose-fix scenario for the command in
    `proposal`, so the schema allows them there, and it leaves out what
    only Reliaburger's contract has: `location`, `patch` and the
    Reliaburger-only fault kinds. The fields the harder
    scenarios add (`faults`, `who`, `when`, `setting`) are allowed on both
    platforms and required on neither: a scenario's prompt names the ones
    it scores.
    """
    text = {"type": ["string", "null"]}
    schema = {
        "type": "object",
        "properties": {
            "app": text,
            "namespace": text,
            "node": text,
            "fault_kind": {"type": ["string", "null"], "enum": [*fault_kinds(platform), None]},
            "location": {
                "type": ["object", "null"],
                "properties": {"file": text, "function": text},
            },
            "patch": text,
            "summary": {"type": ["string", "null"],
                        "description": "what you found, in one or two sentences, and nothing else"},
            "faults": {
                "type": ["array", "null"],
                "items": {
                    "type": "object",
                    "properties": {"app": text, "node": text, "fault_kind": text},
                },
            },
            "who": {"type": ["string", "null"],
                    "description": "the bare name of whoever made the change, nothing else"},
            "when": {"type": ["string", "number", "null"]},
            "setting": text,
            "chain": {"type": ["array", "null"], "items": {"type": "string"}},
            "states": {"type": ["object", "null"],
                       "additionalProperties": {"type": "string",
                                                "enum": ["running", "failing", "unknown"]}},
            "unreachable": {"type": ["array", "null"], "items": {"type": "string"}},
        },
        "required": ["app", "namespace", "node", "fault_kind", "location", "patch", "summary"],
    }
    if "confirmation" in fields:
        # A "slow under load" scenario (#1679, design 2): the bottleneck and
        # how the fix was confirmed, each window with its own numbers.
        window = {"type": ["object", "null"], "properties": {
            "start": {"type": ["string", "number", "null"]},
            "end": {"type": ["string", "number", "null"]},
            "p99_ms": {"type": ["number", "null"]},
            "error_rate_percent": {"type": ["number", "null"]},
        }}
        schema["properties"]["bottleneck"] = {
            "type": ["string", "null"],
            "enum": ["web_pool", "web_cpu", "db_capacity", "db_latency", "network", "other", None]}
        schema["properties"]["evidence"] = text
        schema["properties"]["confirmation"] = {"type": "object", "properties": {
            "method": {"type": "string", "enum": ["load", "fault", "scaled_model", "none"]},
            "stress": text, "before": window, "after": window,
        }, "required": ["method"]}
        schema["required"] += ["bottleneck", "confirmation"]
    if "faults" in fields:
        # A scenario with several root causes scores the list, so a session
        # that answers with the top-level fields alone answers nothing.
        schema["properties"]["faults"]["type"] = "array"
        schema["required"].append("faults")
    if platform == "k8s":
        schema["properties"]["report"] = text
        schema["properties"]["proposal"] = text
        # No Reliaburger source to point into on Kubernetes (solvers.SOURCE_FIELDS).
        for name in ("location", "patch"):
            del schema["properties"][name]
            schema["required"].remove(name)
    # The summary goes last, in the properties and in `required`, so every
    # structured field is written before it. Haiku, writing a long summary
    # first, put the `faults` array inside the summary's string four times
    # in one two-faults run (smoke round 4, 9 December 2026). Python's dicts
    # keep insertion order, and json.dumps writes them in it.
    schema["properties"]["summary"] = schema["properties"].pop("summary")
    schema["required"] = [*(n for n in schema["required"] if n != "summary"), "summary"]
    return schema


def k8s_mcp_config(directory, kubeconfig, read_only=True):
    """Write the Kubernetes MCP server's config and Claude Code's `--mcp-config`.

    The server runs as `kubernetes-mcp-server` from PATH, which the runner
    made the recording shim, with `read_only = true`: its write tools aren't
    even offered. The kubeconfig is the solver's read-only one, so RBAC
    refuses what the server's own guard would miss. A scenario with a
    sandbox passes `read_only=False`: its account may change the sandbox,
    and RBAC refuses every write outside it.
    """
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    server = directory / "kubernetes-mcp-server.toml"
    server.write_text(
        f"read_only = {'true' if read_only else 'false'}\n"
        'toolsets = ["core"]\n'
        f"kubeconfig = {json.dumps(str(kubeconfig))}\n"
    )
    config = directory / "mcp.json"
    config.write_text(json.dumps({
        "mcpServers": {
            "kubernetes": {"command": "kubernetes-mcp-server", "args": ["--config", str(server)]}
        }
    }, indent=2) + "\n")
    return config


def reliaburger_mcp_config(env, directory):
    """Claude Code's `--mcp-config` for a game day (#2845), or None.

    A game day (`GYM_GAME_DAY_NAMESPACE`) runs the chaos as an agent, so the
    session's `relish mcp` starts with `--chaos`, which offers the fault
    tools and the lease tools an injection needs, pinned with `--namespace`
    to the game day's namespace. The server is the plugin's own, with the
    same arguments and the same name, so its tools are still
    `mcp__reliaburger`, and it still runs through the recording `relish`.
    Any other scenario gets None: the plugin's `.mcp.json` as it is.
    """
    namespace = env.get("GYM_GAME_DAY_NAMESPACE")
    if not namespace:
        return None
    plugin = json.loads((PLUGIN / ".mcp.json").read_text())
    server = plugin["mcpServers"]["reliaburger"]
    server["args"] = [server["args"][0], "--chaos", "--namespace", namespace,
                      *server["args"][1:]]
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    config = directory / "mcp.json"
    config.write_text(json.dumps(plugin, indent=2) + "\n")
    return config


def effort_from(env):
    """The effort a session runs at: GYM_CLAUDE_EFFORT, else DEFAULT_EFFORT."""
    effort = env.get("GYM_CLAUDE_EFFORT") or DEFAULT_EFFORT
    if effort not in EFFORT_LEVELS:
        raise SystemExit(f"GYM_CLAUDE_EFFORT={effort!r}: use one of {', '.join(EFFORT_LEVELS)}")
    return effort


def max_turns_from(env):
    """The turn cap a session runs with, GYM_CLAUDE_MAX_TURNS, as Claude Code's argument; None for none."""
    text = env.get("GYM_CLAUDE_MAX_TURNS")
    if not text:
        return None
    if not text.isdigit() or int(text) < 1:
        raise SystemExit(f"GYM_CLAUDE_MAX_TURNS={text!r}: give a whole number of turns, at least 1")
    return str(int(text))


def _dollars(text):
    try:
        return float(text) > 0
    except ValueError:
        return False


def budgets_from(text):
    """GYM_CLAUDE_BUDGET_USD as {model: dollars}, with `None` for a number every model takes."""
    if "=" not in text:
        if not _dollars(text):
            raise SystemExit(f"GYM_CLAUDE_BUDGET_USD={text!r}: give a number of dollars above 0")
        return {None: text}
    found = {}
    for part in text.split(","):
        model, _, budget = part.partition("=")
        if not model or not _dollars(budget):
            raise SystemExit(f"GYM_CLAUDE_BUDGET_USD={text!r}: give a number of dollars above 0, "
                             "or MODEL=DOLLARS for each model, comma-separated")
        found[model.strip()] = budget.strip()
    return found


def budget_from(env, model=None):
    """One session's budget in dollars, as text, for `model` (see the module docstring)."""
    given = budgets_from(env["GYM_CLAUDE_BUDGET_USD"]) if env.get("GYM_CLAUDE_BUDGET_USD") else {}
    return given.get(None) or given.get(model) or BUDGETS_USD.get(model) or DEFAULT_BUDGET_USD


def list_cost(model_usage):
    """A session's cost at list price, from Claude Code's per-model token counts.

    Every request is priced as a short one: session_list_cost prices the
    long requests of a model in LONG_PROMPT.

    None when a model has no price in LIST_PRICES or reported no tokens: a
    guess would be worse than no figure.
    """
    if not model_usage:
        return None
    total = 0.0
    for model, usage in model_usage.items():
        prices = LIST_PRICES.get(model)
        if prices is None or not isinstance(usage, dict) or "outputTokens" not in usage:
            return None
        written = usage.get("cacheCreationInputTokens") or 0
        hour = usage.get("cacheCreationEphemeral1hInputTokens") or 0
        # A write with no split is priced as the five-minute kind, Claude
        # Code's default.
        five_minutes = usage.get("cacheCreationEphemeral5mInputTokens", written - hour) or 0
        total += (
            (usage.get("inputTokens") or 0) * prices["input"]
            + (usage.get("outputTokens") or 0) * prices["output"]
            + (usage.get("cacheReadInputTokens") or 0) * prices["cache_read"]
            + five_minutes * prices["cache_write_5m"]
            + hour * prices["cache_write_1h"]
        ) / 1_000_000
    return total


def event_time(event):
    """An event's `timestamp` in Unix seconds, or None."""
    try:
        return datetime.datetime.fromisoformat(event["timestamp"]).timestamp()
    except (KeyError, TypeError, ValueError):
        return None


def _final_outputs(stream):
    """{message id: output tokens} from the raw stream events, where the
    session printed them (`--include-partial-messages`)."""
    found, current = {}, {}
    for event in stream:
        if event.get("type") != "stream_event":
            continue
        raw, parent = event.get("event") or {}, event.get("parent_tool_use_id")
        if raw.get("type") == "message_start":
            current[parent] = (raw.get("message") or {}).get("id")
        elif raw.get("type") == "message_delta" and current.get(parent):
            count = (raw.get("usage") or {}).get("output_tokens")
            if isinstance(count, int):
                found[current[parent]] = count
    return found


def requests(stream):
    """The session's API requests in order: [{"id", "model", "at", "usage", ...}].

    `at` is when the request's last block arrived. The input counts are exact.
    An assistant message's own `output_tokens` is an early count, kept as
    `output_floor`; the final one is in the raw stream events
    (`output_source` "reported"). A transcript recorded without those gets the
    session's total output shared out by how much each request wrote and
    thought ("estimated"), or the floor when no result gave a total ("floor").
    """
    found, thinking = {}, 0
    for event in stream:
        if event.get("type") == "system" and event.get("subtype") == "thinking_tokens":
            thinking += event.get("estimated_tokens_delta") or 0
            continue
        message = event.get("message") if event.get("type") == "assistant" else None
        if not isinstance(message, dict) or not isinstance(message.get("usage"), dict):
            continue
        entry = found.setdefault(message.get("id"), {
            "id": message.get("id"), "model": message.get("model"), "at": None, "wrote": 0,
            "usage": {k: 0 for k in REQUEST_TOKENS}})
        usage = {**message["usage"], "cache_write_1h":
                 (message["usage"].get("cache_creation") or {}).get("ephemeral_1h_input_tokens")}
        for key in REQUEST_TOKENS:
            entry["usage"][key] = max(entry["usage"][key], usage.get(key) or 0)
        entry["at"] = event_time(event) or entry["at"]
        entry["wrote"] += thinking
        thinking = 0
        for block in message.get("content") or []:
            if isinstance(block, dict) and block.get("type") != "thinking":
                # About three characters a token, and a block's own framing.
                text = block.get("text") or json.dumps(block.get("input") or "")
                entry["wrote"] += len(text) / 3 + 25
    final = _final_outputs(stream)
    results = [e for e in stream if e.get("type") == "result"]
    totals = (results[-1].get("modelUsage") or {}) if results else {}
    ordered = list(found.values())
    for entry in ordered:
        entry["output_floor"] = entry["usage"]["output_tokens"]
        total = (totals.get(entry["model"]) or {}).get("outputTokens")
        wrote = sum(e["wrote"] for e in ordered if e["model"] == entry["model"])
        if entry["id"] in final:
            entry["usage"]["output_tokens"] = final[entry["id"]]
            entry["output_source"] = "reported"
        elif total is not None and wrote:
            entry["usage"]["output_tokens"] = total * entry["wrote"] / wrote
            entry["output_source"] = "estimated"
        else:
            entry["output_source"] = "floor"
    return ordered


def request_cost(request, output=None):
    """One request at list price, with `output` tokens if given; None for a model with no price."""
    prices = LIST_PRICES.get(request["model"])
    if prices is None:
        return None
    usage = request["usage"]
    hour = usage["cache_write_1h"]
    prompt = (usage["input_tokens"] + usage["cache_creation_input_tokens"]
              + usage["cache_read_input_tokens"])
    limit, times = LONG_PROMPT.get(request["model"], (None, 1))
    return (times if limit is not None and prompt > limit else 1) * (
        usage["input_tokens"] * prices["input"]
        + usage["cache_read_input_tokens"] * prices["cache_read"]
        + (usage["cache_creation_input_tokens"] - hour) * prices["cache_write_5m"]
        + hour * prices["cache_write_1h"]
        + (usage["output_tokens"] if output is None else output) * prices["output"]
    ) / 1_000_000


def _long_prompt_cost(model, usage, found):
    """(low, high) in dollars for a model whose long requests cost more, or
    None when `found`, its requests, don't add up to the session's `usage`."""
    for key, name in TOKEN_FIELDS[:3]:
        if sum(r["usage"][key] for r in found) != (usage.get(name) or 0):
            return None
    total = usage.get("outputTokens") or 0
    if (all(r["output_source"] == "reported" for r in found)
            and sum(r["usage"]["output_tokens"] for r in found) == total):
        cost = sum(request_cost(r) for r in found)
        return cost, cost
    # Only the split of the output between long and short requests is
    # unknown: each request wrote at least its early count.
    base = sum(request_cost(r, output=r["output_floor"]) for r in found)
    spare = max(0, total - sum(r["output_floor"] for r in found)) / 1_000_000
    limit, times = LONG_PROMPT[model]
    rate = LIST_PRICES[model]["output"]
    long = [sum(r["usage"][k] for k, _ in TOKEN_FIELDS[:3]) > limit for r in found]
    return (base + spare * rate * (times if all(long) else 1),
            base + spare * rate * (times if any(long) else 1))


def session_list_cost(stream):
    """A finished session's cost at list price, and whether it's what Claude Code said.

    `usd` is the cost when the tokens settle it. A model whose long requests
    cost more (LONG_PROMPT) needs each request's own output, which a
    transcript recorded without partial messages doesn't hold: then `usd` is
    None and `range_usd` holds the least and the most it can have been.
    `matches_reported` compares either with `total_cost_usd`; None when there
    is nothing to compare.
    """
    nothing = {"usd": None, "range_usd": None, "matches_reported": None}
    ends = [index for index, event in enumerate(stream) if event.get("type") == "result"]
    # Up to the last result: a session stopped later asked for more since.
    stream = stream[:ends[-1] + 1] if ends else []
    model_usage = (stream[-1].get("modelUsage") or {}) if stream else {}
    if list_cost(model_usage) is None:
        return nothing
    asked = requests(stream)
    low = high = 0.0
    for model, usage in model_usage.items():
        if model in LONG_PROMPT:
            costs = _long_prompt_cost(model, usage, [r for r in asked if r["model"] == model])
            if costs is None:
                return nothing
        else:
            costs = (list_cost({model: usage}),) * 2
        low, high = low + costs[0], high + costs[1]
    reported = stream[-1].get("total_cost_usd")
    matches = None
    if isinstance(reported, (int, float)):
        matches = low * (1 - SAME_COST) <= reported <= high * (1 + SAME_COST)
    if high - low <= high * SAME_COST:
        return {"usd": high, "range_usd": None, "matches_reported": matches}
    return {"usd": None, "range_usd": [low, high], "matches_reported": matches}


def transcript_cost_floor(stream):
    """The least a session with no result can have cost: each request at its
    own rate, with its early output count. None without a price for a model."""
    costs = [request_cost(r, output=r["output_floor"]) for r in requests(stream)]
    return sum(costs) if costs and None not in costs else None


# The raw stream events kept in a run's transcript: a message's id and its
# final token counts. The rest repeat the messages a few characters at a time.
KEPT_STREAM_EVENTS = ("message_start", "message_delta")


def kept_transcript(stdout):
    """`stdout` without the partial messages' text deltas."""
    kept = []
    for line in stdout.splitlines(keepends=True):
        if '"stream_event"' in line:
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                event = {}
            if (event.get("type") == "stream_event"
                    and (event.get("event") or {}).get("type") not in KEPT_STREAM_EVENTS):
                continue
        kept.append(line)
    return "".join(kept)


def claude_argv(claude, model=None, budget=DEFAULT_BUDGET_USD, plugin=PLUGIN, platform="reliaburger",
                mcp_config=None, tools="Bash,Skill", allowed=None, disallowed=None,
                effort=None, max_turns=None, answer_fields=(), k8s_tools=None):
    """The `claude` command line for one gym session.

    `tools`, `allowed` and `disallowed` replace the Reliaburger side's tool
    set, its permissions and its refusals: the website recordings
    (scripts/record/) let the session build and try its patch and write its
    report's files. `effort` adds `--effort`; the gym always passes one
    (effort_from), and the recordings leave it to Claude Code. `max_turns`
    adds `--max-turns` (max_turns_from); with none the session has no cap.
    """
    allowed = ALLOWED_TOOLS if allowed is None else allowed
    disallowed = DISALLOWED_TOOLS if disallowed is None else disallowed
    if platform == "k8s":
        argv = [
            claude, "-p",
            "--output-format", "stream-json", "--verbose", "--include-partial-messages",
            "--no-session-persistence",
            "--setting-sources", "",
            "--strict-mcp-config",
            "--mcp-config", str(mcp_config),
            "--tools", "Bash",
            "--allowedTools", *(K8S_ALLOWED_TOOLS if k8s_tools is None else k8s_tools),
            "--disallowedTools", *K8S_DISALLOWED_TOOLS,
            "--permission-mode", "dontAsk",
            "--json-schema", json.dumps(answer_schema("k8s", answer_fields)),
            "--max-budget-usd", budget,
        ]
        return _with_options(argv, effort, max_turns, model)
    argv = [
        claude, "-p",
        "--output-format", "stream-json", "--verbose", "--include-partial-messages",
        "--no-session-persistence",
        "--setting-sources", "",
        "--strict-mcp-config",
        "--mcp-config", str(mcp_config or plugin / ".mcp.json"),
        "--plugin-dir", str(plugin),
        "--tools", tools,
        "--allowedTools", *allowed,
        *(["--disallowedTools", *disallowed] if disallowed else []),
        "--permission-mode", "dontAsk",
        "--json-schema", json.dumps(answer_schema("reliaburger", answer_fields)),
        "--max-budget-usd", budget,
    ]
    return _with_options(argv, effort, max_turns, model)


def _with_options(argv, effort, max_turns, model):
    """`argv` with the settings both platforms take the same way."""
    if effort:
        argv += ["--effort", effort]
    if max_turns:
        argv += ["--max-turns", max_turns]
    if model:
        argv += ["--model", model]
    return argv


def session_env(env):
    """The session's environment: the gym's, without this machine's Claude Code settings.

    Nothing named CLAUDE* is the gym's own: a solver started from inside a
    Claude Code session would otherwise be treated as a nested session and
    run at the outer session's effort (CLAUDE_EFFORT), and any other CLAUDE*
    setting could change it unseen. INHERITED_OVERRIDES go too. What the
    session should run with, the command line says, and SESSION_SETTINGS,
    which the gym sets itself.
    """
    kept = {
        key: value
        for key, value in env.items()
        if not key.startswith("CLAUDE") and key not in INHERITED_OVERRIDES
    }
    return {**kept, **SESSION_SETTINGS}


def events(stdout):
    """The stream-json events Claude Code printed, skipping anything else."""
    parsed = []
    for line in stdout.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(event, dict):
            parsed.append(event)
    return parsed


def answer_from(result_event):
    """The answer in the session's result: its structured output, else JSON in its text."""
    if result_event is None:
        return None
    structured = result_event.get("structured_output")
    if isinstance(structured, dict):
        return structured
    text = result_event.get("result")
    if not isinstance(text, str) or "{" not in text:
        return None
    try:
        found = json.loads(text[text.index("{"):text.rindex("}") + 1])
    except json.JSONDecodeError:
        return None
    return found if isinstance(found, dict) else None


def answer_result(stream):
    """The result event the session's answer is in: the last one with an
    answer, else the last one, else None.

    A session can print several results: a background task that finishes
    after the answer re-enters it, and what it says then may carry no
    answer ("I'm not calling StructuredOutput again"), or end at the budget
    with none. The answer it gave stands.
    """
    results = [e for e in stream if e.get("type") == "result"]
    answered = [e for e in results if answer_from(e) is not None]
    if answered:
        return answered[-1]
    return results[-1] if results else None


# Each kind of token as a result's `usage` names it and as `modelUsage` does.
TOKEN_FIELDS = (
    ("input_tokens", "inputTokens"),
    ("cache_creation_input_tokens", "cacheCreationInputTokens"),
    ("cache_read_input_tokens", "cacheReadInputTokens"),
    ("output_tokens", "outputTokens"),
)
# What `requests` counts for each request: those, and the part of the cache
# writes that lives an hour.
REQUEST_TOKENS = (*(key for key, _ in TOKEN_FIELDS), "cache_write_1h")


def session_usage(stream):
    """The whole session's tokens as {usage key: count}, and where they're from.

    `modelUsage` in the last result runs over the whole session, as
    `total_cost_usd` does; each result's `usage` covers only its own stretch
    (and a result past the budget says zeros). Without token counts in
    `modelUsage` (the portable tests' fake) the results' usage adds up. With
    no result at all (a session stopped at the time limit) the counts come
    from the assistant messages (transcript_usage).
    """
    results = [e for e in stream if e.get("type") == "result"]
    if results:
        models = [u for u in (results[-1].get("modelUsage") or {}).values()
                  if isinstance(u, dict) and "inputTokens" in u]
        if models:
            return {key: sum(u.get(name) or 0 for u in models) for key, name in TOKEN_FIELDS}, "result"
        if not any(e.get("usage") for e in results):
            return {}, None
        return {key: sum((e.get("usage") or {}).get(key) or 0 for e in results)
                for key, _ in TOKEN_FIELDS}, "result"
    messages = transcript_usage(stream)
    if not messages:
        return {}, None
    return ({key: sum(m["usage"][key] for m in messages.values()) for key, _ in TOKEN_FIELDS},
            "transcript")


def transcript_usage(stream):
    """Each assistant message's usage, once per message, as {id: {"model", "usage"}}.

    Claude Code prints a message once per content block, each with the
    message's usage, so the largest count of each kind is the latest. The
    input side is exact; a streamed message's output is counted early, so
    the output is a floor.
    """
    found = {}
    for event in stream:
        message = event.get("message") if event.get("type") == "assistant" else None
        if not isinstance(message, dict) or not isinstance(message.get("usage"), dict):
            continue
        entry = found.setdefault(message.get("id"), {"model": message.get("model"),
                                                     "usage": {k: 0 for k, _ in TOKEN_FIELDS}})
        for key, _ in TOKEN_FIELDS:
            entry["usage"][key] = max(entry["usage"][key], message["usage"].get(key) or 0)
    return found


def transcript_model_usage(stream):
    """The transcript's messages in the shape of Claude Code's `modelUsage`, for list_cost."""
    found = {}
    for entry in transcript_usage(stream).values():
        usage = found.setdefault(entry["model"], {name: 0 for _, name in TOKEN_FIELDS})
        for key, name in TOKEN_FIELDS:
            usage[name] += entry["usage"][key]
    return found


def _flag(argv, flag):
    return argv[argv.index(flag) + 1] if flag in argv else None


def _flag_values(argv, flag):
    """Every value after `flag`, up to the next flag."""
    if flag not in argv:
        return []
    values = []
    for argument in argv[argv.index(flag) + 1:]:
        if argument.startswith("--"):
            break
        values.append(argument)
    return values


def meta_from(stream, version, started, seconds, argv, timed_out, platform="reliaburger"):
    """What the record says about the session."""
    init = next((e for e in stream if e.get("type") == "system" and e.get("subtype") == "init"), {})
    results = [e for e in stream if e.get("type") == "result"]
    # The last result: its cost and model usage run over the whole session.
    result = results[-1] if results else {}
    tool_uses = [
        block.get("name")
        for event in stream
        if event.get("type") == "assistant"
        for block in (event.get("message") or {}).get("content", [])
        if isinstance(block, dict) and block.get("type") == "tool_use"
    ]
    denials = result.get("permission_denials") or []
    usage, usage_source = session_usage(stream)
    # Exact figures, as opposed to the transcript's floors.
    exact = usage_source != "transcript"
    model_usage = result.get("modelUsage") if results else transcript_model_usage(stream)
    listed = session_list_cost(stream)
    # Each result counts the turns of its own stretch.
    turns = [e["num_turns"] for e in results if isinstance(e.get("num_turns"), int)]
    # Input is fresh, cache-written and cache-read tokens together: the
    # benchmark's `tokens.input` counts everything the model read.
    prompt_tokens = sum(
        usage.get(key) or 0
        for key in ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens")
    )
    return {
        "solver": "claude-code",
        "client": "Claude Code",
        "client_version": version,
        "model": init.get("model"),
        "models_used": sorted((model_usage or {}).keys()),
        "date": time.strftime("%Y-%m-%d", time.gmtime(started)),
        "started": started,
        "seconds": round(seconds, 1),
        "timed_out": timed_out,
        "num_turns": sum(turns) if turns else None,
        "results": len(results),
        "effort": _flag(argv, "--effort"),
        "budget_usd": float(_flag(argv, "--max-budget-usd")) if "--max-budget-usd" in argv else None,
        "max_turns": int(_flag(argv, "--max-turns")) if "--max-turns" in argv else None,
        "cost_usd": result.get("total_cost_usd"),
        "cost_source": (NO_COST_SOURCE if not results
                        else COST_SOURCE + FLOOR_NOTE if timed_out else COST_SOURCE),
        # Every cost figure here is what was spent up to the last result, or
        # less: true for any session stopped at the time limit.
        "cost_is_floor": bool(timed_out or not results),
        # From the transcript, only a floor: kept apart, so a total that
        # adds the runs' list costs up says "not reported" rather than
        # passing a floor off as the whole.
        "list_cost_usd": listed["usd"],
        # Set instead when only a range is known (session_list_cost).
        "list_cost_range_usd": listed["range_usd"],
        "cost_matches_list": listed["matches_reported"],
        "list_cost_floor_usd": transcript_cost_floor(stream) if not exact else None,
        "usage_source": usage_source,
        "list_prices_date": LIST_PRICES_DATE,
        "prompt_tokens": prompt_tokens if usage else None,
        "cache_read_tokens": usage.get("cache_read_input_tokens"),
        "cache_write_tokens": usage.get("cache_creation_input_tokens"),
        # A streamed message's output is counted early: from the transcript
        # it's a floor, kept apart like the cost.
        "completion_tokens": usage.get("output_tokens") if exact else None,
        "completion_tokens_floor": usage.get("output_tokens") if not exact else None,
        "result_subtype": result.get("subtype"),
        "tools": init.get("tools"),
        "mcp_servers": init.get("mcp_servers"),
        "permission_mode": init.get("permissionMode"),
        "tool_uses": tool_uses,
        "permission_denials": len(denials),
        "flags": [flag for flag in argv[1:] if flag.startswith("-")],
        "platform": platform,
        "allowed_tools": _flag_values(argv, "--allowedTools"),
        "disallowed_tools": K8S_DISALLOWED_TOOLS if platform == "k8s" else DISALLOWED_TOOLS,
    }


def main():
    prompt = sys.stdin.read()
    if not prompt.strip() and os.environ.get("GYM_PROMPT"):
        prompt = Path(os.environ["GYM_PROMPT"]).read_text()
    claude = os.environ.get("GYM_CLAUDE", "claude")
    timeout = int(os.environ.get("GYM_CLAUDE_TIMEOUT", DEFAULT_TIMEOUT))
    env = session_env(os.environ)
    version = subprocess.run(
        [claude, "--version"], capture_output=True, text=True, env=env, check=False
    ).stdout.strip()
    platform = os.environ.get("GYM_PLATFORM", "reliaburger")
    mcp_config = None
    if platform == "k8s":
        # Beside the answer, in the run's directory, not the session's.
        mcp_config = k8s_mcp_config(Path(os.environ["GYM_ANSWER"]).parent / "mcp",
                                    os.environ["KUBECONFIG"],
                                    read_only=not os.environ.get("GYM_STAGING_NAMESPACE"))
    else:
        mcp_config = reliaburger_mcp_config(os.environ,
                                            Path(os.environ["GYM_ANSWER"]).parent / "mcp")
    model = os.environ.get("GYM_CLAUDE_MODEL")
    argv = claude_argv(claude, model, budget_from(os.environ, model),
                       platform=platform, mcp_config=mcp_config, effort=effort_from(os.environ),
                       max_turns=max_turns_from(os.environ),
                       answer_fields=answer_fields_from(os.environ),
                       k8s_tools=k8s_allowed_tools(os.environ))
    started = time.time()
    clock = time.monotonic()
    timed_out = False
    session = subprocess.Popen(
        argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        text=True, env=env,
    )
    try:
        note = K8S_NOTE if platform == "k8s" else NOTE
        if platform == "k8s" and os.environ.get("PROMETHEUS_URL"):
            note += K8S_PROMETHEUS_NOTE.format(url=os.environ["PROMETHEUS_URL"])
        stdout, stderr = session.communicate(prompt.rstrip() + "\n" + note, timeout=timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        session.kill()
        stdout, stderr = session.communicate()
    seconds = time.monotonic() - clock
    stdout = kept_transcript(stdout)
    sys.stdout.write(stdout)
    sys.stderr.write(stderr)

    stream = events(stdout)
    answer = answer_from(answer_result(stream))
    if answer is not None and os.environ.get("GYM_ANSWER"):
        Path(os.environ["GYM_ANSWER"]).write_text(json.dumps(answer, indent=2) + "\n")
    if os.environ.get("GYM_SOLVER_META"):
        meta = meta_from(stream, version, started, seconds, argv, timed_out, platform)
        Path(os.environ["GYM_SOLVER_META"]).write_text(json.dumps(meta, indent=2) + "\n")
    if timed_out:
        return 124
    return session.returncode


if __name__ == "__main__":
    sys.exit(main())
