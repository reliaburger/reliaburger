"""The soak's secrets feature (the soak coverage plan's chunk C, #2646):
soak_features/secrets.py judges reads, rotations, isolation and the leak
scan, and sustained/features/secrets.sh's hooks do what the checker
expects, with every value kept out of the evidence. The shell tests stub
relish, the guests and the API, so nothing here needs a VM."""
import contextlib
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import tomllib
import unittest

import sustained_check as checker
import test_soak_feature_layer as layer_tests
import test_sustained_check

RELEASE = Path(__file__).resolve().parent
HOOKS = RELEASE / "sustained" / "features" / "secrets.sh"
LAYER = RELEASE / "sustained" / "feature-layer.sh"
NOW = 1_790_000_000
NODES = ["rb-a-1", "rb-a-2", "rb-a-3"]
ENC, PROVIDER, NAMESPACE = (hashlib.sha256(word.encode()).hexdigest() for word in ("enc", "provider", "namespace"))


def module():
    with layer_tests.feature_checks(RELEASE / "soak_features") as modules:
        return modules["secrets"]


secrets = module()


def answer(enc=ENC, provider=PROVIDER, boot="boot-1", generation=4, exit_code=0):
    output = f"boot {boot}\nstart s-1\ngeneration {generation}\nenc {enc}\nprovider {provider}\n"
    return json.dumps({"output": output, "exit_code": exit_code})


def expected(generation=4, **extra):
    data = {"generation": generation, "enc": [ENC], "provider": [PROVIDER], "namespace": [NAMESPACE]}
    data.update(extra)
    return json.dumps(data)


class Snapshots(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.count = 0

    def snapshot(self, nodes=None, namespace=None, expect=expected()):
        """A snapshot with a read per node (an answer, or ("err", text)) and the namespace app's."""
        self.count += 1
        directory = Path(self.temp.name) / str(self.count)
        directory.mkdir()
        if expect is not None:
            (directory / "secrets-expected.json").write_text(expect)
        for node, read in (nodes if nodes is not None else {node: answer() for node in NODES}).items():
            if isinstance(read, tuple):
                (directory / f"secrets-node-{node}.err").write_text(read[1])
            else:
                (directory / f"secrets-node-{node}.json").write_text(read)
        read = namespace if namespace is not None else answer(enc=NAMESPACE, provider=hashlib.sha256(b"").hexdigest())
        if isinstance(read, tuple):
            (directory / "secrets-namespace.err").write_text(read[1])
        else:
            (directory / "secrets-namespace.json").write_text(read)
        return directory


class Findings(Snapshots):
    """Every heavy check's reads against the digests the harness expects."""

    def test_the_expected_values_everywhere_find_nothing_and_count_the_reads(self):
        state = {}
        self.assertEqual(secrets.findings(state, self.snapshot(), NOW, False), [])
        self.assertEqual((state["reads"], state["provider_reads"], state.get("mismatches", 0)), (4, 3, 0))
        self.assertEqual(state["boots"], {node: ["boot-1"] for node in NODES})

    def test_a_wrong_decrypted_value_fails_even_inside_a_fault_window(self):
        state = {}
        nodes = {"rb-a-1": answer(), "rb-a-2": answer(enc="0" * 64), "rb-a-3": answer()}
        found = secrets.findings(state, self.snapshot(nodes), NOW, True)
        self.assertEqual([(item["check"], item["severity"], item["target"]) for item in found],
                         [("secrets-value", "fail", "rb-a-2")])
        self.assertIn("SOAK_SECRET digest 000000000000…", found[0]["detail"])
        self.assertEqual(state["mismatches"], 1)

    def test_a_wrong_provider_value_fails_and_counts_as_a_provider_mismatch(self):
        state = {}
        nodes = {"rb-a-1": answer(provider="1" * 64), "rb-a-2": answer(), "rb-a-3": answer()}
        found = secrets.findings(state, self.snapshot(nodes), NOW, False)
        self.assertEqual([item["detail"][:13] for item in found], ["SOAK_PROVIDED"])
        self.assertEqual((state.get("mismatches", 0), state["provider_mismatches"]), (0, 1))
        self.assertNotIn("rb-a-1", state["boots"])

    def test_the_namespace_app_is_held_to_the_namespace_value(self):
        state = {}
        found = secrets.findings(state, self.snapshot(namespace=answer(enc=ENC)), NOW, False)
        self.assertEqual([(item["check"], item["target"]) for item in found],
                         [("secrets-value", "soak-secret/soak-secret-ns")])

    def test_an_unreadable_instance_fails_outside_a_fault_window_only(self):
        nodes = {"rb-a-1": answer(), "rb-a-2": ("err", "curl: (22) The requested URL returned error: 404"),
                 "rb-a-3": answer(exit_code=1)}
        for window, severity in ((False, "fail"), (True, "info")):
            with self.subTest(fault_window=window):
                state = {}
                found = secrets.findings(state, self.snapshot(nodes), NOW, window)
                self.assertEqual([(item["check"], item["severity"], item["target"]) for item in found],
                                 [("secrets-read", severity, "rb-a-2"), ("secrets-read", severity, "rb-a-3")])
                self.assertEqual(state["unreadable"], 2)

    def test_a_node_the_harness_knows_is_down_is_skipped(self):
        state = {}
        nodes = {"rb-a-1": answer(), "rb-a-2": ("err", "down"), "rb-a-3": answer()}
        self.assertEqual(secrets.findings(state, self.snapshot(nodes), NOW, False), [])
        self.assertEqual(state["provider_reads"], 2)

    def test_a_new_boot_is_remembered_once(self):
        state = {}
        secrets.findings(state, self.snapshot(), NOW, False)
        secrets.findings(state, self.snapshot({node: answer(boot="boot-2") for node in NODES}), NOW, False)
        secrets.findings(state, self.snapshot({node: answer(boot="boot-2") for node in NODES}), NOW, False)
        self.assertEqual(state["boots"]["rb-a-1"], ["boot-1", "boot-2"])

    def test_reads_without_expected_digests_mean_the_setup_never_finished(self):
        found = secrets.findings({}, self.snapshot(expect=None), NOW, False)
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("secrets-setup", "fail")])

    def test_a_snapshot_without_reads_says_nothing(self):
        directory = Path(self.temp.name) / "light"
        directory.mkdir()
        self.assertEqual(secrets.findings({}, directory, NOW, False), [])


