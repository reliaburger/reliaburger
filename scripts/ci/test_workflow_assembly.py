"""Synthetic trusted-workflow plan cases; no Rust or workflow qualification."""
import copy
import importlib
import os
from pathlib import Path
import re
import tempfile
import unittest

import contracts as c

REPO = Path(__file__).resolve().parents[2]


# This independent source fixture preserves existing Make argument spelling.
MAKEFILE = '''NEXTEST_PROFILE ?= default
NEXTEST = $(CARGO) nextest run --profile $(NEXTEST_PROFILE) --no-tests=fail
test:
\t$(NEXTEST)
test-macos:
\t$(NEXTEST)
test-cluster:
\tRELIABURGER_CLUSTER_TESTS=1 $(NEXTEST) --run-ignored=only -E 'binary(cluster_failover) | binary(cluster_gossip) '
test-linux:
\t$(CARGO) test --no-run --features ebpf
\tRELIABURGER_RUNC_TESTS=1 RELIABURGER_BUN_BINARY="$(CURDIR)/target/debug/bun" $(WITH_TEST_IMAGES) $(NEXTEST) --features ebpf --run-ignored=only -E '(binary(owned_runc) | binary(test_storage)) $(LINUX_EXCLUDE)'
test-slow:
\t$(NEXTEST) $(call only_test,integration) --run-ignored=only -E 'binary(integration)'
test-rootless-runc:
\tRELIABURGER_ROOTLESS_RUNC_TESTS=1 $(NEXTEST) --features ebpf --run-ignored=only -E 'binary(owned_rootless)'
'''


