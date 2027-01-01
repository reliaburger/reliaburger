#!/usr/bin/env python3
"""Put a known bug into a copy of the source, and see whether our tests notice (#3414).

Each file in scripts/torture/planted/ is one bug, as a patch with a header
naming the promise it breaks and the test that should catch it. The bugs
live only there: `run` and `compile` apply them in a throwaway worktree with
its own target directory, never in this checkout and never on a branch.

  planted.py check               every patch applies and names a real test (seconds)
  planted.py compile             every patch compiles, sharing builds
  planted.py run NAME... | --all build each bug, run its tests, record the verdict

A verdict is `caught`, `caught for the wrong reason` (the test failed, but
not the way the header says), `missed`, or `error` (nothing was learnt). A
miss is a result, so `run` exits 0 on one. It exits 1 on any error, even in one
test of a patch another test caught.
"""
import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ci"))
import filter_names  # noqa: E402

PLANTED = Path("scripts/torture/planted")
PROMISES = range(1, 14)
REQUIRED = ("Promise", "Bug", "Expect", "Test", "Soak")
FIELDS = (*REQUIRED, "Reason", "Issue")
CAUGHT, WRONG_REASON, MISSED, ERROR = "caught", "caught for the wrong reason", "missed", "error"
# Says a target directory is ours. A shared one is how a run tests somebody
# else's build (#1745).
MARKER = ".planted-bugs"
BUILD_TIMEOUT = 3600
TEST_TIMEOUT = 600
TAIL_LINES = 40


class PlantedError(Exception):
    """A patch, or the way the runner was called, is wrong."""


@dataclass(frozen=True)
class NamedTest:
    """A test that should catch the bug, and what its failure should show."""
    binary: str
    name: str
    reason: str


@dataclass(frozen=True)
class Bug:
    path: Path
    title: str
    fields: dict
    promises: tuple
    tests: tuple
    files: tuple

    @property
    def name(self):
        return self.path.stem


def parse(path):
    """Read a patch's header. Raises PlantedError naming what's wrong with it."""
    path = Path(path).resolve()

    def refuse(message):
        raise PlantedError(f"{path.stem}: {message}")

    try:
        text = path.read_text()
    except OSError as error:
        refuse(f"can't be read: {error}")
    header, separator, diff = text.partition("\ndiff --git ")
    if not separator:
        refuse("has no diff")
    title, *lines = header.splitlines()
    fields, tests = {}, []
    for line in filter(None, lines):
        key, colon, value = line.partition(": ")
        if not colon or key not in FIELDS or not value.strip():
            refuse(f"the header line {line!r} isn't one of {', '.join(FIELDS)} with a value")
        value = value.strip()
        if key == "Test":
            binary, _, name = value.partition(" ")
            if binary not in ("lib", "suite") or not name:
                refuse(f"Test: {value!r} should be `lib NAME` or `suite NAME`")
            tests.append([binary, name, None])
        elif key == "Reason":
            if not tests or tests[-1][2] is not None:
                refuse("a Reason belongs right after its Test")
            try:
                re.compile(value)
            except re.error as error:
                refuse(f"Reason: {value!r} isn't a regular expression: {error}")
            tests[-1][2] = value
        elif key in fields:
            refuse(f"{key} is there twice")
        fields[key] = value
    for key in REQUIRED:
        if key not in fields:
            refuse(f"the header has no {key}")
    for _, name, reason in tests:
        if reason is None:
            refuse(f"{name} has no Reason: say what its failure should show")
    if path.stem.startswith("old-") and "Issue" not in fields:
        refuse("an old bug names its Issue")
    try:
        promises = tuple(int(number) for number in fields["Promise"].split(","))
    except ValueError:
        refuse(f"Promise: {fields['Promise']!r} isn't a list of numbers")
    for promise in promises:
        if promise not in PROMISES:
            refuse(f"there is no promise {promise}")
    files = tuple(re.findall(r"^diff --git a/(\S+) b/", "diff --git " + diff, re.MULTILINE))
    return Bug(path, title, fields, promises, tuple(NamedTest(*test) for test in tests), files)


def patches(root):
    return sorted((Path(root) / PLANTED).glob("*.patch"))


def git_environment():
    """The environment without a hook's GIT_DIR and friends, so -C decides the repository."""
    return {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}