class Verify(Snapshots):
    """The harness's wait: every instance at the expected values and generation."""

    def test_every_instance_at_the_expected_values_and_generation_is_ok(self):
        self.assertIsNone(secrets.verify(self.snapshot()))

    def test_an_instance_still_at_the_last_generation_is_not(self):
        nodes = {"rb-a-1": answer(), "rb-a-2": answer(generation=3), "rb-a-3": answer()}
        self.assertEqual(secrets.verify(self.snapshot(nodes)), "rb-a-2: generation 3, not 4 yet")

    def test_a_wrong_value_an_unread_instance_or_no_namespace_read_is_not(self):
        nodes = {"rb-a-1": answer(provider="2" * 64), "rb-a-2": answer(), "rb-a-3": answer()}
        self.assertIn("SOAK_PROVIDED", secrets.verify(self.snapshot(nodes)))
        self.assertEqual(secrets.verify(self.snapshot({"rb-a-1": ("err", "timeout")})), "rb-a-1: timeout")
        directory = self.snapshot()
        (directory / "secrets-namespace.json").unlink()
        self.assertEqual(secrets.verify(directory), "the namespace app was not read")
        self.assertEqual(secrets.verify(self.snapshot(expect=None)), "no secrets-expected.json")

    def test_a_down_node_is_skipped_but_some_node_must_answer(self):
        self.assertIsNone(secrets.verify(self.snapshot({"rb-a-1": answer(), "rb-a-2": ("err", "down")})))
        self.assertEqual(secrets.verify(self.snapshot({"rb-a-1": ("err", "down")})), "no node's instance was read")

    def test_the_command_line_exits_with_the_verdict(self):
        self.assertEqual(self.run_main("verify", str(self.snapshot())), (0, "ok\n"))
        code, output = self.run_main("verify", str(self.snapshot(expect=None)))
        self.assertEqual((code, output), (1, "no secrets-expected.json\n"))

    def run_main(self, *arguments):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            code = secrets.main(list(arguments))
        return code, output.getvalue()


class Scan(unittest.TestCase):
    """The final leak scan names files, never values, and reads gzip files too."""

    def test_a_value_in_a_plain_or_gzip_file_is_found_by_path(self):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "snapshots" / "1").mkdir(parents=True)
            (evidence / "clean.txt").write_text("nothing here\n")
            (evidence / "snapshots" / "1" / "journal.txt").write_text("x" * 100 + "cafe1234" + "y")
            with gzip.open(evidence / "bun.log.gz", "wb") as stream:
                stream.write(b"before beef5678 after")
            (evidence / "broken.gz").write_bytes(b"not gzip but has cafe1234")
            result = secrets.scan(evidence, [b"cafe1234", b"beef5678"])
            self.assertEqual(result["files"], 4)
            self.assertEqual(result["leaks"], ["broken.gz", "bun.log.gz", "snapshots/1/journal.txt"])
            self.assertNotIn("cafe1234", json.dumps(result))

    def test_a_value_split_across_two_reads_is_still_found(self):
        with tempfile.TemporaryDirectory() as directory:
            saved = secrets.CHUNK
            secrets.CHUNK = 8
            self.addCleanup(setattr, secrets, "CHUNK", saved)
            (Path(directory) / "file").write_text("aaaaaa" + "secretvalue" + "bbbb")
            self.assertEqual(secrets.scan(directory, [b"secretvalue"])["leaks"], ["file"])

    def test_the_command_line_prints_json_and_refuses_an_empty_list(self):
        with tempfile.TemporaryDirectory() as directory, tempfile.TemporaryDirectory() as private:
            (Path(directory) / "log").write_text("abc123\n")
            values = Path(private) / "values"
            values.write_text("abc123\nzzz999\n")
            with contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(secrets.main(["scan", directory, str(values)]), 0)
            self.assertEqual(json.loads(output.getvalue())["leaks"], ["log"])
            values.write_text("\n")
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(secrets.main(["scan", directory, str(values)]), 2)


def scan_result(leaks=(), journal=0):
    return {"files": 10, "bytes": 1000, "leaks": list(leaks), "guest": {node: {"journal": journal} for node in NODES}}


def passing_metadata(tier="fast"):
    rotation = {scope: {step: True for step in secrets.ROTATION_STEPS} for scope in ("cluster", "namespace")}
    return dict(tier=tier, secrets_leak_scan=scan_result(),
                secrets_updates=[json.dumps({"cycle": index, "ok": True, "seconds": 40 + index}) for index in range(6)],
                secrets_isolation={"checks": {f"check {index}": True for index in range(4)}},
                secrets_rotation=dict(rotation, cycle=1, seconds=200))


def passing_state():
    return {"reads": 40, "mismatches": 0, "provider_reads": 30, "provider_mismatches": 0,
            "boots": {node: ["b1", "b2"] for node in NODES}}


