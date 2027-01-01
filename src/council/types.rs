/// Type definitions for the Raft council.
///
/// Defines the openraft type configuration, request/response envelopes,
/// the desired-state model that the state machine maintains, and
/// configuration knobs for tuning Raft timers.
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::io::Cursor;
use std::net::SocketAddr;

use openraft::StoredMembership;
use openraft::storage::LogState;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::config::app::AppSpec;
use crate::meat::types::{AppId, NodeId, Placement, SchedulingDecision};
use crate::pickle::types::{AttachSignature, DeleteTag, GcReport, ManifestCatalog, ManifestCommit};
use crate::sesame::types::SecurityState;

// ---------------------------------------------------------------------------
// openraft type configuration
// ---------------------------------------------------------------------------

openraft::declare_raft_types!(
    /// Raft type configuration for the council.
    ///
    /// Uses `u64` node IDs (openraft requires `Copy`), carries
    /// application-level node info in `CouncilNodeInfo`, and stores
    /// snapshots as in-memory byte buffers.
    pub TypeConfig:
        D            = RaftRequest,
        R            = CouncilResponse,
        NodeId       = u64,
        Node         = CouncilNodeInfo,
        Entry        = openraft::Entry<TypeConfig>,
        SnapshotData = Cursor<Vec<u8>>,
);

// ---------------------------------------------------------------------------
// CouncilNodeInfo
// ---------------------------------------------------------------------------

/// Application-level data attached to each Raft node.
///
/// openraft requires `NodeId` to be `Copy`, so we use `u64` internally.
/// The human-readable name (mapping to our `meat::NodeId(String)`)
/// lives here, alongside the Raft RPC address.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CouncilNodeInfo {
    /// Raft RPC address.
    pub addr: SocketAddr,
    /// Human-readable name, maps to `meat::NodeId`.
    pub name: String,
}

impl Default for CouncilNodeInfo {
    fn default() -> Self {
        Self {
            addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            name: String::new(),
        }
    }
}

impl CouncilNodeInfo {
    /// Create a new `CouncilNodeInfo`.
    pub fn new(addr: SocketAddr, name: impl Into<String>) -> Self {
        Self {
            addr,
            name: name.into(),
        }
    }
}

impl fmt::Display for CouncilNodeInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", self.name, self.addr)
    }
}

// openraft's Node trait is auto-implemented for types satisfying
// NodeEssential + Serialize + Deserialize, which CouncilNodeInfo does.

// ---------------------------------------------------------------------------
// Recovery identity (#694)
// ---------------------------------------------------------------------------

/// A random 128-bit name for one `relish council recover` run.
///
/// The recovery epoch alone can't tell two recoveries apart: two survivors
/// recovered independently from the same backup both land on the same
/// epoch. Each recovery also draws a fresh id, so two councils at one epoch
/// with different ids are recognisably a split. Serialised as 32 lowercase
/// hex digits, which survives JSON readers that round big numbers.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct RecoveryId(pub u128);

impl RecoveryId {
    /// A fresh random id from the OS-seeded thread generator.
    pub fn random() -> Self {
        Self(rand::random())
    }
}

impl fmt::Display for RecoveryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

impl Serialize for RecoveryId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for RecoveryId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() != 32 {
            return Err(serde::de::Error::custom(
                "a recovery id is 32 hexadecimal digits",
            ));
        }
        u128::from_str_radix(&text, 16)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

/// The recovery a council descends from: its epoch, and the id of the
/// recovery that started that epoch (`None` at epoch 0, which no recovery
/// started, or where the id isn't known).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryClaim {
    /// The recovery epoch.
    pub epoch: u64,
    /// The recovery that started it.
    pub id: Option<RecoveryId>,
}

impl RecoveryClaim {
    /// Whether `other` claims the same epoch from a different recovery: two
    /// councils that can't both be the real one. An unknown id never
    /// conflicts.
    pub fn conflicts_with(&self, other: &RecoveryClaim) -> bool {
        self.epoch == other.epoch
            && matches!((self.id, other.id), (Some(mine), Some(theirs)) if mine != theirs)
    }
}

// ---------------------------------------------------------------------------
// RaftRequest (log entry payload)
// ---------------------------------------------------------------------------

