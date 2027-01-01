"""Tests for the edit-to-verdict timeline: marks, stages and statistics (#3373)."""
import unittest

import edit_timeline as timeline


def stop_first_samples():
    """One edit on the process runtime: a host app with a port, so the old
    instance goes before the new one starts."""
    return {
        "start": 100.0,
        "verdict": 110.0,
        "node": "gym-1",
        "rollouts": [[99.9, "old", True], [100.1, "new", False], [108.0, "new", True]],
        "status": [
            [99.9, {"web-0": "ready"}],
            [103.0, {"web-0": "stopping"}],
            [103.2, {}],
            [103.3, {"web-g1-0": "starting"}],
            [103.4, {"web-g1-0": "ready"}],
        ],
        "operations": [[99.9, {}], [102.9, {"deploy-1": False}], [103.5, {"deploy-1": True}]],
        "reports": {"gym-1": [98.0, 103.0, 107.0], "gym-2": [107.9]},
        "resolve": {
            "gym-1": [[99.9, {"web-0": True}], [103.4, {"web-g1-0": True}]],
            "gym-2": [[99.9, {"web-0": True}], [109.0, {"web-g1-0": True}]],
        },
        "log": [[101.5, "scheduler: rollout 2 started (Deploy, max_surge 0, max_unavailable 1), "
                        "granted gym-1 (surge 0, unavailable 1)"]],
    }


def surge_first_samples():
    """One edit on runc: the new instance is routed everywhere, then the old
    one is withdrawn everywhere, drained and stopped."""
    return {
        "start": 0.0,
        "verdict": 20.0,
        "node": "node-1",
        "rollouts": [[-0.1, "old", True], [0.1, "new", False], [18.0, "new", True]],
        "status": [
            [-0.1, {"web-0": "ready"}],
            [3.0, {"web-0": "ready", "web-g1-0": "starting"}],
            [10.0, {"web-0": "stopping", "web-g1-0": "starting"}],
            [12.0, {"web-0": "exited", "web-g1-0": "starting"}],
            [13.1, {"web-g1-0": "ready"}],
        ],
        "operations": [[-0.1, {}], [2.5, {"deploy-1": False}], [13.0, {"deploy-1": True}]],
        "reports": {"node-1": [1.0, 6.0, 11.0, 16.5]},
        "resolve": {
            "node-1": [[-0.1, {"web-0": True}], [8.5, {"web-0": True, "web-g1-0": True}],
                       [10.0, {"web-g1-0": True}]],
            "node-2": [[-0.1, {"web-0": True}], [9.0, {"web-0": True, "web-g1-0": True}],
                       [11.0, {"web-g1-0": True}]],
        },
        "log": [[1.5, "scheduler: rollout 2 started (Deploy, max_surge 1, max_unavailable 0), "
                      "granted node-1 (surge 1, unavailable 0)"]],
    }


