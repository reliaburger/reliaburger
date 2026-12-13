"""The soak kitchen (the soak coverage plan's chunk A1): its workloads, its
hooks and its checks, without a cluster.

sustained/features/kitchen.toml declares soak-kitchen and soak-pantry from
one template; sustained/features/kitchen.sh rolls them and collects what
soak_features/kitchen.py checks."""
import contextlib
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
import tomllib
import unittest

import sustained_check as checker
import test_sustained_check

RELEASE = Path(__file__).resolve().parent
FEATURES = RELEASE / "sustained" / "features"
TOML = FEATURES / "kitchen.toml"
HOOKS = FEATURES / "kitchen.sh"
NOW = 1_790_000_000
NODES = ["rb-a-1", "rb-a-2", "rb-a-3"]
SOAK_ENV = dict(os.environ, RELIABURGER_SOAK_CAFFEINATED="1")


def kitchen_module():
    return checker.feature_modules()["kitchen"]


kitchen = kitchen_module()


def expanded(generation=3):
    """The template's body at GENERATION, as kitchen.sh's use expands it."""
    template = tomllib.loads(TOML.read_text())["template"]["soak-kitchen"]
    return tomllib.loads(template["body"].replace("${generation}", str(generation)))


def probe(nonce="aaaa1111", generation=3, helper="bbbb2222", token="kitchen-rb-a-1-0123", **fields):
    values = dict(nonce=nonce, generation=generation, capeff="00000000a80485fb", somaxconn="1234", fuse="char",
                  helper=helper, helper_last=f"{NOW - 3} {helper}", token=token, now=NOW)
    values.update(fields)
    return "".join(f"{key}={value}\n" for key, value in values.items())


def node_report(kitchen_lines=(), pantry_lines=(), now=NOW, bun_pid=100, token="kitchen-rb-a-1-0123",
                heartbeat=None):
    heartbeat = f"{now - 2} aaaa1111" if heartbeat is None else heartbeat
    return (f"now={now}\nbun_pid={bun_pid}\ntoken={token}\nheartbeat={heartbeat}\n@@ kitchen.log\n"
            + "".join(line + "\n" for line in kitchen_lines) + "@@ pantry.log\n"
            + "".join(line + "\n" for line in pantry_lines))


def clean_stop(nonce, at):
    return [f"{at} PRESTOP {nonce}", f"{at} SIGNAL {nonce} USR1", f"{at + 2} EXIT {nonce}"]


class Snapshots(unittest.TestCase):
    """Snapshots on disk, fed to the module one at a time with its own state."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.state = {}
        self.count = 0

    def check(self, files, fault_window=False, now=NOW):
        self.count += 1
        directory = Path(self.temp.name) / str(self.count)
        directory.mkdir()
        for name, text in files.items():
            (directory / name).write_text(text if isinstance(text, str) else json.dumps(text))
        return kitchen.findings(self.state, directory, now, fault_window)

    def failing(self, found):
        return [(item["check"], item["target"]) for item in found if item["severity"] == "fail"]


class Workloads(unittest.TestCase):
    """kitchen.toml: one template, two apps, every feature the rows need."""

    def test_the_file_declares_a_template_and_no_use(self):
        config = tomllib.loads(TOML.read_text())
        self.assertEqual(set(config), {"template"})
        self.assertEqual(config["template"]["soak-kitchen"]["params"], {"generation": "int"})

    def test_the_template_expands_to_the_kitchen_and_the_pantry(self):
        apps = expanded(7)["app"]
        self.assertEqual(set(apps), {"soak-kitchen", "soak-pantry"})
        for app in apps.values():
            self.assertEqual(app["replicas"], "*")
            self.assertEqual(app["env"], {"SOAK_KITCHEN_GENERATION": "7"})
            self.assertIn("@sha256:", app["image"])
            self.assertEqual(app["volumes"], [{"path": "/kitchen", "source": "/srv/soak-kitchen"}])

    def test_the_kitchen_asks_for_a_sidecar_stop_hooks_and_knobs(self):
        app = expanded()["app"]["soak-kitchen"]
        self.assertEqual([sidecar["name"] for sidecar in app["sidecar"]], ["helper"])
        self.assertEqual((app["stop_signal"], app["stop_grace"], app["pre_stop_timeout"]), ("SIGUSR1", "10s", "5s"))
        self.assertEqual(kitchen.STOP_SIGNAL, app["stop_signal"].removeprefix("SIG"))
        self.assertEqual(app["runtime"], {"capabilities": ["IPC_OWNER"], "sysctls": {"net.core.somaxconn": "1234"},
                                          "devices": [{"path": "/dev/fuse", "permissions": "rw"}]})

    def test_the_pantry_has_an_init_container(self):
        self.assertEqual(len(expanded()["app"]["soak-pantry"]["init"]), 1)

    def test_every_image_container_has_the_16_mib_memory_limit_runc_needs(self):
        app = expanded()["app"]
        for name, memory in (("soak-kitchen", app["soak-kitchen"]["memory"]),
                             ("helper", app["soak-kitchen"]["sidecar"][0]["memory"]),
                             ("soak-pantry", app["soak-pantry"]["memory"])):
            limit = int(memory.split("-")[1].removesuffix("Mi"))
            self.assertGreaterEqual(limit, 16, name)

    def test_the_cores_applies_carry_the_template_alone(self):
        # The core's applies must never roll the kitchen (no use, and no
        # SOAK_GENERATION for it to substitute): only its own slot does.
        with tempfile.TemporaryDirectory() as directory:
            script = f"""set -euo pipefail
