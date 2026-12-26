"""Tests for image/lab/hardware/labconf.py, which reads the hardware lane's
lab.toml for run-lab.sh (#2656): what a good file gives the run sheet, and
that a missing, partial or wrong one stops the run with every problem named.

    python3 -m unittest discover -s image/tests -p 'test_lab_config.py'
"""

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

LAB = Path(__file__).resolve().parents[1] / "lab"
SCRIPT = LAB / "hardware/labconf.py"
EXAMPLE = LAB / "lab.example.toml"
spec = importlib.util.spec_from_file_location("labconf", SCRIPT)
labconf = importlib.util.module_from_spec(spec)
spec.loader.exec_module(labconf)

GOOD = """
[lab]
name = "wyse"
network = "10.77.0.0/24"
interface = "en9"
ssh_key = "/keys/lab.pub"
failover_address = "10.77.0.50"

[router]
address = "10.77.0.1"
mac_pf = true

[plugs]
keys = "plugs.json"

[[machine]]
name = "wyse-1"
mac = "8c:ec:4b:00:00:01"
address = "10.77.0.11"
power_plug = "wyse-1"

[[machine]]
name = "wyse-2"
mac = "8c:ec:4b:00:00:02"
address = "10.77.0.12"
cable_plug = "switch-2"

[[machine]]
name = "wyse-3"
mac = "8c:ec:4b:00:00:03"
address = "10.77.0.13"
"""

KEYS = {"wyse-1": {"id": "a", "ip": "192.168.1.50", "key": "k1"},
        "switch-2": {"id": "b", "ip": "192.168.1.51", "key": "k2"}}


