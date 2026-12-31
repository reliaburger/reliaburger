#!/usr/bin/env python3
"""Run the "slow under load" benchmark on both labs with one command (#3379).

    slow_load_bench.py check    --version 0.4.2 --out DIR   what's missing; starts nothing
    slow_load_bench.py baseline --version 0.4.2 --out DIR   the labs and the scripted baseline
    slow_load_bench.py run      --version 0.4.2 --out DIR   everything, to the comparison

`run` spends money: it starts Claude Code sessions on the API key in the
keychain item KEYCHAIN_ITEM. The steps, in order:

1. the preflight (`check`), which takes the quiet lock, waits a while for
   builds to end and the load to drop, and refuses to go on when anything
   else fails;
2. the published relish of `--version` and the k3s lab's pinned tools, then
   both labs' VMs;
3. the scripted baseline of `slow-checkout-db` on both labs, with no model.
   Unless both are `confirmed` it stops, with the labs left up to look into;
4. the sessions, one at a time. Each round runs every model and scenario on
   both platforms, one after the other, and the next round starts with the
   other platform, so whatever changes over a day reaches both alike;
5. `gym.py compare` into DIR/comparison.md and DIR/summary.json, and the
   labs' VMs deleted.

No session starts unless the money spent so far plus one session's cap fits
the budget. A session that reported no cost counts at its cap. A session
can pass its own cap by its last request, a few cents.

The same command again goes on where it stopped: finished runs stay, and
only missing ones run. `touch DIR/stop` ends it after the current session.
The next release runs with the same command and its own `--version` and DIR.
It holds the Studio's quiet lock (QUIET_LOCK) throughout.
"""
import argparse
import dataclasses
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import time

GYM_DIR = Path(__file__).resolve().parent
REPOSITORY = GYM_DIR.parent.parent
KEYCHAIN_ITEM = "reliaburger-gym-anthropic"
QUIET_LOCK = Path.home() / ".reliaburger" / "quiet.lock"
SCENARIOS = ("slow-checkout-pool", "slow-checkout-db")
# The scripted baseline's scenario: the harder of the two to confirm.
BASELINE_SCENARIO = "slow-checkout-db"
PLATFORMS = ("reliaburger", "k8s")
DEFAULT_RUNS = "claude-sonnet-5-5=5,claude-haiku-5-5=3"
DEFAULT_BUDGET_USD = 25.0
# What each session gets, the same as the runs on 0.3.6 (13 December 2026).
SESSION_CAP_USD = "1"
SESSION_TIMEOUT_SECONDS = "1500"
EFFORT = "medium"
# The longest a run may take, its reset, its day, its session and both checks
# of the fix included. The longest recorded run took 40 minutes, before the
# later check added its ten.
RUN_LIMIT_SECONDS = 90 * 60
MAX_LOAD = 4.0
MIN_DISK_GIB = 80
# What passes on its own once the Studio's other work has seen the lock.
SETTLES = {"load", "builds"}
SETTLE_POLL_SECONDS = 60
# What a build, a test run or a soak looks like in `ps`. The power-cut
# endurance loop isn't one: it pauses between runs while the quiet lock is
# held, and the load check sees a run that is still going.
BUSY = re.compile(r"(?:^|/)(cargo|cargo-nextest|rustc)(?:\s|$)"
                  r"|(qualify-(?!power-cut-endurance)[a-z0-9-]+\.sh)"
                  r"|(?:^|/)deps/[A-Za-z0-9_]+-[0-9a-f]{16}")

FAILED, BUDGET_REACHED, BASELINE_FAILED, STOPPED = 1, 3, 4, 5


@dataclasses.dataclass
class Plan:
    """What to run, where, and for how much."""

    version: str
    out: Path
    work: Path
    runs: dict
    budget: float
    claude: Path
    keep_labs: bool = False


def parse_runs(text):
    """`MODEL=N,MODEL=N` as {model: runs per cell}."""
    found = {}
    for part in text.split(","):
        model, _, count = part.strip().partition("=")
        if not model or not count.isdigit() or int(count) < 1:
            raise SystemExit(f"--runs {text!r}: give MODEL=RUNS, comma-separated, each at least 1")
        found[model] = int(count)
    return found


# --- the preflight ------------------------------------------------------------

def _output(argv, env=None):
    """A command's standard output, or None when it isn't there or failed."""
    try:
        done = subprocess.run(argv, capture_output=True, text=True, timeout=60, env=env,
                              check=False)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return done.stdout.strip() if done.returncode == 0 else None


