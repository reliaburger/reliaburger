"""The process-runtime lane (#2646): qualify-process-runtime.sh, its helper
process_runtime.py and the workflow that runs it on GitHub-hosted Linux."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
import unittest

import process_runtime

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "qualify-process-runtime.sh"
WORKFLOW = HERE.parent.parent / ".github" / "workflows" / "process-runtime.yml"

# The lane runs /usr/bin/python3, which is 3.9 on macOS and too old for it.
LANE_PYTHON_WORKS = subprocess.run(
    ["/usr/bin/python3", str(HERE / "require_python.py")], capture_output=True,
).returncode == 0 if Path("/usr/bin/python3").exists() else False

# The parts of `relish init`'s node config the lane rewrites, as init writes them.
INIT_CONFIG = """\
[node]
name = "gate-1"

[node.labels]

[cluster]
name = "default"
join = []
gossip_port = 9443

[storage]
data = "/var/lib/reliaburger/data"
images = "/var/lib/reliaburger/images"
logs = "/var/lib/reliaburger/logs"
metrics = "/var/lib/reliaburger/metrics"
volumes = "/var/lib/reliaburger/volumes"
audit_max_bytes = 67108864

[storage.snapshots]
interval_secs = 0

[images]
max_storage = "0"
redundancy = 2
registry_port = 5050

[process_workloads]
allowed_binaries = []

[network.port_range]
start = 10000
end = 32767

[security]
master_key_path = "init/default-master.key"
bootstrap_path = "init/default-security-bootstrap.json"
identity_dir = "init/identity"
require_mtls = true

[testing]
safety_class = "unknown"
allowed_operations = []
max_lease_seconds = 3600
"""


class NodeConfigTests(unittest.TestCase):
    def rewritten(self):
        text = process_runtime.node_config(INIT_CONFIG, Path("/tmp/lane"), ["/usr/bin/python3"])
        return text, tomllib.loads(text)

    def test_storage_moves_under_the_lane_root(self):
        _, config = self.rewritten()
        self.assertEqual(config["storage"]["data"], "/tmp/lane/state/data")
        self.assertEqual(config["storage"]["volumes"], "/tmp/lane/state/volumes")
        self.assertEqual(config["storage"]["snapshots"], {"interval_secs": 0})

    def test_the_allowlist_holds_the_app_bun_and_the_shell(self):
        # `relish test`'s workload cases run `/usr/local/bin/bun testapp`, and
        # its job cases run `/bin/sh`.
        _, config = self.rewritten()
        workloads = config["process_workloads"]
        self.assertEqual(workloads["allowed_binaries"],
                         ["/usr/bin/python3", "/usr/local/bin/bun", "/bin/sh"])
        self.assertFalse(workloads["mount_isolation"])

    def test_one_node_keeps_one_copy_of_each_image(self):
        _, config = self.rewritten()
        self.assertEqual(config["images"]["redundancy"], 1)
        self.assertEqual(config["images"]["registry_port"], 5050)

    def test_the_test_policy_grants_isolated_workloads_only(self):
        _, config = self.rewritten()
        self.assertEqual(config["testing"], {
            "safety_class": "development",
            "allowed_operations": ["read_diagnostics", "provision_isolated_workloads"],
        })

    def test_mtls_and_the_rest_are_left_alone(self):
        _, config = self.rewritten()
        self.assertTrue(config["security"]["require_mtls"])
        self.assertEqual(config["node"]["name"], "gate-1")

    def test_a_config_without_a_section_it_rewrites_is_refused(self):
        with self.assertRaises(ValueError):
            process_runtime.node_config("[node]\nname = \"x\"\n", Path("/tmp/lane"), [])


class ClusterConfigTests(unittest.TestCase):
    """Three nodes, one per network namespace: node 1 from `relish init`,
    nodes 2 and 3 from node 1's config with their own name, address, state
    and identity, seeded from node 1's gossip address."""

    def lane(self):
        return process_runtime.node_config(INIT_CONFIG, Path("/tmp/lane/n1"), ["/usr/bin/python3"])

    def test_the_first_node_advertises_its_address_and_carries_the_label(self):
        config = tomllib.loads(process_runtime.cluster_config(
            self.lane(), name="gate-1", address="10.88.0.1", root=Path("/tmp/lane/n1"), label=True))
        self.assertEqual(config["network"]["advertise_address"], "10.88.0.1")
        self.assertEqual(config["network"]["port_range"], {"start": 10000, "end": 32767})
        # schedule_respects_required_placement_label is unknown without one.
        self.assertEqual(config["node"]["labels"], {"lane": "labelled"})
        self.assertEqual(config["cluster"]["join"], [])
        self.assertEqual(config["security"]["bootstrap_path"], "init/default-security-bootstrap.json")

    def test_a_joining_node_gets_its_own_name_address_state_and_identity(self):
        config = tomllib.loads(process_runtime.cluster_config(
            self.lane(), name="gate-2", address="10.88.0.2", root=Path("/tmp/lane/n2"),
            seed="10.88.0.1:9443"))
        self.assertEqual(config["node"]["name"], "gate-2")
        self.assertEqual(config["node"]["labels"], {})
        self.assertEqual(config["network"]["advertise_address"], "10.88.0.2")
        self.assertEqual(config["cluster"]["join"], ["10.88.0.1:9443"])
        self.assertEqual(config["storage"]["data"], "/tmp/lane/n2/state/data")
        self.assertEqual(config["security"]["identity_dir"], "/tmp/lane/n2/identity")
        # A joiner enrols with a join token; the bootstrap state is node 1's.
        self.assertNotIn("bootstrap_path", config["security"])
        self.assertEqual(config["security"]["master_key_path"], "init/default-master.key")
        self.assertEqual(config["process_workloads"]["mount_isolation"], False)

    def test_one_copy_of_each_image_is_still_enough_with_three(self):
        # Three nodes could hold two copies, but nothing in process-grill
        # needs them, and a push shouldn't wait on a second node.
        config = tomllib.loads(process_runtime.cluster_config(
            self.lane(), name="gate-3", address="10.88.0.3", root=Path("/tmp/lane/n3"),
            seed="10.88.0.1:9443"))
        self.assertEqual(config["images"]["redundancy"], 1)


class CandidateTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.root = Path(self.directory.name)
        self.binary = self.root / "bun-linux-x86_64"
        self.binary.write_bytes(b"bun")
        self.record = self.root / "candidate.json"
        self.record.write_text(json.dumps({
            "version": "0.4.0", "commit": "0123456789abcdef",
            "assets": {"bun-linux-x86_64": {
                "sha256": hashlib.sha256(b"bun").hexdigest(), "size": 3}},
        }))

    def tearDown(self):
        self.directory.cleanup()

    def test_a_matching_asset_passes(self):
        process_runtime.verify_asset(self.record, "bun-linux-x86_64", self.binary)

    def test_a_changed_asset_is_refused(self):
        self.binary.write_bytes(b"not bun")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            process_runtime.verify_asset(self.record, "bun-linux-x86_64", self.binary)

    def test_an_asset_the_record_does_not_name_is_refused(self):
        with self.assertRaisesRegex(ValueError, "names no relish-linux-x86_64"):
            process_runtime.verify_asset(self.record, "relish-linux-x86_64", self.binary)

    def test_the_identity_is_the_version_and_the_commit(self):
        self.assertEqual(process_runtime.identity(self.record), ("0.4.0", "0123456789abcdef"))


def case(name, status="pass", required=True, capability=None, cleanup="confirmed"):
    outcome = {"status": status}
    if status == "skipped":
        outcome |= {"capability": capability, "reason": f"requires {capability}"}
    elif status != "pass":
        outcome |= {"reason": "it broke"}
    return {"name": name, "required": required, "outcome": outcome,
            "cleanup": {"status": cleanup}}