evidence={directory}; features_dir={FEATURES}; soak_features=(kitchen)
workloads_template={RELEASE / "sustained" / "soak-workloads.toml"}; tier=fast; generation=5; slo_generation=2
. "{RELEASE / "sustained" / "feature-layer.sh"}"
jobs_applied() {{ return 1; }}
{test_soak_feature_layer_define("soak_workloads", "write_workloads")}
write_workloads
"""
            result = subprocess.run(["bash", "-c", script], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            workloads = (Path(directory) / "workloads.toml").read_text()
            policies = (Path(directory) / "policies.toml").read_text()
        self.assertIn("[template.soak-kitchen]", workloads)
        self.assertNotRegex(workloads, r"(?m)^\[use\.")
        self.assertNotIn("template", policies)
        self.assertNotIn("SOAK_GENERATION =", TOML.read_text())
        tomllib.loads(workloads)


def test_soak_feature_layer_define(*names):
    import test_soak_feature_layer
    return test_soak_feature_layer.define(test_soak_feature_layer.shell_functions("qualify-sustained.sh"), *names)


class JournalContract(unittest.TestCase):
    """The apps' own shell writes the journal lines the checker parses: run
    kitchen.toml's commands under the host's sh, with the paths moved into a
    temporary directory."""

    def localise(self, text, directory):
        uuid = directory / "uuid"
        if not uuid.exists():
            uuid.write_text("0123abcd-0000-0000-0000-000000000000\n")
        # Swap each path for a placeholder first and fill them in last: on
        # Linux the test directory is itself under /tmp, so rewriting /tmp/
        # after inserting a path under it would rewrite that path too.
        swaps = [
            ("/proc/sys/kernel/random/uuid", "\0UUID\0", str(uuid)),
            ("/tmp/", "\0TMP\0", f"{directory}/tmp-"),
            ("/kitchen/", "\0KITCHEN\0", f"{directory}/"),
        ]
        for original, placeholder, _ in swaps:
            text = text.replace(original, placeholder)
        for _, placeholder, replacement in swaps:
            text = text.replace(placeholder, replacement)
        return text

    def test_a_stop_journals_prestop_then_the_signal_then_exit(self):
        app = expanded(4)["app"]["soak-kitchen"]
        with tempfile.TemporaryDirectory() as name:
            directory = Path(name)
            command = self.localise(app["command"][2], directory)
            pre_stop = self.localise(app["pre_stop"][2], directory)
            environment = dict(os.environ, SOAK_KITCHEN_GENERATION="4")
            process = subprocess.Popen(["/bin/sh", "-c", command], env=environment)
            self.addCleanup(process.kill)
            journal = directory / "kitchen.log"
            # The heartbeat comes after the traps are set.
            deadline = time.monotonic() + 10
            while not (directory / "heartbeat").exists() and time.monotonic() < deadline:
                time.sleep(0.1)
            subprocess.run(["/bin/sh", "-c", pre_stop], check=True)
            process.send_signal(signal.SIGUSR1)
            self.assertEqual(process.wait(timeout=15), 0)
            lines = journal.read_text().splitlines()
            heartbeat = (directory / "heartbeat").read_text().split()
        starts, marks = kitchen.journal(lines)
        self.assertEqual([(start["nonce"], start["generation"]) for start in starts], [("0123abcd", 4)])
        self.assertIsNone(kitchen.stop_problem(marks["0123abcd"]), lines)
        self.assertEqual(heartbeat[1], "0123abcd")

    def test_the_pantry_journals_the_init_line_it_found(self):
        app = expanded(6)["app"]["soak-pantry"]
        with tempfile.TemporaryDirectory() as name:
            directory = Path(name)
            environment = dict(os.environ, SOAK_KITCHEN_GENERATION="6")
            subprocess.run(["/bin/sh", "-c", self.localise(app["init"][0]["command"][2], directory)],
                           env=environment, check=True)
            process = subprocess.Popen(["/bin/sh", "-c", self.localise(app["command"][2], directory)],
                                       env=environment)
            self.addCleanup(process.kill)
            journal = directory / "pantry.log"
            deadline = time.monotonic() + 10
            while not journal.exists() and time.monotonic() < deadline:
                time.sleep(0.1)
            time.sleep(0.5)  # the TERM trap comes just after the line
            process.terminate()
            self.assertEqual(process.wait(timeout=10), 0)
            lines = journal.read_text().splitlines()
        starts, _ = kitchen.journal(lines)
        self.assertEqual(len(starts), 1, lines)
        self.assertEqual((starts[0]["generation"], starts[0]["init_generation"]), (6, 6))
        self.assertLessEqual(starts[0]["init_at"], starts[0]["at"])


class Stops(Snapshots):
    """Every instance a roll replaced got pre_stop, then SIGUSR1, then its grace."""

    def journal(self, old_stop, now=NOW):
        lines = [f"{NOW - 600} START aaaa1111 gen=1", f"{NOW - 120} START bbbb2222 gen=2", *old_stop]
        return self.check({"kitchen-node-rb-a-1.txt": node_report(lines, now=now)})

    def test_a_clean_stop_counts(self):
        self.assertEqual(self.failing(self.journal(clean_stop("aaaa1111", NOW - 115))), [])
        self.assertEqual(self.state["stops_ok"], 1)

    def test_a_stop_is_judged_once(self):
        for _ in range(3):
            self.journal(clean_stop("aaaa1111", NOW - 115))
        self.assertEqual(self.state["stops_ok"], 1)

    def test_a_stop_still_in_its_grace_waits_for_the_next_check(self):
        self.assertEqual(self.journal([], now=NOW - 100), [])
        self.assertNotIn("stops_ok", self.state)

    def test_each_way_a_stop_goes_wrong_fails(self):
        cases = {
            "no PRESTOP": [f"{NOW - 115} SIGNAL aaaa1111 USR1", f"{NOW - 113} EXIT aaaa1111"],
            "no SIGNAL": [f"{NOW - 115} PRESTOP aaaa1111"],
            "got SIGTERM": [f"{NOW - 115} PRESTOP aaaa1111", f"{NOW - 115} SIGNAL aaaa1111 TERM"],
            "no EXIT": [f"{NOW - 115} PRESTOP aaaa1111", f"{NOW - 115} SIGNAL aaaa1111 USR1"],
            "came before pre_stop": [f"{NOW - 110} PRESTOP aaaa1111", f"{NOW - 115} SIGNAL aaaa1111 USR1",
                                     f"{NOW - 113} EXIT aaaa1111"],
        }
        for problem, lines in cases.items():
            with self.subTest(problem=problem):
                self.state = {}
                found = self.journal(lines)
                self.assertEqual(self.failing(found), [("kitchen-stop", "rb-a-1")])
                self.assertIn(problem, found[0]["detail"])
                self.assertEqual(self.state["stops_missing"], 1)

    def test_a_restart_at_the_same_generation_is_not_a_roll(self):
        # A power-off kills the instance without a stop; its replacement runs
        # the same generation.
        lines = [f"{NOW - 600} START aaaa1111 gen=1", f"{NOW - 300} START cccc3333 gen=1"]
        self.assertEqual(self.check({"kitchen-node-rb-a-1.txt": node_report(lines)}), [])
        self.assertNotIn("stops_missing", self.state)


class Inits(Snapshots):
    """Every soak-pantry start of a new generation read its own init's line."""

    def pantry(self, *lines):
        return self.check({"kitchen-node-rb-a-1.txt": node_report(pantry_lines=lines)})

    def test_each_generations_start_reads_its_init(self):
        found = self.pantry(f"{NOW - 600} START aaaa1111 gen=1 init=1 {NOW - 601}",
                            f"{NOW - 100} START bbbb2222 gen=2 init=2 {NOW - 102}")
        self.assertEqual(self.failing(found), [])
        self.assertEqual(self.state["inits_ok"], 2)

    def test_a_start_that_found_no_init_or_an_old_one_fails(self):
        cases = {"found no init line": "init=none",
                 "read generation 1's init line": f"init=1 {NOW - 601}",
                 "older than the start before it": f"init=2 {NOW - 700}",
                 "written after it started": f"init=2 {NOW - 50}"}
        for problem, init in cases.items():
            with self.subTest(problem=problem):
                self.state = {}
                found = self.pantry(f"{NOW - 600} START aaaa1111 gen=1 init=1 {NOW - 601}",
                                    f"{NOW - 100} START bbbb2222 gen=2 {init}")
                self.assertEqual(self.failing(found), [("kitchen-init", "rb-a-1")])
                self.assertIn(problem, found[0]["detail"])

    def test_a_restart_is_counted_not_judged(self):
        found = self.pantry(f"{NOW - 600} START aaaa1111 gen=1 init=1 {NOW - 601}",
                            f"{NOW - 100} START cccc3333 gen=1 init=1 {NOW - 601}")
        self.assertEqual(self.failing(found), [])
        self.assertEqual((self.state["inits_ok"], self.state["init_restarts"]), (1, 1))
        self.assertNotIn("init_reruns", self.state)


