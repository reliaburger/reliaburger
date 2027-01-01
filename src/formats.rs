//! Every format Reliaburger sends between nodes or stores (#3403), in one
//! list, checked mechanically.
//!
//! From 1.0.0 a format lives for years: a cluster upgrades in place, so
//! the next release has to read what this one wrote. Before that, each
//! family of formats is written down here, with its encoding, the number
//! that guards it and the files that encode or decode it. The plan is
//! `docs/plans/2026-12-31-plan-upgrades-across-formats.md`.
//!
//! The check parses `src/` with `syn`, as `blocking_rule` does, and counts
//! the calls outside test code (code under `cfg(any(test, ..))` also ships,
//! so it counts) that turn a value into bytes or bytes into
//! a value:
//!
//! - `postcard::`, `serde_json::` and `toml::` functions named `to_…` or
//!   `from_…` (`serde_json::to_value` and `from_value` aren't counted:
//!   they convert in memory and make no bytes);
//! - `.to_le_bytes()` and `.to_be_bytes()`, and `from_le_bytes` and
//!   `from_be_bytes`, which is how the hand-written binary formats are
//!   built;
//! - `.json(..)`, which is how an HTTP client sends or reads a JSON body.
//!
//! A file with such a call has to be in [`FAMILIES`]. For a family that's
//! stored or sent between nodes, the entry also says how many calls the
//! file has, so a new one fails the test until somebody has looked at the
//! list: is it a format we already have, or a new one? For the families a
//! person or a client reads (the HTTP API, JSON output, config files), and
//! for the calls that are no format at all, naming the file is enough.
//!
//! What the check can't see: a new type that reaches an existing call,
//! such as a new variant of `RaftRequest`. Those change a format too, and
//! the fixtures of #3408 are what catches them. An axum handler's `Json`
//! body isn't counted either: every route is already in
//! `bun::authz::ROUTE_MATRIX`.

use std::collections::BTreeMap;
use std::path::Path;

use syn::visit::Visit;

use crate::blocking_rule::{path_text, source_files};
use crate::macro_args::{MacroArgs, macro_args};

/// Who reads a family's bytes, which decides how strictly it's checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Sent from one node to another.
    Wire,
    /// Written to disk or to an object store, and read back later.
    Stored,
    /// Read or written by a person or a client: the HTTP API, JSON output
    /// and config files. They may only gain fields within 1.x (#3410).
    Surface,
    /// Not a format: the bytes never leave the process, or belong to
    /// somebody else's format.
    Neither,
}

/// One family of formats.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Family {
    /// A short name, used in the test's messages.
    pub(crate) name: &'static str,
    /// What it holds.
    pub(crate) what: &'static str,
    /// How it's encoded.
    pub(crate) encoding: &'static str,
    /// The number that guards it today, or why none does.
    pub(crate) guard: &'static str,
    /// Who reads it.
    pub(crate) kind: Kind,
    /// The files that encode or decode it, each with how many calls it has
    /// for this family. The count is ignored for `Surface` and `Neither`.
    pub(crate) sources: &'static [(&'static str, usize)],
}

