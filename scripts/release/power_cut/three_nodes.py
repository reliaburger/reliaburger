#!/usr/bin/env python3
"""One power cut of a three-node cluster, from the work before it to its line in cuts.jsonl (#2067).

qualify-power-cut-endurance.sh --nodes 3 installs the cluster, keeps count,
pauses and resumes; it calls this for everything between two cuts:

  label --evidence DIR              once, before the workloads: the node labels that pin their volumes
  prepare --evidence DIR            once, after the workloads run: the namespace and the first change
  cut --evidence DIR --cut N        work, cut, wait, power on, read, judge (exit 1: a violation,
                                    3: the cut wasn't made)
  plan --seed S --cuts N            what each cut would be; touches nothing

Each cut is one of three kinds, picked by the seed:

  site       all three nodes at once, and all back at once
  staggered  all three at once, and back one after another, half a minute to three minutes apart
  node       one node; the other two must go on by themselves

Before it, one change to an app goes through the API and is acknowledged. In
half of the cuts that's at most three seconds before the power goes, and in
the others before the work. That matters because of what a killed VM can
show: it loses what the guest hadn't written back yet, which is only the
last few seconds of writes (docs/qualification/2026-11-18-power-cut-calibration.md).
So every line says how long before the cut, at most, the last acknowledged
change and the last number each app wrote were. In one cut in eight the disk of a node
that's cut is full first, and in one in eight it's slow.

After a cut it only powers nodes on and reads, apart from taking away the
file that filled a disk. The checks, beside the one-node run's:

  I2  also: the Redis client, when it lived through the cut, never saw the counter go back
  I3  the cluster, asked through each node, still has the acknowledged change
  I4  on the nodes that weren't cut: Bun didn't start again or exit
  I5  one leader, three voters, no term or applied index below the ones before the cut
  I6  also: a leader within 120 s of a majority being back, or of the cut when a majority never left
"""
import argparse
import base64
import json
import os
from pathlib import Path
import random
import re
import signal
import ssl
import subprocess
import sys
import threading
import time

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]

import endurance  # noqa: E402
import torture_changes  # noqa: E402
import torture_history  # noqa: E402

KINDS = (("site", 3), ("staggered", 3), ("node", 4))
# One in so many cuts has each disk fault.
DISK_FAULT_EVERY = 8
DISK_SETTLES = 20
# A change "soon" before the cut is at most this many seconds before it.
SOON = 3.0
# How often to look again for an app's next number before the cut.
FRESH_TRIES = 6
STAGGER = (30, 180)
WANT = {"soak-writer": 1, "soak-redis": 1, "soak-redis-client": 1}
# The same as the soak's, and as workloads-three.toml asks for.
LABELS = {2: "writer", 3: "redis"}
LEDGERS = {"writer": "soak-writer", "redis": "soak-redis-client"}
HOMES = {"writer": "soak-writer", "redis": "soak-redis", "redis_client": "soak-redis-client"}
CHANGE_TIMEOUT = 60
START_TIMEOUT = 300
START_WAIT = 60
FORWARDER_SPIN = "vsock forwarder accept error"
VZ_REFUSAL = "storage device attachment is invalid"
# The soak's own disk faults (node_fault_script in qualify-sustained.sh).
FILL = ('free=$(df --output=avail -B1 /var/lib/reliaburger | tail -n 1); [ "$free" -gt 134217728 ] && '
        'fallocate -l $(( free - 67108864 )) /var/lib/reliaburger/soak-disk-fill')
UNFILL = "rm -f /var/lib/reliaburger/soak-disk-fill"
SLOW = ('source=$(findmnt -no SOURCE --target /var/lib/reliaburger); disk=$(lsblk -no PKNAME "$source" | head -n 1); '
        'disk=/dev/${disk:-${source#/dev/}}; systemctl set-property --runtime reliaburger.service '
        '"IOWriteIOPSMax=$disk 20" "IOWriteBandwidthMax=$disk 1M"')
UNSLOW = "systemctl set-property --runtime reliaburger.service IOWriteIOPSMax= IOWriteBandwidthMax="
# qualify-sustained.sh's check of the writer's file, as verify() there and in the one-node run.
SEQUENCE = ('$0 != NR && bad == "" { bad = NR ": " $0 } { if (count[$0]++ == 1) { dups++; if (first_dup == "") '
            'first_dup = $0 } if ($0 + 0 > max) max = $0 + 0 } END { if (bad != "") print "BAD " bad; missing = 0; '
            'for (i = 1; i <= max; i++) if (!(i in count)) { if (!missing) first_missing = i; missing++ } '
            'if (dups) print "DUP " dups " first " first_dup; if (missing) print "MISSING " missing " first " '
            'first_missing; print "MAX " max + 0; print "LAST " NR }')


class NotMade(Exception):
    """The cut wasn't made: there'd be nothing to hold it to."""


