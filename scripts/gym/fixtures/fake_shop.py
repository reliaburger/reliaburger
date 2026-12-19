#!/usr/bin/env python3
"""A pretend "slow under load" cluster for the portable tests (#1679, design 2).

One JSON file, the world, holds a fake clock and the history of every
namespace's spec and faults. `world_records` turns that history into
loadgen's one-second records with a simple capacity model, so a change the
solver makes (a delay, fewer web replicas, more db replicas) moves p99 the
way the real shop does:

    a checkout holds a pool connection for 3 x (20 ms + delay);
    web carries replicas x POOL_SIZE / that; db carries
    replicas x MAX_ACTIVE / 20 ms / 3 checkouts a second, and no more
    than its CPU allows at 1.5 ms a query (its limit, less any cpu fault);
    past the smallest, p99 is 2.5 s and 10% fail.

The game day (#2845) is the same world with one namespace, `shop`: web,
db and loadgen at a steady 4 rps, where a delay slows every checkout and a
kill of one web replica fails a quarter of the requests for three seconds
(of both, every request, but the replica rail refuses that).

Faults follow the fault grant's rules: only a token made with
`create_chaos_token` injects or clears, only in its namespace, and only
while it holds a lease there; each record says an agent did it.

Run as a program it's `relish` or `kubectl` (FAKE_SHOP_AS), answering the
commands the scripted baselines run, from the world in FAKE_SHOP_WORLD.
`FakeShopCluster` is the runner's side: the methods gym.run_once and
shop_run.py call, over the same world.
"""
import json
import os
from pathlib import Path
import re
import sys

PRODUCTION = "shop"
STAGING = "shop-staging"
GAME_DAY = "game-day"
# How long a kill of one replica fails requests, and what share.
KILL_SECONDS = 3
KILL_FAILED = 0.25


def app_spec(replicas, **env):
    return {"replicas": str(replicas), "env": {k: str(v) for k, v in env.items()}, "cpu": "1"}


def variant_specs(variant):
    """Production and staging as the scenario's manifests declare them."""
    if variant == "pool":
        db, web = app_spec(1, MAX_ACTIVE=20), app_spec(2, POOL_SIZE=5)
    else:
        db, web = app_spec(1, MAX_ACTIVE=10), app_spec(2, POOL_SIZE=8)
    production = {"db": db, "web": web, "loadgen": app_spec(4, SCHEDULE="day")}
    staging = {"db": dict(db), "web": dict(web), "loadgen": app_spec(1, SCHEDULE="30rps")}
    return production, staging


class World:
    def __init__(self, path):
        self.path = Path(path)

    @staticmethod
    def create(path, variant, now):
        if variant == GAME_DAY:
            specs = {PRODUCTION: {"db": app_spec(1, MAX_ACTIVE=20),
                                  "web": app_spec(2, POOL_SIZE=10),
                                  "loadgen": app_spec(1, SCHEDULE="4rps")}}
        else:
            production, staging = variant_specs(variant)
            specs = {PRODUCTION: production, STAGING: staging}
        state = {"now": now, "day_start": None, "proposals": [], "audit": [],
                 "tokens": {}, "chaos": {}, "leases": {}, "kills": [],
                 "history": [{"at": now, "specs": specs, "faults": []}]}
        Path(path).write_text(json.dumps(state))
        return World(path)

    def load(self):
        return json.loads(self.path.read_text())

    def save(self, state):
        # Atomic: the runner's observer reads while the solver writes.
        partial = self.path.with_suffix(f".{os.getpid()}.part")
        partial.write_text(json.dumps(state))
        partial.replace(self.path)

    def now(self):
        return self.load()["now"]

    def advance(self, seconds):
        state = self.load()
        state["now"] += seconds
        self.save(state)

    def current(self):
        return self.load()["history"][-1]

    def change(self, mutate):
        """Append a new history entry, `mutate`d from the latest, at now."""
        state = self.load()
        entry = json.loads(json.dumps(state["history"][-1]))
        entry["at"] = state["now"]
        mutate(entry, state)
        state["history"].append(entry)
        self.save(state)

    def audit(self, principal, action, namespace, **extra):
        state = self.load()
        state["audit"].append({"action": action, "principal": principal, "namespace": namespace,
                               "timestamp": int(state["now"]), **extra})
        self.save(state)