class VerdictTests(unittest.TestCase):
    def verdict(self, *cases):
        return process_runtime.verdict({"profile": "process-grill", "results": list(cases)})

    def test_passes_and_excluded_skips_pass(self):
        ok, lines = self.verdict(
            case("process_workload_reports_running"),
            case("volume_is_isolated_per_app", "skipped", required=False,
                 capability="container_runtime"))
        self.assertTrue(ok, lines)

    def test_a_required_multi_node_skip_is_named_but_allowed(self):
        # One host can't hold the cluster those cases need; the record says
        # which ones didn't run rather than counting them as passed.
        ok, lines = self.verdict(
            case("process_workload_reports_running"),
            case("all_nodes_report_alive", "skipped", capability="multi_node"))
        self.assertTrue(ok, lines)
        self.assertIn("not run on one host: all_nodes_report_alive", lines)

    def test_three_nodes_allow_no_required_skip(self):
        ok, lines = process_runtime.verdict(
            {"profile": "process-grill",
             "results": [case("process_workload_reports_running"),
                         case("all_nodes_report_alive", "skipped", capability="multi_node")]},
            one_host=False)
        self.assertFalse(ok)
        self.assertIn("required but skipped: all_nodes_report_alive (multi_node)", lines)

    def test_three_nodes_that_ran_everything_pass(self):
        ok, lines = process_runtime.verdict(
            {"profile": "process-grill",
             "results": [case("process_workload_reports_running"), case("all_nodes_report_alive")]},
            one_host=False)
        self.assertTrue(ok, lines)
        self.assertEqual(lines, [])

    def test_any_other_required_skip_fails(self):
        ok, lines = self.verdict(
            case("process_workload_reports_running"),
            case("jwks_endpoint_serves_signing_keys", "skipped", capability="council"))
        self.assertFalse(ok)
        self.assertIn("required but skipped: jwks_endpoint_serves_signing_keys (council)", lines)

    def test_a_failure_or_an_unknown_fails(self):
        for status in ("fail", "unknown"):
            ok, lines = self.verdict(case("unhealthy_app_is_restarted", status))
            self.assertFalse(ok, status)
            self.assertIn(f"{status}: unhealthy_app_is_restarted: it broke", lines)

    def test_unconfirmed_cleanup_fails(self):
        ok, lines = self.verdict(case("process_workload_reports_running", cleanup="unknown"))
        self.assertFalse(ok)
        self.assertIn("cleanup unknown: process_workload_reports_running", lines)

    def test_a_report_with_nothing_passed_fails(self):
        ok, _ = self.verdict(case("all_nodes_report_alive", "skipped", capability="multi_node"))
        self.assertFalse(ok)

    def test_the_summary_counts_like_relish_test(self):
        report = {"total": 41, "passed": 17, "failed": 0, "skipped": 24, "unknown": 0}
        self.assertEqual(process_runtime.summary(report),
                         "41 cases: 17 passed, 0 failed, 24 skipped, 0 unknown")

    def test_another_profile_is_refused(self):
        ok, lines = process_runtime.verdict({"profile": "development", "results": [case("x")]})
        self.assertFalse(ok)
        self.assertIn("profile development, not process-grill", lines)


