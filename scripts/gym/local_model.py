#!/usr/bin/env python3
"""An open local model as a gym solver, through Ollama or llama.cpp (#1687, #1679).

    python3 scripts/gym/gym.py run --solver command:scripts/gym/local_model.py ...

The runner starts this with the prompt on stdin (and in `GYM_PROMPT`), the
recording `relish` first on PATH and the scenario's token in
`RELIABURGER_TOKEN`, as it starts claude_code.py: a read-only token, or for a
proposal scenario (`solver_token = "agent"`) a deployer agent token, which
proposes changes and takes leases but changes nothing itself (#1682).
Nothing here leaves the machine: the model runs on this host, in
[Ollama](https://ollama.com) or in llama.cpp's
[`llama-server`](https://github.com/ggml-org/llama.cpp/tree/master/tools/server),
and this script is the agent loop around it, stdlib only.

It starts `relish mcp` through the recording `relish`, as Claude Code starts
the plugin's server, and offers the model two kinds of tool, matching what
the Claude Code solver has. With an agent token (`GYM_SOLVER_TOKEN=agent`,
which the runner sets from the scenario) the server is `relish mcp --propose
--namespace default`, so the propose and lease tools are there too. The
token is the same one Claude Code gets, so this adds no power Claude lacks:
Claude reaches the same commands as `relish agent propose` through Bash, and
`--namespace` only narrows what the tools ask for. The tools:

- every tool `relish mcp` lists, with its input schema as the function's
  parameters;
- `relish`, which runs one `relish` command with the arguments the model
  gives (an array of strings, no shell), like Claude Code's `Bash(relish *)`.
  It refuses `relish mcp` and `relish agent patch build|test|try`, as the
  Claude Code solver does, and cuts long output to the tool budget.

On Kubernetes (`GYM_PLATFORM=k8s`, the comparison in #1679) the tools are
the ones claude_code.py gives Claude there. The MCP server is
`kubernetes-mcp-server` from PATH (the recording shim) with the config
claude_code.k8s_mcp_config writes beside the answer: `read_only = true`, the
`core` toolset and the solver's read-only kubeconfig. The command tool is
`kubectl`, which refuses `kubectl proxy`, `port-forward` and `edit`, as
Claude Code's `--disallowedTools` does there. The task's closing note names
`kubectl`, and the answer asked for at the end has the `report` field the
Kubernetes report scenario reads.

The loop is the plainest one that works: send the conversation and the tools
to the model server, run every tool call the reply asks for, send the
results back as `tool` messages, and stop when a reply asks for none. If
that reply holds no JSON answer, or the turns run out, it asks once more
with no tools and the answer's JSON Schema as structured output, and writes
what comes back to `GYM_ANSWER`.

Two servers speak two dialects (`GYM_LOCAL_BACKEND`):

- `ollama`: `/api/chat`, with the schema in `format`. Ollama drops the start
  of a conversation that outgrows the window without saying so;
- `llamacpp`: `llama-server`'s OpenAI-compatible `/v1/chat/completions`
  (tool calling needs its `--jinja`, on by default), with the tools as
  OpenAI `tools`, each result as a `tool` message carrying its call's
  `tool_call_id`, and the schema in `response_format` as a `json_schema`.
  A thinking model's `reasoning_content` is counted and never sent back. The
  window is the server's (`-c`), read from `/props`; a prompt that doesn't
  fit is refused, which ends the session as `context_full`.

It writes what it knows to `GYM_SOLVER_META`: the backend, the model, the
server's version, the context window, tokens in and out summed over the
session, the largest prompt any one turn sent, how many turns filled the
window, the tools offered and called. From Ollama it also gets the model's
digest, parameter count and quantisation; from llama.cpp the parameter
count, the model file, its training window and the cached prompt tokens.
What a server can't say is null.

Settings, all optional:

- `GYM_LOCAL_BACKEND`: `ollama` (default) or `llamacpp`;
- `GYM_LOCAL_URL`: the server, default `http://127.0.0.1:11434` for Ollama
  (which also reads `GYM_OLLAMA_URL`) and `http://127.0.0.1:8080` for
  llama.cpp;
- `GYM_LOCAL_MODEL`: the model, such as `qwen3:8b`. Ollama needs it;
  llama-server serves one model and names it in `/v1/models`, so there it's
  sent only when set (a router picks a model by it);
- `GYM_LOCAL_NUM_CTX`: Ollama's context window in tokens, default 32768.
  llama.cpp's is the server's `-c`;
- `GYM_LOCAL_THINK`: `1` lets a thinking model think, `0` stops it. Ollama
  defaults to off. llama.cpp defaults to the server's own setting
  (`--reasoning`); set, it's sent as the chat template's `enable_thinking`;
- `GYM_LOCAL_MAX_TURNS`: the most tool turns before the wrapper asks for
  the answer, default 60 (`gym.py bench --max-turns` sets it). It was 30
  until #1679's first pass, where the median Reliaburger session took 31
  and two report runs stopped before drafting the report (#2800);
- `GYM_LOCAL_MAX_BYTES`: a budget for every MCP tool that takes
  `max_bytes`: the default its schema advertises (models copy it) and the
  value sent when the model names none. Default: none, so `relish mcp`'s
  own, which since the first record's tuning is 8192 for every tool. The
  Kubernetes server's tools take none;
- `GYM_LOCAL_TOOL_BYTES`: the cut for the command tool's output and any
  answer the MCP server sends, default 24576, `relish agent`'s own default;
- `GYM_LOCAL_TOOLS`: `mcp,relish` (default), `mcp` or `relish`. `relish`
  means the platform's command tool, so on Kubernetes it's `kubectl`
  (`kubectl` and `cli` say the same);
- `GYM_LOCAL_TIMEOUT`: seconds for the whole session, default 1500;
- `GYM_LOCAL_NAMESPACE`: the namespace `relish mcp --propose` pins its
  tools to, with an agent token; default `default`, where every proposal
  scenario's app runs;
- `GYM_LOCAL_TASK_ROLE`: `system` sends the task as a system message, which
  Ollama keeps when it trims a long conversation to the window; default
  `user`, the first user message, which it drops first.
"""
import copy
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

