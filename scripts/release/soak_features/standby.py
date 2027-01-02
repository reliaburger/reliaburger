"""The standby lane's checks (#2114, the 0.4.2 plan's group 8): a standby
copy that stays within its window, and an alert that says when it doesn't.

sustained/features/standby.sh puts the volumes of nodes 1 and 3 on Btrfs,
applies soak-standby (a write ledger on a managed volume, `max_loss = "3m"`,
so a copy every 90 s, sustained/node-loss.sh) once the cluster runs, and
collects at every settle and heavy check:

  standby-samples.jsonl  one line a check: {"t", "window" (a fault window
                         was open), "home", "standby" (the app's `standby`
                         from /v1/diagnostics/apps: state, copy_age_secs,
                         max_loss_secs, node), "alert" (standby_stale on the
                         home: firing, pending, inactive or unknown)}
  standby-probes.txt     one line a stale probe (cycles 0, 4, ...): the
                         standby's pulls from the home are cut for longer
                         than the window, then healed:
                         `EPOCH probe home=NODE standby=NODE fired=S|-
                         cleared=S|- ok|fail DETAIL`

What it proves, for the features page's standby row: outside fault windows
the copy is never late (the product's `stale`: too old for the leader to fail
over onto by itself, or soon to be) for longer than STALE_GRACE (a fault, or
the probe, may make it so; it must be current again within a copy interval or
two); `standby_stale` fires whenever the copy has been late for ALERT_LAG,
and doesn't stay firing once it's back; and a cut standby's alert fires and
clears (the probe).

Every check here is new in 0.4.2's gate, so the lane is on probation, as
0.4.0's and 0.4.1's new lanes were (maintainer decision, 5 December 2026).
A candidate without standby copies (0.4.2 group 3) drops the lane at setup,
with that reason, and fails nothing.
"""
import json

import sustained_check

PROBATION = True

APP = "soak-standby"
# What the product says about soak-standby is the lane's to judge
# (sustained_check.feature_wtf_entries, wtf_findings below): a probe and a
# failover make it stale on purpose. The failover lane leaves it to this one.
WTF_RESOURCES = ("app.soak-standby/default",)

# The app's window, as standby.sh applies it: a copy every 90 s.
MAX_LOSS = 180
# How long a copy may stay late outside fault windows: the copy
# after a fault comes within one interval (max_loss / 2) and a retry (30 s);
# the rest is slack for a seeding after a failover.
STALE_GRACE = MAX_LOSS + 300
# standby_stale has no hold, but metrics are collected every 10 s and a rule
# fires on its second evaluation, 30 s apart; this is those and a minute's
# slack.
ALERT_LAG = 130


def late_after(max_loss):
    """The age at which a copy is late, in seconds: src/standby/spec.rs's
    late_copy_ms (test_soak_feature_standby.py pins both to one table)."""
    interval, too_old = max_loss / 2, max_loss - 60
    warned = too_old - max(70, (too_old - interval) / 2)
    return warned if warned >= interval + 20 else too_old


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def judge_samples(state, text):
    """Each new sample (by time), in order."""
    found = []
    last = state.get("last_sample", 0)
    for line in (text or "").splitlines():
        try:
            sample = json.loads(line)
        except ValueError:
            continue
        if not isinstance(sample, dict) or not isinstance(sample.get("t"), int) or sample["t"] <= last:
            continue
        last = sample["t"]
        found += judge_sample(state, sample)
    state["last_sample"] = last
    return found


def judge_sample(state, sample):
    """One sample against the streaks it continues or ends."""
    found = []
    at = sample["t"]
    standby = sample.get("standby")
    bump(state, "samples")
    if not isinstance(standby, dict):
        state.pop("stale_since", None)
        state.pop("firing_since", None)
        return found
    window = bool(sample.get("window"))
    max_loss = standby.get("max_loss_secs") or MAX_LOSS
    late = late_after(max_loss)
    age = standby.get("copy_age_secs")
    stale = standby.get("state") in ("stale", "lost") or (isinstance(age, int) and age > late)
    if isinstance(age, int):
        state["age_max"] = max(state.get("age_max", 0), age)
        if not window:
            state["quiet_age_max"] = max(state.get("quiet_age_max", 0), age)
    # A copy late outside fault windows, for too long.
    if stale and not window:
        since = state.setdefault("stale_since", at)
        if at - since > STALE_GRACE and not state.get("stale_reported"):
            state["stale_reported"] = True
            bump(state, "stale_failures")
            found.append(sustained_check.finding(
                "standby-stale", "fail",
                f"the copy has been late (over {late:.0f} s) outside fault windows for {at - since} s "
                f"(state {standby.get('state')}, age {age if age is not None else '-'} s, standby "
                f"{standby.get('node') or '-'})", sample.get("home")))
    else:
        state.pop("stale_since", None)
        state.pop("stale_reported", None)
    alert = sample.get("alert")
    if alert not in ("firing", "pending", "inactive"):
        return found
    # The alert must fire once the copy has been late long enough.
    if isinstance(age, int) and age > late + ALERT_LAG and alert != "firing":
        bump(state, "alert_missing")
        found.append(sustained_check.finding(
            "standby-alert", "fail",
            f"standby_stale is {alert} with the copy {age} s old, {age - late:.0f} s after it was late",
            sample.get("home")))
    # And not stay firing once the copy is back.
    if alert == "firing" and isinstance(age, int) and age <= late:
        since = state.setdefault("firing_since", at)
        if at - since > ALERT_LAG and not state.get("firing_reported"):
            state["firing_reported"] = True
            bump(state, "alert_stuck")
            found.append(sustained_check.finding(
                "standby-alert", "fail",
                f"standby_stale still fires {at - since} s after a fresh copy came "
                f"({age} s old)", sample.get("home")))
    else:
        state.pop("firing_since", None)
        state.pop("firing_reported", None)
    return found