class Gates(unittest.TestCase):
    """The record's five rows, each PASS when its feature held and FAIL otherwise."""

    def rows(self, state=None, metadata=None, elapsed=3600):
        return {row["check"]: row for row in secrets.gates(state or passing_state(), metadata or passing_metadata(),
                                                          elapsed)}

    def test_a_clean_run_passes_every_row(self):
        rows = self.rows()
        self.assertEqual(len(rows), 5)
        self.assertEqual({row["verdict"] for row in rows.values()}, {"PASS"}, rows)
        self.assertEqual(rows["decrypted in every instance; plaintext nowhere in the evidence"]["observed"],
                         "40 reads, 0 mismatches, 0 leaks in 10 files")
        self.assertEqual(rows["an updated value reaches every instance within 300 s"]["observed"],
                         "6 updates, 0 failed, slowest 45 s")
        self.assertEqual(rows["cluster and namespace keys rotated and finalised"]["observed"], "2 of 2")
        self.assertEqual(rows["provider value in every instance after every start"]["observed"],
                         "30 reads, 0 mismatches, 3 of 3 nodes read after a reboot")

    def verdict(self, check, state=None, metadata=None, elapsed=3600):
        return self.rows(state, metadata, elapsed)[check]["verdict"]

    def test_a_mismatch_a_leak_a_missing_scan_or_too_few_reads_fail_the_secrets_row(self):
        check = "decrypted in every instance; plaintext nowhere in the evidence"
        self.assertEqual(self.verdict(check, state=dict(passing_state(), mismatches=1)), "FAIL")
        self.assertEqual(self.verdict(check, metadata=dict(passing_metadata(), secrets_leak_scan=scan_result(["a"]))), "FAIL")
        self.assertEqual(self.verdict(check, metadata=dict(passing_metadata(), secrets_leak_scan=scan_result(journal=2))), "FAIL")
        unread = scan_result()
        unread["guest"]["rb-a-2"] = {"journal": "unread"}
        self.assertEqual(self.verdict(check, metadata=dict(passing_metadata(), secrets_leak_scan=unread)), "FAIL")
        metadata = passing_metadata()
        del metadata["secrets_leak_scan"]
        self.assertEqual(self.rows(metadata=metadata)[check]["observed"], "40 reads, 0 mismatches, leak scan not run")
        self.assertEqual(self.verdict(check, metadata=metadata), "FAIL")
        # One read of each node every 20 minutes: a 10-hour final needs 90.
        self.assertEqual(self.rows(elapsed=36000)[check]["required"], "≥ 90 reads, 0 mismatches, 0 leaks")
        self.assertEqual(self.verdict(check, elapsed=36000), "FAIL")

    def test_too_few_updates_a_failed_one_or_a_slow_one_fail_the_update_row(self):
        check = "an updated value reaches every instance within 300 s"
        self.assertEqual(self.verdict(check, metadata=dict(passing_metadata(), secrets_updates=[])), "FAIL")
        failed = passing_metadata()["secrets_updates"] + [json.dumps({"cycle": 9, "ok": False})]
        self.assertEqual(self.verdict(check, metadata=dict(passing_metadata(), secrets_updates=failed)), "FAIL")
        slow = passing_metadata()["secrets_updates"] + [json.dumps({"cycle": 9, "ok": True, "seconds": 301})]
        self.assertEqual(self.verdict(check, metadata=dict(passing_metadata(), secrets_updates=slow)), "FAIL")
        # A final owes six.
        self.assertEqual(self.rows(metadata=passing_metadata("final"))[check]["required"], "≥ 6, 0 failed")

    def test_isolation_needs_all_four_refusals(self):
        check = "never readable in another namespace or without the right scope"
        checks = {f"check {index}": index != 2 for index in range(4)}
        rows = self.rows(metadata=dict(passing_metadata(), secrets_isolation={"checks": checks}))
        self.assertEqual((rows[check]["observed"], rows[check]["verdict"]), ("3 of 4 refused", "FAIL"))
        metadata = passing_metadata()
        del metadata["secrets_isolation"]
        self.assertEqual(self.rows(metadata=metadata)[check]["observed"], "not run")

    def test_rotation_needs_every_step_of_both_scopes(self):
        check = "cluster and namespace keys rotated and finalised"
        metadata = passing_metadata()
        metadata["secrets_rotation"]["namespace"]["early_finalise_refused"] = False
        self.assertEqual((self.rows(metadata=metadata)[check]["observed"], self.verdict(check, metadata=metadata)),
                         ("1 of 2", "FAIL"))
        del metadata["secrets_rotation"]
        self.assertEqual(self.rows(metadata=metadata)[check]["observed"], "0 of 2 (not run)")

    def test_the_provider_row_needs_every_node_read_after_a_reboot_in_the_gated_tiers(self):
        check = "provider value in every instance after every start"
        state = dict(passing_state(), boots={"rb-a-1": ["b1", "b2"], "rb-a-2": ["b1"], "rb-a-3": ["b1", "b2"]})
        self.assertEqual(self.verdict(check, state=state), "FAIL")
        self.assertEqual(self.verdict(check, state=state, metadata=dict(passing_metadata(), tier="custom")), "PASS")
        self.assertEqual(self.verdict(check, state=dict(passing_state(), provider_mismatches=1)), "FAIL")


class Required(unittest.TestCase):
    def test_a_final_owes_more_updates_than_a_fast_tier(self):
        self.assertEqual(secrets.required({"tier": "final"})["feature:secrets:update"], 6)
        self.assertEqual(secrets.required({"tier": "fast"}), {
            "feature:secrets:rotate-cluster": 1, "feature:secrets:rotate-namespace": 1,
            "feature:secrets:isolation": 1, "feature:secrets:update": 3})

    def test_the_update_bound_is_the_harnesss(self):
        bound = re.search(r"^secrets_update_bound=(\d+)$", HOOKS.read_text(), re.M)
        self.assertEqual(int(bound.group(1)), secrets.UPDATE_BOUND)

    def test_every_check_is_on_probation(self):
        self.assertIs(secrets.PROBATION, True)


class ThroughTheChecker(Snapshots):
    """The feature reaches the verdict and the record, on probation."""

    def setUp(self):
        super().setUp()
        self.evidence = Path(self.temp.name) / "evidence"
        self.evidence.mkdir()
        checker.save_state(self.evidence, {"nodes": NODES})
        test_sustained_check.quiet_slo_samples(self.evidence)
        context = layer_tests.feature_checks(RELEASE / "soak_features")
        context.__enter__()
        self.addCleanup(context.__exit__, None, None, None)
        metadata = dict(schedule="compressed", started_at=NOW, finished_at=NOW + 1200, duration_target=3600, cycles=6,
                        features=["secrets"], soak_bun="not supplied: upgrade slots skipped")
        (self.evidence / "metadata.json").write_text(json.dumps(metadata))

    def evaluate(self, directory):
        (directory / "meta.json").write_text(json.dumps({"ts": NOW + self.count, "kind": "light"}))
        with contextlib.redirect_stdout(io.StringIO()):
            code = checker.evaluate(self.evidence, directory)
        return code, json.loads((directory / "verdict.json").read_text())

    def test_a_wrong_value_is_a_warning_on_probation_and_the_record_shows_the_rows(self):
        nodes = {"rb-a-1": answer(enc="9" * 64), "rb-a-2": answer(), "rb-a-3": answer()}
        code, verdict = self.evaluate(self.snapshot(nodes))
        self.assertEqual(code, 0)
        self.assertEqual([(item["check"], item["severity"]) for item in verdict["findings"]
                          if item.get("feature") == "secrets"], [("secrets-value", "warn")])
        record = self.evidence / "out" / "record.md"
        with contextlib.redirect_stdout(io.StringIO()):
            checker.render(self.evidence, record)
        text = record.read_text()
        self.assertIn("| Secrets | decrypted in every instance; plaintext nowhere in the evidence | 4 reads, 1 mismatches, "
                      "leak scan not run | ≥ 3 reads, 0 mismatches, 0 leaks | FAIL (probation) |", text)
        self.assertIn("| Secret key rotation | cluster and namespace keys rotated and finalised | 0 of 2 (not run) | 2 |"
                      " FAIL (probation) |", text)
        self.assertIn("- secrets (probation): `secrets-value` on rb-a-1 failed 1 time", text)


# --- the harness's hooks -----------------------------------------------------------------


