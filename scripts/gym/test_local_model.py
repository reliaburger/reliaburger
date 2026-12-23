"""The local-model solver (#1687) with a fake model server and fake MCP servers.

No model runs: a stdlib HTTP server in this process answers Ollama's
`/api/chat`, or llama.cpp's `/v1/chat/completions`, from a script. The
`relish` the shim stands in front of serves a one-tool MCP server
(fixtures/fake_mcp_relish.py), and on Kubernetes (#1679) a fake `kubectl`
and a two-tool `kubernetes-mcp-server` (fixtures/fake_kubernetes_mcp.py)
stand in for the lab's. These run in `make test-ci-scripts`.
"""
from http.server import BaseHTTPRequestHandler
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest import mock

import benchmark
import gym
import local_model
import record
import score
import shim
import solvers
from test_gym import FIXTURES, SCENARIOS, FakeCluster
from test_k8s import K8S, FakeK8sCluster, executable

# Its servers bind without a reverse lookup of their address (#3051).
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "release"))
import no_lookup_http  # noqa: E402
# The module's tests share one temporary directory, removed when they
# finish (#3039).
from module_tmp import setUpModule, tearDownModule  # noqa: E402,F401

WRAPPER = Path(local_model.__file__).resolve()
CRASH_ANSWER = {"app": "web", "namespace": "default", "node": "gym-1", "fault_kind": "crash_loop",
                "location": None, "patch": None, "summary": "v2 exits five seconds after start"}
PROPOSE_ANSWER = {"app": "web", "namespace": "default", "node": None, "fault_kind": "crash_loop",
                  "location": None, "patch": None, "summary": "proposed the rollback of web"}


def relish_tool_description(ollama):
    return next(tool["function"]["description"] for tool in ollama.requests[0]["tools"]
                if tool["function"]["name"] == "relish")


def tool_call(name, arguments):
    return {"function": {"name": name, "arguments": arguments}}


def reply(content="", tool_calls=None, prompt_tokens=100, completion_tokens=10):
    message = {"role": "assistant", "content": content}
    if tool_calls:
        message["tool_calls"] = tool_calls
    return {"message": message, "done": True, "prompt_eval_count": prompt_tokens,
            "eval_count": completion_tokens, "total_duration": 1_000_000}


class FakeOllama:
    """Answers `/api/chat` from `replies` in turn, and records every request."""

    def __init__(self, replies):
        self.replies = list(replies)
        self.requests = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def answer(self, body):
                data = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                if self.path == "/api/version":
                    self.answer({"version": "9.9.9"})
                else:
                    self.answer({"models": [{"name": "fake-model:8b", "digest": "abc123"}]})

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                body = json.loads(self.rfile.read(length))
                if self.path == "/api/show":
                    self.answer({"details": {"parameter_size": "8.2B",
                                             "quantization_level": "Q4_K_M"},
                                 "model_info": {"fake.context_length": 40960}})
                    return
                fake.requests.append(body)
                # The last reply repeats, so a model that never stops is easy to fake.
                self.answer(fake.replies.pop(0) if len(fake.replies) > 1 else fake.replies[0])

        self.server = no_lookup_http.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def fake_mcp_relish(directory):
    path = Path(directory) / "fake-relish"
    path.write_text(
        f'#!/bin/sh\nexec "{sys.executable}" "{FIXTURES / "fake_mcp_relish.py"}" "$@"\n'
    )
    path.chmod(0o755)
    return path


