#!/usr/bin/env python3
"""The failover-recovery profile's scenarios and checks (#2114, the 0.4.2
plan's gate row "`failover-recovery` profile": Bun crashes at each phase, a
leader change, the zombie home, the home returning mid-failover; and spike
F1's m3, a grant that lands late).

qualify-failover-recovery.sh runs a standby-protected app, `failover-ledger`,
on a three-node quickstart cluster: a ledger line a second on a managed
volume (node_loss.py says what the ledger is), its home and its standby on
the two nodes with Btrfs volumes. Each scenario breaks the cluster one way
while the app writes, waits for it to settle, and writes one JSON line:

  {"scenario", "t", "home", "standby", "bystander", "leader" (before the
   fault), "cut_at" (when the fault began: the home lost power, was cut off
   or had its Bun frozen), "pre" ({"seq", "t"}: the ledger's last line read
   before it), "fault" ({"kind", "node", "at", and what the scenario saw:
   "phase" (the failover record's phase, or the standby's state, when the
   fault landed), "in_flight" and "resumed_at" for a frozen Bun}),
   "takeovers" ([{"node", "at", "after"}]: each leader the scenario lost,
   when, and the seconds until a node led a later term, None when none was
   seen to), "withheld" (where the app is left to a person: {"watched_until",
   "wtf": the failover-withheld finding's details, "inspect": what `relish
   inspect` says}),
   "serving_after" (seconds from cut_at until the app served on a node
   other than the home, or on the home again where nothing fails over),
   "rejoined_after" (seconds from when the old home was back until it was
   the standby with a current copy), "serving_end" (the nodes serving the
   app once the scenario settled), "boots" ({node: boot id}, the old home's
   after it came back as "NODE+"), "move" (the failover's record),
   "failovers" (how many failover records the app gained), "ledger"
   (LEDGER_SUMMARY of the serving copy at the end), "copies" ({path:
   summary} of every copy of the volume on the old home at the end: what it
   kept aside, and its live copy if it still has one), "standby_copies" (the
   same on the other labelled node), "ledger_before" (LEDGER_SUMMARY of the
   home's live copy before the fault), or "error"}

Every scenario, failover or not, must end on a ledger that continues the
earlier one (#3454): the same runs from the same first lines, back no further
than the cut the failover's record names, or not at all where nothing failed
over. An app started on a new, empty volume serves and writes too, so "it
serves again" proves nothing about its data. Where nothing fails over, the app
must also end on the home it had.

Every scenario that fails over is judged as the soak's failover lane judges
one (soak_features/failover.py's slot_problems: served within its bound,
loss within max_loss and the record's window by the ledger, the old home the
standby again, no write in a copy kept aside after the decision), and on top
of that: no two writers' runs overlapping across every ledger read (the
serving copy and every copy on both labelled nodes), exactly one node
serving at the end, exactly one failover, and the check its fault is there
for. Run as a script it judges a scenarios.jsonl
(`judge FILE`), lists the scenarios (`scenarios`), or splits the copies a
node printed (`copies`).
"""
import json
import random
import re
import sys

import node_loss
import sustained_check

APP = "failover-ledger"

# src/moves/writer_lease.rs (test_failover_recovery.py reads them from
# there): the lease, the silence the leader waits for (the lease and its
# margin) and how long gossip must call the home dead.
LEASE = 60
SILENCE = 80
FAILOVER_AFTER = 120
# What the shortest window allows a new leader to take over in
# (src/standby/spec.rs).
LEADER_TAKEOVER = 10

# The app's window: the shortest an app may state (src/standby/spec.rs's
# MIN_MAX_LOSS). A scenario whose fault makes a new leader while the old one
# waits needs a wider one (`max_loss`): the new leader can't know when the
# old one last heard the home, so it counts what may be lost to its own
# takeover, minutes after the home died, and at the shortest window it
# leaves that failover to a person (#3385).
MAX_LOSS = "3m"
WIDE_MAX_LOSS = "10m"

FAULTS = ("power-off", "bun-kill", "power-on", "partition", "freeze")

# A failover record's phases before it ends (src/moves/types.rs, kebab-case).
OPEN_PHASES = ("activation-authorised", "active", "source-independent")