def git(directory, *args, check=True):
    done = subprocess.run(["git", "-C", str(directory), *args], capture_output=True, text=True,
                          env=git_environment(), check=False)
    if check and done.returncode != 0:
        raise PlantedError(f"git {' '.join(args)}: {done.stderr.strip()}")
    return done


def applies(directory, path, *options):
    return git(directory, "apply", "--check", *options, str(path), check=False)


def check(root):
    """What's wrong with the planted bugs at `root`, a line each. Needs no build."""
    paths = patches(root)
    if not paths:
        return [f"{PLANTED} holds no patches"]
    index = filter_names.source_index(Path(root))
    problems = []
    for path in paths:
        try:
            bug = parse(path)
        except PlantedError as error:
            problems.append(str(error))
            continue
        for file in bug.files:
            if not (file.startswith("src/") or file in ("Cargo.toml", "Cargo.lock")):
                problems.append(f"{bug.name}: changes {file}; a planted bug changes only the product")
        for test in bug.tests:
            if not filter_names.exists(index, True, test.name):
                problems.append(f"{bug.name}: names the test {test.name}, which isn't in the source")
        forward = applies(root, path)
        if forward.returncode == 0:
            continue
        # Only when it no longer applies: git looks for a hunk's lines all over
        # the file, so undoing a patch that only deletes can fit elsewhere.
        if applies(root, path, "-R").returncode == 0:
            problems.append(f"{bug.name}: the planted bug is in this tree; take it out")
        else:
            problems.append(f"{bug.name}: no longer applies; update it to today's code or replace it, "
                            f"don't delete it\n{forward.stderr.strip()}")
    return problems


def tail(output):
    return "\n".join(output.strip().splitlines()[-TAIL_LINES:])


