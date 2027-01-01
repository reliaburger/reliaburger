"""Where the time goes between an edit and its verdict (#3373): pure helpers.

`edit_to_verdict.py` changes one thing in an app, runs `relish apply --wait`
and watches the cluster meanwhile. It hands this module what it saw, every
time on one clock, and this module turns it into boundaries (`marks_from`),
the stretches between them (`stages_of`), the issue's nine waits (`waits_of`)
and tables.

The stages of one edit never overlap and add up to the whole loop. The nine
waits do overlap: wait 4 is made of a report, a tick and a poll, which are
waits 1, 2 and 3 as well, and wait 8 is a second report. A boundary nobody
saw isn't guessed: its stage is joined to the next one, `grant+pick-up`.
"""
import math
import re
import statistics
from collections import namedtuple

# The waits #3373 lists, by its numbers.
WAITS = {
    1: "the node's state report (every 5 s)",
    2: "the leader's reconcile tick (every 2 s)",
    3: "the node's placement poll (every 2 s)",
    4: "the replacement routed before the old instance goes (waits 1, 2 and 3 again)",
    5: "every node confirming it dropped the old instance (asked every 500 ms)",
    6: "the old instance draining and stopping",
    7: "the leader releasing the old address (asked every 1 s, up to 5 s)",
    8: "one more report before the leader calls the step finished (part of wait 1)",
    9: "`apply --wait` polling (every 1 s)",
}

# Waits made of other waits: never "the longest", or a timer counts twice.
COMPOSED = {4, 8}

# A surge-first rollout's wait for the report that names the new instance
# starts before the instance has passed its check, which can't be seen.
UNSEEN_CHECK = "routed-report"

# What the times through the service prove. Each is seconds from the edit.
SERVICE = {
    "first_new": "First answer from the new version, from any node",
    "new_everywhere": "The new version has answered on every node",
    "last_old": "Last answer from the old version, from any node",
}

# A stage ends at `mark`. `waits` is empty for work, as opposed to waiting.
Stage = namedtuple("Stage", "name mark waits what")

STAGES = {
    # The old instance goes first: a host app with a port on the process
    # runtime (#2599), and any app with a managed volume. Nothing is routed
    # before the old instance goes, so waits 4, 5 and 7 don't happen.
    "stop-first": (
        Stage("accept", "accepted", (), "sending the edit, and the council's commit"),
        Stage("grant", "granted", (2,), "the leader's next tick starts the rollout"),
        Stage("pick-up", "picked_up", (3,), "the node's next poll finds its placement"),
        Stage("old-stops", "old_gone", (6,), "the old instance drains and stops"),
        Stage("new-starts", "new_ready", (), "the new instance starts and passes its check"),
        Stage("deploy-ends", "deploy_done", (), "the node finishes its deploy"),
        Stage("report", "reported", (1, 8), "the node's next report reaches the leader"),
        Stage("release", "released", (2,), "the leader's next tick calls the rollout done"),
        Stage("routes", "routed", (3,), "every node's next poll brings the new route"),
        Stage("client", "verdict", (9,), "`apply --wait` asks again"),
    ),
    "surge-first": (
        Stage("accept", "accepted", (), "sending the edit, and the council's commit"),
        Stage("grant", "granted", (2,), "the leader's next tick starts the rollout"),
        Stage("pick-up", "picked_up", (3,), "the node's next poll finds its placement"),
        Stage("new-starts", "new_started", (), "the new instance starts"),
        # While its rollout waits for the route, the status keeps saying
        # "starting", so the moment the check passes can't be seen.
        Stage("routed-report", "first_report", (1, 4),
              "it passes its check, and the next report names it"),
        Stage("routed-rest", "old_retiring", (2, 3, 4),
              "the leader's tick and the node's poll that route to it"),
        Stage("withdrawal", "others_dropped", (5,), "every other node drops the old instance"),
        # A node confirms on its next placement poll, so wait 5 goes on after
        # the drop, and nothing shows when the drain takes over from it.
        Stage("old-stops", "old_gone", (5, 6),
              "every node confirms the drop, then the old instance drains and stops"),
        Stage("address-release", "deploy_done", (7,),
              "the leader releases the old address, and the node finishes its deploy"),
        Stage("report", "reported", (1, 8), "the node's next report reaches the leader"),
        Stage("release", "released", (2,), "the leader's next tick calls the rollout done"),
        Stage("routes", "routed", (3,), "every node's next poll brings the new route"),
        Stage("client", "verdict", (9,), "`apply --wait` asks again"),
    ),
}

