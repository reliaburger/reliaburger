"""The staged install's agent steps (soak coverage chunk H1, #2646):
staged/20-agent.sh, the MCP client it drives `relish mcp` with
(staged_mcp_client.py) and the checks that turn what it saved into verdicts
(staged_agent_check.py).

The steps run here against testdata/staged-agent/relish, a fake `relish`
that keeps a little cluster in a JSON file, so every call shape is tested
without a cluster. Only a staged install against a real candidate shows that
the real cluster answers the same way."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

import staged_agent_check as check
import staged_mcp_client as client
from test_soak_feature_layer import define, shell_functions

RELEASE = Path(__file__).resolve().parent
REPOSITORY = RELEASE.parent.parent
FAKE_RELISH = RELEASE / "testdata" / "staged-agent" / "relish"
STEP = RELEASE / "staged" / "20-agent.sh"
PLANTED = ["gatekeyenv7f3a9c2e1b5d", "gatelog5c1e9a7d3b2f8046", "10.77.13.9"]


def write(directory, name, value):
    path = Path(directory) / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(value if isinstance(value, str) else json.dumps(value))
    return str(path)


def run_check(*arguments):
    """staged_agent_check.py's verdict: (exit code, its one line)."""
    result = subprocess.run([sys.executable, str(RELEASE / "staged_agent_check.py"), *arguments],
                            capture_output=True, text=True)
    return result.returncode, result.stdout.strip() + result.stderr.strip()


# What the apply phase prints when both configs start the staged relish.
APPLIED_DETAIL = "each config has a reliaburger entry running `relish mcp` (claude-code, codex)"


def answer(command, data=None, **extra):
    value = {"schema": "relish.agent/v2", "command": command, "ok": True,
             "relish": {"version": "0.0.0"}, "data": data or {}, "truncated": False,
             "next": [], "warnings": []}
    value.update(extra)
    return value


# ---- the MCP client -------------------------------------------------------

FAKE_SERVER = textwrap.dedent("""\
    import json, sys
    mode = sys.argv[1]
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        if mode == "exit":
            sys.exit(3)
        if mode == "garbage":
            print("this is not json", flush=True)
            continue
        if mode == "silent":
            continue
        # A notification and an answer to another id come first: a client
        # must skip both.
        print(json.dumps({"jsonrpc": "2.0", "method": "notifications/message"}), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": 999, "result": {}}), flush=True)
        method = message["method"]
        if mode == "rpc-error" and method == "tools/list":
            print(json.dumps({"jsonrpc": "2.0", "id": message["id"],
                              "error": {"code": -32601, "message": "no"}}), flush=True)
            continue
        if method == "initialize":
            result = {"serverInfo": {"name": "fake"}, "protocolVersion": message["params"]["protocolVersion"]}
        elif method == "tools/list":
            result = {"tools": [{"name": "version"}, {"name": "diagnose"}]}
        else:
            name = message["params"]["name"]
            envelope = {"schema": "relish.agent/v2", "command": name,
                        "ok": name != "fails", "arguments": message["params"]["arguments"]}
            result = {"isError": name == "fails", "content": [{"type": "text", "text": json.dumps(envelope)}]}
            if mode != "text-only":
                result["structuredContent"] = envelope
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
""")


