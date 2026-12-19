"""Tests for image/lab/hardware/power.py, which switches the hardware lane's
smart plugs (#2656), against a fake tinytuya plug.

    python3 -m unittest discover -s image/tests -p 'test_power.py'
"""

import json
import os
import sys
import tempfile
import types
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lab", "hardware"))
import power  # noqa: E402


class FakePlug:
    instances = []

    def __init__(self, dev_id, address, local_key, version, **kw):
        self.args = (dev_id, address, local_key, version)
        self.relay = False
        self.calls = []
        self.answer = None
        self.stuck = False
        FakePlug.instances.append(self)

    def turn_on(self):
        self.calls.append("on")
        if not self.stuck:
            self.relay = True

    def turn_off(self):
        self.calls.append("off")
        if not self.stuck:
            self.relay = False

    def status(self):
        if self.answer is not None:
            return self.answer
        return {"dps": {"1": self.relay, "18": 52, "19": 61, "20": 2398}}


class PowerTest(unittest.TestCase):
    def setUp(self):
        FakePlug.instances.clear()
        sys.modules["tinytuya"] = types.SimpleNamespace(OutletDevice=FakePlug)
        self.dir = tempfile.TemporaryDirectory()
        self.config = os.path.join(self.dir.name, "plugs.json")
        with open(self.config, "w") as f:
            json.dump({"wyse-1": {"id": "abc", "ip": "192.168.1.50", "key": "k", "version": 3.4},
                       "wyse-2": {"id": "def", "ip": "192.168.1.51"}}, f)

    def tearDown(self):
        self.dir.cleanup()

    def test_on_switches_the_relay_and_reports_it(self):
        self.assertEqual(power.run("wyse-1", "on", self.config), "wyse-1 on")
        self.assertEqual(FakePlug.instances[0].args, ("abc", "192.168.1.50", "k", 3.4))

    def test_cycle_turns_off_waits_then_on(self):
        slept = []
        self.assertEqual(power.run("wyse-1", "cycle", self.config, sleep=slept.append), "wyse-1 on")
        self.assertEqual(FakePlug.instances[0].calls, ["off", "on"])
        self.assertEqual(slept, [power.CYCLE_OFF_SECS])

    def test_watts_reads_the_energy_data_points(self):
        self.assertEqual(power.run("wyse-1", "watts", self.config), "wyse-1 off 6.1 W 239.8 V 52 mA")

    def test_a_relay_that_did_not_move_is_an_error(self):
        orig = FakePlug.__init__

        def stuck(self, *a, **kw):
            orig(self, *a, **kw)
            self.stuck = True
        FakePlug.__init__ = stuck
        try:
            with self.assertRaisesRegex(power.PlugError, "asked for on, but the plug says off"):
                power.run("wyse-1", "on", self.config)
        finally:
            FakePlug.__init__ = orig

    def test_a_plug_that_does_not_answer_is_an_error(self):
        orig = FakePlug.status
        FakePlug.status = lambda self: {"Error": "Network Error: Device Unreachable", "Err": "905"}
        try:
            with self.assertRaisesRegex(power.PlugError, "Device Unreachable"):
                power.run("wyse-1", "state", self.config)
        finally:
            FakePlug.status = orig

    def test_a_plug_is_named_as_lab_toml_names_it(self):
        with open(self.config, "w") as f:
            json.dump({"switch-2": {"id": "s", "ip": "192.168.1.52", "key": "k"}}, f)
        self.assertEqual(power.run("switch-2", "off", self.config), "switch-2 off")
        self.assertEqual(FakePlug.instances[0].calls, ["off"])

    def test_unknown_plug_and_missing_key_are_named(self):
        with self.assertRaisesRegex(power.PlugError, "wyse-3 has no plug"):
            power.run("wyse-3", "state", self.config)
        with self.assertRaisesRegex(power.PlugError, "wyse-2 .* lacks key"):
            power.run("wyse-2", "state", self.config)

    def test_main_exits_1_with_a_message(self):
        self.assertEqual(power.main(["wyse-3", "state", "--config", self.config]), 1)


if __name__ == "__main__":
    unittest.main()