class Runner:
    """Builds planted bugs in a worktree of its own, one at a time."""

    def __init__(self, root, work_dir, target_dir=None, cargo=("cargo",), jobs=4, quiet_file=None,
                 test_timeout=TEST_TIMEOUT):
        self.root = Path(root).resolve()
        self.work = Path(work_dir).resolve()
        self.target = Path(target_dir).resolve() if target_dir else self.work / "target"
        self.tree = self.work / "tree"
        self.cargo = list(cargo)
        self.jobs = jobs
        self.quiet_file = quiet_file
        self.test_timeout = test_timeout

    def claim_target(self):
        for directory in (self.work, self.target):
            if directory == self.root or self.root in directory.parents:
                raise PlantedError(f"{directory} is inside the checkout; a planted bug never goes there")
        marker = self.target / MARKER
        if self.target.is_dir() and any(self.target.iterdir()) and not marker.exists():
            raise PlantedError(f"{self.target} holds other builds; give planted bugs a directory of their own")
        self.target.mkdir(parents=True, exist_ok=True)
        marker.touch()

    @contextmanager
    def worktree(self):
        """A clean detached worktree at HEAD, removed whatever happens."""
        self.claim_target()
        self.work.mkdir(parents=True, exist_ok=True)
        with (self.work / "lock").open("w") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise PlantedError(f"another run is using {self.work}") from None
            # We hold the lock, so a tree here is a killed run's.
            self.remove_tree()
            try:
                git(self.root, "worktree", "add", "--quiet", "--detach", str(self.tree), "HEAD")
                yield self.tree
            finally:
                self.remove_tree()

    def remove_tree(self):
        git(self.root, "worktree", "remove", "--force", "--force", str(self.tree), check=False)
        shutil.rmtree(self.tree, ignore_errors=True)
        git(self.root, "worktree", "prune")
        if self.tree.exists():
            raise PlantedError(f"{self.tree} couldn't be removed; delete it by hand")

    def reset(self):
        git(self.tree, "reset", "--quiet", "--hard")
        git(self.tree, "clean", "-fdq")

    def wait_for_quiet(self):
        while self.quiet_file and Path(self.quiet_file).exists():
            time.sleep(30)

    def command(self, args, timeout):
        """Run cargo in the worktree: (exit code, output). None means it timed out.

        It gets a session of its own, so a timeout or a signal to us stops the
        test and everything it started, not just cargo.
        """
        environment = git_environment() | {
            "CARGO_TARGET_DIR": str(self.target), "CARGO_INCREMENTAL": "0",
            "CARGO_BUILD_JOBS": str(self.jobs), "CARGO_TERM_COLOR": "never"}
        process = subprocess.Popen([*self.cargo, *args], cwd=self.tree, env=environment, text=True,
                                   errors="replace", stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                   start_new_session=True)
        try:
            output, _ = process.communicate(timeout=timeout)
            return process.returncode, output
        except subprocess.TimeoutExpired:
            self.stop(process)
            return None, process.communicate()[0]
        finally:
            self.stop(process)

    @staticmethod
    def stop(process):
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass  # The group has already gone.
        process.wait()

    def build(self, args):
        """Compile the worktree. Returns what went wrong, or None."""
        self.wait_for_quiet()
        status, output = self.command(args, BUILD_TIMEOUT)
        if status is None:
            return f"the build timed out after {BUILD_TIMEOUT} s"
        if status != 0:
            return f"doesn't compile:\n{tail(output)}"
        if not re.search(r"(Compiling|Checking) reliaburger v", output):
            return "cargo didn't rebuild reliaburger, so its tests would run another build"
        return None

    @staticmethod
    def target_flags(binaries):
        return [flag for binary in sorted(binaries) for flag in (["--lib"] if binary == "lib" else ["--test", binary])]

    def run_test(self, test):
        """(ran, passed, timed out, output) for one named test."""
        status, output = self.command(
            ["test", "--locked", *self.target_flags([test.binary]), "--", "--exact", test.name], self.test_timeout)
        if status is None:
            output += f"\ntimed out after {self.test_timeout} s"
        return "running 1 test\n" in output, status == 0, status is None, output

    def judge(self, test, baseline):
        """The verdict of one test on the bug now in the worktree."""
        ran, passed, timed_out, output = self.run_test(test)
        if baseline != "passed":
            verdict, detail = ERROR, f"the test {baseline} without the bug, so it proves nothing"
        elif not ran:
            verdict, detail = ERROR, f"the test didn't run:\n{tail(output)}"
        elif timed_out:
            # Before the reason: a test can print it and then hang, and a hang
            # isn't the failure the header predicts.
            verdict, detail = WRONG_REASON, tail(output)
        elif passed:
            verdict, detail = MISSED, "the test passed with the bug in"
        elif re.search(test.reason, output):
            verdict, detail = CAUGHT, tail(output)
        else:
            verdict, detail = WRONG_REASON, tail(output)
        return {"test": test.name, "verdict": verdict, "detail": detail}

    def baselines(self, bugs):
        """How each named test does on the clean tree."""
        tests = {test for bug in bugs for test in bug.tests}
        problem = self.build(["test", "--locked", "--no-run",
                              *self.target_flags({test.binary for test in tests})])
        if problem:
            raise PlantedError(f"the tree without any bug {problem}")
        outcome = {}
        for test in sorted(tests, key=lambda test: test.name):
            ran, passed, _, _ = self.run_test(test)
            outcome[test.name] = "passed" if ran and passed else "fails" if ran else "doesn't run"
        return outcome

    def run(self, paths, record=lambda result: None):
        """Judge each patch and return the results, calling `record` with each as it's known."""
        bugs = [parse(path) for path in paths]
        commit = git(self.root, "rev-parse", "HEAD").stdout.strip()
        results = []
        with self.worktree():
            baseline = self.baselines(bugs)
            for bug in bugs:
                result = {"patch": bug.name, "promises": list(bug.promises), "commit": commit,
                          "verdict": ERROR, "detail": "", "tests": []}
                self.reset()
                applied = git(self.tree, "apply", str(bug.path), check=False)
                if applied.returncode != 0:
                    result["detail"] = f"doesn't apply:\n{applied.stderr.strip()}"
                else:
                    problem = self.build(["test", "--locked", "--no-run",
                                          *self.target_flags({test.binary for test in bug.tests})])
                    if problem:
                        result["detail"] = problem
                    else:
                        result["tests"] = [self.judge(test, baseline[test.name]) for test in bug.tests]
                        verdicts = {test["verdict"] for test in result["tests"]}
                        result["verdict"] = next(
                            verdict for verdict in (CAUGHT, WRONG_REASON, ERROR, MISSED) if verdict in verdicts)
                results.append(result)
                record(result)
        return results

    def compile(self, paths):
        """What doesn't compile, a line each. Patches that apply together share a build."""
        bugs = [parse(path) for path in paths]
        with self.worktree():
            problems = []
            while bugs:
                self.reset()
                batch, left, batch_alone = [], [], False
                for bug in bugs:
                    # A dependency change rebuilds more than us, so it goes alone.
                    alone = any(file.startswith("Cargo.") for file in bug.files)
                    if (batch and (alone or batch_alone)) or applies(self.tree, bug.path).returncode != 0:
                        left.append(bug)
                        continue
                    git(self.tree, "apply", str(bug.path))
                    batch.append(bug)
                    batch_alone = alone
                if not batch:
                    return problems + [f"{bug.name}: no longer applies" for bug in left]
                problems += self.check_batch(batch)
                bugs = left
            return problems

    def check_batch(self, batch):
        """Compile the batch in the worktree; if it fails, each of its patches alone."""
        command = ["check", "--locked", "--lib", "--profile", "test"]
        problem = self.build(command)
        if problem is None:
            return []
        if len(batch) == 1:
            return [f"{batch[0].name}: {problem}"]
        problems = []
        for bug in batch:
            self.reset()
            git(self.tree, "apply", str(bug.path))
            problem = self.build(command)
            if problem:
                problems.append(f"{bug.name}: {problem}")
        return problems