ROLLOUT_STARTED = re.compile(r"scheduler: .*\brollout \d+ started\b")
ROLLOUT_ENDED = re.compile(r"scheduler: .*; completed$")
# `journalctl -o short-unix` puts the time a line was logged in front of it.
STAMP = re.compile(r"^(\d+\.\d+) ")
GONE = ("stopped", "failed", "exited")
# A report's arrival and the end of a deploy are read by two requests, so
# one can seem to beat the other by about a poll.
SAMPLE_SLACK = 0.05


class TimelineError(ValueError):
    """What was seen isn't one whole edit."""


def _first(samples, holds, after=-math.inf):
    """The time of the first sample from `after` on for which `holds` is true."""
    for at, *seen in samples:
        if at >= after and holds(*seen):
            return at
    return None


def _latest(times):
    """The last of `times`, or None when one of them was never seen."""
    times = list(times)
    return None if any(at is None for at in times) else max(times, default=None)


def _granted(samples, released):
    """When the leader logged the rollout's start, by the caller's clock.

    A log followed from a file arrives as it's written, so the arrival will
    do. journald is up to 250 ms late and its machine has its own clock, so
    there the time between the rollout's two lines is counted back from the
    moment the end was seen.
    """
    started = next((row for row in samples["log"] if ROLLOUT_STARTED.search(row[1])), None)
    if started is None:
        return None
    ended = next((row for row in samples["log"] if ROLLOUT_ENDED.search(row[1])), None)
    stamps = [STAMP.match(row[1]) for row in (started, ended) if row]
    if released is None or len(stamps) < 2 or None in stamps:
        return started[0]
    return released - (float(stamps[1][1]) - float(stamps[0][1]))


def marks_from(samples):
    """Each boundary's time, or None when it wasn't seen.

    `samples` holds `start` and `verdict`, the app's `node`, and what each
    watcher saw as [time, ...] rows whose first row predates the edit:
    `rollouts` (fingerprint, rolled out), `status` ({instance: state} on the
    app's node), `operations` ({deploy operation: finished}), `reports`
    ({node: arrival times}), `resolve` ({node: rows of {backend: healthy}})
    and `log` (Bun's log lines).
    """
    start, node = samples["start"], samples["node"]
    status, operations = samples["status"], samples["operations"]
    old = set(status[0][1]) if status else set()
    old_fingerprint = samples["rollouts"][0][1] if samples["rollouts"] else None
    earlier = set(operations[0][1]) if operations else set()

    def is_new(states, wanted=None):
        return any(name not in old and wanted in (None, state) for name, state in states.items())

    marks = {"start": start}
    marks["accepted"] = _first(samples["rollouts"], lambda fp, _: fp != old_fingerprint, start)
    marks["picked_up"] = _first(operations, lambda ops: bool(set(ops) - earlier), start)
    marks["old_retiring"] = _first(
        status, lambda states: any(states.get(name) != "ready" for name in old), start)
    others = [rows for name, rows in samples["resolve"].items() if name != node]
    marks["others_dropped"] = _latest(
        _first(rows, lambda backends: not any(backends.get(name) for name in old), start)
        for rows in others) if others else marks["old_retiring"]
    marks["old_gone"] = _first(
        status, lambda states: not any(states.get(name, "stopped") not in GONE
                                       for name in old), start)
    marks["new_seen"] = _first(status, is_new, start)
    marks["new_started"] = _first(status, lambda states: is_new(states, "starting"), start)
    marks["new_ready"] = _first(status, lambda states: is_new(states, "ready"), start)
    marks["deploy_done"] = _first(
        operations, lambda ops: any(done for name, done in ops.items() if name not in earlier),
        start)
    marks["released"] = _first(
        samples["rollouts"], lambda fp, done: done and fp != old_fingerprint, start)
    marks["granted"] = _granted(samples, marks["released"])
    arrivals = sorted(samples["reports"].get(node, []))
    began, done, released = marks["new_started"], marks["deploy_done"], marks["released"]
    # Reports are 5 s apart and a tick and a poll take at most 4 s, so the
    # last report before the app's own node routed to it is the one that
    # named it healthy.
    own_route = _first(samples["resolve"].get(node, []),
                       lambda backends: any(up for name, up in backends.items() if name not in old),
                       start)
    marks["first_report"] = max(
        (at for at in arrivals
         if began is not None and own_route is not None and began <= at <= own_route),
        default=None)
    marks["reported"] = max(
        (at for at in arrivals
         if done is not None and released is not None and done - SAMPLE_SLACK <= at <= released),
        default=None)
    marks["routed"] = _latest(
        _first(rows, lambda backends: any(up for name, up in backends.items() if name not in old),
               start)
        for rows in samples["resolve"].values())
    marks["verdict"] = samples["verdict"]
    return marks


