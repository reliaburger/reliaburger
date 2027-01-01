//! Explicit boundaries for supported cluster protocols and durable state.

use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Formats understood by one binary. Equality is the initial rolling-upgrade policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compatibility {
    /// Cluster protocol generation, independent of the product version.
    pub protocol: u32,
    /// Durable state generation, including Raft snapshots and sealed backups.
    pub state: u32,
}

/// Supported formats, including the appliance OS rollout
/// (`DesiredState::os_rollout` and its history, `RaftRequest::OsRolloutUpdate`
/// and `OsRolloutClear`), the per-node `directive_retry` record in a
/// cluster upgrade, the 503 a node answers a directive with when the
/// binary's registry is unavailable (the orchestrator retries it), and the
/// nodes each app last ran on (`DesiredState::last_placed_nodes`), the
/// log store's ingest checkpoint, which records each capture file's device
/// and inode beside its offset, the volume snapshot layout (reversible
/// volume slugs, per-destination export receipts, restore journals and
/// volume quotas in the sidecar), and each image index entry's platform in
/// Pickle's catalogue (`LayerDescriptor::platform`) and image listings
/// (`ImageSummary::platforms`), the apps a namespace quota keeps
/// unplaced (`RaftRequest::QuotaBlocked`, `DesiredState::quota_blocked` and
/// `DesiredAppEvidence::blocked`), the cluster-wide views: peers answer
/// deploy history, events and jobs for themselves on `local=true` and the
/// WebSocket log stream sends `LogFrame` JSON (F07); the volume home a
/// managed-volume app waits for (`DesiredAppEvidence::volume_home_away`, #423);
/// the recovery fence (#424): gossip advertises each node's recovery
/// epoch, leader hints order by epoch then term, and a Raft peer refuses a
/// fenced RPC with a `Fenced` reply; and cluster-wide instance ordinals:
/// each placement's `Placement::ordinal` in council state, the ordinals a
/// placement poll hands a node (`NodeAssignment::ordinals`) and the
/// instance ids named after them (#398), and the `token`, `secret` and
/// `identity` event kinds a peer's `/v1/events` answer can carry (F05 I1),
/// and the API token expiry sweep (`RaftRequest::SweepExpiredApiTokens`,
/// `CouncilResponse::ApiTokensSwept`) with the token list each peer answers
/// on `local=true`, carrying scope and last use (F05 I2), and the per-blob
/// repository upload receipts, keyed by repository and exact lease generation
/// before scoped publication can reuse shared CAS content (#531).
/// Complete desired-spec fingerprints and namespace-qualified preview keys (#550).
/// Node-owned remote metrics prefixes and persisted plaintext archive ownership (#533).
/// Batch execution identities, current-attempt reports and trusted label maps (#535).
/// Durable owned attempts, compact retired proofs and retained execution ownership (#535).
/// Shared batch requests and whole-pass placement admission revisions (#543).
/// Replicated migration/job intent and original-generation settlement fences (#534).
/// Authenticated webhook trigger admission and delivery receipts in durable Raft (#553).
/// Owned metrics publication metadata and immutable log ingestion checkpoints (#555).
/// Instance adoption records name their kernel boot and, on Linux, a process start in clock ticks since boot (#607).
/// Per-namespace secret keys: `NamespaceSpec::secret_key` and the values a
/// namespace's first key re-seals (`RaftRequest::RotateSecretKey::resealed`)
/// (F05 I4, #363).
/// Several CAs per role: each CA's `CaState`, the node leaf records
/// (`SecurityState::node_leaves`) and the `CaRotationBegin` and
/// `CaRotationFinalize` Raft requests (F04 R1, #362).
/// Trust bundles: the trusted Node CAs and roots in a join bundle
/// (`JoinBundle::trusted_node_cas_b64`, `trusted_roots_b64`) and in
/// `GET /v1/cluster/ca`, the workload CA bundle in a signing answer
/// (`WorkloadCsrResponse::ca_bundle_der`), and the trust set in a node's
/// identity snapshot (`node.bundle.json` schema 3) (F04 R2, #362).
/// API token rotation: `RaftRequest::RotateApiToken` and each stored token's
/// `ApiToken::previous_secret`, the old secret during its grace period (F05 I3).
/// Image references bound to digests at apply (`nginx:1.27@sha256:…`) in app
/// and job specs, deploy history and prerequisite claims, and the tag a bound
/// pull records in the pull-through cache (F03 U1, #361).
/// Intermediate rotation: the pending CSRs (`SecurityState::pending_intermediates`),
/// each node's trust acknowledgement (`NodeLeafRecord::trust_generation`),
/// the `CaRotationPrepare` and `AcknowledgeNodeTrust` Raft requests and the
/// `POST /v1/cluster/trust-ack` body a node sends the leader (F04 R4, #362).
/// and task arrays (`RaftRequest::TaskArray`, `DesiredState::task_arrays`
/// and node ledgers under `task-arrays/`), including mixed-profile manifests,
/// persistent recovery/term/index fences, 64-bit grant generations, accepted
/// ownership ranges, duration buckets and indexed result pages (47/64).
/// Reusable job definitions, immutable run provenance and atomic schedule
/// occurrence claims in the common execution store (48/65, #638).
/// Explicit per-job runtimes replacing inferred execution and container
/// isolation (50/67, #639). The decaying recent-duration histogram that grant
/// lookahead learns from (`TaskArrayState::recent_duration_counts`), which
/// travels in Raft snapshots as well as on disk (51/68).
/// 0.2.1, cluster safety (52/69): one bump for the whole release, made when
/// the train opened. Each 0.2.1 change to the wire or durable state adds its
/// line below this one, not another bump.
/// GitOps ownership and configuration in Raft (`DesiredState::gitops_owned`
/// and `gitops_config`, `SyncState::warnings`, and the `GitOpsWrite`,
/// `GitOpsConfigSet`, `TestLeaseAppDelete` and `TestLeaseNamespaceDelete`
/// requests, #693).
/// Recovery ids (#694): `DesiredState::recovery_id` in snapshots, the
/// fence record's `recovery_id` and `split_with`, `sender_recovery_id` on
/// every Raft RPC and `recovery_id` in its fenced reply, and the gossip
/// directory extension's `recovery_id`.
/// Registry durability (#697): the manifest catalogue's `untagged_at`,
/// `DeleteTag::deleted_at_unix_ms` (deleting a tag now untags), the
/// `ExpireManifest` request and `RegistryMutation::DeleteTag`; the registry
/// `Usage` query is gone.
/// Node-by-node rollouts and `RolloutFailed` (`DesiredState::rollouts`, the
/// `RolloutFailed` and `RolloutReleased` requests, `StateReport::rollouts`,
/// `NodeAssignment::held`, `/v1/rollouts/failed` and the
/// `ApplyEvent::RolloutAborted` stream event, #692).
/// Scheduler policy (#702): each node's process-workload policy in its
/// capability report (`NodeCapabilities::process`), the apps placed only in
/// part (`RaftRequest::Unschedulable`, `DesiredState::unschedulable` and
/// `DesiredAppEvidence::unschedulable`), and the `placement` event kind.
/// The capability report's `RegistryCapabilityEvidence::needs_mtls` (#792).
/// Gossip robustness (#696): `GossipMessage::sequence` for replay
/// protection, `GossipPayload::Ack::relayed_for` (a relay forwards an ACK in
/// its own name) in place of `relayed`, and the reporting
/// `ReportingMessage::AggregatedReport` variant is gone.
/// The pinned eBPF map inventory gains `cgroup_source_map`, and `firewall_map`
/// sources with bit 63 set name a job's run identity (#737).
/// Compacted task results (#739): a worker rewrites a finished run's ledger
/// and live index into `task-arrays/<id>/results`, 14-byte slots, and
/// deletes both, so a finished run no longer has a ledger to replay.
/// The gossip directory extension's `jobs`, each node's job capability
/// summary, which the leader's job admission reads (#788).
/// App config fields (#701): applying an `AppSpec` without `[autoscale]`
/// clears its override and narrowed bounds clamp it, an `AutoscaleOverride`
/// for an app that doesn't autoscale is refused, `OciSpec::initialiser` marks
/// an init container's spec, managed-volume sidecars record `size_bytes`, and
/// inline config files move to a per-instance directory.
/// A task-array node's control fence is `control.fence`, two checksummed
/// slots rewritten in place, not `control.json` (#745).
/// API token hashes are SHA-256 digests of the full token, not Argon2id, and
/// `ApiToken`, `PreviousSecret` and `TokenRotation` lose `token_salt`, so
/// tokens must be reissued on the fresh 0.2.1 cluster (#912).
/// Each array's grant fence is `grants.fence`, not `grants.json`, and both
/// fences share one slot format: magic, generation, payload length, payload
/// and CRC32, two slots of a power-of-two stride of at least 512 bytes (#902).
/// A refused launch's `reason` on `/v1/status` instance rows (#881).
/// The process owner record's `gate`, what the execution gate reported
/// about its `exec`, and the gate's stdin is now a socket pair (#905).
/// The capability report's `NodeCapabilities::containers`, and the
/// `no_container_runtime` unschedulable reason in council state (#914).
/// Workload OCI specs carry `process.oomScoreAdj`, including the ones in
/// process owner and runc adoption records (#984).
/// The state report's `CapacityRefusal::ordinals`, the replicas a node
/// couldn't start, so a refused scale-up moves only those (#971).
/// The Raft `log.redb` and `snapshot.redb` files are redb's v3 file format
/// (redb 4), which can't open the v2 files redb 2 wrote (#1024).
///
/// 0.2.2, UX patch (53/70): one bump for the whole release, made when the
/// train opened. Each 0.2.2 change to the wire or durable state adds its
/// line below this one, not another bump.
/// An exec answer, from `POST /v1/exec` and from a process owner's
/// exec socket, carries the command's `exit_code` beside its `output` (#522).
/// `JobSpec::pids`, the per-command process limit, in Raft desired state,
/// task-array templates and node syncs, and the OCI `linux.resources.pids`
/// block in fresh job containers' specs and their owner records (#741).
/// `FaultRequest`, `FaultRule` and routed workload faults carry a `workload`
/// kind and a `task_index`, `FaultSummary` a `task_index`, and nodes answer
/// `GET /v1/fault/attempts` with their running job attempts (#704).
/// Gossip datagrams, reporting frames and the Raft log's vote, log ids and
/// encrypted-entry envelope are postcard, not bincode (#1026).
///
/// 0.2.4, Extension points (55/72): one bump for the whole release, made by its first wire or state change. Each later 0.2.4 change adds its line below this one, not another bump.
/// A node's capability report lists the secret providers it runs
/// (`NodeCapabilities::secret_providers`), and an app's env value
/// `PROVIDER[name:path]` is a provider reference in Raft desired state,
/// not plain text (#1123).
/// An app's `stop_signal`, `stop_grace`, `pre_stop` and `pre_stop_timeout`
/// in Raft desired state and node syncs, and the `stop` policy in OCI
/// specs, instance records, runtime intents and process owner records (#1121).
/// Policies in the council: the `PolicySpec`, `PolicyDelete` and
/// `PolicyFenced` Raft requests, the `PolicyGenerationMoved` response,
/// `DesiredState::policies` and `policy_generation`, the GitOps ownership
/// set's `policies`, `[policy.*]` in applied configs, `GET /v1/policies`
/// and the 422 `PolicyRefusal` body of a refused apply (#1117).
/// Fill-only policy defaults: `PolicySpec::deny` is optional and a
/// policy may carry a `default` table, `PolicyFenced` carries the
/// declared spec, and `DesiredState::declared_apps` keeps it beside the
/// effective one (#1118).
/// Policies for jobs and the audit action: `PolicySpec::applies_to`,
/// `PolicyAction::Audit`, a finding's `kind` and `workload` in API JSON,
/// `Verdict::audits`, and `GET /v1/policies/audit` (#1119).
/// An app's `[runtime]` knobs in Raft desired state and node syncs, the
/// knobs and the OCI `linux.sysctl`, `linux.devices` and device rules in OCI
/// specs and instance records, and the node's knob allowlist in its
/// capability report (`NodeCapabilities::runtime_knobs`) (#1122).
/// An app's `sidecar` list in Raft desired state, node syncs and instance
/// records, and `NodeCapabilities::shared_network` in the capability report
/// (#1120).
/// An app's and a job's `provenance` (the template and `use` that made it)
/// in Raft desired state, node syncs, job definitions and the apply API,
/// and `[template.*]` and `[use.*]` in applied configs (#1124).
/// An app's `owner` in Raft desired state, the `AppRelease` Raft request,
/// the owner checks the state machine applies to app writes, `owner` in
/// `GET /v1/diagnostics/apps`, and `GET /v1/events` answering scoped tokens
/// with their own namespaces' events (#1125).
/// A runtime knob no longer parses with a `CAP_NET_*` capability (#1427)
/// or the `m` device permission, and a device's permissions default to
/// `rw`, not `rwm` (#1442), in desired state, OCI specs, instance records
/// and the node's knob allowlist.
/// A runtime knob no longer parses with a capability the kernel checks
/// against the node's own user namespace (`HOST_CAPABILITIES`, 22 of them,
/// `CAP_SYS_TIME`, `CAP_SYS_NICE` and `CAP_IPC_LOCK` among them), and only
/// `CAP_SYS_ADMIN`, `CAP_SYS_BOOT` and `CAP_SYS_PTRACE` are escape hatches
/// (#1474), in desired state, OCI specs, instance records and the node's
/// knob allowlist.
///
/// 0.2.5, bugs an outside evaluation found (56/73): one bump for the whole
/// release, made by its first wire or state change. Each later 0.2.5 change
/// adds its line below this one, not another bump.
/// An init container's `env` in Raft desired state and node syncs (#1498).
/// `InitContainerSpec` refuses unknown fields, so a 0.2.4 node can't decode
/// an app that sets it.
///
/// 0.2.6, the rest of the evaluation's bugs (57/73): one protocol bump for
/// the whole release; the durable state doesn't change. Each later 0.2.6
/// change adds its line below this one.
/// A node with no Raft seat fetches the leader's view of the security state
/// from `/v1/cluster/security-view` (#1477), which a 0.2.5 leader doesn't
/// serve, so such a node would wait for API tokens that never come.
///
/// 0.2.8, agents you can trust (58/74): one bump for the whole release,
/// made by its first wire or state change. Each later 0.2.8 change adds its
/// line below this one, not another bump.
/// Agent leases (#1686): `DesiredState::agent_leases`, the `LeaseTake`,
/// `LeaseRenew`, `LeaseRelease`, `LeaseBreak` and `LeaseExpire` Raft
/// requests and the `AgentLease` council response.
/// A state report's `ResourceUsage` carries `gpu_used` as a `u32` and a new
/// `gpu_total`, so the leader counts GPUs instead of assuming none
/// (`GET /v1/cluster/summary`).
/// Agent proposals (#1682): `DesiredState::proposals`, the `Proposal*` Raft
/// requests, the `Proposal` council response, and `ApiToken::kind`.
/// Lease fences (#1686): the `LeaseFenced` Raft request and the
/// `LeaseGenerationMoved` council response.
/// An instance status carries `age_seconds`, and the relay forwards
/// `/v1/cluster/summary/node`, for `relish apps` and `relish nodes`.
/// The summary's council section names `other_leaders`, a split brain.
/// Guardrails (#1682): a policy's `applies_to = "proposals"` and `action =
/// "approve"`, and a finding's `kind = "proposal"`.
/// The summary's leader view carries the live leases and the waiting
/// proposals, and the summary an `agents` section (#1682).
/// Every audit record carries `principal_kind` (#1682): a node's audit log
/// and `GET /v1/audit`, which `--cluster` asks every peer for, so an older
/// node's records or answer don't parse.
/// More proposal kinds (#1682): `restart`, `cancel_deploy` and
/// `clear_fault`, a proposal's `fault`, `AppSpec::restarted_at`, the
/// blast radius's forecast fields, and a failed proposal's
/// `blast_radius_grew` and `fault` reasons.
///
/// 0.3.0, Bare metal in an hour (59/75): the appliance OS rollout (a new Raft
/// request and a new field in council state) and the cluster-wide council
/// size (`RaftRequest::CouncilSize` and `DesiredState::council_size`).
/// Starts split from progress: `RaftRequest::OsRolloutStart` and
/// `UpgradeStart`, with `OsRolloutUpdate` and `UpgradeUpdate` applying only
/// to the active run, and refusals answered as `CouncilResponse::Refused`;
/// a start's `replaces` (`ReplacesPaused`) names the paused run it resumes
/// or supersedes, and `/v1/version` carries `os_trial`.
/// OIDC signing-key rotation (#709): `SecurityState::retiring_oidc_keys`, and
/// the `RotateOidcSigningKey` and `RetireOidcSigningKeys` Raft requests.
/// `RaftRequest::RevokeApiToken` carries the proposer's `now_unix_ms`, so
/// the last-Admin guard counts only unexpired Admins (#2014); a node's
/// `GET /v1/diagnostics` carries its council backup state (#2016).
/// Gossip `Sync` datagrams carry `floors`, the (incarnation, sequence)
/// floors a node keeps for reaped members, and a dropped datagram draws the
/// new `GossipPayload::Stale` answer, so a 0.2.8 node can't decode either.
/// The council membership check on the Raft port: the `CouncilVoters` Raft
/// RPC and its answer, which an earlier 0.3.0 build can't decode, and a
/// server that refuses Raft RPCs from nodes outside its council.
/// A deployment record keeps when its cancel was requested
/// (`DeploymentRecord::cancelled_at` replaces `cancelled`, #2047).
///
/// 0.3.0 again (60/76): one more bump at the end of the train, because the
/// changes above landed under 59/75 after the train's first bump, so builds
/// made in between (`nightly-v0.3.0-*`, lab image 2026.47.202) spoke 59/75
/// with another wire and state. With the bump they are refused cleanly
/// instead of half-understood. Covered: gossip's `Stale` answer and the
/// sequence floors in `Sync`; the `CouncilVoters` Raft RPC;
/// `RaftRequest::RevokeApiToken::now_unix_ms`;
/// `DeploymentRecord::cancelled_at`; the apply-time checks that refuse a
/// join token whose name's Raft id collides with another node's (#2050),
/// which a 59/75 replica would apply differently; `export_holds` in
/// `GET /v1/diagnostics` (`LocalDiagnosticSnapshot` refuses unknown
/// fields, #2062); and the API token's separate audience
/// (`reliaburger-api:CLUSTER`, the `api-token` file beside `token`).
///
/// 0.3.2 (61/76): one protocol bump for the release; the durable state
/// doesn't change. Each later 0.3.2 change adds its line below this one.
/// `ApplyEvent::Error` carries the HTTP `status` of a failure that comes
/// after the apply's stream has answered `200`, so `relish apply` on a
/// cluster reports an image nobody built as `404`, not `500` (#2157).
///
/// 0.3.4, audit fixes (62/77): one bump for the whole release, made by its
/// first wire or state change. Each later 0.3.4 change adds its line below
/// this one.
/// `RaftRpc::InstallSnapshot` carries its chunk's `data` as a base64
/// string, not a JSON array of numbers (`snapshot_chunk_wire` in
/// `src/council/network.rs`), so nodes on either side of the change can't
/// exchange snapshots (#2367).
/// `JoinBundle` carries `council`, the expected council's voters and their
/// Raft addresses, and `RaftRpcResponse::CouncilVoters` names each voter
/// with its address (`CouncilNodeInfo`), not just its name. A node keeps the
/// expected council in a new `council.json` in its identity directory and,
/// with no council seat, takes Raft replication only from that council
/// (#2397).
/// The state machine admits a `SchedulingDecisions` pass of a single
/// decision whatever its placement count, where 0.3.3 refused one above
/// 131,072 placements, so the two would apply the same entry differently
/// (#2366).
/// `NodeRollup` carries a `part` number, so a minute too large for one
/// report frame goes out in parts and the council's rollup dedup key is
/// `(node, window, part)` (#2426).
/// `RaftRequest::PublishEndpoints` carries `EndpointChanges`, only the
/// services that changed and the ones removed, instead of the whole endpoint
/// catalogue, so an old node can't read a new log entry and a new node
/// refuses an old log (#2438).
/// A council backup's `SealedBackup.ciphertext` is one base64 string, not a
/// JSON array of numbers; `BACKUP_ENVELOPE_VERSION` follows `CURRENT.state`,
/// so a backup written before 0.3.4 doesn't restore (#2452).
/// `ArrayAssignment` carries `template_known` and `ArrayProgress`
/// `template_unknown`, so the leader sends a run's template to a node once;
/// empty `template`, `program`, `args`, `env` and `held` are no longer
/// serialised, and an older node would read a template-less assignment as a
/// host job with an empty binary (#2444).
/// `AppSpec` and `SidecarSpec` carry `pids`, a process and thread limit, and
/// refuse unknown fields, so the app spec on the wire and in the replicated
/// desired state changes (#2386).
/// An `ArrayAssignment` that carries a `template` no longer carries
/// `program`, `args` or `env`; the node derives them from the template, so
/// an older node would read the run as a host job with an empty binary
/// (#2532).
/// `SecurityView`, the body of `/v1/cluster/security-view`, carries a
/// required `permissions` map, the leader's `[permission]` blocks, so a node
/// with no Raft seat can enforce them; old and new nodes can't read each
/// other's view (#2538).
/// Jobs keep their declared spec for the policy audit:
/// `JobDefinition::declared_image`, `DeploymentRecord::declared_images` and
/// the `declared_images` on `TaskArrayWrite::RegisterJobs` and `DeployBegin`
/// are new. `JobDefinition` and `DeploymentRecord` refuse unknown fields, so
/// an older replica can't read them (#1322).
/// Gossip `Sync` carries the sender's member count, so joiners get pages of
/// the table (#2442).
/// The gossip directory extension carries the leader hint's age, so a hint
/// nobody re-advertises expires (#2406).
///
/// 0.3.5 (63/78): one bump for the whole release, made by its first wire or
/// state change. Each later 0.3.5 change adds its line below this one.
/// The `host_port_taken` unschedulable reason in council state
/// (`DesiredState::unschedulable`) and in `RaftRequest::Unschedulable`: no
/// node that could run a host app has its port free (#2611).
///
/// 0.3.6 (63/79): one bump for the whole release, made by its first wire or
/// state change. Each later 0.3.6 change adds its line below this one.
/// The node's egress ownership checkpoint (`egress-owners.checkpoint`,
/// schema 3) records each owner's sidecar cgroups, and refuses a schema 2
/// checkpoint (#2693).
/// `DeploymentRecord` carries a `sequence`, the order deployments began in,
/// so a re-apply of an earlier manifest after a later one is a new
/// deployment; the record refuses unknown fields, so an older replica can't
/// read it (#2637).
/// A process owner's exec helper record carries `stdio`, the stdio a
/// streaming exec handed in, and refuses unknown fields; owners take an
/// `attach` request with descriptors beside it. On the wire, `POST /v1/exec`
/// takes an `instance`, and `GET /v1/ws/exec` (relayed as
/// `/v1/nodes/{node}/relay/v1/ws/exec`) is new; this release's state bump
/// already keeps an older node out of the cluster (#710, #2682). Every
/// container's OCI spec mounts its own `/dev/pts`, which `runc exec --tty`
/// needs (#710).
/// Each node leaf record carries `NodeLeafRecord::installed_generation`, and
/// `RaftRequest::AcknowledgeNodeTrust` carries `leaf_generation`, the Node CA
/// that signed the leaf the acknowledging node authenticated with, so a Node
/// CA rotation finalises only once each node has shown its new leaf (#2720).
///
/// `relish port-forward` (#2111) adds routes and changes no existing format,
/// so it needs no bump: `GET /v1/port-forward/{app}/{namespace}` and the
/// `/v1/ws/port-forward/{app}/{namespace}` tunnel, which the node relay now
/// streams as a WebSocket. A node without them answers `404`, and an entry
/// node without the streaming relay refuses the handshake.
/// `FaultSummary` carries optional `started_at_unix_secs`, `duration_secs`
/// and `reason` (#2843), which need no bump: the fault registry is in memory
/// only, the summary crosses the wire only as JSON that ignores unknown
/// fields and defaults missing ones, and the `FaultRequest` in the council's
/// node-fault reservation is unchanged.
/// `PlacementSpec` (an app's `[placement]`, inside every `AppSpec` in council
/// state and on `POST /v1/apply`) takes an optional `strategy`, `"spread"`
/// or `"pack"` (#2859). It's written only when it's `"pack"`, so a spec that
/// doesn't set it encodes as before; `PlacementSpec` refuses unknown fields,
/// so an older node can't read one that does, and this release's state bump
/// already keeps an older node out of the cluster.
/// One injection, one id (#2876): `FaultRule` and `FaultSummary` carry an
/// optional `injection` stamp and the summary an optional `nodes` list; a
/// forwarded `POST /v1/fault` takes `injection_node` and `injection_id`,
/// and `DELETE /v1/fault` takes them and `node` (#2877). The summary's
/// `FaultBrief` carries an optional `injection` and `AppsSection` an
/// optional `namespace`, read by `GET /v1/cluster/summary?namespace=NS`
/// (#2878). None needs a bump: the registry is in memory only, these cross
/// the wire only as JSON that ignores unknown fields and defaults missing
/// ones, and the council's node-fault reservation is unchanged.
/// A `set_env` proposal kind (#2858): `ProposalKind::SetEnv` in council
/// state, and `RequestKind::SetEnv` with the request's `set` and `unset` on
/// `POST /v1/proposals`. An older node can't read the kind; this release's
/// state bump already keeps it out of the cluster.
/// `SkipReason` in a job definition's `skipped` occurrence has `overlap` and
/// `unknown_outcome` variants, each naming the run that held a cron
/// occurrence back, and applying a `JobWrite::Fire` that such a run holds
/// back now records the skip (#2879). An older node can't read the variants
/// and applies the same entry differently; this release's state bump already
/// keeps it out of the cluster.
/// `GET /v1/version` carries an optional `runc_version`, and a process
/// owner's exec answer an optional `runc_missed_exit` (#2897). Neither needs
/// a bump: both are JSON read with missing fields defaulted and unknown ones
/// ignored, and neither is stored.
///
/// The 0.4.0 train, "The front door" (64/80): one more bump on top of the
/// one above, which shipped in 0.3.6. ACME certificates for the ingress
/// (#1667): `DesiredState::acme` (settings, the sealed account, pending
/// HTTP-01 challenges, issued certificates with sealed keys, and failure
/// records) and the `RaftRequest::Acme` entry that changes it. The leader's
/// `SecurityView` carries the ACME state, less the account, for nodes with
/// no Raft seat (#2751), and only when the node's generation is behind.
/// `AcmeState` records account failures and a CA pause, `AcmeAccount` the
/// contact on file, and `AcmeChange` gains `AccountFailed`, `PauseCa` and
/// `Forget` (review of #2740). Each Bun records the spec it last deployed
/// for each app in `{records_dir}/apps/{namespace}__{app}.json`, which
/// adoption reads after a restart (#2802); a node of an older state version
/// never sees it, because this bump refuses that node's data directory.
/// The image catalogue stores its tables as `BTreeMap`s, so they serialise
/// in a fixed order, and `RaftRequest::PruneTag` untags what `[images]
/// keep_tags` retention finds beyond a repository's newest tags (#2539). An
/// older node can't read the entry or the reordered snapshot; this bump
/// already keeps it out of the cluster.
/// `StopPolicy::signal` is optional in every `OciSpec` (instance records,
/// runtime intents, process owner records), left out when unset, and a
/// runtime intent gains `image_stop_signal`, the image's `STOPSIGNAL`, left
/// out when unset (#1309). The intent's own `version` stays 5: an older
/// binary refuses an intent that carries the new field, and this bump
/// already refuses its data directory.
/// `RaftRequest::RevisionFenced` carries a stored-spec change (`relish
/// scale`, `relish set env`) fenced on the app's revision, and
/// `CouncilResponse::RevisionMoved` answers one built from a spec that has
/// changed since (#2872). An older node can't read the entry; this bump
/// already keeps it out of the cluster.
/// The health lifecycle (#634): `HealthSpec`, inside every `AppSpec` in
/// council state, instance records and `POST /v1/apply`, has an optional
/// `path` (a `tcp` check has none), `protocol` values `tcp` and `exec`, and
/// optional `command`, `startup_timeout`, `restart_after` and `restart`.
/// An older node can't read a spec without a path or with the new
/// protocols; this bump already keeps it out of the cluster. Each
/// instance's status (`/v1/status`, the cluster status relay) also gains
/// an optional `health` object and `runtime_state`, its `state` says
/// `starting`, `ready` or `not-ready` where it said `health-wait`, `running`
/// or `unhealthy` (an older reader counts no instance as running), and
/// decisions gain the `health.*` rules
/// and a `probe_output` evidence key: both additive JSON an older reader
/// ignores, recorded here with the rest of #634.
///
/// Failover addresses (#2109): `DesiredState::addresses` (each declared
/// address, its holder and generation, with no serde default) and the
/// `RaftRequest::Address` entry that changes it; `[address.<name>]` in an
/// applied config; the leader's `POST /v1/addresses/renew` and
/// `/v1/addresses/release` between nodes; and `front_door` in the cluster
/// summary's leader view. An older node can't read the entry or the
/// snapshot; this bump already keeps it out of the cluster.
///
/// Reporting connections (#2605): a worker keeps one connection open to the
/// leader's report listener and sends every report over it, each frame
/// acknowledged before the next. A frame is unchanged, but a listener from
/// before serves one frame a connection, so a newer worker would see each
/// reused connection closed under it; and a newer listener checks the CRL
/// per frame, which an older one, trusting its handshake, doesn't. This
/// bump already keeps an older node out of the cluster. An open connection
/// rechecks only the CRL and its leaf certificate's expiry before each
/// frame, not a CA rotation: a worker whose CA was rotated out keeps
/// reporting over a connection it already holds until the listener closes
/// it, at most `SERVER_CONNECTION_MAX_AGE` (60 s) after it opened.
///
/// 0.4.1 (65/81): one bump for the whole release, made by its first wire or
/// state change. Each later 0.4.1 change adds its line below this one.
/// An agent token's fault grant (#2845): `ApiToken::fault_grant`, the
/// person who minted it, in the council's security state; and a fault's
/// `author` (its token's kind and an agent's sponsor) in `FaultRequest`,
/// the fault registry's `FaultRule` and every `FaultSummary` nodes exchange
/// when they route, list or clear faults.
/// Managed-volume removal (#2121): `managed_volumes` and `stopped` in the
/// desired-apps answer (`DesiredAppEvidence`), which a node reads before it
/// removes a volume, and `retiring` in a volume's provisioning record. An
/// older leader leaves `managed_volumes` out, which would read as no app
/// declaring any volume, so its answer must never reach a newer node.
/// A sidecar's own stop settings (#1315): `stop_signal`, `stop_grace`,
/// `pre_stop` and `pre_stop_timeout` on `SidecarSpec`, in every applied
/// config the council stores and every app spec nodes exchange, and the
/// stop policy they make in a sidecar's runtime spec and adoption record.
/// An older node refuses a spec with the fields; this bump already keeps
/// it out of the cluster.
/// A fault's type as data (#2353): `FaultSummary`, each row of `GET
/// /v1/fault` and of a routed injection's answer, carries a required
/// `kind`, the fault's `FaultType`, beside the `fault_type` text. The
/// replica rail counts a peer's pauses and recent kills from it, and `relish
/// wtf` and `relish agent` read what a fault does from it, instead of
/// parsing the text. A list without `kind` doesn't decode, so a node from
/// before can't hand the rail a list it would misread as "nothing out of
/// service"; the 0.4.1 bump already keeps that node out of the cluster.
/// Leader-coordinated rollouts (#1776): `AppRollouts::active`, `history`
/// and `generation` in the council's rollout records, and the
/// `RaftRequest::RolloutsAdvanced` entry that changes them. An older node
/// can't read the entry; this bump already keeps it out of the cluster.
/// Ended rollouts kept as summaries (#3077): `AppRollouts::history` holds
/// `RolloutSummary` entries (id, version, kind, budget, times, outcome and
/// step and node counts) instead of whole `ClusterRollout`s with their
/// steps; and `GET /v1/deploys/history` serves them as `rollouts`, with the
/// rollout in flight as `rollout_in_flight`.
/// Cold moves (#657): `DesiredState::moves` (every move record and each
/// moved replica's ownership epoch) and the `RaftRequest::Move` entry that
/// changes it (`Resolve` and the `Released` phase from the step's review);
/// `epochs`, `moves` and `move_generation` in `NodeAssignments`, and
/// `POST /v1/moves/report` between nodes. A node's `move-fence.json` is new
/// durable node state at schema 1, with the council generation it belongs
/// to. Its follow-ups (#3099): `MoveChange::Request::council_id` and
/// `Moves::council_id`, which `move_generation` now includes with the
/// recovery id; and the fence's `left` list of councils it won't bind to
/// again (until 30 answers in a row name one). `LocalDiagnosticSnapshot`
/// carries the node's `move_fence` problem for `relish wtf`.
/// Step 2 adds `MoveRecord::carries_volumes` and `volumes`, the
/// `Imported`, `Importing` and `Refused` reports, the request's `transport`,
/// `MoveChange::Progress` and `MoveRecord::imported_bytes`,
/// each order's `volumes` and `peer`, and the node-to-node
/// `GET /v1/moves/{id}/volumes[/chunk]` a target fetches a source's frozen
/// copy over.
/// Step 3 adds the source's tombstone ledger, `move-tombstones.json` in a
/// node's state directory (schema 1).
/// It also adds each file entry's `allocated` bytes and `size_bytes` to a
/// volume manifest (under its digest), `size_bytes` to the import receipt,
/// `MoveRecord::sized_volumes` and `MoveOrder::sized`, and drops the
/// `SizedVolume` refusal: every backend moves. Step 4 adds
/// `DrainRecord::move_volumes` and `RaftRequest::DrainStart::move_volumes`
/// (`relish drain --move-volumes`), `DrainStatus::moving_cold`, and a
/// `StepHolder::Move` step in an app's `rollouts.relocating` for every cold
/// move, `DrainStatus::released` and `move_volumes`, and the `cause` of a
/// move (`MoveChange::Request`, `MoveRecord`, each `moving_cold` entry):
/// an operator, or a drain of a node.
/// The import floor's review (#3138) adds the source's `Hashing` report and
/// a `202 Accepted` answer from `GET /v1/moves/{id}/volumes`, and
/// `MoveChange::Alive`, which moves a record's clock while its source hashes.
///
/// The cordon record (#2106): `DesiredState::cordons` (no serde default),
/// each mark with its `set_by` and `set_at_unix_ms`, `RaftRequest::Cordon`
/// and `Uncordon`, and `UnplacedReason::EveryNodeCordoned`. An older node
/// can't read the entry or the snapshot; this bump already keeps it out.
/// Drains (#656): `DesiredState::drains` (no serde default), the `drain`
/// cordon reason, and `RaftRequest::DrainStart`; and
/// `DrainStatus::stopping` and `awaiting_report`, which a follower relays
/// from the leader's answer to `GET /v1/nodes/{node}/drain`.
/// One budget for drains and rollouts (#3098): `AppRollouts::relocating`,
/// the replica steps a drain (and later a move) holds, and
/// `RolloutAdvance::relocate` and `relocated`, which grant and release them
/// inside the `RolloutsAdvanced` entry. An older node would drop the steps
/// from the entry and stop a drain's replicas with no leave; this bump
/// already keeps it out of the cluster.
/// Uncordon in one entry (#3098): `RaftRequest::Uncordon` of the operator's
/// reason also ends the node's drain, and `RaftRequest::DrainEnd`, which
/// earlier 0.4.1 train builds wrote, is gone. A council log holding one
/// doesn't load; before 1.0 that cluster starts fresh.
/// A drain's job work (#3098): `NodeSyncResponse::live_chunks`, a map
/// from batch id to the chunks the node still runs, required in every
/// node's answer to the leader's task sync, so a leader can't take an
/// answer without it for "runs nothing"; and
/// `DrainStatus::job_chunks_running`, one entry per run, relayed like the
/// two above. Both were single numbers in the train's builds between
/// #3125 and this change; a node from one of those can't sync with a
/// leader from after it, or the other way round.
/// Drains in the timeline (#659): the `drain` event kind, which nodes
/// exchange in `GET /v1/events` and a follower can't decode before this
/// release. Nothing durable carries it: the audit log never records one.
/// Moves in the timeline (#659): the `move` event kind, exchanged and
/// undecodable before this release in the same way, and as little durable.
/// One record for a forwarded call (#3143): a follower's forward to the
/// leader carries `x-reliaburger-forwarded-client`, and the leader's answer
/// `x-reliaburger-audited-by` once it has recorded the call; a follower that
/// gets it records nothing. Neither header changes what an older node does,
/// and this bump already keeps one out of the cluster.
/// An event's recorder (#3170): `ClusterEvent::recorder`, optional, on
/// cluster-wide `GET /v1/events` answers and the live event stream, which
/// order and deduplicate one node's events by it. A peer's own answer
/// leaves it out, so an older peer's answer still merges.
/// The OS rollout drains through drain records (#661): `OsNodePhase`
/// gains `DrainStalled` and `OsNodeRecord` a required `skip_drain`, in
/// `DesiredState::os_rollout` and `GET /v1/os/rollout`; `DrainRecord` a
/// required `owner` (`DrainOwner`), which `DrainStatus` carries too, in
/// `GET /v1/nodes/{node}/drain` (relayed from the leader) and `relish
/// drain status -o json`. An older node can't read them.
/// What a rollout is doing with a node it drains (#661, the review of
/// #3196): `DrainStatus` gains `rollout_hold` (`RolloutHold`), in the same
/// relayed `GET /v1/nodes/{node}/drain`, and `RolloutWait` gains
/// `os_rollout`, in the app views and deploy history a leader answers.
/// Both are computed on demand and never stored, and both are left out
/// when there's nothing to say, so an operator's drain reads as before.
/// A sidecar's own health check (#1315, #3089): `health` on `SidecarSpec`,
/// in every applied config the council stores and every app spec nodes
/// exchange, and `not_ready`, a new `SidecarState` in `/v1/status`
/// instance rows. An older node refuses a spec with the field, and an older
/// `relish` a status row with the state; the 0.4.1 bump already keeps that
/// node out of the cluster.
///
/// 0.4.2 (66/82): the protocol bump is made by the release's first wire
/// change and the state bump by its first state change. Each later 0.4.2
/// change adds its line below this one.
/// A replica no node can take a replacement for (#3218): `DrainStatus`
/// gains a required `waiting` (`WaitingWorkload`), in the relayed `GET
/// /v1/nodes/{node}/drain` and `relish drain status -o json`. A 0.4.2
/// `relish` or leader can't read a 0.4.1 Bun's answer, which has no
/// `waiting` (a follower relays the leader's bytes unread); this bump keeps
/// the two out of one cluster.
/// The writer lease (#2114): a new node-to-leader request,
/// `POST /v1/moves/writer-leases/renew` (`WriterRenewRequest` and
/// `WriterRenewAnswer`), and a `writer_lease` flag in the `OciSpec` a
/// workload owner's record and a runc intent keep on disk. A 0.4.1 leader
/// has no such route; a 0.4.1 owner reads no such flag and would run a
/// protected workload unfenced. Both sit under this release's bump.
/// A recovered council holds writer-lease grants (#3285): council state
/// gains `recovered_council` (left out when empty), the Raft log gains
/// `RaftRequest::RecoveryGrantHoldServed`, and `WriterRefusal` gains
/// `RecoveryHold` in the renewal's answer. A 0.4.1 node can't apply the
/// new entry or read the new refusal; both sit under this release's bump.
/// Renewals carry the council's recovery epoch (#3294): `WriterRenewRequest`
/// and `WriterRenewAnswer` gain a required `recovery_epoch` (#3313 made
/// the request's required too), and `WriterRefusal` gains `OlderCouncil`; the workload
/// owner's `lease` request gains `recovery_epoch` (defaulted) and its
/// command line `--writer-lease-recovery-epoch`. A 0.4.1 node can't read
/// the new answer; this rides on the release's protocol bump (65 -> 66).
/// An app with a standby only where its lease holds (#3284): the
/// postcard-encoded `NodeCapabilityReport` gains `writer_lease` in
/// `NodeCapabilities`, and the stored `UnplacedReason` gains
/// `NoWriterLease`, in council state and in every answer that carries an
/// `Unschedulable`. A 0.4.1 leader can't decode a 0.4.2 node's capability
/// report, and a 0.4.1 `relish` can't read the new reason; both sit under
/// this release's bump.
/// Bun keeps the newest council recovery epoch it has heard in
/// `writer-lease/recovery-epoch.json` under its data directory (#3313),
/// scoped to the kernel boot; it isn't council state, and a file from
/// another boot loads as 0.
/// A drain started again keeps its cordon mark (#3206): no field changes,
/// but the state machine stores another value. After `DrainStart` on a
/// node the same setter is already draining, the node's drain mark keeps
/// its first `set_at_unix_ms`, where 0.4.1 stored the new start. Two
/// replicas applying one log would store different marks, so this makes
/// the release's state bump (81 -> 82).
/// Standby copies (#2114): `AppSpec::standby` (`[app.x.standby]` with
/// `max_loss`), in every applied config the council stores (state); a
/// node's share keeps only the protection marker below.
/// `DesiredState::standbys` (no serde default): a cluster-wide
/// `last_generation` and each app's `StandbyRecord` (home, ordinal and
/// ownership epoch, node, generation, phase, last and base cut with their
/// sequence, room), forgotten with the app or its `[standby]`; and
/// `RaftRequest::Standby`, the leader's entries that assign, cut, lose and
/// clear a standby (state). `UnplacedReason::NoVolumeSnapshots`, appended
/// last, in the scheduler's stored reasons (state). An older node can't
/// read the entry or the snapshot; the release's bumps already keep it out.
/// A node's share of the app carries only that it's standby-protected (the
/// window normalised, `StandbySpec::protection_marker`), and so does its
/// rollout fingerprint: a protected replica starts under the writer lease
/// (#3263), so declaring or removing `[standby]` rolls each replica once.
/// The window and everything else about the copy reach the home and the
/// standby as a per-node order in the placement poll, as their moves do
/// (the copy loop adds it), so changing them restarts nothing.
/// `NodeCapabilities::volume_snapshots`, in every capability report a node
/// sends the leader (protocol): postcard has no field names, so a 0.4.1
/// leader can't decode a 0.4.2 node's report, or the other way round.
/// The standby copy (#2114): `NodeAssignments::standbys`, each node's
/// `StandbyOrder`s in the placement poll, and three node-to-node endpoints,
/// `POST /v1/standby/cut`, `GET /v1/standby/stream` (a framed `btrfs send`
/// stream) and `POST /v1/standby/report` (protocol). On a node's disk,
/// `<volumes>/.standby-cuts/` with each cut's `*.taken.json`, and
/// `<volumes>/.standby/` with each received cut's `*.receipt.json` (schema
/// 1), are new node state. The release's 66/82 bumps keep older nodes out
/// of a cluster that has any of them.
/// Seeing a standby (#2114): `NodeAssignments::standby_standing` in the
/// placement poll (protocol) and `LocalDiagnosticSnapshot::archives_volumes`
/// in `GET /v1/diagnostics`, both required; and `DesiredAppEvidence::standby`
/// in the desired-apps answer, with its `seeding_for_secs` and
/// `new_volume`, left out when unset. The release's bumps keep older nodes
/// out; an older `relish` ignores the fields it doesn't know.
/// Failover (#2114): `RaftRequest::Failover` (`FailoverChange`), the
/// leader's entry that fails a replica over onto its standby; `MoveMode`
/// gains `failover`, `MoveCause` gains `failover`, and `MoveRecord` keeps a
/// failover's `FailoverFacts` (left out when unset); `Moves::failed_over`,
/// defaulted and left out when empty; `StandbySpec::failover` (`"auto"`, the
/// default and left out, or `"manual"`) in every stored spec (state). In
/// the placement poll, `MoveOrder::failover_cut` and `StandbyOrder::base`,
/// left out when unset (protocol); a new admin route,
/// `POST /v1/volumes/failover`. On the new home's disk a failover's receipt
/// beside the volume names `standby-cut:<cut>` where a move's names a
/// manifest digest. All under this release's 66/82 bumps.
/// The volume's identity (#2114, review of #3288):
/// `StandbyRecord::last_whole_cut` and `StandbyCut::volume_ids`, both
/// required, in council state and its Raft entries (state); `volume_ids` in
/// the cut a home answers and in `POST /v1/standby/report` (protocol), and
/// each `ReceivedVolume::identity` in a standby's receipts and the
/// `*.taken.json` marks (node state). A managed volume's record gains a
/// required `identity` (node state): a node with volumes from before it
/// can't read their records, which a fresh node never has.
/// `StandbyRecord::new_volume_in_place` (state) and
/// `StandbyOrder::{keep_cut, held_back}` in the placement poll (protocol),
/// all required.
/// A cordoned node with no fresh report (#3215): `ClusterCapacity` gains
/// `not_reporting_cordons`, defaulted and left out when empty, in `GET
/// /v1/cluster/capacity`. An older `relish` ignores it and shows such a
/// node uncordoned, as before; the bump above keeps old nodes out anyway.
/// An OS rollout's steps (#3212): `OsRollout` gains a required `steps`
/// (`OsRolloutStep`), in `DesiredState::os_rollout`, its history, the
/// `OsRolloutStart` and `OsRolloutUpdate` entries and `GET /v1/os/rollout`.
/// A 0.4.1 node can't read a record without it; the bump above keeps one
/// out.
/// An app's replicas a drain can't replace (#3238): `DesiredAppEvidence`
/// gains `drain_waiting`, defaulted and left out when empty, in `GET
/// /v1/diagnostics/apps`. It denies unknown fields, so a 0.4.1 `relish` can't
/// read a 0.4.2 answer for an app that has some; the bump above covers it.
/// A copy a moved or failed-over volume's target owes (#3320): the node
/// writes `<volume>.move-owed.json` beside the volume (schema 1, the move
/// and the epoch) until the copy is switched in, and won't make that volume
/// meanwhile (node state). `ManagedVolumeRecord::owed_copy`, left out when
/// unset, in `GET /v1/volumes`. An older node doesn't know the file; the
/// release's bumps keep it out.
/// What set a tombstone aside (#3353): the tombstone ledger's entries gain
/// `failover`, defaulted and left out when false (node state, schema 1
/// still), and `ManagedVolumeRecord` gains `tombstone` (`move` or
/// `failover`), left out when unset, in `GET /v1/volumes`. The release's
/// bumps cover both.
///
/// How old a node's report is (#3373): `NodeCapacity` gains
/// `report_age_ms`, defaulted and left out when absent, in `GET
/// /v1/cluster/capacity`. An older reader ignores it and a newer one reads
/// an older leader's answer without it, so it needs no bump.
///
/// Sealed volume archives (#2115): archive manifest schema 2 and the
/// sealed archive envelope live in the object store, not in the wire or
/// state formats, and carry their own versions (`MANIFEST_SCHEMA` and
/// `SEAL_VERSION` in `grill::archive`), which a restore checks by name.
/// Archives are how data crosses releases, so they need no bump here.
/// Resilience goals (#631): `PlacementSpec` gains `survive_node_loss` and
/// `spread_across`, in every applied config the council stores (state).
/// A node gets the full spec and strips them from its share, so they
/// never change what it runs.
/// A 0.4.1 binary can't read state that holds one, so this rides on the
/// release's state bump (81 -> 82), which #3206 made. `GET
/// /v1/resilience` is new; an older leader answers it 404.
/// A copy's entries (#3176): `MoveReport::Importing` gains a required
/// `entries` (protocol), and `MoveChange::Progress` a required `entries`
/// and `MoveRecord` `imported_entries` (state). All under this release's
/// bump.
/// A transfer note for people (#3178): `MoveChange::Counted` and
/// `MoveRecord::transfer` (state), and `ColdMoveWorkload::transfer` in the
/// relayed `GET /v1/nodes/{node}/drain` (protocol). Under the same bump.
/// Transfer attempts (#3175): `MoveReport::Hashing` and `Importing` gain a
/// required `started_at_unix_ms` (protocol); `MoveChange::Progress` gains
/// `started_at_unix_ms` and `Transfer` gains `attempt`,
/// `started_at_unix_ms` and `hashing_started_at_unix_ms` (state). Under the
/// same bump.
///
/// Restores (#2115): `MoveRecord` and `MoveChange::Request` gain `restore`,
/// `MoveMode` gains `restore`, `MoveChange` gains `RestoreFailed` (state);
/// `MoveOrder` gains `restore` and `MoveReport` gains `RestoreFailed`
/// (protocol). All under this release's bump.
/// The assessment knows standbys (#3305): `Replacement` gains `fails_over`,
/// `waits_for_volume` gains `no_failover` and `by_hand` (both required), and `DataOutcome` gains `standby_copy`, in `GET /v1/resilience`
/// (a follower forwards the leader's answer) and `relish inspect -o json`.
/// An older reader can't decode the new variants; the bump above covers it.
/// A restore's wait for its home's writer lease (#2114): `RestoreSource`
/// gains `writer_lease_until_unix_ms` (defaulted, left out when absent) and
/// `MoveChange` gains `WriterLeaseWait` (state), in council state and `GET
/// /v1/moves`. A 0.4.1 node can't apply the entry; under the same bump.
///
/// Recovery rehearsals (#632): `DesiredState::rehearsals` and
/// `RaftRequest::Rehearsal` (state); `AppSpec::restore_from`, which a
/// scratch copy's assignment carries to its node, the `rehearsal` event
/// kind in `/v1/events`, `DesiredAppEvidence::last_rehearsal` and the
/// `/v1/rehearsals` routes (protocol); and a test volume's `seeded` flag in
/// the node's test-storage journal (node state). All under this release's
/// bump.
///
/// Holding a volume app after a council recovery (#3309):
/// `DesiredState::volume_holds` (state), which entering a recovery epoch
/// fills and `AppStop` and `AppDelete` empty for their app;
/// `NodeAssignment::existing_volumes_only` on `GET /v1/placements/{node}`
/// (protocol), which a 0.4.1 node would ignore and start the app empty;
/// `DesiredAppEvidence::volume_held_on` in `GET /v1/diagnostics/apps`,
/// which denies unknown fields; and `RaftRequest::VolumeHoldsReleased`,
/// which the leader writes once a held node runs the app or stops being its
/// home. The two state fields are required, not defaulted. All under this
/// release's bump.
///
/// A moved volume's owner (#3329): `VolumeManifest` gains `owner`, which
/// its digest covers, in a cold move's `GET /v1/moves/{id}/volumes`
/// (protocol). Under this release's bump.
///
/// A failed-over volume's owner (#2114): `CutTaken` gains `volume_owners`
/// in `POST /v1/standby/cut` (protocol), and the home's `TakenCut` and the
/// standby's `ReceivedVolume`, both denying unknown fields, gain the owner
/// on disk (state). All under this release's bump.
///
/// Host-path volumes that hold devices (#3336): `VolumeSpec` gains
/// `holds_devices`, defaulted and left out when false, in every applied config
/// the council stores (state) and every node's share of an app (protocol).
/// It denies unknown fields, so a 0.4.1 node can't read a spec that sets
/// it; under this release's bumps.
///
/// 0.4.3 (67/83): one bump of each number for the whole release, made by
/// its first change that needs one. Each later 0.4.3 change adds its line
/// below this one.
/// A forced drain stops a replica no other node can take (#3227):
/// `ForcedStop` gains a required `reason` and `Blocker` the `no_node`
/// variant, in council state (`DrainRecord::forced_stops`) and in
/// `DrainStatus::stopped`. It also gains a required `replicas_at_stop`,
/// the app's count when the drain stopped the replica, which a scale-down
/// is measured against (review of #3227). A 0.4.2 council can't read a
/// forced stop with either, and a 0.4.3 one can't read one without, so
/// this makes the
/// release's state bump (82 -> 83). The protocol moves with it (66 -> 67)
/// for the release's wire changes, listed below as they land.
/// `max_loss` is a limit the council keeps (#3385). No field changes, but
/// four meanings do: a stored `max_loss` under 180 s no longer parses; the
/// council refuses an automatic failover that may lose more than
/// `max_loss`; a move's `loss_bound_ms` counts the whole 60 s of the writer
/// lease, not 55; and a standby reports its copy as `stale` once it's late
/// or too old, with `taken_at_unix_ms` no later than when it first asked
/// for that cut.
/// `DesiredAppEvidence` gains an optional `force_stopped_on` (#3367), which
/// a 0.4.2 reader of `GET /v1/diagnostics/apps` refuses.
/// `DeploySpec` gains an optional `max_failed_probes` (#3375), in the specs
/// the council stores and sends to nodes. It denies unknown fields, so a
/// 0.4.2 node can't read a spec that sets it. `InstanceHealth` in
/// `/v1/status` gains the optional `failing_seconds`, `failed_probes` and
/// `max_failed_probes`.
/// `DesiredAppEvidence` gains an optional `volume_home_unheard`, refused the
/// same way, and `NodeStatus` an optional `labels_unheard` (#3454).
/// `StandbyEvidence`, in `GET /v1/diagnostics/apps`, gains the optional
/// `home_silent_secs`, `whole_copy` and `no_failover`, and its
/// `copy_age_secs` stops when the app's node was last heard from (#3452).
/// `StandbyRecord` gains `new_volume_on` (state), and `NodeRetirement`, in
/// council state and in the answer to `POST /v1/nodes/decommission`,
/// `held_copies_lost`. Both are required, so a 0.4.2 snapshot or retirement
/// isn't read (#3453).
/// `ClusterCapabilities`, which nodes ask each other for, gains an optional
/// `buildah` (#3442). A reader without it ignores it, and a node that doesn't
/// send it counts as one that didn't say.
///
/// Bumping either number makes the checked-in gossip and Raft fuzz seeds
/// stale: run `make fuzz-corpus-seed` in the same change (#1941). Keep the
/// two fields directly inside the braces: the release scripts read them with
/// a regex.
pub const CURRENT: Compatibility = Compatibility {
    protocol: 67,
    state: 83,
};