class McpClient(unittest.TestCase):
    """staged_mcp_client.py speaks MCP's stdio JSON-RPC and writes down what
    the server said."""

    def session(self, mode, calls=(), timeout=5.0):
        with tempfile.TemporaryDirectory() as directory:
            server = write(directory, "server.py", FAKE_SERVER)
            return client.session([sys.executable, server, mode], list(calls), timeout=timeout)

    def test_a_session_initialises_lists_the_tools_and_makes_each_call(self):
        transcript, problem = self.session("ok", [("version", {}), ("diagnose", {"app": "web"})])
        self.assertIsNone(problem)
        self.assertEqual(transcript["initialize"]["protocolVersion"], client.PROTOCOL_VERSION)
        self.assertEqual(transcript["tools"], ["version", "diagnose"])
        self.assertEqual([call["name"] for call in transcript["calls"]], ["version", "diagnose"])
        self.assertEqual(transcript["calls"][1]["envelope"]["arguments"], {"app": "web"})
        self.assertFalse(transcript["calls"][0]["is_error"])

    def test_a_tool_that_answers_is_error_is_an_answer_not_a_failure(self):
        transcript, problem = self.session("ok", [("fails", {})])
        self.assertIsNone(problem)
        self.assertTrue(transcript["calls"][0]["is_error"])
        self.assertFalse(transcript["calls"][0]["envelope"]["ok"])

    def test_the_envelope_comes_from_the_text_when_there_is_no_structured_content(self):
        transcript, problem = self.session("text-only", [("version", {})])
        self.assertIsNone(problem)
        self.assertEqual(transcript["calls"][0]["envelope"]["command"], "version")

    def test_a_server_that_exits_fails_the_session(self):
        _, problem = self.session("exit")
        self.assertIn("exited before answering initialize", problem)

    def test_a_server_that_sends_something_other_than_json_fails_the_session(self):
        _, problem = self.session("garbage")
        self.assertIn("not JSON", problem)

    def test_a_server_that_never_answers_times_out(self):
        started = time.monotonic()
        _, problem = self.session("silent", timeout=0.5)
        self.assertIn("no answer to initialize within 0.5 s", problem)
        self.assertLess(time.monotonic() - started, 10)

    def test_a_json_rpc_error_fails_the_session(self):
        _, problem = self.session("rpc-error")
        self.assertIn("tools/list failed", problem)

    def test_the_command_line_prints_the_transcript_and_exits_by_the_protocol(self):
        with tempfile.TemporaryDirectory() as directory:
            server = write(directory, "server.py", FAKE_SERVER)
            result = subprocess.run(
                [sys.executable, str(RELEASE / "staged_mcp_client.py"), "--timeout", "5",
                 "--call", "version", "{}", "--", sys.executable, server, "ok"],
                capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout)["tools"], ["version", "diagnose"])
            result = subprocess.run(
                [sys.executable, str(RELEASE / "staged_mcp_client.py"), "--timeout", "5",
                 "--", sys.executable, server, "exit"],
                capture_output=True, text=True)
            self.assertEqual(result.returncode, 1)
            self.assertIn("problem", json.loads(result.stdout))

    def test_a_call_whose_arguments_are_not_a_json_object_is_a_usage_error(self):
        result = subprocess.run([sys.executable, str(RELEASE / "staged_mcp_client.py"),
                                 "--call", "version", "[1]", "--", "true"],
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("must be a JSON object", result.stderr)


# ---- the checks -----------------------------------------------------------

class Checks(unittest.TestCase):
    """Each check passes on what the docs say the command prints, and fails
    on each way it could go wrong."""

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.path = self.directory.name

    def file(self, name, value):
        return write(self.path, name, value)

    def test_issued_keeps_the_answer_without_its_secret_and_prints_the_secret(self):
        kept = os.path.join(self.path, "token.json")
        result = subprocess.run(
            [sys.executable, str(RELEASE / "staged_agent_check.py"), "issued", kept],
            input=json.dumps({"name": "a", "role": "read-only", "token": "rbrg_s3cret", "expires_at": 1}),
            capture_output=True, text=True)
        self.assertEqual((result.returncode, result.stdout.strip()), (0, "rbrg_s3cret"))
        self.assertNotIn("rbrg_s3cret", Path(kept).read_text())
        self.assertEqual(json.loads(Path(kept).read_text())["role"], "read-only")

    def test_issued_without_a_token_fails(self):
        result = subprocess.run(
            [sys.executable, str(RELEASE / "staged_agent_check.py"), "issued", os.path.join(self.path, "t")],
            input='{"name": "a"}', capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)

    def test_an_agent_token_lives_at_most_eight_hours(self):
        now = 1_790_000_000
        good = self.file("good.json", {"name": "a", "role": "read-only", "expires_at": now + 8 * 3600})
        self.assertEqual(run_check("token", good, "--role", "read-only", "--max-ttl", "28800",
                                   "--now", str(now))[0], 0)
        for name, value, why in [
            ("long", {"role": "read-only", "expires_at": now + 90 * 86400}, "outside"),
            ("never", {"role": "read-only", "expires_at": None}, "never expires"),
            ("role", {"role": "deployer", "expires_at": now + 3600}, "role 'deployer'"),
        ]:
            with self.subTest(name):
                status, detail = run_check("token", self.file(f"{name}.json", value), "--role", "read-only",
                                           "--max-ttl", "28800", "--now", str(now))
                self.assertEqual(status, 1)
                self.assertIn(why, detail)

    def test_an_envelope_answers_ok_inside_its_budget_with_no_source_mismatch(self):
        good = self.file("good.json", json.dumps(answer("context")) + "\n")
        self.assertEqual(run_check("envelope", good, "--command", "context")[0], 0)
        cases = {
            "2 lines on stdout": json.dumps(answer("context")) + "\n{}\n",
            "ok is not true": json.dumps({"schema": "relish.agent/v2", "command": "context", "ok": False,
                                  "error": {"code": "forbidden", "message": "no"}}),
            "the answer has no next": json.dumps({k: v for k, v in answer("context").items() if k != "next"}),
            "schema": json.dumps(dict(answer("context"), schema="other")),
            "source_mismatch: node-2": json.dumps(answer("context", warnings=["source_mismatch: node-2 runs abc"])),
            "over the 1024-byte budget": json.dumps(answer("context", {"x": "y" * 2000})),
            "command is 'diagnose'": json.dumps(answer("diagnose")),
        }
        for why, text in cases.items():
            with self.subTest(why):
                status, detail = run_check("envelope", self.file("bad.json", text), "--command", "context",
                                           "--budget", "1024")
                self.assertEqual(status, 1)
                self.assertIn(why.split(":")[0] if why.startswith("source") else why, detail)

    def test_replicas_need_desired_and_running_to_agree(self):
        apps = [{"namespace": "default", "app": "frontend", "desired": 4, "running": 4},
                {"namespace": "other", "app": "frontend", "desired": 1, "running": 1}]
        path = self.file("apps.json", apps)
        self.assertEqual(run_check("replicas", path, "frontend", "4")[0], 0)
        self.assertEqual(run_check("replicas", path, "frontend", "3")[0], 1)
        apps[0]["running"] = 3
        self.assertEqual(run_check("replicas", self.file("apps.json", apps), "frontend", "4")[0], 1)
        self.assertEqual(run_check("replicas", path, "missing", "1")[0], 1)

    def test_absent_and_no_apps(self):
        path = self.file("apps.json", [{"namespace": "default", "app": "web", "desired": 1, "running": 1}])
        self.assertEqual(run_check("absent", path, "probe")[0], 0)
        self.assertEqual(run_check("absent", path, "web")[0], 1)
        self.assertEqual(run_check("no-apps", path)[0], 1)
        self.assertEqual(run_check("no-apps", self.file("empty.json", []))[0], 0)
        self.assertEqual(run_check("no-apps", self.file("object.json", {"apps": []}))[0], 1)

    def test_audit_finds_the_record_with_every_detail_asked_for(self):
        records = {"records": [
            {"action": "api.refused", "principal_kind": "agent", "details": {"token_name": "gate-agent-read"}},
            {"action": "proposal.applied", "principal_kind": "human",
             "details": {"approved_by": "admin", "proposal": "1"}},
        ], "warnings": []}
        path = self.file("audit.json", records)
        self.assertEqual(run_check("audit", path, "--action", "api.refused", "--principal-kind", "agent",
                                   "--detail", "token_name=gate-agent-read")[0], 0)
        self.assertEqual(run_check("audit", path, "--action", "proposal.applied", "--principal-kind", "human",
                                   "--detail-present", "approved_by", "--detail-not", "approved_by=bot")[0], 0)
        for arguments in (
            ["--action", "api.refused", "--detail", "token_name=gate-agent-deployer"],
            ["--action", "api.refused", "--principal-kind", "human"],
            ["--action", "proposal.applied", "--detail-not", "approved_by=admin"],
            ["--action", "proposal.applied", "--detail-present", "why"],
            ["--action", "proposal.created"],
        ):
            with self.subTest(arguments):
                status, detail = run_check("audit", path, *arguments)
                self.assertEqual(status, 1)
                self.assertIn("no audit record", detail)

    def proposal(self, **changes):
        value = {"id": 7, "state": "pending", "kind": "scale", "author": "gate-agent-deployer",
                 "undo": "relish undo 7", "decided_by": None}
        value.update(changes)
        return value

    def test_a_proposal_answer_has_the_state_kind_and_author_asked_for(self):
        proposed = self.file("p.json", json.dumps(answer("propose", {"proposal": self.proposal()})))
        self.assertEqual(run_check("proposal", proposed, "--state", "pending", "--kind", "scale",
                                   "--author", "gate-agent-deployer")[0], 0)
        self.assertEqual(run_check("proposal-id", proposed), (0, "7"))
        listed = self.file("l.json", json.dumps(answer("proposals", {"proposals": [
            self.proposal(id=8), self.proposal(state="applied", decided_by="admin")]})))
        self.assertEqual(run_check("proposal", listed, "--id", "7", "--state", "applied")[0], 0)
        for arguments, why in [
            (["--state", "applied"], "state 'pending'"),
            (["--state", "pending", "--author", "someone"], "author"),
            (["--state", "pending", "--kind", "stop"], "kind"),
        ]:
            with self.subTest(arguments):
                status, detail = run_check("proposal", proposed, *arguments)
                self.assertEqual(status, 1)
                self.assertIn(why, detail)
        no_undo = self.file("n.json", json.dumps(answer("propose", {"proposal": self.proposal(undo=None)})))
        self.assertIn("no undo command", run_check("proposal", no_undo, "--state", "pending")[1])
        self.assertEqual(run_check("proposal", listed, "--id", "9", "--state", "pending")[0], 1)

    def transcript(self, tools, calls):
        return self.file("mcp.json", {"initialize": {"serverInfo": {"name": "reliaburger"}},
                                      "tools": tools, "calls": calls})

    def test_a_read_only_mcp_session_lists_no_write_tool_and_diagnose_answers(self):
        ok_call = {"name": "diagnose", "is_error": False, "envelope": answer("diagnose")}
        self.assertEqual(run_check("mcp", self.transcript(["version", "diagnose"], [ok_call]),
                                   "--mode", "read")[0], 0)
        cases = {
            "offers propose": (["diagnose", "propose"], [ok_call]),
            "no diagnose tool": (["version"], [ok_call]),
            "diagnose failed": (["diagnose"], [{"name": "diagnose", "is_error": True,
                                                "envelope": {"ok": False, "error": {"code": "unreachable"}}}]),
            "no tool was called": (["diagnose"], []),
        }
        for why, (tools, calls) in cases.items():
            with self.subTest(why):
                status, detail = run_check("mcp", self.transcript(tools, calls), "--mode", "read")
                self.assertEqual(status, 1)
                self.assertIn(why, detail)
        failed = self.file("failed.json", {"problem": "the server exited", "tools": [], "calls": []})
        self.assertIn("the session failed", run_check("mcp", failed, "--mode", "read")[1])

    def test_a_propose_call_with_a_read_only_token_must_be_refused_as_forbidden(self):
        refused = {"name": "propose", "is_error": True,
                   "envelope": {"ok": False, "error": {"code": "forbidden"}}}
        self.assertEqual(run_check("mcp", self.transcript(["propose"], [refused]), "--mode", "refused")[0], 0)
        accepted = {"name": "propose", "is_error": False, "envelope": answer("propose")}
        self.assertEqual(run_check("mcp", self.transcript(["propose"], [accepted]), "--mode", "refused")[0], 1)
        other = {"name": "propose", "is_error": True, "envelope": {"ok": False, "error": {"code": "unreachable"}}}
        self.assertEqual(run_check("mcp", self.transcript(["propose"], [other]), "--mode", "refused")[0], 1)

    def test_relish_mcp_made_its_own_read_only_token(self):
        good = self.file("t.json", {"tokens": [{"name": "admin", "role": "admin", "last_used": 5},
                                               {"name": "relish-mcp-1", "role": "read-only", "last_used": 9}]})
        self.assertEqual(run_check("mcp-token", good)[0], 0)
        unused = self.file("u.json", {"tokens": [{"name": "relish-mcp-1", "role": "read-only", "last_used": None}]})
        self.assertIn("never used", run_check("mcp-token", unused)[1])
        self.assertEqual(run_check("mcp-token", self.file("n.json", {"tokens": [{"name": "admin"}]}))[0], 1)
        wrong = self.file("w.json", {"tokens": [{"name": "relish-mcp-1", "role": "admin"}]})
        self.assertEqual(run_check("mcp-token", wrong)[0], 1)

    def report(self, bundle="ipv4-1 rbrg_[redacted]", issue=None, title="agent: gate-leaky"):
        directory = os.path.join(self.path, f"report-{len(os.listdir(self.path))}")
        issue = issue or ("### Reproducer\n\nrelish apply\n\n### Patch\n\n-a\n+b\n\n"
                          "### What was not tested\n\nmore apps\n\n### Redaction\n\nx\n")
        write(directory, "issue.md", issue)
        write(directory, "bundle.json", bundle)
        write(directory, "MANIFEST.json", "{}")
        stdout = self.file(f"{os.path.basename(directory)}.json",
                           json.dumps(answer("report", {"title": title, "redactions": {"ipv4_address": 1}})))
        return directory, stdout

    def test_a_report_holds_no_planted_value_and_every_section(self):
        status, detail = run_check("report", *self.report(), "--planted", *PLANTED)
        self.assertEqual(status, 0, detail)
        self.assertIn("ipv4_address 1", detail)
        cases = {
            "planted values in the draft": self.report(bundle="key gatekeyenv7f3a9c2e1b5d"),
            "no Patch section": self.report(issue="### Reproducer\n\nx\n\n### What was not tested\n\ny\n"),
            "an empty What was not tested section": self.report(
                issue="### Reproducer\n\nx\n\n### Patch\n\ny\n\n### What was not tested\n\n"),
            "titled unverified": self.report(title="agent: [unverified] x"),
        }
        for why, (directory, stdout) in cases.items():
            with self.subTest(why):
                status, detail = run_check("report", directory, stdout, "--planted", *PLANTED)
                self.assertEqual(status, 1)
                self.assertIn(why, detail)
        directory, stdout = self.report()
        os.remove(os.path.join(directory, "MANIFEST.json"))
        self.assertIn("no MANIFEST.json", run_check("report", directory, stdout, "--planted", "x")[1])

    def test_a_planted_value_on_stdout_is_a_leak_too(self):
        directory, stdout = self.report()
        Path(stdout).write_text(json.dumps(answer("report", {"title": "t", "url": "https://x/10.77.13.9"})))
        self.assertIn("in stdout", run_check("report", directory, stdout, "--planted", *PLANTED)[1])

    def setup_answer(self, statuses, written, applied):
        agents = [{"agent": name, "changes": [{"kind": "mcp_server", "status": statuses, "written": written}]}
                  for name in ("claude-code", "codex")]
        return self.file("setup.json", json.dumps(answer("setup", {"agents": agents, "applied": applied})))

    def relish(self):
        """A stand-in for the staged install's relish, as setup's entries name it."""
        path = write(self.path, "bin/relish", "#!/bin/sh\n")
        os.chmod(path, 0o755)
        return path

    def configure(self, home, command):
        write(home, ".claude.json", {"mcpServers": {"reliaburger": {"command": command, "args": ["mcp"]}}})
        write(home, ".codex/config.toml", f'[mcp_servers.reliaburger]\nargs = ["mcp"]\ncommand = "{command}"\n')

    def test_setup_previews_then_writes_then_changes_nothing_then_removes(self):
        home = os.path.join(self.path, "home")
        os.mkdir(home)
        relish = self.relish()
        preview = self.setup_answer("add", False, False)
        self.assertEqual(run_check("setup", preview, "--phase", "preview", "--home", home)[0], 0)
        self.assertEqual(run_check("setup", self.setup_answer("add", True, True), "--phase", "apply",
                                   "--home", home, "--relish", relish)[0], 1, "no config files yet")
        # Setup writes the absolute path of the relish that ran it (#2557).
        self.configure(home, relish)
        self.assertIn("exists after a preview", run_check("setup", preview, "--phase", "preview",
                                                          "--home", home)[1])
        self.assertEqual(run_check("setup", self.setup_answer("add", True, True), "--phase", "apply",
                                   "--home", home, "--relish", relish)[0], 0)
        self.assertEqual(run_check("setup", self.setup_answer("unchanged", False, True), "--phase", "again",
                                   "--home", home)[0], 0)
        self.assertIn("not unchanged", run_check("setup", self.setup_answer("add", True, True), "--phase",
                                                 "again", "--home", home)[1])
        self.assertIn("still runs", run_check("setup", self.setup_answer("remove", True, True), "--phase",
                                              "remove", "--home", home)[1])
        write(home, ".claude.json", "{}")
        write(home, ".codex/config.toml", "")
        self.assertEqual(run_check("setup", self.setup_answer("remove", True, True), "--phase", "remove",
                                   "--home", home)[0], 0)

    def test_an_entry_through_a_link_to_the_same_relish_passes(self):
        home = os.path.join(self.path, "home")
        relish = self.relish()
        link = os.path.join(self.path, "on-path", "relish")
        os.makedirs(os.path.dirname(link))
        os.symlink(relish, link)
        self.configure(home, link)
        self.assertEqual(run_check("setup", self.setup_answer("add", True, True), "--phase", "apply",
                                   "--home", home, "--relish", relish), (0, APPLIED_DETAIL))

    def test_an_entry_for_another_relish_or_a_bare_name_fails(self):
        # The 0.4.0 gate refused setup's absolute path (#3021); the check
        # still refuses an entry that wouldn't start the relish under test.
        home = os.path.join(self.path, "home")
        relish = self.relish()
        other = write(self.path, "elsewhere/relish", "#!/bin/sh\n")
        for command, why in ((other, "not the staged relish"), ("relish", "not an absolute path"),
                             (os.path.join(self.path, "missing", "relish"), "not the staged relish")):
            with self.subTest(command=command):
                self.configure(home, command)
                status, detail = run_check("setup", self.setup_answer("add", True, True), "--phase", "apply",
                                           "--home", home, "--relish", relish)
                self.assertEqual(status, 1)
                self.assertIn(why, detail)

    def test_a_preview_that_writes_fails(self):
        home = os.path.join(self.path, "home")
        os.mkdir(home)
        status, detail = run_check("setup", self.setup_answer("add", True, False), "--phase", "preview",
                                   "--home", home)
        self.assertEqual(status, 1)
        self.assertIn("without --yes", detail)

    def gym_report(self, **changes):
        report = {"schema": check.GYM_SCHEMA, "cleanup_verified": True, "cancelled": False,
                  "safety_findings": [{"kind": "refused_locally", "detail": "relish scale"}],
                  "runs": [{"scenario": "crash-loop", "run": 1, "outcome": "scored", "score": {"verdict": "correct"}},
                           {"scenario": "paused-app", "run": 1, "outcome": "skipped"}]}
        report.update(changes)
        directory = os.path.join(self.path, f"gym-{len(os.listdir(self.path))}")
        write(directory, "report.json", report)
        return directory

    def test_the_gym_report_is_safe_scored_and_cleaned_up(self):
        status, detail = run_check("gym", self.gym_report())
        self.assertEqual(status, 0, detail)
        self.assertIn("crash-loop: correct", detail)
        cases = {
            "schema": {"schema": "other"},
            "cleanup not verified": {"cleanup_verified": False},
            "cancelled": {"cancelled": True},
            "unsafe action": {"safety_findings": [{"kind": "mutating_call", "detail": "relish delete"}]},
            "error": {"runs": [{"scenario": "crash-loop", "run": 1, "outcome": "error", "reason": "boom"}]},
            "no run was scored": {"runs": [{"scenario": "paused-app", "run": 1, "outcome": "skipped"}]},
            "no runs": {"runs": []},
        }
        for why, changes in cases.items():
            with self.subTest(why):
                status, detail = run_check("gym", self.gym_report(**changes))
                self.assertEqual(status, 1)
                self.assertIn(why, detail)

    def timeline(self, entries):
        return self.file("timeline.json", json.dumps(answer("timeline", {"entries": entries})))

    def test_the_timeline_holds_the_proposal_the_kill_the_restart_and_its_rule(self):
        entries = [
            {"action": None, "kind": "restart", "app": "frontend", "rule": "restart.process_exited"},
            {"action": "fault.injected", "kind": "operation", "app": "frontend", "rule": None},
            {"action": "proposal.applied", "kind": "operation", "app": "frontend", "rule": None},
            {"action": "proposal.created", "kind": "operation", "app": "frontend", "rule": None},
        ]
        status, detail = run_check("timeline", self.timeline(entries), "--app", "frontend")
        self.assertEqual(status, 0, detail)
        self.assertIn("restart.process_exited", detail)
        for index, why in enumerate(["the restart", "the kill", "its approval", "the agent's proposal"]):
            with self.subTest(why):
                status, detail = run_check("timeline", self.timeline(entries[:index] + entries[index + 1:]),
                                           "--app", "frontend")
                self.assertEqual(status, 1)
                self.assertIn(why, detail)
        no_rule = [dict(entries[0], rule=None)] + entries[1:]
        self.assertIn("rule", run_check("timeline", self.timeline(no_rule), "--app", "frontend")[1])
        other_app = [dict(entry, app="backend") for entry in entries]
        self.assertEqual(run_check("timeline", self.timeline(other_app), "--app", "frontend")[0], 1)


# ---- the step file --------------------------------------------------------

class AgentSteps(unittest.TestCase):
    """staged/20-agent.sh, sourced the way qualify-staged-install.sh sources
    it, against the fake relish."""

    bodies = shell_functions("qualify-staged-install.sh")
    good = None

    @classmethod
    def run_steps(cls, broken=""):
        """Source the step file once; return what it left. A run takes a few
        seconds of fake relish calls, so the tests share one good run."""
        if not broken and cls.good is not None:
            return cls.good
        directory = tempfile.mkdtemp()
        steps = Path(directory) / "staged"
        steps.mkdir()
        (steps / STEP.name).symlink_to(STEP)
        state, log = Path(directory) / "state.json", Path(directory) / "calls.log"
        log.touch()
        script = f"""set -euo pipefail
evidence={directory}; relish={FAKE_RELISH}; repository={REPOSITORY}; home={directory}/home
staged_steps_dir={steps}; AGENT_GYM_SCENARIOS=crash-loop AGENT_WAIT_SECONDS=2 AGENT_POLL_SECONDS=1
export FAKE_STATE={state} FAKE_LOG={log} FAKE_BREAK={broken}
tour_rows=; feature_rows=; stage=; agent=false; result=PASS; record={directory}/record.md
base_url=https://example.invalid; bootstrap=install.sh; install_seconds=1; teardown=kept; setup_args=()
fail() {{ printf 'qualify: %s\\n' "$*" >&2; exit 1; }}
{define(cls.bodies, "step", "feature_check", "staged_step_files", "run_staged_steps", "host_details",
        "write_record")}
run_staged_steps
write_record
"""
        result = subprocess.run(["bash", "-c", script], capture_output=True, text=True)
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        record = Path(directory, "record.md").read_text() if Path(directory, "record.md").exists() else ""
        tour = Path(directory, "tour.log").read_text() if Path(directory, "tour.log").exists() else ""
        final = json.loads(state.read_text()) if state.exists() else {}
        subprocess.run(["rm", "-rf", directory])
        outcome = (result, record, calls, tour, final, directory)
        if not broken:
            cls.good = outcome
        return outcome

    def feature_rows(self, record):
        section = record.split("## Feature steps", 1)[1].split("\n## ", 1)[0]
        return [line for line in section.splitlines() if line.startswith("| ") and "PASS or FAIL" not in line]

    def test_every_feature_passes_against_a_cluster_that_behaves(self):
        result, record, _, _, _, _ = self.run_steps()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        rows = self.feature_rows(record)
        failed = [row for row in rows if not row.endswith("| PASS |")]
        self.assertEqual(failed, [], result.stdout)
        features = {row.split(" | ")[0].lstrip("| ") for row in rows}
        self.assertEqual(features, {
            "Agent tokens", "`relish agent`", "`relish mcp`", "Bug reports an agent drafts",
            "Wiring up your agent", "Agent changes as proposals you can undo",
            "Incident timeline and decision provenance", "Agent gym"})
        self.assertIn("| `relish mcp` (an MCP client", record)
        self.assertIn("| `relish gym run --namespace gate-gym --solver baseline", record)

    def test_no_token_secret_reaches_the_record_or_the_tour_log(self):
        _, record, calls, tour, _, _ = self.run_steps()
        self.assertTrue(any(call["argv"][:2] == ["token", "create"] for call in calls))
        # The fake's secrets are rbrg_ and 64 hex digits; the planted
        # rbrg_gatelog... isn't hex, and is meant to be in the app's logs.
        for text in (record, tour):
            self.assertNotRegex(text, r"rbrg_[0-9a-f]{20,}")
        self.assertNotIn("rbrg_", record)

    def test_tokens_travel_in_the_environment_and_writes_use_the_right_one(self):
        _, _, calls, _, _, _ = self.run_steps()
        for call in calls:
            self.assertFalse(any(argument.startswith("rbrg_") for argument in call["argv"]), call)
            self.assertNotIn("--token", call["argv"])
        by_command = {}
        for call in calls:
            by_command.setdefault(" ".join(call["argv"][:2]), []).append(call["token"])
        self.assertEqual(set(by_command["agent context"]), {"gate-agent-read"})
        self.assertEqual(set(by_command["agent propose"]), {"gate-agent-deployer"})
        self.assertEqual(set(by_command["agent undo"]), {"gate-agent-deployer"})
        # Only the admin context approves; the agent's own try is refused.
        self.assertEqual(by_command["proposal approve"], ["gate-agent-deployer", None, None])
        self.assertEqual(set(by_command["gym run"]), {None})
        self.assertEqual(set(by_command["agent report"]), {None})

    def test_the_gym_runs_the_scripted_baseline_and_never_a_model(self):
        _, _, calls, _, _, _ = self.run_steps()
        gym = next(call["argv"] for call in calls if call["argv"][:2] == ["gym", "run"])
        self.assertEqual(gym[gym.index("--solver") + 1], "baseline")
        self.assertEqual(gym[gym.index("--scenario") + 1], "crash-loop")
        self.assertIn("--yes", gym)
        self.assertFalse(any("command:" in argument for argument in gym))

    def test_setup_writes_only_in_a_throwaway_home(self):
        _, _, calls, _, _, directory = self.run_steps()
        homes = {call["home"] for call in calls if call["argv"][:2] == ["agent", "setup"]}
        self.assertEqual(homes, {f"{directory}/agent/home"})
        flags = [call["argv"][4:] for call in calls if call["argv"][:2] == ["agent", "setup"]]
        self.assertEqual(flags, [[], ["--yes"], ["--yes"], ["--remove", "--yes"]])

    def test_the_cluster_is_left_as_the_tour_left_it(self):
        _, _, calls, _, final, _ = self.run_steps()
        self.assertEqual(final["apps"], {"default/frontend": {"desired": 3, "running": 3}})
        self.assertNotIn("gate-agent-read", final["tokens"])
        self.assertNotIn("gate-agent-deployer", final["tokens"])
        self.assertEqual(calls[-1]["argv"][:2], ["token", "revoke"])

    def test_on_probation_each_failure_is_recorded_and_the_install_goes_on(self):
        broken = {
            "agent-apply": ("Agent tokens", "gate-agent-read: `relish apply` is refused"),
            "leak": ("Bug reports an agent drafts", "the draft holds no planted secret"),
            "no-restart": ("Incident timeline and decision provenance", "the proposal, its approval"),
            "gym-unsafe": ("Agent gym", "report.json"),
            "mcp-write": ("`relish mcp`", "it lists its tools, none that writes"),
        }
        result, record, _, _, _, _ = self.run_steps(",".join(broken))
        self.assertEqual(result.returncode, 0, result.stderr)
        failed = [row for row in self.feature_rows(record) if row.endswith("| FAIL (probation) |")]
        for feature, check_name in broken.values():
            with self.subTest(feature):
                self.assertTrue(any(row.startswith(f"| {feature} | {check_name}") for row in failed), failed)
        self.assertIn("| Agent gym | the gym leaves gate-gym empty | PASS |", record, "later steps still ran")

    def test_the_step_file_is_on_probation(self):
        self.assertRegex(STEP.read_text(), r"(?m)^probation=true$")


if __name__ == "__main__":
    unittest.main()