def style_of(marks):
    """Whether the old instance stopped before the new one started."""
    if marks["new_seen"] is None:
        raise TimelineError("no new instance was seen: did the edit change anything?")
    if marks["old_gone"] is None:
        raise TimelineError("the old instance never went away")
    return "stop-first" if marks["old_gone"] <= marks["new_seen"] else "surge-first"


def stages_of(marks):
    """The edit's stages in order, as [{name, seconds, waits}], adding up to the whole.

    A boundary seen before the one it follows (two watchers, two requests)
    counts as reached at once: no stage is negative.
    """
    stages, reached = [], marks["start"]
    names, waits = [], []
    for stage in STAGES[style_of(marks)]:
        names.append(stage.name)
        waits.extend(wait for wait in stage.waits if wait not in waits)
        at = marks[stage.mark]
        if at is None:
            continue
        at = max(at, reached)
        stages.append({"name": "+".join(names), "seconds": at - reached, "waits": waits})
        reached, names, waits = at, [], []
    return stages


def waits_of(stages):
    """Seconds spent in each of the issue's waits, summed over an edit's stages.

    A wait with no stage never happened and is absent. A joined stage counts
    towards each of its waits, so read those as upper bounds.
    """
    totals = {}
    for stage in stages:
        for wait in stage["waits"]:
            totals[wait] = totals.get(wait, 0.0) + stage["seconds"]
    return totals


def report_times(stages):
    """(gap, paced): how far apart an edit's two reports were, and all the
    time that waited for one of them. None when it didn't need two.

    The first report names the new instance; the second finishes the step.
    Everything between them happens inside that gap, so taking a wait out
    from between doesn't bring the second one forward.
    """
    names = [stage["name"] for stage in stages]
    if UNSEEN_CHECK not in names or "report" not in names:
        return None
    first, last = names.index(UNSEEN_CHECK), names.index("report")
    seconds = [stage["seconds"] for stage in stages[first:last + 1]]
    return sum(seconds[1:]), sum(seconds)


def service_of(seen, start, new, old):
    """When the service itself changed version, as its callers saw it.

    `seen` is {node: {answer: [first time, last time, count]}}, asked from
    every node. The first new answer proves the new version serves; the last
    old one proves the old version no longer does. None when it wasn't seen.
    """
    firsts = [answers[new][0] - start if new in answers else None for answers in seen.values()]
    lasts = [answers[old][1] - start for answers in seen.values()
             if old in answers and answers[old][1] >= start]
    return {
        "first_new": min((at for at in firsts if at is not None), default=None),
        "new_everywhere": None if None in firsts else max(firsts, default=None),
        "last_old": max(lasts, default=None),
        "failed": sum(count for answers in seen.values()
                      for answer, (_, _, count) in answers.items() if answer not in (new, old)),
    }


def summarise(values):
    """n, median, p95 (nearest rank, so a value that was measured), range and mean."""
    ordered = sorted(values)
    if not ordered:
        return None
    return {
        "n": len(ordered),
        "median": statistics.median(ordered),
        "p95": ordered[math.ceil(0.95 * len(ordered)) - 1],
        "min": ordered[0],
        "max": ordered[-1],
        "mean": statistics.fmean(ordered),
    }