class LabConfig(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        (self.dir / "plugs.json").write_text(json.dumps(KEYS))

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, text):
        path = self.dir / "lab.toml"
        path.write_text(text)
        return path

    def errors(self, text):
        with self.assertRaises(labconf.ConfigError) as caught:
            labconf.load(self.write(text))
        return str(caught.exception)

    def test_a_good_file_names_every_machine_in_order(self):
        config = labconf.load(self.write(GOOD))
        self.assertEqual([m["name"] for m in config["machines"]], ["wyse-1", "wyse-2", "wyse-3"])
        self.assertEqual(config["machines"][1]["cable_plug"], "switch-2")
        self.assertEqual(config["router"], "10.77.0.1")
        self.assertTrue(config["mac_pf"])
        self.assertEqual(config["channel_port"], 8000)
        self.assertEqual(config["plug_keys"], str(self.dir.resolve() / "plugs.json"))

    def test_the_shell_form_gives_bash_one_array_per_field(self):
        config = labconf.load(self.write(GOOD))
        script = labconf.shell(config) + 'printf "%s|" "${NAMES[@]}" "${IPS[2]}" "${POWER_PLUGS[@]}" "$LAB_MAC_PF" "$LAB_ROUTER"'
        done = subprocess.run(["bash", "-c", script], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout, "wyse-1|wyse-2|wyse-3|10.77.0.13|wyse-1|||1|10.77.0.1|")

    def test_shell_values_are_quoted(self):
        text = GOOD.replace('address = "10.77.0.12"\n', 'address = "10.77.0.12"\ncable_down = "echo $(touch pwned); down"\ncable_up = "up \'x\'"\n')
        text = text.replace('cable_plug = "switch-2"\n', "")
        config = labconf.load(self.write(text))
        script = labconf.shell(config) + 'printf "%s" "${CABLE_DOWN[1]}"'
        done = subprocess.run(["bash", "-c", script], capture_output=True, text=True, cwd=self.dir)
        self.assertEqual(done.stdout, "echo $(touch pwned); down")
        self.assertFalse((self.dir / "pwned").exists())

    def test_the_committed_example_is_valid_once_it_has_keys(self):
        (self.dir / "plugs.json").write_text(json.dumps({
            name: {"id": "i", "ip": "192.0.2.200", "key": "k"}
            for name in ("wyse-1", "wyse-2", "wyse-3", "switch-2")}))
        text = EXAMPLE.read_text()
        config = labconf.load(self.write(text))
        self.assertEqual(len(config["machines"]), 3)

    def test_the_example_holds_only_documentation_addresses(self):
        config = labconf.tomllib.loads(EXAMPLE.read_text())
        self.assertEqual(config["lab"]["network"], "192.0.2.0/24")
        for machine in config["machine"]:
            self.assertTrue(machine["mac"].startswith("00:00:5e:00:53:"), machine["mac"])

    def test_a_missing_file_says_where_to_start(self):
        with self.assertRaisesRegex(labconf.ConfigError, "copy lab.example.toml"):
            labconf.load(self.dir / "nothing.toml")

    def test_a_file_that_is_not_toml_is_refused(self):
        self.assertIn("not valid TOML", self.errors("[lab\nname="))

    def test_a_partial_file_lists_every_missing_piece(self):
        errors = self.errors('[lab]\nname = "wyse"\n')
        for missing in ("[router] is missing", "network is missing", "interface is missing",
                        "ssh_key is missing", "0 named, the lab needs at least 3"):
            self.assertIn(missing, errors)

    def test_two_machines_are_not_a_lab(self):
        text = GOOD.split("[[machine]]\nname = \"wyse-3\"")[0]
        self.assertIn("2 named, the lab needs at least 3", self.errors(text))

    def test_a_machine_without_its_mac_is_refused(self):
        text = GOOD.replace('mac = "8c:ec:4b:00:00:03"\n', "")
        self.assertIn("[[machine]] wyse-3: mac is missing", self.errors(text))

    def test_bad_values_are_named(self):
        text = (GOOD.replace('mac = "8c:ec:4b:00:00:01"', 'mac = "8C-EC-4B-00-00-01"')
                .replace('address = "10.77.0.13"', 'address = "10.78.0.13"')
                .replace('interface = "en9"', 'interface = "en9; rm -rf /"')
                .replace('name = "wyse"', 'name = "Wyse Lab"'))
        errors = self.errors(text)
        self.assertIn("wyse-1: mac '8C-EC-4B-00-00-01'", errors)
        self.assertIn("wyse-3: address 10.78.0.13 is outside the lab network", errors)
        self.assertIn("interface 'en9; rm -rf /'", errors)
        self.assertIn("name 'Wyse Lab'", errors)

    def test_duplicates_are_refused(self):
        text = GOOD.replace('address = "10.77.0.12"', 'address = "10.77.0.11"').replace(
            'mac = "8c:ec:4b:00:00:03"', 'mac = "8c:ec:4b:00:00:01"')
        errors = self.errors(text)
        self.assertIn("address 10.77.0.11 is also machine 1's", errors)
        self.assertIn("mac 8c:ec:4b:00:00:01 is also machine 1's", errors)

    def test_a_machine_on_the_router_or_failover_address_is_refused(self):
        text = GOOD.replace('address = "10.77.0.13"', 'address = "10.77.0.50"')
        self.assertIn("is the router's or the failover address", self.errors(text))

    def test_a_typo_in_a_key_is_refused(self):
        text = GOOD.replace('power_plug = "wyse-1"', 'powerplug = "wyse-1"')
        self.assertIn("unknown key 'powerplug'", self.errors(text))

    def test_a_cable_pull_is_a_plug_or_a_pair_of_commands(self):
        text = GOOD.replace('cable_plug = "switch-2"', 'cable_plug = "switch-2"\ncable_down = "down"')
        errors = self.errors(text)
        self.assertIn("give cable_plug or cable_down and cable_up, not both", errors)
        self.assertIn("cable_down and cable_up come as a pair", errors)

    def test_a_plug_needs_the_keys_file_and_its_entry(self):
        self.assertIn("[plugs]: keys is missing", self.errors(GOOD.replace('[plugs]\nkeys = "plugs.json"\n', "")))
        (self.dir / "plugs.json").unlink()
        self.assertIn("plugs.json doesn't exist", self.errors(GOOD))
        (self.dir / "plugs.json").write_text(json.dumps({"wyse-1": {"id": "a", "ip": "192.168.1.50"}}))
        errors = self.errors(GOOD)
        self.assertIn("plug 'wyse-1' in plugs.json lacks key", errors)
        self.assertIn("plug 'switch-2' is not in plugs.json", errors)

    def test_errors_never_print_a_plug_key(self):
        (self.dir / "plugs.json").write_text(json.dumps({"wyse-1": {"id": "a", "ip": "x", "key": "SECRET-KEY"}}))
        self.assertNotIn("SECRET-KEY", self.errors(GOOD))

    def test_without_plugs_every_hardware_step_asks(self):
        text = GOOD.replace('power_plug = "wyse-1"\n', "").replace('cable_plug = "switch-2"\n', "")
        text = text.replace('[plugs]\nkeys = "plugs.json"\n', "").replace("mac_pf = true", "mac_pf = false")
        summary = labconf.summary(labconf.load(self.write(text)))
        self.assertIn("wyse-1 10.77.0.11 8c:ec:4b:00:00:01: power asks a person; cable asks a person", summary)
        self.assertIn("network cut: asks a person", summary)

    def test_the_command_line_exits_2_and_lists_the_problems(self):
        done = subprocess.run([sys.executable, str(SCRIPT), "shell", str(self.write('[lab]\nname = "x"\n'))],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 2)
        self.assertEqual(done.stdout, "")
        self.assertIn("labconf.py: [router] is missing", done.stderr)


if __name__ == "__main__":
    unittest.main()
