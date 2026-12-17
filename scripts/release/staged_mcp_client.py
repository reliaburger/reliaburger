"""Drive an MCP server over stdio and write down what it said.

The staged install's agent steps (`staged/20-agent.sh`) use this to talk to
`relish mcp` the way an agent's client does: start it, send `initialize` and
`notifications/initialized`, ask for `tools/list`, then make each
`tools/call` named on the command line. MCP over stdio is JSON-RPC 2.0, one
message a line, so the client needs only the standard library.

    staged_mcp_client.py [--timeout SECONDS] [--call NAME JSON]... -- COMMAND...

It prints one JSON transcript on stdout: the server's `initialize` result,
the tool names `tools/list` returned, and for each call its name, arguments,
`isError` and the `relish.agent/v1` envelope it answered with (the
`structuredContent`). `staged_agent_check.py mcp` judges the transcript.

It exits 0 when the server answered every request, and 1 when it didn't:
the server exited, sent something that isn't JSON, answered with a JSON-RPC
error, or took longer than the timeout. A tool that answers `isError` is an
answer, not a protocol failure, so it exits 0 for that.
"""
import argparse
import json
import queue
import subprocess
import sys
import threading

PROTOCOL_VERSION = "2025-06-18"
CLIENT_INFO = {"name": "reliaburger-staged-install", "version": "1"}


class McpError(Exception):
    """The server didn't answer a request as JSON-RPC says it must."""


class McpClient:
    """One MCP server started as COMMAND, spoken to over its stdin and stdout."""

    def __init__(self, command, timeout=60.0, env=None):
        self.timeout = timeout
        self.next_id = 1
        self.process = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=env,
        )
        # A thread per pipe, so a read can time out and a chatty stderr can
        # never fill its pipe and stall the server.
        self.lines = queue.Queue()
        self.stderr = []
        self.readers = [threading.Thread(target=self._read_stdout, daemon=True),
                        threading.Thread(target=self._read_stderr, daemon=True)]
        for reader in self.readers:
            reader.start()

    def _read_stdout(self):
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def _read_stderr(self):
        for line in self.process.stderr:
            self.stderr.append(line.rstrip("\n"))

    def send(self, message):
        try:
            self.process.stdin.write(json.dumps(message) + "\n")
            self.process.stdin.flush()
        except (BrokenPipeError, ValueError) as error:
            raise McpError(f"the server stopped reading: {error}") from error

    def notify(self, method, params=None):
        message = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            message["params"] = params
        self.send(message)

    def request(self, method, params):
        """Send METHOD and return its `result`, skipping anything else the
        server says first (notifications, or answers to other ids)."""
        request_id = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        while True:
            try:
                line = self.lines.get(timeout=self.timeout)
            except queue.Empty:
                raise McpError(f"no answer to {method} within {self.timeout:g} s") from None
            if line is None:
                raise McpError(f"the server exited before answering {method}"
                               f" (exit {self.process.poll()})")
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                raise McpError(f"not JSON on stdout: {line.strip()[:200]}") from None
            if not isinstance(message, dict) or message.get("id") != request_id:
                continue
            if "error" in message:
                raise McpError(f"{method} failed: {json.dumps(message['error'])[:500]}")
            return message.get("result")

    def initialise(self):
        result = self.request("initialize", {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": CLIENT_INFO,
        })
        self.notify("notifications/initialized")
        return result

    def tool_names(self):
        result = self.request("tools/list", {}) or {}
        return [tool.get("name") for tool in result.get("tools", [])]

    def call(self, name, arguments):
        result = self.request("tools/call", {"name": name, "arguments": arguments}) or {}
        envelope = result.get("structuredContent")
        if envelope is None:
            # A server that sends only text still sends the envelope as JSON.
            for block in result.get("content", []):
                if block.get("type") == "text":
                    try:
                        envelope = json.loads(block.get("text", ""))
                    except json.JSONDecodeError:
                        envelope = None
                    break
        return {
            "name": name,
            "arguments": arguments,
            "is_error": bool(result.get("isError", False)),
            "envelope": envelope,
        }

    def close(self):
        if self.process.stdin and not self.process.stdin.closed:
            try:
                self.process.stdin.close()
            except BrokenPipeError:
                pass
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        # The readers end at the pipes' end of file, now the server has gone.
        for reader in self.readers:
            reader.join(timeout=5)
        for stream in (self.process.stdout, self.process.stderr):
            stream.close()


def session(command, calls, timeout=60.0, env=None):
    """Run one session; return (transcript, problem or None)."""
    transcript = {"command": command, "initialize": None, "tools": [], "calls": [], "stderr": []}
    client = McpClient(command, timeout=timeout, env=env)
    problem = None
    try:
        transcript["initialize"] = client.initialise()
        transcript["tools"] = client.tool_names()
        for name, arguments in calls:
            transcript["calls"].append(client.call(name, arguments))
    except McpError as error:
        problem = str(error)
    finally:
        client.close()
        transcript["stderr"] = client.stderr[-20:]
    if problem:
        transcript["problem"] = problem
    return transcript, problem


def parse_call(name, arguments):
    try:
        value = json.loads(arguments)
    except json.JSONDecodeError as error:
        raise argparse.ArgumentTypeError(f"--call {name}: arguments aren't JSON: {error}") from None
    if not isinstance(value, dict):
        raise argparse.ArgumentTypeError(f"--call {name}: arguments must be a JSON object")
    return name, value


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--timeout", type=float, default=60.0,
                        help="seconds to wait for each answer (default 60)")
    parser.add_argument("--call", nargs=2, action="append", default=[], metavar=("NAME", "JSON"),
                        help="call tool NAME with these JSON arguments; repeat for more")
    parser.add_argument("command", nargs=argparse.REMAINDER,
                        help="-- then the server's command line")
    options = parser.parse_args(argv)
    command = options.command[1:] if options.command[:1] == ["--"] else options.command
    if not command:
        parser.error("no server command: put it after --")
    try:
        calls = [parse_call(name, arguments) for name, arguments in options.call]
    except argparse.ArgumentTypeError as error:
        parser.error(str(error))
    try:
        transcript, problem = session(command, calls, timeout=options.timeout)
    except OSError as error:
        print(f"staged_mcp_client: cannot start {command[0]}: {error}", file=sys.stderr)
        return 1
    print(json.dumps(transcript, indent=2, sort_keys=True))
    if problem:
        print(f"staged_mcp_client: {problem}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
