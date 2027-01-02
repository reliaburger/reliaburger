#!/usr/bin/env python3
"""Turn a V02 soak's evidence into one torture history (#3413).

The soak runs this once it's over, and writes `history.jsonl` beside the
evidence it read. It works on old evidence too, back to before the live log
existed: the independent checker's first job is to judge a soak that
sustained_check.py has already judged (#3413, Part 2).

It copies what the files say into the format of torture_history.py and
docs/design/torture-history.md, and adds no opinion: the soak's own
verdicts, its settle checks and its failure bundles stay out. A settle's
start is used only as a time, the latest moment a fault can have ended.

Every time written is a bound, so a time nobody noted is left out or made
wider, never guessed:

- `call`, `fault_start` and `fault_clear` carry the earliest moment it can
  have happened, `return`, `fault_active` and `fault_end` the latest;
- an observation carries both.

With a live log (`history-live.jsonl`), the changes and faults come from it,
and only what it doesn't cover is worked out from the evidence. The council
client's file and the torture clients' (`changes.jsonl`) are carried over
line by line.

  torture_history_convert.py EVIDENCE [--out FILE]
"""
import argparse
import heapq
import json
from pathlib import Path
import re
import sys

import node_loss
from torture_history import ERROR, FORMAT, app_entry, app_name, digest_of, read_log, run_fields

# How much earlier than the soak's own arithmetic a rolling update may have
# been asked for: it subtracts two durations from when it wrote them down.
ROLLOUT_SLACK_MS = 5000
# A mark of the running jobs is written just before the fault it is for.
MARK_SECONDS = 400
SETTLE_PHASES = ("fault:", "special:", "upgrade:settle")

STANDBY_APP = "default/soak-standby"
# The soak's fault events, beside the power cuts, which have logs of their own.
CONTROL_KILLS = ("fault:bun-kill-follower", "fault:bun-kill-leader", "fault:deploy-kill", "fault:front-address-kill")
NODE_FAULTS = {"fault:node-delay": "link_delay", "fault:node-disk-full": "disk_full",
               "fault:node-slow-fsync": "slow_disk", "fault:smoker-node-pressure": "node_pressure",
               "fault:smoker-node-drain": "node_closed", "fault:smoker-node-kill": "node_isolated"}
# What qualify-sustained.sh's chaos slots aim at, and for how long.
APP_FAULTS = {
    "fault:chaos-kill": dict(kind="app_kill", app="default/frontend", count=1, lasts_ms=0),
    "fault:chaos-pause": dict(kind="app_pause", app="default/frontend", count=1, lasts_ms=60000),
    "fault:chaos-delay": dict(kind="app_delay", app="default/frontend", lasts_ms=60000, detail="200ms"),
    "fault:chaos-drop": dict(kind="app_drop", app="default/frontend", lasts_ms=60000, detail="10%"),
    "fault:chaos-partition": {"kind": "app_partition", "app": "default/soak-redis",
                              "from": "default/soak-redis-client", "lasts_ms": 60000},
    "fault:chaos-dns": dict(kind="app_dns", app="default/soak-redis", lasts_ms=60000, detail="nxdomain"),
    "fault:chaos-cpu": dict(kind="app_cpu", app="default/frontend", lasts_ms=60000, detail="80%"),
    "fault:chaos-memory": dict(kind="app_memory", app="default/frontend", lasts_ms=60000, detail="90%"),
    "fault:chaos-scenario": dict(kind="test_program", detail="dead_worker_node_has_workloads_rescheduled"),
    "fault:smoker-disk-io": dict(kind="app_slow_disk", app="default/soak-writer"),
    "fault:job-kill": dict(kind="app_kill", count=2, lasts_ms=0),
    "fault:job-pause": dict(kind="app_pause", lasts_ms=30000)}
# What the ingress probe's requests go to.
PROBES = {"bg": "default/soak-bluegreen", "ws": "default/soak-ws", "stream": "default/soak-ws"}
# The attempts job_soak.py allows a run, by its purpose.
JOB_ATTEMPTS = {"work": 3, "audit": 10, "failure": 2}
# What no soak records, whatever its version.
NEVER_RECORDED = (
    "changes made by apps in the cluster, by GitOps commits and inside `relish test` are not listed as calls",
    "which version each app of the main workload file runs is not read back after a deploy",
    "requests between apps are not counted",
    "successful requests are counted, not listed",
    "no clock jump is injected")
# What only a run with the torture clients records.
NO_SPLIT = "no network split between nodes or packet loss is injected"
NO_CHANGES = "no program changes apps through every node for the whole run, or reads each change back from every node"
ONLY_LIVE = (
    "no live log: changes and faults are worked out from the evidence, so some have wider times or are missing",
    "job runs that started and finished between two checks, and each job's own count of its starts, are missing")


