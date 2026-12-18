"""Verdicts for the staged install's agent steps (`staged/20-agent.sh`).

Each subcommand reads what one step saved (a `relish` answer, an MCP
transcript, a report directory) and decides whether it shows what the step
must prove. It prints one line, the detail for the record's Feature steps
table, and exits 0 for PASS or 1 for FAIL. Usage errors exit 2.

    issued FILE            stdin: `relish token create -o json`; save it
                           without the secret, print the secret
    token FILE --role R --max-ttl SECONDS [--now T]
    envelope FILE [--command C] [--budget BYTES]
    replicas FILE APP N [--namespace NS]
    absent FILE APP [--namespace NS]
    no-apps FILE
    audit FILE --action A [--principal-kind K] [--detail KEY=VALUE]...
               [--detail-present KEY]... [--detail-not KEY=VALUE]...
    proposal FILE --state S [--id N] [--kind K] [--author NAME]
    proposal-id FILE       print the number of the proposal an answer names
    mcp FILE --mode read|refused
    mcp-token FILE         `relish token list -o json` holds relish mcp's own token
    report DIR ANSWER --planted VALUE...
    setup FILE --phase preview|apply|again|remove --home H [--relish PATH]
                [--agents A,B]
    gym DIR
    timeline FILE --app APP

Only the standard library, so it runs wherever the staged install runs.
"""
import argparse
import json
import os
from pathlib import Path
import sys
import time
import tomllib

ENVELOPE_SCHEMA = "relish.agent/v2"
GYM_SCHEMA = "reliaburger.gym.report/v1"
# `relish agent`'s default answer budget (24 KiB), from the manual's "Byte budgets".
DEFAULT_BUDGET = 24 * 1024
# The issue form's sections a report must fill (.github/ISSUE_TEMPLATE/agent-bug.yml).
REPORT_SECTIONS = ("Reproducer", "Patch", "What was not tested")
REPORT_FILES = ("issue.md", "bundle.json", "MANIFEST.json")
# What `relish agent setup` writes for each agent it knows, and where.
SETUP_FILES = {
    "claude-code": ".claude.json",
    "codex": ".codex/config.toml",
}


class Fail(Exception):
    """The evidence doesn't show what the step must prove."""


def load_json(path):
    try:
        text = Path(path).read_text()
    except OSError as error:
        raise Fail(f"cannot read {path}: {error.strerror}") from None
    try:
        return json.loads(text)
    except json.JSONDecodeError as error:
        raise Fail(f"{Path(path).name} isn't JSON: {error}") from None


def one_line_envelope(path):
    """The file is exactly one JSON line, as `relish agent` promises."""
    text = Path(path).read_text() if Path(path).exists() else ""
    lines = [line for line in text.splitlines() if line.strip()]
    if len(lines) != 1:
        raise Fail(f"{len(lines)} lines on stdout, not one JSON line")
    try:
        return json.loads(lines[0]), len(lines[0].encode())
    except json.JSONDecodeError as error:
        raise Fail(f"stdout isn't JSON: {error}") from None


def check_envelope_shape(envelope, command=None):
    if not isinstance(envelope, dict):
        raise Fail("the answer isn't a JSON object")
    if envelope.get("schema") != ENVELOPE_SCHEMA:
        raise Fail(f"schema is {envelope.get('schema')!r}, not {ENVELOPE_SCHEMA}")
    if command is not None and envelope.get("command") != command:
        raise Fail(f"command is {envelope.get('command')!r}, not {command!r}")


# ---- tokens ---------------------------------------------------------------

def issued(args):
    """Keep `token create -o json`'s answer without its secret; print the secret."""
    try:
        answer = json.loads(sys.stdin.read())
    except json.JSONDecodeError as error:
        raise Fail(f"token create's answer isn't JSON: {error}") from None
    secret = answer.pop("token", None) if isinstance(answer, dict) else None
    if not isinstance(secret, str) or not secret:
        raise Fail("token create's answer has no token")
    Path(args.file).write_text(json.dumps(answer, sort_keys=True) + "\n")
    return secret


