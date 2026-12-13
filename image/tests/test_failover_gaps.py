"""Tests for failover_gaps.py, the QEMU failover lane's judge (#2109)."""

import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import failover_gaps  # noqa: E402


class LongestGap(unittest.TestCase):
    def test_the_gap_runs_from_the_fault_to_the_first_answer_after_it(self):
        samples = failover_gaps.parse_log(
            "1000 ok 404\n"
            "2000 ok 404\n"  # the fault is at 2500
            "3000 fail timed out\n"
            "9000 fail refused\n"
            "11500 ok 404\n"
            "11700 ok 404\n"
        )
        self.assertEqual(failover_gaps.longest_gap(samples, 2500), 9.0)

    def test_a_later_longer_gap_counts_too(self):
        samples = failover_gaps.parse_log("3000 ok 200\n4000 fail x\n9000 ok 200\n")
        self.assertEqual(failover_gaps.longest_gap(samples, 2500), 6.0)

    def test_no_answer_after_the_fault_is_no_gap_at_all(self):
        samples = failover_gaps.parse_log("1000 ok 404\n3000 fail refused\n")
        self.assertIsNone(failover_gaps.longest_gap(samples, 2500))

    def test_lines_it_cannot_read_are_skipped(self):
        samples = failover_gaps.parse_log("garbage\n\n4000 ok 404\n")
        self.assertEqual(samples, [(4000, True)])

    def test_the_command_fails_over_budget_and_passes_within_it(self):
        with tempfile.TemporaryDirectory() as directory:
            log = os.path.join(directory, "probe.log")
            with open(log, "w", encoding="utf-8") as out:
                out.write("1000 ok 404\n12000 ok 404\n")
            self.assertEqual(failover_gaps.main(["gap", log, "1000", "15"]), 0)
            self.assertEqual(failover_gaps.main(["gap", log, "1000", "10"]), 1)
            self.assertEqual(failover_gaps.main(["gap", log, "13000", "15"]), 1)


class HolderOf(unittest.TestCase):
    LISTING = {
        "addresses": [
            {"name": "front", "holder": "trio-2", "generation": 3},
            {"name": "back", "holder": None, "generation": 1},
        ],
        "from_leader": True,
    }

    def test_the_holder_is_read_bare_or_from_the_envelope(self):
        self.assertEqual(failover_gaps.holder_of(self.LISTING, "front"), "trio-2")
        wrapped = {"ok": True, "data": self.LISTING}
        self.assertEqual(failover_gaps.holder_of(wrapped, "front"), "trio-2")

    def test_an_unheld_or_unknown_address_has_no_holder(self):
        self.assertIsNone(failover_gaps.holder_of(self.LISTING, "back"))
        self.assertIsNone(failover_gaps.holder_of(self.LISTING, "nope"))
        self.assertIsNone(failover_gaps.holder_of([], "front"))

    def test_the_command_prints_the_holder_or_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "listing.json")
            with open(path, "w", encoding="utf-8") as out:
                json.dump(self.LISTING, out)
            self.assertEqual(failover_gaps.main(["holder", path, "front"]), 0)
            self.assertEqual(failover_gaps.main(["holder", path, "back"]), 1)


if __name__ == "__main__":
    unittest.main()
