"""The gitops soak feature (the soak coverage plan's chunk M, #2646): Sync
from Git, with a Git server on the host.

The checks run on snapshot fixtures, the convergence judgement on recorded
API answers, and the shell hooks with the harness's helpers stubbed and a
real `git daemon` on a loopback port, so nothing here needs a VM."""
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
FEATURE_SH = RELEASE / "sustained" / "features" / "gitops.sh"
HELPER = RELEASE / "soak_features" / "gitops.py"
NOW = 1_790_000_000
SHA = "a" * 40
OLD = "b" * 40


def gitops():
    return checker.feature_modules()["gitops"]


def snapshot(directory, files):
    path = Path(directory)
    path.mkdir(parents=True, exist_ok=True)
    for name, value in files.items():
        if isinstance(value, list):
            value = "".join(json.dumps(item) + "\n" for item in value)
        (path / name).write_text(value if isinstance(value, str) else json.dumps(value))
    return path


def action(kind, cycle, outcome="ok", seconds=30, **fields):
    return dict(kind=kind, id=f"c{cycle}-{kind}", start=NOW + cycle * 600, end=NOW + cycle * 600 + (seconds or 120),
                outcome=outcome, seconds=seconds, **fields)


def status(applied=SHA, error=None, fetched=None):
    return {"config": {"repo": "git://host.lima.internal:9418/soak.git"},
            "sync": {"last_applied_commit": {"sha": applied} if applied else None,
                     "last_fetched_commit": {"sha": fetched or applied} if (fetched or applied) else None,
                     "last_error": error, "consecutive_failures": 1 if error else 0}}


def spec(step):
    return {"app": "soak-git-a", "namespace": "soak-gitops", "gitops_owned": True,
            "spec": {"env": {"SOAK_GITOPS_STEP": str(step)}}}


def apps(*names):
    """A GET /v1/diagnostics/apps answer naming NAMES in soak-gitops, and one elsewhere."""
    return [dict(app=name, namespace="soak-gitops", desired_replicas=1) for name in names] + [
        dict(app="soak-git-b", namespace="default", desired_replicas=1)]


def instances(*rows):
    return [dict(app_name=app, namespace="soak-gitops", state=state) for app, state in rows]