def run_hooks(body, directory, schedule="compressed", extra=""):
    """Run BODY with secrets.sh loaded, the harness's globals set and its
    helpers stubbed: every stub call is logged to DIRECTORY/calls."""
    directory = Path(directory)
    for name in ("home", "evidence", "bin"):
        (directory / name).mkdir(exist_ok=True)
    script = f"""set -euo pipefail
home={directory / "home"}; evidence={directory / "evidence"}; repository={RELEASE.parent.parent}
schedule={schedule}; ca=/dev/null; api_port=29117; vm=(none rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 0)
calls={directory / "calls"}; touch "$calls"
. "{LAYER}"
soak_features=(secrets); features_dir={RELEASE / "sustained" / "features"}
feature_load
sha256() {{ shasum -a 256 "$1" | awk '{{print $1}}'; }}
event() {{ echo "event $*" >> "$calls"; }}
meta() {{ echo "meta $1 $2" >> "$calls"; }}
sleep() {{ :; }}
node_index() {{ case $1 in rb-a-1) echo 1 ;; rb-a-2) echo 2 ;; rb-a-3) echo 3 ;; *) return 1 ;; esac; }}
current_leader() {{ echo 2; }}
api_node() {{ echo 1; }}
gsh_in() {{ echo "gsh_in $*" >> "$calls"; cat > "{directory}/guest-$1.sh"; }}
{extra}
{body}
"""
    return subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=120)


def calls(directory):
    return (Path(directory) / "calls").read_text().splitlines()


class Plan(unittest.TestCase):
    """--plan's slots owe what the checker requires, in both gated tiers."""

    def plan(self, schedule, index):
        with tempfile.TemporaryDirectory() as directory:
            result = run_hooks(f"feature_secrets_plan {index}", directory, schedule)
            self.assertEqual(result.returncode, 0, result.stderr)
            return result.stdout.split()

    def test_rotation_and_isolation_come_early_in_each_schedule(self):
        self.assertEqual(self.plan("compressed", 0), ["feature:secrets:update", "feature:secrets:isolation"])
        self.assertEqual(self.plan("compressed", 1), ["feature:secrets:rotate-cluster", "feature:secrets:rotate-namespace"])
        self.assertEqual(self.plan("compressed", 2), ["feature:secrets:update"])
        self.assertEqual(self.plan("full", 2), ["feature:secrets:update", "feature:secrets:isolation"])
        self.assertEqual(self.plan("full", 3), ["feature:secrets:rotate-cluster", "feature:secrets:rotate-namespace"])

    def test_the_real_plan_owes_every_item_the_checker_requires(self):
        for tier in ("fast", "final"):
            with self.subTest(tier=tier):
                result = subprocess.run([str(RELEASE / "qualify-jobs-sustained.sh"), "--tier", tier, "--plan"],
                                        capture_output=True, text=True, timeout=60, env=layer_tests.SOAK_ENV)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("secrets", re.search(r"^plan: features (.*)$", result.stdout, re.M).group(1).split())
                planned = {}
                for line in result.stdout.splitlines():
                    words = line.split()
                    if line.startswith("plan: cycle ") and words[3] == "feature" and words[4] == "secrets":
                        for item in words[5:]:
                            planned[item] = planned.get(item, 0) + 1
                for item, need in secrets.required({"tier": tier}).items():
                    self.assertGreaterEqual(planned.get(item, 0), need, item)


class Configure(unittest.TestCase):
    def test_each_node_gets_the_provider_its_value_and_the_settings_and_the_record_one_deviation(self):
        with tempfile.TemporaryDirectory() as directory:
            result = run_hooks('settings=(); for node in 3 2 1; do feature_secrets_configure "$node"; done\n'
                               'printf "%s\\n" "${settings[@]}" > "$evidence/settings"', directory)
            self.assertEqual(result.returncode, 0, result.stderr)
            root = Path(directory)
            value = (root / "home" / "soak-secrets" / "provider").read_text()
            self.assertRegex(value, r"^[0-9a-f]{48}$")
            self.assertEqual(oct((root / "home" / "soak-secrets").stat().st_mode & 0o777), "0o700")
            self.assertEqual(oct((root / "home" / "soak-secrets" / "provider").stat().st_mode & 0o777), "0o600")
            guest = (root / "guest-1.sh").read_text()
            self.assertIn("/var/lib/reliaburger/soak-secret/provider", guest)
            self.assertIn(value, guest)
            log = calls(directory)
            # The value reaches the guest on stdin, never as an argument.
            self.assertTrue(all(value not in line for line in log))
            self.assertEqual([line for line in log if line.startswith("gsh_in")], ["gsh_in 3", "gsh_in 2", "gsh_in 1"])
            self.assertEqual(sum(1 for line in log if line.startswith("meta deviations+")), 1)
            settings = (root / "evidence" / "settings").read_text().splitlines()
            self.assertEqual(settings.count('secret_providers.soak.binary="/var/lib/reliaburger/soak-secret/provider"'), 3)
            # Nothing in the evidence holds a plaintext.
            for name in ("enc", "provider", "namespace"):
                plain = (root / "home" / "soak-secrets" / name).read_text()
                self.assertEqual(checker_scan(root / "evidence", plain), [])

    def test_a_guest_that_cannot_be_set_up_stops_the_node(self):
        with tempfile.TemporaryDirectory() as directory:
            result = run_hooks("settings=(); feature_secrets_configure 2 || echo refused", directory,
                               extra='gsh_in() { cat > /dev/null; return 1; }')
            self.assertEqual(result.stdout.strip(), "refused")


def checker_scan(evidence, value):
    return secrets.scan(evidence, [value.encode()])["leaks"]