class Probes(Snapshots):
    """Each instance's knobs, sidecar, generation and host path."""

    def probe(self, text, node="rb-a-1", fault_window=False, **report):
        # The heartbeat moves on at every check unless a test says otherwise.
        report.setdefault("heartbeat", f"{NOW - 10 + self.count} aaaa1111")
        return self.check({f"kitchen-probe-{node}.txt": text,
                           f"kitchen-node-{node}.txt": node_report(**report)}, fault_window)

    def test_a_healthy_instance_passes_every_check(self):
        self.assertEqual(self.failing(self.probe(probe())), [])
        for key in ("knob_reads", "sidecar_reads", "host_path_reads"):
            self.assertEqual(self.state[key], 1, key)

    def test_a_missing_knob_fails_even_inside_a_fault_window(self):
        for fields, words in ((dict(capeff="00000000a80425fb"), "CAP_IPC_OWNER"),
                              (dict(somaxconn="4096"), "somaxconn"), (dict(fuse="missing"), "/dev/fuse")):
            with self.subTest(words=words):
                self.state = {}
                found = self.probe(probe(**fields), fault_window=True)
                self.assertEqual(self.failing(found), [("kitchen-knobs", "rb-a-1")])
                self.assertIn(words, found[0]["detail"])

    def test_a_restart_at_the_same_generation_is_a_restart_read(self):
        self.probe(probe())
        self.probe(probe(nonce="cccc3333"))
        self.probe(probe(nonce="dddd4444", generation=4))
        self.assertEqual(self.state["knob_restart_reads"], 1)

    def test_an_unanswered_probe_fails_outside_a_window_only(self):
        found = self.probe("error: no instance\nprobe_error=exit 1\n", fault_window=True)
        self.assertEqual([item["severity"] for item in found if item["check"] == "kitchen-probe"], ["info"])
        found = self.probe("probe_error=exit 1\n")
        self.assertEqual(self.failing(found), [("kitchen-probe", "rb-a-1")])
        self.assertEqual(self.state["probe_misses"], 1)

    def test_a_bun_restart_under_a_running_app_and_sidecar_is_an_adoption(self):
        self.probe(probe(), bun_pid=100)
        self.assertEqual(self.failing(self.probe(probe(), bun_pid=200)), [])
        self.assertEqual(self.state["sidecar_adoptions"], 1)

    def test_a_sidecar_restarted_beside_its_running_app_fails(self):
        self.probe(probe(), bun_pid=100)
        found = self.probe(probe(helper="eeee5555"), bun_pid=200)
        self.assertEqual(self.failing(found), [("kitchen-sidecar", "rb-a-1")])
        self.assertEqual(self.state["sidecar_restarts"], 1)
        self.assertNotIn("sidecar_adoptions", self.state)

    def test_a_new_sidecar_with_a_new_app_is_fine(self):
        self.probe(probe())
        self.assertEqual(self.failing(self.probe(probe(nonce="cccc3333", helper="eeee5555"))), [])

    def test_a_silent_sidecar_fails_outside_a_window_only(self):
        found = self.probe(probe(helper="", helper_last=f"{NOW} fail"), fault_window=True)
        self.assertEqual(self.failing(found), [])
        found = self.probe(probe(helper="", helper_last=f"{NOW} fail"))
        self.assertEqual(self.failing(found), [("kitchen-sidecar", "rb-a-1")])
        found = self.probe(probe(helper_last=f"{NOW - 300} bbbb2222"))
        self.assertEqual(self.failing(found), [("kitchen-sidecar", "rb-a-1")])

    def test_an_unreadable_fetch_time_is_a_silent_sidecar_not_a_crash(self):
        found = self.probe(probe(helper_last="soon bbbb2222"))
        self.assertEqual(self.failing(found), [("kitchen-sidecar", "rb-a-1")])

    def test_an_instance_reading_another_nodes_token_fails(self):
        found = self.probe(probe(token="kitchen-rb-a-2-9999"))
        self.assertEqual(self.failing(found), [("kitchen-host-path", "rb-a-1")])
        found = self.probe(probe(token="kitchen-rb-a-1-9999"))
        self.assertEqual(self.failing(found), [("kitchen-host-path", "rb-a-1")])
        self.assertEqual(self.state["host_path_wrong"], 2)

    def test_a_heartbeat_must_be_fresh_and_moving(self):
        self.assertEqual(self.failing(self.probe(probe(), heartbeat=f"{NOW - 60} aaaa1111")),
                         [("kitchen-host-path", "rb-a-1")])
        self.assertEqual(self.failing(self.probe(probe(), heartbeat=f"{NOW - 5} aaaa1111")), [])
        self.assertEqual(self.failing(self.probe(probe(), heartbeat=f"{NOW - 5} aaaa1111")),
                         [("kitchen-host-path", "rb-a-1")])
        self.assertEqual(self.failing(self.probe(probe(), fault_window=True, heartbeat="")), [])
        self.assertEqual(self.state["heartbeat_stale"], 2)


