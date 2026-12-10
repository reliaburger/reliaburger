"""The `observe` soak feature (the soak coverage plan's chunk F, #2646): the
pull-through cache, the event stream, and alerts with their webhooks.

The receiver runs for real on a loopback port. The checks run on snapshot
fixtures, and the shell hooks with the harness's helpers stubbed, so nothing
here needs a VM."""
import http.client
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import tomllib
import unittest

import job_soak
import soak_alert_receiver as receiver
import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
FEATURE_SH = RELEASE / "sustained" / "features" / "observe.sh"
FEATURE_TOML = RELEASE / "sustained" / "features" / "observe.toml"
NOW = 1_790_000_000
NODES = ["rb-a-1", "rb-a-2", "rb-a-3"]
BUSYBOX = "public.ecr.aws/docker/library/busybox"
REDIS = "public.ecr.aws/docker/library/redis"
DIGEST_A = "sha256:" + "a" * 64
DIGEST_B = "sha256:" + "b" * 64
SECRET = b"soak-secret"


def observe():
    return checker.feature_modules()["observe"]


def delivery(name, status, peer="10.0.0.1", received=NOW, timestamp=None, labels=None, valid=True, signed=True):
    """One receiver record, as the receiver logs a Mayo post."""
    payload = dict(version="1", cluster="soak", timestamp=received if timestamp is None else timestamp,
                   alert=dict(name=name, status=status, labels=labels or {}, severity="critical", message="m"))
    return dict(received=received, peer=peer, valid=valid, signed=signed, size=100, payload=payload)


def listing(*images, index_only=()):
    """A `/v1/images` answer; a platform in INDEX_ONLY is listed with no
    layers, as the cache lists the index entries of platforms no node pulled."""
    return {"images": [dict(repository="cache/" + repository, digest=digest, tags=[], layers=0, total_size=1,
                            platforms=[dict(platform=platform, digest=DIGEST_B,
                                            layers=0 if platform in index_only else 1,
                                            total_size=0 if platform in index_only else 1)
                                       for platform in platforms])
                       for repository, digest, platforms in images], "unpacked": {}}


def snapshot(directory, files):
    """A snapshot directory holding FILES (name: text or JSON-able value)."""
    path = Path(directory)
    path.mkdir(parents=True, exist_ok=True)
    for name, value in files.items():
        (path / name).write_text(value if isinstance(value, str) else json.dumps(value))
    return path


def bash(script):
    return subprocess.run(["bash", "-c", script], capture_output=True, text=True)