class Converged(unittest.TestCase):
    """The harness's helper: does the cluster run the repository's HEAD?"""

    def judge(self, **overrides):
        arguments = dict(status=status(), spec_a=spec(3), apps=apps("soak-git-a", "soak-git-b"),
                         instances=instances(("soak-git-a", "ready"), ("soak-git-b", "ready")),
                         sha=SHA, step=3, b="present")
        arguments.update(overrides)
        return gitops().converged(**arguments)

    def test_head_applied_and_running_has_converged(self):
        self.assertEqual(self.judge(), (True, "running " + SHA[:12]))

    def test_an_older_applied_commit_has_not(self):
        done, reason = self.judge(status=status(applied=OLD))
        self.assertFalse(done)
        self.assertIn(f"applied {OLD[:12]}", reason)

    def test_the_spec_must_carry_the_commits_step(self):
        done, reason = self.judge(spec_a=spec(2))
        self.assertFalse(done)
        self.assertIn("step 2", reason)

    def test_a_ready_instance_of_each_app_is_needed(self):
        done, reason = self.judge(instances=instances(("soak-git-a", "starting"), ("soak-git-b", "ready")))
        self.assertFalse(done)
        self.assertIn("soak-git-a", reason)

    def test_a_deleted_app_must_be_gone_from_the_spec_and_every_node(self):
        gone = dict(b="absent", apps=apps("soak-git-a"))
        self.assertTrue(self.judge(instances=instances(("soak-git-a", "ready"), ("soak-git-b", "stopped")),
                                   **gone)[0])
        done, reason = self.judge(instances=instances(("soak-git-a", "ready"), ("soak-git-b", "stopping")), **gone)
        self.assertFalse(done)
        self.assertIn("soak-git-b still has", reason)
        done, reason = self.judge(b="absent")
        self.assertFalse(done)
        self.assertIn("soak-git-b is still declared", reason)

    def test_no_answer_about_the_desired_apps_is_not_a_deletion(self):
        done, reason = self.judge(b="absent", apps=None)
        self.assertFalse(done)
        self.assertIn("no desired-apps answer", reason)

    def test_an_instance_in_another_namespace_does_not_count(self):
        rows = [dict(app_name="soak-git-a", namespace="default", state="ready"),
                dict(app_name="soak-git-b", namespace="soak-gitops", state="ready")]
        self.assertFalse(self.judge(instances=rows)[0])

    def test_a_refused_commit_names_its_sha_and_the_signature(self):
        error = (f"commit {SHA} modifies a script field but has no verified signature (status: NotChecked); "
                 "configure [gitops] trusted_signing_keys and sign the commit")
        self.assertTrue(gitops().refused(status(applied=OLD, error=error), SHA))
        self.assertFalse(gitops().refused(status(applied=SHA, error=error), SHA))
        self.assertFalse(gitops().refused(status(applied=OLD, error="fetch failed"), SHA))
        self.assertFalse(gitops().refused(status(applied=OLD), SHA))

    def test_the_command_line_reads_the_answers_from_files(self):
        with tempfile.TemporaryDirectory() as directory:
            files = snapshot(directory, {"status.json": status(), "a.json": spec(3),
                                         "apps.json": json.dumps(apps("soak-git-a")),
                                         "instances.json": json.dumps(instances(("soak-git-a", "ready")))})
            result = subprocess.run(["python3", str(HELPER), "converged", "--status", str(files / "status.json"),
                                     "--spec-a", str(files / "a.json"), "--apps", str(files / "apps.json"),
                                     "--instances", str(files / "instances.json"), "--sha", SHA, "--step", "3",
                                     "--b", "absent"], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            result = subprocess.run(["python3", str(HELPER), "refused", "--status", str(files / "status.json"),
                                     "--sha", SHA], capture_output=True, text=True)
            self.assertEqual(result.returncode, 1)


class Findings(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.state = {}

    def tearDown(self):
        self.temp.cleanup()

    def check(self, name, files, fault_window=False):
        return gitops().findings(self.state, snapshot(self.root / name, files), NOW, fault_window)

    def test_a_running_server_and_good_actions_find_nothing(self):
        found = self.check("s1", {"gitops-server.json": {"alive": True},
                                  "gitops-actions.jsonl": [action("commit", 0, sha=SHA, step=1, deletes=False)]})
        self.assertEqual(found, [])

    def test_a_dead_server_fails_and_says_it_was_restarted(self):
        found = self.check("s1", {"gitops-server.json": {"alive": False, "stopped": {"reason": "exited"}}})
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("gitops-server", "fail")])

    def test_a_server_an_earlier_harness_started_is_a_warning(self):
        found = self.check("s1", {"gitops-server.json": {"alive": False, "harness": 200,
                                                         "stopped": {"parent": 100, "reason": "the harness has gone"}}})
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("gitops-server", "warn")])
        found = self.check("s2", {"gitops-server.json": {"alive": False, "harness": 200,
                                                         "stopped": {"parent": 200, "reason": "exited"}}})
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("gitops-server", "fail")])

    def test_a_failed_action_fails_once(self):
        failed = action("commit", 1, outcome="failed", seconds=None, detail="not running HEAD after 120 s: x")
        self.assertEqual([item["severity"] for item in self.check("s1", {"gitops-actions.jsonl": [failed]})],
                         ["fail"])
        self.assertEqual(self.check("s2", {"gitops-actions.jsonl": [failed]}), [])

    def test_a_commit_slower_than_the_limit_fails_even_if_the_hook_said_ok(self):
        found = self.check("s1", {"gitops-actions.jsonl": [action("commit", 0, seconds=121)]})
        self.assertEqual([item["severity"] for item in found], ["fail"])
        self.assertIn("121 s", found[0]["detail"])

    def test_the_first_sync_has_longer(self):
        self.assertEqual(self.check("s1", {"gitops-actions.jsonl": [action("initial", 0, seconds=200)]}), [])