/// Name of the durable format stamp at the root of a node's data directory.
pub const STATE_STAMP: &str = "state-format.json";

/// Prefix of the temporary file the stamp is written through. A crash before
/// the rename leaves one behind; the next start removes it rather than
/// mistaking it for unversioned state.
const STAMP_TEMPORARY_PREFIX: &str = ".state-format-";

/// Where the compatibility policy every refusal points to lives.
pub const POLICY_URL: &str = "https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#compatibility-before-100";

/// This binary as a refusal names it: `reliaburger v0.1.1 (3fcb1fd)`, or
/// just the version when the build didn't know its commit.
pub(crate) fn this_binary() -> String {
    use crate::upgrade::version::{build_commit, compiled_version, describe};
    format!(
        "reliaburger {}",
        describe(&compiled_version(), build_commit())
    )
}

/// A format cannot be safely admitted or opened.
///
/// Every message leads with what was found and what this binary needs,
/// because `journalctl` cuts a long line at the terminal's width. The
/// remedy and the policy link follow.
#[derive(Debug, thiserror::Error)]
pub enum CompatibilityError {
    /// The other side (a peer, a joining node, a candidate binary) speaks a
    /// different protocol or storage generation.
    #[error(
        "incompatible cluster formats: found protocol {}, state {}; this binary ({}) needs protocol {}, state {}. \
         Pre-1.0 builds don't migrate or mix formats: run the same reliaburger release on every node, \
         or recreate the cluster. See {POLICY_URL}",
        .found.protocol,
        .found.state,
        this_binary(),
        .expected.protocol,
        .expected.state
    )]
    Mismatch {
        /// The pair the other side advertised.
        found: Compatibility,
        /// The pair this binary requires.
        expected: Compatibility,
    },
    /// Existing state has no format stamp, so no binary vouches for it.
    #[error(
        "unversioned state at {}; this binary ({}) needs state format {} and won't adopt unstamped data. \
         Pre-1.0 builds don't migrate state: move the directory aside and recreate the cluster. See {POLICY_URL}",
        .0.display(),
        this_binary(),
        CURRENT.state
    )]
    DevelopmentState(std::path::PathBuf),
    /// The stamp was written by a binary with a different state format.
    #[error(
        "incompatible state format: found {found}; this binary ({}) needs {expected}. \
         Pre-1.0 builds don't migrate state: run the reliaburger release that wrote {}, \
         or move the data aside and recreate the cluster. See {POLICY_URL}",
        this_binary(),
        .stamp.display()
    )]
    StateMismatch {
        /// The stamp file that was read.
        stamp: std::path::PathBuf,
        /// The state format the stamp records.
        found: u32,
        /// The state format this binary writes.
        expected: u32,
    },
    /// The stamp exists but can't be read as a format number.
    #[error(
        "unreadable state format stamp at {}; this binary ({}) needs state format {}. \
         Pre-1.0 builds don't migrate state, and a hand-written stamp won't make the data compatible: \
         run the reliaburger release that wrote it, or move it aside and recreate the cluster. See {POLICY_URL}",
        .0.display(),
        this_binary(),
        CURRENT.state
    )]
    InvalidState(std::path::PathBuf),
    /// A filesystem operation failed without permission to reinterpret the data.
    #[error("state compatibility I/O failed: {0}")]
    Io(std::io::Error),
}