class Templates(Snapshots):
    """Every apply of the use succeeded, and every instance runs its generation."""

    rolls = (f"{NOW - 900} apply gen=1 ok 40 setup: every node started it\n"
             f"{NOW - 800} apply gen=1 ok 1 setup: every node started it\n"
             f"{NOW - 200} apply gen=2 ok 35 cycle 0: every node started it\n")

    def test_every_apply_counts_once(self):
        for _ in range(2):
            found = self.check({"kitchen-rolls.txt": self.rolls,
                                "kitchen-probe-rb-a-1.txt": probe(generation=2)})
            self.assertEqual(self.failing(found), [])
        self.assertEqual(self.state["applies_ok"], 3)

    def test_a_failed_roll_fails_once(self):
        rolls = self.rolls + f"{NOW - 100} apply gen=3 fail 300 cycle 1: not started everywhere within 300 s\n"
        found = self.check({"kitchen-rolls.txt": rolls})
        self.assertEqual(self.failing(found), [("kitchen-roll", None)])
        self.assertIn("generation 3", found[0]["detail"])
        self.assertEqual(self.failing(self.check({"kitchen-rolls.txt": rolls})), [])

    def test_an_instance_on_an_older_generation_is_stale(self):
        found = self.check({"kitchen-rolls.txt": self.rolls, "kitchen-probe-rb-a-1.txt": probe(generation=1)})
        self.assertEqual(self.failing(found), [("kitchen-template", "rb-a-1")])