/// Payload written to the Raft log.
///
/// Each variant represents a mutation to the cluster's desired state.
/// The state machine applies these in order to build its in-memory view.
///
/// A field this release doesn't know stops an entry from decoding
/// (`deny_unknown_fields`, #3403). Read and dropped, it would apply here
/// without something the node that wrote it applied, and the replicas would
/// differ; a node that stops is the safer failure. The attribute covers the
/// fields written in this enum. A variant that wraps another type
/// (`Move(Box<MoveChange>)`) is as strict as that type is, so every type
/// an entry or a snapshot carries has the attribute too, and
/// `src/replicated.rs` fails the suite when one doesn't.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum RaftRequest {
    /// Register or update an application specification.
    AppSpec { app_id: AppId, spec: Box<AppSpec> },
    /// Remove an application.
    AppDelete { app_id: AppId },
    /// Scale an application to zero, keeping its specification, until it is
    /// applied again.
    AppStop { app_id: AppId },
    /// Set a cluster-wide configuration key.
    ConfigSet { key: String, value: String },
    /// Commit an image manifest to the Pickle registry catalog.
    ManifestCommit(ManifestCommit),
    /// Report that a node deleted layers during garbage collection.
    GcReport(GcReport),
    /// Delete a tag from the Pickle manifest catalog.
    DeleteTag(DeleteTag),
    /// Set an autoscale replica override for an app.
    AutoscaleOverride {
        app_id: AppId,
        replicas: u32,
        reason: String,
    },
    /// Update GitOps sync state.
    GitOpsSyncUpdate(Box<crate::lettuce::types::SyncState>),
    /// Attach a cryptographic signature to an image manifest.
    AttachSignature(AttachSignature),
    /// Set the initial SecurityState during cluster bootstrap.
    SecurityStateInit(Box<SecurityState>),
    /// Add a new join token to the security state.
    CreateJoinToken(crate::sesame::types::JoinToken),
    /// Revoke a join token, identified by hash: mark it consumed, so no
    /// node can join with it. It allocates nothing, and a token that isn't
    /// there changes nothing. `POST /v1/join-token/revoke` writes one for
    /// each of a node's unused tokens. The join itself is
    /// [`RaftRequest::ConsumeJoinToken`].
    RevokeJoinToken { token_hash: [u8; 32] },
    /// Add a new API token.
    CreateApiToken(crate::sesame::types::ApiToken),
    /// Revoke (remove) an API token by name.
    ///
    /// `now_unix_ms` is the proposer's clock, so every replica judges which
    /// Admin tokens have expired the same way when it applies the guard
    /// against revoking the last usable Admin (#2014).
    RevokeApiToken { name: String, now_unix_ms: u64 },
    /// Allocate the next certificate serial number.
    AllocateSerial,
    /// Start a secret key rotation: add a new age keypair, mark the
    /// current one as read-only.
    ///
    /// A namespace's first key (F05 I4) carries `resealed`: the namespace's
    /// stored values sealed again under the new key, applied in the same
    /// entry. Every other rotation leaves it empty.
    RotateSecretKey {
        scope: crate::sesame::types::AgeKeyScope,
        new_keypair: crate::sesame::types::AgeKeypair,
        resealed: Vec<crate::sesame::types::ResealedSecret>,
    },
    /// Finalise a secret key rotation: remove old read-only keypairs.
    FinalizeSecretRotation {
        scope: crate::sesame::types::AgeKeyScope,
    },
    /// No-op entry (used for leader commit on election).
    Noop,
    // NOTE: the log and the Raft RPC are JSON, which tags each variant by its
    // name, so renaming a variant changes the format and reordering doesn't.
    // New variants still go at the end, which keeps the history readable.
    /// Advance the cluster-wide rolling binary upgrade in progress (Phase
    /// 14). Refused unless the active upgrade has the same id and hasn't
    /// ended, so a write computed before an abort can't bring it back; a
    /// new run or a resume is [`RaftRequest::UpgradeStart`].
    UpgradeUpdate {
        state: Box<crate::upgrade::types::ClusterUpgradeState>,
    },
    /// Finish a cluster upgrade: archive it to history and clear the
    /// active slot.
    UpgradeClear { upgrade_id: String },
    /// Register a build, allocating its id from the durable counter
    /// (12b.2 JOB4). The response carries the assigned id.
    BuildRegister {
        build: crate::bun::build_runner::BuildRecord,
    },
    /// Record a build's state transition. An unknown build or an
    /// illegal transition is `Refused`.
    BuildUpdate {
        build_id: u64,
        state: crate::bun::build_runner::BuildState,
    },
    /// Register or update a namespace's resource-quota specification
    /// (12b.2 T6). Namespaces are declarative desired state: the leader's
    /// scheduling pass builds its quota ledger from them.
    NamespaceSpec {
        name: String,
        spec: Box<crate::config::NamespaceSpec>,
    },
    /// Remove a namespace's quota spec.
    NamespaceDelete { name: String },
    /// Register or update a named permission grant (12b.2 T6).
    PermissionSpec {
        name: String,
        spec: Box<crate::config::PermissionSpec>,
    },
    /// Remove a named permission grant.
    PermissionDelete { name: String },
    /// A node's join: atomically consume its join token and allocate a
    /// certificate serial in one committed entry (PKI5). Refused for a token
    /// that isn't there, is already consumed or revoked, or names a retired
    /// node. Marking the token consumed and allocating the serial were two
    /// separate Raft writes, so two racing joiners presenting the same token
    /// could each pass the consumed check before either write landed and
    /// double-issue. Applied against the replicated log, exactly one of the
    /// racers gets `JoinTokenConsumed`; the other, and every retry, gets
    /// `Refused`. The issuer signs only after this commit returns a serial.
    ConsumeJoinToken { token_hash: [u8; 32] },
    /// Publish the cluster-wide service endpoint catalogue (12b.4). The
    /// leader rebuilds it from every node's health reports, so every node's
    /// DNS and ingress can resolve services whose backends live on other
    /// nodes, and replicates only the services that changed since the
    /// committed catalogue (#2438). Applying them requires the exact
    /// publication generation used to prepare the candidate.
    PublishEndpoints {
        /// Committed generation observed while preparing this publication.
        expected_generation: u64,
        /// The changed services, in full with their original execution
        /// identities, and the removed ones.
        changes: Box<crate::onion::catalog::EndpointChanges>,
    },
    /// Create a durable Phase 15 resource lease.
    TestLeaseCreate(crate::testkit::lease::TestLease),
    /// Record a repository writer before any upload or replicated metadata.
    TestLeaseRegistryWriter {
        lease_id: String,
        repository: String,
        node_id: u64,
        owner_id: Option<String>,
        observed_at_unix_ms: u64,
    },
    /// Publish only while the repository's lease and writer receipt remain active.
    TestLeaseManifestCommit {
        lease_id: String,
        observed_at_unix_ms: u64,
        commit: Box<ManifestCommit>,
    },
    /// Confirm all desired workloads and retained runtime placements have retired.
    TestLeaseWorkloadsRetired { lease_id: String },
    /// A storage node has durably removed its uploads and repository metadata.
    TestLeaseRegistryRetired {
        lease_id: String,
        repository: String,
        node_id: u64,
    },
    /// Atomically apply an app and attach its ownership to an active lease.
    TestLeaseAppSpec {
        lease_id: String,
        observed_at_unix_ms: u64,
        app_id: AppId,
        spec: Box<AppSpec>,
    },
    /// Atomically apply a namespace quota and attach it to an active lease.
    TestLeaseNamespaceSpec {
        lease_id: String,
        observed_at_unix_ms: u64,
        name: String,
        spec: Box<crate::config::NamespaceSpec>,
    },
    /// Atomically mint a bounded test credential and record its exact ownership.
    TestLeaseApiToken {
        lease_id: String,
        owner_id: String,
        observed_at_unix_ms: u64,
        token: Box<crate::sesame::types::ApiToken>,
    },
    /// Revoke only the exact credential owned by a cleaning lease.
    TestLeaseRevokeApiToken {
        lease_id: String,
        name: String,
        fingerprint: [u8; 32],
    },
    /// Extend an active lease. Existing token expiries are not extended.
    /// An expired lease cannot be revived.
    TestLeaseRenew {
        lease_id: String,
        owner_id: String,
        renewed_at_unix_ms: u64,
        expires_at_unix_ms: u64,
    },
    /// Persist that cleanup has started or resumed.
    TestLeaseBeginCleanup { lease_id: String },
    /// Remove a lease only after its resources were confirmed absent.
    TestLeaseFinishCleanup { lease_id: String },
    /// Retain bounded evidence explaining why cleanup must be retried.
    TestLeaseCleanupFailed { lease_id: String, reason: String },
    /// Reserve node-chaos capacity against the exact observed voter configuration.
    ReserveNodeFault {
        reservation: Box<crate::smoker::reservation::NodeFaultReservation>,
        membership_log_id: Option<openraft::LogId<u64>>,
        unavailable_voters: std::collections::BTreeSet<u64>,
    },
    /// Release only after the target has fenced late activation and reversed effects.
    ReleaseNodeFault { sequence: u64 },
    /// Confirm runtime retirement on one exact owner of a cleaning lease.
    TestLeasePlacementRetired {
        lease_id: String,
        placement: crate::testkit::lease::LeasedPlacement,
    },
    /// Permanently retire an operator-fenced node and resolve its lease duties.
    DecommissionNode {
        node_id: String,
        retired_by: String,
        reason: String,
        retired_at_unix_ms: u64,
        membership_log_id: Option<openraft::LogId<u64>>,
    },
    /// Allocate a renewal serial only while the node identity remains active.
    AllocateNodeSerial { node_id: String },
    /// Conditionally add only the storage node that verified the existing image.
    ConfirmImageCopy(crate::pickle::types::ImageCopyConfirmation),
    /// Record a node before it can consume cluster discovery publications.
    RegisterEndpointConsumer { node_id: String },
    /// Discharge one authenticated consumer's exact original withdrawal generation.
    AcknowledgeEndpointWithdrawal { node_id: String, generation: u64 },
    /// Stop waiting for a consumer whose view lease has lapsed: the leader
    /// hasn't served it for longer than the lease plus a margin and gossip
    /// doesn't report it alive. It re-registers on its next placement poll.
    DischargeEndpointConsumer { node_id: String },
    /// Fence an authenticated producer execution before authorising address reuse.
    RetireEndpointExecution {
        node_id: String,
        execution: crate::grill::RuntimeExecution,
    },
    /// Replace the set of apps the leader's scheduling pass refuses to place
    /// because their namespace quota has no room, each with the reason. The
    /// leader proposes it only when the set changes, so an unchanged pass
    /// writes nothing.
    QuotaBlocked { blocked: Vec<QuotaBlockedApp> },
    /// Advance the appliance OS rollout in progress (W6). Refused unless
    /// the active rollout has the same id and hasn't ended, so a write the
    /// leader computed before `relish os abort` can't bring it back; a new
    /// rollout or a resume is [`RaftRequest::OsRolloutStart`].
    OsRolloutUpdate {
        rollout: Box<crate::os::rollout::OsRollout>,
    },
    /// Start, advance, cancel or hold a cold move of one replica (#657).
    /// The state machine admits a request against desired state, and an
    /// activation places the replica on its target in the same entry.
    Move(Box<crate::moves::MoveChange>),
    /// Record a recovery rehearsal's start or end (#632). Refused for an
    /// app the council doesn't hold, a start without a live test lease for
    /// its scratch namespace, a change to one that ended, and a pass whose
    /// cleanup isn't confirmed.
    Rehearsal(Box<crate::rehearsal::RehearsalRecord>),
    /// Assign, record a cut of, lose or clear an app's standby copy
    /// (#2114). The leader writes all but a clear, which follows the app's
    /// spec; the state machine admits each against desired state.
    Standby(Box<crate::standby::StandbyChange>),
    /// Fail a standby-protected replica over onto its standby's newest cut
    /// (#2114): its epoch, its placement, a move record already activated
    /// and the standby record's hand-over, all in this one entry. The state
    /// machine admits it against desired state.
    Failover(Box<crate::standby::failover::FailoverChange>),
    /// Finish an OS rollout: archive it to history and clear the slot.
    OsRolloutClear { rollout_id: String },
    /// Cordon a node for `reason`, set by `set_by` at `set_at_unix_ms`
    /// (#2106): it takes no new work until every reason it holds is
    /// cleared. Only a reason
    /// [`crate::cluster::cordon::CordonReason::set_directly`] allows is
    /// accepted; the bun upgrade, the OS rollout and the node-drain fault
    /// write their own marks. A node holds one operator mark: a second
    /// cordon replaces who set it and when.
    ///
    /// Refused for a node name that isn't one DNS label, a retired node, a
    /// new node once the record holds
    /// [`crate::cluster::cordon::MAX_CORDONED_NODES`], an empty or
    /// over-long `set_by` or one with a control character, and a zero
    /// time. The council can't see gossip membership when it applies an
    /// entry, so whoever writes this checks the node is a member first.
    ///
    /// `POST /v1/nodes/{node}/cordon` (#656, `src/bun/api/drain.rs`) is
    /// that writer: it takes `set_by` from the name of the request's
    /// authenticated principal, never from the request body, stamps `set_at_unix_ms` from
    /// the leader's clock as `DecommissionNode` does, and refuses a node
    /// that isn't a gossip member.
    Cordon {
        node_id: String,
        reason: crate::cluster::cordon::CordonReason,
        set_by: String,
        set_at_unix_ms: u64,
    },
    /// Clear one reason from a node's cordon, whoever set it: any operator's
    /// uncordon clears the operator mark. The node stays cordoned while it
    /// holds any other reason. Clearing a reason it doesn't hold changes
    /// nothing.
    ///
    /// Clearing the operator's reason is `relish uncordon`, which puts the
    /// node back into service, so the same entry also ends the node's drain
    /// if it has one: it forgets the record and clears the drain mark
    /// (#3098). One entry, so no crash leaves the node half put back.
    Uncordon {
        node_id: String,
        reason: crate::cluster::cordon::CordonReason,
    },
    /// Start draining a node, or change a drain already running (#656):
    /// the council records the drain and, in the same entry, cordons the
    /// node for [`crate::cluster::cordon::CordonReason::Drain`], which moves
    /// its work. With `force`, the replicas that can't move are recorded as
    /// stopped, and stay stopped until the drain ends, which
    /// [`RaftRequest::Uncordon`] does. Refused for a retired node.
    DrainStart {
        node_id: String,
        set_by: String,
        started_at_unix_secs: u64,
        timeout_secs: u64,
        force: bool,
        /// Move volume apps cold (`--move-volumes`, #657).
        move_volumes: bool,
    },
    /// Set how many voters the council grows to, cluster-wide. The node
    /// that bootstraps an appliance cluster commits it straight after the
    /// security state, so every later leader's reconciler reads the same
    /// size.
    CouncilSize {
        voters: crate::council::selection::CouncilSize,
    },
    /// End these recovery holds (#3309): each node has run its app since
    /// the recovery, so it holds the volume, or is no longer the app's
    /// home. The leader proposes it; applying only removes holds.
    VolumeHoldsReleased { holds: Vec<VolumeHold> },
    /// Replace the set of fixed-size apps the leader's scheduling pass placed
    /// only part of, each with how many and why (#702). Proposed only when
    /// the set changes, like `QuotaBlocked`.
    Unschedulable { apps: Vec<UnschedulableApp> },
    /// Remove the API tokens that expired more than
    /// [`crate::sesame::token::EXPIRED_TOKEN_GRACE`] before `now_unix_ms`.
    /// The leader proposes it on a timer; the state machine decides what to
    /// remove from `now_unix_ms` alone, so every replica removes the same
    /// tokens. It never removes the last Admin and never empties the store.
    SweepExpiredApiTokens { now_unix_ms: u64 },
    /// Publish dependent apps and admit ordinary indexed runs in one transaction.
    JobApplyCommit {
        operation_id: String,
        now_unix_secs: u64,
    },
    /// Commit one complete placement pass against its original admission revision.
    SchedulingDecisions {
        expected_log_id: Option<openraft::LogId<u64>>,
        decisions: Vec<SchedulingDecision>,
    },
    /// Admit an authenticated webhook before returning 202 to its provider.
    GitOpsSyncRequested { delivery: [u8; 32] },
    /// Begin rotating an intermediate CA (F04 R1): `ca` becomes the role's
    /// active CA and the current one retires, still trusted. One rotation
    /// per role at a time; a retry of the same generation is a no-op. The
    /// rules live in [`crate::sesame::ca_rotation::begin`].
    CaRotationBegin {
        role: crate::sesame::types::CaRole,
        ca: Box<crate::sesame::types::CertificateAuthority>,
    },
    /// Finish rotating an intermediate CA: drop the retiring one, refused
    /// while a live leaf could still chain to it. `now_unix_ms` is the
    /// proposer's clock, carried in the log so every replica judges the
    /// retiring window against the same instant.
    CaRotationFinalize {
        role: crate::sesame::types::CaRole,
        now_unix_ms: u64,
    },
    /// Give an API token a new secret under the same name; the old secret
    /// keeps working until the rotation's grace end (F05 I3). Refused for a
    /// name that doesn't exist or belongs to a test lease.
    RotateApiToken(crate::sesame::types::TokenRotation),
    /// Hold a key the leader made for the role's next intermediate, and its
    /// CSR, until the operator signs it with the root (F04 R4). Allocates the
    /// certificate's serial and answers `SerialAllocated`. The rules live in
    /// [`crate::sesame::ca_rotation::prepare`].
    CaRotationPrepare {
        role: crate::sesame::types::CaRole,
        generation: u64,
        csr_der: Vec<u8>,
        private_key_wrapped: crate::sesame::types::WrappedKey,
    },
    /// A node has installed the trust set that includes Node CA
    /// `generation` (F04 R4), and authenticated the request with a leaf
    /// that Node CA `leaf_generation` signed (#2720). The leader proposes it
    /// for the node that authenticated the request, and reads
    /// `leaf_generation` from the presented certificate, never the body.
    AcknowledgeNodeTrust {
        node_id: String,
        generation: u64,
        leaf_generation: u64,
    },
    /// Sign workload JWTs with `signing_key` from now on (#709). The old key
    /// keeps verifying until `retire_after_unix_secs`; `now_unix_secs` is
    /// the proposer's clock, so every replica drops the same expired keys.
    /// The leader made the key, because Raft apply must be deterministic.
    /// Refused when the cluster has no key to rotate from.
    RotateOidcSigningKey {
        signing_key: crate::sesame::types::OidcSigningConfig,
        retire_after_unix_secs: u64,
        now_unix_secs: u64,
    },
    /// Drop every retiring OIDC signing key whose window ended by
    /// `now_unix_secs`, the proposer's clock (#709).
    RetireOidcSigningKeys { now_unix_secs: u64 },
    /// Register, sync, cancel or requeue a task array (0.2.0, million
    /// jobs). One variant wrapping the array's own write type, so the
    /// rules live beside the data in `meat::task_array_store`.
    TaskArray(Box<crate::meat::task_array_store::TaskArrayWrite>),
    /// Attach jobs to an active job test lease before their deployment is
    /// admitted, so the lease's cleanup knows to stop and forget them. A job
    /// in a test namespace is only admitted once its lease owns it.
    TestLeaseJobs {
        lease_id: String,
        observed_at_unix_ms: u64,
        jobs: Vec<AppId>,
    },
    /// A desired-state write Lettuce makes for the repository (#693).
    ///
    /// `change` is an app, namespace, permission or policy spec or delete. It
    /// applies, and the GitOps ownership set records (or forgets) the
    /// resource, in this one entry. `term` is the Raft term the sync read
    /// its snapshot in; an entry proposed in any other term is refused, so
    /// a leader that lost and regained leadership mid-sync can't apply a
    /// stale diff. A delete of a resource GitOps doesn't own is refused.
    GitOpsWrite { term: u64, change: Box<RaftRequest> },
    /// Set or clear the cluster's GitOps configuration (#693). With `seed`,
    /// it only applies when the cluster has none: that's how a node's
    /// `[gitops]` section bootstraps it without overriding the cluster.
    GitOpsConfigSet {
        config: Option<Box<crate::lettuce::types::StoredGitOpsConfig>>,
        seed: bool,
    },
    /// Change the cluster's ACME state (#1667): its settings, its account,
    /// a pending HTTP-01 challenge, or a host's certificate or failure
    /// record. Only the leader proposes these; see
    /// [`crate::wrapper::acme::state`].
    Acme(Box<crate::wrapper::acme::AcmeChange>),
    /// Change the cluster's failover addresses (#2109): declare or remove
    /// one, grant it to a node, or record its release. Grants and releases
    /// name the generation they were decided at and are refused when the
    /// record has moved on; see [`crate::address::types`].
    Address(Box<crate::address::AddressChange>),
    /// Remove an app from a test lease's namespace. A plain `AppDelete` is
    /// refused there, so only the lease's cleanup removes its apps.
    TestLeaseAppDelete { lease_id: String, app_id: AppId },
    /// Remove a test lease's namespace, carrying the lease.
    TestLeaseNamespaceDelete { lease_id: String, name: String },
    /// Remove an untagged registry manifest once it has been untagged for
    /// `gc_retain_days` (#697). The leader proposes it; apply rechecks that
    /// it is still untagged since the same moment and that no app or job
    /// pins it, and answers `Refused` otherwise.
    ExpireManifest(crate::pickle::types::ExpireManifest),
    /// Untag one tag that `[images] keep_tags` retention found beyond its
    /// repository's newest N (#2539). The leader proposes it; apply
    /// rechecks that the tag wasn't pushed again, isn't now among the
    /// newest N, and that no app, job or active upgrade pins it, and
    /// answers `Refused` otherwise.
    PruneTag(crate::pickle::types::PruneTag),
    /// A node aborted its rollout of an app's current spec (#692, D11-B).
    /// The leader stops handing that spec to nodes until a different one is
    /// applied. Refused when the fingerprint isn't the app's current spec:
    /// the operator has moved on since.
    RolloutFailed {
        app_id: AppId,
        failure: crate::meat::deploy_types::RolloutFailure,
    },
    /// Every node an app is placed on runs its current spec healthy (#692):
    /// record it as the newest rollback target. Refused unless `spec` is
    /// still the app's current spec.
    RolloutReleased { app_id: AppId, spec: Box<AppSpec> },
    /// Register or replace a named policy (#1117). Every applied entry moves
    /// `DesiredState::policy_generation` by one. The leader checked the
    /// policy before proposing it; the state machine only stores it.
    PolicySpec {
        name: String,
        spec: Box<crate::config::PolicySpec>,
    },
    /// Remove a named policy. Refused when there's no such policy, so every
    /// applied entry moves `DesiredState::policy_generation` by one.
    PolicyDelete { name: String },
    /// An app write the leader evaluated against the policy set at
    /// `generation` (#1117). The state machine applies `change` only while
    /// its own `policy_generation` is still `generation`, and otherwise
    /// answers `CouncilResponse::PolicyGenerationMoved`, so the leader
    /// evaluates again. It compares two numbers and never runs a policy.
    ///
    /// `change` is an `AppSpec`, a `TestLeaseAppSpec`, or a `GitOpsWrite`
    /// carrying an `AppSpec`.
    ///
    /// `declared` is the app's spec as written, when the stored spec differs
    /// from it (#1118): a policy default filled fields in, or an image was
    /// bound to a digest. `change` carries the stored spec, and the
    /// state machine keeps this one beside it in
    /// `DesiredState::declared_apps`, so GitOps diffs git against what git
    /// said. `None` clears any declared spec the app had.
    PolicyFenced {
        generation: u64,
        change: Box<RaftRequest>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared: Option<Box<AppSpec>>,
    },
    /// Clear an app's `owner`, handing it back to `relish apply` and GitOps
    /// (#1125). The API checked that the caller is the owner or an admin;
    /// the state machine refuses a release of an app that isn't there or
    /// has no owner.
    AppRelease { app_id: AppId },
    /// A person's direct app write, made after the leader checked the agent
    /// leases at `lease_generation` (#1686). The state machine applies
    /// `change` only while the lease generation is still `lease_generation`,
    /// and otherwise answers `LeaseGenerationMoved`, so the leader checks
    /// the leases again. It compares two numbers, like `PolicyFenced`.
    ///
    /// `change` is an `AppSpec`, a `PolicyFenced` app write, `AppStop`,
    /// `AppDelete` or `AppRelease`.
    LeaseFenced {
        lease_generation: u64,
        change: Box<RaftRequest>,
    },
    /// A stored-spec change (`relish scale`, `relish set env`) the leader
    /// built from `app_id`'s spec at `revision`, the hash
    /// [`crate::proposal::revision::current_revision`] gives (#2872). The
    /// state machine applies `change` only while the app's revision is
    /// still `revision`, and otherwise answers `RevisionMoved`: someone
    /// else's write landed between the leader's read and this one, and
    /// writing the whole spec back would undo it.
    ///
    /// `change` is a write to `app_id`: an `AppSpec`, possibly inside a
    /// `PolicyFenced` and a `LeaseFenced`.
    RevisionFenced {
        app_id: AppId,
        revision: String,
        change: Box<RaftRequest>,
    },
    /// Take a lease on an app or a namespace for the caller (#1686), or
    /// renew it when the caller already holds it. `observed_at_unix_ms` is
    /// the leader's clock when it built the entry, so every replica judges
    /// expiry against the same instant. Answers `AgentLease`.
    LeaseTake {
        request: crate::proposal::lease::LeaseRequest,
        observed_at_unix_ms: u64,
    },
    /// Extend the holder's live lease to `observed_at_unix_ms + ttl_ms`.
    LeaseRenew {
        target: crate::proposal::lease::LeaseTarget,
        holder: crate::proposal::lease::LeaseHolder,
        ttl_ms: u64,
        observed_at_unix_ms: u64,
    },
    /// Give up the holder's lease.
    LeaseRelease {
        target: crate::proposal::lease::LeaseTarget,
        holder: crate::proposal::lease::LeaseHolder,
        observed_at_unix_ms: u64,
    },
    /// End anyone's live lease on `target`. The API checked that `by` may.
    LeaseBreak {
        target: crate::proposal::lease::LeaseTarget,
        by: crate::proposal::lease::LeaseHolder,
        observed_at_unix_ms: u64,
    },
    /// The leader's reaper: remove every lease lapsed by `now_unix_ms`.
    LeaseExpire { now_unix_ms: u64 },
    /// Store a proposal the leader built (#1682): number it, take and pin a
    /// lease on each touched app for its author, and leave it pending.
    /// Refused over a limit, on another pending proposal on the same app,
    /// on an app that moved since the leader built it, or on someone
    /// else's lease. Answers `Proposal`.
    ProposalCreate {
        proposal: Box<crate::proposal::Proposal>,
        observed_at_unix_ms: u64,
    },
    /// Approve and apply a pending proposal in one entry: write every
    /// touched app's `after` and record `Applied`, or write nothing and
    /// record `Failed` (a moved revision, someone else's lease, `refusal`
    /// from the leader's policy judgement, or a refused app write).
    /// `policy_generation` is the generation the leader judged at; a moved
    /// one answers `PolicyGenerationMoved` and changes nothing.
    ProposalApply {
        id: crate::proposal::ProposalId,
        approval: crate::proposal::Approval,
        policy_generation: u64,
        refusal: Option<crate::proposal::FailedReason>,
        observed_at_unix_ms: u64,
    },
    /// A person's direct undo: write every touched app's `before` back,
    /// if each is still at its `after` revision, and mark the proposal
    /// `Undone`. Refused as a whole otherwise.
    ProposalUndo {
        id: crate::proposal::ProposalId,
        by: crate::proposal::Principal,
        policy_generation: u64,
        observed_at_unix_ms: u64,
    },
    /// A person rejects a pending proposal.
    ProposalReject {
        id: crate::proposal::ProposalId,
        by: crate::proposal::Principal,
        reason: String,
        observed_at_unix_ms: u64,
    },
    /// The author withdraws a pending proposal.
    ProposalWithdraw {
        id: crate::proposal::ProposalId,
        by: crate::proposal::Principal,
        observed_at_unix_ms: u64,
    },
    /// The leader's reaper: expire every pending proposal past its TTL at
    /// `now_unix_ms`.
    ProposalExpire { now_unix_ms: u64 },
    /// The leader's reaper: drop the specs of proposals that can't be
    /// undone any more, and the oldest records beyond the limit.
    ProposalCompact { now_unix_ms: u64 },
    /// Start a cluster-wide rolling binary upgrade. Refused during an OS
    /// rollout, if the id has run before, or while another run is active,
    /// unless `replaces` names that run and it's paused.
    UpgradeStart {
        state: Box<crate::upgrade::types::ClusterUpgradeState>,
        replaces: Option<ReplacesPaused>,
    },
    /// Start an appliance OS rollout. Refused during a bun upgrade, if the
    /// id has run before, or while another rollout is active, unless
    /// `replaces` names that rollout and it's paused.
    OsRolloutStart {
        rollout: Box<crate::os::rollout::OsRollout>,
        replaces: Option<ReplacesPaused>,
    },
    /// The leader's rollout plan for this tick (#1776): per app, a rollout
    /// started, steps finished, steps granted within the cluster-wide
    /// budget, or the rollout completed. Each advance applies all or
    /// nothing, and only to the record generation it was planned from, so
    /// one planned by a leader that has since been replaced changes nothing.
    /// Refused advances are named in a `Refused` answer; the others apply.
    RolloutsAdvanced {
        advances: Vec<crate::meat::deploy_types::RolloutAdvance>,
    },
    /// The leader has held every writer-lease grant for
    /// [`crate::moves::writer_lease::RECOVERY_GRANT_HOLD`] since it took
    /// over the council that recovery `recovery_epoch` started (#3285).
    /// Clears [`DesiredState::recovered_council`] only if it's still that
    /// recovery's: one written for an older recovery changes nothing.
    RecoveryGrantHoldServed { recovery_epoch: u64 },
}

