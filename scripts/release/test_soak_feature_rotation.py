"""The soak's rotation feature (the soak coverage plan's chunk G, #2646): the
Node CA, the Workload CA and the workload JWT signing key rotated once a
tier, and the staged install's root CA backup check.

The checker's side (soak_features/rotation.py) is judged on observation
lines and mTLS snapshots built here. Its helper runs against a throwaway
PKI and an Ed25519 key made with openssl. The shell hooks
(sustained/features/rotation.sh, staged/10-ca-backup.sh) run with stand-ins
for the harness's relish, API and event helpers."""
import base64
import contextlib
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import sustained_check as checker
from test_soak_feature_layer import bash, define, shell_functions

RELEASE = Path(__file__).resolve().parent
FEATURE_SH = RELEASE / "sustained" / "features" / "rotation.sh"
STAGED_STEP = RELEASE / "staged" / "10-ca-backup.sh"
HELPER = RELEASE / "soak_features" / "rotation.py"
NOW = 1_790_000_000
NODES = ["node-1", "node-2", "node-3"]
OLD_NODE_CA, NEW_NODE_CA = "sha256:" + "a" * 64, "sha256:" + "b" * 64
OLD_WORKLOAD_CA, NEW_WORKLOAD_CA = "sha256:" + "c" * 64, "sha256:" + "d" * 64
ROOT = "sha256:" + "e" * 64