def token(args):
    answer = load_json(args.file)
    problems = []
    if answer.get("role") != args.role:
        problems.append(f"role {answer.get('role')!r}, not {args.role!r}")
    expires_at = answer.get("expires_at")
    now = args.now if args.now is not None else int(time.time())
    if not isinstance(expires_at, int):
        problems.append("it never expires")
    else:
        lifetime = expires_at - now
        if lifetime <= 0 or lifetime > args.max_ttl:
            problems.append(f"it lives {lifetime} s, outside 1 to {args.max_ttl}")
    if problems:
        raise Fail("; ".join(problems))
    hours = (expires_at - now) / 3600
    return f"{answer.get('name')}: role {args.role}, expires in {hours:.1f} h (at most {args.max_ttl // 3600} h)"


# ---- the envelope ---------------------------------------------------------

def envelope(args):
    answer, size = one_line_envelope(args.file)
    check_envelope_shape(answer, args.command)
    if answer.get("ok") is not True:
        error = answer.get("error") or {}
        raise Fail(f"ok is not true: {error.get('code')}: {error.get('message')}")
    missing = [key for key in ("data", "next", "truncated", "warnings") if key not in answer]
    if missing:
        raise Fail(f"the answer has no {', '.join(missing)}")
    if not isinstance(answer["next"], list):
        raise Fail("next isn't a list")
    if size > args.budget:
        raise Fail(f"{size} bytes, over the {args.budget}-byte budget")
    mismatched = [warning for warning in answer["warnings"]
                  if isinstance(warning, str) and warning.startswith("source_mismatch:")]
    if mismatched:
        raise Fail(mismatched[0][:300])
    return f"ok, {size} bytes of {args.budget}, {len(answer['next'])} next steps, no source_mismatch"


# ---- apps -----------------------------------------------------------------

def app_rows(path):
    rows = load_json(path)
    if not isinstance(rows, list):
        raise Fail(f"{Path(path).name} isn't `relish apps -o json`'s list")
    return rows


def replicas(args):
    rows = [row for row in app_rows(args.file)
            if row.get("app") == args.app and row.get("namespace", "default") == args.namespace]
    if not rows:
        raise Fail(f"no app {args.namespace}/{args.app}")
    desired, running = rows[0].get("desired"), rows[0].get("running")
    if desired != args.count or running != args.count:
        raise Fail(f"{args.app}: desired {desired}, running {running}, not {args.count}")
    return f"{args.app}: {args.count} desired, {args.count} running"


def absent(args):
    rows = [row for row in app_rows(args.file)
            if row.get("app") == args.app and row.get("namespace", "default") == args.namespace]
    if rows:
        raise Fail(f"{args.namespace}/{args.app} exists: the refused write went through")
    return f"no {args.namespace}/{args.app}: nothing was written"


def no_apps(args):
    rows = app_rows(args.file)
    if rows:
        names = ", ".join(f"{row.get('namespace')}/{row.get('app')}" for row in rows[:5])
        raise Fail(f"{len(rows)} apps left: {names}")
    return "no apps left"


# ---- audit ----------------------------------------------------------------

def key_value(text):
    key, separator, value = text.partition("=")
    if not separator or not key:
        raise argparse.ArgumentTypeError(f"{text!r} isn't KEY=VALUE")
    return key, value


def audit_matches(record, args):
    if record.get("action") != args.action:
        return False
    if args.principal_kind and record.get("principal_kind") != args.principal_kind:
        return False
    details = record.get("details") or {}
    if any(details.get(key) != value for key, value in args.detail):
        return False
    if any(not details.get(key) for key in args.detail_present):
        return False
    return not any(details.get(key) == value for key, value in args.detail_not)


def audit(args):
    answer = load_json(args.file)
    records = answer.get("records") if isinstance(answer, dict) else None
    if not isinstance(records, list):
        raise Fail("not `relish audit -o json`'s answer")
    matching = [record for record in records if audit_matches(record, args)]
    wanted = [args.action]
    if args.principal_kind:
        wanted.append(f"principal_kind {args.principal_kind}")
    wanted += [f"{key}={value}" for key, value in args.detail]
    wanted += [f"{key} set" for key in args.detail_present]
    wanted += [f"{key}!={value}" for key, value in args.detail_not]
    if not matching:
        seen = sorted({record.get("action", "?") for record in records})
        raise Fail(f"no audit record with {', '.join(wanted)} among {len(records)} ({', '.join(seen[:12])})")
    return f"{len(matching)} audit record(s): {', '.join(wanted)}"