/// One app in [`RaftRequest::QuotaBlocked`]: the leader's pass left it
/// unplaced, and `error` is the quota it would have exceeded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct QuotaBlockedApp {
    /// The app the pass couldn't place.
    pub app: AppId,
    /// Which quota had no room, and by how much.
    pub error: crate::meat::quota::QuotaError,
}

/// One recovery hold (#3309): `node` starts `app` only on volumes it
/// already has. [`DesiredState::volume_holds`] keeps the holds in force,
/// and [`RaftRequest::VolumeHoldsReleased`] names the ones to end.
///
/// The fields are in the order the set sorts by: app, then node.
///
/// The set knows a hold by the whole struct: `contains` and `remove`
/// compare every field. Today that is the app and the node, which is the
/// identity wanted. A hold that gains a field must be looked up and
/// removed by app and node instead, or one app and node could be in the
/// set twice, and a release that didn't know the new field's value would
/// remove neither.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct VolumeHold {
    /// The held app.
    pub app: AppId,
    /// The node the hold is on.
    pub node: NodeId,
}

/// One app in [`RaftRequest::Unschedulable`]: the leader's pass placed only
/// part of it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UnschedulableApp {
    /// The app that is short of replicas.
    pub app: AppId,
    /// How many replicas found a node, out of how many, and why the rest
    /// didn't.
    pub why: crate::meat::types::Unschedulable,
}

/// The autoscaler's replica count for one app, in
/// [`DesiredState::autoscale_overrides`]: what
/// [`RaftRequest::AutoscaleOverride`] last set, clamped to the app's
/// `[autoscale]` bounds.
///
/// The request's `reason` isn't stored. Nothing reads it from the state,
/// and it would go stale: an apply that narrows the bounds clamps the count
/// here, and the autoscaler's reason for the old count would still be
/// beside it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AutoscaleOverride {
    /// The autoscaled app.
    pub app: AppId,
    /// How many replicas the scheduler targets in place of the spec's count.
    pub replicas: u32,
}

/// What a start does with the paused run it replaces, named by id so a
/// start can't replace a run it never saw: one that ended, or another
/// that took its place, is refused instead.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub enum ReplacesPaused {
    /// Carry the paused run on under the new id (`resume`). It's the same
    /// run, so it isn't archived.
    Resume { id: String },
    /// End the paused run, archiving it as aborted with `reason`, in the
    /// same entry that starts the new one (a rollback over a paused
    /// upgrade), so nothing can land between the two.
    Supersede { id: String, reason: String },
}

// ---------------------------------------------------------------------------
// CouncilResponse
// ---------------------------------------------------------------------------