class GuestScripts(unittest.TestCase):
    """The provider and the read work in a plain POSIX shell, with the guest's
    paths swapped for temporary ones."""

    def test_the_provider_answers_the_soak_path_and_refuses_any_other(self):
        with tempfile.TemporaryDirectory() as directory:
            guest = Path(directory) / "guest"
            result = run_hooks(f'secrets_guest={guest}; secrets_init; '
                               '{ secrets_provider_script; secrets_value_script; } | bash', directory)
            self.assertEqual(result.returncode, 0, result.stderr)
            value = (Path(directory) / "home" / "soak-secrets" / "provider").read_text()
            self.assertEqual(oct((guest / "value").stat().st_mode & 0o777), "0o600")
            request = json.dumps({"version": 1, "provider": "soak", "path": "value", "namespace": "default",
                                  "app": "soak-secret", "instance": "default__soak-secret-0",
                                  "variable": "SOAK_PROVIDED"}, separators=(",", ":"))
            answer = subprocess.run([str(guest / "provider")], input=request + "\n", capture_output=True, text=True)
            self.assertEqual((answer.returncode, json.loads(answer.stdout)), (0, {"version": 1, "value": value}))
            other = subprocess.run([str(guest / "provider")], input=request.replace('"value"', '"other"', 1) + "\n",
                                   capture_output=True, text=True)
            self.assertIn("error", json.loads(other.stdout))

    def test_the_read_prints_digests_and_never_the_values(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "environ").write_bytes(b"PATH=/bin\0SOAK_SECRET=plain-enc\0SOAK_PROVIDED=plain-provider\0"
                                           b"SOAK_SECRET_GENERATION=7\0")
            (root / "boot_id").write_text("boot-x\n")
            shim = root / "bin" / "sha256sum"
            shim.parent.mkdir()
            shim.write_text('#!/bin/sh\nshasum -a 256 "$@"\n')
            shim.chmod(0o755)
            result = run_hooks(f'printf "%s" "$secrets_read_script" | sed -e "s#/proc/1/environ#{root}/environ#" '
                               f'-e "s#/proc/sys/kernel/random/boot_id#{root}/boot_id#" | PATH="{shim.parent}:$PATH" sh',
                               directory)
            self.assertEqual(result.returncode, 0, result.stderr)
            fields = secrets.parse_output(result.stdout)
            self.assertEqual(fields["enc"], hashlib.sha256(b"plain-enc").hexdigest())
            self.assertEqual(fields["provider"], hashlib.sha256(b"plain-provider").hexdigest())
            self.assertEqual((fields["generation"], fields["boot"]), ("7", "boot-x"))
            self.assertNotIn("plain", result.stdout)

    def test_the_read_request_is_an_exec_body(self):
        with tempfile.TemporaryDirectory() as directory:
            result = run_hooks("secrets_read_request", directory)
            body = json.loads(result.stdout)
            self.assertEqual(body["command"][:2], ["/bin/sh", "-c"])
            self.assertIn("/proc/1/environ", body["command"][2])


FAKE_RELISH = r'''
rel() {
    echo "rel $*" >> "$calls"
    case "$1 $2" in
        "secret pubkey") if [ "${3:-}" = --namespace ]; then cat "$evidence/.ns-key"; else cat "$evidence/.cluster-key"; fi ;;
        "secret encrypt") printf 'ENC[AGE:%s-%s]\n' "$4" "$(shasum -a 256 "$6" | cut -c1-8)" ;;
        "secret rotate")
            if [ "${3:-}" = --finalize ]; then
                if [ -f "$evidence/.refuse-${5:-cluster}" ]; then rm "$evidence/.refuse-${5:-cluster}"
                    echo "error: secrets still sealed: ${REFUSAL:-default/soak-secret/SOAK_SECRET, soak-secret/soak-secret-ns/SOAK_SECRET}" >&2; return 1; fi
                return 0
            fi
            if [ "${3:-}" = --namespace ]; then echo nskey2 > "$evidence/.ns-key"; touch "$evidence/.refuse-soak-secret"
            else echo clusterkey2 > "$evidence/.cluster-key"; touch "$evidence/.refuse-cluster"; fi ;;
        *) return 0 ;;
    esac
}
rel_on() { shift; rel "$@"; }
feature_done() { echo "done $*" >> "$calls"; }
'''


class Rotation(unittest.TestCase):
    """A rotation: rotate, an early finalise refused, re-encrypt, roll,
    finalise and roll again, with the result in the metadata."""

    def rotate(self, extra="", body="secrets_rotate 1"):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        setup = ('echo clusterkey1 > "$evidence/.cluster-key"; echo nskey1 > "$evidence/.ns-key"; secrets_init; '
                 'secrets_encrypt enc cluster; secrets_encrypt namespace namespace; ')
        result = run_hooks(setup + body, directory.name,
                           extra=FAKE_RELISH + 'secrets_wait() { echo wait >> "$calls"; }\n' + extra)
        return result, calls(directory.name), Path(directory.name)

    def test_every_rotate_and_finalise_runs_on_the_leader(self):
        # A follower answers "not the leader" (6 December's fast tier, where
        # the leader had moved to node 2 and both rotations failed).
        result, log, _ = self.rotate(extra='rel_on() { echo "rel_on $1 ${*:2}" >> "$calls"; shift; rel "$@"; }')
        self.assertEqual(result.returncode, 0, result.stderr)
        rotates = [line for line in log if line.startswith("rel_on ") and " secret rotate" in line]
        self.assertEqual(len(rotates), 6)
        self.assertTrue(all(line.startswith("rel_on 2 secret rotate") for line in rotates), rotates)

    def metadata(self, log):
        line = next(line for line in log if line.startswith("meta secrets_rotation json:"))
        return json.loads(line[len("meta secrets_rotation json:"):])

    def test_a_clean_rotation_completes_every_step_of_both_scopes(self):
        result, log, root = self.rotate()
        self.assertEqual(result.returncode, 0, result.stderr)
        rotation = self.metadata(log)
        for scope in ("cluster", "namespace"):
            self.assertEqual(rotation[scope], {step: True for step in secrets.ROTATION_STEPS}, scope)
        self.assertIn("done secrets rotate-cluster cycle 1", log)
        self.assertIn("done secrets rotate-namespace cycle 1", log)
        # Two rolls, each with its own generation, and the new ciphertexts sealed to the new keys.
        self.assertEqual(log.count("wait"), 2)
        self.assertEqual((root / "evidence" / "secrets" / "generation").read_text().strip(), "2")
        self.assertTrue((root / "evidence" / "secrets" / "enc.enc").read_text().startswith("ENC[AGE:clusterkey2-"))
        self.assertTrue((root / "evidence" / "secrets" / "namespace.enc").read_text().startswith("ENC[AGE:nskey2-"))

    def test_an_early_finalise_that_names_the_wrong_app_or_succeeds_fails_that_scope(self):
        result, log, _ = self.rotate(extra="REFUSAL=default/soak-secret/SOAK_SECRET")
        self.assertEqual(result.returncode, 1)
        rotation = self.metadata(log)
        self.assertTrue(rotation["cluster"]["early_finalise_refused"])
        self.assertFalse(rotation["namespace"]["early_finalise_refused"])
        self.assertTrue(any(line.startswith("event --phase feature:secrets:rotate-namespace --verdict fail")
                            for line in log), log)
        self.assertIn("done secrets rotate-cluster cycle 1", log)

    def test_values_that_never_reach_the_instances_fail_both_scopes(self):
        result, log, _ = self.rotate(extra='secrets_wait() { secrets_problem="rb-a-2: stale"; return 1; }')
        self.assertEqual(result.returncode, 1)
        rotation = self.metadata(log)
        self.assertFalse(rotation["cluster"]["intact_after_reencrypt"])
        self.assertFalse(rotation["namespace"]["intact_after_finalise"])
        self.assertFalse(any(line.startswith("done ") for line in log))

    def test_the_manifest_carries_ciphertexts_and_no_plaintext(self):
        result, _, root = self.rotate(body="secrets_write_manifest")
        self.assertEqual(result.returncode, 0, result.stderr)
        text = (root / "evidence" / "secrets" / "workloads.toml").read_text()
        manifest = tomllib.loads(text)
        app = manifest["app"]["soak-secret"]
        self.assertEqual((app["replicas"], app["env"]["SOAK_PROVIDED"]), ("*", "PROVIDER[soak:value]"))
        self.assertTrue(app["env"]["SOAK_SECRET"].startswith("ENC[AGE:clusterkey1-"))
        self.assertIn("@sha256:", app["image"])
        namespaced = manifest["app"]["soak-secret-ns"]
        self.assertEqual(namespaced["namespace"], "soak-secret")
        self.assertTrue(namespaced["env"]["SOAK_SECRET"].startswith("ENC[AGE:nskey1-"))
        for name in ("enc", "provider", "namespace"):
            self.assertNotIn((root / "home" / "soak-secrets" / name).read_text(), text)