SCENARIOS = [
    dict(name="power-off", fault="power-off", target="home", phase=None, fails_over=True,
         proves="The baseline: the home loses power, the leader fails the app over to its standby once gossip "
                "has called the home dead for failover_after and the lease and its margin have passed, the "
                "app serves from the standby within its window, and the old home comes back as the standby."),
    dict(name="home-leads", fault="power-off", target="home", phase="home-led", fails_over=True,
         proves="The home loses power while it's also the leader, at the shortest window: the next leader "
                "counts what may be lost to its own takeover, and the app still fails over by itself."),
    dict(name="standby-crash-waiting", fault="bun-kill", target="standby", phase="waiting", fails_over=True,
         max_loss=WIDE_MAX_LOSS,
         proves="The standby's Bun crashes while the leader is still waiting out the home's silence. Its "
                "copy and its record survive the restart, and the failover still happens, once."),
    dict(name="standby-crash-activating", fault="bun-kill", target="standby", phase="open", fails_over=True,
         proves="The standby's Bun crashes the moment the failover is committed, while it makes the cut the "
                "live volume and starts the app. The restarted Bun finishes the activation from its receipt, "
                "never on an empty volume, and the app starts once."),
    dict(name="leader-crash-waiting", fault="bun-kill", target="leader", phase="waiting", fails_over=True,
         max_loss=WIDE_MAX_LOSS,
         proves="A leader change mid-failover: the leader's Bun crashes just before it would decide. The next "
                "leader trusts no silence it didn't see: it counts failover_after again from its own "
                "takeover (spike F1's m4), then fails over once."),
    # Three times in a full run: a home back after gossip forgot it once lost
    # its app to the other labelled node, in a race that isn't lost every time
    # (#3454).
    dict(name="leader-lost-waiting", fault="bun-kill", target="leader", phase="waiting", fails_over=False,
         withheld=True, times=3,
         proves="The same leader change at the shortest window, where it can't fit: the next leader can't know "
                "when the home went quiet, so the loss it must allow for is past max_loss. It leaves the app "
                "to a person, `relish wtf` and `relish inspect` say why with the sum, and the app runs again "
                "on its home once that's back."),
    dict(name="leader-crash-committing", fault="bun-kill", target="leader", phase="open", fails_over=True,
         proves="The leader's Bun crashes the moment its failover entry is committed, before it learns the "
                "outcome. The next leader reads the entry, writes no second one, and the app serves from "
                "the standby."),
    dict(name="new-home-crash-serving", fault="bun-kill", target="standby", phase="completed", fails_over=True,
         proves="The new home's Bun crashes once the app serves there, before the old home is back. The app "
                "keeps its one home and its epoch, and the old home still rejoins as the standby."),
    dict(name="old-home-crash-rejoining", fault="bun-kill", target="home", phase="seeding", fails_over=True,
         proves="The old home's Bun crashes while it's being made the standby again (its copy kept aside, "
                "an incremental send under way). It never starts the app, and becomes a current standby."),
    dict(name="home-returns-waiting", fault="power-on", target="home", phase="waiting", fails_over=False,
         proves="The home comes back before failover_after: nothing fails over, the home takes a fresh lease "
                "and runs the app again, and the standby stays the standby."),
    dict(name="home-returns-committing", fault="power-on", target="home", phase="open", fails_over=True,
         proves="The home comes back the moment the failover is committed, mid-failover. Its placement "
                "checkpoint still names it, but it never starts the app without a lease granted since this "
                "boot, and the leader refuses it one: it rejoins as the standby."),
    dict(name="zombie-partitioned", fault="partition", target="home", phase=None, fails_over=True,
         proves="The zombie home: cut off from both peers with its Bun and its container running. Its "
                "workload owner stops the app by its writer lease, before the leader's wait for the lease and "
                "its margin ends, so there's never a second writer; healed, it rejoins as the standby."),
    dict(name="zombie-hung-bun", fault="partition", target="home", phase=None, fails_over=True,
         proves="The zombie home with a hung Bun (SIGSTOP) as well as cut off: the workload owner outlives "
                "Bun and stops the app by the lease on its own."),
    dict(name="late-grant", fault="freeze", target="home", phase="after-decision", fails_over=True,
         proves="Spike F1's m3: the home's Bun freezes with a renewal in flight and resumes only after the "
                "failover is committed, so the grant lands the instant it's back in touch, before it hears "
                "of the new placement. The lease runs from when the renewal was sent, so the late grant has "
                "already run out: nothing restarts on the old home."),
]