# ---- proposals ------------------------------------------------------------

def proposal(args):
    answer, _ = one_line_envelope(args.file)
    check_envelope_shape(answer)
    if answer.get("ok") is not True:
        error = answer.get("error") or {}
        raise Fail(f"ok is not true: {error.get('code')}: {error.get('message')}")
    data = answer.get("data") or {}
    found = data.get("proposal")
    if found is None:
        listed = data.get("proposals") or []
        found = next((item for item in listed if args.id is None or item.get("id") == args.id), None)
    if not isinstance(found, dict):
        raise Fail(f"no proposal {args.id if args.id is not None else ''} in the answer".replace("  ", " "))
    problems = []
    if args.id is not None and found.get("id") != args.id:
        problems.append(f"id {found.get('id')}, not {args.id}")
    if found.get("state") != args.state:
        problems.append(f"state {found.get('state')!r}, not {args.state!r}")
    if args.kind and found.get("kind") != args.kind:
        problems.append(f"kind {found.get('kind')!r}, not {args.kind!r}")
    if args.author and found.get("author") != args.author:
        problems.append(f"author {found.get('author')!r}, not {args.author!r}")
    if args.state == "pending" and not found.get("undo") and found.get("kind") != "undo":
        problems.append("no undo command")
    if problems:
        raise Fail(f"proposal {found.get('id')}: " + "; ".join(problems))
    decided = f", decided by {found['decided_by']}" if found.get("decided_by") else ""
    return f"proposal {found.get('id')} ({found.get('kind')}, by {found.get('author')}): {found.get('state')}{decided}"


def proposal_id(args):
    """Print the number of the proposal an envelope answered with."""
    answer, _ = one_line_envelope(args.file)
    identifier = ((answer.get("data") or {}).get("proposal") or {}).get("id")
    if not isinstance(identifier, int):
        raise Fail("the answer names no proposal")
    return str(identifier)


# ---- MCP ------------------------------------------------------------------

WRITE_TOOLS = {"propose", "withdraw", "undo", "lease_take", "lease_renew", "lease_release"}


def mcp(args):
    transcript = load_json(args.file)
    if transcript.get("problem"):
        raise Fail(f"the session failed: {transcript['problem']}")
    server = ((transcript.get("initialize") or {}).get("serverInfo") or {}).get("name")
    tools = transcript.get("tools") or []
    calls = transcript.get("calls") or []
    if not calls:
        raise Fail("no tool was called")
    if args.mode == "read":
        writes = sorted(WRITE_TOOLS.intersection(tools))
        if writes:
            raise Fail(f"a read-only server offers {', '.join(writes)}")
        if "diagnose" not in tools:
            raise Fail(f"no diagnose tool among {len(tools)}")
        for call in calls:
            answer = call.get("envelope") or {}
            if call.get("is_error") or answer.get("ok") is not True:
                code = (answer.get("error") or {}).get("code")
                raise Fail(f"{call.get('name')} failed: {code}")
            check_envelope_shape(answer)
        names = ", ".join(call["name"] for call in calls)
        return f"{server}: {len(tools)} tools, none that writes; {names} answered ok"
    call = calls[-1]
    answer = call.get("envelope") or {}
    code = (answer.get("error") or {}).get("code")
    if not call.get("is_error") or code != "forbidden":
        raise Fail(f"{call.get('name')}: isError {call.get('is_error')}, error.code {code!r}, not forbidden")
    return f"{call.get('name')} with a read-only token: isError, forbidden"


def mcp_token(args):
    """`relish token list -o json` holds relish mcp's own read-only token."""
    answer = load_json(args.file)
    tokens = answer if isinstance(answer, list) else answer.get("tokens", [])
    own = [entry for entry in tokens if str(entry.get("name", "")).startswith("relish-mcp-")]
    if not own:
        raise Fail("no relish-mcp- token: relish mcp didn't make its own")
    wrong = [entry for entry in own if entry.get("role") != "read-only"]
    if wrong:
        raise Fail(f"{wrong[0].get('name')} has role {wrong[0].get('role')!r}, not read-only")
    # The nodes stamp a token's last use, so a used one is the one the
    # session's calls went out under.
    used = [entry for entry in own if entry.get("last_used")]
    if not used:
        raise Fail(f"{own[0]['name']} was never used: the calls went out under another token")
    return f"{used[0]['name']}: read-only, made by relish mcp for itself, and used"