class Converter:
    def __init__(self, evidence):
        self.evidence = Path(evidence)
        self.missing = []
        self.entries = []
        self.metadata = self.document("metadata.json", {})
        self.nodes = self.document("state.json", {}).get("nodes") or []
        self.events = self.rows("events.jsonl")
        self.settles = sorted((event["ts"] - event["settle_seconds"], event["ts"], event["phase"])
                              for event in self.events
                              if isinstance(event.get("settle_seconds"), int) and event.get("phase", "").startswith(
                                  SETTLE_PHASES + ("pulse", "quiet-rebalance")))
        self.live = read_log(self.evidence / "history-live.jsonl")
        self.runs = {}

    # --- reading ----------------------------------------------------------------

    def text(self, path):
        try:
            return (self.evidence / path).read_text(errors="replace")
        except OSError:
            return None

    def document(self, path, default=None):
        text = self.text(path)
        if text is None:
            return default
        try:
            return json.loads(text)
        except ValueError:
            self.missing.append(f"{path} could not be read")
            return default

    def rows(self, path):
        return read_log(self.evidence / path)

    # --- writing ----------------------------------------------------------------

    def add(self, entry, seconds=None, ms=None):
        """Add a line at a time read from the evidence: whole SECONDS, or MS."""
        entry = dict(entry, source="evidence")
        if seconds is not None:
            entry.update(wall_ms=int(seconds) * 1000, resolution_ms=1000)
        elif ms is not None:
            entry["wall_ms"] = int(ms)
        self.entries.append(entry)

    def change(self, identity, op, asked, answered, outcome, client="soak", claim="accepted", **fields):
        """A call no earlier than ASKED and its return no later than ANSWERED (seconds)."""
        self.add(dict(fields, event="call", id=identity, op=op, client=client), seconds=asked)
        answer = dict(event="return", id=identity, outcome=outcome)
        if outcome == "ok":
            answer["claim"] = claim
        self.add(answer, seconds=answered)

    def fault(self, identity, start=None, active=None, clear=None, end=None, outcome="ok", **fields):
        if start is None:
            # The soak does one thing at a time: it injects a fault only after
            # the wait for recovery before it was over.
            start = max((end for _, end, _ in self.settles if active is None or end <= active),
                        default=self.metadata.get("started_at") or active or 0)
        self.add(dict(fields, event="fault_start", id=identity), seconds=start)
        if active is not None:
            self.add(dict(event="fault_active", id=identity, outcome=outcome), seconds=active)
        if clear is not None:
            self.add(dict(event="fault_clear", id=identity), seconds=clear)
        if end is not None:
            self.add(dict(event="fault_end", id=identity), seconds=end)

    def observe(self, what, began, ended, resolution=1000, **fields):
        fields = {key: value for key, value in fields.items() if value is not None}
        entry = dict(fields, event="observe", what=what, source="evidence", began_wall_ms=int(began), wall_ms=int(ended))
        if resolution:
            entry["resolution_ms"] = resolution
        self.entries.append(entry)

    # --- faults -----------------------------------------------------------------

    def settle_start(self, after, phase=None):
        """When the next wait for recovery began, at or after AFTER seconds:
        the soak starts one only once it has removed the fault."""
        return next((start for start, _, name in self.settles
                     if start >= after - 1 and (phase is None or name == phase)), None)

    def failed_to_remove(self, after, before):
        return any(event.get("verdict") == "fail" and after <= event["ts"] <= (before or after)
                   and re.search(r"local start failed|could not (remove|clear)", event.get("detail") or "")
                   for event in self.events)

    def ended(self, after, phase=None):
        end = self.settle_start(after, phase)
        return None if end is None or self.failed_to_remove(after, end + 1) else end

    def faults(self):
        marks = self.rows("jobs/faults.jsonl")
        cuts = self.power_cuts()
        for event in self.events:
            phase, at = event.get("phase", ""), event.get("ts")
            if "settle_seconds" in event or event.get("verdict") == "skipped" or not isinstance(at, int):
                continue
            outcome = "unknown" if event.get("exit") or event.get("verdict") == "fail" else "ok"
            identity = f"{phase}@{at}"
            if phase in CONTROL_KILLS:
                self.fault(identity, self.marked(marks, event.get("target"), at), at, None, at, outcome,
                           kind="control_kill", nodes=[event.get("target")], lasts_ms=0)
            elif phase in NODE_FAULTS:
                held = re.search(r"held (\d+) s", event.get("detail") or "")
                self.fault(identity, self.marked(marks, event.get("target"), at), at,
                           at + int(held[1]) - 2 if held and outcome == "ok" else None, self.ended(at, phase), outcome,
                           kind=NODE_FAULTS[phase], nodes=[event.get("target")])
            elif phase in APP_FAULTS:
                fields = dict(APP_FAULTS[phase])
                if phase.startswith("fault:job-") and event.get("target"):
                    fields["app"] = app_name(event["target"])
                self.fault(identity, None, at, None,
                           at if fields.get("lasts_ms") == 0 or fields["kind"] == "test_program"
                           else self.ended(at, phase), outcome, **fields)
            elif phase == "special:graceful-stop":
                self.fault(identity, None, at, None, self.ended(at, phase), kind="stop_cluster", nodes=self.nodes)
        for mark in marks:
            # An upgrade walk's own fault leaves no event: a kill, unless a power cut's log says otherwise.
            node, at = mark.get("target"), mark.get("ts")
            if str(mark.get("kind", "")).endswith(":upgrade") and not any(
                    node == cut_node and abs(at - cut_at) <= 30 for cut_node, cut_at in cuts):
                active = next((event["ts"] for event in self.events if event["ts"] > at), None)
                self.fault(f"upgrade-kill@{at}", at, active, None, active, kind="control_kill", nodes=[node], lasts_ms=0)

    @staticmethod
    def marked(marks, node, at):
        """The mark written just before a fault on NODE at AT, or None."""
        times = [mark["ts"] for mark in marks
                 if mark.get("target") == node and at - MARK_SECONDS <= mark.get("ts", 0) <= at]
        return max(times, default=None)

    def power_logs(self, which):
        """(epoch, node) of each power-WHICH-N-EPOCH.log, oldest first."""
        found = []
        for path in (self.evidence / "snapshots").glob(f"power-{which}-*.log"):
            match = re.fullmatch(rf"power-{which}-(\d)-(\d+)\.log", path.name)
            if match and 1 <= int(match[1]) <= len(self.nodes):
                found.append((int(match[2]), self.nodes[int(match[1]) - 1]))
        return sorted(found)

    def power_cuts(self):
        """Each power cut, from the logs named for when it began and when the
        power came back. Returns what it found as (node, epoch)."""
        ons, found = self.power_logs("on"), []
        for at, node in self.power_logs("off"):
            back = next((epoch for epoch, name in ons if name == node and epoch >= at), None)
            # The first event the soak wrote once the cut was done.
            noted = [event["ts"] for event in self.events
                     if event["ts"] >= at and event.get("target") in (node, None)
                     and re.search(r"power-off|special:(quorum-loss|all-off)$", event.get("phase", ""))
                     and "settle_seconds" not in event]
            active = min(noted + ([back] if back else []), default=None)
            if back:
                end = self.ended(back)
            else:
                end = self.ended(at, "special:all-off")
            self.fault(f"power_off@{at}-{node}", at, active, back, end, kind="power_off", nodes=[node])
            found.append((node, at))
        return found

    def standby_cuts(self):
        """The standby feature cuts the standby's pulls from the home, then heals them."""
        for line in (self.text("standby/probes.txt") or "").splitlines():
            match = re.match(r"(\d+) probe home=(\S+) standby=(\S+) ", line)
            if match:
                at = int(match[1])
                slot = next((event for event in self.events if event.get("phase") == "slot:feature-standby"
                             and at <= event["ts"] <= at + 60 and "duration" in event), None)
                self.fault(f"standby-cut@{at}", slot and slot["ts"] - slot["duration"], None, None, at,
                           kind="link_cut", nodes=[match[3]], cuts=[[match[3], match[2]]],
                           detail="only the standby's connections to its home's API")

    # --- changes ----------------------------------------------------------------

    def slot_start(self, feature, at):
        """When the slot of FEATURE that holds the moment AT began."""
        return next((event["ts"] - event["duration"] for event in self.events
                     if event.get("phase") == f"slot:feature-{feature}" and "duration" in event
                     and event["ts"] - event["duration"] <= at <= event["ts"]), None)

    def changes(self):
        """The changes the soak made, from what it noted about each."""
        choices = [event for event in self.events if event.get("phase") == "choice"
                   and event.get("target") == "deploy-kill-offset"]
        for event in self.events:
            phase, at, detail = event.get("phase", ""), event.get("ts"), event.get("detail") or ""
            ok = "ok" if event.get("verdict") == "ok" else "unknown"
            identity = f"{phase}@{at}"
            if phase == "slo:rollout":
                match = re.match(r"generation (\d+): apply (\d+) ms, ready (\d+) ms", detail)
                generation = re.match(r"generation (\d+)", detail)
                if match:
                    asked = (at * 1000 - int(match[2]) - int(match[3]) - ROLLOUT_SLACK_MS) // 1000
                    self.change(identity, "deploy", asked, at, ok, apps=[app_entry("soak-slo", version=match[1])])
                elif generation:
                    self.missing.append(f"when generation {generation[1]} of soak-slo was asked for")
            elif phase == "fault:deploy-kill" and "settle_seconds" not in event:
                generation = re.match(r"generation (\d+)", detail)
                asked = max((choice["ts"] for choice in choices if choice["ts"] <= at), default=None)
                if generation and asked:
                    # Nothing kept says whether the apply under the kill was answered.
                    self.change(identity + "-deploy", "deploy", asked, at, "unknown",
                                apps=[app_entry("soak-identity", version=generation[1])], file="workloads.toml")
            elif phase == "upgrade:upgrade" or phase == "upgrade:rollback":
                versions = detail.split()
                if ok == "ok" and versions and "duration" in event:
                    self.change(identity, "upgrade", at - event["duration"], at, "ok", to=versions[0])
            elif phase == "quiet-rebalance:move" and "duration" in event:
                match = re.match(r"m\S+ (\S+) -> (\S+)", detail)
                target, _, ordinal = str(event.get("target", "")).rpartition("-")
                if match and target:
                    self.change(identity, "move", at - event["duration"], at, ok, claim="done",
                                apps=[app_entry(target)], replica=ordinal, **{"from": match[1], "to": match[2]})
            elif phase == "feature:secrets:update":
                match = re.match(r"cycle (\d+)", detail)
                asked = self.slot_start("secrets", at)
                if match and asked:
                    self.change(identity, "deploy", asked, at, ok, claim="accepted",
                                apps=[app_entry("soak-secret"), app_entry("soak-secret-ns", "soak-secret")])
        for action in self.rows("ingress/actions.jsonl"):
            app = {"ws-roll": "soak-ws"}.get(action.get("kind"), "soak-bluegreen")
            op = "rollback" if action.get("direction") == "rollback" else "deploy"
            fields = {"version": action["to"]} if action.get("to") else {}
            self.change(f"ingress-{action.get('id')}@{action['start']}", op, action["start"], action["end"],
                        "ok" if action.get("outcome") == "ok" else "unknown", claim="ready",
                        apps=[app_entry(app, **fields)])
        for line in (self.text("kitchen/rolls.txt") or "").splitlines():
            match = re.match(r"(\d+) apply gen=(\d+) (ok|fail) (\d+)", line)
            if match:
                at = int(match[1])
                self.change(f"kitchen-{match[2]}@{at}", "deploy", at, at + int(match[4]) + 1,
                            "ok" if match[3] == "ok" else "unknown",
                            apps=[app_entry("soak-kitchen", version=match[2])])

    def controller_changes(self):
        for action in self.rows("controller/actions.jsonl"):
            if action.get("kind") == "scale":
                self.change(f"controller-{action.get('id')}@{action['start']}", "scale", action["start"], action["end"],
                            "ok" if action.get("outcome") == "ok" else "unknown", client="soak-controller", claim="done",
                            apps=[app_entry("soak-owned", "soak-ctl", replicas=action.get("want"))])

    def isolation(self):
        """One namespace's secret and token used in another (the secrets feature)."""
        checks = (self.metadata.get("secrets_isolation") or {}).get("checks") or {}
        event = next((event for event in self.events if event.get("phase") == "feature:secrets:isolation"
                      and event.get("verdict") != "inconclusive"), None)
        if not checks or event is None:
            return
        slot = [entry for entry in self.events if entry.get("phase") == "slot:feature-secrets"
                and "duration" in entry and entry["ts"] >= event["ts"]]
        began = slot[0]["ts"] - slot[0]["duration"] if slot else self.metadata.get("started_at", event["ts"])
        for text, answer in sorted(checks.items()):
            outcome = {True: "refused", False: "ok"}.get(answer, "unknown")
            sealed = re.match(r"a value sealed to (?:(\S+)'s key|the cluster key) does not decrypt in (\S+)", text)
            token = re.match(r"a (read-only token|deployer token for (\S+)) cannot exec(?: in (\S+))?", text)
            identity = "isolation-" + digest_of(text)[:8]
            if sealed:
                self.change(identity, "use_secret", began, event["ts"], outcome, claim="done",
                            namespace=sealed[2], secret_namespace=sealed[1])
            elif token:
                self.change(identity, "access", began, event["ts"], outcome, claim="done", action="run a command in an app",
                            credential="other_namespace" if token[2] else "read_only", namespace=token[3] or "default",
                            changes=True)

    # --- jobs -------------------------------------------------------------------

    def jobs(self, live):
        """The job campaign's runs, from the snapshot each check kept."""
        for directory in self.checks():
            for job in (self.document(directory.relative_to(self.evidence) / "jobs.json") or {}).get("active") or ():
                name, at = job.get("name"), job.get("observed_at")
                summary = job.get("previous")
                if job.get("id") is None or not isinstance(at, int) or not isinstance(summary, dict):
                    continue
                run = self.runs.setdefault(name, {"id": job["id"], "asked": job["created"], "answered": at, "seen": set()})
                if not run["seen"] and not live:
                    purpose, profile = job.get("purpose"), job.get("profile")
                    self.change(f"job-{name}", "job", job["created"], at, "ok", client="jobs", run=name,
                                request=job.get("request_id"), tasks=summary.get("total"), purpose=purpose,
                                max_attempts=JOB_ATTEMPTS.get(purpose, 1), replay_unknown=profile != "long")
                if at in run["seen"]:
                    continue
                run["seen"].add(at)
                self.observe("job_run", at * 1000 - 21000, at * 1000, **run_fields(name, summary))
        if live:
            return
        names = {run["id"]: name for name, run in self.runs.items()}
        for decision in (self.document("jobs/state.json", {}).get("replay_decisions") or {}).values():
            identity = f"replay-{decision['run']}-{digest_of(decision)[:12]}"
            self.add(dict(event="call", id=identity, op="replay", client="jobs", to=decision.get("node"),
                          run=names.get(decision["run"], f"run {decision['run']}")), seconds=decision["ts"])
            answer = dict(event="return", id=identity, outcome="ok" if decision.get("accepted") else "unknown")
            if decision.get("accepted"):
                answer["claim"] = "accepted"
            self.add(answer)

    # --- observations -------------------------------------------------------------

    def checks(self):
        """The directories of the soak's checks, oldest first."""
        if not hasattr(self, "check_directories"):
            root = self.evidence / "snapshots"
            self.check_directories = sorted(path.parent for path in root.glob("*/meta.json"))
        return self.check_directories

    def snapshots(self):
        unfinished, self.last_failovers = 0, {}
        for directory in self.checks():
            meta = self.document(directory.relative_to(self.evidence) / "meta.json", {})
            if isinstance(meta.get("ts"), int) and isinstance(meta.get("collected"), int):
                self.snapshot(directory, meta["ts"] * 1000, meta["collected"] * 1000)
            else:
                unfinished += 1
        if unfinished:
            self.missing.append(f"{unfinished} check{'s' if unfinished > 1 else ''} never finished and left out")
        cuts = [epoch for epoch, _ in self.power_logs("off")]
        for directory in sorted((self.evidence / "snapshots").glob("power-cut-mark-*")):
            # Read just before a power cut, so it was over when the cut began.
            began = int(directory.name.rsplit("-", 1)[1])
            ended = next((epoch for epoch in cuts if epoch >= began), None)
            if ended is not None:
                self.snapshot(directory, began * 1000, ended * 1000)

    def snapshot(self, directory, began, ended):
        """One check's files, in the order the soak read them."""
        relative = directory.relative_to(self.evidence)
        steps = iter(range(1, 1000))

        def see(what, **fields):
            self.observe(what, began, ended, check=directory.name, step=next(steps),
                         **{key: value for key, value in fields.items() if value is not None})

        def text(name):
            return self.text(relative / name)

        def document(name):
            return self.document(relative / name)

        answer = re.match(r"(\d+) ([\d.]+)", text("http.txt") or "")
        if answer:
            status = int(answer[1])
            see("request", probe="podinfo", app="default/frontend", ok=200 <= status < 300,
                status=status or None, took_ms=round(float(answer[2]) * 1000))
        for name, word, ledger in (("writer-log.txt", "ACK", "soak-writer"), ("redis-log.txt", "INCR", "soak-redis")):
            values = [int(value) for value in re.findall(rf"\b{word} (\d+)\s*$", text(name) or "", re.M)]
            if values:
                see("acknowledged", ledger=ledger, highest=max(values))
        for ledger, name, back in (("soak-writer", "writer-resumes.txt", None),
                                   ("soak-redis", "redis-starts.txt", "redis-regressions.txt")):
            starts = text(name)
            steps_back = text(back) if back else None
            if starts is not None or steps_back is not None:
                see("ledger", ledger=ledger, copy="live",
                    resumed_at=None if starts is None else [int(word) for word in starts.split() if word.isdigit()],
                    steps_back=None if steps_back is None else
                    [[int(word) for word in line.split()] for line in steps_back.splitlines()
                     if re.fullmatch(r"\d+ \d+", line.strip())])
        members = document("nodes.json")
        if isinstance(members, list):
            see("members", members=[present(node=row.get("node_id"), state=row.get("state"), leader=row.get("is_leader"),
                                            voter=row.get("is_council"), version=row.get("version")) for row in members])
        before = self.instances(document("status.json"))
        if before is not None:
            see("instances", instances=before)
        policies = document("policies.json")
        if isinstance(policies, dict) and isinstance(policies.get("policies"), dict):
            see("config", name="policies", revision=policies.get("generation"), entries=sorted(policies["policies"]),
                digest=digest_of(policies["policies"]))
        for node in self.nodes:
            values = dict(line.split(" ", 1) for line in (text(f"inventory-{node}.txt") or "").splitlines()[:3]
                          if " " in line)
            if values.get("boot"):
                see("node_process", node=node, boot=values["boot"], pid=number(values.get("bun_pid")),
                    restarts=number(values.get("nrestarts")))
        after = self.instances(document("status-after.json"))
        if after is not None:
            see("instances", instances=after)
        self.writer_file(text("writer-file.txt"), see)
        desired = document("capacity-apps.json")
        if isinstance(desired, list):
            see("apps", apps=[present(namespace=row.get("namespace"), app=row.get("app"), wanted=row.get("desired_replicas"),
                                   placed=row.get("scheduled_replicas")) for row in desired])
        self.versions(document, text, see)
        homes = {row["node"] for row in before or () if f"{row['namespace']}/{row['app']}" == STANDBY_APP
                 and row["state"] in ("ready", "running")}
        self.ledger(text("failover-ledger.txt"), "live", homes.pop() if len(homes) == 1 else None, see)
        for path, summary in sections(text("failover-tombstones.txt")).items():
            self.ledger(summary, "kept_aside", None, see, path=path)
        for move in read_log(directory / "failover-moves.jsonl"):
            # The cluster lists every failover it ever made: write each again only when it changed.
            if self.last_failovers.get(move.get("id")) != move:
                self.last_failovers[move.get("id")] = move
                see("failover", **failover(move))
        probe = document("ingress-probe.json")
        totals = (probe or {}).get("bg") or {}
        if "polls" in totals and isinstance((probe or {}).get("updated"), (int, float)):
            at = probe["updated"] * 1000
            self.observe("requests_total", at, at, 0, probe="bg", app=PROBES["bg"], sent=totals["polls"],
                         ok=totals.get("ok"), failed=totals.get("failed"), since_ms=int(probe["started"] * 1000))

    @staticmethod
    def instances(rows):
        if not isinstance(rows, list):
            return None
        return [present(
            namespace=row.get("namespace") or "default", app=row.get("app_name"), instance=row.get("id"),
            node=row.get("node"), state=row.get("state"), restarts=row.get("restart_count"), pid=row.get("pid"),
            age_s=row.get("age_seconds"), image=row.get("image")) for row in rows]

    @staticmethod
    def writer_file(text, see):
        """The writer's file, summed up in its container: MAX and LAST, and
        BAD, DUP and MISSING when there is any."""
        found = {words[0]: words[1:] for words in (line.split() for line in (text or "").splitlines()) if words}
        bad = re.search(r"^BAD (\d+): ?(.*)$", text or "", re.M)
        if "MAX" in found and "LAST" in found:
            see("ledger", ledger="soak-writer", copy="live", highest=int(found["MAX"][0]), lines=int(found["LAST"][0]),
                missing=int(found.get("MISSING", [0])[0]), repeats=int(found.get("DUP", [0])[0]),
                first_misplaced=int(bad[1]) if bad else 0, misplaced_text=bad[2][:80] if bad else None)

    @staticmethod
    def ledger(text, copy, node, see, path=None):
        summary = node_loss.parse_summary(text)
        if summary is not None:
            see("ledger", **ledger_fields(summary), copy=copy, node=node, path=path)

    def versions(self, document, text, see):
        """What the kitchen and the secrets apps say they run."""
        for node in self.nodes:
            probe = dict(line.split("=", 1) for line in (text(f"kitchen-probe-{node}.txt") or "").splitlines() if "=" in line)
            if probe.get("generation"):
                see("app_version", node=node, namespace="default", app="soak-kitchen", version=probe["generation"],
                    process=probe.get("nonce"))
            if number(probe.get("now")) is not None:
                see("clock", node=node, node_s=number(probe["now"]))
        for name, node, namespace, app in (
                *((f"secrets-node-{node}.json", node, "default", "soak-secret") for node in self.nodes),
                ("secrets-namespace.json", None, "soak-secret", "soak-secret-ns")):
            answer = document(name)
            words = dict(line.split(" ", 1) for line in str((answer or {}).get("output") or "").splitlines() if " " in line)
            if words.get("generation"):
                see("app_version", node=node, namespace=namespace, app=app, version=words["generation"],
                    process=words.get("start"), boot=words.get("boot"),
                    values={key: words[key] for key in ("enc", "provider") if key in words})

    def requests(self):
        """The ingress probe's disruptions."""
        for event in self.rows("ingress/events.jsonl"):
            probe, kind, at = event.get("probe"), event.get("kind"), int(event.get("ts", 0) * 1000)
            fields = dict(probe=probe, app=PROBES.get(probe))
            if kind == "failed":
                errors = [event.get("first_error"), event.get("last_error")]
                self.observe("requests_failed", event["first"] * 1000, at, 0, **fields, count=event["count"],
                             first_ms=int(event["first"] * 1000), last_ms=int(event["last"] * 1000),
                             error="; ".join(dict.fromkeys(filter(None, errors))))
            elif kind == "result" and event.get("ok") is False:
                began = at - int((event.get("total_s") or 0) * 1000)
                self.observe("requests_failed", began, at, 0, **fields, count=1, first_ms=began, last_ms=began,
                             error=str(event.get("error") or "the answer was cut short"))
            elif kind == "version":
                self.observe("served_version", at, at, 0, **fields, **{"from": event.get("from"), "to": event.get("to")})
            elif kind == "closed":
                self.observe("connection", at, at, 0, **fields, state="closed", reason=event.get("reason"))
            elif kind == "connected":
                self.observe("connection", at, at, 0, **fields, state="open", gap_s=event.get("gap"))

    def standby(self):
        for sample in self.rows("standby/samples.jsonl"):
            standby, at = sample.get("standby"), sample.get("t", 0) * 1000
            if isinstance(standby, dict):
                self.observe("standby", at, at, node=sample.get("home"), app=STANDBY_APP, state=standby.get("state"),
                             standby_node=standby.get("node"), copy_age_s=standby.get("copy_age_secs"),
                             max_loss_s=standby.get("max_loss_secs"))

    def failovers(self):
        """The failovers the soak made: the ledger before, after, and the copy the old home kept."""
        ons = self.power_logs("on")
        for slot in self.rows("failover/slots.jsonl"):
            cut, home, target = slot.get("cut_at"), slot.get("from"), slot.get("to")
            if not isinstance(cut, int):
                continue
            began = slot["t"] * 1000
            done = next((event["ts"] for event in self.events if event.get("phase") == "feature:failover:failover"
                         and event["ts"] >= cut), None)
            before = slot.get("pre") or {}
            if isinstance(before.get("seq"), int):
                self.observe("ledger", began, cut * 1000, ledger=STANDBY_APP, copy="live", node=home, highest=before["seq"])
            back = next((epoch for epoch, node in ons if node == home and epoch >= cut), done)
            summary = node_loss.parse_summary(slot.get("ledger"))
            serving = slot.get("serving_after")
            if summary and back and isinstance(serving, int):
                self.observe("ledger", (cut + serving) * 1000, back * 1000, copy="live", node=target,
                             **ledger_fields(summary))
            if done is None:
                continue
            if isinstance(slot.get("move"), dict):
                self.observe("failover", cut * 1000, done * 1000, **failover(slot["move"]))
            for path, text in (slot.get("tombstones") or {}).items():
                summary = node_loss.parse_summary(text)
                if summary:
                    self.observe("ledger", cut * 1000, done * 1000, copy="kept_aside", node=home, path=path,
                                 **ledger_fields(summary))
            for name, boot in (slot.get("boots") or {}).items():
                if boot and name.endswith("+"):
                    self.observe("node_process", cut * 1000, done * 1000, node=name[:-1], boot=boot)
                elif boot:
                    self.observe("node_process", began, cut * 1000, node=name, boot=boot)

    # --- the whole history ----------------------------------------------------------

    def convert(self):
        sources = {entry.get("source") for entry in self.live}
        harness_live, jobs_live = "soak" in sources, "jobs" in sources
        parts = [self.standby_cuts, self.controller_changes, self.isolation, lambda: self.jobs(jobs_live),
                 self.snapshots, self.requests, self.standby, self.failovers]
        if not harness_live:
            parts = [self.faults, self.changes] + parts
        for part in parts:
            try:
                part()
            except (KeyError, TypeError, ValueError, AttributeError, IndexError) as error:
                name = getattr(part, "__name__", "jobs").strip("<>").replace("lambda", "jobs")
                self.missing.append(f"part of the {name}: the evidence isn't as expected ({type(error).__name__}: {error})")
        if not harness_live:
            self.missing.append(ONLY_LIVE[0])
        if not jobs_live:
            self.missing.append(ONLY_LIVE[1])
        if not any(entry.get("kind") in ("network_split", "link_cut", "packet_loss") for entry in self.live):
            self.missing.append(NO_SPLIT)
        if not (self.evidence / "changes.jsonl").exists():
            self.missing.append(NO_CHANGES)
        self.recorder_errors()
        return self.header(harness_live)

    def recorder_errors(self):
        lines = (self.text("history-live.jsonl.err") or "").splitlines()
        if lines:
            count = sum(line.startswith(ERROR) for line in lines) or len(lines)
            self.missing.append(f"{count} recorder error{'s' if count > 1 else ''} during the run: "
                                "changes, answers, faults or job observations may be missing")

    def header(self, live):
        metadata = self.metadata
        started = metadata.get("started_at")
        run = {"event": "run", "source": "evidence", "format": FORMAT, "harness": "v02-soak", "live": live,
               "run": f"{self.evidence.name}@{started}", "nodes": self.nodes,
               "missing": list(NEVER_RECORDED) + sorted(set(self.missing))}
        optional = {"tier": metadata.get("tier"), "schedule": metadata.get("schedule"), "version": metadata.get("versions"),
                    "seed": self.document("choices.json", {}).get("seed"),
                    "started_ms": started and started * 1000,
                    "finished_ms": metadata.get("finished_at") and metadata["finished_at"] * 1000}
        run.update({key: value for key, value in optional.items() if value is not None})
        return run


