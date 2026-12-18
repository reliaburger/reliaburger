"""Report test processes that outlived the test run, and stop the run's own (#3017).

A test that starts `bun`, a process owner or a test app can leave it behind:
the test is killed before its fixture's `Drop` runs (a nextest timeout, an
interrupted run), or a fixture forgets a detached process. Bun's process
owners are detached on purpose, so a workload survives a Bun restart. Each one
leads its own process group, out of the reach of nextest's group kill and of
its leak detection, which watches only a test's own stdout and stderr. A
leaked one keeps its ports, files and CPU for days.

After a run, this lists every process still running a binary from the run's
cargo target directory (other than a build script) that started after the
run began, and waits a few seconds for them to exit on their own. That alone
doesn't make a process the run's: a developer's hand-started
`target/debug/bun`, or a `make test-cluster` beside the run in the same
checkout, matches it too. So only a process whose command line names the
run's own temporary directory (`--run-tmpdir`, the `TMPDIR` `make test` gives
nextest, which a test's Bun config, data directory and owners all live under)
is the run's: the check names it, stops it (SIGTERM, then SIGKILL) and exits
1. A process owner that gets SIGTERM stops its workload too. Any other match
is reported and left running, and doesn't fail the check.

Descent from nextest would be proof as well, but it can't be seen here: the
check runs after nextest has exited, and a leftover's parent is PID 1 by then.

Usage: leftover_processes.py (--since EPOCH_SECONDS | --since-file FILE)
                             --under TARGET_DIR [--run-tmpdir DIR]...
                             [--run-tmpdir-file FILE] [--grace SECONDS]
"""
import argparse
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

# How long a process from the run may take to exit after the run ends. A
# test's owners retire and exit moments after the test does.
GRACE_SECONDS = 10
# How long a stopped process gets between SIGTERM and SIGKILL.
TERM_SECONDS = 5


def parse_elapsed(text):
    """Seconds in ps's `etime`: [[DD-]HH:]MM:SS."""
    days = 0
    if "-" in text:
        day_text, text = text.split("-", 1)
        days = int(day_text)
    seconds = 0
    for part in text.split(":"):
        seconds = seconds * 60 + int(part)
    return days * 86400 + seconds


def parse_ps(output):
    """(pid, ppid, elapsed seconds, command) for each line of
    `ps -axww -o pid=,ppid=,etime=,command=`."""
    processes = []
    for line in output.splitlines():
        fields = line.split(None, 3)
        if len(fields) < 4:
            continue
        try:
            pid, ppid, elapsed = int(fields[0]), int(fields[1]), parse_elapsed(fields[2])
        except ValueError:
            continue
        processes.append((pid, ppid, elapsed, fields[3]))
    return processes


def executable(pid, command):
    """The path the process runs. Linux names it in /proc even when argv[0]
    doesn't, as for an owner started through /proc/self/exe."""
    try:
        return os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)")
    except OSError:
        return command.split(" ", 1)[0]


def is_under(path, directory):
    """Whether `path` lies inside `directory`, both already resolved."""
    return path == directory or path.startswith(directory.rstrip("/") + "/")


def leftovers(processes, since, now, under, spare, resolve=executable):
    """The processes that ran a binary from `under` and started at or after
    `since`, except the pids in `spare`."""
    directories = {os.path.abspath(under), os.path.realpath(under)}
    found = []
    for pid, ppid, elapsed, command in processes:
        if pid in spare or now - elapsed < since - 1:
            continue
        path = resolve(pid, command)
        if not path.startswith("/"):
            continue
        # The path as launched, and with its links resolved: either may be
        # the one spelled like the target directory.
        for candidate in {os.path.abspath(path), os.path.realpath(path)}:
            inside = [d for d in directories if is_under(candidate, d)]
            # A build script belongs to a build, not to the tests.
            if inside and "/build/" not in candidate[len(inside[0]):]:
                found.append((pid, ppid, elapsed, command))
                break
    return found


