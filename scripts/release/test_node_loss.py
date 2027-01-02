"""The 0.4.2 lanes' shared pieces (node_loss.py, sustained/node-loss.sh),
without a cluster: the write ledger's summary, run by the real awk over
ledgers written the way soak-standby writes them, and the readers of what
the cluster says."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

import node_loss
import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
SHARED = RELEASE / "sustained" / "node-loss.sh"
BOOT_A, BOOT_B = "a" * 36, "b" * 36
BASE = 1_790_000_000


def ledger(*runs):
    """Ledger text from (first, last, boot, run, first_t) runs; a short
    first_t counts from BASE, so every time has the ten digits the writer's
    have."""
    lines = []
    for first, last, boot, run, first_t in runs:
        first_t = first_t if first_t >= 10**9 else BASE + first_t
        lines += [f"{seq} {boot} {run} {first_t + seq - first}" for seq in range(first, last + 1)]
    return "\n".join(lines) + "\n"


def summarise(text):
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "ledger"
        path.write_text(text)
        result = subprocess.run(["awk", node_loss.LEDGER_SUMMARY, str(path)], capture_output=True, text=True,
                                check=True)
    return result.stdout


class BtrfsAtBoot(unittest.TestCase):
    """The loop-mounted Btrfs volumes come back writable after a power cut.

    A mount that systemd starts before the root filesystem is remounted
    read-write opens its loop file read-only, so the whole filesystem comes
    up `ro` and Bun can't start on it ("cannot retire artifacts ...:
    Read-only file system"): the failover-recovery profile's first power-off
    on 29 December 2026 found a rebooted old home that never came back."""

    def fstab_lines(self, path):
        return [line for line in path.read_text().splitlines() if "# fstab-entry" in line]

    def test_an_older_entry_is_replaced_not_kept(self):
        # The soak's line, run on a copy of a node's fstab that has the
        # entry an older harness wrote: one entry for the mount, the new one.
        line = self.fstab_lines(SHARED)[0]
        with tempfile.TemporaryDirectory() as directory:
            fstab = Path(directory) / "fstab"
            fstab.write_text("LABEL=root / ext4 defaults 0 1\n"
                             "/img /mnt/v btrfs loop,x-systemd.before=reliaburger.service 0 0\n")
            subprocess.run(["bash", "-c", f"image=/img mount=/mnt/v; {line}"], check=True,
                           env=dict(os.environ, FSTAB=str(fstab)))
            entries = [entry for entry in fstab.read_text().splitlines() if " /mnt/v btrfs " in entry]
            self.assertEqual(len(entries), 1, fstab.read_text())
            self.assertIn("x-systemd.after=systemd-remount-fs.service", entries[0])
            self.assertIn("LABEL=root / ext4", fstab.read_text())

    def test_every_fstab_entry_waits_for_the_root_to_be_writable(self):
        for path in (SHARED, RELEASE / "qualify-failover-recovery.sh"):
            lines = self.fstab_lines(path)
            self.assertTrue(lines, path)
            for line in lines:
                self.assertIn("x-systemd.after=systemd-remount-fs.service", line, path)
                self.assertIn("x-systemd.before=reliaburger.service", line, path)


class Summary(unittest.TestCase):
    def test_one_writer_then_another_after_a_failover_is_two_runs_and_no_problem(self):
        text = ledger((1, 100, BOOT_A, "r1", 1000), (101, 150, BOOT_B, "r2", 1300))
        summary = node_loss.parse_summary(summarise(text))
        self.assertEqual([(run["run"], run["first"], run["last"], run["last_t"]) for run in summary["runs"]],
                         [("r1", 1, 100, BASE + 1099), ("r2", 101, 150, BASE + 1349)])
        self.assertEqual(summary["lines"], 150)
        self.assertEqual(node_loss.ledger_problems(summary), [])

    def test_a_run_that_writes_again_after_another_started_is_two_writers(self):
        text = ledger((1, 10, BOOT_A, "r1", 1000), (11, 20, BOOT_B, "r2", 1020), (21, 30, BOOT_A, "r1", 1030))
        problems = node_loss.ledger_problems(node_loss.parse_summary(summarise(text)))
        self.assertTrue(any("run r1 wrote again" in problem for problem in problems), problems)

    def test_runs_whose_times_overlap_are_two_writers(self):
        text = ledger((1, 50, BOOT_A, "r1", 1000), (51, 60, BOOT_B, "r2", 1010))
        problems = node_loss.ledger_problems(node_loss.parse_summary(summarise(text)))
        self.assertTrue(any(problem.startswith("two writers: run r2") for problem in problems), problems)

    def test_a_restart_on_the_same_node_is_a_new_run_and_no_problem(self):
        text = ledger((1, 10, BOOT_A, "r1", 1000), (11, 20, BOOT_A, "r2", 1015))
        self.assertEqual(node_loss.ledger_problems(node_loss.parse_summary(summarise(text))), [])

    def test_a_gap_and_a_repeat_are_named(self):
        text = ledger((1, 5, BOOT_A, "r1", 1000)) + f"7 {BOOT_A} r1 {BASE + 1006}\n7 {BOOT_A} r1 {BASE + 1007}\n"
        summary = node_loss.parse_summary(summarise(text))
        self.assertEqual((summary["gaps"], summary["dups"]), (1, 1))
        self.assertIn("1 gaps, 1 repeats, first at 6:5->7", node_loss.ledger_problems(summary)[0])

    def test_one_torn_last_line_is_allowed_and_two_are_not(self):
        text = ledger((1, 5, BOOT_A, "r1", 1000)) + "6 aaaa\n"
        self.assertEqual(node_loss.ledger_problems(node_loss.parse_summary(summarise(text))), [])
        summary = node_loss.parse_summary(summarise(text + "7\n"))
        self.assertIn("2 torn lines", node_loss.ledger_problems(summary)[0])

    def test_a_line_cut_short_in_its_time_is_torn(self):
        text = ledger((1, 5, BOOT_A, "r1", 1_790_000_000)) + f"6 {BOOT_A} r1 17900\n"
        self.assertEqual(node_loss.parse_summary(summarise(text))["torn"], 1)

    def test_no_answer_is_no_summary(self):
        self.assertIsNone(node_loss.parse_summary(""))
        self.assertIsNone(node_loss.parse_summary("error: no instance\n"))

    def test_the_manifest_writes_the_lines_the_summary_reads(self):
        # The writer's own loop, run on the host for three lines: the same
        # four fields the summary takes.
        manifest = subprocess.run(["bash", "-c", f'. "{SHARED}"; node_loss_standby_manifest'],
                                  capture_output=True, text=True, check=True).stdout
        self.assertIn('echo "$n $boot $run $(date +%s)" >> "$f"', manifest)
        self.assertIn("awk 'NF == 4 && length($4) == 10'", manifest)
        self.assertIn('max_loss = "3m"', manifest)


class Readers(unittest.TestCase):
    def test_the_standby_evidence_is_found_by_app_and_namespace(self):
        rows = [{"app": "soak-standby", "namespace": "other", "standby": {"state": "lost"}},
                {"app": "soak-standby", "namespace": "default",
                 "standby": {"node": "n3", "state": "current", "copy_age_secs": 40, "max_loss_secs": 120}}]
        self.assertEqual(node_loss.standby_evidence(rows)["node"], "n3")
        self.assertIsNone(node_loss.standby_evidence([{"app": "soak-standby", "namespace": "default"}]))
        self.assertIsNone(node_loss.standby_evidence({"error": "x"}))

    def test_the_stale_alert_is_firing_pending_or_inactive(self):
        alerts = {"alerts": [{"rule_name": "standby_stale", "labels": {"app": "default/soak-standby"},
                              "state": "pending"},
                             {"rule_name": "standby_stale", "labels": {"app": "default/other"}, "state": "firing"}]}
        self.assertEqual(node_loss.alert_state(alerts), "pending")
        self.assertEqual(node_loss.alert_state({"alerts": []}), "inactive")

    def test_failover_records_are_picked_out_oldest_first(self):
        moves = {"moves": [{"id": 9, "mode": "failover", "failover": {}, "requested_at_unix_ms": 9},
                           {"id": 3, "mode": "cold", "requested_at_unix_ms": 1},
                           {"id": 4, "mode": "failover", "failover": {}, "requested_at_unix_ms": 4}]}
        self.assertEqual([move["id"] for move in node_loss.failover_moves(moves)], [4, 9])

    def test_serving_counts_leave_out_the_lost_node(self):
        instances = [{"node": "n1", "app_name": "web", "namespace": "default", "state": "ready"},
                     {"node": "n2", "app_name": "web", "namespace": "default", "state": "running"},
                     {"node": "n2", "app_name": "db", "namespace": "default", "state": "starting"}]
        self.assertEqual(node_loss.ready_counts(instances, exclude=["n1"]), {"default/web": 1, "default/db": 0})
        self.assertEqual(node_loss.instance_of(instances, "web"), "n1 None None")
        self.assertEqual(node_loss.instance_of(instances, "web", exclude=["n1"]), "n2 None None")

    def test_the_helper_prints_what_the_shell_reads(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "apps.json"
            path.write_text(json.dumps([{"app": "soak-standby", "namespace": "default", "standby": {"state": "seeding"}}]))
            result = subprocess.run(["python3", str(RELEASE / "node_loss.py"), "standby", str(path)],
                                    capture_output=True, text=True, check=True)
        self.assertEqual(json.loads(result.stdout), {"state": "seeding"})

    def test_copies_kept_aside_are_summed_up_on_the_node(self):
        # gsh_in runs the script locally: the awk program travels inside it.
        with tempfile.TemporaryDirectory() as directory:
            aside = Path(directory) / "default" / "soak-standby" / "data.move-tombstone-m7-e0"
            aside.mkdir(parents=True)
            (aside / "ledger").write_text(ledger((1, 3, BOOT_A, "r1", 1000)))
            (Path(directory) / "default" / "soak-standby" / "data").mkdir()
            result = subprocess.run(
                ["bash", "-c", f'repository="{RELEASE.parent.parent}"; . "{SHARED}"; NODE_LOSS_MOUNT="{directory}"; '
                               'gsh_in() { bash -s; }; node_loss_tombstones 1'],
                capture_output=True, text=True, check=True)
        self.assertEqual(result.stdout.splitlines()[0], f"@@ {aside}/ledger")
        self.assertIn(f"RUN r1 {BOOT_A} 1 3 {BASE + 1000} {BASE + 1002} 3", result.stdout)

    def test_the_shared_hooks_are_valid_bash(self):
        result = subprocess.run(["bash", "-n", str(SHARED)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


class Plan(unittest.TestCase):
    """The real harness's --plan: each 0.4.2 lane's slots owe at least what
    its checks require, in a fast tier and a final."""

    def test_the_plan_owes_what_the_lanes_require(self):
        lanes = ("failover", "rehearsal", "resilience", "standby")
        modules = checker.feature_modules()
        for tier, metadata in (("fast", {"schedule": "compressed"}), ("final", {"tier": "final"})):
            with self.subTest(tier=tier):
                result = subprocess.run([str(RELEASE / "qualify-jobs-sustained.sh"), "--tier", tier, "--plan"],
                                        capture_output=True, text=True, timeout=120,
                                        env=dict(os.environ, RELIABURGER_SOAK_CAFFEINATED="1"))
                self.assertEqual(result.returncode, 0, result.stderr)
                planned = {}
                for line in result.stdout.splitlines():
                    words = line.split()
                    if line.startswith("plan: cycle ") and words[3] == "feature" and words[4] in lanes:
                        for item in words[5:]:
                            planned[item] = planned.get(item, 0) + 1
                for lane in lanes:
                    for item, need in modules[lane].required(metadata).items():
                        self.assertGreaterEqual(planned.get(item, 0), need, item)


if __name__ == "__main__":
    unittest.main()
