"""The recovery rehearsal lane (#632, the 0.4.2 plan's "Rehearsal" lane):
its hooks and its checks, without a cluster.

sustained/features/rehearsal.sh rehearses soak-vault every fourth cycle
from cycle 2; soak_features/rehearsal.py judges each run from the record
`relish snapshot rehearse -o json` printed and production read before and
after."""
import json
from pathlib import Path
import subprocess
import tempfile
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
HOOKS = RELEASE / "sustained" / "features" / "rehearsal.sh"
NOW = 1_790_000_000

rehearsal = checker.feature_modules()["rehearsal"]


def record(**fields):
    """A RehearsalRecord as src/rehearsal/mod.rs serialises a passed one."""
    value = {
        "id": "0123456789abcdef", "namespace": "default", "app": "soak-vault", "lease_id": "l1",
        "scratch_namespace": "rbtest-0123456789ab", "node": "rb-a-2", "requested_by": "soak", "owner_id": "o",
        "lease_expires_at_unix_ms": (NOW + 720) * 1000, "copy_digest": "0" * 64,
        "started_at_unix_ms": NOW * 1000, "finished_at_unix_ms": (NOW + 40) * 1000, "from": "s3://soak-volumes/volumes",
        "archives": [{"volume": "/data", "manifest": "m", "taken_at_unix_ms": (NOW - 200) * 1000}],
        "validation": {"kind": "command", "program": "sh", "sha256": "1" * 64},
        "outcome": {"status": "passed"}, "timings": {"restore_ms": 9000, "start_ms": 3000, "validate_ms": 100,
                                                     "cleanup_ms": 2000},
        "cleanup": {"status": "confirmed"}}
    value.update(fields)
    return value


def run(at=NOW, exit=0, value="default", before=None, after=None, bound=540, error=None):
    return json.dumps({"t": at, "cycle": 2, "exit": exit, "record": record() if value == "default" else value,
                       "error": error, "before": before or {"instance": "rb-a-1 default__soak-vault-0 41", "lines": 900},
                       "after": after or {"instance": "rb-a-1 default__soak-vault-0 41", "lines": 950},
                       "point_bound": bound}) + "\n"


class Runs(unittest.TestCase):
    def setUp(self):
        self.state = {}

    def judge(self, text):
        return [item["detail"] for item in rehearsal.judge_runs(self.state, text) if item["severity"] == "fail"]

    def test_a_passed_rehearsal_from_a_recent_point_that_left_production_alone_passes_once(self):
        self.assertEqual(self.judge(run() + run()), [])
        self.assertEqual(self.state["runs_ok"], 1)
        self.assertEqual(self.state["point_max"], 200)
        self.assertEqual(self.state["took_max_ms"], 14100)

    def test_a_failed_outcome_is_named_with_its_code(self):
        failed = record(outcome={"status": "failed", "code": "validation_failed", "reason": "exit 1"})
        self.assertIn("outcome failed (validation_failed: exit 1)", self.judge(run(value=failed))[0])

    def test_cleanup_that_isnt_confirmed_fails(self):
        value = record(cleanup={"status": "unconfirmed", "reason": "lease still held"})
        self.assertIn("cleanup unconfirmed: lease still held", self.judge(run(value=value))[0])

    def test_an_old_recovery_point_fails(self):
        value = record(archives=[{"volume": "/data", "manifest": "m", "taken_at_unix_ms": (NOW - 600) * 1000}])
        self.assertIn("600 s old, over the 540 s bound", self.judge(run(value=value))[0])

    def test_the_oldest_archive_is_the_recovery_point(self):
        value = record(archives=[{"taken_at_unix_ms": (NOW - 100) * 1000}, {"taken_at_unix_ms": (NOW - 300) * 1000}])
        self.assertEqual(rehearsal.recovery_point(value), ((NOW - 300) * 1000, 300))

    def test_no_record_fails_with_stderr(self):
        details = self.judge(run(exit=1, value=None, error="error: rehearsal: the store holds no readable archive"))
        self.assertIn("printed no record (exit 1): error: rehearsal: the store holds no readable archive", details[0])

    def test_a_production_restart_or_a_shrunken_sequence_fails(self):
        details = self.judge(run(after={"instance": "rb-a-1 default__soak-vault-0 77", "lines": 950}))
        self.assertIn("production's instance changed", details[0])
        details = self.judge(run(at=NOW + 1, after={"instance": "rb-a-1 default__soak-vault-0 41", "lines": 10}))
        self.assertIn("production's sequence shrank (900 -> 10 lines)", details[0])

    def test_production_that_couldnt_be_read_fails(self):
        details = self.judge(run(before={"instance": "", "lines": None}))
        self.assertIn("couldn't be read", details[0])

    def test_a_copy_outside_a_leased_namespace_fails(self):
        self.assertIn("not a leased rbtest- namespace", self.judge(run(value=record(scratch_namespace="default")))[0])


