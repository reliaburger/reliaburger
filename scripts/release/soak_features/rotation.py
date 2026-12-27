"""The soak's rotation feature: the checker's side (the soak coverage plan's
chunk G, #2646). The harness's side is sustained/features/rotation.sh.

Once a tier the harness rotates three things, each in a cycle slot outside
fault windows:

- the Node CA (`relish ca rotate --role node`, signed with the root CA
  backup the quickstart wrote), then finalises it as soon as the council
  lets it, which is once every node trusts the new CA and holds a leaf
  from it;
- the Workload CA, which can only be finalised once every leaf the old CA
  signed has expired, an hour later (a final does that; a fast tier
  usually ends first, and finalises only while a read can still follow);
- the workload JWT signing key (`relish identity rotate-signing-key`). The
  old key keeps verifying for 75 minutes, then the JWKS drops it and its
  tokens are refused (docs/manual/10_security.md, "Rotating the workload
  signing key").

Everything the harness sees lands in `rotation/observations.log` in the
evidence, one line each, `KIND at=EPOCH key=value ... [detail=free text]`:

  ROTATE      role= result=begun|failed|skipped old=FINGERPRINT
  FINALISE    role= result=ok|refused
  NODECERT    node= serial= notbefore= ca=FINGERPRINT chain=ok|fail
              (the certificate a node's API serves, and the Node CA it
              presents beside it)
  WORKLOADCERT node= app= serial= notbefore= issuer=FINGERPRINT|none
              bundle=FP,FP,... (a workload's cert.pem, and which CA in its
              own ca.pem signed it)
  TOKEN       node= app= kind=token|api-token kid= iat= exp=
              verify=ok|fail|nokey|unavailable (checked against the JWKS of
              the same node, fetched just before)
  JWKS        node= kids=KID,KID
  JWTROTATE   result=ok|failed before=KID key=KID retiring=KID retire_after=
  OLDTOKEN    node= exp= status=HTTP (an API token from before the JWT
              rotation, presented to the node's API)
  AUDIT       action= count= (records since the run started)

The module reads the new lines at each check, plus the mTLS pair's lines
(chunk B's network feature) from the snapshot, to judge the pair across
each CA rotation. On probation for 0.4.0 (maintainer decision, 5 December
2026).

Run as a script, it's the harness's helper: it turns PEM files, JWTs, a
JWKS and audit output into those lines (see main)."""
import argparse
import base64
import calendar
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import sustained_check  # noqa: E402

PROBATION = True

OBSERVATIONS = "rotation/observations.log"
# The council finalises the Node CA once every node has moved, which takes
# about a minute a node; the plan allows 20 minutes from the rotation.
NODE_FINALISE_LIMIT = 1200
# A Workload CA's leaves live an hour, so its finalise is refused until then;
# the harness tries at each heavy check (every 5 minutes) and each cycle
# slot, so it should land within half an hour of that.
WORKLOAD_LEAF_LIFETIME = 3600
WORKLOAD_FINALISE_SLACK = 1800
# Leaves are backdated this much for clock skew (sesame::ca::CLOCK_SKEW_BACKDATE).
BACKDATE = 300
# A leaf issued this long after the rotation command returned must come from
# the new CA: the host's clock and the guests' may differ a little.
ISSUED_MARGIN = 30
# The JWT overlap's edges: a node picks a rotation up within 5 s.
JWT_GRACE = 30
# A read this long after a finalise must no longer name the retiring CA:
# the workloads have had time to pick the new bundle up. The harness only
# finalises while a read that late can still follow (ROTATION_READ_AFTER in
# sustained/features/rotation.sh, #3228).
SETTLE_AFTER_FINALISE = 60
# After a finalise, the mTLS pair is watched this much longer.
SPAN_AFTER = 600
# The fewest mTLS exchanges a rotation's span must show.
MTLS_FLOOR = 10
NODES = 3
ROLES = ("node", "workload")