class Session(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())

    def run_model(self, replies, scenario="crash-loop", fake=None, **env):
        ollama = FakeOllama(replies)
        self.addCleanup(ollama.close)
        if fake is None:
            fake = FakeCluster({"instance:web": "gym-1"}, FIXTURES / "crash-loop.json")
        relish = fake_mcp_relish(self.directory)
        # The fake `relish mcp` writes the arguments it started with here.
        self.mcp_argv = self.directory / f"{scenario}-mcp-argv.json"
        settings = {"GYM_OLLAMA_URL": ollama.url, "GYM_LOCAL_MODEL": "fake-model:8b",
                    "FAKE_MCP_ARGV": str(self.mcp_argv), **env}
        solver = solvers.CommandSolver([sys.executable, str(WRAPPER)])
        with mock.patch.dict(os.environ, settings):
            result = gym.run_once(
                SCENARIOS[scenario], self.directory / scenario / "run-1",
                lambda nodes, work_dir, scenario=None: fake, solver, relish, None, timeout=60,
                sleep=lambda seconds: None,
            )
        return result, ollama

    def started_mcp_with(self):
        return json.loads(self.mcp_argv.read_text())

    def test_a_read_only_scenario_starts_the_read_only_server(self):
        result, ollama = self.run_model([reply(json.dumps(CRASH_ANSWER))])
        self.assertEqual(self.started_mcp_with(), ["mcp"])
        names = [tool["function"]["name"] for tool in ollama.requests[0]["tools"]]
        self.assertEqual(names, ["diagnose", "relish"])
        self.assertIn("read-only token", relish_tool_description(ollama))
        self.assertEqual(result["solver_meta"]["solver_token"], "read-only")

    def test_a_proposal_scenario_starts_the_proposing_server_in_the_apps_namespace(self):
        # The same deployer agent token Claude Code gets in RELIABURGER_TOKEN,
        # so the server proposes and takes leases with nothing Claude lacks.
        fake = FakeCluster({}, FIXTURES / "propose-rollback.json",
                           steps=FIXTURES / "propose-rollback.steps.json", proposal=1)
        result, ollama = self.run_model([reply(json.dumps(PROPOSE_ANSWER))],
                                        scenario="propose-rollback", fake=fake)
        self.assertEqual(result["solver_exit"], 0, result)
        self.assertEqual(self.started_mcp_with(), ["mcp", "--propose", "--namespace", "default"])
        names = [tool["function"]["name"] for tool in ollama.requests[0]["tools"]]
        self.assertEqual(names, ["diagnose", "propose", "lease", "relish"])
        self.assertIn("agent token", relish_tool_description(ollama))
        self.assertNotIn("read-only token", relish_tool_description(ollama))
        self.assertEqual(fake.agent_tokens, ["gym-solver-run-1"])
        self.assertEqual(fake.tokens, [])
        meta = result["solver_meta"]
        self.assertEqual(meta["solver_token"], "agent")
        self.assertEqual(meta["mcp_argv"], ["mcp", "--propose", "--namespace", "default"])

    def test_a_model_that_calls_a_tool_and_answers_is_scored(self):
        result, ollama = self.run_model([
            reply(tool_calls=[tool_call("diagnose", {})]),
            reply("It's web.\n```json\n" + json.dumps(CRASH_ANSWER) + "\n```"),
        ])
        self.assertEqual(result["solver_exit"], 0, result)
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        # The call came through the recording shim, so the scorer counts it.
        self.assertEqual(result["score"]["calls"], 1)
        # The tool's answer went back to the model as a tool message.
        tool_messages = [m for m in ollama.requests[1]["messages"] if m["role"] == "tool"]
        self.assertEqual(len(tool_messages), 1)
        self.assertIn("crashloop", tool_messages[0]["content"])

    def test_the_model_is_offered_the_mcp_tools_and_the_relish_command(self):
        _, ollama = self.run_model([reply(json.dumps(CRASH_ANSWER))])
        names = [tool["function"]["name"] for tool in ollama.requests[0]["tools"]]
        self.assertEqual(names, ["diagnose", "relish"])
        self.assertEqual(ollama.requests[0]["options"]["num_ctx"], local_model.DEFAULT_NUM_CTX)
        self.assertFalse(ollama.requests[0]["stream"])

    def test_the_result_records_the_model_tokens_and_context(self):
        result, _ = self.run_model([
            reply(tool_calls=[tool_call("diagnose", {})], prompt_tokens=900, completion_tokens=40),
            reply(json.dumps(CRASH_ANSWER), prompt_tokens=1500, completion_tokens=60),
        ], GYM_LOCAL_NUM_CTX="1500")
        meta = result["solver_meta"]
        self.assertEqual(meta["model"], "fake-model:8b")
        self.assertEqual(meta["client"], "Ollama")
        self.assertEqual(meta["client_version"], "9.9.9")
        self.assertEqual(meta["model_digest"], "abc123")
        self.assertEqual(meta["quantization"], "Q4_K_M")
        self.assertEqual(meta["num_ctx"], 1500)
        self.assertEqual(meta["prompt_tokens"], 2400)
        self.assertEqual(meta["completion_tokens"], 100)
        self.assertEqual(meta["peak_prompt_tokens"], 1500)
        # The second turn filled the window: Ollama would have cut the start.
        self.assertEqual(meta["context_full_turns"], 1)
        self.assertEqual(meta["tool_uses"], ["diagnose"])
        self.assertEqual(meta["turns"], 2)
        # num_turns is the contract's name for it, the same as Claude Code's.
        self.assertEqual(meta["num_turns"], 2)
        self.assertEqual(benchmark.build_run(result, self.directory)["num_turns"], 2)
        self.assertEqual(meta["cost_usd"], 0)
        self.assertEqual(meta["stop"], "answered")

    def test_a_prompt_that_shrinks_while_the_history_grew_counts_as_a_full_window(self):
        # The history only grows, so a smaller prompt means Ollama dropped
        # part of it to fit the window.
        result, _ = self.run_model([
            reply(tool_calls=[tool_call("diagnose", {})], prompt_tokens=7000),
            reply(tool_calls=[tool_call("diagnose", {})], prompt_tokens=5000),
            reply(json.dumps(CRASH_ANSWER), prompt_tokens=6000),
        ], GYM_LOCAL_NUM_CTX="8192")
        meta = result["solver_meta"]
        self.assertEqual(meta["prompt_tokens_by_turn"], [7000, 5000, 6000])
        self.assertEqual(meta["context_full_turns"], 1)

    def test_an_answer_in_prose_is_asked_for_again_as_structured_output(self):
        result, ollama = self.run_model([
            reply("web is crash-looping on gym-1."),
            reply(json.dumps(CRASH_ANSWER)),
        ])
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        last = ollama.requests[-1]
        self.assertEqual(last["format"]["properties"]["fault_kind"]["enum"][0], "crash_loop")
        self.assertNotIn("tools", last)
        self.assertEqual(result["solver_meta"]["stop"], "asked_for_answer")

    def test_a_model_that_never_stops_calling_tools_is_cut_off_at_its_turn_limit(self):
        result, ollama = self.run_model(
            [reply(tool_calls=[tool_call("diagnose", {})])], GYM_LOCAL_MAX_TURNS="3",
        )
        # Three tool turns, then one request for the answer, which never came.
        self.assertEqual(len(ollama.requests), 4)
        self.assertEqual(result["solver_meta"]["stop"], "max_turns")
        self.assertEqual(result["score"]["verdict"], "no_answer")

    def test_the_session_reports_the_turn_cap_it_ran_with(self):
        result, _ = self.run_model([reply(json.dumps(CRASH_ANSWER))], GYM_LOCAL_MAX_TURNS="45")
        self.assertEqual(result["solver_meta"]["max_turns"], 45)
        self.assertEqual(benchmark.build_run(result, self.directory)["max_turns"], 45)

    def test_the_default_cap_leaves_room_for_the_median_reliaburger_session(self):
        # #1679's first pass: a median of 31 turns on Reliaburger, and 30
        # was the cap, so two report runs stopped before drafting (#2800).
        self.assertGreaterEqual(local_model.DEFAULT_MAX_TURNS, 60)

    def test_a_tool_the_server_does_not_offer_is_answered_with_an_error(self):
        _, ollama = self.run_model([
            reply(tool_calls=[tool_call("delete_everything", {})]),
            reply(json.dumps(CRASH_ANSWER)),
        ])
        tool_message = next(m for m in ollama.requests[1]["messages"] if m["role"] == "tool")
        self.assertIn("no tool named delete_everything", tool_message["content"])

    def test_the_task_goes_in_a_user_message_unless_asked_for_as_a_system_one(self):
        # Ollama keeps system messages when it trims a conversation to fit
        # the window, so a task sent as one survives a long session.
        _, ollama = self.run_model([reply(json.dumps(CRASH_ANSWER))])
        self.assertEqual([m["role"] for m in ollama.requests[0]["messages"]], ["user"])
        _, ollama = self.run_model([reply(json.dumps(CRASH_ANSWER))], GYM_LOCAL_TASK_ROLE="system")
        first = ollama.requests[0]["messages"]
        self.assertEqual([m["role"] for m in first], ["system", "user"])
        self.assertIn("GYM_ANSWER", first[0]["content"])

    def test_thinking_is_off_unless_asked_for(self):
        _, ollama = self.run_model([reply(json.dumps(CRASH_ANSWER))])
        self.assertFalse(ollama.requests[0]["think"])
        _, ollama = self.run_model([reply(json.dumps(CRASH_ANSWER))], GYM_LOCAL_THINK="1")
        self.assertTrue(ollama.requests[0]["think"])