def load_module():
    spec = importlib.util.spec_from_file_location("rotation_feature", HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


rotation = load_module()


def mtls_line(name, run, seq, ts, ok="ok"):
    return (f"SOAKMTLS {name} {run} {seq} {ts} ok={ok} anon=tls-tlsv13_alert_certificate_required "
            f"wrong=forbidden cserial=AA sserial=BB")


class Soak:
    """An evidence directory: the observation log the hooks append to, the
    harness's state.json and numbered snapshots with the mTLS pair's lines."""

    def __init__(self, directory):
        self.evidence = Path(directory)
        (self.evidence / "snapshots").mkdir()
        (self.evidence / "rotation").mkdir()
        self.state = {}
        self.count = 0
        self.closed_at = None

    def note(self, *lines):
        with (self.evidence / rotation.OBSERVATIONS).open("a") as log:
            for line in lines:
                log.write(line + "\n")

    def check(self, now, mtls=(), window=False):
        self.count += 1
        snapshot = self.evidence / "snapshots" / f"s{self.count}"
        snapshot.mkdir()
        if mtls:
            (snapshot / "network-soak-mtls-a.log").write_text("".join(line + "\n" for line in mtls))
        harness = {} if self.closed_at is None else {"window_closed_at": self.closed_at}
        (self.evidence / "state.json").write_text(json.dumps(harness))
        return rotation.findings(self.state, snapshot, now, window)

    def gates(self, elapsed=0, metadata=None):
        return {row["check"]: row for row in rotation.gates(self.state, metadata or {}, elapsed)}


@contextlib.contextmanager
def soak():
    with tempfile.TemporaryDirectory() as directory:
        yield Soak(directory)


def verdicts(rows):
    return {check[:40]: row["verdict"] for check, row in rows.items()}


def mtls_lines(start, end, run="r1", ok="ok", step=5):
    return [mtls_line("soak-mtls-a", run, (ts - start) // step + 1, ts, ok) for ts in range(start, end, step)]


def healthy_run(s, final=True):
    """A whole tier's rotations, everything as it should be. Returns the
    time of the last check."""
    t = NOW
    s.check(t)
    # The JWT signing key, at the end of cycle 0.
    jwt_at = t + 600
    retire = jwt_at + 4500
    s.note(f"JWTROTATE at={jwt_at} result=ok before=k-old key=k-new retiring=k-old retire_after={retire}")
    for index, node in enumerate(NODES):
        s.note(f"JWKS at={jwt_at + 60} node={node} kids=k-new,k-old",
               f"OLDTOKEN at={jwt_at + 60} node={node} exp={jwt_at + 1800} status=200",
               f"TOKEN at={jwt_at + 60} node={node} app=soak-mtls-a kind=token kid=k-old iat={jwt_at - 600} "
               f"exp={jwt_at + 3000} verify=ok")
    s.check(jwt_at + 90)
    # The Node CA, finalised four minutes later.
    node_at = t + 1200
    s.note(f"ROTATE at={node_at} role=node result=begun old={OLD_NODE_CA} detail=ok",
           f"FINALISE at={node_at + 120} role=node result=refused detail=cannot finalise: node-3 waits",
           f"FINALISE at={node_at + 240} role=node result=ok detail=finalised")
    for node in NODES:
        s.note(f"NODECERT at={node_at + 400} node={node} serial=0{node[-1]} notbefore={node_at - 200} "
               f"ca={NEW_NODE_CA} chain=ok")
    s.check(node_at + 420, mtls=mtls_lines(node_at, node_at + 420))
    # The Workload CA, finalised once its hour was up.
    workload_at = t + 1800
    s.note(f"ROTATE at={workload_at} role=workload result=begun old={OLD_WORKLOAD_CA} detail=ok")
    for node in NODES:
        s.note(f"WORKLOADCERT at={workload_at + 300} node={node} app=soak-mtls-a serial=1{node[-1]} "
               f"notbefore={workload_at - 1000} issuer={OLD_WORKLOAD_CA} "
               f"bundle={OLD_WORKLOAD_CA},{NEW_WORKLOAD_CA},{ROOT}",
               f"WORKLOADCERT at={workload_at + 2000} node={node} app=soak-mtls-a serial=2{node[-1]} "
               f"notbefore={workload_at + 1500} issuer={NEW_WORKLOAD_CA} "
               f"bundle={OLD_WORKLOAD_CA},{NEW_WORKLOAD_CA},{ROOT}",
               f"TOKEN at={workload_at + 2000} node={node} app=soak-mtls-a kind=token kid=k-new "
               f"iat={workload_at + 1700} exp={workload_at + 5300} verify=ok")
    s.check(workload_at + 2000, mtls=mtls_lines(node_at + 420, workload_at + 2000, run="r2"))
    if not final:
        s.note(f"AUDIT at={workload_at + 2010} action=ca.rotation_prepared count=2",
               f"AUDIT at={workload_at + 2010} action=ca.rotation_begun count=2",
               f"AUDIT at={workload_at + 2010} action=ca.rotation_finalised count=1",
               f"AUDIT at={workload_at + 2010} action=identity.signing_key_rotated count=1")
        s.check(workload_at + 2100)
        return workload_at + 2100
    s.note(f"FINALISE at={workload_at + 3500} role=workload result=refused detail=cannot finalise the workload "
           f"CA rotation yet: leaves from the retiring CA may be valid until {workload_at + 3600} (unix seconds)",
           f"FINALISE at={workload_at + 3700} role=workload result=ok detail=finalised")
    for node in NODES:
        s.note(f"WORKLOADCERT at={workload_at + 4000} node={node} app=soak-mtls-a serial=3{node[-1]} "
               f"notbefore={workload_at + 3400} issuer={NEW_WORKLOAD_CA} bundle={NEW_WORKLOAD_CA},{ROOT}",
               f"JWKS at={retire + 300} node={node} kids=k-new",
               f"OLDTOKEN at={retire + 300} node={node} exp={jwt_at + 1800} status=401")
    s.note(f"AUDIT at={retire + 400} action=ca.rotation_prepared count=2",
           f"AUDIT at={retire + 400} action=ca.rotation_begun count=2",
           f"AUDIT at={retire + 400} action=ca.rotation_finalised count=2",
           f"AUDIT at={retire + 400} action=identity.signing_key_rotated count=1",
           f"AUDIT at={retire + 400} action=identity.signing_key_retired count=1")
    s.check(retire + 900, mtls=mtls_lines(workload_at + 2000, workload_at + 4400, run="r3"))
    return retire + 900


class Healthy(unittest.TestCase):
    def test_a_final_with_every_rotation_passes_every_row(self):
        with soak() as s:
            healthy_run(s)
            self.assertEqual([], [f for f in s.check(s.state["last_check"] + 60) if f["severity"] == "fail"])
            rows = s.gates()
            self.assertEqual(len(rows), 8, list(rows))
            for check, row in rows.items():
                self.assertEqual(row["verdict"], "PASS", (check, row["observed"]))
            node = next(row for check, row in rows.items() if check.startswith("Node CA"))
            self.assertIn("finalised 240 s after the rotation (1 refusals)", node["observed"])
            self.assertIn("3 of 3 nodes", node["observed"])

    def test_a_fast_tier_owes_neither_the_workload_finalise_nor_the_retirement(self):
        with soak() as s:
            healthy_run(s, final=False)
            rows = s.gates()
            self.assertEqual(len(rows), 6, list(rows))
            self.assertTrue(all(row["verdict"] == "PASS" for row in rows.values()),
                            {check: row["observed"] for check, row in rows.items() if row["verdict"] != "PASS"})
            self.assertFalse(any("finalised once" in check or "overlap ends" in check for check in rows))

    def test_nothing_rotated_fails_the_rows_instead_of_passing_them_empty(self):
        with soak() as s:
            s.check(NOW)
            rows = s.gates()
            self.assertTrue(all(row["verdict"] == "FAIL" for row in rows.values()), verdicts(rows))
            self.assertIn("not rotated", next(iter(rows.values()))["observed"])

    def test_the_feature_is_on_probation(self):
        self.assertIs(rotation.PROBATION, True)

    def test_a_final_owes_every_rotation_and_a_fast_tier_the_ones_it_can_finish(self):
        final = rotation.required({"tier": "final"})
        self.assertEqual(set(final), {f"feature:rotation:{name}" for name in (
            "rotate-jwt", "rotate-node", "finalise-node", "rotate-workload", "finalise-workload", "retire-jwt")})
        self.assertEqual(set(rotation.required({"tier": "fast"})), {f"feature:rotation:{name}" for name in (
            "rotate-jwt", "rotate-node", "finalise-node", "rotate-workload")})


class Observations(unittest.TestCase):
    def test_a_line_keeps_its_fields_and_detail_takes_the_rest(self):
        kind, fields = rotation.parse_line("FINALISE at=12 role=node result=refused detail=nodes a=b still waiting")
        self.assertEqual((kind, fields["at"], fields["role"], fields["detail"]),
                         ("FINALISE", 12, "node", "nodes a=b still waiting"))
        self.assertIsNone(rotation.parse_line(""))
        self.assertIsNone(rotation.parse_line("ROTATE role=node"))

    def test_each_line_is_read_once_and_a_half_written_one_waits(self):
        with soak() as s:
            s.note(f"ROTATE at={NOW} role=node result=begun old={OLD_NODE_CA}")
            with (s.evidence / rotation.OBSERVATIONS).open("a") as log:
                log.write(f"FINALISE at={NOW + 60} role=node result=ok")
            s.check(NOW + 10)
            self.assertNotIn("finalised", s.state["ca"]["node"])
            with (s.evidence / rotation.OBSERVATIONS).open("a") as log:
                log.write("\n")
            s.check(NOW + 70)
            self.assertEqual(s.state["ca"]["node"]["finalised"], NOW + 60)
            s.check(NOW + 80)
            self.assertEqual(s.state["ca"]["node"]["rotated"], NOW)


class NodeCa(unittest.TestCase):
    def rotated(self, s, finalised_after=240):
        s.check(NOW)
        s.note(f"ROTATE at={NOW} role=node result=begun old={OLD_NODE_CA}")
        if finalised_after is not None:
            s.note(f"FINALISE at={NOW + finalised_after} role=node result=ok")

    def row(self, s):
        return next(row for check, row in s.gates().items() if check.startswith("Node CA"))

    def test_a_finalise_after_twenty_minutes_fails(self):
        with soak() as s:
            self.rotated(s, finalised_after=1300)
            for node in NODES:
                s.note(f"NODECERT at={NOW + 1400} node={node} serial=1 notbefore={NOW} ca={NEW_NODE_CA} chain=ok")
            s.check(NOW + 1500)
            self.assertEqual(self.row(s)["verdict"], "FAIL")

    def test_a_node_still_on_the_retiring_ca_after_the_finalise_fails(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"NODECERT at={NOW + 400} node=node-1 serial=1 notbefore={NOW - 4000} ca={OLD_NODE_CA} chain=ok")
            found = s.check(NOW + 500)
            self.assertIn("still serves a certificate from the retiring Node CA", found[0]["detail"])
            self.assertEqual(self.row(s)["verdict"], "FAIL")

    def test_a_certificate_issued_after_the_rotation_from_the_retiring_ca_fails(self):
        with soak() as s:
            self.rotated(s, finalised_after=None)
            s.note(f"NODECERT at={NOW + 100} node=node-2 serial=7 notbefore={NOW - 200} ca={OLD_NODE_CA} chain=ok")
            found = s.check(NOW + 120)
            self.assertIn("issued after the Node CA rotation, comes from the retiring CA", found[0]["detail"])

    def test_a_certificate_from_before_the_rotation_may_still_be_on_the_old_ca_until_the_finalise(self):
        with soak() as s:
            self.rotated(s, finalised_after=None)
            # Backdated five minutes and issued a minute before the rotation.
            s.note(f"NODECERT at={NOW + 100} node=node-2 serial=7 notbefore={NOW - 360} ca={OLD_NODE_CA} chain=ok")
            self.assertEqual(s.check(NOW + 120), [])

    def test_a_chain_that_doesnt_reach_the_root_fails_at_any_time(self):
        with soak() as s:
            s.note(f"NODECERT at={NOW} node=node-3 serial=7 notbefore={NOW - 360} ca={OLD_NODE_CA} chain=fail")
            found = s.check(NOW + 10)
            self.assertIn("doesn't chain to the root", found[0]["detail"])

    def test_nodes_on_different_new_cas_fail(self):
        with soak() as s:
            self.rotated(s)
            for index, node in enumerate(NODES):
                ca = NEW_NODE_CA if index else "sha256:" + "f" * 64
                s.note(f"NODECERT at={NOW + 400} node={node} serial=1 notbefore={NOW} ca={ca} chain=ok")
            s.check(NOW + 500)
            self.assertEqual(self.row(s)["verdict"], "FAIL")

    def test_a_failed_rotation_is_a_finding(self):
        with soak() as s:
            s.note(f"ROTATE at={NOW} role=node result=failed old={OLD_NODE_CA} detail=no leader")
            found = s.check(NOW + 10)
            self.assertIn("`relish ca rotate --role node` failed: no leader", found[0]["detail"])
            self.assertIn("1 failed attempts", self.row(s)["observed"])


class WorkloadCa(unittest.TestCase):
    def rotated(self, s):
        s.check(NOW)
        s.note(f"ROTATE at={NOW} role=workload result=begun old={OLD_WORKLOAD_CA}")

    def cert(self, at, notbefore, issuer, bundle=(OLD_WORKLOAD_CA, NEW_WORKLOAD_CA, ROOT), node="node-1"):
        return (f"WORKLOADCERT at={at} node={node} app=soak-mtls-a serial=1 notbefore={notbefore} issuer={issuer} "
                f"bundle={','.join(bundle)}")

    def rows(self, s):
        return {check: row for check, row in s.gates().items() if check.startswith("Workload CA")}

    def test_a_certificate_issued_after_the_rotation_from_the_retiring_ca_fails(self):
        with soak() as s:
            self.rotated(s)
            s.note(self.cert(NOW + 1000, NOW + 600, OLD_WORKLOAD_CA))
            found = s.check(NOW + 1100)
            self.assertIn("comes from the retiring CA", found[0]["detail"])
            self.assertEqual(next(iter(self.rows(s).values()))["verdict"], "FAIL")

    def test_a_certificate_that_chains_to_nothing_in_its_bundle_fails(self):
        with soak() as s:
            s.note(self.cert(NOW, NOW - 600, "none"))
            found = s.check(NOW + 10)
            self.assertIn("doesn't chain to any CA in its own ca.pem", found[0]["detail"])

    def test_a_bundle_that_still_names_the_retiring_ca_after_the_finalise_fails(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"FINALISE at={NOW + 3650} role=workload result=ok",
                   self.cert(NOW + 3800, NOW + 3000, NEW_WORKLOAD_CA))
            found = s.check(NOW + 3900)
            self.assertIn("its ca.pem still names the retiring Workload CA", found[0]["detail"])

    def test_a_finalise_before_the_old_leaves_could_expire_is_a_finding(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"FINALISE at={NOW + 600} role=workload result=ok")
            found = s.check(NOW + 700)
            self.assertIn("before the old CA's leaves could have expired", found[0]["detail"])

    def test_the_finalise_row_appears_once_it_is_owed_and_fails_when_it_never_came(self):
        with soak() as s:
            self.rotated(s)
            s.note(self.cert(NOW + 2000, NOW + 1500, NEW_WORKLOAD_CA))
            s.check(NOW + 2000)
            self.assertEqual(len(self.rows(s)), 1)
            s.check(NOW + 5400)
            rows = self.rows(s)
            self.assertEqual(len(rows), 2)
            finalise = [row for check, row in rows.items() if "finalised once" in check][0]
            self.assertEqual(finalise["verdict"], "FAIL")
            self.assertIn("not finalised", finalise["observed"])


class Mtls(unittest.TestCase):
    """The mTLS pair, judged only while a CA rotation is under way."""

    def rotated(self, s):
        s.check(NOW - 100)
        s.note(f"ROTATE at={NOW} role=workload result=begun old={OLD_WORKLOAD_CA}")

    def row(self, s):
        return next(row for check, row in s.gates().items() if check.startswith("workload-to-workload"))

    def test_a_tls_failure_during_a_rotation_fails(self):
        with soak() as s:
            self.rotated(s)
            lines = mtls_lines(NOW, NOW + 100)
            lines.append(mtls_line("soak-mtls-a", "r1", 21, NOW + 100, ok="tls-certificate_verify_failed"))
            found = s.check(NOW + 120, mtls=lines)
            self.assertIn("failed the TLS handshake with its peer during the workload CA rotation", found[0]["detail"])
            self.assertEqual(self.row(s)["verdict"], "FAIL")

    def test_an_outage_over_a_minute_outside_windows_fails_and_inside_one_is_excused(self):
        with soak() as s:
            self.rotated(s)
            lines = [mtls_line("soak-mtls-a", "r1", seq, NOW + 5 * seq, "ok" if seq < 10 or seq > 30 else "timeout")
                     for seq in range(1, 40)]
            found = s.check(NOW + 300, mtls=lines)
            self.assertTrue(any("failed for" in f["detail"] for f in found), found)
        with soak() as s:
            self.rotated(s)
            s.check(NOW + 40, window=True)
            s.closed_at = NOW + 200
            lines = [mtls_line("soak-mtls-a", "r1", seq, NOW + 5 * seq, "ok" if seq < 10 or seq > 30 else "timeout")
                     for seq in range(1, 40)]
            self.assertEqual(s.check(NOW + 300, mtls=lines), [])
            self.assertEqual(self.row(s)["verdict"], "PASS")

    def test_lines_outside_every_rotation_are_not_judged(self):
        with soak() as s:
            s.check(NOW)
            lines = [mtls_line("soak-mtls-a", "r1", seq, NOW + 5 * seq, "tls-certificate_verify_failed")
                     for seq in range(1, 5)]
            self.assertEqual(s.check(NOW + 30, mtls=lines), [])
            self.assertNotIn("exchanges", s.state.get("mtls", {}))

    def test_overlapping_reads_count_each_line_once(self):
        with soak() as s:
            self.rotated(s)
            lines = mtls_lines(NOW, NOW + 100)
            s.check(NOW + 110, mtls=lines)
            s.check(NOW + 120, mtls=lines)
            self.assertEqual(s.state["mtls"]["exchanges"], 20)


class Jwt(unittest.TestCase):
    def rotated(self, s, retire=NOW + 4500):
        s.check(NOW - 100)
        s.note(f"JWTROTATE at={NOW} result=ok before=k-old key=k-new retiring=k-old retire_after={retire}")

    def rows(self, s):
        return {check: row for check, row in s.gates().items() if check.startswith("JWT")}

    def test_the_jwks_without_both_keys_during_the_overlap_fails(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"JWKS at={NOW + 300} node=node-2 kids=k-new")
            found = s.check(NOW + 310)
            self.assertIn("not both k-new and k-old", found[0]["detail"])

    def test_a_new_token_with_the_old_key_fails(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"TOKEN at={NOW + 2000} node=node-1 app=soak-mtls-a kind=api-token kid=k-old iat={NOW + 1800} "
                   f"exp={NOW + 5400} verify=ok")
            found = s.check(NOW + 2010)
            self.assertIn("is signed with k-old, not k-new", found[0]["detail"])

    def test_a_token_that_doesnt_verify_against_the_jwks_fails(self):
        with soak() as s:
            s.note(f"TOKEN at={NOW} node=node-1 app=soak-mtls-a kind=token kid=k-old iat={NOW - 60} "
                   f"exp={NOW + 3500} verify=fail")
            found = s.check(NOW + 10)
            self.assertIn("didn't verify against the JWKS: fail", found[0]["detail"])

    def test_the_old_token_refused_while_still_valid_fails(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"OLDTOKEN at={NOW + 60} node=node-1 exp={NOW + 1800} status=401")
            found = s.check(NOW + 70)
            self.assertIn("while it was still valid", found[0]["detail"])

    def test_the_old_token_refused_once_expired_but_before_the_retirement_is_not_judged(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"OLDTOKEN at={NOW + 2000} node=node-1 exp={NOW + 1800} status=401")
            self.assertEqual(s.check(NOW + 2010), [])

    def test_after_the_retirement_the_old_key_must_be_gone_and_its_token_refused(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"JWKS at={NOW + 4600} node=node-1 kids=k-new,k-old",
                   f"OLDTOKEN at={NOW + 4600} node=node-1 exp={NOW + 1800} status=200")
            found = s.check(NOW + 4610)
            self.assertEqual(len(found), 2, found)
            self.assertIn("after the old key's window ended", found[0]["detail"])
            self.assertIn("still accepted a token signed with the retired key", found[1]["detail"])
            s.check(NOW + 5200)
            retired = [row for check, row in self.rows(s).items() if "overlap ends" in check][0]
            self.assertEqual(retired["verdict"], "FAIL")

    def test_a_rotation_that_retired_a_key_the_jwks_did_not_serve_fails(self):
        with soak() as s:
            s.note(f"JWTROTATE at={NOW} result=ok before=k-other key=k-new retiring=k-old retire_after={NOW + 4500}")
            found = s.check(NOW + 10)
            self.assertIn("but the JWKS served k-other before it", found[0]["detail"])

    def test_tokens_checked_without_openssl_dont_count_as_verified(self):
        with soak() as s:
            self.rotated(s)
            s.note(f"TOKEN at={NOW + 2000} node=node-1 app=soak-mtls-a kind=token kid=k-new iat={NOW + 1800} "
                   f"exp={NOW + 5400} verify=unavailable")
            s.check(NOW + 2010)
            row = [row for check, row in self.rows(s).items() if check.startswith("JWT verification")][0]
            self.assertEqual(row["verdict"], "FAIL")
            self.assertIn("1 not checked", row["observed"])


class Audit(unittest.TestCase):
    def test_a_rotation_missing_from_the_audit_log_fails(self):
        with soak() as s:
            s.check(NOW)
            s.note(f"ROTATE at={NOW} role=node result=begun old={OLD_NODE_CA}",
                   f"FINALISE at={NOW + 100} role=node result=ok",
                   f"AUDIT at={NOW + 200} action=ca.rotation_prepared count=1",
                   f"AUDIT at={NOW + 200} action=ca.rotation_begun count=1")
            s.check(NOW + 300)
            row = s.gates()["every rotation step is in the audit log"]
            self.assertEqual(row["verdict"], "FAIL")
            self.assertEqual(row["required"], "≥ 1, 1, 1, 0")
            s.note(f"AUDIT at={NOW + 400} action=ca.rotation_finalised count=1")
            s.check(NOW + 500)
            self.assertEqual(s.gates()["every rotation step is in the audit log"]["verdict"], "PASS")


class ThroughTheChecker(unittest.TestCase):
    def test_a_failure_on_probation_is_a_warning(self):
        with soak() as s:
            s.note(f"NODECERT at={NOW} node=node-3 serial=7 notbefore={NOW} ca={OLD_NODE_CA} chain=fail")
            snapshot = s.evidence / "snapshots" / "s1"
            snapshot.mkdir()
            (s.evidence / "state.json").write_text("{}")
            state = {}
            found = checker.feature_findings(state, {"features": ["rotation"]}, snapshot, NOW + 10, False)
            self.assertEqual([f["severity"] for f in found], ["warn"])
            self.assertTrue(found[0]["detail"].startswith("probation: "))


# --- the helper, against real certificates and keys ------------------------------------

def openssl(directory, *arguments):
    return subprocess.run(["openssl", *arguments], check=True, capture_output=True, cwd=directory)


class Pki:
    """A root, two intermediates and leaves, shaped like the cluster's."""

    def __init__(self, directory):
        self.directory = Path(directory)

    def ca(self, name, parent=None):
        openssl(self.directory, "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", f"{name}.key")
        if parent is None:
            openssl(self.directory, "req", "-x509", "-new", "-key", f"{name}.key", "-out", f"{name}.pem", "-subj",
                    f"/CN={name}", "-days", "2", "-addext", "basicConstraints=critical,CA:true")
        else:
            (self.directory / "ca.ext").write_text("basicConstraints=critical,CA:true,pathlen:0\n"
                                                   "keyUsage=critical,keyCertSign,cRLSign\n")
            openssl(self.directory, "req", "-new", "-key", f"{name}.key", "-out", f"{name}.csr", "-subj",
                    f"/CN={name}")
            openssl(self.directory, "x509", "-req", "-in", f"{name}.csr", "-CA", f"{parent}.pem", "-CAkey",
                    f"{parent}.key", "-CAcreateserial", "-out", f"{name}.pem", "-days", "2", "-extfile", "ca.ext")
        return self.read(f"{name}.pem")

    def leaf(self, name, issuer):
        openssl(self.directory, "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", f"{name}.key")
        (self.directory / "leaf.ext").write_text("extendedKeyUsage=serverAuth,clientAuth\n")
        openssl(self.directory, "req", "-new", "-key", f"{name}.key", "-out", f"{name}.csr", "-subj", f"/CN={name}")
        openssl(self.directory, "x509", "-req", "-in", f"{name}.csr", "-CA", f"{issuer}.pem", "-CAkey",
                f"{issuer}.key", "-CAcreateserial", "-out", f"{name}.pem", "-days", "1", "-extfile", "leaf.ext")
        return self.read(f"{name}.pem")

    def read(self, name):
        return (self.directory / name).read_text()

    def fingerprint(self, name):
        der = subprocess.run(["openssl", "x509", "-in", name, "-outform", "DER"], check=True, capture_output=True,
                             cwd=self.directory).stdout
        return "sha256:" + hashlib.sha256(der).hexdigest()


@unittest.skipIf(shutil.which("openssl") is None, "openssl isn't installed")
class Certificates(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.directory)
        self.pki = Pki(self.directory)
        self.pki.ca("root")
        self.pki.ca("old", "root")
        self.pki.ca("new", "root")

    def test_a_fingerprint_is_the_sha256_of_the_certificates_der(self):
        found = rotation.certificates(self.pki.read("old.pem") + self.pki.read("root.pem"))
        self.assertEqual([rotation.fingerprint(der) for der in found],
                         [self.pki.fingerprint("old.pem"), self.pki.fingerprint("root.pem")])

    def test_a_workload_read_names_the_ca_in_its_bundle_that_signed_it(self):
        bundle = self.pki.read("old.pem") + self.pki.read("new.pem") + self.pki.read("root.pem")
        text = self.pki.leaf("leaf", "new") + bundle + "token a.b.c\n"
        lines = rotation.identity_lines("node-1", "soak-mtls-a", text, {}, NOW)
        kind, fields = rotation.parse_line(lines[0])
        self.assertEqual(kind, "WORKLOADCERT")
        self.assertEqual(fields["issuer"], self.pki.fingerprint("new.pem"))
        self.assertEqual(fields["bundle"].split(","), [self.pki.fingerprint(name)
                                                       for name in ("old.pem", "new.pem", "root.pem")])
        self.assertGreater(int(fields["notbefore"]), NOW - 10 * 365 * 86400)
        self.pki.ca("stranger", None)
        text = self.pki.leaf("lost", "stranger") + bundle
        _, fields = rotation.parse_line(rotation.identity_lines("node-1", "soak-mtls-a", text, {}, NOW)[0])
        self.assertEqual(fields["issuer"], "none")

    def test_a_served_chain_reaches_the_root_through_the_ca_beside_the_leaf(self):
        transcript = "CONNECTED\n" + self.pki.leaf("api", "new") + "noise\n" + self.pki.read("new.pem")
        _, fields = rotation.parse_line(rotation.served_line("node-2", transcript, self.directory / "root.pem", NOW))
        self.assertEqual((fields["ca"], fields["chain"]), (self.pki.fingerprint("new.pem"), "ok"))
        self.pki.ca("other")
        _, fields = rotation.parse_line(rotation.served_line("node-2", transcript, self.directory / "other.pem", NOW))
        self.assertEqual(fields["chain"], "fail")
        _, fields = rotation.parse_line(rotation.served_line("node-2", "nothing", self.directory / "root.pem", NOW))
        self.assertEqual((fields["serial"], fields["chain"]), ("-", "fail"))


def ed25519_available():
    if shutil.which("openssl") is None:
        return False
    with tempfile.TemporaryDirectory() as directory:
        try:
            openssl(directory, "genpkey", "-algorithm", "ed25519", "-out", "k.pem")
            Path(directory, "m").write_bytes(b"m")
            openssl(directory, "pkeyutl", "-sign", "-inkey", "k.pem", "-rawin", "-in", "m", "-out", "s")
        except subprocess.CalledProcessError:
            return False
    return True


@unittest.skipUnless(ed25519_available(), "no OpenSSL here signs with Ed25519")
class Tokens(unittest.TestCase):
    """verify_jwt checks a workload JWT against a JWKS the way an outside
    verifier would: the key named by the token's kid, Ed25519."""

    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.directory)
        openssl(self.directory, "genpkey", "-algorithm", "ed25519", "-out", "key.pem")
        der = openssl(self.directory, "pkey", "-in", "key.pem", "-pubout", "-outform", "DER").stdout
        self.jwks = {"keys": [{"kty": "OKP", "crv": "Ed25519", "kid": "k1", "alg": "EdDSA", "use": "sig",
                               "x": base64.urlsafe_b64encode(der[-32:]).decode().rstrip("=")}]}

    def token(self, kid="k1", claims=None):
        def encode(value):
            return base64.urlsafe_b64encode(json.dumps(value).encode()).decode().rstrip("=")
        signed = f"{encode({'alg': 'EdDSA', 'kid': kid, 'typ': 'JWT'})}." \
                 f"{encode(claims or {'iat': NOW, 'exp': NOW + 3600})}"
        (self.directory / "signed").write_text(signed)
        openssl(self.directory, "pkeyutl", "-sign", "-inkey", "key.pem", "-rawin", "-in", "signed", "-out", "sig")
        signature = base64.urlsafe_b64encode((self.directory / "sig").read_bytes()).decode().rstrip("=")
        return f"{signed}.{signature}"

    def test_a_token_signed_with_a_served_key_verifies(self):
        self.assertEqual(rotation.verify_jwt(self.token(), self.jwks), "ok")

    def test_a_tampered_token_fails_and_an_unserved_kid_has_no_key(self):
        header, payload, signature = self.token().split(".")
        forged = base64.urlsafe_b64encode(json.dumps({"iat": NOW, "exp": NOW + 9999}).encode()).decode().rstrip("=")
        self.assertEqual(rotation.verify_jwt(f"{header}.{forged}.{signature}", self.jwks), "fail")
        self.assertEqual(rotation.verify_jwt(self.token(kid="k2"), self.jwks), "nokey")

    def test_an_identity_read_gives_a_token_line_for_each_token(self):
        text = f"token {self.token()}\napi-token {self.token(kid='k2')}\n"
        lines = [rotation.parse_line(line) for line in rotation.identity_lines("node-1", "a", text, self.jwks, NOW)]
        self.assertEqual([(kind, fields["kind"], fields["kid"], fields["iat"], fields["verify"])
                          for kind, fields in lines],
                         [("TOKEN", "token", "k1", str(NOW), "ok"), ("TOKEN", "api-token", "k2", str(NOW), "nokey")])


class Helper(unittest.TestCase):
    """The small parsers rotation.sh and the staged step call."""

    def run_helper(self, *arguments):
        return subprocess.run(["python3", str(HELPER), *arguments], capture_output=True, text=True)

    def test_a_refused_workload_finalise_says_when_to_try_again(self):
        result = self.run_helper("until", "error: cannot finalise the workload CA rotation yet: leaves from the "
                                          "retiring CA may be valid until 1790003600 (unix seconds)")
        self.assertEqual((result.returncode, result.stdout), (0, "1790003600\n"))
        self.assertEqual(self.run_helper("until", "cannot finalise: node-3 still holds a leaf").returncode, 1)

    def test_the_signing_key_rotation_answer(self):
        answer = json.dumps({"key_id": "new1", "retiring_key_id": "old1", "retire_after": 1790004500})
        result = self.run_helper("jwt-rotated", answer)
        self.assertEqual(result.stdout, "key=new1 retiring=old1 retire_after=1790004500\n")
        self.assertEqual(self.run_helper("jwt-rotated", "error: 421").returncode, 1)

    def test_the_printed_backup_and_identity(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "install.log"
            log.write_text("ready\n  root CA: only in /tmp/rbq.x/clusters/laptop/security/root-ca-backup.age, which "
                           "/tmp/rbq.x/root-backup-keys/root-0123.age-identity opens; move both offline, apart\n")
            result = self.run_helper("printed-backup", str(log))
            self.assertEqual(result.stdout.splitlines(), ["/tmp/rbq.x/clusters/laptop/security/root-ca-backup.age",
                                                          "/tmp/rbq.x/root-backup-keys/root-0123.age-identity"])
            log.write_text("no such line\n")
            self.assertEqual(self.run_helper("printed-backup", str(log)).returncode, 1)

    def test_audit_records_are_counted_by_action(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "audit.json"
            path.write_text(json.dumps({"records": [{"action": "ca.rotation_begun"}, {"action": "ca.rotation_begun"},
                                                    {"action": "ca.rotation_prepared"}], "unreachable": []}))
            result = self.run_helper("audit", str(path), str(NOW))
            self.assertEqual(result.stdout.splitlines(), [f"AUDIT at={NOW} action=ca.rotation_begun count=2",
                                                          f"AUDIT at={NOW} action=ca.rotation_prepared count=1"])

    def test_the_old_api_token_goes_to_a_header_file_and_its_expiry_is_printed(self):
        with tempfile.TemporaryDirectory() as directory:
            payload = base64.urlsafe_b64encode(json.dumps({"exp": NOW}).encode()).decode().rstrip("=")
            read = Path(directory) / "read.txt"
            read.write_text(f"token x.{payload}.s\napi-token h.{payload}.s\n")
            header = Path(directory) / "header"
            result = self.run_helper("old-token", str(read), str(header))
            self.assertEqual(result.stdout, f"{NOW}\n")
            self.assertEqual(header.read_text(), f"Authorization: Bearer h.{payload}.s\n")


# --- the shell hooks -------------------------------------------------------------------

class Plan(unittest.TestCase):
    bodies = shell_functions("sustained/features/rotation.sh")

    def plan(self, schedule, cycles):
        script = f"schedule={schedule}\n{define(self.bodies, 'rotation_due', 'feature_rotation_plan')}"
        script += "".join(f'echo "{index}: $(feature_rotation_plan {index})"\n' for index in range(cycles))
        result = bash(script)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()

    def test_a_final_rotates_in_hours_one_to_three_and_finishes_in_three_and_four(self):
        self.assertEqual(self.plan("full", 5), [
            "0: feature:rotation:rotate-jwt",
            "1: feature:rotation:rotate-node feature:rotation:finalise-node",
            "2: feature:rotation:rotate-workload feature:rotation:retire-jwt",
            "3: feature:rotation:finalise-workload",
            "4: "])

    def test_a_fast_tier_rotates_in_its_first_three_cycles(self):
        self.assertEqual(self.plan("compressed", 4), [
            "0: feature:rotation:rotate-jwt",
            "1: feature:rotation:rotate-workload",
            "2: feature:rotation:rotate-node feature:rotation:finalise-node",
            "3: "])

    def test_the_final_plan_owes_what_the_checker_requires(self):
        planned = " ".join(self.plan("full", 8)).split()
        for name in rotation.required({"tier": "final"}):
            self.assertIn(name, planned)

    def test_the_shell_hooks_pass_shellcheck(self):
        if shutil.which("shellcheck") is None:
            self.skipTest("shellcheck isn't installed")
        for path in (FEATURE_SH, STAGED_STEP):
            result = subprocess.run(["shellcheck", "-x", str(path)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout)


class Hooks(unittest.TestCase):
    """The cycle slot and the heavy check with the harness's helpers stood in
    for: every relish call is logged, and the stand-in answers as told."""

    def run_hooks(self, body, schedule="compressed", answers="", window="", setup=""):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            evidence, home = root / "evidence", root / "home"
            evidence.mkdir()
            (home / "clusters" / "laptop" / "security").mkdir(parents=True)
            (home / "root-backup-keys").mkdir()
            (evidence / "bootstrap.log").write_text(
                f"  root CA: only in {home}/clusters/laptop/security/root-ca-backup.age, which "
                f"{home}/root-backup-keys/root-0123.age-identity opens; move both offline\n")
            calls = root / "calls"
            script = f"""set -euo pipefail
evidence={evidence}; home={home}; repository={RELEASE.parent.parent}; schedule={schedule}
vm=(none node-1 node-2 node-3); down=(0 0 0 0); api_port=29117; ca={root}/root.pem; window_label={window}
CALLS={calls}
. "{RELEASE / "sustained" / "feature-layer.sh"}"
. "{FEATURE_SH}"
date() {{ echo $(( {NOW} + ${{CLOCK:-0}} )); }}
sleep() {{ CLOCK=$(( ${{CLOCK:-0}} + $1 )); }}
current_leader() {{ echo 2; }}
api_node() {{ echo 1; }}
event() {{ echo "event $*" >> "$CALLS"; }}
feature_done() {{ echo "done $*" >> "$CALLS"; }}
with_timeout() {{ shift; "$@"; }}
openssl() {{ echo "openssl $*" >> "$CALLS"; }}
curl() {{ echo "curl $*" >> "$CALLS"; printf 200; }}
api_get() {{ echo "api_get $*" >> "$CALLS"; echo '{{"keys": [{{"kid": "k-old"}}]}}'; }}
rel() {{ rel_on 1 "$@"; }}
rel_on() {{
    echo "rel_on $1 ${{*:2}}" >> "$CALLS"
    {answers}
    return 0
}}
node_exec() {{
    echo "node_exec $1 $2 $3" >> "$CALLS"
    set -- exec "$@"
    {answers}
    return 0
}}
rotation_checker() {{
    case $1 in
        fingerprint) printf 'sha256:leaf\\nsha256:ca\\n' ;;
        served|identity|jwks|audit) echo "NOTE $1" ;;
        *) python3 "$repository/scripts/release/soak_features/rotation.py" "$@" ;;
    esac
}}
{setup}
status=0
{body} || status=$?
echo "status $status"
"""
            result = bash(script)
            self.assertEqual(result.returncode, 0, result.stderr)
            log = calls.read_text().splitlines() if calls.exists() else []
            observations = evidence / "rotation" / "observations.log"
            notes = observations.read_text().splitlines() if observations.exists() else []
            return result.stdout.split()[-1], log, notes, {
                path.name: path.read_text().strip() for path in (evidence / "rotation").glob("*.*")}

    def test_cycle_zero_rotates_the_jwt_key_on_the_leader_and_keeps_the_old_token_out_of_the_evidence(self):
        answers = """case "$*" in
        *rotate-signing-key*) echo '{"key_id": "k-new", "retiring_key_id": "k-old", "retire_after": 1790004500}' ;;
        *exec*) printf 'token a.eyJleHAiOjF9.c\\napi-token a.eyJleHAiOjE3OTAwMDE4MDB9.c\\n' ;;
        *audit*) echo '{"records": []}' ;;
    esac"""
        status, log, notes, files = self.run_hooks(
            "feature_rotation_applied && feature_rotation_cycle 0", answers=answers)
        self.assertEqual(status, "0")
        self.assertIn("rel_on 2 --output json identity rotate-signing-key", log)
        self.assertIn("done rotation rotate-jwt cycle 0", log)
        self.assertIn(f"JWTROTATE at={NOW} result=ok before=k-old key=k-new retiring=k-old "
                      f"retire_after=1790004500", notes)
        self.assertEqual([note.split()[0] for note in notes].count("OLDTOKEN"), 3)
        self.assertTrue(all(" status=200" in note and "exp=1790001800" in note
                            for note in notes if note.startswith("OLDTOKEN")))
        self.assertFalse(any("ca rotate" in call for call in log))
        self.assertNotIn("api-token", "".join(files.values()) + "".join(notes))

    def test_the_node_ca_rotates_with_the_printed_backup_and_its_finalise_is_polled(self):
        answers = """case "$*" in
        *"--finalize"*) if [ "${CLOCK:-0}" -lt 20 ]; then echo 'cannot finalise: node-3 waits'; return 1; fi
                        echo 'finalised' ;;
        *"ca rotate"*) echo 'begun' ;;
        *audit*) echo '{"records": []}' ;;
    esac"""
        # The JWT and workload rotations are done; cycle 2 rotates the Node CA.
        setup = """feature_rotation_applied
echo 1 > "$evidence/rotation/jwt.rotated"; echo 1 > "$evidence/rotation/workload.rotated"
echo 1 > "$evidence/rotation/workload.finalised"
echo 'key=k-new retiring=k-old retire_after=99999999999' > "$evidence/rotation/jwt.fields" """
        status, log, notes, files = self.run_hooks("feature_rotation_cycle 2", answers=answers, setup=setup)
        self.assertEqual(status, "0")
        home = [call for call in log if "ca rotate --role node --root-backup" in call][0]
        self.assertTrue(home.startswith("rel_on 2 ca rotate --role node --root-backup "), home)
        self.assertIn("/clusters/laptop/security/root-ca-backup.age --identity ", home)
        self.assertTrue(home.endswith("/root-backup-keys/root-0123.age-identity"), home)
        self.assertEqual([note.split()[0] + " " + note.split()[3] for note in notes if note.startswith(("ROTATE",
                                                                                                         "FINALISE"))],
                         ["ROTATE result=begun", "FINALISE result=refused", "FINALISE result=refused",
                          "FINALISE result=ok"])
        self.assertIn(f"ROTATE at={NOW} role=node result=begun old=sha256:ca detail=begun", notes)
        self.assertIn("done rotation rotate-node cycle 2", log)
        self.assertIn("done rotation finalise-node 20 s after the rotation", log)
        self.assertEqual(files["node.finalised"], str(NOW + 20))

    def test_a_rotation_waits_while_a_node_is_down(self):
        status, log, notes, _ = self.run_hooks("down[3]=1; feature_rotation_applied && rotation_ca node 2")
        self.assertEqual(status, "0")
        self.assertFalse(any("ca rotate" in call for call in log))
        self.assertIn("result=skipped", notes[0])

    def test_a_failed_rotation_is_an_event_and_is_tried_again_next_cycle(self):
        answers = """case "$*" in *"ca rotate"*) echo 'not the leader'; return 1 ;; esac"""
        status, log, notes, files = self.run_hooks("feature_rotation_applied && rotation_ca workload 1",
                                                   answers=answers)
        self.assertEqual(status, "1")
        self.assertTrue(any(call.startswith("event --phase feature:rotation:rotate-workload --verdict fail")
                            for call in log), log)
        self.assertIn("result=failed", notes[-1])
        self.assertNotIn("workload.rotated", files)

    def test_a_refused_workload_finalise_is_not_tried_again_before_its_hour_is_up(self):
        answers = """case "$*" in
        *"--finalize"*) echo "cannot finalise the workload CA rotation yet: leaves from the retiring CA may be valid until $(( 1790000000 + 3000 )) (unix seconds)"; return 1 ;;
    esac"""
        setup = """feature_rotation_applied; echo 1 > "$evidence/rotation/workload.rotated" """
        status, log, notes, files = self.run_hooks(
            "rotation_finalise workload 0 && rotation_finalise workload 0 && rotation_finalise workload 600",
            answers=answers, setup=setup)
        self.assertEqual(status, "0")
        self.assertEqual(len([call for call in log if "--finalize" in call]), 1, log)
        self.assertEqual(files["workload.until"], str(NOW + 3005))

    FINALISE_NOW = """case "$*" in *"--finalize"*) echo 'finalised' ;; esac"""

    def test_a_finalise_too_close_to_the_end_for_a_read_after_it_is_left_undone(self):
        # The 0.4.1 jobs fast tier finalised the Workload CA a minute before
        # it ended, so no read came after the finalise and the row failed
        # (#3228). The last heavy check runs once the soak time is up, so a
        # finalise is only tried while that check would still follow it.
        setup = f"""feature_rotation_applied; echo 1 > "$evidence/rotation/workload.rotated"
end=$(( {NOW} + ROTATION_READ_AFTER - 1 )); quiet_tail=0"""
        status, log, notes, files = self.run_hooks(
            "feature_rotation_collect snap heavy && rotation_finalise workload 600", answers=self.FINALISE_NOW,
            setup=setup)
        self.assertEqual(status, "0")
        self.assertFalse(any("--finalize" in call for call in log), log)
        self.assertNotIn("workload.finalised", files)

    def test_a_finalise_with_time_for_a_read_after_it_goes_ahead(self):
        setup = f"""feature_rotation_applied; echo 1 > "$evidence/rotation/workload.rotated"
end=$(( {NOW} + ROTATION_READ_AFTER )); quiet_tail=0"""
        status, log, notes, files = self.run_hooks("feature_rotation_collect snap heavy",
                                                   answers=self.FINALISE_NOW, setup=setup)
        self.assertEqual(status, "0")
        self.assertEqual(files["workload.finalised"], str(NOW))

    def test_a_finals_quiet_tail_counts_as_time_left_for_the_read(self):
        setup = f"""feature_rotation_applied; echo 1 > "$evidence/rotation/workload.rotated"
end=$(( {NOW} - 600 )); quiet_tail=8100"""
        status, _, _, files = self.run_hooks("feature_rotation_collect snap heavy", answers=self.FINALISE_NOW,
                                             setup=setup, schedule="full")
        self.assertEqual(status, "0")
        self.assertEqual(files["workload.finalised"], str(NOW))

    def test_the_latest_finalise_allowed_is_followed_by_a_read_that_counts(self):
        # The checker counts a read only once the workloads have had time to
        # pick the finalised bundle up; the read that follows the latest
        # finalise the harness allows, at the soak's end, must be later.
        result = bash(f'. "{FEATURE_SH}"; echo "$ROTATION_READ_AFTER"')
        self.assertEqual(result.returncode, 0, result.stderr)
        read_after = int(result.stdout)
        self.assertGreater(read_after, rotation.SETTLE_AFTER_FINALISE)
        with soak() as s:
            s.check(NOW)
            s.note(f"ROTATE at={NOW} role=workload result=begun old={OLD_WORKLOAD_CA}")
            # The fast tier's last heavy check, at its end, is the read.
            end = NOW + 3700
            finalised = end - read_after
            s.note(f"FINALISE at={finalised} role=workload result=ok")
            s.check(finalised)
            s.note(f"WORKLOADCERT at={end} node=node-1 app=soak-mtls-a serial=9 notbefore={end - 400} "
                   f"issuer={NEW_WORKLOAD_CA} bundle={NEW_WORKLOAD_CA},{ROOT}")
            s.check(end)
            finalise = [row for check, row in s.gates(metadata={"tier": "fast"}).items() if "finalised once" in check]
            self.assertEqual([row["verdict"] for row in finalise], ["PASS"], finalise)

    def test_a_heavy_check_inside_a_fault_window_reads_but_never_finalises(self):
        setup = """feature_rotation_applied; echo 1 > "$evidence/rotation/node.rotated" """
        status, log, notes, _ = self.run_hooks("feature_rotation_collect snap heavy", window="power-off",
                                               setup=setup)
        self.assertEqual(status, "0")
        self.assertFalse(any("--finalize" in call for call in log))
        self.assertEqual(notes.count("NOTE served"), 3)
        self.assertEqual(notes.count("NOTE identity"), 4)

    def test_each_node_reads_its_own_soak_mtls_a_instance(self):
        # soak-mtls-a runs on every node, and each identity note names the
        # node it was read on. `relish exec` falls back to another node's
        # instance when the node has none running (#2682).
        status, log, notes, _ = self.run_hooks("feature_rotation_applied && rotation_identities")
        self.assertEqual(status, "0")
        self.assertEqual([call for call in log if call.startswith("node_exec")],
                         [f"node_exec {node} soak-mtls-a soak-mtls" for node in (1, 2, 3)])
        self.assertFalse(any(call.startswith("rel_on") and "soak-mtls-a" in call for call in log), log)
        # soak-mtls-b runs on one node, so relish finds it wherever it is.
        self.assertTrue(any(call.startswith("rel_on") and "soak-mtls-b" in call for call in log), log)
        self.assertEqual(notes.count("NOTE identity"), 4)

    def test_a_settle_check_does_nothing(self):
        status, log, notes, _ = self.run_hooks("feature_rotation_applied && feature_rotation_collect snap settle")
        self.assertEqual((status, log, notes), ("0", [], []))

    def test_the_retirement_is_done_once_every_node_dropped_the_old_key_and_refused_its_token(self):
        answers = ""
        setup = """feature_rotation_applied; echo 1 > "$evidence/rotation/jwt.rotated"
echo 'key=k-new retiring=k-gone retire_after=1789990000' > "$evidence/rotation/jwt.fields"
echo 'Authorization: Bearer x' > "$home/soak-rotation/old-token.header"
curl() { echo "curl $*" >> "$CALLS"; printf 401; }"""
        status, log, _, files = self.run_hooks("rotation_jwt_observe", answers=answers, setup=setup)
        self.assertEqual(status, "0")
        self.assertTrue(any(call.startswith("done rotation retire-jwt") for call in log), log)
        self.assertIn("jwt.retired", files)


class StagedStep(unittest.TestCase):
    """staged/10-ca-backup.sh: `relish ca verify` on the backup the installer
    printed, with the identity it printed and the cluster's root fingerprint."""

    bodies = shell_functions("qualify-staged-install.sh")

    def run_step(self, printed=True, verify_ok=True):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            home = root / "home"
            identity_dir = home / "clusters" / "laptop" / "security" / "identity"
            identity_dir.mkdir(parents=True)
            der = b"a root certificate"
            body = base64.b64encode(der).decode()
            (identity_dir / "root-ca.crt").write_text(f"-----BEGIN CERTIFICATE-----\n{body}\n"
                                                      "-----END CERTIFICATE-----\n")
            fingerprint = "sha256:" + hashlib.sha256(der).hexdigest()
            backup = home / "clusters" / "laptop" / "security" / "root-ca-backup.age"
            backup.write_text("sealed")
            (home / "keys").mkdir()
            identity = home / "keys" / "root-0123.age-identity"
            identity.write_text("AGE-SECRET-KEY-1")
            (root / "install.log").write_text(
                f"  root CA: only in {backup}, which {identity} opens; move both offline\n" if printed else "ok\n")
            relish = root / "relish"
            relish.write_text(f"""#!/bin/sh
echo "$*" >> {root}/calls
case "$*" in
    *"--fingerprint {fingerprint} --identity {identity}") {'exit 0' if verify_ok else 'exit 1'} ;;
esac
exit 1
""")
            relish.chmod(0o755)
            steps = root / "staged"
            steps.mkdir()
            shutil.copy(STAGED_STEP, steps)
            script = f"""set -euo pipefail
evidence={root}; home={home}; relish={relish}; staged_steps_dir={steps}; repository={RELEASE.parent.parent}
tour_rows=; feature_rows=; stage=; agent=false; result=PASS; record={root}/record.md
base_url=https://example.invalid; bootstrap=install.sh; install_seconds=1; teardown=kept; setup_args=()
fail() {{ printf 'qualify: %s\\n' "$*" >&2; exit 1; }}
{define(self.bodies, "step", "feature_check", "staged_step_files", "run_staged_steps", "host_details",
        "write_record")}
run_staged_steps
write_record
"""
            result = bash(script)
            self.assertEqual(result.returncode, 0, result.stderr)
            calls = (root / "calls").read_text().splitlines() if (root / "calls").exists() else []
            return (root / "record.md").read_text(), calls, fingerprint

    def test_the_printed_backup_verifies_and_another_fingerprint_is_refused(self):
        record, calls, fingerprint = self.run_step()
        self.assertEqual(len(calls), 2, calls)
        self.assertTrue(calls[0].startswith("ca verify ") and f"--fingerprint {fingerprint} --identity" in calls[0])
        self.assertIn("--fingerprint sha256:" + "0" * 64, calls[1])
        row = "| Root CA backup and intermediate rotation |"
        self.assertIn(f"{row} the installer prints where the backup and its identity are | PASS |", record)
        self.assertIn(f"{row} `relish ca verify` opens it and matches the cluster's root | PASS |", record)
        self.assertIn(f"{row} `relish ca verify` refuses another cluster's fingerprint | PASS |", record)
        self.assertIn("| `relish ca verify ", record)

    def test_a_backup_that_doesnt_verify_is_recorded_on_probation(self):
        record, _, _ = self.run_step(verify_ok=False)
        self.assertIn("`relish ca verify` opens it and matches the cluster's root | FAIL (probation) |", record)

    def test_no_printed_backup_is_recorded_on_probation_and_nothing_runs(self):
        record, calls, _ = self.run_step(printed=False)
        self.assertEqual(calls, [])
        self.assertIn("the installer prints where the backup and its identity are | FAIL (probation) |", record)


class Teardown(unittest.TestCase):
    """Rotation applies no app or job, so it has nothing to tear down when
    it's dropped at setup."""

    def test_rotation_applies_nothing_and_has_no_teardown(self):
        self.assertFalse((RELEASE / "sustained" / "features" / "rotation.toml").exists())
        source = FEATURE_SH.read_text()
        self.assertNotRegex(source, r"\brel(_on [^ ]+)? apply\b")
        self.assertNotIn("feature_rotation_teardown", source)


if __name__ == "__main__":
    unittest.main()