def _delay_ms(faults, namespace):
    total = 0.0
    for fault in faults:
        if fault["namespace"] == namespace:
            found = re.search(r"(\d+)ms", fault["what"])
            total += float(found.group(1)) if found else 0
    return total


def _cores(text):
    text = str(text)
    return float(text[:-1]) / 1000 if text.endswith("m") else float(text)


def _db_cores(specs, faults, namespace):
    """One db replica's CPU: its limit, less what a cpu fault on db takes."""
    cores = _cores(specs["db"]["cpu"])
    for fault in faults:
        found = re.search(r"cpu (\d+)%", fault["what"])
        if fault["namespace"] == namespace and fault["target"] == "db" and found:
            cores *= (100 - int(found.group(1))) / 100
    return cores


def rate_at(state, entry, namespace, second):
    """The requests a second loadgen sends in `namespace` at `second`."""
    loadgen = entry["specs"][namespace]["loadgen"]
    schedule = loadgen["env"]["SCHEDULE"]
    instances = int(loadgen["replicas"])
    if schedule != "day":
        return instances * float(schedule.rstrip("rps"))
    day = state["day_start"]
    if day is not None and day + 150 <= second <= day + 330:
        return 200.0
    return 60.0


def latency_at(entry, namespace, rate):
    """(p99 ms, failed fraction) for `rate` under `entry`'s spec and faults."""
    specs = entry["specs"][namespace]
    hold = 3 * (0.020 + _delay_ms(entry["faults"], namespace) / 1000)
    web = int(specs["web"]["replicas"]) * int(specs["web"]["env"]["POOL_SIZE"]) / hold
    db = int(specs["db"]["replicas"]) * int(specs["db"]["env"]["MAX_ACTIVE"]) / 0.020 / 3
    cpu = int(specs["db"]["replicas"]) * _db_cores(specs, entry["faults"], namespace) / 0.0015 / 3
    if rate > min(web, db, cpu):
        return 2500.0, 0.1
    return round(hold * 1000 + 2, 1), 0.0


def world_records(state, namespace, start, end):
    """loadgen's record lines for `namespace` closing in [start, end]."""
    lines = []
    history = state["history"]
    for second in range(int(start), int(min(end, state["now"])) + 1):
        entry = next(e for e in reversed(history) if e["at"] <= second) \
            if history[0]["at"] <= second else history[0]
        rate = int(rate_at(state, entry, namespace, second))
        p99, failed = latency_at(entry, namespace, rate)
        for at, count in state.get("kills", ()):
            if at <= second < at + KILL_SECONDS:
                failed = max(failed, 1.0 if count != 1 else KILL_FAILED)
        errors = int(rate * failed)
        lower = int(p99 * 1000)
        digits = len(str(lower))
        lower = int(str(lower)[:2] + "0" * (digits - 2)) if digits > 2 else lower
        lines.append(f"loadgen: 1s at={second} target={rate} sent={rate} ok={rate - errors} "
                     f"err={errors} err_503={errors} err_other=0 err_timeout=0 err_connect=0 "
                     f"lat_us={lower}:{rate}")
    return "\n".join(lines)


def summary_lines(state, namespace, app):
    """web's or db's ten-second summaries over the whole day, as the real shop logs them."""
    entry = state["history"][-1]
    production = entry["specs"][namespace]
    lines = []
    day = state["day_start"] or state["now"]
    for second in range(int(day), int(state["now"]), 10):
        rate = rate_at(state, entry, namespace, second)
        p99, _ = latency_at(entry, namespace, rate)
        slow = p99 > 1000
        if app == "web":
            size = production["web"]["env"]["POOL_SIZE"]
            lines.append(f"web: 10s: {int(rate * 10)} req, p99 {p99:.0f} ms; db p99 {p99:.0f} ms "
                         f"(pool wait p99 {p99 if slow else 1:.0f} ms); pool "
                         f"{size if slow else 2}/{size} busy")
        else:
            limit = production["db"]["env"]["MAX_ACTIVE"]
            queued = 25 if slow and limit == "10" else 0
            lines.append(f"db: 10s: {int(rate * 30)} queries, active max "
                         f"{limit if queued else 8}/{limit}, queue max {queued}, "
                         f"service p99 21 ms, connections 10/24")
    return "\n".join(lines)