class Marks(unittest.TestCase):
    def test_a_stop_first_edit_is_read_boundary_by_boundary(self):
        marks = timeline.marks_from(stop_first_samples())
        self.assertEqual(marks, {
            "start": 100.0, "accepted": 100.1, "granted": 101.5, "picked_up": 102.9,
            "old_retiring": 103.0, "others_dropped": 109.0, "old_gone": 103.2, "new_seen": 103.3,
            "new_started": 103.3,
            "new_ready": 103.4, "deploy_done": 103.5, "first_report": None, "reported": 107.0,
            "released": 108.0, "routed": 109.0, "verdict": 110.0,
        })
        self.assertEqual(timeline.style_of(marks), "stop-first")

    def test_only_the_apps_own_node_counts_as_the_report_the_leader_acts_on(self):
        samples = stop_first_samples()
        samples["reports"] = {"gym-2": [107.9]}
        self.assertIsNone(timeline.marks_from(samples)["reported"])

    def test_a_report_after_the_release_is_not_the_one_it_used(self):
        samples = stop_first_samples()
        samples["reports"]["gym-1"].append(108.5)
        self.assertEqual(timeline.marks_from(samples)["reported"], 107.0)

    def test_a_surge_first_edit_is_recognised(self):
        marks = timeline.marks_from(surge_first_samples())
        self.assertEqual(timeline.style_of(marks), "surge-first")
        self.assertEqual(marks["new_started"], 3.0)
        self.assertEqual(marks["first_report"], 6.0)
        self.assertEqual(marks["old_gone"], 12.0)
        self.assertEqual(marks["others_dropped"], 11.0)
        self.assertEqual(marks["reported"], 16.5)

    def test_the_report_that_routed_the_new_instance_is_the_last_one_before_it(self):
        samples = surge_first_samples()
        # It started, but hadn't passed its check, when this report left.
        samples["reports"]["node-1"] = [3.1, 8.1, 13.1, 16.5]
        self.assertEqual(timeline.marks_from(samples)["first_report"], 8.1)

    def test_a_log_that_stamps_its_lines_is_read_by_its_own_clock(self):
        # journald passes lines on up to 250 ms late, and its machine's clock
        # isn't ours, so only the time between two of its lines counts. The
        # rollouts poll saw the second of them happen.
        samples = surge_first_samples()
        samples["log"] = [
            [1.9, "5000.0 node-1 bun[1]: scheduler: rollout of default/web: rollout 2 started (...)"],
            [18.3, "5016.6 node-1 bun[1]: scheduler: rollout of default/web: finished node-1; completed"],
        ]
        self.assertAlmostEqual(timeline.marks_from(samples)["granted"], 1.4)

    def test_what_was_never_seen_is_none_not_a_guess(self):
        samples = stop_first_samples()
        samples["log"] = []
        self.assertIsNone(timeline.marks_from(samples)["granted"])


class Stages(unittest.TestCase):
    def check_whole(self, samples):
        marks = timeline.marks_from(samples)
        stages = timeline.stages_of(marks)
        self.assertAlmostEqual(sum(stage["seconds"] for stage in stages),
                               marks["verdict"] - marks["start"])
        self.assertTrue(all(stage["seconds"] >= 0 for stage in stages))
        return {stage["name"]: round(stage["seconds"], 3) for stage in stages}

    def test_the_stages_of_a_stop_first_edit_add_up_to_the_whole(self):
        self.assertEqual(self.check_whole(stop_first_samples()), {
            "accept": 0.1, "grant": 1.4, "pick-up": 1.4, "old-stops": 0.3, "new-starts": 0.2,
            "deploy-ends": 0.1, "report": 3.5, "release": 1.0, "routes": 1.0, "client": 1.0,
        })

    def test_the_stages_of_a_surge_first_edit_add_up_to_the_whole(self):
        self.assertEqual(self.check_whole(surge_first_samples()), {
            "accept": 0.1, "grant": 1.4, "pick-up": 1.0, "new-starts": 0.5,
            "routed-report": 3.0, "routed-rest": 4.0, "withdrawal": 1.0, "old-stops": 1.0,
            "address-release": 1.0, "report": 3.5, "release": 1.5, "routes": 0.0, "client": 2.0,
        })

    def test_a_boundary_nobody_saw_joins_its_stage_to_the_next(self):
        samples = stop_first_samples()
        samples["log"] = []
        stages = self.check_whole(samples)
        self.assertEqual(stages["grant+pick-up"], 2.8)
        self.assertNotIn("grant", stages)

    def test_boundaries_seen_out_of_order_never_give_a_negative_stage(self):
        samples = stop_first_samples()
        samples["resolve"]["gym-2"][-1][0] = 107.5  # routed before the release was seen
        self.assertEqual(self.check_whole(samples)["routes"], 0.0)

    def test_an_edit_with_no_new_instance_is_refused(self):
        samples = stop_first_samples()
        samples["status"] = samples["status"][:1]
        with self.assertRaisesRegex(timeline.TimelineError, "no new instance"):
            timeline.stages_of(timeline.marks_from(samples))


