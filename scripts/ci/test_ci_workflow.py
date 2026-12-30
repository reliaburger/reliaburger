"""The CI workflow keeps evidence for every suite, and its triggers and gates say what they do."""
import datetime
import os
from pathlib import Path
import re
import shlex
import tempfile
import subprocess
import unittest

from workflow_assembly import SHARDS

REPO = Path(__file__).resolve().parents[2]
WORKFLOWS = REPO / ".github" / "workflows"

# Make targets that run nextest and so write a JUnit report under the ci profile.
NEXTEST_TARGETS = re.compile(r"\bmake (coverage|test(?:-[a-z-]+)?)(?![\w-])")
NOT_NEXTEST = {"test-doc", "test-images", "test-ci-scripts"}
# Nextest targets CI runs directly rather than through an evidence owner.
# `make test-s3` runs only when select-jobs.sh picks it by path (#1534), and
# every evidence mode is a fixed set of owners, so the final gate checks its
# job's result instead of binding its two tests. `make test-linux` runs
# directly only in `linux-next`, the Ubuntu 26.04 parity leg (#1559); the
# `linux` job still owns its evidence. `make test-acme` runs Pebble against
# the ACME tests in its own job (#1667); like test-s3, the final gate checks
# that job's result.
UNBOUND_SUITES = {"test-s3", "test-linux", "test-acme"}

# The no-op job a closed pull request's run starts instead of CI.
CLOSED_JOB = "closed-pull-request"


def jobs(text):
    """{job id: the job's lines}, for the top-level jobs of a workflow."""
    found, current = {}, None
    in_jobs = False
    for line in text.splitlines():
        if line.startswith("jobs:"):
            in_jobs = True
            continue
        if not in_jobs:
            continue
        header = re.match(r"^  ([a-z][a-z0-9-]*):\s*$", line)
        if header:
            current = header.group(1)
            found[current] = []
        elif current is not None:
            found[current].append(line)
    return {name: "\n".join(lines) for name, lines in found.items()}


def steps(job):
    """Each step of a job as its block of text."""
    blocks = re.split(r"\n(?=      - )", job)
    return [block for block in blocks if block.lstrip().startswith("- ")]


def dry_run_with(target, *variables):
    """`make -n target VARIABLE=value ...`: its status and every line it printed."""
    result = subprocess.run(["make", "-n", target, *variables], cwd=REPO, capture_output=True, text=True)
    return result.returncode, result.stdout.splitlines() + result.stderr.splitlines()


def dry_run(target):
    result = subprocess.run(["make", "-n", target], cwd=REPO, capture_output=True, text=True)
    return result.returncode, result.stdout.splitlines()


class LocalGateTests(unittest.TestCase):
    def test_ci_bench_runs_every_step_of_ci(self):
        _, ci = dry_run("ci")
        status, bench = dry_run("ci-bench")
        self.assertEqual(status, 0)
        self.assertEqual([line for line in ci if line not in bench], [])
        self.assertIn("cargo bench --bench gossip", bench)

    def test_ci_full_is_gone(self):
        # It ran fewer checks than `make ci` and none of the suites its name
        # promised.
        status, _ = dry_run("ci-full")
        self.assertNotEqual(status, 0)

    def test_make_ci_checks_the_ci_scripts_and_ignored_test_owners(self):
        _, ci = dry_run("ci")
        self.assertTrue(any("unittest discover -s scripts/ci" in line for line in ci), ci)
        self.assertTrue(any("ignored_owners.py reasons" in line for line in ci), ci)

    def test_every_phony_target_has_a_rule(self):
        # A merge kept mcp-registry-publish in .PHONY and dropped its rule,
        # so `make mcp-registry-publish` said "Nothing to be done" and
        # published nothing.
        text = (REPO / "Makefile").read_text()
        phony = set()
        for names in re.findall(r"(?m)^\.PHONY:(.*)$", text):
            phony.update(names.split())
        rules = set()
        for names in re.findall(r"(?m)^([A-Za-z0-9_.%/-]+(?:[ \t]+[A-Za-z0-9_.%/-]+)*)[ \t]*:(?!=)", text):
            rules.update(names.split())
        self.assertIn("ci", rules)
        self.assertEqual(sorted(phony - rules), [])

    def test_mcp_registry_publish_runs_the_checked_publish(self):
        status, lines = dry_run_with("mcp-registry-publish", "TAG=v0.3.4")
        self.assertEqual(status, 0, lines)
        self.assertTrue(any("mcp_registry_publish.py --tag \"v0.3.4\"" in line for line in lines), lines)
        status, _ = dry_run_with("mcp-registry-publish")
        self.assertNotEqual(status, 0)

    def test_the_ci_scripts_target_runs_the_image_script_tests(self):
        # The appliance's Python tests ran only in appliance.yml, which the
        # merge queue never waits for; they skip cleanly off Linux (#2484).
        recipe = re.search(r"^test-ci-scripts:.*\n((?:\t.*\n)+)", (REPO / "Makefile").read_text(), re.M)
        self.assertIsNotNone(recipe)
        self.assertIn("discover -s image/tests", recipe.group(1))

    def test_the_audit_expiry_in_the_design_doc_is_the_makefiles(self):
        # The doc said 18 August 2026 long after the Makefile moved on (#2494).
        due = re.search(r"^AUDIT_REVIEW_DUE := (\d{4}-\d{2}-\d{2})$", (REPO / "Makefile").read_text(), re.M)
        self.assertIsNotNone(due, "the Makefile sets AUDIT_REVIEW_DUE")
        when = datetime.date.fromisoformat(due.group(1))
        doc = " ".join((REPO / "docs" / "design" / "test-harness.md").read_text().split())
        self.assertIn(f"{when.day} {when:%B} {when.year}", doc)

    def test_make_ci_runs_the_quick_checks_before_any_build(self):
        # A format slip or an unowned #[ignore] fails in seconds, not after
        # Clippy and the suite have compiled (#1724).
        prerequisites = re.search(r"^ci: ([^#\n]*)", (REPO / "Makefile").read_text(), re.M).group(1).split()
        self.assertEqual(prerequisites[:3], ["fmt-check", "check-ignored", "test-ci-scripts"])
        self.assertEqual(set(prerequisites[3:]), {"lint", "test", "test-doc"})

    def test_coverage_writes_one_report_that_also_enforces_the_floor(self):
        # Each `llvm-cov report` merges every profile and reads every
        # binary's coverage map again, about two minutes each; one call
        # writes the lcov file and checks the floor (plan 2026-11-06, F3).
        status, lines = dry_run("coverage")
        self.assertEqual(status, 0)
        reports = [line for line in lines if "llvm-cov report" in line]
        self.assertEqual(len(reports), 1, reports)
        self.assertIn("--lcov --output-path target/coverage/lcov.info", reports[0])
        floor = re.search(r"^COVERAGE_MIN_LINES \?= ([\d.]+)$", (REPO / "Makefile").read_text(), re.M)
        self.assertIn("--fail-under-lines " + floor.group(1), reports[0])
        self.assertNotIn("--html", " ".join(lines))

    def test_the_html_coverage_report_has_its_own_target(self):
        # Nobody opens the HTML on a pull request; CI writes it on main and
        # the nightly only (D5), and `make coverage coverage-html` locally.
        status, lines = dry_run("coverage-html")
        self.assertEqual(status, 0)
        self.assertEqual([line for line in lines if "llvm-cov" in line],
                         ["cargo llvm-cov report --failure-mode all --html --output-dir target/coverage/html"])


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.jobs = jobs((WORKFLOWS / "ci.yml").read_text())

    EXPECTED_OWNERS = {
        'portable-linux': ('portable', 'linux'),
        'portable-darwin': ('macos', 'darwin'),
        'optimized-cron': ('contract-boundaries', 'linux'),
        'rootless-linux': ('linux', 'linux'),
        'linux-root-storage': ('linux', 'linux'),
        'oci-interruptions': ('linux', 'linux'),
        'cluster-tests': ('cluster', 'linux'),
        'slow-tests': ('acceptance', 'linux'),
        'upgrade-node': ('acceptance', 'linux'),
        'upgrade-cluster': ('acceptance', 'linux'),
        'standard-clients': ('acceptance', 'linux'),
    }

    def assert_owner_artifacts(self, workflow_jobs):
        """Every fixed owner keeps completion and JUnit under its own identity."""
        for gate, (job_name, host) in self.EXPECTED_OWNERS.items():
            job = workflow_jobs[job_name]
            blocks = steps(job)
            producers = [index for index, step in enumerate(blocks)
                         if ('workflow_adapter.py produce' in step and '--gate ' + gate + ' ' in step)
                         or (gate == 'oci-interruptions'
                             and 'run: choom -n 0 -- scripts/release/qualify-oci-interruptions.sh' in step)]
            self.assertEqual(len(producers), 1, gate)
            index = producers[0]
            producer = blocks[index]
            identity = gate.replace('-', '_')
            self.assertIn('id: ' + identity, producer)
            # A partitioned owner (portable macOS) runs its one, whole
            # partition in one job, with no matrix (plan 2026-11-06, F1).
            count = SHARDS.get(gate)
            self.assertIn(count, (None, 1), gate)
            self.assertNotIn('matrix', job, gate)
            suffix = '' if count is None else '_1'
            self.assertIn(identity + suffix + '_sha256: ${{ steps.' + identity
                          + '.outputs.' + identity + suffix + '_sha256 }}', job)
            label = gate if count is None else gate + '-1'
            if count is not None:
                self.assertIn('--shard "1/1"', producer)
                self.assertIn('--directory "target/contracts/' + host + '/' + label + '"', producer)
            if gate != 'oci-interruptions':
                for argument in ('--host ' + host, '--commit "$EXPECTED_CHECKOUT_COMMIT"',
                                 '--run-id "$GITHUB_RUN_ID"', '--attempt "$GITHUB_RUN_ATTEMPT"',
                                 '--github-output "$GITHUB_OUTPUT"'):
                    self.assertIn(argument, producer)
            retains = [step for step in blocks[index + 1:]
                       if 'actions/upload-artifact@' in step
                       and 'name: contract-' + host + '-' + label + '\n' in step]
            self.assertEqual(len(retains), 1, gate)
            retain = retains[0]
            self.assertIn('if: always()', retain)
            self.assertIn('path: target/contracts/' + host + '/' + label + '\n', retain)
            self.assertIn('retention-days: 14', retain)
            self.assertIn('if-no-files-found: error', retain)
        # Original test owners must be intercepted rather than executed again.
        for job in workflow_jobs.values():
            for step in steps(job):
                self.assertEqual(set(NEXTEST_TARGETS.findall(step)) - NOT_NEXTEST - UNBOUND_SUITES, set())

    def assert_cached_owners_clear_restored_envelopes(self, workflow_jobs):
        """Clear cached generated directories once before any fresh producer."""
        matched = set()
        for name, job in workflow_jobs.items():
            blocks = steps(job)
            caches = [index for index, step in enumerate(blocks)
                      if 'uses: Swatinem/rust-cache@' in step]
            producers = [index for index, step in enumerate(blocks)
                         if 'workflow_adapter.py produce' in step
                         or 'run: choom -n 0 -- scripts/release/qualify-oci-interruptions.sh' in step]
            if not caches or not producers:
                continue
            matched.add(name)
            cleanup = [index for index, step in enumerate(blocks)
                       if 'name: Clear restored execution envelopes' in step]
            self.assertEqual(len(cleanup), 1, name)
            index = cleanup[0]
            self.assertGreater(index, max(caches), name)
            self.assertLess(index, min(producers), name)
            self.assertNotIn('if:', blocks[index], name)
            commands = re.findall(r'^        run: (.+)$', blocks[index], re.M)
            self.assertEqual(commands, ['rm -rf -- target/contracts'], name)
        self.assertEqual(matched, {'portable', 'linux', 'macos'})

    def test_cached_evidence_owners_clear_only_restored_envelopes_before_production(self):
        self.assert_cached_owners_clear_restored_envelopes(self.jobs)
        # rust-cache removes nonartifact files but retains generic directories.
        # Execute the actual workflow's bounded cleanup against that shape.
        block = next(step for step in steps(self.jobs['portable'])
                     if 'name: Clear restored execution envelopes' in step)
        command = re.search(r'^        run: (.+)$', block, re.M).group(1)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            stale = root / 'target/contracts/linux/portable-linux'
            stale.mkdir(parents=True)
            artifact = root / 'target/debug/deps/keep-artifact'
            artifact.parent.mkdir(parents=True)
            artifact.write_text('compiled dependency')
            subprocess.run(shlex.split(command), cwd=root, check=True)
            self.assertFalse((root / 'target/contracts').exists())
            self.assertEqual(artifact.read_text(), 'compiled dependency')
            stale.mkdir(parents=True)
            # Within-job duplicate owner admission remains exclusive: there
            # is no cleanup between producers, nor adopted old completion.
            with self.assertRaises(FileExistsError):
                stale.mkdir(parents=True, exist_ok=False)

    def test_missing_early_late_duplicate_conditional_or_broad_cache_cleanup_is_detected(self):
        self.assert_cached_owners_clear_restored_envelopes(self.jobs)
        original = self.jobs['portable']
        blocks = steps(original)
        cleanup = next(step for step in blocks
                       if 'name: Clear restored execution envelopes' in step)
        cache = next(step for step in blocks if 'uses: Swatinem/rust-cache@' in step)
        producer = next(step for step in blocks if 'workflow_adapter.py produce' in step)
        removed = original.replace(cleanup, '')
        changes = [
            removed,
            removed.replace(cache, cleanup + '\n' + cache),
            removed.replace(producer, producer + '\n' + cleanup),
            original.replace(cleanup, cleanup + '\n' + cleanup),
            original.replace('run: rm -rf -- target/contracts', 'run: rm -rf -- target'),
            original.replace('run: rm -rf -- target/contracts',
                             'if: steps.cache.outputs.cache-hit == \'true\'\n        run: rm -rf -- target/contracts'),
        ]
        for changed in changes:
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_cached_owners_clear_restored_envelopes(dict(self.jobs, portable=changed))

    def assert_root_storage_evidence_restored_for_upload(self, workflow_jobs):
        """Privileged producer stays private; its completed receipts are readable."""
        blocks = steps(workflow_jobs['linux'])
        producers = [index for index, step in enumerate(blocks)
                     if 'workflow_adapter.py produce' in step
                     and '--gate linux-root-storage ' in step]
        self.assertEqual(len(producers), 1)
        self.assertIn('scripts/ci/as-root python3', blocks[producers[0]])
        restores = [index for index, step in enumerate(blocks)
                    if 'name: Restore root-storage evidence ownership' in step]
        self.assertEqual(len(restores), 1)
        index = restores[0]
        uploads = [number for number, step in enumerate(blocks)
                   if 'name: contract-linux-linux-root-storage\n' in step]
        self.assertEqual(len(uploads), 1)
        self.assertGreater(index, producers[0])
        self.assertLess(index, uploads[0])
        self.assertIn('if: always()', blocks[index])
        expected = ('        run: |\n'
                    '          if [ -d target/contracts/linux/linux-root-storage ]; then\n'
                    '            sudo chown -R "$(id -u):$(id -g)" -- target/contracts/linux/linux-root-storage\n'
                    '          fi')
        self.assertIn(expected, blocks[index])
        self.assertNotIn('continue-on-error', blocks[producers[0]])
        # The OCI producer/build/receipt parent runs as the runner; sudo is
        # inside only the actual Rust namespace wrapper. Do not broaden chown.
        for name, job in workflow_jobs.items():
            restores = [step for step in steps(job)
                        if 'name: Restore root-storage evidence ownership' in step]
            self.assertEqual(len(restores), 1 if name == 'linux' else 0)

    def test_privileged_private_evidence_is_restored_before_always_upload(self):
        self.assert_root_storage_evidence_restored_for_upload(self.jobs)
        owner = (REPO / 'scripts/ci/make_owner.py').read_text()
        self.assertIn('directory.mkdir(mode=0o700, parents=True, exist_ok=False)', owner)

    def test_missing_early_late_conditional_or_broad_root_evidence_restore_is_detected(self):
        self.assert_root_storage_evidence_restored_for_upload(self.jobs)
        original = self.jobs['linux']
        blocks = steps(original)
        restore = next(step for step in blocks
                       if 'name: Restore root-storage evidence ownership' in step)
        producer = next(step for step in blocks
                        if 'workflow_adapter.py produce' in step
                        and '--gate linux-root-storage ' in step)
        upload = next(step for step in blocks
                      if 'name: contract-linux-linux-root-storage\n' in step)
        removed = original.replace(restore, '')
        changes = [
            removed,
            removed.replace(producer, restore + '\n' + producer),
            removed.replace(upload, upload + '\n' + restore),
            original.replace(restore, restore.replace('if: always()', 'if: success()')),
            original.replace(restore, restore.replace(' -- target/contracts/linux/linux-root-storage',
                                                       ' -- target/contracts')),
            original.replace(restore, restore + '\n' + restore),
        ]
        for changed in changes:
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_root_storage_evidence_restored_for_upload(dict(self.jobs, linux=changed))

    def assert_oci_interruptions_bounded(self, workflow_jobs):
        """A hung OCI test fails its own step and leaves evidence behind (#800).

        The step ends well inside the job's limit, so its log and envelope
        are kept. A watcher records free disk and memory throughout, and a
        report afterwards prints the low-water marks, plus every process the
        step left running with its kernel stacks when it didn't succeed.
        """
        job = workflow_jobs['linux']
        job_limit = re.search(r'^    timeout-minutes: (\d+)$', job, re.M)
        self.assertIsNotNone(job_limit)
        blocks = steps(job)

        def only(predicate):
            found = [index for index, step in enumerate(blocks) if predicate(step)]
            self.assertEqual(len(found), 1)
            return found[0]

        producer = only(lambda step: 'run: choom -n 0 -- scripts/release/qualify-oci-interruptions.sh' in step)
        watch = only(lambda step: 'name: Watch disk and memory during the OCI interruptions' in step)
        report = only(lambda step: "name: Report the OCI interruptions' headroom and leftovers" in step)
        upload = only(lambda step: 'name: contract-linux-oci-interruptions\n' in step)
        self.assertLess(watch, producer)
        self.assertLess(producer, report)
        self.assertLess(report, upload)
        step_limit = re.search(r'^        timeout-minutes: (\d+)$', blocks[producer], re.M)
        self.assertIsNotNone(step_limit)
        # The steps before it take about nine minutes; the rest of the margin
        # is for the report and the evidence upload.
        self.assertLessEqual(int(step_limit.group(1)) + 15, int(job_limit.group(1)))
        # The watcher must not hold the step's output open, or the step
        # itself would never finish.
        for text in ('nohup ', '< /dev/null', 'MemAvailable', 'df ', '.pid'):
            self.assertIn(text, blocks[watch])
        for text in ('if: always()', 'timeout-minutes:', '.pid', 'steps.oci_interruptions.outcome',
                     'ps -eo', '/stack'):
            self.assertIn(text, blocks[report])

    def test_a_hung_oci_interruption_test_fails_its_step_and_keeps_its_evidence(self):
        self.assert_oci_interruptions_bounded(self.jobs)

    def test_an_unbounded_or_unwatched_oci_step_is_detected(self):
        self.assert_oci_interruptions_bounded(self.jobs)
        original = self.jobs['linux']
        blocks = steps(original)
        producer = next(step for step in blocks
                        if 'run: choom -n 0 -- scripts/release/qualify-oci-interruptions.sh' in step)
        watch = next(step for step in blocks
                     if 'name: Watch disk and memory during the OCI interruptions' in step)
        report = next(step for step in blocks
                      if "name: Report the OCI interruptions' headroom and leftovers" in step)
        unbounded = re.sub(r'\n        timeout-minutes: \d+', '', producer)
        job_limit = int(re.search(r'^    timeout-minutes: (\d+)$', original, re.M).group(1))
        changes = [
            original.replace(producer, unbounded),
            original.replace(producer, re.sub(r'timeout-minutes: \d+', f'timeout-minutes: {job_limit - 1}', producer)),
            original.replace(watch, ''),
            original.replace(watch, watch.replace(' < /dev/null', '')),
            original.replace(report, ''),
            original.replace(report, report.replace('if: always()', 'if: failure()')),
            original.replace(watch + '\n', '').replace(report, report + '\n' + watch),
        ]
        for changed in changes:
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_oci_interruptions_bounded(dict(self.jobs, linux=changed))

    def test_every_suite_keeps_its_own_junit_report(self):
        self.assert_owner_artifacts(self.jobs)

    def test_every_job_that_keeps_reports_uploads_them_even_on_failure(self):
        retains = [step for job in self.jobs.values() for step in steps(job)
                   if 'actions/upload-artifact@' in step and 'name: contract-' in step]
        self.assertEqual(len(retains), len(self.EXPECTED_OWNERS))
        for retain in retains:
            self.assertIn('if: always()', retain)
            self.assertIn('retention-days: 14', retain)
            self.assertIn('if-no-files-found: error', retain)

    def test_missing_failed_or_misnamed_owner_upload_is_detected(self):
        original = self.jobs['portable']
        for changed in (original.replace('if: always()', 'if: success()'),
                        original.replace('name: contract-linux-portable-linux', 'name: wrong-owner'),
                        original.replace('portable_linux_sha256: ${{ steps.portable_linux.outputs.portable_linux_sha256 }}',
                                         'portable_linux_sha256: late-unchecked-metadata')):
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_owner_artifacts(dict(self.jobs, portable=changed))

    def test_the_old_shared_report_path_is_not_uploaded(self):
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                self.assertNotIn("path: target/nextest/ci/junit.xml", job)

    def test_ci_checks_that_every_ci_owned_ignored_test_ran(self):
        evidence = self.jobs["ignored-evidence"]
        for job in ["linux", "cluster", "acceptance"]:
            self.assertIn(job, re.search(r"needs: \[([^\]]*)\]", evidence).group(1))
        for job in ('portable', 'macos', 'contract-boundaries', 'build-tests', 'changes'):
            self.assertIn(job, re.search(r"needs: \[([^\]]*)\]", evidence).group(1))
        self.assertIn("pattern: contract-*", evidence)
        self.assertIn("merge-multiple: false", evidence)
        self.assertIn("workflow_adapter.py aggregate", evidence)
        for argument in ('--manifest tests/contracts/manifest.json',
                         '--ignored-bindings tests/contracts/ignored-bindings.json',
                         '--needs target/workflow-needs.json', '--commit "$EXPECTED_CHECKOUT_COMMIT"',
                         '--run-id "$GITHUB_RUN_ID"', '--attempt "$GITHUB_RUN_ATTEMPT"'):
            self.assertIn(argument, evidence)
        self.assertIn("${{ toJSON(needs) }}", evidence)
        self.assertIn("always()", evidence)
        self.assertNotIn("scripts/ci/ignored_owners.py evidence", evidence)

    def test_ci_runs_the_policy_checks_on_every_pull_request(self):
        policy = self.jobs["ci-policy"]
        self.assertNotIn("needs:", policy)
        self.assertIn("make test-ci-scripts", policy)
        self.assertIn("make check-ignored", policy)

    def test_the_quick_checks_share_one_runner(self):
        # The audit and the demo app's Go tests take seconds; as jobs of
        # their own each waited for a runner when runners ran short (#1723).
        policy = self.jobs["ci-policy"]
        self.assertIn("run: make audit", policy)
        self.assertIn("go test ./...", policy)
        self.assertIn("working-directory: examples/demo/burger", policy)
        for gone in ["dependency-audit", "demo-app"]:
            self.assertNotIn(gone, self.jobs)
        for step in steps(policy):
            self.assertNotIn("if:", step)

    def test_the_crane_client_has_a_provisioned_job(self):
        acceptance = self.jobs["acceptance"]
        self.assertIn("--gate standard-clients --host linux", acceptance)
        self.assertLess(acceptance.index('name: Install crane'),
                        acceptance.index('--gate standard-clients --host linux'))
        install = next(step for step in steps(acceptance) if "go-containerregistry" in step)
        self.assertIn("sha256sum --check", install)

    def test_the_standard_clients_run_on_a_prepared_host(self):
        acceptance = self.jobs["acceptance"]
        provision = 'sudo scripts/standard-clients-host.sh --provision'
        self.assertIn(provision, acceptance)
        self.assertLess(acceptance.index(provision),
                        acceptance.index('--gate standard-clients --host linux'))