BY_NAME = {scenario["name"]: scenario for scenario in SCENARIOS}


def failover_module():
    return sustained_check.feature_modules()["failover"]


def decided_at(record):
    """When the leader decided the failover, in seconds, or None."""
    move = record.get("move")
    if not isinstance(move, dict) or not move.get("requested_at_unix_ms"):
        return None
    return int(move["requested_at_unix_ms"]) // 1000


def parse_copies(text):
    """A node's `@@ PATH` sections, each followed by LEDGER_SUMMARY's output."""
    return failover_module().parse_tombstones(text)


def old_home_writes(record):
    """The last time the old home (its boot before the fault) wrote to any
    copy of the volume it kept, or None when no copy could be read."""
    boot = (record.get("boots") or {}).get(record.get("home"))
    last = None
    for text in (record.get("copies") or {}).values():
        summary = node_loss.parse_summary(text)
        for run in (summary or {}).get("runs", ()):
            if boot is None or run["boot"] == boot:
                last = run["last_t"] if last is None else max(last, run["last_t"])
    return last


def writer_overlaps(record):
    """Two writers, read across every ledger the scenario collected (the
    serving copy, every copy on the old home and on the other labelled
    node): runs whose times overlap. A run seen in two copies (the part a
    cut carried over) is one run, its times the union of both."""
    runs = {}
    texts = [record.get("ledger")] + list((record.get("copies") or {}).values()) \
        + list((record.get("standby_copies") or {}).values())
    for text in texts:
        for run in (node_loss.parse_summary(text) or {}).get("runs", ()):
            seen = runs.setdefault(run["run"], dict(run))
            seen["first_t"] = min(seen["first_t"], run["first_t"])
            seen["last_t"] = max(seen["last_t"], run["last_t"])
    ordered = sorted(runs.values(), key=lambda run: run["first_t"])
    found = []
    for index, earlier in enumerate(ordered):
        for later in ordered[index + 1:]:
            if later["first_t"] < earlier["last_t"] - node_loss.CLOCK_SKEW:
                found.append(f"two writers overlap: run {later['run']} (boot {later['boot'][:8]}) started at "
                             f"{later['first_t']}, while run {earlier['run']} (boot {earlier['boot'][:8]}) wrote "
                             f"until {earlier['last_t']}")
    return found


def continuity_problems(record):
    """Whether the ledger that serves at the end continues the one the home
    wrote before the fault, as sentences. It may have gone back to the cut the
    failover started from, and no further; without a failover it must hold
    every line (#3454)."""
    before = node_loss.parse_summary(record.get("ledger_before"))
    after = node_loss.parse_summary(record.get("ledger"))
    if after is None:
        return ["the serving copy's ledger couldn't be read, so nothing shows it continues the earlier one"]
    if before is None or not before["runs"]:
        return ["the ledger before the fault couldn't be read, so nothing shows the app kept its data"]
    first, now_first = before["runs"][0], after["runs"][0] if after["runs"] else None
    if now_first is None or any(now_first[key] != first[key] for key in ("run", "first", "first_t")):
        began = "is empty" if now_first is None else \
            f"starts at line {now_first['first']}, written at {now_first['first_t']} by run {now_first['run']}"
        return [f"the app lost its data: its ledger {began}, and the one it had before the fault starts at line "
                f"{first['first']}, written at {first['first_t']} by run {first['run']}"]
    # The newest line both hold.
    kept, kept_t = 0, 0
    for had, has in zip(before["runs"], after["runs"]):
        if any(has[key] != had[key] for key in ("run", "first", "first_t")):
            break
        kept = min(had["last"], has["last"])
        kept_t = has["last_t"] if has["last"] <= had["last"] else had["last_t"]
        if has["last"] != had["last"]:
            break
    newest = before["runs"][-1]
    if kept >= newest["last"]:
        return []
    move = record.get("move")
    facts = (move.get("failover") or {}) if isinstance(move, dict) else {}
    taken = int((facts.get("cut") or {}).get("taken_at_unix_ms") or 0) // 1000
    back = f"the ledger goes back to line {kept}, written at {kept_t}; it had reached line {newest['last']} before the fault"
    if not int(record.get("failovers") or 0) or not taken:
        return [f"{back}, and no failover explains that"]
    if node_loss.complete_to(before, kept, kept_t) < taken - node_loss.LINE_EVERY - node_loss.CLOCK_SKEW:
        return [f"{back}, and the failover's cut, taken at {taken}, holds later writes than that"]
    return []