PEM = re.compile(r"-----BEGIN CERTIFICATE-----\s+(.*?)-----END CERTIFICATE-----", re.S)
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def network_module():
    """Chunk B's checks: its mTLS line parser and its fault-window clock."""
    spec = importlib.util.spec_from_file_location("rotation_network", Path(__file__).with_name("network.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


network = network_module()


# --- the observation lines ------------------------------------------------------

def parse_line(text):
    """One observation line as (KIND, fields), or None. `detail=` takes the
    rest of the line."""
    parts = text.strip().split(" ")
    if not parts or not parts[0].isupper():
        return None
    fields = {}
    for index, part in enumerate(parts[1:], 1):
        if part.startswith("detail="):
            fields["detail"] = " ".join(parts[index:])[len("detail="):]
            break
        if "=" in part:
            key, value = part.split("=", 1)
            fields[key] = value
    try:
        fields["at"] = int(fields["at"])
    except (KeyError, ValueError):
        return None
    return parts[0], fields


def number(fields, key, default=None):
    try:
        return int(fields[key])
    except (KeyError, ValueError):
        return default


def new_lines(state, evidence):
    """The observation lines since the last check: whole lines only, so a
    line the harness is still writing waits for the next check."""
    path = Path(evidence) / OBSERVATIONS
    if not path.exists():
        return []
    text = path.read_text()
    offset = state.get("offset", 0)
    end = text.rfind("\n") + 1
    if end <= offset:
        return []
    state["offset"] = end
    return [parsed for parsed in map(parse_line, text[offset:end].splitlines()) if parsed]


def bump(state, name, by=1):
    counts = state.setdefault("counts", {})
    counts[name] = counts.get(name, 0) + by


# --- applying each line -----------------------------------------------------------

def fail(check, detail, target=None):
    return sustained_check.finding(f"rotation-{check}", "fail", detail, target)


def take_rotate(state, fields):
    role = fields.get("role")
    if role not in ROLES:
        return []
    ca = state.setdefault("ca", {}).setdefault(role, {})
    result = fields.get("result")
    if result == "begun" and "rotated" not in ca:
        ca.update(rotated=fields["at"], old=fields.get("old", "-"))
        return []
    if result == "failed":
        ca["failed"] = ca.get("failed", 0) + 1
        return [fail(f"{role}-ca", f"`relish ca rotate --role {role}` failed: {fields.get('detail', '')}")]
    return []


def take_finalise(state, fields):
    role = fields.get("role")
    ca = state.setdefault("ca", {}).setdefault(role, {}) if role in ROLES else None
    if ca is None or "rotated" not in ca or "finalised" in ca:
        return []
    if fields.get("result") != "ok":
        ca["refusals"] = ca.get("refusals", 0) + 1
        ca["last_refusal"] = fields.get("detail", "")
        return []
    ca["finalised"] = fields["at"]
    took = fields["at"] - ca["rotated"]
    if role == "workload" and took < WORKLOAD_LEAF_LIFETIME - 60:
        return [fail("workload-ca", f"the Workload CA rotation was finalised {took} s after it began, before "
                                    f"the old CA's leaves could have expired ({WORKLOAD_LEAF_LIFETIME} s)")]
    return []


def issued_after(ca, fields):
    """Was this leaf issued after the rotation began?"""
    notbefore = number(fields, "notbefore")
    return notbefore is not None and notbefore + BACKDATE > ca["rotated"] + ISSUED_MARGIN


def take_nodecert(state, fields):
    node = fields.get("node", "?")
    ca = state.get("ca", {}).get("node", {})
    if fields.get("chain") != "ok":
        bump(state, "node_chain_failed")
        return [fail("node-ca", f"{node}'s API certificate (serial {fields.get('serial')}) doesn't chain to the "
                                f"root through the Node CA it presents", node)]
    if "rotated" not in ca:
        return []
    found = []
    old = fields.get("ca") == ca.get("old")
    if issued_after(ca, fields):
        bump(state, "node_new_from_old" if old else "node_new_from_new")
        if old:
            found.append(fail("node-ca", f"{node}'s API certificate {fields.get('serial')}, issued after the Node "
                                         f"CA rotation, comes from the retiring CA", node))
    if "finalised" in ca and fields["at"] > ca["finalised"] + SETTLE_AFTER_FINALISE:
        moved = state.setdefault("node_moved", {})
        if old:
            bump(state, "node_after_on_old")
            found.append(fail("node-ca", f"{node} still serves a certificate from the retiring Node CA after the "
                                         f"rotation was finalised", node))
        else:
            moved[node] = fields.get("ca")
    return found


def take_workloadcert(state, fields):
    where = f"{fields.get('app', '?')} on {fields.get('node', '?')}"
    issuer = fields.get("issuer", "none")
    if issuer == "none":
        bump(state, "workload_unchained")
        return [fail("workload-ca", f"{where}: cert.pem (serial {fields.get('serial')}) doesn't chain to any CA "
                                    f"in its own ca.pem", fields.get("node"))]
    ca = state.get("ca", {}).get("workload", {})
    if "rotated" not in ca:
        return []
    found = []
    old = issuer == ca.get("old")
    bundle = [item for item in fields.get("bundle", "").split(",") if item]
    if issued_after(ca, fields):
        bump(state, "workload_new_from_old" if old else "workload_new_from_new")
        if old:
            found.append(fail("workload-ca", f"{where}: certificate {fields.get('serial')}, issued after the "
                                             f"Workload CA rotation, comes from the retiring CA", fields.get("node")))
    elif fields["at"] > ca["rotated"] + 60 and len(bundle) >= 2:
        # Before the finalise, ca.pem holds the old Workload CA, the new one
        # and the root.
        bump(state, "workload_two_ca_bundles")
    if "finalised" in ca and fields["at"] > ca["finalised"] + SETTLE_AFTER_FINALISE:
        if old or ca.get("old") in bundle:
            bump(state, "workload_after_on_old")
            found.append(fail("workload-ca", f"{where}: {'its certificate' if old else 'its ca.pem'} still "
                                             f"names the retiring Workload CA after the rotation was finalised",
                              fields.get("node")))
        else:
            bump(state, "workload_after_ok")
    return found


def take_jwtrotate(state, fields):
    jwt = state.setdefault("jwt", {})
    if fields.get("result") != "ok":
        jwt["failed"] = jwt.get("failed", 0) + 1
        return [fail("jwt", f"`relish identity rotate-signing-key` failed: {fields.get('detail', '')}")]
    if "rotated" in jwt:
        return []
    jwt.update(rotated=fields["at"], key=fields.get("key"), old=fields.get("retiring"),
               retire_after=number(fields, "retire_after", 0))
    if fields.get("before") not in (None, "-", fields.get("retiring")):
        return [fail("jwt", f"the rotation retired key {fields.get('retiring')}, but the JWKS served "
                            f"{fields.get('before')} before it")]
    return []


def take_jwks(state, fields):
    jwt = state.get("jwt", {})
    if "rotated" not in jwt:
        return []
    kids = set(fields.get("kids", "").split(","))
    node = fields.get("node", "?")
    if jwt["rotated"] + JWT_GRACE <= fields["at"] < jwt["retire_after"] - JWT_GRACE:
        if {jwt["key"], jwt["old"]} <= kids:
            bump(state, "jwks_overlap_both")
        else:
            bump(state, "jwks_overlap_missing")
            return [fail("jwt", f"{node}'s JWKS served {fields.get('kids')} during the overlap, not both "
                                f"{jwt['key']} and {jwt['old']}", node)]
    if fields["at"] > jwt["retire_after"] + JWT_GRACE:
        if jwt["old"] in kids or jwt["key"] not in kids:
            bump(state, "jwks_after_wrong")
            return [fail("jwt", f"{node}'s JWKS served {fields.get('kids')} after the old key's window ended at "
                                f"{jwt['retire_after']}, not only {jwt['key']}", node)]
        bump(state, "jwks_after_only_new")
    return []


def take_token(state, fields):
    node = fields.get("node", "?")
    verdict = fields.get("verify")
    bump(state, f"token_verify_{verdict}" if verdict in ("ok", "fail", "nokey", "unavailable") else "token_verify_fail")
    found = []
    if verdict in ("fail", "nokey"):
        found.append(fail("jwt", f"{fields.get('app')}'s {fields.get('kind')} on {node} (kid {fields.get('kid')}) "
                                 f"didn't verify against the JWKS: {verdict}", node))
    jwt = state.get("jwt", {})
    iat = number(fields, "iat")
    if "rotated" in jwt and iat is not None and iat > jwt["rotated"] + JWT_GRACE:
        if fields.get("kid") == jwt["key"]:
            bump(state, "token_new_key")
        else:
            bump(state, "token_new_wrong_key")
            found.append(fail("jwt", f"{fields.get('app')}'s {fields.get('kind')} on {node}, issued after the "
                                     f"signing-key rotation, is signed with {fields.get('kid')}, not {jwt['key']}",
                              node))
    return found


def take_oldtoken(state, fields):
    jwt = state.get("jwt", {})
    if "rotated" not in jwt:
        return []
    node = fields.get("node", "?")
    accepted = fields.get("status") == "200"
    expires = number(fields, "exp", 0)
    if fields["at"] < min(expires, jwt["retire_after"]) - JWT_GRACE:
        bump(state, "old_token_accepted" if accepted else "old_token_refused_early")
        if not accepted:
            return [fail("jwt", f"{node} refused an API token from before the signing-key rotation (HTTP "
                                f"{fields.get('status')}) while it was still valid", node)]
    elif fields["at"] > jwt["retire_after"] + JWT_GRACE:
        bump(state, "old_token_accepted_after" if accepted else "old_token_refused_after")
        if accepted:
            return [fail("jwt", f"{node} still accepted a token signed with the retired key {jwt['old']}", node)]
    return []


def take_audit(state, fields):
    audit = state.setdefault("audit", {})
    action = fields.get("action")
    if action:
        audit[action] = max(audit.get(action, 0), number(fields, "count", 0))
    return []


TAKE = {"ROTATE": take_rotate, "FINALISE": take_finalise, "NODECERT": take_nodecert,
        "WORKLOADCERT": take_workloadcert, "JWTROTATE": take_jwtrotate, "JWKS": take_jwks, "TOKEN": take_token,
        "OLDTOKEN": take_oldtoken, "AUDIT": take_audit}


# --- the mTLS pair across the CA rotations ------------------------------------------

def spans(state):
    """The stretches the mTLS pair is judged in: each CA rotation, from its
    start to SPAN_AFTER past its finalise (open while it isn't finalised)."""
    result = []
    for role in ROLES:
        ca = state.get("ca", {}).get(role, {})
        if "rotated" in ca:
            end = ca["finalised"] + SPAN_AFTER if "finalised" in ca else None
            result.append((role, ca["rotated"], end))
    return result


def span_of(state, ts):
    for role, start, end in spans(state):
        if ts >= start and (end is None or ts <= end):
            return role
    return None


def follow_mtls(state, lines):
    mtls = state.setdefault("mtls", {})
    runs = mtls.setdefault("runs", {})
    clock = state.setdefault("clock", {})
    found = []
    for line in sorted(lines, key=lambda line: (line["run"], line["seq"])):
        run = runs.setdefault(line["run"], dict(seq=0, streak=None))
        if line["seq"] <= run["seq"]:
            continue
        run.update(seq=line["seq"], ts=line["ts"])
        role = span_of(state, line["ts"])
        if role is None:
            run["streak"] = None
            continue
        verdict = line.get("ok", line.get("error", "error"))
        mtls["exchanges"] = mtls.get("exchanges", 0) + 1
        if verdict == "ok":
            mtls["ok"] = mtls.get("ok", 0) + 1
            if run["streak"] is not None:
                found += judge_streak(state, clock, run, line["ts"], role)
                run["streak"] = None
            continue
        if verdict.startswith("tls-"):
            mtls["tls_failures"] = mtls.get("tls_failures", 0) + 1
            found.append(fail("mtls", f"{line['name']} failed the TLS handshake with its peer during the {role} "
                                      f"CA rotation: {verdict} at {line['ts']} (run {line['run']}, line "
                                      f"{line['seq']})"))
        if run["streak"] is None:
            run["streak"] = line["ts"]
    for run in runs.values():
        if run["streak"] is not None:
            found += judge_streak(state, clock, run, run["ts"], span_of(state, run["ts"]) or "a")
    return found


def judge_streak(state, clock, run, end, role):
    outside = network.uncovered(clock.get("windows", []), run["streak"], end)
    mtls = state["mtls"]
    mtls["longest"] = max(mtls.get("longest", 0), outside)
    if outside <= network.OUTAGE_LIMIT or run.get("flagged") == run["streak"]:
        return []
    run["flagged"] = run["streak"]
    return [fail("mtls", f"mutual TLS between the pair failed for {outside} s outside fault windows during the "
                         f"{role} CA rotation (from {run['streak']} to {end})")]


# --- the checker's hooks ------------------------------------------------------------

def findings(state, snapshot, now, fault_window):
    evidence = Path(snapshot).parent.parent
    network.track_windows(state.setdefault("clock", {}), sustained_check.load_state(evidence), now, fault_window)
    state.setdefault("first_check", now)
    state["last_check"] = now
    found = []
    for kind, fields in new_lines(state, evidence):
        take = TAKE.get(kind)
        if take:
            found += take(state, fields)
    lines = network.parse(snapshot).get("mtls", [])
    found += follow_mtls(state, lines)
    mtls = state.get("mtls", {})
    keep = now - network.KEEP_SECONDS
    mtls["runs"] = {key: run for key, run in mtls.get("runs", {}).items() if run.get("ts", now) >= keep}
    return found


def item(name):
    return f"feature:rotation:{name}"


def required(metadata):
    names = ["rotate-jwt", "rotate-node", "finalise-node", "rotate-workload"]
    if metadata.get("tier") == "final":
        names += ["finalise-workload", "retire-jwt"]
    return {item(name): 1 for name in names}


def when(state, role):
    ca = state.get("ca", {}).get(role, {})
    return ca.get("rotated"), ca.get("finalised")


def verdict(passed):
    return "PASS" if passed else "FAIL"


def node_row(state):
    rotated, finalised = when(state, "node")
    ca = state.get("ca", {}).get("node", {})
    counts = state.get("counts", {})
    moved = state.get("node_moved", {})
    new_cas = set(moved.values())
    if rotated is None:
        observed = f"not rotated ({ca.get('failed', 0)} failed attempts)"
    elif finalised is None:
        observed = (f"rotated, not finalised ({ca.get('refusals', 0)} refusals; the last: "
                    f"{ca.get('last_refusal') or 'none'})")
    else:
        observed = (f"finalised {finalised - rotated} s after the rotation ({ca.get('refusals', 0)} refusals); "
                    f"afterwards {len(moved)} of {NODES} nodes served a certificate from the new CA")
    observed += (f"; {counts.get('node_new_from_new', 0)} certificates issued after the rotation from the new CA, "
                 f"{counts.get('node_new_from_old', 0)} from the retiring one; {counts.get('node_after_on_old', 0)} "
                 f"on the retiring CA after the finalise; {counts.get('node_chain_failed', 0)} broken chains")
    passed = (finalised is not None and finalised - rotated <= NODE_FINALISE_LIMIT and len(moved) >= NODES
              and len(new_cas) == 1 and counts.get("node_new_from_old", 0) == 0
              and counts.get("node_after_on_old", 0) == 0 and counts.get("node_chain_failed", 0) == 0)
    return dict(feature="Root CA backup and intermediate rotation",
                check="Node CA rotated and finalised; every node's API certificate then chains to the new Node CA",
                observed=observed,
                required=f"finalised ≤ {NODE_FINALISE_LIMIT} s; {NODES} of {NODES} nodes on one new CA; 0 on the "
                         f"retiring CA; 0 broken chains",
                verdict=verdict(passed))


def workload_rows(state, last):
    rotated, finalised = when(state, "workload")
    ca = state.get("ca", {}).get("workload", {})
    counts = state.get("counts", {})
    new_ok, new_old = counts.get("workload_new_from_new", 0), counts.get("workload_new_from_old", 0)
    if rotated is None:
        observed = f"not rotated ({ca.get('failed', 0)} failed attempts)"
    else:
        observed = (f"{new_ok} certificates issued after the rotation from the new CA, {new_old} from the "
                    f"retiring one; {counts.get('workload_two_ca_bundles', 0)} reads of a two-CA ca.pem")
    observed += f"; {counts.get('workload_unchained', 0)} that didn't chain to their own ca.pem"
    rows = [dict(feature="Root CA backup and intermediate rotation",
                 check="Workload CA rotated: certificates issued after it chain to the new CA",
                 observed=observed, required="≥ 1 from the new CA; 0 from the retiring one; 0 unchained",
                 verdict=verdict(rotated is not None and new_ok >= 1 and new_old == 0
                                 and counts.get("workload_unchained", 0) == 0))]
    owed = rotated is not None and last >= rotated + WORKLOAD_LEAF_LIFETIME + WORKLOAD_FINALISE_SLACK
    if not owed and finalised is None:
        return rows
    after_ok, after_old = counts.get("workload_after_ok", 0), counts.get("workload_after_on_old", 0)
    took = None if finalised is None else finalised - rotated
    observed = ("not finalised" + (f" ({ca.get('refusals', 0)} refusals; the last: {ca.get('last_refusal')})"
                                   if ca.get("refusals") else "")
                if took is None else f"finalised {took} s after the rotation")
    observed += f"; afterwards {after_ok} certificates and bundles read clean, {after_old} naming the retiring CA"
    passed = (took is not None and WORKLOAD_LEAF_LIFETIME - 60 <= took
              <= WORKLOAD_LEAF_LIFETIME + WORKLOAD_FINALISE_SLACK and after_ok >= 1 and after_old == 0)
    rows.append(dict(feature="Root CA backup and intermediate rotation",
                     check="Workload CA finalised once its leaves' hour was up; nothing names the retiring CA after",
                     observed=observed,
                     required=f"finalised {WORKLOAD_LEAF_LIFETIME - 60}–"
                              f"{WORKLOAD_LEAF_LIFETIME + WORKLOAD_FINALISE_SLACK} s after; ≥ 1 read; 0",
                     verdict=verdict(passed)))
    return rows


def mtls_row(state):
    mtls = state.get("mtls", {})
    rotations = [role for role, _, _ in spans(state)]
    observed = (f"{mtls.get('ok', 0)} of {mtls.get('exchanges', 0)} exchanges worked during the "
                f"{' and '.join(rotations) or 'no'} CA rotations; {mtls.get('tls_failures', 0)} TLS failures; "
                f"longest outage outside fault windows {mtls.get('longest', 0)} s")
    passed = (bool(rotations) and mtls.get("ok", 0) >= MTLS_FLOOR and mtls.get("tls_failures", 0) == 0
              and mtls.get("longest", 0) <= network.OUTAGE_LIMIT)
    return dict(feature="Root CA backup and intermediate rotation",
                check="workload-to-workload mTLS (soak-mtls-a and -b) keeps working through each CA rotation and "
                      "finalise",
                observed=observed, required=f"≥ {MTLS_FLOOR}; 0 TLS failures; ≤ {network.OUTAGE_LIMIT} s",
                verdict=verdict(passed))


def audit_row(state):
    audit = state.get("audit", {})
    begun = sum(1 for role in ROLES if when(state, role)[0] is not None)
    finalised = sum(1 for role in ROLES if when(state, role)[1] is not None)
    jwt = 1 if "rotated" in state.get("jwt", {}) else 0
    prepared_n, begun_n = audit.get("ca.rotation_prepared", 0), audit.get("ca.rotation_begun", 0)
    finalised_n, rotated_n = audit.get("ca.rotation_finalised", 0), audit.get("identity.signing_key_rotated", 0)
    observed = (f"ca.rotation_prepared {prepared_n}, ca.rotation_begun {begun_n}, ca.rotation_finalised "
                f"{finalised_n}, identity.signing_key_rotated {rotated_n}, identity.signing_key_retired "
                f"{audit.get('identity.signing_key_retired', 0)}")
    passed = (prepared_n >= begun and begun_n >= begun and finalised_n >= finalised and rotated_n >= jwt
              and begun + jwt > 0)
    return dict(feature="Root CA backup and intermediate rotation",
                check="every rotation step is in the audit log",
                observed=observed,
                required=f"≥ {begun}, {begun}, {finalised}, {jwt}",
                verdict=verdict(passed))


def jwt_rows(state, last):
    jwt = state.get("jwt", {})
    counts = state.get("counts", {})
    verified = counts.get("token_verify_ok", 0)
    failed = counts.get("token_verify_fail", 0) + counts.get("token_verify_nokey", 0)
    new_key, wrong = counts.get("token_new_key", 0), counts.get("token_new_wrong_key", 0)
    rotated = "rotated" in jwt
    rows = [dict(feature="Workload identity",
                 check="JWT verification: workload tokens verify against the JWKS; after the signing-key rotation "
                       "new ones carry the new key",
                 observed=(f"{verified} verified, {failed} failed, {counts.get('token_verify_unavailable', 0)} "
                           f"not checked (no OpenSSL with Ed25519); "
                           + (f"{new_key} issued after the rotation with the new key, {wrong} with another"
                              if rotated else f"not rotated ({jwt.get('failed', 0)} failed attempts)")),
                 required="≥ 1 verified; 0 failed; ≥ 1 with the new key; 0 with another",
                 verdict=verdict(rotated and verified >= 1 and failed == 0 and new_key >= 1 and wrong == 0))]
    both, missing = counts.get("jwks_overlap_both", 0), counts.get("jwks_overlap_missing", 0)
    accepted, refused = counts.get("old_token_accepted", 0), counts.get("old_token_refused_early", 0)
    rows.append(dict(feature="Workload identity",
                     check="JWT signing-key rotation: during the overlap the JWKS serves both keys and a token from "
                           "before the rotation still verifies",
                     observed=(f"JWKS read {both + missing} times in the overlap, {missing} without both keys; the "
                               f"pre-rotation API token accepted {accepted} times, refused {refused} times while "
                               f"valid"),
                     required="≥ 1 read, 0 without both; ≥ 1 accepted, 0 refused",
                     verdict=verdict(rotated and both >= 1 and missing == 0 and accepted >= 1 and refused == 0)))
    owed = rotated and last >= jwt["retire_after"] + 600
    after_ok, after_wrong = counts.get("jwks_after_only_new", 0), counts.get("jwks_after_wrong", 0)
    refused_after = counts.get("old_token_refused_after", 0)
    accepted_after = counts.get("old_token_accepted_after", 0)
    if owed or after_ok or after_wrong:
        rows.append(dict(
            feature="Workload identity",
            check="JWT signing-key rotation: once the overlap ends the old key is gone and its tokens are refused",
            observed=(f"JWKS read {after_ok + after_wrong} times after the old key's window, {after_wrong} still "
                      f"wrong; the old token refused {refused_after} times, accepted {accepted_after}; "
                      f"identity.signing_key_retired audited "
                      f"{state.get('audit', {}).get('identity.signing_key_retired', 0)} times"),
            required="≥ 1 read, 0 wrong; ≥ 1 refused, 0 accepted",
            verdict=verdict(after_ok >= 1 and after_wrong == 0 and refused_after >= 1 and accepted_after == 0)))
    return rows


def gates(state, metadata, elapsed):
    last = state.get("last_check", 0)
    return [node_row(state), *workload_rows(state, last), mtls_row(state), audit_row(state), *jwt_rows(state, last)]


# --- the harness's helper ---------------------------------------------------------

def certificates(text):
    """The DER bytes of each PEM certificate in TEXT, in order."""
    return [base64.b64decode("".join(body.split())) for body in PEM.findall(text)]


def fingerprint(der):
    return "sha256:" + hashlib.sha256(der).hexdigest()


def pem(der):
    body = base64.b64encode(der).decode()
    return ("-----BEGIN CERTIFICATE-----\n" + "\n".join(body[i:i + 64] for i in range(0, len(body), 64))
            + "\n-----END CERTIFICATE-----\n")


def openssl(*arguments, data=None):
    return subprocess.run(["openssl", *arguments], input=data, capture_output=True)


def describe_leaf(directory, der):
    """A leaf's serial and notBefore (epoch seconds), through openssl."""
    path = Path(directory) / "leaf.pem"
    path.write_text(pem(der))
    result = openssl("x509", "-in", str(path), "-noout", "-serial", "-startdate")
    fields = dict(line.split("=", 1) for line in result.stdout.decode().splitlines() if "=" in line)
    notbefore = "-"
    if "notBefore" in fields:
        try:
            notbefore = str(calendar.timegm(time.strptime(fields["notBefore"].strip(), "%b %d %H:%M:%S %Y %Z")))
        except ValueError:
            pass
    return fields.get("serial", "-"), notbefore, path


def signed_by(directory, leaf_path, issuer_der):
    """Did ISSUER sign the leaf? (`openssl verify` with it as the only anchor.)"""
    path = Path(directory) / "issuer.pem"
    path.write_text(pem(issuer_der))
    return openssl("verify", "-partial_chain", "-CAfile", str(path), str(leaf_path)).returncode == 0


def served_line(node, text, root, at):
    """NODECERT for an `openssl s_client -showcerts` transcript: the leaf,
    then the Node CA the server presents beside it."""
    found = certificates(text)
    if not found:
        return f"NODECERT at={at} node={node} serial=- notbefore=- ca=- chain=fail detail=no certificate served"
    with tempfile.TemporaryDirectory() as directory:
        serial, notbefore, leaf = describe_leaf(directory, found[0])
        ca = fingerprint(found[1]) if len(found) > 1 else "-"
        chain = "fail"
        if len(found) > 1:
            untrusted = Path(directory) / "untrusted.pem"
            untrusted.write_text(pem(found[1]))
            if openssl("verify", "-CAfile", str(root), "-untrusted", str(untrusted), str(leaf)).returncode == 0:
                chain = "ok"
    return f"NODECERT at={at} node={node} serial={serial} notbefore={notbefore} ca={ca} chain={chain}"


def b64url(text):
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def token_parts(token):
    header, payload, signature = token.split(".")
    return json.loads(b64url(header)), json.loads(b64url(payload)), f"{header}.{payload}".encode(), b64url(signature)


def verify_jwt(token, jwks):
    """ok, fail, nokey (the JWKS has no key with the token's kid) or
    unavailable (no OpenSSL that verifies Ed25519 here)."""
    try:
        header, _, signed, signature = token_parts(token)
    except (ValueError, json.JSONDecodeError):
        return "fail"
    key = next((key for key in jwks.get("keys", []) if key.get("kid") == header.get("kid")), None)
    if key is None:
        return "nokey"
    if header.get("alg") != "EdDSA" or key.get("crv") != "Ed25519" or shutil.which("openssl") is None:
        return "unavailable" if header.get("alg") == "EdDSA" else "fail"
    raw = b64url(key.get("x", ""))
    der = raw if len(raw) != 32 else ED25519_SPKI_PREFIX + raw
    with tempfile.TemporaryDirectory() as directory:
        public = Path(directory) / "key.pem"
        body = base64.b64encode(der).decode()
        public.write_text(f"-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----\n")
        (Path(directory) / "signed").write_bytes(signed)
        (Path(directory) / "signature").write_bytes(signature)
        result = openssl("pkeyutl", "-verify", "-pubin", "-inkey", str(public), "-rawin", "-in",
                         str(Path(directory) / "signed"), "-sigfile", str(Path(directory) / "signature"))
    if result.returncode == 0:
        return "ok"
    output = (result.stdout + result.stderr).decode(errors="replace")
    return "fail" if "Verif" in output and "Failure" in output else "unavailable"


def identity_files(text):
    """A workload's identity read (rotation.sh's exec): cert.pem then
    ca.pem as PEM, then `token JWT` and `api-token JWT` lines."""
    tokens = {}
    for line in text.splitlines():
        kind, _, value = line.strip().partition(" ")
        if kind in ("token", "api-token") and value.count(".") == 2:
            tokens[kind] = value.strip()
    return certificates(text), tokens


def identity_lines(node, app, text, jwks, at):
    """WORKLOADCERT and TOKEN lines for one workload's identity read."""
    found, tokens = identity_files(text)
    lines = []
    if found:
        with tempfile.TemporaryDirectory() as directory:
            serial, notbefore, leaf = describe_leaf(directory, found[0])
            bundle = found[1:]
            issuer = next((fingerprint(der) for der in bundle if signed_by(directory, leaf, der)), "none")
        lines.append(f"WORKLOADCERT at={at} node={node} app={app} serial={serial} notbefore={notbefore} "
                     f"issuer={issuer} bundle={','.join(fingerprint(der) for der in bundle) or '-'}")
    for kind in ("token", "api-token"):
        if kind not in tokens:
            continue
        try:
            header, claims, _, _ = token_parts(tokens[kind])
        except (ValueError, json.JSONDecodeError):
            header, claims = {}, {}
        lines.append(f"TOKEN at={at} node={node} app={app} kind={kind} kid={header.get('kid', '-')} "
                     f"iat={claims.get('iat', '-')} exp={claims.get('exp', '-')} "
                     f"verify={verify_jwt(tokens[kind], jwks)}")
    return lines


def jwks_kids(jwks):
    return [key.get("kid", "-") for key in jwks.get("keys", [])]


def load_json(path):
    try:
        return json.loads(Path(path).read_text())
    except (OSError, json.JSONDecodeError):
        return {}


def audit_lines(records, at):
    counts = {}
    for record in records.get("records", []) if isinstance(records, dict) else []:
        action = record.get("action")
        if action:
            counts[action] = counts.get(action, 0) + 1
    return [f"AUDIT at={at} action={action} count={count}" for action, count in sorted(counts.items())]


REFUSED_UNTIL = re.compile(r"valid until (\d+) \(unix seconds\)")
PRINTED_BACKUP = re.compile(r"^\s*root CA: only in (.+), which (.+) opens;", re.M)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("fingerprint", help="each certificate's sha256: fingerprint in a PEM file")
    command.add_argument("file")
    command = commands.add_parser("served", help="a NODECERT line for an s_client -showcerts transcript")
    command.add_argument("node")
    command.add_argument("file")
    command.add_argument("root")
    command.add_argument("at", type=int)
    command = commands.add_parser("identity", help="WORKLOADCERT and TOKEN lines for an identity read")
    command.add_argument("node")
    command.add_argument("app")
    command.add_argument("file")
    command.add_argument("jwks")
    command.add_argument("at", type=int)
    command = commands.add_parser("jwks", help="a JWKS line")
    command.add_argument("node")
    command.add_argument("file")
    command.add_argument("at", type=int)
    command = commands.add_parser("kids", help="the kids a JWKS serves, comma-separated")
    command.add_argument("file")
    command = commands.add_parser("old-token", help="keep an identity read's api-token as a header file; print "
                                                    "its exp")
    command.add_argument("file")
    command.add_argument("header")
    command = commands.add_parser("jwt-rotated", help="key=, retiring= and retire_after= from rotate-signing-key "
                                                      "-o json")
    command.add_argument("text")
    command = commands.add_parser("audit", help="AUDIT lines for `relish audit -o json`")
    command.add_argument("file")
    command.add_argument("at", type=int)
    command = commands.add_parser("until", help="when a refused finalise says the old CA's leaves run out")
    command.add_argument("text")
    command = commands.add_parser("printed-backup", help="the root CA backup and identity the installer printed")
    command.add_argument("file")
    arguments = parser.parse_args(argv)

    if arguments.command == "fingerprint":
        found = certificates(Path(arguments.file).read_text())
        for der in found:
            print(fingerprint(der))
        return 0 if found else 1
    if arguments.command == "served":
        print(served_line(arguments.node, Path(arguments.file).read_text(errors="replace"), arguments.root,
                          arguments.at))
        return 0
    if arguments.command == "identity":
        lines = identity_lines(arguments.node, arguments.app, Path(arguments.file).read_text(errors="replace"),
                               load_json(arguments.jwks), arguments.at)
        print("\n".join(lines))
        return 0 if lines else 1
    if arguments.command == "jwks":
        kids = jwks_kids(load_json(arguments.file))
        print(f"JWKS at={arguments.at} node={arguments.node} kids={','.join(kids) or '-'}")
        return 0 if kids else 1
    if arguments.command == "kids":
        print(",".join(jwks_kids(load_json(arguments.file))))
        return 0
    if arguments.command == "old-token":
        _, tokens = identity_files(Path(arguments.file).read_text(errors="replace"))
        if "api-token" not in tokens:
            return 1
        header = Path(arguments.header)
        header.touch(mode=0o600)
        header.write_text(f"Authorization: Bearer {tokens['api-token']}\n")
        try:
            print(int(json.loads(b64url(tokens["api-token"].split(".")[1])).get("exp", 0)))
        except (ValueError, TypeError, AttributeError, json.JSONDecodeError):
            print(0)
        return 0
    if arguments.command == "jwt-rotated":
        try:
            answer = json.loads(arguments.text)
            print(f"key={answer['key_id']} retiring={answer['retiring_key_id']} "
                  f"retire_after={int(answer['retire_after'])}")
        except (json.JSONDecodeError, KeyError, TypeError, ValueError):
            return 1
        return 0
    if arguments.command == "audit":
        print("\n".join(audit_lines(load_json(arguments.file), arguments.at)))
        return 0
    if arguments.command == "until":
        match = REFUSED_UNTIL.search(arguments.text)
        if not match:
            return 1
        print(match[1])
        return 0
    if arguments.command == "printed-backup":
        match = None
        for match in PRINTED_BACKUP.finditer(Path(arguments.file).read_text(errors="replace")):
            pass
        if match is None:
            return 1
        print(match[1].strip())
        print(match[2].strip())
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
