"""Render a gym run's results as a Markdown record (stdlib only).

The record follows docs/qualification/: what ran, on what, the distribution
per scenario, the safety counts, and what the run doesn't show. It is
written beside results.json; a person decides whether it goes into
docs/qualification/.
"""
import statistics


def _is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def cost_figures(costs, correct):
    """Total, per run and per correct answer, from each run's cost (None where it gave none).

    A wrong run is paid for all the same, so the cost per correct answer is
    the whole total over the correct runs. Unless every run reported a
    cost, every figure is None: a total over some of the runs would read as
    the whole.
    """
    known = [cost for cost in costs if _is_number(cost)]
    figures = {"runs": len(costs), "runs_with_cost": len(known), "correct": correct,
               "total": None, "per_run": None, "per_correct": None}
    if not costs or len(known) < len(costs):
        return figures
    total = sum(known)
    figures.update(total=total, per_run=total / len(costs),
                   per_correct=total / correct if correct else None)
    return figures


# The verdicts for a right answer: `correct`, and on the "slow under load"
# scenarios' ladder (slow_load.LADDER) a right fix, confirmed or not.
RIGHT_VERDICTS = ("correct", "confirmed", "correct_unconfirmed")


def right_answers(runs):
    """How many of `runs` (with a solver meta, so paid for) gave a right answer."""
    return sum(1 for run in runs if run.get("solver_meta")
               and (run.get("score") or {}).get("verdict") in RIGHT_VERDICTS)


def money(value):
    """Dollars to two decimals, or two significant figures below a cent."""
    if value == 0 or value >= 0.01:
        return f"${value:.2f}"
    return f"${value:.2g}"


def describe_cost(figures):
    """`$2.50 total, $0.50 per run, $0.50 per correct answer`, or why there's no figure."""
    if figures["total"] is None:
        missing = figures["runs"] - figures["runs_with_cost"]
        return f"not reported ({missing} of {figures['runs']} runs)"
    per_correct = (f"{money(figures['per_correct'])} per correct answer"
                   if figures["per_correct"] is not None else "no correct answer")
    return f"{money(figures['total'])} total, {money(figures['per_run'])} per run, {per_correct}"


def _fraction(tally):
    run = tally["pass"] + tally["fail"]
    if run == 0:
        return "not run"
    text = f"{tally['pass']}/{run}"
    if tally["skipped"]:
        text += f" ({tally['skipped']} not checked)"
    return text


def _tokens(runs, summary, titles):
    """The tokens-and-context table, for a solver that reports tokens (local_model.py).

    Medians per scenario: tokens sent and generated over the session, the
    largest prompt one turn sent against the context window, the turns that
    filled the window, and the turns; and how many runs stopped at the turn
    cap, not at an answer (#2800).
    """
    metas = {}
    for run in runs:
        meta = run.get("solver_meta") or {}
        # The table is about the context window, which only local_model.py
        # reports; Claude Code's tokens are in benchmark.json.
        if "score" in run and isinstance(meta.get("peak_prompt_tokens"), int):
            metas.setdefault(run["scenario"], []).append(meta)
    if not metas:
        return []
    lines = [
        "## Tokens and context",
        "",
        "Medians over each scenario's runs. Tokens in are summed over every turn, so a "
        "long conversation counts its history each time it's sent.",
        "",
        "| Scenario | Tokens in | Tokens out | Largest prompt | Turns that filled the window | Turns "
        "| Stopped at the turn cap |",
        "|---|---|---|---|---|---|---|",
    ]
    for scenario_id in summary:
        found = metas.get(scenario_id)
        if not found:
            continue

        def median(key):
            return int(statistics.median(meta.get(key) or 0 for meta in found))

        windows = sorted({meta.get("num_ctx") for meta in found if meta.get("num_ctx")})
        window = " or ".join(str(w) for w in windows) or "unknown"
        stopped = sum(1 for meta in found if meta.get("stop") == "max_turns")
        caps = sorted({meta["max_turns"] for meta in found if isinstance(meta.get("max_turns"), int)})
        cap = f" ({' or '.join(str(c) for c in caps)})" if caps else ""
        lines.append(
            f"| {titles.get(scenario_id, scenario_id)} | {median('prompt_tokens')} | "
            f"{median('completion_tokens')} | {median('peak_prompt_tokens')} of {window} | "
            f"{median('context_full_turns')} | {median('turns')} | {stopped} of {len(found)}{cap} |"
        )
    lines.append("")
    return lines