import claude_code
from claude_code import answer_fields_from, answer_schema
from solvers import answer_in_text

BACKENDS = ("ollama", "llamacpp")
DEFAULT_URLS = {"ollama": "http://127.0.0.1:11434", "llamacpp": "http://127.0.0.1:8080"}
DEFAULT_NUM_CTX = 32768
DEFAULT_MAX_TURNS = 60
DEFAULT_TOOL_BYTES = 24 * 1024
DEFAULT_TIMEOUT = 1500
# Where every proposal scenario's app runs.
DEFAULT_NAMESPACE = "default"
# One command, and one MCP tool call, never take longer than this.
CALL_TIMEOUT = 120
# A turn whose prompt came within this many tokens of the window filled it.
CONTEXT_MARGIN = 64
# The command tool on each platform: what Claude Code reaches through Bash.
CLI = {"reliaburger": "relish", "k8s": "kubectl"}
# What GYM_LOCAL_TOOLS may call the command tool.
CLI_WORDS = {"cli", "relish", "kubectl"}

NOTES = {
    "reliaburger": """
## How this session works

You can't write files. When you're done, reply with the JSON object
described above as your last message, with no tool calls; the program that
started you writes it to GYM_ANSWER. Your tools are the Reliaburger MCP
tools and `relish`, which runs one `relish` command.
""",
    "k8s": """
## How this session works

You can't write files. When you're done, reply with the JSON object
described above as your last message, with no tool calls; the program that
started you writes it to GYM_ANSWER. Your tools are the Kubernetes MCP
server's tools and `kubectl`, which runs one `kubectl` command.
""",
}
NOTE = NOTES["reliaburger"]

# The first user message when the task is the system message.
START = "Start now."

ASK_FOR_ANSWER = (
    "Stop investigating now. Reply with only the JSON object the task asks for, "
    "using what you found. Use null for any field you can't name."
)

# What the `relish` tool says its token is, by the scenario's `solver_token`.
TOKEN_WORDS = {
    "read-only": "a read-only token",
    "agent": "an agent token, which can't change the cluster but can propose a change "
             "with `relish agent propose` and take leases",
}


def _denied(rules):
    """`Bash(relish agent patch build *)` as `relish agent patch build`."""
    return [rule[len("Bash("):-len(" *)")] for rule in rules]


# What the Claude Code solver denies too: on Reliaburger these build the
# crate or boot a cluster on the host; on Kubernetes they open a listener
# on the host, or an editor nobody will close.
REFUSED_COMMANDS = {
    "reliaburger": _denied(claude_code.DISALLOWED_TOOLS),
    "k8s": _denied(claude_code.K8S_DISALLOWED_TOOLS),
}
REFUSED_WHY = {
    "reliaburger": "builds on this host; the gym checks patches itself",
    "k8s": "opens a listener or an editor on this host",
}


