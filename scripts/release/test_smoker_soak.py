"""What the soak's Smoker fault slot reads back from the cluster (the soak
coverage plan's chunk E, #2646)."""
import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest

import smoker_soak

LISTING = [
    dict(id="soak-writer-0", app_name="soak-writer", node="rb-a-2", state="running"),
    dict(id="frontend-0", app_name="frontend", node="rb-a-1", state="running"),
    dict(id="frontend-1", app_name="frontend", node="rb-a-3", state="running"),
    dict(id="soak-redis-0", app_name="soak-redis", node="rb-a-3", state="pending"),
]


class Injection(unittest.TestCase):
    def test_the_fault_id_comes_from_the_injection(self):
        text = json.dumps(dict(id=7, fault_type="node-kill", node="rb-a-2", routed=[]))
        self.assertEqual(smoker_soak.fault_id(text), 7)

    def test_an_enveloped_answer_is_read_the_same(self):
        text = json.dumps(dict(ok=True, data=dict(id=12, routed=[])))
        self.assertEqual(smoker_soak.fault_id(text), 12)

    def test_a_refusal_has_no_fault_id(self):
        for text in ("Error: fault targets the cluster leader (use --include-leader)", "{}", "[]",
                     json.dumps(dict(id="7"))):
            with self.subTest(text=text):
                self.assertIsNone(smoker_soak.fault_id(text))


class Listings(unittest.TestCase):
    def test_the_app_node_is_where_a_running_instance_is(self):
        self.assertEqual(smoker_soak.app_node(LISTING, "soak-writer"), "rb-a-2")
        self.assertEqual(smoker_soak.app_node(LISTING, "frontend"), "rb-a-1")

    def test_an_app_with_nothing_running_has_no_node(self):
        self.assertIsNone(smoker_soak.app_node(LISTING, "soak-redis"))
        self.assertIsNone(smoker_soak.app_node(LISTING, "missing"))

    def test_instances_on_a_node_are_every_state(self):
        self.assertEqual(smoker_soak.instances_on(LISTING, "rb-a-3"), ["frontend-1", "soak-redis-0"])

    def test_the_node_state_is_gossips(self):
        nodes = [dict(node_id="rb-a-1", state="alive"), dict(node_id="rb-a-2", state="suspect")]
        self.assertEqual(smoker_soak.node_state(nodes, "rb-a-2"), "suspect")
        self.assertEqual(smoker_soak.node_state(nodes, "rb-a-3"), "missing")


class Placement(unittest.TestCase):
    """A drained node takes no new instance while its drain lasts."""

    def test_nothing_new_is_nothing_placed(self):
        self.assertEqual(smoker_soak.placed(LISTING, LISTING, "rb-a-3"), ([], 0))

    def test_a_restart_keeps_its_id_and_is_no_placement(self):
        after = [dict(item, state="running") for item in LISTING]
        self.assertEqual(smoker_soak.placed(LISTING, after, "rb-a-3"), ([], 0))

    def test_a_placement_elsewhere_is_counted(self):
        after = LISTING + [dict(id="frontend-9", app_name="frontend", node="rb-a-1", state="running")]
        self.assertEqual(smoker_soak.placed(LISTING, after, "rb-a-3"), ([], 1))

    def test_a_placement_on_the_drained_node_is_named(self):
        after = LISTING + [dict(id="frontend-9", app_name="frontend", node="rb-a-3", state="pending")]
        self.assertEqual(smoker_soak.placed(LISTING, after, "rb-a-3"), (["frontend-9"], 0))


class CommandLine(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)

    def write(self, name, value):
        path = self.directory / name
        path.write_text(value if isinstance(value, str) else json.dumps(value))
        return str(path)

    def run_main(self, *argv):
        with contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()):
            code = smoker_soak.main(list(argv))
        return code, out.getvalue()

    def test_placed_fails_on_a_placement_on_the_node(self):
        before = self.write("before.json", LISTING)
        after = self.write("after.json", LISTING + [dict(id="x-1", app_name="x", node="rb-a-2", state="running"),
                                                    dict(id="y-1", app_name="y", node="rb-a-1", state="running")])
        self.assertEqual(self.run_main("placed", before, after, "rb-a-2"), (1, "on-node 1 elsewhere 1 x-1\n"))
        self.assertEqual(self.run_main("placed", before, after, "rb-a-3"), (0, "on-node 0 elsewhere 2\n"))

    def test_fault_id_fails_without_one(self):
        self.assertEqual(self.run_main("fault-id", self.write("ok.json", dict(id=3))), (0, "3\n"))
        self.assertEqual(self.run_main("fault-id", self.write("refused.txt", "Error: refused"))[0], 1)

    def test_app_node_and_instances_on(self):
        listing = self.write("listing.json", LISTING)
        self.assertEqual(self.run_main("app-node", listing, "soak-writer"), (0, "rb-a-2\n"))
        self.assertEqual(self.run_main("app-node", listing, "soak-redis")[0], 1)
        self.assertEqual(self.run_main("instances-on", listing, "rb-a-1"), (0, "frontend-0\n"))

    def test_node_state(self):
        nodes = self.write("nodes.json", [dict(node_id="rb-a-1", state="dead")])
        self.assertEqual(self.run_main("node-state", nodes, "rb-a-1"), (0, "dead\n"))


if __name__ == "__main__":
    unittest.main()