class Waits(unittest.TestCase):
    def test_a_wait_adds_up_every_stage_it_is_in(self):
        waits = timeline.waits_of(timeline.stages_of(timeline.marks_from(stop_first_samples())))
        self.assertAlmostEqual(waits[2], 2.4)  # the tick twice
        self.assertAlmostEqual(waits[3], 2.4)  # the placement poll twice
        self.assertAlmostEqual(waits[8], 3.5)

    def test_waits_the_rollout_never_takes_are_absent_not_zero(self):
        waits = timeline.waits_of(timeline.stages_of(timeline.marks_from(stop_first_samples())))
        self.assertEqual({4, 5, 7} & set(waits), set())

    def test_every_wait_the_issue_lists_has_a_stage(self):
        listed = {wait for stages in timeline.STAGES.values() for stage in stages
                  for wait in stage.waits}
        self.assertEqual(listed, set(timeline.WAITS))
        self.assertEqual(set(timeline.WAITS), set(range(1, 10)))


class Statistics(unittest.TestCase):
    def test_nearest_rank_p95_is_a_value_that_was_measured(self):
        values = [float(value) for value in range(1, 21)]
        summary = timeline.summarise(values)
        self.assertEqual(summary["n"], 20)
        self.assertEqual(summary["median"], 10.5)
        self.assertEqual(summary["p95"], 19.0)
        self.assertEqual((summary["min"], summary["max"]), (1.0, 20.0))

    def test_one_value_is_its_own_summary(self):
        self.assertEqual(timeline.summarise([2.0]),
                         {"n": 1, "median": 2.0, "p95": 2.0, "min": 2.0, "max": 2.0, "mean": 2.0})

    def test_nothing_measured_has_no_summary(self):
        self.assertIsNone(timeline.summarise([]))

    def test_the_longest_wait_goes_by_its_mean_share_of_the_loop(self):
        edits = []
        for samples in (stop_first_samples(), stop_first_samples()):
            stages = timeline.stages_of(timeline.marks_from(samples))
            edits.append({"seconds": 10.0, "stages": stages})
        cell = timeline.summarise_cell(edits)
        self.assertEqual(cell["longest_wait"], 1)
        self.assertAlmostEqual(cell["stages"]["report"]["share"], 0.35)

    def test_own_work_is_never_named_the_longest_wait(self):
        edits = [{"seconds": 10.0, "stages": [
            {"name": "new-starts", "seconds": 9.0, "waits": []},
            {"name": "client", "seconds": 1.0, "waits": [9]}]}]
        self.assertEqual(timeline.summarise_cell(edits)["longest_wait"], 9)


class Rendering(unittest.TestCase):
    def test_the_table_shows_n_a_for_a_wait_that_never_happens(self):
        stages = timeline.stages_of(timeline.marks_from(stop_first_samples()))
        text = timeline.render_cell("process, one node",
                                    timeline.summarise_cell([{"seconds": 10.0, "stages": stages}]))
        self.assertIn("| Whole loop | 1 | 10.00 | 10.00 | 10.00 to 10.00 |", text)
        self.assertRegex(text, r"\| 5\. .* \| n/a \|")

    def test_a_cell_with_no_waits_has_no_table_of_them(self):
        text = timeline.render_cell("k3s", timeline.summarise_cell([{"seconds": 1.0, "stages": [
            {"name": "kubectl apply", "seconds": 1.0, "waits": []}]}]))
        self.assertNotIn("| Wait |", text)
        self.assertIn("| kubectl apply | 1 |", text)

    def test_waits_that_share_a_stage_are_marked_as_upper_bounds(self):
        stages = timeline.stages_of(timeline.marks_from(surge_first_samples()))
        text = timeline.render_cell("runc", timeline.summarise_cell(
            [{"seconds": 20.0, "style": "surge-first", "stages": stages}]))
        self.assertRegex(text, r"\| 6\. [^|]*; at most: part shared with wait 5 \|")
        self.assertNotRegex(text, r"\| 1\. [^|]*at most")

    def test_a_stage_is_described_as_its_own_kind_of_rollout_runs_it(self):
        stages = timeline.stages_of(timeline.marks_from(stop_first_samples()))
        text = timeline.render_cell("process, one node", timeline.summarise_cell(
            [{"seconds": 10.0, "style": "stop-first", "stages": stages}]))
        self.assertIn("old-stops: the old instance drains and stops (wait 6)", text)


if __name__ == "__main__":
    unittest.main()
