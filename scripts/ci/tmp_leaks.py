"""Run a test suite under its own $TMPDIR and fail if the suite leaves anything there (#3039).

Usage: tmp_leaks.py [--keep] [--sticky] [--parent DIR] [--root-file FILE] -- COMMAND [ARGS...]

The suite gets a fresh directory inside the caller's $TMPDIR as its TMPDIR
(and TMP and TEMP). When the command exits, anything still in that directory
is a leak: a temporary directory a test kept, a data directory under
`std::env::temp_dir()` that nothing removes, a script's `mkdtemp()` with no
cleanup. The guard lists the leftovers grouped by name, then removes the
directory anyway, so a failed run doesn't leak either. `--keep` leaves it in
place for a look. `--parent` makes the directory somewhere other than the
caller's $TMPDIR, and `--root-file` writes its path to a file. `--sticky`
makes the directory sticky and world-writable, as /tmp is, so a root-run
suite's containers, running as other users, reach what it holds there.

What a test must share with other runs, such as the test port leases, goes
in `$RELIABURGER_SHARED_TMPDIR`, which the guard sets to the caller's own
temporary directory.

Exit status: the command's own when it failed, else 1 on a leak, else 0.
SIGTERM, SIGHUP and SIGINT stop the command and every process below it,
and still remove the directory (exit 128 + the signal). A guard killed
outright can't: beside its directory it holds a lock on
`<directory>.guard`, which the command inherits, and the next guard in the
same parent removes any directory whose lock nobody holds, guard or suite. It never touches
a directory without that lock file, so nothing else in a shared /tmp.

macOS never cleans $TMPDIR short of a reboot, and leaks from a few weeks of
`make ci` grew to about 275,000 entries and 45 GB on the Studio.
"""
import collections
import fcntl
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile

# A random suffix as tempfile and mktemp make them: `.tmpAbC123`,
# `gym-shop-run-9fv8_n4k`, `rb-placement-p1-41234`.
RANDOM_TAIL = re.compile(r"[A-Za-z0-9_]*\d[A-Za-z0-9_]*$|[A-Za-z0-9_]{6,}$")


def pattern(name):
    """The name with its random or numeric tail folded to `*`."""
    tempfile_default = re.match(r"(\.?tmp)[A-Za-z0-9_]{6,}$", name)
    if tempfile_default:
        return tempfile_default.group(1) + "*"
    return RANDOM_TAIL.sub("*", name)


def describe(leftovers):
    counts = collections.Counter(pattern(name) for name in leftovers)
    width = len(str(max(counts.values())))
    return "\n".join(f"  {count:>{width}}  {name}" for name, count in counts.most_common())


def sample(root, leftovers, entries=10, paths=3):
    """A few paths inside the first leftovers: what wrote them shows there."""
    lines = []
    for name in leftovers[:entries]:
        found = []
        for directory, subdirectories, files in os.walk(os.path.join(root, name)):
            subdirectories.sort()
            for file in sorted(files):
                found.append(os.path.relpath(os.path.join(directory, file), root))
            if len(found) >= paths:
                break
        lines.append(f"  {name}: {', '.join(found[:paths]) if found else '(no files)'}")
    return "\n".join(lines)


def remove(root):
    # A test may leave a directory read-only (a chmod 0500 fixture), and
    # rmtree can't delete inside it until it's writable again.
    # Top-down, each subdirectory is opened up before os.walk lists it.
    os.chmod(root, stat.S_IRWXU)
    for directory, subdirectories, _ in os.walk(root, onerror=lambda _error: None):
        for name in subdirectories:
            path = os.path.join(directory, name)
            # os.walk lists a link to a directory among the subdirectories,
            # and chmod follows it: a leaked rootfs's var/run -> /run once set
            # the host's /run to 0700 under a root run (#3150). rmtree removes
            # the link itself without following it.
            if os.path.islink(path):
                continue
            try:
                os.chmod(path, stat.S_IRWXU)
            except OSError:
                pass
    shutil.rmtree(root, ignore_errors=True)


LOCK_SUFFIX = ".guard"


class Stopped(Exception):
    """A signal asked the guard to stop: end the command, then clean up."""

    def __init__(self, signum):
        super().__init__(signum)
        self.signum = signum


def stop(signum, _frame):
    raise Stopped(signum)


def descendants(pid):
    """Every process below `pid`, from `ps`, on Linux and macOS alike."""
    listing = subprocess.run(["ps", "-axo", "pid=,ppid="], capture_output=True, text=True).stdout
    children = collections.defaultdict(list)
    for line in listing.splitlines():
        fields = line.split()
        if len(fields) == 2:
            children[int(fields[1])].append(int(fields[0]))
    found, waiting = [], [pid]
    while waiting:
        for child in children[waiting.pop()]:
            found.append(child)
            waiting.append(child)
    return found


def signal_all(pids, signum):
    for pid in pids:
        try:
            os.kill(pid, signum)
        except (ProcessLookupError, PermissionError):
            pass


