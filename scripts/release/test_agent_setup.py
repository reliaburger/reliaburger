"""Tests for agent_setup.py: the agent playbook's pieces the gate runs (#2557).

The qualification lanes boot VMs with the manual's `agent-cloud-init` block,
hold `relish setup -o json` to the fields the playbook tells an agent to
quote, and run the report's `teardown` command. These tests pin each piece
against the manual as it is, so a reworded chapter breaks here rather than
halfway through a gate.
"""
import io
import json
import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import agent_setup  # noqa: E402

REPOSITORY = Path(__file__).resolve().parents[2]
AGENT_CHAPTER = REPOSITORY / "docs/manual/16_working-with-an-ai-agent.md"
KEY = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIThrowawayTestKeyOnly qualify@test"


def servers_report(**changes):
    report = {
        "cluster": "servers",
        "kind": "servers",
        "version": "0.3.4",
        "seconds": 300.0,
        "stages": [],
        "nodes": [
            {"name": "node-1", "address": "192.168.104.2", "ssh": "reliaburger@127.0.0.1:50001"},
            {"name": "node-2", "address": "192.168.104.3", "ssh": "reliaburger@127.0.0.1:50002"},
        ],
        "api": "https://127.0.0.1:9117",
        "context": "/tmp/home/context.json",
        "app": "http://127.0.0.1",
        "state_directory": "/tmp/home/setup/servers",
        "timings_file": None,
        "back_up": "/tmp/home/security/servers",
        "root_backup": {"backup": "/tmp/home/root.age", "identity": "/tmp/home/root.key"},
        "next": [
            {"run": "relish status", "why": "every app and node"},
            {"run": "relish wtf", "why": "anything that needs attention"},
        ],
        "teardown": {
            "kind": "command",
            "run": "relish setup --ssh reliaburger@127.0.0.1:50001,reliaburger@127.0.0.1:50002"
            " --name servers --remove --yes",
        },
        "warnings": [],
    }
    report.update(changes)
    return report


def servers_envelope(**changes):
    """What `setup --ssh -o json` prints: the report's facts as `data`, its
    `next` and `warnings` in the envelope (#2557)."""
    report = servers_report(**changes)
    next_steps = [dict(step, read_only=True) for step in report.pop("next") or []]
    warnings = report.pop("warnings")
    return {
        "schema": "relish.agent/v2",
        "command": "setup ssh",
        "ok": True,
        "relish": {"version": "0.4.0"},
        "data": report,
        "truncated": False,
        "next": next_steps,
        "warnings": warnings,
    }


def laptop_report(**changes):
    report = servers_report(
        cluster="quickstart",
        kind="laptop",
        nodes=[{"name": "node-1", "address": None, "ssh": None}],
        app="http://localhost:18080",
        back_up=None,
        next=[{"run": "relish status", "why": "every app and node"}],
        teardown={"kind": "command", "run": "relish local destroy --name quickstart --yes"},
    )
    report.update(changes)
    return report


def problems(text, kind):
    return agent_setup.report_problems(text, kind)


class CloudInitTests(unittest.TestCase):
    def test_the_block_is_the_manuals_yaml_with_only_the_key_replaced(self):
        manual = AGENT_CHAPTER.read_text()
        user_data = agent_setup.cloud_init(manual, KEY)
        self.assertTrue(user_data.startswith("#cloud-config\n"), user_data[:40])
        self.assertIn(f"      - {KEY}\n", user_data)
        self.assertNotIn("replace-with-your-public-key", user_data)
        self.assertNotIn("```", user_data)
        original = agent_setup.cloud_init(manual, agent_setup.PLACEHOLDER_KEY)
        self.assertIn(original.strip(), manual)

    def test_the_block_keeps_the_user_the_playbook_promises(self):
        user_data = agent_setup.cloud_init(AGENT_CHAPTER.read_text(), KEY)
        self.assertIn("- name: reliaburger\n", user_data)
        self.assertIn('sudo: "ALL=(ALL) NOPASSWD:ALL"', user_data)

    def test_a_manual_without_the_markers_is_refused(self):
        with self.assertRaisesRegex(agent_setup.PlaybookError, "agent-cloud-init:start"):
            agent_setup.cloud_init("# no block here\n", KEY)

    def test_a_block_without_the_placeholder_key_is_refused(self):
        manual = "<!-- agent-cloud-init:start -->\n```yaml\n#cloud-config\n```\n<!-- agent-cloud-init:end -->\n"
        with self.assertRaisesRegex(agent_setup.PlaybookError, "placeholder"):
            agent_setup.cloud_init(manual, KEY)

    def test_a_key_must_be_one_public_key_line(self):
        with self.assertRaisesRegex(agent_setup.PlaybookError, "one line"):
            agent_setup.cloud_init(AGENT_CHAPTER.read_text(), KEY + "\nruncmd: [reboot]")