def phase_problem(scenario, record):
    """Whether the fault landed where its scenario says, as a sentence, or None."""
    rule = scenario["phase"]
    fault = record.get("fault") or {}
    decided = decided_at(record)
    if rule is None:
        return None
    seen = fault.get("phase")
    if rule == "home-led":
        if record.get("leader") != record.get("home"):
            return f"the fault missed its phase: {record.get('leader') or 'nobody'} led, not the home"
        return None
    if rule == "waiting":
        at = fault.get("at")
        if not isinstance(at, int):
            return "the fault missed its phase: it never happened"
        if decided is not None and at >= decided:
            return f"the fault missed its phase: it landed at {at}, after the leader decided at {decided}"
        return None
    if rule == "open":
        if seen not in OPEN_PHASES:
            return f"the fault missed its phase: the failover record was {seen or 'not there'} when it landed"
        return None
    if rule == "completed":
        if seen != "completed":
            return f"the fault missed its phase: the failover record was {seen or 'not there'}, not completed"
        return None
    if rule == "seeding":
        if seen != "seeding":
            return f"the fault missed its phase: the old home's standby was {seen or 'not there'}, not seeding"
        return None
    if rule == "after-decision":
        resumed = fault.get("resumed_at")
        if not isinstance(resumed, int) or decided is None or resumed < decided:
            return f"the fault missed its phase: Bun resumed at {resumed}, before the failover at {decided}"
        return None
    return f"unknown phase rule {rule}"


def serve_bound(scenario, record):
    """How long after cut_at the app must serve again: the soak's bound, and
    for a leader that crashed while waiting, as long again as it had waited."""
    bound = failover_module().SERVE_BOUND
    fault = record.get("fault") or {}
    if scenario["name"] == "leader-crash-waiting" and isinstance(fault.get("at"), int):
        bound += max(fault["at"] - int(record.get("cut_at") or fault["at"]), 0)
    return bound


def withheld_problems(record):
    """What's wrong with how an app was left to a person: not watched for as
    long as the new leader waits, or no notice with the sum."""
    found = []
    withheld = record.get("withheld") or {}
    fault = record.get("fault") or {}
    watched = int(withheld.get("watched_until") or 0) - int(fault.get("at") or 0)
    if watched < FAILOVER_AFTER + SILENCE:
        found.append(f"the new leader was watched for {max(watched, 0)} s, under the {FAILOVER_AFTER + SILENCE} s "
                     f"that show it would have failed over by now")
    for where, text in (("wtf", " ".join(withheld.get("wtf") or []) if isinstance(withheld.get("wtf"), list)
                         else str(withheld.get("wtf") or "")), ("inspect", str(withheld.get("inspect") or ""))):
        if not re.search(rf"up to [0-9][0-9smhd ]* of writes, past its max_loss of {MAX_LOSS}", text):
            found.append(f"`relish {where}` didn't say the failover may lose more than its max_loss of {MAX_LOSS}, "
                         f"with the sum: {text.strip() or 'nothing'}")
    return found


