"""Synthetic Make-owner process/handshake tests; no Cargo or mirror execution."""
import copy
import importlib
import json
import os
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import patch

import contracts as c
import test_contracts as base
import workflow_assembly as w


MAKEFILE = '''ifneq ($(filter test-linux,$(MAKECMDGOALS)),)
CARGO_PROFILE_TEST_DEBUG ?= 0
export CARGO_PROFILE_TEST_DEBUG
endif
test-macos:
\t$(NEXTEST)
test-linux:
\t$(CARGO) test --no-run --features ebpf
\tRELIABURGER_RUNC_TESTS=1 RELIABURGER_BUN_BINARY="$(CURDIR)/target/debug/bun" $(WITH_TEST_IMAGES) $(NEXTEST) --features ebpf --run-ignored=only -E 'binary(test_storage) $(LINUX_EXCLUDE)'
'''


class MakeOwner(unittest.TestCase):
    def setUp(self):
        base.Contracts.setUp(self)
        self.m = importlib.import_module('make_owner')
        self.root = self.root.resolve()
        self.root.joinpath('Makefile').write_text(MAKEFILE)
        self.root.joinpath('src').mkdir()
        self.root.joinpath('src/contract.rs').write_text('synthetic case')
        self.root.joinpath('.config').mkdir()
        self.root.joinpath('.config/nextest.toml').write_text('synthetic expected config')
        self.directory = self.root / 'target/evidence'
        self.context.update(host='darwin')
        self.context.pop('gate', None)
        self.tools = {}
        for name in ['cargo', 'rustc', 'nextest']:
            path = self.root / name
            path.write_text('synthetic actual ' + name)
            self.tools[name] = dict(path=str(path), sha256=c.digest(path))
        self.entry = dict(gate='portable-darwin', host='darwin', owner_command=['make', 'test-macos'],
                          selectors=['--profile', 'ci'], run_options=['--no-tests=fail', '--retries=0'],
                          source_files=['src/contract.rs'], environment={},
                          inputs={'.config/nextest.toml': c.digest(self.root / '.config/nextest.toml')},
                          junit_source='target/nextest/ci/junit.xml')
        self.calls = []
        self.mode = 'healthy'
        self.child_status = 0
        self.discovery_status = 0
        self.owner_status = 0

    def write(self):
        base.Contracts.write(self)

    def tearDown(self):
        base.Contracts.tearDown(self)

    def fake_run(self, command, **kwargs):
        self.calls.append((list(command), kwargs))
        if command[0] == 'git':
            out = self.context['commit'] + '\n' if command[1] == 'rev-parse' else 'src/contract.rs\n' if '--error-unmatch' in command else ''
            return SimpleNamespace(returncode=0, stdout=out)
        if command[0] == 'make':
            if self.mode == 'no-interception' or self.owner_status:
                return SimpleNamespace(returncode=self.owner_status)
            config = c.read_json(self.directory / 'config.json')
            env = dict(kwargs['env'])
            env.update(self.entry['environment'])
            # As Make does: `?=` keeps a value the environment already has,
            # and `export` hands it to every recipe line.
            if command[1] == 'test-linux':
                env.setdefault('CARGO_PROFILE_TEST_DEBUG', '0')
            arguments = self.entry['selectors'][:]
            if self.mode == 'selector-change':
                arguments += ['--features=ebpf']
            if self.mode == 'compiler-change':
                env['RUSTFLAGS'] = '-C opt-level=3'
            if self.mode == 'fixture-change':
                env['RELIABURGER_RUNC_TESTS'] = '1'
            try:
                status = self.m.child(config, arguments, env, self.fake_run)
                if self.mode == 'duplicate':
                    status = self.m.child(config, arguments, env, self.fake_run)
            except c.Invalid:
                status = 1
            return SimpleNamespace(returncode=status)
        if 'list' in command:
            kwargs['stdout'].write(json.dumps(self.discovery).encode())
            return SimpleNamespace(returncode=self.discovery_status)
        if self.mode != 'no-junit':
            report = self.root / self.entry['junit_source']
            report.parent.mkdir(parents=True, exist_ok=True)
            report.write_text(self.report)
        return SimpleNamespace(returncode=self.child_status)

    def execute(self):
        return self.m.execute(self.root, self.directory, self.context, self.entry,
                              tools=self.tools, environment={'PATH': '/usr/bin:/bin'}, run=self.fake_run)

    def evidence(self):
        return self.m.evidence(c.read_json(self.directory / 'expected.json'), self.directory,
                               {('reliaburger', 'pickle::tests::bounded')})

    def test_actual_owner_runs_once_and_child_discovery_run_share_selectors(self):
        self.assertEqual(self.execute(), 0)
        self.assertEqual(self.evidence(), {('reliaburger', 'pickle::tests::bounded')})
        actual = [cmd for cmd, _ in self.calls if cmd[0] == self.tools['nextest']['path']]
        self.assertEqual(len(actual), 2)
        self.assertEqual(actual[0][3:5], actual[1][3:5])
        self.assertEqual(sum(cmd[0] == 'make' for cmd, _ in self.calls), 1)

    def test_linux_retains_make_build_mirror_and_original_exclusions(self):
        self.context['host'] = 'linux'
        self.entry.update(gate='linux-root-storage', host='linux', owner_command=['make', 'test-linux'])
        selectors, env = w.make_selection(self.root, 'test-linux')
        self.entry.update(selectors=selectors, environment=env)
        self.assertEqual(self.execute(), 0)
        command = next(cmd for cmd, _ in self.calls if cmd[0] == 'make')
        self.assertEqual(command[:2], ['make', 'test-linux'])
        self.assertIn('LINUX_EXCLUDE=' + w.LINUX_EXCLUDE, command)
        self.assertEqual(self.evidence(), {('reliaburger', 'pickle::tests::bounded')})

    def test_linux_expects_the_test_profile_make_exports_to_the_child(self):
        # CI run 50979770577: Make exported CARGO_PROFILE_TEST_DEBUG=0 to
        # the child, the owner's plan lacked it, and the gate refused (#3039).
        self.context['host'] = 'linux'
        self.entry.update(gate='linux-root-storage', host='linux', owner_command=['make', 'test-linux'])
        selectors, env = w.make_selection(self.root, 'test-linux')
        self.entry.update(selectors=selectors, environment=env)
        self.assertEqual(self.execute(), 0)
        expected = c.read_json(self.directory / 'expected.json')
        self.assertEqual(expected['compiler']['CARGO_PROFILE_TEST_DEBUG'], '0')
        self.assertEqual(self.evidence(), {('reliaburger', 'pickle::tests::bounded')})

    def test_a_changed_compiler_context_names_the_key_and_both_values(self):
        self.mode = 'compiler-change'
        self.assertNotEqual(self.execute(), 0)
        errors = c.read_json(self.directory / 'owner.json')['control_errors']
        self.assertEqual(len(errors), 1)
        self.assertIn('Make child compiler context changed', errors[0])
        self.assertIn("RUSTFLAGS: expected unset, child '-C opt-level=3'", errors[0])

    def test_a_changed_fixture_hides_a_secret_looking_value(self):
        self.assertEqual(
            self.m.difference({'RELIABURGER_TOKEN': 'a', 'RELIABURGER_RUNC_TESTS': None},
                              {'RELIABURGER_TOKEN': 'b', 'RELIABURGER_RUNC_TESTS': '1'}),
            "RELIABURGER_RUNC_TESTS: expected unset, child '1'; "
            'RELIABURGER_TOKEN: expected (hidden), child (hidden)')
        self.assertEqual(self.m.difference({}, ['not', 'an', 'object']), 'the child sent no object')

    def test_missing_or_duplicate_interception_refuses_despite_healthy_reports(self):
        for mode in ['no-interception', 'duplicate']:
            with self.subTest(mode=mode):
                self.mode = mode
                self.assertNotEqual(self.execute(), 0)
                with self.assertRaises(c.Invalid):
                    self.evidence()
                import shutil
                shutil.rmtree(self.directory)

    def test_compiler_fixture_or_selector_change_refuses_before_actual_tests(self):
        for mode in ['compiler-change', 'fixture-change', 'selector-change']:
            with self.subTest(mode=mode):
                self.mode = mode
                self.assertNotEqual(self.execute(), 0)
                self.assertFalse(any(cmd[0] == self.tools['nextest']['path'] for cmd, _ in self.calls))
                import shutil
                shutil.rmtree(self.directory)
                self.calls.clear()

    def test_prerequisite_failure_records_real_make_exit_without_child(self):
        self.owner_status = 17
        self.assertEqual(self.execute(), 17)
        owner = c.read_json(self.directory / 'owner.json')
        self.assertEqual(owner['exit_code'], 17)
        self.assertEqual(owner['interception_count'], 0)
        with self.assertRaises(c.Invalid):
            self.evidence()

    def test_failed_nextest_and_failed_discovery_remain_failed(self):
        self.child_status = 18
        self.assertEqual(self.execute(), 18)
        self.assertEqual(c.read_json(self.directory / 'child.json')['exit_code'], 18)
        with self.assertRaises(c.Invalid):
            self.evidence()

    def test_discovery_failure_does_not_execute_tests(self):
        self.discovery_status = 19
        self.assertNotEqual(self.execute(), 0)
        child = c.read_json(self.directory / 'child.json')
        self.assertEqual(child['discovery_exit'], 19)
        self.assertFalse(any('run' in cmd for cmd, _ in self.calls if cmd[0] == self.tools['nextest']['path']))

    def test_no_new_report_cannot_reuse_prior_success(self):
        path = self.root / self.entry['junit_source']
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(self.report)
        self.mode = 'no-junit'
        self.assertNotEqual(self.execute(), 0)
        self.assertFalse(self.directory.joinpath('junit.xml').exists())

    def test_failed_skipped_or_errored_cases_cannot_complete_owner(self):
        self.report = self.report.replace('</testcase>', '<skipped/></testcase>')
        # Fixture uses self-closing testcase: make the refusal explicit.
        self.report = self.report.replace('/>', '><skipped/></testcase>', 1) if '<skipped' not in self.report else self.report
        self.assertNotEqual(self.execute(), 0)

    def test_owner_directory_and_tool_bytes_are_fenced(self):
        self.assertEqual(self.execute(), 0)
        with self.assertRaises(c.Invalid):
            self.execute()

    def test_changed_current_plan_cannot_authorize_previous_owner(self):
        self.execute()
        expected = c.read_json(self.directory / 'expected.json')
        expected['context']['attempt'] = '99'
        with self.assertRaises(c.Invalid):
            self.m.evidence(expected, self.directory, {('reliaburger', 'pickle::tests::bounded')})

    def shard(self):
        """Shard 1 of 3: one test of its own, one in another shard."""
        self.entry.update(partition='hash:1/3', selectors=['--profile', 'ci', '--partition', 'hash:1/3'])
        cases = self.discovery['rust-suites']['reliaburger']['testcases']
        cases['pickle::tests::elsewhere'] = {'ignored': False,
                                             'filter-match': {'status': 'mismatch', 'reason': 'partition'}}
        self.write()

    def test_a_shard_lists_and_runs_only_its_own_partition(self):
        self.shard()
        self.assertEqual(self.execute(), 0)
        actual = [cmd for cmd, _ in self.calls if cmd[0] == self.tools['nextest']['path']]
        self.assertEqual(len(actual), 2)
        for command in actual:
            self.assertEqual(command[3:7], ['--profile', 'ci', '--partition', 'hash:1/3'])
        make = next(cmd for cmd, _ in self.calls if cmd[0] == 'make')
        helper = next(argument for argument in make if argument.startswith('NEXTEST='))
        self.assertTrue(helper.endswith(' --profile ci --partition hash:1/3'), helper)
        self.assertEqual(self.evidence(), {('reliaburger', 'pickle::tests::bounded')})

    def test_a_shard_owes_only_the_required_cases_in_its_partition(self):
        self.shard()
        self.assertEqual(self.execute(), 0)
        expected = c.read_json(self.directory / 'expected.json')
        elsewhere = ('reliaburger', 'pickle::tests::elsewhere')
        self.assertEqual(self.m.evidence(expected, self.directory, {elsewhere}), set())
        with self.assertRaises(c.Invalid):
            self.m.evidence(expected, self.directory, {('reliaburger', 'pickle::tests::absent')})

    def test_an_unsharded_owner_still_owes_every_required_case(self):
        cases = self.discovery['rust-suites']['reliaburger']['testcases']
        cases['pickle::tests::elsewhere'] = {'ignored': False,
                                             'filter-match': {'status': 'mismatch', 'reason': 'partition'}}
        self.write()
        self.assertEqual(self.execute(), 0)
        expected = c.read_json(self.directory / 'expected.json')
        with self.assertRaises(c.Invalid):
            self.m.evidence(expected, self.directory, {('reliaburger', 'pickle::tests::elsewhere')})

    def test_payload_hash_change_refuses(self):
        self.execute()
        self.directory.joinpath('junit.xml').write_text('<testsuites/>')
        with self.assertRaises(c.Invalid):
            self.evidence()

    def archived(self):
        """A cluster owner whose job has already extracted the archive once."""
        self.context['host'] = 'linux'
        self.root.joinpath('Makefile').write_text(
            MAKEFILE + "test-cluster:\n\tRELIABURGER_CLUSTER_TESTS=1 $(NEXTEST) --run-ignored=only -E 'binary(cluster_failover)'\n")
        builder = dict(schema_version=1, commit=self.context['commit'], run_id=self.context['run_id'],
                       attempt=self.context['attempt'], host='linux', command=w.ARCHIVE_COMMAND,
                       exit_code=0, archive_sha256='1' * 64)
        origin_path = self.root / 'archive-origin.json'
        origin_path.write_text(json.dumps(builder))
        origin = dict(path='archive-origin.json', sha256=c.digest(origin_path), builder=builder)
        metadata = {}
        for name in w.ARCHIVE_METADATA:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text('synthetic extracted ' + name)
            metadata[name] = c.digest(path)
        extraction = dict(schema_version=1, context=dict(self.context), archive_sha256='1' * 64,
                          archive_origin_sha256=origin['sha256'],
                          command=w.extraction_command(self.tools['nextest']['path']), exit_code=0,
                          metadata=metadata)
        selectors, environment = w.make_selection(self.root, 'test-cluster', archived=True)
        self.entry.update(gate='cluster-tests', host='linux', owner_command=['make', 'test-cluster'],
                          selectors=selectors, environment=environment, archive_origin=origin,
                          archive_extraction=extraction)
        self.entry['inputs'].update(metadata)

    def test_an_archived_owner_lists_and_runs_the_extracted_build_without_reopening_the_archive(self):
        self.archived()
        self.assertEqual(self.execute(), 0)
        actual = [cmd for cmd, _ in self.calls if cmd[0] == self.tools['nextest']['path']]
        self.assertEqual(len(actual), 2)
        for command in actual:
            self.assertIn('--binaries-metadata', command)
            self.assertIn('--target-dir-remap', command)
            self.assertNotIn('--archive-file', command)
            self.assertNotIn('--extract-to', command)
        # No tests.tar.zst exists here: the owner never hashes or opens it.
        self.assertFalse((self.root / 'tests.tar.zst').exists())
        self.assertEqual(self.evidence(), {('reliaburger', 'pickle::tests::bounded')})

    def test_an_archived_owner_tells_make_it_reuses_a_build(self):
        # Make then leaves out the --test flags nextest refuses beside the
        # extracted build's metadata.
        self.archived()
        self.assertEqual(self.execute(), 0)
        command = next(cmd for cmd, _ in self.calls if cmd[0] == 'make')
        self.assertIn('NEXTEST_REUSES_BUILD=1', command)

    def test_an_owner_that_builds_its_own_tests_scopes_them(self):
        self.assertEqual(self.execute(), 0)
        command = next(cmd for cmd, _ in self.calls if cmd[0] == 'make')
        self.assertFalse([word for word in command if word.startswith('NEXTEST_REUSES_BUILD')])

    def test_metadata_changed_after_extraction_refuses_before_discovery(self):
        self.archived()
        (self.root / w.ARCHIVE_METADATA[0]).write_text('another build')
        self.assertNotEqual(self.execute(), 0)
        self.assertFalse(any(cmd[0] == self.tools['nextest']['path'] for cmd, _ in self.calls))

    def test_an_archived_owner_without_its_jobs_extraction_refuses(self):
        self.archived()
        del self.entry['archive_extraction']
        with self.assertRaisesRegex(c.Invalid, 'extraction'):
            self.execute()
        self.assertFalse(any(cmd[0] == 'make' for cmd, _ in self.calls))