def _pins():
    found = {}
    for line in (GYM_DIR / "k8s" / "versions.env").read_text().splitlines():
        if line and not line.startswith("#") and "=" in line:
            key, _, value = line.partition("=")
            found[key] = value
    return found


def take_quiet_lock():
    """The held lock's file, or None when a gate or a recording holds it."""
    QUIET_LOCK.parent.mkdir(parents=True, exist_ok=True)
    handle = open(QUIET_LOCK, "a", encoding="utf-8")
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        handle.close()
        return None
    return handle


def probe(plan, lock):
    """What `judge` needs to know about this machine. Starts nothing, spends nothing."""
    pins = _pins()
    tar = Path(os.environ.get("GYM_SHOP_IMAGE_TAR", plan.work / "gym-shop" / "gym-shop.tar"))
    commands = (_output(["ps", "-axo", "command="]) or "").splitlines()
    where = plan.out if plan.out.exists() else plan.work
    return {
        "python": sys.version_info[:2],
        "load": os.getloadavg()[0],
        "disk_gib": shutil.disk_usage(where).free / 2**30,
        "busy": busy(commands),
        "lock": lock is not None,
        "image": _output([sys.executable, str(GYM_DIR / "rb-lab" / "push_image.py"),
                          "--digest", str(tar), "linux/arm64"]),
        "pin": pins["GYM_SHOP_IMAGE_DIGEST"],
        "claude": _output([str(plan.claude), "--version"]),
        # Without -w: that the item exists, not what it holds.
        "key": _output(["security", "find-generic-password", "-s", KEYCHAIN_ITEM]) is not None,
        "lima": _output(["limactl", "--version"]),
        "lima_pin": pins["LIMA_VERSION"],
        "changes": _output(["git", "-C", str(REPOSITORY), "status", "--porcelain",
                            "--untracked-files=no"]),
    }


def busy(commands):
    """The builds, test runs and soaks among `ps`'s command lines."""
    return sorted({next(filter(None, match.groups()), "a test binary") for command in commands
                   if (match := BUSY.search(command.split(" -", 1)[0]))})


def settle(look, minutes, sleep=time.sleep, say=print):
    """`look()`'s checks once nothing but SETTLES has failed for `minutes` at
    most: other work ends, or pauses, while this holds the quiet lock."""
    looks = int(minutes * 60 / SETTLE_POLL_SECONDS) + 1
    for number in range(looks):
        if number:
            sleep(SETTLE_POLL_SECONDS)
        checks = look()
        failed = {name for name, passed, _ in checks if not passed}
        if not failed or failed - SETTLES:
            break
        if number == 0 and looks > 1:
            say(f"waiting up to {minutes:g} minutes for: {', '.join(sorted(failed))}")
    return checks


def judge(found):
    """Each check as (name, passed, what was found)."""
    return [
        ("python", tuple(found["python"]) >= (3, 11),
         ".".join(map(str, found["python"])) + ", needs 3.11"),
        ("quiet lock", found["lock"], "free" if found["lock"] else
         f"{QUIET_LOCK} is held: a gate, a soak or a recording is running"),
        ("load", found["load"] < MAX_LOAD, f"{found['load']:.1f}, needs under {MAX_LOAD:g}"),
        ("builds", not found["busy"], ", ".join(found["busy"]) or "none running"),
        ("disk", found["disk_gib"] >= MIN_DISK_GIB,
         f"{found['disk_gib']:.0f} GiB free, needs {MIN_DISK_GIB}"),
        ("lima", found["lima"] is not None and found["lima_pin"] in found["lima"],
         f"{found['lima'] or 'not installed'}, pinned {found['lima_pin']}"),
        ("shop image", found["image"] == found["pin"],
         f"{found['image'] or 'no archive'}, pinned {found['pin']}"),
        ("claude", found["claude"] is not None, found["claude"] or "doesn't run"),
        ("api key", found["key"], f"keychain item {KEYCHAIN_ITEM} "
         + ("is there" if found["key"] else "is missing")),
        ("worktree", found["changes"] == "",
         "clean" if found["changes"] == "" else "has uncommitted changes, so no commit names it"),
    ]


# --- the runs -----------------------------------------------------------------

def read_key():
    done = subprocess.run(["security", "find-generic-password", "-s", KEYCHAIN_ITEM, "-w"],
                          capture_output=True, text=True, check=False)
    if done.returncode != 0 or not done.stdout.strip():
        raise SystemExit(f"no API key in the keychain item {KEYCHAIN_ITEM}")
    return done.stdout.strip()