def problems(record):
    """Everything wrong with one scenario, as sentences."""
    name = record.get("scenario")
    scenario = BY_NAME.get(name)
    if scenario is None:
        return [f"unknown scenario {name!r}"]
    if record.get("error"):
        return [f"the scenario couldn't run: {record['error']}"]
    found = writer_overlaps(record) + continuity_problems(record)
    serving = record.get("serving_end") or []
    if len(serving) != 1:
        found.append(f"{APP} served from {len(serving)} nodes once the scenario settled ({', '.join(serving)}), "
                     f"not one")
    failovers = int(record.get("failovers") or 0)
    if not scenario["fails_over"]:
        if failovers and scenario.get("withheld"):
            found.append("the leader failed it over by itself, though that may lose more than its max_loss")
        elif failovers:
            found.append(f"the leader failed over a home that was back before failover_after ({failovers} "
                         f"failover{'s' if failovers != 1 else ''})")
        summary = node_loss.parse_summary(record.get("ledger"))
        if summary is None:
            found.append("the serving copy's ledger couldn't be read")
        else:
            found += node_loss.ledger_problems(summary)
        if serving and serving != [record.get("home")]:
            found.append(f"{APP} came back on {', '.join(serving)}, not on {record.get('home')}, where its data is, "
                         f"though nothing failed it over")
        if scenario.get("withheld"):
            found += withheld_problems(record)
        problem = phase_problem(scenario, record)
        return found + ([problem] if problem else [])
    if failovers != 1:
        found.append(f"{failovers} failovers for one loss of the home, not one")
    lost = "lost power" if scenario["fault"] == "power-off" else f"had its fault ({scenario['fault']})"
    found += failover_module().slot_problems(
        dict(record, **{"from": record.get("home"),
                        "tombstones": {path: text for path, text in (record.get("copies") or {}).items()
                                       if ".move-tombstone-" in path}}),
        app=APP, serve_bound=serve_bound(scenario, record), lost=lost)
    problem = phase_problem(scenario, record)
    if problem:
        found.append(problem)
    decided = decided_at(record)
    fault = record.get("fault") or {}
    if name == "leader-crash-waiting" and decided is not None and isinstance(fault.get("at"), int):
        if decided < fault["at"] + FAILOVER_AFTER - node_loss.CLOCK_SKEW:
            found.append(f"the new leader trusted a silence it didn't see: it decided {decided - fault['at']} s "
                         f"after the old leader crashed, under failover_after ({FAILOVER_AFTER} s)")
    if name == "home-returns-committing":
        again = (record.get("boots") or {}).get(f"{record.get('home')}+")
        summary = node_loss.parse_summary(record.get("ledger")) or {"runs": []}
        runs = list(summary["runs"])
        for text in (record.get("copies") or {}).values():
            runs += (node_loss.parse_summary(text) or {"runs": []})["runs"]
        if not again:
            found.append(f"no boot id after it came back for {record.get('home')}: can't tell whether it ran "
                         f"the app again")
        elif any(run["boot"] == again for run in runs):
            found.append(f"{record.get('home')} ran the app again after it came back mid-failover")
    if scenario["fault"] in ("partition", "freeze"):
        cut = int(record.get("cut_at") or 0)
        last = old_home_writes(record)
        if last is None:
            found.append("no copy of the old home's ledger to read its last write from")
        elif last > cut + LEASE + node_loss.CLOCK_SKEW:
            found.append(f"{record.get('home')} wrote at {last}, {last - cut} s after it was cut off: past its "
                         f"writer lease ({LEASE} s from a renewal sent before the cut)")
        if decided is not None and decided < cut + SILENCE - node_loss.CLOCK_SKEW:
            found.append(f"the leader failed over {decided - cut} s after the home went silent, before the lease "
                         f"and its margin ({SILENCE} s) had passed")
    return found


def takeover_notes(record):
    """How long each takeover took, and, where the new leader then failed the
    app over, until when it counted what may be lost: the record's bound is
    the cut to that moment, and the lease."""
    found = []
    decided = decided_at(record)
    move = record.get("move") if isinstance(record.get("move"), dict) else {}
    facts = move.get("failover") or {}
    bound, taken = facts.get("loss_bound_ms"), (facts.get("cut") or {}).get("taken_at_unix_ms")
    takeovers = record.get("takeovers") or []
    for index, takeover in enumerate(takeovers):
        after = takeover.get("after")
        if after is None:
            found.append(f"no new leader seen after {takeover.get('node')} was lost")
            continue
        line = f"a new leader {after:.1f} s after {takeover.get('node')} was lost"
        if (index == len(takeovers) - 1 and bound and taken and decided is not None
                and takeover["at"] < decided):
            line += f" (it counted what may be lost to {round((taken + bound) / 1000) - LEASE - takeover['at']} s after)"
        if after > LEADER_TAKEOVER:
            line += f", longer than the {LEADER_TAKEOVER} s the shortest window allows"
        found.append(line)
    return found