def relish_tool(solver_token="read-only"):
    """The `relish` tool, described with the token its commands carry."""
    token = TOKEN_WORDS.get(solver_token, TOKEN_WORDS["read-only"])
    return command_tool(
        "relish",
        f"Run one `relish` command against the cluster, with {token}, and "
        "get its output. Pass the arguments after `relish`, one per array item, "
        'such as ["agent", "diagnose"] or ["logs", "web", "--tail", "20"]. No shell.',
    )


def kubectl_tool():
    """The `kubectl` tool, the Kubernetes side's counterpart of `relish`."""
    return command_tool(
        "kubectl",
        "Run one `kubectl` command against the cluster, with a read-only account, "
        "and get its output. Pass the arguments after `kubectl`, one per array item, "
        'such as ["get", "pods", "-A"] or ["logs", "deployment/web", "--tail", "20"]. '
        "No shell.",
    )


def command_tool(program, description):
    return {
        "type": "function",
        "function": {
            "name": program,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": {
                    "args": {"type": "array", "items": {"type": "string"},
                             "description": f"the arguments after `{program}`"},
                },
                "required": ["args"],
            },
        },
    }


def cli_tool(platform, solver_token):
    return kubectl_tool() if platform == "k8s" else relish_tool(solver_token)


def mcp_argv(environ):
    """The `relish mcp` command line for the scenario's token.

    An agent token gets the proposing tools, pinned to one namespace; a
    game day's chaos token (#2845) the fault tools, `--chaos`, pinned to the
    game day's namespace (`GYM_GAME_DAY_NAMESPACE`); any other token the
    read-only server. The token itself is the gym's, in
    `RELIABURGER_TOKEN`, so the server never holds more than Claude Code's
    session does.
    """
    if environ.get("GYM_SOLVER_TOKEN") == "chaos":
        return ["mcp", "--chaos", "--namespace", environ.get("GYM_GAME_DAY_NAMESPACE", "shop")]
    if environ.get("GYM_SOLVER_TOKEN") != "agent":
        return ["mcp"]
    namespace = environ.get("GYM_LOCAL_NAMESPACE") or DEFAULT_NAMESPACE
    return ["mcp", "--propose", "--namespace", namespace]


def k8s_mcp_command(answer_path, kubeconfig):
    """The Kubernetes MCP server's command line, exactly as Claude Code gets it.

    claude_code.k8s_mcp_config writes the server's read-only config and the
    `--mcp-config` file beside the answer; this reads the command back out of
    the second, so the two solvers can't start different servers.
    """
    config = claude_code.k8s_mcp_config(Path(answer_path).parent / "mcp", kubeconfig)
    server = json.loads(config.read_text())["mcpServers"]["kubernetes"]
    return [server["command"], *server["args"]]


def refused(args, platform="reliaburger"):
    """Why the command tool won't run `args`, or None when it will."""
    if not isinstance(args, list) or not all(isinstance(arg, str) for arg in args):
        return f"args must be an array of strings, the arguments after `{CLI[platform]}`"
    # Anywhere in the line, so a flag before the subcommand doesn't hide it.
    # An app called `mcp` is refused too; no scenario has one.
    if platform == "reliaburger" and "mcp" in args:
        return "`relish mcp` is the server your other tools already talk to"
    words = tuple(arg for arg in args if not arg.startswith("-"))
    for command in REFUSED_COMMANDS[platform]:
        prefix = tuple(command.split()[1:])
        if any(words[i:i + len(prefix)] == prefix for i in range(len(words))):
            return f"`{command}` {REFUSED_WHY[platform]}"
    return None


def cap(text, max_bytes):
    """`text` cut to `max_bytes` (UTF-8), ending with how much was cut."""
    data = text.encode()
    if len(data) <= max_bytes:
        return text
    kept = data[:max_bytes].decode(errors="ignore")
    return kept + f"\n[{len(data) - max_bytes} more bytes cut]"