/// Response returned after a Raft log entry is applied.
///
/// Unlike [`RaftRequest`], it doesn't deny unknown fields: an answer is
/// neither stored nor replicated, and its reader may ignore what it
/// doesn't know.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum CouncilResponse {
    /// Generic success.
    Ok,
    /// Success with the log index at which the entry was applied.
    Applied { log_index: u64 },
    /// An `AllocateSerial` entry was applied; carries the serial assigned to
    /// *this* entry so the caller doesn't have to race to read it back from
    /// shared state (which returns duplicates under concurrent allocation).
    SerialAllocated { serial: u64 },
    /// A `GcReport` entry was applied; carries the digests the state
    /// machine approved for physical deletion. Nominations that would
    /// have removed a layer's last holder are absent — the proposing
    /// node must keep those blobs.
    GcApproved {
        approved: Vec<crate::pickle::types::Digest>,
    },
    // NOTE: like `RaftRequest`, responses are JSON tagged by variant name, so
    // a rename changes the format. New variants go at the end.
    /// The entry was applied but the state machine refused to act on it —
    /// e.g. finalising a secret rotation while stored secrets are still
    /// sealed under an old generation (PKI8). The state is unchanged;
    /// `reason` tells the proposer why.
    Refused { reason: String },
    /// A `BuildRegister` entry was applied; carries the assigned build id.
    BuildRegistered { build_id: u64 },
    /// A `ConsumeJoinToken` entry was applied and this proposer won
    /// the token: it carries the serial allocated for the node certificate
    /// (PKI5). A racer that finds the token already consumed gets `Refused`.
    JoinTokenConsumed { serial: u64 },
    /// Original immutable operator decision, including repeat requests.
    NodeDecommissioned {
        retirement: Box<crate::cluster::retirement::NodeRetirement>,
    },
    /// Blob proof predates a collection decision; reverify and retry publication.
    RegistryPublicationStale,
    /// The execution fence committed; release requires all original consumer obligations to finish.
    EndpointExecutionRetired { released: bool },
    /// A `SweepExpiredApiTokens` entry was applied; carries the names of the
    /// tokens it removed, in store order (empty when nothing was due).
    ApiTokensSwept { removed: Vec<String> },
    /// Replicated webhook admission committed at this trigger generation.
    GitOpsSyncRequested { generation: u64 },
    /// A task array was registered under this id, taken from the same
    /// counter as ordinary batches.
    TaskArrayRegistered { batch_id: u64 },
    /// A leader tick's task-array writes applied; these were refused, by
    /// array id, with the reason.
    TaskArrayTicked { refused: Vec<RefusedTaskArrayWrite> },
    /// A `PolicyFenced` write was evaluated against an older policy set:
    /// the policies are now at `current`. Nothing applied; the leader
    /// evaluates the app again and retries (#1117).
    PolicyGenerationMoved { current: u64 },
    /// A `LeaseFenced` write was checked against leases at an older
    /// generation; the leases are now at `current`. Nothing applied; the
    /// leader checks the leases again and retries (#1686).
    LeaseGenerationMoved { current: u64 },
    /// A `RevisionFenced` write was built from a spec that has changed
    /// since. Nothing applied (#2872).
    RevisionMoved,
    /// What a lease entry did, or why it changed nothing (#1686).
    AgentLease(Box<crate::proposal::lease::LeaseOutcome>),
    /// What a proposal entry did, or why it changed nothing (#1682).
    Proposal(Box<crate::proposal::ProposalOutcome>),
}

/// One write of a task-array tick that the state machine refused, in
/// [`CouncilResponse::TaskArrayTicked`]. Like the response that carries it,
/// it doesn't deny unknown fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RefusedTaskArrayWrite {
    /// The array the write was for.
    pub batch_id: u64,
    /// Why it was refused.
    pub reason: String,
}

// ---------------------------------------------------------------------------
// Shared: copy-on-write desired-state collections
// ---------------------------------------------------------------------------

/// One collection of the desired state, shared between copies of the state
/// until one of them writes to it (#2435).
///
/// Cloning a `Shared` copies a pointer, not the collection. Reading goes
/// through [`Deref`](std::ops::Deref) and costs nothing extra. Writing goes
/// through [`DerefMut`](std::ops::DerefMut), which calls [`Arc::make_mut`]:
/// the collection is copied only if another copy of the state still points
/// at it. So a staged copy of the whole [`DesiredState`] is cheap, and an
/// entry that writes one collection copies that one alone.
///
/// It serialises exactly as the value inside, so the snapshot format is
/// the same as for a plain field.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Shared<T>(std::sync::Arc<T>);

impl<T> Shared<T> {
    /// Wrap a value.
    pub fn new(value: T) -> Self {
        Self(std::sync::Arc::new(value))
    }

    /// Whether two copies still point at one allocation.
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&this.0, &other.0)
    }

    /// Another handle on the same allocation, for a caller that keeps it
    /// after the state lock is released.
    pub fn to_arc(&self) -> std::sync::Arc<T> {
        std::sync::Arc::clone(&self.0)
    }
}

// Hand-written so that cloning needs no `T: Clone`: it only copies the
// pointer. `#[derive(Clone)]` would ask for `T: Clone` and, worse, read as
// if it copied the collection.
impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(std::sync::Arc::clone(&self.0))
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Clone> std::ops::DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

// `for (id, spec) in &state.apps` iterates the collection inside.
impl<'a, T> IntoIterator for &'a Shared<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        self.0.as_ref().into_iter()
    }
}

// `.collect()` builds the collection inside, then shares it.
impl<A, T: FromIterator<A>> FromIterator<A> for Shared<T> {
    fn from_iter<I: IntoIterator<Item = A>>(iter: I) -> Self {
        Self::new(iter.into_iter().collect())
    }
}

impl<T: Serialize> Serialize for Shared<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Shared<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::new)
    }
}

// ---------------------------------------------------------------------------
// DesiredState
// ---------------------------------------------------------------------------

/// The state machine's in-memory view of desired cluster state.
///
/// Built by applying `RaftRequest` entries in log order. Snapshotted
/// to JSON for transfer to followers that fall behind.
///
/// A snapshot or backup with a top-level field this release doesn't know
/// doesn't decode (`deny_unknown_fields`, #3403): that field is a whole
/// collection this release would lose without a word.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesiredState {
    /// Registered application specifications, keyed by app identity.
    #[serde(
        serialize_with = "map_as_vec::serialize",
        deserialize_with = "map_as_vec::deserialize"
    )]
    pub apps: Shared<HashMap<AppId, AppSpec>>,
    /// Scheduling placements per app.
    #[serde(
        serialize_with = "map_as_vec::serialize",
        deserialize_with = "map_as_vec::deserialize"
    )]
    pub scheduling: Shared<HashMap<AppId, Vec<Placement>>>,
    /// Cluster-wide configuration key-value pairs.
    pub config: HashMap<String, String>,
    /// Pickle image registry manifest catalog.
    pub manifest_catalog: Shared<ManifestCatalog>,
    /// Monotonic per-node fencing generations for registry blob collection.
    pub registry_gc_generations: std::collections::BTreeMap<u64, u64>,
    /// Autoscale replica overrides (runtime adjustments above/below
    /// baseline), one per app at most, in the order the autoscaler first
    /// set them.
    pub autoscale_overrides: Vec<AutoscaleOverride>,
    /// Apps stopped with `relish stop`: scheduled at zero replicas until the
    /// next apply of the app clears them.
    #[serde(default)]
    pub stopped_apps: std::collections::BTreeSet<AppId>,
    /// The managed-volume apps a council recovery holds, each with a node
    /// that held its data (#3309). That node starts the app only on volumes
    /// it already has, so a home that came back by name on an empty disk
    /// doesn't serve an empty volume. `relish stop` and deleting the app
    /// lift the hold, and the leader ends it once the node runs the app or
    /// the app leaves that node. A set, so a snapshot lists the holds in one
    /// order (by app, then node) whatever order they were made in.
    pub volume_holds: std::collections::BTreeSet<VolumeHold>,
    /// The nodes each app's replicas were last placed on, kept after a stop
    /// empties its placements. A managed volume lives on its node, so an app
    /// that starts again goes back to where its data is.
    #[serde(
        default,
        serialize_with = "map_as_vec::serialize",
        deserialize_with = "map_as_vec::deserialize"
    )]
    pub last_placed_nodes: Shared<HashMap<AppId, Vec<NodeId>>>,
    /// Apps the leader's last scheduling pass left unplaced because their
    /// namespace quota has no room, with the reason. Any node can answer
    /// "why isn't this running?" from it; it clears as soon as an app fits.
    #[serde(
        default,
        serialize_with = "map_as_vec::serialize",
        deserialize_with = "map_as_vec::deserialize"
    )]
    pub quota_blocked: Shared<HashMap<AppId, crate::meat::quota::QuotaError>>,
    /// Fixed-size apps the leader's last scheduling pass placed only part
    /// of: how many replicas found a node, out of how many, and why the rest
    /// didn't (#702). It clears once every replica is placed.
    #[serde(
        default,
        serialize_with = "map_as_vec::serialize",
        deserialize_with = "map_as_vec::deserialize"
    )]
    pub unschedulable: Shared<HashMap<AppId, crate::meat::types::Unschedulable>>,
    /// Each app's rollout record (#692): the fully rolled-out specs that
    /// `relish rollback` and the leader's node-by-node release fall back on,
    /// and the spec whose rollout failed. Survives every node restarting.
    #[serde(
        default,
        serialize_with = "map_as_vec::serialize",
        deserialize_with = "map_as_vec::deserialize"
    )]
    pub rollouts: Shared<HashMap<AppId, crate::meat::deploy_types::AppRollouts>>,
    /// GitOps sync state.
    pub gitops_sync_state: Option<crate::lettuce::types::SyncState>,
    /// The cluster's GitOps configuration, credentials sealed (#693). Every
    /// leader syncs from this, never from its own `node.toml`.
    #[serde(default)]
    pub gitops_config: Option<crate::lettuce::types::StoredGitOpsConfig>,
    /// The apps, namespaces and permissions GitOps wrote, and so may prune
    /// (D9, #693).
    #[serde(default)]
    pub gitops_owned: crate::lettuce::types::GitOpsOwnership,
    /// Cluster security state: CAs, tokens, age keypairs, OIDC config.
    /// Contains wrapped (encrypted) private keys — safe to replicate.
    pub security_state: Shared<SecurityState>,
    /// The rolling binary upgrade in progress, if any (at most one).
    pub active_upgrade: Option<crate::upgrade::types::ClusterUpgradeState>,
    /// Completed/abandoned cluster upgrades, newest last (bounded to 20).
    pub upgrade_history: Vec<crate::upgrade::types::ClusterUpgradeState>,
    /// The appliance OS rollout in progress, if any. At most one, and never
    /// at the same time as a bun upgrade.
    #[serde(default)]
    pub os_rollout: Option<crate::os::rollout::OsRollout>,
    /// Finished OS rollouts, newest last (bounded to 20).
    #[serde(default)]
    pub os_rollout_history: Vec<crate::os::rollout::OsRollout>,
    /// Every cordoned node and each reason it's cordoned for, with who set
    /// it (#2106). The bun upgrade, the OS rollout and the node-drain fault
    /// write their marks in the entry that moves their own state; an
    /// operator's goes through [`RaftRequest::Cordon`]. No serde default: a
    /// snapshot that lost it would put work back on every cordoned node.
    pub cordons: crate::cluster::cordon::Cordons,
    /// Every node being drained, with who started it, its timeout and
    /// what a forced drain stopped (#656). The state machine keeps the
    /// cordon record's drain marks equal to its keys. No serde default,
    /// for the same reason as `cordons`.
    pub drains: std::collections::BTreeMap<String, crate::cluster::drain::DrainRecord>,
    /// The id counter task arrays, job runs and manifests share, so a new
    /// leader never hands out an id twice.
    pub batch_ids: crate::meat::batch_ids::BatchIds,
    /// Task arrays (0.2.0): chunk tables and counts, never a record per
    /// task. Ids come from `batch_ids`.
    pub task_arrays: Shared<crate::meat::task_array_store::TaskArrays>,
    /// Durable build tracker: a monotonic id counter plus recent builds.
    pub build_state: Shared<crate::bun::build_runner::BuildDurableState>,
    /// Monotonic disaster-recovery epoch (12b.2 D21/CP12). Zero on a cluster
    /// that has never been recovered; the recovery path stamps a strictly
    /// higher value into the restored state so anything issued before the
    /// loss (stale reports, tokens tied to the old term line) is
    /// distinguishable from post-recovery state.
    pub recovery_epoch: u64,
    /// The recovery that started `recovery_epoch` (#694): `None` at epoch 0.
    /// Two councils on one epoch with different ids came from two separate
    /// recoveries, a split that both sides must fence.
    pub recovery_id: Option<RecoveryId>,
    /// Declared namespaces keyed by name (12b.2 T6). Their resource
    /// budgets feed the scheduler's quota ledger. Uses a `BTreeMap` so
    /// the JSON snapshot is deterministic.
    pub namespaces: std::collections::BTreeMap<String, crate::config::NamespaceSpec>,
    /// Declared permission grants keyed by name (12b.2 T6).
    pub permissions: std::collections::BTreeMap<String, crate::config::PermissionSpec>,
    /// Declared policies keyed by name (#1117). The leader evaluates them
    /// before it proposes an app; the state machine only stores them. No
    /// serde default: a snapshot that lost its policies must not load as a
    /// cluster without any.
    pub policies: std::collections::BTreeMap<String, crate::config::PolicySpec>,
    /// How many policy writes have applied. Each app write a policy was
    /// evaluated for carries the generation it saw, and is refused once
    /// this has moved on (#1117).
    pub policy_generation: u64,
    /// The spec each app was declared with, for the apps whose stored spec
    /// differs from it: a policy default filled fields in, or an image was
    /// bound to a digest (#1118). `apps` holds the filled, effective spec;
    /// this holds what the config said, so GitOps diffs git against it and
    /// doesn't re-apply a defaulted app on every sync. An app write that
    /// changes the effective spec without carrying a declared one clears
    /// the entry. No serde default, like `policies`.
    #[serde(
        serialize_with = "map_as_vec::serialize",
        deserialize_with = "map_as_vec::deserialize"
    )]
    pub declared_apps: Shared<HashMap<AppId, AppSpec>>,
    /// Cluster-wide service endpoint catalogue (12b.4): every namespace's
    /// services, their VIPs and healthy backends across all nodes. Built by
    /// the leader from health reports and replicated so any node resolves
    /// any service. Distinct from `manifest_catalog` (Pickle images).
    pub endpoint_catalog: Shared<crate::onion::catalog::EndpointCatalog>,
    /// Original discovery exposures awaiting remote withdrawal confirmation.
    pub endpoint_withdrawals: crate::onion::withdrawal::EndpointWithdrawals,
    /// Nodes that may retain discovery publications, including offline nodes.
    pub endpoint_consumers: std::collections::BTreeSet<String>,
    /// Permanent fences preventing stale reports from reviving retired executions.
    pub producer_retirements: Shared<crate::onion::producer::ProducerRetirements>,
    /// Active or interrupted-cleanup Phase 15 leases. Replication lets a new
    /// leader resume cleanup after the issuing process dies.
    pub test_leases: std::collections::BTreeMap<String, crate::testkit::lease::TestLease>,
    /// Leases agents and people hold on apps and namespaces (#1686), and
    /// the generation that moves whenever the set of holders changes.
    pub agent_leases: crate::proposal::lease::AgentLeases,
    /// Agent proposals (#1682): pending ones, applied ones inside the undo
    /// window, compacted records, and the id counter.
    pub proposals: Shared<crate::proposal::Proposals>,
    /// ACME settings, account, pending challenges and issued certificates
    /// for `tls = "acme"` ingress routes (#1667). Keys are sealed. No serde
    /// default: a snapshot that lost it would drop every certificate.
    pub acme: Shared<crate::wrapper::acme::AcmeState>,
    /// Failover addresses (#2109): each declared address, the node that
    /// holds it, and its generation. No serde default: a snapshot that lost
    /// it would forget who holds the cluster's front door, and a new grant
    /// could then put the address on a second node.
    pub addresses: crate::address::FailoverAddresses,
    /// Cold moves (#657): every move in flight, the last ones that ended,
    /// and each moved replica's ownership epoch. No serde default: a
    /// snapshot that lost it would forget which node may run a replica.
    pub moves: crate::moves::Moves,
    /// Recovery rehearsals (#632): each app's last few, newest first. No
    /// serde default: a snapshot that lost them would forget the evidence
    /// that the app's archives restore.
    pub rehearsals: crate::rehearsal::Rehearsals,
    /// Standby copies (#2114): which node holds each standby-protected
    /// app's copy, and the newest complete cut it holds. No serde default:
    /// a snapshot that lost it would forget how old every copy is, and a
    /// failover could start from a cut it can't vouch for.
    pub standbys: crate::standby::Standbys,
    /// Durable ownership of the single cluster-wide node-chaos slot.
    pub node_fault_reservations: crate::smoker::reservation::NodeFaultReservations,
    /// How many voters the council grows to, when the cluster was created
    /// with a size (`relish cluster create --bare-metal --council-size`).
    /// `None` keeps the reconciler's default cap of seven.
    #[serde(default)]
    pub council_size: Option<crate::council::selection::CouncilSize>,
    /// The recovery that started this council, while its leader still
    /// holds writer-lease grants (#3285). Set by every recovery, from a
    /// backup or a voter's own directory, `--force` or not: the lost
    /// council's grants aren't in the restored state, so a lease it gave
    /// the node it promoted may still run. A leader grants no writer lease
    /// until it has led for one lease plus the margin, then clears this
    /// with [`RaftRequest::RecoveryGrantHoldServed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered_council: Option<crate::moves::writer_lease::RecoveredCouncil>,
    /// Log position of the last applied entry.
    pub last_applied_log: Option<openraft::LogId<u64>>,
    /// Last known membership configuration.
    pub last_membership: StoredMembership<u64, CouncilNodeInfo>,
}