class ReportTests(unittest.TestCase):
    def test_a_complete_servers_report_passes(self):
        self.assertEqual(problems(json.dumps(servers_envelope(), indent=2) + "\n", "servers"), [])

    def test_a_complete_laptop_report_passes(self):
        self.assertEqual(problems(json.dumps(laptop_report()), "laptop"), [])

    def test_two_documents_on_stdout_fail(self):
        text = json.dumps(servers_envelope()) + "\n" + json.dumps({"ok": True})
        self.assertEqual(
            problems(text, "servers"), ["stdout holds more than one JSON document"]
        )

    def test_a_progress_line_on_stdout_fails(self):
        text = "cluster servers ready in 300.0s\n" + json.dumps(servers_envelope())
        self.assertEqual(len(problems(text, "servers")), 1)
        self.assertIn("not one JSON document", problems(text, "servers")[0])

    def test_empty_stdout_fails(self):
        self.assertIn("not one JSON document", problems("", "servers")[0])

    def test_every_missing_field_is_named(self):
        envelope = servers_envelope()
        del envelope["data"]["root_backup"]
        del envelope["data"]["teardown"]
        found = problems(json.dumps(envelope), "servers")
        self.assertIn("missing field root_backup", found)
        self.assertIn("missing field teardown", found)

    def test_a_null_field_still_counts_as_present(self):
        self.assertEqual(problems(json.dumps(laptop_report(back_up=None)), "laptop"), [])

    def test_a_node_without_ssh_fails(self):
        nodes = [{"name": "node-1", "address": None}]
        self.assertIn("node 1 has no ssh field", problems(json.dumps(laptop_report(nodes=nodes)), "laptop"))

    def test_a_servers_node_needs_its_ssh_destination(self):
        nodes = [{"name": "node-1", "address": None, "ssh": None}]
        self.assertIn(
            "node 1 has no ssh destination",
            problems(json.dumps(servers_envelope(nodes=nodes)), "servers"),
        )

    def test_a_servers_teardown_must_be_the_remove_command(self):
        for teardown in [
            {"kind": "manual", "chapter": "getting-started", "reason": "x"},
            {"kind": "command", "run": "relish setup --ssh a,b --name servers --remove"},
            {"kind": "command", "run": "relish local destroy --name servers --yes"},
            {"kind": "command", "run": "relish setup --ssh a,b --name other --remove --yes"},
        ]:
            found = problems(json.dumps(servers_envelope(teardown=teardown)), "servers")
            self.assertEqual(len(found), 1, teardown)

    def test_a_laptop_teardown_must_be_the_destroy_command(self):
        teardown = {"kind": "command", "run": "relish local stop --name quickstart"}
        found = problems(json.dumps(laptop_report(teardown=teardown)), "laptop")
        self.assertEqual(len(found), 1)
        self.assertIn("local destroy --name quickstart --yes", found[0])

    def test_no_next_commands_fails(self):
        self.assertIn("next lists no commands", problems(json.dumps(servers_envelope(next=[])), "servers"))

    def test_a_bare_report_over_ssh_fails(self):
        """Setup over SSH answers in the envelope the guide tells agents to
        read, as its removal does (#2557, gap 3)."""
        self.assertEqual(
            problems(json.dumps(servers_report()), "servers"),
            ["over SSH, stdout is not the relish.agent envelope"],
        )

    def test_a_next_step_without_read_only_fails(self):
        envelope = servers_envelope()
        del envelope["next"][0]["read_only"]
        self.assertIn(
            "next step 1 doesn't say whether it's read_only",
            problems(json.dumps(envelope), "servers"),
        )

    def test_a_failure_envelope_over_ssh_names_its_code(self):
        envelope = {
            "schema": "relish.agent/v2",
            "command": "setup ssh",
            "ok": False,
            "relish": {"version": "0.4.0"},
            "error": {"code": "setup_stopped", "message": "a: apt-get failed"},
        }
        found = problems(json.dumps(envelope), "servers")
        self.assertEqual(len(found), 1)
        self.assertIn("setup_stopped", found[0])

    def test_an_enveloped_laptop_report_fails(self):
        text = json.dumps({"ok": True, "schema": "relish.agent/v2", "data": laptop_report()})
        self.assertEqual(
            problems(text, "laptop"), ["a laptop setup prints its report, not an envelope"]
        )