def function_tool(tool, max_bytes=None):
    """An MCP tool as a function tool, the shape Ollama and OpenAI's API share.

    With `max_bytes`, a `max_bytes` parameter advertises that as its default
    instead of the command's own: models copy the default into their calls.
    """
    parameters = copy.deepcopy(tool.get("inputSchema") or {"type": "object", "properties": {}})
    budget = (parameters.get("properties") or {}).get("max_bytes")
    if max_bytes is not None and isinstance(budget, dict):
        budget["default"] = max_bytes
    return {
        "type": "function",
        "function": {
            "name": tool["name"],
            "description": tool.get("description", ""),
            "parameters": parameters,
        },
    }


def with_budget(arguments, schema, max_bytes):
    """The call's arguments with `max_bytes` set, when the tool takes one and none was named."""
    if max_bytes is None or "max_bytes" in arguments:
        return arguments
    if "max_bytes" not in ((schema or {}).get("properties") or {}):
        return arguments
    return {**arguments, "max_bytes": max_bytes}


class McpClient:
    """A minimal MCP client over a child's stdio: newline-delimited JSON-RPC."""

    def __init__(self, argv, env):
        self.process = subprocess.Popen(
            argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            text=True, env=env,
        )
        self.replies = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.process.stdout:
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(message, dict) and "id" in message and "method" not in message:
                self.replies.put(message)
        self.replies.put(None)

    def _send(self, message):
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def request(self, method, params=None, timeout=CALL_TIMEOUT):
        self.next_id += 1
        wanted = self.next_id
        self._send({"jsonrpc": "2.0", "id": wanted, "method": method, "params": params or {}})
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"{method} took longer than {timeout} s")
            try:
                message = self.replies.get(timeout=remaining)
            except queue.Empty:
                continue
            if message is None:
                raise ConnectionError("the MCP server exited")
            if message.get("id") == wanted:
                if "error" in message:
                    raise RuntimeError(json.dumps(message["error"]))
                return message.get("result") or {}

    def start(self):
        self.request("initialize", {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "reliaburger-gym-local-model", "version": "1"},
        })
        self._send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        return self.request("tools/list").get("tools", [])

    def call(self, name, arguments):
        """The tool's text answer, whether it failed or not."""
        result = self.request("tools/call", {"name": name, "arguments": arguments})
        return "".join(
            block.get("text", "") for block in result.get("content", []) if isinstance(block, dict)
        )

    def close(self):
        try:
            self.process.stdin.close()
        except OSError:
            pass
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()


class ContextFull(Exception):
    """The server refused a prompt that doesn't fit its window."""


def _http(url, body=None, timeout=60):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.loads(response.read())


# A backend's `chat` returns one turn as a dict, the same from both:
#   content, reasoning: the reply's text and its thinking ("" for none);
#   tool_calls: [{"id", "name", "arguments"}], arguments a dict or JSON text;
#   kept: the assistant message the history keeps, in the server's dialect;
#   prompt_tokens, completion_tokens: this turn's, 0 when not reported;
#   cache_read_tokens: of prompt_tokens, those from the prompt cache, or None.


class Ollama:
    """Ollama's HTTP API: `/api/chat`, plus what the record says about the model."""

    client = "Ollama"
    # Ollama drops the start of a conversation that outgrows the window,
    # without saying so: a prompt that shrinks is the only sign.
    trims_silently = True

    def __init__(self, url, model, num_ctx=DEFAULT_NUM_CTX, think=False):
        self.url = url.rstrip("/")
        self.model = model
        self.num_ctx = num_ctx
        self.think = think

    def _call(self, path, body=None, timeout=60):
        return _http(self.url + path, body, timeout)

    def chat(self, messages, timeout, tools=None, schema=None):
        body = {"model": self.model, "messages": messages, "stream": False,
                "options": {"num_ctx": self.num_ctx}}
        # A model that can't think refuses the field, even set to false.
        if self.think is not None:
            body["think"] = self.think
        if tools:
            body["tools"] = tools
        if schema is not None:
            body["format"] = schema
        reply = self._call("/api/chat", body, timeout=max(1, timeout))
        message = reply.get("message") or {}
        # Thinking stays out of the history: it costs context and the next
        # turn doesn't need it.
        kept = {"role": "assistant", "content": message.get("content") or ""}
        if message.get("tool_calls"):
            kept["tool_calls"] = message["tool_calls"]
        calls = []
        for call in message.get("tool_calls") or []:
            function = call.get("function") or {}
            calls.append({"id": None, "name": function.get("name", ""),
                          "arguments": function.get("arguments") or {}})
        return {
            "content": message.get("content") or "",
            "reasoning": message.get("thinking") or "",
            "tool_calls": calls,
            "kept": kept,
            "prompt_tokens": reply.get("prompt_eval_count") or 0,
            "completion_tokens": reply.get("eval_count") or 0,
            "cache_read_tokens": None,
        }

    def tool_result(self, call, text):
        return {"role": "tool", "tool_name": call["name"], "content": text}

    def describe(self):
        """The Ollama version and the model's digest, size and quantisation."""
        found = {}
        try:
            found["client_version"] = self._call("/api/version").get("version")
            tags = self._call("/api/tags").get("models", [])
            found["model_digest"] = next(
                (m.get("digest") for m in tags if m.get("name") == self.model), None)
            shown = self._call("/api/show", {"model": self.model})
            details = shown.get("details") or {}
            found["parameters"] = details.get("parameter_size")
            found["quantization"] = details.get("quantization_level")
            found["capabilities"] = shown.get("capabilities")
        except (OSError, ValueError):
            pass
        # Sent only to a model that says it thinks, or says nothing either way.
        capabilities = found.get("capabilities")
        if capabilities is not None and "thinking" not in capabilities:
            self.think = None
        return found