/// Every family. Add a file here when the test names it; add a family when
/// none fits, and raise `CURRENT` in `src/compatibility.rs` if an existing
/// one changed.
pub(crate) const FAMILIES: &[Family] = &[
    Family {
        name: "raft-messages",
        what: "Raft RPCs between council members: a JSON envelope with the compatibility pair, in length-prefixed frames",
        encoding: "JSON",
        guard: "`CURRENT` in `src/compatibility.rs`, checked on every message",
        kind: Kind::Wire,
        sources: &[("src/council/network.rs", 6)],
    },
    Family {
        name: "gossip",
        what: "Mustard's datagrams: membership, piggybacked updates and the signed extension after the body",
        encoding: "postcard",
        guard: "`CURRENT` in `src/compatibility.rs` (`protocol`, cast to one byte)",
        kind: Kind::Wire,
        sources: &[("src/mustard/message.rs", 6)],
    },
    Family {
        name: "reports",
        what: "A node's state report to the leader, in length-prefixed frames with a header",
        encoding: "postcard",
        guard: "`CURRENT` in `src/compatibility.rs`, in the report header",
        kind: Kind::Wire,
        sources: &[("src/reporting/transport.rs", 6)],
    },
    Family {
        name: "join-and-renewal",
        what: "Join, CA and master-key fetches, certificate renewal, trust acknowledgement and workload-identity signing: a node's requests to the council",
        encoding: "JSON over HTTPS",
        guard: "`CURRENT` in `src/compatibility.rs`, in the request bodies",
        kind: Kind::Wire,
        sources: &[
            ("src/cluster/workload_identity.rs", 2),
            ("src/sesame/join.rs", 5),
            ("src/sesame/renewal_worker.rs", 3),
            ("src/sesame/security_view.rs", 1),
        ],
    },
    Family {
        name: "registry-peers",
        what: "Pickle's requests between nodes: push authority, replica requests and their receipts",
        encoding: "JSON over HTTPS",
        guard: "`CURRENT` in `src/compatibility.rs`, in the request",
        kind: Kind::Wire,
        sources: &[
            ("src/bun/api/registry.rs", 1),
            ("src/pickle/authority.rs", 3),
            ("src/pickle/replication.rs", 2),
        ],
    },
    Family {
        name: "node-requests",
        what: "Everything else one Bun asks another over the internal API: forwarded faults, test leases, builds and tokens, task-array sync, move and standby reports, OS and upgrade probes, capability and metric fan-out",
        encoding: "JSON over HTTPS",
        guard: "none of its own: the peer's certificate, and the data-directory stamp behind it",
        kind: Kind::Wire,
        sources: &[
            ("src/bun/addresses.rs", 2),
            ("src/bun/api/faults.rs", 6),
            ("src/bun/api/identity.rs", 1),
            ("src/bun/api/nodes.rs", 1),
            ("src/bun/api/os.rs", 1),
            ("src/bun/api/proposals.rs", 1),
            ("src/bun/api/snapshots.rs", 2),
            ("src/bun/api/test_leases.rs", 2),
            ("src/bun/build_runner.rs", 6),
            ("src/bun/capabilities.rs", 3),
            ("src/bun/task_array_api.rs", 2),
            ("src/bun/task_array_leader.rs", 2),
            ("src/cluster/consumer.rs", 1),
            ("src/cluster/move_guard.rs", 1),
            ("src/cluster/orchestrate.rs", 3),
            ("src/cluster/producer.rs", 2),
            ("src/mayo/query_fanout.rs", 2),
            ("src/os/rollout.rs", 2),
            ("src/standby/worker.rs", 3),
            ("src/upgrade/orchestrator.rs", 3),
        ],
    },
    Family {
        name: "standby-stream",
        what: "A standby copy's cut, streamed from the home node: frames and a trailer",
        encoding: "binary, big-endian, hand-written",
        guard: "none",
        kind: Kind::Wire,
        sources: &[("src/standby/frame.rs", 5)],
    },
    Family {
        name: "helper-protocols",
        what: "What Bun says to its helper processes: the process owner and its exec replies, the reusable executor, and the rootless and runc owners. The process owner outlives a Bun restart",
        encoding: "JSON lines and a binary command header, over Unix sockets and pipes",
        guard: "none: a process owner started by the last release answers the next one",
        kind: Kind::Wire,
        sources: &[
            ("src/bun/reusable_executor/protocol.rs", 4),
            ("src/grill/process_control.rs", 3),
            ("src/grill/process_owner.rs", 6),
            ("src/grill/process_owner/exec.rs", 1),
            ("src/grill/rootless/owned.rs", 3),
            ("src/grill/runc/owned_rootless.rs", 5),
        ],
    },
    Family {
        name: "raft-log",
        what: "The council's log in redb: entries (JSON, optionally encrypted), and the vote, log positions and entry headers",
        encoding: "JSON entries; postcard for the rest; redb 4 owns the file, openraft 0.9 the entry and vote shapes",
        guard: "`CURRENT` in `src/compatibility.rs` (`state`), through the data-directory stamp",
        kind: Kind::Stored,
        sources: &[("src/council/durable_log.rs", 8)],
    },
    Family {
        name: "raft-snapshot",
        what: "The state machine's snapshot: `DesiredState` with a version, length and checksum header",
        encoding: "JSON after a little-endian header",
        guard: "`SNAPSHOT_FORMAT_VERSION`, which is `CURRENT.state`",
        kind: Kind::Stored,
        sources: &[
            ("src/council/state_machine.rs", 8),
            ("src/council/types.rs", 1),
        ],
    },
    Family {
        name: "council-backup",
        what: "The council's backup envelope and what recovery reads from it",
        encoding: "JSON, sealed",
        guard: "`BACKUP_ENVELOPE_VERSION`, which is `CURRENT.state`",
        kind: Kind::Stored,
        sources: &[("src/council/backup.rs", 3), ("src/council/recovery.rs", 1)],
    },
    Family {
        name: "council-records",
        what: "The council's own files beside the log: the recovery fence and the previous council's roster",
        encoding: "JSON",
        guard: "none of their own: the data-directory stamp",
        kind: Kind::Stored,
        sources: &[("src/council/admission.rs", 4), ("src/council/fence.rs", 2)],
    },
    Family {
        name: "compatibility-stamp",
        what: "The stamp on the data directory, and the answer `bun --compatibility` prints for the upgrade manager",
        encoding: "JSON",
        guard: "it is the guard",
        kind: Kind::Stored,
        sources: &[
            ("src/bin/bun.rs", 1),
            ("src/compatibility.rs", 2),
            ("src/upgrade/compatibility.rs", 1),
        ],
    },
    Family {
        name: "workload-records",
        what: "What a node remembers about its workloads: instance records and app specs, runc intents, mixed-runtime routes, network leases, owner records for processes, volumes, eBPF programs, kernel objects, discovery and egress, writer leases, applied revisions",
        encoding: "JSON",
        guard: "`RECORD_SCHEMA`, `APP_SPEC_SCHEMA`, `RECORD_VERSION` and a `SCHEMA` in some; none in the others (#3407)",
        kind: Kind::Stored,
        sources: &[
            ("src/bun/discovery_owners.rs", 1),
            ("src/bun/egress_owners.rs", 1),
            ("src/bun/writer_leases.rs", 2),
            ("src/cluster/applied.rs", 1),
            ("src/grill/mixed.rs", 1),
            ("src/grill/network_leases.rs", 2),
            ("src/grill/records.rs", 4),
            ("src/grill/runc_intent.rs", 1),
            ("src/grill/volume/owned.rs", 1),
            ("src/onion/ebpf/ownership.rs", 5),
            ("src/onion/kernel_owners.rs", 3),
        ],
    },
    Family {
        name: "fences",
        what: "The node's fence files: the control fence, the grant fence and the shared fence-file layout",
        encoding: "binary, little-endian, hand-written",
        guard: "a magic in each file, and no version",
        kind: Kind::Stored,
        sources: &[
            ("src/bun/control_fence.rs", 4),
            ("src/bun/fence_file.rs", 6),
            ("src/bun/grant_fence.rs", 4),
        ],
    },
    Family {
        name: "volume-records",
        what: "Volume snapshots' metadata, journals and intents, volume sidecars, move manifests, receipts, fences and tombstones, standby receipts",
        encoding: "JSON",
        guard: "`SNAPSHOT_META_SCHEMA`, `MANIFEST_SCHEMA` (moves), `RECEIPT_SCHEMA`, `SCHEMA`",
        kind: Kind::Stored,
        sources: &[
            ("src/grill/snapshot.rs", 7),
            ("src/grill/volume.rs", 2),
            ("src/moves/fence.rs", 1),
            ("src/moves/tombstones.rs", 1),
            ("src/moves/volume.rs", 4),
            ("src/standby/activate.rs", 1),
            ("src/standby/copy.rs", 4),
        ],
    },
    Family {
        name: "volume-archives",
        what: "A volume archive in an object store: the manifest and the sealed chunks' header",
        encoding: "JSON manifest; binary, big-endian header",
        guard: "`MANIFEST_SCHEMA` (archive) and `SEAL_VERSION`",
        kind: Kind::Stored,
        sources: &[
            ("src/bun/snapshot_worker.rs", 1),
            ("src/grill/archive/manifest.rs", 3),
            ("src/grill/archive/mod.rs", 2),
            ("src/grill/archive/seal.rs", 3),
        ],
    },
    Family {
        name: "job-records",
        what: "The job store, task ledgers, task output, result indexes, task-array node state and task namespaces",
        encoding: "JSON; binary, little-endian for the ledger, output and index",
        guard: "`CURRENT` in `src/compatibility.rs` in the job store; none in the others",
        kind: Kind::Stored,
        sources: &[
            ("src/bun/job_store.rs", 4),
            ("src/bun/task_array_node.rs", 1),
            ("src/bun/task_ledger.rs", 10),
            ("src/bun/task_namespace.rs", 1),
            ("src/bun/task_output.rs", 4),
            ("src/bun/task_result_index.rs", 5),
        ],
    },
    Family {
        name: "fingerprints",
        what: "Digests over a value's serialised bytes that are stored or compared between nodes: spec and rollout fingerprints, job and task-array digests, proposal revisions, rehearsal and move digests, and the app spec a node reports as its fingerprint, as JSON text. A new field changes them",
        encoding: "JSON, most of it hashed with SHA-256",
        guard: "none",
        kind: Kind::Stored,
        sources: &[
            ("src/bun/reusable_executor/mod.rs", 1),
            ("src/cluster/orchestrate.rs", 10),
            ("src/config/fingerprint.rs", 1),
            ("src/meat/deploy_types.rs", 1),
            ("src/meat/job.rs", 3),
            ("src/meat/task_array.rs", 1),
            ("src/meat/task_array_store.rs", 6),
            ("src/proposal/machine.rs", 1),
            ("src/proposal/revision.rs", 1),
            ("src/rehearsal/mod.rs", 2),
        ],
    },
    Family {
        name: "identity-files",
        what: "A node's identity bundle and snapshot, bootstrap state, the sealed root backup, sealed GitOps credentials and the ACME account",
        encoding: "JSON, some of it sealed",
        guard: "none",
        kind: Kind::Stored,
        sources: &[
            ("src/lettuce/types.rs", 2),
            ("src/sesame/bootstrap.rs", 1),
            ("src/sesame/identity.rs", 3),
            ("src/sesame/identity_store.rs", 3),
            ("src/sesame/root_backup.rs", 2),
            ("src/wrapper/acme/client.rs", 2),
        ],
    },
    Family {
        name: "upgrade-records",
        what: "The upgrade manager's marker, pending pointer and history, the signing key record and the OS slot state",
        encoding: "JSON; UEFI variables and PE headers read as little-endian",
        guard: "none",
        kind: Kind::Stored,
        sources: &[
            ("src/os/slot.rs", 5),
            ("src/upgrade/manager.rs", 4),
            ("src/upgrade/marker.rs", 2),
            ("src/upgrade/signing.rs", 2),
        ],
    },
    Family {
        name: "release-artefacts",
        what: "What a release publishes and a node reads: the release metadata and the OS channel manifest",
        encoding: "JSON; the channel manifest is signed",
        guard: "`schema` in each, and the compatibility pair inside them",
        kind: Kind::Stored,
        sources: &[("src/os/channel.rs", 2), ("src/upgrade/metadata.rs", 1)],
    },
    Family {
        name: "observability-stores",
        what: "Metric and log files and their rollups (Parquet, with labels as JSON text in a column), alert state, log ingest and export checkpoints, and the audit log",
        encoding: "Parquet and JSON",
        guard: "none",
        kind: Kind::Stored,
        sources: &[
            ("src/bun/audit.rs", 2),
            ("src/ketchup/export.rs", 3),
            ("src/ketchup/log_store.rs", 4),
            ("src/mayo/alert.rs", 2),
            ("src/mayo/rollup_generator.rs", 1),
            ("src/mayo/rollup_store.rs", 1),
            ("src/mayo/series.rs", 2),
            ("src/mayo/types.rs", 1),
        ],
    },
    Family {
        name: "registry-store",
        what: "Pickle's catalogue on disk and its upload evidence",
        encoding: "JSON",
        guard: "none",
        kind: Kind::Stored,
        sources: &[("src/pickle/store.rs", 1), ("src/pickle/types.rs", 2)],
    },
    Family {
        name: "kernel-maps",
        what: "Keys and values of the pinned eBPF maps, which outlive a Bun restart and are shared with the C programs in `ebpf/`",
        encoding: "binary, `#[repr(C)]`, network byte order",
        guard: "none: the programs and Bun are built together",
        kind: Kind::Stored,
        sources: &[("src/onion/ebpf/maps.rs", 2), ("src/sesame/egress.rs", 5)],
    },
    Family {
        name: "cluster-export",
        what: "`relish cluster export`: the layout file and the config files beside it",
        encoding: "TOML",
        guard: "`EXPORT_FORMAT`",
        kind: Kind::Stored,
        sources: &[("src/relish/cluster_export.rs", 4)],
    },
    Family {
        name: "appliance-seed",
        what: "The appliance's seed and settings on the boot partition, and what its console reads",
        encoding: "TOML",
        guard: "none",
        kind: Kind::Stored,
        sources: &[
            ("src/appliance/console/local.rs", 2),
            ("src/appliance/console/remote.rs", 2),
            ("src/appliance/prepare.rs", 3),
            ("src/appliance/seed.rs", 1),
            ("src/appliance/settings.rs", 1),
        ],
    },
    Family {
        name: "relish-files",
        what: "What `relish` keeps on the operator's machine: contexts, MCP credentials, the netboot fleet and installed list, quickstart and dev-cluster state, the agent's patch workspace and gym records",
        encoding: "JSON",
        guard: "`STATE_SCHEMA` in the patch workspace; none in the others",
        kind: Kind::Stored,
        sources: &[
            ("src/relish/agent/patch/cluster.rs", 2),
            ("src/relish/agent/patch/workspace.rs", 2),
            ("src/relish/bare_metal.rs", 7),
            ("src/relish/dev.rs", 4),
            ("src/relish/gym/record.rs", 2),
            ("src/relish/gym/runner.rs", 4),
            ("src/relish/local_context.rs", 3),
            ("src/relish/machines.rs", 2),
            ("src/relish/mcp/credentials.rs", 3),
            ("src/relish/netboot/installed.rs", 2),
            ("src/relish/quickstart/runner.rs", 1),
            ("src/relish/quickstart/security.rs", 2),
            ("src/relish/quickstart/state.rs", 2),
        ],
    },
    Family {
        name: "http-api",
        what: "Request and response bodies of the HTTP API, the dashboard's embedded JSON, and the messages on exec, log and port-forward streams. Every route is in `bun::authz::ROUTE_MATRIX`",
        encoding: "JSON",
        guard: "none: bodies only gain fields within 1.x (#3410)",
        kind: Kind::Surface,
        sources: &[
            ("src/brioche/app_detail.rs", 0),
            ("src/brioche/node_detail.rs", 0),
            ("src/bun/api.rs", 0),
            ("src/bun/api/acme.rs", 0),
            ("src/bun/api/addresses.rs", 0),
            ("src/bun/api/apply.rs", 0),
            ("src/bun/api/apps.rs", 0),
            ("src/bun/api/audit.rs", 0),
            ("src/bun/api/ca.rs", 0),
            ("src/bun/api/deploys.rs", 0),
            ("src/bun/api/drain.rs", 0),
            ("src/bun/api/exec_session.rs", 0),
            ("src/bun/api/export.rs", 0),
            ("src/bun/api/faults.rs", 0),
            ("src/bun/api/gitops.rs", 0),
            ("src/bun/api/identity.rs", 0),
            ("src/bun/api/leases.rs", 0),
            ("src/bun/api/logs.rs", 0),
            ("src/bun/api/moves.rs", 0),
            ("src/bun/api/node_info.rs", 0),
            ("src/bun/api/nodes.rs", 0),
            ("src/bun/api/os.rs", 0),
            ("src/bun/api/proposals.rs", 0),
            ("src/bun/api/registry.rs", 0),
            ("src/bun/api/rehearsals.rs", 0),
            ("src/bun/api/secrets.rs", 0),
            ("src/bun/api/snapshots.rs", 0),
            ("src/bun/api/status.rs", 0),
            ("src/bun/api/summary.rs", 0),
            ("src/bun/api/test_leases.rs", 0),
            ("src/bun/api/ui_proposals.rs", 0),
            ("src/bun/api/upgrade.rs", 0),
            ("src/bun/batch.rs", 0),
            ("src/bun/diagnostics.rs", 0),
            ("src/bun/job_api.rs", 0),
            ("src/bun/job_apply.rs", 0),
            ("src/bun/port_forward.rs", 0),
            ("src/bun/task_array_api.rs", 0),
            ("src/bun/top.rs", 0),
            ("src/ketchup/query.rs", 0),
            ("src/mayo/webhook.rs", 0),
            ("src/sesame/oidc.rs", 0),
            ("src/sesame/secret_provider.rs", 0),
        ],
    },
    Family {
        name: "relish-output",
        what: "`relish`'s side of the API and what it prints with `-o json`",
        encoding: "JSON and TOML",
        guard: "none: output only gains fields within 1.x (#3410)",
        kind: Kind::Surface,
        sources: &[
            ("src/relish/addresses_cmd.rs", 0),
            ("src/relish/agent/budget.rs", 0),
            ("src/relish/agent/guide.rs", 0),
            ("src/relish/agent/lease.rs", 0),
            ("src/relish/agent/patch/cargo.rs", 0),
            ("src/relish/agent/patch/cluster.rs", 0),
            ("src/relish/agent/patch/workspace.rs", 0),
            ("src/relish/agent/propose.rs", 0),
            ("src/relish/agent/report.rs", 0),
            ("src/relish/agent/report/collect.rs", 0),
            ("src/relish/agent/report/scrub.rs", 0),
            ("src/relish/agent/setup/edit.rs", 0),
            ("src/relish/agent/source/extract.rs", 0),
            ("src/relish/apply_wait.rs", 0),
            ("src/relish/apps_cmd.rs", 0),
            ("src/relish/bare_metal.rs", 0),
            ("src/relish/bench_cmd.rs", 0),
            ("src/relish/bench_jobs.rs", 0),
            ("src/relish/client.rs", 0),
            ("src/relish/cluster_export.rs", 0),
            ("src/relish/commands.rs", 0),
            ("src/relish/compile.rs", 0),
            ("src/relish/concept_budget.rs", 0),
            ("src/relish/dev.rs", 0),
            ("src/relish/diff.rs", 0),
            ("src/relish/drain_cmd.rs", 0),
            ("src/relish/exec_answer.rs", 0),
            ("src/relish/exec_session.rs", 0),
            ("src/relish/fmt.rs", 0),
            ("src/relish/gym/baseline.rs", 0),
            ("src/relish/gym/catalogue.rs", 0),
            ("src/relish/gym/mod.rs", 0),
            ("src/relish/gym/record.rs", 0),
            ("src/relish/gym/runner.rs", 0),
            ("src/relish/gym/score.rs", 0),
            ("src/relish/lease_cmd.rs", 0),
            ("src/relish/local_context.rs", 0),
            ("src/relish/machines.rs", 0),
            ("src/relish/mcp.rs", 0),
            ("src/relish/mcp/credentials.rs", 0),
            ("src/relish/metrics_cmd.rs", 0),
            ("src/relish/netboot/installed.rs", 0),
            ("src/relish/netboot/tftp.rs", 0),
            ("src/relish/nodes_cmd.rs", 0),
            ("src/relish/output.rs", 0),
            ("src/relish/path_cmd.rs", 0),
            ("src/relish/policy_cmd.rs", 0),
            ("src/relish/port_forward.rs", 0),
            ("src/relish/proposal_cmd.rs", 0),
            ("src/relish/quickstart/artifacts.rs", 0),
            ("src/relish/quickstart/download.rs", 0),
            ("src/relish/quickstart/lifecycle.rs", 0),
            ("src/relish/quickstart/lima.rs", 0),
            ("src/relish/quickstart/provision.rs", 0),
            ("src/relish/quickstart/runner.rs", 0),
            ("src/relish/quickstart/security.rs", 0),
            ("src/relish/quickstart/server_removal.rs", 0),
            ("src/relish/quickstart/server_runner.rs", 0),
            ("src/relish/quickstart/state.rs", 0),
            ("src/relish/recover_guard.rs", 0),
            ("src/relish/setup.rs", 0),
            ("src/relish/status_cmd.rs", 0),
            ("src/relish/test_cmd.rs", 0),
            ("src/relish/tui/fixtures.rs", 0),
            ("src/relish/tui/state.rs", 0),
            ("src/relish/tui/stream.rs", 0),
            ("src/relish/tui/views/app_detail.rs", 0),
            ("src/relish/upgrade.rs", 0),
            ("src/relish/volumes_cmd.rs", 0),
            ("src/relish/wtf/collect.rs", 0),
            ("src/relish/wtf_cmd.rs", 0),
        ],
    },
    Family {
        name: "config-files",
        what: "Config a person writes: app and node config, fault scenarios, policy checks",
        encoding: "TOML",
        guard: "none: `deny_unknown_fields`, and fields are only added within 1.x",
        kind: Kind::Surface,
        sources: &[
            ("src/config/mod.rs", 0),
            ("src/config/node.rs", 0),
            ("src/policy/check.rs", 0),
            ("src/smoker/scenario.rs", 0),
        ],
    },
    Family {
        name: "not-ours",
        what: "Bytes in somebody else's format: Ethernet, ARP, ICMPv6, DNS and TFTP packets, X.509 serials, OCI manifests, image configs and runc's files, `ip -j` and container-runtime output, webhooks we receive, cosign payloads, seccomp profiles",
        encoding: "theirs",
        guard: "theirs",
        kind: Kind::Neither,
        sources: &[
            ("src/address/frame.rs", 0),
            ("src/address/layer.rs", 0),
            ("src/grill/apple.rs", 0),
            ("src/grill/bundle.rs", 0),
            ("src/grill/host_mounts.rs", 0),
            ("src/grill/image.rs", 0),
            ("src/grill/image_config.rs", 0),
            ("src/grill/netns.rs", 0),
            ("src/grill/oci_pull.rs", 0),
            ("src/grill/portmap.rs", 0),
            ("src/grill/runc.rs", 0),
            ("src/grill/runc/owned.rs", 0),
            ("src/grill/seccomp.rs", 0),
            ("src/lettuce/webhook.rs", 0),
            ("src/mayo/scan.rs", 0),
            ("src/onion/dns.rs", 0),
            ("src/pickle/api.rs", 0),
            ("src/pickle/build.rs", 0),
            ("src/pickle/cosign.rs", 0),
            ("src/pickle/p2p.rs", 0),
            ("src/sesame/ca.rs", 0),
            ("src/sesame/recovery_identity.rs", 0),
        ],
    },
    Family {
        name: "tooling",
        what: "The crate's own checks, fuzz targets and test kit, and the shared JSON reader that every stored family above calls",
        encoding: "various",
        guard: "none",
        kind: Kind::Neither,
        sources: &[
            ("src/blocking_rule.rs", 0),
            ("src/durable.rs", 0),
            ("src/fuzz/mod.rs", 0),
            ("src/fuzz/seeds.rs", 0),
            ("src/replicated.rs", 0),
            ("src/testkit/cases/workload_identity.rs", 0),
            ("src/testkit/lease.rs", 0),
            ("src/testkit/oci.rs", 0),
        ],
    },
];