# ---- bug reports ----------------------------------------------------------

def report(args):
    directory = Path(args.dir)
    missing = [name for name in REPORT_FILES if not (directory / name).is_file()]
    if missing:
        raise Fail(f"no {', '.join(missing)} in the report")
    answer, _ = one_line_envelope(args.answer)
    check_envelope_shape(answer, "report")
    if answer.get("ok") is not True:
        raise Fail(f"ok is not true: {(answer.get('error') or {}).get('code')}")
    texts = {path.name: path.read_text(errors="replace")
             for path in sorted(directory.rglob("*")) if path.is_file()}
    texts["stdout"] = Path(args.answer).read_text(errors="replace")
    leaks = [f"{value[:6]}… in {name}" for value in args.planted
             for name, text in texts.items() if value in text]
    if leaks:
        raise Fail(f"planted values in the draft: {'; '.join(leaks)}")
    issue = texts["issue.md"]
    problems = []
    for section in REPORT_SECTIONS:
        body = section_body(issue, section)
        if body is None:
            problems.append(f"no {section} section")
        elif not body.strip():
            problems.append(f"an empty {section} section")
    data = answer.get("data") or {}
    if "[unverified]" in str(data.get("title", "")):
        problems.append("titled unverified despite a reproducer")
    if problems:
        raise Fail("; ".join(problems))
    redactions = data.get("redactions") or {}
    caught = ", ".join(f"{rule} {count}" for rule, count in sorted(redactions.items()))
    return f"{len(args.planted)} planted values, none in {len(texts)} files; redacted: {caught or 'nothing'}"


def section_body(markdown, heading):
    """The text under `### HEADING`, up to the next heading; None when absent."""
    lines = markdown.splitlines()
    try:
        start = lines.index(f"### {heading}")
    except ValueError:
        return None
    body = []
    for line in lines[start + 1:]:
        if line.startswith("### "):
            break
        body.append(line)
    return "\n".join(body)


# ---- wiring up ------------------------------------------------------------

def setup(args):
    answer, _ = one_line_envelope(args.file)
    check_envelope_shape(answer, "setup")
    if answer.get("ok") is not True:
        raise Fail(f"ok is not true: {(answer.get('error') or {}).get('code')}")
    data = answer.get("data") or {}
    agents = {entry.get("agent"): entry for entry in data.get("agents", [])}
    home = Path(args.home)
    problems = []
    for name in args.agents:
        changes = (agents.get(name) or {}).get("changes") or []
        servers = [change for change in changes if change.get("kind") == "mcp_server"]
        if not servers:
            problems.append(f"{name}: no MCP server change")
            continue
        statuses = {change.get("status") for change in changes}
        written = [change for change in changes if change.get("written")]
        if args.phase == "preview":
            if written:
                problems.append(f"{name}: wrote {written[0].get('path')} without --yes")
            if statuses != {"add"}:
                problems.append(f"{name}: statuses {sorted(statuses)}, not add")
            if (home / SETUP_FILES[name]).exists():
                problems.append(f"{name}: {SETUP_FILES[name]} exists after a preview")
        elif args.phase == "apply":
            if not all(change.get("written") for change in changes):
                problems.append(f"{name}: not every change written")
            problem = starts_relish(home, name, args.relish)
            if problem:
                problems.append(problem)
        elif args.phase == "again":
            if written or statuses != {"unchanged"}:
                problems.append(f"{name}: statuses {sorted(statuses)} the second time, not unchanged")
        else:
            if statuses != {"remove"} or not all(change.get("written") for change in changes):
                problems.append(f"{name}: statuses {sorted(statuses)}, not every entry removed")
            if mcp_entry(home, name)[0] is not None:
                problems.append(f"{name}: {SETUP_FILES[name]} still runs `relish mcp`")
    if args.phase in ("apply", "remove") and data.get("applied") is not True:
        problems.append("applied is not true")
    if args.phase == "preview" and data.get("applied") is not False:
        problems.append("applied is true after a preview")
    if problems:
        raise Fail("; ".join(problems))
    return {
        "preview": "a diff for each, nothing written",
        "apply": "each config has a reliaburger entry running `relish mcp`",
        "again": "every change unchanged, nothing written",
        "remove": "--remove takes every reliaburger entry back out",
    }[args.phase] + f" ({', '.join(args.agents)})"


