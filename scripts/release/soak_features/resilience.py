"""The resilience assessment lane's checks (#631, the 0.4.2 plan's group 6
and group 8): what `GET /v1/resilience` said losing a node would do, against
what losing it did.

The soak loses a node in the failover lane's slot (the standby app's home,
odd cycles, 1, 5, ... compressed) or, without that lane, in this lane's own slot (a node chosen
by the run's seed, on the same cycles, powered off for NODE_LOSS_HOLD). Just before
the power goes, sustained/node-loss.sh asks the leader for the assessment,
while every node is up (once one is suspect the whole assessment is
"unknown", by design); then every five seconds until the node is back it
reads each app's ready instances on the other nodes and whether the cluster
has a leader. Each loss is one JSON line in resilience-losses.jsonl:

  {"t", "node", "maker", "prediction" (the Assessment, None if the leader
   gave none), "error", "before" ({NAMESPACE/APP: ready}), "samples"
   ([{"t", "ready", "leader"}]), "ended" (when it was powered on)}

For each app the assessment has a loss entry for that node:

- `serving: keeps`, but the app had no ready instance in two reads in a row:
  the assessment was optimistic, and that fails.
- `replacement: restored`, the node stayed down for REPLACE_AFTER, and the
  app ended below its count before: optimistic, fails.
- `replacement: not_needed` is a daemon set's: one copy per node, so the
  lost node's copy goes with it and nothing replaces it. The app may end
  one below its count before; below that (a survivor's copy gone too) is
  optimistic and fails. The 0.4.2 gate held daemon sets to their whole
  count and failed all twelve of the soak's for a loss they survived as
  predicted (#3388).
- `council_keeps_quorum: true`, and the cluster had no leader in two reads
  in a row past QUORUM_GRACE: fails.
- `serving: stops` but the app kept serving, or a replacement predicted to
  wait (`waits_for_volume`, `short`, ...) that came: pessimistic. That's
  recorded, not failed: the assessment doesn't know standby copies yet
  (#631's DataOutcome says so), so soak-standby is pessimistic every time,
  and a pessimistic answer misleads nobody into a loss.

A whole assessment that's "unknown" before the loss is counted, not judged.
New in 0.4.2's gate, so on probation; a candidate without `/v1/resilience`
(0.4.2 group 6) drops the lane at setup with that reason.
"""
import json

import node_loss
import sustained_check

PROBATION = True

# soak-spread's goal is the lane's to judge: an unmet goal is the product
# answering for it, counted in the record rather than failing a settle.
WTF_RESOURCES = ("app.soak-spread/default",)

# The plain power-off of this lane's own slot, when the failover lane isn't
# running: long enough for the leader to replace what it can (the
# scheduler's lost-node wait is 120 s, src/standby/place.rs LOST_AFTER).
NODE_LOSS_HOLD = 210
# A loss this long has given the leader time to place replacements.
REPLACE_AFTER = 180
# A leader on the lost node: an election takes seconds.
QUORUM_GRACE = 30

WAITING = ("short", "quota_blocked", "waits_for_volume", "no_quorum", "held_by_move")


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def loss_for(app, node):
    """The app's predicted outcome of losing NODE, or None (it doesn't run
    there)."""
    for outcome in app.get("losses") or ():
        loss = outcome.get("loss") or {}
        if loss.get("kind") == "node" and loss.get("node") == node:
            return outcome
    return None


def copies_on(app, node):
    """How many of a daemon set's copies ran on NODE: one if the assessment
    placed it there. Nothing replaces those (`not_needed`, #3388)."""
    return 1 if node in (app.get("nodes") or ()) else 0


def two_in_a_row(samples, test):
    """Whether TEST holds for two consecutive samples."""
    hits = [bool(test(sample)) for sample in samples]
    return any(first and second for first, second in zip(hits, hits[1:]))


