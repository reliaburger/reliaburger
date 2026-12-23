"""The operations lane (qualify-operations.sh) and its helper operations.py:
reading `relish council status`, `relish nodes` and `decommission-node`
answers, and the mTLS probe that shows the CRL fence."""
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import unittest

import operations

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "qualify-operations.sh"


def council(voters=("node-01", "node-02", "node-03"), answering=None, leaders=("node-01",),
            fenced=(), epoch=None, retired=0):
    return json.dumps({
        "summary": {
            "epoch": epoch,
            "epochs": {},
            "leaders": list(leaders),
            "fenced": [{"node_id": node, "epoch": 0, "fenced_by": 1, "split_with": None} for node in fenced],
            "voters": list(voters),
            "voters_answering": list(voters if answering is None else answering),
            "lagging": [],
            "unanswered": [],
            "fence_unpersisted": [],
            "retired_identities": {"count": retired, "limit": 65536},
        },
        "nodes": [],
    })


class CouncilTests(unittest.TestCase):
    def test_a_whole_council_has_no_problems(self):
        facts = operations.council_facts(council())
        self.assertEqual(operations.council_problems(facts, voters=3), [])
        self.assertEqual(facts["leader"], "node-01")

    def test_a_missing_voter_is_named(self):
        facts = operations.council_facts(council(answering=("node-01", "node-02")))
        self.assertEqual(operations.council_problems(facts, voters=3), ["voters not answering: node-03"])

    def test_too_few_voters_two_leaders_and_a_fence_are_problems(self):
        facts = operations.council_facts(council(voters=("node-01",), leaders=("node-01", "node-02"),
                                                 fenced=("node-03",)))
        problems = operations.council_problems(facts, voters=3)
        self.assertIn("1 voters, not 3", problems)
        self.assertIn("leaders: node-01, node-02", problems)
        self.assertIn("fenced: node-03", problems)

    def test_an_epoch_below_the_floor_is_a_problem(self):
        facts = operations.council_facts(council(epoch=1))
        self.assertEqual(operations.council_problems(facts, voters=3, epoch_at_least=2),
                         ["recovery epoch 1, not at least 2"])
        self.assertEqual(operations.council_problems(facts, voters=3, epoch_at_least=1), [])

    def test_the_retired_count_comes_from_the_summary(self):
        self.assertEqual(operations.council_facts(council(retired=1))["retired"], 1)
        quiet = json.loads(council())
        quiet["summary"]["retired_identities"] = None
        self.assertEqual(operations.council_facts(json.dumps(quiet))["retired"], 0)

    def test_fenced_lists_the_fenced_nodes(self):
        self.assertEqual(operations.council_facts(council(fenced=("node-02",)))["fenced"], ["node-02"])


class OldLeaderTests(unittest.TestCase):
    def test_the_old_leader_is_chosen_when_it_isnt_node_1(self):
        self.assertEqual(operations.old_leader("node-03"), "node-03")
        self.assertEqual(operations.old_leader("node-02"), "node-02")

    def test_node_2_stands_in_when_node_1_led(self):
        # Node 1 is the one recovered, so another old voter plays the old leader.
        self.assertEqual(operations.old_leader("node-01"), "node-02")
        self.assertEqual(operations.old_leader(None), "node-02")


class RetirementTests(unittest.TestCase):
    def test_a_retirement_that_released_the_catalogue_passes(self):
        record = {"node_id": "node-03", "retired_by": "admin", "reason": "x", "retired_at_unix_ms": 1,
                  "released_placements": {}, "released_endpoint_consumer": True}
        self.assertEqual(operations.retirement_problems(json.dumps(record), "node-03"), [])

    def test_a_retirement_that_still_holds_the_catalogue_fails(self):
        record = {"node_id": "node-03", "released_endpoint_consumer": False}
        self.assertEqual(operations.retirement_problems(json.dumps(record), "node-03"),
                         ["released_endpoint_consumer is false: the catalogue still waits for node-03"])

    def test_the_wrong_node_fails(self):
        record = {"node_id": "node-02", "released_endpoint_consumer": True}
        self.assertEqual(operations.retirement_problems(json.dumps(record), "node-03"),
                         ["the retirement names node-02, not node-03"])


class NodesTests(unittest.TestCase):
    def test_alive_nodes_by_name(self):
        answer = json.dumps([{"name": "node-01", "state": "alive"}, {"name": "node-04", "state": "Alive"},
                             {"name": "node-03", "state": "dead"}])
        self.assertEqual(operations.alive_nodes(answer), ["node-01", "node-04"])

    def test_other_key_names_are_read_too(self):
        answer = json.dumps({"nodes": [{"node_id": "node-01", "gossip_state": "alive"}]})
        self.assertEqual(operations.alive_nodes(answer), ["node-01"])


class ProbeTests(unittest.TestCase):
    def test_a_quiet_open_connection_is_admitted(self):
        self.assertEqual(operations.classify(socket.timeout("timed out")), "admitted")

    def test_an_alert_or_a_close_is_refused(self):
        alert = ssl.SSLError(1, "[SSL: TLSV13_ALERT_CERTIFICATE_REQUIRED] alert")
        self.assertTrue(operations.classify(alert).startswith("refused"))
        self.assertTrue(operations.classify(b"").startswith("refused"))
        self.assertTrue(operations.classify(ConnectionResetError(54, "reset")).startswith("refused"))

    def test_no_connection_at_all_is_unreachable(self):
        self.assertTrue(operations.classify(ConnectionRefusedError(61, "refused")).startswith("unreachable"))
        self.assertTrue(operations.classify(OSError(65, "no route")).startswith("unreachable"))

    def test_the_probe_reports_unreachable_for_a_closed_port(self):
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        with tempfile.TemporaryDirectory() as directory:
            # The files are read only once the TCP connection is up.
            outcome = operations.probe("127.0.0.1", port, f"{directory}/c", f"{directory}/k",
                                       f"{directory}/ca", wait=1)
        self.assertTrue(outcome.startswith("unreachable"), outcome)


class ScriptTests(unittest.TestCase):
    def run_script(self, *arguments):
        environment = dict(os.environ, PATH="/usr/bin:/bin")
        return subprocess.run(["bash", str(SCRIPT), *arguments], capture_output=True, text=True,
                              env=environment, timeout=30)

    def test_it_needs_a_base_url_and_a_record(self):
        result = self.run_script("--record", "/tmp/rb-ops-not-there.md")
        self.assertEqual(result.returncode, 2)
        self.assertIn("usage", result.stderr)

    def test_it_never_overwrites_a_record(self):
        with tempfile.NamedTemporaryFile(suffix=".md") as existing:
            result = self.run_script("--base-url", "https://x.test/d", "--record", existing.name)
        self.assertEqual(result.returncode, 2)
        self.assertIn("never overwritten", result.stderr)

    def test_it_covers_the_three_rows(self):
        script = SCRIPT.read_text()
        for command in ("council recover --data-dir", "--from file://", "council re-enrol",
                        "decommission-node node-03 --workloads-stopped", "operations.py probe",
                        "--node-id node-04"):
            self.assertIn(command, script)

    def test_shellcheck_is_clean(self):
        shellcheck = subprocess.run(["sh", "-c", "command -v shellcheck"], capture_output=True, text=True)
        if shellcheck.returncode != 0:
            self.skipTest("shellcheck isn't installed")
        result = subprocess.run(["shellcheck", "-x", str(SCRIPT)], capture_output=True, text=True, cwd=HERE)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
