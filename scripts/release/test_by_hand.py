"""The by-hand lane (qualify-by-hand.sh) and its helper by_hand.py, which
turns docs/linux-servers.md into the steps the lane types into three VMs.

Most of these read the real guide, so a change to it that would break the
lane fails here first, naming the section."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest

import by_hand

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
GUIDE = ROOT / "docs" / "linux-servers.md"
SCRIPT = HERE / "qualify-by-hand.sh"
LIBRARY = HERE / "by_hand_cluster.sh"
ADDRESSES = ["192.168.104.3", "192.168.104.4", "192.168.104.5"]


def guide():
    return GUIDE.read_text()


class BlockTests(unittest.TestCase):
    def test_blocks_are_filed_under_their_numbered_section(self):
        text = "## 1. One\n\n```sh\necho one\n```\n\n### 1.2 Two\n\n#### Sub\n\n```toml\n[a]\n```\n"
        found = by_hand.blocks(text)
        self.assertEqual([(b.section, b.language, b.text) for b in found],
                         [("1", "sh", "echo one\n"), ("1.2", "toml", "[a]\n")])

    def test_a_missing_block_names_its_section(self):
        with self.assertRaisesRegex(by_hand.GuideChanged, "§9.9"):
            by_hand.block(by_hand.blocks(guide()), "9.9", "sh")

    def test_the_guide_has_every_block_the_lane_types(self):
        # Each of these raises GuideChanged if its block went missing.
        steps = by_hand.plan(guide(), ADDRESSES, "v0.4.1", "https://example.test/staging")
        sections = {step.section for step in steps}
        for section in ("1", "2.1", "2.2", "2.3", "3.1", "3.2", "3.3", "3.4", "3.5",
                        "4.1", "4.2", "4.3", "4.4", "6.1", "6.2", "6.3", "7.1", "7.2", "7.3", "7.4"):
            self.assertIn(section, sections)


class SubstitutionTests(unittest.TestCase):
    def test_the_example_addresses_become_the_vms(self):
        text = "a 192.168.0.101 b 192.168.0.102 c 192.168.0.103 d 192.168.0.50/32"
        self.assertEqual(by_hand.substitute_addresses(text, ADDRESSES),
                         "a 192.168.104.3 b 192.168.104.4 c 192.168.104.5 d 192.168.0.50/32")

    def test_the_install_block_fetches_the_candidate(self):
        script = by_hand.install_script(guide(), "v0.4.1", "https://example.test/staging-v0.4.1-1-1")
        self.assertIn('VERSION="v0.4.1"\n', script)
        self.assertIn('BASE_URL="https://example.test/staging-v0.4.1-1-1"\n', script)
        self.assertNotIn('VERSION="v0.3.6"', script)
        self.assertIn("sha256sum --check --ignore-missing SHA256SUMS", script)
        self.assertIn("sudo ln -sfn bun-${VERSION} /usr/local/bin/bun", script)

    def test_the_install_block_without_its_version_line_is_a_changed_guide(self):
        with self.assertRaisesRegex(by_hand.GuideChanged, "VERSION"):
            by_hand.set_assignment("echo hi\n", "VERSION", "v1")

    def test_init_seals_the_root_backup_with_a_passphrase_file(self):
        command = by_hand.init_command(guide(), "/root/prod-root-backup.age", "/root/rb-passphrase")
        self.assertIn("--root-backup /root/prod-root-backup.age", command)
        self.assertTrue(command.rstrip().endswith("--passphrase-file /root/rb-passphrase"))
        self.assertNotIn("/media/usb", command)
        self.assertIn("--node-id node-01", command)

    def test_each_node_gets_its_own_config_with_the_vm_addresses(self):
        for index, name in enumerate(("node-01", "node-02", "node-03")):
            config = tomllib.loads(by_hand.node_config(guide(), index, ADDRESSES))
            self.assertEqual(config["node"]["name"], name)
            self.assertEqual(config["network"]["advertise_address"], ADDRESSES[index])
            self.assertEqual(config["dns"]["listen"], f"{ADDRESSES[index]}:53")
            self.assertEqual(config["security"]["bootstrap_peers"], ADDRESSES)
            self.assertEqual(config["cluster"]["join"], [] if index == 0 else [f"{ADDRESSES[0]}:9443"])

    def test_extra_tables_are_appended_and_must_parse(self):
        extra = '[testing]\nsafety_class = "development"\n'
        config = tomllib.loads(by_hand.node_config(guide(), 1, ADDRESSES, extra))
        self.assertEqual(config["testing"]["safety_class"], "development")
        with self.assertRaises(tomllib.TOMLDecodeError):
            by_hand.node_config(guide(), 1, ADDRESSES, "[testing\n")

    def test_the_first_unit_listens_on_loopback_until_its_token_exists(self):
        self.assertIn("--listen 127.0.0.1:9117", by_hand.unit_file(guide(), 0))
        self.assertIn("--listen 0.0.0.0:9117", by_hand.unit_file(guide(), 1))
        opened = by_hand.open_listener(guide(), by_hand.unit_file(guide(), 0))
        self.assertIn("--listen 0.0.0.0:9117", opened)
        self.assertNotIn("127.0.0.1:9117", opened)

    def test_the_join_pins_the_fingerprint_placeholder(self):
        command = by_hand.join_command(guide(), 1, ADDRESSES)
        self.assertIn(f'--ca-fingerprint "{by_hand.FINGERPRINT}"', command)
        self.assertIn(f"https://{ADDRESSES[0]}:9117", command)
        self.assertIn("--node-id node-02", command)


class PipeTests(unittest.TestCase):
    def test_a_pipe_over_ssh_splits_into_its_two_ends(self):
        block = ("# Copy to Node 2\n"
                 "sudo cat /etc/k | ssh user@192.168.0.102 \\\n"
                 "'sudo install -m 0600 /dev/stdin /etc/k'\n\n"
                 "relish join-token create --node-id node-03 --ttl 15m \\\n"
                 "  | ssh user@192.168.0.103 'install -m 0600 /dev/stdin ~/node-03.join'\n")
        self.assertEqual(by_hand.pipes(block), [
            ("sudo cat /etc/k", "192.168.0.102", "sudo install -m 0600 /dev/stdin /etc/k"),
            ("relish join-token create --node-id node-03 --ttl 15m", "192.168.0.103",
             "install -m 0600 /dev/stdin ~/node-03.join"),
        ])

    def test_a_line_that_isnt_a_pipe_over_ssh_is_a_changed_guide(self):
        with self.assertRaises(by_hand.GuideChanged):
            by_hand.pipes("scp a b\n")

    def test_the_guide_copies_the_key_and_a_token_to_nodes_2_and_3(self):
        steps = [s for s in by_hand.plan(guide(), ADDRESSES, "v0.4.1", "https://x.test/d")
                 if s.kind == "pipe"]
        self.assertEqual([(s.section, s.node, s.target) for s in steps],
                         [("4.1", 0, 1), ("4.1", 0, 2), ("4.2", 0, 1), ("4.2", 0, 2)])
        self.assertIn("prod-master.key", steps[0].text)
        self.assertIn("--node-id node-02", steps[2].text)


class PlanTests(unittest.TestCase):
    def plan(self, **options):
        return by_hand.plan(guide(), ADDRESSES, "v0.4.1", "https://x.test/d", **options)

    def test_management_steps_run_with_the_guides_exports(self):
        status = [s for s in self.plan() if s.section == "6.3"][0]
        self.assertIn('export RELIABURGER_ENDPOINT="https://127.0.0.1:9117"', status.text)
        self.assertIn("admin.token", status.text)
        self.assertIn("relish status", status.text)
        self.assertEqual(status.node, 0)

    def test_every_node_installs_before_node_1_initialises(self):
        steps = self.plan()
        installs = [i for i, s in enumerate(steps) if s.label == "install bun and relish"]
        init = [i for i, s in enumerate(steps) if s.section == "3.1"][0]
        self.assertEqual(len(installs), 3)
        self.assertLess(max(installs), init)

    def test_node_3_joins_after_node_2(self):
        steps = self.plan()
        joins = [(s.section, s.node) for s in steps if s.section in ("4.3", "4.4") and s.kind == "run"]
        self.assertEqual(joins[0], ("4.3", 1))
        self.assertEqual(joins[-1], ("4.4", 2))

    def test_the_token_is_minted_once_the_api_answers(self):
        # systemctl says active before Bun listens, so §3.4 itself waits for
        # the API before the token command; minting is never retried, and
        # the lane adds no wait of its own.
        steps = self.plan()
        [mint] = [s for s in steps if s.label == "the admin token"]
        self.assertEqual(mint.retry, 0)
        wait = mint.text.index("https://127.0.0.1:9117/v1/health")
        self.assertLess(wait, mint.text.index("relish token create"))
        self.assertFalse([s for s in steps if s.label.startswith("(harness) wait")])

    def test_a_guide_that_mints_before_the_api_answers_is_a_changed_guide(self):
        text = guide().replace("https://127.0.0.1:9117/v1/health", "https://127.0.0.1:9117/")
        with self.assertRaisesRegex(by_hand.GuideChanged, "3.4"):
            by_hand.plan(text, ADDRESSES, "v0.4.1", "https://example.invalid")

    def test_until_stops_after_a_section(self):
        sections = {s.section for s in self.plan(until="4")}
        self.assertIn("4.4", sections)
        self.assertNotIn("6.1", sections)

    def test_files_go_where_the_guide_says(self):
        files = {(s.node, s.path) for s in self.plan() if s.kind == "file"}
        for node in range(3):
            self.assertIn((node, "/etc/reliaburger/node.toml"), files)
            self.assertIn((node, "/etc/systemd/system/reliaburger.service"), files)
        hello = [s for s in self.plan() if s.kind == "userfile"][0]
        self.assertEqual((hello.node, hello.path), (0, "hello.toml"))
        self.assertIn("[app.hello]", hello.text)

    def test_the_curls_wait_for_the_ingress(self):
        curls = [s for s in self.plan() if s.section == "7.4"]
        self.assertEqual(len(curls), 3)
        self.assertTrue(all(s.retry > 0 for s in curls))
        self.assertIn(f"http://{ADDRESSES[2]}/", curls[2].text)

    def test_the_manifest_round_trips_through_render(self):
        with tempfile.TemporaryDirectory() as directory:
            by_hand.render(self.plan(), Path(directory))
            manifest = (Path(directory) / "steps.tsv").read_text().splitlines()
            self.assertEqual(len(manifest), len(self.plan()))
            first = manifest[0].split("\t")
            self.assertEqual(first[:3], ["001", "run", "1"])
            self.assertTrue((Path(directory) / first[6]).is_file())


class FingerprintTests(unittest.TestCase):
    INIT = ("  Root CA:         serial 0x01\n  Node CA:         serial 0x02\n"
            "  Root CA:         sha256:" + "ab" * 32 + "\n")

    def test_the_sha256_root_ca_line_is_the_fingerprint(self):
        self.assertEqual(by_hand.fingerprint(self.INIT), "sha256:" + "ab" * 32)

    def test_no_fingerprint_is_an_error(self):
        with self.assertRaises(ValueError):
            by_hand.fingerprint("  Root CA:         serial 0x01\n")


class VerdictTests(unittest.TestCase):
    def test_voters_reads_the_status_council_line(self):
        self.assertEqual(by_hand.voters("cluster: HEALTHY\ncouncil   3/3 voters, leader node-01\n"), (3, 3))
        self.assertIsNone(by_hand.voters("cluster: DOWN\n"))

    def test_apps_ready_counts_ready_instances(self):
        answer = json.dumps([{"state": "ready"}, {"state": "ready"}, {"state": "preparing"}])
        self.assertEqual(by_hand.ready_instances(answer), 2)
        self.assertEqual(by_hand.ready_instances("[]"), 0)


class CandidateTests(unittest.TestCase):
    def test_an_installed_binary_must_match_candidate_json(self):
        with tempfile.TemporaryDirectory() as directory:
            record = Path(directory) / "candidate.json"
            record.write_text(json.dumps({"version": "v0.4.1", "commit": "a" * 40, "assets": {
                "bun-linux-aarch64": {"sha256": hashlib.sha256(b"bun").hexdigest(), "size": 3}}}))
            self.assertEqual(by_hand.check_installed(record, "bun-linux-aarch64",
                                                     hashlib.sha256(b"bun").hexdigest()), [])
            self.assertTrue(by_hand.check_installed(record, "bun-linux-aarch64", "0" * 64))
            self.assertTrue(by_hand.check_installed(record, "relish-linux-aarch64", "0" * 64))


class ScriptTests(unittest.TestCase):
    """The shell side: its arguments, and that it refuses before touching Lima."""

    def run_script(self, *arguments):
        environment = dict(os.environ, PATH="/usr/bin:/bin")
        return subprocess.run(["bash", str(SCRIPT), *arguments], capture_output=True, text=True,
                              env=environment, timeout=30)

    def test_it_needs_a_record(self):
        result = self.run_script("--base-url", "https://x.test/d")
        self.assertEqual(result.returncode, 2)
        self.assertIn("usage", result.stderr)

    def test_it_never_overwrites_a_record(self):
        with tempfile.NamedTemporaryFile(suffix=".md") as existing:
            result = self.run_script("--base-url", "https://x.test/d", "--record", existing.name)
        self.assertEqual(result.returncode, 2)
        self.assertIn("never overwritten", result.stderr)

    def test_a_digest_must_be_sha256(self):
        result = self.run_script("--base-url", "https://x.test/d", "--qualified-digest", "abc",
                                 "--record", "/tmp/rb-by-hand-not-there.md")
        self.assertEqual(result.returncode, 2)
        self.assertIn("SHA-256", result.stderr)

    def test_the_vms_are_named_and_deleted_by_the_lane(self):
        library = LIBRARY.read_text()
        self.assertIn('limactl delete --force "$vm"', library)
        self.assertIn("ssh-setup-vm.yaml", library)
        self.assertIn("trap", SCRIPT.read_text())

    def test_the_record_lists_the_deviations(self):
        script = SCRIPT.read_text()
        self.assertIn("## Deviations from the guide", script)
        self.assertIn("by_hand.py", script)
        # §3.4 waits for the API itself now: that's no deviation.
        self.assertNotIn("waits for Bun", script)

    def test_shellcheck_is_clean(self):
        shellcheck = subprocess.run(["sh", "-c", "command -v shellcheck"], capture_output=True, text=True)
        if shellcheck.returncode != 0:
            self.skipTest("shellcheck isn't installed")
        result = subprocess.run(["shellcheck", "-x", str(SCRIPT), str(LIBRARY)],
                                capture_output=True, text=True, cwd=HERE)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