class Receiver(unittest.TestCase):
    """soak_alert_receiver.py verifies Mayo's signature, logs every post and
    collapses the copies into each alert's transitions."""

    def test_the_signature_is_hmac_sha256_hex_as_mayo_signs(self):
        # RFC 4231, test case 2: the same HMAC that ring computes in
        # src/mayo/webhook.rs, sign_payload.
        self.assertEqual(receiver.signature(b"Jefe", b"what do ya want for nothing?"),
                         "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")

    def test_a_record_says_whether_its_signature_verified(self):
        body = b'{"version": "1"}'
        good = receiver.record(body, receiver.signature(SECRET, body), "10.0.0.2", SECRET, NOW)
        self.assertEqual((good["valid"], good["signed"], good["peer"], good["payload"]), (True, True, "10.0.0.2", {"version": "1"}))
        forged = receiver.record(body, receiver.signature(b"other", body), "10.0.0.2", SECRET, NOW)
        self.assertEqual((forged["valid"], forged["signed"]), (False, True))
        unsigned = receiver.record(body, None, "10.0.0.2", SECRET, NOW)
        self.assertEqual((unsigned["valid"], unsigned["signed"]), (False, False))
        garbage = receiver.record(b"not json", receiver.signature(SECRET, b"not json"), "10.0.0.2", SECRET, NOW)
        self.assertNotIn("payload", garbage)
        self.assertTrue(garbage["valid"])

    def test_the_server_logs_every_post_and_refuses_a_bad_signature(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "deliveries.jsonl"
            server = receiver.make_server("127.0.0.1", 0, SECRET, log)
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)
            port = server.server_address[1]

            def post(body, header):
                connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                headers = {"Content-Type": "application/json"}
                if header:
                    headers[receiver.SIGNATURE_HEADER] = header
                connection.request("POST", "/alerts", body=body, headers=headers)
                status = connection.getresponse().status
                connection.close()
                return status

            body = json.dumps(delivery("cpu_throttle", "firing")["payload"]).encode()
            self.assertEqual(post(body, receiver.signature(SECRET, body)), 204)
            self.assertEqual(post(body, receiver.signature(b"wrong", body)), 401)
            self.assertEqual(post(body, None), 401)
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            connection.request("GET", "/health")
            self.assertEqual(connection.getresponse().status, 200)
            connection.close()
            records = receiver.parse_log(log.read_text())
            self.assertEqual([(entry["valid"], entry["signed"]) for entry in records],
                             [(True, True), (False, True), (False, False)])
            self.assertNotIn(SECRET.decode(), log.read_text())

    def test_a_torn_last_line_is_skipped(self):
        text = json.dumps(delivery("cpu_throttle", "firing")) + "\n" + '{"received": 1, "pe'
        self.assertEqual(len(receiver.parse_log(text)), 1)

    def test_copies_and_retries_collapse_into_transitions(self):
        logs = {
            "rb-a-1": [delivery("cpu_throttle", "firing", received=NOW, timestamp=NOW),
                       delivery("cpu_throttle", "resolved", received=NOW + 60, timestamp=NOW + 60)],
            "rb-a-2": [delivery("cpu_throttle", "firing", received=NOW + 1, timestamp=NOW + 1),
                       delivery("cpu_throttle", "firing", received=NOW + 7, timestamp=NOW + 1),
                       delivery("cpu_throttle", "resolved", received=NOW + 61, timestamp=NOW + 60)],
        }
        changes = receiver.transitions(logs)
        self.assertEqual(list(changes.values()), [[(NOW, "firing", NOW), (NOW + 60, "resolved", NOW + 60)]])
        self.assertEqual(receiver.unresolved(logs), [])

    def test_a_firing_without_its_resolve_is_unresolved_but_a_job_alert_never_is(self):
        logs = {"rb-a-1": [delivery("cpu_throttle", "firing", peer="10.0.0.3"),
                           delivery("job_run_failed", "firing", labels={"job": "x", "run": "4"}),
                           delivery("memory_high", "firing", valid=False)]}
        self.assertEqual([(sender, name) for sender, name, _ in receiver.unresolved(logs)], [("10.0.0.3", "cpu_throttle")])

    def test_the_unresolved_command_exits_1_while_an_alert_fires(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "observe-alerts-rb-a-1.jsonl"
            log.write_text(json.dumps(delivery("cpu_throttle", "firing")) + "\n")
            script = RELEASE / "soak_alert_receiver.py"
            result = subprocess.run(["python3", str(script), "unresolved", str(log)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 1)
            self.assertIn("cpu_throttle from 10.0.0.1", result.stdout)
            with log.open("a") as output:
                output.write(json.dumps(delivery("cpu_throttle", "resolved", received=NOW + 30)) + "\n")
            result = subprocess.run(["python3", str(script), "unresolved", str(log), str(Path(directory) / "none")],
                                    capture_output=True, text=True)
            self.assertEqual((result.returncode, result.stdout), (0, ""))


class PullThroughCache(unittest.TestCase):
    """Every heavy check: each pinned upstream image the soak applies is
    cached under cache/<registry>/..., with the layers of the platform each
    node pulls, on every node."""

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.expected = f"{BUSYBOX}@{DIGEST_A}\n{REDIS}@{DIGEST_B}\n"
        self.both = ("linux/amd64", "linux/arm64")

    def check(self, state, listings, fault_window=False, name="s", platform="linux/arm64"):
        files = {"observe-expected-images.txt": self.expected}
        files.update({f"observe-images-{node}.json": value for node, value in listings.items()})
        if platform:
            files.update({f"observe-platform-{node}.txt": platform + "\n" for node in listings})
        return observe().cache_findings(state, snapshot(Path(self.directory.name) / name, files), fault_window)

    def test_every_image_cached_with_both_platforms_passes(self):
        state = {}
        whole = listing((BUSYBOX, DIGEST_A, self.both), (REDIS, DIGEST_B, self.both))
        self.assertEqual(self.check(state, {node: whole for node in NODES}), [])
        row = observe().cache_gate(state)
        self.assertEqual(row["verdict"], "PASS")
        self.assertIn("2 of 2 on 3 nodes", row["observed"])

    def test_a_missing_platform_or_image_fails_outside_a_window(self):
        state = {}
        short = listing((BUSYBOX, DIGEST_A, ("linux/amd64",)))
        found = self.check(state, {"rb-a-1": short})
        self.assertEqual([item["severity"] for item in found], ["fail", "fail"])
        self.assertIn("no linux/arm64 layers", found[0]["detail"])
        self.assertIn("not cached", found[1]["detail"])
        self.assertEqual(observe().cache_gate(state)["verdict"], "FAIL")

    def test_an_arm64_cluster_holds_arm64_layers_and_only_amd64_s_index_entry(self):
        # 6 December's fast tier on arm64 Lima guests: redis's amd64 entry had
        # no layers, and its arm64 one said linux/arm64/v8. That's the cache
        # working as documented, not a gap.
        state = {}
        whole = listing((BUSYBOX, DIGEST_A, ("linux/amd64", "linux/arm64/v8")),
                        (REDIS, DIGEST_B, ("linux/amd64", "linux/arm64")), index_only=("linux/amd64",))
        self.assertEqual(self.check(state, {node: whole for node in NODES}), [])
        self.assertEqual(observe().cache_gate(state)["verdict"], "PASS")

    def test_an_amd64_node_needs_amd64_layers(self):
        state = {}
        arm_only = listing((BUSYBOX, DIGEST_A, self.both), (REDIS, DIGEST_B, self.both), index_only=("linux/amd64",))
        found = self.check(state, {"rb-a-1": arm_only}, platform="linux/amd64")
        self.assertEqual(len(found), 2)
        self.assertIn("rb-a-1: no linux/amd64 layers", found[0]["detail"])

    def test_a_node_whose_platform_is_unknown_needs_some_platforms_layers(self):
        state = {}
        index_only = listing((BUSYBOX, DIGEST_A, self.both), (REDIS, DIGEST_B, self.both), index_only=self.both)
        found = self.check(state, {"rb-a-1": index_only}, platform=None)
        self.assertEqual(len(found), 2)
        self.assertIn("no platform's layers", found[0]["detail"])

    def test_a_short_listing_in_a_fault_window_is_recorded_not_failed(self):
        state = {}
        found = self.check(state, {"rb-a-1": listing()}, fault_window=True)
        self.assertEqual({item["severity"] for item in found}, {"info"})
        whole = listing((BUSYBOX, DIGEST_A, self.both), (REDIS, DIGEST_B, self.both))
        self.check(state, {"rb-a-1": whole}, name="t")
        self.assertEqual(observe().cache_gate(state)["verdict"], "PASS")

    def test_only_digest_pinned_upstream_images_are_expected(self):
        text = (f"{BUSYBOX}@{DIGEST_A}\nlocalhost:5000/app@{DIGEST_A}\n127.0.0.1:5000/app@{DIGEST_A}\n"
                f"ghcr.io/stefanprodan/podinfo@{DIGEST_B}\nghcr.io/x/y:latest\n")
        self.assertEqual(observe().expected_images(text),
                         [("ghcr.io/stefanprodan/podinfo", DIGEST_B), (BUSYBOX, DIGEST_A)])

    def test_a_soak_that_never_checked_fails_the_row(self):
        self.assertEqual(observe().cache_gate({})["verdict"], "FAIL")


class Events(unittest.TestCase):
    """At the settle after each fault, deploy and Bun restart, `relish
    events` holds the event the action should have left."""

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.count = 0

    def see(self, state, action, answer):
        self.count += 1
        files = {"observe-action.json": action}
        if answer is not None:
            files["observe-events.json"] = answer
        observe().events_seen(state, snapshot(Path(self.directory.name) / str(self.count), files))

    @staticmethod
    def event(kind, app, timestamp, fault_type=None):
        return dict(sequence=1, timestamp=timestamp, kind=kind, severity="warning", app=app, namespace="default",
                    node="rb-a-1", details={"fault_type": fault_type} if fault_type else {}, message={})

    def test_a_chaos_fault_matches_its_injection_event(self):
        state = {}
        action = dict(ts=NOW, phase="fault:chaos-delay", detail="",
                      expect=dict(kind="fault", app="frontend", fault_type="Delay"))
        self.see(state, action, dict(events=[self.event("fault", "frontend", NOW - 2, "Pause")], warnings=[]))
        self.assertFalse(state["events"][f"{NOW}:fault:chaos-delay"]["matched"])
        self.see(state, action, dict(events=[self.event("fault", "frontend", NOW - 2, "Delay")], warnings=[]))
        own = state["events"][f"{NOW}:fault:chaos-delay"]
        self.assertEqual((own["matched"], own["tries"]), (True, 2))
        self.assertEqual(observe().events_gate(state)["verdict"], "PASS")

    def test_an_event_from_before_the_action_does_not_count(self):
        state = {}
        action = dict(ts=NOW, phase="fault:chaos-kill", detail="", expect=dict(kind="fault", app="frontend", fault_type="Kill"))
        self.see(state, action, dict(events=[self.event("fault", "frontend", NOW - 600, "Kill")], warnings=[]))
        gate = observe().events_gate(state)
        self.assertEqual(gate["verdict"], "FAIL")
        self.assertIn("missing: fault:chaos-kill", gate["observed"])

    def test_a_deploy_kill_looks_back_past_its_kill_offset(self):
        action = dict(ts=NOW, phase="fault:deploy-kill", detail="generation 3, kill after 40 s",
                      expect=dict(kind="deploy", app="soak-identity"))
        answer = dict(events=[self.event("deploy", "soak-identity", NOW - 150)], warnings=[])
        self.assertTrue(observe().event_matches(action, answer))
        action["detail"] = "generation 3, kill after 0 s"
        self.assertFalse(observe().event_matches(action, answer))

    def test_a_bun_kill_needs_every_member_to_answer(self):
        action = dict(ts=NOW, phase="fault:bun-kill-leader", detail="", expect=dict(members=True))
        self.assertFalse(observe().event_matches(action, dict(events=[], warnings=["rb-a-2 did not answer"])))
        self.assertTrue(observe().event_matches(action, dict(events=[], warnings=[])))
        self.assertFalse(observe().event_matches(action, None))

    def test_no_action_at_all_fails_the_row(self):
        self.assertEqual(observe().events_gate({})["verdict"], "FAIL")


class Alerts(unittest.TestCase):
    """Signed deliveries; every failed fixture run alerted within the bound;
    every firing metric alert resolved by the end."""

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.count = 0

    def check(self, state, logs, runs, now, fault_window=False):
        self.count += 1
        files = {f"observe-alerts-{node}.jsonl": "".join(json.dumps(entry) + "\n" for entry in records)
                 for node, records in logs.items()}
        files["observe-definitions.json"] = dict(definitions=[
            dict(name="soak-other", namespace="default", history=[dict(run=1, status="Failed", finished_at_epoch_secs=NOW)]),
            dict(name=observe().FIXTURE, namespace="default", history=[
                dict(run=run, status=status, failed=1 if status == "Failed" else 0, finished_at_epoch_secs=finished)
                for run, status, finished in runs])])
        observe().record_window(state, now, fault_window)
        return observe().alert_findings(state, snapshot(Path(self.directory.name) / str(self.count), files), now)

    @staticmethod
    def job(run, received):
        return delivery("job_run_failed", "firing", received=received, labels=dict(job=observe().FIXTURE, namespace="default", run=str(run)))

    def test_a_failed_run_alerted_in_time_and_every_firing_resolved_pass(self):
        state = {}
        logs = {"rb-a-1": [self.job(7, NOW + 20), delivery("cpu_throttle", "firing", received=NOW + 5),
                           delivery("cpu_throttle", "resolved", received=NOW + 400)],
                "rb-a-2": [self.job(7, NOW + 21)]}
        found = self.check(state, logs, [(7, "Failed", NOW), (8, "Succeeded", NOW)], NOW + 1000)
        self.assertEqual(found, [])
        rows = observe().alert_gates(state, 1800)
        self.assertEqual([row["verdict"] for row in rows], ["PASS", "PASS", "PASS"])
        self.assertIn("1 of 1 failed runs, slowest 20 s", rows[1]["observed"])
        self.assertEqual(rows[0]["observed"], "4 deliveries, 0 bad")

    def test_a_missing_alert_fails_once_judged_and_not_before(self):
        state = {}
        self.assertEqual(self.check(state, {"rb-a-1": []}, [(9, "Failed", NOW)], NOW + 100), [])
        self.assertIn("1 too recent to judge", observe().alert_gates(state, 1800)[1]["observed"])
        found = self.check(state, {"rb-a-1": []}, [(9, "Failed", NOW)], NOW + 700)
        self.assertEqual([item["severity"] for item in found], ["fail"])
        self.assertIn("no job_run_failed reached any receiver", found[0]["detail"])
        # Reported once, however many checks see it.
        self.assertEqual(self.check(state, {"rb-a-1": []}, [(9, "Failed", NOW)], NOW + 1000), [])
        self.assertEqual(observe().alert_gates(state, 1800)[1]["verdict"], "FAIL")

    def test_a_late_alert_fails(self):
        state = {}
        found = self.check(state, {"rb-a-1": [self.job(9, NOW + 400)]}, [(9, "Failed", NOW)], NOW + 1000)
        self.assertIn("arrived 400 s later", found[0]["detail"])
        self.assertIn("late 9", observe().alert_gates(state, 1800)[1]["observed"])

    def test_a_run_that_ended_beside_a_fault_window_is_excused(self):
        state = {}
        observe().record_window(state, NOW + 60, True)
        self.assertEqual(self.check(state, {"rb-a-1": []}, [(9, "Failed", NOW)], NOW + 1000), [])
        row = observe().alert_gates(state, 1800)[1]
        self.assertEqual(row["verdict"], "PASS")
        self.assertIn("1 excused by a fault window", row["observed"])

    def test_too_few_failed_runs_for_the_soak_fails(self):
        state = {}
        self.check(state, {"rb-a-1": [self.job(7, NOW + 20)]}, [(7, "Failed", NOW)], NOW + 1000)
        # Eight hours owe at least 16 of the fixture's 32 runs.
        row = observe().alert_gates(state, 8 * 3600)[1]
        self.assertEqual((row["verdict"], row["required"]), ("FAIL", "all, and ≥ 16 runs"))

    def test_a_bad_signature_fails_once(self):
        state = {}
        logs = {"rb-a-1": [delivery("cpu_throttle", "firing", valid=False),
                           delivery("cpu_throttle", "firing", valid=False, signed=False, received=NOW + 1)]}
        found = self.check(state, logs, [], NOW + 10)
        self.assertEqual(len(found), 2)
        self.assertIn("a signature that doesn't verify", found[0]["detail"])
        self.assertIn("unsigned", found[1]["detail"])
        self.assertEqual(self.check(state, logs, [], NOW + 20), [])
        self.assertEqual(observe().alert_gates(state, 1800)[0]["verdict"], "FAIL")

    def test_a_firing_left_unresolved_fails_the_last_row(self):
        state = {}
        self.check(state, {"rb-a-1": [self.job(7, NOW + 20), delivery("cpu_throttle", "firing")]},
                   [(7, "Failed", NOW)], NOW + 1000)
        row = observe().alert_gates(state, 1800)[2]
        self.assertEqual(row["verdict"], "FAIL")
        self.assertIn("1 unresolved: cpu_throttle from 10.0.0.1", row["observed"])

    def test_an_unresolved_firing_in_a_run_that_never_drained_says_the_wait_never_ran(self):
        # 6 December's fast tier was stopped before its drain: memory_high and
        # cpu_throttle, the job campaign's load, never had their resolve wait.
        state = {}
        self.check(state, {"rb-a-1": [self.job(7, NOW + 20), delivery("cpu_throttle", "firing")]},
                   [(7, "Failed", NOW)], NOW + 1000)
        stopped = observe().alert_gates(state, 1800, {})[2]
        self.assertEqual(stopped["verdict"], "FAIL")
        self.assertIn("the run stopped before the job campaign drained", stopped["observed"])
        drained = observe().alert_gates(state, 1800, {"job_stop_at": NOW + 900})[2]
        self.assertNotIn("drained", drained["observed"])

    def test_a_receiver_down_at_one_check_keeps_what_was_read_before(self):
        state = {}
        self.check(state, {"rb-a-1": [self.job(7, NOW + 20)]}, [(7, "Failed", NOW)], NOW + 100)
        self.check(state, {"rb-a-2": []}, [(7, "Failed", NOW)], NOW + 1000)
        self.assertEqual(observe().alert_gates(state, 1800)[1]["verdict"], "PASS")

    def test_no_delivery_at_all_fails_every_row(self):
        self.assertEqual([row["verdict"] for row in observe().alert_gates({}, 1800)], ["FAIL", "FAIL", "FAIL"])


class Probation(unittest.TestCase):
    """The checker runs the feature on probation: its failures are warnings
    and FAIL (probation) rows, never a failed run."""

    def test_a_failed_check_is_a_warning_and_the_rows_carry_probation(self):
        self.assertTrue(observe().PROBATION)
        with tempfile.TemporaryDirectory() as directory:
            path = snapshot(Path(directory) / "s", {"observe-expected-images.txt": f"{BUSYBOX}@{DIGEST_A}\n",
                                                    "observe-images-rb-a-1.json": listing()})
            state = {}
            found = checker.feature_findings(state, {"features": ["observe"]}, path, NOW, False)
            self.assertEqual([item["severity"] for item in found], ["warn"])
            self.assertIn("observe", state["feature_probation"])
            rows = checker.feature_gates(state, {"features": ["observe"]}, 1800)
            self.assertEqual([row["feature"] for row in rows],
                             ["Pull-through cache", "Events", "Alerts and webhooks", "Alerts and webhooks", "Alerts and webhooks"])
            self.assertTrue(all(row["probation"] for row in rows))


class Fixture(unittest.TestCase):
    """The job that fails on purpose, and the campaign's rule for it."""

    def test_the_fixture_fails_once_every_15_minutes_on_the_pinned_busybox(self):
        jobs = tomllib.loads(FEATURE_TOML.read_text())["job"]
        self.assertEqual(list(jobs), [observe().FIXTURE])
        job = jobs[observe().FIXTURE]
        self.assertEqual((job["schedule"], job["max_attempts"], job["command"]), ("*/15 * * * *", 1, ["/bin/busybox", "false"]))
        self.assertEqual(job["image"], job_soak.IMAGE)
        self.assertEqual(observe().FIXTURE_PERIOD, 15 * 60)

    def test_the_campaign_disables_the_fixture_at_the_drain_and_tolerates_its_absence(self):
        self.assertIn(observe().FIXTURE, job_soak.FEATURE_FIXTURES)

        class API:
            def __init__(self, gone):
                self.gone, self.requests = gone, []

            def request(self, method, path, body=None):
                self.requests.append((method, path))
                if self.gone:
                    raise job_soak.Gone("candidate API refused POST (HTTP 404)")
                return {}

        for gone in (False, True):
            api = API(gone)
            job_soak.disable_feature_fixtures(api)
            self.assertEqual(api.requests, [("POST", f"/v1/jobs/definitions/{observe().FIXTURE}/default/disable")])
        source = (RELEASE / "job_soak.py").read_text()
        drain = source[source.index("if stop_requested:\n                    for mode in MODES"):]
        self.assertLess(drain.index("disable_feature_fixtures(api)"), drain.index('"/v1/batch/summaries"'))


class Hooks(unittest.TestCase):
    """observe.sh's hooks with the harness's helpers stubbed."""

    def run_hooks(self, body, extra=""):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "events.jsonl").touch()
            log = evidence / "log"
            log.touch()
            script = f"""set -euo pipefail
evidence={evidence}; repository={RELEASE.parent.parent}; limactl=limactl; podinfo={evidence}/podinfo.yaml
LOG={log}
vm=('' rb-a-1 rb-a-2 rb-a-3); address=('' 10.0.0.1 10.0.0.2 10.0.0.3); down=('' 0 0 0)
with_timeout() {{ shift; "$@"; }}
limactl() {{ echo "limactl $*" >> "$LOG"; }}
gsh_in() {{ echo "gsh_in $*" >> "$LOG"; cat > "$evidence/guest-$1.sh"; }}
gsh() {{ echo "gsh $1" >> "$LOG"; [ "$2" != "uname -m" ] || echo aarch64; }}
meta() {{ echo "meta $1" >> "$LOG"; }}
meta_get() {{ :; }}
event() {{ echo "event $*" >> "$LOG"; }}
say() {{ :; }}
rel() {{ echo "rel $*" >> "$LOG"; echo '{{"events": [], "warnings": []}}'; }}
api_node() {{ echo 2; }}
api_get() {{ echo "api_get $*" >> "$LOG"; echo '{{}}'; }}
. "{FEATURE_SH}"
{extra}
{body}
"""
            result = bash(script)
            files = {path.name: path.read_text() for path in evidence.rglob("*") if path.is_file()}
            return result, files

    def test_configure_installs_every_receiver_once_and_lists_the_nodes_own_first(self):
        result, files = self.run_hooks("""settings=()
feature_observe_configure 3
feature_observe_configure 2
printf '%s\\n' "${settings[@]}" > "$evidence/settings"
""")
        self.assertEqual(result.returncode, 0, result.stderr)
        log = files["log"].splitlines()
        self.assertEqual([line.split()[1] for line in log if line.startswith("gsh_in")], ["1", "2", "3"])
        self.assertEqual(sum(line.startswith("meta deviations+") for line in log), 1)
        secret = files[".secret"].strip()
        self.assertEqual(len(secret), 64)
        self.assertIn(f"secret={secret}", files["guest-1.sh"])
        self.assertIn("MemoryMax=32M", files["guest-1.sh"])
        settings = files["settings"].splitlines()
        self.assertEqual(len(settings), 2)
        for line, own in zip(settings, ("10.0.0.3", "10.0.0.2")):
            key, value = line.split("=", 1)
            self.assertEqual(key, "alerts.destinations")
            # toml-set writes it under [alerts], where Bun reads it.
            written = tomllib.loads(checker.toml_set("", [("alerts.destinations", value)]))
            destinations = written["alerts"]["destinations"]
            self.assertEqual(destinations[0]["url"], f"http://{own}:8190/alerts")
            self.assertEqual(sorted(entry["url"] for entry in destinations),
                             [f"http://10.0.0.{i}:8190/alerts" for i in (1, 2, 3)])
            self.assertEqual({(entry["type"], entry["secret"]) for entry in destinations}, {("webhook", secret)})

    def test_each_fault_maps_to_the_event_it_should_leave(self):
        result, _ = self.run_hooks("""for phase in fault:chaos-kill fault:chaos-partition fault:chaos-dns fault:chaos-scenario \\
    fault:deploy-kill fault:bun-kill-follower fault:power-off fault:node-delay; do
  printf '%s ' "$phase"; observe_expectation "$phase" || echo none
done""")
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = dict(line.split(" ", 1) for line in result.stdout.splitlines())
        self.assertEqual(json.loads(lines["fault:chaos-kill"]), dict(kind="fault", app="frontend", fault_type="Kill"))
        self.assertEqual(json.loads(lines["fault:chaos-partition"])["app"], "soak-redis")
        self.assertEqual(json.loads(lines["fault:chaos-dns"])["fault_type"], "DnsNxdomain")
        self.assertEqual(json.loads(lines["fault:deploy-kill"]), dict(kind="deploy", app="soak-identity"))
        self.assertEqual(json.loads(lines["fault:bun-kill-follower"]), dict(members=True))
        self.assertEqual(json.loads(lines["fault:power-off"]), dict(members=True))
        self.assertEqual(lines["fault:chaos-scenario"], "none")
        self.assertEqual(lines["fault:node-delay"], "none")

    def test_the_chaos_kinds_the_harness_runs_all_have_an_expectation_or_are_meant_not_to(self):
        bodies = (RELEASE / "qualify-sustained.sh").read_text()
        kinds = bodies[bodies.index("chaos_kinds=(") + len("chaos_kinds=("):].split(")", 1)[0].split()
        result, _ = self.run_hooks("for kind in " + " ".join(kinds) + "; do observe_expectation fault:chaos-$kind > /dev/null || echo $kind; done")
        self.assertEqual(result.stdout.split(), ["scenario"])

    def test_events_ask_about_the_latest_action_a_bounded_number_of_times(self):
        events = [dict(ts=NOW, phase="fault:chaos-delay", exit=0, verdict="ok"),
                  dict(ts=NOW + 70, phase="fault:chaos-delay", verdict="settled", settle_seconds=20),
                  dict(ts=NOW + 80, phase="fault:chaos-pause", exit=1, verdict="fail")]
        lines = "".join(json.dumps(event) + "\\n" for event in events)
        result, files = self.run_hooks(f"""printf '{lines}' > "$evidence/events.jsonl"
for i in 1 2 3 4 5 6 7; do mkdir -p "$evidence/s$i"; observe_events "$evidence/s$i"; done
cp "$evidence/s1/observe-action.json" "$evidence/first-action.json"
echo '{{"ts": {NOW + 90}, "phase": "fault:bun-kill-leader", "command": "kill -9 MainPID"}}' >> "$evidence/events.jsonl"
mkdir -p "$evidence/s8"; observe_events "$evidence/s8"
""")
        self.assertEqual(result.returncode, 0, result.stderr)
        asked = [line for line in files["log"].splitlines() if line.startswith("rel ")]
        self.assertEqual(asked[:6], ["rel --output json events --app frontend --limit 200"] * 6)
        self.assertEqual(asked[6:], ["rel --output json events --limit 1"])
        action = json.loads(files["first-action.json"])
        self.assertEqual((action["ts"], action["phase"], action["expect"]["fault_type"]), (NOW, "fault:chaos-delay", "Delay"))

    def test_a_heavy_check_collects_images_definitions_and_receiver_logs(self):
        result, files = self.run_hooks(f"""printf 'image = "{BUSYBOX}@{DIGEST_A}"\\n' > "$evidence/workloads.toml"
printf '        image: ghcr.io/stefanprodan/podinfo@{DIGEST_B}\\n' > "$podinfo"
down[3]=1
mkdir -p "$evidence/snap"; feature_observe_collect "$evidence/snap" heavy
mkdir -p "$evidence/light"; feature_observe_collect "$evidence/light" settle
""")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(files["observe-expected-images.txt"].split(),
                         [f"ghcr.io/stefanprodan/podinfo@{DIGEST_B}", f"{BUSYBOX}@{DIGEST_A}"])
        log = files["log"].splitlines()
        self.assertEqual([line for line in log if line.startswith("api_get")],
                         ["api_get 1 /v1/images", "api_get 2 /v1/images", "api_get 2 /v1/jobs/definitions"])
        # Each live node's platform is asked once, then its receiver log is read.
        self.assertEqual([line for line in log if line.startswith("gsh ")], ["gsh 1", "gsh 2", "gsh 1", "gsh 2"])
        self.assertEqual(files["observe-platform-rb-a-1.txt"], "linux/arm64\n")
        self.assertIn("observe-alerts-rb-a-1.jsonl", files)
        self.assertNotIn("observe-alerts-rb-a-3.jsonl", files)

    def test_the_last_heavy_check_waits_for_the_resolves_once(self):
        firing = json.dumps(delivery("cpu_throttle", "firing"))
        result, files = self.run_hooks("""observe_resolve_wait=0
meta_get() { [ "$1" != job_stop_at ] || echo 1790000000; }
mkdir -p "$evidence/snap"; feature_observe_collect "$evidence/snap" heavy
mkdir -p "$evidence/again"; feature_observe_collect "$evidence/again" heavy
""", extra=f"gsh() {{ echo \"gsh $1\" >> \"$LOG\"; echo '{firing}'; }}")
        self.assertEqual(result.returncode, 0, result.stderr)
        waits = [line for line in files["log"].splitlines() if line.startswith("event --phase observe:resolve-wait")]
        # Three receivers hold the same firing: one alert, unresolved.
        self.assertEqual(len(waits), 1)
        self.assertRegex(waits[0], r"^event --phase observe:resolve-wait --detail 1 unresolved after \d+ s$")

    def test_a_receiver_that_does_not_answer_is_recorded_and_the_setup_goes_on(self):
        # The checks are on probation: their rows show the cost, the soak runs.
        result, files = self.run_hooks("feature_observe_applied && echo ok",
                                       extra='gsh() { case $2 in *10.0.0.2*) return 1 ;; esac; }')
        self.assertEqual((result.returncode, result.stdout.strip()), (0, "ok"))
        self.assertEqual([line for line in files["log"].splitlines() if line.startswith("event")], [
            "event --phase observe:receiver --target rb-a-1 --verdict ok",
            "event --phase observe:receiver --target rb-a-2 --verdict fail --detail no answer from rb-a-1",
            "event --phase observe:receiver --target rb-a-3 --verdict ok"])

    def test_a_receiver_that_will_not_install_is_recorded_and_the_setup_goes_on(self):
        result, files = self.run_hooks("settings=()\nfeature_observe_configure 1 && echo ok",
                                       extra='gsh_in() { [ "$1" != 2 ] || return 1; cat > /dev/null; }')
        self.assertEqual((result.returncode, result.stdout.strip()), (0, "ok"))
        self.assertIn("event --phase observe:receiver --target rb-a-2 --verdict fail --detail the alert receiver did not install",
                      files["log"])

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck is not installed")
    def test_the_hooks_pass_shellcheck(self):
        result = subprocess.run(["shellcheck", "-x", str(FEATURE_SH)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)


class Teardown(unittest.TestCase):
    """Dropped at setup, observe deletes the job it fails on purpose."""

    def test_teardown_deletes_the_job_observe_applies(self):
        import test_soak_feature_layer as layer
        deleted, result = layer.teardown_deletes("observe")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(deleted, layer.workloads_in(FEATURE_TOML.read_text()))
        self.assertEqual(deleted, {("default", "soak-observe-fail")})


if __name__ == "__main__":
    unittest.main()
