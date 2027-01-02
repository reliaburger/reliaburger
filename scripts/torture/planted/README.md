# Planted bugs

Each patch here breaks one of the [thirteen promises](../../../docs/1.0.md#1-thirteen-promises-hold)
on purpose, so we can see whether our tests notice
([#3414](https://github.com/reliaburger/reliaburger/issues/3414)). They're
never applied to this tree, a branch or a release:
[`planted.py`](../planted.py) applies one in a throwaway worktree.
[docs/testing.md](../../../docs/testing.md#planted-bugs) explains how to run
one, read its verdict and add another.

`NN-` is the first promise the bug breaks. `old-ISSUE-` is a real bug, put back.

## Results

31 December 2026, at `c21e8d159`, macOS arm64, Rust 1.98.0, with
`planted.py run --all`. These are the unit and portable tests only. No soak,
cluster or power-cut run has judged a patch yet: that waits for the checker
in [#3413](https://github.com/reliaburger/reliaburger/issues/3413).

A patch is caught when one of its tests catches it. The tests and the
expected failures were written down before any patch ran, except the one
marked below. After a review we took `Noop` out of `01-answer-before-commit`
and made five patches' `Reason`s stricter, using the first run's output for
the ones that had been caught. We ran those six again on 1 January 2027; the
table has the new results.

| Patch | Promise | Named test | Result |
|---|---|---|---|
| `01-answer-before-commit` | 1, 2 | `council::node::tests::a_write_without_quorum_gives_up_at_the_write_timeout` | **missed** [1] |
| | | `council::node::tests::partition_majority_continues_minority_cannot_write` | missed [1] |
| `03-moved-file-not-flushed` | 3 | `moves::volume::tests::a_crash_at_any_step_leaves_one_home` | **missed** [2] |
| `03-raft-append-not-flushed` | 1, 3 | `council::durable_log::tests::durable_log_round_trips_across_reopen` | missed [2] |
| | | `council::durable_log::tests::store_reopens_after_a_power_cut_while_redb_grew_the_file` (added after the first run) | caught |
| `04-expired-lease-ignored` | 4 | `moves::writer_lease::tests::the_owner_stops_ten_seconds_early_and_kills_five_seconds_early` | caught |
| | | `moves::lease_model_tests::a_zombie_home_stops_itself_before_the_standby_starts` | missed [3] |
| `05-rollout-skips-health-check` | 5 | `bun::agent::tests::rolling_redeploy_rolls_back_when_the_probe_fails` | caught |
| `07-leader-gives-up-after-one-miss` | 7 | `council::node::tests::settled_leader_confirms_after_its_quorum_misses_a_heartbeat_round` | caught |
| `07-lost-report-never-resent` | 7 | `reporting_tree::reporting_tree_failover` | missed [4] |
| | | `reporting::worker::tests::reports_resume_within_an_interval_after_a_cut_heals` | caught [4] |
| `08-unknown-outcome-retried` | 8 | `meat::job::tests::loss_of_an_ordinary_owner_requires_acknowledged_replay` | caught |
| `09-agent-keeps-its-role` | 9 | `bun::api::proposal_tests::agents_never_mutate_or_approve_and_nobody_approves_their_own` | caught |
| `09-volume-removal-skips-scope` | 9 | `bun::api::tests::a_volume_removal_needs_a_deployer_in_the_volumes_namespace` | caught |
| `10-council-backup-drops-permissions` | 10 | `council::backup::tests::round_trips_a_real_desired_state` | **missed** [5] |
| `10-empty-files-not-archived` | 10 | `bun::snapshot_worker::tests::an_exported_archive_restores_to_the_snapshot_files` | **missed** [6] |
| | | `grill::archive::tree::tests::modes_of_files_directories_and_the_root_come_back` | missed [6] |
| `11-ready-before-rolled-out` | 11 | `relish::apply_wait::tests::an_update_is_not_ready_while_the_old_version_still_serves` | caught |
| `13-namespace-uses-cluster-key` | 13 | `sesame::types::tests::a_namespace_with_its_own_key_never_falls_back_to_the_cluster_key` | caught |
| | | `sesame::secret::tests::namespace_identities_follow_the_namespaces_own_keys` | caught |
| `old-1024-store-panics-after-power-cut` | 3, 7 | `council::durable_log::tests::store_open_errors_rather_than_panics_on_a_file_shorter_than_its_layout` | caught |
| `old-3081-rollout-trusts-stale-report` | 5, 11 | `cluster::rollout::tests::a_carried_step_waits_for_reports_sent_after_it_was_carried` | caught |
| `old-3341-second-failover-never-starts` | 4, 7 | `moves::view_tests::a_target_hears_only_the_latest_move_of_a_replica_placed_on_it_again` | caught |
| | | `cluster::move_guard::tests::a_failover_copy_takes_its_size_only_from_a_pass_that_carries_the_spec` | caught |

Issues for the gaps: [#3438](https://github.com/reliaburger/reliaburger/issues/3438) (notes 1, 3
and 6), [#3437](https://github.com/reliaburger/reliaburger/issues/3437) (note 2),
[#3436](https://github.com/reliaburger/reliaburger/issues/3436) (note 4) and
[#3435](https://github.com/reliaburger/reliaburger/issues/3435) (note 5).

Why each miss was missed (note 4 is a test that misses what another catches):

1. The bug answers early for an app or config change. The first test writes only
   a `Noop`, and the second never asks the smaller side to accept a write,
   despite its name. The missing test: a leader that has lost its quorum is
   asked to write an `AppSpec`, or a `ConfigSet`, and must answer
   `WriteTimedOut`, never `Ok`. The patch first included `Noop` too, and that
   version was caught. We took it out because no promise is about a `Noop`: it
   was there only to suit the test.
2. The test drops the process, not the power, so the kernel still holds the
   unflushed bytes. A power cut would show it. No power-cut script
   moves a volume.
3. The model asks `WriterLease::allows`, but the real owner decides with
   `OwnerLease::verdict`, which the model never calls.
4. The test loses no report. It removes a council member, and that gives
   every worker a new address, which hides the bug.
   The second test came later, with #3374's early reports, and catches it. We
   ran it on 1 January 2027 with the bug fitted to the new code. Its `Reason`
   was corrected after that run: the test says "the node went silent", one
   step before the message we had expected.
5. The test seals a state it made itself. `backup_tick`, which picks what goes
   into a real backup, isn't called by any test. The council-loss test in
   `tests/council_disaster_recovery.rs` seals its own state too, and the
   clean-restore drill's cluster has no `[permission]` block to lose.
6. Neither fixture has an empty file, so this is a gap in the portable tests
   only. The clean-restore drill (`qualify-clean-restore.sh`) should catch it:
   its `cr-files` volume has an empty `/data/.written`, and the drill compares
   the whole tree before and after. That's from reading it; it hasn't run with
   the bug in.

**Does anything else notice the misses?** We ran the whole portable suite
(`--lib --test suite`) with them in. The gated suites and the other binaries in
`tests/` weren't run.

- `01-answer-before-commit`, on its own: 23 other tests fail. They write, then
  read straight back or build on the write, and the change isn't there yet. So
  the suite would notice this bug on a healthy council. None of the failures
  shows a leader without a quorum saying yes, which is the promise, and a bug
  that waited for its own disk but not for a majority could pass them all.
- The other five, together: one test fails,
  `store_reopens_after_a_power_cut_while_redb_grew_the_file`. It sees the
  unflushed Raft append, because it copies the store's file while the store is
  open. So that was a miss of our prediction, not of the suite, and the test is
  now in the patch's header. The other four pass everything.

## What isn't covered yet

- **Promises 6 and 12** (upgrades that keep apps running, and formats that
  last through 1.x) need the format migration in
  [#3411](https://github.com/reliaburger/reliaburger/issues/3411), which
  isn't built. Planned: drop a field in the migration, activate the new format
  with one old node left, and write the new format before activation.
- **Promise 13** is covered for a namespace that opted in with
  `secret_key = true`. Until
  [#3409](https://github.com/reliaburger/reliaburger/issues/3409) makes that
  the default, a namespace without a key of its own uses the cluster's by
  design, so there's no bug to plant there.