class Update(unittest.TestCase):
    """A cycle's update: new values everywhere, one roll, timed."""

    def update(self, extra="", before=""):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        setup = ('echo clusterkey1 > "$evidence/.cluster-key"; echo nskey1 > "$evidence/.ns-key"; secrets_init; '
                 'secrets_encrypt enc cluster; secrets_encrypt namespace namespace; secrets_write_expected; '
                 'cp "$home/soak-secrets/provider" "$evidence/old-provider"; ')
        result = run_hooks(setup + before + "secrets_update 2", directory.name,
                           extra=FAKE_RELISH + 'secrets_wait() { echo wait >> "$calls"; }\n' + extra)
        return result, calls(directory.name), Path(directory.name)

    def test_an_update_seals_new_values_pushes_the_provider_and_records_the_time(self):
        result, log, root = self.update()
        self.assertEqual(result.returncode, 0, result.stderr)
        private = root / "home" / "soak-secrets"
        self.assertNotEqual((private / "provider").read_text(), (root / "evidence" / "old-provider").read_text())
        self.assertEqual(len((private / "values").read_text().split()), 6)
        expected = json.loads((root / "evidence" / "secrets" / "expected.json").read_text())
        self.assertEqual(expected["generation"], 1)
        self.assertEqual(expected["provider"], [hashlib.sha256((private / "provider").read_bytes()).hexdigest()])
        self.assertEqual([line.split()[0:2] for line in log if line.startswith("gsh_in")], [["gsh_in", "1"],
                                                                                            ["gsh_in", "2"],
                                                                                            ["gsh_in", "3"]])
        self.assertIn((private / "provider").read_text(), (root / "guest-3.sh").read_text())
        update = next(line for line in log if line.startswith("meta secrets_updates+"))
        self.assertEqual(json.loads(update[len("meta secrets_updates+ "):])["ok"], True)
        self.assertTrue(any(line.startswith("done secrets update cycle 2:") for line in log))

    def test_an_update_that_never_arrives_keeps_the_old_values_acceptable_and_fails(self):
        result, log, root = self.update(extra='secrets_wait() { secrets_problem="rb-a-1: stale"; return 1; }')
        self.assertEqual(result.returncode, 1)
        expected = json.loads((root / "evidence" / "secrets" / "expected.json").read_text())
        self.assertEqual(len(expected["enc"]), 2)
        self.assertIn('meta secrets_updates+ {"cycle": 2, "ok": false}', log)
        self.assertIn("event --phase feature:secrets:update --verdict fail --detail cycle 2: rb-a-1: stale", log)

    def test_a_provider_that_cannot_be_written_everywhere_is_put_back(self):
        result, log, root = self.update(extra='gsh_in() { cat > "$evidence/guest-$1.sh"; [ "$1" != 2 ]; }')
        self.assertEqual(result.returncode, 1)
        private = root / "home" / "soak-secrets"
        self.assertEqual((private / "provider").read_text(), (root / "evidence" / "old-provider").read_text())
        self.assertIn((private / "provider").read_text(), (root / "evidence" / "guest-1.sh").read_text())
        self.assertFalse(any("rel apply" in line for line in log))

    def test_a_value_that_cannot_be_sealed_puts_every_value_back(self):
        result, log, root = self.update(before='secrets_encrypt() { [ "$1" = enc ]; }; ')
        self.assertEqual(result.returncode, 1)
        private = root / "home" / "soak-secrets"
        self.assertEqual((private / "provider").read_text(), (root / "evidence" / "old-provider").read_text())
        self.assertEqual(json.loads((root / "evidence" / "secrets" / "expected.json").read_text())["generation"], 0)
        self.assertFalse(any(line.startswith("gsh_in") for line in log))
        self.assertIn("event --phase feature:secrets:update --verdict fail --detail cycle 2: could not make and seal new values",
                      log)

    def test_an_update_the_slot_ran_out_of_time_for_gives_up_and_says_so(self):
        result, log, _ = self.update(before='feature_deadline=$(( $(date +%s) + 30 )); ',
                                     extra='secrets_wait() { echo "wait $1" >> "$calls"; secrets_problem="rb-a-1: stale"; return 1; }')
        self.assertEqual(result.returncode, 1)
        wait = next(line for line in log if line.startswith("wait "))
        self.assertLessEqual(int(wait.split()[1]), 30)
        self.assertIn('meta secrets_updates+ {"cycle": 2, "ok": false, "gave_up": true}', log)
        self.assertTrue(any(line.startswith("event --phase feature:secrets:update --verdict gave-up") for line in log))
        rows = secrets.gates({}, dict(tier="fast", secrets_updates=['{"cycle": 2, "ok": false, "gave_up": true}']), 600)
        row = next(row for row in rows if row["check"].startswith("an updated value"))
        self.assertEqual(row["observed"], "0 updates, 0 failed, slowest 0 s, 1 gave up when the slot ran out of time")

    def test_a_node_that_is_down_skips_the_update(self):
        result, log, _ = self.update(extra="down=(0 0 1 0)")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("event --phase feature:secrets:update --verdict skipped --detail cycle 2: rb-a-2 is down", log)