class WorkflowAssembly(unittest.TestCase):
    def setUp(self):
        self.w = importlib.import_module('workflow_assembly')
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.root.joinpath('Makefile').write_text(MAKEFILE)
        self.expected = dict(commit='a' * 40, run_id='123', attempt='2')

    def tearDown(self):
        self.temp.cleanup()

    def test_portable_plan_waits_for_both_hosts_and_optimized_boundary(self):
        plan = self.w.selected_workflow(self.expected, code='true', heavy='false', macos='true')
        self.assertEqual(plan['mode'], 'portable')
        self.assertEqual(set(plan['jobs']), {'changes', 'portable', 'macos', 'contract-boundaries'})
        self.assertEqual(set(plan['gates']), {'portable-linux', 'portable-darwin', 'optimized-cron'})

    def test_full_plan_keeps_all_existing_owner_jobs_and_archive_builder(self):
        plan = self.w.selected_workflow(self.expected, code='true', heavy='true', macos='true')
        self.assertEqual(plan['mode'], 'full')
        self.assertEqual(set(plan['jobs']), {'changes', 'portable', 'macos', 'contract-boundaries', 'linux', 'build-tests', 'cluster', 'acceptance'})
        self.assertIn('oci-interruptions', plan['gates'])
        self.assertEqual(len(plan['gates']), 11)

    def test_selection_never_inferred_from_absent_artifacts(self):
        with self.assertRaises(c.Invalid):
            self.w.selected_workflow(self.expected, code='false', heavy='true', macos='true')
        with self.assertRaises(c.Invalid):
            self.w.selected_workflow(self.expected, code=True, heavy='false', macos='true')
        self.assertIsNone(self.w.selected_workflow(self.expected, code='false', heavy='false', macos='false'))

    def test_light_plan_waits_only_for_linux_and_the_optimized_boundary(self):
        plan = self.w.selected_workflow(self.expected, code='true', heavy='false', macos='false')
        self.assertEqual(plan['mode'], 'light')
        self.assertEqual(set(plan['jobs']), {'changes', 'portable', 'contract-boundaries'})
        self.assertEqual(set(plan['gates']), {'portable-linux', 'optimized-cron'})

    def test_train_full_plan_waits_for_every_heavy_owner_but_not_macos(self):
        # A full-ci pull request into a merge train: everything except the
        # portable macOS job, which the queue and the train push run.
        plan = self.w.selected_workflow(self.expected, code='true', heavy='true', macos='false')
        self.assertEqual(plan['mode'], 'train-full')
        self.assertEqual(set(plan['jobs']), {'changes', 'portable', 'contract-boundaries', 'linux',
                                             'build-tests', 'cluster', 'acceptance'})
        self.assertEqual(set(plan['gates']), set(self.w.OWNERS) - {'portable-darwin'})

    def test_an_unknown_macos_value_is_refused(self):
        for heavy in ['true', 'false']:
            for value in [None, True, '', 'yes']:
                with self.subTest(heavy=heavy, macos=value), self.assertRaises(c.Invalid):
                    self.w.selected_workflow(self.expected, code='true', heavy=heavy, macos=value)

    def test_the_portable_macos_owner_runs_its_whole_suite_in_one_partition(self):
        # One macOS job, not three shards (plan 2026-11-06, F1): each shard
        # compiled the whole suite to run a third of it.
        self.assertEqual(self.w.SHARDS, {'portable-darwin': 1})
        self.assertEqual(self.w.partition('portable-darwin', 1), 'hash:1/1')
        self.assertIsNone(self.w.partition('portable-linux', None))
        for gate, shard in [('portable-darwin', None), ('portable-darwin', 0), ('portable-darwin', 2),
                            ('portable-darwin', '1'), ('portable-linux', 1)]:
            with self.subTest(gate=gate, shard=shard), self.assertRaises(c.Invalid):
                self.w.partition(gate, shard)

    def test_a_shard_lists_and_runs_with_its_partition(self):
        self.root.joinpath('.config').mkdir()
        self.root.joinpath('.config/nextest.toml').write_text('synthetic expected config')
        manifest = {'gates': {'portable-darwin': {'command': ['make', 'test-macos'], 'hosts': ['darwin']}},
                    'contracts': [{'cases': [{'requires': ['portable-darwin'], 'sources': ['src/contract.rs']}]}]}
        entry = self.w.entry_from_make(self.root, manifest, 'portable-darwin', 'darwin', shard=1)
        self.assertEqual(entry['partition'], 'hash:1/1')
        self.assertEqual(entry['selectors'], ['--profile', 'ci', '--partition', 'hash:1/1'])
        run, listed = self.w.gates.commands(entry)
        self.assertIn('hash:1/1', run)
        self.assertIn('hash:1/1', listed)
        unsharded = self.w.entry_from_make(self.root, manifest, 'portable-darwin', 'darwin')
        self.assertNotIn('partition', unsharded)
        self.assertNotIn('--partition', unsharded['selectors'])

    def test_context_uses_actual_checkout_not_pr_head_or_late_receipt(self):
        bad = dict(self.expected, commit='PR-head')
        with self.assertRaises(c.Invalid):
            self.w.selected_workflow(bad, code='true', heavy='false', macos='true')
        plan = self.w.selected_workflow(self.expected, code='true', heavy='false', macos='true')
        self.assertEqual(plan['commit'], self.expected['commit'])

    def test_cluster_suffix_keeps_trailing_filter_space_and_reuses_the_extracted_build(self):
        selectors, environment = self.w.make_selection(self.root, 'test-cluster', archived=True)
        self.assertEqual(selectors, ['--binaries-metadata', 'target/nextest/binaries-metadata.json',
                                     '--cargo-metadata', 'target/nextest/cargo-metadata.json',
                                     '--target-dir-remap', 'target', '--workspace-remap', '.',
                                     '--profile', 'ci', '--run-ignored=only', '-E',
                                     'binary(cluster_failover) | binary(cluster_gossip) '])
        self.assertEqual(environment, {'RELIABURGER_CLUSTER_TESTS': '1'})

    def test_a_scoped_owner_builds_only_its_binary(self):
        selectors, _ = self.w.make_selection(self.root, 'test-slow')
        self.assertEqual(selectors, ['--profile', 'ci', '--test', 'integration', '--run-ignored=only',
                                     '-E', 'binary(integration)'])

    def test_a_scoped_owner_that_reuses_the_archive_names_no_build_target(self):
        # nextest refuses --test beside --binaries-metadata; Make leaves it
        # out when the owner passes NEXTEST_REUSES_BUILD=1.
        selectors, _ = self.w.make_selection(self.root, 'test-slow', archived=True)
        self.assertNotIn('--test', selectors)
        self.assertEqual(selectors[-3:], ['--run-ignored=only', '-E', 'binary(integration)'])

    def test_a_scope_naming_no_plain_binary_refuses(self):
        self.root.joinpath('Makefile').write_text('test:\n\t$(NEXTEST) $(call only_test,$(X))\n')
        with self.assertRaises(c.Invalid):
            self.w.make_selection(self.root, 'test')

    def test_an_archived_owner_never_opens_the_archive_itself(self):
        # The job extracts once; an owner that named the archive would
        # extract it again for both its discovery and its run (#1050).
        selectors, _ = self.w.make_selection(self.root, 'test-cluster', archived=True)
        for option in ('--archive-file', '--extract-to', '--extract-overwrite'):
            self.assertFalse(any(word == option or word.startswith(option + '=') for word in selectors), option)
        self.assertEqual(self.w.ARCHIVE_METADATA, ('target/nextest/binaries-metadata.json',
                                                   'target/nextest/cargo-metadata.json'))

    def test_the_job_extracts_the_archive_once_by_listing_only_its_binaries(self):
        # Listing binaries only extracts without running every test binary
        # to enumerate its tests; the owners list their own selections later.
        self.assertEqual(self.w.extraction_command('/runner/bin/cargo-nextest'), [
            '/runner/bin/cargo-nextest', 'nextest', 'list', '--archive-file', 'tests.tar.zst',
            '--extract-to', '.', '--extract-overwrite', '--workspace-remap', '.',
            '--list-type', 'binaries-only', '--message-format', 'json'])

    def test_the_temporary_directory_guard_wraps_the_run_without_changing_it(self):
        # `$(TMP_GUARD)` runs the command with a private $TMPDIR and fails
        # on leftovers (#3039). Make still runs it around the intercepted
        # NEXTEST, so the selection is the plain recipe's.
        self.root.joinpath('Makefile').write_text(
            'test-macos:\n\t$(TMP_GUARD) $(NEXTEST) --lib -E \'test(/^relish::/)\'\n')
        selectors, environment = self.w.make_selection(self.root, 'test-macos')
        self.assertEqual(selectors, ['--profile', 'ci', '--lib', '-E', 'test(/^relish::/)'])
        self.assertEqual(environment, {})

    def test_the_guard_only_wraps_the_whole_command_once(self):
        for line in ('$(TMP_GUARD) $(TMP_GUARD) $(NEXTEST) --lib',
                     '$(NEXTEST) --lib $(TMP_GUARD)',
                     'RELIABURGER_X=1 $(TMP_GUARD) $(NEXTEST) --lib'):
            with self.subTest(line=line):
                self.root.joinpath('Makefile').write_text(f'test-macos:\n\t{line}\n')
                with self.assertRaises(c.Invalid):
                    self.w.make_selection(self.root, 'test-macos')

    def test_the_real_macos_owner_still_has_a_reviewed_selection(self):
        # The portable macOS job refused the guarded recipe as an unknown
        # Make expansion until the adapter knew it (#3039).
        selectors, environment = self.w.make_selection(REPO, 'test-macos')
        self.assertEqual(selectors[:3], ['--profile', 'ci', '--lib'])
        self.assertEqual(environment, {})

    def test_the_real_linux_owner_exports_its_test_profile_to_cargo(self):
        # `make test-linux` exports CARGO_PROFILE_TEST_DEBUG=0 to everything
        # it runs, nextest included; the owner has to expect it in the
        # child's compiler context, or it refuses the run (#3039).
        self.assertEqual(self.w.make_exports(REPO, 'test-linux'), {'CARGO_PROFILE_TEST_DEBUG': '0'})
        # test-rootless-runc builds the same tests first in the same CI job,
        # so it exports the same setting (#3171).
        self.assertEqual(self.w.make_exports(REPO, 'test-rootless-runc'), {'CARGO_PROFILE_TEST_DEBUG': '0'})
        self.assertEqual(self.w.make_exports(REPO, 'test-cluster'), {})

    def test_a_goal_conditional_export_applies_only_to_its_goals(self):
        self.root.joinpath('Makefile').write_text(
            'ifneq ($(filter test-linux test-slow,$(MAKECMDGOALS)),)\n'
            'UNEXPORTED ?= /var/tmp\n'
            'CARGO_PROFILE_TEST_DEBUG ?= 0\n'
            'export CARGO_PROFILE_TEST_DEBUG\n'
            'endif\n' + MAKEFILE)
        for target in ('test-linux', 'test-slow'):
            self.assertEqual(self.w.make_exports(self.root, target), {'CARGO_PROFILE_TEST_DEBUG': '0'})
        self.assertEqual(self.w.make_exports(self.root, 'test-cluster'), {})

    def test_an_export_the_owner_cannot_read_refuses(self):
        for block in ('export CARGO_PROFILE_TEST_DEBUG\n',
                      'export CARGO_PROFILE_TEST_DEBUG = 0\n',
                      'CARGO_PROFILE_TEST_DEBUG ?= 0\nexport CARGO_PROFILE_TEST_DEBUG\nifdef X\nendif\n'):
            with self.subTest(block=block):
                self.root.joinpath('Makefile').write_text(
                    'ifneq ($(filter test-linux,$(MAKECMDGOALS)),)\n' + block + 'endif\n' + MAKEFILE)
                with self.assertRaises(c.Invalid):
                    self.w.make_exports(self.root, 'test-linux')

    def test_linux_preserves_ebpf_exclusion_and_image_environment(self):
        selectors, environment = self.w.make_selection(self.root, 'test-linux')
        self.assertEqual(selectors[-1], '(binary(owned_runc) | binary(test_storage)) & not binary(owned_runc) & not binary(owned_network)')
        self.assertIn('--features', selectors)
        self.assertEqual(environment['RELIABURGER_TEST_IMAGE_MIRROR'], '127.0.0.1:5099')
        self.assertEqual(environment['RELIABURGER_BUN_BINARY'], str(self.root.resolve() / 'target/debug/bun'))

    def test_linux_names_bun_in_the_extracted_archives_target_directory(self):
        # The Makefile names bun in cargo's target directory (#1859). The
        # job's archive is extracted with `--target-dir-remap target`, so in
        # CI that is target/ in the checkout, whatever CARGO_TARGET_DIR says.
        makefile = self.root.joinpath('Makefile')
        makefile.write_text(MAKEFILE.replace('$(CURDIR)/target/debug/bun', '$(TARGET_DIR)/debug/bun'))
        saved = os.environ.get('CARGO_TARGET_DIR')
        os.environ['CARGO_TARGET_DIR'] = '/elsewhere'
        try:
            _, environment = self.w.make_selection(self.root, 'test-linux')
        finally:
            if saved is None:
                del os.environ['CARGO_TARGET_DIR']
            else:
                os.environ['CARGO_TARGET_DIR'] = saved
        self.assertEqual(environment['RELIABURGER_BUN_BINARY'], str(self.root.resolve() / 'target/debug/bun'))

    def test_the_leftover_process_check_around_nextest_changes_no_selection(self):
        # #3017: an owner runs nextest with a TMPDIR of its own and checks
        # for processes the run left behind, as `make test` does.
        self.root.joinpath('Makefile').write_text(
            'test-cluster:\n\t$(RUN_STARTED)\n'
            "\tRELIABURGER_CLUSTER_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) --run-ignored=only "
            "-E 'binary(cluster_gossip)' || { $(LEFTOVER_CHECK); exit 1; }\n"
            '\t$(LEFTOVER_CHECK)\n')
        selectors, environment = self.w.make_selection(self.root, 'test-cluster')
        self.assertEqual(selectors, ['--profile', 'ci', '--run-ignored=only', '-E',
                                     'binary(cluster_gossip)'])
        self.assertEqual(environment, {'RELIABURGER_CLUSTER_TESTS': '1'})

    def test_half_a_leftover_process_check_refuses(self):
        for line in ("$(TMP_GUARD_RUN) $(NEXTEST) -E 'binary(a)'",
                     "$(NEXTEST) -E 'binary(a)' || { $(LEFTOVER_CHECK); exit 1; }",
                     "$(TMP_GUARD_RUN) $(TMP_GUARD_RUN) $(NEXTEST) -E 'binary(a)' || { $(LEFTOVER_CHECK); exit 1; }",
                     "$(TMP_GUARD_RUN) RELIABURGER_A=1 $(NEXTEST) -E 'binary(a)' || { $(LEFTOVER_CHECK); exit 1; }"):
            self.root.joinpath('Makefile').write_text(f'test:\n\t{line}\n')
            with self.assertRaises(c.Invalid):
                self.w.make_selection(self.root, 'test')

    def test_portable_implicit_selection_not_broadened(self):
        selectors, environment = self.w.make_selection(self.root, 'test')
        self.assertEqual(selectors, ['--profile', 'ci'])
        self.assertEqual(environment, {})
        self.assertNotIn('--ignore-default-filter', selectors)

    def test_unknown_or_multiple_invocation_shapes_refuse(self):
        with self.assertRaises(c.Invalid):
            self.w.make_selection(self.root, 'not-a-target')
        self.root.joinpath('Makefile').write_text('test:\n\t$(NEXTEST)\n\t$(NEXTEST)\n')
        with self.assertRaises(c.Invalid):
            self.w.make_selection(self.root, 'test')

    def test_unknown_make_variables_refuse_instead_of_guessing(self):
        self.root.joinpath('Makefile').write_text('test:\n\t$(NEXTEST) --features $(MYSTERY)\n')
        with self.assertRaises(c.Invalid):
            self.w.make_selection(self.root, 'test')

    def test_non_make_shell_prefix_refuses(self):
        self.root.joinpath('Makefile').write_text('test:\n\techo unsafe && $(NEXTEST)\n')
        with self.assertRaises(c.Invalid):
            self.w.make_selection(self.root, 'test')

    def test_job_aggregation_requires_completed_current_selected_jobs(self):
        plan = self.w.selected_workflow(self.expected, code='true', heavy='false', macos='true')
        needs = {name: {'result': 'success'} for name in plan['jobs']}
        self.w.job_results(plan, needs)
        for status in ['failure', 'cancelled', 'skipped', 'in_progress', '']:
            bad = copy.deepcopy(needs)
            bad['portable']['result'] = status
            with self.assertRaises(c.Invalid):
                self.w.job_results(plan, bad)
        del needs['macos']
        with self.assertRaises(c.Invalid):
            self.w.job_results(plan, needs)

    def test_portable_plan_rejects_accidental_missing_heavy_selection(self):
        plan = self.w.selected_workflow(self.expected, code='true', heavy='true', macos='true')
        needs = {name: {'result': 'success'} for name in ['changes', 'portable', 'macos', 'contract-boundaries']}
        with self.assertRaises(c.Invalid):
            self.w.job_results(plan, needs)

    def test_genuine_archive_builder_command_is_not_downloaded_metadata(self):
        self.assertEqual(self.w.ARCHIVE_COMMAND[:6], ['cargo', 'nextest', 'archive', '--locked', '--archive-file', 'tests.tar.zst'])
        self.assertEqual(self.w.ARCHIVE_COMMAND[6:], [word for name in self.w.ARCHIVED_BINARIES for word in ('--test', name)])
        self.assertEqual(self.w.OCI_BUILD_COMMAND, ['cargo', 'test', '--features', 'ebpf', '--test', 'owned_runc', '--test', 'owned_network', '--test', 'oci_crash', '--no-run', '--message-format=json'])

    def test_original_owner_commands_are_not_late_keep_metadata(self):
        self.assertEqual(self.w.OWNERS['cluster-tests'], ['make', 'test-cluster'])
        self.assertEqual(self.w.OWNERS['oci-interruptions'], ['scripts/release/qualify-oci-interruptions.sh'])
        self.assertNotIn('keep-junit.sh', str(self.w.OWNERS))

    def test_make_entry_preserves_default_filter_and_profile_for_both_operations(self):
        self.root.joinpath('.config').mkdir()
        self.root.joinpath('.config/nextest.toml').write_text('synthetic expected config')
        manifest = {'gates': {'portable-darwin': {'command': ['make', 'test-macos'], 'hosts': ['darwin']}},
                    'contracts': [{'cases': [{'requires': ['portable-darwin'], 'sources': ['src/contract.rs']}]}]}
        entry = self.w.entry_from_make(self.root, manifest, 'portable-darwin', 'darwin')
        run, listed = self.w.gates.commands(entry)
        self.assertEqual(run[3:5], listed[3:5])
        self.assertEqual(entry['selector_context'], {'profile': 'ci', 'ignored': 'default', 'default_filter': 'honor'})
        self.assertNotIn('--ignore-default-filter', run)
        self.assertNotIn('--test-threads=2', run)

    def test_a_make_owner_run_logs_every_finished_test_as_it_goes(self):
        # The ci profile prints only leaks, failures and slow tests. A step
        # killed at its limit then left four lines in execution.log and no
        # JUnit, so nothing said what had run or for how long (#3171). A
        # PASS line per test, with its time, lands in the log as it happens.
        self.root.joinpath('.config').mkdir()
        self.root.joinpath('.config/nextest.toml').write_text('synthetic expected config')
        manifest = {'gates': {'portable-darwin': {'command': ['make', 'test-macos'], 'hosts': ['darwin']}},
                    'contracts': [{'cases': [{'requires': ['portable-darwin'], 'sources': ['src/contract.rs']}]}]}
        entry = self.w.entry_from_make(self.root, manifest, 'portable-darwin', 'darwin')
        run, listed = self.w.gates.commands(entry)
        self.assertIn('--status-level=pass', run)
        self.assertNotIn('--status-level=pass', listed)

    def test_coverage_and_oci_cannot_be_replaced_by_plain_nextest_entry(self):
        for gate in ['portable-linux', 'oci-interruptions']:
            with self.assertRaises(c.Invalid):
                self.w.entry_from_make(self.root, {}, gate, 'linux')

    def test_archive_owner_cannot_invent_a_late_archive_origin(self):
        manifest = {'gates': {'cluster-tests': {'command': ['make', 'test-cluster'], 'hosts': ['linux']}},
                    'contracts': [{'cases': [{'requires': ['cluster-tests'], 'sources': ['tests/cluster_failover.rs']}]}]}
        with self.assertRaises(c.Invalid):
            self.w.entry_from_make(self.root, manifest, 'cluster-tests', 'linux')

    def archived_inputs(self):
        self.root.joinpath('.config').mkdir(exist_ok=True)
        self.root.joinpath('.config/nextest.toml').write_text('synthetic expected config')
        manifest = {'gates': {'cluster-tests': {'command': ['make', 'test-cluster'], 'hosts': ['linux']}},
                    'contracts': [{'cases': [{'requires': ['cluster-tests'], 'sources': ['tests/cluster_failover.rs']}]}]}
        builder = dict(schema_version=1, commit='a' * 40, run_id='123', attempt='2', host='linux',
                       command=self.w.ARCHIVE_COMMAND, exit_code=0, archive_sha256='1' * 64)
        origin = dict(path='archive-origin.json', sha256='2' * 64, builder=builder)
        extraction = dict(schema_version=1, context=dict(commit='a' * 40, run_id='123', attempt='2', host='linux'),
                          archive_sha256='1' * 64, archive_origin_sha256='2' * 64,
                          command=self.w.extraction_command('/runner/bin/cargo-nextest'), exit_code=0,
                          metadata={'target/nextest/binaries-metadata.json': '3' * 64,
                                    'target/nextest/cargo-metadata.json': '4' * 64})
        return manifest, origin, extraction

    def test_an_archived_owner_runs_the_metadata_its_job_extracted(self):
        manifest, origin, extraction = self.archived_inputs()
        entry = self.w.entry_from_make(self.root, manifest, 'cluster-tests', 'linux',
                                       archive_origin=origin, archive_extraction=extraction)
        self.assertEqual(entry['archive_extraction'], extraction)
        self.assertEqual(entry['selectors'][:len(self.w.ARCHIVED_SELECTORS)], self.w.ARCHIVED_SELECTORS)
        # The owner checks these before discovery: the metadata it runs is
        # the metadata extracted from the builder's archive.
        self.assertEqual(entry['inputs']['target/nextest/binaries-metadata.json'], '3' * 64)
        self.assertEqual(entry['inputs']['target/nextest/cargo-metadata.json'], '4' * 64)
        # The archive itself was hashed once, by the extraction, not per owner.
        self.assertNotIn('tests.tar.zst', entry['inputs'])

    def test_an_archived_owner_needs_an_extraction_of_its_builders_archive(self):
        manifest, origin, extraction = self.archived_inputs()
        with self.assertRaises(c.Invalid):
            self.w.entry_from_make(self.root, manifest, 'cluster-tests', 'linux', archive_origin=origin)
        with self.assertRaises(c.Invalid):
            self.w.entry_from_make(self.root, manifest, 'cluster-tests', 'linux', archive_extraction=extraction)
        other = dict(extraction, archive_sha256='9' * 64)
        with self.assertRaises(c.Invalid):
            self.w.entry_from_make(self.root, manifest, 'cluster-tests', 'linux',
                                   archive_origin=origin, archive_extraction=other)


