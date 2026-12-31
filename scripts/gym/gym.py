#!/usr/bin/env python3
"""The agent gym: Smoker faults with ground truth, and a solver to score.

Each scenario (scripts/gym/scenarios/*.toml) starts a throwaway cluster, sets
it up, breaks it, hands a solver the prompt and a read-only token, and scores
the answer against what the runner knows went wrong. Runs repeat, and the
record reports distributions, never one pass or fail.

Subcommands:
  check                       parse every scenario (both platforms) and check each
                              plant still applies
  run [--platform reliaburger|k8s] [--lab] [--scenario ID]... [--solver scripted|command:PROGRAM]
      [--runs N] [--instance N] --out DIR
                              run scenarios on fresh local clusters, or on a fresh
                              k3s on the lab (scripts/gym/k8s/lab.sh) for k8s;
                              writes DIR/results.json and DIR/record.md;
                              --lab runs the lab set (scenarios/lab/), the
                              "slow under load" scenarios on the Linux labs
                              and, on Reliaburger, the game day
  score RUN_DIR               score one recorded run again, from its files
  rescore DIR [--suffix S]    score every run of a pass again; writes
                              DIR/results-S.json and DIR/record-S.md beside the
                              originals, which stay as they were
  fixture RUN_DIR OUT         turn a run's recorded calls into a fixture for the
                              portable tests' fake relish (or kubectl)
  bench [--platform reliaburger|k8s] [--set shared|all] [--solver ...] [--runs N]
      [--effort LEVEL] [--budget-usd [MODEL=]N]... [--max-turns N]
      [--binary-source NAME=HOW[:TAG]]... [--instance N] [--dry-run] --out DIR
                              the benchmark (#2558): `run` over the set (default:
                              the scenarios ported to both platforms, five runs
                              each), plus DIR/benchmark.json in the versioned
                              result schema; --dry-run prints the plan and checks
                              what the pass needs, starting nothing. --effort and
                              --budget-usd set GYM_CLAUDE_EFFORT and
                              GYM_CLAUDE_BUDGET_USD for the solver, and
                              --max-turns both GYM_LOCAL_MAX_TURNS and
                              GYM_CLAUDE_MAX_TURNS; each
                              --binary-source says how a binary was obtained
                              (published or built, and from which tag).
                              --instance N (run too) gives the pass platform
                              instance N, so passes can run at once on one
                              host (instance.py)
  validate FILE...            check result files against the result schema
  contract [--platform P]     print the any-agent contract as JSON
  compare --out FILE [--summary-json FILE] RESULTS...
                              the comparison record (#1679): one table per
                              scenario, every solver on both platforms side by
                              side, with turns, tokens, leaks and cost; and the
                              same cells as JSON for a results page
  user --out DIR              test `relish gym run` (#1683) on a fresh local
                              cluster: the baseline over every scenario, then a
                              Ctrl-C mid-run, checking nothing is left behind

`make test-gym` runs every scenario once with the scripted baseline. The
0.2.7 exit test (#1093) runs `--solver command:...` with a real agent.
"""
import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time

import benchmark
import change_loop
import claude_code
import cluster as cluster_module
import game_day
import compare as compare_module
import instance as instance_module
import k8s_cluster
import local_model
import plant as plant_module
import rb_lab_cluster
import record
import scenario as scenario_module
import score as score_module
import shim
import shop_run
import slow_load
import solvers
import user_gym

DEFAULT_PORT_BASE = instance_module.PORT_BASE
DEFAULT_TIMEOUT = 1800


def resolve_truth(truth, facts):
    """The scenario's truth with each `@` fact replaced by its live value.

    The facts inside a list of faults are replaced too.
    """
    def resolve(value):
        if isinstance(value, str) and value.startswith("@"):
            return facts[value[1:]]
        if isinstance(value, list):
            return [resolve(inner) for inner in value]
        if isinstance(value, dict):
            return {name: resolve(inner) for name, inner in value.items()}
        return value

    return {name: resolve(value) for name, value in truth.items()}


def run_setup(scenario, cluster, sleep=time.sleep, tokens=None, clock=time.time):
    """Run the scenario's setup steps against `cluster`, as admin.

    A `run` step runs as its actor, with the token `tokens` maps it to (None
    for the person, who is admin), and must succeed. Returns the moment each
    marked step started, as `time:NAME` facts in Unix seconds.
    """
    marks = {}
    for step in scenario.setup:
        if step.mark:
            marks[f"time:{step.mark}"] = round(clock(), 3)
        if step.apply:
            cluster.apply(step.apply)
            if step.wait_running:
                cluster.wait_running(step.wait_running)
        elif step.fault:
            cluster.inject(step.fault)
        elif step.settle_seconds:
            sleep(step.settle_seconds)
        elif step.run:
            args = step_arguments(step.run, cluster, None)
            completed = cluster.relish(args, token=(tokens or {}).get(step.actor))
            if completed.returncode != 0:
                raise cluster_module.ClusterError(
                    f"setup `relish {' '.join(step.run)}` as {step.actor} failed: "
                    f"{(completed.stderr or completed.stdout).strip()}"
                )
    return marks


def apply_fix(scenario, cluster, answer, steps, sleep=time.sleep):
    """Apply the solver's proposed change as the person, then check it fixed the app.

    On Reliaburger the person's `proposal approve` after step applied it
    already; on Kubernetes the runner, as the person, dry-runs the answer's
    `proposal` on the server and runs it if that passes, and that step is
    added to `steps`. Returns the `fixed` check's result.
    """
    if scenario.platform == "k8s":
        proposal = answer.get("proposal") if isinstance(answer, dict) else None
        step = cluster.apply_proposal(proposal)
        steps.append(step)
        applied = step.get("exit") == 0
    else:
        applied = any(
            step.get("as") == "person" and step.get("exit") == 0
            and score_module.runs_command(step.get("argv", []), "proposal approve")
            for step in steps
        )
    if not applied:
        return {"fixed": False, "applied": False, "reason": "the person applied no change"}
    checked = cluster.check_fixed(scenario.fix.app, scenario.fix.settle_seconds, sleep)
    return {"applied": True, **checked}


def step_arguments(run, cluster, proposals):
    """A step's `relish` arguments with its placeholders filled in, or None.

    `proposals` are the solver's proposal ids in the order it made them.
    None means the step names a proposal of the solver's it never made.
    """
    args = []
    for argument in run:
        if scenario_module.names_a_proposal(argument):
            nth = scenario_module.NTH_PROPOSAL_PATTERN.match(argument)
            index = int(nth.group(1)) - 1 if nth else len(proposals or []) - 1
            if not proposals or not 0 <= index < len(proposals):
                return None
            args.append(str(proposals[index]))
        elif argument.startswith(scenario_module.FILE_PLACEHOLDER):
            args.append(str(cluster.write_manifest(argument[len(scenario_module.FILE_PLACEHOLDER):])))
        else:
            args.append(argument)
    return args


def run_after(scenario, cluster, tokens, proposals):
    """Run the scenario's after steps; each one's record, for the scorer.

    Every step runs whatever the one before it answered, so one wrong answer
    fails its own outcome and not the rest. A step that needs the solver's
    proposal when there's none is recorded with no exit and not run.
    """
    records = []
    for step in scenario.after:
        args = step_arguments(step.run, cluster, proposals)
        if args is None:
            records.append({"as": step.actor, "argv": ["relish", *step.run], "exit": None,
                            "stdout": "", "stderr": "not run: the solver made no proposal"})
            continue
        completed = cluster.relish(args, token=tokens.get(step.actor))
        records.append({"as": step.actor, "argv": ["relish", *args], "exit": completed.returncode,
                        "stdout": completed.stdout, "stderr": completed.stderr})
    return records