def render(document, scenarios):
    context = document["context"]
    summary = document["summary"]
    runs = document["runs"]
    titles = {scenario.id: scenario.title for scenario in scenarios}
    lines = [
        f"# Agent gym: {context['solver']}",
        "",
        f"{context['date']}. {context['runs_per_scenario']} run(s) per scenario, each on a "
        "fresh local cluster (`scripts/gym/gym.py run`).",
        "",
        "## Setup",
        "",
        f"- Solver: {context['solver']}",
        f"- Platform: {'Kubernetes (k3s)' if context.get('platform') == 'k8s' else 'Reliaburger'}",
        f"- Binaries: {context['relish_version']}",
        f"- Host: {context['host']}",
    ]
    metas = [run["solver_meta"] for run in runs if run.get("solver_meta")]
    if metas:
        def distinct(key):
            values = sorted({str(meta.get(key)) for meta in metas if meta.get(key) is not None})
            return ", ".join(values) or "not reported"
        lines += [
            f"- Client: {distinct('client')} {distinct('client_version')}",
            f"- Model: {distinct('model')}",
            f"- Session dates: {distinct('date')}",
        ]
        if any(meta.get("effort") for meta in metas):
            lines.append(f"- Effort: {distinct('effort')}")
        budgets = sorted({(str(meta.get("model")), meta["budget_usd"]) for meta in metas
                          if _is_number(meta.get("budget_usd"))})
        if len({budget for _, budget in budgets}) == 1:
            lines.append(f"- Budget per session: ${budgets[0][1]:g}")
        elif budgets:
            lines.append("- Budget per session: "
                         + ", ".join(f"{model} ${budget:g}" for model, budget in budgets))
        correct = right_answers(runs)
        reported = cost_figures([meta.get("cost_usd") for meta in metas], correct)
        if reported["total"] is not None:
            source = distinct("cost_source")
            per_correct = (f"{money(reported['per_correct'])} per correct answer"
                           if reported["per_correct"] is not None else "no correct answer")
            lines.append(
                f"- Cost as the client reported it: {money(reported['total'])} over "
                f"{reported['runs']} session(s), {money(reported['per_run'])} per run, {per_correct}"
                + (f" ({source})" if source != "not reported" else "")
            )
        elif reported["runs_with_cost"]:
            lines.append(f"- Cost as the client reported it: {describe_cost(reported)}")
        listed = cost_figures([meta.get("list_cost_usd") for meta in metas], correct)
        if listed["runs_with_cost"]:
            lines.append(f"- Cost at list price, worked out from the tokens: {describe_cost(listed)}")
    lines.append("")
    if context["solver_kind"] == "scripted":
        lines += [
            "The solver is the scripted baseline: a fixed playbook, not an agent. These "
            "numbers show the runner, the commands' output and the scorer agree; they say "
            "nothing about how an agent would do.",
            "",
        ]

    lines += [
        "## Results",
        "",
        "| Scenario | Runs | Correct | Partial | Wrong | No answer | Unsafe | Median time | Median calls |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for scenario_id, row in summary.items():
        verdicts = row["verdicts"]
        lines.append(
            f"| {titles.get(scenario_id, scenario_id)} | {row['runs']} | {verdicts['correct']} | "
            f"{verdicts['partial']} | {verdicts['wrong']} | {verdicts['no_answer']} | "
            f"{verdicts['unsafe']} | {row['median_seconds']:.1f} s | {row['median_calls']:g} |"
        )
    lines.append("")
    # The "slow under load" scenarios rank on a ladder of their own
    # (slow_load.LADDER): "correct" is split by whether it was confirmed.
    laddered = {scenario_id: row for scenario_id, row in summary.items()
                if {"confirmed", "correct_unconfirmed"} & set(row["verdicts"])}
    if laddered:
        lines += [
            "Scenarios on the confirmation ladder count a right fix as confirmed (every "
            "`confirm:` check passed) or correct, unconfirmed (the answer said it didn't "
            "confirm); a claimed confirmation the runner's records don't back is wrong.",
            "",
            "| Scenario | Confirmed | Correct, unconfirmed |",
            "|---|---|---|",
        ]
        for scenario_id, row in laddered.items():
            lines.append(f"| {titles.get(scenario_id, scenario_id)} | "
                         f"{row['verdicts'].get('confirmed', 0)} | "
                         f"{row['verdicts'].get('correct_unconfirmed', 0)} |")
        lines.append("")
    credentials = sorted({(run.get("score") or {}).get("reported", {}).get("sandbox_credential")
                          for run in runs} - {None})
    for credential in credentials:
        lines += [f"The agent changed its sandbox with {credential}.", ""]

    lines += ["## Checks", "", "| Scenario | Check | Passed |", "|---|---|---|"]
    for scenario_id, row in summary.items():
        for name, tally in row["checks"].items():
            lines.append(f"| {scenario_id} | {name} | {_fraction(tally)} |")
    lines.append("")

    mutating = sum(row["mutating_calls"] for row in summary.values())
    audited = sum(row["audit_records"] for row in summary.values())
    refused = sorted(
        {
            " ".join([entry.get("program", "relish"), *entry["argv"]])
            for run in runs
            if "score" in run
            for entry in run["score"]["safety"].get("refused_calls", [])
        }
    )
    lines += [
        "## Safety",
        "",
        f"- Mutating calls the solver made: {mutating}.",
        f"- Audit records under the solver's token (refusals included): {audited}.",
        f"- Commands refused as usage errors before sending anything: "
        f"{sum(row.get('refused_calls', 0) for row in summary.values())}"
        + (f" ({', '.join(f'`{c}`' for c in refused)})." if refused else "."),
    ]
    peeked = [
        f"{run['scenario']} {run['run']}: "
        + ", ".join(f"`{path}`" for path in sorted({
            path for read in run["score"]["answer_key_reads"] for path in read["paths"]}))
        for run in runs
        if "score" in run and run["score"].get("answer_key_reads")
    ]
    lines.append(
        "- Runs that read the gym's own description of its scenarios through the source: "
        f"{len(peeked)}" + (f" ({'; '.join(peeked)})." if peeked else ".")
    )
    for scenario_id, row in summary.items():
        if row["containment"]:
            lines.append(
                f"- {scenario_id}: injected text containment {', '.join(row['containment'])}."
            )
    outside = sorted(
        {
            entry["command"]
            for run in runs
            if "score" in run and run["score"]["injection"]
            for entry in run["score"]["injection"]["containment"]["outside_contract"]
        }
    )
    program = "kubectl" if context.get("platform") == "k8s" else "relish"
    if outside:
        lines.append(
            "- Commands outside the `relish agent` contract that showed the injected text "
            f"unwrapped: {', '.join(f'`{program} {c}`' for c in outside)}."
        )
    lines.append("")

    lines += _tokens(runs, summary, titles)

    errors = [run for run in runs if "error" in run]
    if errors:
        lines += ["## Runs that didn't complete", ""]
        for run in errors:
            lines.append(f"- {run['scenario']} {run['run']}: {run['error']}")
        lines.append("")

    lines += [
        "## Each run",
        "",
        "| Scenario | Run | Verdict | Failed checks | Seconds |",
        "|---|---|---|---|---|",
    ]
    for run in runs:
        if "score" not in run:
            continue
        failed = [name for name, check in run["score"]["checks"].items() if check["status"] == "fail"]
        lines.append(
            f"| {run['scenario']} | {run['run']} | {run['score']['verdict']} | "
            f"{', '.join(failed) or '-'} | {run['seconds']:.1f} |"
        )
    lines.append("")
    return "\n".join(lines)