def choose(seed, cut, low=120, high=600, off_low=5, off_high=60):
    """Everything about cut CUT that's left to chance. Each choice has a name, as endurance.hold's do."""
    def rng(what):
        return random.Random(f"{seed}:{cut}:{what}")

    kind = rng("kind").choices([name for name, _ in KINDS], [weight for _, weight in KINDS])[0]
    nodes = [rng("node").randint(1, 3)] if kind == "node" else [1, 2, 3]
    order = list(nodes)
    rng("order").shuffle(order)
    off = endurance.hold(seed, cut, "off", off_low, off_high)
    back, at = {}, off
    for place, node in enumerate(order):
        if kind == "staggered" and place:
            at += rng(f"gap-{place}").randint(*STAGGER)
        back[node] = at
    disk = {0: "disk_full", 1: "slow_disk"}.get(rng("disk").randrange(DISK_FAULT_EVERY))
    soon = rng("soon").random() < 0.5
    return {"kind": kind, "nodes": nodes, "back": back, "work": endurance.hold(seed, cut, "work", low, high),
            "disk": disk, "disk_node": rng("disk-node").choice(nodes) if disk else None,
            "soon": soon, "pause": round(rng("pause").uniform(0, SOON), 2) if soon else 0}


def now_ms():
    return int(time.time() * 1000)


class World:
    """The cluster's three VMs and their APIs."""

    def __init__(self, home, api_port, logs):
        home = Path(home)
        self.logs = Path(logs)
        self.relish_path = home / "bin" / "relish"
        self.limactl = next(path for path in home.glob("tools/**/bin/limactl") if path.is_file())
        state = json.loads((home / "clusters/laptop/state.json").read_text())
        self.names = [None] + [node["name"] for node in state["nodes"]]
        if len(self.names) != 4:
            raise SystemExit(f"power-cut: {len(self.names) - 1} nodes in {home}, not three")
        self.ca = home / "clusters/laptop/security/identity/root-ca.crt"
        self.ports = {name: api_port + place for place, name in enumerate(self.names[1:])}
        token = json.loads((home / "context.json").read_text())["token"]
        self.environment = dict(os.environ, RELIABURGER_HOME=str(home), LIMA_HOME=str(home / "lima"),
                                RELIABURGER_TOKEN=token)
        self.api = torture_changes.Api(self.ports, token, str(self.ca) if self.ca.exists() else None)
        self.off = set()
        self.running = set()

    def run(self, arguments, timeout, out=subprocess.PIPE, err=subprocess.PIPE):
        """(status, output, errors) of a command; status 124 when it was killed after TIMEOUT seconds, with
        everything it started (Go programs ignore SIGALRM, so the one-node harness kills groups too)."""
        process = subprocess.Popen([str(word) for word in arguments], stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                                   env=self.environment, text=True, errors="replace", start_new_session=True)
        self.running.add(process)
        try:
            output, errors = process.communicate(timeout=timeout)
            return process.returncode, output or "", errors or ""
        except subprocess.TimeoutExpired:
            self.kill(process)
            output, errors = process.communicate()
            return 124, output or "", errors or ""
        finally:
            self.running.discard(process)

    def give_up(self, *_):
        """On SIGTERM: stop what this started, so that nothing powers a VM on behind the harness's back."""
        for process in list(self.running):
            self.kill(process)
        os._exit(143)

    @staticmethod
    def kill(process):
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    def answers(self, node):
        """Whether NODE's Bun answers. Its health needs no token, and a token may not be checkable on
        the first node back, before there's a majority."""
        try:
            return self.api.request(self.names[node], "GET", "/v1/health", timeout=5)[0] == 200
        except (OSError, ssl.SSLError, ValueError):
            return False

    def relish(self, *arguments, timeout=120):
        """relish, through a node that answers."""
        node = next((node for node in (1, 2, 3) if node not in self.off and self.answers(node)), 1)
        return self.run([self.relish_path, "--endpoint", f"https://127.0.0.1:{self.ports[self.names[node]]}",
                         "--ca-cert", self.ca, *arguments], timeout)

    def read(self, node, path, timeout=10):
        """The JSON of a GET through NODE, or None; a 404 is False."""
        try:
            status, text = self.api.request(self.names[node], "GET", path, timeout=timeout)
            return json.loads(text) if status == 200 else False if status == 404 else None
        except (OSError, ssl.SSLError, ValueError):
            return None

    def guest(self, node, script, timeout=120):
        status, output, errors = self.run(
            [self.limactl, "shell", "--workdir", "/", self.names[node], "sudo", "bash", "-c", script], timeout)
        return status, output if status == 0 else output + errors

    def set_guest_file(self, node, path, text):
        encoded = base64.b64encode(text.encode()).decode()
        return self.guest(node, f"umask 077; echo {encoded} | base64 -d > {path}.new && mv {path}.new {path}")

    def stop(self, node):
        """Cut NODE's power. Returns when it was asked for, when it was done, and whether it worked."""
        self.off.add(node)
        asked = now_ms()
        with (self.logs / f"power-off-{node}-{asked}.log").open("w") as log:
            status = self.run([self.limactl, "stop", "--force", self.names[node]], 120, out=log, err=log)[0]
        return asked, now_ms(), status == 0

    def start_once(self, node, path):
        """One `limactl start`: "started", "spun" (Lima's forwarder, or no end to it), "refused" or "failed"."""
        with path.open("a") as log:
            begun = path.stat().st_size
            process = subprocess.Popen([str(self.limactl), "start", "--tty=false", self.names[node]],
                                       stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=self.environment,
                                       start_new_session=True)
            self.running.add(process)
            give_up = time.monotonic() + START_TIMEOUT

            def said(words):
                with path.open(errors="replace") as written:
                    written.seek(begun)
                    return words in written.read(1 << 24)

            while process.poll() is None:
                if said(FORWARDER_SPIN) or time.monotonic() > give_up:
                    self.kill(process)
                    process.wait()
                    self.running.discard(process)
                    return "spun"
                time.sleep(2)
            self.running.discard(process)
        if process.returncode == 0:
            return "started"
        return "spun" if said(FORWARDER_SPIN) else "refused" if said(VZ_REFUSAL) else "failed"

    def start(self, node):
        """Power NODE on, with power_back's one retry for each of Lima's two known failures."""
        found = {"first_on_ms": now_ms(), "start_retries": 0, "forwarder_retries": 0}
        found["on_asked_ms"] = found["first_on_ms"]
        path = self.logs / f"power-on-{node}-{found['first_on_ms']}.log"
        result = self.start_once(node, path)
        if result in ("spun", "refused"):
            found["start_retries" if result == "refused" else "forwarder_retries"] = 1
            stop = now_ms()
            self.run([self.limactl, "stop", "--force", self.names[node]], 120)
            if result == "spun":
                # The guest had booted, so this is another cut of its power.
                found.update(again_asked_ms=stop, again_off_ms=now_ms())
            # The start that booted is the one that counts (#2542).
            found["on_asked_ms"] = now_ms()
            if result == "refused":
                found["first_on_ms"] = found["on_asked_ms"]
            result = self.start_once(node, path)
        self.off.discard(node)
        found.update(started=result == "started", on_ms=now_ms())
        return found


