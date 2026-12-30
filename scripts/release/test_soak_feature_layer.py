"""The soak's feature layer: features in their own files reach the soak, its
record and the staged install, and no features change nothing (the soak
coverage plan's chunk 0, #2646).

The test feature lives in testdata/soak-feature/, never under the real
sustained/features/, soak_features/ or staged/ directories, so the gate
never runs it. Tests that drive the harness copy scripts/release into a
temporary tree and add the test feature there."""
import contextlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
import unittest

import sustained_check as checker
import test_sustained_check

RELEASE = Path(__file__).resolve().parent
FIXTURE = RELEASE / "testdata" / "soak-feature"
NOW = 1_790_000_000
NODES = ["rb-a-1", "rb-a-2", "rb-a-3"]
TICK = "feature:fixture:tick"
SOAK_ENV = dict(os.environ, RELIABURGER_SOAK_CAFFEINATED="1")


def shell_functions(script):
    """Each `name() {` ... `}` function in SCRIPT, by name."""
    source = (RELEASE / script).read_text()
    bodies = {}
    for header in re.finditer(r"\n([a-z_]+)\(\) \{\n", source):
        body = source[header.end():]
        bodies[header.group(1)] = body[:body.index("\n}\n")]
    return bodies


def define(bodies, *names):
    return "".join(f"{name}() {{\n{bodies[name]}\n}}\n" for name in names)


def bash(script, **kwargs):
    return subprocess.run(["bash", "-c", script], capture_output=True, text=True, **kwargs)


def workloads_in(text):
    """{(namespace, name)} for each app and job a manifest applies."""
    config = tomllib.loads(text)
    return {(table.get("namespace", "default"), name)
            for kind in ("app", "job") for name, table in config.get(kind, {}).items()}


def teardown_deletes(feature, extra=""):
    """Run feature_FEATURE_teardown from the real feature's hooks with a fake
    relish; return {(namespace, name)} for each `relish delete` it ran, and
    the shell's result. EXTRA runs before the hook."""
    layer = RELEASE / "sustained" / "feature-layer.sh"
    with tempfile.TemporaryDirectory() as directory:
        log = Path(directory) / "rel.log"
        log.touch()
        script = f"""set -euo pipefail
evidence={directory}; features_dir={RELEASE / "sustained" / "features"}
feature_checks_dir={RELEASE / "soak_features"}
. "{layer}"
soak_features=({feature})
feature_load
rel() {{ echo "$*" >> {log}; }}
{extra}
feature_{feature}_teardown
"""
        result = bash(script)
        deleted = set()
        for line in log.read_text().splitlines():
            words = line.split()
            if words[:1] != ["delete"]:
                continue
            namespace = words[words.index("--namespace") + 1] if "--namespace" in words else "default"
            deleted.add((namespace, words[1]))
        return deleted, result


@contextlib.contextmanager
def feature_checks(directory):
    """sustained_check loads its feature modules from DIRECTORY."""
    saved = checker.FEATURE_DIRECTORY
    checker.FEATURE_DIRECTORY = Path(directory)
    try:
        yield checker.feature_modules()
    finally:
        checker.FEATURE_DIRECTORY = saved
        checker.forget_feature_modules()


def release_tree(destination, features=False):
    """A copy of scripts/release under DESTINATION/scripts/release, with the
    test feature added where the harness looks for features when FEATURES."""
    release = Path(destination) / "scripts" / "release"
    shutil.copytree(RELEASE, release, ignore=shutil.ignore_patterns("__pycache__", "testdata", "test_*.py"))
    # Only the test feature: the real ones, once there are any, aren't this test's.
    for directory in ("sustained/features", "soak_features", "staged"):
        shutil.rmtree(release / directory, ignore_errors=True)
    if features:
        shutil.copytree(FIXTURE / "sustained" / "features", release / "sustained" / "features")
        shutil.copytree(FIXTURE / "soak_features", release / "soak_features")
        shutil.copytree(FIXTURE / "staged", release / "staged")
    return release


class FeatureNames(unittest.TestCase):
    """feature_names finds every feature once, in name order, whichever of
    its three files it has."""

    def names(self, *directories):
        layer = RELEASE / "sustained" / "feature-layer.sh"
        arguments = " ".join(f'"{directory}"' for directory in directories)
        return bash(f'. "{layer}"\nfeature_names {arguments}')

    def test_a_feature_is_named_once_whichever_files_it_has(self):
        result = self.names(FIXTURE / "sustained" / "features", FIXTURE / "soak_features")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.split(), ["another", "fixture"])

    def test_missing_directories_mean_no_features(self):
        result = self.names("/nonexistent/features", "/nonexistent/checks")
        self.assertEqual((result.returncode, result.stdout), (0, ""))

    def test_the_real_tree_has_no_test_feature(self):
        result = self.names(RELEASE / "sustained" / "features", RELEASE / "soak_features")
        self.assertNotIn("fixture", result.stdout.split())

    def test_a_name_that_cannot_be_a_function_or_a_module_is_refused(self):
        for bad in ("Kitchen.toml", "my-feature.sh", "2fast.py"):
            with self.subTest(file=bad), tempfile.TemporaryDirectory() as directory:
                (Path(directory) / bad).write_text("")
                result = self.names(directory)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(bad, result.stderr)

    def test_private_and_test_modules_are_not_features(self):
        with tempfile.TemporaryDirectory() as directory:
            for name in ("__init__.py", "_helpers.py", "test_kitchen.py", "kitchen.py"):
                (Path(directory) / name).write_text("")
            self.assertEqual(self.names(directory).stdout.split(), ["kitchen"])