def execute(argv, env, log, timeout=None):
    """Run one step with its output in `log`; its exit code.

    A step over its limit, or an interrupt, sends SIGINT first, so gym.py's
    own clean-up runs, and kills the step's process group only after that.
    """
    with open(log, "a", encoding="utf-8") as handle:
        process = subprocess.Popen(list(map(str, argv)), env=env, stdout=handle,
                                   stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
                                   cwd=REPOSITORY, start_new_session=True)
        try:
            return process.wait(timeout=timeout)
        except (subprocess.TimeoutExpired, KeyboardInterrupt) as why:
            process.send_signal(signal.SIGINT)
            try:
                process.wait(timeout=300)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
            if isinstance(why, KeyboardInterrupt):
                raise
            return process.returncode or 1


def _key_source(transcript):
    """Which credential the session said it used."""
    try:
        with open(transcript, encoding="utf-8", errors="replace") as stream:
            for line in stream:
                if '"apiKeySource"' in line:
                    return json.loads(line).get("apiKeySource")
    except (OSError, json.JSONDecodeError):
        pass
    return None


class Runner:
    """Carries out a Plan; see the module docstring."""

    def __init__(self, plan, execute=execute, read_key=read_key, say=None):
        self.plan = plan
        self.execute = execute
        self.read_key = read_key
        self.say = say or self._say

    def _say(self, text):
        line = f"{time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} {text}"
        print(line, flush=True)
        with open(self.plan.out / "bench.log", "a", encoding="utf-8") as log:
            log.write(line + "\n")

    @property
    def relish(self):
        return self._rb_home / "bin" / "relish"

    @property
    def _rb_home(self):
        return self.plan.work / f"gym-rb-{self.plan.version}"

    def env(self, **more):
        """A step's environment: this machine's, without another session's settings."""
        kept = {k: v for k, v in os.environ.items()
                if not k.startswith(("CLAUDE", "ANTHROPIC_", "GYM_", "RELIABURGER_"))}
        shop = os.environ.get("GYM_SHOP_IMAGE_TAR",
                              str(self.plan.work / "gym-shop" / "gym-shop.tar"))
        return {**kept, "LIMA_HOME": str(Path.home() / "gym-lima"), "GYM_INSTANCE": "1",
                "GYM_K8S_HOME": str(self.plan.work / "gym-k8s"), "GYM_SHOP_IMAGE_TAR": shop,
                "GYM_RB_HOME": str(self._rb_home), "GYM_RB_RELISH": str(self.relish),
                "GYM_RELIABURGER_VERSION": self.plan.version, **more}

    def _lab(self, platform, action):
        lab = GYM_DIR / ("k8s" if platform == "k8s" else "rb-lab") / "lab.sh"
        self.say(f"{platform} lab: {action}")
        return self.execute([lab, action], self.env(), self._log(f"lab-{platform}"))

    def _log(self, name):
        logs = self.plan.out / "logs"
        logs.mkdir(parents=True, exist_ok=True)
        return logs / f"{name}.log"

    def _gym_run(self, platform, scenario, solver, out, env):
        where = (["--platform", "k8s"] if platform == "k8s" else
                 ["--relish", self.relish, "--bun", self.relish, "--testapp", self.relish])
        return self.execute(
            [sys.executable, GYM_DIR / "gym.py", "run", "--lab", *where, "--scenario", scenario,
             "--solver", solver, "--runs", "1", "--add", "--instance", "1", "--out", out],
            env, self._log(out.name), RUN_LIMIT_SECONDS)

    # What's on disk is the state: nothing else has to survive a stop.

    @staticmethod
    def _runs(out):
        path = out / "results.json"
        return json.loads(path.read_text())["runs"] if path.is_file() else []

    def _cell(self, model, platform, scenario):
        return self.plan.out / "cells" / f"{model.removeprefix('claude-')}-{platform}-{scenario}"

    def _baseline(self, platform):
        return self.plan.out / "baseline" / f"scripted-{platform}-{BASELINE_SCENARIO}"

    def _confirmed(self, platform):
        """Whether the platform's last baseline was confirmed."""
        runs = self._runs(self._baseline(platform))
        return bool(runs) and (runs[-1].get("score") or {}).get("verdict") == "confirmed"

    def spent(self):
        """What the sessions so far cost, one with no whole figure at its cap."""
        cap, total = float(SESSION_CAP_USD), 0.0
        for prompt in (self.plan.out / "cells").glob("*/*/run-*/prompt.md"):
            try:
                meta = json.loads((prompt.parent / "solver-meta.json").read_text())
            except (OSError, json.JSONDecodeError):
                meta = {}
            cost = meta.get("cost_usd")
            whole = isinstance(cost, (int, float)) and not meta.get("cost_is_floor")
            total += cost if whole else max(cap, cost or 0)
        return total

    def order(self):
        """Every session wanted, as (round, model, platform, scenario)."""
        for number in range(max(self.plan.runs.values())):
            platforms = PLATFORMS if number % 2 == 0 else PLATFORMS[::-1]
            for model, wanted in self.plan.runs.items():
                if number < wanted:
                    for scenario in SCENARIOS:
                        for platform in platforms:
                            yield number, model, platform, scenario

    def _claim_out(self):
        """Refuse a directory that holds another plan's runs, and pin the client."""
        self.plan.out.mkdir(parents=True, exist_ok=True)
        manifest = self.plan.out / "manifest.json"
        if manifest.is_file():
            before = json.loads(manifest.read_text())
            if before["version"] != self.plan.version:
                raise SystemExit(f"{self.plan.out} holds runs on {before['version']}: "
                                 "name another --out")
        else:
            before = {"version": self.plan.version, "commits": [], "pins": _pins()}
            before["pins"].pop("RELIABURGER_VERSION", None)
        # Claude Code deletes old versions of itself: every session runs this copy.
        client = self.plan.out / "bin" / "claude"
        if not client.exists():
            client.parent.mkdir(exist_ok=True)
            shutil.copy2(self.plan.claude, client)
            before["claude"] = _output([str(client), "--version"])
        commit = _output(["git", "-C", str(REPOSITORY), "rev-parse", "HEAD"])
        if commit not in before["commits"]:
            before["commits"].append(commit)
        before.update(runs=self.plan.runs, budget_usd=self.plan.budget, effort=EFFORT,
                      session_cap_usd=float(SESSION_CAP_USD),
                      session_timeout_seconds=int(SESSION_TIMEOUT_SECONDS))
        manifest.write_text(json.dumps(before, indent=2) + "\n")
        return client

    def _prepare(self):
        """The tools, the labs and the baselines; 0, or why it stopped."""
        for action in ("tools", "create"):
            for platform in PLATFORMS:
                done = self.plan.out / f".lab-{platform}-{action}"
                if done.exists():
                    continue
                if self._lab(platform, action) != 0:
                    self.say(f"{action} failed: see {self._log(f'lab-{platform}')}")
                    return FAILED
                done.touch()
        for platform in PLATFORMS:
            if self._confirmed(platform):
                continue
            self.say(f"scripted baseline: {platform} {BASELINE_SCENARIO}")
            out = self._baseline(platform)
            self._gym_run(platform, BASELINE_SCENARIO, "scripted", out, self.env())
            runs = self._runs(out)
            last = runs[-1] if runs else {"error": "gym.py wrote no result"}
            score = last.get("score") or {}
            later = (score.get("reported") or {}).get("later_check")
            self.say(f"  {score.get('verdict') or last.get('error')}; later check {later}")
            if not self._confirmed(platform):
                self.say("the baseline isn't confirmed: fix that first; the labs stay up")
                return BASELINE_FAILED
        return 0

    def _sessions(self, client):
        """The model sessions; 0 when every one wanted has a score."""
        key, errors = self.read_key(), 0
        for number, model, platform, scenario in self.order():
            out = self._cell(model, platform, scenario)
            while sum("score" in run for run in self._runs(out)) <= number:
                if (self.plan.out / "stop").exists():
                    self.say("stop file: stopping")
                    return STOPPED
                spent = self.spent()
                if spent + float(SESSION_CAP_USD) > self.plan.budget:
                    self.say(f"${spent:.2f} spent: another session could pass the "
                             f"${self.plan.budget:g} budget")
                    return BUDGET_REACHED
                self.say(f"round {number + 1}: {model} {platform} {scenario} (${spent:.2f} spent)")
                before = len(self._runs(out))
                self._gym_run(platform, scenario, "command:scripts/gym/claude_code.py", out,
                              self.env(ANTHROPIC_API_KEY=key, GYM_CLAUDE=str(client),
                                       GYM_CLAUDE_MODEL=model, GYM_CLAUDE_EFFORT=EFFORT,
                                       GYM_CLAUDE_BUDGET_USD=SESSION_CAP_USD,
                                       GYM_CLAUDE_TIMEOUT=SESSION_TIMEOUT_SECONDS,
                                       DISABLE_AUTOUPDATER="1"))
                runs = self._runs(out)
                last = runs[-1] if len(runs) > before else {"error": "gym.py wrote no result"}
                self.say(f"  {(last.get('score') or {}).get('verdict') or last.get('error')}")
                source = _key_source(out / scenario / last.get("run", "") / "solver.stdout")
                if source not in (None, "ANTHROPIC_API_KEY"):
                    self.say(f"the session used the credential {source!r}, not the gym's key")
                    return STOPPED
                errors = 0 if "score" in last else errors + 1
                if errors == 2:
                    self.say("two harness errors in a row: stopping")
                    return STOPPED
        return 0

    def _compare(self):
        cells = sorted(p.parent for p in (self.plan.out / "cells").glob("*/results.json"))
        if cells:
            self.execute([sys.executable, GYM_DIR / "gym.py", "compare",
                          "--out", self.plan.out / "comparison.md",
                          "--summary-json", self.plan.out / "summary.json", *cells],
                         self.env(), self._log("compare"))
            self.say(f"comparison in {self.plan.out / 'comparison.md'}, "
                     f"${self.spent():.2f} spent")

    def delete_labs(self):
        for platform in PLATFORMS:
            self._lab(platform, "delete")
            (self.plan.out / f".lab-{platform}-create").unlink(missing_ok=True)

    def run(self, baseline_only=False):
        """Everything (or up to the baselines); 0 or one of the exit codes above."""
        client = self._claim_out()
        code = self._prepare()
        if code or baseline_only:
            return code
        code = self._sessions(client)
        self._compare()
        # After an error, the labs stay to be looked into; the same command
        # goes on with them.
        if not self.plan.keep_labs and code in (0, BUDGET_REACHED):
            self.delete_labs()
        return code


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("command", choices=("check", "baseline", "run", "delete-labs"))
    parser.add_argument("--version", required=True, help="the published release, such as 0.4.2")
    parser.add_argument("--out", required=True, type=Path,
                        help="the results' directory; the same one again resumes")
    parser.add_argument("--runs", default=DEFAULT_RUNS, metavar="MODEL=N,...",
                        help=f"runs per cell for each model (default {DEFAULT_RUNS})")
    parser.add_argument("--budget-usd", type=float, default=DEFAULT_BUDGET_USD,
                        help=f"the most every session together may cost (default "
                             f"{DEFAULT_BUDGET_USD:g})")
    parser.add_argument("--claude", type=Path, default=None,
                        help="the claude binary to pin (default: the one on PATH)")
    parser.add_argument("--work", type=Path, default=Path.home() / "github" / "rb-wt",
                        help="holds gym-shop/, gym-k8s/ and gym-rb-VERSION/ (default %(default)s)")
    parser.add_argument("--wait-minutes", type=float, default=60, metavar="N",
                        help="how long to wait, holding the quiet lock, for builds to end and "
                             "the load to drop (default 60)")
    parser.add_argument("--keep-labs", action="store_true", help="leave the labs' VMs at the end")
    args = parser.parse_args(argv)
    version = args.version.removeprefix("v")
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        parser.error("--version takes a release such as 0.4.2")
    claude = args.claude or Path(shutil.which("claude") or "claude")
    plan = Plan(version, args.out.resolve(), args.work.resolve(), parse_runs(args.runs),
                args.budget_usd, claude.resolve(), args.keep_labs)
    if args.command == "delete-labs":
        plan.out.mkdir(parents=True, exist_ok=True)
        Runner(plan).delete_labs()
        return 0

    lock = take_quiet_lock()
    wait = 0 if args.command == "check" else args.wait_minutes
    checks = settle(lambda: judge(probe(plan, lock)), wait)
    for name, passed, detail in checks:
        print(f"{'ok  ' if passed else 'FAIL'} {name}: {detail}")
    sessions = sum(1 for _ in Runner(plan).order())
    print(f"plan: v{version}, {sessions} sessions ({args.runs} per cell), at most "
          f"${min(plan.budget, sessions * float(SESSION_CAP_USD)):.2f}, results in {plan.out}")
    if not all(passed for _, passed, _ in checks):
        return FAILED
    if args.command == "check":
        return 0
    # A plain kill ends it the way Ctrl-C does, the running step cleaned up.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    # Keeps the Mac awake for as long as this process lives.
    if shutil.which("caffeinate"):
        subprocess.Popen(["caffeinate", "-ims", "-w", str(os.getpid())])
    return Runner(plan).run(baseline_only=args.command == "baseline")


if __name__ == "__main__":
    sys.exit(main())