def stop_tree(child, grace=5):
    """Stop the command and everything it started, then reap it.

    Killing the command alone orphaned nextest's test processes, which kept
    writing into the directory while the guard removed it. A process that
    left the tree (a daemon re-parented to PID 1) is the leftover-process
    check's to find.
    """
    tree = [child.pid, *descendants(child.pid)]
    signal_all(tree, signal.SIGTERM)
    try:
        child.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        pass
    signal_all(tree + descendants(child.pid), signal.SIGKILL)
    child.wait()


def hold_lock(root):
    """Lock `<root>.guard` for as long as this guard runs.

    The file is made and locked under a private name, then renamed, so no
    other guard ever sees it unlocked while this one lives.
    """
    making = f"{root}{LOCK_SUFFIX}.{os.getpid()}"
    lock = open(making, "w")
    fcntl.flock(lock, fcntl.LOCK_EX)
    os.rename(making, root + LOCK_SUFFIX)
    return lock


def sweep(parent):
    """Remove the directories of guards that died without cleaning up.

    A lock file whose lock this guard can take belongs to no running guard.
    """
    try:
        names = os.listdir(parent)
    except OSError:
        return
    for name in names:
        if not (name.startswith("rb-") and name.endswith(LOCK_SUFFIX)):
            continue
        path = os.path.join(parent, name)
        try:
            if os.lstat(path).st_uid != os.geteuid():
                continue
            lock = open(path, "r+")
        except OSError:
            continue
        with lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                continue
            root = path[:-len(LOCK_SUFFIX)]
            if os.path.isdir(root) and not os.path.islink(root):
                print(f"tmp_leaks: removing {root}, left by a guard that was killed", file=sys.stderr)
                remove(root)
            if not os.path.exists(root):
                try:
                    os.unlink(path)
                except OSError:
                    pass


def main(argv):
    keep, sticky, parent, root_file = False, False, None, None
    while argv and argv[0] != "--":
        if argv[0] == "--keep":
            keep, argv = True, argv[1:]
        elif argv[0] == "--sticky":
            sticky, argv = True, argv[1:]
        elif argv[0] in ("--parent", "--root-file") and len(argv) > 1:
            if argv[0] == "--parent":
                parent = argv[1]
            else:
                root_file = argv[1]
            argv = argv[2:]
        else:
            break
    if argv[:1] != ["--"] or len(argv) < 2:
        print(__doc__.split("\n\n")[1], file=sys.stderr)
        return 2
    command = argv[1:]

    # A short name: tests put Unix sockets under $TMPDIR, which macOS caps
    # at 104 bytes, and absolute temporary paths in 100-byte tar headers.
    # `--parent /tmp` shortens it further.
    parent = parent or tempfile.gettempdir()
    sweep(parent)
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, stop)
    root = tempfile.mkdtemp(prefix="rb-", dir=parent)
    lock = hold_lock(root)
    if sticky:
        os.chmod(root, stat.S_ISVTX | stat.S_IRWXU | stat.S_IRWXG | stat.S_IRWXO)
    if root_file is not None:
        # For leftover_processes.py, which names a process by the private
        # directory on its command line (#3017).
        with open(root_file, "w") as named:
            named.write(root + "\n")
    # What must outlive a run or be seen by every run at once (the test port
    # leases, the shared fixture scripts) goes in the caller's directory,
    # named here. A nested guard keeps the outermost one's.
    shared = os.environ.get("RELIABURGER_SHARED_TMPDIR") or tempfile.gettempdir()
    env = {**os.environ, "TMPDIR": root, "TMP": root, "TEMP": root,
           "RELIABURGER_SHARED_TMPDIR": shared}
    child = None
    try:
        # The command inherits the lock: if this guard alone is killed, the
        # lock stays held while anything from the run still runs in the
        # directory, and no other guard's sweep removes it from under it.
        child = subprocess.Popen(command, env=env, pass_fds=(lock.fileno(),))
        status = child.wait()
    except FileNotFoundError as error:
        print(f"tmp_leaks: {error}", file=sys.stderr)
        status = 127
    except KeyboardInterrupt:
        status = 130
    except Stopped as stopped:
        status = 128 + stopped.signum
    if child is not None and child.returncode is None:
        stop_tree(child)
    # A second signal mustn't cut the clean-up short.
    for signum in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        signal.signal(signum, signal.SIG_IGN)

    leftovers = sorted(os.listdir(root))
    if leftovers:
        entries = "entry" if len(leftovers) == 1 else "entries"
        print(f"tmp_leaks: `{' '.join(command)}` left {len(leftovers)} {entries} in its "
              f"temporary directory (#3039, docs/testing.md):\n{describe(leftovers)}\n"
              f"Inside them:\n{sample(root, leftovers)}",
              file=sys.stderr)
    if keep:
        if leftovers:
            print(f"tmp_leaks: kept them in {root}", file=sys.stderr)
        else:
            os.rmdir(root)
    else:
        remove(root)
    # A directory kept for a look is the caller's now. One still there after
    # the removal, because something wrote into it as it went, keeps its
    # lock file, so the next guard's sweep tries again.
    if keep or not os.path.exists(root):
        try:
            os.unlink(root + LOCK_SUFFIX)
        except FileNotFoundError:
            pass
    lock.close()

    if status != 0:
        return status
    return 1 if leftovers else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