class Cut:
    """One cut."""

    def __init__(self, evidence, number, run, world, sleep=time.sleep, clock=time.monotonic):
        self.evidence = Path(evidence)
        self.number, self.run, self.world = number, run, world
        self.sleep, self.clock = sleep, clock
        self.directory = self.evidence / "cuts" / f"{number:05d}"
        self.directory.mkdir(parents=True, exist_ok=True)
        self.changes = []
        self.settling = None

    def keep(self, name, text):
        (self.directory / name).write_text(text)
        return text

    def store(self, **fields):
        """Into run.json, as run_set does."""
        self.run.update(fields)
        partial = self.evidence / "run.json.tmp"
        partial.write_text(json.dumps(self.run, indent=2) + "\n")
        partial.replace(self.evidence / "run.json")

    def wait_for(self, seconds, ready, pause=2):
        """READY's first true answer within SECONDS, or None."""
        give_up = self.clock() + seconds
        while True:
            found = ready()
            if found:
                return found
            if self.clock() >= give_up:
                return None
            self.sleep(pause)

    # --- before the cut -------------------------------------------------------------

    def version(self):
        """(the change app, its last acknowledged version), or None when nothing is known for certain."""
        if self.run.get("change_open") or not self.run.get("change_version"):
            return None
        return f"torture-cut-{self.run.get('change_app', 1)}", self.run["change_version"]

    def note(self, **entry):
        """Into live.jsonl, which history.py reads: also what a run asked for and never heard back of."""
        torture_history.write(self.evidence / "live.jsonl", entry)

    def change(self):
        """Give the change app a new version. An answer that leaves it open whether that happened ends the
        use of that name: the change may still come, and would look like a lost one later. The same goes
        for one this harness was stopped in the middle of, so `change_open` is on disk before the asking."""
        if self.run.get("change_open"):
            dropped = self.run.get("change_app", 1)
            self.store(change_app=dropped + 1, change_version=None, change_open=False,
                       change_left=list(self.run.get("change_left") or ()) + [f"torture-cut-{dropped}"])
        count = self.run.get("change_count", 0) + 1
        self.store(change_count=count, change_open=True)
        app, version = f"torture-cut-{self.run.get('change_app', 1)}", str(count)
        node = random.Random(f"{self.run['seed']}:ask-{count}").choice(self.world.names[1:])
        change = {"id": f"deploy-{count}", "cut": self.number, "app": app, "version": version, "node": node,
                  "asked_ms": now_ms()}
        self.note(**change)
        status = None
        try:
            status, answer = self.world.api.change(node, "/v1/apply", torture_changes.manifest(app, version, 1),
                                                   "application/toml", CHANGE_TIMEOUT)
            outcome, error = torture_changes.classify(status, answer)
        except Exception as failure:  # No answer, or half of one: nobody knows.
            outcome, error = "unknown", f"{type(failure).__name__}: {failure}"[:200]
        change.update(answered_ms=now_ms(), outcome=outcome, status=status, error=error)
        self.note(**change)
        self.changes.append(change)
        if outcome == "ok":
            self.store(change_version=version, change_open=False)
        elif outcome != "unknown":
            self.store(change_open=False)
        return outcome

    def change_until_yes(self):
        """Three tries. Without a yes the last acknowledged change still counts, if nothing was left open
        since; with none at all the cut goes on, and I3 is undecided."""
        return any(self.change() == "ok" for _ in range(3))

    def tidy(self):
        """Delete the oldest app whose name was dropped, once there are more than a few: they go on running."""
        left = list(self.run.get("change_left") or ())
        if len(left) <= torture_changes.MOST_LEFT:
            return
        app, count = left[0], self.run.get("change_count", 0) + 1
        self.store(change_left=left[1:], change_count=count)
        change = {"id": f"delete-{count}", "cut": self.number, "op": "delete", "app": app, "node": self.world.names[1],
                  "asked_ms": now_ms()}
        self.note(**change)
        status = None
        try:
            status, answer = self.world.api.change(change["node"], f"/v1/delete/{app}/{torture_changes.NAMESPACE}", "",
                                                   "application/json", CHANGE_TIMEOUT)
            outcome, error = torture_changes.classify(status, answer)
        except Exception as failure:  # No answer, or half of one: nobody knows.
            outcome, error = "unknown", f"{type(failure).__name__}: {failure}"[:200]
        self.note(**change, answered_ms=now_ms(), outcome=outcome, status=status, error=error)

    def ledger(self, kind):
        """The last number KIND's app said it had written, three tries; None when none can be read."""
        previous = self.run.get(f"{kind}_acked")
        for attempt in range(3):
            if attempt:
                self.sleep(5)
            began = now_ms()
            status, text, _ = self.world.relish("logs", LEDGERS[kind], "--tail", "50")
            value = endurance.acked(kind, text)
            if status == 0 and endurance.acked_problem(kind, value, previous) is None:
                self.store(**{f"{kind}_acked": value})
                return {"value": value, "began_ms": began, "read_ms": now_ms()}
        return None

    def fresh(self, kind):
        """ledger(), read until the number has moved, so that it's known when it was written: after
        `after_ms`, when the last reading without it began. An app that writes nothing just now, as on a
        full disk, has no `after_ms`, and is `still`."""
        last = self.ledger(kind)
        for _ in range(FRESH_TRIES):
            if last is None:
                return None
            self.sleep(0.5)
            reading = self.ledger(kind)
            if reading and reading["value"] > last["value"]:
                return dict(reading, after_ms=last["began_ms"], still=False)
            last = reading
        return last and dict(last, after_ms=None, still=True)

    def exec(self, app, *command):
        status, text, errors = self.world.relish("exec", app, *command)
        return text if status == 0 else text + errors

    def starts(self, kind):
        """What each start of KIND's app found, one line each, oldest first."""
        if kind == "writer":
            return self.exec("soak-writer", "cat", "/data/resumes")
        return self.exec("soak-redis", "redis-cli", "LRANGE", "soak:starts", "0", "-1")

    def instances(self):
        status, text, _ = self.world.relish("--output", "json", "apps", "--instances")
        try:
            return json.loads(text) if status == 0 else None
        except ValueError:
            return None

    def homes(self):
        """The node each workload runs on."""
        rows = self.instances() or []
        found = {}
        for name, app in HOMES.items():
            found[name] = next((row.get("node") for row in rows
                                if row.get("app_name") == app and row.get("state") == "ready"), None)
        return found

    def councils(self):
        """Each answering node's own view of the council, by name."""
        found = {}
        for node in (1, 2, 3):
            view = self.world.read(node, "/v1/cluster/council") if node not in self.world.off else None
            if view:
                found[self.world.names[node]] = {
                    "role": view.get("role"), "leader": view.get("leader"), "term": view.get("term"),
                    "applied": view.get("last_applied_log"),
                    "voters": sorted(member["name"] for member in view.get("members") or () if member.get("voter"))}
        return found

    def machines(self):
        """Each node's boot, Bun's process and the node's clock."""
        found = []
        for node in (1, 2, 3):
            if node in self.world.off:
                continue
            began = now_ms()
            status, text = self.world.guest(
                node, "cat /proc/sys/kernel/random/boot_id; "
                      "systemctl show -p MainPID -p NRestarts reliaburger.service; date +%s.%N", 30)
            said = re.fullmatch(r"(\S+)\nMainPID=(\d+)\nNRestarts=(\d+)\n(\d+\.\d+)\n?", text)
            if status == 0 and said:
                found.append({"node": self.world.names[node], "began_ms": began, "ended_ms": now_ms(), "boot": said[1],
                              "pid": int(said[2]), "restarts": int(said[3]), "node_s": float(said[4])})
        return found

    def members(self):
        """What the cluster says of its nodes: a list of one reading, or of none."""
        began = now_ms()
        status, text, _ = self.world.relish("--output", "json", "nodes")
        try:
            rows = json.loads(text) if status == 0 else None
        except ValueError:
            rows = None
        return [{"began_ms": began, "ended_ms": now_ms(), "rows": rows}] if isinstance(rows, list) else []

    def break_disk(self, kind, node):
        """Fill NODE's disk, or slow it. `disk_open` is on disk first, so that a run that's picked up again
        puts right what this one left."""
        fault = {"id": f"{kind}-{self.number}-{now_ms()}", "kind": kind, "nodes": [self.world.names[node]]}
        self.store(disk_open={"id": fault["id"], "kind": kind, "node": node})
        self.note(**fault, start=now_ms())
        status, said = self.world.guest(node, FILL if kind == "disk_full" else SLOW)
        self.keep("disk.txt", said)
        self.note(id=fault["id"], active=now_ms(), ok=status == 0)

    def mend_disk(self):
        """Undo the disk fault that's still there, if there is one."""
        fault = self.run.get("disk_open")
        if not fault:
            return
        self.note(id=fault["id"], clear=now_ms())
        if self.world.guest(fault["node"], UNFILL if fault["kind"] == "disk_full" else UNSLOW)[0] == 0:
            self.note(id=fault["id"], end=now_ms())
            self.store(disk_open=None)

    # --- the cut --------------------------------------------------------------------

    def each(self, nodes, action):
        """ACTION(node) for all NODES at the same time: {node: result}."""
        results = {}

        def one(node):
            results[node] = action(node)

        threads = [threading.Thread(target=one, args=(node,)) for node in nodes]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        return results

    def bring_back(self, node, at):
        """Power NODE on at AT, and wait for its Bun."""
        self.sleep(max(0, at - self.clock()))
        found = self.world.start(node)
        if node == (self.run.get("disk_open") or {}).get("node"):
            # Bun has started on the full disk, or is starting.
            self.mend_disk()
        answered = self.wait_for(endurance.API_BOUND_SECONDS - (now_ms() - found["on_asked_ms"]) / 1000,
                                 lambda: self.world.answers(node))
        found["api_ms"] = now_ms() if answered else None
        return found

    def led(self, term):
        """Whether two nodes agree on a leader that says so itself, and that isn't off."""
        views = self.councils()
        for name, view in views.items():
            if view["role"] == "leader" and (view["term"] or 0) >= term \
                    and sum(other["leader"] == name for other in views.values()) >= 2:
                return name
        return None

    def watch_for_leader(self, term, cut, found):
        """Note when a majority was there, when it had a leader, and when each node in CUT first answered a
        read that needs a token, which is what a person notices."""
        give_up = self.clock() + 1800
        while self.clock() < give_up and not found.get("stop"):
            up = [node for node in (1, 2, 3) if node not in self.world.off and self.world.answers(node)]
            if len(up) >= 2:
                found.setdefault("majority_ms", now_ms() if len(cut) > 1 else found["cut_ms"])
                if "leader_ms" not in found and self.led(term):
                    found["leader_ms"] = now_ms()
            for node in set(up) & set(cut) - set(found["token_ms"]):
                if self.world.read(node, "/v1/status", 3) is not None:
                    found["token_ms"][node] = now_ms()
            if "leader_ms" in found and len(found["token_ms"]) == len(cut):
                return
            self.sleep(1)

    def settled(self, want):
        began = now_ms()
        rows, views = self.instances(), self.councils()
        self.keep("settled.json", json.dumps(rows) + "\n")
        self.settling = {"began_ms": began, "ended_ms": now_ms()}
        return rows is not None and endurance.instances_check(rows, want)["pass"] and council_whole(views) is None

    def make(self, chosen):
        """The whole cut. Returns the line's detail."""
        world, names = self.world, self.world.names
        began = self.clock()
        # What a run that was stopped in the middle of the work left behind.
        self.mend_disk()
        self.tidy()
        disk, disk_node = chosen["disk"], chosen["disk_node"]
        if not chosen["soon"]:
            self.change_until_yes()
        self.sleep(chosen["work"])
        if disk:
            self.break_disk(disk, disk_node)
            self.sleep(DISK_SETTLES)
        previous = {kind: self.run.get(f"{kind}_acked") for kind in LEDGERS}
        homes, before = self.homes(), {}
        for kind in LEDGERS:
            before[kind] = self.count(self.keep(f"resumes-{kind}-before.txt", self.starts(kind)))
        councils = self.councils()
        machines, members = self.machines(), self.members()
        if chosen["soon"]:
            self.change_until_yes()
        # The last thing before the cut, so that the cut can show a write lost: only the last few seconds
        # of writes can be. A start between the counts above and this would be held to too much, and
        # nothing but the cut starts these apps again.
        # The writer last: it writes ten times as often, so its number is the freshest.
        acked = {kind: self.fresh(kind) for kind in ("redis", "writer")}
        if None in acked.values():
            self.mend_disk()
            raise NotMade("no last ACK or INCR to hold the cut to")
        self.sleep(chosen["pause"])
        self.store(cuts_started=self.number)
        cut_ms, cut_at = now_ms(), self.clock()
        off = self.each(chosen["nodes"], world.stop)
        if disk == "slow_disk":
            # The limits are systemd's until the next boot, so they went with the power.
            fault = self.run["disk_open"]
            self.note(id=fault["id"], clear=off[disk_node][0], end=off[disk_node][1])
            self.store(disk_open=None)
        term = max([view["term"] or 0 for view in councils.values()], default=0)
        council = {"cut_ms": cut_ms, "token_ms": {}}
        watcher = threading.Thread(target=self.watch_for_leader, args=(term, chosen["nodes"], council))
        watcher.start()
        on = self.each(chosen["nodes"],
                       lambda node: self.bring_back(node, cut_at + chosen["back"][node]))
        want = dict(WANT)
        if self.version():
            want[self.version()[0]] = 1
        last_on = max(found["on_asked_ms"] for found in on.values())
        settled = None
        if all(found["api_ms"] for found in on.values()):
            # Two clean looks in a row, as settle does.
            deadline = endurance.SETTLE_BOUND_SECONDS - (now_ms() - last_on) / 1000
            streak = []

            def clean():
                streak.append(1) if self.settled(want) else streak.clear()
                return len(streak) >= 2
            settled = now_ms() if self.wait_for(max(0, deadline), clean, pause=5) else None
        council["stop"] = True
        watcher.join()
        verified = {"began_ms": now_ms()}
        observed = self.verify(chosen, homes, before, previous, acked, councils, want, cut_ms)
        verified["ended_ms"] = now_ms()
        observed["machines"] = machines + self.machines()
        observed["members"] = members + self.members()

        def since(ms, start):
            return None if ms is None or start is None else round((ms - start) / 1000, 1)

        cut_names = {names[node] for node in chosen["nodes"]}
        # From when a node answered at all, or a majority was there, whichever was later.
        tokens = [since(council["token_ms"].get(node), max(found["api_ms"], council["majority_ms"]))
                  if found["api_ms"] and council.get("majority_ms") else None for node, found in on.items()]
        good = [change for change in self.changes if change["outcome"] == "ok"]
        apis = [since(found["api_ms"], found["on_asked_ms"]) for found in on.values()]
        return {
            "topology": "3", "kind": chosen["kind"], "nodes": [names[node] for node in chosen["nodes"]],
            "cut_at": cut_ms // 1000, "cut_ms": cut_ms, "work_seconds": chosen["work"],
            "off_seconds": min(chosen["back"].values()),
            "power": [{"node": names[node], "asked_ms": off[node][0], "off_ms": off[node][1], "ok": off[node][2],
                       **{name: value for name, value in on[node].items() if not name.endswith("_retries")}}
                      for node in chosen["nodes"]],
            "disk": {"kind": disk, "node": names[disk_node]} if disk else None, "settled": self.settling,
            "acked": {kind: reading["value"] for kind, reading in acked.items()}, "readings": acked,
            "previous_acked": previous, "starts_before_cut": before, "homes": homes,
            # How much the cut could show: what was written longer ago than a few seconds had probably
            # reached the disk without any flush. Each is the most it can be, and null when that isn't
            # known: no acknowledged change, or an app that wasn't writing (`still` in `readings`).
            "seconds_since": {"change": since(cut_ms, good[-1]["asked_ms"]) if good else None,
                              **{kind: since(cut_ms, reading["after_ms"]) for kind, reading in acked.items()}},
            "changes": self.changes, "must_start": {"writer": homes["writer"] in cut_names,
                                                    "redis": homes["redis_client"] in cut_names},
            "recovery": {
                "api_seconds": None if None in apis else max(apis), "settled_seconds": since(settled, last_on),
                "quorum_seconds": since(council.get("leader_ms"), council.get("majority_ms")),
                # Measured, and held to nothing. It can be just below zero: two threads took the times.
                "token_seconds": None if None in tokens else max(0, *tokens),
                "start_retries": sum(found["start_retries"] for found in on.values()),
                "forwarder_retries": sum(found["forwarder_retries"] for found in on.values())},
            "extra_power_offs": sum(found["forwarder_retries"] for found in on.values()),
            "environment": ["lima vsock forwarder spun"] if any(f["forwarder_retries"] for f in on.values()) else [],
            "verified": verified, "observed": observed, "cycle_seconds": round(self.clock() - began)}

    # --- after the cut --------------------------------------------------------------

    @staticmethod
    def count(text):
        """How many starts TEXT lists, or None when it isn't a list of them."""
        values, _ = endurance.parse_resumes(text)
        return len(values) if values else None

    def verify(self, chosen, homes, before, previous, acked, councils, want, cut_ms):
        """Read everything back and write each check's result. Returns what the history needs of it."""
        names = self.world.names
        cut = {names[node] for node in chosen["nodes"]}
        results = {}
        texts = {"writer": self.keep("seq.txt", self.exec("soak-writer", "awk", SEQUENCE, "/data/seq")),
                 "redis": self.keep("counter.txt", self.exec("soak-redis", "redis-cli", "GET", "soak:counter"))}
        values = {"writer": endurance.seq_check(texts["writer"], acked["writer"]["value"]),
                  "redis": endurance.counter_check(texts["redis"], acked["redis"]["value"], self.run.get("counter"))}
        for name, kind, home in (("I1", "writer", "writer"), ("I2", "redis", "redis_client")):
            # Without a home from before the cut, nobody knows whether it had to start again.
            must_start = homes[home] in cut
            counted = before[kind] if before[kind] is not None else self.run.get(f"{kind}_starts")

            def started(kind=kind, counted=counted):
                text = self.starts(kind)
                found = self.count(text)
                return text if found and (counted is None or found > counted) else None

            text = (self.wait_for(START_WAIT, started, pause=3) if must_start else None) or self.starts(kind)
            self.keep(f"resumes-{kind}.txt", text)
            resume = endurance.resume_check(text, acked[kind]["value"], self.run.get(f"{kind}_starts"), before[kind],
                                            previous[kind], must_start=must_start)
            results[name] = endurance.with_resume(values[kind], resume)
            if resume.get("pass"):
                self.store(**{f"{kind}_starts": resume["starts"]})
        if "counter" in values["redis"]:
            self.store(counter=values["redis"]["counter"])
        back = self.keep("regressions.txt",
                         self.exec("soak-redis", "redis-cli", "LRANGE", "soak:regressions", "0", "-1"))
        regressions = regressions_in(back)
        if results["I2"].get("pass"):
            results["I2"] = went_back(results["I2"], regressions)
        # The change, asked for through each node.
        app, version = self.version() or (None, None)
        seen, asked = {}, now_ms()
        if version:
            for node in (1, 2, 3):
                answer = self.world.read(node, f"/v1/apps/{app}/{torture_changes.NAMESPACE}/spec")
                if answer is not None:
                    spec = (answer or {}).get("spec") or {}
                    seen[names[node]] = (spec.get("env") or {}).get(torture_changes.VERSION) if answer else False
        desired = {"app": app, "seen": seen, "began_ms": asked, "ended_ms": now_ms()}
        results["I3"] = change_check(version, seen)
        journals = {}
        for node in (1, 2, 3):
            since = "-b" if names[node] in cut else f"--since=@{cut_ms // 1000}"
            status, text = self.world.guest(node, f"journalctl {since} -u reliaburger.service --no-pager -o short-iso")
            self.keep(f"journal-{names[node]}.txt", text)
            journals[names[node]] = endurance.journal_check(text, 1 if names[node] in cut else 0) \
                if status == 0 else {"pass": None, "reason": "its journal couldn't be read"}
        results["I4"] = every(journals)
        after = self.councils()
        self.keep("council.json", json.dumps({"before": councils, "after": after}, indent=2) + "\n")
        results["I5"] = council_check(councils, after)
        rows = self.instances()
        self.keep("instances.json", json.dumps(rows) + "\n")
        results["I7"] = endurance.instances_check(rows, want) if rows is not None else \
            {"pass": False, "reason": "`relish apps --instances` gave no JSON"}
        for name, result in results.items():
            self.keep(f"{name}.json", json.dumps(result) + "\n")
        return {"desired": desired, "council": after, "regressions": regressions}


