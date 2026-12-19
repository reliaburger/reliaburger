#!/usr/bin/env python3
"""The agent setup playbook's pieces, as the gate runs them (#2557).

The manual's "Setting up a cluster for your human" playbook gives an agent a
cloud-init file for new machines, tells it which fields of
`relish setup -o json` to quote (over SSH, from the `relish.agent`
envelope's `data`, `next` and `warnings`), and has it quote the report's
`teardown` command to remove the cluster. qualify-ssh-setup.sh --agent-cloud-init and
qualify-staged-install.sh --agent use them as the manual has them:

  agent_setup.py cloud-init MANUAL KEY_FILE   the agent-cloud-init block's
                                              YAML, with KEY_FILE's public key
  agent_setup.py check REPORT --kind KIND     REPORT is setup's stdout: the
                                              report for a laptop, the
                                              `relish.agent` envelope over SSH;
                                              exits 1 with each problem on
                                              stderr
  agent_setup.py next REPORT                  each `next` command, one a line
  agent_setup.py get REPORT FIELD[.FIELD]     one field, such as app or
                                              teardown.run, from the report or
                                              the envelope's data
  agent_setup.py not-found ENVELOPE           exits 0 only when ENVELOPE, a
                                              `relish local ... -o json`
                                              stdout, is a `not_found` failure
  agent_setup.py removed ENVELOPE --machines N --expect RESULT
                                              exits 0 only when ENVELOPE, a
                                              `setup --ssh ... --remove -o json`
                                              stdout, removed the cluster: all
                                              N machines RESULT (removed or
                                              clean), and the state here gone
"""
import argparse
import json
import sys
from pathlib import Path

START = "<!-- agent-cloud-init:start -->"
END = "<!-- agent-cloud-init:end -->"
PLACEHOLDER_KEY = "ssh-ed25519 AAAA...replace-with-your-public-key"
# The fields the playbook's step 4 tells an agent to quote.
REQUIRED_FIELDS = (
    "nodes",
    "api",
    "app",
    "context",
    "back_up",
    "root_backup",
    "next",
    "teardown",
    "warnings",
)


class PlaybookError(Exception):
    """The manual no longer has the piece the gate runs."""


def fenced_block(text, after, what):
    """The body of the first fenced code block after `after` in `text`."""
    _, found, rest = text.partition(after) if after else ("", "", text)
    if after and not found:
        raise PlaybookError(f"no {what}: {after!r} isn't in the manual")
    opening = rest.find("```")
    if opening < 0:
        raise PlaybookError(f"no code block for the {what} after {after!r}")
    body_start = rest.index("\n", opening) + 1
    closing = rest.find("\n```", body_start - 1)
    if closing < 0:
        raise PlaybookError(f"the {what}'s code block is never closed")
    return rest[body_start : closing + 1]


def cloud_init(manual, key):
    """The agent-cloud-init block's YAML, verbatim but for the public key."""
    if "\n" in key.strip() or not key.strip():
        raise PlaybookError("the key must be one line: a single public key")
    if START not in manual or END not in manual:
        raise PlaybookError(f"the manual has no {START} ... {END} block")
    between = manual.split(START, 1)[1].split(END, 1)[0]
    yaml = fenced_block(between, "", "agent-cloud-init block")
    if yaml.count(PLACEHOLDER_KEY) != 1:
        raise PlaybookError(f"the block doesn't hold the placeholder key {PLACEHOLDER_KEY!r} once")
    return yaml.replace(PLACEHOLDER_KEY, key.strip())


ENVELOPE_SCHEMA = "relish.agent/v2"


def is_envelope(document):
    """Whether `document` is a `relish.agent` envelope."""
    return isinstance(document, dict) and "schema" in document and "ok" in document


def report_view(document):
    """The report's fields: the document itself, or for an envelope its
    `data` with the envelope's `next` and `warnings`, where setup over SSH
    puts them (#2557)."""
    if not is_envelope(document):
        return document
    view = dict(document.get("data") or {})
    for field in ("next", "warnings"):
        if field in document:
            view[field] = document[field]
    return view


def envelope_problems(envelope):
    """Why `envelope` isn't the answer `setup --ssh -o json` prints."""
    if not is_envelope(envelope):
        return ["over SSH, stdout is not the relish.agent envelope"]
    problems = []
    if envelope.get("schema") != ENVELOPE_SCHEMA:
        problems.append(f"schema is {envelope.get('schema')!r}, not {ENVELOPE_SCHEMA!r}")
    if envelope.get("command") != "setup ssh":
        problems.append(f"command is {envelope.get('command')!r}, not 'setup ssh'")
    if envelope.get("ok") is not True:
        error = envelope.get("error") or {}
        problems.append(f"not an answer: {error.get('code')!r}: {error.get('message')}")
    problems += [
        f"next step {number} doesn't say whether it's read_only"
        for number, step in enumerate(envelope.get("next") or [], start=1)
        if not isinstance(step, dict) or not isinstance(step.get("read_only"), bool)
    ]
    return problems