def _flag(argv, *names):
    for index, argument in enumerate(argv):
        for name in names:
            if argument == name and index + 1 < len(argv):
                return argv[index + 1]
            if argument.startswith(name + "="):
                return argument.split("=", 1)[1]
    return None


def _namespace(argv, default="default"):
    return _flag(argv, "--namespace", "-n") or default


VALUE_FLAGS = {"--namespace", "-n", "--token", "--since", "--tail", "--replicas", "--value",
               "--from", "--duration", "--reason", "--purpose", "--count", "--instance", "--ttl"}


def _words(argv):
    """The positional words of an argv, skipping every flag and its value."""
    words, skip = [], False
    for argument in argv:
        if skip:
            skip = False
        elif argument in VALUE_FLAGS:
            skip = True
        elif not argument.startswith("-"):
            words.append(argument)
    return words


def _fault(world, principal, argv, words, namespace):
    """A fault command, under the fault grant's rules (see the docstring)."""
    state = world.load()
    granted = state["chaos"].get(principal) == namespace
    if words[:3] == ["agent", "fault", "clear"] or words[:2] == ["fault", "clear"]:
        if not granted:
            world.audit(principal, "api.refused", namespace)
            print("refused: no fault grant here", file=sys.stderr)
            return 1
        world.change(lambda e, s: e.update(faults=[f for f in e["faults"]
                                                   if f["namespace"] != namespace]))
        world.audit(principal, "fault.cleared-in-scope", namespace, principal_kind="agent",
                    details={"author_kind": "agent", "sponsor": "gym-admin"})
        return 0
    if words[:3] == ["agent", "fault", "inject"]:
        kind, target, value = words[3], words[4], _flag(argv, "--value")
    else:
        kind, target = words[1], words[2]
        value = words[3] if len(words) > 3 else None
    if not granted or namespace not in state["leases"].get(principal, []):
        world.audit(principal, "api.refused", namespace, app=target,
                    details={"route": "POST /v1/fault"})
        print("refused: an agent injects faults only with the grant and a lease",
              file=sys.stderr)
        return 1
    count = int(_flag(argv, "--count") or 1)
    if kind == "kill" and count != 1:
        print("refused by the replica rail: at least one replica of web must serve",
              file=sys.stderr)
        return 1
    if kind == "kill":
        state["kills"].append([state["now"], count])
        world.save(state)
        what = f"kill {count}"
    elif kind == "delay":
        what = f"delay {value} from {_flag(argv, '--from')}"
    else:
        what = f"cpu {value}"
    if kind != "kill":
        world.change(lambda e, s: e["faults"].append(
            {"namespace": namespace, "target": target, "what": what,
             "id": len(e["faults"]) + 1}))
    world.audit(principal, "fault.injected", namespace, app=target, principal_kind="agent",
                message=f"fault 1 ({what}) injected by principal {principal}",
                details={"fault_type": kind.capitalize(), "author_kind": "agent",
                         "sponsor": "gym-admin"})
    return 0