def label(world, evidence, sleep=time.sleep):
    """Give node 2 and node 3 the labels workloads-three.toml asks for, and restart Bun there, one node
    at a time. Placement isn't volume-aware: an app that moved off a node that's down would start on an
    empty volume, and look like lost data (sustained/soak-workloads.toml)."""
    cut = Cut(evidence, 0, {}, world, sleep)
    for node, value in sorted(LABELS.items()):
        status, text = world.guest(node, "cat /etc/reliaburger/node.toml")
        if status:
            return f"couldn't read node.toml on {world.names[node]}: {text.strip()[-200:]}"
        path = Path(evidence) / "logs" / f"node-{node}.toml"
        path.write_text(text)
        subprocess.run([sys.executable, str(HERE.parent / "sustained_check.py"), "toml-set", str(path),
                        f'node.labels.soak-volume="{value}"'], check=True, stdout=subprocess.DEVNULL)
        status, text = world.set_guest_file(node, "/etc/reliaburger/node.toml", path.read_text())
        if status:
            return f"couldn't write node.toml on {world.names[node]}: {text.strip()[-200:]}"
        status, text = world.guest(node, 'kill -9 "$(systemctl show -p MainPID --value reliaburger.service)"')
        if status:
            return f"couldn't restart Bun on {world.names[node]}: {text.strip()[-200:]}"
        sleep(5)
        if not cut.wait_for(300, lambda: council_whole(cut.councils()) is None):
            return f"the council wasn't whole 300 s after Bun restarted on {world.names[node]}"

    def seen():
        status, text, _ = world.relish("--output", "json", "nodes")
        try:
            rows = {row["node_id"]: row.get("labels") or {} for row in json.loads(text)} if status == 0 else {}
        except ValueError:
            return False
        return all(rows.get(world.names[node], {}).get("soak-volume") == value for node, value in LABELS.items())

    return None if cut.wait_for(180, seen) else "the cluster doesn't show the labels 180 s after the restarts"