class Gates(unittest.TestCase):
    def gates(self, actions, tier="final"):
        state = {}
        with tempfile.TemporaryDirectory() as directory:
            gitops().findings(state, snapshot(directory, {"gitops-actions.jsonl": actions}), NOW, False)
        return {row["check"]: row for row in gitops().gates(state, {"tier": tier}, 3600)}

    def final_actions(self):
        actions = [action("initial", 0, seconds=40)]
        for cycle in range(8):
            actions.append(action("commit", cycle, seconds=20 + cycle, deletes=cycle % 3 == 2))
            if cycle % 3 == 1:
                actions.append(action("unsigned", cycle, seconds=50, refused_after=16))
        return actions

    def test_a_clean_final_passes_every_row(self):
        rows = self.gates(self.final_actions())
        self.assertEqual({row["verdict"] for row in rows.values()}, {"PASS"}, rows)
        commits = rows["each commit runs within 120 s, outside fault windows"]
        self.assertEqual(commits["observed"], "8 of 8 commits, slowest 27 s")
        self.assertEqual(rows["each deletion removes its app within 120 s"]["observed"], "2 of 2 deletions")
        self.assertEqual(rows["an unsigned commit that adds a script is refused"]["observed"],
                         "3 of 3 refused, the applied commit held; reverted each time")

    def test_one_failed_commit_fails_its_row(self):
        actions = self.final_actions() + [action("commit", 9, outcome="failed", seconds=None)]
        rows = self.gates(actions)
        self.assertEqual(rows["each commit runs within 120 s, outside fault windows"]["verdict"], "FAIL")

    def test_too_few_of_anything_fails(self):
        rows = self.gates([action("commit", 0, deletes=False)])
        self.assertEqual(rows["each commit runs within 120 s, outside fault windows"]["verdict"], "FAIL")
        self.assertEqual(rows["each deletion removes its app within 120 s"]["verdict"], "FAIL")
        self.assertEqual(rows["an unsigned commit that adds a script is refused"]["verdict"], "FAIL")
        fast = self.gates([action("commit", 0), action("commit", 2, deletes=True), action("unsigned", 1)], "fast")
        self.assertEqual({row["verdict"] for row in fast.values()}, {"PASS"})

    def test_a_custom_tier_owes_no_deletion_or_refusal(self):
        rows = self.gates([action("commit", 0)], "custom")
        self.assertEqual({row["verdict"] for row in rows.values()}, {"PASS"})

    def test_the_items_owed_follow_the_tier(self):
        self.assertEqual(gitops().required({"tier": "final"}),
                         {"feature:gitops:commit": 4, "feature:gitops:delete": 2, "feature:gitops:unsigned": 2})
        self.assertEqual(gitops().required({"tier": "fast"}),
                         {"feature:gitops:commit": 1, "feature:gitops:delete": 1, "feature:gitops:unsigned": 1})
        self.assertEqual(gitops().required({"tier": "custom"}), {"feature:gitops:commit": 1})

    def test_on_probation(self):
        self.assertIs(gitops().PROBATION, True)


def bash(script, cwd=None):
    return subprocess.run(["bash", "-c", script], capture_output=True, text=True, cwd=cwd, timeout=120)