def report_problems(text, kind):
    """What's wrong with setup's stdout for a `kind` cluster: [] when nothing.

    A laptop setup prints its report; a setup over SSH prints the
    `relish.agent` envelope with the report's facts as `data`."""
    decoder = json.JSONDecoder()
    stripped = text.strip()
    try:
        document, end = decoder.raw_decode(stripped)
    except json.JSONDecodeError as error:
        return [f"stdout is not one JSON document: {error}"]
    if stripped[end:].strip():
        return ["stdout holds more than one JSON document"]
    if not isinstance(document, dict):
        return ["the report is not a JSON object"]
    problems = []
    if kind == "servers":
        problems += envelope_problems(document)
        if problems:
            return problems
    elif is_envelope(document):
        return ["a laptop setup prints its report, not an envelope"]
    report = report_view(document)
    problems += [f"missing field {field}" for field in REQUIRED_FIELDS if field not in report]
    problems += node_problems(report.get("nodes"), kind)
    problems += next_problems(report.get("next"))
    if "warnings" in report and not isinstance(report["warnings"], list):
        problems.append("warnings is not a list")
    if "teardown" in report:
        problems += teardown_problems(report["teardown"], kind, report.get("cluster"))
    return problems


def node_problems(nodes, kind):
    if nodes is None:
        return []
    if not isinstance(nodes, list) or not nodes:
        return ["nodes lists no nodes"]
    problems = []
    for number, node in enumerate(nodes, start=1):
        if not isinstance(node, dict) or "ssh" not in node:
            problems.append(f"node {number} has no ssh field")
        elif kind == "servers" and not node["ssh"]:
            problems.append(f"node {number} has no ssh destination")
    return problems


def next_problems(steps):
    if steps is None:
        return []
    if not isinstance(steps, list) or not steps:
        return ["next lists no commands"]
    return [
        f"next step {number} has no command"
        for number, step in enumerate(steps, start=1)
        if not isinstance(step, dict) or not step.get("run")
    ]


def teardown_problems(teardown, kind, cluster):
    if not isinstance(teardown, dict) or teardown.get("kind") != "command":
        return [f"teardown is {teardown!r}, not kind command"]
    run = str(teardown.get("run", ""))
    if kind == "servers":
        expected = f"--name {cluster} --remove --yes"
        if " setup --ssh " not in f" {run}" or not run.endswith(expected):
            return [f"teardown runs {run!r}, not relish setup --ssh MACHINES {expected}"]
        return []
    expected = f"local destroy --name {cluster} --yes"
    if not run.endswith(expected):
        return [f"teardown runs {run!r}, not relish {expected}"]
    return []


def not_found_problems(text):
    """Why `text` isn't the envelope a missing cluster answers with."""
    try:
        envelope = json.loads(text)
    except json.JSONDecodeError:
        return ["stdout is not one JSON document"]
    if not isinstance(envelope, dict) or envelope.get("ok") is not False:
        return [f"not a failure envelope: {text.strip()[:200]}"]
    code = (envelope.get("error") or {}).get("code")
    return [] if code == "not_found" else [f"error.code is {code!r}, not 'not_found'"]


def removed_problems(text, machines, expect):
    """Why `text` isn't a `setup remove` envelope that took the cluster off
    all `machines` machines, each one `expect` (removed or clean), and
    deleted (or found no) state for it here."""
    try:
        envelope = json.loads(text)
    except json.JSONDecodeError:
        return ["stdout is not one JSON document"]
    if not isinstance(envelope, dict) or envelope.get("ok") is not True:
        return [f"not an answer: {text.strip()[:300]}"]
    if envelope.get("command") != "setup remove":
        return [f"command is {envelope.get('command')!r}, not 'setup remove'"]
    data = envelope.get("data") or {}
    problems = [] if data.get("confirmed") is True else ["confirmed is not true"]
    results = [machine.get("result") for machine in data.get("machines") or []]
    if len(results) != machines:
        problems.append(f"{len(results)} machines answered, not {machines}")
    problems += [
        f"machine {number} is {result!r}, not {expect!r}"
        for number, result in enumerate(results, start=1)
        if result != expect
    ]
    local = (data.get("local") or {}).get("result")
    wanted = "deleted" if expect == "removed" else "none"
    if local != wanted:
        problems.append(f"the state here is {local!r}, not {wanted!r}")
    return problems


def field(report, path):
    value = report
    for name in path.split("."):
        value = value[name]
    return value


def main(arguments=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("cloud-init")
    command.add_argument("manual", type=Path)
    command.add_argument("key", type=Path)
    command = commands.add_parser("check")
    command.add_argument("report", type=Path)
    command.add_argument("--kind", choices=("laptop", "servers"), required=True)
    command = commands.add_parser("next")
    command.add_argument("report", type=Path)
    command = commands.add_parser("not-found")
    command.add_argument("envelope", type=Path)
    command = commands.add_parser("removed")
    command.add_argument("envelope", type=Path)
    command.add_argument("--machines", type=int, required=True)
    command.add_argument("--expect", choices=("removed", "clean"), required=True)
    command = commands.add_parser("get")
    command.add_argument("report", type=Path)
    command.add_argument("field")
    options = parser.parse_args(arguments)

    try:
        if options.command == "cloud-init":
            print(cloud_init(options.manual.read_text(), options.key.read_text()), end="")
        elif options.command == "check":
            problems = report_problems(options.report.read_text(), options.kind)
            for problem in problems:
                print(problem, file=sys.stderr)
            return 1 if problems else 0
        elif options.command == "not-found":
            problems = not_found_problems(options.envelope.read_text())
            for problem in problems:
                print(problem, file=sys.stderr)
            return 1 if problems else 0
        elif options.command == "removed":
            text = options.envelope.read_text()
            problems = removed_problems(text, options.machines, options.expect)
            for problem in problems:
                print(problem, file=sys.stderr)
            return 1 if problems else 0
        elif options.command == "next":
            for step in report_view(json.loads(options.report.read_text()))["next"]:
                print(step["run"])
        else:
            print(field(report_view(json.loads(options.report.read_text())), options.field))
    except PlaybookError as error:
        print(f"agent_setup: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