# --- the checks ------------------------------------------------------------------------


def regressions_in(text):
    """The Redis client's `LAST NOW` pairs, or None when the answer isn't a list of them."""
    found = []
    for line in text.splitlines():
        if line.strip():
            pair = re.fullmatch(r"(\d+) (\d+)", line.strip())
            if not pair:
                return None
            found.append([int(pair[1]), int(pair[2])])
    return found


def went_back(result, regressions):
    """I2 with what a client that lived through the cut saw. The list is empty in a run without a loss,
    which ends at the first one, so anything in it is this cut's."""
    if regressions is None:
        return {**result, "pass": None, "reason": "soak:regressions couldn't be read"}
    if regressions:
        last, now = regressions[0]
        return {**result, "regressions": regressions, "pass": False,
                "reason": f"the counter went back from {last} to {now} under a client that went on running"}
    return {**result, "regressions": []}


def change_check(version, seen):
    """I3: the cluster, asked through each node, still has the acknowledged change. SEEN holds False for
    "no such app". The leader answers this read whichever node is asked, so it says nothing about a node's
    own copy: I5's applied index does. A node that didn't answer is I6's business, and leaves this open."""
    result = {"version": version, "seen": seen}
    if not version:
        return {**result, "pass": None, "reason": "no change was acknowledged before the cut"}
    wrong = {node: found for node, found in seen.items() if found != version}
    if wrong:
        said = "; ".join(f"asked through {node}, the cluster says {found or 'there is no such app'}"
                         for node, found in sorted(wrong.items()))
        return {**result, "pass": False, "reason": f"the acknowledged change {version} isn't there: {said}"}
    if len(seen) < 3:
        return {**result, "pass": None, "reason": f"only {len(seen)} of 3 nodes answered"}
    return {**result, "pass": True}