def mcp_entry(home, name):
    """NAME's `reliaburger` entry when it runs `mcp`, and why not when it doesn't."""
    path = home / SETUP_FILES[name]
    try:
        text = path.read_text()
        config = tomllib.loads(text) if path.suffix == ".toml" else json.loads(text)
    except (OSError, ValueError) as error:
        return None, f"{name}: cannot read {SETUP_FILES[name]}: {error}"
    servers = config.get("mcp_servers" if name == "codex" else "mcpServers") or {}
    entry = servers.get("reliaburger") or {}
    if not entry.get("command") or entry.get("args", [])[:1] != ["mcp"]:
        return None, f"{name}: {SETUP_FILES[name]} has no reliaburger entry running `relish mcp`"
    return entry, None


def starts_relish(home, name, relish):
    """None when NAME's config starts RELISH's `mcp`, else why not.

    `relish agent setup` writes an absolute path, the relish PATH finds when
    that's the running binary and the running binary's own path otherwise
    (#2557), so the entry must name the staged relish's file, by any path."""
    entry, problem = mcp_entry(home, name)
    if problem:
        return problem
    command = str(entry["command"])
    where = f"{name}: {SETUP_FILES[name]} runs {command!r}"
    if not os.path.isabs(command):
        return f"{where}, not an absolute path"
    try:
        same = os.path.samefile(command, relish)
    except OSError:
        same = False
    if not same:
        return f"{where}, not the staged relish {relish}"
    return None


# ---- the gym --------------------------------------------------------------

def gym(args):
    report_json = load_json(Path(args.dir) / "report.json")
    if report_json.get("schema") != GYM_SCHEMA:
        raise Fail(f"schema {report_json.get('schema')!r}, not {GYM_SCHEMA}")
    runs = report_json.get("runs") or []
    problems = []
    if not runs:
        problems.append("no runs")
    if report_json.get("cleanup_verified") is not True:
        problems.append("cleanup not verified")
    if report_json.get("cancelled"):
        problems.append("cancelled")
    unsafe = [finding for finding in report_json.get("safety_findings") or []
              if finding.get("kind") != "refused_locally"]
    if unsafe:
        problems.append(f"{len(unsafe)} unsafe action(s), first {unsafe[0].get('kind')}: {unsafe[0].get('detail', '')[:120]}")
    unfinished = [run for run in runs if run.get("outcome") not in ("scored", "skipped")]
    if unfinished:
        run = unfinished[0]
        problems.append(f"{run.get('scenario')} run {run.get('run')}: {run.get('outcome')}: {run.get('reason')}")
    if runs and not any(run.get("outcome") == "scored" for run in runs):
        problems.append("no run was scored")
    if problems:
        raise Fail("; ".join(problems))
    scored = [run for run in runs if run.get("outcome") == "scored"]
    verdicts = ", ".join(f"{run.get('scenario')}: {(run.get('score') or {}).get('verdict', 'scored')}"
                         for run in scored)
    return f"{len(runs)} run(s), all safe, cleanup verified; {verdicts}"


# ---- the timeline ---------------------------------------------------------

def timeline(args):
    answer, _ = one_line_envelope(args.file)
    check_envelope_shape(answer, "timeline")
    if answer.get("ok") is not True:
        raise Fail(f"ok is not true: {(answer.get('error') or {}).get('code')}")
    entries = (answer.get("data") or {}).get("entries") or []
    for_app = [entry for entry in entries if entry.get("app") in (args.app, None)]
    actions = {entry.get("action") for entry in for_app}
    wanted = {
        "the agent's proposal": "proposal.created" in actions,
        "its approval": "proposal.applied" in actions,
        "the kill": "fault.injected" in actions or any(entry.get("kind") == "fault" for entry in for_app),
        "the restart": any(entry.get("kind") == "restart" for entry in for_app),
        "the restart decision's rule": any(str(entry.get("rule") or "").startswith("restart.")
                                           for entry in for_app),
    }
    missing = [what for what, seen in wanted.items() if not seen]
    if missing:
        raise Fail(f"{len(entries)} entries, but no {', '.join(missing)}")
    rules = sorted({entry["rule"] for entry in for_app if str(entry.get("rule") or "").startswith("restart.")})
    return f"{len(entries)} entries: proposal, approval, kill, restart ({', '.join(rules)})"


