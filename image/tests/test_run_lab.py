"""Tests for image/lab/run-lab.sh, the release gate's hardware lane (#2656).

They run the real script against fakes: ssh, sudo, sleep, curl and the
rest are scripts on PATH that log what they were asked and answer like a
healthy lab, relish is a fake in the lab folder, and LAB_POWER_SCRIPT
stands in for power.py. Nothing touches a machine, a plug or pf.

They cover the step order and the resume markers, the refusals (a bad
lab.toml, an unknown step, a wipe nobody confirmed), the commands the power,
cable and pf steps build, and that a half-done cut, pull or power-off is
put back when a step fails.

    python3 -m unittest discover -s image/tests -p 'test_run_lab.py'
"""

import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

LAB = Path(__file__).resolve().parents[1] / "lab"
SCRIPT = LAB / "run-lab.sh"
OS_NOW = "2026.50.10"
NAMES = ["wyse-1", "wyse-2", "wyse-3"]
IPS = ["10.77.0.11", "10.77.0.12", "10.77.0.13"]
MACS = ["8c:ec:4b:00:00:01", "8c:ec:4b:00:00:02", "8c:ec:4b:00:00:03"]
SEP, END = "\x1f", "\x1e"

# Every fake logs its name and arguments, one record per call.
LOGGER = f"""\
log_call(){{ {{ printf '%s' "$1"; shift; for a in "$@"; do printf '{SEP}%s' "$a"; done; printf '{END}'; }} >> "$FAKE_LOG"; }}
"""

FAKES = {
    "ssh": LOGGER + """\
log_call ssh "$@"
cmd=${@: -1}
case $cmd in
    *"systemctl is-active reliaburger"*) echo active; echo "$FAKE_OS" ;;
    *IMAGE_VERSION*) echo "$FAKE_OS" ;;
    *"/proc/uptime"*) echo 600 ;;
esac
exit "${FAKE_SSH_RC:-0}"
""",
    "sudo": LOGGER + """\
log_call sudo "$@"
case " $* " in *" ${FAKE_SUDO_FAIL:-none} "*) exit 1 ;; esac
[ "$*" = "pfctl -E" ] && { echo "pf enabled" >&2; echo "Token : 4242" >&2; }
exit 0
""",
    "sleep": """\
[ -n "${FAKE_ON_SLEEP:-}" ] && bash -c "$FAKE_ON_SLEEP"
exit 0
""",
    "caffeinate": LOGGER + 'log_call caffeinate "$@"\n',
    "pkill": LOGGER + 'log_call pkill "$@"\n',
    "pgrep": "exit 0\n",  # "already running", so no real channel server starts
    "lsof": "exit 0\n",
    "curl": 'echo -n 200\n',
    "gh": LOGGER + 'log_call gh "$@"\nexit 1\n',
}

RELISH = LOGGER + """\
log_call relish "$@"
case "$*" in
    --version) echo "relish 0.4.1 (abc1234)" ;;
    "machines -o json") printf '{"machines": ['; for m in $FAKE_MACS; do printf '{"mac": "%s"},' "$m"; done; printf '{}]}' ;;
    nodes) for n in $FAKE_NAMES; do echo "$n 10.77.0.1:9443 alive 0"; done ;;
    apps) echo "default nginx running 6/6 0 -" ;;
    "council status") echo "Leader: wyse-1" ;;
esac
# relish dev keygen --out DIR, as relish writes it: release.key and release.pub.
if [ "$1 $2 $3" = "dev keygen --out" ]; then
    [ -e "$4/release.key" ] && exit 1
    mkdir -p "$4" && echo key > "$4/release.key" && echo "ed25519:lab-operator-$RANDOM" > "$4/release.pub"
fi
exit 0
"""

POWER = f"""\
import os, sys
with open(os.environ["FAKE_LOG"], "a") as log:
    log.write("{SEP}".join(["power", *sys.argv[1:]]) + "{END}")
sys.exit(1 if os.environ.get("FAKE_POWER_FAIL") in sys.argv[1:] else 0)
"""