class Isolation(unittest.TestCase):
    """Both namespaces refuse the other's value, and both tokens are refused."""

    def isolate(self, apps, statuses="403 200 403", before=""):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        (root / "apps.json").write_text(json.dumps(apps))
        (root / "statuses").write_text(statuses.replace(" ", "\n") + "\n")
        extra = FAKE_RELISH + f'''
rel() {{
    echo "rel $*" >> "$calls"
    case "$*" in
        "--output json apps") cat "{root / "apps.json"}" ;;
        "token create"*) echo "token-$4" ;;
    esac
}}
secrets_node_of() {{ echo 2; }}
secrets_exec_status() {{
    echo "status $1 $2 $3" >> "$calls"
    head -n 1 "{root / "statuses"}"
    tail -n +2 "{root / "statuses"}" > "{root / "statuses.next"}"
    mv "{root / "statuses.next"}" "{root / "statuses"}"
}}
'''
        setup = ('echo clusterkey1 > "$evidence/.cluster-key"; echo nskey1 > "$evidence/.ns-key"; secrets_init; '
                 'mkdir -p "$evidence/secrets"; echo "ENC[AGE:ns]" > "$evidence/secrets/namespace.enc"; '
                 'echo "ENC[AGE:cluster]" > "$evidence/secrets/enc.enc"; ')
        result = run_hooks(setup + before + "secrets_isolation", directory.name, extra=extra)
        return result, calls(directory.name), root

    REFUSED = [{"namespace": "default", "app": "soak-secret-thief", "running": 0,
                "reason": "cannot start: failed to decrypt secret SOAK_SECRET"},
               {"namespace": "soak-secret", "app": "soak-secret-thief-ns", "running": 0,
                "reason": "failed to decrypt secret: no identity matched"}]

    def checks(self, log):
        line = next(line for line in log if line.startswith("meta secrets_isolation json:"))
        return json.loads(line[len("meta secrets_isolation json:"):])["checks"]

    def test_everything_refused_is_four_of_four_and_the_thieves_and_tokens_go(self):
        result, log, root = self.isolate(self.REFUSED)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(set(self.checks(log).values()), {True})
        self.assertEqual(len(self.checks(log)), 4)
        self.assertIn("rel delete soak-secret-thief", log)
        self.assertIn("rel delete soak-secret-thief-ns --namespace soak-secret", log)
        self.assertIn("rel token revoke soak-secret-reader", log)
        self.assertIn("status 2 soak-secret-ns soak-secret", log)
        thieves = tomllib.loads((root / "evidence" / "secrets" / "thieves.toml").read_text())["app"]
        self.assertEqual(thieves["soak-secret-thief"]["env"]["SOAK_SECRET"], "ENC[AGE:ns]")
        self.assertEqual(thieves["soak-secret-thief-ns"]["env"]["SOAK_SECRET"], "ENC[AGE:cluster]")
        # The tokens' secrets never reach the evidence and are gone afterwards.
        self.assertEqual(list((root / "home" / "soak-secrets").glob("*.header")), [])
        self.assertEqual(checker_scan(root / "evidence", "token-soak-secret-reader"), [])

    def test_a_thief_that_runs_fails_both_namespace_checks(self):
        apps = [dict(self.REFUSED[0], running=1), self.REFUSED[1]]
        result, log, _ = self.isolate(apps)
        self.assertEqual(result.returncode, 1)
        checks = self.checks(log)
        self.assertEqual(sorted(checks.values()), [False, False, True, True])
        self.assertTrue(any(line.startswith("event --phase feature:secrets:isolation --verdict fail") for line in log))

    def test_an_exec_the_read_only_token_was_allowed_fails_its_check(self):
        _, log, _ = self.isolate(self.REFUSED, statuses="200 200 403")
        self.assertFalse(self.checks(log)["a read-only token cannot exec"])

    def test_a_deployer_token_that_cannot_exec_where_it_may_proves_nothing(self):
        _, log, _ = self.isolate(self.REFUSED, statuses="403 403 403")
        self.assertEqual(self.checks(log)["a deployer token for default cannot exec in soak-secret"], "inconclusive")

    def test_a_thief_already_refused_is_counted_even_with_no_time_left(self):
        # Under load the apply can use up the slot before the first look; a
        # refusal already listed is still an answer, not inconclusive.
        _, log, _ = self.isolate(self.REFUSED, before='feature_deadline=$(( $(date +%s) - 1 )); ')
        checks = self.checks(log)
        self.assertIs(checks["a value sealed to soak-secret's key does not decrypt in default"], True)
        self.assertIs(checks["a value sealed to the cluster key does not decrypt in soak-secret"], True)

    def test_a_thief_refused_for_room_is_inconclusive_and_the_probe_runs_again(self):
        # 6 December's fast tier: soak-secret-thief-ns never ran, refused for
        # room rather than for its secret, and the check read it as a value
        # that decrypted where it shouldn't.
        apps = [self.REFUSED[0], dict(self.REFUSED[1], reason="RolloutFailed on rb-a-1: node capacity cannot "
                                                              "admit cpu=0m mem=4Mi; available cpu=345m mem=2Mi")]
        result, log, root = self.isolate(apps, before='touch "$evidence/secrets/isolation.done"; '
                                                      'feature_deadline=$(( $(date +%s) + 1 )); ')
        self.assertEqual(result.returncode, 0, result.stderr)
        checks = self.checks(log)
        self.assertIs(checks["a value sealed to soak-secret's key does not decrypt in default"], True)
        self.assertEqual(checks["a value sealed to the cluster key does not decrypt in soak-secret"], "inconclusive")
        self.assertTrue(any(line.startswith("event --phase feature:secrets:isolation --verdict inconclusive")
                            for line in log))
        self.assertFalse((root / "evidence" / "secrets" / "isolation.done").exists())
        self.assertIn("rel delete soak-secret-thief-ns --namespace soak-secret", log)

    def test_an_inconclusive_probe_is_named_in_the_row_and_does_not_pass(self):
        checks = {"a": True, "b": "inconclusive", "c": True, "d": True}
        rows = secrets.gates({}, dict(tier="fast", secrets_isolation=dict(checks=checks)), 600)
        row = next(row for row in rows if row["check"].startswith("never readable"))
        self.assertEqual((row["observed"], row["verdict"]), ("3 of 4 refused, 1 inconclusive (b)", "FAIL"))