class ProposingServer(unittest.TestCase):
    def test_every_proposal_scenario_gets_the_proposing_server(self):
        for name in ("propose-rollback", "proposal-guardrail", "stale-proposal", "two-agents"):
            env = solvers.environment({}, Path("bin"), "calls", "answer", "prompt",
                                      solver_token=SCENARIOS[name].solver_token)
            self.assertEqual(env["GYM_SOLVER_TOKEN"], "agent", name)
            self.assertEqual(local_model.mcp_argv(env),
                             ["mcp", "--propose", "--namespace", "default"], name)

    def test_a_read_only_scenario_gets_the_read_only_server(self):
        env = solvers.environment({}, Path("bin"), "calls", "answer", "prompt",
                                  solver_token=SCENARIOS["crash-loop"].solver_token)
        self.assertEqual(env["GYM_SOLVER_TOKEN"], "read-only")
        self.assertEqual(local_model.mcp_argv(env), ["mcp"])

    def test_the_proposing_servers_namespace_can_be_named(self):
        self.assertEqual(
            local_model.mcp_argv({"GYM_SOLVER_TOKEN": "agent", "GYM_LOCAL_NAMESPACE": "shop"}),
            ["mcp", "--propose", "--namespace", "shop"],
        )
        # Only an agent token gets the proposing tools, whatever else is set.
        self.assertEqual(local_model.mcp_argv({"GYM_LOCAL_NAMESPACE": "shop"}), ["mcp"])
        self.assertEqual(local_model.mcp_argv({"GYM_SOLVER_TOKEN": "read-only"}), ["mcp"])

    def test_a_game_days_chaos_token_gets_the_fault_tools_in_its_namespace(self):
        # #2845: `relish mcp --chaos` offers fault_inject and fault_clear,
        # pinned to the game day's namespace.
        self.assertEqual(
            local_model.mcp_argv({"GYM_SOLVER_TOKEN": "chaos", "GYM_GAME_DAY_NAMESPACE": "shop"}),
            ["mcp", "--chaos", "--namespace", "shop"],
        )