crate::error_chain::cause_from!(CompatibilityError::Io(std::io::Error),);

impl Compatibility {
    /// Reject formats that do not explicitly match this binary's contract.
    pub fn require_current(self) -> Result<(), CompatibilityError> {
        if self == CURRENT {
            Ok(())
        } else {
            Err(CompatibilityError::Mismatch {
                found: self,
                expected: CURRENT,
            })
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateStamp {
    format: u32,
}

/// Validate durable state before opening any subsystem, or stamp a fresh directory.
///
/// A freshly enrolled identity may precede first boot. All other unmarked state
/// is refused without modification. This performs blocking filesystem I/O.
pub fn ensure_state_compatible(directory: &Path) -> Result<(), CompatibilityError> {
    std::fs::create_dir_all(directory)?;
    let stamp = directory.join(STATE_STAMP);
    match std::fs::symlink_metadata(&stamp) {
        Ok(metadata) => {
            if !metadata.is_file() || metadata.len() > 4096 {
                return Err(CompatibilityError::InvalidState(stamp));
            }
            let mut bytes = Vec::new();
            std::fs::File::open(&stamp)?
                .take(4097)
                .read_to_end(&mut bytes)?;
            let decoded = serde_json::from_slice::<StateStamp>(&bytes)
                .map_err(|_| CompatibilityError::InvalidState(stamp.clone()))?;
            if decoded.format != CURRENT.state {
                return Err(CompatibilityError::StateMismatch {
                    stamp,
                    found: decoded.format,
                    expected: CURRENT.state,
                });
            }
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(STAMP_TEMPORARY_PREFIX))
        {
            // A stamp a crash interrupted before its rename (#2053).
            std::fs::remove_file(entry.path())?;
            continue;
        }
        if entry.file_name() != "identity" || !file_type.is_dir() {
            return Err(CompatibilityError::DevelopmentState(
                directory.to_path_buf(),
            ));
        }
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(STAMP_TEMPORARY_PREFIX)
        .tempfile_in(directory)?;
    let bytes = serde_json::to_vec(&StateStamp {
        format: CURRENT.state,
    })
    .map_err(std::io::Error::other)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&stamp)
        .map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crash between creating the stamp's temporary file and renaming it
    /// leaves the temporary file behind. The next start must still see a
    /// fresh directory, stamp it and clear the leftover.
    #[test]
    fn a_stamp_left_half_written_by_a_crash_does_not_block_the_next_start() {
        let directory = tempfile::tempdir().unwrap();
        let leftover = tempfile::Builder::new()
            .prefix(STAMP_TEMPORARY_PREFIX)
            .tempfile_in(directory.path())
            .unwrap();
        let (_, leftover_path) = leftover.keep().unwrap();

        ensure_state_compatible(directory.path()).unwrap();

        assert!(directory.path().join(STATE_STAMP).is_file());
        assert!(!leftover_path.exists());
    }

    /// Only the stamp's own leftovers are ignored: any other file still
    /// means unversioned state.
    #[test]
    fn a_foreign_file_still_counts_as_unversioned_state() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(".tmpabc123"), b"x").unwrap();
        assert!(matches!(
            ensure_state_compatible(directory.path()),
            Err(CompatibilityError::DevelopmentState(_))
        ));
    }

    #[test]
    fn fresh_state_gets_a_durable_stamp_that_allows_restart() {
        let directory = tempfile::tempdir().unwrap();
        ensure_state_compatible(directory.path()).unwrap();
        std::fs::write(directory.path().join("node-state"), b"keep").unwrap();
        ensure_state_compatible(directory.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(directory.path().join(STATE_STAMP))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn development_state_is_never_stamped_or_modified() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("old-snapshot");
        std::fs::write(&old, b"keep").unwrap();
        assert!(matches!(
            ensure_state_compatible(directory.path()),
            Err(CompatibilityError::DevelopmentState(_))
        ));
        assert_eq!(std::fs::read(old).unwrap(), b"keep");
        assert!(!directory.path().join(STATE_STAMP).exists());
    }

    #[test]
    fn future_or_corrupt_stamps_are_preserved_and_refused() {
        for bytes in [
            b"broken".as_slice(),
            br#"{"format":999}"#,
            br#"{"format":1}"#,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let stamp = directory.path().join(STATE_STAMP);
            std::fs::write(&stamp, bytes).unwrap();
            assert!(ensure_state_compatible(directory.path()).is_err());
            assert_eq!(std::fs::read(stamp).unwrap(), bytes);
        }
    }

    #[test]
    fn enrolment_identity_can_precede_first_boot() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("identity")).unwrap();
        ensure_state_compatible(directory.path()).unwrap();
    }