class HarnessHooks(unittest.TestCase):
    """qualify-sustained.sh calls each hook where the layer says it does."""

    bodies = shell_functions("qualify-sustained.sh")

    def run_harness(self, functions, body, features=("another", "fixture"), extra=""):
        """Run BODY with the harness's FUNCTIONS and the test feature loaded;
        return the fixture log and the shell's result."""
        layer = RELEASE / "sustained" / "feature-layer.sh"
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log"
            log.touch()
            names = " ".join(features)
            script = f"""set -euo pipefail
FIXTURE_LOG={log}; evidence={directory}; features_dir={FIXTURE / "sustained" / "features"}
feature_checks_dir={FIXTURE / "soak_features"}
. "{layer}"
soak_features=({names})
feature_load
event() {{ echo "event $*" >> {log}; }}
setup_fail() {{ echo "setup_fail $*" >> {log}; exit 7; }}
{extra}
{define(self.bodies, *functions)}
{body}
"""
            result = bash(script)
            return log.read_text(), result

    def test_configure_adds_each_features_settings_for_the_node(self):
        log, result = self.run_harness((), 'settings=(a=1)\nfeatures_configure 2\necho "${settings[*]}" >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["configure 2", "a=1 fixture.enabled=true"])

    def test_the_harness_configures_features_before_it_writes_node_toml(self):
        body = self.bodies["configure_nodes"]
        self.assertLess(body.index('features_configure "$node"'),
                        body.index('check toml-set "$evidence/config/node-$node.soak.toml"'))

    def test_a_feature_that_cannot_configure_a_node_stops_the_setup(self):
        extra = 'feature_another_configure() { return 3; }'
        log, result = self.run_harness((), "features_configure 1", extra=extra)
        self.assertEqual(result.returncode, 7)
        self.assertIn("setup_fail feature another could not configure", log)

    def test_the_cycle_hook_runs_after_the_special_and_outside_windows(self):
        body = self.bodies["run_cycle"]
        self.assertLess(body.index("run_slot special_for_cycle"), body.index("run_slot feature_cycle"))
        # A stand-in clock: the slot's length comes from two whole-second
        # `date +%s` readings, so on the real clock a slot that crossed a
        # second boundary measured 1 s, not 0 (#3062).
        log, result = self.run_harness(("feature_cycle",), "window_label=\nfeature_cycle fixture 3\n"
                                                           "window_label=power-off\nfeature_cycle fixture 4",
                                       extra='date() { echo 1000; }')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), [
            "cycle 3", "event --phase feature:fixture:tick --verdict ok --detail cycle 3",
            "event --phase slot:feature-fixture --verdict ok --duration 0 --detail cycle 3: 0 s of a 600 s budget",
            "event --phase feature:fixture --verdict skipped --detail cycle 4: inside the power-off window"])

    def test_a_slot_has_a_budget_its_hook_can_read_and_an_overrun_is_recorded(self):
        # 6 December's fast tier spent 24 minutes on a ten-minute cycle, 8 of
        # them in feature slots; a slot now has a budget and a recorded length.
        extra = """CLOCK=1000
date() { echo "$CLOCK"; }
feature_fixture_budget() { echo 100; }
feature_fixture_cycle() { echo "left $(feature_time_left) wait $(feature_wait 300)" >> "$FIXTURE_LOG"; CLOCK=$(( CLOCK + ${TAKES:-0} )); }
"""
        log, result = self.run_harness(("feature_cycle",), "window_label=\nfeature_cycle fixture 1\n"
                                                           "TAKES=200 feature_cycle fixture 2\n"
                                                           'echo "after $(feature_time_left)" >> "$FIXTURE_LOG"',
                                       extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), [
            "left 100 wait 100",
            "event --phase slot:feature-fixture --verdict ok --duration 0 --detail cycle 1: 0 s of a 100 s budget",
            "left 100 wait 100",
            "event --phase slot:feature-fixture --verdict overrun --duration 200 --detail cycle 2: 200 s of a 100 s budget",
            "after 86400"])

    def test_the_default_budget_follows_the_schedule(self):
        log, result = self.run_harness((), 'schedule=compressed; feature_budget fixture 0 >> "$FIXTURE_LOG"\n'
                                           'schedule=full; feature_budget fixture 0 >> "$FIXTURE_LOG"\n'
                                           'feature_wait 30 >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.split(), ["180", "600", "30"])

    def test_no_feature_hook_hides_a_harness_global_behind_a_local(self):
        # capacity.sh's `local ... down=''` hid the harness's `down` array from
        # api_node, so every autoscale sample died on `down[i]: unbound
        # variable` (6 December's fast tier).
        harness_globals = {"down", "vm", "address", "want", "settings", "soak_features", "evidence", "home",
                           "ca", "api_port", "schedule", "window_label", "current_slot", "avoid"}
        for path in sorted((RELEASE / "sustained" / "features").glob("*.sh")):
            for number, line in enumerate(path.read_text().splitlines(), 1):
                match = re.match(r"\s*local\s+(.*)", line)
                if not match:
                    continue
                names = {re.match(r"[A-Za-z_][A-Za-z0-9_]*", word).group(0)
                         for word in match.group(1).split() if re.match(r"[A-Za-z_]", word)}
                with self.subTest(file=path.name, line=number):
                    self.assertFalse(names & harness_globals, line)

    def test_collect_calls_every_feature_with_the_snapshot_and_its_kind(self):
        self.assertIn('features_collect "$directory" "$kind"', self.bodies["collect"])
        log, result = self.run_harness((), 'mkdir -p "$evidence/snap"\nfeatures_collect "$evidence/snap" heavy\n'
                                            'cat "$evidence/snap/fixture.txt" >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["collect heavy", "ok"])

    def test_a_failing_collect_is_a_harness_error_not_the_end_of_the_check(self):
        extra = 'feature_another_collect() { return 2; }'
        log, result = self.run_harness((), 'mkdir -p "$evidence/snap"\nfeatures_collect "$evidence/snap" settle',
                                       extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), [
            "event --phase harness-error --target feature-another --exit 2 --detail collect settle", "collect settle"])

    def test_finish_runs_each_feature_once_the_soak_is_over_and_before_teardown(self):
        body = self.bodies["finish"]
        self.assertLess(body.index("features_finish"), body.index("teardown_cluster"))
        self.assertIn('[ "${features_ready:-false}" != true ] || features_finish', body)
        log, result = self.run_harness((), "features_finish")
        self.assertEqual((result.returncode, log), (0, "finish\n"), result.stderr)

    def test_no_features_call_nothing(self):
        log, result = self.run_harness(("feature_cycle",), "settings=()\nwant=()\nfeatures_configure 1\n"
                                       "features_want\nfeatures_applied\nfeatures_collect /tmp heavy\nfeatures_finish\n"
                                       'echo "${#settings[@]} ${#want[@]}" >> "$FIXTURE_LOG"', features=())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log, "0 0\n")


class NodeExec(unittest.TestCase):
    """Evidence that names a node reads that node's own instance (#2682).
    `relish exec` sent to a node runs there when the node has an instance,
    and otherwise falls back to another node's without failing, so a file
    named for node 2 could hold node 1's certificate."""

    bodies = shell_functions("qualify-sustained.sh")

    def run_node_exec(self, call, answer='{"output": "cert\\n", "exit_code": 0}', curl_status=0):
        """Run the harness's node_exec with curl stood in for; return the
        shell's result, curl's arguments and the body it was sent."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = f"""set -euo pipefail