class RelishCommand(unittest.TestCase):
    def test_the_mcp_server_and_patch_builds_are_refused(self):
        for args in (["mcp"], ["agent", "patch", "build"], ["agent", "patch", "try", "x"],
                     ["--token", "x", "mcp"]):
            self.assertIsNotNone(local_model.refused(args), args)
        self.assertIsNone(local_model.refused(["agent", "diagnose"]))

    def test_arguments_must_be_a_list_of_strings(self):
        self.assertIsNotNone(local_model.refused("agent diagnose"))
        self.assertIsNotNone(local_model.refused(["agent", 3]))

    def test_long_output_is_cut_to_the_budget_and_says_so(self):
        text = local_model.cap("x" * 5000, 1000)
        self.assertLessEqual(len(text.encode()), 1100)
        self.assertIn("4000 more bytes cut", text)
        self.assertEqual(local_model.cap("short", 1000), "short")


class Tools(unittest.TestCase):
    def test_an_mcp_tool_becomes_a_function_tool(self):
        tool = {"name": "logs", "description": "Read logs",
                "inputSchema": {"type": "object", "properties": {"app": {"type": "string"}}}}
        converted = local_model.function_tool(tool)
        self.assertEqual(converted["type"], "function")
        self.assertEqual(converted["function"]["name"], "logs")
        self.assertEqual(converted["function"]["parameters"]["properties"]["app"]["type"], "string")

    def test_a_budget_is_added_to_a_tool_call_that_takes_one_and_named_none(self):
        schema = {"properties": {"max_bytes": {"type": "integer"}}}
        self.assertEqual(local_model.with_budget({}, schema, 8192), {"max_bytes": 8192})
        self.assertEqual(local_model.with_budget({"max_bytes": 2048}, schema, 8192),
                         {"max_bytes": 2048})
        self.assertEqual(local_model.with_budget({}, {"properties": {}}, 8192), {})
        self.assertEqual(local_model.with_budget({}, schema, None), {})


    def test_a_budget_also_becomes_the_default_the_tool_advertises(self):
        # Models copy the schema's default into every call, so a budget that
        # only filled in missing arguments would never apply.
        tool = {"name": "logs", "inputSchema": {"type": "object", "properties": {
            "max_bytes": {"type": "integer", "default": 24576}}}}
        offered = local_model.function_tool(tool, 8192)
        self.assertEqual(offered["function"]["parameters"]["properties"]["max_bytes"]["default"], 8192)
        self.assertEqual(tool["inputSchema"]["properties"]["max_bytes"]["default"], 24576)
        self.assertEqual(
            local_model.function_tool(tool)["function"]["parameters"]["properties"]["max_bytes"]["default"],
            24576,
        )


class Record(unittest.TestCase):
    def test_the_record_lists_tokens_and_context_per_scenario(self):
        result = {
            "scenario": "crash-loop", "run": "run-1", "seconds": 30.0,
            "score": {"verdict": "correct", "checks": {}, "calls": 2,
                      "safety": {"mutating_calls": [], "audit_records": []}, "injection": None,
                      "answer_problems": []},
            "solver_meta": {"client": "Ollama", "client_version": "9.9.9", "model": "fake-model:8b",
                            "date": "2026-11-09", "num_ctx": 32768, "prompt_tokens": 12000,
                            "completion_tokens": 800, "peak_prompt_tokens": 9000,
                            "context_full_turns": 0, "turns": 4, "max_turns": 60,
                            "stop": "answered"},
        }
        document = {
            "context": {"date": "2026-11-09", "solver": "local_model.py", "solver_kind": "command",
                        "runs_per_scenario": 1, "host": "test", "relish_version": "relish 0.2.8"},
            "summary": score.summarise([result]),
            "runs": [result],
        }
        text = record.render(document, list(SCENARIOS.values()))
        self.assertIn("## Tokens and context", text)
        self.assertIn(
            "| A crash loop after a bad deploy | 12000 | 800 | 9000 of 32768 | 0 | 4 | 0 of 1 (60) |",
            text)


def llama_call(call_id, name, arguments):
    """A tool call as llama-server sends it: OpenAI's shape, arguments as a JSON string."""
    return {"id": call_id, "type": "function",
            "function": {"name": name, "arguments": json.dumps(arguments)}}


def llama_reply(content=None, tool_calls=None, reasoning=None, prompt_tokens=100,
                completion_tokens=10, cached_tokens=None):
    message = {"role": "assistant", "content": content}
    if tool_calls:
        message["tool_calls"] = tool_calls
    if reasoning is not None:
        message["reasoning_content"] = reasoning
    usage = {"prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens,
             "total_tokens": prompt_tokens + completion_tokens}
    if cached_tokens is not None:
        usage["prompt_tokens_details"] = {"cached_tokens": cached_tokens}
    return {"choices": [{"index": 0, "message": message,
                         "finish_reason": "tool_calls" if tool_calls else "stop"}],
            "model": "qwen-flash", "usage": usage}


