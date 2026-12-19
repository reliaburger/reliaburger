#!/usr/bin/env python3
"""A server the soak runs on the host, beside the harness (stdlib only).

The 0.4.1 soak features need servers the guests reach on the Mac: a Git
server for GitOps (sustained/features/gitops.sh) and an S3 server for the
Parquet export (sustained/features/s3.sh). A server started with `&` from a
harness that then dies would run on for days, so each one runs under this
supervisor instead:

  run --dir D --parent PID --max-seconds S [--remove PATH]... -- COMMAND...
      start COMMAND in its own process group and watch it. Stop it (SIGTERM
      to the group, SIGKILL after --grace seconds) on SIGTERM, when the
      harness process PID has gone, or after S seconds, whichever is first;
      then remove each --remove PATH. If COMMAND exits by itself the
      supervisor records that and exits too. D holds pid.json while it runs
      and status.json when it has stopped; COMMAND's output goes to D/log.
  alive --dir D
      exit 0 when D's supervisor and its server are both running
  stop --dir D [--timeout S]
      SIGTERM D's supervisor and wait for it to stop the server; SIGKILL
      both after S seconds (default 30)
  action --dir D --kind K --id I --start T --end T --outcome ok|failed
         [--field KEY=VALUE]... [--detail TEXT]
      append one harness action to D/actions.jsonl (VALUE is JSON if it
      parses, else a string)
  drain --dir D --out SNAPSHOT --name NAME [--harness PID]
      copy the whole lines actions.jsonl gained since the last drain into
      SNAPSHOT/NAME-actions.jsonl, and the server's state into
      SNAPSHOT/NAME-server.json

A reused PID is never taken for the supervisor: `alive` and `stop` check
that the process's command line names this script and D, so pass D the
same way each time.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time

POLL_SECONDS = 0.5


def write_json(path, value):
    temporary = Path(str(path) + ".tmp")
    temporary.write_text(json.dumps(value, sort_keys=True) + "\n")
    os.replace(temporary, path)


def read_json(path):
    try:
        return json.loads(Path(path).read_text())
    except (OSError, ValueError):
        return None


def process_alive(pid):
    if not isinstance(pid, int) or pid <= 1:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def command_line(pid):
    try:
        return subprocess.run(["ps", "-o", "command=", "-p", str(pid)], capture_output=True, text=True,
                              timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return ""


def supervisor_pid(directory):
    """The PID of DIRECTORY's supervisor if it runs and is this script for
    DIRECTORY, else None."""
    info = read_json(Path(directory) / "pid.json")
    pid = info.get("pid") if isinstance(info, dict) else None
    if not process_alive(pid):
        return None
    line = command_line(pid)
    if Path(__file__).name not in line or str(directory) not in line:
        return None
    return pid


def server_alive(directory):
    info = read_json(Path(directory) / "pid.json")
    return supervisor_pid(directory) is not None and isinstance(info, dict) and process_alive(info.get("child"))


def stop_group(child, grace):
    """SIGTERM CHILD's process group, SIGKILL it after GRACE seconds; the
    child's exit status."""
    for signum, wait in ((signal.SIGTERM, grace), (signal.SIGKILL, 10)):
        try:
            os.killpg(child.pid, signum)
        except ProcessLookupError:
            pass
        try:
            return child.wait(timeout=wait)
        except subprocess.TimeoutExpired:
            continue
    return None


def run(args):
    directory = Path(args.dir)
    directory.mkdir(parents=True, exist_ok=True)
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        print("soak_host_service: run needs a command after --", file=sys.stderr)
        return 2
    stopping = []
    for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(signum, lambda number, _frame: stopping.append(signal.Signals(number).name))
    started = time.time()
    with open(directory / "log", "ab") as log:
        child = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                                 start_new_session=True)
    write_json(directory / "pid.json", {"pid": os.getpid(), "child": child.pid, "parent": args.parent,
                                        "started": started, "command": command})
    reason, status = None, None
    while reason is None:
        status = child.poll()
        if status is not None:
            reason = f"the server exited with status {status}"
        elif stopping:
            reason = f"stopped ({stopping[0]})"
        elif args.parent is not None and not process_alive(args.parent):
            reason = "the harness has gone"
        elif time.time() - started > args.max_seconds:
            reason = f"over {args.max_seconds} s"
        else:
            time.sleep(POLL_SECONDS)
    if status is None:
        status = stop_group(child, args.grace)
    for path in args.remove:
        shutil.rmtree(path, ignore_errors=True)
    write_json(directory / "status.json", {"child": child.pid, "parent": args.parent, "started": started,
                                           "stopped": time.time(), "reason": reason, "exit": status})
    info = read_json(directory / "pid.json")
    if isinstance(info, dict) and info.get("pid") == os.getpid():
        (directory / "pid.json").unlink()
    print(f"{time.strftime('%H:%M:%S')} {command[0]} stopped: {reason}", file=sys.stderr, flush=True)
    return 0