/// Whether `attrs` keep an item out of every build but the tests': a test
/// function's own attribute, or a `cfg` that names `test` with no `any`.
/// `cfg(any(test, feature = "ebpf"))` code ships when the feature is on, so
/// it's counted; `blocking_rule::is_cfg_test` skips it, which is right for
/// that rule and would hide a stored record from this one.
pub(crate) fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let is_test_attribute = attr
            .path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test");
        let cfg_test_only = attr.path().is_ident("cfg")
            && attr.meta.require_list().is_ok_and(|list| {
                let words: Vec<String> = list
                    .tokens
                    .to_string()
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .map(str::to_string)
                    .collect();
                words.iter().any(|word| word == "test") && !words.iter().any(|word| word == "any")
            });
        is_test_attribute || cfg_test_only
    })
}

/// The functions of an encoding crate that make or read bytes.
fn is_codec_function(path: &str) -> bool {
    let mut segments = path.rsplit("::");
    let (Some(function), Some(krate)) = (segments.next(), segments.next()) else {
        return false;
    };
    matches!(krate, "postcard" | "serde_json" | "toml")
        && (function.starts_with("to_") || function.starts_with("from_"))
        && !matches!(function, "to_value" | "from_value")
        || matches!(function, "from_le_bytes" | "from_be_bytes")
        || matches!(function, "take_from_bytes" | "take_from_bytes_cobs") && krate == "postcard"
}