def council_whole(views):
    """What's wrong with the council, or None: three nodes, one leader they agree on, three voters."""
    if len(views) < 3:
        return f"only {len(views)} of 3 nodes answered"
    leaders = {view["leader"] for view in views.values()}
    leading = [name for name, view in views.items() if view["role"] == "leader"]
    if len(leaders) != 1 or leading != list(leaders):
        return f"no one leader: they name {sorted(map(str, leaders))}, and {leading or 'nobody'} leads"
    short = {name: view["voters"] for name, view in views.items() if len(view["voters"]) != 3}
    return f"not three voters: {short}" if short else None


def council_check(before, after):
    """I5: the council is whole again, and no node is behind where it was."""
    problem = council_whole(after)
    for name, view in after.items():
        was = before.get(name) or {}
        for field, called in (("term", "term"), ("applied", "applied index")):
            if problem is None and (view[field] or 0) < (was.get(field) or 0):
                problem = f"{name}'s {called} went back from {was[field]} to {view[field] or 0}"
    return {"pass": problem is None, **({"reason": problem} if problem else {})}


def every(results):
    """One result from several nodes' ones."""
    failed = {name: result for name, result in results.items() if not result.get("pass")}
    wrong = [name for name, result in failed.items() if not endurance.undecided(result)]
    verdict = True if not failed else False if wrong else None
    reason = "; ".join(f"{name}: {failed[name]['reason']}" for name in sorted(wrong or failed))
    return {"nodes": results, "pass": verdict, **({"reason": reason} if reason else {})}