class Listed(unittest.TestCase):
    def test_a_rehearsal_running_past_its_lease_is_abandoned_once(self):
        state = {}
        running = record(outcome={"status": "running"}, lease_expires_at_unix_ms=(NOW - 60) * 1000)
        document = {"rehearsals": [running, record(id="fedcba9876543210")]}
        found = rehearsal.judge_list(state, document, NOW)
        self.assertEqual([item["check"] for item in found], ["rehearsal-abandoned"])
        self.assertEqual(rehearsal.judge_list(state, document, NOW), [])

    def test_a_running_rehearsal_inside_its_lease_is_fine(self):
        running = record(outcome={"status": "running"}, lease_expires_at_unix_ms=(NOW + 60) * 1000)
        self.assertEqual(rehearsal.judge_list({}, {"rehearsals": [running]}, NOW), [])

    def test_a_record_marked_abandoned_fails(self):
        marked = record(outcome={"status": "failed", "code": "abandoned", "reason": "x"})
        self.assertEqual(len(rehearsal.judge_list({}, {"rehearsals": [marked]}, NOW)), 1)


class Store(unittest.TestCase):
    def test_an_empty_store_fails_once_an_hour_after_the_first_listing(self):
        state = {}
        self.assertEqual(rehearsal.judge_store(state, [], NOW), [])
        self.assertEqual(rehearsal.judge_store(state, [], NOW + 3600), [])
        found = rehearsal.judge_store(state, [{"manifest": "m", "error": {"code": "manifest_unreadable"}}], NOW + 3601)
        self.assertEqual([item["check"] for item in found], ["rehearsal-store"])
        self.assertEqual(rehearsal.judge_store(state, [], NOW + 7200), [])
        self.assertEqual(rehearsal.gates(dict(state, runs_ok=1), {"schedule": "compressed"}, 0)[0]["verdict"], "FAIL")

    def test_a_readable_archive_passes_and_no_listing_is_no_finding(self):
        state = {}
        self.assertEqual(rehearsal.judge_store(state, [{"manifest": "m"}], NOW + 9000), [])
        self.assertEqual(state["store_archives"], 1)
        self.assertEqual(rehearsal.judge_store({}, None, NOW), [])


class Gates(unittest.TestCase):
    def test_the_lane_is_on_probation_and_owes_a_rehearsal_every_fourth_cycle(self):
        self.assertTrue(rehearsal.PROBATION)
        self.assertEqual(rehearsal.required({"tier": "final"}), {"feature:rehearsal:rehearse": 2})
        self.assertEqual(rehearsal.required({"schedule": "compressed"}), {"feature:rehearsal:rehearse": 1})

    def test_the_bound_follows_the_snapshot_interval(self):
        self.assertEqual(rehearsal.point_bound("compressed"), 540)
        self.assertEqual(rehearsal.point_bound("full"), 2100)

    def test_rows(self):
        metadata = {"schedule": "compressed"}
        self.assertEqual(rehearsal.gates({"runs_ok": 1}, metadata, 0)[0]["verdict"], "PASS")
        self.assertEqual(rehearsal.gates({"runs_ok": 1, "abandoned": 1}, metadata, 0)[0]["verdict"], "FAIL")
        self.assertEqual(rehearsal.gates({}, metadata, 0)[0]["verdict"], "FAIL")