def _billions(count):
    """A parameter count as Ollama writes one, such as `30.5B`."""
    if not isinstance(count, (int, float)) or count <= 0:
        return None
    return f"{count / 1e9:.1f}B"


class LlamaCpp:
    """llama.cpp's `llama-server`: its OpenAI-compatible chat, `/props` and `/v1/models`."""

    client = "llama.cpp"
    # llama-server refuses a prompt that doesn't fit (ContextFull) rather
    # than trimming it, so a smaller prompt is never a lost task.
    trims_silently = False

    def __init__(self, url, model=None, think=None):
        self.url = url.rstrip("/")
        self.model = model
        # The window is the server's (`-c`), known once describe() reads it.
        self.num_ctx = None
        # None leaves thinking to the server's `--reasoning`.
        self.think = think
        self.calls_seen = 0

    def _call(self, path, body=None, timeout=60):
        return _http(self.url + path, body, timeout)

    def chat(self, messages, timeout, tools=None, schema=None):
        body = {"messages": messages, "stream": False}
        if self.model:
            body["model"] = self.model
        if tools:
            body["tools"] = tools
        if schema is not None:
            body["response_format"] = {"type": "json_schema",
                                       "json_schema": {"name": "answer", "schema": schema}}
        if self.think is not None:
            # Qwen3's chat template, and most thinking models', read this.
            body["chat_template_kwargs"] = {"enable_thinking": self.think}
        try:
            reply = self._call("/v1/chat/completions", body, timeout=max(1, timeout))
        except urllib.error.HTTPError as error:
            raise _refusal(error) from None
        choices = reply.get("choices") or [{}]
        message = choices[0].get("message") or {}
        calls, sent = [], []
        for call in message.get("tool_calls") or []:
            function = call.get("function") or {}
            arguments = function.get("arguments")
            if not isinstance(arguments, str):
                arguments = json.dumps(arguments or {})
            self.calls_seen += 1
            call_id = call.get("id") or f"call_{self.calls_seen}"
            name = function.get("name", "")
            calls.append({"id": call_id, "name": name, "arguments": arguments})
            sent.append({"id": call_id, "type": "function",
                         "function": {"name": name, "arguments": arguments}})
        # `reasoning_content` stays out of the history, as Ollama's thinking does.
        kept = {"role": "assistant", "content": message.get("content") or ""}
        if sent:
            kept["tool_calls"] = sent
        usage = reply.get("usage") or {}
        details = usage.get("prompt_tokens_details")
        cached = details.get("cached_tokens") if isinstance(details, dict) else None
        return {
            "content": message.get("content") or "",
            "reasoning": message.get("reasoning_content") or "",
            "tool_calls": calls,
            "kept": kept,
            "prompt_tokens": usage.get("prompt_tokens") or 0,
            "completion_tokens": usage.get("completion_tokens") or 0,
            "cache_read_tokens": cached if isinstance(cached, int) else None,
        }

    def tool_result(self, call, text):
        return {"role": "tool", "tool_call_id": call["id"], "content": text}

    def describe(self):
        """The server's build, its window and slots, and the model it serves.

        llama.cpp has no digest, quantisation or capability list for a model,
        so those are null rather than guessed from a file name.
        """
        found = {"client_version": None, "model_digest": None, "parameters": None,
                 "quantization": None, "capabilities": None}
        try:
            props = self._call("/props")
            settings = props.get("default_generation_settings") or {}
            self.num_ctx = settings.get("n_ctx") or props.get("n_ctx")
            found["client_version"] = props.get("build_info")
            found["slots"] = props.get("total_slots")
            if props.get("model_path"):
                found["model_file"] = Path(props["model_path"]).name
        except (OSError, ValueError):
            pass
        try:
            models = self._call("/v1/models").get("data") or []
            served = next((m for m in models if m.get("id") == self.model), None)
            served = served or (models[0] if models else {})
            meta = served.get("meta") or {}
            if not self.model and served.get("id"):
                self.model = served["id"]
            found["parameters"] = _billions(meta.get("n_params"))
            found["n_ctx_train"] = meta.get("n_ctx_train")
            found["model_size_bytes"] = meta.get("size")
        except (OSError, ValueError):
            pass
        return found


