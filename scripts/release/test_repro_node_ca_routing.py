"""The #2713 reproduction's summariser turns probe lines into runs and a verdict.

A run must survive the successes a half-broken route lets through, must not
swallow two separate outages, and only a run after a rotation began may
count as reproducing the bug.
"""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from repro_node_ca_routing import attribute, failure_runs, summarise, verdict

SCRIPT = Path(__file__).resolve().with_name("repro_node_ca_routing.py")


def sample(ts, status, node=None, error=None):
    return dict(ts=ts, status=status, node=node, hostname=f"lima-{node}" if node else None, error=error)


def steady(start, end, status, node=None, step=0.2):
    rows, ts = [], start
    while ts < end - 1e-9:
        rows.append(sample(round(ts, 3), status, node))
        ts += step
    return rows


ROTATE = dict(ts=100.0, kind="rotate", round=1)
FINALISE = dict(ts=122.0, kind="finalise", round=1)


class FailureRuns(unittest.TestCase):
    def test_all_2xx_has_no_runs(self):
        self.assertEqual(failure_runs(steady(0, 10, 200, "n3"), gap=5), [])

    def test_one_outage_is_one_run_with_its_bounds_and_codes(self):
        rows = steady(0, 10, 200, "n3") + steady(10, 20, 503) + steady(20, 30, 200, "n3")
        runs = failure_runs(rows, gap=5)
        self.assertEqual(len(runs), 1)
        self.assertEqual(runs[0]["start"], 10)
        self.assertAlmostEqual(runs[0]["end"], 19.8)
        self.assertEqual(runs[0]["failures"], 50)
        self.assertEqual(runs[0]["statuses"], {"503": 50})
        self.assertEqual(runs[0]["ok_between"], 0)

    def test_successes_between_close_failures_stay_in_the_run(self):
        # One backend cut off: every other request fails.
        rows = []
        for index in range(20):
            rows.append(sample(index * 0.4, 503))
            rows.append(sample(index * 0.4 + 0.2, 200, "n2"))
        runs = failure_runs(rows, gap=5)
        self.assertEqual(len(runs), 1)
        self.assertEqual(runs[0]["failures"], 20)
        # The success after the last failure is outside the run.
        self.assertEqual(runs[0]["ok_between"], 19)
        self.assertEqual(runs[0]["ok_nodes"], {"n2": 19})

    def test_failures_further_apart_than_the_gap_are_two_runs(self):
        rows = steady(0, 2, 503) + steady(2, 20, 200, "n3") + steady(20, 22, 502)
        runs = failure_runs(rows, gap=5)
        self.assertEqual([run["statuses"] for run in runs], [{"503": 10}, {"502": 10}])
        self.assertEqual(runs[1]["ok_between"], 0)

    def test_transport_errors_and_answering_nodes_are_counted(self):
        rows = [sample(1, 0, error="URLError: refused"), sample(1.2, 0, error="URLError: refused"),
                sample(1.4, 500, node="n3")]
        run, = failure_runs(rows, gap=5)
        self.assertEqual(run["statuses"], {"0": 2, "500": 1})
        self.assertEqual(run["errors"], {"URLError: refused": 2})
        self.assertEqual(run["failed_nodes"], {"n3": 1})

    def test_unsorted_input_is_read_in_time_order(self):
        rows = list(reversed(steady(0, 4, 503)))
        run, = failure_runs(rows, gap=5)
        self.assertEqual(run["start"], 0)
        self.assertEqual(run["failures"], 20)


class Verdict(unittest.TestCase):
    def test_a_run_after_the_finalise_reproduces(self):
        rows = steady(0, 180, 200, "n3") + steady(181, 300, 503) + steady(300, 400, 200, "n3")
        runs = failure_runs(rows, gap=5)
        self.assertEqual(verdict(runs, [ROTATE, FINALISE], min_failures=5), "REPRODUCED")
        event, after = attribute(runs[0], [ROTATE, FINALISE])
        self.assertEqual(event["kind"], "finalise")
        self.assertAlmostEqual(after, 59.0)

    def test_a_baseline_run_does_not_reproduce(self):
        runs = failure_runs(steady(10, 30, 503) + steady(30, 400, 200, "n3"), gap=5)
        self.assertEqual(verdict(runs, [ROTATE, FINALISE], min_failures=5), "NOT REPRODUCED")
        self.assertEqual(attribute(runs[0], [ROTATE, FINALISE]), (None, None))

    def test_a_blip_under_the_minimum_does_not_reproduce(self):
        rows = steady(100, 200, 200, "n3") + [sample(200.1, 503), sample(200.3, 503)] + steady(200.4, 300, 200, "n3")
        runs = failure_runs(rows, gap=5)
        self.assertEqual(len(runs), 1)
        self.assertEqual(verdict(runs, [ROTATE, FINALISE], min_failures=5), "NOT REPRODUCED")

    def test_no_rotation_means_not_reproduced(self):
        runs = failure_runs(steady(0, 10, 503), gap=5)
        self.assertEqual(verdict(runs, [], min_failures=5), "NOT REPRODUCED")


class Summary(unittest.TestCase):
    def test_text_names_the_run_its_codes_and_the_verdict(self):
        rows = steady(0, 180, 200, "n3") + steady(181, 191, 503) + steady(191, 200, 200, "n3")
        lines, data = summarise(rows, [ROTATE, FINALISE], gap=5, min_failures=5)
        text = "\n".join(lines)
        self.assertIn("503 x50", text)
        self.assertIn("59 s after the finalise of round 1", text)
        self.assertTrue(lines[-1].startswith("verdict: REPRODUCED"))
        self.assertEqual(data["runs"][0]["after_round"], 1)
        self.assertEqual(data["ok"], len(rows) - 50)

    def test_the_command_exits_2_when_reproduced_and_0_when_not(self):
        with tempfile.TemporaryDirectory() as directory:
            probe, events, out = (Path(directory) / name for name in ("probe.jsonl", "events.jsonl", "s.json"))
            events.write_text("".join(json.dumps(event) + "\n" for event in (ROTATE, FINALISE)))
            good = steady(0, 300, 200, "n3")
            probe.write_text("".join(json.dumps(row) + "\n" for row in good) + '{"ts": 1, "sta')
            command = [sys.executable, str(SCRIPT), "summarise", "--probe", str(probe), "--events", str(events),
                       "--json", str(out)]
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("verdict: NOT REPRODUCED", result.stdout)
            self.assertEqual(json.loads(out.read_text())["verdict"], "NOT REPRODUCED")
            probe.write_text("".join(json.dumps(row) + "\n" for row in good + steady(200, 210, 503)))
            result = subprocess.run(command, capture_output=True, text=True)
            self.assertEqual(result.returncode, 2, result.stderr)
            self.assertIn("verdict: REPRODUCED", result.stdout)


if __name__ == "__main__":
    unittest.main()