class TrainAndQueueTests(unittest.TestCase):
    """Light checks on train PRs; everything but macOS on the merge queue; everything on the train."""

    def setUp(self):
        self.ci = (WORKFLOWS / "ci.yml").read_text()
        self.jobs = jobs(self.ci)
        self.triggers = self.ci[:self.ci.index("\nconcurrency:")]

    def test_the_merge_queue_and_pushes_to_a_train_run_ci(self):
        self.assertRegex(self.triggers, r"\n  merge_group:\n(?:\s+#.*\n)*\s+types: \[checks_requested\]\n")
        self.assertRegex(self.triggers, r"\n  push:\n(?:\s+#.*\n)*\s+branches: \[main, \"release-\*\"\]\n")

    def test_a_merge_group_runs_every_job_and_the_check_the_queue_requires(self):
        # The train ruleset's queue requires one check, "ignored-test
        # evidence". A merge group has no pull request and no label, so no
        # job may hang its condition on the event: each follows select jobs
        # (which picks everything but portable macOS for a merge group that
        # changes code, see test_select_jobs.py) or the closed-PR guard, and
        # the gate always reports.
        allowed = {"github.event.action == 'closed'", "github.event.action != 'closed'",
                   "${{ always() && github.event.action != 'closed' }}"}
        for name, job in self.jobs.items():
            condition = re.search(r"^    if: (.+)$", job, re.M)
            self.assertIsNotNone(condition, name)
            value = condition.group(1)
            self.assertTrue(value in allowed or re.fullmatch(r"needs\.changes\.outputs\.[a-z_0-9]+ == 'true'", value),
                            (name, value))
        self.assertIn("    name: ignored-test evidence\n", self.jobs["ignored-evidence"])

    def test_selection_sees_the_head_branch_and_the_full_ci_label(self):
        changes = self.jobs["changes"]
        self.assertIn("HEAD_REF: ${{ github.event.pull_request.head.ref }}", changes)
        self.assertIn("FULL_CI: ${{ contains(github.event.pull_request.labels.*.name, 'full-ci') }}", changes)
        self.assertIn("macos: ${{ steps.select.outputs.macos }}", changes)
        self.assertIn("RELEASE_GATE: ${{ contains(github.event.pull_request.labels.*.name, 'release-gate') }}",
                      changes)
        self.assertIn("MACOS_LABEL: ${{ contains(github.event.pull_request.labels.*.name, 'macos') }}", changes)
        self.assertIn("DRAFT: ${{ github.event.pull_request.draft == true }}", changes)
        self.assertIn("lint: ${{ steps.select.outputs.lint }}", changes)

    def test_a_draft_reruns_the_full_set_when_it_is_marked_ready(self):
        # A draft runs only the cheap set (select-jobs.sh). ready_for_review
        # starts the full set; converted_to_draft cancels a run still going,
        # since it joins the pull request's concurrency group.
        types = re.search(r"\n  pull_request:\n(?:\s+#.*\n|\s+branches: .*\n)*\s+types: \[(.*)\]\n",
                          self.triggers).group(1).split(", ")
        self.assertIn("ready_for_review", types)
        self.assertIn("converted_to_draft", types)

    def test_the_merge_queue_leaves_portable_macos_to_the_nightly(self):
        nightly = (WORKFLOWS / "macos-nightly.yml").read_text()
        self.assertRegex(nightly, r"\n  schedule:\n    - cron: ")
        self.assertIn("\n  workflow_dispatch:", nightly)
        self.assertNotIn("pull_request", nightly.split("\njobs:")[0])
        self.assertIn("git branch -r --list 'origin/release-*'", nightly)
        self.assertIn("sort -V | tail -n 1", nightly)
        # ci.yml's macOS job still follows select jobs, which never picks it
        # for a merge group.
        self.assertIn("    if: needs.changes.outputs.macos == 'true'\n", self.jobs["macos"])

    def test_the_harness_design_doc_agrees_about_fuzz_and_macos(self):
        # The design doc kept saying decoder PRs were fuzzed and the queue ran
        # portable macOS after 24 November moved both to nightlies (#2494).
        doc = (REPO / "docs" / "design" / "test-harness.md").read_text()
        fuzz_triggers = (WORKFLOWS / "fuzz.yml").read_text().split("\njobs:")[0]
        self.assertNotIn("pull_request", fuzz_triggers)
        self.assertNotIn("on PRs touching a decoder", doc)
        self.assertIn("never on pull requests", doc)
        # select-jobs.sh never picks macOS for a merge group (the test above).
        self.assertNotIn("portable macOS included", doc)
        self.assertIn("macos-nightly.yml", doc)
        # macOS runs its own lint and test targets, not make lint and make test.
        rows = {row.split("|")[1].strip(): row for row in doc.splitlines() if row.startswith("| `make ")}
        for command in ("`make lint`", "`make test`", "`make test-doc`"):
            with self.subTest(command=command):
                self.assertNotIn("Linux and hosted macOS", rows[command])
        self.assertIn("`make lint-macos`", doc)
        self.assertIn("`make test-macos`", doc)
        # The S3 job starts scripts/test-s3.sh's pinned binary, not a service.
        self.assertNotIn("services:", (WORKFLOWS / "ci.yml").read_text())
        self.assertNotIn("service container", doc)

    def test_every_nightly_that_replaced_a_pull_request_job_tests_the_newest_train(self):
        # macOS left the queue, and fuzzing and mutants left pull requests,
        # on 24 November 2026 for nightlies. A scheduled run checks out main,
        # so each must switch to the train itself, or train work goes
        # untested until the gate PR merges (#2482).
        for name in ("macos-nightly.yml", "fuzz.yml", "mutants.yml"):
            with self.subTest(workflow=name):
                text = (WORKFLOWS / name).read_text()
                triggers = text.split("\njobs:")[0]
                self.assertRegex(triggers, r"\n  schedule:\n(    #.*\n)*    - cron: \"[^\"]* \* \* \*\"")
                self.assertNotIn("pull_request", triggers)
                self.assertIn("fetch-depth: 0", text)
                self.assertIn("git branch -r --list 'origin/release-*'", text)
                self.assertIn("sort -V | tail -n 1", text)

    def test_the_mutants_nightly_gets_swap_before_it_builds(self):
        # It builds the lib tests for the baseline and again for every
        # mutant: about 15.6 GB in one rustc (#2622). Without the top-up
        # its runner was lost on six nights out of seven, 4 to 10 December
        # 2026, and a lost runner leaves no summary and no cache. The step
        # comes before the job switches to the train, so it runs the copy
        # of give-swap that came with this workflow.
        text = (WORKFLOWS / "mutants.yml").read_text()
        swap = text.index("scripts/ci/give-swap 8388608 /")
        self.assertLess(swap, text.index('git checkout --quiet --detach "$ref"'))
        self.assertLess(swap, text.index("cargo mutants --list"))
        self.assertIn("swapon --show", text[swap:text.index("- name: Choose what to mutate")])

    def test_the_copilot_setup_job_gets_swap_before_it_builds(self):
        # `cargo test --no-run` compiles the library's tests in one rustc.
        # On the 0.4.1 train that outgrew the hosted runner's memory: the
        # runner shut down mid-compile ("The runner has received a
        # shutdown signal", exit 143) twice on the gate pull request, 24
        # and 25 December 2026 (#3222), as the profiling build had
        # (#3192). The job is the sandbox GitHub's Copilot agent starts
        # from, so a job that can't build leaves the agent a cold tree.
        text = (WORKFLOWS / "copilot-setup-steps.yml").read_text()
        swap = text.index("scripts/ci/give-swap 8388608 /")
        build = text.index("cargo test --locked --no-run")
        self.assertLess(text.index("uses: actions/checkout"), swap)
        self.assertLess(swap, build)
        self.assertIn("swapon --show", text[swap:build])

    def test_a_merge_group_is_judged_against_the_commit_it_sits_on(self):
        self.assertIn("BASE_SHA: ${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}",
                      self.jobs["changes"])

    def test_a_train_push_looks_for_the_merge_queue_run_on_its_commit(self):
        changes = self.jobs["changes"]
        blocks = steps(changes)
        queue = next(index for index, step in enumerate(blocks) if "ci_reuse.py" in step)
        select = next(index for index, step in enumerate(blocks) if "select-jobs.sh" in step)
        self.assertLess(queue, select)
        step = blocks[queue]
        self.assertIn("if: github.event_name == 'push' && startsWith(github.ref, 'refs/heads/release-')", step)
        self.assertIn("--event merge_group", step)
        self.assertIn('--commit "$GITHUB_SHA"', step)
        # Any doubt runs everything: a failed lookup must not fail the run.
        self.assertIn("continue-on-error: true", step)
        self.assertRegex(step, r"timeout-minutes: \d+")
        self.assertIn("QUEUE_RUN: ${{ steps.queue.outputs.ci_run }}", blocks[select])
        for output in ["portable", "tested_by"]:
            self.assertIn(f"{output}: ${{{{ steps.select.outputs.{output} }}}}", changes)

    def test_select_jobs_may_read_runs_but_never_cancel_them(self):
        # ci.yml's callers grant actions: read; queue-sweep.yml cancels.
        self.assertRegex(self.jobs["changes"], r"\n    permissions:\n      contents: read\n      actions: read\n")
        self.assertNotIn("actions: write", self.ci)

    def test_evidence_binds_to_the_merge_groups_own_commit(self):
        self.assertIn("  EXPECTED_CHECKOUT_COMMIT: ${{ github.event.merge_group.head_sha || github.sha }}\n",
                      self.ci)

    def test_a_newer_push_to_a_pull_request_or_a_train_cancels_the_older_run(self):
        group = re.search(r"concurrency:\n(?:#.*\n)*\s+group: (.*)", self.ci).group(1)
        cancel = re.search(r"\n  cancel-in-progress: (.*)", self.ci).group(1)
        self.assertIn("github.event.pull_request.number", group)
        self.assertIn("startsWith(github.ref, 'refs/heads/release-') && github.ref", group)
        self.assertIn("github.event_name == 'pull_request'", cancel)
        self.assertIn("github.event_name == 'push' && startsWith(github.ref, 'refs/heads/release-')", cancel)
        # Main and merge-queue runs fall back to their own run id.
        self.assertTrue(group.rstrip().endswith("|| github.run_id }}"), group)

    def test_closing_a_pull_request_starts_a_run_that_cancels_its_older_one(self):
        types = re.search(r"\n  pull_request:\n(?:\s+#.*\n|\s+branches: .*\n)*\s+types: \[(.*)\]\n",
                          self.triggers).group(1).split(", ")
        self.assertIn("closed", types)
        # The closed run joins the pull request's group, so cancel-in-progress
        # ends the run that was still working on the closed PR.
        cancel = re.search(r"\n  cancel-in-progress: (.*)", self.ci).group(1)
        self.assertNotIn("github.event.action", cancel)
        closed = self.jobs[CLOSED_JOB]
        self.assertIn("    if: github.event.action == 'closed'\n", closed)
        self.assertNotIn("needs:", closed)
        # A no-op: it neither checks out nor builds anything.
        self.assertEqual([step for step in steps(closed) if "uses:" in step], [])
        self.assertLessEqual(int(re.search(r"timeout-minutes: (\d+)", closed).group(1)), 5)

    def test_a_closed_pull_requests_run_does_no_other_work(self):
        guard = "github.event.action != 'closed'"
        for name, job in self.jobs.items():
            if name == CLOSED_JOB:
                continue
            condition = re.search(r"\n    if: (.*)\n", "\n" + job + "\n")
            if condition and guard in condition.group(1):
                continue
            # Without the guard, a job may only run after select jobs ran,
            # and only when that succeeded: a status function such as
            # always() would start it on a closed run too.
            needs = re.search(r"\n    needs: (.*)\n", "\n" + job + "\n")
            self.assertIsNotNone(needs, name)
            self.assertIn("changes", needs.group(1), name)
            if condition:
                self.assertNotRegex(condition.group(1), r"always\(\)|failure\(\)|cancelled\(\)", name)
        for name in ["changes", "ci-policy", "ignored-evidence"]:
            self.assertIn(guard, self.jobs[name], name)

    def test_a_ready_gate_pr_waits_for_the_appliance_tests(self):
        # appliance.yml is in no ruleset and no merge queue, so a train could
        # land on main with its QEMU tests red or never run. On the gate PR,
        # once select jobs says it touches what they test, this job waits for
        # that run on the PR's head commit and fails unless it passed; the
        # final gate needs it (#2484).
        changes = self.jobs["changes"]
        self.assertIn("appliance: ${{ steps.select.outputs.appliance }}", changes)
        job = self.jobs["appliance"]
        self.assertIn("    name: appliance image on the gate PR\n", job)
        self.assertIn("    needs: changes\n", job)
        self.assertIn("    if: needs.changes.outputs.appliance == 'true'\n", job)
        self.assertRegex(job, r"\n    permissions:\n      contents: read\n      actions: read\n")
        self.assertIn("HEAD_SHA: ${{ github.event.pull_request.head.sha }}", job)
        self.assertIn("scripts/ci/appliance_gate.py wait", job)
        self.assertIn('--sha "$HEAD_SHA"', job)
        minutes = int(re.search(r"timeout-minutes: (\d+)", job).group(1))
        wait = int(re.search(r"--timeout-minutes (\d+)", job).group(1))
        # The script gives up, and says why, before GitHub kills the job.
        self.assertLess(wait, minutes)
        # A whole appliance run took 62 to 91 minutes (#2484).
        self.assertGreaterEqual(wait, 120)
        # select-jobs.sh reads the path list from appliance.yml itself.
        self.assertIn("appliance_gate.py", (REPO / "scripts" / "ci" / "select-jobs.sh").read_text())

    def test_the_final_gate_waits_for_every_other_job_and_always_reports(self):
        gate = self.jobs["ignored-evidence"]
        needs = set(re.search(r"needs: \[([^\]]*)\]", gate).group(1).split(", "))
        # The closed-PR job never runs alongside the gate.
        self.assertEqual(needs, set(self.jobs) - {"ignored-evidence", CLOSED_JOB})
        self.assertIn("    name: ignored-test evidence\n", gate)
        # It reports whatever the other jobs did, except on a closed PR's
        # run, where there is nothing to report.
        self.assertIn("    if: ${{ always() && github.event.action != 'closed' }}\n", gate)
        blocks = steps(gate)
        first = next(index for index, step in enumerate(blocks) if "every_job.py" in step)
        aggregate = next(index for index, step in enumerate(blocks) if "workflow_adapter.py aggregate" in step)
        self.assertLess(first, aggregate)
        self.assertNotIn("if:", blocks[first])
        self.assertIn('--event "$GITHUB_EVENT_NAME"', blocks[first])
        self.assertIn('--event "$GITHUB_EVENT_NAME"', blocks[aggregate])
        # The release gate PR qualifies only with every owner, macOS included (#1443).
        self.assertIn("RELEASE_GATE: ${{ contains(github.event.pull_request.labels.*.name, 'release-gate') }}",
                      blocks[aggregate])
        self.assertIn('--release-gate "$RELEASE_GATE"', blocks[aggregate])
        # A ready gate PR without the label is refused there (#2483).
        for line in ("HEAD_REF: ${{ github.event.pull_request.head.ref }}",
                     "BASE_REF: ${{ github.event.pull_request.base.ref }}",
                     "DRAFT: ${{ github.event.pull_request.draft == true }}",
                     '--head-ref "$HEAD_REF" --base-ref "$BASE_REF" --draft "$DRAFT"'):
            self.assertIn(line, blocks[aggregate])
        # The owner check still reports when another job failed, so one red
        # job doesn't hide whether the evidence was complete.
        self.assertIn("if: ${{ !cancelled() && needs.changes.outputs.code == 'true' }}", blocks[aggregate])

    def test_macos_is_one_job_that_lints_and_runs_its_selection(self):
        # One job, not three shards that each compiled the whole suite to
        # run a third of it (plan 2026-11-06, F1). What it runs, relish and
        # the macOS-only tests (#1720), is pinned in test_macos_selection.py.
        macos = self.jobs["macos"]
        portable = [name for name, job in self.jobs.items() if "--gate portable-darwin " in job]
        self.assertEqual(portable, ["macos"])
        self.assertIn("    if: needs.changes.outputs.macos == 'true'\n", macos)
        self.assertIn("    name: portable macOS\n", macos)
        self.assertNotIn("strategy:", macos)
        self.assertNotIn("matrix", macos)
        self.assertEqual(SHARDS["portable-darwin"], 1)
        self.assertIn('--shard "1/1"', macos)
        # The ci nextest profile from the workflow env, the all-features
        # lint, the tests and relish's doctests, each unconditional.
        self.assertIn("  NEXTEST_PROFILE: ci\n", self.ci)
        for name, command in [("Lint the library, relish and bun", "run: make lint-macos"),
                              ("Relish and macOS-only tests", "workflow_adapter.py produce"),
                              ("Relish's doctests", "cargo test --locked --doc -- relish::")]:
            block = next(step for step in steps(macos) if "name: " + name in step)
            self.assertIn(command, block)
            self.assertNotIn("if:", block)
        cache = next(step for step in steps(macos) if "Swatinem/rust-cache@" in step)
        self.assertIn("save-if: ${{ github.ref == 'refs/heads/main' }}", cache)

    def test_macos_logs_its_memory_from_before_the_build_and_always_keeps_the_log(self):
        # The same build took 21 to 93 minutes on the 7 GB runner (#1723):
        # the log has to cover the build, and a failed or cancelled-by-timeout
        # test step must still leave it.
        blocks = steps(self.jobs["macos"])
        watch = next(index for index, step in enumerate(blocks) if "nohup scripts/ci/watch-macos-memory" in step)
        lint = next(index for index, step in enumerate(blocks) if "run: make lint-macos" in step)
        tests = next(index for index, step in enumerate(blocks) if "--gate portable-darwin " in step)
        report = next(index for index, step in enumerate(blocks) if "watch-macos-memory --summary" in step)
        keep = next(index for index, step in enumerate(blocks) if "name: portable-macos-memory" in step)
        self.assertLess(watch, lint)
        self.assertLess(lint, tests)
        self.assertLess(tests, report)
        self.assertLess(report, keep)
        for index in (report, keep):
            self.assertIn("if: always()", blocks[index])

    def test_the_lint_job_checks_formatting_before_restoring_or_building_anything(self):
        # rustfmt needs no build: run it before the cache restore and the
        # apt step, so a format slip fails the job within a minute (#1724).
        blocks = steps(self.jobs["lint"])
        fmt = next(index for index, step in enumerate(blocks) if "make fmt-check" in step)
        cache = next(index for index, step in enumerate(blocks) if "Swatinem/rust-cache@" in step)
        apt = next(index for index, step in enumerate(blocks) if "apt-get" in step)
        clippy = next(index for index, step in enumerate(blocks) if "make lint" in step and "fmt" not in step)
        self.assertLess(fmt, cache)
        self.assertLess(fmt, apt)
        self.assertLess(fmt, clippy)

    def test_the_heavy_jobs_wait_for_their_own_selection(self):
        for name in ["linux", "linux-next", "build-tests", "cluster", "acceptance"]:
            self.assertIn("if: needs.changes.outputs.heavy == 'true'", self.jobs[name])
        for name in ["minimum-rust", "doctests", "contract-boundaries", "source-bundle"]:
            self.assertIn("if: needs.changes.outputs.code == 'true'", self.jobs[name])
        # Lint follows code, and runs alone on a draft or a 0-4-0/ branch.
        self.assertIn("if: needs.changes.outputs.lint == 'true'", self.jobs["lint"])
        # Portable Linux also runs alone to save a train's cache (#1723).
        self.assertIn("if: needs.changes.outputs.portable == 'true'", self.jobs["portable"])

    def test_the_embedded_source_builds_on_its_own(self):
        # relish carries its source (#1570); the job proves the bundle alone
        # builds every binary, from an empty directory, with the locked graph.
        job = self.jobs["source-bundle"]
        blocks = steps(job)
        build = next(index for index, step in enumerate(blocks) if "cargo build --locked --bin relish --features embed-source" in step)
        extract = next(index for index, step in enumerate(blocks) if "relish agent source extract" in step)
        rebuild = next(index for index, step in enumerate(blocks) if "cargo build --locked --bins" in step)
        self.assertLess(build, extract)
        self.assertLess(extract, rebuild)
        # Its lib tests peak at about 15.6 GB like every other job's, and
        # without swap the runner froze and kept no log (#2664), so it gets
        # the same top-up before the first build, and a step limit on them.
        swap = next(index for index, step in enumerate(blocks) if "scripts/ci/give-swap 8388608 /" in step)
        tests = next(index for index, step in enumerate(blocks) if "cargo test --locked --lib --features embed-source" in step)
        self.assertLess(swap, build)
        self.assertIn("swapon --show", blocks[swap])
        self.assertIn("timeout-minutes:", blocks[tests])
        self.assertIn('"$RUNNER_TEMP/source-bundle"', blocks[extract])
        # Extraction never asks a cluster: the runner has none (#1571).
        self.assertIn("--offline", blocks[extract])
        self.assertIn("working-directory: ${{ runner.temp }}/source-bundle", blocks[rebuild])
        # The extracted tree packs its own bundle, and nothing of the
        # checkout's build of the crate stands in for it.
        self.assertIn("--features embed-source", blocks[rebuild])
        self.assertIn("cargo clean --package reliaburger", blocks[rebuild])
        compare = next(index for index, step in enumerate(blocks) if "source-again" in step)
        self.assertLess(rebuild, compare)
        # The digest comes from the agent envelope, not from scraping text.
        self.assertIn("jq -r .data.digest", blocks[compare])
        self.assertIn("--offline", blocks[compare])
        self.assertIn('test "$first" = "$second"', blocks[compare])
        # It restores a cache without competing to save one.
        self.assertIn("save-if: false", job)

    def test_the_portable_suite_finishes_on_a_slow_runner_with_headroom(self):
        # 35 to 41 minutes on a slow runner (#1421). One build job (#1943)
        # tripled the build and the limit went to 85; the split build runs
        # at full parallelism again (#1723), so 41 is the slow runner once
        # more. nextest's per-test timeouts catch a hung test, so the job
        # limit only has to outlast a slow runner by half again.
        limit = re.search(r"\n    timeout-minutes: (\d+)\n", self.jobs["portable"])
        self.assertIsNotNone(limit)
        self.assertGreaterEqual(int(limit.group(1)), 41 * 3 // 2)
        self.assertLess(int(limit.group(1)), 85)

    def test_the_nightly_signing_build_s_own_key_test_runs(self):
        # The nightly build trusts the nightly key instead of every release
        # key, and only a build with the feature compiles the test that says
        # so (#1442).
        job = self.jobs["doctests"]
        block = next(step for step in steps(job) if "--features nightly-signing" in step)
        self.assertIn("cargo test --locked --lib --features nightly-signing upgrade::keys::", block)
        self.assertNotIn("if:", block)
        keys = (REPO / "src" / "upgrade" / "keys.rs").read_text()
        self.assertIn('#[cfg(feature = "nightly-signing")]\n    #[test]', keys)

    def test_doctests_and_the_feature_test_run_beside_the_coverage_run(self):
        # Both build the crate without instrumentation, so they never shared
        # the coverage run's build; on portable Linux they added about six
        # minutes to the critical path (plan 2026-11-06, F2).
        job = self.jobs["doctests"]
        self.assertIn("    name: doctests and feature tests\n", job)
        self.assertIn("    needs: changes\n", job)
        block = next(step for step in steps(job) if "make test-doc" in step)
        self.assertNotIn("if:", block)
        self.assertLess(job.index("make test-doc"), job.index("--features nightly-signing"))
        # It restores the uninstrumented debug cache and never competes to
        # save it: build tests saves that key on main.
        cache = next(step for step in steps(job) if "Swatinem/rust-cache@" in step)
        self.assertIn("shared-key: linux-debug", cache)
        self.assertIn("save-if: false", cache)
        portable = self.jobs["portable"]
        self.assertNotIn("make test-doc", portable)
        self.assertNotIn("--features nightly-signing", portable)

    def test_the_html_coverage_report_is_written_on_main_only(self):
        # D5: the lcov file and the floor on every run, the HTML on pushes
        # to main and the nightly, after the evidence owner's run.
        portable = self.jobs["portable"]
        blocks = steps(portable)
        produce = next(index for index, step in enumerate(blocks) if "--gate portable-linux" in step)
        html = next(index for index, step in enumerate(blocks) if "make coverage-html" in step)
        upload = next(index for index, step in enumerate(blocks) if "name: coverage\n" in step)
        self.assertLess(produce, html)
        self.assertLess(html, upload)
        self.assertIn("if: github.ref == 'refs/heads/main'", blocks[html])


class BenchmarkTests(unittest.TestCase):
    def setUp(self):
        self.ci = (WORKFLOWS / "ci.yml").read_text()
        self.jobs = jobs(self.ci)

    def test_bench_task_arrays_is_run_by_a_workflow(self):
        job = self.jobs["task-array-benchmarks"]
        # select-jobs.sh sets task_arrays on schedules, so it runs nightly.
        self.assertIn("needs.changes.outputs.task_arrays == 'true'", job)
        self.assertIn("task_arrays: ${{ steps.select.outputs.task_arrays }}",
                      self.jobs["changes"])
        self.assertIn("run: make bench-task-arrays", job)
        compare = next(step for step in steps(job) if "bench_baseline.py compare" in step)
        self.assertIn("--max-ratio", compare)

    def test_task_array_benchmarks_over_the_limit_are_measured_again_once(self):
        # A disk stall during one benchmark is not a regression (#936): the
        # compare step re-runs just the benchmarks over the limit, once.
        job = self.jobs["task-array-benchmarks"]
        compare = next(step for step in steps(job) if "bench_baseline.py compare" in step)
        self.assertIn("--remeasure 'cargo bench --bench task_arrays --'", compare)

    def test_the_on_disk_ledger_benchmark_is_reported_not_gated(self):
        # Its speed is the runner's disk, which varies several-fold within one
        # job (#1038); the tmpfs variant beside it is gated instead.
        job = self.jobs["task-array-benchmarks"]
        compare = next(step for step in steps(job) if "bench_baseline.py compare" in step)
        self.assertEqual(re.findall(r"--report-only (\S+)", compare),
                         ["storage/ledger_and_index_64k"])

    def test_every_report_only_benchmark_has_a_gated_variant_in_the_bench(self):
        job = self.jobs["task-array-benchmarks"]
        compare = next(step for step in steps(job) if "bench_baseline.py compare" in step)
        bench = (REPO / "benches" / "task_arrays.rs").read_text()
        names = re.findall(r"--report-only (\S+)", compare)
        self.assertTrue(names)
        for name in names:
            with self.subTest(benchmark=name):
                group, function = name.split("/", 1)
                self.assertIn(f'benchmark_group("{group}")', bench)
                self.assertIn(f'"{function}"', bench)
                self.assertIn(f'"{function}_tmpfs"', bench)

    def test_only_main_saves_the_task_array_baseline(self):
        job = self.jobs["task-array-benchmarks"]
        restore = next(step for step in steps(job) if "actions/cache/restore@" in step)
        self.assertIn("restore-keys: task-array-bench-", restore)
        for marker in ("bench_baseline.py save", "actions/cache/save@"):
            step = next(step for step in steps(job) if marker in step)
            self.assertIn("if: github.ref == 'refs/heads/main'", step)

    def test_the_task_array_criterion_output_is_kept_as_an_artefact(self):
        job = self.jobs["task-array-benchmarks"]
        upload = next(step for step in steps(job) if "actions/upload-artifact@" in step)
        self.assertIn("if: always()", upload)
        self.assertIn("target/criterion", upload)
        self.assertIn("name: criterion-task-arrays", upload)

    def test_pull_requests_and_merge_groups_build_the_benchmarks_with_sixteen_codegen_units(self):
        # The release profile's one codegen unit made the workspace crate a
        # 20-minute single-threaded build, and `benchmarks` was the merge
        # queue's last job in 18 of 29 groups (25-27 Nov 2026, #1723). Its
        # output is uploaded, never gated, so a group only needs it to run.
        # Only the workspace crate changes: the dependencies keep the cache
        # task-array benchmarks shares, and the nightly and pushes measure
        # the release profile's code as before.
        job = self.jobs["benchmarks"]
        header = job.split("\n    steps:", 1)[0]
        self.assertIn(
            "BENCH_CARGO: ${{ (github.event_name == 'pull_request' || github.event_name == 'merge_group')"
            " && 'cargo --config profile.bench.package.reliaburger.codegen-units=16' || 'cargo' }}",
            header)
        for target in ("bench", "bench-large"):
            with self.subTest(target=target):
                self.assertRegex(job, rf'(?m)^      - run: make {target} CARGO="\$BENCH_CARGO"$')
        self.assertNotIn("CARGO_PROFILE_", job)
        self.assertNotIn("BENCH_CARGO", self.jobs["task-array-benchmarks"])

    def test_every_benchmark_target_is_run_by_a_workflow(self):
        makefile = (REPO / "Makefile").read_text()
        targets = re.findall(r"(?m)^(bench[a-z-]*):", makefile)
        self.assertIn("bench-task-arrays", targets)
        workflows = "\n".join(path.read_text() for path in WORKFLOWS.glob("*.yml"))
        for target in targets:
            with self.subTest(target=target):
                self.assertRegex(workflows, rf"(?m)run: make {re.escape(target)}(?: [A-Z_]+=\S+)*$")


def hands_the_build_back(job):
    """Whether a job that runs cargo as root returns its build to the runner
    after the last root step, whatever happened, so rust-cache can save it."""
    blocks = steps(job)
    root = [index for index, block in enumerate(blocks)
            if "scripts/ci/as-root" in block.split("run:", 1)[-1] and "run:" in block]
    if not root:
        return True
    back = [index for index, block in enumerate(blocks)
            if 'sudo chown -R "$(id -u):$(id -g)" -- "$CARGO_HOME" target' in block
            and "if: always()" in block]
    return bool(back) and back[-1] > root[-1]


class RootBuildCacheTests(unittest.TestCase):
    """A job that runs cargo as root hands the build back before its cache
    saves (#1723).

    linux-next runs `make test-linux` as root, so the crates it unpacks under
    $CARGO_HOME and what it writes under target/ were root's, and rust-cache's
    post step, which runs as the runner, failed to save on main ("Permission
    denied", run 45997532768). The job never found a cache and built every
    dependency cold, about four of its 31 minutes, in every merge group."""

    def setUp(self):
        self.jobs = jobs((WORKFLOWS / "ci.yml").read_text())

    def test_every_job_that_builds_as_root_hands_the_build_back_to_its_cache(self):
        root_jobs = [name for name, job in self.jobs.items()
                     if "scripts/ci/as-root" in job and "Swatinem/rust-cache@" in job]
        self.assertEqual(sorted(root_jobs), ["linux", "linux-next"])
        for name in root_jobs:
            with self.subTest(job=name):
                self.assertTrue(hands_the_build_back(self.jobs[name]))

    def test_a_missing_early_or_conditional_hand_back_is_detected(self):
        job = self.jobs["linux-next"]
        blocks = steps(job)
        back = next(block for block in blocks if '-- "$CARGO_HOME" target' in block)
        missing = job.replace(back, "")
        self.assertFalse(hands_the_build_back(missing))
        conditional = job.replace(back, back.replace("if: always()", "if: success()"))
        self.assertFalse(hands_the_build_back(conditional))
        tests = next(block for block in blocks if "make test-linux" in block)
        early = job.replace(back, "").replace(tests, back + "\n" + tests)
        self.assertFalse(hands_the_build_back(early))


class S3Tests(unittest.TestCase):
    """`make test-s3` runs in CI against the server the script pins (#1534)."""

    def setUp(self):
        self.jobs = jobs((WORKFLOWS / "ci.yml").read_text())
        self.job = self.jobs["s3"]

    def test_the_s3_round_trip_runs_when_select_jobs_picks_it(self):
        # select-jobs.sh sets s3 on pushes and schedules, so it runs nightly.
        self.assertIn("    if: needs.changes.outputs.s3 == 'true'\n", self.job)
        self.assertIn("s3: ${{ steps.select.outputs.s3 }}", self.jobs["changes"])
        self.assertRegex(self.job, r"(?m)^        run: make test-s3$")

    def test_every_seaweedfs_build_the_script_downloads_is_pinned(self):
        script = (REPO / "scripts" / "test-s3.sh").read_text()
        self.assertRegex(script, r"(?m)^SEAWEEDFS_VERSION=\S+$")
        self.assertEqual(len(re.findall(r"digest=[0-9a-f]{64} ;;", script)), 4)

    def test_ci_runs_the_script_s_own_throwaway_server_as_a_laptop_does(self):
        # One way in: the pinned binary with telemetry off, not a service
        # container that can't be given flags.
        self.assertNotIn("services:", self.job)
        for name in ("RELIABURGER_TEST_S3_URL", "RELIABURGER_TEST_S3_ENDPOINT", "AWS_"):
            self.assertNotIn(name, self.job)


class LinuxNextTests(unittest.TestCase):
    """The Ubuntu 26.04 privileged job leaves evidence when it runs long
    (#1943). Its timeouts kept no log: the runner never ran the cancellation,
    so the test step stayed in progress and no post step ran."""

    def setUp(self):
        self.job = jobs((WORKFLOWS / "ci.yml").read_text())["linux-next"]
        self.steps = steps(self.job)

    def step(self, text):
        found = [index for index, step in enumerate(self.steps) if text in step]
        self.assertEqual(len(found), 1, text)
        return found[0]

    def minutes(self, text):
        return int(re.search(r"(?m)^\s+timeout-minutes: (\d+)$", text).group(1))

    def test_the_test_step_fails_inside_the_job_limit_with_room_for_the_evidence(self):
        tests = self.step("make test-linux")
        job = self.minutes(self.job.split("\n    steps:", 1)[0])
        step = self.minutes(self.steps[tests])
        # Successful runs took 22 to 31 minutes on 13-14 Nov 2026.
        self.assertGreaterEqual(step, 40)
        self.assertGreaterEqual(job - step, 6)

    def test_the_tests_write_junit_and_a_log_that_are_kept_whatever_happens(self):
        tests = self.steps[self.step("make test-linux")]
        self.assertIn("NEXTEST_PROFILE=ci", tests)
        self.assertIn("set -o pipefail", tests)
        self.assertIn('| tee "$RUNNER_TEMP/linux-next-tests.log"', tests)
        keep = self.step("name: linux-next-evidence")
        self.assertGreater(keep, self.step("make test-linux"))
        self.assertIn("if: always()", self.steps[keep])
        for path in ("target/nextest/ci/junit.xml", "linux-next-tests.log", "linux-next-resources.log"):
            self.assertIn(path, self.steps[keep])

    def test_headroom_is_watched_from_before_the_tests_and_reported_after_them(self):
        watch = self.step('> "$RUNNER_TEMP/linux-next-resources.log"')
        report = self.step('kill "$(cat "$RUNNER_TEMP/linux-next-resources.pid")"')
        tests = self.step("make test-linux")
        self.assertLess(watch, tests)
        self.assertGreater(report, tests)
        self.assertIn("if: always()", self.steps[report])
        # On a failed or timed-out step, the stuck processes' kernel stacks
        # and the rest of runner-snapshot, kept with the evidence.
        self.assertIn("scripts/ci/runner-snapshot", self.steps[report])
        self.assertIn("$RUNNER_TEMP/linux-next-snapshots/", self.steps[report])

    def test_a_snapshot_is_taken_before_the_tests_own_timeout_kills_them(self):
        # 26.04 jobs that hit their limit kept nothing (#1943), and after the
        # inner `timeout` fires, the hung tests are gone. The watcher starts
        # just before the tests, so its age is the tests' age.
        watch = self.steps[self.step("scripts/ci/watch-runner")]
        tests = self.steps[self.step("make test-linux")]
        inner = int(re.search(r"timeout --kill-after=1m (\d+)m", tests).group(1))
        after = int(re.search(r"WATCH_SNAPSHOT_AFTER=(\d+)", watch).group(1))
        # Passing runs take up to 31 minutes.
        self.assertGreaterEqual(after, 32 * 60)
        self.assertLessEqual(after, (inner - 2) * 60)
        self.assertIn('WATCH_SNAPSHOT_DIR="$RUNNER_TEMP/linux-next-snapshots"', watch)
        self.assertIn('WATCH_SNAPSHOT_LOGS="$RUNNER_TEMP/linux-next-tests.log"', watch)
        self.assertIn('mkdir -p "$RUNNER_TEMP/linux-next-snapshots"', watch)
        keep = self.steps[self.step("name: linux-next-evidence")]
        self.assertIn("${{ runner.temp }}/linux-next-snapshots", keep)

    def test_the_runner_is_shielded_from_the_oom_killer_before_anything_is_watched(self):
        # The job died with its test step "in progress" nine times in two
        # days while the 24.04 job running the same tests didn't: the runner
        # itself stopped. An OOM kill of Runner.Worker would do that.
        shield = self.step('scripts/ci/protect-runner "$RUNNER_TEMP/runner-pids"')
        self.assertLess(shield, self.step("scripts/ci/watch-runner"))
        self.assertLess(shield, self.step("make test-linux"))
        self.assertNotIn("if: always()", self.steps[shield])

    def test_the_tests_run_in_their_own_scope_and_session_back_in_the_oom_killers_reach(self):
        step = self.steps[self.step("make test-linux")]
        command = " ".join(re.sub(r"\\\n", " ", step.split("run: |", 1)[1]).split())
        # Out of the runner's cgroup, so a memory limit or kill there misses
        # the tests, and out of its session and process group.
        wrapper = ["scripts/ci/as-root systemd-run --scope --quiet -p Delegate=yes",
                   "setsid --wait",
                   # Children inherit the runner's -1000; hand the tests back.
                   "choom -n 0 --",
                   "timeout --kill-after=1m",
                   "make test-linux NEXTEST_PROFILE=ci"]
        positions = [command.find(part) for part in wrapper]
        self.assertNotIn(-1, positions, command)
        self.assertEqual(positions, sorted(positions), command)
        # The runner can't signal a root tree in its own session, so the
        # tests stop themselves inside the step's limit.
        inner = int(re.search(r"timeout --kill-after=1m (\d+)m", command).group(1))
        self.assertLessEqual(inner + 1, self.minutes(step) - 1)

    def test_the_compile_gets_swap_in_zram_before_the_tests_run(self):
        # With the runner shielded, #1943 showed up as a global OOM: on
        # 15 Nov rustc reached 10.6 GB resident building the lib tests while
        # rust-lld linked, and the kernel killed it (run 43715574887). On
        # 20 Nov a swap file on a dm-snapshot / froze the host for 34
        # minutes (run 44648854969), so give-swap refuses device-mapper.
        # On /dev/root a swap file on / stalled the all-targets build past
        # the watcher's limit twice (#3239: 89.58% on 23 Dec, run
        # 51336116980; 72.46% on 26 Dec, run 51957337812) with 10.5 to
        # 11.7 GB still available: io "full" pressure was 72 to 82%, so the
        # paging waited on a disk the links were writing to. zram pages at
        # memory speed, on every runner.
        swap = self.step("scripts/ci/give-swap 8388608 zram\n")
        self.assertLess(swap, self.step("make test-linux"))
        self.assertNotIn("if: always()", self.steps[swap])
        self.assertNotIn("fallocate", self.steps[swap])
        self.assertNotIn("scripts/ci/give-swap 8388608 /", self.steps[swap])
        self.assertIn("swapon --show", self.steps[swap])

    def test_the_watcher_stops_a_build_or_test_run_that_pages_or_fills_the_disk(self):
        # The guards the portable job has, plus the memory-stall limit, which
        # fires with or without swap. The tests run as root, so the watcher
        # signals through sudo (test_runner_guard.py).
        watch = self.steps[self.step("scripts/ci/watch-runner")]
        for setting in ("WATCH_DISK_FLOOR_KB=2097152", "WATCH_MEM_FLOOR_KB=524288",
                        "WATCH_MEM_FLOOR_SECONDS=60", "WATCH_PSI_FULL_PERCENT=60",
                        "WATCH_PSI_SECONDS=30"):
            self.assertIn(setting, watch)
        stop = watch.split("WATCH_STOP=", 1)[1].split('"')[1].split()
        for name in ("cargo-nextest", "cargo", "rustc"):
            self.assertIn(name, stop)
        report = self.steps[self.step('kill "$(cat "$RUNNER_TEMP/linux-next-resources.pid")"')]
        self.assertIn('scripts/ci/assert-headroom "$RUNNER_TEMP/linux-next-resources.log" 10485760', report)

    def test_the_watcher_logs_kernel_oom_kills_and_whether_the_runner_lives(self):
        watch = self.steps[self.step("scripts/ci/watch-runner")]
        self.assertIn('scripts/ci/watch-runner "$RUNNER_TEMP/runner-pids"', watch)
        report = self.steps[self.step('kill "$(cat "$RUNNER_TEMP/linux-next-resources.pid")"')]
        # The low-water marks sort only the resource lines, not kernel lines.
        self.assertIn("dmesg -T", report)
        self.assertIn("'oom|killed process'", report)

    def test_the_job_is_required_like_every_other(self):
        # It was advisory from 16 Nov while it kept losing its runner
        # (#1943). With the guards above, all 59 runs on main and the trains
        # from 21 to 23 Nov that weren't superseded passed, so its failure
        # fails the gate and stops a candidate reusing the run again.
        header = self.job.split("\n    steps:", 1)[0]
        self.assertNotIn("continue-on-error", header)
        self.assertNotIn("outputs:", header)
        ci = jobs((WORKFLOWS / "ci.yml").read_text())
        self.assertIn("linux-next", re.search(r"needs: \[([^\]]*)\]", ci["ignored-evidence"]).group(1))
        for name, job in ci.items():
            with self.subTest(job=name):
                self.assertNotIn("\n    continue-on-error:", job.split("\n    steps:", 1)[0])
        gate = (REPO / "scripts/ci/every_job.py").read_text()
        self.assertNotIn("ADVISORY", gate)
        reuse = (REPO / "scripts/release/ci_reuse.py").read_text()
        self.assertNotIn("ADVISORY", reuse)
        self.assertIn('"privileged Linux (Ubuntu 26.04)",', reuse)

    def test_no_sort_takes_an_attached_equals_separator(self):
        # 26.04's Rust `sort` reads `-t=` as an empty separator and fails
        # ("separator must be exactly one character long").
        text = (WORKFLOWS / "ci.yml").read_text()
        self.assertNotIn("sort -t=", text)

    def test_make_test_linux_compiles_the_lib_tests_before_the_lib(self):
        # The lib (about 7 GB) and its lib tests (10 to 12 GB) both need
        # only the dependencies, so one parallel build compiles them at
        # once, and on 20 Nov that pair paged the runner into a stall.
        # Building the lib tests first, on their own, leaves them the last
        # unit of that build; the lib follows with them already done.
        recipe = re.search(r"(?m)^test-linux:.*\n((?:\t.*\n)+)", (REPO / "Makefile").read_text()).group(1)
        builds = [line.strip() for line in recipe.splitlines() if "--no-run" in line]
        self.assertEqual(builds, ["$(CARGO) test --no-run --features ebpf --lib",
                                  "$(CARGO) test --no-run --features ebpf"])


class PrivilegedLinuxRunnerTests(unittest.TestCase):
    """The 24.04 privileged job keeps its runner through its cold build, and
    leaves evidence when a step hangs (#1943).

    On 15 and 20 Nov 2026 it ran into its 40-minute limit three times with
    "Prove rootless port adoption" in progress (or, once, failed after 3.5
    minutes), no later step run and no log kept (runs 43715576493,
    44729365098, 44783868580). That step runs `make test-rootless-runc`, the
    job's first and cold build of every test binary, which compiled the lib
    beside its lib tests on a 16 GB runner with nothing guarding it: the
    26.04 job's mechanism. The build is now split (test_make_prebuilds.py),
    and the job gets the 26.04 job's guards: the runner out of the OOM
    killer's reach, swap, and a watcher that stops a build that pages, takes
    snapshots of the host before the step limits kill what they would show,
    and is reported and kept whatever happens."""

    HEAVY = ("--gate rootless-linux ", "qualify-oci-interruptions.sh", "--gate linux-root-storage ")

    def setUp(self):
        self.job = jobs((WORKFLOWS / "ci.yml").read_text())["linux"]
        self.steps = steps(self.job)

    def step(self, text):
        found = [index for index, step in enumerate(self.steps) if text in step]
        self.assertEqual(len(found), 1, text)
        return found[0]

    def minutes(self, text):
        return int(re.search(r"(?m)^\s+timeout-minutes: (\d+)$", text).group(1))

    def command(self, index):
        block = self.steps[index]
        return " ".join(re.sub(r"\\\n", " ", block.split("run:", 1)[1]).split()).lstrip("| ")

    def test_the_runner_is_shielded_and_every_heavy_step_is_handed_back_to_the_oom_killer(self):
        shield = self.step('scripts/ci/protect-runner "$RUNNER_TEMP/runner-pids"')
        self.assertNotIn("if: always()", self.steps[shield])
        for text in self.HEAVY:
            with self.subTest(step=text):
                heavy = self.step(text)
                self.assertLess(shield, heavy)
                # Children inherit the runner's -1000: left there, a rustc
                # could never be killed and a full memory hangs the host.
                self.assertTrue(self.command(heavy).startswith("choom -n 0 -- "), self.command(heavy))

    def test_the_build_gets_swap_but_never_on_a_snapshot(self):
        swap = self.step("scripts/ci/give-swap 8388608 /")
        self.assertLess(swap, self.step(self.HEAVY[0]))
        self.assertNotIn("fallocate", self.steps[swap])
        self.assertIn("swapon --show", self.steps[swap])

    def test_one_watcher_covers_every_heavy_step_with_the_26_04_jobs_stops(self):
        watch = self.step('scripts/ci/watch-runner "$RUNNER_TEMP/runner-pids"')
        self.assertLess(self.step("scripts/ci/protect-runner"), watch)
        self.assertLess(watch, self.step(self.HEAVY[0]))
        block = self.steps[watch]
        for setting in ("WATCH_DISK_FLOOR_KB=2097152", "WATCH_MEM_FLOOR_KB=524288",
                        "WATCH_MEM_FLOOR_SECONDS=60", "WATCH_PSI_FULL_PERCENT=60",
                        "WATCH_PSI_SECONDS=30", "nohup ", "< /dev/null",
                        '> "$RUNNER_TEMP/linux-resources.log"'):
            self.assertIn(setting, block)
        stop = block.split("WATCH_STOP=", 1)[1].split('"')[1].split()
        for name in ("cargo-nextest", "cargo", "rustc"):
            self.assertIn(name, stop)

    def test_every_heavy_step_fails_inside_the_job_limit_and_a_snapshot_lands_before_it_does(self):
        job = self.minutes(self.job.split("\n    steps:", 1)[0])
        watch = self.steps[self.step("scripts/ci/watch-runner")]
        first = int(re.search(r"WATCH_SNAPSHOT_AFTER=(\d+)", watch).group(1))
        every = int(re.search(r"WATCH_SNAPSHOT_EVERY=(\d+)", watch).group(1))
        self.assertIn('WATCH_SNAPSHOT_DIR="$RUNNER_TEMP/linux-snapshots"', watch)
        # Passing jobs take 23 to 35 minutes (34 runs, 14 to 20 Nov); the
        # rootless step, with the cold build, up to 17.
        self.assertGreaterEqual(job, 50)
        for text in self.HEAVY:
            with self.subTest(step=text):
                limit = self.minutes(self.steps[self.step(text)])
                # One hung step still leaves the others and the report time.
                self.assertLessEqual(limit + 15, job)
        # Snapshots start before the first step could hit its limit and
        # come often enough that one precedes any step's kill by minutes.
        rootless = self.minutes(self.steps[self.step(self.HEAVY[0])])
        self.assertLess(first, (rootless - 2) * 60)
        self.assertLessEqual(every, 300)

    def test_the_report_and_the_evidence_run_last_whatever_happened(self):
        report = self.step('kill "$(cat "$RUNNER_TEMP/linux-resources.pid")"')
        keep = self.step("name: linux-evidence\n")
        for text in self.HEAVY:
            self.assertGreater(report, self.step(text))
        self.assertGreater(keep, report)
        block = self.steps[report]
        for text in ("if: always()", "timeout-minutes:",
                     'scripts/ci/assert-headroom "$RUNNER_TEMP/linux-resources.log" 10485760',
                     "'oom|killed process'", "job.status", "scripts/ci/runner-snapshot",
                     "$RUNNER_TEMP/linux-snapshots/"):
            self.assertIn(text, block)
        for text in ("if: always()", "linux-resources.log", "linux-snapshots", "retention-days: 14"):
            self.assertIn(text, self.steps[keep])


class PortableLinuxRunnerTests(unittest.TestCase):
    """The portable Linux job keeps its runner through the coverage build.

    On 18 Nov 2026 it lost its runner three times, each after about 50
    minutes with the test step still in progress and no log kept (runs
    44265273054, 44265366690 and 44276663421). That step compiles the lib
    tests, whose one rustc peaks at about 14 GB (batch 1 moved it only
    0.2 GB, so why the losses start now is open), on a 16 GB runner with
    nothing protecting the runner's own processes. That is #1943's
    mechanism, unverified here, so it gets #1943's guards: the runner out
    of the OOM killer's reach, swap for the peak, and the headroom watched
    and kept.

    The watcher then named the real cause: memory was fine, but free disk
    on / fell to 5.1 GiB in a passing run, so a slower one fills it. The job
    now frees the image's unused SDKs first, keeps swap files off /, stops
    nextest under 2 GiB and fails its report under 10 GiB.

    Then #2101's queue run lost its runner with 27 GB of disk freed, and
    memory came back: two passing runs had bottomed out at 0.8 and 1.4 GiB.
    Under a runner's memory in the Lima VM, every parallel build compiled
    the lib (7 GB) beside its lib tests (12 GB) and swapped. The build now
    runs one job at a time, and the watcher stops it if memory stays short
    while swap is in use."""

    def setUp(self):
        self.job = jobs((WORKFLOWS / "ci.yml").read_text())["portable"]
        self.steps = steps(self.job)

    def step(self, text):
        found = [index for index, step in enumerate(self.steps) if text in step]
        self.assertEqual(len(found), 1, text)
        return found[0]

    def producer(self):
        return self.step("--gate portable-linux ")

    def test_the_runner_is_shielded_before_the_coverage_run_and_the_run_is_not(self):
        shield = self.step('scripts/ci/protect-runner "$RUNNER_TEMP/runner-pids"')
        self.assertLess(shield, self.producer())
        self.assertNotIn("if: always()", self.steps[shield])
        # Children inherit the runner's -1000. Left there, rustc could never
        # be killed, and a full memory would hang the host instead.
        command = " ".join(re.sub(r"\\\n", " ", self.steps[self.producer()].split("run: |", 1)[1]).split())
        self.assertTrue(command.startswith("choom -n 0 -- python3 scripts/ci/workflow_adapter.py produce "), command)

    def test_swap_is_topped_up_on_the_scratch_disk_or_else_on_root(self):
        swap = self.step("scripts/ci/give-swap")
        self.assertLess(swap, self.producer())
        self.assertNotIn("if: always()", self.steps[swap])
        # A swap file on / once spent 5 GB of a disk that ran out (run
        # 44293229949), so the step kept to /mnt. On 24.04 /mnt is on /,
        # which left 3 GiB of swap, and the job lost its runner four times
        # on 3 Dec 2026 with / still 34 GB free (#2622). Back on /, the
        # 0.4.0 train's tests left 8.6 GiB of it, under the headroom floor
        # (12 Dec 2026). Now /mnt when it is separate, else zram.
        self.assertIn("if mountpoint -q /mnt; then", self.steps[swap])
        self.assertIn("scripts/ci/give-swap 8388608 /mnt", self.steps[swap])
        self.assertIn("scripts/ci/give-swap 8388608 zram\n", self.steps[swap])
        self.assertNotIn("scripts/ci/give-swap 8388608 /\n", self.steps[swap])

    def test_headroom_is_watched_from_before_the_run_and_reported_and_kept_after_it(self):
        watch = self.step('scripts/ci/watch-runner "$RUNNER_TEMP/runner-pids"')
        self.assertLess(self.step("scripts/ci/protect-runner"), watch)
        self.assertLess(watch, self.producer())
        self.assertIn('> "$RUNNER_TEMP/portable-linux-resources.log"', self.steps[watch])
        report = self.step('kill "$(cat "$RUNNER_TEMP/portable-linux-resources.pid")"')
        self.assertGreater(report, self.producer())
        self.assertIn("if: always()", self.steps[report])
        self.assertIn("'oom|killed process'", self.steps[report])
        keep = self.step("name: portable-linux-resources\n")
        self.assertGreater(keep, report)
        self.assertIn("if: always()", self.steps[keep])
        self.assertIn("portable-linux-resources.log", self.steps[keep])

    # On 18 Nov 2026 the passing run of #2100 (44293229949) showed why the
    # runner went: free disk on / fell from 74 GB to 5.1 GiB, 24 GB in the
    # instrumented build and 46 GB in the tests' one .profraw per process.
    def test_unused_preinstalled_toolchains_are_deleted_before_the_build(self):
        free = self.step("scripts/ci/free-runner-disk")
        self.assertLess(free, self.producer())
        self.assertLess(free, self.step("Swatinem/rust-cache"))
        self.assertNotIn("if: always()", self.steps[free])
        # In the background, beside the cache restore and the build, so it
        # costs the critical path nothing; the report prints what it freed.
        self.assertIn('nohup scripts/ci/free-runner-disk > "$RUNNER_TEMP/free-runner-disk.log"', self.steps[free])
        report = self.steps[self.step('kill "$(cat "$RUNNER_TEMP/portable-linux-resources.pid")"')]
        self.assertIn('cat "$RUNNER_TEMP/free-runner-disk.log"', report)

    # On 14 and 15 Dec 2026 the 0.4.0 train's queue runs (49413127303,
    # 49422481817) bottomed at 9.5 and 10.0 GiB free: 90 to 100 GB of
    # profiles, against 26 GiB free on main. A profile is mostly zero
    # counters and compresses about 3.7 to 1.
    def test_the_target_directory_is_compressed_before_the_cache_fills_it(self):
        compress = self.step("scripts/ci/compress-target")
        self.assertGreater(compress, self.step("actions/checkout@"))
        self.assertLess(compress, self.step("Swatinem/rust-cache"))
        self.assertLess(compress, self.producer())
        self.assertNotIn("if: always()", self.steps[compress])
        self.assertIn('compress-target target "$RUNNER_TEMP/target.btrfs" 140G', self.steps[compress])
        report = self.steps[self.step('kill "$(cat "$RUNNER_TEMP/portable-linux-resources.pid")"')]
        self.assertIn('du -sh --apparent-size target', report)
        self.assertIn('du -sh "$RUNNER_TEMP/target.btrfs"', report)

    def test_the_watcher_stops_the_tests_before_a_full_disk_takes_the_runner(self):
        watch = self.steps[self.step('scripts/ci/watch-runner "$RUNNER_TEMP/runner-pids"')]
        self.assertIn("WATCH_DISK_FLOOR_KB=2097152", watch)
        self.assertIn('WATCH_STOP="cargo-llvm-cov cargo-nextest cargo rustc"', watch)

    # #2101's queue run (44317623404) lost its runner with 27 GB of disk
    # freed, so disk wasn't the only cause. In the Lima VM, under a runner's
    # memory and 4 CPUs, CI's coverage build at four jobs compiles the
    # crate's lib and its lib tests at once, two rustc processes of 7 and
    # 8 GB, and filled the swap until the kernel killed one.
    def test_the_watcher_stops_the_build_when_memory_stays_short_with_swap_in_use(self):
        watch = self.steps[self.step('scripts/ci/watch-runner "$RUNNER_TEMP/runner-pids"')]
        self.assertIn("WATCH_MEM_FLOOR_KB=524288", watch)
        self.assertIn("WATCH_MEM_FLOOR_SECONDS=60", watch)
        # The build has no nextest yet: the floor must reach rustc and cargo.
        for name in ("cargo-llvm-cov", "cargo", "rustc"):
            self.assertIn(name, watch.split("WATCH_STOP=", 1)[1].split('"')[1].split())

    def test_the_watcher_also_stops_the_build_when_every_task_stalls_on_memory(self):
        # Passing portable runs peak at 21% (avg10); 60% held for 30 s is a
        # host paging hard, with or without swap in use.
        watch = self.steps[self.step('scripts/ci/watch-runner "$RUNNER_TEMP/runner-pids"')]
        self.assertIn("WATCH_PSI_FULL_PERCENT=60", watch)
        self.assertIn("WATCH_PSI_SECONDS=30", watch)

    def test_the_coverage_build_runs_at_full_parallelism(self):
        # #1723: `make coverage` builds the lib tests alone before the run
        # builds the rest (test_make_prebuilds.py), so the lib's 7 GB rustc
        # never shares the runner with the lib tests' 12 GB one. A one-job
        # cap on top would only throttle each rustc's codegen to one thread.
        producer = self.steps[self.producer()]
        self.assertNotIn("CARGO_BUILD_JOBS", producer)
        text = (WORKFLOWS / "ci.yml").read_text()
        self.assertEqual(text.count("CARGO_BUILD_JOBS:"), 0)

    def test_train_pushes_save_the_dependency_cache_that_train_prs_restore(self):
        # The cache key carries the toolchain and the lock file, which a
        # train changes, so train PRs never matched main's cache and built
        # every dependency one job at a time: about ten of a run's 37
        # minutes (run 44721359618, "No cache found"). A PR restores its
        # base branch's caches, so the train's own pushes save one (#1723).
        # Pull request and merge-queue refs still never save.
        cache = self.steps[self.step("uses: Swatinem/rust-cache@")]
        self.assertIn("shared-key: portable", cache)
        self.assertIn("save-if: ${{ github.ref == 'refs/heads/main' || "
                      "startsWith(github.ref, 'refs/heads/release-') }}", cache)

    def test_the_report_fails_when_the_low_water_mark_is_under_ten_gibibytes(self):
        report = self.steps[self.step('kill "$(cat "$RUNNER_TEMP/portable-linux-resources.pid")"')]
        check = 'scripts/ci/assert-headroom "$RUNNER_TEMP/portable-linux-resources.log" 10485760'
        self.assertIn(check, report)
        # The check is the step's last command, so the kernel lines print
        # whatever it decides and its exit status is the step's.
        self.assertTrue(report.rstrip().endswith(check), report)
        self.assertNotIn(check + " ||", report)


class ArtifactDownloadTests(unittest.TestCase):
    """A stalled artefact download fails fast and is retried once (#977).

    `actions/download-artifact` normally takes a minute or two, but one run
    took 13 minutes and pushed `acceptance` past its 40-minute limit. Each
    download gets its own short limit and one retry, so a stall costs at most
    two short limits instead of the job's whole budget. That's enough for the
    small evidence envelopes; ci.yml's test archive is fetched by
    `fetch_artifact.py` instead (ArchiveFetchTests).
    """

    # The longest any one attempt may take; downloads normally take 1 to 2.
    LIMIT_MINUTES = 5
    WORKFLOW_FILES = ("ci.yml", "v02-loops.yml")

    def setUp(self):
        self.workflows = {name: jobs((WORKFLOWS / name).read_text())
                          for name in self.WORKFLOW_FILES}

    @staticmethod
    def with_block(step):
        """The step's `with:` inputs, as text."""
        found = re.search(r"\n        with:\n((?:          .*\n?)*)", step)
        return found.group(1).rstrip() if found else ""

    def assert_downloads_retried(self, workflow_jobs):
        """Every download is a bounded attempt followed by one bounded retry.

        No subTest here: the detection test expects the first failure to raise.
        """
        pairs = 0
        for name, job in workflow_jobs.items():
            blocks = steps(job)
            downloads = [index for index, step in enumerate(blocks)
                         if "uses: actions/download-artifact@" in step]
            remaining = list(downloads)
            while remaining:
                first = remaining.pop(0)
                attempt = blocks[first]
                self.assertIn("\n        continue-on-error: true", attempt, f"{name}: the first attempt must not fail the job")
                step_id = re.search(r"\n        id: ([a-z_]+)\n", attempt)
                self.assertIsNotNone(step_id, "the first attempt needs an id")
                self.assertTrue(remaining and remaining[0] == first + 1,
                                "the first attempt must be followed by its retry")
                retry = blocks[remaining.pop(0)]
                self.assertNotIn("continue-on-error", retry)
                condition = re.search(r"\n        if: (.*)", retry)
                self.assertIsNotNone(condition, "the retry runs only when the first attempt failed")
                # !cancelled(): an earlier failed step in the job must not
                # skip the retry of a download that runs regardless.
                self.assertIn("!cancelled()", condition.group(1))
                self.assertIn(f"steps.{step_id.group(1)}.outcome == 'failure'", condition.group(1))
                self.assertEqual(self.with_block(attempt), self.with_block(retry))
                self.assertNotEqual(self.with_block(attempt), "")
                for step in (attempt, retry):
                    limit = re.search(r"\n        timeout-minutes: (\d+)\n", step + "\n")
                    self.assertIsNotNone(limit, "each attempt needs its own timeout-minutes")
                    self.assertLessEqual(int(limit.group(1)), self.LIMIT_MINUTES)
                pairs += 1
        return pairs

    def test_a_stalled_artefact_download_fails_fast_and_is_retried_once(self):
        for name, workflow_jobs in self.workflows.items():
            with self.subTest(workflow=name):
                self.assertGreater(self.assert_downloads_retried(workflow_jobs), 0)

    def test_the_jobs_that_download_the_test_archive_keep_their_own_limits(self):
        ci = self.workflows["ci.yml"]
        for name, minutes in (("cluster", 40), ("acceptance", 40), ("ignored-evidence", 10)):
            with self.subTest(job=name):
                self.assertIn(f"\n    timeout-minutes: {minutes}\n", ci[name])

    def test_an_unbounded_unretried_or_skippable_download_is_detected(self):
        ci = self.workflows["ci.yml"]
        self.assert_downloads_retried(ci)
        original = ci["ignored-evidence"]
        blocks = steps(original)
        downloads = [step for step in blocks if "uses: actions/download-artifact@" in step]
        self.assertEqual(len(downloads), 2)
        attempt, retry = downloads
        changes = [
            original.replace(retry + "\n", ""),
            original.replace(attempt, re.sub(r"\n        timeout-minutes: \d+", "", attempt)),
            original.replace(retry, re.sub(r"timeout-minutes: \d+", "timeout-minutes: 15", retry)),
            original.replace(attempt, attempt.replace("\n        continue-on-error: true", "")),
            original.replace(retry, retry.replace("!cancelled() && ", "")),
            original.replace(retry, retry.replace("outcome == 'failure'", "outcome == 'success'")),
            original.replace(retry, retry.replace("pattern: contract-*", "pattern: something-else")),
            original.replace(retry, retry + "\n" + retry),
        ]
        for changed in changes:
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_downloads_retried(dict(ci, **{"ignored-evidence": changed}))


class ArchiveFetchTests(unittest.TestCase):
    """The test archive is fetched by a transfer that resumes (#977).

    With `actions/download-artifact`, the 3.0 GB archive took 33 s to almost
    5 minutes in passing runs, against a 5-minute limit per attempt, and a
    retry started again from the first byte, so a slow runner failed both
    attempts. `fetch_artifact.py` resumes where a transfer stopped and stops
    at its own deadline, inside the step's limit, inside the job's.
    """

    CONSUMERS = {"cluster": 30, "acceptance": 40}
    # The fetch, then everything else the job does, must fit the job's limit.
    LIMIT_MINUTES = 15

    def setUp(self):
        self.text = (WORKFLOWS / "ci.yml").read_text()
        self.ci = jobs(self.text)

    def assert_fetches_once(self, job, job_minutes):
        """No subTest here: the detection test expects the first failure to raise."""
        fetches = [step for step in steps(job) if "fetch_artifact.py" in step]
        self.assertEqual(len(fetches), 1, "exactly one fetch of the archive per consumer job")
        fetch = fetches[0]
        self.assertIn("--name nextest-archive", fetch)
        self.assertNotIn("continue-on-error", fetch, "a failed fetch must fail the job")
        self.assertNotIn("\n        if:", fetch, "a skipped fetch must fail the job")
        self.assertIn("GH_TOKEN: ${{ github.token }}", fetch)
        limit = re.search(r"\n        timeout-minutes: (\d+)\n", fetch + "\n")
        self.assertIsNotNone(limit, "the fetch needs its own timeout-minutes")
        self.assertLessEqual(int(limit.group(1)), self.LIMIT_MINUTES)
        self.assertLess(int(limit.group(1)), job_minutes)
        deadline = re.search(r"--deadline (\d+)", fetch)
        self.assertIsNotNone(deadline, "the fetch stops itself before the step's limit")
        self.assertLess(int(deadline.group(1)), int(limit.group(1)) * 60)
        self.assertRegex(fetch, r"--stall \d+")
        self.assertNotIn("actions/download-artifact@", job, "the archive has one fetch, not two")
        self.assertRegex(job, r"\n    permissions:\n      contents: read\n      actions: read\n",
                         "listing this run's artefacts needs actions: read")

    def test_each_archive_consumer_fetches_the_archive_once_with_a_deadline(self):
        for name, minutes in self.CONSUMERS.items():
            with self.subTest(job=name):
                self.assert_fetches_once(self.ci[name], minutes)

    def test_no_job_downloads_the_archive_with_the_action(self):
        for name, job in self.ci.items():
            for step in steps(job):
                if "actions/download-artifact@" in step:
                    with self.subTest(job=name):
                        self.assertNotIn("nextest-archive", step)

    def test_every_caller_of_ci_grants_what_the_fetch_needs(self):
        callers = 0
        for path in WORKFLOWS.glob("*.yml"):
            for name, job in jobs(path.read_text()).items():
                if "uses: ./.github/workflows/ci.yml" not in job:
                    continue
                callers += 1
                with self.subTest(workflow=path.name, job=name):
                    self.assertRegex(job, r"\n    permissions:\n      contents: read\n      actions: read\n")
        self.assertGreater(callers, 0)

    def test_an_unbounded_skippable_or_doubled_fetch_is_detected(self):
        original = self.ci["acceptance"]
        fetch = next(step for step in steps(original) if "fetch_artifact.py" in step)
        changes = [
            original.replace(fetch + "\n", ""),
            original.replace(fetch, fetch + "\n" + fetch),
            original.replace(fetch, re.sub(r"\n        timeout-minutes: \d+", "", fetch)),
            original.replace(fetch, re.sub(r"timeout-minutes: \d+", "timeout-minutes: 40", fetch)),
            original.replace(fetch, re.sub(r"--deadline \d+", "--deadline 900", fetch)),
            original.replace(fetch, re.sub(r" --deadline \d+", "", fetch)),
            original.replace(fetch, re.sub(r" --stall \d+", "", fetch)),
            original.replace(fetch, fetch.replace("timeout-minutes:", "continue-on-error: true\n        timeout-minutes:")),
            original.replace(fetch, fetch.replace("timeout-minutes:", "if: ${{ !cancelled() }}\n        timeout-minutes:")),
            original.replace(fetch, fetch.replace("--name nextest-archive", "--name something-else")),
            original.replace(fetch, fetch.replace("\n          GH_TOKEN: ${{ github.token }}", "")),
            original.replace("      actions: read\n", ""),
        ]
        for changed in changes:
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_fetches_once(changed, 40)


class ArchiveExtractionTests(unittest.TestCase):
    """Each archive consumer extracts the test archive once (#1050).

    `acceptance` has four owners and `cluster` one, and each owner used to
    extract the 2.9 GB archive twice, for its discovery and for its run. Now
    one step per job extracts it, and every owner names that step's receipt
    digest, so its evidence is bound to the archive the step checked.
    """

    CONSUMERS = ("cluster", "acceptance")

    def setUp(self):
        self.ci = jobs((WORKFLOWS / "ci.yml").read_text())

    def assert_extracts_once(self, job):
        """No subTest here: the detection test expects the first failure to raise."""
        blocks = steps(job)
        extracts = [index for index, step in enumerate(blocks) if "workflow_adapter.py extract" in step]
        self.assertEqual(len(extracts), 1, "exactly one extraction per consumer job")
        extract = blocks[extracts[0]]
        step_id = re.search(r"\n        id: ([a-z_]+)\n", extract)
        self.assertIsNotNone(step_id, "the extraction needs an id for its output")
        self.assertNotIn("\n        if:", extract, "a skipped extraction must fail the owners")
        fetches = [index for index, step in enumerate(blocks) if "fetch_artifact.py" in step]
        self.assertTrue(fetches and max(fetches) < extracts[0], "extract after the fetch")
        producers = [index for index, step in enumerate(blocks) if "workflow_adapter.py produce" in step]
        self.assertTrue(producers and extracts[0] < min(producers), "extract before every owner")
        reference = ('--archive-extraction "${{ steps.' + step_id.group(1)
                     + '.outputs.archive_extraction_sha256 }}"')
        for index in producers:
            self.assertIn(reference, blocks[index], "every owner names the job's extraction")
        for option in ("--archive-file", "--extract-to", "--extract-overwrite"):
            self.assertNotIn(option, job, "an owner must not open the archive again")
        return len(producers)

    def test_each_archive_consumer_extracts_once_before_its_owners(self):
        owners = {name: self.assert_extracts_once(self.ci[name]) for name in self.CONSUMERS}
        self.assertEqual(owners, {"cluster": 1, "acceptance": 4})

    def test_a_missing_repeated_late_or_unreferenced_extraction_is_detected(self):
        original = self.ci["acceptance"]
        blocks = steps(original)
        extract = next(step for step in blocks if "workflow_adapter.py extract" in step)
        first = next(step for step in blocks if "workflow_adapter.py produce" in step)
        last = [step for step in blocks if "workflow_adapter.py produce" in step][-1]
        changes = [
            original.replace(extract + "\n", ""),
            original.replace(extract, extract + "\n" + extract.replace("id: ", "id: again_")),
            original.replace(extract + "\n", "").replace(first, first + "\n" + extract),
            original.replace(extract, extract.replace("\n        id: ", "\n        if: ${{ !cancelled() }}\n        id: ")),
            original.replace(last, last.replace(" --archive-extraction", " --unrelated")),
            original.replace(last, last.replace("outputs.archive_extraction_sha256", "outputs.something_else")),
            original + "\n    env:\n      ARCHIVED: cargo nextest run --archive-file tests.tar.zst",
        ]
        for changed in changes:
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_extracts_once(changed)


class RetargetTests(unittest.TestCase):
    def setUp(self):
        self.ci = (WORKFLOWS / "ci.yml").read_text()
        self.retarget = (WORKFLOWS / "ci-retarget.yml").read_text()

    def test_retargeting_reruns_selection_without_a_push(self):
        self.assertRegex(self.retarget, r"types: \[edited\]")
        # Title and body edits fire `edited` too; only a base change reruns CI.
        self.assertIn("if: github.event.changes.base", self.retarget)
        self.assertIn("uses: ./.github/workflows/ci.yml", self.retarget)

    def test_retargeting_watches_the_same_base_branches_as_ci(self):
        branches = re.compile(r"pull_request:\n(?:\s+#.*\n)*\s+branches: (\[.*\])")
        self.assertEqual(branches.search(self.retarget).group(1),
                         branches.search(self.ci).group(1))

    def test_a_retarget_run_does_not_cancel_the_pull_requests_own_run(self):
        # A called workflow's github.workflow is the caller's name, so the
        # two runs land in different concurrency groups.
        group = re.search(r"concurrency:\n\s+group: (.*)", self.ci).group(1)
        self.assertIn("github.workflow", group)


class V02LoopArchiveTests(unittest.TestCase):
    """The V02 loops archive only the test binaries the loops run.

    Archiving every test binary took more than the build job's 60 minutes
    on macos-15 from a cold cache, and the ubuntu-24.04-arm runner was shut
    down mid-compile in two of four attempts (runs 36114785981 and
    43174277022). One failed platform skips every loop, since they all need
    the build job.
    """

    # A cold macos-15 build of the archived binaries, with room to spare.
    MIN_BUILD_MINUTES = 90

    def setUp(self):
        self.text = (WORKFLOWS / "v02-loops.yml").read_text()
        self.loops = jobs(self.text)

    @staticmethod
    def make_targets(workflow_jobs):
        """The make targets the upgrade loop's matrix runs."""
        matrix = re.search(r"\n        target: \[([^\]]*)\]", workflow_jobs["upgrade"])
        return [target.strip() for target in matrix.group(1).split(",")]

    def selected_binaries(self, workflow_jobs):
        """Every test binary a loop's nextest filter names."""
        text = "\n".join(workflow_jobs[name] for name in ("upgrade", "council", "leases"))
        names = set(re.findall(r"binary\(([\w-]+)\)", text))
        matrix = re.search(r"\n        binary: \[([^\]]*)\]", workflow_jobs["council"])
        names.update(binary.strip() for binary in matrix.group(1).split(","))
        for target in self.make_targets(workflow_jobs):
            _, recipe = dry_run(target)
            names.update(re.findall(r"binary\(([\w-]+)\)", "\n".join(recipe)))
        names.discard("${{ matrix.binary }}")
        return names

    def assert_archives_what_the_loops_run(self, workflow_jobs):
        """No subTest here: the detection test expects the first failure to raise."""
        build = workflow_jobs["build-tests"]
        archive = next(step for step in steps(build) if "nextest archive" in step)
        archived = set(re.findall(r"--test ([\w-]+)", archive))
        self.assertTrue(archived, "the archive names the test binaries it builds")
        self.assertEqual(archived, self.selected_binaries(workflow_jobs))
        self.assertNotIn("--workspace", archive)
        self.assertNotIn("--lib", archive, "the loops run no library unit tests")
        limit = re.search(r"\n    timeout-minutes: (\d+)\n", build + "\n")
        self.assertIsNotNone(limit)
        self.assertGreaterEqual(int(limit.group(1)), self.MIN_BUILD_MINUTES)

    def test_a_make_loop_on_the_archive_tells_make_it_reuses_a_build(self):
        # The upgrade targets name their binary with `--test`, which nextest
        # refuses beside --archive-file; NEXTEST_REUSES_BUILD=1 leaves it out.
        local = (REPO / "scripts" / "release" / "qualify-v02-loops-local.sh").read_text()
        for name, text in (("v02-loops.yml", self.loops["upgrade"]),
                           ("qualify-v02-loops-local.sh", local)):
            with self.subTest(file=name):
                commands = re.findall(r"make \S+ [^\n]*(?:\n\s+NEXTEST=[^\n]*)?", text)
                commands = [command for command in commands if "--archive-file" in command
                            or "$run" in command]
                self.assertTrue(commands, "the loops run a make target on the archive")
                for command in commands:
                    self.assertIn("NEXTEST_REUSES_BUILD=1", command)

    def test_the_archive_builds_exactly_the_binaries_the_loops_select(self):
        self.assert_archives_what_the_loops_run(self.loops)

    def test_the_selection_covers_every_loop(self):
        self.assertEqual(
            self.selected_binaries(self.loops),
            {"self_upgrade", "self_upgrade_cluster", "council_disaster_recovery",
             "cluster_failover", "registry_recovery", "suite",
             "test_storage"},
        )

    @staticmethod
    def named_tests(workflow_jobs):
        """(binary, test path) for every exact test a lease loop's filter names."""
        found = []
        for line in workflow_jobs["leases"].splitlines():
            filter_line = re.search(r"filter: (.*)$", line)
            if not filter_line:
                continue
            binary = re.search(r"binary\(([\w-]+)\)", filter_line.group(1)).group(1)
            for test in re.findall(r"test\(=([\w:]+)\)", filter_line.group(1)):
                found.append((binary, test))
        return found

    @staticmethod
    def defines(binary, test):
        """Whether the binary's source defines the test function."""
        *modules, function = test.split("::")
        if binary == "suite":
            source = REPO / "tests" / "suite" / ("/".join(modules) + ".rs")
        else:
            source = REPO / "tests" / f"{binary}.rs"
        if not source.is_file():
            return False
        return re.search(rf"\bfn {re.escape(function)}\s*\(", source.read_text()) is not None

    def test_every_test_a_lease_loop_names_exists(self):
        # Run 43183887759's job-lease loop selected nothing on every platform:
        # its test went when node-local jobs were retired (2560765c).
        named = self.named_tests(self.loops)
        self.assertTrue(named)
        for binary, test in named:
            with self.subTest(binary=binary, test=test):
                self.assertTrue(self.defines(binary, test), f"{binary} has no test {test}")

    def test_a_filter_naming_a_removed_test_is_detected(self):
        self.assertFalse(self.defines(
            "job_recovery", "node_job_lease_reaps_a_surviving_process_after_bun_is_killed"))
        self.assertFalse(self.defines("suite", "log_export::no_such_test"))
        self.assertTrue(self.defines(
            "suite", "log_export::export_persists_and_reloads_the_authoritative_checkpoint"))

    def test_a_missing_extra_or_whole_workspace_archive_is_detected(self):
        build = self.loops["build-tests"]
        archive = next(step for step in steps(build) if "nextest archive" in step)
        changes = [
            archive.replace(" --test registry_recovery", ""),
            archive.replace(" --test suite", " --test suite --test oci_crash"),
            re.sub(r"( --test [\w-]+)+", " --workspace", archive),
            archive.replace(" --test suite", " --test suite --lib"),
        ]
        for changed in changes:
            altered = dict(self.loops, **{"build-tests": build.replace(archive, changed)})
            with self.subTest(change=changed), self.assertRaises(AssertionError):
                self.assert_archives_what_the_loops_run(altered)
        short = dict(self.loops, **{"build-tests": re.sub(
            r"\n    timeout-minutes: \d+", "\n    timeout-minutes: 60", build)})
        with self.assertRaises(AssertionError):
            self.assert_archives_what_the_loops_run(short)


class ApplianceTests(unittest.TestCase):
    """appliance.yml: lab builds carry a next version and a lab channel for
    the Wyse lab, without loosening how a published build is signed."""

    def setUp(self):
        self.text = (WORKFLOWS / "appliance.yml").read_text()
        self.jobs = jobs(self.text)
        self.image = steps(self.jobs["image"])

    def step(self, name):
        found = [s for s in self.image if f"- name: {name}" in s]
        self.assertEqual(len(found), 1, name)
        return found[0]

    def test_a_draft_or_a_0_4_0_branch_builds_no_image(self):
        # 24 November 2026: drafts and 0.4.0 work skip the heavy jobs, and
        # ready_for_review starts them. Every job but scripts needs plan.
        triggers = self.text.split("\njobs:", 1)[0]
        self.assertRegex(triggers, r"\n    types: \[[^\]]*ready_for_review[^\]]*\]\n")
        guard = ("    if: github.event_name != 'pull_request' || (!github.event.pull_request.draft && "
                 "!startsWith(github.event.pull_request.head.ref, '0-4-0/'))\n")
        for name in ["plan", "scripts"]:
            self.assertIn(guard, self.jobs[name], name)
        for name, job in self.jobs.items():
            if name not in ("plan", "scripts"):
                self.assertRegex(job, r"(^|\n)    needs: (\[plan|plan)", name)

    def test_the_weekly_publish_runs_on_monday_mornings(self):
        # Off until v0.3.0 was promoted (maintainer, 7 October 2026); back on
        # for 0.3.5. A schedule runs on main only, and the plan job makes it
        # a publishing run there.
        triggers = self.text.split("\njobs:", 1)[0]
        self.assertRegex(triggers, r'\n  schedule:\n(?:\s+#.*\n)*    - cron: "0 4 \* \* 1"\n')
        plan = self.jobs["plan"]
        self.assertIn("EVENT: ${{ github.event_name }}", plan)
        self.assertIn('[ "$GITHUB_REF" = refs/heads/main ]', plan)
        self.assertIn('[ "$EVENT" = schedule ]', plan)
        # The header no longer says the schedule is off.
        header = self.text.split("\non:", 1)[0]
        self.assertNotIn("is off", header)

    def test_the_plan_job_makes_a_scheduled_run_on_main_a_publish(self):
        script = re.search(r"        run: \|\n((?:          .*\n|\n)+)", self.jobs["plan"]).group(1)
        script = "\n".join(line[10:] for line in script.splitlines())
        decide = script[:script.index('week=')]
        for event, ref, broken, publish_input, expected in (
                ("schedule", "refs/heads/main", "", "", "true"),
                ("schedule", "refs/heads/release-1-3-5", "", "", "false"),
                ("workflow_dispatch", "refs/heads/main", "false", "false", "false"),
                ("workflow_dispatch", "refs/heads/main", "false", "true", "true"),
                ("workflow_dispatch", "refs/heads/main", "true", "true", "false"),
                ("pull_request", "refs/pull/1/merge", "", "", "false"),
                ("push", "refs/heads/release-0-4-2", "", "", "false")):
            with self.subTest(event=event, ref=ref, broken=broken, publish=publish_input):
                done = subprocess.run(["bash", "-c", decide + 'echo "$publish"'], capture_output=True, text=True,
                                      env={**os.environ, "EVENT": event, "GITHUB_REF": ref, "BROKEN": broken,
                                           "PUBLISH_INPUT": publish_input})
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertEqual(done.stdout.strip(), expected)

    def test_a_publish_signs_verifies_and_publishes_although_bun_is_skipped(self):
        # A publish takes bun from the release, so the `bun` job (built from
        # source for lab builds) is skipped. GitHub skips every job downstream
        # of a skipped one unless its `if` says otherwise, so without
        # `!cancelled()` the sign job never ran and no OS was ever published
        # (0.3.1's publish, run 44952247459, 21 November 2026).
        for name in ("sign", "verify", "publish"):
            with self.subTest(job=name):
                condition = re.search(r"(?m)^    if: (.+)$", self.jobs[name])
                self.assertIsNotNone(condition, f"{name} has no if")
                self.assertIn("!cancelled()", condition.group(1))
        self.assertIn("needs.image.result == 'success'", self.jobs["sign"])
        self.assertIn("needs.sign.result == 'success'", self.jobs["verify"])
        self.assertIn("needs.verify.result == 'success'", self.jobs["publish"])

    def test_a_pull_request_changing_appliance_code_builds_and_tests_the_image(self):
        # src/os (the node's half of an OS update), src/appliance (prepare,
        # claim, the console) and src/relish/netboot run only in the image's
        # QEMU tests, and a PR run builds bun from source, so a change there
        # has to trigger them.
        triggers = self.text.split("\njobs:", 1)[0]
        pull_request = triggers.split("\n  pull_request:", 1)[1]
        paths = re.findall(r'(?m)^      - "([^"]+)"$', pull_request)
        for path in (
            "image/**",
            ".github/workflows/appliance.yml",
            "src/**",
        ):
            with self.subTest(path=path):
                self.assertIn(path, paths)

    def test_the_image_tests_run_when_the_code_they_boot_changes(self):
        # The image carries the PR's own bun and relish, and the boot, OS
        # update and fallback tests run bun's start-up and its OS API, so a
        # change to anything bun links must build the image too: all of
        # src/, the eBPF programs and build.rs (#2484). os_release.py is
        # what the plan job calls.
        triggers = self.text.split("\njobs:", 1)[0]
        pull_request = triggers.split("\n  pull_request:", 1)[1]
        paths = re.findall(r'(?m)^      - "([^"]+)"$', pull_request)
        for path in ("src/**", "ebpf/**", "build.rs", "scripts/release/os_release.py"):
            with self.subTest(path=path):
                self.assertIn(path, paths)
                self.assertTrue(list(REPO.glob(path)), f"{path} matches no file")

    def test_the_image_builds_when_the_crates_bun_and_relish_compile_against_change(self):
        # The image's bun and relish are built from the PR with --locked, so
        # a dependency change is a change to what the QEMU tests boot (#2484).
        triggers = self.text.split("\njobs:", 1)[0]
        pull_request = triggers.split("\n  pull_request:", 1)[1]
        paths = re.findall(r'(?m)^      - "([^"]+)"$', pull_request)
        for path in ("Cargo.toml", "Cargo.lock"):
            with self.subTest(path=path):
                self.assertIn(path, paths)

    def trigger(self, event):
        triggers = self.text.split("\njobs:", 1)[0] + "\n"
        found = re.search(rf"\n  {event}:\n((?:    .*\n|\s*\n)+)", triggers)
        self.assertIsNotNone(found, f"appliance.yml has no {event} trigger")
        return found.group(1)

    def test_only_pull_requests_into_main_build_the_image(self):
        # A run holds a runner for 60 to 90 minutes, and building one for
        # every PR into a train starved the merge queue for hours (27
        # December 2026). The gate PR into main still builds it, and ci.yml's
        # appliance job waits for that run.
        self.assertRegex(self.trigger("pull_request"), r"(?m)^    branches: \[main\]$")

    def test_a_push_to_a_train_builds_the_image_on_the_same_paths(self):
        # Once per train state instead: a break shows up within one merge.
        push = self.trigger("push")
        self.assertRegex(push, r'(?m)^    branches: \["release-\*"\]$')
        pull_request = re.findall(r'(?m)^      - "([^"]+)"$', self.trigger("pull_request"))
        self.assertTrue(pull_request)
        self.assertEqual(re.findall(r'(?m)^      - "([^"]+)"$', push), pull_request)

    def test_one_train_runs_one_build_and_never_cancels_a_pr_or_a_publish(self):
        # Push runs on a train share a group keyed by the branch, and a newer
        # push cancels the older run, so only the latest train state finishes.
        # Pull requests keep a group per PR; a schedule or a dispatch gets
        # one of its own, so neither a push nor a PR can cancel a publish.
        # The three prefixes differ, so the groups can't collide.
        block = re.search(r"\nconcurrency:\n((?:  .*\n)+)", self.text).group(1)
        group = re.search(r"(?m)^  group: (.*)$", block).group(1)
        self.assertEqual(group, "${{ github.event_name == 'pull_request' "
                                "&& format('appliance-pr-{0}', github.event.pull_request.number) "
                                "|| github.event_name == 'push' "
                                "&& format('appliance-train-{0}', github.ref_name) "
                                "|| format('appliance-run-{0}', github.run_id) }}")
        cancel = re.search(r"(?m)^  cancel-in-progress: (.*)$", block).group(1)
        self.assertEqual(cancel, "${{ github.event_name == 'pull_request' || github.event_name == 'push' }}")

    def test_the_appliance_stays_out_of_the_merge_queue(self):
        # 60 to 90 minutes per group would stall the queue; the gate PR
        # waits for it instead (ci.yml's appliance job, #2484).
        triggers = self.text.split("\njobs:", 1)[0]
        self.assertNotRegex(triggers, r"(?m)^  merge_group:")

    def test_every_build_checks_its_manifest_for_an_ssh_server_before_uploading(self):
        # #401: a published image has no SSH server. The check reads the
        # built image's manifest, so it must run after the build and before
        # anything uploads the image for signing.
        check = self.step("No SSH server in a published image")
        self.assertIn("image/tests/no_ssh_server.py manifest", check)
        self.assertIn('[ "$PUBLISH" = true ] || lab=(--lab)', check)
        position = self.image.index(check)
        self.assertGreater(position, self.image.index(self.step("Build the image")))
        uploads = [i for i, s in enumerate(self.image) if "actions/upload-artifact" in s]
        self.assertTrue(uploads)
        self.assertTrue(all(position < i for i in uploads), uploads)

    def test_every_build_checks_its_local_keyboard_before_uploading(self):
        # #2279: no gettys on tty2-tty6, Ctrl-Alt-Del does nothing, SysRq is
        # 176. The check reads the built /usr partition, so it must run after
        # the build and before anything uploads the image.
        check = self.step("The local keyboard reaches only the console")
        self.assertIn("image/tests/local_keyboard.py usr", check)
        self.assertIn("fsck.erofs --extract=", check)
        position = self.image.index(check)
        self.assertGreater(position, self.image.index(self.step("Build the image")))
        uploads = [i for i, s in enumerate(self.image) if "actions/upload-artifact" in s]
        self.assertTrue(uploads)
        self.assertTrue(all(position < i for i in uploads), uploads)

    def test_only_main_publishes(self):
        plan = self.jobs["plan"]
        self.assertIn('if [ "$GITHUB_REF" = refs/heads/main ]', plan)
        self.assertIn("needs.plan.outputs.publish == 'true'", self.jobs["sign"])

    def test_the_release_key_stays_in_the_sign_job_which_runs_only_first_party_actions(self):
        for name, job in self.jobs.items():
            with self.subTest(job=name):
                if name == "sign":
                    self.assertEqual(job.count("secrets.RELIABURGER_RELEASE_KEY"), 1)
                else:
                    self.assertNotIn("RELIABURGER_RELEASE_KEY", job)
        # The key is a secret of the `release` environment only, so a job
        # without it reads an empty key and the publish fails.
        self.assertRegex(self.jobs["sign"], r"(?m)^    environment: release$")
        actions = re.findall(r"uses: ([^@\s]+)@", self.jobs["sign"])
        self.assertTrue(actions)
        for action in actions:
            self.assertTrue(action.startswith("actions/"), action)

    def test_lab_builds_sign_a_lab_channel_for_the_next_version_with_the_lab_key(self):
        sign = self.step("Sign with the lab key")
        self.assertIn("if: env.PUBLISH != 'true'", sign)
        self.assertRegex(sign, r"scripts/release/os_release\.py\"? lab-channel")
        self.assertIn('--version "$NEXT_VERSION"', sign)
        # The channel is checked with the lab key's public half, and the
        # private key is gone before any test runs.
        self.assertIn("os-channel.json.sig", sign)
        self.assertLess(sign.index("lab-channel"), sign.index('rm -rf "$RUNNER_TEMP/lab-key"'))

    def test_the_lab_key_is_read_once_and_only_by_a_lab_build(self):
        # One stable lab key for every lab run, so the Wyse lab updates
        # across runs (#2967). It never reaches a published build.
        self.assertEqual(self.text.count("secrets.RELIABURGER_LAB_OS_KEY"), 1)
        step = self.step("Lab signing key")
        self.assertIn("RELIABURGER_LAB_OS_KEY: ${{ secrets.RELIABURGER_LAB_OS_KEY }}", step)
        self.assertIn("if: env.PUBLISH != 'true'", step)
        self.assertIn('os_release.py" lab-key', step)
        names = [s.split("- name: ", 1)[1].split("\n", 1)[0] for s in self.image if "- name: " in s]
        self.assertLess(names.index("Lab signing key"), names.index("Build the image"))

    def test_every_lab_key_comes_from_os_release(self):
        # One place makes a lab key, and it refuses a release or nightly key.
        self.assertFalse("genpkey" in self.text, "appliance.yml makes a key of its own")

    def test_the_release_key_is_read_once_in_the_sign_job(self):
        self.assertEqual(self.text.count("secrets.RELIABURGER_RELEASE_KEY"), 1)
        self.assertIn("RELIABURGER_RELEASE_KEY: ${{ secrets.RELIABURGER_RELEASE_KEY }}", self.jobs["sign"])

    def test_the_next_version_is_built_for_every_x86_64_lab_build(self):
        build = self.step("Build the next version (x86-64 lab builds)")
        self.assertIn("env.PUBLISH != 'true'", build)
        # Not only when relish was built from source: a dispatch naming a
        # bun release gets a next version too.
        self.assertNotIn("source-bin", build.split("run:")[0])

    def test_the_next_version_is_uploaded_as_a_release_tree(self):
        upload = self.step("Upload the next version")
        self.assertIn("name: appliance-x86_64-next", upload)
        self.assertIn("lab-release", upload)
        self.assertIn("if: env.NEXT_VERSION != ''", upload)
        self.assertIn("lab-release.sh", self.step("Lay out the next version as a release"))

    def test_every_build_lists_its_buns_cluster_formats_before_signing(self):
        # bun and relish refuse an OS update whose image's bun speaks other
        # cluster formats, or doesn't say (#2566), so every build, the lab's
        # next and broken ones too, lists what its bun answers.
        names = [s.split("- name: ", 1)[1].split("\n", 1)[0] for s in self.image if "- name: " in s]
        read = names.index("Read bun's cluster formats")
        self.assertEqual(names[read - 1], "Fetch bun and relish")
        self.assertLess(read, names.index("Break bun on purpose (spike S4)"))
        self.assertIn("bin/bun --compatibility", self.step("Read bun's cluster formats"))
        listed = self.step("List the netboot files and bun's formats in SHA256SUMS")
        self.assertIn("os_release.py\" compatibility", listed)
        for version in ("IMAGE_VERSION", "NEXT_VERSION", "BROKEN_VERSION"):
            self.assertIn(f'--version "${version}', listed)
        self.assertLess(names.index("List the netboot files and bun's formats in SHA256SUMS"),
                        names.index("Sign with the lab key"))
        self.assertIn("image/mkosi.output/*.compatibility.json", self.step("Upload the image"))

    def test_dispatched_lab_builds_keep_their_artefacts_a_week(self):
        for name in ["Upload the image", "Upload the next version"]:
            with self.subTest(step=name):
                self.assertIn("github.event_name == 'workflow_dispatch' && 7",
                              self.step(name))
        # A published build's artefacts still last three days: they go into
        # its releases within the run.
        self.assertIn("env.PUBLISH == 'true' && 3", self.step("Upload the image"))

    def test_every_x86_64_lab_build_makes_a_broken_version_signed_with_the_lab_key(self):
        # #406: the fallback test, and the Wyse lab's, need a broken version
        # the run's own images trust, sorting above the next version.
        build = self.step("Build a broken version (x86-64 lab builds)")
        self.assertIn("if: env.NEXT_VERSION != ''", build)
        self.assertIn("+ 2 ))", build)
        self.assertIn('--extra-tree "$GITHUB_WORKSPACE/image/tests/broken-bun"', build)
        self.assertIn('"$RUNNER_TEMP"/broken/*.SHA256SUMS', self.step("Sign with the lab key"))
        lay_out = self.step("Lay out the next version as a release")
        self.assertIn('"$RUNNER_TEMP/broken" "$BROKEN_VERSION"', lay_out)

    def test_both_kinds_of_broken_build_break_bun_the_same_way(self):
        # A real broken binary, newer than any release, rather than a unit
        # override: the launcher must install it, as it would a bad release,
        # so the fallback test proves the older OS gets its own bun back.
        self.assertIn("image/tests/broken-bun/", self.step("Break bun on purpose (spike S4)"))
        broken = REPO / "image/tests/broken-bun/usr/lib/reliaburger/bin/bun"
        self.assertTrue(os.access(broken, os.X_OK), "the broken bun must be executable")
        version = subprocess.run([broken, "--version"], capture_output=True, text=True)
        self.assertEqual(version.stdout.split()[:2], ["bun", "999.0.0-broken"])
        self.assertFalse((REPO / "image/tests/broken-bun/usr/lib/systemd").exists(),
                         "no unit override: the launcher has to run the broken bun")

    def test_the_fallback_test_runs_on_every_x86_64_lab_build(self):
        # Every lab run, so each train state (a push) and its gate PR run it.
        fallback = self.step("OS fallback (x86-64, KVM)")
        condition = fallback.split("if:", 1)[1].split("\n", 1)[0]
        self.assertIn("env.BROKEN_VERSION != ''", condition)
        self.assertNotIn("event_name", condition)
        self.assertIn('"$BROKEN_VERSION" source-bin/relish-linux-x86_64 --fallback', fallback)
        self.assertIn("timeout-minutes:", fallback)
        self.assertIn('"release-*"', re.search(r"(?m)^    branches: (\[.*\])$", self.trigger("push")).group(1))
        self.assertIn("main", re.search(r"(?m)^    branches: (\[.*\])$", self.trigger("pull_request")).group(1))

    def test_the_boot_test_uses_the_wyse_sized_disk(self):
        boot = self.step("Boot test")
        self.assertIn(". image/tests/disk.sh", boot)
        self.assertIn("disk_from_image", boot)


class ReleaseSmokeTests(unittest.TestCase):
    """The Linux release `bun` runs a workload before it can be promoted.

    Until #2486 the build ran only `bun --version`, and no gate ran the x86-64
    release pair: Apple silicon runs the aarch64 bun in its VMs, and CI tests
    debug builds made on another Ubuntu."""

    def setUp(self):
        self.build = jobs((WORKFLOWS / "build.yml").read_text())["build-binaries"]

    def test_the_release_build_starts_the_linux_bun_it_built(self):
        step = self.build.split("- name: Start the release bun and run one app")[1].split("\n      - ")[0]
        self.assertIn("if: runner.os == 'Linux'", step)
        self.assertIn("scripts/release/smoke-release-bun.sh", step)
        self.assertIn("target/${{ matrix.target }}/release/bun", step)
        self.assertIn("target/${{ matrix.target }}/release/relish", step)
        # Before the artefacts upload, so a bun that can't run never becomes one.
        self.assertLess(self.build.index("smoke-release-bun.sh"), self.build.index("Upload binary artifacts"))

    def test_the_smoke_script_applies_an_app_and_waits_for_it_to_run(self):
        script = (REPO / "scripts" / "release" / "smoke-release-bun.sh").read_text()
        self.assertIn('. "${DEMO_DIR}/lib.sh"', script)
        self.assertIn("demo_start", script)
        self.assertIn('"${RELISH}" apply', script)
        self.assertIn("running", script)

    def test_the_smoke_script_refuses_a_bun_without_2_mib_segments(self):
        # #3012: build.rs links bun with -z max-page-size=0x200000; a build
        # that lost it must not ship.
        script = (REPO / "scripts" / "release" / "smoke-release-bun.sh").read_text()
        self.assertIn('elf_alignment.py" "${BUN}"', script)
        self.assertLess(script.index("elf_alignment.py"), script.index("demo_start"))


class ReleaseKeyEnvironmentTests(unittest.TestCase):
    """RELIABURGER_RELEASE_KEY is a secret of the `release` environment and
    nowhere else, so a job that reads it without naming that environment
    gets an empty key and fails."""

    # A job's environment: `release` itself, or main's `release` against a
    # train's `nightly` (build.yml signs on main only, with the release key).
    RELEASE = re.compile(
        r"(?m)^    environment: (?:release|\$\{\{ github\.ref == 'refs/heads/main' "
        r"&& 'release' \|\| 'nightly' \}\})$")

    def test_every_job_reading_the_release_key_runs_in_the_release_environment(self):
        readers = []
        for path in sorted(WORKFLOWS.glob("*.yml")):
            for name, job in jobs(path.read_text()).items():
                if "secrets.RELIABURGER_RELEASE_KEY" not in job:
                    continue
                readers.append(f"{path.name}:{name}")
                with self.subTest(job=f"{path.name}:{name}"):
                    self.assertRegex(job, self.RELEASE)
        # appliance.yml's sign job and build.yml's candidate job.
        self.assertIn("appliance.yml:sign", readers)
        self.assertGreaterEqual(len(readers), 2, readers)

    def test_a_job_reading_the_key_without_the_environment_is_detected(self):
        job = "    runs-on: ubuntu-24.04\n    env:\n      K: ${{ secrets.RELIABURGER_RELEASE_KEY }}"
        self.assertNotRegex(job, self.RELEASE)
        self.assertNotRegex(job.replace("runs-on", "environment: nightly\n    runs-on"), self.RELEASE)


class DeadTriggerTests(unittest.TestCase):
    """No workflow triggers on a branch pattern no branch uses."""

    def test_no_workflow_triggers_on_feat_appliance_branches(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            with self.subTest(workflow=path.name):
                self.assertNotIn("feat/appliance-", path.read_text())


class ManualGateTests(unittest.TestCase):
    """Every make target that runs ignored tests has someone who runs it (#2489).

    The ignored-test owner check accepts any existing make target, so a
    target no workflow runs and no document assigns looks owned while
    nothing executes it.
    """

    # The union of test-upgrade-node and test-upgrade-cluster, which CI runs.
    UNION_TARGETS = {"test-upgrade"}

    def manual_table(self):
        text = (REPO / "docs" / "testing.md").read_text()
        start = text.index("Gates CI can't run are manual")
        table = text[start:text.index("\n\n###", start)]
        return {match.group(1): match.group(2) for match in
                re.finditer(r"(?m)^\| `make ([a-z0-9-]+)`[^|]*\|[^|]*\| ([^|]+) \|$", table)}

    def test_the_hollow_node_checks_have_an_owner_and_a_cadence(self):
        row = self.manual_table().get("test-hollow")
        self.assertIsNotNone(row, "docs/testing.md's manual gates list make test-hollow")
        self.assertIn("maintainer", row)
        self.assertIn("before any release", row)

    def test_every_ignored_test_gate_is_run_by_a_workflow_or_a_named_person(self):
        import ignored_owners
        workflows = "\n".join(path.read_text() for path in sorted(WORKFLOWS.glob("*.yml")))
        manual = self.manual_table()
        # The evidence owners ci.yml runs through workflow_adapter.py.
        owned, _ = ignored_owners.ci_owners(REPO)
        for gate in sorted(ignored_owners.make_gates(REPO) - self.UNION_TARGETS):
            with self.subTest(gate=gate):
                in_a_workflow = gate in owned or re.search(rf"\bmake {re.escape(gate)}(?![\w-])", workflows)
                self.assertTrue(in_a_workflow or gate in manual,
                                f"make {gate} runs ignored tests, but no workflow runs it and "
                                "docs/testing.md's manual gates don't say who does")

class ActionPinTests(unittest.TestCase):
    """A third-party action runs the commit we reviewed, not whatever its tag points at now (#2405).

    The release build runs actions before it compiles what the candidate job
    signs, so a moved tag would be signed and attested truthfully.
    """

    THIRD_PARTY = re.compile(r"uses:\s*([^\s#]+)")

    def uses(self):
        for path in sorted(WORKFLOWS.glob("*.yml")):
            for line in path.read_text().splitlines():
                match = self.THIRD_PARTY.search(line)
                if match and not match.group(1).startswith(("actions/", "./")):
                    yield path, line, match.group(1)

    def test_every_third_party_action_is_pinned_to_a_commit(self):
        for path, _, action in self.uses():
            with self.subTest(workflow=path.name, action=action):
                self.assertRegex(action, r"@[0-9a-f]{40}$")

    def test_every_pin_names_its_version_for_dependabot(self):
        # Dependabot rewrites a SHA pin and its trailing comment together.
        for path, line, action in self.uses():
            with self.subTest(workflow=path.name, action=action):
                self.assertRegex(line, r"@[0-9a-f]{40} # \S+$")

    def test_the_toolchain_action_states_its_compiler(self):
        # Pinned to a commit, the action no longer carries the compiler in
        # its ref, so each step names the toolchain it installs.
        for path in sorted(WORKFLOWS.glob("*.yml")):
            for name, job in jobs(path.read_text()).items():
                for step in steps(job):
                    if "uses: dtolnay/rust-toolchain@" not in step:
                        continue
                    with self.subTest(workflow=path.name, job=name):
                        self.assertRegex(step, r"(?m)^\s+toolchain: .+$")


if __name__ == "__main__":
    unittest.main()