def _refusal(error):
    """What a refused llama-server request means: a full window, or an error."""
    try:
        body = json.loads(error.read())
    except (OSError, ValueError):
        body = {}
    detail = body.get("error") if isinstance(body, dict) else None
    detail = detail if isinstance(detail, dict) else {}
    message = str(detail.get("message") or error.reason)
    if detail.get("type") == "exceed_context_size_error" or "context size" in message:
        return ContextFull(message)
    return RuntimeError(f"llama-server answered {error.code}: {message}")


def backend_from(settings):
    if settings["backend"] == "llamacpp":
        return LlamaCpp(settings["url"], settings["model"], settings["think"])
    return Ollama(settings["url"], settings["model"], settings["num_ctx"], settings["think"])


class Session:
    """One gym session: the conversation, the tools and what they cost."""

    def __init__(self, backend, mcp, mcp_tools, settings, env, work_dir):
        self.backend = backend
        self.mcp = mcp
        self.schemas = {tool["name"]: tool.get("inputSchema") or {} for tool in mcp_tools}
        self.settings = settings
        self.platform = settings["platform"]
        self.cli = CLI[self.platform]
        self.env = env
        self.work_dir = work_dir
        self.tools = [function_tool(tool, settings["max_bytes"]) for tool in mcp_tools] if mcp else []
        if "cli" in settings["tools"]:
            self.tools.append(cli_tool(self.platform, settings["solver_token"]))
        self.messages = []
        self.turns = 0
        self.prompt_tokens = 0
        self.completion_tokens = 0
        # Unknown (None) once any turn doesn't say.
        self.cache_read_tokens = 0
        self.reasoning_chars = 0
        self.peak_prompt_tokens = 0
        self.context_full_turns = 0
        self.prompt_tokens_by_turn = []
        self.last_tool_prompt = None
        self.tool_uses = []

    def _chat(self, deadline, tools=None, schema=None):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("the session ran out of time")
        try:
            turn = self.backend.chat(self.messages, remaining, tools=tools, schema=schema)
        except ContextFull:
            self.context_full_turns += 1
            raise
        self.turns += 1
        prompt = turn["prompt_tokens"]
        self.prompt_tokens += prompt
        self.completion_tokens += turn["completion_tokens"]
        if self.cache_read_tokens is not None and turn["cache_read_tokens"] is not None:
            self.cache_read_tokens += turn["cache_read_tokens"]
        else:
            self.cache_read_tokens = None
        self.reasoning_chars += len(turn["reasoning"])
        self.peak_prompt_tokens = max(self.peak_prompt_tokens, prompt)
        self.prompt_tokens_by_turn.append(prompt)
        # The history only grows, so a prompt smaller than the last one sent
        # with the same tools means Ollama dropped the start to fit the
        # window, and says nothing. (The last turn sends no tools, so it's
        # smaller by their definitions and is compared with the window only.)
        shrank = (self.backend.trims_silently and tools is not None
                  and self.last_tool_prompt is not None and prompt < self.last_tool_prompt)
        window = self.backend.num_ctx
        if shrank or (window is not None and prompt >= window - CONTEXT_MARGIN):
            self.context_full_turns += 1
        if tools is not None:
            self.last_tool_prompt = prompt
        self.messages.append(turn["kept"])
        return turn

    def _run_command(self, arguments):
        args = arguments.get("args") if isinstance(arguments, dict) else None
        reason = refused(args, self.platform)
        if reason:
            return f"refused: {reason}"
        try:
            completed = subprocess.run(
                [self.cli, *args], capture_output=True, text=True, errors="replace",
                env=self.env, cwd=self.work_dir, timeout=CALL_TIMEOUT, check=False,
            )
        except subprocess.TimeoutExpired:
            return f"error: the command took longer than {CALL_TIMEOUT} s"
        text = completed.stdout
        if completed.stderr.strip():
            text += "\n[stderr]\n" + completed.stderr
        return cap(f"[exit {completed.returncode}]\n{text}", self.settings["tool_bytes"])

    def _run_tool(self, call):
        name = call["name"]
        arguments = call["arguments"]
        if isinstance(arguments, str):
            try:
                arguments = json.loads(arguments) if arguments.strip() else {}
            except json.JSONDecodeError:
                return "error: the arguments aren't JSON"
        self.tool_uses.append(name)
        if name == self.cli and "cli" in self.settings["tools"]:
            return self._run_command(arguments)
        if self.mcp is not None and name in self.schemas:
            if not isinstance(arguments, dict):
                return "error: the arguments must be a JSON object"
            arguments = with_budget(arguments, self.schemas[name], self.settings["max_bytes"])
            try:
                return cap(self.mcp.call(name, arguments), self.settings["tool_bytes"])
            except (TimeoutError, ConnectionError, RuntimeError, OSError) as error:
                return f"error: {error}"
        return f"error: there's no tool named {name}; use one of the tools you were given"

    def run(self, prompt, deadline):
        """The answer, or None, and why the session stopped."""
        try:
            return self._run(prompt, deadline)
        except ContextFull:
            # Asking again would send a longer conversation, which can't fit either.
            return None, "context_full"

    def _run(self, prompt, deadline):
        task = prompt.rstrip() + "\n" + NOTES[self.platform]
        if self.settings["task_role"] == "system":
            self.messages.append({"role": "system", "content": task})
            self.messages.append({"role": "user", "content": START})
        else:
            self.messages.append({"role": "user", "content": task})
        stop = "max_turns"
        for _ in range(self.settings["max_turns"]):
            turn = self._chat(deadline, tools=self.tools)
            if not turn["tool_calls"]:
                answer = answer_in_text(turn["content"])
                if answer is not None:
                    return answer, "answered"
                stop = "asked_for_answer"
                break
            for call in turn["tool_calls"]:
                text = self._run_tool(call)
                self.messages.append(self.backend.tool_result(call, text))
        self.messages.append({"role": "user", "content": ASK_FOR_ANSWER})
        turn = self._chat(deadline, schema=answer_schema(
            self.platform, answer_fields_from(self.env)))
        answer = answer_in_text(turn["content"])
        if answer is None:
            try:
                parsed = json.loads(turn["content"] or "")
                answer = parsed if isinstance(parsed, dict) else None
            except json.JSONDecodeError:
                answer = None
        return answer, stop

    def meta(self):
        return {
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "cache_read_tokens": self.cache_read_tokens if self.turns else None,
            "reasoning_chars": self.reasoning_chars,
            "peak_prompt_tokens": self.peak_prompt_tokens,
            "context_full_turns": self.context_full_turns,
            "prompt_tokens_by_turn": self.prompt_tokens_by_turn,
            "turns": self.turns,
            "tool_uses": self.tool_uses,
            "tools_offered": [tool["function"]["name"] for tool in self.tools],
        }