def lab_toml(power=True, cable="plug", mac_pf=True, failover=False):
    machines = []
    for i, (name, ip, mac) in enumerate(zip(NAMES, IPS, MACS)):
        lines = [f'name = "{name}"', f'mac = "{mac}"', f'address = "{ip}"']
        if power:
            lines.append(f'power_plug = "{name}"')
        if i == 1 and cable == "plug":
            lines.append('cable_plug = "switch-2"')
        if i == 1 and cable == "router":
            lines.append('cable_down = "echo down >> cable.log"')
            lines.append('cable_up = "echo up >> cable.log"')
        machines.append("[[machine]]\n" + "\n".join(lines))
    plugs = '[plugs]\nkeys = "plugs.json"\n' if power or cable == "plug" else ""
    return textwrap.dedent(f"""\
        [lab]
        name = "wyse"
        network = "10.77.0.0/24"
        interface = "en9"
        ssh_key = "/keys/lab.pub"
        {'failover_address = "10.77.0.50"' if failover else ''}

        [router]
        address = "10.77.0.1"
        mac_pf = {'true' if mac_pf else 'false'}

        """) + plugs + "\n" + "\n\n".join(machines) + "\n"


class Lane(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.bin = root / "bin"
        self.bin.mkdir()
        for name, body in FAKES.items():
            self.executable(self.bin / name, "#!/usr/bin/env bash\n" + body)
        self.lab = root / "lab"
        (self.lab / "art/x86_64").mkdir(parents=True)
        (self.lab / "art/x86_64/spike-signing-key.pub.pem").write_text("key")
        self.executable(self.lab / "relish", "#!/usr/bin/env bash\n" + RELISH)
        self.power = root / "power.py"
        self.power.write_text(POWER)
        self.config = root / "lab.toml"
        self.config.write_text(lab_toml())
        (root / "plugs.json").write_text(json.dumps({
            n: {"id": "i", "ip": "192.168.1.9", "key": "k"} for n in [*NAMES, "switch-2"]}))
        self.records = root / "records"
        self.log = root / "calls.log"
        self.log.write_text("")

    def tearDown(self):
        self.tmp.cleanup()

    @staticmethod
    def executable(path, text):
        path.write_text(text)
        path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    def run_lab(self, *steps, stdin="", **env):
        environment = {
            "PATH": f"{self.bin}:{Path(sys.executable).parent}:/usr/bin:/bin:/usr/sbin:/sbin",
            "HOME": self.tmp.name,
            "FAKE_LOG": str(self.log),
            "FAKE_OS": OS_NOW,
            "FAKE_MACS": " ".join(MACS),
            "FAKE_NAMES": " ".join(NAMES),
            "OS_NOW": OS_NOW, "OS_NEXT": "2026.50.11", "OS_BROKEN": "2026.50.12",
            "LAB_CONFIG": str(self.config),
            "LAB_POWER_SCRIPT": str(self.power),
            "LAB_RECORD_DIR": str(self.records),
            "LAB_PYTHON": sys.executable,
            "LAB_CABLE_OUT_SECS": "1",
        }
        environment.update(env)
        return subprocess.run(["bash", str(SCRIPT), str(self.lab), *steps], input=stdin,
                              capture_output=True, text=True, env=environment, timeout=120)

    def calls(self, name=None):
        out = [c.split(SEP) for c in self.log.read_text().split(END) if c]
        return [c[1:] for c in out if c[0] == name] if name else out

    def mark(self, *steps):
        (self.lab / "results").mkdir(exist_ok=True)
        for step in steps:
            (self.lab / "results" / f".done-{step}").touch()

    def verdicts(self):
        path = self.lab / "results/verdicts.tsv"
        return [line.split("\t")[1:] for line in path.read_text().splitlines()] if path.exists() else []

    def ran(self, done):
        return re.findall(r"^======== (\w+)", done.stdout, re.M)

    # --- config and order ----------------------------------------------------

    def test_a_missing_config_stops_before_anything_runs(self):
        done = self.run_lab("power", LAB_CONFIG=str(self.config.parent / "nothing.toml"))
        self.assertEqual(done.returncode, 2)
        self.assertIn("copy lab.example.toml", done.stderr)
        self.assertFalse((self.lab / "results").exists())
        self.assertEqual(self.calls(), [])

    def test_a_partial_config_stops_before_anything_runs(self):
        self.config.write_text(lab_toml().split("[[machine]]")[0])
        done = self.run_lab("power")
        self.assertEqual(done.returncode, 2)
        self.assertIn("0 named, the lab needs at least 3", done.stderr)
        self.assertEqual(self.calls(), [])

    def test_an_unknown_step_is_refused(self):
        done = self.run_lab("power", "powr")
        self.assertEqual(done.returncode, 2)
        self.assertIn("unknown step 'powr'", done.stderr)
        self.assertEqual(self.calls(), [])

    def test_steps_run_in_the_lane_order_whatever_order_they_are_named_in(self):
        done = self.run_lab("pf", "power", "reboots")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.ran(done), ["reboots", "power", "pf"])

    def test_all_resumes_after_the_last_marker(self):
        steps = SCRIPT.read_text().split("\nALL=(")[1].split(")")[0].split()
        self.mark(*[s for s in steps if s not in ("pf", "record")])
        done = self.run_lab("all")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.ran(done), ["pf", "record"])
        self.assertIn("skip power (done; rm results/.done-power to redo)", done.stdout)
        self.assertTrue((self.lab / "results/.done-pf").exists())
        self.assertFalse((self.lab / "results/.done-record").exists(), "record runs every time")
        self.assertNotIn("fetch", self.ran(done))

    def test_a_step_that_cannot_run_stops_the_lane_and_leaves_no_marker(self):
        done = self.run_lab("power", "pf", FAKE_POWER_FAIL="off")
        self.assertEqual(done.returncode, 1)
        self.assertIn("step power FAILED", done.stdout)
        self.assertEqual(self.ran(done), ["power"])
        self.assertFalse((self.lab / "results/.done-power").exists())
        self.assertEqual(self.calls("sudo"), [], "pf must not run after a failed step")

    def test_plan_says_who_does_each_step(self):
        self.mark("netboot")
        done = self.run_lab("plan")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertRegex(done.stdout, r"netboot +done +asks a person")
        self.assertRegex(done.stdout, r"power +to run +automated \(plug wyse-1\)")
        self.assertRegex(done.stdout, r"cable +to run +automated \(plug switch-2\)")
        self.assertRegex(done.stdout, r"pf +to run +automated \(pfctl")
        self.assertRegex(done.stdout, r"failover +to run +skipped")
        self.assertEqual(self.calls(), [])

    def test_plan_without_hardware_asks_a_person(self):
        self.config.write_text(lab_toml(power=False, cable=None, mac_pf=False))
        done = self.run_lab("plan")
        self.assertRegex(done.stdout, r"power +to run +asks a person")
        self.assertRegex(done.stdout, r"cable +to run +asks a person")
        self.assertRegex(done.stdout, r"pf +to run +asks a person")

    # --- the wipe ------------------------------------------------------------

    def install_ssh_calls(self):
        return [c for c in self.calls("ssh") if "efibootmgr -q -n" in c[-1]]

    def test_install_without_a_confirmation_wipes_nothing(self):
        done = self.run_lab("install", stdin="yes\n")
        self.assertEqual(done.returncode, 1)
        self.assertIn("wipe not confirmed", done.stdout)
        self.assertFalse((self.lab / "start-netboot-install.sh").exists())
        self.assertEqual(self.install_ssh_calls(), [])

    def test_install_refuses_a_confirmation_for_another_lab(self):
        done = self.run_lab("install", LAB_CONFIRM_WIPE="other-lab")
        self.assertEqual(done.returncode, 1)
        self.assertIn("this lab is 'wyse'", done.stdout)
        self.assertFalse((self.lab / "start-netboot-install.sh").exists())

    def test_install_never_runs_unattended_without_the_confirmation(self):
        done = self.run_lab("install", LAB_UNATTENDED="1")
        self.assertEqual(done.returncode, 1)
        self.assertIn("refusing to wipe unattended", done.stdout)
        self.assertFalse((self.lab / "start-netboot-install.sh").exists())

    def test_install_refuses_once_the_units_are_installed(self):
        (self.lab / ".installed").touch()
        done = self.run_lab("install", LAB_CONFIRM_WIPE="wyse")
        self.assertEqual(done.returncode, 1)
        self.assertIn("refusing to install: .installed exists", done.stdout)
        self.assertFalse((self.lab / "start-netboot-install.sh").exists())

    def serving(self, what):
        return (f"printf '### t [person] netboot started ({what})\\nrelish netboot: serving on en9\\n' "
                f">> '{self.lab}/results/01-netboot.log'")

    def test_a_confirmed_install_wipes_every_machine_and_then_marks_the_lab(self):
        done = self.run_lab("install", stdin="wipe wyse\n\n\n",
                            FAKE_ON_SLEEP=self.serving("INSTALL: --reinstall --wipe"))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        script = (self.lab / "start-netboot-install.sh").read_text()
        self.assertIn("--reinstall", script)
        for mac in MACS:
            self.assertIn(f"--wipe {mac}", script)
        self.assertEqual([c[-2] for c in self.install_ssh_calls()], [f"root@{ip}" for ip in IPS])
        self.assertTrue((self.lab / ".installed").exists())
        self.assertEqual([v[1] for v in self.verdicts()], ["pass"] * 3)
        # The install script refuses to run again now.
        again = subprocess.run(["bash", str(self.lab / "start-netboot-install.sh")], capture_output=True, text=True,
                               env={"PATH": f"{self.bin}:/usr/bin:/bin", "FAKE_LOG": str(self.log)})
        self.assertEqual(again.returncode, 1)
        self.assertIn("refusing: .installed exists", again.stdout)
        self.assertEqual(self.calls("caffeinate"), [])

    def test_the_netboot_step_serves_without_wiping(self):
        done = self.run_lab("netboot", stdin="\n", FAKE_ON_SLEEP=self.serving("no --reinstall, no --wipe"))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        script = (self.lab / "start-netboot.sh").read_text()
        command = [line for line in script.splitlines() if "relish netboot" in line]
        self.assertEqual(len(command), 1, script)
        self.assertNotIn("--wipe", command[0])
        self.assertNotIn("--reinstall", command[0])
        self.assertIn("--interface en9", command[0])
        for mac in MACS:
            self.assertIn(f"--mac {mac}", script)
        self.assertFalse((self.lab / "start-netboot-install.sh").exists())

    def test_only_the_install_step_asks_for_a_wiping_netboot(self):
        text = SCRIPT.read_text()
        callers = []
        for function in re.split(r"^(?=\w+\(\)\{)", text, flags=re.M):
            code = [line for line in function.splitlines() if not line.lstrip().startswith("#")]
            if any(re.search(r"netboot_script \S+ wipe\b", line) for line in code):
                callers.append(function.split("(", 1)[0])
        self.assertEqual(callers, ["step_install"])
        self.assertEqual(text.count("netboot_script start-netboot-install.sh wipe"), 1)

    # --- the claim (#3101) ---------------------------------------------------

    def claim_args(self):
        return next(c for c in self.calls("relish") if c[:2] == ["machines", "claim"])

    def test_the_claim_trusts_an_operator_key_the_lab_made_for_bun_upgrades(self):
        done = self.run_lab("claim")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn(["dev", "keygen", "--out", f"{self.lab}/operator-key"], self.calls("relish"))
        public = (self.lab / "operator-key/release.pub").read_text().strip()
        args = self.claim_args()
        trusted = args[args.index("--external-signing-key") + 1]
        self.assertEqual(trusted, public)
        # The operator's key, made on this Mac, not the lab OS key the images carry.
        self.assertNotEqual(trusted, (self.lab / "art/x86_64/spike-signing-key.pub.pem").read_text())
        self.assertIn(["claim", "pass", "all 3 claimed and alive"], self.verdicts())

    def test_a_second_claim_keeps_the_operator_key_it_made_before(self):
        self.run_lab("claim")
        public = (self.lab / "operator-key/release.pub").read_text().strip()
        (self.lab / "results/.done-claim").unlink()
        self.log.write_text("")
        done = self.run_lab("claim")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertFalse([c for c in self.calls("relish") if c[:2] == ["dev", "keygen"]])
        args = self.claim_args()
        self.assertEqual(args[args.index("--external-signing-key") + 1], public)

    def test_a_claim_without_an_operator_key_stops_before_claiming(self):
        (self.lab / "operator-key").write_text("not a directory")
        done = self.run_lab("claim")
        self.assertNotEqual(done.returncode, 0)
        self.assertFalse([c for c in self.calls("relish") if c[:2] == ["machines", "claim"]])
        self.assertFalse((self.lab / "results/.done-claim").exists())

    # --- the power pull -------------------------------------------------------

    def test_the_power_pull_switches_the_plug_off_and_on_by_itself(self):
        done = self.run_lab("power")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        keys = str(self.config.parent.resolve() / "plugs.json")
        self.assertEqual(self.calls("power"), [["--config", keys, "wyse-1", "off"],
                                               ["--config", keys, "wyse-1", "on"]])
        self.assertNotIn("YOUR TURN", done.stdout)
        self.assertEqual(self.verdicts()[-1][:2], ["power", "pass"])

    def test_without_a_plug_the_power_pull_asks_a_person(self):
        self.config.write_text(lab_toml(power=False, cable=None))
        done = self.run_lab("power", stdin="\n")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("YOUR TURN: Pull wyse-1's POWER cable", done.stdout)
        self.assertEqual(self.calls("power"), [])

    def test_unattended_a_question_fails_instead_of_waiting(self):
        self.config.write_text(lab_toml(power=False, cable=None))
        done = self.run_lab("power", LAB_UNATTENDED="1")
        self.assertEqual(done.returncode, 1)
        self.assertIn("needs a person, and LAB_UNATTENDED is set", done.stdout)

    def test_unattended_the_console_check_is_recorded_as_not_checked(self):
        done = self.run_lab("console", LAB_UNATTENDED="1")
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertEqual(self.verdicts()[-1][:2], ["console", "skip"])
        self.assertTrue((self.lab / "results/.done-console").exists())

    def test_a_plug_that_does_not_come_back_on_is_retried_on_exit(self):
        done = self.run_lab("power", FAKE_POWER_FAIL="on")
        self.assertEqual(done.returncode, 1)
        self.assertEqual([c[-1] for c in self.calls("power")], ["off", "on", "on"])
        self.assertIn("restoring: plug wyse-1", done.stdout)

    # --- the cable pull -------------------------------------------------------

    def test_the_cable_pull_switches_the_units_switch_after_the_reboot(self):
        done = self.run_lab("cable")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        order = [(c[0], c[-1]) for c in self.calls() if c[0] in ("ssh", "power")]
        reboot = order.index(("ssh", "systemctl reboot"))
        self.assertEqual(order[reboot + 1:reboot + 3], [("power", "off"), ("power", "on")])
        self.assertEqual([c[-2] for c in self.calls("power")], ["switch-2", "switch-2"])
        self.assertEqual(self.calls("ssh")[order.index(("ssh", "systemctl reboot"))][-2], "root@10.77.0.12")
        self.assertNotIn("YOUR TURN", done.stdout)
        self.assertIn(["cable", "pass"], [v[:2] for v in self.verdicts()])

    def test_the_cable_pull_can_take_the_router_port_down(self):
        self.config.write_text(lab_toml(cable="router"))
        done = self.run_lab("cable")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual((self.lab / "cable.log").read_text(), "down\nup\n")
        self.assertEqual(self.calls("power"), [])

    def test_without_cable_hardware_the_cable_pull_asks_a_person(self):
        self.config.write_text(lab_toml(cable=None))
        done = self.run_lab("cable", stdin="\n\n\n")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("YOUR TURN: Get ready to unplug wyse-2's NETWORK cable", done.stdout)
        self.assertEqual(self.calls("power"), [])

    # --- the network cut ------------------------------------------------------

    def test_the_network_cut_runs_pfctl_in_its_own_anchor_and_hands_pf_back(self):
        done = self.run_lab("pf")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.calls("sudo"), [
            ["pfctl", "-a", "com.apple/reliaburger-cut", "-f", "results/pf-wyse-1.conf"],
            ["pfctl", "-E"],
            ["pfctl", "-a", "com.apple/reliaburger-cut", "-F", "rules"],
            ["pfctl", "-X", "4242"],
        ])
        self.assertEqual((self.lab / "results/pf-wyse-1.conf").read_text(),
                         "block drop quick on en9 from 10.77.0.11 to any\n"
                         "block drop quick on en9 from any to 10.77.0.11\n")
        self.assertNotIn("YOUR TURN", done.stdout)
        self.assertEqual(self.verdicts()[-1][:2], ["pf", "pass"])

    def test_a_cut_that_fails_half_way_is_flushed(self):
        done = self.run_lab("pf", FAKE_SUDO_FAIL="-E")
        self.assertEqual(done.returncode, 1)
        self.assertIn(["pfctl", "-a", "com.apple/reliaburger-cut", "-F", "rules"], self.calls("sudo"))

    def test_without_a_mac_router_the_cut_asks_a_person(self):
        self.config.write_text(lab_toml(mac_pf=False))
        done = self.run_lab("pf", stdin="\n\n")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("YOUR TURN: Cut wyse-1's network", done.stdout)
        self.assertIn("YOUR TURN: Restore wyse-1's network", done.stdout)
        self.assertEqual(self.calls("sudo"), [])

    # --- the record -----------------------------------------------------------

    def test_the_record_step_writes_a_dated_hardware_record(self):
        self.run_lab("power")
        done = self.run_lab("record")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        records = list(self.records.glob("*-v0.4.1-hardware.md"))
        self.assertEqual(len(records), 1, done.stdout)
        text = records[0].read_text()
        self.assertIn("**Status: incomplete.**", text)
        self.assertIn("| power | pass |", text)
        self.assertNotIn("10.77.0.11", text)
        for mac in MACS:
            self.assertNotIn(mac, text)


if __name__ == "__main__":
    unittest.main()