class CollectAndFinish(unittest.TestCase):
    def test_collect_reads_every_node_and_the_namespace_app_at_heavy_checks_only(self):
        with tempfile.TemporaryDirectory() as directory:
            extra = '''
secrets_exec() { echo "exec $1 $2 $3" >> "$calls"; [ "$1" != 3 ] || return 1; echo '{"exit_code": 0, "output": ""}'; }
secrets_node_of() { echo 2; }
'''
            body = ('secrets_init; echo "{}" > "$evidence/secrets/expected.json"; down=(0 0 0 1); '
                    'mkdir -p "$evidence/s1" "$evidence/s2"; feature_secrets_collect "$evidence/s1" settle; '
                    'feature_secrets_collect "$evidence/s2" heavy; ls "$evidence/s1" "$evidence/s2"')
            result = run_hooks(body, directory, extra=extra)
            self.assertEqual(result.returncode, 0, result.stderr)
            files = sorted(path.name for path in (Path(directory) / "evidence" / "s2").iterdir())
            self.assertEqual(files, ["secrets-expected.json", "secrets-namespace.json", "secrets-node-rb-a-1.json",
                                     "secrets-node-rb-a-2.json", "secrets-node-rb-a-3.err"])
            self.assertEqual(list((Path(directory) / "evidence" / "s1").iterdir()), [])
            self.assertEqual((Path(directory) / "evidence" / "s2" / "secrets-node-rb-a-3.err").read_text(), "down\n")
            self.assertEqual([line for line in calls(directory) if line.startswith("exec")],
                             ["exec 1 soak-secret default", "exec 2 soak-secret default",
                              "exec 2 soak-secret-ns soak-secret"])

    def test_finish_scans_the_evidence_and_the_journals_and_records_paths_only(self):
        with tempfile.TemporaryDirectory() as directory:
            extra = FAKE_RELISH + '''
gsh_in() { cat > /dev/null; if [ "$1" = 2 ]; then echo "journal 3"; else echo "journal 0"; fi; }
'''
            body = ('secrets_init; mkdir -p "$evidence/snapshots"; '
                    'cp "$home/soak-secrets/enc" "$evidence/snapshots/oops.txt"; feature_secrets_finish')
            result = run_hooks(body, directory, extra=extra)
            self.assertEqual(result.returncode, 0, result.stderr)
            line = next(line for line in calls(directory) if line.startswith("meta secrets_leak_scan json:"))
            scan = json.loads(line[len("meta secrets_leak_scan json:"):])
            self.assertEqual(scan["leaks"], ["snapshots/oops.txt"])
            self.assertEqual(scan["guest"], {"rb-a-1": {"journal": 0}, "rb-a-2": {"journal": 3},
                                             "rb-a-3": {"journal": 0}})
            value = (Path(directory) / "home" / "soak-secrets" / "enc").read_text()
            self.assertNotIn(value, line)
            self.assertIn("rel --output json apps soak-secret", calls(directory))


class Cycle(unittest.TestCase):
    """The cycle slot runs the rotation once, at its cycle or the first after it."""

    def cycles(self, indexes, extra=""):
        with tempfile.TemporaryDirectory() as directory:
            stubs = '''
secrets_rotate() { echo "rotate $1" >> "$calls"; }
secrets_update() { echo "update $1" >> "$calls"; }
secrets_isolation() { echo "isolation" >> "$calls"; }
secrets_setup() { echo setup >> "$calls"; secrets_init; echo "{}" > "$evidence/secrets/expected.json"; }
''' + extra
            body = "".join(f"feature_secrets_cycle {index}\n" for index in indexes)
            result = run_hooks(body, directory, extra=stubs)
            self.assertEqual(result.returncode, 0, result.stderr)
            return [line for line in calls(directory) if not line.startswith(("meta", "event"))]

    def test_each_cycle_updates_except_the_rotations_and_isolation_runs_once(self):
        self.assertEqual(self.cycles([0, 1, 2, 3]),
                         ["setup", "update 0", "isolation", "rotate 1", "update 2", "update 3"])

    def test_a_rotation_cycle_that_was_skipped_rotates_at_the_next(self):
        self.assertEqual(self.cycles([0, 2, 3]), ["setup", "update 0", "isolation", "rotate 2", "update 3"])

    def test_a_failed_setup_is_tried_again_and_the_cycle_fails_without_it(self):
        with tempfile.TemporaryDirectory() as directory:
            result = run_hooks("feature_secrets_cycle 0 || echo failed", directory,
                               extra='secrets_setup() { secrets_problem=nope; return 1; }')
            self.assertEqual(result.stdout.strip(), "failed")
            self.assertIn("event --phase feature:secrets:setup --verdict fail --detail cycle 0: nope", calls(directory))


class Applied(unittest.TestCase):
    def test_a_failed_setup_is_recorded_and_does_not_stop_the_soak(self):
        with tempfile.TemporaryDirectory() as directory:
            result = run_hooks("feature_secrets_applied; echo carried-on", directory,
                               extra='secrets_setup() { secrets_problem="no key"; return 1; }')
            self.assertEqual(result.stdout.strip(), "carried-on")
            log = calls(directory)
            self.assertIn("event --phase feature:secrets:setup --verdict fail --detail no key", log)
            self.assertTrue(any(line.startswith("meta notes+ Soak feature secrets: the setup failed (no key)")
                                for line in log))


class Workloads(unittest.TestCase):
    def test_the_static_manifest_declares_the_namespace_and_nothing_else(self):
        # Declaring it is what gives it its key: there's no setting (#3409).
        manifest = tomllib.loads((RELEASE / "sustained" / "features" / "secrets.toml").read_text())
        self.assertEqual(manifest, {"namespace": {"soak-secret": {}}})

    def test_the_pulse_runs_the_secrets_config_cases(self):
        pulse = layer_tests.shell_functions("qualify-sustained.sh")["catalogue_pulse"]
        self.assertIn("secrets-config", re.search(r"--filter (\S+)", pulse).group(1).split(","))


class Teardown(unittest.TestCase):
    """Dropped at setup, secrets deletes both apps its manifest applies."""

    def test_teardown_deletes_every_app_secrets_applies(self):
        deleted, result = layer_tests.teardown_deletes("secrets")
        self.assertEqual(result.returncode, 0, result.stderr)
        with tempfile.TemporaryDirectory() as directory:
            public = Path(directory) / "secrets"
            public.mkdir()
            for name, text in (("generation", "1"), ("enc.enc", "ENC[AGE:a]"), ("namespace.enc", "ENC[AGE:b]")):
                (public / name).write_text(text + "\n")
            manifest = subprocess.run(["bash", "-c", f'evidence={directory}; . "{HOOKS}"; secrets_write_manifest; '
                                       'cat "$evidence/secrets/workloads.toml"'],
                                      capture_output=True, text=True, check=True).stdout
        applied = layer_tests.workloads_in(manifest)
        self.assertEqual(applied, {("default", "soak-secret"), ("soak-secret", "soak-secret-ns")})
        self.assertEqual(deleted, applied)


if __name__ == "__main__":
    unittest.main()