def names_any(command, directories):
    """Whether `command` names a path inside one of `directories`, each
    given as the path itself or with its links resolved."""
    for directory in directories:
        for spelling in {os.path.abspath(directory), os.path.realpath(directory)}:
            if spelling.rstrip("/") + "/" in command or command.endswith(spelling):
                return True
    return False


def attribute(found, run_directories):
    """Split `found` into the run's own processes, the ones whose command
    line names one of `run_directories`, and the rest."""
    owned, unattributed = [], []
    for process in found:
        (owned if names_any(process[3], run_directories) else unattributed).append(process)
    return owned, unattributed


def ancestors():
    """This process and every process it descends from."""
    spare = {os.getpid()}
    parents = {pid: ppid for pid, ppid, _, _ in list_processes()}
    current = os.getpid()
    while current in parents and current > 1:
        current = parents[current]
        spare.add(current)
    return spare


def list_processes():
    result = subprocess.run(
        ["ps", "-axww", "-o", "pid=,ppid=,etime=,command="],
        capture_output=True, text=True, check=False,
    )
    return parse_ps(result.stdout)


def alive(pids):
    still = []
    for pid in pids:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            continue
        except PermissionError:
            pass
        still.append(pid)
    return still


def stop(pids):
    """SIGTERM, then SIGKILL whatever is left after TERM_SECONDS."""
    for pid in alive(pids):
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    deadline = time.monotonic() + TERM_SECONDS
    while alive(pids) and time.monotonic() < deadline:
        time.sleep(0.2)
    for pid in alive(pids):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    since = parser.add_mutually_exclusive_group(required=True)
    since.add_argument("--since", type=int,
                       help="when the run began, in seconds since the epoch")
    since.add_argument("--since-file", type=Path,
                       help="a file holding --since, as `date +%%s` writes it")
    parser.add_argument("--under", type=Path, required=True,
                        help="the run's cargo target directory")
    parser.add_argument("--run-tmpdir", type=Path, action="append", default=[],
                        help="a directory only this run's processes name, such as its "
                             "TMPDIR; a process naming none is reported, not stopped")
    parser.add_argument("--run-tmpdir-file", type=Path,
                        help="a file naming one more --run-tmpdir, as `mktemp -d` prints it")
    parser.add_argument("--grace", type=float, default=GRACE_SECONDS,
                        help="seconds the run's processes get to exit on their own")
    arguments = parser.parse_args(argv)
    under = str(arguments.under)
    run_directories = [str(directory) for directory in arguments.run_tmpdir]
    if arguments.run_tmpdir_file is not None:
        named = arguments.run_tmpdir_file.read_text().strip()
        if named:
            run_directories.append(named)
    if arguments.since_file is not None:
        arguments.since = int(arguments.since_file.read_text().strip())
    spare = ancestors()

    deadline = time.monotonic() + arguments.grace
    while True:
        found = leftovers(list_processes(), arguments.since, int(time.time()), under, spare)
        if not found or time.monotonic() >= deadline:
            break
        time.sleep(0.5)
    owned, unattributed = attribute(found, run_directories)
    if unattributed:
        print(f"leftover_processes: {len(unattributed)} process(es) from this target "
              "directory started during the run but name none of its temporary "
              "directories, so they may be yours; left running (#3017):", file=sys.stderr)
        for pid, ppid, elapsed, command in unattributed:
            print(f"  pid {pid} ppid {ppid} up {elapsed}s: {command}", file=sys.stderr)
    if not owned:
        return 0
    print(f"leftover_processes: {len(owned)} process(es) from this test run outlived it "
          "(#3017); stopping them:", file=sys.stderr)
    for pid, ppid, elapsed, command in owned:
        print(f"  pid {pid} ppid {ppid} up {elapsed}s: {command}", file=sys.stderr)
    stop([pid for pid, _, _, _ in owned])
    return 1


if __name__ == "__main__":
    sys.exit(main())