def table(results):
    rows = ["| Patch | Promise | Test | Result |", "|---|---|---|---|"]
    for result in results:
        promises = ", ".join(map(str, result["promises"]))
        for test in result["tests"] or [{"test": "-", "verdict": result["verdict"]}]:
            rows.append(f"| {result['patch']} | {promises} | `{test['test']}` | {test['verdict']} |")
    return "\n".join(rows)


def stop_on_signal(number, _frame):
    # Once: a second signal mustn't interrupt the clean-up.
    for each in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(each, signal.SIG_IGN)
    raise SystemExit(128 + number)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check", help="every patch applies and names a real test")
    for name, text in (("compile", "every patch compiles"), ("run", "judge patches with their named tests")):
        command = commands.add_parser(name, help=text)
        command.add_argument("--work-dir", type=Path, help="default: planted-bugs beside the checkout")
        command.add_argument("--target-dir", type=Path, help="default: target in the work directory")
        command.add_argument("--cargo", default="cargo", help="for example 'cargo +1.98.0'")
        command.add_argument("--jobs", type=int, default=4)
        command.add_argument("--quiet-file", type=Path, help="don't start a build while this file exists")
        if name == "run":
            command.add_argument("names", nargs="*", metavar="NAME")
            command.add_argument("--all", action="store_true")
            command.add_argument("--results", type=Path, help="write each result here, one JSON object a line")
    options = parser.parse_args(argv)
    root = options.root.resolve()
    try:
        if options.command == "check":
            problems = check(root)
        else:
            for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
                signal.signal(number, stop_on_signal)
            runner = Runner(root, options.work_dir or root.parent / "planted-bugs", options.target_dir,
                            shlex.split(options.cargo), options.jobs, options.quiet_file)
            if options.command == "run":
                return run_command(parser, options, root, runner)
            problems = runner.compile(patches(root))
    except PlantedError as error:
        print(error, file=sys.stderr)
        return 1
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        print(f"{len(patches(root))} planted bugs: {options.command} passed")
    return 1 if problems else 0


def run_command(parser, options, root, runner):
    if options.all == bool(options.names):
        parser.error("name the patches to run, or pass --all")
    chosen = patches(root) if options.all else [root / PLANTED / f"{name}.patch" for name in options.names]
    if options.results:
        options.results.write_text("")

    def record(result):
        print(f"{result['patch']}: {result['verdict']}", file=sys.stderr, flush=True)
        if options.results:
            with options.results.open("a") as out:
                out.write(json.dumps(result) + "\n")

    results = runner.run(chosen, record)
    print(table(results))
    # A caught patch can still name a test that told us nothing.
    return 1 if any(ERROR in (result["verdict"], *(test["verdict"] for test in result["tests"]))
                    for result in results) else 0


if __name__ == "__main__":
    sys.exit(main())