class Hooks(unittest.TestCase):
    """gitops.sh's hooks with the harness's helpers stubbed."""

    def run_hooks(self, body, extra=""):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "metadata.json").write_text("{}")
            log = evidence / "log"
            log.touch()
            script = f"""set -euo pipefail
evidence={evidence}; repository={RELEASE.parent.parent}; feature_checks_dir={RELEASE / "soak_features"}
duration=60; quiet_tail=0; schedule=compressed
LOG={log}
vm=('' rb-a-1 rb-a-2 rb-a-3); down=('' 0 0 0)
meta() {{ python3 - "$evidence/metadata.json" "$@" <<'PY'
import json, sys
path, key, value = sys.argv[1:4]
data = json.load(open(path))
if key.endswith("+"):
    data.setdefault(key[:-1], []).append(value)
else:
    data[key] = json.loads(value[5:]) if value.startswith("json:") else value
json.dump(data, open(path, "w"))
PY
}}
meta_get() {{ python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get(sys.argv[2], ""))' "$evidence/metadata.json" "$1"; }}
event() {{ echo "event $*" >> "$LOG"; }}
feature_done() {{ echo "done $*" >> "$LOG"; }}
feature_time_left() {{ echo 600; }}
feature_wait() {{ echo "$1"; }}
gsh() {{ echo "gsh $1 $2" >> "$LOG"; }}
rel() {{ echo "rel $*" >> "$LOG"; }}
api_node() {{ echo 1; }}
api_get() {{ echo "api_get $*" >> "$LOG"; echo '{{}}'; }}
instances_json() {{ echo '[]'; }}
say() {{ :; }}
. "{FEATURE_SH}"
{extra}
{body}
"""
            result = bash(script)
            files = {str(path.relative_to(evidence)): path for path in evidence.rglob("*") if path.is_file()}
            log_text = log.read_text()
            outputs = {name: (path.read_text(errors="replace") if path.stat().st_size < 100_000 else "")
                       for name, path in files.items() if ".git/" not in name and "/objects/" not in name}
            return result, log_text, outputs

    def test_the_tree_at_each_step_is_two_apps_and_a_namespace_the_cluster_takes(self):
        result, _, files = self.run_hooks('mkdir -p "$evidence/t"; gitops_write_tree "$evidence/t" 7 present\n'
                                          'mkdir -p "$evidence/u"; gitops_write_tree "$evidence/u" 8 absent unsigned')
        self.assertEqual(result.returncode, 0, result.stderr)
        present = tomllib.loads(files["t/soak.toml"])
        self.assertIn("soak-gitops", present["namespace"])
        app = present["app"]["soak-git-a"]
        self.assertEqual((app["namespace"], app["env"]["SOAK_GITOPS_STEP"], app["replicas"]),
                         ("soak-gitops", "7", 1))
        self.assertIn("@sha256:", app["image"])
        self.assertIn("soak-git-b", tomllib.loads(files["t/soak-b.toml"])["app"])
        self.assertNotIn("u/soak-b.toml", files)
        self.assertNotIn("t/unsigned.toml", files)
        unsigned = tomllib.loads(files["u/unsigned.toml"])["app"]["soak-git-script"]
        self.assertIn("script", unsigned)
        for name in ("t/soak.toml", "t/soak-b.toml", "u/soak.toml", "u/unsigned.toml"):
            self.assertNotIn("owner", files[name])

    def test_the_cycle_plan_names_each_cycles_items(self):
        result, _, _ = self.run_hooks('for i in 0 1 2 3 4 5 6 7; do echo "$i $(feature_gitops_plan "$i" | tr "\\n" " ")"; done')
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = dict(line.split(" ", 1) for line in result.stdout.splitlines())
        self.assertEqual(lines["0"].split(), ["feature:gitops:commit"])
        self.assertEqual(lines["1"].split(), ["feature:gitops:commit", "feature:gitops:unsigned"])
        self.assertEqual(lines["2"].split(), ["feature:gitops:commit", "feature:gitops:delete"])
        planned = " ".join(lines.values()).split()
        owed = gitops().required({"tier": "final"})
        for item, count in owed.items():
            self.assertGreaterEqual(planned.count(item), count, item)
        fast = " ".join(lines[str(index)] for index in range(6)).split()
        for item, count in gitops().required({"tier": "fast"}).items():
            self.assertGreaterEqual(fast.count(item), count, item)

    def test_the_budget_covers_the_waits_each_cycle_may_need(self):
        result, _, _ = self.run_hooks('feature_gitops_budget 0; feature_gitops_budget 1; feature_gitops_budget 2')
        self.assertEqual(result.returncode, 0, result.stderr)
        plain, unsigned, delete = map(int, result.stdout.split())
        self.assertGreaterEqual(plain, 120 + 30)
        self.assertEqual(plain, delete)
        self.assertGreaterEqual(unsigned, 120 + 90 + 120 + 30)

    @unittest.skipUnless(shutil.which("git"), "git is not installed")
    def test_the_server_serves_the_repository_and_each_commit_reaches_a_clone(self):
        result, log, files = self.run_hooks("""gitops_server_ensure
gitops_server_ensure
url=$(gitops_url)
port=$(meta_get gitops_port)
git ls-remote "git://127.0.0.1:$port/soak.git" main > "$evidence/before"
gitops_step_commit 1 absent > "$evidence/sha"
git ls-remote "git://127.0.0.1:$port/soak.git" main > "$evidence/after"
git clone -q "git://127.0.0.1:$port/soak.git" "$evidence/clone"
echo "$url" > "$evidence/url"
python3 "$repository/scripts/release/soak_host_service.py" alive --dir "$evidence/gitops" && echo alive > "$evidence/alive"
feature_gitops_finish
python3 "$repository/scripts/release/soak_host_service.py" alive --dir "$evidence/gitops" || echo stopped > "$evidence/stopped"
""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        sha = files["sha"].strip()
        self.assertEqual(len(sha), 40)
        self.assertNotEqual(files["before"].split()[0], sha)
        self.assertEqual(files["after"].split()[0], sha)
        self.assertRegex(files["url"].strip(), r"^git://host\.lima\.internal:\d+/soak\.git$")
        self.assertIn("SOAK_GITOPS_STEP = \"1\"", files["clone/soak.toml"])
        self.assertNotIn("clone/soak-b.toml", files)
        self.assertEqual((files.get("alive", "").strip(), files.get("stopped", "").strip()), ("alive", "stopped"))
        metadata = json.loads(files["metadata.json"])
        self.assertEqual((metadata["gitops_step"], metadata["gitops_b"]), (1, "absent"))

    def test_configure_checks_each_node_reaches_the_server_and_notes_it_once(self):
        result, log, _ = self.run_hooks("""feature_gitops_configure 3
feature_gitops_configure 2
feature_gitops_configure 1""", extra="""gitops_server_ensure() { echo ensure >> "$LOG"; meta gitops_port json:9999; }
meta() { echo "meta $1 $2" >> "$LOG"; }
meta_get() { [ "$1" != gitops_port ] || echo 9999; }""")
        self.assertEqual(result.returncode, 0, result.stderr)
        checks = [line for line in log.splitlines() if line.startswith("gsh ")]
        self.assertEqual([line.split()[1] for line in checks], ["3", "2", "1"])
        self.assertIn("git ls-remote git://host.lima.internal:9999/soak.git main", checks[0])
        self.assertIn("command -v git", checks[0])
        self.assertEqual(sum(line.startswith("meta deviations+") for line in log.splitlines()), 1)

    def test_a_node_that_cannot_reach_the_server_fails_configure(self):
        result, _, _ = self.run_hooks("feature_gitops_configure 2 || echo refused",
                                      extra="""gitops_server_ensure() { :; }
meta_get() { echo 9999; }
gsh() { return 1; }""")
        self.assertEqual(result.stdout.strip(), "refused", result.stderr)

    def test_applied_points_the_cluster_at_the_server_and_waits_for_the_first_sync(self):
        result, log, files = self.run_hooks("""feature_gitops_applied
feature_gitops_finish""", extra="""gitops_server_ensure() { mkdir -p "$evidence/gitops"; meta gitops_port json:9999; }
gitops_head() { echo "${SHA}"; }
gitops_wait() { echo "wait $*" >> "$LOG"; echo 12; }
gitops_configured() { return 1; }
""".replace("${SHA}", SHA))
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("rel gitops set " , log)
        config = tomllib.loads(files["gitops/gitops.toml"])["gitops"]
        self.assertEqual(config["repo"], "git://host.lima.internal:9999/soak.git")
        self.assertEqual(config["poll_interval_secs"], 15)
        self.assertFalse(config.get("require_signed_commits", False))
        self.assertIn(f"wait {SHA} 0 present 300", log)
        recorded = json.loads(files["gitops/actions.jsonl"].splitlines()[0])
        self.assertEqual((recorded["kind"], recorded["outcome"], recorded["seconds"]), ("initial", "ok", 12))

    def test_a_cycle_commits_waits_and_records_and_a_third_cycle_deletes(self):
        result, log, files = self.run_hooks("""meta gitops_step json:4; meta gitops_b present
feature_gitops_cycle 2""", extra="""gitops_server_ensure() { :; }
gitops_step_commit() { echo "commit $*" >> "$LOG"; meta gitops_step "json:$1"; meta gitops_b "$2"; echo cafe; }
gitops_wait() { echo "wait $*" >> "$LOG"; echo 9; }
""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("commit 5 absent", log)
        self.assertIn("wait cafe 5 absent 120", log)
        self.assertIn("done gitops commit c2", log)
        self.assertIn("done gitops delete c2", log)
        recorded = json.loads(files["gitops/actions.jsonl"].splitlines()[0])
        self.assertEqual((recorded["kind"], recorded["deletes"], recorded["b"], recorded["seconds"]),
                         ("commit", True, "absent", 9))

    def test_a_commit_that_does_not_converge_is_recorded_failed_and_fails_the_slot(self):
        result, log, files = self.run_hooks("""meta gitops_step json:1; meta gitops_b absent
if feature_gitops_cycle 3; then echo passed; else echo failed; fi""", extra="""gitops_server_ensure() { :; }
gitops_step_commit() { meta gitops_step "json:$1"; meta gitops_b "$2"; echo cafe; }
gitops_wait() { echo "applied beef, want cafe"; return 1; }
""")
        self.assertEqual(result.stdout.strip(), "failed", result.stderr + log)
        recorded = json.loads(files["gitops/actions.jsonl"].splitlines()[0])
        self.assertEqual((recorded["outcome"], recorded["b"]), ("failed", "present"))
        self.assertIn("applied beef, want cafe", recorded["detail"])
        self.assertNotIn("done gitops commit", log)

    def test_the_unsigned_cycle_commits_a_script_waits_for_the_refusal_then_reverts(self):
        result, log, files = self.run_hooks("""meta gitops_step json:1; meta gitops_b present
feature_gitops_cycle 1""", extra="""gitops_server_ensure() { :; }
gitops_step_commit() { echo "commit $*" >> "$LOG"; meta gitops_step "json:$1"; meta gitops_b "$2"; echo "sha$1${3:+-$3}"; }
gitops_wait() { echo "wait $*" >> "$LOG"; echo 7; }
gitops_wait_refused() { echo "refused $*" >> "$LOG"; echo 16; }
""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        commits = [line for line in log.splitlines() if line.startswith("commit")]
        self.assertEqual(commits, ["commit 2 present", "commit 2 present unsigned", "commit 2 present"])
        self.assertIn("refused sha2-unsigned sha2 90", log)
        self.assertIn("done gitops unsigned c1", log)
        actions = [json.loads(line) for line in files["gitops/actions.jsonl"].splitlines()]
        self.assertEqual([item["kind"] for item in actions], ["commit", "unsigned"])
        self.assertEqual((actions[1]["refused_after"], actions[1]["outcome"]), (16, "ok"))

    def test_collect_drains_the_actions_and_reads_the_status_at_a_heavy_check(self):
        result, log, files = self.run_hooks("""mkdir -p "$evidence/snap" "$evidence/gitops"
python3 "$repository/scripts/release/soak_host_service.py" action --dir "$evidence/gitops" --kind commit --id c0-commit --start 1 --end 2 --outcome ok
feature_gitops_collect "$evidence/snap" heavy
mkdir -p "$evidence/snap2"; feature_gitops_collect "$evidence/snap2" settle""",
                                            extra="gitops_server_ensure() { echo ensure >> \"$LOG\"; }")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn("c0-commit", files["snap/gitops-actions.jsonl"])
        self.assertIn("snap/gitops-server.json", files)
        self.assertIn("snap/gitops-status.json", files)
        self.assertNotIn("snap2/gitops-status.json", files)
        self.assertEqual(log.count("ensure"), 2)

    def test_teardown_turns_gitops_off_and_forces_its_apps_out(self):
        result, log, _ = self.run_hooks("feature_gitops_teardown")
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = [line for line in log.splitlines() if line.startswith("rel ")]
        self.assertEqual(lines[0], "rel gitops disable")
        self.assertIn("rel delete soak-git-a --namespace soak-gitops --force", lines)
        self.assertIn("rel delete soak-git-b --namespace soak-gitops --force", lines)

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck is not installed")
    def test_the_hooks_pass_shellcheck(self):
        result = subprocess.run(["shellcheck", "-x", str(FEATURE_SH)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    unittest.main()
