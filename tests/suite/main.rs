//! The portable integration suite, compiled as one test binary.
//!
//! Every file directly under `tests/` is its own crate, and each one links
//! the whole `reliaburger` library. Dozens of small binaries meant dozens of
//! links and gigabytes of debug executables, so the small, ungated files live
//! here as modules of a single binary instead. A test's nextest name is
//! `<module>::<test>`.
//!
//! Gated, heavy or process-sensitive suites stay as separate binaries under
//! `tests/`; see `docs/design/test-harness.md`.

#[path = "../support/bun_process.rs"]
mod bun_process;
#[path = "../support/cluster.rs"]
mod cluster_support;
// Keeps a spawned `relish` away from the developer's cluster (#2290).
#[path = "../support/isolated_relish.rs"]
mod isolated_relish;
#[path = "../support/process_scratch.rs"]
mod process_scratch;
// `bun_process` includes `first_launch.rs` itself; one copy keeps one set of
// launched paths.
use bun_process::first_launch;
// Teardown of what a test started under its root (#800, #3017).
use bun_process::root_processes;
// `cluster.rs` already includes the task harness; loading the file a second
// time would compile two distinct `TestTasks` types.
use cluster_support::task_harness;
// Hollow nodes for the fleet harness; `tests/hollow_nodes.rs` runs fleets.
#[path = "../support/hollow.rs"]
mod hollow;
// The reboot lane's comparison, which only a rebootable VM runs (#3200); its
// own tests run here.
#[path = "../support/discovery_obligations.rs"]
mod discovery_obligations;
// Seeds whole-pass admission entries the way a planner commits them.
mod admission_fixture;
// Judges what requests wrote, apart from the leader loop's cron clock (#1331).
mod raft_writes;

mod agent_cluster;
mod agent_docs;
mod api_tls;
mod api_tokens;
mod app_metrics;
mod bare_metal;
mod batch;
mod bun_auth_startup;
mod bun_startup_exit;
mod bun_teardown;
mod ca_trust_rotation;
mod cloud_init;
mod cluster_export;
mod cluster_fixtures;
mod compatibility;
mod container_runtime_required;
mod context_endpoints;
mod controller_example;
mod council_persistence;
mod council_snapshot_install;
mod council_tcp;
mod declarative_resources;
mod dependency_audit;
mod dev_robustness;
mod dns;
mod doc_snippets;
mod documented_manifests;
mod drain_timeline;
mod endpoint_withdrawal;
mod error_chains;
mod exec_attach;
mod fixture_scripts;
mod gallery;
mod gitops;
mod hollow_grill;
mod ingress;
mod ingress_certificates;
mod ingress_connection_lifetime;
mod ingress_file_reload;
mod ingress_route_tls;
mod ingress_sessions;
mod ingress_streaming;
mod issue_forms;
mod live_node_identity;
mod log_export;
mod logs_cross_node;
mod loop_watchdog;
mod managed_status;
mod metrics_aggregation;
mod missing_binary;
mod moves;
mod node_issuer_validity;
mod node_renewal;
mod onion;
mod owned_commands;
mod parquet_format;
mod parquet_safety;
mod paused_workloads;
mod pickle_cluster;
mod pickle_integrity;
mod platform_policies;
mod policies;
mod port_forward;
mod process_owner;
mod reconstruction;
mod recovery_from_log;
mod recovery_identity;
mod recovery_seeds;
mod recovery_transaction;
mod registry_authority;
mod registry_capability;
mod registry_routable_push;
mod registry_standard_clients;
mod registry_upload;
mod relish_cli;
mod relish_exec;
mod relish_gym;
mod relish_mcp;
mod reporting_tree;
mod rollout_failed;
#[cfg(target_os = "linux")]
mod root_teardown;
mod runtime_executor;
mod security_integration;
mod security_view;
mod server_idle_connections;
mod service_endpoints;
mod stop_confirmation;
mod stop_hooks;
mod strict_tls_verifier;
mod task_array_million;
mod task_array_recovery;
mod task_arrays;
mod templates;
mod test_ports;
mod tls_connection_lifetime;
mod toolchain_pins;
mod uninstall;
mod user_directories;
mod website;
mod website_markdown;
mod worker_desired_state;
mod workload_trust_domain;
mod wtf_watch;
