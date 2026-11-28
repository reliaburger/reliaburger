<!-- The two summary.md files from the 28 Nov clean macOS rerun, kept as the summariser wrote them. -->

# test-upgrade-cluster (macos-studio)

Candidate: `0d207373365faf3c18edd43b4274c0b81ea42895`

| Lane | Test | Status | Runs | Failures | 95% failure-rate bound | Note |
|---|---|---|---|---|---|---|
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::a_registry_outage_at_directive_time_does_not_pause_the_upgrade` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::cluster_rollback_returns_every_node_to_previous_version` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::paused_upgrade_can_be_aborted_or_replaced_by_a_rollback` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::relish_pushes_through_a_forward_while_nodes_fetch_from_the_cluster_address` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::rollback_to_a_version_the_nodes_lack_is_refused_before_recording_a_run` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::rolling_upgrade_walks_workers_council_then_leader` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::start_refuses_a_candidate_with_other_formats_before_recording_a_run` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::start_refuses_same_version_other_bytes_and_unrequested_downgrades` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::start_refuses_when_a_node_cannot_verify_network_upgrades` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::upgrade_failure_pauses_cluster_and_reverts_node` | pass | 37 | 0 | < 8.11% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::version_form_rolls_the_nodes_platform_build_countersigned_by_relish` | pass | 37 | 0 | < 8.11% |  |

Verdict: **PASS**. The bound is the rule of three: 0 failures in n runs means a failure rate below 3/n at 95% confidence.

# registry-new-leader (macos-studio)

Candidate: `0d207373365faf3c18edd43b4274c0b81ea42895`

| Lane | Test | Status | Runs | Failures | 95% failure-rate bound | Note |
|---|---|---|---|---|---|---|
| registry-new-leader (macos-studio) | `reliaburger::registry_recovery::new_leader_retains_registry_cleanup_until_the_killed_writer_returns` | pass | 200 | 0 | < 1.50% |  |

Verdict: **PASS**. The bound is the rule of three: 0 failures in n runs means a failure rate below 3/n at 95% confidence.