def notes(record):
    """What a reader of the record should know that isn't a failure."""
    found = takeover_notes(record)
    fault = record.get("fault") or {}
    if record.get("scenario") == "late-grant" and fault.get("in_flight") is True:
        found.append("a request to the leader was in flight when Bun froze (`ss` can't tell a renewal from "
                     "another call); its answer waited in the socket until Bun thawed")
    if record.get("scenario") == "late-grant" and fault.get("in_flight") is False:
        found.append("no renewal was in flight when Bun froze: the scenario still checks that nothing restarts "
                     "on the old home, but no late grant reached it")
    move = record.get("move")
    if isinstance(move, dict) and failover_module().over_window(move):
        found.append("the failover's record says it may have lost more than max_loss")
    return found


def judge_lines(text):
    """One verdict per scenario line. A line from before the script read the
    ledger ahead of each fault has no "ledger_before": the scenario before it
    left that ledger, so its "ledger" stands in."""
    verdicts = []
    earlier = None
    for line in (text or "").splitlines():
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if not isinstance(record, dict):
            continue
        if "ledger_before" not in record and earlier is not None:
            record["ledger_before"] = earlier
        earlier = record.get("ledger") or earlier
        found = problems(record)
        verdicts.append(dict(scenario=record.get("scenario"), verdict="FAIL" if found else "PASS",
                             detail="; ".join(found), notes="; ".join(notes(record))))
    return verdicts


def rounds_of(names, rounds, seed):
    """NAMES, ROUNDS times over, each round in an order of its own."""
    found = []
    for number in range(rounds):
        order = list(names)
        random.Random(f"{seed}-{number}").shuffle(order)
        found += order
    return found


def lost_seconds(record):
    """How many seconds of writes the failover lost: from the last line of the
    old home's run that the new home has to the last one the old home wrote,
    both by the old home's clock. None when either can't be read."""
    kept = {run["run"]: run["last_t"] for run in (node_loss.parse_summary(record.get("ledger")) or {}).get("runs", ())}
    lost = [run["last_t"] - kept[run["run"]] for text in (record.get("copies") or {}).values()
            for run in (node_loss.parse_summary(text) or {}).get("runs", ()) if run["run"] in kept]
    return max(lost) if lost else None


def totals(text):
    """One sentence about a run's failovers, for the record."""
    records = [record for record in map(json.loads, filter(str.strip, text.splitlines())) if record.get("failovers")]
    if not records:
        return "No failover happened."
    failovers = sum(int(record["failovers"]) for record in records)
    served = [record["serving_after"] for record in records if isinstance(record.get("serving_after"), int)]
    lost = [lost_seconds(record) for record in records]
    known = [seconds for seconds in lost if seconds is not None]
    return (f"{failovers} failovers in {len(records)} scenarios. Slowest to serve again: "
            f"{f'{max(served)} s' if served else 'unknown'}. Most writes lost: "
            f"{f'{max(known)} s' if known else 'unknown'}, and {len(lost) - len(known)} that can't be told.")


def leader_of(nodes):
    """The leader's name in `relish nodes -o json`, or None."""
    names = [node.get("node_id") for node in nodes if isinstance(node, dict) and node.get("is_leader")]
    return names[0] if len(names) == 1 else None


def withheld_details(report):
    """The details of `relish wtf -o json`'s failover-withheld finding about
    the app."""
    for finding in (report.get("warnings") or []) if isinstance(report, dict) else ():
        if (isinstance(finding, dict) and finding.get("id") == "failover-withheld"
                and APP in str(finding.get("title"))):
            return finding.get("details") or []
    return []