class Status(Snapshots):
    """`relish apps --instances` shows helper running, its count steady."""

    def status(self, helper, app_restarts=0, fault_window=False):
        instance = dict(node="rb-a-1", id="default__soak-kitchen-0", app_name="soak-kitchen", state="running",
                        restart_count=app_restarts)
        if helper is not None:
            instance["sidecars"] = [helper]
        return self.check({"kitchen-rolls.txt": "", "status.json": [instance]}, fault_window)

    def helper(self, state="running", restarts=0):
        return dict(name="helper", id="default__soak-kitchen-0__sidecar-helper", state=state, restart_count=restarts)

    def test_a_missing_or_stopped_helper_fails_outside_a_window(self):
        self.assertEqual(self.failing(self.status(None)), [("kitchen-sidecar", "rb-a-1")])
        self.assertEqual(self.failing(self.status(self.helper("backoff"))), [("kitchen-sidecar", "rb-a-1")])
        self.assertEqual(self.failing(self.status(None, fault_window=True)), [])

    def test_a_helper_count_that_rises_on_its_own_fails(self):
        self.status(self.helper())
        self.assertEqual(self.failing(self.status(self.helper(restarts=1))), [("kitchen-sidecar", "rb-a-1")])

    def test_a_helper_count_that_rises_with_its_app_is_fine(self):
        self.status(self.helper())
        self.assertEqual(self.failing(self.status(self.helper(restarts=1), app_restarts=1)), [])