class CommandLineTests(unittest.TestCase):
    def run_main(self, *arguments):
        stdout, stderr = io.StringIO(), io.StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            status = agent_setup.main(list(arguments))
        return status, stdout.getvalue(), stderr.getvalue()

    def write(self, name, text):
        directory = Path(self.enterContext(__import__("tempfile").TemporaryDirectory()))
        path = directory / name
        path.write_text(text)
        return path

    def test_check_exits_1_and_names_each_problem(self):
        path = self.write("setup.json", json.dumps(servers_envelope(next=[], warnings=None)))
        status, _, stderr = self.run_main("check", str(path), "--kind", "servers")
        self.assertEqual(status, 1)
        self.assertIn("next lists no commands", stderr)
        self.assertIn("warnings is not a list", stderr)

    def test_next_prints_one_command_a_line(self):
        for document in (servers_envelope(), laptop_report(next=servers_report()["next"])):
            path = self.write("setup.json", json.dumps(document))
            self.assertEqual(
                self.run_main("next", str(path)), (0, "relish status\nrelish wtf\n", "")
            )

    def test_get_reads_the_envelopes_data(self):
        path = self.write("setup.json", json.dumps(servers_envelope()))
        self.assertEqual(self.run_main("get", str(path), "app")[1], "http://127.0.0.1\n")
        self.assertEqual(self.run_main("get", str(path), "seconds")[1], "300.0\n")

    def test_get_prints_the_app_and_the_teardown_command(self):
        path = self.write("setup.json", json.dumps(laptop_report()))
        self.assertEqual(self.run_main("get", str(path), "app")[1], "http://localhost:18080\n")
        self.assertEqual(
            self.run_main("get", str(path), "teardown.run")[1],
            "relish local destroy --name quickstart --yes\n",
        )

    def test_cloud_init_reads_the_key_from_a_file(self):
        key = self.write("key.pub", KEY + "\n")
        status, stdout, _ = self.run_main("cloud-init", str(AGENT_CHAPTER), str(key))
        self.assertEqual(status, 0)
        self.assertIn(KEY, stdout)


    def test_removed_passes_only_an_answer_that_removed_everything(self):
        def envelope(results, local="deleted", **changes):
            answer = {
                "ok": True,
                "command": "setup remove",
                "data": {
                    "cluster": "servers",
                    "confirmed": True,
                    "machines": [{"ssh": f"u@{n}", "result": r} for n, r in enumerate(results)],
                    "local": {"state_directory": "/tmp/s", "result": local},
                },
            }
            answer.update(changes)
            return answer

        cases = [
            (envelope(["removed", "removed"]), "removed", 0),
            (envelope(["clean", "clean"], local="none"), "clean", 0),
            (envelope(["removed", "failed"], local="kept"), "removed", 1),
            (envelope(["removed"]), "removed", 1),
            (envelope(["removed", "removed"], ok=False), "removed", 1),
            (envelope(["removed", "removed"], command="status"), "removed", 1),
            (envelope(["clean", "clean"], local="kept"), "clean", 1),
        ]
        for answer, expect, expected in cases:
            path = self.write("remove.json", json.dumps(answer))
            status = self.run_main("removed", str(path), "--machines", "2", "--expect", expect)[0]
            self.assertEqual(status, expected, answer)

    def test_not_found_passes_only_a_not_found_failure_envelope(self):
        gone = {"ok": False, "command": "local status", "error": {"code": "not_found"}}
        cases = [
            (gone, 0),
            (dict(gone, ok=True), 1),
            (dict(gone, error={"code": "internal"}), 1),
            ({"name": "laptop", "nodes": []}, 1),
        ]
        for envelope, expected in cases:
            path = self.write("status.json", json.dumps(envelope))
            self.assertEqual(self.run_main("not-found", str(path))[0], expected, envelope)
        empty = self.write("status.json", "")
        status, _, stderr = self.run_main("not-found", str(empty))
        self.assertEqual(status, 1)
        self.assertIn("not one JSON document", stderr)


class StagedInstallScriptTest(unittest.TestCase):
    """qualify-staged-install.sh --agent, read as text: it runs only in a gate."""

    SCRIPT = (Path(__file__).with_name("qualify-staged-install.sh")).read_text()

    def test_the_teardown_check_wants_exit_5_and_the_not_found_envelope(self):
        # Any non-zero exit used to pass, a crash included (#2577 review).
        self.assertIn('local status --name "$cluster" -o json', self.SCRIPT)
        self.assertIn('[ "$status" -eq 5 ]', self.SCRIPT)
        self.assertIn('"$agent_setup" not-found', self.SCRIPT)
        self.assertNotIn('[ "$status" -ne 0 ] && [ -z "$left" ]', self.SCRIPT)

    def test_setup_log_is_written_before_it_is_grepped(self):
        # Bash doesn't wait for a `>(tee ...)` process substitution, so the
        # grep after setup could read the log before tee had written it.
        self.assertNotIn("2> >(tee", self.SCRIPT)
        self.assertIn('| tee "$evidence/setup.log" >&2', self.SCRIPT)

if __name__ == "__main__":
    unittest.main()