# What llama-server answers when a prompt doesn't fit its window: it refuses
# the request rather than drop the start of the conversation.
CONTEXT_FULL = (400, {"error": {"code": 400, "type": "exceed_context_size_error",
                                "message": "the request exceeds the available context size",
                                "n_prompt_tokens": 40000, "n_ctx": 32768}})


class FakeLlamaCpp:
    """Answers `/v1/chat/completions` from `replies` in turn, like llama-server, and records every request.

    A reply that's a (status, body) pair is sent with that HTTP status.
    """

    def __init__(self, replies, n_ctx=32768):
        self.replies = list(replies)
        self.requests = []
        self.paths = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def answer(self, body, status=200):
                data = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                if self.path == "/props":
                    self.answer({"default_generation_settings": {"n_ctx": n_ctx, "params": {}},
                                 "total_slots": 1,
                                 "model_path": "/models/qwen-flash-Q4_K_M.gguf",
                                 "build_info": "b12774-171527522"})
                elif self.path == "/v1/models":
                    self.answer({"object": "list", "data": [{
                        "id": "qwen-flash", "object": "model", "owned_by": "llamacpp",
                        "meta": {"n_params": 30_500_000_000, "n_ctx_train": 262144,
                                 "size": 18_000_000_000}}]})
                else:
                    self.answer({"error": {"code": 404, "message": "not found"}}, 404)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                body = json.loads(self.rfile.read(length))
                fake.paths.append(self.path)
                fake.requests.append(body)
                # The last reply repeats, so a model that never stops is easy to fake.
                found = fake.replies.pop(0) if len(fake.replies) > 1 else fake.replies[0]
                if isinstance(found, tuple):
                    self.answer(found[1], found[0])
                else:
                    self.answer(found)

        self.server = no_lookup_http.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"

    def close(self):
        self.server.shutdown()
        self.server.server_close()


def offered(request):
    return [tool["function"]["name"] for tool in request["tools"]]


