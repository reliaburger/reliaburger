"""A stand-in `kubernetes-mcp-server` with two read-only tools (stdlib only).

For the local-model solver's portable tests on Kubernetes: it speaks
newline-delimited JSON-RPC, offers `pods_list` and `pods_log`, and answers
`pods_log` with the crash-looping pod's last lines. It writes the arguments
it started with, and the config file they name, to the file `FAKE_MCP_ARGV`
names, when that's set.
"""
import json
import os
from pathlib import Path
import sys

TOOLS = [
    {"name": "pods_list", "description": "List the pods in every namespace",
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "pods_log", "description": "Read a pod's log",
     "inputSchema": {"type": "object", "properties": {
         "name": {"type": "string"}, "namespace": {"type": "string"}}, "required": ["name"]}},
]
LOG = "starting web v2\nfatal: DATABASE_URL is not set\n"


def config_text(argv):
    if "--config" not in argv:
        return None
    return Path(argv[argv.index("--config") + 1]).read_text()


def main(argv):
    if os.environ.get("FAKE_MCP_ARGV"):
        Path(os.environ["FAKE_MCP_ARGV"]).write_text(
            json.dumps({"argv": argv, "config": config_text(argv)}))
    for line in sys.stdin:
        message = json.loads(line)
        if "id" not in message:
            continue
        method = message.get("method")
        if method == "initialize":
            result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                      "serverInfo": {"name": "kubernetes-mcp-server", "version": "0.0.0"}}
        elif method == "tools/list":
            result = {"tools": TOOLS}
        elif method == "tools/call":
            result = {"content": [{"type": "text", "text": LOG}], "isError": False}
        else:
            result = {}
        print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)


if __name__ == "__main__":
    main(sys.argv[1:])
