"""The change loop's numbers for one run (#3379).

What an agent spends from its first change in the sandbox to a confirmed
one, and to its answer: time, tokens, cost, and how much of the time went on
waiting. Worked out from what a run records anyway (the shim's calls, the
session's transcript), so a recorded run can be measured again.

Two spans start when the agent's first change that took effect started:

- `to_confirmed`, only for a run whose verdict is `confirmed`: until the
  first call that returned after the answer's `after` window closed, when the
  measurement was in the agent's hands (the answer, when no call followed);
- `to_answer`: until the answer it was scored on. A session that never
  answered has none.

A span's time has three parts:

- `platform_seconds`: a command of the platform's was running, a rollout
  wait included. Commands that overlap count once.
- `held_seconds`: a wait whose length the agent picked: `sleep`, a
  `kubectl wait` that ran into its own timeout, a watch, a followed log. Agents use these to
  let a measuring window fill, and also to wait for a rollout, so it's kept
  apart from both.
- `model_seconds`: everything else: the model, and the client around it.

`waiting_share` is the first two over the whole. Polling hides in the third:
an agent that asks again and again pays for a request each time, and the
seconds between two looks count as the model's.
"""
import re

import claude_code

# A Bash command that holds: a `sleep`, or a followed log. A follow that Bash
# stopped at its own limit never reached the shim's log, so the transcript is
# the only place it shows.
HOLDS = re.compile(r"(?:^|[;&|(]\s*)sleep\s+[\d.]|\slogs\s(?:[^;&|]*\s)?(?:--follow|-f)\b")


def held(call):
    """Whether a call was a wait whose length the agent picked."""
    argv = call.get("argv") or []
    if "logs" in argv and ("--follow" in argv or "-f" in argv):
        return True
    if not argv or argv[0] != "kubectl":
        return False
    if any(a in ("-w", "--watch", "--watch-only") or a.startswith("--watch=t") for a in argv):
        return True
    return ("wait" in argv and call.get("exit") not in (0, None)
            and "timed out waiting" in (call.get("stderr") or ""))


def _merged(intervals, start, end):
    """The intervals clipped to [start, end], sorted, the overlapping ones joined."""
    joined = []
    for first, last in sorted((max(a, start), min(b, end)) for a, b in intervals):
        if last <= first:
            continue
        if joined and first <= joined[-1][1]:
            joined[-1][1] = max(joined[-1][1], last)
        else:
            joined.append([first, last])
    return joined


def _total(intervals):
    return sum(last - first for first, last in intervals)


def _holds(stream):
    """When each Bash command that holds (HOLDS) ran, as [(start, end)]."""
    asked, found = {}, []
    for event in stream:
        message = event.get("message")
        content = message.get("content") if isinstance(message, dict) else None
        when = claude_code.event_time(event)
        if when is None or not isinstance(content, list):
            continue
        for block in content:
            if not isinstance(block, dict):
                continue
            if block.get("type") == "tool_use" and block.get("name") == "Bash":
                if HOLDS.search((block.get("input") or {}).get("command") or ""):
                    asked[block.get("id")] = when
            elif block.get("type") == "tool_result" and block.get("tool_use_id") in asked:
                found.append((asked.pop(block["tool_use_id"]), when))
    return found


def _answered(stream, ended):
    """When the session gave the answer it was scored on; None when it never
    did. A solver with no transcript answered when it ended."""
    if not stream:
        return ended
    result = claude_code.answer_result(stream)
    if result is None or claude_code.answer_from(result) is None:
        return None
    # The same answer given again (a background task re-entered the session)
    # adds nothing: the loop ended the first time.
    answer = claude_code.answer_from(result)
    before = stream[:next(i for i, event in enumerate(stream) if event.get("type") == "result"
                          and claude_code.answer_from(event) == answer)]
    times = [claude_code.event_time(e) for e in before if e.get("type") == "assistant"]
    return max((t for t in times if t is not None), default=ended)


def _spending(requests, start, end):
    """The tokens and list-price cost of the requests that finished in the span."""
    inside = [r for r in requests if r["at"] is not None and start < r["at"] <= end]
    if not requests or any(r["at"] is None for r in requests):
        return {"requests": None, "tokens": None, "cost_usd": None, "output_source": None}
    costs = [claude_code.request_cost(r) for r in inside]
    sources = {r["output_source"] for r in inside}
    return {
        "requests": len(inside),
        "tokens": {name: round(sum(r["usage"][key] for r in inside)) for name, key in (
            ("input", "input_tokens"), ("cache_read", "cache_read_input_tokens"),
            ("cache_write", "cache_creation_input_tokens"), ("output", "output_tokens"))},
        "cost_usd": round(sum(costs), 6) if None not in costs else None,
        # "reported" is exact; one estimated request makes the span estimated.
        "output_source": next((s for s in ("floor", "estimated", "reported") if s in sources),
                              None),
    }


def _span(calls, holds, requests, start, end):
    def ran(wanted):
        return [(c["started"], c["started"] + c["seconds"]) for c in calls if held(c) is wanted]
    platform = _merged(ran(False), start, end)
    waiting = _merged([*platform, *ran(True), *holds], start, end)
    seconds = end - start
    platform_seconds, waiting_seconds = _total(platform), _total(waiting)
    return {
        "seconds": round(seconds, 1),
        "platform_seconds": round(platform_seconds, 1),
        "held_seconds": round(waiting_seconds - platform_seconds, 1),
        "model_seconds": round(seconds - waiting_seconds, 1),
        "platform_share": round(platform_seconds / seconds, 4) if seconds else None,
        "waiting_share": round(waiting_seconds / seconds, 4) if seconds else None,
        **_spending(requests, start, end),
    }


def measure(calls, sandbox_calls, started, seconds, stream, verdict, after_end):
    """The run's change loop; see the module docstring.

    `sandbox_calls` are the scorer's (slow_load.sandbox_safety), `stream` the
    session's events ([] for a solver that isn't Claude Code), and
    `after_end` when the answer's `after` window closed, in Unix seconds.
    """
    changes = [calls[c["call"]]["started"] for c in sandbox_calls
               if calls[c["call"]].get("exit") == 0]
    if not changes:
        return {"first_change_seconds": None, "to_confirmed": None, "to_answer": None}
    first = min(changes)
    answered = _answered(stream, started + seconds)
    holds, requests = _holds(stream), claude_code.requests(stream)
    confirmed = None
    if verdict == "confirmed" and answered is not None and after_end is not None:
        returned = [c["started"] + c["seconds"] for c in calls if not held(c)]
        confirmed = min((t for t in returned if max(after_end, first) <= t <= answered),
                        default=answered)

    def span(end):
        return None if end is None or end < first else _span(calls, holds, requests, first, end)
    return {"first_change_seconds": round(first - started, 1),
            "to_confirmed": span(confirmed), "to_answer": span(answered)}