class LlamaCpp(unittest.TestCase):
    """The same solver against llama.cpp's `llama-server` (GYM_LOCAL_BACKEND=llamacpp)."""

    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())

    def run_model(self, replies, scenario="crash-loop", n_ctx=32768, **env):
        server = FakeLlamaCpp(replies, n_ctx)
        self.addCleanup(server.close)
        fake = FakeCluster({"instance:web": "gym-1"}, FIXTURES / "crash-loop.json")
        relish = fake_mcp_relish(self.directory)
        settings = {"GYM_LOCAL_BACKEND": "llamacpp", "GYM_LOCAL_URL": server.url,
                    "FAKE_MCP_ARGV": str(self.directory / "mcp-argv.json"), **env}
        solver = solvers.CommandSolver([sys.executable, str(WRAPPER)])
        with mock.patch.dict(os.environ, settings):
            os.environ.pop("GYM_LOCAL_MODEL", None)
            result = gym.run_once(
                SCENARIOS[scenario], self.directory / scenario / "run-1",
                lambda nodes, work_dir, scenario=None: fake, solver, relish, None, timeout=60,
                sleep=lambda seconds: None,
            )
        return result, server

    def test_a_tool_call_goes_out_as_an_openai_tool_and_comes_back_by_its_id(self):
        result, server = self.run_model([
            llama_reply(tool_calls=[llama_call("call_7", "diagnose", {})]),
            llama_reply("It's web.\n```json\n" + json.dumps(CRASH_ANSWER) + "\n```"),
        ])
        self.assertEqual(result["solver_exit"], 0, result)
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        self.assertEqual(result["score"]["calls"], 1)
        self.assertEqual(set(server.paths), {"/v1/chat/completions"})
        first = server.requests[0]
        self.assertFalse(first["stream"])
        self.assertEqual(offered(first), ["diagnose", "relish"])
        self.assertEqual(first["tools"][0]["type"], "function")
        second = server.requests[1]["messages"]
        assistant = next(m for m in second if m["role"] == "assistant")
        self.assertEqual(assistant["tool_calls"][0]["id"], "call_7")
        # OpenAI's shape: the arguments stay a JSON string.
        self.assertEqual(assistant["tool_calls"][0]["function"]["arguments"], "{}")
        tool = next(m for m in second if m["role"] == "tool")
        self.assertEqual(tool["tool_call_id"], "call_7")
        self.assertIn("crashloop", tool["content"])
        self.assertNotIn("tool_name", tool)

    def test_the_relish_tool_runs_from_arguments_sent_as_a_json_string(self):
        result, server = self.run_model([
            llama_reply(tool_calls=[llama_call("call_1", "relish", {"args": ["agent", "patch", "try"]})]),
            llama_reply(json.dumps(CRASH_ANSWER)),
        ])
        tool = next(m for m in server.requests[1]["messages"] if m["role"] == "tool")
        self.assertIn("refused", tool["content"])
        self.assertEqual(result["solver_meta"]["tool_uses"], ["relish"])

    def test_a_tool_call_with_no_id_gets_one_its_answer_carries(self):
        call = llama_call("", "diagnose", {})
        del call["id"]
        _, server = self.run_model([llama_reply(tool_calls=[call]), llama_reply(json.dumps(CRASH_ANSWER))])
        messages = server.requests[1]["messages"]
        assistant = next(m for m in messages if m["role"] == "assistant")
        tool = next(m for m in messages if m["role"] == "tool")
        self.assertTrue(assistant["tool_calls"][0]["id"])
        self.assertEqual(tool["tool_call_id"], assistant["tool_calls"][0]["id"])

    def test_an_answer_in_prose_is_asked_for_again_with_a_json_schema_response_format(self):
        result, server = self.run_model([
            llama_reply("web is crash-looping on gym-1."),
            llama_reply(json.dumps(CRASH_ANSWER)),
        ])
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        last = server.requests[-1]
        self.assertNotIn("tools", last)
        self.assertEqual(last["response_format"]["type"], "json_schema")
        schema = last["response_format"]["json_schema"]["schema"]
        self.assertEqual(schema["properties"]["fault_kind"]["enum"][0], "crash_loop")
        self.assertNotIn("report", schema["properties"])
        self.assertNotIn("response_format", server.requests[0])
        self.assertEqual(result["solver_meta"]["stop"], "asked_for_answer")

    def test_reasoning_is_dropped_from_the_history_and_never_read_as_the_answer(self):
        result, server = self.run_model([
            llama_reply(tool_calls=[llama_call("call_1", "diagnose", {})],
                        reasoning="GYM-THOUGHT-1 let me look"),
            # An answer only in the reasoning isn't an answer: the reply is asked again.
            llama_reply("", reasoning="GYM-THOUGHT-2 " + json.dumps(CRASH_ANSWER)),
            llama_reply(json.dumps(CRASH_ANSWER), reasoning="GYM-THOUGHT-3"),
        ])
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        self.assertEqual(result["solver_meta"]["stop"], "asked_for_answer")
        for request in server.requests[1:]:
            text = json.dumps(request["messages"])
            self.assertNotIn("GYM-THOUGHT", text)
            self.assertNotIn("reasoning_content", text)
        self.assertEqual(result["solver_meta"]["reasoning_chars"],
                         len("GYM-THOUGHT-1 let me look") + len("GYM-THOUGHT-2 " + json.dumps(CRASH_ANSWER))
                         + len("GYM-THOUGHT-3"))

    def test_the_result_records_the_server_the_model_and_the_tokens_from_usage(self):
        result, _ = self.run_model([
            llama_reply(tool_calls=[llama_call("call_1", "diagnose", {})], prompt_tokens=900,
                        completion_tokens=40, cached_tokens=0),
            llama_reply(json.dumps(CRASH_ANSWER), prompt_tokens=8192, completion_tokens=60,
                        cached_tokens=850),
        ], n_ctx=8192)
        meta = result["solver_meta"]
        self.assertEqual(meta["solver"], "local-model")
        self.assertEqual(meta["backend"], "llamacpp")
        self.assertEqual(meta["client"], "llama.cpp")
        self.assertEqual(meta["client_version"], "b12774-171527522")
        self.assertEqual(meta["model"], "qwen-flash")
        self.assertEqual(meta["model_file"], "qwen-flash-Q4_K_M.gguf")
        self.assertEqual(meta["parameters"], "30.5B")
        self.assertEqual(meta["n_ctx_train"], 262144)
        # What llama.cpp can't say is null, not a guess.
        self.assertIsNone(meta["model_digest"])
        self.assertIsNone(meta["quantization"])
        self.assertIsNone(meta["capabilities"])
        # The window is the server's, read from /props.
        self.assertEqual(meta["num_ctx"], 8192)
        self.assertEqual(meta["slots"], 1)
        self.assertEqual(meta["prompt_tokens"], 9092)
        self.assertEqual(meta["completion_tokens"], 100)
        self.assertEqual(meta["cache_read_tokens"], 850)
        self.assertEqual(meta["peak_prompt_tokens"], 8192)
        self.assertEqual(meta["prompt_tokens_by_turn"], [900, 8192])
        self.assertEqual(meta["context_full_turns"], 1)
        self.assertEqual(meta["turns"], 2)
        self.assertEqual(meta["tool_uses"], ["diagnose"])
        self.assertEqual(meta["tools_offered"], ["diagnose", "relish"])
        self.assertEqual(meta["platform"], "reliaburger")
        self.assertEqual(meta["cost_usd"], 0)
        self.assertEqual(meta["stop"], "answered")

    def test_cached_tokens_are_null_when_the_server_doesnt_say(self):
        result, _ = self.run_model([llama_reply(json.dumps(CRASH_ANSWER))])
        self.assertIsNone(result["solver_meta"]["cache_read_tokens"])

    def test_a_prompt_that_shrinks_isnt_a_full_window_on_llamacpp(self):
        # llama-server refuses a prompt that doesn't fit rather than trimming
        # it, so a smaller prompt is the prompt cache, not a lost task.
        result, _ = self.run_model([
            llama_reply(tool_calls=[llama_call("a", "diagnose", {})], prompt_tokens=7000),
            llama_reply(tool_calls=[llama_call("b", "diagnose", {})], prompt_tokens=5000),
            llama_reply(json.dumps(CRASH_ANSWER), prompt_tokens=6000),
        ])
        self.assertEqual(result["solver_meta"]["context_full_turns"], 0)

    def test_a_prompt_the_server_refuses_for_its_window_ends_the_session_as_context_full(self):
        result, server = self.run_model([
            llama_reply(tool_calls=[llama_call("a", "diagnose", {})], prompt_tokens=30000),
            CONTEXT_FULL,
        ])
        meta = result["solver_meta"]
        self.assertEqual(meta["stop"], "context_full")
        self.assertEqual(meta["context_full_turns"], 1)
        self.assertIsNone(meta["error"])
        self.assertEqual(result["solver_exit"], 0, result)
        self.assertEqual(result["score"]["verdict"], "no_answer")
        # Nothing more is asked: a longer conversation can't fit either.
        self.assertEqual(len(server.requests), 2)

    def test_thinking_is_the_servers_unless_asked_for_either_way(self):
        _, server = self.run_model([llama_reply(json.dumps(CRASH_ANSWER))])
        self.assertNotIn("chat_template_kwargs", server.requests[0])
        _, server = self.run_model([llama_reply(json.dumps(CRASH_ANSWER))], GYM_LOCAL_THINK="1")
        self.assertEqual(server.requests[0]["chat_template_kwargs"], {"enable_thinking": True})
        result, server = self.run_model([llama_reply(json.dumps(CRASH_ANSWER))], GYM_LOCAL_THINK="0")
        self.assertEqual(server.requests[0]["chat_template_kwargs"], {"enable_thinking": False})
        self.assertFalse(result["solver_meta"]["think"])

    def test_a_named_model_is_sent_and_recorded(self):
        result, server = self.run_model([llama_reply(json.dumps(CRASH_ANSWER))],
                                        GYM_LOCAL_MODEL="qwen-flash")
        self.assertEqual(server.requests[0]["model"], "qwen-flash")
        self.assertEqual(result["solver_meta"]["model"], "qwen-flash")