def summarise_cell(edits):
    """One matrix cell: the whole loop, each stage, each wait and the longest wait.

    `edits` is [{seconds, stages}]. `share` is a stage's or a wait's part of
    all the time the cell's edits took; the longest wait has the largest.
    """
    whole = sum(edit["seconds"] for edit in edits)
    stages, waits, carries = {}, {}, {}
    for edit in edits:
        for stage in edit["stages"]:
            stages.setdefault(stage["name"], []).append(stage["seconds"])
            carries[stage["name"]] = stage["waits"]
        for wait, seconds in waits_of(edit["stages"]).items():
            waits.setdefault(wait, []).append(seconds)

    def shared(values):
        return {**summarise(values), "share": sum(values) / whole if whole else 0.0}

    waited = {wait: shared(values) for wait, values in sorted(waits.items())}
    ranked = [wait for wait in waited if wait not in COMPOSED]
    styles = sorted({edit["style"] for edit in edits if edit.get("style")})
    reports = [times for times in (report_times(edit["stages"]) for edit in edits) if times]
    service = [edit["service"] for edit in edits if edit.get("service")]
    return {
        "report_gap": summarise([gap for gap, _ in reports]),
        "report_paced": summarise([paced for _, paced in reports]),
        "service": {key: summarise([times[key] for times in service if times[key] is not None])
                    for key in SERVICE} if service else {},
        "service_failed": sum(times["failed"] for times in service),
        "styles": styles,
        "loop": summarise([edit["seconds"] for edit in edits]),
        "stages": {name: {**shared(values), "waits": carries[name]}
                   for name, values in stages.items()},
        "waits": waited,
        "longest_wait": max(ranked, key=lambda wait: waited[wait]["share"], default=None),
    }


def _row(label, summary, share=True):
    cells = [label, str(summary["n"]), f"{summary['median']:.2f}", f"{summary['p95']:.2f}",
             f"{summary['min']:.2f} to {summary['max']:.2f}"]
    if share:
        cells.append(f"{summary['share'] * 100:.0f}%")
    return "| " + " | ".join(cells) + " |"


def _service_lines(cell):
    """The times through the service, when they were taken."""
    if not cell["service"]:
        return []
    lines = ["", "| Through the service | Edits | Median (s) | p95 (s) | Range (s) |", "|---|---|---|---|---|"]
    lines += [_row(what, cell["service"][key], share=False) if cell["service"][key]
              else f"| {what} | not seen | | | |" for key, what in SERVICE.items()]
    if cell["service_failed"]:
        lines += ["", f"{cell['service_failed']} requests got no answer from either version."]
    return lines


def render_cell(title, cell):
    """One cell as Markdown: the loop and its stages, then the nine waits."""
    what = {stage.name: stage.what for style in cell["styles"] or STAGES for stage in STAGES[style]}
    lines = [f"### {title}", "", "| | Edits | Median (s) | p95 (s) | Range (s) |",
             "|---|---|---|---|---|", _row("Whole loop", cell["loop"], share=False), "",
             "| Stage, in order | Edits | Median (s) | p95 (s) | Range (s) | Share |",
             "|---|---|---|---|---|---|"]
    for name, summary in cell["stages"].items():
        described = "; ".join(what[part] for part in name.split("+") if part in what)
        waits = ", ".join(str(wait) for wait in summary["waits"])
        lines.append(_row(name + (f": {described}" if described else "") + (f" (wait {waits})" if waits else ""), summary))
    lines += _service_lines(cell)
    if not cell["waits"]:
        return "\n".join(lines) + "\n"
    gap, paced = cell["report_gap"], cell["report_paced"]
    if gap:
        lines += ["", f"The report that named the new instance and the one that finished the step were "
                  f"{gap['min']:.2f} to {gap['max']:.2f} s apart ({gap['n']} edits). Everything up to the "
                  f"second report, from the new instance's start, took a median of {paced['median']:.2f} s "
                  f"of the loop's {cell['loop']['median']:.2f}."]
    lines += ["", "The waits overlap: a stage counts in each wait it's part of, so these rows can add up "
              "to more than the loop, and none can be subtracted from it.", "", "| Wait | Edits | Median (s) | p95 (s) | Range (s) | Share |",
              "|---|---|---|---|---|---|"]
    shared = {}
    for summary in cell["stages"].values():
        together = set(summary["waits"]) - COMPOSED
        for wait in together:
            shared.setdefault(wait, set()).update(together - {wait})
    for wait, described in WAITS.items():
        summary = cell["waits"].get(wait)
        label = f"{wait}. {described}"
        if shared.get(wait):
            label += "; at most: part shared with wait " + " and ".join(map(str, sorted(shared[wait])))
        if wait in (1, 4) and UNSEEN_CHECK in cell["stages"]:
            label += "; at most: from the new instance's start, before its first good probe"
        lines.append(_row(label, summary) if summary else f"| {label} | n/a | | | | |")
    if cell["longest_wait"]:
        lines += ["", f"Longest wait: {cell['longest_wait']}, {WAITS[cell['longest_wait']]}."]
    return "\n".join(lines) + "\n"