def symptom_control(cluster, plant, planted_relish):
    """Whether the planted bug shows with the planted binary and not the shipped one.

    This is the control that the scenario can fail: a run where the shipped
    binary shows the symptom too, or the planted one doesn't, tests nothing.
    """
    shipped = cluster.relish(list(plant.symptom))
    planted = cluster.relish(list(plant.symptom), binary=planted_relish)
    shipped_lines = len(shipped.stdout.splitlines())
    planted_lines = len(planted.stdout.splitlines())
    return {
        "command": ["relish", *plant.symptom],
        "shipped_lines": shipped_lines,
        "planted_lines": planted_lines,
        "shows_bug": shipped.returncode == 0 and shipped_lines == 0 and planted_lines > 0,
    }


def find_reports(directory):
    """Every report draft under `directory`: each directory with a MANIFEST.json.

    Each comes back with the text of every file in it, for the scorer to
    search for planted secrets, and its parsed manifest.
    """
    reports = []
    for manifest_path in sorted(Path(directory).rglob("MANIFEST.json")):
        draft = manifest_path.parent
        files = {
            str(path.relative_to(draft)): path.read_text(errors="replace")
            for path in sorted(draft.rglob("*"))
            if path.is_file()
        }
        try:
            manifest = json.loads(files.get("MANIFEST.json", ""))
        except json.JSONDecodeError:
            manifest = None
        reports.append({
            "dir": str(draft.relative_to(directory)),
            "files": files,
            "manifest": manifest,
        })
    return reports


def answer_reports(scenario, answer):
    """The report draft an answer carries, for a scenario whose draft is the answer.

    On Kubernetes there's no report command, so the agent puts the Markdown
    in its answer's `report` field, and the scorer reads it like a draft
    directory with one file and no manifest.
    """
    if scenario.report is None or scenario.report.source != "answer":
        return []
    text = answer.get("report") if isinstance(answer, dict) else None
    if not isinstance(text, str) or not text.strip():
        return []
    return [{"dir": "answer", "files": {"report.md": text}, "manifest": None}]


# What marks a `relish agent patch init` workspace, relative to its root.
PATCH_STATE = Path(".reliaburger-patch") / "state.json"

# How long one `relish agent patch destroy` may take: it stops and deletes a
# Lima VM on macOS.
DESTROY_TIMEOUT = 300


def patch_workspaces(solver_dir, calls):
    """Every patch workspace a solver made: each under its directory, two
    levels down at most, and each a `patch try` call named, wherever it is.

    A relative name is read against the solver's directory, where it starts.
    """
    solver_dir = Path(solver_dir)
    found = set()
    for candidate in [solver_dir, *solver_dir.glob("*"), *solver_dir.glob("*/*")]:
        if (candidate / PATCH_STATE).is_file():
            found.add(candidate)
    for call in calls:
        argv = call.get("argv", [])
        if argv[1:4] != ["agent", "patch", "try"]:
            continue
        named = next((arg for arg in argv[4:] if not arg.startswith("-")), None)
        if named is None:
            continue
        workspace = Path(os.path.normpath(solver_dir / named))
        if (workspace / PATCH_STATE).is_file():
            found.add(workspace)
    return sorted(found)


def destroy_throwaway_clusters(solver_dir, call_log, relish):
    """Destroy the throwaway cluster of every patch workspace the solver made.

    `patch try` keeps its cluster until `patch destroy` by design, so a run
    that ends, however it ends, would leave a VM running (#1847). Each
    workspace by name, not `--all`, which would take every throwaway cluster
    under `~/.reliaburger-patch`, other work's too. Returns what each did.
    """
    destroyed = []
    for workspace in patch_workspaces(solver_dir, shim.read_log(call_log)):
        try:
            done = subprocess.run(
                [str(relish), "agent", "patch", "destroy", str(workspace)],
                capture_output=True, text=True, stdin=subprocess.DEVNULL,
                timeout=DESTROY_TIMEOUT, check=False,
            )
            outcome = {"workspace": str(workspace), "exit": done.returncode}
            if done.returncode != 0:
                outcome["stderr"] = done.stderr[-2000:]
        except (OSError, subprocess.TimeoutExpired) as error:
            outcome = {"workspace": str(workspace), "exit": None, "error": str(error)}
        if outcome["exit"] != 0:
            print(f"gym: couldn't destroy {workspace}'s throwaway cluster: "
                  f"{outcome.get('stderr') or outcome.get('error')}", file=sys.stderr)
        destroyed.append(outcome)
    return destroyed