class Gates(unittest.TestCase):
    """The feature coverage rows and the inventory item."""

    def full(self, owed):
        return dict(sidecar_reads=40, sidecar_adoptions=max(owed // 2, 1), stops_ok=3 * owed // 2, knob_reads=3 * owed,
                    knob_restart_reads=1, applies_ok=owed, inits_ok=3 * owed // 2, host_path_reads=3 * owed)

    def test_a_final_owes_a_roll_a_cycle(self):
        self.assertEqual(kitchen.required(dict(tier="final")), {"feature:kitchen:roll": 8})
        self.assertEqual(kitchen.required(dict(tier="fast", schedule="compressed")), {"feature:kitchen:roll": 4})
        self.assertEqual(kitchen.required(dict(tier="custom", schedule="full", duration_target=7200)),
                         {"feature:kitchen:roll": 2})

    def test_every_row_passes_on_enough_clean_evidence(self):
        for metadata, owed in ((dict(tier="final"), 8), (dict(schedule="compressed"), 4)):
            rows = kitchen.gates(self.full(owed), metadata, 3600)
            self.assertEqual([row["feature"] for row in rows],
                             ["Sidecars", "Stop signals and pre-stop", "Runtime knobs", "Templates", "Init containers",
                              "Host-path volumes"])
            self.assertEqual({row["verdict"] for row in rows}, {"PASS"}, rows)

    def test_one_failure_or_too_little_evidence_fails_its_row(self):
        cases = {"Sidecars": ("sidecar_restarts", 1), "Stop signals and pre-stop": ("stops_missing", 1),
                 "Runtime knobs": ("knob_restart_reads", 0), "Templates": ("applies_failed", 1),
                 "Init containers": ("inits_ok", 0), "Host-path volumes": ("heartbeat_stale", 1)}
        for feature, (key, value) in cases.items():
            with self.subTest(feature=feature):
                state = dict(self.full(8), **{key: value})
                verdicts = {row["feature"]: row["verdict"] for row in kitchen.gates(state, dict(tier="final"), 0)}
                self.assertEqual([name for name, verdict in verdicts.items() if verdict == "FAIL"], [feature])

    def test_nothing_seen_fails_every_row(self):
        self.assertEqual({row["verdict"] for row in kitchen.gates({}, dict(tier="final"), 0)}, {"FAIL"})


class InTheChecker(unittest.TestCase):
    """Through sustained_check: the kitchen is on probation, so a failure is a
    warning and a FAIL row fails nothing."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.evidence = Path(self.temp.name)
        checker.save_state(self.evidence, {"nodes": NODES})
        test_sustained_check.quiet_slo_samples(self.evidence)
        (self.evidence / "metadata.json").write_text(json.dumps(dict(
            schedule="compressed", started_at=NOW, finished_at=NOW + 1200, duration_target=3600, cycles=6,
            features=["kitchen"], soak_bun="not supplied: upgrade slots skipped")))

    def test_the_kitchen_is_a_feature_on_probation(self):
        self.assertIn("kitchen", checker.feature_modules())
        self.assertIs(kitchen.PROBATION, True)

    def test_a_failure_is_a_warning_and_the_record_keeps_it(self):
        directory = self.evidence / "snapshots" / "1"
        directory.mkdir(parents=True)
        (directory / "meta.json").write_text(json.dumps({"ts": NOW, "kind": "light"}))
        (directory / "kitchen-probe-rb-a-1.txt").write_text(probe(somaxconn="4096"))
        with contextlib.redirect_stdout(io.StringIO()):
            code = checker.evaluate(self.evidence, directory)
        verdict = json.loads((directory / "verdict.json").read_text())
        self.assertEqual(code, 0)
        knobs = [item for item in verdict["findings"] if item["check"] == "kitchen-knobs"]
        self.assertEqual([item["severity"] for item in knobs], ["warn"])
        record = self.evidence / "out" / "record.md"
        with contextlib.redirect_stdout(io.StringIO()):
            code = checker.render(self.evidence, record)
        text = record.read_text()
        self.assertEqual(code, 0, text)
        self.assertIn("| Runtime knobs | CAP_IPC_OWNER, net.core.somaxconn and /dev/fuse in every instance |", text)
        self.assertIn("FAIL (probation)", text)
        self.assertIn("kitchen (probation): `kitchen-knobs` on rb-a-1 failed 1 time", text)


class Hooks(unittest.TestCase):
    """kitchen.sh's hooks, with the harness's helpers replaced by stubs that log."""

    def run_hooks(self, body, started="kitchen 2 pantry 2 ", apply_status=0, exec_status=0,
                  exec_answer='{"output": "nonce=n1\\ntoken=t1\\n", "exit_code": 0}'):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "log"
            log.touch()
            script = f"""set -euo pipefail
evidence={directory}; features_dir={FEATURES}; LOG={log}; ca=/ca.pem; api_port=9200
vm=(none rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 1); settings=()
. "{HOOKS}"
gsh() {{
    case $2 in
        *"for app in kitchen pantry"*) printf '%s' '{started}' ;;
        *) echo "gsh $1 $(printf '%s' "$2" | head -n 1)" >> "$LOG"; echo node-report ;;
    esac
}}
rel() {{ echo "rel $*" >> "$LOG"; [ "$1" != apply ] || cp "$3" "$LOG.manifest"; return {apply_status}; }}
rel_on() {{ echo "rel_on $*" >> "$LOG"; }}
curl() {{
    echo "curl $*" >> "$LOG"; cat > "$LOG.body"
    [ {exec_status} -eq 0 ] || {{ echo "curl: (22) The requested URL returned error: 404" >&2; return {exec_status}; }}
    printf '%s' '{exec_answer}'
}}
meta() {{ echo "meta $*" >> "$LOG"; }}
meta_get() {{ echo "${{META_GET:-}}"; }}
event() {{ echo "event $*" >> "$LOG"; }}
feature_done() {{ echo "done $*" >> "$LOG"; }}
sleep() {{ :; }}
{body}
"""
            result = subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=60)
            files = {path.name: path.read_text() for path in Path(directory).rglob("*") if path.is_file()}
            return result, log.read_text(), files

    def test_configure_allows_the_host_path_and_knobs_and_prepares_the_node(self):
        result, log, _ = self.run_hooks('feature_kitchen_configure 2\nprintf "%s\\n" "${settings[@]}" >> "$LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('storage.allowed_host_paths=["/srv/soak-kitchen"]\n', log)
        self.assertIn('runtime.allowed_capabilities=["CAP_IPC_OWNER"]\n', log)
        self.assertIn('runtime.allowed_sysctls=["net.core.somaxconn"]\n', log)
        self.assertIn('runtime.allowed_devices=["/dev/fuse"]\n', log)
        self.assertIn("gsh 2 set -e\n", log)
        self.assertEqual(log.count("meta deviations+"), 1)

    def test_configure_writes_a_token_naming_the_node(self):
        result, log, _ = self.run_hooks(
            'gsh() { printf "%s" "$2" > "$LOG.guest"; }\nfeature_kitchen_configure 3\ncat "$LOG.guest" >> "$LOG"')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(log, r"printf '%s\\n' 'kitchen-rb-a-3-[0-9a-f]{16}' > /srv/soak-kitchen/token")
        self.assertIn("chmod 0777 /srv/soak-kitchen", log)
        self.assertIn("[ -c /dev/fuse ]", log)

    def test_a_node_that_cannot_be_prepared_stops_the_setup(self):
        result, _, _ = self.run_hooks('gsh() { return 1; }\nfeature_kitchen_configure 1 || echo refused')
        self.assertEqual(result.stdout, "refused\n")

    def test_setup_applies_generation_one_with_the_template_and_its_use(self):
        result, log, files = self.run_hooks("feature_kitchen_applied", started="kitchen 1 pantry 1 ")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("meta kitchen_generation 1\n", log)
        manifest = tomllib.loads(files["log.manifest"])
        self.assertEqual(manifest["use"], {"soak-kitchen": {"template": "soak-kitchen", "generation": 1}})
        self.assertIn("soak-kitchen", manifest["template"])
        self.assertRegex(files["rolls.txt"], r"^\d+ apply gen=1 ok \d+ setup: every node started it\n$")
        self.assertNotIn("done", log)

    def test_a_cycle_rolls_the_next_generation_and_completes_its_item(self):
        result, log, files = self.run_hooks("kitchen_generation=1\nfeature_kitchen_cycle 0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("meta kitchen_generation 2\n", log)
        self.assertIn("done kitchen roll cycle 0: generation 2\n", log)
        self.assertRegex(files["rolls.txt"], r"apply gen=2 ok \d+ cycle 0: every node started it")

    def test_a_resumed_run_carries_on_from_the_recorded_generation(self):
        result, log, _ = self.run_hooks("META_GET=5 feature_kitchen_cycle 3", started="kitchen 6 pantry 6 ")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("done kitchen roll cycle 3: generation 6\n", log)

    def test_a_roll_that_never_finishes_is_recorded_as_failed(self):
        result, log, files = self.run_hooks("kitchen_roll_budget=0\nkitchen_generation=1\nfeature_kitchen_cycle 1",
                                            started="kitchen 2 pantry 1 ")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("event --phase feature:kitchen:roll --verdict fail", log)
        self.assertNotIn("done", log)
        self.assertIn("apply gen=2 fail", files["rolls.txt"])
        self.assertIn("rb-a-1:kitchen 2 pantry 1", files["rolls.txt"])
        self.assertNotIn("rb-a-3", files["rolls.txt"])

    def test_a_refused_apply_is_recorded_as_failed(self):
        result, log, files = self.run_hooks("kitchen_generation=1\nfeature_kitchen_cycle 1", apply_status=1)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(files["rolls.txt"], r"apply gen=2 fail \d+ cycle 1: relish apply failed")

    def test_the_plan_names_the_item_the_cycle_completes(self):
        result, _, _ = self.run_hooks("feature_kitchen_plan 0")
        self.assertEqual(result.stdout, "feature:kitchen:roll\n")

    def test_collect_probes_every_node_that_is_up_at_heavy_checks_only(self):
        result, log, files = self.run_hooks(
            'mkdir -p "$evidence/kitchen" "$evidence/snap"\necho rolls > "$evidence/kitchen/rolls.txt"\n'
            'feature_kitchen_collect "$evidence/snap" settle\nfeature_kitchen_collect "$evidence/snap" heavy')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len([line for line in log.splitlines() if line.startswith("curl")]), 2)
        self.assertEqual(files["kitchen-rolls.txt"], "rolls\n")
        self.assertEqual(kitchen.keys(files["kitchen-probe-rb-a-1.txt"]), {"nonce": "n1", "token": "t1"})
        self.assertEqual(files["kitchen-node-rb-a-2.txt"], "node-report\n")
        self.assertNotIn("kitchen-probe-rb-a-3.txt", files)

    def test_each_node_is_probed_through_its_own_api_not_relish_exec(self):
        # `relish exec` falls back to another node's instance when the node
        # it's sent to has none running (#2682), and the probe would read that
        # node's host path. A node's own /v1/exec runs only its local instance.
        result, log, files = self.run_hooks('mkdir -p "$evidence/snap"\nfeature_kitchen_collect "$evidence/snap" heavy')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("rel_on", log)
        calls = [line for line in log.splitlines() if line.startswith("curl")]
        for node, call in zip((1, 2), calls):
            self.assertIn(f"--connect-to rb-a-{node}:9117:127.0.0.1:{9199 + node} ", call)
            self.assertTrue(call.endswith(f"https://rb-a-{node}:9117/v1/exec/soak-kitchen/default"), call)
            self.assertIn("--cacert /ca.pem", call)
        body = json.loads(files["log.body"])
        self.assertEqual(body["command"][:2], ["/bin/sh", "-c"])
        self.assertIn("cat /kitchen/token", body["command"][2])

    def test_a_failed_exec_says_so_in_the_probe(self):
        result, _, files = self.run_hooks('mkdir -p "$evidence/snap"\nfeature_kitchen_collect "$evidence/snap" heavy',
                                          exec_status=22)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(kitchen.keys(files["kitchen-probe-rb-a-1.txt"])["probe_error"], "exit 22")

    def test_a_probe_that_exits_non_zero_says_so_in_the_probe(self):
        result, _, files = self.run_hooks('mkdir -p "$evidence/snap"\nfeature_kitchen_collect "$evidence/snap" heavy',
                                          exec_answer='{"output": "sh: oops\\n", "exit_code": 2}')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(kitchen.keys(files["kitchen-probe-rb-a-1.txt"])["probe_error"], "the probe exited 2")

    def test_an_answer_that_is_not_json_says_so_in_the_probe(self):
        result, _, files = self.run_hooks('mkdir -p "$evidence/snap"\nfeature_kitchen_collect "$evidence/snap" heavy',
                                          exec_answer="<html>")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(kitchen.keys(files["kitchen-probe-rb-a-1.txt"])["probe_error"], "the exec answer is not JSON")


class Plan(unittest.TestCase):
    """The harness's --plan gives the kitchen a slot every cycle, enough for
    what the checker owes."""

    def test_every_cycle_has_a_kitchen_roll_and_the_plan_covers_the_inventory(self):
        for tier, metadata in (("fast", dict(tier="fast", schedule="compressed", duration_target=3600)),
                               ("final", dict(tier="final"))):
            with self.subTest(tier=tier):
                result = subprocess.run([str(RELEASE / "qualify-jobs-sustained.sh"), "--tier", tier, "--plan"],
                                        capture_output=True, text=True, timeout=60, env=SOAK_ENV)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("kitchen", next(line for line in result.stdout.splitlines()
                                              if line.startswith("plan: features ")).split())
                slots = [line for line in result.stdout.splitlines() if " feature kitchen " in line]
                self.assertTrue(all(line.endswith(" feature:kitchen:roll") for line in slots), slots)
                self.assertGreaterEqual(len(slots), kitchen.required(metadata)["feature:kitchen:roll"])


class Teardown(unittest.TestCase):
    """Dropped at setup, the kitchen deletes both apps its template makes."""

    def test_teardown_deletes_every_app_the_kitchen_applies(self):
        import test_soak_feature_layer as layer
        deleted, result = layer.teardown_deletes("kitchen")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(deleted, {("default", app) for app in expanded()["app"]})


if __name__ == "__main__":
    unittest.main()