evidence={root}; ca=/ca.pem; api_port=9200; vm=(none rb-a-1 rb-a-2 rb-a-3)
curl() {{ echo "$*" > {root}/curl.args; cat > {root}/curl.body; echo '{answer}'; return {curl_status}; }}
{define(self.bodies, "node_exec")}
{call}
"""
            result = bash(script)
            arguments = (root / "curl.args").read_text().strip() if (root / "curl.args").exists() else ""
            body = (root / "curl.body").read_text() if (root / "curl.body").exists() else ""
            return result, arguments, body

    def test_node_exec_runs_the_command_through_the_named_nodes_own_api(self):
        result, arguments, body = self.run_node_exec("node_exec 2 soak-identity default 'cat /x/cert.pem'")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "cert\n")
        self.assertIn("--connect-to rb-a-2:9117:127.0.0.1:9201 ", arguments)
        self.assertIn("--cacert /ca.pem", arguments)
        self.assertTrue(arguments.endswith("https://rb-a-2:9117/v1/exec/soak-identity/default"), arguments)
        self.assertEqual(json.loads(body), {"command": ["/bin/sh", "-c", "cat /x/cert.pem"]})

    def test_node_exec_fails_when_the_command_or_the_request_does(self):
        result, _, _ = self.run_node_exec("node_exec 1 a default true", answer='{"output": "no\\n", "exit_code": 1}')
        self.assertNotEqual(result.returncode, 0)
        # A node with no instance of the app answers 404, which curl -f fails.
        result, _, _ = self.run_node_exec("node_exec 1 a default true", answer="", curl_status=22)
        self.assertNotEqual(result.returncode, 0)

    def test_no_per_node_read_goes_through_relish_exec(self):
        scripts = [RELEASE / "qualify-sustained.sh", *sorted((RELEASE / "sustained" / "features").glob("*.sh"))]
        for script in scripts:
            for number, line in enumerate(script.read_text().splitlines(), 1):
                self.assertNotRegex(line, r'rel_on "\$\{?node\}?" exec',
                                    f"{script.name}:{number} reads one node's instance through relish exec")


def probation_checks(directory, *names):
    """A soak_features directory in DIRECTORY where each of NAMES is on probation."""
    checks = Path(directory) / "checks"
    checks.mkdir()
    for name in names:
        (checks / f"{name}.py").write_text("# on probation\nPROBATION = True  # first gate\n")
    return checks


class ProbationSetup(unittest.TestCase):
    """A feature on probation whose setup fails is dropped for the rest of the
    run and recorded; any other feature's setup failure still stops the soak."""

    bodies = shell_functions("qualify-sustained.sh")
    harness = (RELEASE / "qualify-sustained.sh").read_text()
    meta_function = re.search(r"^meta\(\) \{.*?^\}$", harness, re.M | re.S).group(0)

    def run_layer(self, body, probation=("fixture",), features=("another", "fixture"), extra="", functions=()):
        """Run BODY with the layer, the test feature and the harness's real
        `meta`; return the log, the metadata and the shell's result."""
        layer = RELEASE / "sustained" / "feature-layer.sh"
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log"
            log.touch()
            checks = probation_checks(directory, *probation)
            script = f"""set -euo pipefail
FIXTURE_LOG={log}; evidence={directory}; features_dir={FIXTURE / "sustained" / "features"}
feature_checks_dir={checks}
. "{layer}"
soak_features=({" ".join(features)})
feature_load
{self.meta_function}
event() {{ echo "event $*" >> {log}; }}
record_failure() {{ echo "record_failure $*" >> {log}; }}
setup_fail() {{ echo "setup_fail $*" >> {log}; exit 7; }}
rel() {{ echo "rel $*" >> {log}; }}
{extra}
{define(self.bodies, *functions)}
{body}
"""
            result = bash(script)
            metadata = Path(directory) / "metadata.json"
            return log.read_text(), json.loads(metadata.read_text()) if metadata.exists() else {}, result

    def test_on_probation_means_the_module_sets_probation_true(self):
        log, _, result = self.run_layer(
            'for name in fixture another missing; do\n'
            '  if feature_on_probation "$name"; then echo "$name yes" >> "$FIXTURE_LOG"; '
            'else echo "$name no" >> "$FIXTURE_LOG"; fi\ndone')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["fixture yes", "another no", "missing no"])

    def test_a_probation_line_in_a_comment_or_set_false_is_not_probation(self):
        layer = RELEASE / "sustained" / "feature-layer.sh"
        with tempfile.TemporaryDirectory() as directory:
            for text in ("# PROBATION = True\n", "PROBATION = False\n", "PROBATION = Truthy\n"):
                with self.subTest(text=text):
                    (Path(directory) / "kitchen.py").write_text(text)
                    result = bash(f'. "{layer}"\nfeature_checks_dir={directory}\nfeature_on_probation kitchen')
                    self.assertNotEqual(result.returncode, 0)

    def test_every_real_feature_is_on_probation_in_the_shells_eyes(self):
        layer = RELEASE / "sustained" / "feature-layer.sh"
        for module in sorted((RELEASE / "soak_features").glob("[a-z]*.py")):
            with self.subTest(feature=module.stem):
                result = bash(f'. "{layer}"\nfeature_checks_dir={RELEASE / "soak_features"}\n'
                              f'feature_on_probation {module.stem}')
                self.assertEqual(result.returncode, 0)

    def test_a_probation_feature_that_fails_applied_is_dropped_and_the_setup_goes_on(self):
        extra = 'feature_fixture_applied() { echo "applied" >> "$FIXTURE_LOG"; return 1; }'
        log, metadata, result = self.run_layer(
            'features_applied\necho "left ${soak_features[*]}" >> "$FIXTURE_LOG"', extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = log.splitlines()
        self.assertNotIn("setup_fail", log)
        self.assertEqual(lines[0], "applied")
        self.assertTrue(lines[1].startswith(
            "record_failure feature-fixture dropped at setup (applied): "
            "feature fixture failed once the workloads were running"), lines[1])
        self.assertTrue(lines[1].endswith(" probation"), lines[1])
        self.assertIn("event --phase feature:fixture --verdict fail --detail dropped at setup (applied): "
                      "feature fixture failed once the workloads were running", lines)
        self.assertEqual(lines[-1], "left another")
        self.assertEqual(metadata["dropped_features"], {"fixture": {
            "stage": "applied", "reason": "feature fixture failed once the workloads were running"}})

    def test_a_dropped_feature_finishes_then_tears_down_once_the_cluster_runs(self):
        extra = 'feature_fixture_applied() { return 1; }'
        log, _, result = self.run_layer("features_applied", extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = log.splitlines()
        self.assertLess(lines.index("finish"), lines.index("teardown"))

    def test_a_failing_teardown_is_a_harness_error_not_the_end_of_the_setup(self):
        extra = 'feature_fixture_applied() { return 1; }\nfeature_fixture_teardown() { return 4; }'
        log, _, result = self.run_layer('features_applied\necho survived >> "$FIXTURE_LOG"', extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("event --phase harness-error --target feature-fixture --exit 4 --detail teardown", log)
        self.assertEqual(log.splitlines()[-1], "survived")

    def test_a_dropped_features_later_hooks_never_run(self):
        extra = 'feature_fixture_applied() { return 1; }'
        log, _, result = self.run_layer(
            'features_applied\n: > "$FIXTURE_LOG"\nwant=()\nfeatures_want\nfeatures_applied\n'
            'features_collect "$evidence" heavy\nfeatures_finish\nfeatures_with cycle >> "$FIXTURE_LOG"\n'
            'feature_manifests >> "$FIXTURE_LOG"\necho "want ${#want[@]}" >> "$FIXTURE_LOG"', extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), [f"{FIXTURE / 'sustained' / 'features' / 'another.toml'}", "want 0"])

    def test_a_feature_not_on_probation_still_stops_the_setup(self):
        extra = 'feature_another_applied() { return 1; }'
        log, metadata, result = self.run_layer("features_applied", extra=extra)
        self.assertEqual(result.returncode, 7)
        self.assertIn("setup_fail feature another failed once the workloads were running", log)
        self.assertNotIn("record_failure", log)
        self.assertNotIn("dropped_features", metadata)

    def test_a_probation_feature_that_cannot_configure_is_dropped_and_its_settings_with_it(self):
        extra = 'feature_fixture_configure() { settings+=(fixture.half=1); return 1; }'
        log, metadata, result = self.run_layer(
            'settings=(a=1)\nfeatures_configure 2\necho "settings ${settings[*]}" >> "$FIXTURE_LOG"\n'
            'echo "left ${soak_features[*]}" >> "$FIXTURE_LOG"', extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("settings a=1", log.splitlines())
        self.assertIn("left another", log.splitlines())
        self.assertEqual(metadata["dropped_features"]["fixture"]["stage"], "configure")
        # Before the cluster runs there's nothing to finish or tear down.
        self.assertNotIn("finish", log.splitlines())
        self.assertNotIn("teardown", log.splitlines())

    def test_a_probation_feature_whose_want_fails_is_dropped_and_its_counts_with_it(self):
        extra = 'feature_fixture_want() { want+=(soak-fixture=3); return 1; }'
        log, metadata, result = self.run_layer(
            'want=(soak-writer=1)\nfeatures_want\necho "want ${want[*]}" >> "$FIXTURE_LOG"', extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("want soak-writer=1", log.splitlines())
        self.assertEqual(metadata["dropped_features"]["fixture"]["stage"], "want")
        self.assertIn("teardown", log.splitlines())

    def test_each_drop_is_kept_beside_the_others(self):
        _, metadata, result = self.run_layer(
            'feature_drop fixture applied "one"\nfeature_drop another configure "two"', probation=("fixture", "another"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(metadata["dropped_features"], {"fixture": {"stage": "applied", "reason": "one"},
                                                        "another": {"stage": "configure", "reason": "two"}})

    def test_a_skipped_feature_is_out_of_the_run_and_listed_as_skipped(self):
        log, _, result = self.run_layer(
            'feature_skip fixture\necho "left ${soak_features[*]}" >> "$FIXTURE_LOG"\n'
            'echo "skipped ${skipped_features[*]}" >> "$FIXTURE_LOG"\n'
            'features_json ${skipped_features[@]+"${skipped_features[@]}"} >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["left another", "skipped fixture", '["fixture"]'])

    def test_skipping_takes_a_comma_separated_list_and_ignores_empty_names(self):
        log, _, result = self.run_layer(
            'feature_skip "fixture,,another,"\necho "left ${soak_features[*]-}" >> "$FIXTURE_LOG"\n'
            'echo "skipped ${skipped_features[*]}" >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["left ", "skipped another fixture"])

    def test_skipping_nothing_changes_nothing(self):
        log, _, result = self.run_layer(
            'feature_skip ""\necho "left ${soak_features[*]} skipped ${#skipped_features[@]}" >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["left another fixture skipped 0"])

    def test_skipping_a_feature_that_does_not_exist_fails(self):
        _, _, result = self.run_layer('feature_skip fixture,kitchn')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("kitchn", result.stderr)

    def test_a_skipped_features_hooks_never_run(self):
        log, _, result = self.run_layer(
            'feature_skip fixture\nfeatures_finish\nfeature_manifests >> "$FIXTURE_LOG"',
            extra="feature_fixture_finish() { echo fixture-finish >> \"$FIXTURE_LOG\"; }")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("fixture", log)

    def test_a_resumed_run_skips_what_it_skipped_before(self):
        log, _, result = self.run_layer(
            'meta skipped_features \'json:["fixture"]\'\necho "before $(features_skipped_before)" >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["before fixture"])
        resume = self.harness[self.harness.index("# A resumed run keeps the tier"):self.harness.index("soak_features=()")]
        self.assertIn("features_skipped_before", resume)

    def test_a_resumed_run_leaves_out_the_features_it_dropped(self):
        log, _, result = self.run_layer(
            'meta dropped_features \'json:{"fixture": {"stage": "applied", "reason": "r"}}\'\n'
            'features_forget_dropped\necho "left ${soak_features[*]}" >> "$FIXTURE_LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["left another"])
        resume = self.harness[self.harness.index('if [ "$resume" = true ]; then'):self.harness.index("    start_run\n")]
        self.assertIn("features_forget_dropped", resume)

    def test_the_generation_reapply_leaves_a_dropped_features_manifest_out(self):
        functions = ("jobs_applied", "soak_workloads", "write_workloads")
        extra = (f"workloads_template={RELEASE / 'sustained' / 'soak-workloads.toml'}; tier=fast; generation=5; "
                 f"slo_generation=2; repository={RELEASE.parent.parent}\nmkdir -p \"$evidence/jobs\"\nmeta_get() {{ :; }}")
        log, _, result = self.run_layer(
            'feature_drop fixture applied "rollout failed"\nwrite_workloads\n'
            'cat "$evidence/workloads.toml" "$evidence/policies.toml" >> "$FIXTURE_LOG"',
            extra=extra, functions=functions)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("[app.soak-another]", log)
        self.assertNotIn("[app.soak-fixture]", log)
        self.assertNotIn("[policy.soak-fixture-policy]", log)
        # Every core apply writes its manifest through soak_workloads, the
        # generation roll's and the SLO rollout's among them.
        self.assertIn("feature_manifests", self.bodies["soak_workloads"])
        self.assertIn("write_workloads", self.bodies["slot_deploy_kill"])
        self.assertIn("slo_workloads >", self.bodies["slo_rollout"])

    def test_feature_delete_deletes_each_workload_in_its_namespace_and_tries_them_all(self):
        extra = 'rel() { echo "rel $*" >> "$FIXTURE_LOG"; [ "$2" != broken ]; }'
        log, _, result = self.run_layer(
            'status=0\nfeature_delete fixture soak-a broken ns/soak-b || status=$?\n'
            'echo "status $status" >> "$FIXTURE_LOG"', extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["rel delete soak-a", "rel delete broken",
                                            "rel delete soak-b --namespace ns", "status 1"])


class FeatureWorkloads(unittest.TestCase):
    """soak_workloads appends each feature's TOML, and its policies land in
    the policy manifest through the existing split."""

    bodies = shell_functions("qualify-sustained.sh")

    def workloads(self, features):
        layer = RELEASE / "sustained" / "feature-layer.sh"
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "jobs").mkdir()
            names = " ".join(features)
            script = f"""set -euo pipefail
evidence={evidence}; repository={RELEASE.parent.parent}; features_dir={FIXTURE / "sustained" / "features"}
workloads_template={RELEASE / "sustained" / "soak-workloads.toml"}; tier=fast; generation=5; slo_generation=2
. "{layer}"
soak_features=({names})
meta_get() {{ :; }}
{define(self.bodies, "jobs_applied", "soak_workloads", "write_workloads")}
soak_workloads > "$evidence/all.toml"
write_workloads
"""
            result = bash(script)
            self.assertEqual(result.returncode, 0, result.stderr)
            return tuple((evidence / name).read_text() for name in ("all.toml", "workloads.toml", "policies.toml"))

    def test_feature_workloads_follow_the_soak_workloads_in_name_order(self):
        everything, workloads, policies = self.workloads(("another", "fixture"))
        self.assertLess(everything.index("[app.soak-slo]"), everything.index("[app.soak-another]"))
        self.assertLess(everything.index("[app.soak-another]"), everything.index("[app.soak-fixture]"))
        self.assertIn("[app.soak-fixture]", workloads)
        self.assertNotIn("[policy.soak-fixture-policy]", workloads)
        self.assertIn("[policy.soak-fixture-policy]", policies)
        self.assertNotIn("[app.soak-fixture]", policies)

    def test_a_features_generation_rolls_with_the_soaks(self):
        everything, _, _ = self.workloads(("fixture",))
        fixture = everything[everything.index("[app.soak-fixture]"):]
        self.assertIn('SOAK_GENERATION = "5"', fixture)

    def test_no_features_leave_the_workloads_as_they_were(self):
        everything, _, _ = self.workloads(())
        template = (RELEASE / "sustained" / "soak-workloads.toml").read_text()
        expected = re.sub(r'SOAK_GENERATION = "[0-9]*"', 'SOAK_GENERATION = "5"', template)
        expected = re.sub(r'SOAK_SLO_GENERATION = "[0-9]*"', 'SOAK_SLO_GENERATION = "2"', expected)
        self.assertEqual(everything, expected)


class ApplyManifests(unittest.TestCase):
    """No core apply sends policies and jobs in one manifest, which the API
    refuses, with every real feature's TOML in (the fourth fast pass's SLO
    rollout failed all ten applies on observe's job)."""

    bodies = shell_functions("qualify-sustained.sh")

    def manifests(self, jobs_installed):
        layer = RELEASE / "sustained" / "feature-layer.sh"
        features = sorted(path.stem for path in (RELEASE / "sustained" / "features").glob("*.toml"))
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "jobs").mkdir()
            if jobs_installed:
                (evidence / "jobs" / "installed").touch()
            script = f"""set -euo pipefail
evidence={evidence}; repository={RELEASE.parent.parent}; features_dir={RELEASE / "sustained" / "features"}
workloads_template={RELEASE / "sustained" / "soak-workloads.toml"}; tier=fast; generation=5; slo_generation=2
. "{layer}"
soak_features=({" ".join(features)})
meta_get() {{ :; }}
{define(self.bodies, "jobs_applied", "soak_workloads", "write_workloads", "slo_workloads")}
write_workloads
slo_workloads > "$evidence/workloads-slo.toml"
"""
            result = bash(script)
            self.assertEqual(result.returncode, 0, result.stderr)
            return {name: tomllib.loads((evidence / name).read_text())
                    for name in ("workloads.toml", "policies.toml", "workloads-slo.toml")}

    def test_no_apply_holds_both_policies_and_jobs(self):
        for jobs_installed in (False, True):
            manifests = self.manifests(jobs_installed)
            for name, manifest in manifests.items():
                with self.subTest(manifest=name, jobs_installed=jobs_installed):
                    self.assertFalse(manifest.get("policy") and manifest.get("job"), sorted(manifest))
            self.assertTrue(manifests["policies.toml"].get("policy"))
            # The features do bring a job, so the test has teeth.
            self.assertIn("soak-observe-fail", manifests["workloads.toml"].get("job", {}))

    def test_the_slo_rollout_applies_every_app_and_no_policy_or_job(self):
        manifests = self.manifests(True)
        slo = manifests["workloads-slo.toml"]
        self.assertNotIn("policy", slo)
        self.assertNotIn("job", slo)
        self.assertEqual(slo["app"].keys(), manifests["workloads.toml"]["app"].keys())
        self.assertEqual(slo.get("namespace", {}).keys(), manifests["workloads.toml"].get("namespace", {}).keys())
        self.assertIn("soak-slo", slo["app"])


class FeatureWant(unittest.TestCase):
    """apply_workloads waits for the soak's own apps and every feature's,
    then runs the applied hooks."""

    bodies = shell_functions("qualify-sustained.sh")

    def apply(self, running, features=("fixture",), tier="fast", probation=(), extra=""):
        layer = RELEASE / "sustained" / "feature-layer.sh"
        with tempfile.TemporaryDirectory() as directory:
            checks = probation_checks(directory, *probation)
            log = Path(directory) / "log"
            log.touch()
            clock = Path(directory) / "clock"
            clock.write_text("1000\n")
            instances = [dict(app_name=app, state="ready", node="n") for app, count in running.items()
                         for _ in range(count)]
            (Path(directory) / "instances.json").write_text(json.dumps(instances))
            names = " ".join(features)
            script = f"""set -euo pipefail
FIXTURE_LOG={log}; evidence={directory}; features_dir={FIXTURE / "sustained" / "features"}
podinfo=/dev/null; tier={tier}; generation=0; checker={RELEASE / "sustained_check.py"}
feature_checks_dir={checks}
mkdir -p "$evidence/config"
. "{layer}"
soak_features=({names})
feature_load
{self.soak_want_line()}
write_workloads() {{ :; }}
apply_soak_manifests() {{ :; }}
rel() {{ echo '[]'; }}
check() {{ :; }}
fail() {{ echo "fail $*" >> {log}; exit 8; }}
setup_fail() {{ echo "setup_fail $*" >> {log}; exit 7; }}
event() {{ echo "event $*" >> {log}; }}
sleep() {{ :; }}
date() {{ now=$(( $(cat {clock}) + 200 )); echo "$now" > {clock}; echo "$now"; }}
instances_json() {{ cat {directory}/instances.json; }}
meta() {{ echo "meta $*" >> {log}; }}
record_failure() {{ echo "record_failure $*" >> {log}; }}
{extra}
{define(self.bodies, "apply_workloads")}
apply_workloads
"""
            result = bash(script)
            return log.read_text(), result

    def soak_want_line(self):
        source = (RELEASE / "qualify-sustained.sh").read_text()
        return re.search(r"^soak_want=\(.*\)$", source, re.M).group(0)

    SOAK = {"soak-writer": 1, "soak-redis": 1, "soak-redis-client": 1, "soak-spammer": 1, "soak-identity": 3,
            "soak-slo": 3, "frontend": 3, "backend": 1, "redis": 1, "loadgen": 1}

    def test_the_soaks_own_counts_are_unchanged(self):
        log, result = self.apply(self.SOAK, features=())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("event --phase configure --target workloads --verdict ok", log)
        log, result = self.apply(dict(self.SOAK, **{"soak-identity": 2}), features=())
        self.assertEqual(result.returncode, 7, log)

    def test_the_day_tier_still_waits_for_its_quiet_logger(self):
        log, result = self.apply(self.SOAK, features=(), tier="day")
        self.assertEqual(result.returncode, 7, log)
        log, result = self.apply(dict(self.SOAK, **{"soak-quiet": 1}), features=(), tier="day")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_a_feature_adds_its_own_count(self):
        log, result = self.apply(dict(self.SOAK, **{"soak-fixture": 2}))
        self.assertEqual(result.returncode, 7, log)
        self.assertIn("setup_fail soak workloads not running after 600 s", log)
        self.assertNotIn("applied", log.splitlines())

    def test_applied_runs_once_everything_is_running(self):
        log, result = self.apply(dict(self.SOAK, **{"soak-fixture": 3}))
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = log.splitlines()
        self.assertEqual(lines[0], "want")
        self.assertLess(lines.index("applied"), lines.index(next(line for line in lines if "--target workloads" in line)))

    def test_a_probation_feature_that_fails_applied_is_dropped_and_the_workloads_are_ready(self):
        extra = 'feature_fixture_applied() { echo "applied" >> "$FIXTURE_LOG"; return 1; }'
        log, result = self.apply(dict(self.SOAK, **{"soak-fixture": 3}), probation=("fixture",), extra=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = log.splitlines()
        self.assertNotIn("setup_fail", log)
        self.assertTrue(any(line.startswith("record_failure feature-fixture dropped at setup (applied)")
                            for line in lines), log)
        self.assertLess(lines.index("teardown"), lines.index(next(line for line in lines if "--target workloads" in line)))

    def test_a_failing_applied_hook_off_probation_still_stops_the_setup(self):
        extra = 'feature_fixture_applied() { return 1; }'
        log, result = self.apply(dict(self.SOAK, **{"soak-fixture": 3}), extra=extra)
        self.assertEqual(result.returncode, 7, log)
        self.assertIn("setup_fail feature fixture failed once the workloads were running", log)


class FeaturePlan(unittest.TestCase):
    """--plan prints the feature slots, and they owe what the checker requires."""

    def plan(self, tier, features=True, script="qualify-jobs-sustained.sh", arguments=(), env=None, status=0):
        with tempfile.TemporaryDirectory() as directory:
            release = release_tree(directory, features)
            result = subprocess.run([str(release / script), "--tier", tier, "--plan", *arguments],
                                    capture_output=True, text=True, timeout=60, env=dict(SOAK_ENV, **(env or {})))
            self.assertEqual(result.returncode, status, result.stderr)
            return result.stdout + result.stderr

    def planned_items(self, text):
        planned = {}
        for line in text.splitlines():
            words = line.split()
            if line.startswith("plan: cycle ") and words[3] == "feature":
                for item in words[5:]:
                    planned[item] = planned.get(item, 0) + 1
        return planned

    def test_the_plan_names_the_features_and_a_slot_for_each_cycle_hook(self):
        text = self.plan("fast")
        self.assertIn("plan: features another fixture\n", text)
        slots = [line for line in text.splitlines() if " feature " in line]
        # Six compressed cycles in the hour; only fixture has a cycle hook.
        self.assertEqual(slots, [f"plan: cycle {index} feature fixture {TICK}" for index in range(6)])

    def test_a_feature_slot_comes_after_the_cycles_special(self):
        lines = self.plan("fast").splitlines()
        self.assertLess(lines.index("plan: cycle 1 special graceful-stop"), lines.index(f"plan: cycle 1 feature fixture {TICK}"))

    def test_the_plan_owes_every_inventory_item_a_feature_requires(self):
        for tier in ("fast", "final"):
            with self.subTest(tier=tier):
                planned = self.planned_items(self.plan(tier))
                metadata = dict(tier=tier, node_faults=True, features=["another", "fixture"],
                                schedule="compressed" if tier == "fast" else "full", duration_target=3600)
                with feature_checks(FIXTURE / "soak_features"):
                    required = checker.required_execution(metadata)
                features = {item: need for item, need in required.items() if item.startswith("feature:")}
                self.assertEqual(features, {TICK: 8 if tier == "final" else 4})
                for item, need in features.items():
                    self.assertGreaterEqual(planned.get(item, 0), need, item)

    def test_a_skipped_feature_has_no_slots_and_the_plan_says_it_was_skipped(self):
        for script in ("qualify-jobs-sustained.sh", "qualify-sustained.sh"):
            for arguments, env in ((("--skip-features", "fixture"), None), ((), {"SOAK_SKIP_FEATURES": "fixture"})):
                with self.subTest(script=script, arguments=arguments, env=env):
                    text = self.plan("fast", script=script, arguments=arguments, env=env)
                    self.assertIn("plan: features another\n", text)
                    self.assertIn("plan: skipped features fixture (by request)", text)
                    self.assertNotIn(" feature fixture ", text)

    def test_the_option_wins_over_the_environment(self):
        text = self.plan("fast", arguments=("--skip-features", "another"), env={"SOAK_SKIP_FEATURES": "fixture"})
        self.assertIn("plan: features fixture\n", text)
        self.assertIn("plan: skipped features another (by request)", text)

    def test_skipping_an_unknown_feature_refuses_to_start(self):
        text = self.plan("fast", arguments=("--skip-features", "kitchn"), status=1)
        self.assertIn("kitchn", text)

    def test_a_final_with_skipped_features_says_it_cannot_pass(self):
        text = self.plan("final", arguments=("--skip-features", "fixture"))
        self.assertIn("plan: skipped features fixture (by request; a final tier with skipped features fails)", text)

    def test_the_day_tier_runs_no_features(self):
        text = self.plan("day")
        self.assertNotIn("feature", text)

    def test_features_only_add_lines_to_the_plan(self):
        for tier in ("fast", "final"):
            with self.subTest(tier=tier):
                without = self.plan(tier, features=False)
                self.assertNotIn("feature", without)
                with_features = [line for line in self.plan(tier).splitlines()
                                 if not line.startswith("plan: features ") and " feature " not in line]
                self.assertEqual(with_features, without.splitlines())


class FeatureChecks(unittest.TestCase):
    """A feature's findings, required items and gates reach the verdict and
    the record."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.evidence = Path(self.temp.name)
        checker.save_state(self.evidence, {"nodes": NODES})
        test_sustained_check.quiet_slo_samples(self.evidence)
        self.count = 0
        context = feature_checks(FIXTURE / "soak_features")
        self.modules = context.__enter__()
        self.addCleanup(context.__exit__, None, None, None)

    def metadata(self, **fields):
        # A custom run: nothing but the features decides its verdict.
        metadata = dict(schedule="compressed", started_at=NOW, finished_at=NOW + 1200,
                        duration_target=3600, cycles=6, features=["another", "fixture"],
                        soak_bun="not supplied: upgrade slots skipped")
        metadata.update(fields)
        (self.evidence / "metadata.json").write_text(json.dumps(metadata))

    def snapshot(self, fixture=None, kind="light"):
        self.count += 1
        directory = self.evidence / "snapshots" / str(self.count)
        directory.mkdir(parents=True)
        (directory / "meta.json").write_text(json.dumps({"ts": NOW + self.count, "kind": kind}))
        if fixture is not None:
            (directory / "fixture.txt").write_text(fixture)
        return directory

    def evaluate(self, directory):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            code = checker.evaluate(self.evidence, directory)
        return code, json.loads((directory / "verdict.json").read_text()), output.getvalue()

    def render(self):
        self.count += 1
        record = self.evidence / f"out-{self.count}" / "record.md"
        with contextlib.redirect_stdout(io.StringIO()):
            code = checker.render(self.evidence, record)
        return code, record.read_text()

    def test_a_features_failing_finding_fails_the_check(self):
        self.metadata()
        code, verdict, output = self.evaluate(self.snapshot("torn"))
        self.assertEqual(code, 1)
        failing = [item for item in verdict["findings"] if item["severity"] == "fail"]
        self.assertEqual([(item["check"], item["feature"]) for item in failing], [("fixture", "fixture")])
        self.assertIn("fail: fixture rb-a-1: fixture.txt says 'torn'", output)

    def test_inside_a_fault_window_the_feature_decides(self):
        self.metadata()
        checker.save_state(self.evidence, {"nodes": NODES, "window": "power-off"})
        code, verdict, _ = self.evaluate(self.snapshot("torn"))
        self.assertEqual(code, 0)
        self.assertEqual([item["severity"] for item in verdict["findings"] if item["check"] == "fixture"], ["info"])

    def test_each_feature_keeps_its_own_state(self):
        self.metadata()
        for _ in range(3):
            self.evaluate(self.snapshot("ok"))
        self.assertEqual(checker.load_state(self.evidence)["features"], {"fixture": {"reads": 3}})

    def test_a_feature_the_run_did_not_list_is_not_checked(self):
        self.metadata(features=["another"])
        code, verdict, _ = self.evaluate(self.snapshot("torn"))
        self.assertEqual(code, 0)
        self.assertNotIn("fixture", [item["check"] for item in verdict["findings"]])

    def test_a_feature_check_that_raises_fails_the_check_instead_of_the_checker(self):
        self.metadata()
        self.modules["fixture"].findings = lambda *arguments: 1 / 0
        self.addCleanup(checker.forget_feature_modules)
        code, verdict, _ = self.evaluate(self.snapshot("ok"))
        self.assertEqual(code, 1)
        failing = [item for item in verdict["findings"] if item["severity"] == "fail"]
        self.assertEqual(failing[0]["check"], "feature:fixture")
        self.assertIn("ZeroDivisionError", failing[0]["detail"])

    def test_the_gates_land_in_the_feature_coverage_section_and_the_verdict(self):
        self.metadata()
        self.evaluate(self.snapshot("ok"))
        self.evaluate(self.snapshot("ok"))
        code, text = self.render()
        self.assertEqual(code, 0, text)
        self.assertTrue(text.startswith("# Sustained soak (V02): PASS"), text[:200])
        self.assertIn("## Feature coverage (gated)", text)
        self.assertIn("| Feature | Check | Observed | Required | Verdict |", text)
        self.assertIn("| Fixture | fixture.txt read at every check | 2 | ≥ 2 | PASS |", text)
        self.assertNotIn("| Fixture | fixture.txt read at every check | 2 | ≥ 2 | FAIL |", text)

    def test_a_failing_gate_fails_the_run(self):
        self.metadata()
        self.evaluate(self.snapshot("ok"))
        code, text = self.render()
        self.assertEqual(code, 1)
        self.assertTrue(text.startswith("# Sustained soak (V02): FAIL"), text[:200])
        self.assertIn("| Fixture | fixture.txt read at every check | 1 | ≥ 2 | FAIL |", text)

    def test_on_probation_a_failure_is_recorded_and_fails_nothing(self):
        self.metadata()
        self.modules["fixture"].PROBATION = True
        self.addCleanup(checker.forget_feature_modules)
        code, verdict, output = self.evaluate(self.snapshot("torn"))
        self.assertEqual(code, 0)
        self.assertEqual([(item["severity"], item["detail"]) for item in verdict["findings"] if item["check"] == "fixture"],
                         [("warn", "probation: fixture.txt says 'torn'")])
        code, text = self.render()
        self.assertIn("| Fixture | fixture.txt read at every check | 1 | ≥ 2 | FAIL (probation) |", text)
        self.assertIn("- fixture (probation): `fixture` on rb-a-1 failed 1 time", text)
        self.assertEqual(code, 0, text)

    def test_a_final_owes_the_features_inventory_items(self):
        self.metadata(tier="final", schedule="full", duration_target=8 * 3600)
        required = checker.required_execution(json.loads((self.evidence / "metadata.json").read_text()))
        self.assertEqual(required[TICK], 8)
        for index in range(5):
            checker.append_event(self.evidence, ts=NOW + index, phase=TICK, verdict="ok")
        checker.append_event(self.evidence, ts=NOW + 6, phase=TICK, verdict="fail")
        _, text = self.render()
        self.assertIn(f"| {TICK} | 8 | 5 | MISSING |", text)
        self.assertIn(f"missing from the execution inventory: ", text)
        self.assertIn(TICK, text[text.index("missing from the execution inventory"):])

    def test_a_probation_features_missing_items_do_not_hold_up_a_final(self):
        self.metadata(tier="final", schedule="full", duration_target=8 * 3600)
        self.modules["fixture"].PROBATION = True
        self.addCleanup(checker.forget_feature_modules)
        _, text = self.render()
        self.assertIn(f"| {TICK} | 8 | 0 | MISSING (probation) |", text)
        line = next((line for line in text.splitlines() if "missing from the execution inventory" in line), "")
        self.assertNotIn(TICK, line)

    DROPPED = {"fixture": {"stage": "applied", "reason": "feature fixture failed once the workloads were running"}}

    def test_a_dropped_features_findings_are_not_evaluated(self):
        self.metadata(dropped_features=self.DROPPED)
        code, verdict, _ = self.evaluate(self.snapshot("torn"))
        self.assertEqual(code, 0)
        self.assertNotIn("fixture", [item["check"] for item in verdict["findings"]])
        self.assertNotIn("fixture", checker.load_state(self.evidence).get("features", {}))

    def test_a_dropped_feature_has_one_gate_row_saying_why_and_it_fails_nothing(self):
        self.metadata(dropped_features=self.DROPPED)
        code, text = self.render()
        self.assertIn("| fixture | setup (applied) | feature dropped at setup: feature fixture failed once the "
                      "workloads were running | set up | FAIL (probation) |", text)
        self.assertNotIn("fixture.txt read at every check", text)
        self.assertIn("- fixture (probation): dropped at setup (applied): feature fixture failed once the "
                      "workloads were running", text)
        self.assertEqual(code, 0, text)
        self.assertTrue(text.startswith("# Sustained soak (V02): PASS"), text[:200])

    def test_a_dropped_features_items_are_missing_on_probation_in_a_final(self):
        self.metadata(tier="final", schedule="full", duration_target=8 * 3600, dropped_features=self.DROPPED)
        _, text = self.render()
        self.assertIn(f"| {TICK} | 8 | 0 | MISSING (probation) |", text)
        line = next((line for line in text.splitlines() if "missing from the execution inventory" in line), "")
        self.assertNotIn(TICK, line)

    def test_a_dropped_features_setup_failure_is_a_probation_failure_in_the_record(self):
        self.metadata(dropped_features=self.DROPPED)
        failure = self.evidence / "failures" / "1"
        failure.mkdir(parents=True)
        (failure / "summary.json").write_text(json.dumps(dict(
            ts=NOW + 5, check="feature-fixture", detail="dropped at setup (applied): the rollout failed", slot="",
            snapshot="", **{"class": "probation"}, cause="open", action="recorded on probation",
            disposition="probation")))
        code, text = self.render()
        self.assertIn("| feature-fixture | dropped at setup (applied): the rollout failed | probation |", text)
        self.assertIn("a soak feature's on probation", text)
        self.assertEqual(code, 0, text)

    def test_a_skipped_feature_is_missing_skipped_and_named_in_the_feature_section(self):
        self.metadata(features=["another"], skipped_features=["fixture"])
        code, text = self.render()
        self.assertEqual(code, 0, text)
        self.assertTrue(text.startswith("# Sustained soak (V02): PASS"), text[:200])
        self.assertIn("| feature:fixture | 1 | 0 | MISSING (skipped) |", text)
        section = text[text.index("## Feature coverage (gated)"):]
        self.assertIn("- Skipped by request: fixture.", section)

    def test_the_feature_section_names_skipped_features_when_none_ran(self):
        self.metadata(features=[], skipped_features=["fixture", "another"])
        _, text = self.render()
        self.assertIn("## Feature coverage (gated)", text)
        self.assertIn("- Skipped by request: another, fixture.", text)

    def test_a_final_with_a_skipped_feature_fails(self):
        self.metadata(tier="final", schedule="full", duration_target=8 * 3600, features=["another"],
                      skipped_features=["fixture"])
        code, text = self.render()
        self.assertEqual(code, 1, text)
        self.assertTrue(text.startswith("# Sustained soak (V02): FAIL"), text[:200])
        self.assertIn("| feature:fixture | 1 | 0 | MISSING (skipped) |", text)
        line = next(line for line in text.splitlines() if "missing from the execution inventory" in line)
        self.assertIn("feature:fixture", line)

    def test_no_features_leave_the_record_as_it_was(self):
        self.metadata(features=[])
        self.evaluate(self.snapshot("torn"))
        _, without = self.render()
        self.assertNotIn("Feature coverage", without)
        self.assertNotIn("feature:", without)
        with feature_checks("/nonexistent/soak_features"):
            self.metadata()
            _, nothing_loaded = self.render()
        self.assertEqual(without, nothing_loaded)


class StagedSteps(unittest.TestCase):
    """qualify-staged-install.sh sources staged/NN-NAME.sh in order after the
    burger step, and each feature step lands in the record."""

    bodies = shell_functions("qualify-staged-install.sh")

    def run_steps(self, verdict="PASS", probation="false", steps=FIXTURE / "staged"):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log"
            log.touch()
            relish = Path(directory) / "relish"
            relish.write_text("#!/bin/sh\necho relish-fake\n")
            relish.chmod(0o755)
            script = f"""set -euo pipefail
FIXTURE_LOG={log}; FIXTURE_VERDICT={verdict}; FIXTURE_PROBATION={probation}
evidence={directory}; relish={relish}; staged_steps_dir={steps}
tour_rows=; feature_rows=; stage=; agent=false; result=PASS; record={directory}/record.md
base_url=https://example.invalid; bootstrap=install.sh; install_seconds=1; teardown=kept; setup_args=()
fail() {{ printf 'qualify: %s\\n' "$*" >&2; exit 1; }}
{define(self.bodies, "step", "feature_check", "staged_step_files", "run_staged_steps", "host_details",
        "write_record")}
run_staged_steps
write_record
"""
            result = bash(script)
            record = (Path(directory) / "record.md").read_text() if (Path(directory) / "record.md").exists() else ""
            return log.read_text(), record, result

    def test_numbered_steps_run_in_name_order_and_nothing_else_runs(self):
        log, _, result = self.run_steps()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(log.splitlines(), ["10-first", "50-fixture", "50-fixture after"])

    def test_each_step_adds_tour_rows_and_feature_rows(self):
        _, record, result = self.run_steps()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("| `relish --version` |", record)
        self.assertIn("## Feature steps\n\n| Feature | Check | PASS or FAIL |\n|---|---|---|\n"
                      "| First | relish answers | PASS |\n| Fixture | the fixture check | PASS |\n", record)

    def test_a_failed_feature_check_fails_the_staged_install(self):
        log, _, result = self.run_steps(verdict="FAIL")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Fixture: the fixture check: a detail", result.stderr)
        self.assertNotIn("50-fixture after", log)

    def test_on_probation_a_failed_check_is_recorded_and_the_install_goes_on(self):
        log, record, result = self.run_steps(verdict="FAIL", probation="true")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("50-fixture after", log)
        self.assertIn("| Fixture | the fixture check | FAIL (probation) |", record)

    def test_no_steps_leave_the_record_as_it_was(self):
        _, record, result = self.run_steps(steps="/nonexistent/staged")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("Feature steps", record)

    def test_the_steps_run_after_the_burger_and_before_the_install_passes(self):
        source = (RELEASE / "qualify-staged-install.sh").read_text()
        main = source[source.index("stage='a whole burger through the ingress'"):]
        self.assertLess(main.index('step "remove the demo app\'s $app" delete "$app"'), main.index("run_staged_steps"))
        self.assertLess(main.index("run_staged_steps"), main.index("result=PASS"))


if __name__ == "__main__":
    unittest.main()


class FixtureMemoryFloor(unittest.TestCase):
    """Every app a soak lane applies must pass `relish apply`'s validation:
    a memory limit below the 16 MiB `runc init` needs is refused
    (src/config/validate.rs). The resilience lane's 8 MiB fixture was, and the
    0.4.2 gate's V02 fast tier dropped the lane at setup (30 December 2026)."""

    FLOOR = 16 * 1024 * 1024
    UNITS = {"Ki": 1024, "Mi": 1024 ** 2, "Gi": 1024 ** 3}

    def limit_bytes(self, value):
        limit = value.split("-")[-1]
        number = re.fullmatch(r"(\d+)(Ki|Mi|Gi)", limit)
        self.assertIsNotNone(number, f"unreadable memory {value!r}")
        return int(number.group(1)) * self.UNITS[number.group(2)]

    def test_every_soak_fixture_asks_for_at_least_the_memory_a_container_needs(self):
        sustained = Path(__file__).resolve().parent / "sustained"
        found = 0
        for script in sorted(sustained.rglob("*.sh")):
            for line in script.read_text().splitlines():
                match = re.match(r'\s*memory = "([^"]+)"', line)
                if not match:
                    continue
                found += 1
                self.assertGreaterEqual(self.limit_bytes(match.group(1)), self.FLOOR,
                                        f"{script.name}: memory = {match.group(1)!r}")
        self.assertGreater(found, 0, "no fixture memory lines found: the scan is broken")