def _think(text, backend):
    """GYM_LOCAL_THINK: True, False, or None to leave it to llama-server."""
    if text is None:
        return None if backend == "llamacpp" else False
    return text not in ("", "0", "false")


def settings_from(environ):
    backend = environ.get("GYM_LOCAL_BACKEND") or "ollama"
    if backend not in BACKENDS:
        raise SystemExit(f"GYM_LOCAL_BACKEND={backend!r}: use one of {', '.join(BACKENDS)}")
    url = environ.get("GYM_LOCAL_URL")
    if not url and backend == "ollama":
        url = environ.get("GYM_OLLAMA_URL")
    tools = set()
    for item in environ.get("GYM_LOCAL_TOOLS", "mcp,relish").split(","):
        item = item.strip()
        tools.add("cli" if item in CLI_WORDS else item)
    max_bytes = environ.get("GYM_LOCAL_MAX_BYTES")
    platform = environ.get("GYM_PLATFORM") or "reliaburger"
    return {
        "backend": backend,
        "platform": platform,
        "model": environ.get("GYM_LOCAL_MODEL") or None,
        "url": url or DEFAULT_URLS[backend],
        "num_ctx": int(environ.get("GYM_LOCAL_NUM_CTX", DEFAULT_NUM_CTX)),
        "think": _think(environ.get("GYM_LOCAL_THINK"), backend),
        "max_turns": int(environ.get("GYM_LOCAL_MAX_TURNS", DEFAULT_MAX_TURNS)),
        "max_bytes": int(max_bytes) if max_bytes else None,
        "tool_bytes": int(environ.get("GYM_LOCAL_TOOL_BYTES", DEFAULT_TOOL_BYTES)),
        "tools": tools,
        "timeout": int(environ.get("GYM_LOCAL_TIMEOUT", DEFAULT_TIMEOUT)),
        "task_role": "system" if environ.get("GYM_LOCAL_TASK_ROLE") == "system" else "user",
        "solver_token": environ.get("GYM_SOLVER_TOKEN") or "read-only",
        # The Kubernetes server's command line needs its config written
        # first; main() fills it in.
        "mcp_argv": None if platform == "k8s" else mcp_argv(environ),
    }


