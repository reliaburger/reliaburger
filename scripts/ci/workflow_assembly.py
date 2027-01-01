"""Build trusted workflow selections and source-derived Make selectors.

Workflow inputs supply checkout and job context before a producer runs.
Artifact self-description cannot choose its own required gates or selectors.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import shlex

# Evidence guards include ignored source files; imports must not dirty them.
import sys
import os
sys.dont_write_bytecode = True
os.environ['PYTHONDONTWRITEBYTECODE'] = '1'

import contracts as c
import gates


OWNERS = {
    'portable-linux': ['make', 'coverage'],
    'portable-darwin': ['make', 'test-macos'],
    'optimized-cron': ['make', 'test-contract-boundaries'],
    'rootless-linux': ['make', 'test-rootless-runc'],
    'linux-root-storage': ['make', 'test-linux'],
    'oci-interruptions': ['scripts/release/qualify-oci-interruptions.sh'],
    'cluster-tests': ['make', 'test-cluster'],
    'slow-tests': ['make', 'test-slow'],
    'upgrade-node': ['make', 'test-upgrade-node'],
    'upgrade-cluster': ['make', 'test-upgrade-cluster'],
    'standard-clients': ['make', 'test-standard-clients'],
}
# The integration test binaries the archived owners run: every `binary(...)`
# in their make targets' filters. Archiving all 47 binaries made a 3.0 GB
# archive whose download often ran past its limit (#977). Cargo still builds
# bun, relish and testapp for these tests' `CARGO_BIN_EXE_*`, and nextest
# archives them with the test binaries.
ARCHIVED_BINARIES = (
    'cluster_failover', 'cluster_gossip', 'council_self_healing', 'council_disaster_recovery',
    'placement', 'cluster_task_arrays', 'registry_durability', 'seatless_node', 'demos',
    'integration', 'self_upgrade', 'self_upgrade_cluster', 'suite',
)
ARCHIVE_COMMAND = (['cargo', 'nextest', 'archive', '--locked', '--archive-file', 'tests.tar.zst']
                   + [word for name in ARCHIVED_BINARIES for word in ('--test', name)])
# The owners that run from the build-tests job's nextest archive.
ARCHIVED_GATES = ('cluster-tests', 'slow-tests', 'upgrade-node', 'upgrade-cluster', 'standard-clients')
# Each consumer job extracts the archive once into its checkout. Listing only
# the binaries extracts without running every test binary to list its tests.
EXTRACTION_ARGUMENTS = [
    'list', '--archive-file', 'tests.tar.zst', '--extract-to', '.', '--extract-overwrite',
    '--workspace-remap', '.', '--list-type', 'binaries-only', '--message-format', 'json',
]
# What the extraction leaves behind that names the build: the test binaries
# and their paths, and the workspace's cargo metadata.
ARCHIVE_METADATA = ('target/nextest/binaries-metadata.json', 'target/nextest/cargo-metadata.json')
# Every archived owner then reuses that one extracted build, nextest's own
# build-reuse flags, instead of extracting the archive again (#1050).
ARCHIVED_SELECTORS = [
    '--binaries-metadata', ARCHIVE_METADATA[0], '--cargo-metadata', ARCHIVE_METADATA[1],
    '--target-dir-remap', 'target', '--workspace-remap', '.', '--profile', 'ci',
]
OCI_BUILD_COMMAND = [
    'cargo', 'test', '--features', 'ebpf', '--test', 'owned_runc',
    '--test', 'owned_network', '--test', 'oci_crash',
    '--no-run', '--message-format=json',
]
OCI_SELECTORS = [
    '--ignored', '--skip', 'normal_rootless_bun', '--skip',
    'actual_host_reboot', '--skip', 'actual_bun_kernel_discovery_host_reboot',
]
LINUX_EXCLUDE = '& not binary(owned_runc) & not binary(owned_network)'
PORTABLE_GATES = ['portable-linux', 'portable-darwin', 'optimized-cron']
HEAVY_GATES = [name for name in OWNERS if name not in PORTABLE_GATES]
# Merge-train pull requests wait for these alone; see selected_workflow.
LIGHT_GATES = ['portable-linux', 'optimized-cron']
# Owners run by nextest hash partition, and how many jobs share each one.
# Portable macOS is one job, one partition (hash:1/1) that is the whole suite:
# three shards each spent 17-40 minutes compiling the same suite to test for
# about 3, and took three of the five macOS runners the organisation's plan
# allows (docs/plans/2026-11-06-plan-faster-feedback.md, F1). The merge in
# workflow_adapter.py still proves the one job ran every listed test.
SHARDS = {'portable-darwin': 1}


def selected_workflow(expected, *, code, heavy, macos):
    """Compute required jobs from trusted changes-job outputs, never artifacts.

    `full` runs every owner, `portable` both portable hosts and the optimized
    boundaries, and `light` only portable Linux and the optimized boundaries.
    `train-full` runs every owner except portable macOS: a code pull
    request into main that doesn't touch macOS code (#1443), one into a
    train labelled full-ci but not macos (December 2026), and every
    merge-queue group with code (24 November 2026). Pushes and the nightly still run them.
    """
    c.fields(expected, ('commit', 'run_id', 'attempt'))
    c.require(re.fullmatch('[0-9a-f]{40}', expected['commit']) is not None,
              'actual checkout SHA required')
    for field in ('run_id', 'attempt'):
        c.require(isinstance(expected[field], str) and expected[field].isdigit()
                  and int(expected[field]) > 0, 'current workflow identity required')
    c.require(all(value in ('true', 'false') for value in (code, heavy, macos)),
              'trusted literal changes-job outputs required')
    c.require(code == 'true' or heavy == 'false', 'heavy work requires code selection')
    if code == 'false':
        return None
    if heavy == 'true' and macos == 'false':
        return dict(schema_version=1, **expected, mode='train-full',
                    jobs=['changes', 'portable', 'contract-boundaries', 'linux', 'build-tests', 'cluster',
                          'acceptance'],
                    gates=LIGHT_GATES + HEAVY_GATES)
    if macos == 'false':
        return dict(schema_version=1, **expected, mode='light',
                    jobs=['changes', 'portable', 'contract-boundaries'], gates=LIGHT_GATES[:])
    full = heavy == 'true'
    jobs = ['changes', 'portable', 'macos', 'contract-boundaries']
    if full:
        jobs += ['linux', 'build-tests', 'cluster', 'acceptance']
    return dict(schema_version=1, **expected, mode='full' if full else 'portable',
                jobs=jobs, gates=PORTABLE_GATES + (HEAVY_GATES if full else []))


def extraction_command(nextest):
    """The one archive extraction of a consumer job, run by the observed nextest."""
    return [nextest, 'nextest'] + EXTRACTION_ARGUMENTS


def partition(gate, shard):
    """The nextest partition one shard of a split owner lists and runs.

    Hash partitions keep each test in the same shard whatever else is added,
    so a failure reproduces locally with the same `--partition`.
    """
    if gate not in SHARDS:
        c.require(shard is None, 'owner is not split into shards')
        return None
    c.require(type(shard) is int and 1 <= shard <= SHARDS[gate], 'unknown owner shard')
    return f'hash:{shard}/{SHARDS[gate]}'


def job_results(selection, needs):
    """Check workflow-provided job conclusions after every selected owner ended."""
    c.require(isinstance(needs, dict), 'trusted workflow needs object required')
    for name in selection['jobs']:
        c.require(name in needs and isinstance(needs[name], dict),
                  f'missing selected owner job: {name}')
        c.require(needs[name].get('result') == 'success',
                  f'selected owner job did not complete successfully: {name}')


# The leak guard and leftover-process check around an owner's nextest line
# (#3039, #3017).
TMP_GUARD_RUN = '$(TMP_GUARD_RUN) '
LEFTOVER_ON_FAILURE = ' || { $(LEFTOVER_CHECK); exit 1; }'


def recipe(text, target):
    """Read one literal existing Make recipe without evaluating shell or Make."""
    lines = text.splitlines()
    starts = [i for i, line in enumerate(lines)
              if re.match(re.escape(target) + r':(?:\s|$)', line)]
    c.require(len(starts) == 1, 'missing or duplicate Make owner target')
    result = []
    for line in lines[starts[0] + 1:]:
        if line.startswith('\t'):
            result.append(line[1:])
        elif line.strip() and not line.startswith('#'):
            break
    return result


GOAL_BLOCK = re.compile(r'ifneq \(\$\(filter ([a-z0-9 -]+),\$\(MAKECMDGOALS\)\),\)')


def make_exports(root, target):
    """Return the variables Make exports to every recipe line of `target`.

    `make test-linux` exports CARGO_PROFILE_TEST_DEBUG=0 from a block that
    applies only when it's a goal, so nextest, and the owner's child, see it
    in their environment (#3039). Only that shape is read: a literal
    `NAME ?= value` and `export NAME` inside `ifneq ($(filter GOALS,
    $(MAKECMDGOALS)),)`. Anything else in such a block, or an export this
    can't give a value for, refuses for review rather than guessing.
    """
    lines = Path(root).resolve().joinpath('Makefile').read_text().splitlines()
    result = {}
    index = 0
    while index < len(lines):
        match = GOAL_BLOCK.fullmatch(lines[index].strip())
        index += 1
        if match is None:
            continue
        defaults, exported = {}, []
        while index < len(lines) and lines[index].strip() != 'endif':
            line = lines[index].strip()
            index += 1
            if not line or line.startswith('#'):
                continue
            default = re.fullmatch(r'([A-Z][A-Z0-9_]*) \?= ([^$]*)', line)
            export = re.fullmatch(r'export ([A-Z][A-Z0-9_]*)', line)
            c.require(default is not None or export is not None,
                      'unreviewed Make line in a goal block: ' + line)
            if default is not None:
                defaults[default[1]] = default[2].strip()
            else:
                exported.append(export[1])
        c.require(index < len(lines), 'unterminated Make goal block')
        index += 1
        if target not in match[1].split():
            continue
        for name in exported:
            c.require(name in defaults, 'Make exports a variable without a literal default: ' + name)
            result[name] = defaults[name]
    return result


def make_selection(root, target, *, archived=False, partition=None):
    """Share the existing recipe suffix for discovery and run.

    Actual Make still owns prerequisite builds and image mirror lifetime. The
    producer must intercept its one NEXTEST invocation, not execute this derived
    selection instead of Make. Unknown expansion shapes refuse for root review.
    """
    root = Path(root).resolve()
    lines = recipe(root.joinpath('Makefile').read_text(), target)
    nextest = [line for line in lines if '$(NEXTEST)' in line]
    c.require(len(nextest) == 1, 'owner must invoke NEXTEST exactly once')
    prefix, suffix = nextest[0].split('$(NEXTEST)', 1)
    c.require('$(NEXTEST)' not in suffix, 'multiple nextest invocations')
    # The owner runs nextest under the leak guard, with a TMPDIR of its own
    # that must be empty at the end (#3039), and, if it fails, checks for
    # processes the run left behind before failing (#3017). Neither changes
    # the selection; only the two together are the known shape. The guard
    # comes once, after the environment assignments, since it runs its
    # arguments as a command: right before nextest or the image mirror.
    guarded = TMP_GUARD_RUN in prefix
    wrapped = (guarded, suffix.endswith(LEFTOVER_ON_FAILURE))
    c.require(wrapped[0] == wrapped[1], 'partial leftover-process wrapper requires review')
    if all(wrapped):
        c.require(prefix.count(TMP_GUARD_RUN) == 1
                  and (prefix.endswith(TMP_GUARD_RUN)
                       or prefix.endswith(TMP_GUARD_RUN + '$(WITH_TEST_IMAGES) ')),
                  'the leak guard must come once, right before the command it runs')
        prefix = prefix.replace(TMP_GUARD_RUN, '', 1)
        suffix = suffix.removesuffix(LEFTOVER_ON_FAILURE)

    # `$(TMP_GUARD)` (scripts/ci/tmp_leaks.py) runs the whole command with a
    # private $TMPDIR and fails on leftovers (#3039). It changes no test
    # selection or environment the plan audits, so it's approved only as
    # the line's first word, once, and dropped like the image mirror.
    if '$(TMP_GUARD)' in prefix + suffix:
        c.require(prefix.startswith('$(TMP_GUARD) ') and (prefix + suffix).count('$(TMP_GUARD)') == 1,
                  'the temporary directory guard must wrap the whole command once')
        prefix = prefix[len('$(TMP_GUARD) '):]
    mirror = '$(WITH_TEST_IMAGES)' in prefix
    c.require(prefix.count('$(WITH_TEST_IMAGES)') <= 1, 'duplicate image mirror')
    # The job extracts its archive with `--target-dir-remap target`, so in CI
    # cargo's target directory is target/ in the checkout (#1859).
    prefix = (prefix.replace('$(WITH_TEST_IMAGES)', '').replace('$(CURDIR)', str(root))
              .replace('$(TARGET_DIR)', str(root / 'target')))
    suffix = suffix.replace('$(LINUX_EXCLUDE)', LINUX_EXCLUDE if target == 'test-linux' else '')
    # $(call only_test,NAME) builds only that test binary. An archived owner
    # passes NEXTEST_REUSES_BUILD=1, and Make leaves the flag out: nextest
    # refuses --test beside --binaries-metadata.
    suffix = re.sub(r'\$\(call only_test,([a-z0-9_]+)\)',
                    lambda match: '' if archived else '--test ' + match.group(1), suffix)
    c.require('$' not in prefix + suffix, 'unknown Make expansion requires review')
    environment = {}
    for token in shlex.split(prefix):
        name, separator, value = token.partition('=')
        c.require(separator and re.fullmatch(r'RELIABURGER_[A-Z0-9_]+', name),
                  'unapproved owner shell prefix')
        c.require(name not in environment, 'duplicate environment prefix')
        environment[name] = value
    if mirror:
        c.require(target == 'test-linux', 'unknown image mirror owner')
        environment['RELIABURGER_TEST_IMAGE_MIRROR'] = '127.0.0.1:5099'
    selectors = (ARCHIVED_SELECTORS[:] if archived else ['--profile', 'ci']) + shlex.split(suffix)
    if partition is not None:
        # Right after the helper's own prefix, before the recipe's suffix.
        count = len(ARCHIVED_SELECTORS) if archived else 2
        selectors[count:count] = ['--partition', partition]
    c.require('--' not in selectors, 'extra test runner arguments require review')
    return selectors, environment


def entry_from_make(root, manifest, gate, host, *, archive_origin=None, archive_extraction=None, shard=None):
    """Build ordinary nextest selectors from the current committed owner recipe.

    This is a plan, not execution. Original Make must still run once around the
    intercepting producer; do not lose its prerequisites or mirror lifetime.
    Coverage and OCI require their distinct owner producers.
    """
    c.require(gate in OWNERS and gate not in ('portable-linux', 'oci-interruptions'),
              'gate requires its own audited owner producer')
    owner = OWNERS[gate]
    c.require(gate in manifest['gates'] and manifest['gates'][gate]['command'] == owner
              and host in manifest['gates'][gate]['hosts'], 'wrong manifest owner or host')
    archived = gate in ARCHIVED_GATES
    c.require(archived == (archive_origin is not None), 'archived owner needs trusted builder outputs')
    c.require(archived == (archive_extraction is not None), "archived owner needs its job's archive extraction")
    split = partition(gate, shard) if shard is not None else None
    selectors, environment = make_selection(root, owner[1], archived=archived, partition=split)
    source_files = sorted({source for family in manifest['contracts'] for case in family['cases']
                           if gate in case['requires'] for source in case['sources']})
    c.require(bool(source_files), 'empty concrete owner source inventory')
    config = 'tests/contracts/cron/nextest.toml' if gate == 'optimized-cron' else '.config/nextest.toml'
    inputs = {config: c.digest(Path(root) / config)}
    if gate == 'optimized-cron':
        for name in ('Cargo.toml', 'Cargo.lock', 'tests/contracts/cron/Cargo.toml', 'tests/contracts/cron/Cargo.lock'):
            inputs[name] = c.digest(Path(root) / name)
    entry = dict(gate=gate, host=host, owner_command=owner, selectors=selectors,
                 run_options=['--no-tests=fail', '--retries=0', '--status-level=pass'], environment=environment,
                 inputs=inputs, source_files=source_files,
                 junit_source=('tests/contracts/cron/' if gate == 'optimized-cron' else '') + 'target/nextest/ci/junit.xml',
                 selector_context=dict(profile='ci', ignored='only' if '--run-ignored=only' in selectors else 'default',
                                       default_filter='honor'))
    if split is not None:
        entry['partition'] = split
    if archived:
        c.require(archive_origin['builder']['command'] == ARCHIVE_COMMAND,
                  'wrong trusted actual archive builder command')
        c.require(archive_extraction['archive_sha256'] == archive_origin['builder']['archive_sha256'],
                  "archive extraction is not of the builder's archive")
        entry['archive_origin'] = archive_origin
        entry['archive_extraction'] = archive_extraction
        # The job hashed the archive once before extracting it. Each owner
        # checks only the small metadata files its discovery and run read.
        inputs.update(archive_extraction['metadata'])
    gates.commands(entry)
    return entry


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('commit', 'run-id', 'attempt', 'code', 'heavy', 'macos', 'output'):
        parser.add_argument('--' + name, required=True)
    args = parser.parse_args(argv)
    plan = selected_workflow(dict(commit=args.commit, run_id=args.run_id, attempt=args.attempt),
                             code=args.code, heavy=args.heavy, macos=args.macos)
    c.require(plan is not None, 'no code selected; no qualification plan generated')
    Path(args.output).write_text(json.dumps(plan, indent=2) + '\n')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