# A stand-in for feature_rehearsal_cycle: `rel` records its arguments and
# the AWS endpoint it saw, and prints a record; production is read twice.
STUBS = r"""
vm=(x rb-a-1 rb-a-2 rb-a-3); down=(0 0 0 0); schedule=compressed
event() { echo "event $*"; }
feature_done() { echo "done $*"; }
s3_credentials() { printf 'key\nsecret\n' > "$evidence/.credentials"; echo "$evidence/.credentials"; }
s3_port() { echo 12345; }
instances_json() { echo '[{"node": "rb-a-1", "id": "default__soak-vault-0", "pid": 41, "app_name": "soak-vault", "namespace": "default", "state": "running"}]'; }
node_exec() { echo 900; }
rel() {
    printf '%s\n' "$@" > "$evidence/rel.args"
    echo "$AWS_ENDPOINT $AWS_ACCESS_KEY_ID budget=$rel_budget" > "$evidence/rel.env"
    [ "${REHEARSE:-ok}" = ok ] || { echo 'error: rehearsal: no archive' >&2; return 1; }
    echo '{"outcome": {"status": "passed"}}'
}
"""


class Cycle(unittest.TestCase):
    def cycle(self, index=2, **env):
        with tempfile.TemporaryDirectory() as evidence:
            result = subprocess.run(
                ["bash", "-c", f'repository="{RELEASE.parent.parent}"; . "{HOOKS}"; {STUBS} feature_rehearsal_cycle {index}'],
                capture_output=True, text=True, timeout=60,
                env={"PATH": "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin", "evidence": evidence,
                     "AWS_PROFILE": "mine", **env})
            self.assertEqual(result.returncode, 0, result.stderr)
            directory = Path(evidence)
            runs = directory / "rehearsal" / "runs.jsonl"
            read = lambda name: (directory / name).read_text() if (directory / name).exists() else ""
            return (result.stdout, [json.loads(line) for line in runs.read_text().splitlines()] if runs.exists() else [],
                    read("rel.args"), read("rel.env"))

    def test_a_rehearsal_runs_from_the_mac_against_the_bucket_with_the_validation_last(self):
        stdout, [entry], arguments, environment = self.cycle()
        lines = arguments.splitlines()
        self.assertEqual(lines[:5], ["--output", "json", "snapshot", "rehearse", "soak-vault"])
        self.assertIn("s3://soak-volumes/volumes", lines)
        self.assertEqual(lines[lines.index("--validate"):][:3], ["--validate", "sh", "-c"])
        self.assertEqual(lines[-1], "awk '$1 != NR { bad = 1; exit } END { exit bad || NR == 0 }' /data/seq")
        self.assertEqual(environment.strip(), "http://127.0.0.1:12345 key budget=540")
        self.assertEqual(entry["record"], {"outcome": {"status": "passed"}})
        self.assertEqual(entry["before"], {"instance": "rb-a-1 default__soak-vault-0 41", "lines": 900})
        self.assertEqual(entry["point_bound"], 540)
        self.assertIn("done rehearsal rehearse cycle 2", stdout)

    def test_a_refused_rehearsal_is_recorded_with_its_error(self):
        stdout, [entry], _, _ = self.cycle(REHEARSE="refused")
        self.assertIsNone(entry["record"])
        self.assertEqual(entry["error"], "error: rehearsal: no archive")
        self.assertIn("feature:rehearsal:rehearse --verdict fail", stdout)

    def test_other_cycles_do_nothing(self):
        self.assertEqual(self.cycle(index=1)[:2], ("", []))

    def test_the_validation_passes_a_whole_sequence_and_fails_a_broken_one(self):
        script = subprocess.run(["bash", "-c", f'repository=x; . "{HOOKS}"; printf "%s\\n" "${{rehearsal_validate[@]}}"'],
                                capture_output=True, text=True, check=True).stdout.splitlines()
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "seq"
            for text, code in (("1\n2\n3\n", 0), ("1\n3\n", 1), ("", 1)):
                path.write_text(text)
                command = script[2].replace("/data/seq", str(path))
                self.assertEqual(subprocess.run(["sh", "-c", command]).returncode, code, text)

    def test_the_hooks_are_valid_bash(self):
        result = subprocess.run(["bash", "-n", str(HOOKS)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