impl DesiredState {
    /// Every image digest an app or job in desired state pins
    /// (`web:v1@sha256:…`): app, init-container and sidecar images, the
    /// rollback targets in each app's rollout record (#692), job definitions
    /// and task-array templates. Registry expiry never removes these.
    pub fn pinned_image_digests(&self) -> std::collections::HashSet<String> {
        self.image_references()
            .filter_map(|image| crate::pickle::types::image_pin_digest(image))
            .map(str::to_string)
            .collect()
    }

    /// What registry tag retention must leave alone (#2539): every tag an
    /// app, rollback target, job or task array names, every digest they
    /// pin, and the binaries of an active upgrade (paused included).
    pub fn tag_pins(&self) -> crate::pickle::types::TagPins {
        let mut pins = crate::pickle::types::TagPins::default();
        for image in self.image_references() {
            pins.pin_image(image);
        }
        if let Some(upgrade) = &self.active_upgrade {
            for digest in upgrade.binary_digests() {
                pins.pin_digest(&digest);
            }
        }
        pins
    }

    /// Every image reference in desired state: app, init-container and
    /// sidecar images, rollback targets, job definitions and task-array
    /// templates.
    fn image_references(&self) -> impl Iterator<Item = &str> {
        let rollback_targets = self
            .rollouts
            .values()
            .flat_map(|rollouts| rollouts.released.iter());
        let apps = self
            .apps
            .values()
            .chain(rollback_targets)
            .flat_map(|spec| spec.image_references());
        let jobs = self
            .task_arrays
            .jobs()
            .definitions()
            .filter_map(|(_, record)| record.definition.template.image.as_deref());
        let arrays = self
            .task_arrays
            .iter()
            .filter_map(|(_, record)| record.template.image.as_deref());
        apps.chain(jobs).chain(arrays)
    }

    /// Turn a restored state into the first state of a new recovery epoch
    /// (12b.2 D21/CP12).
    ///
    /// Bumps the epoch above both this state's and `floor` (the newest epoch
    /// the recovering node's fence record knows of, so a fenced node never
    /// lands on the epoch that fenced it), draws a fresh recovery id, drops
    /// the dead council's log position and membership so the recovered node
    /// starts a fresh term line, and lifts the catalogue generation above
    /// anything the old epoch published (#478).
    /// What a repeated [`RaftRequest::RetireEndpointExecution`] for
    /// `execution` would answer, read from committed state without writing
    /// it (#1440).
    ///
    /// `Some(released)` once the execution's fence has committed: a repeat
    /// write would change nothing and answer `released`. `None` when only
    /// the write can answer: the execution isn't fenced yet, or the write
    /// would refuse it.
    pub fn committed_producer_release(
        &self,
        node_id: &str,
        execution: &crate::grill::RuntimeExecution,
    ) -> Option<bool> {
        // The write refuses a retired node; leave that answer to it.
        if self.security_state.crl.retired_nodes.contains_key(node_id)
            || !self.producer_retirements.fences(node_id, execution)
        {
            return None;
        }
        // With the fence committed, the write withdraws nothing more: a
        // publication that names a fenced execution is refused. Check it
        // anyway, so the read never answers for a write that would change
        // the catalogue.
        let withdraws = self.endpoint_catalog.services.values().any(|service| {
            service.backends.iter().any(|backend| {
                self.producer_retirements
                    .blocks(&backend.node_id, backend.execution.as_ref())
            })
        });
        if withdraws {
            return None;
        }
        Some(self.producer_retirements.release_confirmed(
            node_id,
            execution,
            &self.endpoint_withdrawals,
        ))
    }

    pub fn enter_recovery_epoch(&mut self, floor: u64) {
        self.recovery_epoch = self.recovery_epoch.max(floor).saturating_add(1);
        self.recovery_id = Some(RecoveryId::random());
        self.recovered_council = Some(crate::moves::writer_lease::RecoveredCouncil {
            recovery_epoch: self.recovery_epoch,
            at_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| {
                    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                }),
        });
        self.last_applied_log = None;
        self.last_membership = StoredMembership::default();
        self.endpoint_withdrawals
            .enter_recovery_epoch(self.recovery_epoch);
        // Nobody yet knows which homes still have their disks (#3309).
        self.volume_holds = crate::cluster::volume_hold::recovery_holds(self);
    }
}

/// Serialises a `HashMap<K, V>` as a `Vec<(K, V)>`.
///
/// JSON requires string keys, but `AppId` is a struct. We serialise
/// these maps as arrays of key-value pairs instead.
mod map_as_vec {
    use super::*;

    pub fn serialize<K, V, S>(
        map: &super::Shared<HashMap<K, V>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        K: Serialize + Eq + Hash,
        V: Serialize,
        S: Serializer,
    {
        let vec: Vec<(&K, &V)> = map.iter().collect();
        vec.serialize(serializer)
    }

    pub fn deserialize<'de, K, V, D>(
        deserializer: D,
    ) -> Result<super::Shared<HashMap<K, V>>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let vec: Vec<(K, V)> = Vec::deserialize(deserializer)?;
        Ok(super::Shared::new(vec.into_iter().collect()))
    }
}

// ---------------------------------------------------------------------------
// CouncilConfig
// ---------------------------------------------------------------------------

/// Tuning knobs for Raft timers and thresholds.
///
/// Mapped to `openraft::Config` when creating a Raft instance.
#[derive(Debug, Clone)]
pub struct CouncilConfig {
    /// Interval between leader heartbeats (ms).
    pub heartbeat_interval_ms: u64,
    /// Minimum election timeout (ms).
    pub election_timeout_min_ms: u64,
    /// Maximum election timeout (ms).
    pub election_timeout_max_ms: u64,
    /// Number of applied entries before triggering a snapshot.
    pub snapshot_threshold: u64,
    /// Maximum log entries to keep after a snapshot.
    pub max_in_snapshot_log_to_keep: u64,
}

impl Default for CouncilConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval_ms: 150,
            election_timeout_min_ms: 1000,
            election_timeout_max_ms: 2000,
            snapshot_threshold: 10_000,
            max_in_snapshot_log_to_keep: 1000,
        }
    }
}

/// How long one snapshot chunk may take to be sent, received, decoded and
/// answered, in milliseconds (#2367).
///
/// openraft's default is 200 ms, and a chunk that misses it restarts the
/// whole install from offset 0, so a member on a slow link (or a slow CPU)
/// that needed a snapshot never caught up. The last chunk also waits for the
/// follower to decode the whole state and fsync it. Ten seconds is the
/// transport's own bound on any RPC.
pub const SNAPSHOT_CHUNK_TIMEOUT_MS: u64 = 10_000;

/// The most snapshot bytes one chunk carries (#2367).
///
/// openraft's default is 3 MiB. 256 KiB is about 342 KiB on the wire as
/// base64: under 300 ms on a 10 Mbit/s link, so a chunk fits its deadline
/// with a wide margin even on a poor link, and a failed chunk costs little
/// to resend.
pub const SNAPSHOT_CHUNK_BYTES: u64 = 256 * 1024;