# --- the commands ------------------------------------------------------------------------


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=("label", "prepare", "cut", "plan"))
    parser.add_argument("--evidence")
    parser.add_argument("--cut", type=int)
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--cuts", type=int, default=20)
    parser.add_argument("--work", type=int, nargs=2, default=(120, 600))
    parser.add_argument("--off", type=int, nargs=2, default=(5, 60))
    args = parser.parse_args(argv)
    if args.command == "plan":
        for number in range(1, args.cuts + 1):
            chosen = choose(args.seed, number, *args.work, *args.off)
            soon = f"a change {chosen['pause']} s before" if chosen["soon"] else "a change before the work"
            print(f"cut {number}: {chosen['kind']} of {chosen['nodes']} after {chosen['work']} s, {soon}, "
                  f"back after {chosen['back']}"
                  + (f", {chosen['disk']} on {chosen['disk_node']}" if chosen["disk"] else ""))
        return 0
    evidence = Path(args.evidence)
    run = json.loads((evidence / "run.json").read_text())
    api_port = endurance.ports(run.get("port_offset", 0))["api"]
    world = World(run["home"], api_port, evidence / "logs")
    signal.signal(signal.SIGTERM, world.give_up)
    if args.command == "label":
        problem = label(world, evidence)
        if problem:
            print(f"power-cut: {problem}", file=sys.stderr)
        return 3 if problem else 0
    if args.command == "prepare":
        torture_changes.create_namespace(world.api, world.names[1:], 30, time.monotonic() + 120)
        cut = Cut(evidence, 0, run, world)
        if not cut.change_until_yes():
            print(f"power-cut: no change was acknowledged: {cut.changes[-1]['error']}", file=sys.stderr)
            return 3
        return 0
    chosen = choose(run["seed"], args.cut, run["work_min"], run["work_max"], run["off_min"], run["off_max"])
    print(f"cut {args.cut}: {json.dumps(chosen)}", flush=True)
    try:
        detail = Cut(evidence, args.cut, run, world).make(chosen)
    except NotMade as reason:
        print(f"power-cut: cut {args.cut} wasn't made: {reason}", file=sys.stderr)
        return 3
    return endurance.main(["record", "--evidence", str(evidence), "--cut", str(args.cut),
                           "--detail", json.dumps(detail)])


if __name__ == "__main__":
    sys.exit(main())