/// Counts the encoding calls in one file, outside its test code.
#[derive(Default)]
struct Calls {
    count: usize,
}

impl<'ast> Visit<'ast> for Calls {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_item_fn(self, node);
        }
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_item_impl(self, node);
        }
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if !is_test_only(&node.attrs) {
            syn::visit::visit_impl_item_fn(self, node);
        }
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let syn::Expr::Path(function) = &*node.func
            && is_codec_function(&path_text(&function.path))
        {
            self.count += 1;
        }
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if matches!(
            node.method.to_string().as_str(),
            "to_le_bytes" | "to_be_bytes" | "json"
        ) {
            self.count += 1;
        }
        syn::visit::visit_expr_method_call(self, node);
    }

    // `syn` leaves a macro's arguments as tokens, so a call inside
    // `format!` or `select!` needs them parsed first.
    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        match macro_args(node) {
            MacroArgs::Select(arms) => {
                for arm in &arms {
                    for expression in arm.future.iter().chain(&arm.condition) {
                        self.visit_expr(expression);
                    }
                    self.visit_expr(&arm.body);
                }
            }
            MacroArgs::Join(expressions) | MacroArgs::Other(expressions) => {
                for expression in &expressions {
                    self.visit_expr(expression);
                }
            }
        }
    }
}