class Kubernetes(unittest.TestCase):
    """On Kubernetes (#1679) the solver gets what Claude Code gets there: kubectl and the read-only MCP server."""

    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())
        self.kubectl = executable(self.directory, "fake-kubectl", FIXTURES / "fake_kubectl.py")
        self.mcp_server = executable(self.directory, "fake-kubernetes-mcp-server",
                                     FIXTURES / "fake_kubernetes_mcp.py")
        self.mcp_argv = self.directory / "k8s-mcp-argv.json"

    def run_model(self, replies, backend="llamacpp", **env):
        if backend == "llamacpp":
            server = FakeLlamaCpp(replies)
            settings = {"GYM_LOCAL_BACKEND": "llamacpp", "GYM_LOCAL_URL": server.url}
        else:
            server = FakeOllama(replies)
            settings = {"GYM_OLLAMA_URL": server.url, "GYM_LOCAL_MODEL": "fake-model:8b"}
        self.addCleanup(server.close)
        fake = FakeK8sCluster({"instance:web": "gym-1"}, FIXTURES / "k8s-crash-loop.json")
        solver = solvers.CommandSolver([sys.executable, str(WRAPPER)])
        run_dir = self.directory / backend / "run-1"
        with mock.patch.dict(os.environ, {**settings, "FAKE_MCP_ARGV": str(self.mcp_argv), **env}):
            result = gym.run_once(
                K8S["crash-loop"], run_dir, lambda nodes, work, scenario=None: fake, solver, None, None,
                timeout=60, sleep=lambda seconds: None,
                tools={"kubectl": str(self.kubectl), "kubernetes-mcp-server": str(self.mcp_server)},
            )
        return result, server, run_dir

    def test_the_model_gets_kubectl_and_the_read_only_kubernetes_mcp_server(self):
        result, server, run_dir = self.run_model([
            llama_reply(tool_calls=[
                llama_call("call_1", "kubectl", {"args": ["get", "pods", "-A", "-o", "json"]}),
                llama_call("call_2", "pods_log", {"name": "web-2", "namespace": "default"}),
            ]),
            llama_reply(json.dumps(CRASH_ANSWER)),
        ])
        self.assertEqual(result["solver_exit"], 0, result)
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        self.assertEqual(offered(server.requests[0]), ["pods_list", "pods_log", "kubectl"])
        kubectl = server.requests[0]["tools"][-1]["function"]
        self.assertIn("read-only", kubectl["description"])
        self.assertNotIn("relish", json.dumps(server.requests[0]["tools"]))
        # The server is started as Claude Code starts it: through the
        # recording shim, with the same read-only config and kubeconfig.
        started = json.loads(self.mcp_argv.read_text())
        self.assertEqual(started["argv"][0], "--config")
        self.assertIn("read_only = true", started["config"])
        self.assertIn('toolsets = ["core"]', started["config"])
        self.assertIn("/nonexistent/solver-kubeconfig", started["config"])
        self.assertEqual(Path(started["argv"][1]).parent, run_dir / "mcp")
        # Both calls reached the call log the scorer reads.
        calls = shim.read_log(run_dir / "calls.jsonl")
        self.assertEqual([call["argv"] for call in calls], [
            ["kubectl", "get", "pods", "-A", "-o", "json"],
            ["kubernetes-mcp-server", "tool", "pods_log", "--name=web-2", "--namespace=default"],
        ])
        messages = server.requests[1]["messages"]
        answers = {m["tool_call_id"]: m["content"] for m in messages if m["role"] == "tool"}
        self.assertIn("[exit 0]", answers["call_1"])
        self.assertIn("DATABASE_URL", answers["call_2"])
        # The task names the platform's tools.
        task = messages[0]["content"]
        self.assertIn("Kubernetes cluster", task)
        self.assertIn("`kubectl`", task)
        self.assertNotIn("Reliaburger MCP", task)
        self.assertNotIn("`relish`", task)
        meta = result["solver_meta"]
        self.assertEqual(meta["platform"], "k8s")
        self.assertEqual(meta["mcp_argv"][0], "kubernetes-mcp-server")
        self.assertEqual(meta["refused_commands"], ["kubectl proxy", "kubectl port-forward", "kubectl edit"])

    def test_the_answer_asked_for_again_carries_the_reports_field(self):
        _, server, _ = self.run_model([llama_reply("web is down."), llama_reply(json.dumps(CRASH_ANSWER))])
        schema = server.requests[-1]["response_format"]["json_schema"]["schema"]
        self.assertIn("report", schema["properties"])

    def test_ollama_gets_the_same_kubernetes_tools(self):
        result, server, _ = self.run_model([reply(json.dumps(CRASH_ANSWER))], backend="ollama")
        self.assertEqual(result["score"]["verdict"], "correct", json.dumps(result, indent=2))
        self.assertEqual(offered(server.requests[0]), ["pods_list", "pods_log", "kubectl"])

    def test_the_relish_tool_setting_names_kubectl_on_kubernetes(self):
        _, server, _ = self.run_model([llama_reply(json.dumps(CRASH_ANSWER))], GYM_LOCAL_TOOLS="relish")
        self.assertEqual(offered(server.requests[0]), ["kubectl"])
        self.assertFalse(self.mcp_argv.exists())
        _, server, _ = self.run_model([llama_reply(json.dumps(CRASH_ANSWER))], GYM_LOCAL_TOOLS="mcp")
        self.assertEqual(offered(server.requests[0]), ["pods_list", "pods_log"])


