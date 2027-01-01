"""The standby failover lane's checks (#2114, the 0.4.2 plan's "Standby
failover" fault kind): power off the home of a standby-protected volume app
and see it serve again from the standby, having lost no more than its
window, with never two writers, and the old home back as the standby.

sustained/features/failover.sh, on odd cycles (1, 5, ... compressed), reads soak-standby's ledger
(sustained/node-loss.sh) on its home, powers the home off, waits until the
app is ready on another node, sums the new home's ledger up, finds the
failover's move record, powers the old home back on and waits until it's
the standby again. Each attempt is one JSON line in failover-slots.jsonl:

  {"t", "cycle", "from", "to", "cut_at" (when the power went), "pre"
   ({"seq", "t"}: the ledger's last line read before the cut),
   "serving_after", "rejoined_after" (seconds, None when it never did),
   "boots" ({node: boot id}), "move" (the failover's MoveRecord),
   "ledger" (LEDGER_SUMMARY of the new home's ledger), "tombstones"
   ({path: summary} of the copies the old home kept aside), "skip" or
   "error" (why there was no failover to judge)}

and every settle and heavy check brings failover-moves.jsonl (every
failover the cluster recorded, whoever made it: the soak's own power-offs
can make one too) and, at heavy checks, failover-ledger.txt (the live
ledger's summary) and failover-tombstones.txt.

"Never two writers" is read from data: the ledger names the node and the
run of every write, and no run may write after another started; a copy the
old home kept aside may hold nothing written after the leader decided the
failover. The loss is read from the ledger too: the last line the old home
wrote that the new home has, against when the power went.

New in 0.4.2's gate, so on probation (maintainer decision, 5 December 2026).
A candidate without automatic failover (0.4.2 group 4), or a run without the
standby lane that applies soak-standby, drops the lane at setup with that
reason.
"""
import json

import node_loss
import sustained_check

PROBATION = True