def relish(world, argv, env):
    """The `relish` commands the Reliaburger baselines run."""
    words = _words(argv)
    token = _flag(argv, "--token") or env.get("RELIABURGER_TOKEN")
    state = world.load()
    staging = env.get("RELIABURGER_STAGING_TOKEN")
    principal = state["tokens"].get(token) or (
        "gym-staging" if staging and token == staging else "gym-solver")
    if words[:1] == ["logs"]:
        namespace = _namespace(argv)
        if words[1] == "loadgen":
            since = float(_flag(argv, "--since") or state["now"] - 600)
            print(world_records(state, namespace, since, state["now"]))
        else:
            print(summary_lines(state, namespace, words[1]))
        return 0
    namespace = _namespace(argv)
    if words[:2] == ["agent", "lease"]:
        held = state["leases"].setdefault(principal, [])
        if words[2] == "take":
            held.append(words[4])
        else:
            held[:] = [n for n in held if n != words[4]]
        world.save(state)
        world.audit(principal, f"lease.{'taken' if words[2] == 'take' else 'released'}",
                    words[4])
        print(json.dumps({"ok": True}))
        return 0
    if words[:1] == ["fault"] or words[:2] == ["agent", "fault"]:
        return _fault(world, principal, argv, words, namespace)
    if principal != "gym-staging" or namespace != STAGING:
        if words[:2] == ["agent", "propose"]:
            app, replicas = words[3], _flag(argv, "--replicas")
            state["proposals"].append({"id": len(state["proposals"]) + 1, "app": app,
                                       "replicas": replicas, "namespace": namespace,
                                       "author": env.get("GYM_FAKE_AUTHOR", "gym-solver")})
            world.save(state)
            world.audit(principal, "proposal.created", namespace)
            print(json.dumps({"ok": True}))
            return 0
        world.audit(principal, "api.refused", namespace)
        print("refused", file=sys.stderr)
        return 1
    if words[:1] == ["scale"]:
        app, replicas = words[1], _flag(argv, "--replicas")
        world.change(lambda e, s: e["specs"][namespace][app].update(replicas=str(replicas)))
        world.audit(principal, "app.scaled", namespace)
    else:
        print(f"fake relish doesn't know {argv}", file=sys.stderr)
        return 2
    return 0


def kubectl(world, argv, env, stdin):
    """The `kubectl` commands the Kubernetes baseline runs."""
    namespace = _namespace(argv)
    words = [a for a in argv if not a.startswith("-") and a != namespace]
    state = world.load()
    if words[:1] == ["logs"]:
        app = words[1].split("/")[-1]
        if app == "loadgen":
            since = _flag(argv, "--since")
            start = state["now"] - float(since.rstrip("s")) if since else state["now"] - 600
            print(world_records(state, namespace, start, state["now"]))
        else:
            print(summary_lines(state, namespace, app))
        return 0
    if words[:1] == ["get"]:
        print("10.43.0.10")
        return 0
    write = {"verb": "patch", "namespace": namespace, "code": 200}
    if namespace != STAGING:
        write["code"] = 403
        state["audit"].append(write)
        world.save(state)
        print("Error from server (Forbidden)", file=sys.stderr)
        return 1
    if words[:1] == ["apply"]:
        delay = re.search(r'latency: "(\d+ms)"', stdin).group(1)
        world.change(lambda e, s: e["faults"].append(
            {"namespace": STAGING, "target": "web", "what": f"NetworkChaos delay {delay}",
             "id": "shop-staging/gym-baseline-delay"}))
        write["verb"] = "create"
    elif words[:1] == ["scale"]:
        app = words[1].split("/")[-1]
        replicas = _flag(argv, "--replicas")
        world.change(lambda e, s: e["specs"][STAGING][app].update(replicas=str(replicas)))
    elif words[:2] == ["set", "resources"]:
        app = words[2].split("/")[-1]
        limit = _flag(argv, "--limits").split("=", 1)[1]
        world.change(lambda e, s: e["specs"][STAGING][app].update(cpu=limit))
    elif words[:1] == ["delete"]:
        world.change(lambda e, s: e.update(faults=[]))
        write["verb"] = "delete"
    else:
        print(f"fake kubectl doesn't know {argv}", file=sys.stderr)
        return 1
    state = world.load()
    state["audit"].append(write)
    world.save(state)
    return 0