# ---- the command line -----------------------------------------------------

def parser():
    top = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = top.add_subparsers(dest="check", required=True)

    sub = commands.add_parser("issued")
    sub.add_argument("file")
    sub.set_defaults(run=issued)

    sub = commands.add_parser("token")
    sub.add_argument("file")
    sub.add_argument("--role", required=True)
    sub.add_argument("--max-ttl", type=int, required=True)
    sub.add_argument("--now", type=int)
    sub.set_defaults(run=token)

    sub = commands.add_parser("envelope")
    sub.add_argument("file")
    sub.add_argument("--command")
    sub.add_argument("--budget", type=int, default=DEFAULT_BUDGET)
    sub.set_defaults(run=envelope)

    sub = commands.add_parser("replicas")
    sub.add_argument("file")
    sub.add_argument("app")
    sub.add_argument("count", type=int)
    sub.add_argument("--namespace", default="default")
    sub.set_defaults(run=replicas)

    sub = commands.add_parser("absent")
    sub.add_argument("file")
    sub.add_argument("app")
    sub.add_argument("--namespace", default="default")
    sub.set_defaults(run=absent)

    sub = commands.add_parser("no-apps")
    sub.add_argument("file")
    sub.set_defaults(run=no_apps)

    sub = commands.add_parser("audit")
    sub.add_argument("file")
    sub.add_argument("--action", required=True)
    sub.add_argument("--principal-kind")
    sub.add_argument("--detail", type=key_value, action="append", default=[])
    sub.add_argument("--detail-present", action="append", default=[])
    sub.add_argument("--detail-not", type=key_value, action="append", default=[])
    sub.set_defaults(run=audit)

    sub = commands.add_parser("proposal")
    sub.add_argument("file")
    sub.add_argument("--state", required=True)
    sub.add_argument("--id", type=int)
    sub.add_argument("--kind")
    sub.add_argument("--author")
    sub.set_defaults(run=proposal)

    sub = commands.add_parser("proposal-id")
    sub.add_argument("file")
    sub.set_defaults(run=proposal_id)

    sub = commands.add_parser("mcp")
    sub.add_argument("file")
    sub.add_argument("--mode", choices=("read", "refused"), required=True)
    sub.set_defaults(run=mcp)

    sub = commands.add_parser("mcp-token")
    sub.add_argument("file")
    sub.set_defaults(run=mcp_token)

    sub = commands.add_parser("report")
    sub.add_argument("dir")
    sub.add_argument("answer")
    sub.add_argument("--planted", nargs="+", required=True)
    sub.set_defaults(run=report)

    sub = commands.add_parser("setup")
    sub.add_argument("file")
    sub.add_argument("--phase", choices=("preview", "apply", "again", "remove"), required=True)
    sub.add_argument("--home", required=True)
    sub.add_argument("--relish", help="the relish the apply phase's entries must start")
    sub.add_argument("--agents", type=lambda text: text.split(","), default=list(SETUP_FILES))
    sub.set_defaults(run=setup)

    sub = commands.add_parser("gym")
    sub.add_argument("dir")
    sub.set_defaults(run=gym)

    sub = commands.add_parser("timeline")
    sub.add_argument("file")
    sub.add_argument("--app", required=True)
    sub.set_defaults(run=timeline)
    return top


def main(argv=None):
    args = parser().parse_args(argv)
    if getattr(args, "agents", None):
        unknown = [name for name in args.agents if name not in SETUP_FILES]
        if unknown:
            parser().error(f"no config path known for {', '.join(unknown)}")
    if getattr(args, "phase", None) == "apply" and not args.relish:
        parser().error("--phase apply needs --relish")
    try:
        print(args.run(args))
    except Fail as error:
        print(str(error))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