def alive(args):
    return 0 if server_alive(args.dir) else 1


def stop(args):
    pid = supervisor_pid(args.dir)
    if pid is None:
        return 0
    info = read_json(Path(args.dir) / "pid.json") or {}
    os.kill(pid, signal.SIGTERM)
    deadline = time.monotonic() + args.timeout
    while time.monotonic() < deadline:
        if supervisor_pid(args.dir) != pid:
            return 0
        time.sleep(0.1)
    for victim in (pid, info.get("child")):
        if not process_alive(victim):
            continue
        try:
            os.killpg(victim, signal.SIGKILL) if victim != pid else os.kill(victim, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    print(f"soak_host_service: supervisor {pid} ignored SIGTERM for {args.timeout} s; killed", file=sys.stderr)
    return 0


def field_value(text):
    try:
        return json.loads(text)
    except ValueError:
        return text


def action(args):
    record = {"kind": args.kind, "id": args.id, "start": args.start, "end": args.end, "outcome": args.outcome}
    for item in args.field:
        key, separator, value = item.partition("=")
        if not separator or not key:
            print(f"soak_host_service: --field {item!r} is not KEY=VALUE", file=sys.stderr)
            return 2
        record[key] = field_value(value)
    if args.detail:
        record["detail"] = args.detail
    Path(args.dir).mkdir(parents=True, exist_ok=True)
    with open(Path(args.dir) / "actions.jsonl", "a") as actions:
        actions.write(json.dumps(record, sort_keys=True) + "\n")
    return 0


def drain(args):
    directory, out = Path(args.dir), Path(args.out)
    offsets = read_json(directory / "drain.json") or {}
    path = directory / "actions.jsonl"
    if path.exists():
        start = offsets.get("actions.jsonl", 0)
        size = path.stat().st_size
        if size < start:
            start = 0
        with open(path, "rb") as source:
            source.seek(start)
            data = source.read(size - start)
        whole = data[:data.rfind(b"\n") + 1]
        if whole:
            (out / f"{args.name}-actions.jsonl").write_bytes(whole)
        offsets["actions.jsonl"] = start + len(whole)
    write_json(out / f"{args.name}-server.json",
               {"alive": server_alive(directory), "harness": args.harness, "drained": time.time(),
                "stopped": read_json(directory / "status.json")})
    write_json(directory / "drain.json", offsets)
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="subcommand", required=True)
    start = commands.add_parser("run")
    start.add_argument("--dir", required=True)
    start.add_argument("--parent", type=int)
    start.add_argument("--max-seconds", type=float, required=True)
    start.add_argument("--grace", type=float, default=10)
    start.add_argument("--remove", action="append", default=[])
    start.add_argument("command", nargs=argparse.REMAINDER)
    for name in ("alive", "stop"):
        command = commands.add_parser(name)
        command.add_argument("--dir", required=True)
        if name == "stop":
            command.add_argument("--timeout", type=float, default=30)
    record = commands.add_parser("action")
    record.add_argument("--dir", required=True)
    record.add_argument("--kind", required=True)
    record.add_argument("--id", required=True)
    record.add_argument("--start", type=int, required=True)
    record.add_argument("--end", type=int, required=True)
    record.add_argument("--outcome", choices=("ok", "failed"), required=True)
    record.add_argument("--field", action="append", default=[])
    record.add_argument("--detail")
    take = commands.add_parser("drain")
    take.add_argument("--dir", required=True)
    take.add_argument("--out", required=True)
    take.add_argument("--name", required=True)
    take.add_argument("--harness", type=int)
    args = parser.parse_args(argv)
    return {"run": run, "alive": alive, "stop": stop, "action": action, "drain": drain}[args.subcommand](args)


if __name__ == "__main__":
    sys.exit(main())