def failovers_since(moves, since_ms):
    """The app's failover records requested at or after SINCE_MS, oldest first."""
    found = []
    for move in node_loss.failover_moves(moves or []):
        replica = move.get("replica") or {}
        app = replica.get("app") if isinstance(replica, dict) else None
        name = app.get("name") if isinstance(app, dict) else str(app or "")
        if name == APP and int(move.get("requested_at_unix_ms") or 0) >= since_ms:
            found.append(move)
    return found


def serving_nodes(instances, exclude=()):
    """The nodes the cluster reports serving the app on, leaving out EXCLUDE."""
    return sorted({row.get("node") for row in instances if isinstance(row, dict) and row.get("app_name") == APP
                   and (row.get("namespace") or "default") == "default" and row.get("state") in node_loss.SERVING
                   and row.get("node") not in exclude})


def read_json(path, default):
    try:
        with open(path) as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return default


def main(arguments):
    command = arguments[0] if arguments else ""
    if command == "leader" and len(arguments) == 2:
        leader = leader_of(read_json(arguments[1], []))
        if leader is None:
            return 1
        print(leader)
        return 0
    if command == "standby" and len(arguments) == 2:
        print(json.dumps(node_loss.standby_evidence(read_json(arguments[1], []), app=APP)))
        return 0
    if command == "term" and len(arguments) == 2:
        print(int(read_json(arguments[1], {}).get("term") or 0))
        return 0
    if command == "leads-after" and len(arguments) == 3 and arguments[2].isdigit():
        council = read_json(arguments[1], {})
        return 0 if council.get("role") == "leader" and int(council.get("term") or 0) > int(arguments[2]) else 1
    if command == "withheld" and len(arguments) == 2:
        print(json.dumps(withheld_details(read_json(arguments[1], {}))))
        return 0
    if command == "serving" and len(arguments) >= 2:
        print(" ".join(serving_nodes(read_json(arguments[1], []), exclude=arguments[2:])))
        return 0
    if command in ("failover", "failovers") and len(arguments) == 3 and arguments[2].isdigit():
        found = failovers_since(read_json(arguments[1], []), int(arguments[2]))
        print(json.dumps(found[0] if found else None) if command == "failover" else len(found))
        return 0
    if command == "scenarios":
        for scenario in SCENARIOS:
            print(scenario["name"])
        return 0
    if command == "rounds" and len(arguments) >= 4 and arguments[1].isdigit():
        print("\n".join(rounds_of(arguments[3:], int(arguments[1]), arguments[2])))
        return 0
    if command == "pause" and len(arguments) == 3:
        print(random.Random(f"{arguments[1]}-pause-{arguments[2]}").randint(0, 60))
        return 0
    if command == "totals" and len(arguments) == 2:
        with open(arguments[1]) as handle:
            print(totals(handle.read()))
        return 0
    if command == "times" and len(arguments) == 2 and arguments[1] in BY_NAME:
        print(BY_NAME[arguments[1]].get("times", 1))
        return 0
    if command == "window" and len(arguments) == 2 and arguments[1] in BY_NAME:
        print(BY_NAME[arguments[1]].get("max_loss", MAX_LOSS))
        return 0
    if command == "proves" and len(arguments) == 2 and arguments[1] in BY_NAME:
        print(BY_NAME[arguments[1]]["proves"])
        return 0
    if command == "copies":
        print(json.dumps(parse_copies(sys.stdin.read()), sort_keys=True))
        return 0
    if command == "judge" and len(arguments) == 2:
        try:
            with open(arguments[1]) as handle:
                text = handle.read()
        except OSError as error:
            print(f"can't read {arguments[1]}: {error}", file=sys.stderr)
            return 2
        verdicts = judge_lines(text)
        for verdict in verdicts:
            print(json.dumps(verdict, sort_keys=True))
        return 1 if not verdicts or any(verdict["verdict"] == "FAIL" for verdict in verdicts) else 0
    print("usage: failover_recovery.py scenarios | proves NAME | times NAME | window NAME | copies (sections on stdin) | judge FILE | "
          "leader NODES.json | term COUNCIL.json | leads-after COUNCIL.json TERM | withheld WTF.json | standby APPS.json | serving INSTANCES.json [EXCLUDE...] | "
          "failover|failovers MOVES.json SINCE_MS",
          file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