class ArchivedBinaries(unittest.TestCase):
    """The archive holds only the test binaries its owners run (#977).

    It used to hold all 47 binaries, 3.0 GB, for owners that run 12 of them,
    and its download often ran past its 5-minute limit. Each binary name in
    an archived owner's make filter must be archived, and nothing else.
    """

    def setUp(self):
        self.w = importlib.import_module('workflow_assembly')

    @staticmethod
    def binaries(selectors):
        expression = selectors[selectors.index('-E') + 1]
        return set(re.findall(r'binary\(([a-z0-9_]+)\)', expression))

    def filtered(self, gate):
        selectors, _ = self.w.make_selection(REPO, self.w.OWNERS[gate][1], archived=True)
        return self.binaries(selectors)

    def test_the_archive_holds_exactly_the_binaries_its_owners_run(self):
        wanted = set()
        for gate in self.w.ARCHIVED_GATES:
            with self.subTest(gate=gate):
                names = self.filtered(gate)
                self.assertTrue(names, 'an archived owner must select its binaries by name')
                wanted |= names
        self.assertEqual(set(self.w.ARCHIVED_BINARIES), wanted)
        self.assertEqual(len(self.w.ARCHIVED_BINARIES), len(set(self.w.ARCHIVED_BINARIES)))

    def test_each_archived_owner_built_locally_builds_only_the_binaries_it_runs(self):
        # Run outside CI, an owner builds just its own binaries; inside CI it
        # reuses the archive and names none (nextest refuses --test there).
        for gate in self.w.ARCHIVED_GATES:
            with self.subTest(gate=gate):
                selectors, _ = self.w.make_selection(REPO, self.w.OWNERS[gate][1])
                named = {selectors[i + 1] for i, word in enumerate(selectors[:-1]) if word == '--test'}
                self.assertEqual(named, self.binaries(selectors))
                archived, _ = self.w.make_selection(REPO, self.w.OWNERS[gate][1], archived=True)
                self.assertNotIn('--test', archived)

    def test_each_archived_binary_is_an_integration_test_target(self):
        for name in self.w.ARCHIVED_BINARIES:
            with self.subTest(binary=name):
                self.assertTrue((REPO / 'tests' / f'{name}.rs').is_file()
                                or (REPO / 'tests' / name / 'main.rs').is_file())

    def test_a_binary_an_owner_runs_but_the_archive_lacks_is_detected(self):
        selectors = ['--profile', 'ci', '-E', "binary(cluster_failover) | binary(brand_new)"]
        self.assertNotIn('brand_new', self.w.ARCHIVED_BINARIES)
        self.assertIn('brand_new', self.binaries(selectors))