/// How many encoding calls `source` has outside its test code.
fn encoding_calls(source: &str) -> usize {
    let file = syn::parse_file(source).expect("the source parses");
    let mut calls = Calls::default();
    calls.visit_file(&file);
    calls.count
}

/// What's wrong with `families` for these files, each given as its path
/// and its number of encoding calls. Empty when the list is right.
fn problems(families: &[Family], found: &BTreeMap<String, usize>) -> Vec<String> {
    let mut problems = Vec::new();
    // What the list says about each file: the calls its stored and wire
    // families claim, and whether a family without counts names it.
    let mut listed: BTreeMap<&str, (usize, bool)> = BTreeMap::new();
    for family in families {
        for (path, calls) in family.sources {
            let entry = listed.entry(path).or_default();
            match family.kind {
                Kind::Wire | Kind::Stored => entry.0 += calls,
                Kind::Surface | Kind::Neither => entry.1 = true,
            }
        }
    }
    for (path, calls) in found {
        match listed.get(path.as_str()) {
            None => problems.push(format!(
                "{path} has {calls} encoding call(s) and is in no family"
            )),
            // A file that's also in an uncounted family can have any
            // number above what its counted families claim.
            Some((counted, uncounted)) => {
                let wrong = if *uncounted {
                    calls < counted
                } else {
                    calls != counted
                };
                if wrong {
                    problems.push(format!(
                        "{path} has {calls} encoding call(s), and the list says {counted}: \
                         is the new one a format we already list?"
                    ));
                }
            }
        }
    }
    for path in listed.keys() {
        if !found.contains_key(*path) {
            problems.push(format!(
                "{path} is listed and has no encoding call: take it out"
            ));
        }
    }
    problems
}