/// The most log entries openraft puts in one AppendEntries (#2370).
///
/// openraft's own default, set here so the batch count is a decision. Bytes
/// are bounded separately, by [`LOG_READ_BUDGET_BYTES`].
pub const MAX_PAYLOAD_ENTRIES: u64 = 300;

/// The stored bytes of log entries a bounded log read returns, unless the
/// first entry alone is larger (#2370).
///
/// openraft reads each AppendEntries batch through
/// `limited_get_log_entries`, and gives the RPC `heartbeat_interval`
/// (150 ms) to complete. 4 MiB crosses a 1 Gbit/s link in about 35 ms, so a
/// batch of large entries fits its deadline with room for encoding and the
/// follower's fsync. Entries are stored as JSON, the encoding they travel
/// in, so stored bytes are close to frame bytes.
///
/// The budget doesn't make every link fast enough. On a slower link or
/// CPU, a batch that can't be sent within the deadline asks openraft for
/// half as many entries (#2783), and a single entry over 256 KiB, or too
/// slow to send within it, is sent on, between openraft's attempts at it
/// (#2786). What's left is the transport's own
/// 10 s limit on one RPC: an entry of [`MAX_ENTRY_BYTES`] needs about
/// 27 Mbit/s to cross in time.
pub const LOG_READ_BUDGET_BYTES: usize = 4 * 1024 * 1024;

/// The largest request, as JSON, a council write accepts (#2370).
///
/// An entry that can't fit an AppendEntries frame could never replicate,
/// and every later commit would wait behind it. 32 MiB leaves room under
/// the transport's send limit (48 MiB) and its receive limit (64 MiB), and
/// above the largest entry the council admits on purpose: a placement pass
/// of 131,072 placements is about 20 MB. An entry this size takes longer
/// than openraft's 150 ms to cross most links; its send carries on between
/// openraft's attempts at it, for up to the transport's 10 s (#2786). An
/// entry slower than that still never arrives.
pub const MAX_ENTRY_BYTES: usize = 32 * 1024 * 1024;

/// The length of `value` encoded as JSON, counted without building the
/// encoding.
pub fn json_len<T: Serialize>(value: &T) -> usize {
    /// A writer that keeps only the count of bytes written to it.
    struct ByteCounter(usize);

    impl std::io::Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut counter = ByteCounter(0);
    // A failure to serialise means the value can't be encoded at all; the
    // write path then fails at the log store's own encode, with its error.
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// Whether `value`'s JSON is longer than `limit` bytes, by an estimate
/// that never reads a string's contents (#2787).
///
/// [`json_len`] is exact, but `serde_json` scans each string for
/// characters to escape before it writes a byte of it, so even a counter
/// that gives up at the limit pays for the whole of a 32 MiB string. This
/// counts each string as its length plus its quotes and stops at the
/// first item that takes it past `limit`, so it costs at most `limit`
/// items of work, however large the value. It leaves out commas, and
/// escapes only lengthen JSON, so the estimate is never above
/// [`json_len`]: it answers "is this large?", for deciding where to
/// encode, not "will this fit?".
pub fn json_len_exceeds<T: Serialize>(value: &T, limit: usize) -> bool {
    let mut estimate = JsonLenEstimate { bytes: 0, limit };
    value.serialize(&mut estimate).is_err() && estimate.bytes > limit
}

/// The running estimate behind [`json_len_exceeds`].
struct JsonLenEstimate {
    bytes: usize,
    limit: usize,
}

/// The estimate passed its limit, or the value refused to serialise.
#[derive(Debug)]
struct OverTheLimit;

impl fmt::Display for OverTheLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("over the limit")
    }
}

impl std::error::Error for OverTheLimit {}

impl serde::ser::Error for OverTheLimit {
    fn custom<T: fmt::Display>(_message: T) -> Self {
        Self
    }
}

impl JsonLenEstimate {
    fn add(&mut self, bytes: usize) -> Result<(), OverTheLimit> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.limit {
            Err(OverTheLimit)
        } else {
            Ok(())
        }
    }

    fn add_number(&mut self, digits: String) -> Result<(), OverTheLimit> {
        self.add(digits.len())
    }
}

impl serde::ser::Serializer for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn serialize_bool(self, value: bool) -> Result<(), OverTheLimit> {
        self.add(if value { 4 } else { 5 })
    }
    fn serialize_i8(self, value: i8) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_i16(self, value: i16) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_i32(self, value: i32) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_i64(self, value: i64) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_i128(self, value: i128) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_u8(self, value: u8) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_u16(self, value: u16) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_u32(self, value: u32) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_u64(self, value: u64) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_u128(self, value: u128) -> Result<(), OverTheLimit> {
        self.add_number(value.to_string())
    }
    fn serialize_f32(self, _value: f32) -> Result<(), OverTheLimit> {
        self.add(1)
    }
    fn serialize_f64(self, _value: f64) -> Result<(), OverTheLimit> {
        self.add(1)
    }
    fn serialize_char(self, value: char) -> Result<(), OverTheLimit> {
        self.add(value.len_utf8() + 2)
    }
    fn serialize_str(self, value: &str) -> Result<(), OverTheLimit> {
        self.add(value.len() + 2)
    }
    fn serialize_bytes(self, value: &[u8]) -> Result<(), OverTheLimit> {
        // An array of numbers: at least a digit each.
        self.add(2 + value.len())
    }
    fn serialize_none(self) -> Result<(), OverTheLimit> {
        self.add(4)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), OverTheLimit> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), OverTheLimit> {
        self.add(4)
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<(), OverTheLimit> {
        self.add(4)
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<(), OverTheLimit> {
        self.add(variant.len() + 2)
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<(), OverTheLimit> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), OverTheLimit> {
        self.add(variant.len() + 5)?;
        value.serialize(self)
    }
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self, OverTheLimit> {
        self.add(2)?;
        Ok(self)
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self, OverTheLimit> {
        self.add(2)?;
        Ok(self)
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self, OverTheLimit> {
        self.add(2)?;
        Ok(self)
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self, OverTheLimit> {
        self.add(variant.len() + 7)?;
        Ok(self)
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self, OverTheLimit> {
        self.add(2)?;
        Ok(self)
    }
    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self, OverTheLimit> {
        self.add(2)?;
        Ok(self)
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self, OverTheLimit> {
        self.add(variant.len() + 7)?;
        Ok(self)
    }
}

impl serde::ser::SerializeSeq for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), OverTheLimit> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), OverTheLimit> {
        Ok(())
    }
}

impl serde::ser::SerializeTuple for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), OverTheLimit> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), OverTheLimit> {
        Ok(())
    }
}

impl serde::ser::SerializeTupleStruct for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), OverTheLimit> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), OverTheLimit> {
        Ok(())
    }
}

impl serde::ser::SerializeTupleVariant for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), OverTheLimit> {
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), OverTheLimit> {
        Ok(())
    }
}

impl serde::ser::SerializeMap for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), OverTheLimit> {
        key.serialize(&mut **self)
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), OverTheLimit> {
        self.add(1)?;
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), OverTheLimit> {
        Ok(())
    }
}

impl serde::ser::SerializeStruct for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), OverTheLimit> {
        self.add(key.len() + 3)?;
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), OverTheLimit> {
        Ok(())
    }
}

impl serde::ser::SerializeStructVariant for &mut JsonLenEstimate {
    type Ok = ();
    type Error = OverTheLimit;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), OverTheLimit> {
        self.add(key.len() + 3)?;
        value.serialize(&mut **self)
    }
    fn end(self) -> Result<(), OverTheLimit> {
        Ok(())
    }
}

impl CouncilConfig {
    /// Convert to an `openraft::Config`.
    pub fn to_openraft_config(&self) -> openraft::Config {
        openraft::Config {
            heartbeat_interval: self.heartbeat_interval_ms,
            election_timeout_min: self.election_timeout_min_ms,
            election_timeout_max: self.election_timeout_max_ms,
            snapshot_policy: openraft::SnapshotPolicy::LogsSinceLast(self.snapshot_threshold),
            max_in_snapshot_log_to_keep: self.max_in_snapshot_log_to_keep,
            install_snapshot_timeout: SNAPSHOT_CHUNK_TIMEOUT_MS,
            snapshot_max_chunk_size: SNAPSHOT_CHUNK_BYTES,
            max_payload_entries: MAX_PAYLOAD_ENTRIES,
            ..Default::default()
        }
    }
}