def present(**fields):
    """FIELDS without those the source had no value for."""
    return {key: value for key, value in fields.items() if value is not None}


def number(text):
    return int(text) if re.fullmatch(r"\d+", str(text or "")) else None


def sections(text):
    """`@@ PATH` headings and what follows each."""
    found, path = {}, None
    for line in (text or "").splitlines():
        if line.startswith("@@ "):
            path = line[3:]
            found[path] = ""
        elif path is not None:
            found[path] += line + "\n"
    return found


def ledger_fields(summary, ledger=STANDBY_APP):
    """A node_loss.py ledger summary in the format's words."""
    fields = dict(ledger=ledger, lines=summary["lines"], torn=summary["torn"], jumps=summary["gaps"],
                  repeats=summary["dups"],
                  sessions=[dict(writer=run["run"], boot=run["boot"], first=run["first"], last=run["last"],
                                 lines=run["count"], first_node_s=run["first_t"], last_node_s=run["last_t"])
                            for run in summary["runs"]], first_misplaced=0)
    # `LINE:BEFORE->FOUND`, for the first line that doesn't carry on from the one before.
    bad = re.fullmatch(r"(\d+):.*->(.*)", summary["bad"] or "")
    if bad:
        fields.update(first_misplaced=int(bad[1]), misplaced_text=bad[2][:80])
    if summary["runs"]:
        fields["highest"] = max(run["last"] for run in summary["runs"])
    return fields