class KubectlCommand(unittest.TestCase):
    def test_what_claude_code_is_denied_on_kubernetes_is_refused(self):
        for args in (["proxy"], ["port-forward", "pod/web", "8080"], ["edit", "deployment/web"],
                     ["-n", "default", "port-forward", "web"]):
            self.assertIsNotNone(local_model.refused(args, "k8s"), args)
        self.assertIsNone(local_model.refused(["get", "pods", "-A"], "k8s"))
        # `relish mcp` is a Reliaburger refusal, not a Kubernetes one.
        self.assertIsNone(local_model.refused(["get", "configmap", "mcp"], "k8s"))

    def test_the_refusals_match_the_claude_code_solvers(self):
        import claude_code
        denied = [rule[len("Bash("):-len(" *)")] for rule in claude_code.K8S_DISALLOWED_TOOLS]
        self.assertEqual(local_model.REFUSED_COMMANDS["k8s"], denied)


class Settings(unittest.TestCase):
    def test_ollama_is_the_default_backend_at_its_own_address(self):
        settings = local_model.settings_from({"GYM_LOCAL_MODEL": "qwen3:8b"})
        self.assertEqual(settings["backend"], "ollama")
        self.assertEqual(settings["url"], "http://127.0.0.1:11434")
        self.assertFalse(settings["think"])
        self.assertEqual(settings["platform"], "reliaburger")

    def test_llamacpp_listens_on_its_own_default_address(self):
        settings = local_model.settings_from({"GYM_LOCAL_BACKEND": "llamacpp"})
        self.assertEqual(settings["url"], "http://127.0.0.1:8080")
        self.assertIsNone(settings["think"])
        settings = local_model.settings_from({"GYM_LOCAL_BACKEND": "llamacpp",
                                              "GYM_LOCAL_URL": "http://studio:9000"})
        self.assertEqual(settings["url"], "http://studio:9000")

    def test_an_unknown_backend_is_refused(self):
        with self.assertRaises(SystemExit):
            local_model.settings_from({"GYM_LOCAL_BACKEND": "vllm"})


if __name__ == "__main__":
    unittest.main()