PROBE_FIELDS = ("home", "standby", "fired", "cleared")


def parse_probe(line):
    """A standby-probes.txt line as a dict, or None."""
    parts = line.strip().split(" ", len(PROBE_FIELDS) + 2)
    if len(parts) < len(PROBE_FIELDS) + 3 or parts[1] != "probe" or not parts[0].isdigit():
        return None
    fields = dict(part.split("=", 1) for part in parts[2:2 + len(PROBE_FIELDS)] if "=" in part)
    if set(fields) != set(PROBE_FIELDS):
        return None
    rest = parts[2 + len(PROBE_FIELDS):]
    verdict, _, detail = (rest[0] if rest else "").partition(" ")
    if verdict not in ("ok", "fail"):
        return None
    return dict(at=int(parts[0]), verdict=verdict, detail=detail, **fields)


def judge_probes(state, text):
    """Each stale probe standby.sh recorded, once: it passes when the alert
    fired while the standby was cut off and cleared once it was healed."""
    found = []
    seen = state.setdefault("probes_seen", [])
    for line in (text or "").splitlines():
        probe = parse_probe(line)
        if probe is None or probe["at"] in seen:
            continue
        seen.append(probe["at"])
        if probe["verdict"] == "ok" and probe["fired"] != "-" and probe["cleared"] != "-":
            bump(state, "probes_ok")
            continue
        bump(state, "probes_failed")
        found.append(sustained_check.finding(
            "standby-probe", "fail",
            f"fired {probe['fired']} s, cleared {probe['cleared']} s, standby {probe['standby']}: {probe['detail']}",
            probe["home"]))
    return found


def findings(state, snapshot, now, fault_window):
    return (judge_samples(state, sustained_check.read(snapshot, "standby-samples.jsonl"))
            + judge_probes(state, sustained_check.read(snapshot, "standby-probes.txt")))


def wtf_findings(state, entries, now, fault_window):
    """The product's findings about soak-standby (standby-stale, -lost,
    -seeding-slow, -new-volume), held to the core's limits, as the
    front_address lane holds its own: critical for five minutes, a warning
    for ten, nothing inside a fault window. A probe or a failover makes the
    copy stale on purpose, inside its window."""
    found = sustained_check.wtf_findings(state.setdefault("wtf", {}), entries, now, fault_window)
    return [dict(item, check="standby-wtf") for item in found]


def cycles(metadata):
    if metadata.get("tier") == "final":
        return 8
    if metadata.get("schedule") == "compressed":
        return 4
    return max(int(metadata.get("duration_target") or 0) // 3600, 1)


def probes_owed(metadata):
    """A probe every fourth cycle, from cycle 0 (standby.sh)."""
    return max((cycles(metadata) + 3) // 4, 1)


def required(metadata):
    return {"feature:standby:probe": probes_owed(metadata)}


def gates(state, metadata, elapsed):
    get = state.get
    owed = probes_owed(metadata)
    return [
        dict(feature="Standby copies",
             check=f"outside fault windows the copy is never late for more than {STALE_GRACE} s",
             observed=f"{get('samples', 0)} samples, oldest copy {get('quiet_age_max', '-')} s outside windows "
                      f"({get('age_max', '-')} s in all), {get('stale_failures', 0)} stale",
             required="≥ 1 sample, 0 stale",
             verdict="PASS" if get("samples") and not get("stale_failures") else "FAIL"),
        dict(feature="Standby copies",
             check="standby_stale fires when the copy is late, clears when it's back, "
                   "and the stale probe sees both",
             observed=f"{get('probes_ok', 0)} probes passed, {get('probes_failed', 0)} failed; "
                      f"{get('alert_missing', 0)} missing, {get('alert_stuck', 0)} stuck",
             required=f"≥ {owed} probes, 0 failed, 0 missing, 0 stuck",
             verdict="PASS" if get("probes_ok", 0) >= owed and not get("probes_failed")
             and not get("alert_missing") and not get("alert_stuck") else "FAIL"),
    ]