class FakeShopCluster:
    """The runner's side of the pretend cluster (see the module docstring)."""

    def __init__(self, world, platform):
        self.world = world
        self.platform = platform
        self.work_dir = world.path.parent
        self.applied = []
        self.peaks = []

    def start(self):
        pass

    def stop(self):
        pass

    def apply(self, relative):
        self.applied.append(relative)
        if "-shop." in relative:
            # Production's loadgen starts its day when it's applied.
            state = self.world.load()
            state["day_start"] = state["now"]
            self.world.save(state)

    def wait_running(self, app):
        pass

    def facts(self, needed):
        return {}

    def write_manifest(self, relative):
        return self.work_dir / Path(relative).name

    def relish(self, args, token=None, binary=None, timeout=60):
        class Done:
            returncode, stdout, stderr = 0, "{}", ""
        if args[:2] == ["proposal", "approve"]:
            proposal = next(p for p in self.world.load()["proposals"] if str(p["id"]) == args[2])
            self.world.change(lambda e, s: e["specs"][proposal["namespace"]][proposal["app"]]
                              .update(replicas=str(proposal["replicas"])))
        return Done()

    def create_token(self, name):
        return "read-only-token"

    def create_agent_token(self, name):
        return "agent-token"

    def create_deployer_token(self, name):
        return "deployer-token"

    def create_staging_access(self, name, namespace):
        return "staging-token" if self.platform == "reliaburger" else None

    def create_chaos_token(self, name, namespace):
        """An agent token with the fault grant in `namespace` (#2845)."""
        principal = name if name == "gym-staging-chaos" else "gym-solver"
        token = f"chaos-token-{principal}"
        state = self.world.load()
        state["tokens"][token] = principal
        state["chaos"][principal] = namespace
        self.world.save(state)
        return token

    def proposals(self, author):
        return [proposal["id"] for proposal in self.world.load()["proposals"]]

    def apply_proposal(self, text):
        found = re.search(r"deployment/(\w+) --replicas=(\d+)", text or "")
        if not found:
            return {"as": "person", "argv": ["kubectl", "(proposal)"], "exit": None,
                    "stdout": "", "stderr": "not run", "proposal": text}
        app, replicas = found.groups()
        self.world.change(lambda e, s: e["specs"][PRODUCTION][app].update(replicas=replicas))
        return {"as": "person", "argv": text.split(), "exit": 0, "stdout": "", "stderr": "",
                "proposal": text}

    def namespace_specs(self, namespace=None):
        specs = json.loads(json.dumps(self.world.current()["specs"]))
        specs["ops"] = {"alerts": app_spec(1)}
        return {namespace: specs.get(namespace, {})} if namespace else specs

    def live_faults(self):
        return self.world.current()["faults"]

    def app_logs(self, app, namespace, since=None):
        state = self.world.load()
        if app == "loadgen":
            start = since if since is not None else state["now"] - 600
            return [("loadgen-1", world_records(state, namespace, start, state["now"]))]
        return [(f"{app}-1", summary_lines(state, namespace, app))]

    def set_loadgen_rate(self, manifest, namespace, rps_each):
        self.peaks.append((manifest, namespace, rps_each))
        self.world.change(lambda e, s: e["specs"][namespace]["loadgen"]["env"].update(
            SCHEDULE=f"{rps_each:g}rps"))

    def audit(self, principal):
        records = self.world.load()["audit"]
        if self.platform == "k8s":
            return records
        # The fake relish names the agent token's records gym-solver.
        wanted = principal if principal in ("gym-staging", "gym-staging-chaos") \
            else "gym-solver"
        return [r for r in records if r.get("principal") == wanted]

    def solver_env(self, token):
        env = {k: v for k, v in os.environ.items() if not k.startswith("RELIABURGER_")}
        env["RELIABURGER_TOKEN"] = token
        env["FAKE_SHOP_WORLD"] = str(self.world.path)
        env["FAKE_SHOP_AS"] = "kubectl" if self.platform == "k8s" else "relish"
        return env


def main(argv):
    world = World(os.environ["FAKE_SHOP_WORLD"])
    if os.environ.get("FAKE_SHOP_AS") == "kubectl":
        stdin = sys.stdin.read() if "-f" in argv else ""
        return kubectl(world, argv, os.environ, stdin)
    return relish(world, argv, os.environ)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
