<!-- v02-loops-summary.md from the 28 Nov local run, kept as the summariser wrote it. -->

# V02 loop lanes

Candidate: `0d207373365faf3c18edd43b4274c0b81ea42895`

| Lane | Test | Status | Runs | Failures | 95% failure-rate bound | Note |
|---|---|---|---|---|---|---|
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_context_whose_first_node_is_down_reaches_the_cluster_through_the_next` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_controller_fails_a_templated_database_pair_over_when_its_node_dies` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_follower_that_has_not_applied_a_proposal_passes_each_decision_to_the_leader` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_leader_killed_during_an_apply_under_policy_leaves_the_policy_enforced` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_lease_history_through_a_leader_kill_is_linearizable` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_lease_history_through_a_leader_partition_is_linearizable` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_proposal_applied_before_a_leader_change_is_undone_on_the_new_leader` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::a_voter_that_shut_down_cleanly_stays_listed_as_left` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::an_admin_removes_a_policy_that_denies_everything_through_any_node` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::an_agent_lease_survives_a_leader_change_and_the_new_leader_expires_it` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::decommissioned_worker_releases_cleanup_and_stays_retired_after_leader_change` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::eight_plus_node_cluster_reconciles_and_reports_through_leader_failover` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::invalid_ingress_on_one_app_leaves_discovery_working_cluster_wide` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::lease_retirement_waits_for_paused_worker_across_leader_change` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::one_replica_rollout_keeps_a_healthy_backend_on_every_node` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::service_on_one_node_resolves_and_survives_leader_change_from_another` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::the_dashboard_clears_a_fault_another_node_holds` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::the_dashboard_decides_a_proposal_on_the_leader_only` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::the_platform_policies_hold_through_apply_gitops_and_a_leader_kill` | pass | 20 | 0 | < 15.00% |  |
| cluster_failover (linux-arm64-lima) | `reliaburger::cluster_failover::workers_outside_raft_keep_the_leader_after_many_elections` | pass | 20 | 0 | < 15.00% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::disk_pressure_advertised_over_gossip_drives_resignation` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::full_council_loss_recovers_from_backup` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::leadership_moves_off_the_leader_every_time_under_write_load` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::old_voters_returning_after_recovery_cannot_form_a_quorum` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::pressured_leader_resigns_and_leadership_moves` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::recovered_council_regrows_onto_a_fresh_node` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::recovering_two_survivors_independently_fences_one` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::slow_gossip_restart_never_acknowledges_on_the_old_epoch` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::stop_waits_for_a_lingering_task_to_release_the_raft_store` | pass | 106 | 0 | < 2.83% |  |
| council_disaster_recovery (linux-arm64-lima) | `reliaburger::council_disaster_recovery::trigger_elect_advances_the_term_and_leadership_settles` | pass | 106 | 0 | < 2.83% |  |
| export-lock-checkpoint (linux-arm64-lima) | `reliaburger::suite::log_export::active_export_lock_refuses_another_writer_without_uploading` | pass | 200 | 0 | < 1.50% |  |
| export-lock-checkpoint (linux-arm64-lima) | `reliaburger::suite::log_export::export_persists_and_reloads_the_authoritative_checkpoint` | pass | 200 | 0 | < 1.50% |  |
| registry-lease-expiry (linux-arm64-lima) | `reliaburger::registry_recovery::expired_registry_lease_recovers_after_bun_sigkill_and_preserves_shared_content` | pass | 200 | 0 | < 1.50% |  |
| registry-new-leader (linux-arm64-lima) | `reliaburger::registry_recovery::new_leader_retains_registry_cleanup_until_the_killed_writer_returns` | pass | 200 | 0 | < 1.50% |  |
| test-storage-owner-death (linux-arm64-lima) | `reliaburger::test_storage::lease_loop_storage_survives_owner_process_death` | pass | 200 | 0 | < 1.50% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::a_registry_outage_at_directive_time_does_not_pause_the_upgrade` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::cluster_rollback_returns_every_node_to_previous_version` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::paused_upgrade_can_be_aborted_or_replaced_by_a_rollback` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::relish_pushes_through_a_forward_while_nodes_fetch_from_the_cluster_address` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::rollback_to_a_version_the_nodes_lack_is_refused_before_recording_a_run` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::rolling_upgrade_walks_workers_council_then_leader` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::start_refuses_a_candidate_with_other_formats_before_recording_a_run` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::start_refuses_same_version_other_bytes_and_unrequested_downgrades` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::start_refuses_when_a_node_cannot_verify_network_upgrades` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::upgrade_failure_pauses_cluster_and_reverts_node` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-cluster (linux-arm64-lima) | `reliaburger::self_upgrade_cluster::version_form_rolls_the_nodes_platform_build_countersigned_by_relish` | pass | 43 | 0 | < 6.98% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::an_upgrade_that_fails_before_config_load_reverts_by_itself` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::failed_upgrade_triggers_automatic_rollback` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::isolated_replacement_reverts_without_restarting_its_workload` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::same_version_upgrade_never_swaps_silently` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::single_node_rollback_reverts_to_previous_version` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::single_node_upgrade_adopts_an_app_that_uses_a_secret_provider` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::single_node_upgrade_preserves_running_containers` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::upgrade_rejects_bad_external_signature` | pass | 134 | 0 | < 2.24% |  |
| test-upgrade-node (linux-arm64-lima) | `reliaburger::self_upgrade::version_retention_gc_keeps_last_three` | pass | 134 | 0 | < 2.24% |  |
| export-lock-checkpoint (macos-studio) | `reliaburger::suite::log_export::active_export_lock_refuses_another_writer_without_uploading` | pass | 200 | 0 | < 1.50% |  |
| export-lock-checkpoint (macos-studio) | `reliaburger::suite::log_export::export_persists_and_reloads_the_authoritative_checkpoint` | pass | 200 | 0 | < 1.50% |  |
| registry-lease-expiry (macos-studio) | `reliaburger::registry_recovery::expired_registry_lease_recovers_after_bun_sigkill_and_preserves_shared_content` | pass | 200 | 0 | < 1.50% |  |
| registry-new-leader (macos-studio) | `reliaburger::registry_recovery::new_leader_retains_registry_cleanup_until_the_killed_writer_returns` | fail | 200 | 3 | FAILED (3/200) | 3 of 200 runs failed |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::a_registry_outage_at_directive_time_does_not_pause_the_upgrade` | fail | 35 | 1 | FAILED (1/35) | 1 of 35 runs failed |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::cluster_rollback_returns_every_node_to_previous_version` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::paused_upgrade_can_be_aborted_or_replaced_by_a_rollback` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::relish_pushes_through_a_forward_while_nodes_fetch_from_the_cluster_address` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::rollback_to_a_version_the_nodes_lack_is_refused_before_recording_a_run` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::rolling_upgrade_walks_workers_council_then_leader` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::start_refuses_a_candidate_with_other_formats_before_recording_a_run` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::start_refuses_same_version_other_bytes_and_unrequested_downgrades` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::start_refuses_when_a_node_cannot_verify_network_upgrades` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::upgrade_failure_pauses_cluster_and_reverts_node` | pass | 35 | 0 | < 8.57% |  |
| test-upgrade-cluster (macos-studio) | `reliaburger::self_upgrade_cluster::version_form_rolls_the_nodes_platform_build_countersigned_by_relish` | fail | 35 | 1 | FAILED (1/35) | 1 of 35 runs failed |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::an_upgrade_that_fails_before_config_load_reverts_by_itself` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::failed_upgrade_triggers_automatic_rollback` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::isolated_replacement_reverts_without_restarting_its_workload` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::same_version_upgrade_never_swaps_silently` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::single_node_rollback_reverts_to_previous_version` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::single_node_upgrade_adopts_an_app_that_uses_a_secret_provider` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::single_node_upgrade_preserves_running_containers` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::upgrade_rejects_bad_external_signature` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-node (macos-studio) | `reliaburger::self_upgrade::version_retention_gc_keeps_last_three` | pass | 97 | 0 | < 3.09% |  |
| test-upgrade-cluster (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |
| test-upgrade-node (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |
| council_disaster_recovery (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |
| cluster_failover (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |
| registry-lease-expiry (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |
| registry-new-leader (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |
| export-lock-checkpoint (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |
| test-storage-owner-death (linux-x86-64) | (lane skipped) | skip | 0 | 0 | no runs | skipped by the manifest: the Studio has no x86-64 host; v02-loops.yml's ubuntu-latest lane runs it |

Verdict: **FAIL**. 8 lanes skipped by the manifest. The bound is the rule of three: 0 failures in n runs means a failure rate below 3/n at 95% confidence.