class ScriptTests(unittest.TestCase):
    def setUp(self):
        self.script = SCRIPT.read_text()

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck is not installed")
    def test_shellcheck_is_clean(self):
        result = subprocess.run(["shellcheck", "-x", str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_it_runs_the_process_grill_profile_with_room_for_the_startup_grace(self):
        # A hanging probe takes its timeout plus the interval, so the startup
        # grace (60 failed probes) outlasts `relish test`'s default 120 s.
        self.assertIn("test --profile process-grill --timeout 300s -o json", self.script)
        self.assertIn('process_runtime.py" verdict "$evidence/relish-test.json"', self.script)

    def test_bun_runs_the_process_runtime_as_a_cluster(self):
        self.assertIn('"$bun" --cluster --runtime process --config', self.script)

    def test_a_failing_command_inside_a_step_ends_the_lane(self):
        # `cmd || status=$?` would turn errexit off inside the step's function.
        self.assertIn('    "$@" >> "$evidence/lane.log" 2>&1\n', self.script)
        self.assertNotIn('"$@" >> "$evidence/lane.log" 2>&1 ||', self.script)

    def test_it_checks_each_binary_against_the_candidate(self):
        for binary in ("bun", "relish"):
            self.assertIn(f'process_runtime.py" verify "$work/candidate.json" "{binary}-linux-$arch"',
                          self.script)

    def test_it_exercises_restart_roll_and_the_image_refusal(self):
        for step in ("restart after a kill", "roll to a new command", "image app refused"):
            self.assertIn(f'"{step}"', self.script)
        self.assertIn("needs a container runtime", self.script)
        self.assertIn('"container runtime" in', self.script)

    def test_three_nodes_live_in_network_namespaces_on_one_bridge(self):
        for fragment in ('sudo ip netns add "$namespace"', 'type bridge', 'master "$bridge"',
                         '10.88.0.$index/24', 'sudo ip netns del'):
            self.assertIn(fragment, self.script)

    def test_bun_runs_as_the_user_not_root_inside_a_namespace(self):
        # As root on Linux, Bun would run its nftables perimeter; the one-node
        # lane runs it as the user, and so do the three.
        self.assertIn('setpriv --reuid="$(id -u)"', self.script)

    def test_nodes_2_and_3_enrol_with_join_tokens_against_a_pinned_ca(self):
        self.assertIn('join-token create --node-id "gate-$index"', self.script)
        self.assertIn('join --token-file', self.script)
        self.assertIn('--ca-fingerprint "$fingerprint"', self.script)

    def test_each_nodes_bun_log_is_kept(self):
        self.assertIn('cp "$work"/bun*.log "$evidence"/', self.script)

    def test_each_nodes_workload_output_is_kept_before_bun_stops(self):
        # A workload that exits as it starts leaves its reason only in its
        # output, and the owner directory holding that goes with it (#3165).
        # Each node's log store has it, until that node's Bun stops.
        self.assertIn('"https://$address:9117/v1/logs/sql"', self.script)
        self.assertIn('"$evidence/workload-logs-$index.json"', self.script)
        finish = self.script[self.script.index("finish() {"):]
        self.assertLess(finish.index("keep_workload_logs"), finish.index('kill "$bun_pid"'))
        self.assertLess(finish.index("keep_workload_logs"), finish.index("remove_namespaces"))

    def test_the_three_node_verdict_allows_no_skips(self):
        self.assertIn('verdict "$evidence/relish-test.json" --nodes "$nodes"', self.script)

    def test_only_one_or_three_nodes(self):
        result = subprocess.run(["bash", str(SCRIPT), "--nodes", "2"],
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 1)
        self.assertIn("--nodes is 1 or 3", result.stderr)

    def test_an_unknown_argument_is_refused(self):
        result = subprocess.run(["bash", str(SCRIPT), "--nope"],
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 1)
        self.assertIn("unknown argument: --nope", result.stderr)

    def test_a_namespace_sweep_tolerates_a_process_that_already_exited(self):
        # `ip netns pids` can list a process that exits before `kill` reaches
        # it, and xargs then fails the step with 123 (#3159). Whether the
        # namespace emptied is what the lane checks afterwards.
        self.assertIn('xargs -r sudo kill "-$2" 2>/dev/null || true', self.script)
        self.assertNotIn("| xargs -r sudo kill\n", self.script)
        self.assertIn('signal_namespace rbpr1 TERM\n'
                      '    within 30 bash -c \'[ -z "$(sudo ip netns pids rbpr1)" ]\'', self.script)

    @unittest.skipUnless(LANE_PYTHON_WORKS, "/usr/bin/python3 can't run the release scripts here")
    def test_a_failing_step_prints_its_command_and_output_to_the_caller(self):
        # A step's output goes to lane.log. When a command fails, the caller
        # (the workflow's log) must still see which command it was and what
        # it said, not just the step's heading (#3159).
        with tempfile.TemporaryDirectory() as root:
            tools = Path(root) / "tools"
            tools.mkdir()
            (tools / "uname").write_text(
                '#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo x86_64 ;; '
                '*) echo Linux 6.0 x86_64 ;; esac\n')
            (tools / "curl").write_text(
                "#!/bin/sh\necho 'curl: (22) The requested URL returned error: 404' >&2\nexit 22\n")
            for tool in ("uname", "curl"):
                (tools / tool).chmod(0o755)
            evidence = Path(root) / "evidence"
            environment = dict(os.environ, PATH=f"{tools}:{os.environ['PATH']}")
            result = subprocess.run(["bash", str(SCRIPT), "--evidence", str(evidence)],
                                    env=environment, capture_output=True, text=True, timeout=60)
            record = (evidence / "record.md").read_text()
        self.assertEqual(result.returncode, 22, result.stderr)
        self.assertIn("FAIL (at: fetch and check the candidate)", result.stdout)
        self.assertIn('failed: line ', result.stderr)
        self.assertIn('curl -fsSL --retry 3 -o "$work/candidate.json"', result.stderr)
        self.assertIn("curl: (22) The requested URL returned error: 404", result.stderr)
        self.assertIn('curl -fsSL --retry 3 -o "$work/candidate.json"', record)

    def test_the_summary_leaves_the_steps_redirection_first(self):
        # When the failing command is a pipeline, Bash runs the EXIT trap
        # inside the step's `>> lane.log 2>&1`, so the summary went into
        # lane.log and the workflow's log showed nothing (#3159). The trap
        # goes back to the caller's stdout and stderr, saved at the start.
        self.assertIn("exec 3>&1 4>&2\n", self.script)
        self.assertIn("    trap - EXIT ERR\n    exec 1>&3 2>&4\n", self.script)

    def test_it_refuses_a_host_that_is_not_linux(self):
        with tempfile.TemporaryDirectory() as tools:
            uname = Path(tools) / "uname"
            uname.write_text("#!/bin/sh\necho Darwin\n")
            uname.chmod(0o755)
            environment = dict(os.environ, PATH=f"{tools}:{os.environ['PATH']}")
            result = subprocess.run(["bash", str(SCRIPT)], env=environment,
                                    capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 1)
        self.assertIn("the process runtime lane runs on Linux", result.stderr)


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.workflow = WORKFLOW.read_text()

    def test_it_runs_on_both_linux_architectures(self):
        self.assertIn("ubuntu-24.04\n", self.workflow)
        self.assertIn("ubuntu-24.04-arm\n", self.workflow)
        self.assertIn("      fail-fast: false\n", self.workflow)

    def test_it_runs_one_node_and_three_on_each_architecture(self):
        # Both as axes: an include that set arch would overwrite another's.
        self.assertIn("arch: [x86_64, arm64]", self.workflow)
        self.assertIn("nodes: [1, 3]", self.workflow)
        self.assertIn('--nodes "${{ matrix.nodes }}"', self.workflow)
        self.assertIn("process-runtime-linux-${{ matrix.arch }}-${{ matrix.nodes }}-node", self.workflow)

    def test_a_candidate_can_be_named_and_pinned(self):
        self.assertIn("  workflow_dispatch:\n", self.workflow)
        self.assertIn("base_url:", self.workflow)
        self.assertIn("qualified_digest:", self.workflow)

    def test_the_evidence_is_kept_even_when_a_run_fails(self):
        upload = re.search(r"- name: Keep the evidence\n(?:        .*\n)+", self.workflow)
        self.assertIsNotNone(upload)
        self.assertIn("if: ${{ !cancelled() }}", upload.group(0))
        self.assertIn("if-no-files-found: error", upload.group(0))


if __name__ == "__main__":
    unittest.main()