    /// The generations before task arrays. There's no compatibility before
    /// 1.0.0, so nodes and data from then are refused, not migrated.
    const BEFORE_TASK_ARRAYS: Compatibility = Compatibility {
        protocol: 46,
        state: 63,
    };

    #[test]
    fn peers_and_state_from_before_task_arrays_are_refused() {
        assert!(BEFORE_TASK_ARRAYS.require_current().is_err());
        let directory = tempfile::tempdir().unwrap();
        let stamp = directory.path().join(STATE_STAMP);
        let old = format!(r#"{{"format":{}}}"#, BEFORE_TASK_ARRAYS.state);
        std::fs::write(&stamp, &old).unwrap();
        assert!(matches!(
            ensure_state_compatible(directory.path()),
            Err(CompatibilityError::StateMismatch { found, expected, .. })
                if found == BEFORE_TASK_ARRAYS.state && expected == CURRENT.state
        ));
        assert_eq!(std::fs::read_to_string(stamp).unwrap(), old);
    }

    /// The generations before the appliance OS rollout and the cluster-wide
    /// council size: 0.2.4's extension point formats.
    const BEFORE_APPLIANCE: Compatibility = Compatibility {
        protocol: 55,
        state: 72,
    };

    /// 0.2.2's and 0.2.3's generation.
    const PATCH_TRAIN: Compatibility = Compatibility {
        protocol: 53,
        state: 70,
    };

    #[test]
    fn peers_and_state_from_before_the_appliance_train_are_refused() {
        assert!(BEFORE_APPLIANCE.require_current().is_err());
        assert!(PATCH_TRAIN.require_current().is_err());
        let directory = tempfile::tempdir().unwrap();
        let stamp = directory.path().join(STATE_STAMP);
        let old = format!(r#"{{"format":{}}}"#, BEFORE_APPLIANCE.state);
        std::fs::write(&stamp, &old).unwrap();
        assert!(matches!(
            ensure_state_compatible(directory.path()),
            Err(CompatibilityError::StateMismatch { found, expected, .. })
                if found == BEFORE_APPLIANCE.state && expected == CURRENT.state
        ));
        assert_eq!(std::fs::read_to_string(stamp).unwrap(), old);
    }

    /// 0.3.2's and 0.3.3's generation, which 0.3.4's audit fixes left
    /// behind (#2367's snapshot chunks, among others).
    const BEFORE_AUDIT_FIXES: Compatibility = Compatibility {
        protocol: 61,
        state: 76,
    };

    #[test]
    fn peers_and_state_from_0_3_3_are_refused() {
        assert!(BEFORE_AUDIT_FIXES.require_current().is_err());
        let directory = tempfile::tempdir().unwrap();
        let stamp = directory.path().join(STATE_STAMP);
        let old = format!(r#"{{"format":{}}}"#, BEFORE_AUDIT_FIXES.state);
        std::fs::write(&stamp, &old).unwrap();
        assert!(matches!(
            ensure_state_compatible(directory.path()),
            Err(CompatibilityError::StateMismatch { found, expected, .. })
                if found == BEFORE_AUDIT_FIXES.state && expected == CURRENT.state
        ));
        assert_eq!(std::fs::read_to_string(stamp).unwrap(), old);
    }

    #[test]
    fn peers_and_state_from_before_the_decaying_histogram_are_refused() {
        // #654's head wrote task-array snapshots without the recent histogram.
        const BEFORE_RECENT_DURATIONS: Compatibility = Compatibility {
            protocol: 50,
            state: 67,
        };
        assert!(BEFORE_RECENT_DURATIONS.require_current().is_err());
        let directory = tempfile::tempdir().unwrap();
        let stamp = directory.path().join(STATE_STAMP);
        let old = format!(r#"{{"format":{}}}"#, BEFORE_RECENT_DURATIONS.state);
        std::fs::write(&stamp, &old).unwrap();
        assert!(matches!(
            ensure_state_compatible(directory.path()),
            Err(CompatibilityError::StateMismatch { found, expected, .. })
                if found == BEFORE_RECENT_DURATIONS.state && expected == CURRENT.state
        ));
        assert_eq!(std::fs::read_to_string(stamp).unwrap(), old);
    }

    #[test]
    fn either_format_mismatch_refuses_admission() {
        CURRENT.require_current().unwrap();
        assert!(
            Compatibility {
                protocol: CURRENT.protocol + 1,
                ..CURRENT
            }
            .require_current()
            .is_err()
        );
        assert!(
            Compatibility {
                state: CURRENT.state + 1,
                ..CURRENT
            }
            .require_current()
            .is_err()
        );
    }

    /// The first sentence, which has to survive a journal line cut at
    /// terminal width.
    fn lead(message: &str) -> &str {
        message.split(". ").next().unwrap()
    }

    #[test]
    fn protocol_refusal_leads_with_both_pairs_and_names_the_way_out() {
        let message = CompatibilityError::Mismatch {
            found: Compatibility {
                protocol: 26,
                state: 43,
            },
            expected: Compatibility {
                protocol: 27,
                state: 44,
            },
        }
        .to_string();
        assert!(
            lead(&message).starts_with(
                "incompatible cluster formats: found protocol 26, state 43; this binary (reliaburger "
            ),
            "{message}"
        );
        assert!(
            lead(&message).ends_with("needs protocol 27, state 44"),
            "{message}"
        );
        assert!(message.contains(env!("CARGO_PKG_VERSION")), "{message}");
        assert!(
            message.contains("Pre-1.0 builds don't migrate"),
            "{message}"
        );
        assert!(message.contains("recreate the cluster"), "{message}");
        assert!(message.ends_with(POLICY_URL), "{message}");
    }

    #[test]
    fn state_format_refusal_leads_with_found_and_expected() {
        let stamp = std::path::PathBuf::from("/var/lib/reliaburger/data/state-format.json");
        let message = CompatibilityError::StateMismatch {
            stamp: stamp.clone(),
            found: 43,
            expected: 44,
        }
        .to_string();
        assert!(
            lead(&message)
                .starts_with("incompatible state format: found 43; this binary (reliaburger "),
            "{message}"
        );
        assert!(lead(&message).ends_with("needs 44"), "{message}");
        assert!(
            message.contains("Pre-1.0 builds don't migrate state"),
            "{message}"
        );
        assert!(message.contains(&stamp.display().to_string()), "{message}");
        assert!(message.contains("recreate the cluster"), "{message}");
        assert!(message.ends_with(POLICY_URL), "{message}");
    }

    #[test]
    fn unreadable_and_unversioned_state_refusals_name_the_expected_format() {
        let expected = format!("needs state format {}", CURRENT.state);
        for message in [
            CompatibilityError::InvalidState("/data/state-format.json".into()).to_string(),
            CompatibilityError::DevelopmentState("/data".into()).to_string(),
        ] {
            assert!(lead(&message).contains(&expected), "{message}");
            assert!(
                message.contains("Pre-1.0 builds don't migrate state"),
                "{message}"
            );
            assert!(message.ends_with(POLICY_URL), "{message}");
        }
    }

    #[test]
    fn a_stamp_from_another_generation_reports_what_it_found() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(STATE_STAMP), br#"{"format":1}"#).unwrap();
        match ensure_state_compatible(directory.path()) {
            Err(CompatibilityError::StateMismatch {
                found, expected, ..
            }) => {
                assert_eq!(found, 1);
                assert_eq!(expected, CURRENT.state);
            }
            other => panic!("expected a state mismatch, got {other:?}"),
        }
    }

    #[test]
    fn require_current_reports_the_pair_it_was_given() {
        let found = Compatibility {
            protocol: CURRENT.protocol + 1,
            ..CURRENT
        };
        match found.require_current() {
            Err(CompatibilityError::Mismatch {
                found: reported,
                expected,
            }) => {
                assert_eq!(reported, found);
                assert_eq!(expected, CURRENT);
            }
            other => panic!("expected a mismatch, got {other:?}"),
        }
    }
}