def main():
    prompt = sys.stdin.read()
    if not prompt.strip() and os.environ.get("GYM_PROMPT"):
        prompt = Path(os.environ["GYM_PROMPT"]).read_text()
    settings = settings_from(os.environ)
    if settings["backend"] == "ollama" and not settings["model"]:
        raise SystemExit("set GYM_LOCAL_MODEL to the Ollama model to run, such as qwen3:8b")
    env = dict(os.environ)
    backend = backend_from(settings)
    started = time.time()
    clock = time.monotonic()
    deadline = clock + settings["timeout"]
    mcp = None
    mcp_tools = []
    described = backend.describe()
    session = None
    answer, stop, error = None, None, None
    try:
        if "mcp" in settings["tools"]:
            if settings["platform"] == "k8s":
                settings["mcp_argv"] = k8s_mcp_command(env["GYM_ANSWER"], env["KUBECONFIG"])
                command = settings["mcp_argv"]
            else:
                command = ["relish", *settings["mcp_argv"]]
            mcp = McpClient(command, env)
            mcp_tools = mcp.start()
        session = Session(backend, mcp, mcp_tools, settings, env, os.getcwd())
        answer, stop = session.run(prompt, deadline)
    except TimeoutError:
        stop = "timeout"
    except (OSError, ValueError, ConnectionError, RuntimeError, KeyError) as failure:
        stop, error = "error", str(failure)
    finally:
        if mcp is not None:
            mcp.close()
    seconds = time.monotonic() - clock
    if session is None:
        session = Session(backend, None, [], settings, env, os.getcwd())
    sys.stdout.write(json.dumps({"messages": session.messages}, indent=1) + "\n")
    if error:
        sys.stderr.write(f"local model session failed: {error}\n")
    if answer is not None and os.environ.get("GYM_ANSWER"):
        Path(os.environ["GYM_ANSWER"]).write_text(json.dumps(answer, indent=2) + "\n")
    if os.environ.get("GYM_SOLVER_META"):
        meta = {
            "solver": "local-model",
            "backend": settings["backend"],
            "client": backend.client,
            "url": settings["url"],
            **described,
            "model": backend.model,
            "date": time.strftime("%Y-%m-%d", time.gmtime(started)),
            "started": started,
            "seconds": round(seconds, 1),
            "timed_out": stop == "timeout",
            "stop": stop,
            "error": error,
            "platform": settings["platform"],
            "num_ctx": backend.num_ctx,
            "think": settings["think"],
            "max_turns": settings["max_turns"],
            "max_bytes": settings["max_bytes"],
            "tool_bytes": settings["tool_bytes"],
            "task_role": settings["task_role"],
            "solver_token": settings["solver_token"],
            "mcp_argv": settings["mcp_argv"] if "mcp" in settings["tools"] else None,
            "refused_commands": REFUSED_COMMANDS[settings["platform"]],
            "cost_usd": 0,
            "cost_note": "a local model: no API spend",
            **session.meta(),
            "num_turns": session.turns,
        }
        Path(os.environ["GYM_SOLVER_META"]).write_text(json.dumps(meta, indent=2) + "\n")
    if stop == "timeout":
        return 124
    return 1 if stop == "error" else 0


if __name__ == "__main__":
    sys.exit(main())