/// Every source file's encoding calls, for the files that have any.
fn crate_calls() -> BTreeMap<String, usize> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    source_files(root)
        .into_iter()
        .filter_map(|file| {
            let relative = file.strip_prefix(root).unwrap().display().to_string();
            let calls = encoding_calls(&std::fs::read_to_string(&file).unwrap());
            (calls > 0).then_some((relative, calls))
        })
        .collect()
}

#[test]
fn every_file_that_encodes_bytes_is_in_a_family() {
    let problems = problems(FAMILIES, &crate_calls());
    assert!(
        problems.is_empty(),
        "the format list in src/formats.rs doesn't match the code:\n{}",
        problems.join("\n")
    );
}

#[test]
fn every_family_says_what_it_is() {
    let mut names = std::collections::BTreeSet::new();
    for family in FAMILIES {
        assert!(
            names.insert(family.name),
            "two families named {}",
            family.name
        );
        for (field, text) in [
            ("what", family.what),
            ("encoding", family.encoding),
            ("guard", family.guard),
        ] {
            assert!(!text.is_empty(), "{} has no {field}", family.name);
        }
        assert!(!family.sources.is_empty(), "{} names no file", family.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORD: Family = Family {
        name: "records",
        what: "a made-up record",
        encoding: "JSON",
        guard: "SCHEMA",
        kind: Kind::Stored,
        sources: &[("src/record.rs", 2)],
    };

    fn found(files: &[(&str, usize)]) -> BTreeMap<String, usize> {
        files
            .iter()
            .map(|(path, calls)| (path.to_string(), *calls))
            .collect()
    }

    #[test]
    fn counts_the_calls_that_make_or_read_bytes() {
        let source = r#"
            fn save(record: &Record) -> Vec<u8> {
                let mut bytes = serde_json::to_vec(record).unwrap();
                bytes.extend(record.epoch.to_le_bytes());
                bytes
            }
            fn load(bytes: &[u8]) -> Record {
                let _epoch = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                postcard::from_bytes(bytes).unwrap()
            }
            fn parse(text: &str) -> Config { toml::from_str(text).unwrap() }
            async fn send(client: &Client, body: &Body) {
                client.post(URL).json(body).send().await;
            }
        "#;
        assert_eq!(encoding_calls(source), 6);
    }

    #[test]
    fn a_conversion_in_memory_is_not_counted() {
        let source = r#"
            fn convert(record: &Record) -> serde_json::Value {
                serde_json::to_value(record).unwrap()
            }
            fn back(value: serde_json::Value) -> Record {
                serde_json::from_value(value).unwrap()
            }
        "#;
        assert_eq!(encoding_calls(source), 0);
    }

    #[test]
    fn test_code_is_not_counted() {
        let source = r#"
            #[cfg(test)]
            mod tests {
                #[test]
                fn round_trips() { serde_json::to_vec(&1).unwrap(); }
            }
            #[test]
            fn alone() { serde_json::to_vec(&1).unwrap(); }
        "#;
        assert_eq!(encoding_calls(source), 0);
    }

    #[test]
    fn code_that_also_builds_outside_tests_is_counted() {
        // `any(test, ..)` code ships in a build with the feature on, so it
        // isn't test code; `all(test, ..)` code never ships.
        let source = r#"
            #[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
            fn persist(owners: &Owners) -> Vec<u8> { serde_json::to_vec(owners).unwrap() }
            #[cfg(all(test, target_os = "linux"))]
            fn fixture() -> Vec<u8> { serde_json::to_vec(&1).unwrap() }
        "#;
        assert_eq!(encoding_calls(source), 1);
    }

    #[test]
    fn a_call_inside_a_macro_is_counted() {
        let source = r#"
            fn show(record: &Record) -> String {
                format!("{}", serde_json::to_string(record).unwrap())
            }
        "#;
        assert_eq!(encoding_calls(source), 1);
    }

    #[test]
    fn a_new_file_that_stores_a_type_fails_until_it_is_listed() {
        let source = r#"
            #[derive(Serialize, Deserialize)]
            struct Ledger { epoch: u64 }
            fn save(path: &Path, ledger: &Ledger) -> std::io::Result<()> {
                std::fs::write(path, serde_json::to_vec(ledger).unwrap())
            }
        "#;
        let files = found(&[
            ("src/record.rs", 2),
            ("src/ledger.rs", encoding_calls(source)),
        ]);
        assert_eq!(
            problems(&[RECORD], &files),
            ["src/ledger.rs has 1 encoding call(s) and is in no family"]
        );
    }

    #[test]
    fn a_new_call_in_a_listed_file_fails_until_the_count_is_raised() {
        let problems = problems(&[RECORD], &found(&[("src/record.rs", 3)]));
        assert_eq!(problems.len(), 1);
        assert!(
            problems[0].starts_with("src/record.rs has 3 encoding call(s), and the list says 2")
        );
    }

    #[test]
    fn a_file_a_person_reads_needs_no_count() {
        let output = Family {
            name: "output",
            kind: Kind::Surface,
            sources: &[("src/show.rs", 0)],
            ..RECORD
        };
        assert!(problems(&[output], &found(&[("src/show.rs", 7)])).is_empty());
    }

    #[test]
    fn a_file_in_a_counted_and_an_uncounted_family_needs_at_least_its_count() {
        let output = Family {
            name: "output",
            kind: Kind::Surface,
            sources: &[("src/record.rs", 0)],
            ..RECORD
        };
        let families = [RECORD, output];
        assert!(problems(&families, &found(&[("src/record.rs", 5)])).is_empty());
        assert_eq!(
            problems(&families, &found(&[("src/record.rs", 1)])).len(),
            1
        );
    }

    #[test]
    fn a_listed_file_with_no_call_left_is_reported() {
        assert_eq!(
            problems(&[RECORD], &BTreeMap::new()),
            ["src/record.rs is listed and has no encoding call: take it out"]
        );
    }
}