# How long after the power goes the app must answer again from the standby:
# the leader waits FAILOVER_AFTER (120 s Dead in gossip, src/moves/
# writer_lease.rs) after gossip's suspicion (about 6 s), then a round (2 s),
# the activation and the start. The rest is slack, to be cut once the first
# fast pass has measured it.
SERVE_BOUND = 300
# How long after the old home is powered on it must be the standby again
# with a current copy: an incremental send against the activated cut, within
# a copy interval, plus a seeding's slack.
REJOIN_BOUND = 420


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def facts(move):
    """(cut_age_s, max_loss_s, cut_taken_s, decided_s) of a failover record."""
    failover = (move or {}).get("failover") or {}
    cut = failover.get("cut") or {}
    return (int(failover.get("cut_age_ms") or 0) // 1000, int(failover.get("max_loss_ms") or 0) // 1000,
            int(cut.get("taken_at_unix_ms") or 0) // 1000, int((move or {}).get("requested_at_unix_ms") or 0) // 1000)


def over_window(move):
    """Whether a failover's record says it may have lost more than max_loss:
    `loss_bound_ms`, from the cut to the home's last word and the writer
    lease it may have written under after it. Only an operator's failover may
    (#3385); window_problems fails an automatic one."""
    failover = (move or {}).get("failover") or {}
    max_loss = int(failover.get("max_loss_ms") or 0)
    return bool(max_loss) and int(failover.get("loss_bound_ms") or 0) > max_loss


def window_problems(move):
    """max_loss is the limit on what an automatic failover may lose (#3385):
    its record must never say more."""
    failover = (move or {}).get("failover") or {}
    if not failover.get("automatic") or not over_window(move):
        return []
    return [f"the leader failed over by itself with up to {int(failover['loss_bound_ms']) // 1000} s of writes to "
            f"lose, past the app's {int(failover['max_loss_ms']) // 1000} s max_loss"]


def tombstone_problems(tombstones, decided):
    """A copy the old home kept aside may hold nothing written after the
    failover was decided: anything later came from a second writer."""
    problems = []
    for path, text in sorted((tombstones or {}).items()):
        summary = node_loss.parse_summary(text)
        if summary is None or not summary["runs"]:
            continue
        last = max(run["last_t"] for run in summary["runs"])
        if decided and last > decided + node_loss.CLOCK_SKEW:
            problems.append(f"two writers: {path} holds a write at {last}, {last - decided} s after the failover "
                            f"was decided")
    return problems


def slot_problems(record, app="soak-standby", serve_bound=SERVE_BOUND, lost="lost power"):
    """Everything wrong with one failover the lane made, as sentences. The
    failover-recovery profile (failover_recovery.py) judges its own
    failovers with this too, for its own app, and with a longer bound where
    its fault restarts the leader's wait."""
    problems = []
    move = record.get("move")
    serving = record.get("serving_after")
    if serving is None:
        problems.append(f"{app} wasn't serving again {serve_bound} s after {record.get('from')} {lost}")
    elif serving > serve_bound:
        problems.append(f"{app} served again after {serving} s, over the {serve_bound} s bound")
    if not isinstance(move, dict):
        problems.append("no failover record names the app")
        return problems
    problems += window_problems(move)
    cut_age, max_loss, taken, decided = facts(move)
    summary = node_loss.parse_summary(record.get("ledger"))
    if summary is None:
        problems.append("the new home's ledger couldn't be read")
    else:
        problems += node_loss.ledger_problems(summary)
        before = [run for run in summary["runs"] if run["first_t"] < decided]
        if not before:
            problems.append("the new home's ledger holds nothing written before the failover")
        else:
            last_old = max(run["last_t"] for run in before)
            last_seq = max(run["last"] for run in before)
            # Time the app was down before the cut isn't time it lost.
            held_to = node_loss.complete_to(node_loss.parse_summary(record.get("ledger_before")), last_seq, last_old)
            cut_at = record.get("cut_at")
            if isinstance(cut_at, int):
                loss = cut_at - held_to
                if max_loss and loss > max_loss + node_loss.CLOCK_SKEW:
                    problems.append(f"the failover lost {loss} s of writes, past the app's {max_loss} s max_loss")
                if loss > cut_age + node_loss.CLOCK_SKEW + node_loss.LINE_EVERY:
                    problems.append(f"the failover lost {loss} s of writes, more than the {cut_age} s its record "
                                    f"names")
            if taken and held_to < taken - node_loss.LINE_EVERY - node_loss.CLOCK_SKEW:
                problems.append(f"the cut taken at {taken} holds writes only up to {last_old}")
            pre = record.get("pre") or {}
            if (isinstance(pre.get("seq"), int) and isinstance(pre.get("t"), int) and taken
                    and pre["t"] <= taken - node_loss.CLOCK_SKEW and pre["seq"] > last_seq):
                problems.append(f"write {pre['seq']}, read at {pre['t']} before the cut was taken at {taken}, "
                                f"isn't on the new home (it ends at {last_seq})")
    problems += tombstone_problems(record.get("tombstones"), decided)
    rejoined = record.get("rejoined_after")
    if rejoined is None:
        problems.append(f"{record.get('from')} didn't come back as the standby within {REJOIN_BOUND} s")
    elif rejoined > REJOIN_BOUND:
        problems.append(f"{record.get('from')} came back as the standby after {rejoined} s, over {REJOIN_BOUND} s")
    return problems


def judge_slots(state, text):
    """Each failover the lane made, once."""
    found = []
    seen = state.setdefault("slots_seen", [])
    for line in (text or "").splitlines():
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if not isinstance(record, dict) or not isinstance(record.get("t"), int) or record["t"] in seen:
            continue
        seen.append(record["t"])
        if record.get("skip"):
            bump(state, "skipped")
            continue
        if record.get("error"):
            bump(state, "slots_failed")
            found.append(sustained_check.finding("failover", "fail", record["error"], record.get("from")))
            continue
        problems = slot_problems(record)
        if isinstance(record.get("serving_after"), int):
            state["serving_max"] = max(state.get("serving_max", 0), record["serving_after"])
        cut_at = record.get("cut_at")
        summary = node_loss.parse_summary(record.get("ledger"))
        _, _, _, decided = facts(record.get("move"))
        if summary and isinstance(cut_at, int):
            before = [run["last_t"] for run in summary["runs"] if run["first_t"] < decided]
            if before:
                state["loss_max"] = max(state.get("loss_max", 0), cut_at - max(before))
        if problems:
            bump(state, "slots_failed")
            found.append(sustained_check.finding("failover", "fail", "; ".join(problems), record.get("from")))
        else:
            bump(state, "slots_ok")
    return found


def judge_moves(state, text):
    """Every failover the cluster recorded, the soak's own power-offs' too,
    counted once each. An automatic one whose record says it may have lost
    more than max_loss fails (window_problems). The copies they left aside are judged against when each
    was decided (judge_tombstones)."""
    found = []
    seen = state.setdefault("moves_seen", {})
    for line in (text or "").splitlines():
        try:
            move = json.loads(line)
        except ValueError:
            continue
        if not isinstance(move, dict) or move.get("mode") != "failover" or str(move.get("id")) in seen:
            continue
        seen[str(move.get("id"))] = facts(move)[3]
        bump(state, "failovers")
        if (move.get("failover") or {}).get("automatic"):
            bump(state, "automatic")
        if over_window(move):
            bump(state, "over_window")
        for problem in window_problems(move):
            bump(state, "window_problems")
            found.append(sustained_check.finding("max-loss", "fail", f"move {move.get('id')}: {problem}"))
    return found


def judge_ledger(state, text):
    """The live ledger at a heavy check: each problem once."""
    summary = node_loss.parse_summary(text)
    if summary is None:
        return []
    bump(state, "ledger_reads")
    found = []
    reported = state.setdefault("ledger_reported", [])
    for problem in node_loss.ledger_problems(summary):
        if problem in reported:
            continue
        reported.append(problem)
        bump(state, "writer_problems")
        found.append(sustained_check.finding("two-writers", "fail", problem))
    return found


def parse_tombstones(text):
    """failover-tombstones.txt: `@@ PATH` then that copy's summary."""
    sections, path = {}, None
    for line in (text or "").splitlines():
        if line.startswith("@@ "):
            path = line[3:].strip()
            sections[path] = ""
        elif path is not None:
            sections[path] += line + "\n"
    return sections


def judge_tombstones(state, text):
    """Each copy kept aside against the failover that made it (its name ends
    `.move-tombstone-mID-eEPOCH`), once each."""
    found = []
    reported = state.setdefault("tombstones_reported", [])
    decided_by_move = state.get("moves_seen", {})
    for path, summary in parse_tombstones(text).items():
        if path in reported or ".move-tombstone-m" not in path:
            continue
        move = path.rsplit(".move-tombstone-m", 1)[1].split("-", 1)[0]
        decided = decided_by_move.get(move)
        if not decided:
            continue
        problems = tombstone_problems({path: summary}, decided)
        reported.append(path)
        for problem in problems:
            bump(state, "writer_problems")
            found.append(sustained_check.finding("two-writers", "fail", problem))
    return found


def findings(state, snapshot, now, fault_window):
    read = sustained_check.read
    return (judge_moves(state, read(snapshot, "failover-moves.jsonl"))
            + judge_slots(state, read(snapshot, "failover-slots.jsonl"))
            + judge_ledger(state, read(snapshot, "failover-ledger.txt"))
            + judge_tombstones(state, read(snapshot, "failover-tombstones.txt")))


def failovers_owed(metadata):
    """The cycles with a node loss (node_loss.losses_owed)."""
    return node_loss.losses_owed(metadata)


def required(metadata):
    return {"feature:failover:failover": failovers_owed(metadata)}


def gates(state, metadata, elapsed):
    get = state.get
    owed = failovers_owed(metadata)
    return [
        dict(feature="Standby failover",
             check=f"a powered-off home's app serves from the standby within {SERVE_BOUND} s, loses no more than "
                   f"max_loss or its recorded window by the ledger, and the old home is the standby again "
                   f"within {REJOIN_BOUND} s",
             observed=f"{get('slots_ok', 0)} failovers, {get('slots_failed', 0)} failed, {get('skipped', 0)} "
                      f"skipped; slowest {get('serving_max', '-')} s, most lost {get('loss_max', '-')} s",
             required=f"≥ {owed}, 0 failed",
             verdict="PASS" if get("slots_ok", 0) >= owed and not get("slots_failed") else "FAIL"),
        dict(feature="Standby failover",
             check="never two writers: the ledger's runs never interleave, and no copy kept aside holds a write "
                   "made after its failover was decided",
             observed=f"{get('failovers', 0)} failovers recorded ({get('automatic', 0)} automatic, "
                      f"{get('over_window', 0)} that may have lost more than max_loss); "
                      f"{get('ledger_reads', 0)} ledger reads, {get('writer_problems', 0)} writer problems",
             required="0 writer problems",
             verdict="PASS" if not get("writer_problems") else "FAIL"),
        dict(feature="Standby failover",
             check="no automatic failover's record says it may have lost more than max_loss",
             observed=f"{get('automatic', 0)} automatic, {get('window_problems', 0)} past max_loss",
             required="0 past max_loss",
             verdict="PASS" if not get("window_problems") else "FAIL"),
    ]