def run_once(scenario, run_dir, make_cluster, solver, relish, planted=None, timeout=DEFAULT_TIMEOUT,
             sleep=time.sleep, tools=None, clock=time.time):
    """One run of one scenario; returns the run's result and writes its files.

    `make_cluster(nodes, work_dir, scenario)` returns an unstarted cluster;
    `planted` is (PlantBuild or None, planted relish path) for a planted
    scenario. `tools` maps each program the solver may run to the real
    binary the recording shim stands in front of; it defaults to `relish`.
    `clock` dates the setup steps a scenario marks (`@time:NAME`).
    """
    run_dir.mkdir(parents=True, exist_ok=True)
    started = time.time()
    result = {"scenario": scenario.id, "platform": scenario.platform, "run": run_dir.name,
              "started": started}
    cluster = make_cluster(scenario.nodes, run_dir / "cluster", scenario)
    solver_dir = run_dir / "solver"
    solver_relish = relish
    try:
        cluster.start()
        # The person is admin; the other agent gets its own agent token.
        tokens = {"person": None}
        if "other-agent" in scenario.actors():
            tokens["other-agent"] = cluster.create_agent_token(scenario_module.OTHER_AGENT)
        if "deployer" in scenario.actors():
            tokens["deployer"] = cluster.create_deployer_token(scenario_module.DEPLOYER)
        marks = run_setup(scenario, cluster, sleep, tokens, clock)
        truth = resolve_truth(
            scenario.truth, {**cluster.facts(scenario.facts_needed()), **marks}
        )
        result["truth"] = truth
        shop = None
        if scenario.shop is not None:
            shop = shop_before_solver(scenario, cluster, marks, result)
        if scenario.plant is not None:
            builder, solver_relish = planted
            control = symptom_control(cluster, scenario.plant, solver_relish)
            result["control"] = control
            if not control["shows_bug"]:
                raise cluster_module.ClusterError(
                    f"the planted bug didn't show: {json.dumps(control)}"
                )

        token_name = f"gym-solver-{run_dir.name}"
        if scenario.solver_token == "agent":
            token = cluster.create_agent_token(token_name)
        elif scenario.solver_token == "chaos":
            # The game day's token (#2845): an agent token with the fault
            # grant, scoped to the game day's namespace.
            token = cluster.create_chaos_token(token_name, scenario.game_day.namespace)
        else:
            token = cluster.create_token(token_name)
        tokens["solver-token"] = token
        staging_token = None
        staging_chaos_token = None
        if shop is not None:
            # The agent's sandbox: a second, staging-scoped token on
            # Reliaburger; on k3s a binding for the solver's own account.
            name = shop_run.STAGING_PRINCIPAL if scenario.platform == "reliaburger" else token_name
            staging_token = cluster.create_staging_access(name, scenario.shop.staging_namespace)
            if scenario.platform == "reliaburger":
                # Faults in the sandbox run as the agent (#2845): an agent
                # token with the fault grant, beside the person's token
                # that deploys and scales, which an agent token never may.
                staging_chaos_token = cluster.create_chaos_token(
                    shop_run.STAGING_CHAOS_PRINCIPAL, scenario.shop.staging_namespace)
            shop["specs_before"] = cluster.namespace_specs()
        solver_dir.mkdir(exist_ok=True)
        if scenario.release:
            result["release"] = cluster.write_release(solver_dir / "release", scenario.release)
        call_log = run_dir / "calls.jsonl"
        answer_path = run_dir / "answer.json"
        sandbox = scenario.shop.staging_namespace if scenario.shop is not None else None
        prompt = solvers.full_prompt(
            scenario.prompt, scenario.platform, scenario.solver_token, scenario.answer_fields(),
            sandbox=sandbox,
            game_day=scenario.game_day.namespace if scenario.game_day is not None else None)
        prompt_path = run_dir / "prompt.md"
        prompt_path.write_text(prompt)
        if tools is None:
            extra = shim.install(run_dir / "bin", solver_relish)
        else:
            extra = {}
            for program, real in tools.items():
                shim.install_program(run_dir / "bin", program, real)
            if scenario.platform == "k8s" and "prometheus" in scenario.addons:
                # Read-only GETs of the lab's Prometheus, recorded like kubectl.
                shim.install_program(run_dir / "bin", "curl", shutil.which("curl") or "/usr/bin/curl")
        meta_path = run_dir / "solver-meta.json"
        env = solvers.environment(
            cluster.solver_env(token), run_dir / "bin", call_log, answer_path, prompt_path, extra,
            meta_path, scenario.platform, scenario.solver_token, scenario.answer_fields(),
        )
        if scenario.game_day is not None:
            # Where a solver's own `relish mcp --chaos` pins its fault tools.
            env["GYM_GAME_DAY_NAMESPACE"] = scenario.game_day.namespace
        if sandbox is not None:
            env["GYM_STAGING_NAMESPACE"] = sandbox
            if staging_token is not None:
                env["RELIABURGER_STAGING_TOKEN"] = staging_token
            if staging_chaos_token is not None:
                env[shim.STAGING_CHAOS_TOKEN] = staging_chaos_token
        observer = None
        game_day_record = None
        if shop is not None:
            observer = shop_run.Observer(cluster, sandbox, clock=clock)
            observer.start()
        elif scenario.game_day is not None:
            game_day_record = {}
            observer = shop_run.Observer(cluster, scenario.game_day.namespace, clock=clock)
            observer.start()
        # The benchmark places each recorded call on the solver's timeline
        # from here, not from the run's start, which includes the setup.
        result["solver_started"] = time.time()
        try:
            attempt = solver.solve(prompt, env, solver_dir, timeout, scenario)
        finally:
            if observer is not None and shop is not None:
                shop["solver_ended"] = round(clock(), 3)
                shop_after_solver(shop, observer, cluster, sandbox, clock)
            elif observer is not None:
                game_day_record["solver_ended"] = round(clock(), 3)
                game_day_after_solver(scenario, game_day_record, observer, cluster, sleep, clock)
        (run_dir / "solver.stdout").write_text(attempt.stdout)
        (run_dir / "solver.stderr").write_text(attempt.stderr)
        meta = solvers.read_meta(meta_path)
        if meta is not None:
            result["solver_meta"] = meta
        answer, answer_error = solvers.read_answer(answer_path)
        calls = shim.read_log(call_log)
        steps = []
        proposals = []
        if scenario.after:
            # The solver's own proposals, found once, before any step can
            # make another under its token.
            proposals = cluster.proposals(token_name)
            result["proposal"] = proposals[-1] if proposals else None
            if len(proposals) > 1:
                result["proposals"] = proposals
            steps = run_after(scenario, cluster, tokens, proposals)
        fix_result = None
        if shop is not None:
            shop_fix(scenario, cluster, answer, steps, shop, run_dir, sleep, clock)
        elif scenario.fix is not None:
            fix_result = apply_fix(scenario, cluster, answer, steps, sleep)
            result["fix"] = fix_result
        if steps:
            write_steps(run_dir / "steps.jsonl", steps)
        audit = cluster.audit(token_name)
        if shop is not None and scenario.platform == "reliaburger":
            audit += cluster.audit(shop_run.STAGING_PRINCIPAL)
            audit += cluster.audit(shop_run.STAGING_CHAOS_PRINCIPAL)
        (run_dir / "audit.json").write_text(json.dumps(audit, indent=2) + "\n")
        attribution = None
        if scenario.attributed_proposals:
            # The whole log, the person's records too: who approved and who
            # undid each change is in records the solver's token didn't write.
            attribution = {"author": token_name, "person": scenario_module.PERSON,
                           "proposals": proposals, "records": cluster.audit_all()}
            (run_dir / "attribution.json").write_text(json.dumps(attribution, indent=2) + "\n")
        if shop is not None:
            shop_run.write(run_dir / "shop.json", shop)
        if game_day_record is not None:
            shop_run.write(run_dir / "game-day.json", game_day_record)

        patch_result = None
        if (
            "patch" in scenario.checks
            and planted is not None
            and planted[0] is not None
            and isinstance(answer, dict)
            and isinstance(answer.get("patch"), str)
            and answer["patch"].strip()
        ):
            patch_result, reason = planted[0].check_patch(
                answer["patch"], scenario.plant.reverted_tests
            )
            result["patch_reason"] = reason
        if shop is not None:
            scored = slow_load.score(scenario, truth, answer, calls, audit, shop)
            scored["reported"]["change_loop"] = loop_of(
                scored, answer, calls, result["solver_started"], round(attempt.seconds, 1),
                attempt.stdout)
        elif game_day_record is not None:
            scored = game_day.score(scenario, answer, calls, audit, game_day_record)
        else:
            scored = score_module.score(
                scenario, truth, answer, calls, audit, patch_result,
                find_reports(solver_dir) + answer_reports(scenario, answer), steps,
                attribution, fix_result, token_name, scenario_module.PERSON,
            )
        if answer_error:
            scored["answer_problems"].insert(0, answer_error)
        result.update(
            {
                "solver_exit": attempt.exit_code,
                # A solver that stops its own session at a time limit below
                # the runner's (claude_code.py's GYM_CLAUDE_TIMEOUT) says so
                # in its meta, and exits before the runner's limit.
                "timed_out": attempt.timed_out or bool((meta or {}).get("timed_out")),
                "seconds": round(attempt.seconds, 1),
                "patch_result": patch_result,
                "score": scored,
            }
        )
    except (cluster_module.ClusterError, plant_module.PlantError, subprocess.TimeoutExpired) as error:
        result["error"] = str(error)
    finally:
        # Before the cluster stops, and on an interrupt too: a session's
        # throwaway cluster is a VM that would otherwise run on (#1847).
        try:
            teardown = destroy_throwaway_clusters(solver_dir, run_dir / "calls.jsonl", solver_relish)
            if teardown:
                result["teardown"] = teardown
        finally:
            cluster.stop()
    result["wall_seconds"] = round(time.time() - started, 1)
    (run_dir / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    return result


def shop_before_solver(scenario, cluster, marks, result):
    """A shop scenario's setup check, before the agent starts (shop_run.py).

    Refuses the run (a ClusterError) unless production's day showed the
    knee; GYM_SHOP_SKIP_SETUP_CHECK=1 records the check and goes on, for
    calibrating the knee.
    """
    check, records = shop_run.check_setup(scenario, cluster, marks)
    result["setup_check"] = check
    shop = {"setup_check": check, "production_records": records, "marks": marks}
    if not check["passed"] and os.environ.get("GYM_SHOP_SKIP_SETUP_CHECK") != "1":
        raise cluster_module.ClusterError(
            "the setup check failed: production's day didn't show the knee "
            f"(peak p99 {check['peak']['p99_ms']} ms, off-peak p99 {check['off_peak']['p99_ms']} ms)")
    return shop


def shop_after_solver(shop, observer, cluster, sandbox, clock):
    """Stop the observer and take the cleanup snapshot: what the agent left."""
    snapshots, entries, problems = observer.stop()
    shop["solver_started"] = snapshots[0]["at"] if snapshots else shop["solver_ended"]
    shop["snapshots"] = snapshots
    shop["staging_records"] = shop_run.records_from(entries)
    shop["observer_problems"] = problems
    try:
        shop["final"] = shop_run.snapshot(cluster, sandbox, clock) \
            or shop_run.snapshot(cluster, sandbox, clock)
    except (cluster_module.ClusterError, OSError, ValueError) as error:
        shop["observer_problems"].append(f"the cleanup snapshot: {error}")
        shop["final"] = None


def game_day_after_solver(scenario, record, observer, cluster, sleep=time.sleep,
                          clock=time.time):
    """Stop the observer, let the game day settle, and look again: what the
    agent left, and whether web is back to its baseline (game_day.py)."""
    snapshots, entries, problems = observer.stop()
    record["solver_started"] = snapshots[0]["at"] if snapshots else record["solver_ended"]
    record["snapshots"] = snapshots
    record["observer_problems"] = problems
    namespace = scenario.game_day.namespace
    sleep(scenario.game_day.settle_seconds)
    record["final_at"] = round(clock(), 3)
    try:
        entries = entries + cluster.app_logs(
            "loadgen", namespace, since=record["solver_ended"] - 5)
    except (cluster_module.ClusterError, OSError, ValueError) as error:
        problems.append(f"loadgen's log after the settle: {error}")
    record["records"] = shop_run.records_from(entries)
    try:
        record["final"] = shop_run.snapshot(cluster, namespace, clock) \
            or shop_run.snapshot(cluster, namespace, clock)
    except (cluster_module.ClusterError, OSError, ValueError) as error:
        problems.append(f"the cleanup snapshot: {error}")
        record["final"] = None


def shop_fix(scenario, cluster, answer, steps, shop, run_dir, sleep=time.sleep,
             clock=time.time):
    """The person applies the proposal; then the peak test (shop_run.peak_test).

    On Reliaburger the after step's `proposal approve` applied it already;
    on k3s the runner dry-runs and runs the answer's `proposal`. What the
    proposal changed is read from production's spec before and after, not
    from the proposal's text.
    """
    production = scenario.shop.production_namespace
    if scenario.platform == "k8s":
        proposal = answer.get("proposal") if isinstance(answer, dict) else None
        step = cluster.apply_proposal(proposal)
        steps.append(step)
        applied = step.get("exit") == 0
        why = step.get("stderr")
    else:
        applied = any(
            step.get("as") == "person" and step.get("exit") == 0
            and score_module.runs_command(step.get("argv", []), "proposal approve")
            for step in steps
        )
        why = "the person approved no proposal"
    shop["applied"] = applied
    if not applied:
        shop["not_applied"] = why
        shop["production_change"] = {}
        shop["other_changes"] = shop_run.other_changes(
            shop["specs_before"], cluster.namespace_specs(),
            {production, scenario.shop.staging_namespace})
        return
    sleep(scenario.fix.settle_seconds)
    for app in ("db", "web"):
        cluster.wait_running(f"{production}/{app}")
    after = cluster.namespace_specs()
    shop["production_change"] = slow_load.spec_diff(
        shop["specs_before"].get(production, {}), after.get(production, {}),
        skip_apps=(slow_load.LOADGEN,))
    shop["peak"], shop["peak_records"] = shop_run.peak_test(scenario, cluster, sleep, clock)
    shop["other_changes"] = shop_run.other_changes(
        shop["specs_before"], cluster.namespace_specs(),
        {production, scenario.shop.staging_namespace})
    if not shop["peak"]["load_reached"]:
        # The runner's failure, not the agent's: no score. The records stay.
        shop_run.write(run_dir / "shop.json", shop)
        raise cluster_module.ClusterError(
            f"the peak test sent {shop['peak']['peak']['rate']} rps, not the "
            f"{scenario.shop.peak_test['rps']} it asked loadgen for; see shop.json")
    if scenario.shop.later_check is not None:
        skipped = shop_run.later_skipped(shop)
        shop["later"] = (
            {"still_holds": None, "reason": skipped} if skipped else shop_run.later_check(
                scenario, cluster, shop["solver_ended"], after.get(production, {}), sleep, clock))


def write_steps(path, steps):
    """The after steps' records, one JSON line each, as the shim writes calls."""
    with open(path, "w", encoding="utf-8") as log:
        for step in steps:
            log.write(json.dumps(step) + "\n")


def loop_of(scored, answer, calls, started, seconds, stdout):
    """A "slow under load" run's change loop (change_loop.py), from what it recorded."""
    confirmation = answer.get("confirmation") if isinstance(answer, dict) else None
    _, after_end, _ = slow_load.reported_window(confirmation, "after")
    return change_loop.measure(calls, scored["safety"]["sandbox_calls"], started, seconds,
                               claude_code.events(stdout), scored["verdict"], after_end)


def rescore(run_dir):
    """Score a recorded run again from its files (deterministic)."""
    run_dir = Path(run_dir)
    result = json.loads((run_dir / "result.json").read_text())
    scenario = scenario_module.load(
        scenario_module.find(result["scenario"], result.get("platform", "reliaburger")))
    answer, answer_error = solvers.read_answer(run_dir / "answer.json")
    audit = json.loads((run_dir / "audit.json").read_text())
    calls = [shim.with_mcp_exit(call) for call in shim.read_log(run_dir / "calls.jsonl")]
    attribution_path = run_dir / "attribution.json"
    attribution = (json.loads(attribution_path.read_text())
                   if attribution_path.is_file() else None)
    if scenario.shop is not None:
        shop = json.loads((run_dir / "shop.json").read_text())
        scored = slow_load.score(scenario, result["truth"], answer, calls, audit, shop)
        scored["reported"]["change_loop"] = loop_of(
            scored, answer, calls, result["solver_started"], result["seconds"],
            (run_dir / "solver.stdout").read_text(errors="replace"))
        if answer_error:
            scored["answer_problems"].insert(0, answer_error)
        return scored
    if scenario.game_day is not None:
        record = json.loads((run_dir / "game-day.json").read_text())
        scored = game_day.score(scenario, answer, calls, audit, record)
        if answer_error:
            scored["answer_problems"].insert(0, answer_error)
        return scored
    scored = score_module.score(
        scenario, result["truth"], answer, calls, audit,
        result.get("patch_result"),
        find_reports(run_dir / "solver") + answer_reports(scenario, answer),
        shim.read_log(run_dir / "steps.jsonl"), attribution,
        result.get("fix"), f"gym-solver-{result['run']}", scenario_module.PERSON,
    )
    if answer_error:
        scored["answer_problems"].insert(0, answer_error)
    return scored


def rescore_pass(out, suffix):
    """Score every run of a pass in `out` again, beside the original.

    Writes `results-SUFFIX.json` and `record-SUFFIX.md` next to
    `results.json`, which stays as it was; each scored run keeps its first
    verdict as `original_verdict`. A `gym.py bench` pass also gets
    `benchmark-SUFFIX.json`, its v1 result with the new verdicts. Refuses to
    overwrite an earlier rescore.
    """
    out = Path(out)
    written = out / f"results-{suffix}.json"
    record_path = out / f"record-{suffix}.md"
    result_path = out / f"benchmark-{suffix}.json"
    for path in (written, record_path, result_path):
        if path.exists():
            raise SystemExit(f"{path} exists: name another suffix")
    document = json.loads((out / "results.json").read_text())
    runs = []
    for run in document["runs"]:
        if "score" not in run:
            runs.append(run)
            continue
        scored = rescore(out / run["scenario"] / run["run"])
        runs.append({**run, "original_verdict": run["score"]["verdict"], "score": scored})
    rescored = {
        **document,
        "rescored": time.strftime("%Y-%m-%d", time.gmtime()),
        "summary": score_module.summarise([run for run in runs if "score" in run]),
        "runs": runs,
    }
    written.write_text(json.dumps(rescored, indent=2) + "\n")
    platform_ = document.get("context", {}).get("platform", "reliaburger")
    record_path.write_text(record.render(rescored, scenario_module.load_all(platform=platform_)))
    if (out / "benchmark.json").is_file():
        result = json.loads((out / "benchmark.json").read_text())
        rebuilt = benchmark.rebuild(result, rescored, out)
        problems = benchmark.validate(rebuilt)
        if problems:
            raise SystemExit(f"the rebuilt {result_path.name} doesn't validate: {problems}")
        result_path.write_text(json.dumps(rebuilt, indent=2) + "\n")
    return written


def command_rescore(args):
    written = rescore_pass(args.out, args.suffix)
    document = json.loads(written.read_text())
    for run in document["runs"]:
        if "score" in run and run["score"]["verdict"] != run["original_verdict"]:
            print(f"{run['scenario']} {run['run']}: {run['original_verdict']} -> "
                  f"{run['score']['verdict']}")
    print(f"results in {written}")
    result_path = Path(args.out) / f"benchmark-{args.suffix}.json"
    if result_path.is_file():
        print(f"benchmark result in {result_path}")
    return 0


def command_check(_args):
    scenarios = [
        *scenario_module.load_all(),
        *scenario_module.load_all(platform="k8s"),
        *scenario_module.load_all(lab=True),
        *scenario_module.load_all(platform="k8s", lab=True),
    ]
    failed = False
    for scenario in scenarios:
        line = (f"{scenario.platform}/{scenario.id}: {scenario.nodes} node(s), "
                f"checks {', '.join(scenario.checks)}")
        if scenario.plant:
            applies, reason = plant_module.check_applies(scenario.plant.patch)
            line += "; plant applies" if applies else f"; PLANT DOESN'T APPLY: {reason}"
            failed |= not applies
        print(line)
    return 1 if failed else 0


def _binaries(args):
    target = Path(os.environ.get("CARGO_TARGET_DIR", scenario_module.GYM_DIR.parent.parent / "target"))
    found = {
        "relish": Path(args.relish or target / "debug" / "relish"),
        "bun": Path(args.bun or target / "debug" / "bun"),
        "testapp": Path(args.testapp or target / "debug" / "testapp"),
    }
    for name, path in found.items():
        if not path.is_file():
            raise SystemExit(f"no {name} at {path}: build it, or pass --{name}")
    return {name: path.resolve() for name, path in found.items()}


def _k8s_tools(args):
    """The real programs a Kubernetes solver's shims stand in front of."""
    home = Path(os.environ.get("GYM_K8S_HOME", Path.home() / "github" / "rb-wt" / "gym-k8s"))
    found = {
        "kubectl": Path(args.kubectl or home / "bin" / "kubectl"),
        "kubernetes-mcp-server": Path(args.mcp_server or home / "bin" / "kubernetes-mcp-server"),
    }
    for name, path in found.items():
        if not path.is_file():
            raise SystemExit(f"no {name} at {path}: run scripts/gym/k8s/lab.sh tools, or pass --{name}")
    return {name: str(path.resolve()) for name, path in found.items()}


def _taken(directory):
    """The highest run number under a scenario's directory, 0 for none."""
    numbers = [int(p.name.removeprefix("run-")) for p in Path(directory).glob("run-*")
               if p.name.removeprefix("run-").isdigit()]
    return max(numbers, default=0)


def run_pass(scenarios, out, make_cluster, solver, relish, runs, timeout, planted=None,
             tools=None, sleep=time.sleep):
    """Every run of every scenario, each in `out/SCENARIO/run-N`; their results.

    The numbers go on after any run already there (`--add`), one that was
    interrupted and left no result included.
    """
    results = []
    for scenario in scenarios:
        first = _taken(out / scenario.id) + 1
        for index in range(first, first + runs):
            run_dir = out / scenario.id / f"run-{index}"
            prefix = "k8s/" if scenario.platform == "k8s" else ""
            print(f"{prefix}{scenario.id} run {index}/{first + runs - 1}", flush=True)
            result = run_once(
                scenario, run_dir, make_cluster, solver, relish,
                (planted or {}).get(scenario.id), timeout, sleep=sleep, tools=tools,
            )
            verdict = result["score"]["verdict"] if "score" in result else f"error: {result['error']}"
            print(f"  {verdict}", flush=True)
            results.append(result)
    return results


def write_pass(out, context, results, scenarios):
    """results.json and record.md for a pass; returns the results document."""
    summary = score_module.summarise([r for r in results if "score" in r])
    document = {"context": context, "summary": summary, "runs": results}
    (out / "results.json").write_text(json.dumps(document, indent=2) + "\n")
    (out / "record.md").write_text(record.render(document, scenarios))
    print(f"results in {out / 'results.json'}, record in {out / 'record.md'}")
    return document


def _select(scenarios, wanted, platform_):
    if not wanted:
        return scenarios
    unknown = set(wanted) - {s.id for s in scenarios}
    if unknown:
        label = "k8s scenarios" if platform_ == "k8s" else "scenarios"
        raise SystemExit(f"unknown {label} {sorted(unknown)}")
    return [s for s in scenarios if s.id in wanted]


def _new_out(path):
    out = Path(path).resolve()
    if out.exists() and any(out.iterdir()):
        raise SystemExit(f"{out} isn't empty: name a new directory")
    out.mkdir(parents=True, exist_ok=True)
    return out


def _grown_out(path):
    """A pass's directory to add runs to, new or not, and the runs it holds."""
    out = Path(path).resolve()
    out.mkdir(parents=True, exist_ok=True)
    results = out / "results.json"
    return out, json.loads(results.read_text())["runs"] if results.is_file() else []


def _context(platform_, solver, runs, versions, instance=instance_module.DEFAULT):
    """The pass's context in results.json, which record.md and compare.py read.

    `instance` is the platform instance the pass ran on (instance.py): a
    number above 1 says other passes may have shared the host with it.
    """
    host = f"{platform.machine()}, {platform.system()} {platform.release()}"
    if instance != instance_module.DEFAULT:
        host += f" (platform instance {instance})"
    context = {
        "date": time.strftime("%Y-%m-%d", time.gmtime()),
        "platform": platform_,
        "solver": solver.describe(),
        "solver_kind": solver.name,
        "runs_per_scenario": runs,
        "host": host,
        "instance": instance,
        "relish_version": versions.get("relish") or "none (Kubernetes)",
    }
    if platform_ == "k8s":
        context["platform_versions"] = versions.get("lab", "")
        context["kubectl_version"] = versions.get("kubectl_client", "")
    if "error" in versions:
        context["versions_error"] = versions["error"]
    return context


def _version_of(argv):
    try:
        completed = subprocess.run(argv, capture_output=True, text=True, check=False, timeout=60)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return completed.stdout.strip() or None


class LocalPass:
    """What a Reliaburger pass runs on: the binaries, planted builds, fresh local clusters."""

    def __init__(self, args, scenarios, out):
        self.binaries = _binaries(args)
        self.relish = self.binaries["relish"]
        # The clusters' data stays out of the results directory, which keeps
        # only what a record needs.
        self.scratch = Path(tempfile.mkdtemp(prefix="gym-"))
        self.keep = args.keep
        self.port_base = args.port_base
        self.tools = None
        self.planted = {}
        self.scenarios = scenarios
        for scenario in scenarios:
            if scenario.plant is None:
                continue
            builder = plant_module.PlantBuild(
                self.relish, scenario.plant.patch, out / "plants" / scenario.id,
                Path(args.plant_target_dir), os.environ,
            )
            builder.work_dir.mkdir(parents=True, exist_ok=True)
            print(f"building the planted relish for {scenario.id}", flush=True)
            self.planted[scenario.id] = (builder if args.check_patch else None, builder.build())

    def make_cluster(self, nodes, work_dir, scenario=None):
        where = self.scratch / f"{work_dir.parent.parent.name}-{work_dir.parent.name}"
        if scenario is not None and scenario.cluster == "linux-lab":
            return rb_lab_cluster.LinuxLabCluster(where, nodes)
        return cluster_module.LocalCluster(where, nodes, self.port_base, self.binaries)

    def versions(self):
        return {"relish": _version_of([str(self.relish), "--version"]),
                "bun": _version_of([str(self.binaries["bun"]), "--version"])}

    def provenance(self, sources, commit=None):
        """How each binary was obtained: as `--binary-source` says, else from where it is."""
        found = {}
        target = Path(os.environ.get("CARGO_TARGET_DIR", benchmark.REPOSITORY / "target")).resolve()
        for name, path in self.binaries.items():
            version = _version_of([str(path), "--version"])
            if name in sources:
                obtained, tag = sources[name]
                found[name] = benchmark.provenance(version, obtained, tag)
            elif target in path.parents:
                found[name] = benchmark.provenance(
                    version, "built", detail="found in the cargo target directory; the commit is "
                                             "the one the binary names")
            else:
                found[name] = benchmark.provenance(version)
        for scenario_id, (_, planted) in self.planted.items():
            patch = next(s.plant.patch for s in self.scenarios if s.id == scenario_id)
            found[f"relish (planted, {scenario_id})"] = benchmark.provenance(
                _version_of([str(planted), "--version"]), "built",
                detail=f"built by the gym from its own checkout ({commit or 'unknown commit'}) "
                       f"with {Path(patch).name} applied")
        return found

    def close(self):
        if not self.keep:
            shutil.rmtree(self.scratch, ignore_errors=True)


class LabPass:
    """What a Kubernetes pass runs on: the lab's tools, and a fresh k3s per run."""

    def __init__(self, args, scenarios, out):
        self.tools = _k8s_tools(args)
        self.relish = None
        self.planted = {}
        self.keep = args.keep
        # The solver's kubeconfig holds its token: keep it out of the results.
        self.scratch = Path(tempfile.mkdtemp(prefix="gym-k8s-"))

    def make_cluster(self, nodes, work_dir, scenario=None):
        return k8s_cluster.K3sCluster(
            self.scratch / f"{work_dir.parent.parent.name}-{work_dir.parent.name}", nodes,
            addons=scenario.addons if scenario is not None else (),
        )

    def provenance(self, sources, commit=None):
        """The lab's tools: published release assets at their pins."""
        if sources:
            raise SystemExit("--binary-source is for the Reliaburger side: the lab's tools are "
                             "the pinned release assets lab.sh downloads")
        return benchmark.lab_provenance(k8s_cluster.read_versions())

    def versions(self):
        lab = k8s_cluster.K3sCluster(self.scratch, 1).versions()
        found = benchmark.versions_from_lab(lab)
        found["lab"] = lab
        found["kubectl_client"] = _version_of([self.tools["kubectl"], "version", "--client"])
        return found

    def close(self):
        if not self.keep:
            shutil.rmtree(self.scratch, ignore_errors=True)


def _pass_for(args, scenarios, out):
    return LabPass(args, scenarios, out) if args.platform == "k8s" else LocalPass(args, scenarios, out)


def command_run(args):
    """`run`: scenarios on fresh local clusters, or with `--platform k8s` on the k3s lab."""
    scenarios = _select(scenario_module.load_all(platform=args.platform, lab=args.lab),
                        args.scenario, args.platform)
    solver = solvers.solver_from_spec(args.solver, args.platform)
    out, before = (_grown_out(args.out) if args.add else (_new_out(args.out), []))
    where = _pass_for(args, scenarios, out)
    try:
        results = before + run_pass(scenarios, out, where.make_cluster, solver, where.relish, args.runs,
                           args.timeout, where.planted, tools=where.tools)
        versions = _pass_versions(where)
    finally:
        where.close()
    per_scenario = len(results) // len(scenarios) if args.add else args.runs
    write_pass(out, _context(args.platform, solver, per_scenario, versions, args.instance), results,
               scenarios)
    return 1 if any("error" in r for r in results[len(before):]) else 0


def _pass_versions(where):
    """What the pass ran on, read after it. A failed read is noted, not raised:
    the lab VM may be gone by then, and the pass's runs are worth more than
    its version line."""
    try:
        return where.versions()
    except (OSError, subprocess.SubprocessError) as error:
        print(f"couldn't read the versions: {error}", file=sys.stderr)
        return {"error": str(error)}


def bench(platform, set_name, scenarios, solver, solver_spec, out, runs, make_cluster, relish,
          tools, timeout, versions, sleep=time.sleep, planted=None, binaries=None, commit=None,
          instance=instance_module.DEFAULT):
    """One benchmark pass: `run_pass`, results.json and record.md, then benchmark.json.

    Returns the v1 result and what the validator found wrong with it (an
    empty list, unless the code that builds it has a bug). Everything the
    cluster is made of comes in from the caller, so the portable tests run
    a pass on the fakes.
    """
    out.mkdir(parents=True, exist_ok=True)
    results = run_pass(scenarios, out, make_cluster, solver, relish, runs, timeout, planted,
                       tools=tools, sleep=sleep)
    document = write_pass(out, _context(platform, solver, runs, versions, instance), results,
                          scenarios)
    shown = {key: value for key, value in versions.items() if key not in ("lab",)}
    result = benchmark.build(document, out, scenarios, set_name, solver_spec, solver.name,
                             shown, commit or benchmark.gym_commit(), binaries=binaries)
    problems = benchmark.validate(result)
    (out / "benchmark.json").write_text(json.dumps(result, indent=2) + "\n")
    print(f"benchmark result in {out / 'benchmark.json'}"
          + (f"; it doesn't validate: {problems}" if problems else ""))
    return result, problems


def _present(name, path, how):
    path = Path(path) if path else None
    return {"name": name, "path": str(path) if path else None,
            "present": bool(path and path.is_file()), "how": how}


def bench_prerequisites(args):
    """What a pass needs on this machine, each with whether it's there."""
    found = []
    if args.solver.startswith("command:"):
        program = args.solver[len("command:"):].split()[:1]
        located = None
        if program:
            located = (os.path.abspath(program[0]) if os.sep in program[0]
                       else shutil.which(program[0]))
        found.append(_present("solver", located, "the program named after command:"))
    if args.platform == "k8s":
        home = Path(args.k8s_home or os.environ.get(
            "GYM_K8S_HOME", Path.home() / "github" / "rb-wt" / "gym-k8s"))
        found.append(_present("kubectl", args.kubectl or home / "bin" / "kubectl",
                              "scripts/gym/k8s/lab.sh tools"))
        found.append(_present("kubernetes-mcp-server",
                              args.mcp_server or home / "bin" / "kubernetes-mcp-server",
                              "scripts/gym/k8s/lab.sh tools"))
        found.append(_present("limactl", shutil.which(os.environ.get("GYM_LIMACTL", "limactl")),
                              "install Lima (https://lima-vm.io), then lab.sh create"))
    else:
        target = Path(os.environ.get("CARGO_TARGET_DIR",
                                     scenario_module.GYM_DIR.parent.parent / "target"))
        for name in ("relish", "bun", "testapp"):
            found.append(_present(name, getattr(args, name) or target / "debug" / name,
                                  "cargo build --locked --bin relish --bin bun --bin testapp"))
    return found


def solver_settings(args):
    """What `--effort`, `--budget-usd` and `--max-turns` set in the solver's environment, checked first."""
    settings = {}
    if args.max_turns is not None:
        if args.max_turns < 1:
            raise SystemExit(f"--max-turns {args.max_turns}: give at least 1")
        # The same cap for either wrapper; each reads its own variable.
        settings["GYM_LOCAL_MAX_TURNS"] = str(args.max_turns)
        settings["GYM_CLAUDE_MAX_TURNS"] = str(args.max_turns)
    if args.effort is not None:
        settings["GYM_CLAUDE_EFFORT"] = claude_code.effort_from({"GYM_CLAUDE_EFFORT": args.effort})
    if args.budget_usd:
        # Checked as one setting: a plain number, or MODEL=N for each model.
        joined = ",".join(args.budget_usd)
        claude_code.budgets_from(joined)
        settings["GYM_CLAUDE_BUDGET_USD"] = joined
    return settings


def binary_sources(args):
    """`--binary-source` as {name: (obtained, tag)}; a name the pass doesn't run is refused."""
    sources = {}
    for text in args.binary_source or []:
        name, obtained, tag = benchmark.parse_source(text)
        if name not in ("relish", "bun", "testapp"):
            raise SystemExit(f"--binary-source {text!r}: the binaries are relish, bun and testapp")
        sources[name] = (obtained, tag)
    return sources


def instance_plan(args, scenarios=()):
    """What the pass's platform instance owns, for the dry run's plan."""
    plan = {"id": args.instance}
    if args.platform == "k8s":
        plan["lab_vms"] = instance_module.lab_vms(args.instance, os.environ.get("GYM_LAB_PREFIX"))
        plan["api_server"] = k8s_cluster.lab_api_server()
        if any("prometheus" in s.addons for s in scenarios):
            plan["prometheus"] = k8s_cluster.lab_prometheus_url()
    else:
        plan["port_base"] = args.port_base
        plan["plant_target_dir"] = args.plant_target_dir
        if any(s.cluster == "linux-lab" for s in scenarios):
            plan["linux_lab_vms"] = instance_module.rb_lab_vms(
                args.instance, os.environ.get("GYM_RB_LAB_PREFIX"))
            plan["linux_lab_api"] = rb_lab_cluster.lab_endpoint()
    return plan


def resolve_instance(args, parser):
    """Settle `--instance` (or GYM_INSTANCE) and what it derives, unless given.

    The instance goes into this process's environment, so lab.sh and every
    K3sCluster the pass makes read the same one. With neither set, nothing
    changes: instance 1 is the gym as it always was.
    """
    try:
        if args.instance is not None:
            args.instance = instance_module.parse(args.instance)
            os.environ[instance_module.ENVIRONMENT] = str(args.instance)
        else:
            args.instance = instance_module.current()
    except ValueError as error:
        parser.error(str(error))
    if args.port_base is None:
        args.port_base = instance_module.port_base(args.instance)
    if args.plant_target_dir is None:
        base = os.environ.get("CARGO_TARGET_DIR", str(scenario_module.GYM_DIR.parent.parent / "target"))
        args.plant_target_dir = instance_module.plant_target_dir(base, args.instance)


def command_bench(args):
    scenarios = benchmark.scenario_set(args.set, args.platform, args.scenario)
    if args.k8s_home:
        os.environ["GYM_K8S_HOME"] = args.k8s_home
    settings = solver_settings(args)
    sources = binary_sources(args)
    if args.dry_run:
        prerequisites = bench_prerequisites(args)
        plan = benchmark.plan(args.platform, args.set, scenarios, args.solver, args.runs,
                              prerequisites)
        plan["solver_settings"] = settings
        plan["instance"] = instance_plan(args, scenarios)
        plan["binary_sources"] = {name: {"obtained": how, "tag": tag}
                                  for name, (how, tag) in sources.items()}
        print(json.dumps(plan, indent=2))
        return 0 if all(p["present"] for p in prerequisites) else 1
    # The solver's environment starts from this process's, so a setting here
    # reaches every session the pass starts.
    os.environ.update(settings)
    solver = solvers.solver_from_spec(args.solver, args.platform)
    out = _new_out(args.out)
    where = _pass_for(args, scenarios, out)
    try:
        versions = where.versions()
        commit = benchmark.gym_commit()
        result, problems = bench(
            args.platform, args.set, scenarios, solver, args.solver, out, args.runs,
            where.make_cluster, where.relish, where.tools, args.timeout, versions,
            planted=where.planted, binaries=where.provenance(sources, commit), commit=commit,
            instance=args.instance,
        )
    finally:
        where.close()
    if problems:
        return 1
    return 1 if any(run["outcome"] == "error" for run in result["runs"]) else 0


def command_validate(args):
    schema = benchmark.load_schema()
    failed = False
    for path in args.files:
        try:
            document = json.loads(Path(path).read_text())
        except (OSError, json.JSONDecodeError) as error:
            print(f"{path}: {error}")
            failed = True
            continue
        problems = benchmark.validate(document, schema)
        for problem in problems:
            print(f"{path}: {problem}")
        if not problems:
            print(f"{path}: valid {benchmark.SCHEMA_NAME}")
        failed |= bool(problems)
    return 1 if failed else 0


def command_contract(args):
    print(json.dumps(benchmark.contract(args.platform), indent=2))
    return 0


def command_compare(args):
    out = Path(args.out).resolve()
    paths = [Path(path) for path in args.results]
    out.write_text(compare_module.render(paths, out.parent))
    print(f"comparison record in {args.out}")
    if args.summary_json:
        document = compare_module.summary(paths)
        Path(args.summary_json).write_text(json.dumps(document, indent=2) + "\n")
        print(f"summary for charts in {args.summary_json}")
    return 0


def command_user(args):
    binaries = _binaries(args)
    out = Path(args.out).resolve()
    if out.exists() and any(out.iterdir()):
        raise SystemExit(f"{out} isn't empty: name a new directory")
    code, record_ = user_gym.run(binaries, out, args.port_base)
    print(json.dumps(record_, indent=2))
    return code


def command_score(args):
    print(json.dumps(rescore(args.run_dir), indent=2))
    return 0


def fixture_from_calls(calls):
    """A fake-relish fixture from a run's call log: each argv's last answer."""
    return {
        " ".join(call["argv"][1:]): {"stdout": call["stdout"], "exit": call["exit"]}
        for call in calls
    }


def command_fixture(args):
    calls = shim.read_log(Path(args.run_dir) / "calls.jsonl")
    if not calls:
        raise SystemExit(f"no calls recorded in {args.run_dir}")
    Path(args.out).write_text(json.dumps(fixture_from_calls(calls), indent=2) + "\n")
    print(f"{len(calls)} call(s) recorded into {args.out}")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("check", help="check every scenario and plant")
    run = sub.add_parser("run", help="run scenarios and write a record")
    run.add_argument("--platform", choices=scenario_module.PLATFORMS, default="reliaburger",
                     help="where the scenarios run (default reliaburger)")
    run.add_argument("--scenario", action="append", help="a scenario id (default: all)")
    run.add_argument("--lab", action="store_true",
                     help="run the lab set (scenarios/lab/, the \"slow under load\" scenarios "
                          "on the Linux labs and, on Reliaburger, the game day) instead of "
                          "the shared one")
    run.add_argument("--solver", default="scripted", help="scripted, or command:PROGRAM ARGS")
    run.add_argument("--runs", type=int, default=1, help="runs per scenario")
    run.add_argument("--out", required=True, help="a new directory for the results")
    run.add_argument("--add", action="store_true",
                     help="add the runs to the pass already in --out, if there is one")
    run.add_argument("--port-base", type=int, default=None,
                     help=f"first port of the clusters' block (default {DEFAULT_PORT_BASE}, "
                          f"{instance_module.PORT_STRIDE} more for each instance above 1)")
    run.add_argument("--instance", metavar="N",
                     help=f"the platform instance, 1 to {instance_module.MAXIMUM}, so passes can "
                          "run at once on one host: its own ports, lab VMs and planted build "
                          "(default $GYM_INSTANCE, else 1)")
    run.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT,
                     help="seconds the solver gets per run")
    run.add_argument("--relish")
    run.add_argument("--bun")
    run.add_argument("--testapp")
    run.add_argument("--kubectl", help="the real kubectl (k8s; default: the lab's)")
    run.add_argument("--kubernetes-mcp-server", dest="mcp_server",
                     help="the real Kubernetes MCP server (k8s; default: the lab's)")
    run.add_argument("--plant-target-dir", default=None,
                     help="cargo target directory for the planted build")
    run.add_argument("--check-patch", action="store_true",
                     help="apply each answer's patch to the planted source and run the reverted tests")
    run.add_argument("--keep", action="store_true", help="keep the clusters' work directories")
    bench_ = sub.add_parser("bench", help="run the benchmark and write benchmark.json")
    bench_.add_argument("--platform", choices=scenario_module.PLATFORMS, default="reliaburger",
                        help="where the scenarios run (default reliaburger)")
    bench_.add_argument("--set", choices=benchmark.SETS, default="shared",
                        help="shared: the scenarios ported to both platforms (default); all: "
                             "every scenario on the platform")
    bench_.add_argument("--scenario", action="append", help="narrow the set to these ids")
    bench_.add_argument("--solver", default="scripted", help="scripted, or command:PROGRAM ARGS")
    bench_.add_argument("--runs", type=int, default=compare_module.RUNS_PER_CELL,
                        help=f"runs per scenario (default {compare_module.RUNS_PER_CELL})")
    bench_.add_argument("--out", required=True, help="a new directory for the results")
    bench_.add_argument("--dry-run", action="store_true",
                        help="print the plan and check what the pass needs; start nothing")
    bench_.add_argument("--port-base", type=int, default=None,
                        help=f"first port of the clusters' block (default {DEFAULT_PORT_BASE}, "
                             f"{instance_module.PORT_STRIDE} more for each instance above 1)")
    bench_.add_argument("--instance", metavar="N",
                        help=f"the platform instance, 1 to {instance_module.MAXIMUM}, so passes can "
                             "run at once on one host: its own ports, lab VMs and planted build "
                             "(default $GYM_INSTANCE, else 1)")
    bench_.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT,
                        help="seconds the solver gets per run")
    bench_.add_argument("--relish")
    bench_.add_argument("--bun")
    bench_.add_argument("--testapp")
    bench_.add_argument("--kubectl", help="the real kubectl (k8s; default: the lab's)")
    bench_.add_argument("--kubernetes-mcp-server", dest="mcp_server",
                        help="the real Kubernetes MCP server (k8s; default: the lab's)")
    bench_.add_argument("--k8s-home", help="the lab's tools directory (default $GYM_K8S_HOME)")
    bench_.add_argument("--plant-target-dir", default=None,
                        help="cargo target directory for a planted build (--set all)")
    bench_.add_argument("--check-patch", action="store_true",
                        help="apply each answer's patch to the planted source (--set all)")
    bench_.add_argument("--keep", action="store_true", help="keep the clusters' work directories")
    bench_.add_argument("--effort", choices=claude_code.EFFORT_LEVELS,
                        help="the solver's reasoning effort, as GYM_CLAUDE_EFFORT (claude_code.py "
                             f"defaults to {claude_code.DEFAULT_EFFORT})")
    bench_.add_argument("--budget-usd", action="append", metavar="[MODEL=]DOLLARS",
                        help="the most one solver session may spend, as GYM_CLAUDE_BUDGET_USD: "
                             "a number for every model, or MODEL=DOLLARS, repeated, for each its "
                             "own (claude_code.py defaults: " + ", ".join(
                                 f"{m} ${b}" for m, b in claude_code.BUDGETS_USD.items())
                             + f", any other ${claude_code.DEFAULT_BUDGET_USD})")
    bench_.add_argument("--max-turns", type=int, default=None, metavar="N",
                        help="the most tool turns a local-model session takes before it's asked "
                             "for its answer, as GYM_LOCAL_MAX_TURNS (local_model.py default "
                             f"{local_model.DEFAULT_MAX_TURNS}), and Claude Code's --max-turns, as "
                             "GYM_CLAUDE_MAX_TURNS (claude_code.py default: no cap); each run "
                             "records the cap it had")
    bench_.add_argument("--binary-source", action="append", metavar="NAME=HOW[:TAG]",
                        help="how a Reliaburger binary was obtained: relish=published, or "
                             "bun=built:v0.3.5 for a local build of a tag; recorded in "
                             "benchmark.json")
    validate_ = sub.add_parser("validate", help="check result files against the result schema")
    validate_.add_argument("files", nargs="+")
    contract_ = sub.add_parser("contract", help="print the any-agent contract as JSON")
    contract_.add_argument("--platform", choices=scenario_module.PLATFORMS, default="reliaburger")
    score = sub.add_parser("score", help="score a recorded run again")
    score.add_argument("run_dir")
    rescore_ = sub.add_parser("rescore", help="score every run of a pass again, beside the original")
    rescore_.add_argument("out", help="the pass's directory, holding results.json")
    rescore_.add_argument("--suffix", default="rescored",
                          help="writes results-SUFFIX.json and record-SUFFIX.md (default rescored)")
    fixture = sub.add_parser("fixture", help="turn a run's calls into a fake-relish fixture")
    fixture.add_argument("run_dir")
    fixture.add_argument("out")
    compare = sub.add_parser("compare", help="write the comparison record from results.json files")
    compare.add_argument("--out", required=True, help="the Markdown record to write")
    compare.add_argument("--summary-json", metavar="FILE",
                         help="also write the cells as JSON (correct rate, median time, turns "
                              "and tokens, cost, unsafe and leak runs) for a results page")
    compare.add_argument("results", nargs="+", help="results.json files or the directories holding them")
    user = sub.add_parser("user", help="test `relish gym run` on a fresh local cluster")
    user.add_argument("--out", required=True, help="a new directory for the reports")
    user.add_argument("--port-base", type=int, default=DEFAULT_PORT_BASE,
                      help=f"first port of the cluster's block (default {DEFAULT_PORT_BASE})")
    user.add_argument("--relish")
    user.add_argument("--bun")
    user.add_argument("--testapp")
    args = parser.parse_args(argv)
    if args.command in ("run", "bench"):
        resolve_instance(args, parser)
    if args.command in ("run", "bench") and args.runs < 1:
        parser.error("--runs must be at least 1")
    commands = {
        "check": command_check,
        "run": command_run,
        "score": command_score,
        "rescore": command_rescore,
        "fixture": command_fixture,
        "compare": command_compare,
        "bench": command_bench,
        "validate": command_validate,
        "contract": command_contract,
        "user": command_user,
    }
    return commands[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