def failover(move):
    """The cluster's own record of a failover in the format's words."""
    app = (move.get("replica") or {}).get("app") or {}
    facts = move.get("failover") or {}
    fields = {"app": f"{app.get('namespace')}/{app.get('name')}", "from": move.get("source"), "to": move.get("target"),
              "phase": move.get("phase"), "automatic": facts.get("automatic"),
              "decided_node_ms": move.get("requested_at_unix_ms"),
              "copy_taken_node_ms": (facts.get("cut") or {}).get("taken_at_unix_ms"),
              "max_loss_s": facts["max_loss_ms"] // 1000 if facts.get("max_loss_ms") else None,
              "said_loss_ms": facts.get("loss_bound_ms")}
    return {key: value for key, value in fields.items() if value is not None}


def client_lines(path):
    """The lines of a client program's own file as (time, line), read as they're needed: a
    final tier's is about 100 MB. A torn line is dropped."""
    last = 0
    try:
        with open(path) as handle:
            for line in handle:
                try:
                    entry = json.loads(line)
                except ValueError:
                    continue
                last = max(last, entry.get("wall_ms", 0))
                yield last, line if line.endswith("\n") else line + "\n"
    except FileNotFoundError:
        return


def convert(evidence, out):
    """Write EVIDENCE's history to OUT, in about the order things happened.
    Returns how many lines it holds."""
    converter = Converter(evidence)
    header = converter.convert()
    entries = converter.live + converter.entries
    calls = {entry["id"]: entry.get("wall_ms", 0) for entry in entries if entry["event"] == "call"}

    def when(entry):
        return entry.get("wall_ms", calls.get(entry.get("id"), 0))

    # A stable sort: lines of one moment stay in the order they were made.
    ordered = sorted(((when(entry), entry) for entry in entries), key=lambda pair: pair[0])
    others = ((at, json.dumps(entry, sort_keys=True) + "\n") for at, entry in ordered)
    out = Path(out)
    partial = out.with_name(out.name + ".new")
    count = 2
    with partial.open("w") as file:
        file.write(json.dumps(header, sort_keys=True) + "\n")
        for _, line in heapq.merge(client_lines(Path(evidence) / "council-history.jsonl"),
                                   client_lines(Path(evidence) / "changes.jsonl"), others, key=lambda pair: pair[0]):
            file.write(line)
            count += 1
        file.write(json.dumps({"event": "end", "source": "evidence", "lines": count}) + "\n")
    partial.replace(out)
    return count


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("evidence", type=Path)
    parser.add_argument("--out", type=Path, help="default: EVIDENCE/history.jsonl")
    args = parser.parse_args(argv)
    out = args.out or args.evidence / "history.jsonl"
    count = convert(args.evidence, out)
    print(f"torture history: {count} lines in {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