/// Type alias for the log state of our Raft configuration.
pub type CouncilLogState = LogState<TypeConfig>;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The size gate for encoding off the runtime (#2787): a large string
    /// is over, a small one isn't, and the estimate never goes above the
    /// exact length, whatever needs escaping.
    #[test]
    fn json_len_exceeds_judges_size_without_overestimating() {
        let limit = 256 * 1024;
        let large = RaftRequest::ConfigSet {
            key: "large".into(),
            value: "x".repeat(limit + 1),
        };
        let small = RaftRequest::ConfigSet {
            key: "small".into(),
            value: "x".repeat(100),
        };
        assert!(json_len_exceeds(&large, limit));
        assert!(!json_len_exceeds(&small, limit));
        // Every quote needs an escape: the exact JSON is twice as long.
        let escaped = RaftRequest::ConfigSet {
            key: "escaped".into(),
            value: "\"".repeat(limit / 2 + 1),
        };
        assert!(json_len(&escaped) > limit);
        assert!(
            !json_len_exceeds(&escaped, limit),
            "the estimate counts raw lengths, never more than the JSON"
        );
        for value in [&large, &small, &escaped] {
            let exact = json_len(value);
            assert!(
                !json_len_exceeds(value, exact),
                "never above the exact length"
            );
        }
    }

    #[test]
    fn raft_request_serialisation_round_trip() {
        let requests = vec![
            RaftRequest::AppSpec {
                app_id: AppId::new("web", "production"),
                spec: Box::new(AppSpec {
                    image: Some("myapp:v1".to_string()),
                    ..default_spec()
                }),
            },
            RaftRequest::AppDelete {
                app_id: AppId::new("old-app", "default"),
            },
            RaftRequest::SchedulingDecisions {
                expected_log_id: None,
                decisions: vec![SchedulingDecision {
                    app_id: AppId::new("web", "production"),
                    placements: vec![Placement {
                        node_id: crate::meat::types::NodeId::new("node-1"),
                        resources: crate::meat::types::Resources::new(500, 256 * 1024 * 1024, 0),
                        ordinal: 0,
                    }],
                }],
            },
            RaftRequest::ConfigSet {
                key: "max_apps".to_string(),
                value: "100".to_string(),
            },
            RaftRequest::Noop,
            RaftRequest::ManifestCommit(ManifestCommit {
                observed_gc_generation: 0,
                manifest: crate::pickle::types::ImageManifest {
                    digest: crate::pickle::types::Digest::from_sha256_hex(
                        "0000000000000000000000000000000000000000000000000000000000000001",
                    ),
                    config: crate::pickle::types::LayerDescriptor {
                        digest: crate::pickle::types::Digest::from_sha256_hex(
                            "0000000000000000000000000000000000000000000000000000000000000002",
                        ),
                        size: 1024,
                        media_type: "application/vnd.oci.image.config.v1+json".to_string(),
                        platform: None,
                    },
                    layers: vec![],
                    repository: "myapp".to_string(),
                    tags: std::collections::BTreeSet::new(),
                    total_size: 1024,
                    pushed_at: std::time::SystemTime::UNIX_EPOCH,
                    pushed_by: 1,
                    signature: None,
                },
                tag: "latest".to_string(),
                holder_nodes: std::collections::BTreeSet::from([1, 2]),
            }),
            RaftRequest::GcReport(GcReport {
                node_id: 2,
                deleted_layers: vec![crate::pickle::types::Digest::from_sha256_hex(
                    "0000000000000000000000000000000000000000000000000000000000000004",
                )],
            }),
            RaftRequest::DeleteTag(DeleteTag {
                repository: "myapp".to_string(),
                tag: "old".to_string(),
                deleted_at_unix_ms: 1,
            }),
            RaftRequest::ExpireManifest(crate::pickle::types::ExpireManifest {
                repository: "myapp".to_string(),
                digest: crate::pickle::types::Digest::from_sha256_hex(
                    "0000000000000000000000000000000000000000000000000000000000000001",
                ),
                untagged_at_unix_ms: 1,
            }),
            RaftRequest::PruneTag(crate::pickle::types::PruneTag {
                repository: "myapp".to_string(),
                tag: "build-1".to_string(),
                tagged_at_unix_ms: 1,
                keep: std::num::NonZeroU32::MIN,
                pruned_at_unix_ms: 2,
            }),
            RaftRequest::AttachSignature(AttachSignature {
                manifest_digest: crate::pickle::types::Digest::from_sha256_hex(
                    "0000000000000000000000000000000000000000000000000000000000000005",
                ),
                signature: crate::pickle::types::ImageSignature {
                    method: crate::pickle::types::SigningMethod::Keyless {
                        issuer: "https://test.reliaburger.dev".to_string(),
                        identity: "spiffe://test/ns/ci/job/build".to_string(),
                    },
                    signature: "MEUCIQD...".to_string(),
                    verification_material:
                        crate::pickle::types::VerificationMaterial::CertificateChain(vec![vec![
                            1, 2, 3,
                        ]]),
                    signed_at: std::time::SystemTime::UNIX_EPOCH,
                },
            }),
            RaftRequest::SecurityStateInit(Box::default()),
            RaftRequest::CreateJoinToken(crate::sesame::types::JoinToken {
                token_hash: [0xAB; 32],
                expires_at: std::time::SystemTime::UNIX_EPOCH,
                consumed: false,
                attestation_mode: crate::sesame::types::AttestationMode::None,
                node_id: "node-02".to_string(),
            }),
            RaftRequest::RevokeJoinToken {
                token_hash: [0xAB; 32],
            },
            RaftRequest::CreateApiToken(crate::sesame::types::ApiToken {
                fault_grant: None,
                name: "ci-deploy".to_string(),
                token_hash: vec![1, 2, 3],
                role: crate::sesame::types::ApiRole::Deployer,
                kind: crate::sesame::types::TokenKind::Human,
                scope: crate::sesame::types::TokenScope::default(),
                expires_at: None,
                created_at: std::time::SystemTime::UNIX_EPOCH,
                previous_secret: None,
            }),
            RaftRequest::RevokeApiToken {
                name: "ci-deploy".to_string(),
                now_unix_ms: 0,
            },
            RaftRequest::RotateApiToken(crate::sesame::types::TokenRotation {
                name: "ci-deploy".to_string(),
                token_hash: vec![7, 8, 9],
                rotated_at: std::time::SystemTime::UNIX_EPOCH,
                expires_at: None,
                previous_valid_until: Some(std::time::SystemTime::UNIX_EPOCH),
            }),
            RaftRequest::AllocateSerial,
        ];

        for req in &requests {
            let json = serde_json::to_string(req).unwrap();
            let decoded: RaftRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(*req, decoded);
        }
    }

    #[test]
    fn namespace_and_permission_raft_requests_round_trip() {
        let requests = vec![
            RaftRequest::NamespaceSpec {
                name: "team-backend".to_string(),
                spec: Box::new(crate::config::NamespaceSpec {
                    cpu: Some("8000m".to_string()),
                    memory: Some("16Gi".to_string()),
                    gpu: Some(2),
                    max_apps: Some(50),
                    max_replicas: Some(200),
                    secret_key: false,
                }),
            },
            RaftRequest::NamespaceDelete {
                name: "team-backend".to_string(),
            },
            RaftRequest::PermissionSpec {
                name: "deployer".to_string(),
                spec: Box::new(crate::config::PermissionSpec {
                    actions: vec!["deploy".to_string(), "scale".to_string()],
                    apps: vec!["web".to_string()],
                    namespaces: Some(vec!["production".to_string()]),
                }),
            },
            RaftRequest::PermissionDelete {
                name: "deployer".to_string(),
            },
            RaftRequest::PolicySpec {
                name: "no-latest".to_string(),
                spec: Box::new(crate::config::PolicySpec {
                    match_expression: Some("app.namespace == 'prod'".to_string()),
                    deny: Some("app.image.endsWith(':latest')".to_string()),
                    message: Some("pin a version".to_string()),
                    action: crate::config::PolicyAction::Warn,
                    applies_to: crate::config::PolicyTarget::Both,
                    default: serde_json::json!({ "env": { "TEAM": "payments" } })
                        .as_object()
                        .cloned(),
                }),
            },
            RaftRequest::PolicyDelete {
                name: "no-latest".to_string(),
            },
            RaftRequest::PolicyFenced {
                generation: 7,
                change: Box::new(RaftRequest::AppDelete {
                    app_id: AppId::new("web", "default"),
                }),
                declared: None,
            },
            RaftRequest::PolicyFenced {
                generation: 8,
                change: Box::new(RaftRequest::AppDelete {
                    app_id: AppId::new("web", "default"),
                }),
                declared: Some(Box::new(
                    toml::from_str::<AppSpec>("image = 'web:v1'").unwrap(),
                )),
            },
            RaftRequest::AppRelease {
                app_id: AppId::new("db", "pg"),
            },
            RaftRequest::RevisionFenced {
                app_id: AppId::new("web", "default"),
                revision: "ab".repeat(32),
                change: Box::new(RaftRequest::AppDelete {
                    app_id: AppId::new("web", "default"),
                }),
            },
        ];
        for req in &requests {
            let json = serde_json::to_string(req).unwrap();
            let decoded: RaftRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(*req, decoded);
        }
    }

    #[test]
    fn snapshot_must_not_forget_its_policies() {
        for field in ["policies", "policy_generation", "declared_apps"] {
            let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
            snapshot.as_object_mut().unwrap().remove(field);
            let error = serde_json::from_value::<DesiredState>(snapshot).unwrap_err();
            assert!(error.to_string().contains(field), "{error}");
        }
    }

    #[test]
    fn snapshot_must_not_forget_who_holds_each_address() {
        let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
        snapshot.as_object_mut().unwrap().remove("addresses");
        let error = serde_json::from_value::<DesiredState>(snapshot).unwrap_err();
        assert!(error.to_string().contains("addresses"), "{error}");
    }

    #[test]
    fn snapshot_must_not_forget_its_acme_certificates() {
        let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
        snapshot.as_object_mut().unwrap().remove("acme");
        let error = serde_json::from_value::<DesiredState>(snapshot).unwrap_err();
        assert!(error.to_string().contains("acme"), "{error}");
    }

    #[test]
    fn snapshot_must_not_forget_node_fault_ownership() {
        let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
        snapshot
            .as_object_mut()
            .unwrap()
            .remove("node_fault_reservations");
        let error = serde_json::from_value::<DesiredState>(snapshot).unwrap_err();
        assert!(error.to_string().contains("node_fault_reservations"));
    }

    #[test]
    fn publish_endpoints_raft_request_round_trips() {
        use crate::onion::catalog::{CatalogBackend, EndpointCatalog};
        use crate::onion::service_id::ServiceId;

        let catalog = EndpointCatalog::rebuild([(
            ServiceId::new("payments", "api"),
            3000,
            vec![CatalogBackend {
                execution: None,
                node_id: "node-b".to_string(),
                node_ip: std::net::Ipv4Addr::new(10, 0, 0, 2),
                host_port: 30002,
                healthy: true,
            }],
        )])
        .unwrap();
        let req = RaftRequest::PublishEndpoints {
            expected_generation: 42,
            changes: Box::new(EndpointCatalog::new().changes_to(&catalog)),
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: RaftRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, decoded);
        let mut value = serde_json::to_value(&req).unwrap();
        assert_eq!(value["PublishEndpoints"]["expected_generation"], 42);
        value["PublishEndpoints"]
            .as_object_mut()
            .unwrap()
            .remove("expected_generation");
        assert!(serde_json::from_value::<RaftRequest>(value).is_err());
    }

    #[test]
    fn council_config_default_values() {
        let cfg = CouncilConfig::default();
        assert_eq!(cfg.heartbeat_interval_ms, 150);
        assert_eq!(cfg.election_timeout_min_ms, 1000);
        assert_eq!(cfg.election_timeout_max_ms, 2000);
        assert_eq!(cfg.snapshot_threshold, 10_000);
        assert_eq!(cfg.max_in_snapshot_log_to_keep, 1000);
    }

    /// #2367: openraft's defaults give each snapshot chunk 200 ms and make
    /// it 3 MiB, so a chunk on a slow link never arrives in time and the
    /// install restarts from offset 0 for ever.
    #[test]
    fn a_snapshot_chunk_gets_seconds_and_fits_a_slow_link() {
        let config = CouncilConfig::default().to_openraft_config();
        assert!(
            config.install_snapshot_timeout >= 10_000,
            "a snapshot chunk gets {} ms",
            config.install_snapshot_timeout
        );
        assert!(
            config.snapshot_max_chunk_size <= 256 * 1024,
            "a snapshot chunk is {} bytes",
            config.snapshot_max_chunk_size
        );
    }

    #[test]
    fn council_node_info_display() {
        let info = CouncilNodeInfo::new("127.0.0.1:9000".parse().unwrap(), "node-1");
        let s = info.to_string();
        assert!(s.contains("node-1"));
        assert!(s.contains("127.0.0.1:9000"));
    }

    #[test]
    fn desired_state_default_is_empty() {
        let state = DesiredState::default();
        assert!(state.apps.is_empty());
        assert!(state.scheduling.is_empty());
        assert!(state.config.is_empty());
        assert!(state.last_applied_log.is_none());
    }

    /// #1120: a sidecar's pinned image is kept from registry expiry like
    /// its app's and its init containers'.
    #[test]
    fn a_sidecars_pinned_image_is_never_expired() {
        let mut state = DesiredState::default();
        let spec: AppSpec = toml::from_str(
            "image = \"web:v1@sha256:aaa\"\n\
             [[init]]\nimage = \"migrate:v1@sha256:bbb\"\n\
             [[sidecar]]\nname = \"proxy\"\nimage = \"envoy:1@sha256:ccc\"\n",
        )
        .unwrap();
        state.apps.insert(AppId::new("web", "default"), spec);
        let pinned = state.pinned_image_digests();
        for digest in ["sha256:aaa", "sha256:bbb", "sha256:ccc"] {
            assert!(pinned.contains(digest), "{digest} missing from {pinned:?}");
        }
    }

    #[test]
    fn raft_request_variants_are_distinct() {
        let app_spec = RaftRequest::AppSpec {
            app_id: AppId::new("web", "default"),
            spec: Box::new(AppSpec {
                image: Some("img:v1".to_string()),
                ..default_spec()
            }),
        };
        let app_delete = RaftRequest::AppDelete {
            app_id: AppId::new("web", "default"),
        };
        let noop = RaftRequest::Noop;

        assert_ne!(app_spec, app_delete);
        assert_ne!(app_spec, noop);
        assert_ne!(app_delete, noop);
    }

    #[test]
    fn each_recovery_gets_a_distinct_recovery_id() {
        let backup = DesiredState::default();
        let mut first = backup.clone();
        let mut second = backup;
        first.enter_recovery_epoch(0);
        second.enter_recovery_epoch(0);
        // Same backup, same epoch: only the id tells the two councils apart.
        assert_eq!(first.recovery_epoch, second.recovery_epoch);
        assert!(first.recovery_id.is_some());
        assert_ne!(first.recovery_id, second.recovery_id);
        let claim = |state: &DesiredState| RecoveryClaim {
            epoch: state.recovery_epoch,
            id: state.recovery_id,
        };
        assert!(claim(&first).conflicts_with(&claim(&second)));
        assert!(!claim(&first).conflicts_with(&claim(&first)));
    }

    #[test]
    fn entering_an_epoch_lands_above_the_floor() {
        let mut state = DesiredState {
            recovery_epoch: 1,
            ..DesiredState::default()
        };
        state.enter_recovery_epoch(4);
        assert_eq!(state.recovery_epoch, 5);
        state.enter_recovery_epoch(0);
        assert_eq!(state.recovery_epoch, 6);
    }

    #[test]
    fn a_recovery_id_round_trips_as_hex() {
        let id = RecoveryId(0x0123_4567_89ab_cdef_0011_2233_4455_6677);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, "\"0123456789abcdef0011223344556677\"");
        assert_eq!(serde_json::from_str::<RecoveryId>(&json).unwrap(), id);
        assert!(serde_json::from_str::<RecoveryId>("\"12\"").is_err());
    }

    #[test]
    fn an_unknown_recovery_id_never_conflicts() {
        let known = RecoveryClaim {
            epoch: 1,
            id: Some(RecoveryId(1)),
        };
        let unknown = RecoveryClaim { epoch: 1, id: None };
        assert!(!known.conflicts_with(&unknown));
        assert!(!unknown.conflicts_with(&known));
        let other_epoch = RecoveryClaim {
            epoch: 2,
            id: Some(RecoveryId(2)),
        };
        assert!(!known.conflicts_with(&other_epoch));
    }

    // -- The log and snapshot formats (#3403) -------------------------------

    /// One log entry, decoded from the JSON the log holds.
    fn decode(entry: serde_json::Value) -> Result<RaftRequest, serde_json::Error> {
        serde_json::from_value(entry)
    }

    /// Nothing proposed these kinds, so the log no longer knows them.
    #[test]
    fn the_kinds_nothing_proposed_no_longer_decode() {
        let removed = [
            serde_json::json!({"SchedulingDecision": crate::meat::types::SchedulingDecision {
                app_id: AppId::new("web", "production"),
                placements: vec![],
            }}),
            serde_json::json!({"UpdateLayerLocations": {"updates": []}}),
            serde_json::json!({"GitOpsCoordinatorElection": {
                "node_id": "node-1",
                "reason": "Initial",
                "timestamp": 1,
            }}),
            serde_json::json!({"RevokeCertificate": crate::sesame::types::CrlEntry {
                serial: crate::sesame::types::SerialNumber(10),
                issuer: crate::sesame::types::CaRole::Node,
                revoked_at: std::time::SystemTime::UNIX_EPOCH,
                reason: "lost".into(),
                expires_at: None,
            }}),
        ];
        for entry in removed {
            let error = decode(entry.clone()).expect_err(&entry.to_string());
            assert!(error.to_string().contains("unknown variant"), "{error}");
        }
    }

    /// A list of pairs is a JSON array of two-element arrays, which can
    /// never gain a field. Each of these three is a list of objects.
    #[test]
    fn the_lists_in_three_kinds_hold_named_fields() {
        let app = AppId::new("web", "production");
        let entries = [
            serde_json::json!({"QuotaBlocked": {"blocked": [{
                "app": app,
                "error": crate::meat::quota::QuotaError::CpuExceeded {
                    namespace: "production".into(),
                    current: 900,
                    requested: 200,
                    limit: 1000,
                },
            }]}}),
            serde_json::json!({"VolumeHoldsReleased": {"holds": [{
                "app": app,
                "node": NodeId::new("node-1"),
            }]}}),
            serde_json::json!({"Unschedulable": {"apps": [{
                "app": app,
                "why": crate::meat::types::Unschedulable {
                    placed: 1,
                    wanted: 3,
                    reason: crate::meat::types::UnplacedReason::NoReadyNode,
                },
            }]}}),
        ];
        for entry in entries {
            let request = decode(entry.clone()).unwrap_or_else(|error| panic!("{entry}: {error}"));
            assert_eq!(serde_json::to_value(&request).unwrap(), entry);
        }
    }

    /// Every field of a drain's start is required: an entry without
    /// `move_volumes` isn't read as "don't move them".
    #[test]
    fn a_drain_start_without_move_volumes_does_not_decode() {
        let mut entry = serde_json::to_value(RaftRequest::DrainStart {
            node_id: "node-1".into(),
            set_by: "alice".into(),
            started_at_unix_secs: 50,
            timeout_secs: 600,
            force: false,
            move_volumes: true,
        })
        .unwrap();
        assert!(decode(entry.clone()).is_ok());
        entry["DrainStart"]
            .as_object_mut()
            .unwrap()
            .remove("move_volumes");
        let error = decode(entry).unwrap_err();
        assert!(error.to_string().contains("move_volumes"), "{error}");
    }

    /// Times in seconds are `_unix_secs` throughout the enum.
    #[test]
    fn a_job_apply_commit_names_its_time_in_unix_seconds() {
        let entry = serde_json::json!({"JobApplyCommit": {
            "operation_id": "op-1",
            "now_unix_secs": 120,
        }});
        let request = decode(entry.clone()).unwrap();
        assert_eq!(serde_json::to_value(&request).unwrap(), entry);
        let old = serde_json::json!({"JobApplyCommit": {
            "operation_id": "op-1",
            "now_epoch_secs": 120,
        }});
        assert!(decode(old).is_err());
    }

    /// The two join-token kinds are named for what they do; the old name of
    /// the join's own entry is gone.
    #[test]
    fn the_join_token_kinds_are_revoke_and_consume() {
        let token_hash = [0xAB_u8; 32];
        for kind in ["RevokeJoinToken", "ConsumeJoinToken"] {
            let entry = serde_json::json!({kind: {"token_hash": token_hash}});
            let request = decode(entry.clone()).unwrap_or_else(|error| panic!("{kind}: {error}"));
            assert_eq!(serde_json::to_value(&request).unwrap(), entry);
        }
        let old = serde_json::json!({"ConsumeJoinTokenForIssue": {"token_hash": token_hash}});
        assert!(decode(old).is_err());
    }

    /// A field this release doesn't know stops the entry from decoding. Read
    /// and dropped, it would apply differently here than on the node that
    /// wrote it, and the replicas would differ.
    #[test]
    fn an_entry_with_a_field_this_release_does_not_know_does_not_decode() {
        let app = AppId::new("web", "production");
        let entries = [
            serde_json::json!({"AppDelete": {"app_id": app, "surprise": 1}}),
            serde_json::json!({"UpgradeClear": {"upgrade_id": "u-1", "surprise": true}}),
            // Inside a wrapper's own fields, and inside the change it carries.
            serde_json::json!({"LeaseFenced": {
                "lease_generation": 1,
                "change": {"AppStop": {"app_id": app}},
                "surprise": null,
            }}),
            serde_json::json!({"LeaseFenced": {
                "lease_generation": 1,
                "change": {"AppStop": {"app_id": app, "surprise": "x"}},
            }}),
            // Inside the council's own types that a kind carries.
            serde_json::json!({"VolumeHoldsReleased": {"holds": [{
                "app": app,
                "node": NodeId::new("node-1"),
                "surprise": 1,
            }]}}),
            serde_json::json!({"QuotaBlocked": {"blocked": [{
                "app": app,
                "error": crate::meat::quota::QuotaError::CpuExceeded {
                    namespace: "production".into(),
                    current: 900,
                    requested: 200,
                    limit: 1000,
                },
                "surprise": 1,
            }]}}),
            serde_json::json!({"Unschedulable": {"apps": [{
                "app": app,
                "why": crate::meat::types::Unschedulable {
                    placed: 1,
                    wanted: 3,
                    reason: crate::meat::types::UnplacedReason::NoReadyNode,
                },
                "surprise": 1,
            }]}}),
        ];
        for entry in entries {
            let error = decode(entry.clone()).expect_err(&entry.to_string());
            assert!(error.to_string().contains("unknown field"), "{error}");
            // The same entry without the field decodes: the field alone
            // is what's refused.
            let known = without_surprise(entry);
            assert!(decode(known.clone()).is_ok(), "{known}");
        }
    }

    /// `value` with every `surprise` key removed, at any depth.
    fn without_surprise(mut value: serde_json::Value) -> serde_json::Value {
        match &mut value {
            serde_json::Value::Object(fields) => {
                fields.remove("surprise");
                for field in fields.values_mut() {
                    *field = without_surprise(field.take());
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    *item = without_surprise(item.take());
                }
            }
            _ => {}
        }
        value
    }

    /// A snapshot holds the whole `DesiredState`. A top-level field this
    /// release doesn't know is a collection it would silently lose.
    #[test]
    fn a_snapshot_with_a_field_this_release_does_not_know_does_not_decode() {
        let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
        assert!(serde_json::from_value::<DesiredState>(snapshot.clone()).is_ok());
        snapshot
            .as_object_mut()
            .unwrap()
            .insert("surprise".into(), serde_json::json!([]));
        let error = serde_json::from_value::<DesiredState>(snapshot).unwrap_err();
        assert!(
            error.to_string().contains("unknown field `surprise`"),
            "{error}"
        );
    }

    /// The council's other types that can be decoded refuse unknown fields
    /// too: a member, in the log's and the snapshot's membership; a recovery
    /// claim; and what a start replaces, inside `UpgradeStart`.
    #[test]
    fn the_councils_other_replicated_types_refuse_unknown_fields() {
        let member = serde_json::json!({"addr": "127.0.0.1:9000", "name": "node-1"});
        assert!(serde_json::from_value::<CouncilNodeInfo>(member).is_ok());
        let member = serde_json::json!({"addr": "127.0.0.1:9000", "name": "node-1", "surprise": 1});
        assert!(serde_json::from_value::<CouncilNodeInfo>(member).is_err());

        let claim = serde_json::json!({"epoch": 1, "id": null});
        assert!(serde_json::from_value::<RecoveryClaim>(claim).is_ok());
        let claim = serde_json::json!({"epoch": 1, "id": null, "surprise": 1});
        assert!(serde_json::from_value::<RecoveryClaim>(claim).is_err());

        let replaces = serde_json::json!({"Resume": {"id": "u-0"}});
        assert!(serde_json::from_value::<ReplacesPaused>(replaces).is_ok());
        let replaces = serde_json::json!({"Resume": {"id": "u-0", "surprise": 1}});
        assert!(serde_json::from_value::<ReplacesPaused>(replaces).is_err());
    }

    /// Nothing wrote `gitops_coordinator`, so a snapshot no longer has it.
    #[test]
    fn a_snapshot_has_no_gitops_coordinator() {
        let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
        let fields = snapshot.as_object_mut().unwrap();
        assert!(!fields.contains_key("gitops_coordinator"));
        fields.insert("gitops_coordinator".into(), serde_json::Value::Null);
        let error = serde_json::from_value::<DesiredState>(snapshot).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unknown field `gitops_coordinator`"),
            "{error}"
        );
    }

    /// A hold is an object with `app` and `node`, so it can gain a field.
    #[test]
    fn a_snapshot_names_each_volume_hold() {
        let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
        let holds = serde_json::json!([
            {"app": AppId::new("cache", "default"), "node": "node-02"},
            {"app": AppId::new("db", "default"), "node": "node-01"},
        ]);
        snapshot["volume_holds"] = holds.clone();
        let state: DesiredState = serde_json::from_value(snapshot).unwrap();
        assert_eq!(state.volume_holds.len(), 2);
        // Written in the set's order, whatever order they were read in.
        assert_eq!(serde_json::to_value(&state).unwrap()["volume_holds"], holds);
        let mut reversed = serde_json::to_value(DesiredState::default()).unwrap();
        reversed["volume_holds"] = serde_json::json!([holds[1], holds[0]]);
        let state: DesiredState = serde_json::from_value(reversed).unwrap();
        assert_eq!(serde_json::to_value(&state).unwrap()["volume_holds"], holds);
    }

    /// An override names its app as an `AppId` and holds the count, nothing
    /// else: the reason the autoscaler gave isn't stored.
    #[test]
    fn a_snapshot_names_each_autoscale_override() {
        let mut snapshot = serde_json::to_value(DesiredState::default()).unwrap();
        let overrides = serde_json::json!([{
            "app": AppId::new("web", "default"),
            "replicas": 5,
        }]);
        snapshot["autoscale_overrides"] = overrides.clone();
        let state: DesiredState = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(state.autoscale_overrides.len(), 1);
        assert_eq!(
            serde_json::to_value(&state).unwrap()["autoscale_overrides"],
            overrides
        );
        snapshot["autoscale_overrides"][0]["reason"] = "cpu above target".into();
        let error = serde_json::from_value::<DesiredState>(snapshot).unwrap_err();
        assert!(
            error.to_string().contains("unknown field `reason`"),
            "{error}"
        );
    }

    /// A tick's answer names each refused write's array and reason.
    #[test]
    fn a_task_array_tick_names_what_it_refused() {
        let answer = serde_json::json!({"TaskArrayTicked": {"refused": [
            {"batch_id": 7, "reason": "unknown array"},
        ]}});
        let response: CouncilResponse = serde_json::from_value(answer.clone()).unwrap();
        assert_eq!(serde_json::to_value(&response).unwrap(), answer);
    }

    /// Helper to create a minimal AppSpec for tests.
    fn default_spec() -> AppSpec {
        toml::from_str(r#"image = "test:v1""#).unwrap()
    }
}