def judge_loss(loss):
    """(optimistic, pessimistic, judged) for one loss: two lists of
    sentences and how many apps were compared."""
    optimistic, pessimistic = [], []
    prediction = loss.get("prediction")
    node = loss.get("node")
    samples = [sample for sample in loss.get("samples") or () if isinstance(sample, dict)]
    before = loss.get("before") or {}
    ended = loss.get("ended")
    lasted = (ended if isinstance(ended, int) else (samples[-1]["t"] if samples else loss["t"])) - loss["t"]
    judged = 0
    for app in (prediction or {}).get("apps") or ():
        identity = app.get("app") or {}
        key = f"{identity.get('namespace') or 'default'}/{identity.get('name')}"
        outcome = loss_for(app, node)
        if outcome is None or app.get("unknown") or not before.get(key):
            continue
        judged += 1
        serving = (outcome.get("serving") or {}).get("kind")
        replacement = (outcome.get("replacement") or {}).get("kind")
        stopped = two_in_a_row(samples, lambda sample: (sample.get("ready") or {}).get(key, 0) == 0)
        if serving == "keeps" and stopped:
            optimistic.append(f"{key}: predicted to keep serving without {node}, stopped")
        if serving == "stops" and not any((sample.get("ready") or {}).get(key, 0) == 0 for sample in samples):
            pessimistic.append(f"{key}: predicted to stop without {node}, kept serving")
        last = (samples[-1].get("ready") or {}).get(key, 0) if samples else 0
        if lasted >= REPLACE_AFTER:
            if replacement == "restored" and last < before[key]:
                optimistic.append(f"{key}: predicted {replacement} without {node}, ended at {last} of {before[key]} "
                                  f"after {lasted} s")
            kept = before[key] - copies_on(app, node)
            if replacement == "not_needed" and last < kept:
                optimistic.append(f"{key}: predicted {replacement} without {node}, ended at {last} of the {kept} "
                                  f"on the other nodes after {lasted} s")
            if replacement in WAITING and last >= before[key]:
                pessimistic.append(f"{key}: predicted {replacement} without {node}, back at {last} of "
                                   f"{before[key]} after {lasted} s")
    council = [outcome.get("council_keeps_quorum") for app in (prediction or {}).get("apps") or ()
               for outcome in [loss_for(app, node)] if outcome]
    late = [sample for sample in samples if sample.get("t", 0) - loss["t"] >= QUORUM_GRACE]
    if True in council and two_in_a_row(late, lambda sample: sample.get("leader") is False):
        optimistic.append(f"the council was predicted to keep quorum without {node}, and had no leader")
    return optimistic, pessimistic, judged


def judge_losses(state, text):
    """Each loss, once."""
    found = []
    seen = state.setdefault("losses_seen", [])
    for line in (text or "").splitlines():
        try:
            loss = json.loads(line)
        except ValueError:
            continue
        if not isinstance(loss, dict) or not isinstance(loss.get("t"), int) or loss["t"] in seen:
            continue
        seen.append(loss["t"])
        prediction = loss.get("prediction")
        if not isinstance(prediction, dict) or prediction.get("unknown"):
            bump(state, "unknown")
            reason = (prediction or {}).get("unknown") if isinstance(prediction, dict) else loss.get("error")
            state.setdefault("unknown_reasons", []).append(str(reason or "no assessment"))
            continue
        optimistic, pessimistic, judged = judge_loss(loss)
        bump(state, "losses")
        bump(state, "apps_judged", judged)
        bump(state, "pessimistic", len(pessimistic))
        kept = state.setdefault("pessimistic_examples", [])
        kept += [entry for entry in pessimistic if entry not in kept][:5 - len(kept)]
        if optimistic:
            bump(state, "optimistic", len(optimistic))
            found.append(sustained_check.finding("resilience", "fail", "; ".join(optimistic), loss.get("node")))
    return found


def findings(state, snapshot, now, fault_window):
    return judge_losses(state, sustained_check.read(snapshot, "resilience-losses.jsonl"))


def wtf_findings(state, entries, now, fault_window):
    """`relish wtf` on soak-spread (two replicas, `survive_node_loss`): an
    unmet goal outside fault windows is counted for the record."""
    unmet = [entry for entry in entries.get("warnings", []) + entries.get("critical", [])
             if entry.get("id") == "resilience-goal-unmet"]
    if unmet and not fault_window:
        bump(state, "goal_unmet")
    return []


def losses_owed(metadata):
    """The cycles with a node loss (node_loss.losses_owed)."""
    return node_loss.losses_owed(metadata)


def required(metadata):
    return {"feature:resilience:loss": losses_owed(metadata)}


def gates(state, metadata, elapsed):
    get = state.get
    owed = losses_owed(metadata)
    examples = "; ".join(get("pessimistic_examples", [])) or "none"
    return [dict(
        feature="Resilience assessment",
        check="what the assessment said losing a node would do is never better than what losing it did "
              "(serving, replacement, council quorum)",
        observed=f"{get('losses', 0)} losses judged ({get('apps_judged', 0)} apps), {get('unknown', 0)} unknown, "
                 f"{get('optimistic', 0)} optimistic, {get('pessimistic', 0)} pessimistic (recorded: {examples}); "
                 f"soak-spread's goal unmet at {get('goal_unmet', 0)} checks outside fault windows",
        required=f"≥ {owed} judged, 0 optimistic",
        verdict="PASS" if get("losses", 0) >= owed and not get("optimistic") else "FAIL")]
