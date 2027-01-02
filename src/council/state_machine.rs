//! Raft state machine that maintains desired cluster state.
//!
//! Applies `RaftRequest` entries to an in-memory `DesiredState` and
//! supports JSON-based snapshots for follower catch-up.

use std::io::Cursor;
use std::sync::Arc;

use openraft::storage::RaftStateMachine;
use openraft::{
    EntryPayload, LogId, RaftSnapshotBuilder, Snapshot, SnapshotMeta, StorageError, StorageIOError,
    StoredMembership,
};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use super::durable_log::{CloseGate, lock_gate};
use super::types::{
    CouncilNodeInfo, CouncilResponse, DesiredState, RaftRequest, ReplacesPaused, Shared, TypeConfig,
};
use crate::sesame::types::AgeKeyScope;

/// Persisted snapshot: `data` = JSON of `DesiredState` (which itself carries
/// `last_applied_log` + `last_membership`), `index` = snapshot counter,
/// `version` = on-disk format version, `checksum` = SHA-256 of `data`.
/// All four keys are written in one transaction, so they are always coherent.
const SNAPSHOT: TableDefinition<&str, &[u8]> = TableDefinition::new("raft_snapshot");
const SNAP_DATA_KEY: &str = "data";
const SNAP_INDEX_KEY: &str = "index";
const SNAP_VERSION_KEY: &str = "version";
const SNAP_CHECKSUM_KEY: &str = "checksum";

/// Snapshot format version this binary writes. Bump it when the persisted
/// layout changes incompatibly; loading rejects versions it doesn't know.
const SNAPSHOT_FORMAT_VERSION: u32 = crate::compatibility::CURRENT.state;

/// Errors opening or validating the persisted snapshot store.
///
/// Every variant is startup-fatal: after log compaction the snapshot is the
/// only copy of the covered log prefix, so a snapshot that cannot be trusted
/// must refuse startup instead of booting an empty cluster state (CP3).
#[derive(Debug, thiserror::Error)]
pub enum SnapshotStoreError {
    #[error(transparent)]
    Transaction(#[from] redb::TransactionError),
    #[error(transparent)]
    Table(#[from] redb::TableError),
    #[error(transparent)]
    Storage(#[from] redb::StorageError),
    #[error(transparent)]
    Commit(#[from] redb::CommitError),
    #[error("snapshot payload failed checksum verification: stored {stored}, computed {computed}")]
    ChecksumMismatch { stored: String, computed: String },
    #[error("snapshot records format version {version} but no checksum")]
    MissingChecksum { version: u32 },
    #[error("snapshot format version {found} is not supported (this binary requires {supported})")]
    UnsupportedVersion { found: u32, supported: u32 },
    #[error("snapshot version marker is malformed: expected 4 bytes, found {found}")]
    MalformedVersion { found: usize },
    #[error("snapshot present but failed to decode: {0}")]
    Decode(serde_json::Error),
    #[error(
        "raft log purged up to index {purged_index} but no snapshot exists to cover it; compacted state cannot be reconstructed"
    )]
    PurgedWithoutSnapshot { purged_index: u64 },
    #[error(
        "raft log purged up to index {purged_index} but the snapshot only covers up to index {snapshot_index}; compacted state cannot be reconstructed"
    )]
    PurgedBeyondSnapshot {
        purged_index: u64,
        snapshot_index: u64,
    },
    #[error("raft log store read failed: {0}")]
    LogRead(StorageError<u64>),
}

crate::error_chain::cause_from!(
    SnapshotStoreError::Decode(serde_json::Error),
    SnapshotStoreError::LogRead(StorageError<u64>),
);

#[cfg(test)]
thread_local! {
    // Observe real desired-state writes on this test's current-thread runtime.
    static PREREQUISITE_NAMESPACE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// ---------------------------------------------------------------------------
// Inner state
// ---------------------------------------------------------------------------

/// The entry being applied and the admission revision immediately before it.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApplyEntryPosition {
    /// Shared planning revision, captured before advancing the applied log.
    pub previous_log_id: Option<LogId<u64>>,
    /// Current entry; leader-term guards continue to use this position.
    pub current_log_id: Option<LogId<u64>>,
}

#[derive(Default)]
struct StateMachineInner {
    state: DesiredState,
    snapshot_index: u64,
    /// The latest snapshot's bytes, kept once: the copy here, the one
    /// persisted to redb and the one the snapshot builder returns share it
    /// (#2452).
    snapshot_data: Option<Arc<Vec<u8>>>,
    /// The log id and membership `snapshot_data` covers. The live `state`
    /// moves on as entries apply; a snapshot handed to a learner must
    /// describe its own contents, or the learner records a log position its
    /// state doesn't hold.
    snapshot_last_log_id: Option<LogId<u64>>,
    snapshot_membership: StoredMembership<u64, CouncilNodeInfo>,
    /// The name `snapshot_data` goes by, made once with it by
    /// [`snapshot_id_for`].
    snapshot_id: String,
    /// When set, snapshots are persisted through it so applied state
    /// survives a restart (the durable log replays only the post-snapshot
    /// tail). It doesn't keep the store open: a snapshot build openraft
    /// spawns and never joins holds this state past the node's stop.
    snapshot_writer: Option<SnapshotWriter>,
    /// Set while a proposal writes its apps (#1682): each app ends at
    /// exactly the spec the proposal showed, restart stamp and all, so an
    /// AppSpec write doesn't keep the stored stamp.
    exact_app_writes: bool,
}

// Manual Debug: `redb::Database` isn't `Debug`, and its contents aren't useful
// to print anyway.
impl std::fmt::Debug for StateMachineInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateMachineInner")
            .field("snapshot_index", &self.snapshot_index)
            .field("has_snapshot", &self.snapshot_data.is_some())
            .field("durable", &self.snapshot_writer.is_some())
            .finish()
    }
}

/// Write the latest snapshot (data + index + version + checksum) to redb,
/// fsyncing on commit. The version and checksum keys land in the same write
/// transaction as the payload they describe.
///
/// A write whose `index` isn't newer than the stored one is skipped (#2049).
/// openraft builds a snapshot in a spawned task while it installs one inline,
/// so their commits can land in either order. The counter was taken under
/// the state lock, so it orders the states, and an older snapshot committing
/// late must not replace a newer one whose log openraft has already purged.
// `redb::Error` is large but dictated by the crate; boxing it here buys nothing.
#[allow(clippy::result_large_err)]
fn persist_snapshot(db: &Database, data: &[u8], index: u64) -> Result<(), redb::Error> {
    let checksum = snapshot_checksum(data);
    let wtx = db.begin_write()?;
    {
        let mut t = wtx.open_table(SNAPSHOT)?;
        let stored = t
            .get(SNAP_INDEX_KEY)?
            .and_then(|stored| <[u8; 8]>::try_from(stored.value()).ok())
            .map(u64::from_le_bytes);
        if stored.is_some_and(|stored| stored >= index) {
            drop(t);
            wtx.abort()?;
            return Ok(());
        }
        t.insert(SNAP_DATA_KEY, data)?;
        t.insert(SNAP_INDEX_KEY, index.to_le_bytes().as_slice())?;
        t.insert(
            SNAP_VERSION_KEY,
            SNAPSHOT_FORMAT_VERSION.to_le_bytes().as_slice(),
        )?;
        t.insert(SNAP_CHECKSUM_KEY, checksum.as_slice())?;
    }
    wtx.commit()?;
    Ok(())
}

/// Persist a snapshot on the blocking pool (M7). `persist_snapshot` commits to
/// redb, which fsyncs — running it inline on an async openraft method blocked a
/// tokio runtime worker on disk I/O. A panic in the task maps to a write error.
// `StorageError<u64>` is large but dictated by openraft; boxing it buys nothing.
#[allow(clippy::result_large_err)]
async fn persist_snapshot_blocking(
    writer: SnapshotWriter,
    data: Arc<Vec<u8>>,
    index: u64,
) -> Result<(), StorageError<u64>> {
    match tokio::task::spawn_blocking(move || writer.persist(&data, index)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(StorageError::from(StorageIOError::write_state_machine(&e))),
        Err(e) => Err(StorageError::from(StorageIOError::write_state_machine(&e))),
    }
}

/// One state machine handle's share of `snapshot.redb`: the handles keep the
/// file open, and the last one to drop closes it.
///
/// It drops only once no snapshot write is in flight (#2591's pattern for
/// the Raft log): a write holds the database only under the store's
/// [`CloseGate`], and the last handle takes the same gate as it drops and
/// marks the store closed. The file is closed when that drop returns, so a
/// reopen straight after works.
#[derive(Clone)]
struct SnapshotStoreHandle {
    db: Arc<Database>,
    closed: Arc<CloseGate>,
}

impl SnapshotStoreHandle {
    /// A writer for this store that doesn't keep it open.
    fn writer(&self) -> SnapshotWriter {
        SnapshotWriter {
            db: Arc::downgrade(&self.db),
            closed: Arc::clone(&self.closed),
        }
    }
}

impl Drop for SnapshotStoreHandle {
    /// The last handle marks the store closed, after waiting for a write in
    /// flight to let go of the database. The database drops after this
    /// returns, closing the file.
    fn drop(&mut self) {
        // BLOCKING-OK: waits for at most one snapshot commit already in flight.
        let mut closed = lock_gate(&self.closed);
        // A writer holds the database only under this lock, so with it held
        // every other strong reference is another handle.
        if Arc::strong_count(&self.db) == 1 {
            *closed = true;
        }
    }
}

// Manual Debug: `redb::Database` isn't `Debug`.
impl std::fmt::Debug for SnapshotStoreHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotStoreHandle")
            .finish_non_exhaustive()
    }
}

/// Writes snapshots to `snapshot.redb` without keeping it open.
///
/// openraft builds a snapshot in a task it spawns and never joins, so a
/// build can outlive every state machine handle. It holds a weak reference
/// (`std::sync::Weak`), which upgrades only for a write, under the store's
/// [`CloseGate`].
#[derive(Clone)]
struct SnapshotWriter {
    db: std::sync::Weak<Database>,
    closed: Arc<CloseGate>,
}

impl SnapshotWriter {
    /// Persist a snapshot while the store is open. Blocking. A store that
    /// has closed refuses the write: the node has stopped, and openraft,
    /// which asked for it, has gone.
    // `redb::Error` is large but dictated by the crate; boxing it buys nothing.
    #[allow(clippy::result_large_err)]
    fn persist(&self, data: &[u8], index: u64) -> Result<(), redb::Error> {
        let closed = lock_gate(&self.closed);
        let db = match self.db.upgrade() {
            Some(db) if !*closed => db,
            _ => {
                return Err(redb::Error::Io(std::io::Error::other(
                    "the snapshot store has closed",
                )));
            }
        };
        persist_snapshot(&db, data, index)
        // `db` is dropped here, before `closed` (locals drop in reverse
        // order), so a handle waiting at the gate is never left with this
        // write still holding the database.
    }
}

/// Name a snapshot after the log position it covers, a random value and this
/// node's snapshot counter (#2051). openraft keeps receiving into one stream
/// while the id stays the same, and every node counts its own snapshots, so a
/// counter alone let a new leader's chunks land on top of an old leader's
/// snapshot of the same number. The random part keeps two snapshots of the
/// same log position apart too: their JSON needn't match byte for byte.
fn snapshot_id_for(last_log_id: Option<LogId<u64>>, counter: u64) -> String {
    let position = last_log_id.map_or_else(
        || "none".to_string(),
        |log_id| {
            format!(
                "{}-{}-{}",
                log_id.leader_id.term, log_id.leader_id.node_id, log_id.index
            )
        },
    );
    format!("{position}-{:016x}-{counter}", rand::random::<u64>())
}

/// SHA-256 of the snapshot payload bytes.
fn snapshot_checksum(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Read the stored format version, `None` when the store has no version key.
// `SnapshotStoreError` is large but dictated by the errors it wraps.
#[allow(clippy::result_large_err)]
fn read_snapshot_version(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<Option<u32>, SnapshotStoreError> {
    match table.get(SNAP_VERSION_KEY)? {
        Some(guard) => {
            let bytes = guard.value().to_vec();
            let bytes: [u8; 4] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| SnapshotStoreError::MalformedVersion { found: bytes.len() })?;
            Ok(Some(u32::from_le_bytes(bytes)))
        }
        None => Ok(None),
    }
}

/// Verify the stored checksum matches the payload bytes.
// `SnapshotStoreError` is large but dictated by the errors it wraps.
#[allow(clippy::result_large_err)]
fn verify_snapshot_checksum(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    payload: &[u8],
) -> Result<(), SnapshotStoreError> {
    let stored = table
        .get(SNAP_CHECKSUM_KEY)?
        .ok_or(SnapshotStoreError::MissingChecksum {
            version: SNAPSHOT_FORMAT_VERSION,
        })?
        .value()
        .to_vec();
    let computed = snapshot_checksum(payload);
    if stored != computed {
        return Err(SnapshotStoreError::ChecksumMismatch {
            stored: hex::encode(stored),
            computed: hex::encode(computed),
        });
    }
    Ok(())
}

/// `replicas` held inside an `[autoscale]` block's `[min, max]`. A `min`
/// above `max` can't reach the log (validation refuses it), but the clamp
/// mustn't panic on one.
/// A proposal entry's answer.
/// Why a start can't take the slot that holds `active` (its id, and
/// whether it's paused), if it can't. An empty slot takes a start that
/// replaces nothing; a paused run gives way only to a start that names it.
fn refuse_replacing(
    kind: &str,
    active: Option<(&str, bool)>,
    replaces: Option<&ReplacesPaused>,
) -> Option<String> {
    let named = replaces.map(|replaces| match replaces {
        ReplacesPaused::Resume { id } | ReplacesPaused::Supersede { id, .. } => id.as_str(),
    });
    match (active, named) {
        (None, None) => None,
        (None, Some(named)) => Some(format!("{kind} {named} isn't paused any more")),
        (Some((id, true)), Some(named)) if id == named => None,
        (Some((id, true)), Some(named)) => {
            Some(format!("{kind} {named} isn't paused any more; {id} is"))
        }
        (Some((id, false)), Some(_)) => Some(format!("{kind} {id} isn't paused any more")),
        (Some((id, _)), None) => Some(format!("{kind} {id} is in progress")),
    }
}

/// The app a spec write changes, through the policy and lease fences
/// around it: what a `RevisionFenced` entry may carry (#2872).
fn fenced_spec_write(write: &RaftRequest) -> Option<&crate::meat::types::AppId> {
    match write {
        RaftRequest::AppSpec { app_id, .. } => Some(app_id),
        RaftRequest::PolicyFenced { change, .. } | RaftRequest::LeaseFenced { change, .. } => {
            fenced_spec_write(change)
        }
        _ => None,
    }
}

fn proposal_response(outcome: crate::proposal::ProposalOutcome) -> Option<CouncilResponse> {
    Some(CouncilResponse::Proposal(Box::new(outcome)))
}

fn clamp_to_bounds(replicas: u32, autoscale: &crate::config::app::AutoscaleSpec) -> u32 {
    replicas.max(autoscale.min).min(autoscale.max)
}

impl StateMachineInner {
    fn registry_publication_is_current(
        &self,
        commit: &crate::pickle::types::ManifestCommit,
    ) -> bool {
        commit.holder_nodes.iter().all(|node| {
            self.state
                .registry_gc_generations
                .get(node)
                .copied()
                .unwrap_or(0)
                == commit.observed_gc_generation
        })
    }

    fn registry_node_retired(&self, node_id: u64) -> bool {
        self.state
            .security_state
            .crl
            .retired_nodes
            .keys()
            .any(|name| crate::cluster::identity::raft_id_from_name(name) == node_id)
    }

    fn lease_workloads_absent(&self, lease: &crate::testkit::lease::TestLease) -> bool {
        use crate::testkit::lease::{LeasedResource, TestLeaseState};
        matches!(lease.state, TestLeaseState::Cleaning { .. })
            && lease.placements.is_empty()
            && lease.resources.iter().all(|resource| match resource {
                LeasedResource::App { app_id } => !self.state.apps.contains_key(app_id),
                LeasedResource::Job { job_id } => {
                    self.state
                        .task_arrays
                        .jobs()
                        .definition(&job_id.namespace, &job_id.name)
                        .is_none()
                        && self
                            .state
                            .task_arrays
                            .deployment_owner(&job_id.name, &job_id.namespace)
                            .is_none()
                }
                LeasedResource::Namespace { name } => !self.state.namespaces.contains_key(name),
                LeasedResource::ApiToken { name, .. } => !self
                    .state
                    .security_state
                    .api_tokens
                    .iter()
                    .any(|token| token.name == *name),
            })
    }

    /// Check one decision of a placement pass without writing anything.
    /// A decision for a test-lease namespace records its placements in
    /// `leases`, a copy of the test leases taken on first use, so the
    /// pass's later decisions see them and the caller commits the copy only
    /// once the whole pass passes.
    fn check_scheduling_decision(
        &self,
        decision: &crate::meat::SchedulingDecision,
        leases: &mut Option<std::collections::BTreeMap<String, crate::testkit::lease::TestLease>>,
    ) -> Option<CouncilResponse> {
        if decision.placements.iter().any(|placement| {
            self.state
                .security_state
                .crl
                .retired_nodes
                .contains_key(&placement.node_id.0)
        }) {
            return Some(CouncilResponse::Refused {
                reason: "placement targets a retired node identity".into(),
            });
        }
        // A replica a move holds stays where the move has it (#657): a pass
        // may drop it (a stop or a scale-in), never place it elsewhere.
        for replica in self.state.moves.held_of(&decision.app_id) {
            let placed = decision
                .placements
                .iter()
                .find(|placement| placement.ordinal == replica.ordinal);
            if let Some(placement) = placed
                && self.placed_on(replica).as_ref() != Some(&placement.node_id)
            {
                return Some(CouncilResponse::Refused {
                    reason: format!("{replica} is held by a move; it stays where the move has it"),
                });
            }
        }
        // An instance is named after its ordinal, so two placements
        // sharing one would give two replicas the same id (#398).
        let mut ordinals = std::collections::HashSet::new();
        if !decision
            .placements
            .iter()
            .all(|placement| ordinals.insert(placement.ordinal))
        {
            return Some(CouncilResponse::Refused {
                reason: format!("two placements of {} share an ordinal", decision.app_id),
            });
        }

        if decision.app_id.namespace.starts_with("rbtest-") {
            let resource = crate::testkit::lease::LeasedResource::App {
                app_id: decision.app_id.clone(),
            };
            let Some(lease) = leases
                .get_or_insert_with(|| self.state.test_leases.clone())
                .values_mut()
                .find(|lease| lease.resources.contains(&resource))
            else {
                return Some(CouncilResponse::Refused {
                    reason: "leased scheduling requires an owner".into(),
                });
            };
            if !matches!(lease.state, crate::testkit::lease::TestLeaseState::Active)
                || !self.state.apps.contains_key(&decision.app_id)
            {
                return Some(CouncilResponse::Refused {
                    reason: "lease is cleaning or application was deleted".into(),
                });
            }
            let mut owners = lease.placements.clone();
            for placement in &decision.placements {
                if placement.node_id.0.is_empty() {
                    return Some(CouncilResponse::Refused {
                        reason: "placement node is empty".into(),
                    });
                }
                owners.insert(crate::testkit::lease::LeasedPlacement {
                    app_id: decision.app_id.clone(),
                    node_id: placement.node_id.clone(),
                });
            }
            if owners.len() > crate::testkit::lease::MAX_LEASED_PLACEMENTS {
                return Some(CouncilResponse::Refused {
                    reason: "lease placement history limit reached".into(),
                });
            }
            lease.placements = owners;
        }
        None
    }

    /// What desired state says about a move's app, for its admission.
    fn move_admission(&self, change: &crate::moves::MoveChange) -> crate::moves::Admission {
        crate::moves::admission(&self.state, change)
    }

    /// Cancel the live move of `stop`'s replica from `node`, if it hasn't
    /// activated: a forced drain stops the replica in place instead.
    fn cancel_unactivated_move(
        &mut self,
        stop: &crate::cluster::drain::ForcedStop,
        node: &str,
        at_unix_secs: u64,
    ) {
        let replica = crate::moves::Replica {
            app: stop.app.clone(),
            ordinal: stop.ordinal,
        };
        let Some(id) = self
            .state
            .moves
            .live_for(&replica)
            .filter(|record| record.source.0 == node && !record.phase.activated())
            .map(|record| record.id)
        else {
            return;
        };
        let cancel = crate::moves::MoveChange::Cancel {
            id,
            reason: format!("the drain of {node} was forced: the replica stops in place"),
            at_unix_ms: at_unix_secs.saturating_mul(1000),
        };
        let admission = self.move_admission(&cancel);
        if self.state.moves.apply(&cancel, &admission).is_ok() {
            self.release_move_step(&replica.app, id);
        }
    }

    /// Hold `id`'s replica step in its app's budget (#657, #3124): a cold
    /// move takes its replica down from the stop until the target starts
    /// it, so it spends one of the app's `max_unavailable`, as a drain's or
    /// a rollout's step does.
    fn hold_move_step(&mut self, record: &crate::moves::MoveRecord) {
        let step = crate::meat::deploy_types::ReplicaStep {
            ordinal: record.replica.ordinal,
            from: record.source.0.clone(),
            holder: crate::meat::deploy_types::StepHolder::Move { id: record.id.0 },
            unavailable: 1,
            surge: 0,
            granted_at_unix_ms: record.requested_at_unix_ms,
        };
        self.state
            .rollouts
            .entry(record.replica.app.clone())
            .or_default()
            .hold_move(step);
    }

    /// Release `id`'s replica step, once the move has ended.
    fn release_move_step(&mut self, app: &crate::meat::types::AppId, id: crate::moves::MoveId) {
        let held = self.state.rollouts.get(app).is_some_and(|rollouts| {
            rollouts
                .relocating
                .iter()
                .any(|step| step.holder == crate::meat::deploy_types::StepHolder::Move { id: id.0 })
        });
        if held && let Some(rollouts) = self.state.rollouts.get_mut(app) {
            rollouts.release_move(id.0);
        }
    }

    /// The node a replica's ordinal is placed on, if it is.
    fn placed_on(&self, replica: &crate::moves::Replica) -> Option<crate::meat::NodeId> {
        self.state
            .scheduling
            .get(&replica.app)?
            .iter()
            .find(|placement| placement.ordinal == replica.ordinal)
            .map(|placement| placement.node_id.clone())
    }

    /// Apply a move change (#657). Activation places the replica on its
    /// target in the same entry, and only while the replica is still placed
    /// on its source: a stop or scale-in that took it away first leaves
    /// nothing to activate.
    fn apply_move(&mut self, change: &crate::moves::MoveChange) -> Option<CouncilResponse> {
        if let crate::moves::MoveChange::Advance {
            id,
            to: crate::moves::MovePhase::ActivationAuthorised,
            ..
        } = change
            && let Some(record) = self.state.moves.records.get(id)
            && record.phase == crate::moves::MovePhase::StateReady
        {
            let replica = record.replica.clone();
            let source = record.source.clone();
            // A restore activates for a stopped app too, which nothing
            // places (#2115); never over a placement on another node.
            let placed = self.placed_on(&replica);
            let restore_may =
                record.is_restore() && placed.as_ref().is_none_or(|node| node == &source);
            if !restore_may && placed.as_ref() != Some(&source) {
                return Some(CouncilResponse::Refused {
                    reason: format!(
                        "{replica} is no longer placed on {source}, so move {id} can't activate"
                    ),
                });
            }
            // Never place a replica on a node that can't take it (#657
            // review, H3): a retired target would also make every later
            // placement pass of the app refused whole.
            let target = record.target.clone();
            if self
                .state
                .security_state
                .crl
                .retired_nodes
                .contains_key(&target.0)
                || self.state.cordons.is_cordoned(&target.0)
            {
                return Some(CouncilResponse::Refused {
                    reason: format!(
                        "target {target} is retired or cordoned, so move {id} can't activate"
                    ),
                });
            }
        }
        let admission = self.move_admission(change);
        let applied = match self.state.moves.apply(change, &admission) {
            Ok(applied) => applied,
            Err(refusal) => {
                return Some(CouncilResponse::Refused {
                    reason: refusal.to_string(),
                });
            }
        };
        // The move's step in its app's budget: held from the request,
        // released once the move has ended (#657, #3124). Recovery keeps it:
        // the replica may still be down.
        if let crate::moves::Applied::Recorded(id) = &applied
            && let Some(record) = self.state.moves.records.get(id).cloned()
        {
            match record.phase {
                crate::moves::MovePhase::Requested => self.hold_move_step(&record),
                crate::moves::MovePhase::Completed
                | crate::moves::MovePhase::Cancelled
                | crate::moves::MovePhase::Released => {
                    self.release_move_step(&record.replica.app, record.id);
                }
                _ => {}
            }
        }
        if let crate::moves::Applied::Activated { replica, target } = applied {
            crate::cluster::drain::end_forced_stop(&mut self.state, &replica);
            let mut placements = self
                .state
                .scheduling
                .get(&replica.app)
                .cloned()
                .unwrap_or_default();
            for placement in &mut placements {
                if placement.ordinal == replica.ordinal {
                    placement.node_id = target.clone();
                }
            }
            // A restore leaves the app in the run state it had (#3265
            // review): a stopped app stays stopped, and its home becomes the
            // target, where the operator starts it again; a running one
            // runs on the target, at the epoch activation handed it.
            let restoring = self
                .state
                .moves
                .latest_for(&replica)
                .is_some_and(crate::moves::MoveRecord::is_restore);
            if restoring && self.state.stopped_apps.contains(&replica.app) {
                // A placement a stop hasn't cleared yet goes too: the
                // stopped app runs nowhere until the operator starts it.
                placements.retain(|placement| placement.ordinal != replica.ordinal);
                self.write_scheduling_decision(&crate::meat::SchedulingDecision {
                    app_id: replica.app.clone(),
                    placements,
                });
                self.state
                    .last_placed_nodes
                    .entry(replica.app.clone())
                    .or_default()
                    .insert(replica.ordinal, target.clone());
                return None;
            }
            if restoring
                && !placements
                    .iter()
                    .any(|placement| placement.ordinal == replica.ordinal)
                && let Some(spec) = self.state.apps.get(&replica.app)
            {
                placements.push(crate::meat::types::Placement {
                    node_id: target.clone(),
                    resources: crate::meat::admission::app_requests(spec),
                    ordinal: replica.ordinal,
                });
            }
            self.write_scheduling_decision(&crate::meat::SchedulingDecision {
                app_id: replica.app.clone(),
                placements,
            });
        }
        None
    }

    /// Apply a failover (#2114): the move and standby records, then the
    /// replica's placement on its new home, in this one entry.
    fn apply_failover(
        &mut self,
        change: &crate::standby::failover::FailoverChange,
    ) -> Option<CouncilResponse> {
        let applied = match crate::standby::failover::apply(&mut self.state, change) {
            Ok(applied) => applied,
            Err(refusal) => {
                return Some(CouncilResponse::Refused {
                    reason: refusal.to_string(),
                });
            }
        };
        if let crate::standby::failover::FailoverApplied::Activated { replica, target } = applied {
            crate::cluster::drain::end_forced_stop(&mut self.state, &replica);
            let mut placements = self
                .state
                .scheduling
                .get(&replica.app)
                .cloned()
                .unwrap_or_default();
            for placement in &mut placements {
                if placement.ordinal == replica.ordinal {
                    placement.node_id = target.clone();
                }
            }
            self.write_scheduling_decision(&crate::meat::SchedulingDecision {
                app_id: replica.app.clone(),
                placements,
            });
        }
        None
    }

    /// Write one checked decision of a placement pass.
    fn write_scheduling_decision(&mut self, decision: &crate::meat::SchedulingDecision) {
        self.state
            .scheduling
            .insert(decision.app_id.clone(), decision.placements.clone());
        crate::cluster::orchestrate::record_homes(&mut self.state, &decision.app_id);
        // Here, before any move can hand the replica a later epoch: that's
        // what tells a fresh start from a move (#3453).
        if let Some((home, epoch)) = crate::standby::node::placed(&self.state, &decision.app_id) {
            self.state
                .standbys
                .note_placement(&decision.app_id, &home, epoch, &self.state.moves);
        }
    }

    /// Apply a request. Returns a request-specific response for entries
    /// that carry a verdict back to the proposer (`AllocateSerial` gets
    /// its serial, `GcReport` gets the approved deletions); `None` means
    /// the generic `Applied` response.
    #[cfg(test)]
    fn apply_request(&mut self, request: &RaftRequest) -> Option<CouncilResponse> {
        let position = ApplyEntryPosition {
            previous_log_id: self.state.last_applied_log,
            current_log_id: self.state.last_applied_log,
        };
        let guarded;
        let request = if let RaftRequest::SchedulingDecision(decision) = request {
            guarded = RaftRequest::SchedulingDecisions {
                expected_log_id: position.previous_log_id,
                decisions: vec![decision.clone()],
            };
            &guarded
        } else {
            request
        };
        self.apply_request_at(request, position)
    }

    /// Why a new bun upgrade can't start, if it can't. Raft applies one
    /// entry at a time, so this is where two racing starts are told apart
    /// (M13).
    fn refuse_upgrade_start(
        &self,
        start: &crate::upgrade::types::ClusterUpgradeState,
        replaces: Option<&ReplacesPaused>,
    ) -> Option<String> {
        // A bun upgrade and an OS rollout both restart nodes; never start
        // one while the other holds the fleet.
        if let Some(rollout) = &self.state.os_rollout {
            return Some(format!(
                "OS rollout {} is in progress; resume or abort it first",
                rollout.rollout_id
            ));
        }
        let active = self.state.active_upgrade.as_ref().map(|active| {
            let paused = matches!(
                active.phase,
                crate::upgrade::types::ClusterUpgradePhase::Paused { .. }
            );
            (active.upgrade_id.as_str(), paused)
        });
        if let Some(reason) = refuse_replacing("upgrade", active, replaces) {
            return Some(reason);
        }
        self.state
            .upgrade_history
            .iter()
            .any(|ended| ended.upgrade_id == start.upgrade_id)
            .then(|| format!("upgrade {} has already run", start.upgrade_id))
    }

    /// Why a new OS rollout can't start, if it can't: the same rules as
    /// [`Self::refuse_upgrade_start`].
    fn refuse_os_rollout_start(
        &self,
        start: &crate::os::rollout::OsRollout,
        replaces: Option<&ReplacesPaused>,
    ) -> Option<String> {
        if let Some(upgrade) = &self.state.active_upgrade {
            return Some(format!(
                "bun upgrade {} is in progress; finish or abort it first",
                upgrade.upgrade_id
            ));
        }
        let active = self.state.os_rollout.as_ref().map(|active| {
            let paused = matches!(
                active.phase,
                crate::os::rollout::OsRolloutPhase::Paused { .. }
            );
            (active.rollout_id.as_str(), paused)
        });
        if let Some(reason) = refuse_replacing("OS rollout", active, replaces) {
            return Some(reason);
        }
        self.state
            .os_rollout_history
            .iter()
            .any(|ended| ended.rollout_id == start.rollout_id)
            .then(|| format!("OS rollout {} has already run", start.rollout_id))
    }

    /// Write the bun upgrade's marks in the cordon record (#2106): the nodes
    /// the active run is swapping, or none. Called in every entry that
    /// changes the run, so the marks move with it.
    fn sync_upgrade_cordons(&mut self) {
        let (holders, set_by) = match &self.state.active_upgrade {
            Some(upgrade) => (
                self.without_retired(upgrade.cordoned_nodes()),
                crate::cluster::cordon::upgrade_setter(&upgrade.upgrade_id),
            ),
            None => Default::default(),
        };
        self.state.cordons.sync_reason(
            crate::cluster::cordon::CordonReason::Upgrade,
            &holders,
            &set_by,
        );
    }

    /// Write the OS rollout's marks, the same way: the nodes a running
    /// rollout is draining or updating.
    fn sync_os_rollout_cordons(&mut self) {
        let (holders, set_by) = match &self.state.os_rollout {
            Some(rollout) => (
                self.without_retired(rollout.cordoned_nodes()),
                crate::cluster::cordon::os_rollout_setter(&rollout.rollout_id),
            ),
            None => Default::default(),
        };
        self.state.cordons.sync_reason(
            crate::cluster::cordon::CordonReason::OsRollout,
            &holders,
            &set_by,
        );
    }

    /// Write the OS rollout's drains (#661): every node it holds is drained
    /// through the same record `relish drain` writes, timed from when this
    /// run first drained the node, so the drain planner moves its work. The
    /// rollout's own records for nodes it no longer holds go. An operator's
    /// drain on a node is theirs: the rollout leaves it alone, and it
    /// outlives the rollout.
    fn sync_os_rollout_drains(&mut self) {
        let (holders, rollout_id) = match &self.state.os_rollout {
            Some(rollout) => (
                self.without_retired(rollout.cordoned_nodes()),
                rollout.rollout_id.clone(),
            ),
            None => Default::default(),
        };
        self.state
            .drains
            .retain(|node, record| !record.owned_by_os_rollout() || holders.contains_key(node));
        for (node, since_ms) in holders {
            // An operator's drain is theirs. One this run already holds
            // keeps its start, so moving from draining to updating isn't a
            // second drain in the timeline (the review of #3131); a resumed
            // run has a new id, so its drain starts afresh.
            let current = crate::cluster::drain::DrainOwner::OsRollout {
                rollout_id: rollout_id.clone(),
            };
            if self
                .state
                .drains
                .get(&node)
                .is_some_and(|record| !record.owned_by_os_rollout() || record.owner == current)
            {
                continue;
            }
            self.state.drains.insert(
                node,
                crate::cluster::drain::DrainRecord {
                    set_by: crate::cluster::cordon::os_rollout_setter(&rollout_id),
                    owner: crate::cluster::drain::DrainOwner::OsRollout {
                        rollout_id: rollout_id.clone(),
                    },
                    started_at_unix_secs: since_ms / 1000,
                    timeout_secs: crate::os::rollout::DRAIN_TIMEOUT.as_secs(),
                    force: false,
                    forced_stops: Vec::new(),
                    move_volumes: false,
                },
            );
        }
        self.sync_drain_cordons();
    }

    /// Write the node-drain fault's mark: the target of the reserved
    /// node-drain fault, if one holds the cluster's node-chaos slot. The
    /// mark lasts until the leader releases the slot, after the node has
    /// reversed the fault.
    fn sync_fault_cordons(&mut self) {
        let drain = self
            .state
            .node_fault_reservations
            .active
            .as_ref()
            .filter(|grant| {
                matches!(
                    grant.request.fault_type,
                    crate::smoker::types::FaultType::NodeDrain
                )
            });
        let (holders, set_by) = match drain {
            Some(grant) => {
                // The grant carries when it ends, stamped by the leader that
                // granted it; less its duration, that's when it started.
                let duration_ms =
                    u64::try_from(grant.request.duration.as_millis()).unwrap_or(u64::MAX);
                let started_unix_ms = grant.cleanup_after_unix_ms.saturating_sub(duration_ms);
                (
                    self.without_retired(
                        grant
                            .request
                            .target_node
                            .iter()
                            .map(|node| (node.clone(), started_unix_ms))
                            .collect(),
                    ),
                    crate::cluster::cordon::fault_setter(grant.sequence),
                )
            }
            None => Default::default(),
        };
        self.state.cordons.sync_reason(
            crate::cluster::cordon::CordonReason::Fault,
            &holders,
            &set_by,
        );
    }

    /// Make the cordon record's drain marks match the drain records: each
    /// draining node cordoned for `Drain`, set by whoever started its
    /// drain, and no other node (#656).
    ///
    /// A node that already holds the mark from the same setter keeps it,
    /// time included, as [`Cordons::sync_reason`] does for the other
    /// subsystems: `relish drain --force` on a draining node replaces the
    /// record and its start, but the node never stopped being cordoned, so
    /// the mark says when the drain first cordoned it and the timeline has
    /// one cordon line per drain (#3206). A drain that changes owner clears
    /// its mark first ([`Self::end_drain_cordon`]).
    ///
    /// [`Cordons::sync_reason`]: crate::cluster::cordon::Cordons::sync_reason
    fn sync_drain_cordons(&mut self) {
        use crate::cluster::cordon::CordonReason;
        let released: Vec<String> = self
            .state
            .cordons
            .holding(CordonReason::Drain)
            .filter(|node| !self.state.drains.contains_key(*node))
            .map(str::to_string)
            .collect();
        for node in released {
            self.state.cordons.clear(&node, CordonReason::Drain);
        }
        for (node, record) in &self.state.drains {
            let held = self
                .state
                .cordons
                .of_node(node)
                .iter()
                .any(|mark| mark.reason == CordonReason::Drain && mark.set_by == record.set_by);
            if !held {
                self.state.cordons.set(
                    node,
                    CordonReason::Drain,
                    &record.set_by,
                    record.started_at_unix_secs.saturating_mul(1000),
                );
            }
        }
        self.drop_ended_drain_steps();
    }

    /// Clear `node`'s drain mark because its drain ended, or is about to
    /// pass to another owner: the drain that follows in the same entry is
    /// a new cordon with its own time, even when an operator's token is
    /// named like the OS rollout whose drain it replaces (#661, #3206).
    fn end_drain_cordon(&mut self, node: &str) {
        self.state
            .cordons
            .clear(node, crate::cluster::cordon::CordonReason::Drain);
    }

    /// Drop the replica steps of drains that have ended (#3098), so a step
    /// never outlives its drain and no leader has to release it. Called
    /// with the cordon marks, whenever the drain records change.
    fn drop_ended_drain_steps(&mut self) {
        use crate::meat::deploy_types::StepHolder;
        let drains = &self.state.drains;
        // Look before writing: the rollout records are shared with every
        // reader's copy of the state, and a write copies them.
        let ended: Vec<crate::meat::types::AppId> = self
            .state
            .rollouts
            .iter()
            .filter(|(_, rollouts)| {
                rollouts.relocating.iter().any(|step| {
                    step.holder == StepHolder::Drain && !drains.contains_key(&step.from)
                })
            })
            .map(|(app_id, _)| app_id.clone())
            .collect();
        for app_id in ended {
            if let Some(rollouts) = self.state.rollouts.get_mut(&app_id) {
                rollouts.drop_ended_drains(|node| drains.contains_key(node));
            }
        }
    }

    /// Why `advance`'s drain steps can't be granted, if they can't: each
    /// names a replica committed on a node that is being drained. The
    /// leader planned from a state that may have moved on since: the drain
    /// ended, or a pass moved the replica.
    fn refuse_drain_steps(
        &self,
        advance: &crate::meat::deploy_types::RolloutAdvance,
    ) -> Option<String> {
        use crate::meat::deploy_types::StepHolder;
        let placements = self.state.scheduling.get(&advance.app_id);
        for step in &advance.relocate {
            if step.holder != StepHolder::Drain {
                continue;
            }
            if !self.state.drains.contains_key(&step.from) {
                return Some(format!("node {} is not being drained", step.from));
            }
            let placed = placements.is_some_and(|placements| {
                placements
                    .iter()
                    .any(|p| p.ordinal == step.ordinal && p.node_id.0 == step.from)
            });
            if !placed {
                return Some(format!(
                    "replica {} is not on node {}",
                    step.ordinal, step.from
                ));
            }
        }
        None
    }

    /// Why a mark naming `node_id`, set by `set_by` at `set_at_unix_ms`,
    /// can't be written: the checks an operator's cordon and a drain share.
    /// `set_by` is printed in `relish nodes` and the timeline, so a control
    /// character in it could rewrite the operator's terminal.
    fn refuse_mark(&self, node_id: &str, set_by: &str, set_at_unix_ms: u64) -> Option<String> {
        use crate::cluster::cordon::{MAX_CORDONED_NODES, MAX_SET_BY_BYTES};
        if let Err(refusal) = crate::cluster::retirement::validate_node_id(node_id) {
            return Some(refusal.into());
        }
        if set_by.is_empty()
            || set_by.len() > MAX_SET_BY_BYTES
            || set_by.chars().any(char::is_control)
        {
            return Some(format!(
                "a cordon names who set it, in at most {MAX_SET_BY_BYTES} bytes \
                 with no control characters"
            ));
        }
        if set_at_unix_ms == 0 {
            return Some("a cordon says when it was set".into());
        }
        if !self.state.cordons.is_cordoned(node_id)
            && self.state.cordons.len() >= MAX_CORDONED_NODES
        {
            return Some(format!(
                "the cordon record holds {MAX_CORDONED_NODES} nodes"
            ));
        }
        if self
            .state
            .security_state
            .crl
            .retired_nodes
            .contains_key(node_id)
        {
            return Some(format!("node {node_id} is retired"));
        }
        None
    }

    /// Why a drain can't start, if it can't: the checks every mark gets,
    /// and a timeout within bounds.
    fn refuse_drain_start(
        &self,
        node_id: &str,
        set_by: &str,
        started_at_unix_secs: u64,
        timeout_secs: u64,
    ) -> Option<String> {
        if let Some(refusal) =
            self.refuse_mark(node_id, set_by, started_at_unix_secs.saturating_mul(1000))
        {
            return Some(refusal);
        }
        if timeout_secs == 0 || timeout_secs > crate::cluster::drain::MAX_TIMEOUT_SECS {
            return Some(format!(
                "a drain's timeout is between 1 second and {} seconds",
                crate::cluster::drain::MAX_TIMEOUT_SECS
            ));
        }
        None
    }

    /// `holders` less any retired node. A decommissioned node takes no work
    /// at all, and its marks went with it; a run that still lists it mustn't
    /// put them back on its next step.
    fn without_retired(
        &self,
        mut holders: std::collections::BTreeMap<String, u64>,
    ) -> std::collections::BTreeMap<String, u64> {
        holders.retain(|node, _| {
            !self
                .state
                .security_state
                .crl
                .retired_nodes
                .contains_key(node)
        });
        holders
    }

    /// Why a direct cordon write is refused, if it is.
    fn refuse_cordon_write(
        &self,
        node_id: &str,
        reason: crate::cluster::cordon::CordonReason,
    ) -> Option<String> {
        if let Err(refusal) = crate::cluster::retirement::validate_node_id(node_id) {
            return Some(refusal.into());
        }
        if !reason.set_directly() {
            let (owner, command) = reason.describe();
            return Some(format!(
                "the {reason} cordon belongs to {owner}, which sets and clears it ({command})"
            ));
        }
        None
    }

    fn apply_request_at(
        &mut self,
        request: &RaftRequest,
        position: ApplyEntryPosition,
    ) -> Option<CouncilResponse> {
        let response = self.apply_change_at(request, position);
        // Whatever the entry did to an app's count (an apply, the
        // autoscaler, a rollback), the stops forced drains hold for it are
        // settled in the same entry (review of #3227).
        if self
            .state
            .drains
            .values()
            .any(|record| !record.forced_stops.is_empty())
        {
            crate::cluster::drain::settle_forced_stops(&mut self.state);
        }
        response
    }

    /// What `request` itself does to the state; [`Self::apply_request_at`]
    /// settles what follows from it.
    fn apply_change_at(
        &mut self,
        request: &RaftRequest,
        position: ApplyEntryPosition,
    ) -> Option<CouncilResponse> {
        match request {
            RaftRequest::JobApplyCommit {
                operation_id,
                now_epoch_secs,
            } => {
                let Some(record) = self
                    .state
                    .task_arrays
                    .deployments()
                    .find_map(|(id, record)| (id == operation_id).then_some(record.clone()))
                else {
                    return Some(CouncilResponse::Refused {
                        reason: "unknown deployment".into(),
                    });
                };
                if record.cancelled() {
                    return Some(CouncilResponse::Refused {
                        reason: "deployment was cancelled".into(),
                    });
                }
                if record.apps_committed {
                    return None;
                }
                let namespaces: Vec<_> = self.state.namespaces.keys().cloned().collect();
                if let Err(error) = record.config.validate_against(&namespaces) {
                    return Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    });
                }
                let mut staged = StateMachineInner {
                    state: self.state.clone(),
                    ..Default::default()
                };
                let transition = RaftRequest::TaskArray(Box::new(
                    crate::meat::task_array_store::TaskArrayWrite::DeployCommitted {
                        operation_id: operation_id.clone(),
                        now_epoch_secs: *now_epoch_secs,
                    },
                ));
                if let Some(CouncilResponse::Refused { reason }) =
                    staged.apply_request_at(&transition, position)
                {
                    return Some(CouncilResponse::Refused { reason });
                }
                for write in super::config_to_desired_writes(&record.config) {
                    if let Some(CouncilResponse::Refused { reason }) =
                        staged.apply_request_at(&write, position)
                    {
                        return Some(CouncilResponse::Refused { reason });
                    }
                }
                self.state = staged.state;
            }
            RaftRequest::ReserveNodeFault {
                reservation,
                membership_log_id,
                unavailable_voters,
            } => {
                let membership = self.state.last_membership.membership();
                let voters: std::collections::BTreeSet<_> = membership.voter_ids().collect();
                let refuse = |reason: &str| {
                    Some(CouncilResponse::Refused {
                        reason: reason.into(),
                    })
                };
                if self.state.last_membership.log_id() != membership_log_id
                    || membership.get_joint_config().len() != 1
                    || voters.is_empty()
                {
                    return refuse(
                        "node fault safety requires a stable current council membership",
                    );
                }
                if reservation
                    .request
                    .target_node
                    .as_ref()
                    .is_some_and(|node| {
                        self.state
                            .security_state
                            .crl
                            .retired_nodes
                            .contains_key(node)
                    })
                {
                    return refuse("node identity is retired");
                }
                // Pressure may starve a voter just as effectively as a transport
                // fault. Drain alone only withdraws scheduler readiness.
                let quorum_effect = !matches!(
                    reservation.request.fault_type,
                    crate::smoker::types::FaultType::NodeDrain
                );
                if quorum_effect
                    && unavailable_voters.intersection(&voters).count() + 1 > (voters.len() - 1) / 2
                {
                    return refuse("node fault would risk council quorum");
                }
                if let Err(reason) = self.state.node_fault_reservations.reserve(reservation) {
                    return Some(CouncilResponse::Refused { reason });
                }
                self.sync_fault_cordons();
            }
            RaftRequest::ReleaseNodeFault { sequence } => {
                if let Err(reason) = self.state.node_fault_reservations.release(*sequence) {
                    return Some(CouncilResponse::Refused { reason });
                }
                self.sync_fault_cordons();
            }
            RaftRequest::Cordon {
                node_id,
                reason,
                set_by,
                set_at_unix_ms,
            } => {
                if let Some(refusal) = self
                    .refuse_cordon_write(node_id, *reason)
                    .or_else(|| self.refuse_mark(node_id, set_by, *set_at_unix_ms))
                {
                    return Some(CouncilResponse::Refused { reason: refusal });
                }
                self.state
                    .cordons
                    .set(node_id, *reason, set_by, *set_at_unix_ms);
            }
            RaftRequest::Uncordon { node_id, reason } => {
                if let Some(refusal) = self.refuse_cordon_write(node_id, *reason) {
                    return Some(CouncilResponse::Refused { reason: refusal });
                }
                self.state.cordons.clear(node_id, *reason);
                // The operator's uncordon puts the node back into service,
                // so it ends the node's drain in the same entry. But not the
                // drain of a node a running OS rollout holds: it's about to
                // reboot, so its work keeps moving the drain's way, surge
                // first, and the record stays as it is, start included, so
                // the timeline sees one drain (#661, the reviews of #3106).
                // An operator's drain there ends, and the rollout's own comes
                // back in this same entry. `relish os abort` ends the
                // rollout's.
                let rollouts = self.state.drains.get(node_id).is_some_and(|record| {
                    record.owned_by_os_rollout()
                        && self
                            .state
                            .os_rollout
                            .as_ref()
                            .is_some_and(|rollout| rollout.is_node_cordoned(node_id))
                });
                if *reason == crate::cluster::cordon::CordonReason::Operator
                    && !rollouts
                    && self.state.drains.remove(node_id).is_some()
                {
                    self.end_drain_cordon(node_id);
                    self.sync_os_rollout_drains();
                }
            }
            RaftRequest::DrainStart {
                node_id,
                set_by,
                started_at_unix_secs,
                timeout_secs,
                force,
                move_volumes,
            } => {
                if let Some(refusal) =
                    self.refuse_drain_start(node_id, set_by, *started_at_unix_secs, *timeout_secs)
                {
                    return Some(CouncilResponse::Refused { reason: refusal });
                }
                // A replica a forced drain stopped stays stopped until the
                // drain ends, even if the drain is started again unforced.
                let mut forced_stops = self
                    .state
                    .drains
                    .get(node_id)
                    .map(|record| record.forced_stops.clone())
                    .unwrap_or_default();
                let options = crate::cluster::drain::DrainOptions {
                    move_volumes: *move_volumes,
                };
                if *force {
                    for stop in crate::cluster::drain::forced_stops(&self.state, node_id, options) {
                        // A cold move of a replica the drain now stops in
                        // place, not yet activated, is cancelled in the
                        // same entry (#657): the replica's data stays here.
                        self.cancel_unactivated_move(&stop, node_id, *started_at_unix_secs);
                        let recorded = forced_stops
                            .iter()
                            .any(|old| old.app == stop.app && old.ordinal == stop.ordinal);
                        if !recorded {
                            forced_stops.push(stop);
                        }
                    }
                }
                // The same operator starting their drain again keeps its
                // cordon mark (#3206); taking over a rollout's drain doesn't.
                if self
                    .state
                    .drains
                    .get(node_id)
                    .is_some_and(|record| record.owned_by_os_rollout())
                {
                    self.end_drain_cordon(node_id);
                }
                self.state.drains.insert(
                    node_id.clone(),
                    crate::cluster::drain::DrainRecord {
                        set_by: set_by.clone(),
                        owner: crate::cluster::drain::DrainOwner::Operator,
                        started_at_unix_secs: *started_at_unix_secs,
                        timeout_secs: *timeout_secs,
                        force: *force,
                        forced_stops,
                        move_volumes: *move_volumes,
                    },
                );
                self.sync_os_rollout_drains();
            }
            RaftRequest::AppSpec { app_id, spec } => {
                if self
                    .state
                    .task_arrays
                    .job_identity_reserved(&app_id.namespace, &app_id.name)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "identity belongs to a job definition or retained run".into(),
                    });
                }
                if self
                    .state
                    .task_arrays
                    .deployment_owner(&app_id.name, &app_id.namespace)
                    .is_some()
                {
                    return Some(CouncilResponse::Refused {
                        reason: "an outstanding job deployment owns this app".into(),
                    });
                }
                if crate::testkit::lease::valid_test_namespace(&app_id.namespace) {
                    return Some(CouncilResponse::Refused {
                        reason: "test lease namespace requires a leased app write".to_string(),
                    });
                }
                // Only a rehearsal's scratch copy, in a test lease's
                // namespace, fills its volumes from archives (#632): on any
                // other app it would write over a volume someone uses.
                if spec.restore_from.is_some() {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "app {app_id} has restore_from, which only a rehearsal's scratch \
                             copy in a test lease may have; restore an app with `relish \
                             snapshot restore --from`"
                        ),
                    });
                }
                if let Err(error) =
                    crate::testkit::lease::authorise_image_references(spec.image_references(), None)
                {
                    return Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    });
                }
                if let Some(reason) = self.owner_conflict(app_id, spec) {
                    return Some(CouncilResponse::Refused { reason });
                }
                self.apply_app_spec(app_id, spec);
            }
            RaftRequest::VolumeHoldsReleased { pairs } => {
                for pair in pairs {
                    self.state.volume_holds.remove(pair);
                }
            }
            RaftRequest::AppStop { app_id } => {
                if self
                    .state
                    .task_arrays
                    .deployment_owner(&app_id.name, &app_id.namespace)
                    .is_some()
                {
                    return Some(CouncilResponse::Refused {
                        reason: "an outstanding job operation owns this app".into(),
                    });
                }
                if !self.state.apps.contains_key(app_id) {
                    return Some(CouncilResponse::Refused {
                        reason: format!("app {app_id} is not deployed"),
                    });
                }
                self.state.stopped_apps.insert(app_id.clone());
                // A stop is the operator taking charge of the app, so it
                // lifts a recovery's hold: the next apply starts it on
                // whatever volume its node has, restored or empty (#3309).
                self.state.volume_holds.retain(|(held, _)| held != app_id);
            }
            RaftRequest::AppDelete { app_id } => {
                // A live lease's apps leave only through its cleanup, which
                // carries the lease (#693): GitOps or a stray delete can't
                // take a running test's workload out from under it.
                if self.namespace_is_leased(&app_id.namespace) {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "app {app_id} belongs to a test lease; only the lease's cleanup \
                             deletes it"
                        ),
                    });
                }
                if let Some(refused) = self.remove_app(app_id) {
                    return Some(refused);
                }
            }
            RaftRequest::SchedulingDecision(_) => {
                return Some(CouncilResponse::Refused {
                    reason: "placement requires a guarded whole-pass admission".into(),
                });
            }
            RaftRequest::SchedulingDecisions {
                expected_log_id,
                decisions,
            } => {
                if *expected_log_id != position.previous_log_id {
                    return Some(CouncilResponse::Refused {
                        reason: crate::meat::types::PASS_REVISION_CHANGED.into(),
                    });
                }
                // The leader's planner reads the same limits, so it never
                // proposes a pass this refuses (#2366). One decision may be
                // any size: an app is never too big to place on its own.
                if decisions.len() > crate::meat::types::MAX_PASS_DECISIONS
                    || (decisions.len() > 1
                        && decisions
                            .iter()
                            .map(|d| d.placements.len())
                            .try_fold(0usize, |n, size| n.checked_add(size))
                            .is_none_or(|n| n > crate::meat::types::MAX_PASS_PLACEMENTS))
                {
                    return Some(CouncilResponse::Refused {
                        reason: "placement pass exceeds admission limits".into(),
                    });
                }
                // All or nothing without a staged copy (#2435): every
                // decision is checked before any is written. A decision's
                // checks don't read what an earlier one writes, apart from
                // test-lease placements, which are checked on a copy of the
                // leases committed with the pass.
                let mut identities = std::collections::HashSet::new();
                let mut leases = None;
                for decision in decisions {
                    if !identities.insert(&decision.app_id) {
                        return Some(CouncilResponse::Refused {
                            reason: "placement pass repeats an application".into(),
                        });
                    }
                    if let Some(response) = self.check_scheduling_decision(decision, &mut leases) {
                        return Some(response);
                    }
                }
                if let Some(leases) = leases {
                    self.state.test_leases = leases;
                }
                for decision in decisions {
                    self.write_scheduling_decision(decision);
                }
            }
            RaftRequest::ConfigSet { key, value } => {
                self.state.config.insert(key.clone(), value.clone());
            }
            RaftRequest::ManifestCommit(commit) => {
                if !self.registry_publication_is_current(commit) {
                    return Some(CouncilResponse::RegistryPublicationStale);
                }
                if commit
                    .manifest
                    .repository
                    .split_once('/')
                    .is_some_and(|(namespace, _)| namespace.starts_with("rbtest-"))
                {
                    return Some(CouncilResponse::Refused {
                        reason: "test repositories require an active lease and writer receipt"
                            .into(),
                    });
                }
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .keys()
                    .any(|name| {
                        let id = crate::cluster::identity::raft_id_from_name(name);
                        commit.manifest.pushed_by == id || commit.holder_nodes.contains(&id)
                    })
                {
                    return Some(CouncilResponse::Refused {
                        reason: "registry writer identity is retired".into(),
                    });
                }
                self.state.manifest_catalog.apply_manifest_commit(commit);
            }
            RaftRequest::UpdateLayerLocations(_) => {
                return Some(CouncilResponse::Refused {
                    reason: "holder replacement requires storage-node copy confirmation".into(),
                });
            }
            RaftRequest::ConfirmImageCopy(copy) => {
                if self.registry_node_retired(copy.node_id) {
                    return Some(CouncilResponse::Refused {
                        reason: "registry writer identity is retired".into(),
                    });
                }
                if self
                    .state
                    .registry_gc_generations
                    .get(&copy.node_id)
                    .copied()
                    .unwrap_or(0)
                    != copy.observed_gc_generation
                {
                    return Some(CouncilResponse::RegistryPublicationStale);
                }
                let catalogue = &self.state.manifest_catalog;
                let reserved = copy
                    .repository
                    .split_once('/')
                    .is_some_and(|(namespace, _)| namespace.starts_with("rbtest-"));
                let permitted = match &copy.lease_id {
                    Some(id) => {
                        reserved
                            && catalogue.repository_owners.get(&copy.repository) == Some(id)
                            && self.state.test_leases.get(id).is_some_and(|lease| {
                                lease.permits_registry_copy(
                                    &copy.repository,
                                    copy.node_id,
                                    copy.observed_at_unix_ms,
                                )
                            })
                    }
                    None => {
                        !reserved && !catalogue.repository_owners.contains_key(&copy.repository)
                    }
                };
                if !permitted {
                    return Some(CouncilResponse::Refused {
                        reason: "repository copy requires its active owner and writer receipt"
                            .into(),
                    });
                }
                if !self.state.manifest_catalog.add_manifest_holder(
                    &copy.repository,
                    &copy.manifest_digest,
                    copy.node_id,
                ) {
                    return Some(CouncilResponse::Refused {
                        reason: "repository manifest no longer exists".into(),
                    });
                }
            }
            RaftRequest::GcReport(report) => {
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .keys()
                    .any(|name| crate::cluster::identity::raft_id_from_name(name) == report.node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "registry writer identity is retired".into(),
                    });
                }
                // An active upgrade's binaries are bare blobs no manifest
                // tracks, so the catalogue would approve them as orphans.
                // Nodes fetch them only when their turn comes, paused runs
                // included, so they stay until the upgrade has gone (#2419).
                let kept = self
                    .state
                    .active_upgrade
                    .as_ref()
                    .map(crate::upgrade::types::ClusterUpgradeState::binary_digests)
                    .unwrap_or_default();
                let without_binaries;
                let report = if report
                    .deleted_layers
                    .iter()
                    .any(|digest| kept.contains(digest.as_str()))
                {
                    without_binaries = crate::pickle::types::GcReport {
                        node_id: report.node_id,
                        deleted_layers: report
                            .deleted_layers
                            .iter()
                            .filter(|digest| !kept.contains(digest.as_str()))
                            .cloned()
                            .collect(),
                    };
                    &without_binaries
                } else {
                    report
                };
                // The state machine is the deletion arbiter (M2): apply
                // runs serialised through the Raft log, so two nodes
                // racing to delete the last two copies of a layer get
                // their reports arbitrated in order — the second one is
                // refused the digest that would lose its final holder.
                // The report changes the catalogue only where it approves a
                // deletion, and an approval needs a next generation. So it
                // applies in place unless the generation is exhausted, and
                // only then on a copy, to find out whether it would approve
                // anything (#2435).
                let generation = self
                    .state
                    .registry_gc_generations
                    .get(&report.node_id)
                    .copied()
                    .unwrap_or(0)
                    .checked_add(1);
                let Some(generation) = generation else {
                    let mut next =
                        crate::pickle::types::ManifestCatalog::clone(&self.state.manifest_catalog);
                    let approved = next.apply_gc_report(report);
                    if approved.is_empty() {
                        return Some(CouncilResponse::GcApproved { approved });
                    }
                    return Some(CouncilResponse::Refused {
                        reason: "registry GC generation exhausted".into(),
                    });
                };
                let approved = self.state.manifest_catalog.apply_gc_report(report);
                if !approved.is_empty() {
                    self.state
                        .registry_gc_generations
                        .insert(report.node_id, generation);
                }
                return Some(CouncilResponse::GcApproved { approved });
            }
            RaftRequest::DeleteTag(delete) => {
                self.state.manifest_catalog.apply_delete_tag(delete);
            }
            RaftRequest::ExpireManifest(expire) => {
                // Recheck at apply time: a push, tag or deploy may have
                // landed between the leader's plan and this entry.
                let pinned = self.state.pinned_image_digests();
                if let Err(reason) = self
                    .state
                    .manifest_catalog
                    .apply_expire_manifest(expire, &pinned)
                {
                    return Some(CouncilResponse::Refused { reason });
                }
            }
            RaftRequest::PruneTag(prune) => {
                // Recheck at apply time: a push, deploy or upgrade may have
                // landed between the leader's plan and this entry.
                let pins = self.state.tag_pins();
                if let Err(reason) = self.state.manifest_catalog.apply_prune_tag(prune, &pins) {
                    return Some(CouncilResponse::Refused { reason });
                }
            }
            RaftRequest::AutoscaleOverride {
                app_id,
                replicas,
                reason: _,
            } => {
                // The autoscaler read a spec, decided, then wrote: a deploy
                // that removed `[autoscale]` or narrowed it may have
                // committed in between (#701).
                let Some(autoscale) = self
                    .state
                    .apps
                    .get(app_id)
                    .and_then(|spec| spec.autoscale.as_ref())
                else {
                    return Some(CouncilResponse::Refused {
                        reason: format!("app {app_id} doesn't autoscale"),
                    });
                };
                let replicas = clamp_to_bounds(*replicas, autoscale);
                let key = app_id.to_string();
                if let Some((_, existing)) = self
                    .state
                    .autoscale_overrides
                    .iter_mut()
                    .find(|(k, _)| k == &key)
                {
                    *existing = replicas;
                } else {
                    self.state.autoscale_overrides.push((key, replicas));
                }
                crate::cluster::orchestrate::record_homes(&mut self.state, app_id);
            }
            RaftRequest::GitOpsCoordinatorElection(election) => {
                self.state.gitops_coordinator = Some(election.clone());
            }
            RaftRequest::GitOpsSyncUpdate(sync_state) => {
                let mut next = *sync_state.clone();
                let previous = self
                    .state
                    .gitops_sync_state
                    .as_ref()
                    .cloned()
                    .unwrap_or_default();
                // A stale run cannot erase triggers accepted while it was busy.
                next.requested_generation = previous.requested_generation;
                next.webhook_receipts = previous.webhook_receipts;
                next.completed_generation = next
                    .completed_generation
                    .min(next.requested_generation)
                    .max(previous.completed_generation);
                self.state.gitops_sync_state = Some(next);
            }
            RaftRequest::GitOpsSyncRequested { delivery } => {
                let sync = self
                    .state
                    .gitops_sync_state
                    .get_or_insert_with(Default::default);
                if sync.webhook_receipts.contains(delivery) {
                    return Some(CouncilResponse::Refused {
                        reason: "duplicate delivery ID (replay)".into(),
                    });
                }
                let Some(generation) = sync.requested_generation.checked_add(1) else {
                    return Some(CouncilResponse::Refused {
                        reason: "GitOps trigger generation exhausted".into(),
                    });
                };
                sync.requested_generation = generation;
                sync.webhook_receipts.push_back(*delivery);
                while sync.webhook_receipts.len() > 1000 {
                    sync.webhook_receipts.pop_front();
                }
                return Some(CouncilResponse::GitOpsSyncRequested { generation });
            }
            RaftRequest::AttachSignature(attach) => {
                // An unknown digest is refused, not silently dropped
                // (JOB7): the old no-op let a build report success while
                // its "signature" attached to nothing.
                if !self.state.manifest_catalog.apply_attach_signature(attach) {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "no manifest with digest {} in the catalogue",
                            attach.manifest_digest.as_str()
                        ),
                    });
                }
            }
            RaftRequest::SecurityStateInit(ss) => {
                // Init seeds a new cluster once. Replacing a live security
                // state wholesale would drop every token minted since, as a
                // recovered council re-seeding its bootstrap file did (#477).
                if self.state.security_state.is_initialised() {
                    return Some(CouncilResponse::Refused {
                        reason: "the cluster's security state is already initialised".to_string(),
                    });
                }
                self.state.security_state = Shared::new(*ss.clone());
            }
            RaftRequest::CreateJoinToken(jt) => {
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(&jt.node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "node identity is retired".into(),
                    });
                }
                // Refused at creation so the operator learns before handing
                // the token out; the consume below checks again (#2050).
                if let Some(existing) =
                    crate::sesame::join::raft_id_taken_by(&self.state.security_state, &jt.node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: crate::sesame::join::JoinError::RaftIdCollision {
                            node_id: jt.node_id.clone(),
                            existing: existing.to_string(),
                        }
                        .to_string(),
                    });
                }
                // Prune consumed tokens and cap the list so it can't grow
                // without bound over a long-lived cluster (O5). Pruning keys on
                // `consumed` (replicated state) and a fixed cap, not wall-clock
                // expiry — a wall-clock check inside Raft apply would evaluate
                // differently on each node and diverge the state machine.
                // Expired-but-unconsumed tokens within the cap are harmless:
                // `check_join_token` rejects them.
                let tokens = &mut self.state.security_state.join_tokens;
                tokens.retain(|t| !t.consumed);
                tokens.push(jt.clone());
                const MAX_JOIN_TOKENS: usize = 1024;
                if tokens.len() > MAX_JOIN_TOKENS {
                    let overflow = tokens.len() - MAX_JOIN_TOKENS;
                    tokens.drain(0..overflow);
                }
            }
            RaftRequest::ConsumeJoinToken { token_hash } => {
                if let Some(jt) = self
                    .state
                    .security_state
                    .join_tokens
                    .iter_mut()
                    .find(|jt| jt.token_hash == *token_hash)
                {
                    jt.consumed = true;
                }
            }
            RaftRequest::ConsumeJoinTokenForIssue { token_hash } => {
                // Atomic consume + serial allocation (PKI5). Because the whole
                // log applies serially on every node, exactly one entry for a
                // given token finds it unconsumed; every racer and retry after
                // that is refused, so a token can only ever mint one serial.
                let token = self
                    .state
                    .security_state
                    .join_tokens
                    .iter()
                    .find(|jt| jt.token_hash == *token_hash);
                let Some(token) = token else {
                    return Some(CouncilResponse::Refused {
                        reason: "join token not found".to_string(),
                    });
                };
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(&token.node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "node identity is retired".into(),
                    });
                }
                if token.consumed {
                    return Some(CouncilResponse::Refused {
                        reason: "join token already consumed".to_string(),
                    });
                }
                let node_id = token.node_id.clone();
                // Checked again here, not only before the write: two joins
                // whose names collide can each pass the pre-check (#2050).
                if let Some(existing) =
                    crate::sesame::join::raft_id_taken_by(&self.state.security_state, &node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: crate::sesame::join::JoinError::RaftIdCollision {
                            node_id,
                            existing: existing.to_string(),
                        }
                        .to_string(),
                    });
                }
                // Checked before the token is spent, so a refusal keeps it.
                if self.state.security_state.next_serial
                    >= crate::sesame::types::ORDINARY_SERIAL_LIMIT
                {
                    return Some(CouncilResponse::Refused {
                        reason: crate::sesame::types::SerialSpaceExhausted.to_string(),
                    });
                }
                let Some(token) = self
                    .state
                    .security_state
                    .join_tokens
                    .iter_mut()
                    .find(|jt| jt.token_hash == *token_hash)
                else {
                    return Some(CouncilResponse::Refused {
                        reason: "join token not found".to_string(),
                    });
                };
                token.consumed = true;
                let serial = match self.state.security_state.next_serial() {
                    Ok(serial) => serial.0,
                    Err(exhausted) => {
                        return Some(CouncilResponse::Refused {
                            reason: exhausted.to_string(),
                        });
                    }
                };
                crate::sesame::ca_rotation::record_node_leaf(
                    &mut self.state.security_state,
                    &node_id,
                    serial,
                );
                return Some(CouncilResponse::JoinTokenConsumed { serial });
            }
            RaftRequest::CreateApiToken(token) => {
                if token.name.starts_with("rbtest-")
                    || self
                        .state
                        .security_state
                        .api_tokens
                        .iter()
                        .any(|existing| existing.name == token.name)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "token name already exists or requires a test lease".into(),
                    });
                }
                self.state.security_state.api_tokens.push(token.clone());
            }
            RaftRequest::RevokeApiToken { name, now_unix_ms } => {
                // Never let a revoke empty the store of Admin tokens. An empty
                // token store reopens the middleware's bootstrap allow-all
                // (`sesame::auth`), and the loopback-only bind guard is a
                // startup check — a node already bound to a routable address
                // would drop to fully unauthenticated at runtime. Applying
                // sequentially, this check is race-free: two concurrent revokes
                // of two distinct Admins become two entries, and the second one
                // (now the last Admin) is refused.
                //
                // An expired Admin keeps the store from emptying but lets no
                // one in, and a scoped Admin can't create or revoke tokens
                // (`require_unscoped`), so neither counts as a replacement:
                // the last unexpired, unscoped Admin can't go while only
                // those would be left (#2014). The entry carries the
                // proposer's clock, as the sweep's does, so every replica
                // decides the same way.
                use crate::sesame::types::ApiRole;
                let tokens = &self.state.security_state.api_tokens;
                let usable = |t: &crate::sesame::types::ApiToken| {
                    t.scope.apps.is_none()
                        && t.scope.namespaces.is_none()
                        && t.expires_at
                            .is_none_or(|at| crate::sesame::token::unix_millis(at) > *now_unix_ms)
                };
                let target = tokens
                    .iter()
                    .find(|t| t.name == *name && t.role == ApiRole::Admin);
                let admins = tokens.iter().filter(|t| t.role == ApiRole::Admin);
                let admin_count = admins.clone().count();
                let usable_admins = admins.filter(|t| usable(t)).count();
                let refusal = match target {
                    Some(_) if admin_count <= 1 => Some(
                        "it is the only Admin token; create a replacement Admin token \
                         before revoking this one",
                    ),
                    Some(target) if usable(target) && usable_admins <= 1 => Some(
                        "it is the last unexpired, unscoped Admin token, the only kind \
                         that can manage tokens; create a replacement before revoking this one",
                    ),
                    _ => None,
                };
                if let Some(why) = refusal {
                    return Some(CouncilResponse::Refused {
                        reason: format!("refusing to revoke {name:?}: {why}"),
                    });
                }
                self.state
                    .security_state
                    .api_tokens
                    .retain(|t| t.name != *name);
            }
            RaftRequest::RotateApiToken(rotation) => {
                // A leased test token's cleanup matches it by its hash, so a
                // rotation would orphan it; those stay with their lease.
                // Unlike a revoke, a rotation may touch the last Admin: the
                // store keeps the same Admin, only its secret changes.
                if rotation.name.starts_with("rbtest-") {
                    return Some(CouncilResponse::Refused {
                        reason: "test-lease tokens can't be rotated".into(),
                    });
                }
                let Some(token) = self
                    .state
                    .security_state
                    .api_tokens
                    .iter_mut()
                    .find(|token| token.name == rotation.name)
                else {
                    return Some(CouncilResponse::Refused {
                        reason: format!("no API token named {:?}", rotation.name),
                    });
                };
                crate::sesame::token::apply_rotation(token, rotation);
            }
            RaftRequest::SweepExpiredApiTokens { now_unix_ms } => {
                // The entry carries the leader's clock, so replicas never
                // consult their own: all of them remove the same tokens.
                // `tokens_to_sweep` keeps the last Admin and never empties
                // the store, for the reason the revoke above refuses to.
                let removed = crate::sesame::token::tokens_to_sweep(
                    &self.state.security_state.api_tokens,
                    *now_unix_ms,
                );
                self.state
                    .security_state
                    .api_tokens
                    .retain(|token| !removed.contains(&token.name));
                return Some(CouncilResponse::ApiTokensSwept { removed });
            }
            RaftRequest::AllocateSerial => {
                // Return the pre-increment value as this entry's serial.
                return Some(match self.state.security_state.next_serial() {
                    Ok(serial) => CouncilResponse::SerialAllocated { serial: serial.0 },
                    Err(exhausted) => CouncilResponse::Refused {
                        reason: exhausted.to_string(),
                    },
                });
            }
            RaftRequest::RotateSecretKey {
                scope,
                new_keypair,
                resealed,
            } => {
                // Idempotent retry of the *same* rotation (deduped on the
                // new generation number): keep the first-applied keypair,
                // change nothing.
                let generation_exists = self
                    .state
                    .security_state
                    .age_keypairs
                    .iter()
                    .any(|kp| kp.scope == *scope && kp.generation == new_keypair.generation);
                if generation_exists {
                    return None;
                }
                // One rotation at a time (PKI8): a read-only key means an
                // earlier rotation hasn't been finalised. Stacking a third
                // generation on top multiplies the re-encrypt bookkeeping
                // and the ways to brick a secret — refuse instead.
                let rotation_in_flight = self
                    .state
                    .security_state
                    .age_keypairs
                    .iter()
                    .any(|kp| kp.scope == *scope && kp.read_only);
                if rotation_in_flight {
                    return Some(CouncilResponse::Refused {
                        reason: "a secret rotation for this scope is already in progress: \
                                 re-encrypt stored secrets and finalise it before starting another"
                            .to_string(),
                    });
                }
                let first_key = !self
                    .state
                    .security_state
                    .age_keypairs
                    .iter()
                    .any(|kp| kp.scope == *scope);
                if !resealed.is_empty()
                    && let Err(reason) = self.check_reseal(scope, first_key, resealed)
                {
                    return Some(CouncilResponse::Refused { reason });
                }
                // Mark existing keypairs with the same scope as read-only
                for kp in &mut self.state.security_state.age_keypairs {
                    if kp.scope == *scope {
                        kp.read_only = true;
                    }
                }
                // Add the new keypair
                self.state
                    .security_state
                    .age_keypairs
                    .push(new_keypair.clone());
                if first_key && let AgeKeyScope::Namespace(namespace) = scope {
                    self.adopt_namespace_key(namespace, resealed);
                }
            }
            RaftRequest::FinalizeSecretRotation { scope } => {
                // Retire the old (read-only) keys for this scope, but only if an
                // active replacement exists — never leave a scope with no
                // usable key, which would make its secrets permanently
                // undecryptable (PKI8). Re-encrypting existing ciphertext with
                // the active key before finalising is the operator's two-step
                // flow (`relish secret rotate` → re-encrypt → `--finalize`),
                // which now works because encryption selects the active key.
                let has_active = self
                    .state
                    .security_state
                    .age_keypairs
                    .iter()
                    .any(|kp| kp.scope == *scope && !kp.read_only);
                if !has_active {
                    return Some(CouncilResponse::Refused {
                        reason: "no active replacement key exists for this scope: \
                                 start a rotation before finalising one"
                            .to_string(),
                    });
                }
                // Verify before retiring (PKI8): every stored secret in the
                // scope must be sealed under the newest generation, or the
                // retirement would brick it. Secrets without a recorded
                // seal count as "unknown generation" and block finalise
                // until re-encrypted.
                let newest = self
                    .state
                    .security_state
                    .age_keypairs
                    .iter()
                    .filter(|kp| kp.scope == *scope)
                    .map(|kp| kp.generation)
                    .max()
                    .unwrap_or(0);
                let stale = self.stale_sealed_secrets(scope, newest);
                if !stale.is_empty() {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "cannot finalise secret rotation: secrets still sealed under \
                             an old generation (re-encrypt and re-apply them first): {}",
                            stale.join(", ")
                        ),
                    });
                }
                // Every old key goes: the root CA backup is sealed to the
                // operator, not to a cluster key (#709).
                self.state
                    .security_state
                    .age_keypairs
                    .retain(|kp| kp.scope != *scope || !kp.read_only);
            }
            RaftRequest::RevokeCertificate(entry) => {
                self.state.security_state.crl.entries.push(entry.clone());
                // O5: drop entries whose certificates have since expired —
                // an expired certificate fails validation with or without a
                // CRL entry, so keeping it only grows every snapshot and
                // every handshake's scan.
                //
                // The clock is the incoming entry's own `revoked_at`, not
                // `SystemTime::now()`. Raft apply must be deterministic:
                // every replica applies this entry, and a wall-clock read
                // would have them prune different sets and diverge. A
                // timestamp carried *in the log* is the same on all of them.
                let logical_now = entry.revoked_at;
                self.state
                    .security_state
                    .crl
                    .entries
                    .retain(|e| e.expires_at.is_none_or(|expiry| expiry > logical_now));
                self.state.security_state.crl.version += 1;
                // Deterministic like the prune above (M12): a `SystemTime::now()`
                // here makes every replica store a different `updated_at`, so
                // the replicated state machines diverge on that field. Use the
                // in-log `revoked_at` so all replicas agree.
                self.state.security_state.crl.updated_at = logical_now;
            }
            RaftRequest::Noop => {}
            RaftRequest::RolloutFailed { app_id, failure } => {
                let current = self
                    .state
                    .apps
                    .get(app_id)
                    .map(crate::meat::deploy_types::rollout_fingerprint);
                if current.as_deref() != Some(failure.fingerprint.as_str()) {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "the failed rollout is not of {app_id}'s current spec; nothing to mark"
                        ),
                    });
                }
                let rollouts = self.state.rollouts.entry(app_id.clone()).or_default();
                // A node redeploying a version that already runs healthy
                // everywhere (its share moved while the cluster was full)
                // hasn't found a bad version. There's no previous spec to
                // hold the app on: it is the previous spec. The node backs
                // off and tries again.
                if rollouts
                    .last_released()
                    .map(crate::meat::deploy_types::rollout_fingerprint)
                    .as_deref()
                    == Some(failure.fingerprint.as_str())
                {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "{app_id}'s spec already rolled out on every node; \
                             a node's failed redeploy of it is not a rollout failure"
                        ),
                    });
                }
                // The first failure is the one that explains it. Another
                // node's report of the same spec adds nothing.
                if rollouts.failed_for(&failure.fingerprint).is_none() {
                    let mut failure = failure.clone();
                    failure.reason = failure.reason.chars().take(512).collect();
                    rollouts.failed = Some(failure);
                }
            }
            RaftRequest::RolloutReleased { app_id, spec } => {
                let fingerprint = crate::meat::deploy_types::rollout_fingerprint(spec);
                let current = self
                    .state
                    .apps
                    .get(app_id)
                    .map(crate::meat::deploy_types::rollout_fingerprint);
                if current.as_deref() != Some(fingerprint.as_str()) {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "the released spec is not {app_id}'s current spec; not a rollback target"
                        ),
                    });
                }
                let rollouts = self.state.rollouts.entry(app_id.clone()).or_default();
                // Running healthy everywhere is the answer to a failure report.
                if rollouts.failed_for(&fingerprint).is_some() {
                    rollouts.failed = None;
                }
                rollouts.release(spec);
            }
            RaftRequest::RolloutsAdvanced { advances } => {
                let mut refused = Vec::new();
                for advance in advances {
                    let current = self
                        .state
                        .apps
                        .get(&advance.app_id)
                        .map(crate::meat::deploy_types::rollout_fingerprint);
                    let Some(current) = current else {
                        refused.push(format!("{}: no such app", advance.app_id));
                        continue;
                    };
                    if let Some(refusal) = self.refuse_drain_steps(advance) {
                        refused.push(format!("{}: {refusal}", advance.app_id));
                        continue;
                    }
                    let mut rollouts = self
                        .state
                        .rollouts
                        .get(&advance.app_id)
                        .cloned()
                        .unwrap_or_default();
                    match rollouts.advance(advance, &current) {
                        Ok(()) => {
                            self.state.rollouts.insert(advance.app_id.clone(), rollouts);
                        }
                        Err(error) => refused.push(format!("{}: {error}", advance.app_id)),
                    }
                }
                if !refused.is_empty() {
                    return Some(CouncilResponse::Refused {
                        reason: format!("rollout advances refused: {}", refused.join("; ")),
                    });
                }
            }
            RaftRequest::QuotaBlocked { blocked } => {
                // Only apps still in desired state: a delete committed after
                // the leader planned must not leave a ghost reason behind.
                self.state.quota_blocked = blocked
                    .iter()
                    .filter(|(app_id, _)| self.state.apps.contains_key(app_id))
                    .cloned()
                    .collect();
            }
            RaftRequest::Unschedulable { apps } => {
                // As for `QuotaBlocked`: no reason outlives its app.
                self.state.unschedulable = apps
                    .iter()
                    .filter(|(app_id, _)| self.state.apps.contains_key(app_id))
                    .cloned()
                    .collect();
            }
            RaftRequest::UpgradeStart { state, replaces } => {
                if let Some(reason) = self.refuse_upgrade_start(state, replaces.as_ref()) {
                    return Some(CouncilResponse::Refused { reason });
                }
                if let Some(ReplacesPaused::Supersede { reason, .. }) = replaces
                    && let Some(mut ended) = self.state.active_upgrade.take()
                {
                    ended.phase = crate::upgrade::types::ClusterUpgradePhase::Aborted {
                        reason: reason.clone(),
                    };
                    self.state.upgrade_history.push(ended);
                    if self.state.upgrade_history.len() > 20 {
                        self.state.upgrade_history.remove(0);
                    }
                }
                self.state.active_upgrade = Some(*state.clone());
                self.sync_upgrade_cordons();
            }
            RaftRequest::UpgradeUpdate { state } => {
                // Progress only: the run must still be the active one. The
                // orchestrator and the abort handler each read the run,
                // work, then write; a write computed before an abort or a
                // completion must not bring the run back once it's ended or
                // been cleared.
                let current = self.state.active_upgrade.as_ref().is_some_and(|active| {
                    active.upgrade_id == state.upgrade_id
                        && !matches!(
                            active.phase,
                            crate::upgrade::types::ClusterUpgradePhase::Completed
                                | crate::upgrade::types::ClusterUpgradePhase::Aborted { .. }
                        )
                });
                if !current {
                    return Some(CouncilResponse::Refused {
                        reason: format!("upgrade {} isn't in progress", state.upgrade_id),
                    });
                }
                self.state.active_upgrade = Some(*state.clone());
                self.sync_upgrade_cordons();
            }
            RaftRequest::UpgradeClear { upgrade_id } => {
                if let Some(active) = self.state.active_upgrade.take() {
                    if active.upgrade_id == *upgrade_id {
                        self.state.upgrade_history.push(active);
                        if self.state.upgrade_history.len() > 20 {
                            self.state.upgrade_history.remove(0);
                        }
                    } else {
                        // Clear for a different id: put it back untouched.
                        self.state.active_upgrade = Some(active);
                    }
                }
                self.sync_upgrade_cordons();
            }
            RaftRequest::OsRolloutStart { rollout, replaces } => {
                if let Some(reason) = self.refuse_os_rollout_start(rollout, replaces.as_ref()) {
                    return Some(CouncilResponse::Refused { reason });
                }
                if let Some(ReplacesPaused::Supersede { reason, .. }) = replaces
                    && let Some(mut ended) = self.state.os_rollout.take()
                {
                    ended.phase = crate::os::rollout::OsRolloutPhase::Aborted {
                        reason: reason.clone(),
                    };
                    self.state.os_rollout_history.push(ended);
                    if self.state.os_rollout_history.len() > 20 {
                        self.state.os_rollout_history.remove(0);
                    }
                }
                self.state.os_rollout = Some(*rollout.clone());
                self.sync_os_rollout_cordons();
                self.sync_os_rollout_drains();
            }
            RaftRequest::OsRolloutUpdate { rollout } => {
                // Progress only, as for a bun upgrade: the leader's loop
                // reads the rollout, waits on the nodes for up to 30 s, then
                // writes. `relish os abort` in between ends and clears it,
                // and the late write must not bring it back.
                let current = self.state.os_rollout.as_ref().is_some_and(|active| {
                    active.rollout_id == rollout.rollout_id && !active.phase.is_terminal()
                });
                if !current {
                    return Some(CouncilResponse::Refused {
                        reason: format!("OS rollout {} isn't in progress", rollout.rollout_id),
                    });
                }
                self.state.os_rollout = Some(*rollout.clone());
                self.sync_os_rollout_cordons();
                self.sync_os_rollout_drains();
            }
            RaftRequest::CouncilSize { voters } => {
                self.state.council_size = Some(*voters);
            }
            RaftRequest::RecoveryGrantHoldServed { recovery_epoch } => {
                if self
                    .state
                    .recovered_council
                    .is_some_and(|recovered| recovered.recovery_epoch == *recovery_epoch)
                {
                    self.state.recovered_council = None;
                }
            }
            RaftRequest::OsRolloutClear { rollout_id } => {
                if let Some(active) = self.state.os_rollout.take() {
                    if active.rollout_id == *rollout_id {
                        self.state.os_rollout_history.push(active);
                        if self.state.os_rollout_history.len() > 20 {
                            self.state.os_rollout_history.remove(0);
                        }
                    } else {
                        self.state.os_rollout = Some(active);
                    }
                }
                self.sync_os_rollout_cordons();
                self.sync_os_rollout_drains();
            }
            RaftRequest::TaskArray(write) => {
                use crate::meat::task_array_store::TaskArrayWrite;
                if let TaskArrayWrite::DeployBegin {
                    config,
                    now_epoch_secs,
                    ..
                } = write.as_ref()
                {
                    // A job in a test namespace runs only under the active job
                    // lease that owns it, so the lease's cleanup can find it.
                    let leased_at = now_epoch_secs.saturating_mul(1000);
                    for (name, spec) in &config.job {
                        let namespace = spec.namespace.as_deref().unwrap_or("default");
                        if !crate::testkit::lease::valid_test_namespace(namespace) {
                            continue;
                        }
                        let resource = crate::testkit::lease::LeasedResource::Job {
                            job_id: crate::meat::AppId::new(name, namespace),
                        };
                        if !self.state.test_leases.values().any(|lease| {
                            lease.resources.contains(&resource) && lease.is_active_at(leased_at)
                        }) {
                            return Some(CouncilResponse::Refused {
                                reason: "a job in a test lease namespace needs an active job \
                                         lease that owns it"
                                    .into(),
                            });
                        }
                    }
                    let namespaces: Vec<_> = self.state.namespaces.keys().cloned().collect();
                    if let Err(error) = config.validate_against(&namespaces) {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                    let mut staged = StateMachineInner {
                        state: self.state.clone(),
                        ..Default::default()
                    };
                    for (name, spec) in &config.job {
                        let namespace = spec.namespace.as_deref().unwrap_or("default");
                        if self
                            .state
                            .apps
                            .contains_key(&crate::meat::AppId::new(name, namespace))
                            || config.app.get(name).is_some_and(|app| {
                                app.namespace.as_deref().unwrap_or("default") == namespace
                            })
                        {
                            return Some(CouncilResponse::Refused {
                                reason: "job identity belongs to an app".into(),
                            });
                        }
                    }
                    // Existing replayed ownership is ignored only for this preview;
                    // the real transaction still verifies the complete identity.
                    let op = match write.as_ref() {
                        TaskArrayWrite::DeployBegin { operation_id, .. } => operation_id.as_str(),
                        _ => "",
                    };
                    let mut preview = config.as_ref().clone();
                    preview.app.retain(|name, spec| {
                        self.state
                            .task_arrays
                            .deployment_owner(name, spec.namespace.as_deref().unwrap_or("default"))
                            .is_none_or(|owner| owner != op)
                    });
                    for desired in super::config_to_desired_writes(&preview) {
                        if let Some(CouncilResponse::Refused { reason }) =
                            staged.apply_request_at(&desired, position)
                        {
                            return Some(CouncilResponse::Refused { reason });
                        }
                    }
                }
                if let TaskArrayWrite::Job(job) = write.as_ref() {
                    let (name, namespace) = match job.as_ref() {
                        crate::meat::job::JobWrite::Put {
                            name, namespace, ..
                        }
                        | crate::meat::job::JobWrite::Fire {
                            name, namespace, ..
                        } => (name, namespace),
                    };
                    if self
                        .state
                        .apps
                        .contains_key(&crate::meat::AppId::new(name, namespace))
                    {
                        return Some(CouncilResponse::Refused { reason: "identity belongs to an app; delete it before changing workload kind".into() });
                    }
                }
                // Arrays share the batch id counter, so `batch-status ID`
                // names one thing. Every rule lives in `TaskArrays::apply`;
                // a refused write leaves the state untouched.
                let ids = match self.state.task_arrays.planned_ids(write) {
                    Ok(ids) => ids,
                    Err(error) => {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                };
                let batch_ids = &mut self.state.batch_ids;
                if let Err(reason) = batch_ids.preflight(ids) {
                    return Some(CouncilResponse::Refused { reason });
                }
                match self.state.task_arrays.apply(write, || batch_ids.allocate()) {
                    Ok(crate::meat::task_array_store::TaskArrayApplied::Registered {
                        batch_id,
                    }) => return Some(CouncilResponse::TaskArrayRegistered { batch_id }),
                    Ok(crate::meat::task_array_store::TaskArrayApplied::Ticked { refused }) => {
                        return Some(CouncilResponse::TaskArrayTicked { refused });
                    }
                    Ok(_) => {}
                    Err(error) => {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                }
            }
            RaftRequest::BuildRegister { build } => {
                let build_id = self.state.build_state.register(build.clone());
                return Some(CouncilResponse::BuildRegistered { build_id });
            }
            RaftRequest::BuildUpdate { build_id, state } => {
                if let Err(e) = self.state.build_state.update(*build_id, state.clone()) {
                    return Some(CouncilResponse::Refused {
                        reason: e.to_string(),
                    });
                }
            }
            RaftRequest::NamespaceSpec { name, spec } => {
                #[cfg(test)]
                PREREQUISITE_NAMESPACE_VISITS.with(|visits| visits.set(visits.get() + 1));
                if crate::testkit::lease::valid_test_namespace(name) {
                    return Some(CouncilResponse::Refused {
                        reason: "test lease namespace requires a leased namespace write"
                            .to_string(),
                    });
                }
                self.state.namespaces.insert(name.clone(), *spec.clone());
            }
            RaftRequest::NamespaceDelete { name } => {
                if self.namespace_is_leased(name) {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "namespace {name} belongs to a test lease; only the lease's \
                             cleanup deletes it"
                        ),
                    });
                }
                self.state.namespaces.remove(name);
                self.state.gitops_owned.namespaces.remove(name);
            }
            RaftRequest::PermissionSpec { name, spec } => {
                self.state.permissions.insert(name.clone(), *spec.clone());
            }
            RaftRequest::PermissionDelete { name } => {
                self.state.permissions.remove(name);
                self.state.gitops_owned.permissions.remove(name);
            }
            RaftRequest::PolicySpec { name, spec } => {
                self.state.policies.insert(name.clone(), *spec.clone());
                self.state.policy_generation = self.state.policy_generation.saturating_add(1);
            }
            RaftRequest::PolicyDelete { name } => {
                if self.state.policies.remove(name).is_none() {
                    return Some(CouncilResponse::Refused {
                        reason: format!("there is no policy named {name}"),
                    });
                }
                self.state.gitops_owned.policies.remove(name);
                self.state.policy_generation = self.state.policy_generation.saturating_add(1);
            }
            RaftRequest::PolicyFenced {
                generation,
                change,
                declared,
            } => {
                // Comparing two numbers is all the state machine does with
                // policy: evaluating one here would let a log replayed under
                // newer policies, or a newer `cel` crate, apply differently
                // on different nodes (chapter 18).
                let fenced_app = match change.as_ref() {
                    RaftRequest::AppSpec { app_id, .. }
                    | RaftRequest::TestLeaseAppSpec { app_id, .. } => Some(app_id.clone()),
                    RaftRequest::GitOpsWrite { change, .. } => match change.as_ref() {
                        RaftRequest::AppSpec { app_id, .. } => Some(app_id.clone()),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(app_id) = fenced_app else {
                    return Some(CouncilResponse::Refused {
                        reason: "a policy fence carries only an app write".into(),
                    });
                };
                if *generation != self.state.policy_generation {
                    return Some(CouncilResponse::PolicyGenerationMoved {
                        current: self.state.policy_generation,
                    });
                }
                let response = self.apply_request_at(change, position);
                // Only a write that landed records how its spec was
                // declared (#1118); a refused one leaves state alone.
                if !matches!(response, Some(CouncilResponse::Refused { .. })) {
                    match declared {
                        Some(declared) => {
                            self.state
                                .declared_apps
                                .insert(app_id, declared.as_ref().clone());
                        }
                        None => {
                            self.state.declared_apps.remove(&app_id);
                        }
                    }
                }
                return response;
            }
            RaftRequest::LeaseFenced {
                lease_generation,
                change,
            } => {
                let fenced = match change.as_ref() {
                    RaftRequest::AppSpec { .. }
                    | RaftRequest::AppStop { .. }
                    | RaftRequest::AppDelete { .. }
                    | RaftRequest::AppRelease { .. } => true,
                    RaftRequest::PolicyFenced { change, .. } => {
                        matches!(change.as_ref(), RaftRequest::AppSpec { .. })
                    }
                    _ => false,
                };
                if !fenced {
                    return Some(CouncilResponse::Refused {
                        reason: "a lease fence carries only a person's app write".into(),
                    });
                }
                // The leader checked the leases at `lease_generation`; a
                // take, release, break or expiry since then moved it, and
                // the write waits for the leader to check again. A renewal
                // doesn't move it, so a busy agent never makes a person's
                // apply retry.
                if *lease_generation != self.state.agent_leases.generation {
                    return Some(CouncilResponse::LeaseGenerationMoved {
                        current: self.state.agent_leases.generation,
                    });
                }
                return self.apply_request_at(change, position);
            }
            RaftRequest::RevisionFenced {
                app_id,
                revision,
                change,
            } => {
                if fenced_spec_write(change) != Some(app_id) {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "a revision fence on app {} carries only a spec write to it",
                            app_id.name
                        ),
                    });
                }
                // Hashing what's stored keeps this deterministic: every
                // replica holds the same spec at this log index (#2872).
                if *revision != crate::proposal::revision::current_revision(&self.state, app_id) {
                    return Some(CouncilResponse::RevisionMoved);
                }
                return self.apply_request_at(change, position);
            }
            RaftRequest::LeaseTake {
                request,
                observed_at_unix_ms,
            } => {
                let outcome = self
                    .state
                    .agent_leases
                    .take(request, *observed_at_unix_ms)
                    .into();
                return Some(CouncilResponse::AgentLease(Box::new(outcome)));
            }
            RaftRequest::LeaseRenew {
                target,
                holder,
                ttl_ms,
                observed_at_unix_ms,
            } => {
                let outcome = self
                    .state
                    .agent_leases
                    .renew(target, holder, *ttl_ms, *observed_at_unix_ms)
                    .into();
                return Some(CouncilResponse::AgentLease(Box::new(outcome)));
            }
            RaftRequest::LeaseRelease {
                target,
                holder,
                observed_at_unix_ms,
            } => {
                use crate::proposal::lease::LeaseOutcome;
                let outcome =
                    match self
                        .state
                        .agent_leases
                        .release(target, holder, *observed_at_unix_ms)
                    {
                        Ok(lease) => LeaseOutcome::Released { lease },
                        Err(refusal) => LeaseOutcome::Refused { refusal },
                    };
                return Some(CouncilResponse::AgentLease(Box::new(outcome)));
            }
            RaftRequest::LeaseBreak {
                target,
                by: _,
                observed_at_unix_ms,
            } => {
                use crate::proposal::lease::LeaseOutcome;
                let outcome = match self
                    .state
                    .agent_leases
                    .break_lease(target, *observed_at_unix_ms)
                {
                    Ok(lease) => LeaseOutcome::Broken { lease },
                    Err(refusal) => LeaseOutcome::Refused { refusal },
                };
                return Some(CouncilResponse::AgentLease(Box::new(outcome)));
            }
            RaftRequest::LeaseExpire { now_unix_ms } => {
                let leases = self.state.agent_leases.expire(*now_unix_ms);
                return Some(CouncilResponse::AgentLease(Box::new(
                    crate::proposal::lease::LeaseOutcome::Expired { leases },
                )));
            }
            RaftRequest::ProposalCreate {
                proposal,
                observed_at_unix_ms,
            } => {
                let revisions = self.revisions_of(proposal.apps());
                let state = &mut self.state;
                let outcome = state.proposals.create(
                    &mut state.agent_leases,
                    proposal.as_ref().clone(),
                    |app| revisions.get(app).cloned().unwrap_or_default(),
                    *observed_at_unix_ms,
                );
                return proposal_response(outcome);
            }
            RaftRequest::ProposalApply {
                id,
                approval,
                policy_generation,
                refusal,
                observed_at_unix_ms,
            } => {
                if *policy_generation != self.state.policy_generation {
                    return Some(CouncilResponse::PolicyGenerationMoved {
                        current: self.state.policy_generation,
                    });
                }
                let outcome =
                    self.apply_proposal(*id, approval, refusal, position, *observed_at_unix_ms);
                return proposal_response(outcome);
            }
            RaftRequest::ProposalUndo {
                id,
                by,
                policy_generation,
                observed_at_unix_ms,
            } => {
                if *policy_generation != self.state.policy_generation {
                    return Some(CouncilResponse::PolicyGenerationMoved {
                        current: self.state.policy_generation,
                    });
                }
                let outcome = self.undo_proposal(*id, by, position, *observed_at_unix_ms);
                return proposal_response(outcome);
            }
            RaftRequest::ProposalReject {
                id,
                by,
                reason,
                observed_at_unix_ms,
            } => {
                let state = &mut self.state;
                let outcome = state.proposals.reject(
                    &mut state.agent_leases,
                    *id,
                    by,
                    reason,
                    *observed_at_unix_ms,
                );
                return proposal_response(outcome);
            }
            RaftRequest::ProposalWithdraw {
                id,
                by,
                observed_at_unix_ms,
            } => {
                let state = &mut self.state;
                let outcome = state.proposals.withdraw(
                    &mut state.agent_leases,
                    *id,
                    by,
                    *observed_at_unix_ms,
                );
                return proposal_response(outcome);
            }
            RaftRequest::ProposalExpire { now_unix_ms } => {
                let state = &mut self.state;
                let proposals = state
                    .proposals
                    .expire(&mut state.agent_leases, *now_unix_ms);
                return proposal_response(crate::proposal::ProposalOutcome::Expired { proposals });
            }
            RaftRequest::ProposalCompact { now_unix_ms } => {
                let (compacted, removed) = self.state.proposals.compact(*now_unix_ms);
                return proposal_response(crate::proposal::ProposalOutcome::Compacted {
                    compacted,
                    removed,
                });
            }
            RaftRequest::AppRelease { app_id } => {
                let Some(spec) = self.state.apps.get_mut(app_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: format!("app {app_id} is not deployed"),
                    });
                };
                if spec.owner.take().is_none() {
                    return Some(CouncilResponse::Refused {
                        reason: format!("app {app_id} has no owner to release"),
                    });
                }
            }
            RaftRequest::RegisterEndpointConsumer { node_id } => {
                if let Err(reason) = crate::cluster::retirement::validate_node_id(node_id) {
                    return Some(CouncilResponse::Refused {
                        reason: reason.into(),
                    });
                }
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "node identity is retired; fresh enrolment is required".into(),
                    });
                }
                if !self.state.endpoint_consumers.contains(node_id)
                    && self.state.endpoint_consumers.len()
                        >= crate::onion::catalog::MAX_ENDPOINT_CONSUMERS
                {
                    return Some(CouncilResponse::Refused {
                        reason: "endpoint consumer limit reached".into(),
                    });
                }
                self.state.endpoint_consumers.insert(node_id.clone());
            }
            RaftRequest::AcknowledgeEndpointWithdrawal {
                node_id,
                generation,
            } => {
                if let Err(reason) = crate::cluster::retirement::validate_node_id(node_id) {
                    return Some(CouncilResponse::Refused {
                        reason: reason.into(),
                    });
                }
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "node identity is retired; fresh enrolment is required".into(),
                    });
                }
                if !self.state.endpoint_consumers.contains(node_id) {
                    return Some(CouncilResponse::Refused {
                        reason: "endpoint consumer is not registered".into(),
                    });
                }
                if *generation == 0 || *generation >= self.state.endpoint_withdrawals.generation {
                    return Some(CouncilResponse::Refused {
                        reason: "endpoint receipt must name an original withdrawn generation"
                            .into(),
                    });
                }
                // Generations never repeat. Retried historical receipts are no-ops;
                // they cannot discharge any current or later publication.
                let pending = &mut self.state.endpoint_withdrawals.pending;
                if let Some(withdrawal) = pending.get_mut(generation) {
                    withdrawal.consumers.remove(node_id);
                    if withdrawal.consumers.is_empty() {
                        pending.remove(generation);
                    }
                }
            }
            RaftRequest::DischargeEndpointConsumer { node_id } => {
                if let Err(reason) = crate::cluster::retirement::validate_node_id(node_id) {
                    return Some(CouncilResponse::Refused {
                        reason: reason.into(),
                    });
                }
                // The leader only proposes this once the consumer's own view
                // lease has run out (see `onion::lease`), so the node has
                // stopped routing. On its next poll it registers again and
                // republishes from scratch.
                if self.state.endpoint_consumers.remove(node_id) {
                    self.state.endpoint_withdrawals.retire_consumer(node_id);
                }
            }
            RaftRequest::RetireEndpointExecution { node_id, execution } => {
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "node identity is retired; fresh enrolment is required".into(),
                    });
                }
                let retirements = match self
                    .state
                    .producer_retirements
                    .plan_retirement(node_id, execution)
                {
                    Ok(value) => value,
                    Err(error) => {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                };
                let catalog = retirements.withdraw(&self.state.endpoint_catalog);
                let withdrawals = match self.state.endpoint_withdrawals.plan_publication(
                    &self.state.endpoint_catalog,
                    &catalog,
                    &self.state.endpoint_consumers,
                ) {
                    Ok(value) => value,
                    Err(error) => {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                };
                let released = retirements.release_confirmed(node_id, execution, &withdrawals);
                self.state.producer_retirements = retirements.into();
                self.state.endpoint_catalog = catalog.into();
                self.state.endpoint_withdrawals = withdrawals;
                return Some(CouncilResponse::EndpointExecutionRetired { released });
            }
            RaftRequest::PublishEndpoints {
                expected_generation,
                changes,
            } => {
                if *expected_generation != self.state.endpoint_withdrawals.generation {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "endpoint publication generation changed: expected {}, current {}; rebuild from committed state",
                            expected_generation, self.state.endpoint_withdrawals.generation,
                        ),
                    });
                }
                // The checks below look at the whole next catalogue, as they
                // did when the entry carried it whole: a backend committed
                // earlier on a node retired since still refuses it.
                let catalog = match self.state.endpoint_catalog.with_changes(changes) {
                    Ok(catalog) => catalog,
                    Err(reason) => {
                        return Some(CouncilResponse::Refused {
                            reason: reason.into(),
                        });
                    }
                };
                if catalog.services.values().any(|service| {
                    service.backends.iter().any(|backend| {
                        self.state
                            .security_state
                            .crl
                            .retired_nodes
                            .contains_key(&backend.node_id)
                    })
                }) {
                    return Some(CouncilResponse::Refused {
                        reason: "endpoint catalogue targets a retired node identity".into(),
                    });
                }
                if catalog.services.values().any(|service| {
                    service.backends.iter().any(|backend| {
                        self.state
                            .producer_retirements
                            .blocks(&backend.node_id, backend.execution.as_ref())
                    })
                }) {
                    return Some(CouncilResponse::Refused { reason: "endpoint catalogue targets a retired or uncorrelated producer execution".into() });
                }
                let withdrawals = match self.state.endpoint_withdrawals.plan_publication(
                    &self.state.endpoint_catalog,
                    &catalog,
                    &self.state.endpoint_consumers,
                ) {
                    Ok(withdrawals) => withdrawals,
                    Err(error) => {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                };
                self.state.endpoint_withdrawals = withdrawals;
                self.state.endpoint_catalog = Shared::new(catalog);
            }
            RaftRequest::TestLeaseCreate(lease) => {
                if !lease.repositories.is_empty() || lease.workloads_retired {
                    return Some(CouncilResponse::Refused {
                        reason:
                            "a new lease cannot carry registry receipts or retirement confirmations"
                                .into(),
                    });
                }
                if let Err(error) = lease.validate() {
                    return Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    });
                }
                if self.state.test_leases.contains_key(&lease.lease_id) {
                    return Some(CouncilResponse::Refused {
                        reason: "lease already exists".to_string(),
                    });
                }
                if self.state.test_leases.len() >= crate::testkit::lease::MAX_ACTIVE_TEST_LEASES {
                    return Some(CouncilResponse::Refused {
                        reason: "too many active test leases".to_string(),
                    });
                }
                if self
                    .state
                    .test_leases
                    .values()
                    .any(|existing| existing.namespace == lease.namespace)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "lease namespace is already owned".to_string(),
                    });
                }
                self.state
                    .test_leases
                    .insert(lease.lease_id.clone(), lease.clone());
            }
            RaftRequest::TestLeaseRegistryWriter {
                lease_id,
                repository,
                node_id,
                owner_id,
                observed_at_unix_ms,
            } => {
                if self.registry_node_retired(*node_id) {
                    return Some(CouncilResponse::Refused {
                        reason: "registry writer identity is retired".into(),
                    });
                }
                let Some(lease) = self.state.test_leases.get_mut(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".into(),
                    });
                };
                if let Err(error) = lease.attach_registry_writer(
                    repository,
                    *node_id,
                    owner_id.as_deref(),
                    *observed_at_unix_ms,
                ) {
                    return Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    });
                }
            }
            RaftRequest::TestLeaseManifestCommit {
                lease_id,
                observed_at_unix_ms,
                commit,
            } => {
                if !self.registry_publication_is_current(commit) {
                    return Some(CouncilResponse::RegistryPublicationStale);
                }
                if self.registry_node_retired(commit.manifest.pushed_by)
                    || !self.state.test_leases.get(lease_id).is_some_and(|lease| {
                        lease.permits_registry_commit(commit, *observed_at_unix_ms)
                    })
                {
                    return Some(CouncilResponse::Refused {
                        reason: "repository lease or writer is not active".into(),
                    });
                }
                if let Err(error) = self
                    .state
                    .manifest_catalog
                    .claim_repository(&commit.manifest.repository, lease_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    });
                }
                self.state.manifest_catalog.apply_manifest_commit(commit);
            }
            RaftRequest::TestLeaseWorkloadsRetired { lease_id } => {
                let Some(lease) = self.state.test_leases.get(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".into(),
                    });
                };
                if !self.lease_workloads_absent(lease) {
                    return Some(CouncilResponse::Refused {
                        reason: "lease still owns workloads or placement obligations".into(),
                    });
                }
                if let Some(lease) = self.state.test_leases.get_mut(lease_id) {
                    lease.workloads_retired = true;
                }
            }
            RaftRequest::TestLeaseRegistryRetired {
                lease_id,
                repository,
                node_id,
            } => {
                let Some(lease) = self.state.test_leases.get_mut(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".into(),
                    });
                };
                if !lease.workloads_retired
                    || !matches!(
                        lease.state,
                        crate::testkit::lease::TestLeaseState::Cleaning { .. }
                    )
                {
                    return Some(CouncilResponse::Refused {
                        reason: "lease workloads have not retired".into(),
                    });
                }
                let Some(owners) = lease.repositories.get_mut(repository) else {
                    return Some(CouncilResponse::Refused {
                        reason: "repository does not belong to lease".into(),
                    });
                };
                owners.remove(node_id);
            }
            RaftRequest::TestLeaseJobs {
                lease_id,
                observed_at_unix_ms,
                jobs,
            } => {
                use crate::testkit::lease::{LeaseScope, LeasedResource};
                let refuse = |reason: &str| {
                    Some(CouncilResponse::Refused {
                        reason: reason.into(),
                    })
                };
                let Some(lease) = self.state.test_leases.get(lease_id) else {
                    return refuse("lease not found");
                };
                if !lease.is_active_at(*observed_at_unix_ms) {
                    return refuse("lease is expired or cleanup has started");
                }
                if lease.scope != LeaseScope::NodeJobs {
                    return refuse("only a job lease can own jobs");
                }
                if jobs.iter().any(|job| job.namespace != lease.namespace) {
                    return refuse("job namespace does not match its lease");
                }
                let resources: std::collections::BTreeSet<_> = jobs
                    .iter()
                    .map(|job_id| LeasedResource::Job {
                        job_id: job_id.clone(),
                    })
                    .collect();
                let additional = resources.difference(&lease.resources).count();
                if lease.resource_count().saturating_add(additional)
                    > crate::testkit::lease::MAX_LEASED_RESOURCES
                {
                    return refuse("lease resource limit reached");
                }
                if self.state.test_leases.iter().any(|(id, candidate)| {
                    id != lease_id && resources.iter().any(|r| candidate.resources.contains(r))
                }) {
                    return refuse("job already belongs to another lease");
                }
                if let Some(lease) = self.state.test_leases.get_mut(lease_id) {
                    lease.resources.extend(resources);
                }
            }
            RaftRequest::TestLeaseAppSpec {
                lease_id,
                observed_at_unix_ms,
                app_id,
                spec,
            } => {
                if self
                    .state
                    .task_arrays
                    .deployment_owner(&app_id.name, &app_id.namespace)
                    .is_some()
                {
                    return Some(CouncilResponse::Refused {
                        reason: "an outstanding job deployment owns this app".into(),
                    });
                }

                let Some(lease) = self.state.test_leases.get(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".to_string(),
                    });
                };
                if lease.scope != crate::testkit::lease::LeaseScope::Applications {
                    return Some(CouncilResponse::Refused {
                        reason: "a job lease owns only jobs".into(),
                    });
                }
                if !lease.is_active_at(*observed_at_unix_ms) {
                    return Some(CouncilResponse::Refused {
                        reason: "lease is expired or cleanup has started".to_string(),
                    });
                }
                if app_id.namespace != lease.namespace {
                    return Some(CouncilResponse::Refused {
                        reason: "app namespace does not match its lease".to_string(),
                    });
                }
                // A copy filled from archives is exactly the one the
                // council built for a running rehearsal under this lease
                // (#632).
                if let Some(reason) = self.state.rehearsals.copy_refusal(lease_id, app_id, spec) {
                    return Some(CouncilResponse::Refused { reason });
                }
                if let Err(error) = crate::testkit::lease::authorise_image_references(
                    spec.image_references(),
                    Some((lease, *observed_at_unix_ms)),
                ) {
                    return Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    });
                }
                let resource = crate::testkit::lease::LeasedResource::App {
                    app_id: app_id.clone(),
                };
                let already_owned = lease.resources.contains(&resource);
                if !already_owned
                    && lease.resource_count() >= crate::testkit::lease::MAX_LEASED_RESOURCES
                {
                    return Some(CouncilResponse::Refused {
                        reason: "lease resource limit reached".to_string(),
                    });
                }
                let owned_elsewhere = self.state.test_leases.iter().any(|(id, candidate)| {
                    id != lease_id && candidate.resources.contains(&resource)
                });
                if owned_elsewhere || (self.state.apps.contains_key(app_id) && !already_owned) {
                    return Some(CouncilResponse::Refused {
                        reason: "app already exists outside this lease".to_string(),
                    });
                }
                if let Some(reason) = self.owner_conflict(app_id, spec) {
                    return Some(CouncilResponse::Refused { reason });
                }
                if let Some(lease) = self.state.test_leases.get_mut(lease_id) {
                    lease.resources.insert(resource);
                }
                self.apply_app_spec(app_id, spec);
            }
            RaftRequest::TestLeaseNamespaceSpec {
                lease_id,
                observed_at_unix_ms,
                name,
                spec,
            } => {
                let Some(lease) = self.state.test_leases.get(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".to_string(),
                    });
                };
                if lease.scope != crate::testkit::lease::LeaseScope::Applications {
                    return Some(CouncilResponse::Refused {
                        reason: "a job lease owns only jobs".into(),
                    });
                }
                if !lease.is_active_at(*observed_at_unix_ms) {
                    return Some(CouncilResponse::Refused {
                        reason: "lease is expired or cleanup has started".to_string(),
                    });
                }
                if name != &lease.namespace {
                    return Some(CouncilResponse::Refused {
                        reason: "namespace does not match its lease".to_string(),
                    });
                }
                let resource =
                    crate::testkit::lease::LeasedResource::Namespace { name: name.clone() };
                let already_owned = lease.resources.contains(&resource);
                if !already_owned
                    && lease.resource_count() >= crate::testkit::lease::MAX_LEASED_RESOURCES
                {
                    return Some(CouncilResponse::Refused {
                        reason: "lease resource limit reached".to_string(),
                    });
                }
                if self.state.namespaces.contains_key(name) && !already_owned {
                    return Some(CouncilResponse::Refused {
                        reason: "namespace already exists outside this lease".to_string(),
                    });
                }
                if let Some(lease) = self.state.test_leases.get_mut(lease_id) {
                    lease.resources.insert(resource);
                }
                self.state.namespaces.insert(name.clone(), *spec.clone());
            }
            RaftRequest::TestLeaseApiToken {
                lease_id,
                owner_id,
                observed_at_unix_ms,
                token,
            } => {
                let Some(lease) = self.state.test_leases.get(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".into(),
                    });
                };
                if lease.scope != crate::testkit::lease::LeaseScope::Applications {
                    return Some(CouncilResponse::Refused {
                        reason: "a job lease owns only jobs".into(),
                    });
                }
                let resource = match lease.token_resource(token, owner_id, *observed_at_unix_ms) {
                    Ok(resource) => resource,
                    Err(error) => {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                };
                let name_owned = self.state.test_leases.values().any(|lease| lease.resources.iter().any(|resource| {
                    matches!(resource, crate::testkit::lease::LeasedResource::ApiToken { name, .. } if name == &token.name)
                }));
                if name_owned
                    || self
                        .state
                        .security_state
                        .api_tokens
                        .iter()
                        .any(|existing| existing.name == token.name)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "token name already exists or is lease-owned".into(),
                    });
                }
                if let Some(lease) = self.state.test_leases.get_mut(lease_id) {
                    lease.resources.insert(resource);
                }
                self.state.security_state.api_tokens.push(*token.clone());
            }
            RaftRequest::TestLeaseRevokeApiToken {
                lease_id,
                name,
                fingerprint,
            } => {
                let resource = crate::testkit::lease::LeasedResource::ApiToken {
                    name: name.clone(),
                    fingerprint: *fingerprint,
                };
                if !self.state.test_leases.get(lease_id).is_some_and(|lease| {
                    matches!(
                        lease.state,
                        crate::testkit::lease::TestLeaseState::Cleaning { .. }
                    ) && lease.resources.contains(&resource)
                }) {
                    return Some(CouncilResponse::Refused {
                        reason: "token is not owned by this cleaning lease".into(),
                    });
                }
                if self.state.security_state.api_tokens.iter().any(|token| {
                    &token.name == name
                        && (crate::testkit::lease::token_fingerprint(token) != *fingerprint
                            || token.role == crate::sesame::types::ApiRole::Admin)
                }) {
                    return Some(CouncilResponse::Refused {
                        reason: "owned token has been replaced; refusing to revoke it".into(),
                    });
                }
                self.state
                    .security_state
                    .api_tokens
                    .retain(|token| &token.name != name);
            }
            RaftRequest::TestLeaseRenew {
                lease_id,
                owner_id,
                renewed_at_unix_ms,
                expires_at_unix_ms,
            } => {
                let Some(lease) = self.state.test_leases.get_mut(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".to_string(),
                    });
                };
                if let Err(error) = lease.authorise_owner(owner_id, *renewed_at_unix_ms) {
                    return Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    });
                }
                if expires_at_unix_ms <= renewed_at_unix_ms {
                    return Some(CouncilResponse::Refused {
                        reason: "lease expiry must be in the future".to_string(),
                    });
                }
                lease.expires_at_unix_ms = *expires_at_unix_ms;
            }
            RaftRequest::TestLeaseBeginCleanup { lease_id } => {
                let Some(lease) = self.state.test_leases.get_mut(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".to_string(),
                    });
                };
                let attempts = match lease.state {
                    crate::testkit::lease::TestLeaseState::Active => 1,
                    crate::testkit::lease::TestLeaseState::Cleaning { attempts, .. } => {
                        attempts.saturating_add(1)
                    }
                };
                lease.state = crate::testkit::lease::TestLeaseState::Cleaning {
                    attempts,
                    last_error: None,
                };
            }
            RaftRequest::DecommissionNode {
                node_id,
                retired_by,
                reason,
                retired_at_unix_ms,
                membership_log_id,
            } => {
                use crate::cluster::retirement::{
                    DecommissionRequest, MAX_RETIRED_NODES, NodeRetirement,
                };
                let request = DecommissionRequest {
                    node_id: node_id.clone(),
                    workloads_stopped: true,
                    reason: reason.clone(),
                };
                if request.validate().is_err()
                    || retired_by.is_empty()
                    || retired_by.len() > 256
                    || *retired_at_unix_ms == 0
                {
                    return Some(CouncilResponse::Refused {
                        reason: "invalid node retirement record".into(),
                    });
                }
                if let Some(retirement) = self.state.security_state.crl.retired_nodes.get(node_id) {
                    return Some(CouncilResponse::NodeDecommissioned {
                        retirement: Box::new(retirement.clone()),
                    });
                }
                if self.state.security_state.crl.retired_nodes.len() >= MAX_RETIRED_NODES {
                    return Some(CouncilResponse::Refused {
                        reason: "retired identity limit reached".into(),
                    });
                }
                let membership = self.state.last_membership.membership();
                if self.state.last_membership.log_id() != membership_log_id
                    || membership.get_joint_config().len() > 1
                {
                    return Some(CouncilResponse::Refused {
                        reason: "membership changed; retry decommissioning".into(),
                    });
                }
                if self
                    .state
                    .node_fault_reservations
                    .active
                    .as_ref()
                    .is_some_and(|active| {
                        active.request.target_node.as_deref() != Some(node_id.as_str())
                    })
                {
                    return Some(CouncilResponse::Refused {
                        reason: "decommissioning waits for another node's fault reversal".into(),
                    });
                }
                for voters in membership.get_joint_config() {
                    let remaining = voters
                        .iter()
                        .filter(|id| {
                            membership.get_node(id).is_some_and(|node| {
                                node.name != *node_id
                                    && !self
                                        .state
                                        .security_state
                                        .crl
                                        .retired_nodes
                                        .contains_key(&node.name)
                            })
                        })
                        .count();
                    if !voters.is_empty() && remaining < voters.len() / 2 + 1 {
                        return Some(CouncilResponse::Refused { reason: "decommissioning would remove the remaining quorum; add replacement voters first".into() });
                    }
                }
                // Validate discovery retirement before changing any lease or membership evidence.
                let mut catalog = self.state.endpoint_catalog.clone();
                for service in catalog.services.values_mut() {
                    service
                        .backends
                        .retain(|backend| backend.node_id != *node_id);
                }
                let mut consumers = self.state.endpoint_consumers.clone();
                consumers.remove(node_id);
                let mut withdrawals = self.state.endpoint_withdrawals.clone();
                withdrawals.retire_consumer(node_id);
                let withdrawals = match withdrawals.plan_publication(
                    &self.state.endpoint_catalog,
                    &catalog,
                    &consumers,
                ) {
                    Ok(withdrawals) => withdrawals,
                    Err(error) => {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                };
                let mut released_placements = std::collections::BTreeMap::new();
                let mut released_registry_writers = std::collections::BTreeMap::new();
                let registry_node_id = crate::cluster::identity::raft_id_from_name(node_id);
                for (lease_id, lease) in &mut self.state.test_leases {
                    let mut registry_count = 0u64;
                    for owners in lease.repositories.values_mut() {
                        registry_count += u64::from(owners.remove(&registry_node_id));
                    }
                    if registry_count > 0 {
                        released_registry_writers.insert(lease_id.clone(), registry_count);
                    }
                    let before = lease.placements.len();
                    lease.placements.retain(|owner| owner.node_id.0 != *node_id);
                    let released = before - lease.placements.len();
                    if released > 0 {
                        released_placements.insert(lease_id.clone(), released as u64);
                    }
                }
                for placements in self.state.scheduling.values_mut() {
                    placements.retain(|placement| placement.node_id.0 != *node_id);
                }
                // Its image copies will never serve again: heal must see
                // every image it held as under-replicated (#697).
                self.state
                    .manifest_catalog
                    .remove_node_holdings(registry_node_id);
                self.state.endpoint_catalog = catalog;
                self.state.endpoint_withdrawals = withdrawals;
                let released_node_fault = self
                    .state
                    .node_fault_reservations
                    .active
                    .take()
                    .map(|active| active.sequence);
                self.sync_fault_cordons();
                // A retired node takes no work at all, so no cordon on it
                // says anything more: every reason goes. `Cordon` refuses a
                // new one, and the upgrade and the OS rollout skip a retired
                // node when they write theirs.
                self.state.cordons.clear_node(node_id);
                // Nor does a drain: nothing will run there again. The
                // re-sync drops its replica steps in this entry (#3098);
                // `clear_node` above already took its mark.
                self.state.drains.remove(node_id);
                self.sync_drain_cordons();
                let released_endpoint_consumer = self.state.endpoint_consumers.remove(node_id);
                let retirement = NodeRetirement {
                    node_id: node_id.clone(),
                    retired_by: retired_by.clone(),
                    reason: reason.clone(),
                    retired_at_unix_ms: *retired_at_unix_ms,
                    released_placements,
                    released_registry_writers,
                    released_node_fault,
                    released_endpoint_consumer,
                    held_copies_lost: self.state.standbys.held_copies_on(node_id, |record| {
                        let retired = &self.state.security_state.crl.retired_nodes;
                        retired.contains_key(&record.home.0)
                            && crate::standby::node::placed(&self.state, &record.app).is_none()
                    }),
                };
                self.state
                    .security_state
                    .crl
                    .retired_nodes
                    .insert(node_id.clone(), retirement.clone());
                self.state.security_state.crl.version += 1;
                self.state.security_state.crl.updated_at = std::time::SystemTime::UNIX_EPOCH
                    + std::time::Duration::from_millis(*retired_at_unix_ms);
                // Retired now, so the rollout's drains leave it out.
                self.sync_os_rollout_drains();
                return Some(CouncilResponse::NodeDecommissioned {
                    retirement: Box::new(retirement),
                });
            }
            RaftRequest::AllocateNodeSerial { node_id } => {
                if self
                    .state
                    .security_state
                    .crl
                    .retired_nodes
                    .contains_key(node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "node identity is retired".into(),
                    });
                }
                // The leaf recorded below would seat this name in
                // `node_leaves`, so it must not share another node's Raft
                // id any more than a join may (#2050).
                if let Some(existing) =
                    crate::sesame::join::raft_id_taken_by(&self.state.security_state, node_id)
                {
                    return Some(CouncilResponse::Refused {
                        reason: crate::sesame::join::JoinError::RaftIdCollision {
                            node_id: node_id.clone(),
                            existing: existing.to_string(),
                        }
                        .to_string(),
                    });
                }
                let serial = match self.state.security_state.next_serial() {
                    Ok(serial) => serial.0,
                    Err(exhausted) => {
                        return Some(CouncilResponse::Refused {
                            reason: exhausted.to_string(),
                        });
                    }
                };
                crate::sesame::ca_rotation::record_node_leaf(
                    &mut self.state.security_state,
                    node_id,
                    serial,
                );
                return Some(CouncilResponse::SerialAllocated { serial });
            }
            RaftRequest::CaRotationBegin { role, ca } => {
                return match crate::sesame::ca_rotation::begin(
                    &mut self.state.security_state,
                    *role,
                    ca,
                ) {
                    Ok(_) => None,
                    Err(error) => Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    }),
                };
            }
            RaftRequest::CaRotationPrepare {
                role,
                generation,
                csr_der,
                private_key_wrapped,
            } => {
                return Some(
                    match crate::sesame::ca_rotation::prepare(
                        &mut self.state.security_state,
                        *role,
                        *generation,
                        csr_der.clone(),
                        private_key_wrapped.clone(),
                    ) {
                        Ok(serial) => CouncilResponse::SerialAllocated { serial: serial.0 },
                        Err(error) => CouncilResponse::Refused {
                            reason: error.to_string(),
                        },
                    },
                );
            }
            RaftRequest::RotateOidcSigningKey {
                signing_key,
                retire_after_unix_secs,
                now_unix_secs,
            } => {
                return crate::sesame::oidc::rotate_signing_key(
                    &mut self.state.security_state,
                    signing_key.clone(),
                    *retire_after_unix_secs,
                    *now_unix_secs,
                )
                .err()
                .map(|error| CouncilResponse::Refused {
                    reason: error.to_string(),
                });
            }
            RaftRequest::RetireOidcSigningKeys { now_unix_secs } => {
                crate::sesame::oidc::retire_signing_keys(
                    &mut self.state.security_state,
                    *now_unix_secs,
                );
                return None;
            }
            RaftRequest::AcknowledgeNodeTrust {
                node_id,
                generation,
                leaf_generation,
            } => {
                return match crate::sesame::ca_rotation::acknowledge_trust(
                    &mut self.state.security_state,
                    node_id,
                    *generation,
                    *leaf_generation,
                ) {
                    Ok(()) => None,
                    Err(error) => Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    }),
                };
            }
            RaftRequest::CaRotationFinalize { role, now_unix_ms } => {
                let now = std::time::SystemTime::UNIX_EPOCH
                    + std::time::Duration::from_millis(*now_unix_ms);
                return match crate::sesame::ca_rotation::finalize(
                    &mut self.state.security_state,
                    *role,
                    now,
                ) {
                    Ok(()) => None,
                    Err(error) => Some(CouncilResponse::Refused {
                        reason: error.to_string(),
                    }),
                };
            }
            RaftRequest::TestLeasePlacementRetired {
                lease_id,
                placement,
            } => {
                let Some(lease) = self.state.test_leases.get_mut(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".into(),
                    });
                };
                if !matches!(
                    lease.state,
                    crate::testkit::lease::TestLeaseState::Cleaning { .. }
                ) || self.state.apps.contains_key(&placement.app_id)
                    || !lease
                        .resources
                        .contains(&crate::testkit::lease::LeasedResource::App {
                            app_id: placement.app_id.clone(),
                        })
                {
                    return Some(CouncilResponse::Refused {
                        reason: "lease application is not retiring".into(),
                    });
                }
                // Retried acknowledgements are harmless; a different lease ID
                // cannot clear this generation's ownership.
                lease.placements.remove(placement);
            }
            RaftRequest::TestLeaseFinishCleanup { lease_id } => {
                let Some(lease) = self.state.test_leases.get(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".to_string(),
                    });
                };
                if !matches!(
                    lease.state,
                    crate::testkit::lease::TestLeaseState::Cleaning { .. }
                ) {
                    return Some(CouncilResponse::Refused {
                        reason: "lease cleanup has not started".to_string(),
                    });
                }
                if !lease.placements.is_empty() {
                    return Some(CouncilResponse::Refused {
                        reason: "lease still owns unconfirmed runtime placements".into(),
                    });
                }
                // Defence in depth against the cleanup-snapshot race: never
                // destroy the ownership record while a resource it owns still
                // exists. A driver that snapshotted the lease before an app
                // attached would otherwise finish here, orphaning that app with
                // no record left to reap it. Refusing keeps the record durable
                // so the next cleanup attempt re-reads and deletes it first.
                let resources: Vec<crate::testkit::lease::LeasedResource> =
                    lease.resources.iter().cloned().collect();
                let remaining: Vec<String> = resources
                    .iter()
                    .filter_map(|resource| match resource {
                        crate::testkit::lease::LeasedResource::Job { job_id }
                            if self
                                .state
                                .task_arrays
                                .jobs()
                                .definition(&job_id.namespace, &job_id.name)
                                .is_some()
                                || self
                                    .state
                                    .task_arrays
                                    .deployment_owner(&job_id.name, &job_id.namespace)
                                    .is_some() =>
                        {
                            Some(format!("job {job_id}"))
                        }
                        crate::testkit::lease::LeasedResource::ApiToken { name, .. }
                            if self
                                .state
                                .security_state
                                .api_tokens
                                .iter()
                                .any(|token| &token.name == name) =>
                        {
                            Some(format!("token {name}"))
                        }
                        crate::testkit::lease::LeasedResource::App { app_id }
                            if self.state.apps.contains_key(app_id) =>
                        {
                            Some(app_id.to_string())
                        }
                        crate::testkit::lease::LeasedResource::Namespace { name }
                            if self.state.namespaces.contains_key(name) =>
                        {
                            Some(name.clone())
                        }
                        _ => None,
                    })
                    .collect();
                if !remaining.is_empty() {
                    return Some(CouncilResponse::Refused {
                        reason: format!(
                            "lease still owns live resources, refusing to finish cleanup: {}",
                            remaining.join(", ")
                        ),
                    });
                }
                if !lease.registry_retirement_confirmed() {
                    return Some(CouncilResponse::Refused {
                        reason: "lease still owns unconfirmed registry writers".into(),
                    });
                }
                // Check every generation before mutating any repository.
                for repository in lease.repositories.keys() {
                    if let Err(error) = self
                        .state
                        .manifest_catalog
                        .check_repository_owner(repository, lease_id)
                    {
                        return Some(CouncilResponse::Refused {
                            reason: error.to_string(),
                        });
                    }
                }
                for repository in lease.repositories.keys() {
                    self.state.manifest_catalog.retire_repository(repository);
                }
                self.state.test_leases.remove(lease_id);
            }
            RaftRequest::TestLeaseCleanupFailed { lease_id, reason } => {
                let Some(lease) = self.state.test_leases.get_mut(lease_id) else {
                    return Some(CouncilResponse::Refused {
                        reason: "lease not found".to_string(),
                    });
                };
                let attempts = match lease.state {
                    crate::testkit::lease::TestLeaseState::Cleaning { attempts, .. } => attempts,
                    crate::testkit::lease::TestLeaseState::Active => {
                        return Some(CouncilResponse::Refused {
                            reason: "lease cleanup has not started".to_string(),
                        });
                    }
                };
                lease.state = crate::testkit::lease::TestLeaseState::Cleaning {
                    attempts,
                    last_error: Some(reason.chars().take(512).collect()),
                };
            }
            RaftRequest::GitOpsWrite { term, change } => {
                return self.apply_gitops_write(*term, change, position);
            }
            RaftRequest::GitOpsConfigSet { config, seed } => {
                if *seed && self.state.gitops_config.is_some() {
                    return Some(CouncilResponse::Refused {
                        reason: "the cluster already has a GitOps configuration".into(),
                    });
                }
                self.state.gitops_config = config.as_deref().cloned();
            }
            RaftRequest::Acme(change) => {
                if let Err(refusal) = self.state.acme.apply(change) {
                    return Some(CouncilResponse::Refused {
                        reason: refusal.to_string(),
                    });
                }
            }
            RaftRequest::Move(change) => {
                if let Some(refusal) = self.apply_move(change) {
                    return Some(refusal);
                }
            }
            RaftRequest::Rehearsal(record) => {
                if let Err(reason) = self.apply_rehearsal(record) {
                    return Some(CouncilResponse::Refused { reason });
                }
            }
            RaftRequest::Standby(change) => {
                let admission = crate::standby::StandbyAdmission::of(&self.state, change);
                match self.state.standbys.apply(change, &admission) {
                    // A cut of a volume made again in place: the record
                    // keeps the note, and the standby hears the refusal.
                    Err(refusal) | Ok(crate::standby::StandbyApplied::HeldBack(refusal)) => {
                        return Some(CouncilResponse::Refused {
                            reason: refusal.to_string(),
                        });
                    }
                    Ok(_) => {}
                }
            }
            RaftRequest::Failover(change) => {
                if let Some(refusal) = self.apply_failover(change) {
                    return Some(refusal);
                }
            }
            RaftRequest::Address(change) => {
                if let Err(refusal) = self.state.addresses.apply(change) {
                    return Some(CouncilResponse::Refused {
                        reason: refusal.to_string(),
                    });
                }
                // A removal forgets ownership, as a manual delete does.
                if let crate::address::AddressChange::Remove { name } = change.as_ref() {
                    self.state.gitops_owned.addresses.remove(name.as_str());
                }
            }
            RaftRequest::TestLeaseAppDelete { lease_id, app_id } => {
                if !self
                    .state
                    .test_leases
                    .get(lease_id)
                    .is_some_and(|lease| lease.namespace == app_id.namespace)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "app is not in this lease's namespace".into(),
                    });
                }
                if let Some(refused) = self.remove_app(app_id) {
                    return Some(refused);
                }
            }
            RaftRequest::TestLeaseNamespaceDelete { lease_id, name } => {
                if !self
                    .state
                    .test_leases
                    .get(lease_id)
                    .is_some_and(|lease| &lease.namespace == name)
                {
                    return Some(CouncilResponse::Refused {
                        reason: "namespace does not belong to this lease".into(),
                    });
                }
                self.state.namespaces.remove(name);
                self.state.gitops_owned.namespaces.remove(name);
            }
        }
        None
    }

    /// Apply a Lettuce write and record what GitOps owns, in one entry (#693).
    ///
    /// Refused when the entry wasn't proposed in the term the sync read its
    /// snapshot in (finding 7), when the change isn't a declarative spec or
    /// delete, and when it deletes a resource GitOps didn't write (D9).
    fn apply_gitops_write(
        &mut self,
        term: u64,
        change: &RaftRequest,
        position: ApplyEntryPosition,
    ) -> Option<CouncilResponse> {
        let entry_term = position.current_log_id.map(|id| id.leader_id.get_term());
        if entry_term != Some(term) {
            return Some(CouncilResponse::Refused {
                reason: format!(
                    "the GitOps sync read desired state in term {term} but wrote in term \
                     {}; leadership changed, so the sync is abandoned",
                    entry_term.map_or_else(|| "unknown".to_string(), |t| t.to_string())
                ),
            });
        }
        // A controller claims an app with its own token (#1125). Git has no
        // token to claim with, so an `owner` in the repository is refused.
        if let RaftRequest::AppSpec { app_id, spec } = change
            && spec.owner.is_some()
        {
            return Some(CouncilResponse::Refused {
                reason: format!(
                    "app {app_id} declares an owner; a controller claims its apps with its own \
                     token, so git can't declare one"
                ),
            });
        }
        let owned = &self.state.gitops_owned;
        let unowned = match change {
            RaftRequest::AppSpec { .. }
            | RaftRequest::NamespaceSpec { .. }
            | RaftRequest::PermissionSpec { .. }
            | RaftRequest::PolicySpec { .. } => None,
            RaftRequest::AppDelete { app_id } => {
                (!owned.apps.contains(app_id)).then(|| format!("app {app_id}"))
            }
            RaftRequest::NamespaceDelete { name } => {
                (!owned.namespaces.contains(name)).then(|| format!("namespace {name}"))
            }
            RaftRequest::PermissionDelete { name } => {
                (!owned.permissions.contains(name)).then(|| format!("permission {name}"))
            }
            RaftRequest::PolicyDelete { name } => {
                (!owned.policies.contains(name)).then(|| format!("policy {name}"))
            }
            RaftRequest::Address(address) => match address.as_ref() {
                crate::address::AddressChange::Declare { .. } => None,
                crate::address::AddressChange::Remove { name } => {
                    (!owned.addresses.contains(name.as_str())).then(|| format!("address {name}"))
                }
                // Grants, releases and moves are the leader's and the
                // holder's, never a repository's.
                _ => {
                    return Some(CouncilResponse::Refused {
                        reason: "a GitOps write declares or removes an address, nothing else"
                            .into(),
                    });
                }
            },
            _ => {
                return Some(CouncilResponse::Refused {
                    reason: "a GitOps write carries only app, namespace, permission, policy \
                             and address changes"
                        .into(),
                });
            }
        };
        if let Some(resource) = unowned {
            return Some(CouncilResponse::Refused {
                reason: format!("GitOps didn't write {resource}, so it won't delete it"),
            });
        }
        let response = self.apply_request_at(change, position);
        if matches!(response, Some(CouncilResponse::Refused { .. })) {
            return response;
        }
        // Deletes forget ownership in their own handlers, as a manual
        // delete does; a spec is GitOps-owned from this write on.
        let owned = &mut self.state.gitops_owned;
        match change {
            RaftRequest::AppSpec { app_id, .. } => {
                owned.apps.insert(app_id.clone());
            }
            RaftRequest::NamespaceSpec { name, .. } => {
                owned.namespaces.insert(name.clone());
            }
            RaftRequest::PermissionSpec { name, .. } => {
                owned.permissions.insert(name.clone());
            }
            RaftRequest::PolicySpec { name, .. } => {
                owned.policies.insert(name.clone());
            }
            RaftRequest::Address(address) => {
                if let crate::address::AddressChange::Declare { name, .. } = address.as_ref() {
                    owned.addresses.insert(name.to_string());
                }
            }
            _ => {}
        }
        response
    }

    /// Each app's current revision, read before a proposal entry borrows
    /// the proposals and leases mutably.
    fn revisions_of<'a>(
        &self,
        apps: impl Iterator<Item = &'a crate::meat::types::AppId>,
    ) -> std::collections::HashMap<crate::meat::types::AppId, String> {
        apps.map(|app| {
            (
                app.clone(),
                crate::proposal::revision::current_revision(&self.state, app),
            )
        })
        .collect()
    }

    /// `ProposalApply`: check, then write every `after` on a staged copy
    /// and keep it only if every write landed (#1682).
    fn apply_proposal(
        &mut self,
        id: crate::proposal::ProposalId,
        approval: &crate::proposal::Approval,
        refusal: &Option<crate::proposal::FailedReason>,
        position: ApplyEntryPosition,
        now_unix_ms: u64,
    ) -> crate::proposal::ProposalOutcome {
        let log_index = position.current_log_id.map_or(0, |log_id| log_id.index);
        use crate::proposal::{ApplyBlock, FailedReason, ProposalOutcome};
        let apps: Vec<_> = self
            .state
            .proposals
            .get(id)
            .map(|proposal| proposal.apps().cloned().collect())
            .unwrap_or_default();
        let revisions = self.revisions_of(apps.iter());
        let checked = self
            .state
            .proposals
            .check_apply(
                id,
                approval,
                &self.state.agent_leases,
                |app| revisions.get(app).cloned().unwrap_or_default(),
                now_unix_ms,
            )
            .map(|proposal| {
                proposal
                    .changes
                    .iter()
                    .map(|change| (change.app.clone(), change.after.clone()))
                    .collect::<Vec<_>>()
            });
        let failed = |inner: &mut Self, why: FailedReason| {
            let state = &mut inner.state;
            match state.proposals.mark_failed(
                &mut state.agent_leases,
                id,
                approval.clone(),
                why,
                now_unix_ms,
            ) {
                Some(proposal) => ProposalOutcome::Failed {
                    proposal: Box::new(proposal),
                },
                None => ProposalOutcome::Refused {
                    refusal: crate::proposal::ProposalRefusal::NotFound { id },
                },
            }
        };
        let targets = match checked {
            Err(ApplyBlock::Refuse(refusal)) => return ProposalOutcome::Refused { refusal },
            Err(ApplyBlock::Fail(why)) => return failed(self, why),
            Ok(targets) => targets,
        };
        // The blast radius again, from this state: an approver was shown
        // the one computed when it was made, and approves only that much
        // (#1682). Every node computes the same answer from the same state.
        let grew = self.state.proposals.get(id).and_then(|proposal| {
            crate::proposal::build::blast_radius_growth(&self.state, proposal)
        });
        if let Some(what) = grew {
            return failed(self, FailedReason::BlastRadiusGrew { what });
        }
        if let Some(why) = refusal {
            return failed(self, why.clone());
        }
        if let Err(reason) = self.write_revisions(&targets, position) {
            return failed(self, FailedReason::Refused { reason });
        }
        let state = &mut self.state;
        match state.proposals.mark_applied(
            &mut state.agent_leases,
            id,
            approval.clone(),
            log_index,
            now_unix_ms,
        ) {
            Some(proposal) => ProposalOutcome::Applied {
                proposal: Box::new(proposal),
            },
            None => ProposalOutcome::Refused {
                refusal: crate::proposal::ProposalRefusal::NotFound { id },
            },
        }
    }

    /// `ProposalUndo`: a person puts every touched app back to `before`,
    /// all or nothing (#1682).
    fn undo_proposal(
        &mut self,
        id: crate::proposal::ProposalId,
        by: &crate::proposal::Principal,
        position: ApplyEntryPosition,
        now_unix_ms: u64,
    ) -> crate::proposal::ProposalOutcome {
        use crate::proposal::{Approval, ProposalOutcome, ProposalRefusal};
        let apps: Vec<_> = self
            .state
            .proposals
            .get(id)
            .map(|proposal| proposal.apps().cloned().collect())
            .unwrap_or_default();
        let revisions = self.revisions_of(apps.iter());
        let targets = match self.state.proposals.check_undo(
            id,
            by,
            &self.state.agent_leases,
            |app| revisions.get(app).cloned().unwrap_or_default(),
            now_unix_ms,
        ) {
            Ok(proposal) => proposal
                .changes
                .iter()
                .map(|change| (change.app.clone(), change.after_undo()))
                .collect::<Vec<_>>(),
            Err(refusal) => return ProposalOutcome::Refused { refusal },
        };
        if let Err(reason) = self.write_revisions(&targets, position) {
            return ProposalOutcome::Refused {
                refusal: ProposalRefusal::Invalid { reason },
            };
        }
        match self
            .state
            .proposals
            .mark_undone(id, Approval::Human(by.clone()), now_unix_ms, None)
        {
            Some(proposal) => ProposalOutcome::Undone {
                proposal: Box::new(proposal),
            },
            None => ProposalOutcome::Refused {
                refusal: ProposalRefusal::NotFound { id },
            },
        }
    }

    /// Bring every app in `targets` to its revision, through the same code
    /// as `AppSpec`, `AppStop` and `AppDelete`, on a staged copy: either
    /// every write lands and each app ends at exactly the revision given,
    /// or nothing changes and the first refusal is returned.
    fn write_revisions(
        &mut self,
        targets: &[(crate::meat::types::AppId, crate::proposal::AppRevision)],
        position: ApplyEntryPosition,
    ) -> Result<(), String> {
        let mut staged = StateMachineInner {
            state: self.state.clone(),
            exact_app_writes: true,
            ..Default::default()
        };
        for (app, target) in targets {
            staged.write_revision(app, target, position)?;
            let reached = crate::proposal::revision::current_revision(&staged.state, app);
            if reached != target.revision {
                return Err(format!(
                    "{app} would end at a different revision than the proposal showed"
                ));
            }
        }
        self.state = staged.state;
        Ok(())
    }

    fn write_revision(
        &mut self,
        app: &crate::meat::types::AppId,
        target: &crate::proposal::AppRevision,
        position: ApplyEntryPosition,
    ) -> Result<(), String> {
        let refused = |response: Option<CouncilResponse>| match response {
            Some(CouncilResponse::Refused { reason }) => Err(reason),
            _ => Ok(()),
        };
        let Some(spec) = target.spec.as_deref() else {
            if target.exists() {
                return Err(format!(
                    "proposal for {app} has been compacted; its spec is gone"
                ));
            }
            if self.state.apps.contains_key(app) {
                refused(self.apply_request_at(
                    &RaftRequest::AppDelete {
                        app_id: app.clone(),
                    },
                    position,
                ))?;
            }
            return Ok(());
        };
        if self.state.apps.get(app) != Some(spec) {
            refused(self.apply_request_at(
                &RaftRequest::AppSpec {
                    app_id: app.clone(),
                    spec: Box::new(spec.clone()),
                },
                position,
            ))?;
        }
        if target.stopped {
            if !self.state.stopped_apps.contains(app) {
                refused(self.apply_request_at(
                    &RaftRequest::AppStop {
                        app_id: app.clone(),
                    },
                    position,
                ))?;
            }
        } else {
            // Applying an app is how it starts again after `relish stop`.
            self.state.stopped_apps.remove(app);
        }
        Ok(())
    }

    /// Why an app write must not apply over the app's stored owner (#1125).
    fn owner_conflict(
        &self,
        app_id: &crate::meat::types::AppId,
        spec: &crate::config::app::AppSpec,
    ) -> Option<String> {
        crate::council::owner::stored_owner_conflict(
            app_id,
            self.state
                .apps
                .get(app_id)
                .and_then(|stored| stored.owner.as_deref()),
            spec.owner.as_deref(),
        )
    }

    /// `Rehearsal`: record a recovery rehearsal's start or end (#632). It
    /// starts under a live test lease whose namespace it names, for an app
    /// the council holds; the record's own rules ([`crate::rehearsal`])
    /// decide the rest.
    fn apply_rehearsal(
        &mut self,
        record: &crate::rehearsal::RehearsalRecord,
    ) -> Result<(), String> {
        let app = record.app_id();
        let known = self.state.rehearsals.get(&app, &record.id).is_some();
        if !known {
            if !self.state.apps.contains_key(&app) {
                return Err(format!("app {app} doesn't exist"));
            }
            let leased = self
                .state
                .test_leases
                .get(&record.lease_id)
                .is_some_and(|lease| {
                    lease.namespace == record.scratch_namespace
                        && lease.state == crate::testkit::lease::TestLeaseState::Active
                });
            if !leased {
                return Err(format!(
                    "rehearsal {} names no live test lease for {}",
                    record.id, record.scratch_namespace
                ));
            }
            // One at a time per app: a second copy would double the load on
            // the same archives for nothing. One whose lease is gone was
            // abandoned and doesn't count.
            let leases = &self.state.test_leases;
            if let Some(other) = self
                .state
                .rehearsals
                .by_app
                .get(&app.to_string())
                .into_iter()
                .flatten()
                .find(|other| {
                    other.outcome == crate::rehearsal::Outcome::Running
                        && leases.contains_key(&other.lease_id)
                })
            {
                return Err(format!(
                    "app {app} is already being rehearsed (rehearsal {}); wait for it to end",
                    other.id
                ));
            }
        }
        self.state.rehearsals.record(record.clone())
    }

    /// Whether a live test lease owns `namespace`.
    fn namespace_is_leased(&self, namespace: &str) -> bool {
        self.state
            .test_leases
            .values()
            .any(|lease| lease.namespace == namespace)
    }

    /// Remove an app and everything desired state keeps for it, unless an
    /// outstanding job deployment owns it.
    fn remove_app(&mut self, app_id: &crate::meat::types::AppId) -> Option<CouncilResponse> {
        if self
            .state
            .task_arrays
            .deployment_owner(&app_id.name, &app_id.namespace)
            .is_some()
        {
            return Some(CouncilResponse::Refused {
                reason: "an outstanding job operation owns this app".into(),
            });
        }
        self.state.apps.remove(app_id);
        self.state.declared_apps.remove(app_id);
        self.state.stopped_apps.remove(app_id);
        self.state.rehearsals.forget(app_id);
        self.state.volume_holds.retain(|(held, _)| held != app_id);
        self.state.rollouts.remove(app_id);
        self.state.scheduling.remove(app_id);
        self.state.last_placed_nodes.remove(app_id);
        self.state.quota_blocked.remove(app_id);
        self.state.unschedulable.remove(app_id);
        self.state.gitops_owned.apps.remove(app_id);
        // Its standby goes with it (#2114); the generation counter doesn't,
        // so a re-created app's standby never takes a cut reported for this
        // one.
        self.state.standbys.forget(app_id);
        // So do the replicas forced drains hold stopped (review of #3227):
        // an app applied again under this name is a new app, and would
        // otherwise run that many short until an uncordon.
        for record in self.state.drains.values_mut() {
            record.forced_stops.retain(|stop| &stop.app != app_id);
        }
        // Its moves go too, a failover's included (re-check of #3292): their
        // orders would otherwise outlive the app, and a node that a new app
        // of the same name lands on would make the old app's copy its
        // volume. The replicas' epochs stay, so they're never used again.
        self.state
            .moves
            .records
            .retain(|_, record| &record.replica.app != app_id);
        // A deleted app leaves no baseline for an override to sit
        // above; drop it so a re-created app of the same name starts
        // from its own spec, not a ghost override (DEP8).
        let key = app_id.to_string();
        self.state.autoscale_overrides.retain(|(k, _)| k != &key);
        let prefix = format!("{app_id}/");
        self.state
            .security_state
            .secret_seals
            .retain(|key, _| !key.starts_with(&prefix));
        None
    }

    fn apply_app_spec(
        &mut self,
        app_id: &crate::meat::types::AppId,
        spec: &crate::config::app::AppSpec,
    ) {
        // A write without a restart stamp keeps the stored one (#1682): a
        // file never carries it, and applying the same file after a
        // restart mustn't restart every instance again. A proposal writes
        // exactly what it showed, so cancelling a restart's rollout can put
        // the unstamped spec back.
        let carried;
        let stored_stamp = self.state.apps.get(app_id).and_then(|old| old.restarted_at);
        let spec = match (spec.restarted_at, stored_stamp) {
            (None, Some(at)) if !self.exact_app_writes => {
                carried = crate::config::app::AppSpec {
                    restarted_at: Some(at),
                    ..spec.clone()
                };
                &carried
            }
            _ => spec,
        };
        // A spec without `[standby]` has none (#2114): forget the record in
        // the same entry, so no report for it lands in the meantime.
        if spec.standby.is_none() {
            self.state.standbys.forget(app_id);
        }
        // A redeploy that changes the replica baseline invalidates any
        // autoscale override: the operator has re-declared the desired count.
        let baseline_changed = self
            .state
            .apps
            .get(app_id)
            .is_some_and(|old| old.replicas != spec.replicas);
        let key = app_id.to_string();
        if baseline_changed {
            self.state.autoscale_overrides.retain(|(k, _)| k != &key);
        }
        // An override lives inside the `[autoscale]` bounds. Removing the
        // block leaves nothing that could ever move it again, so it goes;
        // narrowing the bounds clamps it (#701).
        match &spec.autoscale {
            None => self.state.autoscale_overrides.retain(|(k, _)| k != &key),
            Some(autoscale) => {
                for (_, replicas) in self
                    .state
                    .autoscale_overrides
                    .iter_mut()
                    .filter(|(k, _)| k == &key)
                {
                    *replicas = clamp_to_bounds(*replicas, autoscale);
                }
            }
        }
        // A different spec is the operator's answer to a failed rollout
        // (#692, D11-B). The same spec again, a GitOps re-sync say, isn't:
        // it would only fail the same way. "Different" means any change,
        // a scale change included (#929): the version's fingerprint sets
        // replicas aside, but an operator who changed the spec expects a
        // new rollout, not the old failure.
        // Claiming or releasing an app isn't a new version (#1125).
        let identical = self.state.apps.get(app_id).is_some_and(|old| {
            crate::council::owner::without_owner(old) == crate::council::owner::without_owner(spec)
        });
        // A claimed app is the controller's, not GitOps': GitOps stops
        // pruning it even if git stops declaring it.
        if spec.owner.is_some() {
            self.state.gitops_owned.apps.remove(app_id);
        }
        self.state.apps.insert(app_id.clone(), spec.clone());
        // A scale-down gives up the homes of replicas that aren't running,
        // and this may be the only entry that says so (#3488).
        crate::cluster::orchestrate::record_homes(&mut self.state, app_id);
        // A new spec without a declared one beside it (a rollback, say)
        // is its own declaration. The same spec again, a GitOps adoption,
        // keeps the declared spec it was filled from (#1118).
        if !identical {
            self.state.declared_apps.remove(app_id);
        }
        if !identical && let Some(rollouts) = self.state.rollouts.get_mut(app_id) {
            rollouts.failed = None;
        }
        // Applying an app is how it starts again after `relish stop`.
        self.state.stopped_apps.remove(app_id);
        // Applying a spec is when encrypted values were re-sealed.
        self.record_secret_seals(app_id, spec);
    }

    /// The scope whose key seals `app_id`'s secrets: its namespace's key
    /// when one exists, the cluster-wide key otherwise — mirroring the
    /// agent's decrypt order (namespace first, then cluster-wide).
    fn effective_secret_scope(&self, app_id: &crate::meat::types::AppId) -> AgeKeyScope {
        let ns_scope = AgeKeyScope::Namespace(app_id.namespace.clone());
        let has_ns_key = self
            .state
            .security_state
            .age_keypairs
            .iter()
            .any(|kp| kp.scope == ns_scope);
        if has_ns_key {
            ns_scope
        } else {
            AgeKeyScope::ClusterWide
        }
    }

    /// Whether `resealed` may ride on this rotation (F05 I4): only a
    /// namespace's first key re-seals, only its own apps' values, and only
    /// values still exactly as the leader read them. An apply that landed
    /// in between makes the whole entry stale; the leader tries again.
    fn check_reseal(
        &self,
        scope: &AgeKeyScope,
        first_key: bool,
        resealed: &[crate::sesame::types::ResealedSecret],
    ) -> Result<(), String> {
        let AgeKeyScope::Namespace(namespace) = scope else {
            return Err("only a namespace's first secret key re-seals stored values".to_string());
        };
        if !first_key {
            return Err(format!(
                "namespace {namespace} already has a secret key; only its first key re-seals \
                 stored values"
            ));
        }
        for entry in resealed {
            let name = format!("{}/{}", entry.app_id, entry.env_key);
            if entry.app_id.namespace != *namespace {
                return Err(format!(
                    "cannot re-seal {name} under namespace {namespace}'s key: \
                     it belongs to another namespace"
                ));
            }
            if !crate::sesame::secret::is_encrypted(&entry.sealed) {
                return Err(format!("re-sealed value for {name} is not ENC[AGE:...]"));
            }
            let current = self
                .state
                .apps
                .get(&entry.app_id)
                .and_then(|spec| spec.env.get(&entry.env_key));
            let unchanged = current.is_some_and(|value| {
                value.is_encrypted() && value.as_str() == entry.previous.as_str()
            });
            if !unchanged {
                return Err(format!(
                    "stale re-seal: {name} changed after the leader read it"
                ));
            }
        }
        Ok(())
    }

    /// Switch `namespace` to its first key: write the re-sealed values and
    /// record every app's seals under the namespace scope, which is now
    /// its effective one (F05 I4).
    fn adopt_namespace_key(
        &mut self,
        namespace: &str,
        resealed: &[crate::sesame::types::ResealedSecret],
    ) {
        for entry in resealed {
            if let Some(spec) = self.state.apps.get_mut(&entry.app_id) {
                spec.env.insert(
                    entry.env_key.clone(),
                    crate::config::EnvValue::Encrypted(entry.sealed.clone()),
                );
            }
        }
        let in_namespace: Vec<(crate::meat::types::AppId, crate::config::app::AppSpec)> = self
            .state
            .apps
            .iter()
            .filter(|(app_id, _)| app_id.namespace == namespace)
            .map(|(app_id, spec)| (app_id.clone(), spec.clone()))
            .collect();
        for (app_id, spec) in &in_namespace {
            self.record_secret_seals(app_id, spec);
        }
    }

    /// Record the sealing generation for each of `spec`'s encrypted env
    /// values, replacing any previous records for the app (PKI8).
    fn record_secret_seals(
        &mut self,
        app_id: &crate::meat::types::AppId,
        spec: &crate::config::app::AppSpec,
    ) {
        let prefix = format!("{app_id}/");
        self.state
            .security_state
            .secret_seals
            .retain(|key, _| !key.starts_with(&prefix));

        let scope = self.effective_secret_scope(app_id);
        // No key material for the scope means nothing could have sealed
        // the values; record nothing (they'll block finalise as unknown).
        let Some(generation) = self
            .state
            .security_state
            .active_age_keypair(&scope)
            .map(|kp| kp.generation)
        else {
            return;
        };

        let encrypted_keys: Vec<String> = spec
            .env
            .iter()
            .filter(|(_, value)| value.is_encrypted())
            .map(|(key, _)| format!("{app_id}/{key}"))
            .collect();
        for key in encrypted_keys {
            self.state.security_state.secret_seals.insert(
                key,
                crate::sesame::types::SecretSeal {
                    scope: scope.clone(),
                    generation,
                },
            );
        }
    }

    /// Every stored secret in `scope` still sealed under a generation
    /// older than `newest`, including secrets with no recorded seal.
    /// Sorted, as
    /// `namespace/app/ENV_KEY` names, for deterministic error messages.
    fn stale_sealed_secrets(&self, scope: &AgeKeyScope, newest: u64) -> Vec<String> {
        let mut stale = Vec::new();
        for (app_id, spec) in &self.state.apps {
            for (env_key, value) in &spec.env {
                if !value.is_encrypted() {
                    continue;
                }
                let seal_key = format!("{app_id}/{env_key}");
                match self.state.security_state.secret_seals.get(&seal_key) {
                    Some(seal) => {
                        if &seal.scope == scope && seal.generation < newest {
                            stale.push(seal_key);
                        }
                    }
                    None => {
                        // Unknown generation: attribute it to the app's
                        // effective scope and treat it as needing
                        // re-encryption.
                        if &self.effective_secret_scope(app_id) == scope {
                            stale.push(seal_key);
                        }
                    }
                }
            }
        }
        stale.sort();
        stale
    }
}

// ---------------------------------------------------------------------------
// CouncilStateMachine
// ---------------------------------------------------------------------------

/// Raft state machine that applies entries to `DesiredState`.
///
/// Shared via `Arc<RwLock<_>>` so the snapshot builder can take a
/// read lock while the Raft core continues applying.
#[derive(Debug, Clone)]
pub struct CouncilStateMachine {
    inner: Arc<RwLock<StateMachineInner>>,
    gitops_triggers: Arc<tokio::sync::watch::Sender<(u64, u64)>>,
    api_tokens: Arc<tokio::sync::watch::Sender<Vec<crate::sesame::types::ApiToken>>>,
    acme: Arc<tokio::sync::watch::Sender<Arc<crate::wrapper::acme::AcmeState>>>,
    /// How many requests that write app specs this replica has applied.
    app_specs: Arc<tokio::sync::watch::Sender<u64>>,
    /// The durable snapshot store, open while any handle holds it; `None`
    /// for an in-memory state machine.
    snapshot_store: Option<SnapshotStoreHandle>,
    /// Test hook: how many times [`Self::desired_state`] copied the whole
    /// state (#2436).
    #[cfg(test)]
    full_clones: Arc<std::sync::atomic::AtomicUsize>,
}

impl Default for CouncilStateMachine {
    fn default() -> Self {
        Self::around(StateMachineInner::default())
    }
}

impl CouncilStateMachine {
    /// Wrap `inner`, with each watch starting from what it holds.
    fn around(inner: StateMachineInner) -> Self {
        Self {
            gitops_triggers: Self::trigger_sender(&inner.state),
            api_tokens: Arc::new(
                tokio::sync::watch::channel(inner.state.security_state.api_tokens.clone()).0,
            ),
            acme: Arc::new(tokio::sync::watch::channel(inner.state.acme.to_arc()).0),
            app_specs: Arc::new(tokio::sync::watch::channel(0).0),
            inner: Arc::new(RwLock::new(inner)),
            snapshot_store: None,
            #[cfg(test)]
            full_clones: Arc::default(),
        }
    }

    /// Test hook: how many times [`Self::desired_state`] has copied the
    /// whole state.
    #[cfg(test)]
    pub(crate) fn full_clones(&self) -> usize {
        self.full_clones.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Observe the applied API tokens. A receiver sees a change as soon as an
    /// entry or a snapshot changes them, so a node's API can take a new token
    /// at once rather than at its next timed refresh.
    pub fn api_token_updates(
        &self,
    ) -> tokio::sync::watch::Receiver<Vec<crate::sesame::types::ApiToken>> {
        self.api_tokens.subscribe()
    }

    /// Compare once per applied batch, and copy only when they changed: a
    /// cluster has tens of tokens, so this costs nothing next to the batch.
    fn publish_api_tokens(&self, state: &DesiredState) {
        let tokens = &state.security_state.api_tokens;
        self.api_tokens.send_if_modified(|current| {
            if current == tokens {
                false
            } else {
                current.clone_from(tokens);
                true
            }
        });
    }

    /// Observe the applied ACME state (#1667): challenges every node answers
    /// on port 80 and certificates every node serves. A receiver sees each
    /// change as soon as an entry or a snapshot applies it, so a challenge
    /// the leader just committed is answerable without waiting for a timer.
    pub fn acme_updates(
        &self,
    ) -> tokio::sync::watch::Receiver<Arc<crate::wrapper::acme::AcmeState>> {
        self.acme.subscribe()
    }

    /// Watch for applied app specs: the number changes with each one. It's
    /// a count, not a copy of the specs, because holding a copy would make
    /// every later write copy them all.
    pub fn app_spec_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.app_specs.subscribe()
    }

    /// Hand receivers the applied ACME state when it's a different
    /// allocation from the one they hold. Copy-on-write means an entry that
    /// didn't touch it leaves the pointer alone, so this costs a compare.
    fn publish_acme(&self, state: &DesiredState) {
        let applied = state.acme.to_arc();
        self.acme.send_if_modified(|current| {
            if Arc::ptr_eq(current, &applied) {
                false
            } else {
                *current = applied;
                true
            }
        });
    }

    /// Hand receivers the leader's ACME state, on a node with no Raft seat
    /// whose own replica applies none (#2751). Compared by value: each
    /// view is a fresh copy.
    pub fn publish_leader_acme(&self, acme: Arc<crate::wrapper::acme::AcmeState>) {
        self.acme.send_if_modified(|current| {
            if **current == *acme {
                false
            } else {
                *current = acme;
                true
            }
        });
    }

    fn trigger_sender(state: &DesiredState) -> Arc<tokio::sync::watch::Sender<(u64, u64)>> {
        let generations = state.gitops_sync_state.as_ref().map_or((0, 0), |sync| {
            (sync.requested_generation, sync.completed_generation)
        });
        Arc::new(tokio::sync::watch::channel(generations).0)
    }

    /// Observe committed requested and completed GitOps trigger generations.
    pub fn gitops_trigger_updates(&self) -> tokio::sync::watch::Receiver<(u64, u64)> {
        self.gitops_triggers.subscribe()
    }

    fn publish_gitops_triggers(&self, state: &DesiredState) {
        let generations = state.gitops_sync_state.as_ref().map_or((0, 0), |sync| {
            (sync.requested_generation, sync.completed_generation)
        });
        self.gitops_triggers.send_if_modified(|current| {
            if *current == generations {
                false
            } else {
                *current = generations;
                true
            }
        });
    }

    /// Create a new empty in-memory state machine (tests).
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a state machine backed by `db`, loading any persisted snapshot.
    ///
    /// On restart the loaded snapshot restores the applied state up to its
    /// boundary; openraft then replays the durable log's post-snapshot tail.
    /// A snapshot that exists but fails its checksum, carries an unknown
    /// format version, or won't decode is a hard error, never an empty state.
    // `SnapshotStoreError` is large but dictated by the redb/openraft errors
    // it wraps; boxing it here buys nothing.
    /// Whether a committed snapshot blob is present in `db`.
    ///
    /// [`with_store`](Self::with_store) loads an EMPTY `DesiredState` when no
    /// snapshot blob exists — the normal state of a young/low-churn cluster
    /// that has not yet crossed `snapshot_threshold`. Disaster recovery must
    /// distinguish "no snapshot yet" from a genuine one so it refuses to
    /// re-bootstrap an empty cluster instead of silently discarding all
    /// desired and security state.
    #[allow(clippy::result_large_err)]
    pub fn snapshot_present(db: &Database) -> Result<bool, SnapshotStoreError> {
        let rtx = db.begin_read()?;
        let table = match rtx.open_table(SNAPSHOT) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        Ok(table.get(SNAP_DATA_KEY)?.is_some())
    }

    #[allow(clippy::result_large_err)]
    pub fn with_store(db: Arc<Database>) -> Result<Self, SnapshotStoreError> {
        // Only a genuinely empty store needs a write before validation.
        let table_exists = {
            let rtx = db.begin_read()?;
            match rtx.open_table(SNAPSHOT) {
                Ok(_) => true,
                Err(redb::TableError::TableDoesNotExist(_)) => false,
                Err(error) => return Err(error.into()),
            }
        };
        if !table_exists {
            let wtx = db.begin_write()?;
            {
                wtx.open_table(SNAPSHOT)?;
            }
            wtx.commit()?;
        }

        let mut inner = StateMachineInner::default();
        {
            let rtx = db.begin_read()?;
            let t = rtx.open_table(SNAPSHOT)?;
            if let Some(data) = t.get(SNAP_DATA_KEY)? {
                let bytes = data.value().to_vec();
                match read_snapshot_version(&t)? {
                    None => {
                        return Err(SnapshotStoreError::UnsupportedVersion {
                            found: 0,
                            supported: SNAPSHOT_FORMAT_VERSION,
                        });
                    }
                    Some(SNAPSHOT_FORMAT_VERSION) => verify_snapshot_checksum(&t, &bytes)?,
                    Some(found) => {
                        return Err(SnapshotStoreError::UnsupportedVersion {
                            found,
                            supported: SNAPSHOT_FORMAT_VERSION,
                        });
                    }
                }
                // A snapshot blob that EXISTS but won't decode is corruption,
                // not absence. Fail closed (CP3): after log compaction the
                // entries this snapshot covers are gone, so silently booting an
                // empty state here would destroy the cluster's desired and
                // security state (app specs, CA material, tokens). Refuse to
                // start so an operator can restore from backup instead.
                inner.state = serde_json::from_slice::<DesiredState>(&bytes)?;
                inner.snapshot_data = Some(Arc::new(bytes));
                inner.snapshot_last_log_id = inner.state.last_applied_log;
                inner.snapshot_membership = inner.state.last_membership.clone();
            }
            if let Some(idx) = t.get(SNAP_INDEX_KEY)?
                && let Ok(le) = <[u8; 8]>::try_from(idx.value())
            {
                inner.snapshot_index = u64::from_le_bytes(le);
            }
            inner.snapshot_id = snapshot_id_for(inner.snapshot_last_log_id, inner.snapshot_index);
        }
        let store = SnapshotStoreHandle {
            db,
            closed: Arc::default(),
        };
        inner.snapshot_writer = Some(store.writer());
        let mut machine = Self::around(inner);
        machine.snapshot_store = Some(store);
        Ok(machine)
    }

    /// Build an in-memory state machine seeded with a restored `DesiredState`
    /// for disaster recovery (12b.2 D21/CP12).
    ///
    /// The restored state comes from an external backup (or a survivor's own
    /// durable snapshot). Its `last_applied_log` and `last_membership` are
    /// cleared so the fresh single-voter Raft that wraps this state machine
    /// starts a clean log rather than inheriting the dead cluster's term line.
    /// The recovery epoch is bumped so post-recovery state is distinguishable
    /// from anything issued before the loss.
    pub fn from_recovered_state(mut state: DesiredState) -> Self {
        // A recovered node re-bootstraps its own Raft: the old log id and
        // membership belong to the cluster that died, so we drop them and let
        // `initialize` establish a fresh term line and voter set.
        state.enter_recovery_epoch(0);

        Self::around(StateMachineInner {
            state,
            ..StateMachineInner::default()
        })
    }

    /// Offline disaster recovery (12b.2 D21/CP12): stamp a restored
    /// `DesiredState` into the durable snapshot store at `snapshot_db`. The
    /// caller has already entered the new recovery epoch
    /// ([`DesiredState::enter_recovery_epoch`]), which needs the recovering
    /// node's fence record as its floor (#694). The next node start loads
    /// this snapshot via [`CouncilStateMachine::with_store`] and
    /// re-bootstraps a fresh Raft.
    ///
    /// The write uses the same enveloped format (version + checksum) as a
    /// normal snapshot, so nothing downstream can tell a recovered snapshot
    /// from an ordinary one except by the bumped `recovery_epoch`.
    ///
    /// `snapshot_db` must hold no snapshot yet; a populated store is refused
    /// with an error rather than left unchanged.
    // `redb::Error` is large but dictated by the crate; boxing it buys nothing.
    #[allow(clippy::result_large_err)]
    pub fn persist_recovered_snapshot(
        snapshot_db: &Database,
        state: DesiredState,
    ) -> Result<(), redb::Error> {
        // Serialisation of a plain struct with only owned data is infallible in
        // practice; map any error into a redb error rather than panicking.
        // Counter 1 is only right in an empty store: `persist_snapshot`
        // skips a write that isn't newer than what's stored (#2049), so
        // against a populated store this would silently write nothing.
        // Recovery always stages a fresh store; refuse anything else.
        let populated = {
            let rtx = snapshot_db.begin_read()?;
            match rtx.open_table(SNAPSHOT) {
                Ok(table) => table.get(SNAP_INDEX_KEY)?.is_some(),
                Err(redb::TableError::TableDoesNotExist(_)) => false,
                Err(error) => return Err(error.into()),
            }
        };
        if populated {
            return Err(redb::Error::Io(std::io::Error::other(
                "a recovered snapshot needs an empty snapshot store",
            )));
        }
        let data = serde_json::to_vec(&state)
            .map_err(|e| redb::Error::Io(std::io::Error::other(e.to_string())))?;
        persist_snapshot(snapshot_db, &data, 1)
    }

    /// An offline recovery snapshot has no old log boundary or membership.
    /// Ordinary fresh joiners have no snapshot and must still await their seed.
    pub async fn recovered_bootstrap_pending(&self) -> bool {
        let guard = self.inner.read().await;
        guard.snapshot_data.is_some()
            && guard.state.recovery_epoch > 0
            && guard.state.last_applied_log.is_none()
            && guard
                .state
                .last_membership
                .membership()
                .nodes()
                .next()
                .is_none()
    }

    /// Whether a snapshot was loaded or taken, as opposed to the empty state
    /// of a store that never snapshotted.
    pub async fn holds_snapshot(&self) -> bool {
        self.inner.read().await.snapshot_data.is_some()
    }

    /// Read the current desired state.
    pub async fn desired_state(&self) -> DesiredState {
        #[cfg(test)]
        self.full_clones
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.read().await.state.clone()
    }

    /// Read part of the desired state under the lock, without cloning all of it.
    pub async fn read_desired<T>(&self, read: impl FnOnce(&DesiredState) -> T) -> T {
        read(&self.inner.read().await.state)
    }

    /// Log id the loaded snapshot covers up to, `None` when no snapshot is
    /// loaded. Only meaningful straight after `with_store`, before Raft
    /// applies new entries; `council::validate_purge_boundary` reads it at
    /// startup to check the snapshot still covers the purged log prefix.
    pub async fn snapshot_last_applied(&self) -> Option<LogId<u64>> {
        let guard = self.inner.read().await;
        if guard.snapshot_data.is_some() {
            guard.snapshot_last_log_id
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// RaftStateMachine
// ---------------------------------------------------------------------------

/// Whether `request` is one an operator, GitOps or a controller writes app
/// specs with, inside whatever fences it came in: the API and GitOps never
/// write a bare `AppSpec`. One missing here costs only time: the leader
/// takes its specs on its next tick. `JobApplyCommit` is left out on
/// purpose, because most of them carry only jobs, which the loop doesn't
/// place. Nothing the leader's own loop writes may be here, or the loop
/// would wake itself.
///
/// Unlike [`fenced_spec_write`], which says what a revision fence may carry,
/// this looks through every wrapper.
fn writes_app_specs(request: &RaftRequest) -> bool {
    match request {
        RaftRequest::AppSpec { .. }
        | RaftRequest::TestLeaseAppSpec { .. }
        | RaftRequest::ProposalApply { .. }
        | RaftRequest::ProposalUndo { .. } => true,
        RaftRequest::PolicyFenced { change, .. }
        | RaftRequest::LeaseFenced { change, .. }
        | RaftRequest::RevisionFenced { change, .. }
        | RaftRequest::GitOpsWrite { change, .. } => writes_app_specs(change),
        _ => false,
    }
}

/// Whether `response`, to a request that writes app specs, says it did. A
/// list of the ways to succeed, because there are many ways not to: refused,
/// or a policy, a lease or the spec itself moved on since it was checked.
fn spec_write_landed(response: Option<&CouncilResponse>) -> bool {
    use crate::proposal::ProposalOutcome;
    match response {
        None | Some(CouncilResponse::Ok | CouncilResponse::Applied { .. }) => true,
        Some(CouncilResponse::Proposal(outcome)) => matches!(
            outcome.as_ref(),
            ProposalOutcome::Applied { .. } | ProposalOutcome::Undone { .. }
        ),
        _ => false,
    }
}

impl RaftStateMachine<TypeConfig> for CouncilStateMachine {
    type SnapshotBuilder = MemSnapshotBuilder;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogId<u64>>, StoredMembership<u64, CouncilNodeInfo>), StorageError<u64>>
    {
        let guard = self.inner.read().await;
        Ok((
            guard.state.last_applied_log,
            guard.state.last_membership.clone(),
        ))
    }

    async fn apply<I>(&mut self, entries: I) -> Result<Vec<CouncilResponse>, StorageError<u64>>
    where
        I: IntoIterator<Item = openraft::Entry<TypeConfig>> + Send,
        I::IntoIter: Send,
    {
        let mut guard = self.inner.write().await;
        let mut responses = Vec::new();
        let mut app_specs = 0;

        for entry in entries {
            let log_id = entry.log_id;
            let position = ApplyEntryPosition {
                previous_log_id: guard.state.last_applied_log,
                current_log_id: Some(log_id),
            };
            guard.state.last_applied_log = Some(log_id);

            match entry.payload {
                EntryPayload::Blank => {
                    responses.push(CouncilResponse::Applied {
                        log_index: log_id.index,
                    });
                }
                EntryPayload::Normal(request) => {
                    let response = guard.apply_request_at(&request, position);
                    if writes_app_specs(&request) && spec_write_landed(response.as_ref()) {
                        app_specs += 1;
                    }
                    responses.push(response.unwrap_or(CouncilResponse::Applied {
                        log_index: log_id.index,
                    }));
                }
                EntryPayload::Membership(membership) => {
                    guard.state.last_membership = StoredMembership::new(Some(log_id), membership);
                    responses.push(CouncilResponse::Applied {
                        log_index: log_id.index,
                    });
                }
            }
        }
        self.publish_gitops_triggers(&guard.state);
        self.publish_api_tokens(&guard.state);
        self.publish_acme(&guard.state);
        if app_specs > 0 {
            self.app_specs.send_modify(|applied| *applied += app_specs);
        }
        Ok(responses)
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        MemSnapshotBuilder {
            inner: Arc::clone(&self.inner),
            #[cfg(test)]
            lock_free_while_encoding: None,
        }
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<Box<Cursor<Vec<u8>>>, StorageError<u64>> {
        Ok(Box::new(Cursor::new(Vec::new())))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMeta<u64, CouncilNodeInfo>,
        snapshot: Box<Cursor<Vec<u8>>>,
    ) -> Result<(), StorageError<u64>> {
        // Decoding the whole desired state is CPU work that grows with the
        // cluster: off the runtime, so the worker keeps serving heartbeats.
        let data = snapshot.into_inner();
        let (new_state, data) = tokio::task::spawn_blocking(move || {
            serde_json::from_slice::<DesiredState>(&data).map(|state| (state, data))
        })
        .await
        .map_err(|e| StorageError::from(StorageIOError::read_state_machine(&e)))?
        .map_err(|e| StorageError::from(StorageIOError::read_state_machine(&e)))?;

        let data = Arc::new(data);
        let (writer, index) = {
            let mut guard = self.inner.write().await;
            guard.state = new_state;
            guard.state.last_applied_log = meta.last_log_id;
            guard.state.last_membership = meta.last_membership.clone();
            self.publish_gitops_triggers(&guard.state);
            self.publish_api_tokens(&guard.state);
            self.publish_acme(&guard.state);
            guard.snapshot_index += 1;
            guard.snapshot_data = Some(Arc::clone(&data));
            guard.snapshot_last_log_id = meta.last_log_id;
            guard.snapshot_membership = meta.last_membership.clone();
            guard.snapshot_id = snapshot_id_for(meta.last_log_id, guard.snapshot_index);
            (guard.snapshot_writer.clone(), guard.snapshot_index)
        };

        // Persist the installed snapshot so it survives a restart too, off the
        // async runtime (M7): the lock is released before the fsync.
        if let Some(writer) = writer {
            persist_snapshot_blocking(writer, data, index).await?;
        }
        Ok(())
    }

    async fn get_current_snapshot(
        &mut self,
    ) -> Result<Option<Snapshot<TypeConfig>>, StorageError<u64>> {
        let guard = self.inner.read().await;
        match &guard.snapshot_data {
            Some(data) => {
                let meta = SnapshotMeta {
                    last_log_id: guard.snapshot_last_log_id,
                    last_membership: guard.snapshot_membership.clone(),
                    snapshot_id: guard.snapshot_id.clone(),
                };
                Ok(Some(Snapshot {
                    meta,
                    // openraft's snapshot type owns its bytes, so each
                    // send to a follower takes one copy of the kept ones.
                    snapshot: Box::new(Cursor::new(Vec::clone(data))),
                }))
            }
            None => Ok(None),
        }
    }
}

// ---------------------------------------------------------------------------
// MemSnapshotBuilder
// ---------------------------------------------------------------------------

/// Builds a snapshot from the current state machine state.
#[derive(Debug)]
pub struct MemSnapshotBuilder {
    inner: Arc<RwLock<StateMachineInner>>,
    /// Test hook: set to whether the state lock was free just before the
    /// encode started.
    #[cfg(test)]
    lock_free_while_encoding: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// What [`MemSnapshotBuilder::build_snapshot`] stored, and the store to
/// persist it to (`None` when there is nothing new to persist).
struct BuiltSnapshot {
    data: Arc<Vec<u8>>,
    snapshot_id: String,
    index: u64,
    writer: Option<SnapshotWriter>,
    last_log_id: Option<LogId<u64>>,
    last_membership: StoredMembership<u64, CouncilNodeInfo>,
}

impl RaftSnapshotBuilder<TypeConfig> for MemSnapshotBuilder {
    async fn build_snapshot(&mut self) -> Result<Snapshot<TypeConfig>, StorageError<u64>> {
        // Encoding the whole desired state is CPU work that grows with the
        // cluster: on a slow CPU it takes seconds. It runs on a blocking
        // thread, from a copy taken under a short read lock, and takes the
        // write lock only to store the result, so `apply`, and every council
        // write behind it, never waits for the encode.
        let inner = Arc::clone(&self.inner);
        #[cfg(test)]
        let lock_free_while_encoding = self.lock_free_while_encoding.clone();
        let built = tokio::task::spawn_blocking(move || {
            let state = inner.blocking_read().state.clone();
            #[cfg(test)]
            if let Some(flag) = &lock_free_while_encoding {
                flag.store(
                    inner.try_write().is_ok(),
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            let data = Arc::new(serde_json::to_vec(&state)?);
            let mut guard = inner.blocking_write();
            // A snapshot installed from the leader while this one encoded
            // is newer: keep it, and hand it back instead of this one.
            if guard.snapshot_last_log_id > state.last_applied_log
                && let Some(newer) = &guard.snapshot_data
            {
                return Ok::<_, serde_json::Error>(BuiltSnapshot {
                    data: Arc::clone(newer),
                    snapshot_id: guard.snapshot_id.clone(),
                    index: guard.snapshot_index,
                    writer: None,
                    last_log_id: guard.snapshot_last_log_id,
                    last_membership: guard.snapshot_membership.clone(),
                });
            }
            guard.snapshot_index += 1;
            guard.snapshot_data = Some(Arc::clone(&data));
            guard.snapshot_last_log_id = state.last_applied_log;
            guard.snapshot_membership = state.last_membership.clone();
            guard.snapshot_id = snapshot_id_for(state.last_applied_log, guard.snapshot_index);
            Ok(BuiltSnapshot {
                data,
                snapshot_id: guard.snapshot_id.clone(),
                index: guard.snapshot_index,
                writer: guard.snapshot_writer.clone(),
                last_log_id: state.last_applied_log,
                last_membership: state.last_membership,
            })
        })
        .await
        .map_err(|e| StorageError::from(StorageIOError::read_state_machine(&e)))?
        .map_err(|e| StorageError::from(StorageIOError::read_state_machine(&e)))?;
        let BuiltSnapshot {
            data,
            snapshot_id,
            index,
            writer,
            last_log_id,
            last_membership,
        } = built;

        // Persist so applied state survives a restart, off the async runtime
        // (M7): the lock is released before the fsync. A newer installed
        // snapshot was persisted by its install.
        if let Some(writer) = writer {
            persist_snapshot_blocking(writer, Arc::clone(&data), index).await?;
        }

        let meta = SnapshotMeta {
            last_log_id,
            last_membership,
            snapshot_id,
        };

        // The state machine keeps `data`, so openraft's owned snapshot is
        // the one copy a build makes.
        Ok(Snapshot {
            meta,
            snapshot: Box::new(Cursor::new(Arc::unwrap_or_clone(data))),
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io::Read;

    use openraft::Membership;

    use crate::config::app::AppSpec;
    use crate::meat::types::{AppId, NodeId, Placement, Resources, SchedulingDecision};

    use super::*;

    #[test]
    fn snapshot_checksum_matches_the_fips_known_answer() {
        // Stored beside every durable snapshot and checked on load.
        assert_eq!(
            hex::encode(snapshot_checksum(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    impl CouncilStateMachine {
        // Existing fixtures describe current plans, not a stale admission race.
        // Fill their CAS boundary from the preceding entry; explicit CAS tests
        // and the legacy-refusal control use the real apply method directly.
        async fn apply_fixture<I>(
            &mut self,
            entries: I,
        ) -> Result<Vec<CouncilResponse>, Box<StorageError<u64>>>
        where
            I: IntoIterator<Item = openraft::Entry<TypeConfig>> + Send,
            I::IntoIter: Send,
        {
            let mut previous = self.desired_state().await.last_applied_log;
            let entries: Vec<_> = entries
                .into_iter()
                .map(|mut entry| {
                    if let EntryPayload::Normal(RaftRequest::SchedulingDecision(decision)) =
                        &mut entry.payload
                    {
                        entry.payload = EntryPayload::Normal(RaftRequest::SchedulingDecisions {
                            expected_log_id: previous,
                            decisions: vec![decision.clone()],
                        });
                    }
                    previous = Some(entry.log_id);
                    entry
                })
                .collect();
            self.apply(entries).await.map_err(Box::new)
        }
    }

    fn default_spec() -> AppSpec {
        toml::from_str(r#"image = "test:v1""#).unwrap()
    }

    fn web_spec(image: &str) -> Box<AppSpec> {
        Box::new(toml::from_str(&format!("image = {image:?}\nreplicas = 3\n")).unwrap())
    }

    fn failure_of(spec: &AppSpec) -> crate::meat::deploy_types::RolloutFailure {
        crate::meat::deploy_types::RolloutFailure {
            fingerprint: crate::meat::deploy_types::rollout_fingerprint(spec),
            node: "node-2".into(),
            reason: "web-g1-0 failed its health check".into(),
            at_unix_ms: 1,
        }
    }

    /// An app whose rollout of `image` failed on a node.
    fn failed_rollout(image: &str) -> (StateMachineInner, AppId) {
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("web", "default");
        let spec = web_spec(image);
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: spec.clone(),
        });
        assert_eq!(
            inner.apply_request(&RaftRequest::RolloutFailed {
                app_id: app_id.clone(),
                failure: failure_of(&spec),
            }),
            None
        );
        (inner, app_id)
    }

    #[test]
    fn identical_spec_reapply_keeps_rollout_failed() {
        let (mut inner, app_id) = failed_rollout("web:v2");
        // A GitOps re-sync applies the very same spec again.
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: web_spec("web:v2"),
        });
        let failed = inner.state.rollouts[&app_id].failed.clone();
        assert_eq!(failed, Some(failure_of(&web_spec("web:v2"))));
    }

    /// #929: a scale change keeps the version, so the mark used to stay,
    /// and the operator's new apply changed nothing they could see. Any
    /// change to the spec answers the failure and starts a new rollout.
    #[test]
    fn scale_change_clears_rollout_failed() {
        let (mut inner, app_id) = failed_rollout("web:v2");
        let mut scaled = web_spec("web:v2");
        scaled.replicas = crate::config::Replicas::Fixed(5);
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: scaled,
        });
        assert_eq!(inner.state.rollouts[&app_id].failed, None);
    }

    /// #929: once a scale change has cleared the mark, the same version
    /// can fail again, and is marked again.
    #[test]
    fn a_version_that_fails_again_after_a_scale_change_is_marked_again() {
        let (mut inner, app_id) = failed_rollout("web:v2");
        let mut scaled = web_spec("web:v2");
        scaled.replicas = crate::config::Replicas::Fixed(5);
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: scaled.clone(),
        });
        let again = crate::meat::deploy_types::RolloutFailure {
            at_unix_ms: 2,
            ..failure_of(&scaled)
        };
        assert_eq!(
            inner.apply_request(&RaftRequest::RolloutFailed {
                app_id: app_id.clone(),
                failure: again.clone(),
            }),
            None
        );
        assert_eq!(inner.state.rollouts[&app_id].failed, Some(again));
    }

    #[test]
    fn new_spec_clears_rollout_failed() {
        let (mut inner, app_id) = failed_rollout("web:v2");
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: web_spec("web:v3"),
        });
        assert_eq!(inner.state.rollouts[&app_id].failed, None);
    }

    #[test]
    fn a_failure_of_a_spec_the_operator_replaced_is_refused() {
        let (mut inner, app_id) = failed_rollout("web:v2");
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: web_spec("web:v3"),
        });
        // A late report from another node of v2's rollout.
        let late = inner.apply_request(&RaftRequest::RolloutFailed {
            app_id: app_id.clone(),
            failure: failure_of(&web_spec("web:v2")),
        });
        assert!(matches!(late, Some(CouncilResponse::Refused { .. })));
        assert_eq!(inner.state.rollouts[&app_id].failed, None);
    }

    /// A node that redeploys a version already running healthy everywhere
    /// (its share of replicas moved while the cluster was full) and has to
    /// roll back hasn't found a bad version. Marking it would hold the app
    /// on "the previous spec", which is the same version, until the
    /// operator applied a different one: the 0.2.1 jobs soak's frontend
    /// stayed `rollout-failed` that way after an upgrade walk.
    #[test]
    fn a_failure_of_the_released_spec_is_refused() {
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("web", "default");
        let spec = web_spec("web:v1");
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: spec.clone(),
        });
        inner.apply_request(&RaftRequest::RolloutReleased {
            app_id: app_id.clone(),
            spec: spec.clone(),
        });
        let report = inner.apply_request(&RaftRequest::RolloutFailed {
            app_id: app_id.clone(),
            failure: failure_of(&spec),
        });
        assert!(
            matches!(&report, Some(CouncilResponse::Refused { reason }) if reason.contains("already rolled out")),
            "{report:?}"
        );
        assert_eq!(inner.state.rollouts[&app_id].failed, None);
    }

    /// The released version is v1; a failure of the new v2 is still marked.
    #[test]
    fn a_failure_of_a_new_version_after_a_release_is_marked() {
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("web", "default");
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: web_spec("web:v1"),
        });
        inner.apply_request(&RaftRequest::RolloutReleased {
            app_id: app_id.clone(),
            spec: web_spec("web:v1"),
        });
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: web_spec("web:v2"),
        });
        assert_eq!(
            inner.apply_request(&RaftRequest::RolloutFailed {
                app_id: app_id.clone(),
                failure: failure_of(&web_spec("web:v2")),
            }),
            None
        );
        assert_eq!(
            inner.state.rollouts[&app_id].failed,
            Some(failure_of(&web_spec("web:v2")))
        );
    }

    #[test]
    fn rollback_targets_are_capped_at_ten_per_app() {
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("web", "default");
        for version in 0..15 {
            let spec = web_spec(&format!("web:v{version}"));
            inner.apply_request(&RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: spec.clone(),
            });
            assert_eq!(
                inner.apply_request(&RaftRequest::RolloutReleased {
                    app_id: app_id.clone(),
                    spec,
                }),
                None
            );
        }
        // v14 again, released a second time, doesn't take two slots.
        inner.apply_request(&RaftRequest::RolloutReleased {
            app_id: app_id.clone(),
            spec: web_spec("web:v14"),
        });
        let images: Vec<String> = inner.state.rollouts[&app_id]
            .released
            .iter()
            .filter_map(|spec| spec.image.clone())
            .collect();
        assert_eq!(
            images,
            (5..15).map(|v| format!("web:v{v}")).collect::<Vec<_>>()
        );
        // Releasing a spec that is no longer current is refused.
        assert!(matches!(
            inner.apply_request(&RaftRequest::RolloutReleased {
                app_id: app_id.clone(),
                spec: web_spec("web:v3"),
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        // A deleted app takes its rollout record with it.
        inner.apply_request(&RaftRequest::AppDelete {
            app_id: app_id.clone(),
        });
        assert!(!inner.state.rollouts.contains_key(&app_id));
    }

    /// #1776: the leader's rollout advances apply all or nothing, only to
    /// the record they were planned from and only for the current spec;
    /// a refusal for one app leaves another's advance applied.
    #[test]
    fn rollout_advances_apply_only_to_the_record_they_were_planned_from() {
        use crate::meat::deploy_types::{
            ClusterRollout, NodeStep, RolloutAdvance, RolloutBudget, RolloutKind,
            rollout_fingerprint,
        };
        let mut inner = StateMachineInner::default();
        let web = AppId::new("web", "default");
        let api = AppId::new("api", "default");
        for app_id in [&web, &api] {
            inner.apply_request(&RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: web_spec("web:v2"),
            });
        }
        let fingerprint = rollout_fingerprint(&web_spec("web:v2"));
        let step = |node: &str| NodeStep {
            node: node.into(),
            fingerprint: fingerprint.clone(),
            surge: 1,
            unavailable: 0,
            granted_at_unix_ms: 10,
            finished_at_unix_ms: None,
        };
        let start = |app_id: &AppId, steps: Vec<NodeStep>| RolloutAdvance {
            app_id: app_id.clone(),
            generation: 0,
            at_unix_ms: 10,
            start: Some(ClusterRollout {
                id: 1,
                fingerprint: fingerprint.clone(),
                image: Some("web:v2".into()),
                kind: RolloutKind::Deploy,
                budget: RolloutBudget {
                    max_surge: 1,
                    max_unavailable: 0,
                },
                started_at_unix_ms: 10,
                steps: Vec::new(),
                steps_dropped: 0,
                outcome: None,
                finished_at_unix_ms: None,
            }),
            finish: Vec::new(),
            grant: steps,
            complete: false,
            relocate: Vec::new(),
            relocated: Vec::new(),
        };
        // web's advance is within budget; api's grants two steps of one
        // surge each against a budget of one, and is refused whole.
        let response = inner.apply_request(&RaftRequest::RolloutsAdvanced {
            advances: vec![
                start(&web, vec![step("node-1")]),
                start(&api, vec![step("node-1"), step("node-2")]),
            ],
        });
        assert!(matches!(response, Some(CouncilResponse::Refused { .. })));
        let active = inner.state.rollouts[&web].active.clone().unwrap();
        assert_eq!(active.in_flight().count(), 1);
        assert_eq!(inner.state.rollouts[&web].generation, 1);
        assert!(!inner.state.rollouts.contains_key(&api));
        // The same advance again, planned from generation 0, is stale.
        let response = inner.apply_request(&RaftRequest::RolloutsAdvanced {
            advances: vec![start(&web, vec![step("node-2")])],
        });
        assert!(matches!(response, Some(CouncilResponse::Refused { .. })));
        assert_eq!(inner.state.rollouts[&web].generation, 1);
        // A newer spec makes the record's rollout stale too: an advance
        // that doesn't start one for the new spec is refused.
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: web_spec("web:v3"),
        });
        let response = inner.apply_request(&RaftRequest::RolloutsAdvanced {
            advances: vec![RolloutAdvance {
                app_id: web.clone(),
                generation: 1,
                at_unix_ms: 20,
                start: None,
                finish: vec!["node-1".into()],
                grant: Vec::new(),
                complete: false,
                relocate: Vec::new(),
                relocated: Vec::new(),
            }],
        });
        assert!(matches!(response, Some(CouncilResponse::Refused { .. })));
        // A deleted app takes its rollout record with it.
        inner.apply_request(&RaftRequest::AppDelete {
            app_id: web.clone(),
        });
        assert!(!inner.state.rollouts.contains_key(&web));
    }

    fn log_id(term: u64, index: u64) -> LogId<u64> {
        LogId::new(openraft::CommittedLeaderId::new(term, 0), index)
    }

    fn normal_entry(term: u64, index: u64, request: RaftRequest) -> openraft::Entry<TypeConfig> {
        openraft::Entry {
            log_id: log_id(term, index),
            payload: EntryPayload::Normal(request),
        }
    }

    /// #429: only an offline recovery snapshot (no log boundary, no
    /// membership) may bootstrap past join seeds. A joiner that installed the
    /// recovered council's snapshot holds the same epoch but a log position,
    /// and must never bootstrap a council of its own.
    #[tokio::test]
    async fn only_an_offline_recovery_snapshot_is_a_pending_bootstrap() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(dir.path().join("snapshot.redb")).unwrap());
        let mut state = DesiredState::default();
        state.enter_recovery_epoch(0);
        CouncilStateMachine::persist_recovered_snapshot(&db, state).unwrap();
        let mut recovered = CouncilStateMachine::with_store(db).unwrap();
        assert!(recovered.recovered_bootstrap_pending().await);
        assert!(
            !CouncilStateMachine::new()
                .recovered_bootstrap_pending()
                .await
        );

        recovered
            .apply_fixture(vec![normal_entry(1, 1, RaftRequest::Noop)])
            .await
            .unwrap();
        let snapshot = recovered
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let mut joiner = CouncilStateMachine::new();
        joiner
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(joiner.desired_state().await.recovery_epoch, 1);
        assert!(!joiner.recovered_bootstrap_pending().await);
    }

    #[tokio::test]
    async fn node_fault_capacity_survives_snapshot_and_leader_term_changes() {
        use crate::smoker::reservation::NodeFaultReservation;
        use crate::smoker::types::{FaultRequest, FaultType};
        let mut sm = CouncilStateMachine::new();
        sm.apply_fixture(vec![openraft::Entry {
            log_id: log_id(1, 1),
            payload: EntryPayload::Membership(Membership::new(
                vec![std::collections::BTreeSet::from([1, 2, 3])],
                None::<std::collections::BTreeSet<u64>>,
            )),
        }])
        .await
        .unwrap();
        let grant = NodeFaultReservation {
            sequence: 1,
            boot_id: "boot-a".into(),
            cleanup_after_unix_ms: 1,
            request: FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: FaultType::NodeKill {
                    kill_containers: false,
                },
                target_node: Some("node-a".into()),
                target_service: String::new(),
                target_instance: None,
                namespace: None,
                duration: std::time::Duration::from_secs(1),
                injected_by: "operator".into(),
                reason: None,
                include_leader: true,
                override_safety: true,
                acknowledged: true,
            },
        };
        let reserve = |reservation: NodeFaultReservation, membership_log_id, unavailable_voters| {
            RaftRequest::ReserveNodeFault {
                reservation: Box::new(reservation),
                membership_log_id,
                unavailable_voters,
            }
        };
        let stale = sm
            .apply_fixture(vec![normal_entry(
                1,
                2,
                reserve(grant.clone(), None, Default::default()),
            )])
            .await
            .unwrap();
        assert!(matches!(stale[0], CouncilResponse::Refused { .. }));
        let risk = sm
            .apply_fixture(vec![normal_entry(
                1,
                3,
                reserve(grant.clone(), Some(log_id(1, 1)), [2].into()),
            )])
            .await
            .unwrap();
        assert!(matches!(risk[0], CouncilResponse::Refused { .. }));
        let admitted = sm
            .apply_fixture(vec![normal_entry(
                1,
                4,
                reserve(grant.clone(), Some(log_id(1, 1)), Default::default()),
            )])
            .await
            .unwrap();
        assert!(matches!(admitted[0], CouncilResponse::Applied { .. }));
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let mut other = grant.clone();
        other.sequence = 2;
        other.request.target_node = Some("node-b".into());
        let refused = restored
            .apply_fixture(vec![normal_entry(
                2,
                5,
                reserve(other.clone(), Some(log_id(1, 1)), Default::default()),
            )])
            .await
            .unwrap();
        assert!(matches!(refused[0], CouncilResponse::Refused { .. }));
        assert_eq!(
            restored
                .desired_state()
                .await
                .node_fault_reservations
                .active,
            Some(grant)
        );
        restored
            .apply_fixture(vec![normal_entry(
                2,
                6,
                RaftRequest::ReleaseNodeFault { sequence: 1 },
            )])
            .await
            .unwrap();
        let admitted = restored
            .apply_fixture(vec![normal_entry(
                2,
                7,
                reserve(other, Some(log_id(1, 1)), Default::default()),
            )])
            .await
            .unwrap();
        assert!(matches!(admitted[0], CouncilResponse::Applied { .. }));
    }

    #[tokio::test]
    async fn apply_app_spec_adds_to_state() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let spec = AppSpec {
            image: Some("myapp:v2".to_string()),
            ..default_spec()
        };
        let entry = normal_entry(
            1,
            1,
            RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(spec.clone()),
            },
        );

        let responses = sm.apply_fixture(vec![entry]).await.unwrap();
        assert_eq!(responses.len(), 1);

        let state = sm.desired_state().await;
        assert_eq!(state.apps.get(&app_id).unwrap().image, spec.image);
    }

    /// #307: redeploying an app with a changed ingress host replaces the
    /// route in the council's catalogue, and dropping the ingress removes it.
    #[tokio::test]
    async fn redeploying_with_a_changed_ingress_host_replaces_the_cluster_route() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let mut hosts = Vec::new();
        for (index, host) in [Some("a.test"), Some("b.test"), None]
            .into_iter()
            .enumerate()
        {
            let spec = AppSpec {
                ingress: host.map(|host| toml::from_str(&format!("host = '{host}'")).unwrap()),
                ..default_spec()
            };
            let entry = normal_entry(
                1,
                index as u64 + 1,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec),
                },
            );
            sm.apply_fixture(vec![entry]).await.unwrap();
            let routes = crate::cluster::orchestrate::cluster_ingress(&sm.desired_state().await);
            hosts.push(
                routes
                    .into_iter()
                    .map(|route| route.config.host)
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(
            hosts,
            vec![
                vec!["a.test".to_string()],
                vec!["b.test".to_string()],
                vec![]
            ]
        );
    }

    #[tokio::test]
    async fn stop_keeps_the_spec_until_the_next_apply_and_delete_forgets_both() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let spec = AppSpec {
            image: Some("myapp:v2".to_string()),
            ..default_spec()
        };
        let upsert = |index| {
            normal_entry(
                1,
                index,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec.clone()),
                },
            )
        };
        let stop = |index| {
            normal_entry(
                1,
                index,
                RaftRequest::AppStop {
                    app_id: app_id.clone(),
                },
            )
        };
        let refused = sm.apply_fixture(vec![stop(1)]).await.unwrap();
        assert!(matches!(refused[0], CouncilResponse::Refused { .. }));

        sm.apply_fixture(vec![upsert(2), stop(3)]).await.unwrap();
        let state = sm.desired_state().await;
        assert!(state.apps.contains_key(&app_id));
        assert!(state.stopped_apps.contains(&app_id));

        sm.apply_fixture(vec![upsert(4)]).await.unwrap();
        assert!(!sm.desired_state().await.stopped_apps.contains(&app_id));

        let delete = normal_entry(
            1,
            6,
            RaftRequest::AppDelete {
                app_id: app_id.clone(),
            },
        );
        sm.apply_fixture(vec![stop(5), delete]).await.unwrap();
        let state = sm.desired_state().await;
        assert!(!state.apps.contains_key(&app_id));
        assert!(!state.stopped_apps.contains(&app_id));
    }

    /// A managed volume stays on its node, so the cluster has to remember
    /// where a stopped app ran after its placements have gone.
    #[tokio::test]
    async fn a_stop_keeps_the_nodes_the_app_last_ran_on_until_delete() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let decision = |index, nodes: &[&str]| {
            normal_entry(
                1,
                index,
                RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: app_id.clone(),
                    placements: nodes
                        .iter()
                        .zip(0..)
                        .map(|(node, ordinal)| Placement {
                            node_id: NodeId::new(*node),
                            resources: Resources::new(100, 0, 0),
                            ordinal,
                        })
                        .collect(),
                }),
            )
        };
        let upsert = normal_entry(
            1,
            1,
            RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(default_spec()),
            },
        );
        let stop = normal_entry(
            1,
            3,
            RaftRequest::AppStop {
                app_id: app_id.clone(),
            },
        );
        // The stopped app's decision places nothing.
        sm.apply_fixture(vec![
            upsert,
            decision(2, &["node-2"]),
            stop,
            decision(4, &[]),
        ])
        .await
        .unwrap();
        let state = sm.desired_state().await;
        assert!(state.scheduling[&app_id].is_empty());
        assert_eq!(
            state.last_placed_nodes[&app_id],
            [(0, NodeId::new("node-2"))].into()
        );

        sm.apply_fixture(vec![decision(5, &["node-3"])])
            .await
            .unwrap();
        let state = sm.desired_state().await;
        assert_eq!(
            state.last_placed_nodes[&app_id],
            [(0, NodeId::new("node-3"))].into()
        );

        let delete = normal_entry(
            1,
            6,
            RaftRequest::AppDelete {
                app_id: app_id.clone(),
            },
        );
        sm.apply_fixture(vec![delete]).await.unwrap();
        assert!(
            !sm.desired_state()
                .await
                .last_placed_nodes
                .contains_key(&app_id)
        );
    }

    /// Two replicas named `web-1` on different nodes is the bug #398 fixed;
    /// the log refuses a decision that would bring it back.
    #[tokio::test]
    async fn a_decision_with_a_shared_ordinal_is_refused() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let placement = |node: &str, ordinal| Placement {
            node_id: NodeId::new(node),
            resources: Resources::new(100, 0, 0),
            ordinal,
        };
        let decision = |index, placements| {
            normal_entry(
                1,
                index,
                RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: app_id.clone(),
                    placements,
                }),
            )
        };
        let refused = sm
            .apply_fixture(vec![decision(
                1,
                vec![placement("node-1", 1), placement("node-2", 1)],
            )])
            .await
            .unwrap();
        assert!(matches!(refused[0], CouncilResponse::Refused { .. }));
        assert!(!sm.desired_state().await.scheduling.contains_key(&app_id));

        // Listed out of ordinal order, each node is remembered by its own.
        sm.apply_fixture(vec![decision(
            2,
            vec![placement("node-2", 1), placement("node-1", 0)],
        )])
        .await
        .unwrap();
        assert_eq!(
            sm.desired_state().await.last_placed_nodes[&app_id],
            [(0, NodeId::new("node-1")), (1, NodeId::new("node-2"))].into()
        );
    }

    #[tokio::test]
    async fn state_machine_snapshot_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sm.redb");
        let app_id = AppId::new("web", "prod");
        let spec = AppSpec {
            image: Some("persisted:v1".to_string()),
            ..default_spec()
        };

        // First run: apply an entry, then snapshot (persists to redb).
        {
            let db = std::sync::Arc::new(Database::create(&path).unwrap());
            let mut sm = CouncilStateMachine::with_store(db).unwrap();
            sm.apply_fixture(vec![normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec.clone()),
                },
            )])
            .await
            .unwrap();
            let mut builder = sm.get_snapshot_builder().await;
            builder.build_snapshot().await.unwrap();
        }

        // Reopen: the applied state is restored from the persisted snapshot.
        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let mut sm = CouncilStateMachine::with_store(db).unwrap();
        let state = sm.desired_state().await;
        assert_eq!(state.apps.get(&app_id).unwrap().image, spec.image);
        let (last_applied, _) = sm.applied_state().await.unwrap();
        assert_eq!(last_applied.map(|l| l.index), Some(1));
    }

    /// Follow-up to #2591: openraft builds a snapshot in a task it spawns and
    /// never joins, so the build can still be committing to `snapshot.redb`
    /// when the node stops and the state machine's last handle drops. The
    /// drop waits for that commit, so the file is closed when the drop
    /// returns, and a reopen straight after (a restart in the same process,
    /// or `relish council recover`) finds it free, not "Database already
    /// open".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_last_handle_waits_for_a_snapshot_write_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.redb");
        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let watched = std::sync::Arc::downgrade(&db);
        let mut sm = CouncilStateMachine::with_store(db).unwrap();
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::AppSpec {
                app_id: AppId::new("web", "prod"),
                spec: Box::new(default_spec()),
            },
        )])
        .await
        .unwrap();
        // Holding the writer parks the snapshot's persist inside its commit.
        let writer = watched.upgrade().unwrap().begin_write().unwrap();
        let mut builder = sm.get_snapshot_builder().await;
        let building = tokio::spawn(async move { builder.build_snapshot().await.map(drop) });
        // The persist holds its own handle to the database while it writes.
        while watched.strong_count() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        let reopen_path = path.clone();
        let reopening = std::thread::spawn(move || {
            drop(sm);
            Database::open(&reopen_path).map(drop)
        });
        // Long enough for a drop that doesn't wait to return and reopen; the
        // drop that waits blocks until the writer goes, whatever this is.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        drop(writer);

        building.await.unwrap().unwrap();
        let reopened = tokio::task::spawn_blocking(move || reopening.join().unwrap())
            .await
            .unwrap();
        assert!(
            reopened.is_ok(),
            "snapshot.redb was still open after the last handle dropped: {reopened:?}"
        );
        let db = std::sync::Arc::new(Database::open(&path).unwrap());
        let sm = CouncilStateMachine::with_store(db).unwrap();
        assert!(
            sm.desired_state()
                .await
                .apps
                .contains_key(&AppId::new("web", "prod")),
            "the snapshot in flight was written before the store closed"
        );
    }

    #[tokio::test]
    async fn with_store_on_an_absent_snapshot_loads_empty_state() {
        // No snapshot written: a fresh store opens with the default state.
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Database::create(dir.path().join("fresh.redb")).unwrap());
        let sm = CouncilStateMachine::with_store(db).expect("fresh store opens");
        assert!(sm.desired_state().await.apps.is_empty());
    }

    /// Persist a small known state to `path` via the real snapshot path,
    /// returning the app id it contains. Everything is dropped before
    /// returning so the caller can reopen (or tamper with) the store.
    async fn persist_known_snapshot(path: &std::path::Path) -> AppId {
        let app_id = AppId::new("web", "prod");
        let db = std::sync::Arc::new(Database::create(path).unwrap());
        let mut sm = CouncilStateMachine::with_store(db).unwrap();
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(default_spec()),
            },
        )])
        .await
        .unwrap();
        let mut builder = sm.get_snapshot_builder().await;
        builder.build_snapshot().await.unwrap();
        app_id
    }

    /// Flip one byte in the middle of the stored value under `key`.
    fn flip_stored_byte(path: &std::path::Path, key: &str) {
        let db = Database::create(path).unwrap();
        let wtx = db.begin_write().unwrap();
        {
            let mut t = wtx.open_table(SNAPSHOT).unwrap();
            let mut bytes = {
                let guard = t.get(key).unwrap().unwrap();
                guard.value().to_vec()
            };
            let mid = bytes.len() / 2;
            bytes[mid] ^= 0x01;
            t.insert(key, bytes.as_slice()).unwrap();
        }
        wtx.commit().unwrap();
    }

    /// openraft builds a snapshot in a spawned task while it installs one
    /// inline, so their two commits can land in either order. The install
    /// (newer, counter 2) committing before the build (older, counter 1)
    /// must leave the install on disk, or a restart finds the log purged
    /// past the stored snapshot and refuses to start.
    #[tokio::test]
    async fn an_older_snapshot_committing_late_does_not_overwrite_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("order.redb");
        let db = Database::create(&path).unwrap();
        let state_at = |index| {
            let state = DesiredState {
                last_applied_log: Some(log_id(1, index)),
                ..DesiredState::default()
            };
            serde_json::to_vec(&state).unwrap()
        };

        persist_snapshot(&db, &state_at(20), 2).unwrap();
        persist_snapshot(&db, &state_at(10), 1).unwrap();
        drop(db);

        let mut sm =
            CouncilStateMachine::with_store(std::sync::Arc::new(Database::create(&path).unwrap()))
                .unwrap();
        let (last_applied, _) = sm.applied_state().await.unwrap();
        assert_eq!(last_applied.map(|l| l.index), Some(20));
    }

    /// openraft keeps receiving into one stream while the snapshot id stays
    /// the same. Two nodes that built the same number of snapshots must
    /// still name theirs differently, or a leader change mid-transfer
    /// splices the new leader's chunks into the old one's bytes.
    #[tokio::test]
    async fn two_nodes_with_the_same_snapshot_count_name_their_snapshots_apart() {
        let mut ids = Vec::new();
        for _ in 0..2 {
            let mut sm = CouncilStateMachine::new();
            sm.apply_fixture(vec![normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: AppId::new("web", "prod"),
                    spec: Box::new(default_spec()),
                },
            )])
            .await
            .unwrap();
            let built = sm
                .get_snapshot_builder()
                .await
                .build_snapshot()
                .await
                .unwrap();
            let current = sm.get_current_snapshot().await.unwrap().unwrap();
            assert_eq!(built.meta.snapshot_id, current.meta.snapshot_id);
            ids.push(built.meta.snapshot_id);
        }
        assert_ne!(ids[0], ids[1]);
    }

    #[tokio::test]
    async fn persisted_snapshot_carries_version_and_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("envelope.redb");
        persist_known_snapshot(&path).await;

        let db = Database::create(&path).unwrap();
        let rtx = db.begin_read().unwrap();
        let t = rtx.open_table(SNAPSHOT).unwrap();
        let version = t.get(SNAP_VERSION_KEY).unwrap().unwrap().value().to_vec();
        assert_eq!(
            version,
            SNAPSHOT_FORMAT_VERSION.to_le_bytes().to_vec(),
            "the persisted snapshot records the format version"
        );
        assert!(
            t.get(SNAP_CHECKSUM_KEY).unwrap().is_some(),
            "the persisted snapshot records a payload checksum"
        );
    }

    #[tokio::test]
    async fn with_store_fails_closed_on_a_flipped_payload_byte() {
        // Bit-rot in the payload: whether or not the damaged bytes still
        // parse as JSON, the checksum must catch it and refuse startup.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bitrot.redb");
        persist_known_snapshot(&path).await;
        flip_stored_byte(&path, SNAP_DATA_KEY);

        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let err = CouncilStateMachine::with_store(db).unwrap_err();
        assert!(
            matches!(err, SnapshotStoreError::ChecksumMismatch { .. }),
            "expected a checksum mismatch, got: {err}"
        );
    }

    #[tokio::test]
    async fn with_store_fails_closed_on_a_flipped_checksum_byte() {
        // Same failure mode when the rot lands in the checksum itself.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sumrot.redb");
        persist_known_snapshot(&path).await;
        flip_stored_byte(&path, SNAP_CHECKSUM_KEY);

        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let err = CouncilStateMachine::with_store(db).unwrap_err();
        assert!(
            matches!(err, SnapshotStoreError::ChecksumMismatch { .. }),
            "expected a checksum mismatch, got: {err}"
        );
    }

    #[tokio::test]
    async fn with_store_rejects_an_unknown_snapshot_version() {
        // A snapshot written by a future binary must refuse to load rather
        // than be misinterpreted by this one.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("future.redb");
        persist_known_snapshot(&path).await;
        {
            let db = Database::create(&path).unwrap();
            let wtx = db.begin_write().unwrap();
            {
                let mut t = wtx.open_table(SNAPSHOT).unwrap();
                t.insert(SNAP_VERSION_KEY, 99u32.to_le_bytes().as_slice())
                    .unwrap();
            }
            wtx.commit().unwrap();
        }

        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let err = CouncilStateMachine::with_store(db).unwrap_err();
        assert!(
            matches!(
                err,
                SnapshotStoreError::UnsupportedVersion {
                    found: 99,
                    supported: SNAPSHOT_FORMAT_VERSION
                }
            ),
            "expected an unsupported-version error, got: {err}"
        );
    }

    #[tokio::test]
    async fn unversioned_snapshot_is_refused_and_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unversioned.redb");
        let app_id = AppId::new("web", "prod");
        let mut unversioned_state = DesiredState::default();
        unversioned_state.apps.insert(
            app_id.clone(),
            AppSpec {
                image: Some("unversioned:v1".to_string()),
                ..default_spec()
            },
        );
        unversioned_state.last_applied_log = Some(log_id(1, 3));
        let payload = serde_json::to_vec(&unversioned_state).unwrap();
        {
            let db = Database::create(&path).unwrap();
            let wtx = db.begin_write().unwrap();
            {
                let mut t = wtx.open_table(SNAPSHOT).unwrap();
                t.insert(SNAP_DATA_KEY, payload.as_slice()).unwrap();
                t.insert(SNAP_INDEX_KEY, 3u64.to_le_bytes().as_slice())
                    .unwrap();
            }
            wtx.commit().unwrap();
        }

        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        assert!(matches!(
            CouncilStateMachine::with_store(db.clone()),
            Err(SnapshotStoreError::UnsupportedVersion { found: 0, .. })
        ));
        let rtx = db.begin_read().unwrap();
        let table = rtx.open_table(SNAPSHOT).unwrap();
        assert_eq!(table.get(SNAP_DATA_KEY).unwrap().unwrap().value(), payload);
        assert!(table.get(SNAP_VERSION_KEY).unwrap().is_none());
        assert!(table.get(SNAP_CHECKSUM_KEY).unwrap().is_none());
    }

    #[tokio::test]
    async fn snapshot_last_applied_is_none_without_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(Database::create(dir.path().join("bare.redb")).unwrap());
        let sm = CouncilStateMachine::with_store(db).unwrap();
        assert_eq!(sm.snapshot_last_applied().await, None);
    }

    #[test]
    fn copy_confirmation_adds_only_its_node_and_fences_gc_and_retirement() {
        use crate::pickle::types::ImageCopyConfirmation;
        let mut inner = StateMachineInner::default();
        let commit = test_manifest_commit();
        inner.state.manifest_catalog.apply_manifest_commit(&commit);
        let mut copy = ImageCopyConfirmation {
            repository: commit.manifest.repository.clone(),
            manifest_digest: commit.manifest.digest.clone(),
            node_id: 3,
            lease_id: None,
            observed_gc_generation: 0,
            observed_at_unix_ms: 20,
        };
        let tags = inner.state.manifest_catalog.tags.clone();
        assert!(
            inner
                .apply_request(&RaftRequest::ConfirmImageCopy(copy.clone()))
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::ConfirmImageCopy(copy.clone()))
                .is_none()
        );
        for digest in commit.manifest.referenced_digests() {
            assert_eq!(
                inner.state.manifest_catalog.layer_holders(digest.as_str()),
                std::collections::BTreeSet::from([1, 2, 3])
            );
        }
        assert_eq!(inner.state.manifest_catalog.tags, tags);
        copy.node_id = 4;
        inner.state.registry_gc_generations.insert(4, 1);
        assert_eq!(
            inner.apply_request(&RaftRequest::ConfirmImageCopy(copy.clone())),
            Some(CouncilResponse::RegistryPublicationStale)
        );
        copy.observed_gc_generation = 1;
        assert!(
            inner
                .apply_request(&RaftRequest::ConfirmImageCopy(copy.clone()))
                .is_none()
        );
        let valid = copy.clone();
        for (repository, digest, lease) in [
            ("unknown".to_owned(), copy.manifest_digest.clone(), None),
            (copy.repository.clone(), test_digest("unknown"), None),
            (
                copy.repository.clone(),
                copy.manifest_digest.clone(),
                Some("wrong".to_owned()),
            ),
        ] {
            let invalid = ImageCopyConfirmation {
                repository,
                manifest_digest: digest,
                lease_id: lease,
                ..valid.clone()
            };
            assert!(matches!(
                inner.apply_request(&RaftRequest::ConfirmImageCopy(invalid)),
                Some(CouncilResponse::Refused { .. })
            ));
        }
        let node = "retired-copy-node";
        copy.node_id = crate::cluster::identity::raft_id_from_name(node);
        copy.observed_gc_generation = 0;
        assert!(matches!(
            inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: node.into(),
                retired_by: "operator".into(),
                reason: "isolated".into(),
                retired_at_unix_ms: 20,
                membership_log_id: None,
            }),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        assert!(matches!(
            inner.apply_request(&RaftRequest::ConfirmImageCopy(copy)),
            Some(CouncilResponse::Refused { .. })
        ));
    }

    #[test]
    fn leased_copy_confirmation_requires_exact_live_owner_and_writer_receipt() {
        use crate::pickle::types::ImageCopyConfirmation;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease("run1", 100)));
        let mut commit = test_manifest_commit();
        commit.manifest.repository = "rbtest-run1/web".into();
        commit.holder_nodes = std::collections::BTreeSet::from([1]);
        for node_id in [1, 2] {
            assert!(
                inner
                    .apply_request(&RaftRequest::TestLeaseRegistryWriter {
                        lease_id: "run1".into(),
                        repository: commit.manifest.repository.clone(),
                        node_id,
                        owner_id: Some("token:ci".into()),
                        observed_at_unix_ms: 20,
                    })
                    .is_none()
            );
        }
        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseManifestCommit {
                    lease_id: "run1".into(),
                    observed_at_unix_ms: 20,
                    commit: Box::new(commit.clone()),
                })
                .is_none()
        );
        let copy = ImageCopyConfirmation {
            repository: commit.manifest.repository.clone(),
            manifest_digest: commit.manifest.digest.clone(),
            node_id: 2,
            lease_id: Some("run1".into()),
            observed_gc_generation: 0,
            observed_at_unix_ms: 20,
        };
        for invalid in [
            ImageCopyConfirmation {
                lease_id: None,
                ..copy.clone()
            },
            ImageCopyConfirmation {
                lease_id: Some("wrong".into()),
                ..copy.clone()
            },
            ImageCopyConfirmation {
                node_id: 3,
                ..copy.clone()
            },
            ImageCopyConfirmation {
                observed_at_unix_ms: 101,
                ..copy.clone()
            },
        ] {
            assert!(matches!(
                inner.apply_request(&RaftRequest::ConfirmImageCopy(invalid)),
                Some(CouncilResponse::Refused { .. })
            ));
        }
        assert!(
            inner
                .apply_request(&RaftRequest::ConfirmImageCopy(copy.clone()))
                .is_none()
        );
        inner.apply_request(&RaftRequest::TestLeaseBeginCleanup {
            lease_id: "run1".into(),
        });
        assert!(matches!(
            inner.apply_request(&RaftRequest::ConfirmImageCopy(copy.clone())),
            Some(CouncilResponse::Refused { .. })
        ));
        inner
            .state
            .manifest_catalog
            .retire_leased_repository(&copy.repository, "run1")
            .unwrap();
        assert!(matches!(
            inner.apply_request(&RaftRequest::ConfirmImageCopy(copy)),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(
            inner
                .state
                .manifest_catalog
                .get_repository_manifest(
                    &commit.manifest.repository,
                    commit.manifest.digest.as_str()
                )
                .is_none()
        );
    }

    #[test]
    fn unscoped_registry_holder_replacement_is_refused() {
        let mut inner = StateMachineInner::default();
        let commit = test_manifest_commit();
        inner.state.manifest_catalog.apply_manifest_commit(&commit);
        let digest = commit.manifest.digest;
        let before = inner.state.manifest_catalog.layer_holders(digest.as_str());
        let response = inner.apply_request(&RaftRequest::UpdateLayerLocations(
            crate::pickle::types::UpdateLayerLocations {
                updates: vec![(digest.clone(), std::collections::BTreeSet::from([99]))],
            },
        ));
        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "an old full holder set cannot establish present storage ownership"
        );
        assert_eq!(
            inner.state.manifest_catalog.layer_holders(digest.as_str()),
            before
        );
    }

    #[test]
    fn with_store_fails_closed_on_a_corrupt_snapshot() {
        // CP3: a snapshot blob that exists but won't decode must abort startup,
        // not silently boot an empty desired/security state.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.redb");
        {
            let db = Database::create(&path).unwrap();
            let wtx = db.begin_write().unwrap();
            {
                let mut t = wtx.open_table(SNAPSHOT).unwrap();
                t.insert(
                    SNAP_DATA_KEY,
                    b"this is not valid DesiredState json".as_slice(),
                )
                .unwrap();
                t.insert(SNAP_INDEX_KEY, 7u64.to_le_bytes().as_slice())
                    .unwrap();
            }
            wtx.commit().unwrap();
        }

        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let result = CouncilStateMachine::with_store(db);
        assert!(
            result.is_err(),
            "a present-but-corrupt snapshot must fail closed, not load empty"
        );
    }

    #[tokio::test]
    async fn apply_app_delete_removes_from_state() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");

        // Add then delete.
        let add = normal_entry(
            1,
            1,
            RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: Box::new(default_spec()),
            },
        );
        let del = normal_entry(
            1,
            2,
            RaftRequest::AppDelete {
                app_id: app_id.clone(),
            },
        );
        sm.apply_fixture(vec![add, del]).await.unwrap();

        let state = sm.desired_state().await;
        assert!(state.apps.is_empty());
    }

    #[tokio::test]
    async fn app_delete_clears_a_stale_autoscale_override() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let spec = AppSpec {
            replicas: crate::config::types::Replicas::Fixed(2),
            ..autoscaled_spec(1, 10)
        };
        sm.apply_fixture(vec![
            normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec),
                },
            ),
            normal_entry(
                1,
                2,
                RaftRequest::AutoscaleOverride {
                    app_id: app_id.clone(),
                    replicas: 5,
                    reason: "load".to_string(),
                },
            ),
            normal_entry(
                1,
                3,
                RaftRequest::AppDelete {
                    app_id: app_id.clone(),
                },
            ),
        ])
        .await
        .unwrap();

        let state = sm.desired_state().await;
        assert!(
            state.autoscale_overrides.is_empty(),
            "deleting an app must clear its override"
        );
    }

    #[tokio::test]
    async fn baseline_change_clears_a_stale_autoscale_override() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let spec2 = AppSpec {
            replicas: crate::config::types::Replicas::Fixed(2),
            ..autoscaled_spec(1, 10)
        };
        let spec4 = AppSpec {
            replicas: crate::config::types::Replicas::Fixed(4),
            ..autoscaled_spec(1, 10)
        };
        sm.apply_fixture(vec![
            normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec2),
                },
            ),
            normal_entry(
                1,
                2,
                RaftRequest::AutoscaleOverride {
                    app_id: app_id.clone(),
                    replicas: 5,
                    reason: "load".to_string(),
                },
            ),
            // Operator redeploys with a new baseline (2 → 4): the old
            // override must not survive to resize the app.
            normal_entry(
                1,
                3,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec4),
                },
            ),
        ])
        .await
        .unwrap();

        let state = sm.desired_state().await;
        assert!(
            state.autoscale_overrides.is_empty(),
            "a changed replica baseline must clear the stale override"
        );
    }

    #[tokio::test]
    async fn same_baseline_redeploy_keeps_the_override() {
        // Redeploying with the SAME replica baseline (e.g. an image bump)
        // must not disturb a live autoscale override.
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let spec = AppSpec {
            replicas: crate::config::types::Replicas::Fixed(2),
            image: Some("web:v1".to_string()),
            ..autoscaled_spec(1, 10)
        };
        let spec_new_image = AppSpec {
            replicas: crate::config::types::Replicas::Fixed(2),
            image: Some("web:v2".to_string()),
            ..autoscaled_spec(1, 10)
        };
        sm.apply_fixture(vec![
            normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec),
                },
            ),
            normal_entry(
                1,
                2,
                RaftRequest::AutoscaleOverride {
                    app_id: app_id.clone(),
                    replicas: 5,
                    reason: "load".to_string(),
                },
            ),
            normal_entry(
                1,
                3,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec_new_image),
                },
            ),
        ])
        .await
        .unwrap();

        let state = sm.desired_state().await;
        assert_eq!(
            state.autoscale_overrides,
            vec![("prod/web".to_string(), 5)],
            "an image-only redeploy must keep the override"
        );
    }

    /// An app with two fixed replicas that autoscales between `min` and `max`.
    fn autoscaled_spec(min: u32, max: u32) -> AppSpec {
        toml::from_str(&format!(
            "image = \"test:v1\"\nreplicas = 2\n\
             [autoscale]\nmetric = \"cpu\"\ntarget = \"70%\"\nmin = {min}\nmax = {max}\n"
        ))
        .unwrap()
    }

    /// Apply `spec`, then an override to `replicas`, then each of `then` in
    /// turn, and return the override the app is left with.
    async fn override_after(
        spec: AppSpec,
        replicas: u32,
        then: Vec<AppSpec>,
    ) -> (Vec<CouncilResponse>, Vec<(String, u32)>) {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let mut entries = vec![
            normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(spec),
                },
            ),
            normal_entry(
                1,
                2,
                RaftRequest::AutoscaleOverride {
                    app_id: app_id.clone(),
                    replicas,
                    reason: "load".to_string(),
                },
            ),
        ];
        for (offset, next) in then.into_iter().enumerate() {
            entries.push(normal_entry(
                1,
                3 + offset as u64,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(next),
                },
            ));
        }
        let responses = sm.apply_fixture(entries).await.unwrap();
        (responses, sm.desired_state().await.autoscale_overrides)
    }

    #[tokio::test]
    async fn removing_autoscale_clears_the_override() {
        // #701: the autoscaler skips an app without `[autoscale]`, but the
        // scheduler kept applying its last override, pinning it at 8.
        let without = AppSpec {
            replicas: crate::config::types::Replicas::Fixed(2),
            ..default_spec()
        };
        let (_, overrides) = override_after(autoscaled_spec(1, 10), 8, vec![without]).await;
        assert!(
            overrides.is_empty(),
            "removing [autoscale] must clear the override: {overrides:?}"
        );
    }

    #[tokio::test]
    async fn narrowing_autoscale_bounds_clamps_the_override() {
        let (_, overrides) =
            override_after(autoscaled_spec(1, 10), 8, vec![autoscaled_spec(1, 5)]).await;
        assert_eq!(overrides, vec![("prod/web".to_string(), 5)]);

        let (_, overrides) =
            override_after(autoscaled_spec(1, 10), 2, vec![autoscaled_spec(4, 10)]).await;
        assert_eq!(overrides, vec![("prod/web".to_string(), 4)]);
    }

    #[tokio::test]
    async fn an_override_for_an_app_without_autoscale_is_refused() {
        // The autoscaler read a spec with `[autoscale]`; a deploy removing
        // it committed first. The late override must not pin the app.
        let (responses, overrides) = override_after(default_spec(), 8, Vec::new()).await;
        assert!(
            matches!(responses[1], CouncilResponse::Refused { .. }),
            "{responses:?}"
        );
        assert!(overrides.is_empty(), "{overrides:?}");
    }

    #[tokio::test]
    async fn an_override_outside_the_bounds_is_clamped() {
        let (_, overrides) = override_after(autoscaled_spec(1, 5), 9, Vec::new()).await;
        assert_eq!(overrides, vec![("prod/web".to_string(), 5)]);
    }

    #[tokio::test]
    async fn apply_scheduling_decision_updates_placements() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "prod");
        let decision = SchedulingDecision {
            app_id: app_id.clone(),
            placements: vec![
                Placement {
                    node_id: NodeId::new("node-1"),
                    resources: Resources::new(500, 256 * 1024 * 1024, 0),
                    ordinal: 0,
                },
                Placement {
                    node_id: NodeId::new("node-2"),
                    resources: Resources::new(500, 256 * 1024 * 1024, 0),
                    ordinal: 1,
                },
            ],
        };
        let entry = normal_entry(1, 1, RaftRequest::SchedulingDecision(decision));
        sm.apply_fixture(vec![entry]).await.unwrap();

        let state = sm.desired_state().await;
        let placements = state.scheduling.get(&app_id).unwrap();
        assert_eq!(placements.len(), 2);
    }

    /// The entry that publishes `next` over the catalogue `state` holds.
    fn publication(
        state: &DesiredState,
        expected_generation: u64,
        next: crate::onion::catalog::EndpointCatalog,
    ) -> RaftRequest {
        publication_from(&state.endpoint_catalog, expected_generation, next)
    }

    /// The entry that publishes `next` over `previous`.
    fn publication_from(
        previous: &crate::onion::catalog::EndpointCatalog,
        expected_generation: u64,
        next: crate::onion::catalog::EndpointCatalog,
    ) -> RaftRequest {
        RaftRequest::PublishEndpoints {
            expected_generation,
            changes: Box::new(previous.changes_to(&next)),
        }
    }

    /// #2438: a publication carries only the services that changed, and
    /// applying it to the committed catalogue gives exactly the next one,
    /// with the withdrawal ledger planned as for the whole catalogue.
    #[test]
    fn a_small_publication_yields_the_next_catalogue_and_its_withdrawals() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        let first = withdrawal_fixture_catalogue();
        let mut first_with_web = first.clone();
        let web = crate::onion::catalog::EndpointCatalog::rebuild([(
            crate::onion::service_id::ServiceId::new("default", "web"),
            80,
            vec![],
        )])
        .unwrap();
        first_with_web.services.extend(web.services);
        assert!(
            inner
                .apply_request(&publication(&inner.state, 0, first_with_web.clone()))
                .is_none()
        );
        let mut next = first_with_web.clone();
        next.services.get_mut("default__api").unwrap().backends[0].healthy = false;
        let expected = inner
            .state
            .endpoint_withdrawals
            .plan_publication(
                &inner.state.endpoint_catalog,
                &next,
                &inner.state.endpoint_consumers,
            )
            .unwrap();
        let request = publication(
            &inner.state,
            inner.state.endpoint_withdrawals.generation,
            next.clone(),
        );
        let RaftRequest::PublishEndpoints { changes, .. } = &request else {
            unreachable!()
        };
        assert_eq!(
            changes.changed.keys().collect::<Vec<_>>(),
            vec!["default__api"]
        );
        assert!(changes.removed.is_empty());
        assert!(inner.apply_request(&request).is_none());
        assert_eq!(*inner.state.endpoint_catalog, next);
        assert_eq!(inner.state.endpoint_withdrawals, expected);
    }

    fn withdrawal_fixture_catalogue() -> crate::onion::catalog::EndpointCatalog {
        use crate::onion::catalog::{CatalogBackend, EndpointCatalog};
        use crate::onion::service_id::ServiceId;
        EndpointCatalog::rebuild([(
            ServiceId::new("default", "api"),
            80,
            vec![CatalogBackend {
                node_id: "producer".into(),
                node_ip: "10.0.0.1".parse().unwrap(),
                host_port: 30001,
                healthy: true,
                execution: Some(crate::grill::RuntimeExecution {
                    instance_id: crate::grill::InstanceId("default__api-0".into()),
                    generation: "a".repeat(64).try_into().unwrap(),
                }),
            }],
        )])
        .unwrap()
    }

    fn retire_endpoint(node_id: &str, execution: &crate::grill::RuntimeExecution) -> RaftRequest {
        serde_json::from_value(serde_json::json!({"RetireEndpointExecution": {
            "node_id": node_id, "execution": execution
        }}))
        .unwrap()
    }

    fn released(response: Option<CouncilResponse>, expected: bool) {
        assert_eq!(
            serde_json::to_value(response.unwrap()).unwrap(),
            serde_json::json!({"EndpointExecutionRetired": {"released": expected}})
        );
    }

    #[test]
    fn producer_retirement_fences_reports_and_waits_for_every_original_consumer() {
        let mut inner = StateMachineInner::default();
        inner
            .state
            .endpoint_consumers
            .extend(["reader".into(), "offline".into()]);
        let first = withdrawal_fixture_catalogue();
        let execution = first.services["default__api"].backends[0]
            .execution
            .clone()
            .unwrap();
        assert!(
            inner
                .apply_request(&publication(&inner.state, 0, first.clone()))
                .is_none()
        );
        let request = retire_endpoint("producer", &execution);
        released(inner.apply_request(&request), false);
        assert!(
            inner.state.endpoint_catalog.services["default__api"]
                .backends
                .is_empty()
        );
        assert_eq!(inner.state.endpoint_withdrawals.generation, 2);
        let before = serde_json::to_value(&inner.state).unwrap();
        released(inner.apply_request(&request), false);
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
        for unknown in [false, true] {
            let mut stale = first.clone();
            if unknown {
                stale.services.get_mut("default__api").unwrap().backends[0].execution = None;
            }
            assert!(matches!(
                inner.apply_request(&publication(&inner.state, 2, stale)),
                Some(CouncilResponse::Refused { .. })
            ));
            assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
        }
        assert!(
            inner
                .apply_request(&endpoint_receipt("reader", 1))
                .is_none()
        );
        released(inner.apply_request(&request), false);
        assert!(matches!(
            inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: "offline".into(),
                retired_by: "operator".into(),
                reason: "fenced".into(),
                retired_at_unix_ms: 1,
                membership_log_id: None,
            }),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        released(inner.apply_request(&request), true);
        let mut successor = first.clone();
        successor.services.get_mut("default__api").unwrap().backends[0]
            .execution
            .as_mut()
            .unwrap()
            .generation = "b".repeat(64).try_into().unwrap();
        assert!(
            inner
                .apply_request(&publication(&inner.state, 2, successor.clone()))
                .is_none()
        );
        released(inner.apply_request(&request), true);
        assert_eq!(*inner.state.endpoint_catalog, successor);
        assert!(matches!(
            inner.apply_request(&publication(&inner.state, 3, first)),
            Some(CouncilResponse::Refused { .. })
        ));
    }

    /// #1440: once an execution's fence has committed, a repeated
    /// retirement can be answered from committed state, and the answer is
    /// the one the write would give. Anything the write would still change
    /// or refuse is left to the write.
    #[test]
    fn a_fenced_retirement_reads_the_answer_its_write_would_give() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        let catalog = withdrawal_fixture_catalogue();
        let execution = catalog.services["default__api"].backends[0]
            .execution
            .clone()
            .unwrap();
        assert!(
            inner
                .apply_request(&publication(&inner.state, 0, catalog))
                .is_none()
        );
        let read = |inner: &StateMachineInner| {
            inner
                .state
                .committed_producer_release("producer", &execution)
        };
        assert_eq!(read(&inner), None, "not fenced yet: only the write answers");

        let request = retire_endpoint("producer", &execution);
        released(inner.apply_request(&request), false);
        assert_eq!(read(&inner), Some(false));
        let before = serde_json::to_value(&inner.state).unwrap();
        released(inner.apply_request(&request), false);
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);

        inner.apply_request(&endpoint_receipt("reader", 1));
        assert_eq!(read(&inner), Some(true));
        released(inner.apply_request(&request), true);

        let mut successor = execution.clone();
        successor.generation = "b".repeat(64).try_into().unwrap();
        assert_eq!(
            inner
                .state
                .committed_producer_release("producer", &successor),
            None
        );
        assert_eq!(
            inner.state.committed_producer_release("other", &execution),
            None
        );

        assert!(matches!(
            inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: "producer".into(),
                retired_by: "operator".into(),
                reason: "fenced".into(),
                retired_at_unix_ms: 1,
                membership_log_id: None,
            }),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        assert_eq!(read(&inner), None, "a retired node is refused by the write");
    }

    #[test]
    fn producer_retirement_checks_all_historical_exposures_and_refuses_atomically_at_capacity() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        let mut catalog = withdrawal_fixture_catalogue();
        let execution = catalog.services["default__api"].backends[0]
            .execution
            .clone()
            .unwrap();
        for generation in 0..3 {
            catalog.services.get_mut("default__api").unwrap().backends[0].host_port += 1;
            assert!(
                inner
                    .apply_request(&publication(&inner.state, generation, catalog.clone()))
                    .is_none()
            );
        }
        let request = retire_endpoint("producer", &execution);
        released(inner.apply_request(&request), false);
        for generation in [3, 1] {
            inner.apply_request(&endpoint_receipt("reader", generation));
            released(inner.apply_request(&request), false);
        }
        inner.apply_request(&endpoint_receipt("reader", 2));
        released(inner.apply_request(&request), true);

        let mut full = StateMachineInner::default();
        let mut wire = serde_json::to_value(&full.state).unwrap();
        let entries: serde_json::Map<String, serde_json::Value> = (0..65_536)
            .map(|n| (format!("{n:064x}"), serde_json::json!("default__api-0")))
            .collect();
        wire["producer_retirements"] = serde_json::json!({"executions": {"producer": entries}});
        full.state = serde_json::from_value(wire).unwrap();
        let before = serde_json::to_value(&full.state).unwrap();
        assert!(matches!(
            full.apply_request(&request),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(serde_json::to_value(&full.state).unwrap(), before);
    }

    #[test]
    fn producer_retirement_withdrawal_failure_preserves_catalogue_fence_and_history() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_catalog = withdrawal_fixture_catalogue().into();
        inner.state.endpoint_withdrawals.generation = u64::MAX;
        let execution = inner.state.endpoint_catalog.services["default__api"].backends[0]
            .execution
            .clone()
            .unwrap();
        let before = serde_json::to_value(&inner.state).unwrap();
        assert!(matches!(
            inner.apply_request(&retire_endpoint("producer", &execution)),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
    }

    #[tokio::test]
    async fn producer_retirement_and_delayed_report_fences_survive_raft_snapshot() {
        let mut sm = CouncilStateMachine::new();
        let catalog = withdrawal_fixture_catalogue();
        let execution = catalog.services["default__api"].backends[0]
            .execution
            .clone()
            .unwrap();
        let retirement = retire_endpoint("producer", &execution);
        // Never-published executions must also acquire a fence before addresses can be reused.
        let responses = sm
            .apply_fixture(vec![normal_entry(1, 1, retirement.clone())])
            .await
            .unwrap();
        released(Some(responses[0].clone()), true);
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let responses = restored
            .apply_fixture(vec![
                normal_entry(
                    1,
                    2,
                    publication_from(
                        &crate::onion::catalog::EndpointCatalog::default(),
                        0,
                        catalog,
                    ),
                ),
                normal_entry(1, 3, retirement),
            ])
            .await
            .unwrap();
        assert!(matches!(responses[0], CouncilResponse::Refused { .. }));
        released(Some(responses[1].clone()), true);
    }

    fn endpoint_receipt(node_id: &str, generation: u64) -> RaftRequest {
        serde_json::from_value(serde_json::json!({
            "AcknowledgeEndpointWithdrawal": {"node_id": node_id, "generation": generation}
        }))
        .unwrap()
    }

    #[test]
    fn endpoint_receipts_refuse_invalid_identities_and_nonhistorical_generations_atomically() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        let first = withdrawal_fixture_catalogue();
        for (expected_generation, catalog) in [first, Default::default()].into_iter().enumerate() {
            assert!(
                inner
                    .apply_request(&publication(
                        &inner.state,
                        expected_generation as u64,
                        catalog
                    ))
                    .is_none()
            );
        }
        assert!(matches!(
            inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: "retired".into(),
                retired_by: "operator".into(),
                reason: "fenced".into(),
                retired_at_unix_ms: 1,
                membership_log_id: None,
            }),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        let original = serde_json::to_value(&inner.state).unwrap();
        for (node, generation) in [
            ("reader", 0),
            ("reader", 2),
            ("reader", u64::MAX),
            ("unregistered", 1),
            ("retired", 1),
            ("../reader", 1),
        ] {
            assert!(
                matches!(
                    inner.apply_request(&endpoint_receipt(node, generation)),
                    Some(CouncilResponse::Refused { .. })
                ),
                "{node}/{generation} must refuse"
            );
            assert_eq!(serde_json::to_value(&inner.state).unwrap(), original);
        }
    }

    #[tokio::test]
    async fn endpoint_receipts_survive_snapshot_and_replay_without_discharging_other_consumers() {
        let mut sm = CouncilStateMachine::new();
        let requests = [
            RaftRequest::RegisterEndpointConsumer {
                node_id: "reader".into(),
            },
            RaftRequest::RegisterEndpointConsumer {
                node_id: "offline".into(),
            },
            publication_from(
                &crate::onion::catalog::EndpointCatalog::default(),
                0,
                withdrawal_fixture_catalogue(),
            ),
            publication_from(
                &withdrawal_fixture_catalogue(),
                1,
                crate::onion::catalog::EndpointCatalog::default(),
            ),
            endpoint_receipt("reader", 1),
        ];
        for (index, request) in requests.into_iter().enumerate() {
            let response = sm
                .apply_fixture(vec![normal_entry(1, index as u64 + 1, request)])
                .await
                .unwrap();
            assert!(matches!(response[0], CouncilResponse::Applied { .. }));
        }
        let before = sm.desired_state().await;
        assert_eq!(
            before.endpoint_withdrawals.pending[&1].consumers,
            std::collections::BTreeSet::from(["offline".into()])
        );
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let response = restored
            .apply_fixture(vec![normal_entry(2, 6, endpoint_receipt("reader", 1))])
            .await
            .unwrap();
        assert!(matches!(response[0], CouncilResponse::Applied { .. }));
        let replayed = restored.desired_state().await;
        assert_eq!(replayed.endpoint_withdrawals, before.endpoint_withdrawals);
        assert_eq!(replayed.endpoint_consumers, before.endpoint_consumers);
        let response = restored
            .apply_fixture(vec![normal_entry(2, 7, endpoint_receipt("offline", 1))])
            .await
            .unwrap();
        assert!(matches!(response[0], CouncilResponse::Applied { .. }));
        let after = restored.desired_state().await;
        assert!(after.endpoint_withdrawals.pending.is_empty());
        assert_eq!(after.endpoint_withdrawals.generation, 2);
        assert_eq!(after.endpoint_consumers, before.endpoint_consumers);
        assert!(after.endpoint_catalog.is_empty());
    }

    #[test]
    fn endpoint_publication_generation_rejects_old_and_future_writers_atomically() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        let first = withdrawal_fixture_catalogue();
        assert!(
            inner
                .apply_request(&publication(&inner.state, 0, first.clone()))
                .is_none()
        );
        let mut second = first.clone();
        second.services.get_mut("default__api").unwrap().backends[0].host_port = 30002;
        assert!(
            inner
                .apply_request(&publication(&inner.state, 1, second.clone()))
                .is_none()
        );
        assert_eq!(inner.state.endpoint_withdrawals.pending.len(), 1);
        let before = serde_json::to_value(&inner.state).unwrap();
        let mut candidate = second;
        candidate.services.get_mut("default__api").unwrap().backends[0].host_port = 30003;
        for expected_generation in [1, 3] {
            assert!(matches!(
                inner.apply_request(&publication(
                    &inner.state,
                    expected_generation,
                    candidate.clone()
                )),
                Some(CouncilResponse::Refused { .. })
            ));
            assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
        }
    }

    #[test]
    fn endpoint_publication_generation_requires_current_evidence_even_for_noops() {
        let mut inner = StateMachineInner::default();
        assert!(matches!(
            inner.apply_request(&publication(
                &inner.state,
                1,
                crate::onion::catalog::EndpointCatalog::default()
            )),
            Some(CouncilResponse::Refused { .. })
        ));
        let first = withdrawal_fixture_catalogue();
        let request = publication_from(
            &crate::onion::catalog::EndpointCatalog::default(),
            0,
            first.clone(),
        );
        assert!(inner.apply_request(&request).is_none());
        let before = serde_json::to_value(&inner.state).unwrap();
        assert!(matches!(
            inner.apply_request(&request),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
        assert!(
            inner
                .apply_request(&publication(&inner.state, 1, first))
                .is_none()
        );
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
    }

    #[tokio::test]
    async fn endpoint_publication_generation_survives_snapshot_for_stale_noop_refusal() {
        let mut sm = CouncilStateMachine::new();
        let request = publication_from(
            &crate::onion::catalog::EndpointCatalog::default(),
            0,
            withdrawal_fixture_catalogue(),
        );
        let applied = sm
            .apply_fixture(vec![normal_entry(1, 1, request.clone())])
            .await
            .unwrap();
        assert!(matches!(applied[0], CouncilResponse::Applied { .. }));
        let original = sm.desired_state().await;
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let response = restored
            .apply_fixture(vec![normal_entry(2, 2, request)])
            .await
            .unwrap();
        assert!(matches!(response[0], CouncilResponse::Refused { .. }));
        let state = restored.desired_state().await;
        assert_eq!(state.endpoint_catalog, original.endpoint_catalog);
        assert_eq!(state.endpoint_withdrawals, original.endpoint_withdrawals);
    }

    #[test]
    fn endpoint_publication_generation_observes_decommission_changes() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        let first = withdrawal_fixture_catalogue();
        assert!(
            inner
                .apply_request(&publication(&inner.state, 0, first.clone()))
                .is_none()
        );
        let request = RaftRequest::DecommissionNode {
            node_id: "producer".into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 10,
            membership_log_id: None,
        };
        assert!(matches!(
            inner.apply_request(&request),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        assert_eq!(inner.state.endpoint_withdrawals.generation, 2);
        let mut candidate = first;
        let backend = &mut candidate.services.get_mut("default__api").unwrap().backends[0];
        backend.node_id = "replacement".into();
        backend.node_ip = "10.0.0.2".parse().unwrap();
        let before = serde_json::to_value(&inner.state).unwrap();
        assert!(matches!(
            inner.apply_request(&publication(&inner.state, 1, candidate.clone())),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
        assert!(
            inner
                .apply_request(&publication(&inner.state, 2, candidate))
                .is_none()
        );
        assert_eq!(inner.state.endpoint_withdrawals.generation, 3);
        assert_eq!(
            inner.state.endpoint_withdrawals.pending,
            serde_json::from_value::<DesiredState>(before)
                .unwrap()
                .endpoint_withdrawals
                .pending
        );
    }

    #[tokio::test]
    async fn endpoint_withdrawals_survive_raft_snapshot_and_fenced_consumer_retirement() {
        let mut sm = CouncilStateMachine::new();
        let catalogue = withdrawal_fixture_catalogue();
        let requests = [
            RaftRequest::RegisterEndpointConsumer {
                node_id: "offline".into(),
            },
            RaftRequest::RegisterEndpointConsumer {
                node_id: "survivor".into(),
            },
            publication_from(
                &crate::onion::catalog::EndpointCatalog::default(),
                0,
                catalogue.clone(),
            ),
            publication_from(
                &catalogue,
                1,
                crate::onion::catalog::EndpointCatalog::default(),
            ),
            RaftRequest::RegisterEndpointConsumer {
                node_id: "late-reader".into(),
            },
        ];
        for (index, request) in requests.into_iter().enumerate() {
            let responses = sm
                .apply_fixture(vec![normal_entry(1, index as u64 + 1, request)])
                .await
                .unwrap();
            assert!(matches!(responses[0], CouncilResponse::Applied { .. }));
        }
        let original = sm.desired_state().await.endpoint_withdrawals;
        assert_eq!(original.generation, 2);
        assert_eq!(
            original.pending[&1].consumers,
            std::collections::BTreeSet::from(["offline".into(), "survivor".into()])
        );
        assert_eq!(
            original.pending[&1].services["default__api"].service,
            catalogue.services["default__api"]
        );
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(
            restored.desired_state().await.endpoint_withdrawals,
            original
        );
        let request = RaftRequest::DecommissionNode {
            node_id: "offline".into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 10,
            membership_log_id: None,
        };
        let first = restored
            .apply_fixture(vec![normal_entry(1, 6, request.clone())])
            .await
            .unwrap();
        assert!(matches!(
            first[0],
            CouncilResponse::NodeDecommissioned { .. }
        ));
        let after = restored.desired_state().await.endpoint_withdrawals;
        assert_eq!(
            after.pending[&1].consumers,
            std::collections::BTreeSet::from(["survivor".into()])
        );
        assert_eq!(after.generation, 2);
        assert_eq!(
            restored
                .apply_fixture(vec![normal_entry(1, 7, request)])
                .await
                .unwrap(),
            first
        );
        assert_eq!(restored.desired_state().await.endpoint_withdrawals, after);
    }

    #[test]
    fn endpoint_withdrawals_on_decommission_retain_other_consumers_of_the_fenced_producer() {
        let mut inner = StateMachineInner::default();
        for node in ["producer", "reader"] {
            inner.apply_request(&RaftRequest::RegisterEndpointConsumer {
                node_id: node.into(),
            });
        }
        let catalogue = withdrawal_fixture_catalogue();
        inner.apply_request(&publication(&inner.state, 0, catalogue.clone()));
        let request = RaftRequest::DecommissionNode {
            node_id: "producer".into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 10,
            membership_log_id: None,
        };
        assert!(matches!(
            inner.apply_request(&request),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        let pending = &inner.state.endpoint_withdrawals.pending[&1];
        assert_eq!(
            pending.consumers,
            std::collections::BTreeSet::from(["reader".into()])
        );
        assert_eq!(
            pending.services["default__api"].service,
            catalogue.services["default__api"]
        );
        assert!(!pending.services["default__api"].retire_vip);
        assert!(
            inner.state.endpoint_catalog.services["default__api"]
                .backends
                .is_empty()
        );
    }

    #[test]
    fn retired_vip_publication_is_refused_without_changing_committed_state() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        let original = withdrawal_fixture_catalogue();
        inner.apply_request(&publication(&inner.state, 0, original.clone()));
        inner.apply_request(&publication(
            &inner.state,
            1,
            crate::onion::catalog::EndpointCatalog::default(),
        ));
        let before = serde_json::to_value(&inner.state).unwrap();
        assert!(matches!(
            inner.apply_request(&publication(&inner.state, 2, original)),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
    }

    #[test]
    fn endpoint_withdrawal_refusal_leaves_publication_and_decommission_atomic() {
        let mut inner = StateMachineInner::default();
        inner.state.endpoint_consumers.insert("reader".into());
        inner.state.endpoint_catalog = withdrawal_fixture_catalogue().into();
        inner.state.endpoint_withdrawals.generation = u64::MAX;
        let before = serde_json::to_value(&inner.state).unwrap();
        for request in [
            publication(
                &inner.state,
                u64::MAX,
                crate::onion::catalog::EndpointCatalog::default(),
            ),
            RaftRequest::DecommissionNode {
                node_id: "producer".into(),
                retired_by: "operator".into(),
                reason: "powered off".into(),
                retired_at_unix_ms: 10,
                membership_log_id: None,
            },
        ] {
            assert!(matches!(
                inner.apply_request(&request),
                Some(CouncilResponse::Refused { .. })
            ));
            assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
        }
    }

    /// Z6.7: a stopped laptop node was still owed every withdrawal, so no
    /// producer on the surviving nodes could release an address until it came
    /// back. A lapsed consumer's discharge frees exactly its own obligations.
    #[test]
    fn discharging_a_lapsed_consumer_releases_only_its_confirmations() {
        let mut inner = StateMachineInner::default();
        for node in ["stopped", "survivor"] {
            inner.apply_request(&RaftRequest::RegisterEndpointConsumer {
                node_id: node.into(),
            });
        }
        let original = withdrawal_fixture_catalogue();
        inner.apply_request(&publication(&inner.state, 0, original));
        inner.apply_request(&publication(
            &inner.state,
            1,
            crate::onion::catalog::EndpointCatalog::default(),
        ));
        assert_eq!(
            inner.state.endpoint_withdrawals.pending[&1].consumers,
            std::collections::BTreeSet::from(["stopped".into(), "survivor".into()])
        );

        assert!(matches!(
            inner.apply_request(&RaftRequest::DischargeEndpointConsumer {
                node_id: "stopped".into(),
            }),
            None | Some(CouncilResponse::Applied { .. })
        ));
        assert_eq!(
            inner.state.endpoint_consumers,
            std::collections::BTreeSet::from(["survivor".into()])
        );
        assert_eq!(
            inner.state.endpoint_withdrawals.pending[&1].consumers,
            std::collections::BTreeSet::from(["survivor".into()]),
            "the survivor still owes its own receipt"
        );
        // Discharge is not retirement: the node may come back and register.
        assert!(
            !inner
                .state
                .security_state
                .crl
                .retired_nodes
                .contains_key("stopped")
        );
        assert!(!matches!(
            inner.apply_request(&RaftRequest::RegisterEndpointConsumer {
                node_id: "stopped".into(),
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.state.endpoint_consumers.contains("stopped"));
        assert!(
            !inner.state.endpoint_withdrawals.pending[&1]
                .consumers
                .contains("stopped"),
            "re-registering doesn't resurrect a discharged obligation"
        );

        // The last consumer's discharge completes the generation.
        inner.apply_request(&RaftRequest::DischargeEndpointConsumer {
            node_id: "survivor".into(),
        });
        assert!(inner.state.endpoint_withdrawals.pending.is_empty());
        // Unknown and invalid identities change nothing.
        let before = serde_json::to_value(&inner.state).unwrap();
        inner.apply_request(&RaftRequest::DischargeEndpointConsumer {
            node_id: "never-registered".into(),
        });
        assert!(matches!(
            inner.apply_request(&RaftRequest::DischargeEndpointConsumer {
                node_id: String::new(),
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
    }

    #[tokio::test]
    async fn endpoint_consumers_survive_snapshot_and_require_explicit_decommission() {
        let mut sm = CouncilStateMachine::new();
        for (index, node) in ["offline", "survivor", "offline"].into_iter().enumerate() {
            let responses = sm
                .apply_fixture(vec![normal_entry(
                    1,
                    index as u64 + 1,
                    RaftRequest::RegisterEndpointConsumer {
                        node_id: node.into(),
                    },
                )])
                .await
                .unwrap();
            assert!(matches!(responses[0], CouncilResponse::Applied { .. }));
        }
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(
            restored.desired_state().await.endpoint_consumers,
            std::collections::BTreeSet::from(["offline".into(), "survivor".into()])
        );
        let request = RaftRequest::DecommissionNode {
            node_id: "offline".into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 10,
            membership_log_id: None,
        };
        let response = restored
            .apply_fixture(vec![normal_entry(1, 4, request.clone())])
            .await
            .unwrap();
        assert!(matches!(
            response[0],
            CouncilResponse::NodeDecommissioned { .. }
        ));
        assert_eq!(
            restored.desired_state().await.endpoint_consumers,
            std::collections::BTreeSet::from(["survivor".into()])
        );
        let repeated = restored
            .apply_fixture(vec![normal_entry(1, 5, request)])
            .await
            .unwrap();
        assert_eq!(repeated, response);
        assert!(
            restored
                .desired_state()
                .await
                .security_state
                .crl
                .retired_nodes["offline"]
                .released_endpoint_consumer
        );
        let refused = restored
            .apply_fixture(vec![normal_entry(
                1,
                6,
                RaftRequest::RegisterEndpointConsumer {
                    node_id: "offline".into(),
                },
            )])
            .await
            .unwrap();
        assert!(matches!(refused[0], CouncilResponse::Refused { .. }));
    }

    #[test]
    fn endpoint_consumer_registration_is_bounded_and_never_evicts_existing_owners() {
        let mut inner = StateMachineInner::default();
        for node in ["", "invalid\nidentity"] {
            assert!(matches!(
                inner.apply_request(&RaftRequest::RegisterEndpointConsumer {
                    node_id: node.into()
                }),
                Some(CouncilResponse::Refused { .. })
            ));
        }
        inner.state.endpoint_consumers = (0..65_536).map(|n| format!("worker-{n}")).collect();
        assert!(matches!(
            inner.apply_request(&RaftRequest::RegisterEndpointConsumer {
                node_id: "overflow".into()
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(
            inner
                .apply_request(&RaftRequest::RegisterEndpointConsumer {
                    node_id: "worker-0".into()
                })
                .is_none()
        );
        assert_eq!(inner.state.endpoint_consumers.len(), 65_536);
        assert!(!inner.state.endpoint_consumers.contains("overflow"));
    }

    #[tokio::test]
    async fn apply_publish_endpoints_replaces_catalogue() {
        use crate::onion::catalog::{CatalogBackend, EndpointCatalog};
        use crate::onion::service_id::ServiceId;

        let mut sm = CouncilStateMachine::new();
        // Two same-named apps in different namespaces must both land in the
        // replicated catalogue, with distinct VIPs (the D3 fix, cluster-wide).
        let catalog = EndpointCatalog::rebuild([
            (
                ServiceId::new("default", "api"),
                3000,
                vec![CatalogBackend {
                    execution: None,
                    node_id: "node-a".to_string(),
                    node_ip: std::net::Ipv4Addr::new(10, 0, 0, 1),
                    host_port: 30001,
                    healthy: true,
                }],
            ),
            (
                ServiceId::new("payments", "api"),
                3000,
                vec![CatalogBackend {
                    execution: None,
                    node_id: "node-b".to_string(),
                    node_ip: std::net::Ipv4Addr::new(10, 0, 0, 2),
                    host_port: 30002,
                    healthy: true,
                }],
            ),
        ])
        .unwrap();
        let entry = normal_entry(
            1,
            1,
            publication_from(&EndpointCatalog::default(), 0, catalog),
        );
        sm.apply_fixture(vec![entry]).await.unwrap();

        let state = sm.desired_state().await;
        let d = state
            .endpoint_catalog
            .resolve(&ServiceId::new("default", "api"))
            .unwrap();
        let p = state
            .endpoint_catalog
            .resolve(&ServiceId::new("payments", "api"))
            .unwrap();
        assert_ne!(
            d.vip, p.vip,
            "cluster catalogue shared a VIP across namespaces"
        );
        assert_eq!(d.backends[0].node_id, "node-a");
        assert_eq!(p.backends[0].node_id, "node-b");

        // A later publish replaces the catalogue (leader is authoritative):
        // the services it doesn't name any more are removed.
        let replacement =
            EndpointCatalog::rebuild([(ServiceId::new("default", "web"), 80, vec![])]).unwrap();
        let entry2 = normal_entry(2, 1, publication(&state, 1, replacement));
        sm.apply_fixture(vec![entry2]).await.unwrap();
        let state = sm.desired_state().await;
        assert!(
            state
                .endpoint_catalog
                .resolve(&ServiceId::new("default", "api"))
                .is_none(),
            "stale service survived a wholesale republish"
        );
        assert!(
            state
                .endpoint_catalog
                .resolve(&ServiceId::new("default", "web"))
                .is_some()
        );
    }

    #[tokio::test]
    async fn apply_config_set_updates_config() {
        let mut sm = CouncilStateMachine::new();
        let entry = normal_entry(
            1,
            1,
            RaftRequest::ConfigSet {
                key: "max_apps".to_string(),
                value: "100".to_string(),
            },
        );
        sm.apply_fixture(vec![entry]).await.unwrap();

        let state = sm.desired_state().await;
        assert_eq!(state.config.get("max_apps").unwrap(), "100");
    }

    #[tokio::test]
    async fn apply_noop_changes_nothing() {
        let mut sm = CouncilStateMachine::new();
        let entry = normal_entry(1, 1, RaftRequest::Noop);
        let responses = sm.apply_fixture(vec![entry]).await.unwrap();
        assert_eq!(responses.len(), 1);

        let state = sm.desired_state().await;
        assert!(state.apps.is_empty());
        assert!(state.scheduling.is_empty());
        assert!(state.config.is_empty());
    }

    #[tokio::test]
    async fn applied_state_returns_last_applied() {
        let mut sm = CouncilStateMachine::new();

        let (last_applied, _) = sm.applied_state().await.unwrap();
        assert!(last_applied.is_none());

        let entry = normal_entry(1, 5, RaftRequest::Noop);
        sm.apply_fixture(vec![entry]).await.unwrap();

        let (last_applied, _) = sm.applied_state().await.unwrap();
        assert_eq!(last_applied, Some(log_id(1, 5)));
    }

    #[tokio::test]
    async fn snapshot_round_trip() {
        let mut sm = CouncilStateMachine::new();

        // Apply some state.
        let entries = vec![
            normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: AppId::new("web", "prod"),
                    spec: Box::new(default_spec()),
                },
            ),
            normal_entry(
                1,
                2,
                RaftRequest::ConfigSet {
                    key: "region".to_string(),
                    value: "us-east".to_string(),
                },
            ),
        ];
        sm.apply_fixture(entries).await.unwrap();

        // Build snapshot.
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        assert_eq!(snapshot.meta.last_log_id, Some(log_id(1, 2)));

        // Deserialise the snapshot data and verify.
        let mut data = Vec::new();
        let mut cursor = *snapshot.snapshot;
        cursor.read_to_end(&mut data).unwrap();
        let restored: DesiredState = serde_json::from_slice(&data).unwrap();
        assert!(restored.apps.contains_key(&AppId::new("web", "prod")));
        assert_eq!(restored.config.get("region").unwrap(), "us-east");
    }

    #[tokio::test]
    async fn apply_membership_entry_updates_membership() {
        let mut sm = CouncilStateMachine::new();

        let membership = Membership::new(
            vec![std::collections::BTreeSet::from([1, 2, 3])],
            None::<std::collections::BTreeSet<u64>>,
        );
        let entry = openraft::Entry {
            log_id: log_id(1, 1),
            payload: EntryPayload::Membership(membership.clone()),
        };

        let responses = sm.apply_fixture(vec![entry]).await.unwrap();
        assert_eq!(responses.len(), 1);
        assert!(matches!(
            responses[0],
            CouncilResponse::Applied { log_index: 1 }
        ));

        let (last_applied, stored_membership) = sm.applied_state().await.unwrap();
        assert_eq!(last_applied, Some(log_id(1, 1)));
        assert_eq!(
            stored_membership.membership().get_joint_config().len(),
            membership.get_joint_config().len()
        );
    }

    /// #426: a learner joining after the snapshot was built must be told
    /// the log position the snapshot holds, not where the live state has
    /// moved on to since. Otherwise it records entries it never received.
    #[tokio::test]
    async fn current_snapshot_describes_its_own_contents_not_the_live_state() {
        let mut sm = CouncilStateMachine::new();
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::ConfigSet {
                key: "in-snapshot".to_string(),
                value: "yes".to_string(),
            },
        )])
        .await
        .unwrap();
        let mut builder = sm.get_snapshot_builder().await;
        builder.build_snapshot().await.unwrap();

        // The live state moves on past the snapshot.
        sm.apply_fixture(vec![normal_entry(
            1,
            2,
            RaftRequest::ConfigSet {
                key: "after-snapshot".to_string(),
                value: "yes".to_string(),
            },
        )])
        .await
        .unwrap();

        let current = sm.get_current_snapshot().await.unwrap().unwrap();
        assert_eq!(current.meta.last_log_id, Some(log_id(1, 1)));
        let mut data = Vec::new();
        let mut cursor = *current.snapshot;
        cursor.read_to_end(&mut data).unwrap();
        let held: DesiredState = serde_json::from_slice(&data).unwrap();
        assert!(held.config.contains_key("in-snapshot"));
        assert!(!held.config.contains_key("after-snapshot"));
    }

    /// Encoding a big desired state takes seconds on a slow CPU. If the
    /// builder held the state lock meanwhile, every apply, and so every
    /// council write, waited behind it, long enough to hit the write
    /// timeout. It encodes a copy instead and locks only to store it.
    #[tokio::test]
    async fn a_snapshot_build_leaves_the_state_lock_free_while_it_encodes() {
        let sm = CouncilStateMachine::new();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut builder = MemSnapshotBuilder {
            inner: Arc::clone(&sm.inner),
            lock_free_while_encoding: Some(Arc::clone(&flag)),
        };
        builder.build_snapshot().await.unwrap();
        assert!(
            flag.load(std::sync::atomic::Ordering::SeqCst),
            "the builder held the state lock while it encoded"
        );
    }

    #[tokio::test]
    async fn get_current_snapshot_returns_none_initially() {
        let mut sm = CouncilStateMachine::new();
        assert!(sm.get_current_snapshot().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn install_snapshot_replaces_state() {
        let mut sm = CouncilStateMachine::new();

        // Apply initial state.
        let entry = normal_entry(
            1,
            1,
            RaftRequest::AppSpec {
                app_id: AppId::new("old", "default"),
                spec: Box::new(default_spec()),
            },
        );
        sm.apply_fixture(vec![entry]).await.unwrap();

        // Build a new DesiredState to install.
        let mut new_state = DesiredState::default();
        new_state
            .apps
            .insert(AppId::new("new", "prod"), default_spec());
        new_state
            .config
            .insert("installed".to_string(), "true".to_string());
        let data = serde_json::to_vec(&new_state).unwrap();

        let meta = SnapshotMeta {
            last_log_id: Some(log_id(2, 10)),
            last_membership: StoredMembership::new(
                None,
                Membership::new(vec![], None::<std::collections::BTreeSet<u64>>),
            ),
            snapshot_id: "test-snap".to_string(),
        };

        sm.install_snapshot(&meta, Box::new(Cursor::new(data)))
            .await
            .unwrap();

        let state = sm.desired_state().await;
        // Old state gone, new state present.
        assert!(!state.apps.contains_key(&AppId::new("old", "default")));
        assert!(state.apps.contains_key(&AppId::new("new", "prod")));
        assert_eq!(state.config.get("installed").unwrap(), "true");
        assert_eq!(state.last_applied_log, Some(log_id(2, 10)));
    }

    // -- Pickle state machine tests ------------------------------------------

    fn test_digest(suffix: &str) -> crate::pickle::types::Digest {
        crate::pickle::types::Digest(format!("sha256:{suffix:0>64}"))
    }

    fn test_manifest_commit() -> crate::pickle::types::ManifestCommit {
        crate::pickle::types::ManifestCommit {
            observed_gc_generation: 0,
            manifest: crate::pickle::types::ImageManifest {
                digest: test_digest("m1"),
                config: crate::pickle::types::LayerDescriptor {
                    digest: test_digest("cfg"),
                    size: 512,
                    media_type: String::new(),
                    platform: None,
                },
                layers: vec![crate::pickle::types::LayerDescriptor {
                    digest: test_digest("layer1"),
                    size: 4096,
                    media_type: String::new(),
                    platform: None,
                }],
                repository: "myapp".to_string(),
                tags: std::collections::BTreeSet::new(),
                total_size: 4608,
                pushed_at: std::time::SystemTime::UNIX_EPOCH,
                pushed_by: 1,
                signature: None,
            },
            tag: "latest".to_string(),
            holder_nodes: std::collections::BTreeSet::from([1, 2]),
        }
    }

    #[test]
    fn a_delayed_manifest_cannot_publish_across_a_gc_generation() {
        let mut inner = StateMachineInner::default();
        let report = crate::pickle::types::GcReport {
            node_id: 1,
            deleted_layers: vec![test_digest("orphan")],
        };
        assert!(
            matches!(inner.apply_request(&RaftRequest::GcReport(report)), Some(CouncilResponse::GcApproved { approved }) if approved.len() == 1)
        );
        let mut commit = serde_json::to_value(test_manifest_commit()).unwrap();
        commit["holder_nodes"] = serde_json::json!([1]);
        commit["observed_gc_generation"] = serde_json::json!(0);
        let request: RaftRequest =
            serde_json::from_value(serde_json::json!({ "ManifestCommit": commit })).unwrap();
        assert!(
            matches!(
                inner.apply_request(&request),
                Some(CouncilResponse::RegistryPublicationStale)
            ),
            "a publication verified before GC must not restore its old holdings"
        );
        assert!(inner.state.manifest_catalog.manifests.is_empty());
    }

    #[test]
    fn exhausted_gc_generation_refuses_without_mutating_the_catalogue() {
        let mut inner = StateMachineInner::default();
        let mut encoded = serde_json::to_value(&inner.state).unwrap();
        encoded["registry_gc_generations"] = serde_json::json!({"1": u64::MAX});
        inner.state = serde_json::from_value(encoded).unwrap();
        let before = serde_json::to_value(&inner.state.manifest_catalog).unwrap();
        let report = crate::pickle::types::GcReport {
            node_id: 1,
            deleted_layers: vec![test_digest("orphan")],
        };
        assert!(
            matches!(
                inner.apply_request(&RaftRequest::GcReport(report)),
                Some(CouncilResponse::Refused { .. })
            ),
            "collection needs a fresh fencing generation before it can delete bytes"
        );
        assert_eq!(
            serde_json::to_value(&inner.state.manifest_catalog).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn gc_generation_survives_snapshot_and_only_advances_for_approved_deletions() {
        let mut sm = CouncilStateMachine::new();
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::GcReport(crate::pickle::types::GcReport {
                node_id: 1,
                deleted_layers: vec![test_digest("orphan")],
            }),
        )])
        .await
        .unwrap();
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(
            restored.desired_state().await.registry_gc_generations[&1],
            1
        );
        let mut commit = test_manifest_commit();
        commit.holder_nodes = std::collections::BTreeSet::from([1]);
        let refused = restored
            .apply_fixture(vec![normal_entry(
                1,
                2,
                RaftRequest::ManifestCommit(commit.clone()),
            )])
            .await
            .unwrap();
        assert!(matches!(
            refused[0],
            CouncilResponse::RegistryPublicationStale
        ));
        commit.observed_gc_generation = 1;
        let digest = commit.manifest.digest.clone();
        let accepted = restored
            .apply_fixture(vec![normal_entry(
                1,
                3,
                RaftRequest::ManifestCommit(commit),
            )])
            .await
            .unwrap();
        assert!(matches!(accepted[0], CouncilResponse::Applied { .. }));
        let response = restored
            .apply_fixture(vec![normal_entry(
                1,
                4,
                RaftRequest::GcReport(crate::pickle::types::GcReport {
                    node_id: 1,
                    deleted_layers: vec![digest],
                }),
            )])
            .await
            .unwrap();
        assert!(
            matches!(&response[0], CouncilResponse::GcApproved { approved } if approved.is_empty())
        );
        assert_eq!(
            restored.desired_state().await.registry_gc_generations[&1],
            1
        );
    }

    #[tokio::test]
    async fn apply_manifest_commit_updates_catalog() {
        let mut sm = CouncilStateMachine::new();
        let commit = test_manifest_commit();
        let entry = normal_entry(1, 1, RaftRequest::ManifestCommit(commit));

        sm.apply_fixture(vec![entry]).await.unwrap();

        let state = sm.desired_state().await;
        let found = state
            .manifest_catalog
            .get_manifest_by_tag("myapp", "latest");
        assert!(found.is_some());
        assert_eq!(found.unwrap().repository, "myapp");
    }

    #[tokio::test]
    async fn repository_ownership_survives_snapshot_and_independent_tag_retirement() {
        let mut state_machine = CouncilStateMachine::new();
        let original = test_manifest_commit();
        let mut copy = original.clone();
        copy.manifest.repository = "team-copy/app".into();
        state_machine
            .apply_fixture(vec![
                normal_entry(1, 1, RaftRequest::ManifestCommit(original)),
                normal_entry(1, 2, RaftRequest::ManifestCommit(copy)),
            ])
            .await
            .unwrap();
        assert_eq!(
            state_machine
                .desired_state()
                .await
                .manifest_catalog
                .manifests
                .len(),
            2
        );
        let mut builder = state_machine.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        restored
            .apply_fixture(vec![normal_entry(
                1,
                3,
                RaftRequest::DeleteTag(crate::pickle::types::DeleteTag {
                    repository: "team-copy/app".into(),
                    tag: "latest".into(),
                    deleted_at_unix_ms: 1,
                }),
            )])
            .await
            .unwrap();
        let state = restored.desired_state().await;
        // Deleting the tag untags only the copy; expiry removes it later.
        assert_eq!(state.manifest_catalog.manifests.len(), 2);
        assert!(
            state
                .manifest_catalog
                .get_manifest_by_tag("team-copy/app", "latest")
                .is_none()
        );
        let retained = state
            .manifest_catalog
            .get_manifest_by_tag("myapp", "latest")
            .unwrap();
        assert_eq!(retained.repository, "myapp");
        assert_eq!(
            retained.tags,
            std::collections::BTreeSet::from(["latest".into()])
        );
    }

    /// #2419: `relish upgrade` uploads the new binary once, as a bare blob no
    /// manifest tracks, and nodes fetch it only when their turn comes. While
    /// the upgrade is active (paused included) the arbiter refuses to let
    /// GC delete it; once the upgrade has gone it's an ordinary orphan.
    #[test]
    fn gc_arbitration_refuses_the_binary_of_an_active_upgrade() {
        let mut inner = StateMachineInner::default();
        let binary = test_digest("b1");
        let other = test_digest("o1");
        let mut upgrade = upgrade_state("up-1");
        upgrade.binaries = vec![crate::upgrade::types::PlatformBinary {
            platform: "linux-x86_64".into(),
            sha256: binary.as_str().trim_start_matches("sha256:").into(),
            embedded_signature: String::new(),
            external_signature: None,
        }];
        upgrade.phase = crate::upgrade::types::ClusterUpgradePhase::Paused {
            reason: "node 5 failed its health check".into(),
        };
        inner.state.active_upgrade = Some(upgrade);
        let report = || {
            RaftRequest::GcReport(crate::pickle::types::GcReport {
                node_id: 1,
                deleted_layers: vec![binary.clone(), other.clone()],
            })
        };
        assert_eq!(
            inner.apply_request(&report()),
            Some(CouncilResponse::GcApproved {
                approved: vec![other.clone()]
            })
        );
        inner.state.active_upgrade = None;
        assert_eq!(
            inner.apply_request(&report()),
            Some(CouncilResponse::GcApproved {
                approved: vec![binary.clone(), other.clone()]
            })
        );
    }

    #[tokio::test]
    async fn apply_gc_report_removes_holder() {
        let mut sm = CouncilStateMachine::new();

        // First: set up layer locations
        let digest = test_digest("layer1");
        let update = crate::pickle::types::UpdateLayerLocations {
            updates: vec![(digest.clone(), std::collections::BTreeSet::from([1, 2, 3]))],
        };
        sm.inner
            .write()
            .await
            .state
            .manifest_catalog
            .apply_update_locations(&update);

        // Then: GC report removes node 2
        let report = crate::pickle::types::GcReport {
            node_id: 2,
            deleted_layers: vec![digest.clone()],
        };
        let responses = sm
            .apply_fixture(vec![normal_entry(1, 2, RaftRequest::GcReport(report))])
            .await
            .unwrap();

        // The deletion is safe (two holders remain), so it's approved.
        assert_eq!(
            responses[0],
            CouncilResponse::GcApproved {
                approved: vec![digest.clone()]
            }
        );
        let state = sm.desired_state().await;
        let holders = state.manifest_catalog.layer_holders(digest.as_str());
        assert_eq!(holders, std::collections::BTreeSet::from([1, 3]));
    }

    /// M2 regression: two nodes each holding one of two copies race to
    /// GC the same layer. The log serialises their reports; the first
    /// is approved, the second must be refused or the layer is lost.
    #[tokio::test]
    async fn gc_never_deletes_the_last_copy() {
        let mut sm = CouncilStateMachine::new();

        let digest = test_digest("precious");
        let update = crate::pickle::types::UpdateLayerLocations {
            updates: vec![(digest.clone(), std::collections::BTreeSet::from([1, 2]))],
        };
        sm.inner
            .write()
            .await
            .state
            .manifest_catalog
            .apply_update_locations(&update);

        // Both nodes nominate the layer, in log order.
        let report_from_1 = crate::pickle::types::GcReport {
            node_id: 1,
            deleted_layers: vec![digest.clone()],
        };
        let report_from_2 = crate::pickle::types::GcReport {
            node_id: 2,
            deleted_layers: vec![digest.clone()],
        };
        let responses = sm
            .apply_fixture(vec![
                normal_entry(1, 2, RaftRequest::GcReport(report_from_1)),
                normal_entry(1, 3, RaftRequest::GcReport(report_from_2)),
            ])
            .await
            .unwrap();

        // Node 1 wins the race; node 2's nomination is refused.
        assert_eq!(
            responses[0],
            CouncilResponse::GcApproved {
                approved: vec![digest.clone()]
            }
        );
        assert_eq!(
            responses[1],
            CouncilResponse::GcApproved { approved: vec![] }
        );

        // The sole remaining copy (node 2's) is still tracked.
        let state = sm.desired_state().await;
        let holders = state.manifest_catalog.layer_holders(digest.as_str());
        assert_eq!(holders, std::collections::BTreeSet::from([2]));
    }

    #[tokio::test]
    async fn apply_delete_tag_untags_the_manifest() {
        let mut sm = CouncilStateMachine::new();

        // Push a manifest with tag "latest"
        let commit = test_manifest_commit();
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::ManifestCommit(commit),
        )])
        .await
        .unwrap();

        // Delete the tag
        let delete = crate::pickle::types::DeleteTag {
            repository: "myapp".to_string(),
            tag: "latest".to_string(),
            deleted_at_unix_ms: 42,
        };
        sm.apply_fixture(vec![normal_entry(1, 2, RaftRequest::DeleteTag(delete))])
            .await
            .unwrap();

        let state = sm.desired_state().await;
        assert!(
            state
                .manifest_catalog
                .get_manifest_by_tag("myapp", "latest")
                .is_none()
        );
        let digest = test_manifest_commit().manifest.digest;
        assert_eq!(
            state.manifest_catalog.untagged_since("myapp", &digest),
            Some(42)
        );
    }

    /// #697: the leader's ExpireManifest removes an untagged manifest whose
    /// untagging it observed, and nothing else.
    #[test]
    fn expire_manifest_removes_an_untagged_unpinned_manifest() {
        let mut inner = StateMachineInner::default();
        let commit = test_manifest_commit();
        let digest = commit.manifest.digest.clone();
        inner.apply_request(&RaftRequest::ManifestCommit(commit));
        inner.apply_request(&RaftRequest::DeleteTag(crate::pickle::types::DeleteTag {
            repository: "myapp".into(),
            tag: "latest".into(),
            deleted_at_unix_ms: 42,
        }));

        let response = inner.apply_request(&RaftRequest::ExpireManifest(
            crate::pickle::types::ExpireManifest {
                repository: "myapp".into(),
                digest: digest.clone(),
                untagged_at_unix_ms: 42,
            },
        ));

        assert!(response.is_none(), "{response:?}");
        assert!(
            inner
                .state
                .manifest_catalog
                .get_repository_manifest("myapp", digest.as_str())
                .is_none()
        );
    }

    /// #2539: tag retention untags through Raft, and apply rechecks what
    /// pins the tag. An app that names it, or an active upgrade whose
    /// binary its image references, keeps it; with both gone, it goes.
    #[test]
    fn prune_tag_refuses_a_tag_an_app_or_an_upgrade_pins() {
        use crate::pickle::types::TagPins;
        let mut inner = StateMachineInner::default();
        let old = test_manifest_commit();
        let digest = old.manifest.digest.clone();
        inner.apply_request(&RaftRequest::ManifestCommit(old.clone()));
        let mut newer = old;
        newer.manifest.digest = test_digest("m2");
        newer.manifest.pushed_at =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60);
        newer.tag = "v2".into();
        inner.apply_request(&RaftRequest::ManifestCommit(newer));
        let plan = inner.state.manifest_catalog.tags_beyond_keep(
            std::num::NonZeroU32::MIN,
            120_000,
            &TagPins::default(),
        );
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].tag, "latest");
        let prune = || RaftRequest::PruneTag(plan[0].clone());

        inner.state.apps.insert(
            AppId::new("web", "prod"),
            AppSpec {
                image: Some("myapp".into()),
                ..default_spec()
            },
        );
        let response = inner.apply_request(&prune());
        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        inner.state.apps.clear();

        let mut upgrade = upgrade_state("up-1");
        upgrade.binaries = vec![crate::upgrade::types::PlatformBinary {
            platform: "linux-x86_64".into(),
            sha256: test_digest("cfg").hex().into(),
            embedded_signature: String::new(),
            external_signature: None,
        }];
        inner.state.active_upgrade = Some(upgrade);
        let response = inner.apply_request(&prune());
        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        inner.state.active_upgrade = None;

        assert_eq!(inner.apply_request(&prune()), None);
        assert!(
            inner
                .state
                .manifest_catalog
                .get_manifest_by_tag("myapp", "latest")
                .is_none()
        );
        assert_eq!(
            inner
                .state
                .manifest_catalog
                .untagged_since("myapp", &digest),
            Some(120_000)
        );
    }

    /// #697: an app in desired state that pins the digest keeps the
    /// manifest, however long it has been untagged.
    #[test]
    fn expire_manifest_refuses_a_digest_an_app_pins() {
        let mut inner = StateMachineInner::default();
        let commit = test_manifest_commit();
        let digest = commit.manifest.digest.clone();
        inner.apply_request(&RaftRequest::ManifestCommit(commit));
        inner.apply_request(&RaftRequest::DeleteTag(crate::pickle::types::DeleteTag {
            repository: "myapp".into(),
            tag: "latest".into(),
            deleted_at_unix_ms: 42,
        }));
        inner.state.apps.insert(
            AppId::new("web", "prod"),
            AppSpec {
                image: Some(format!("myapp:latest@{}", digest.as_str())),
                ..default_spec()
            },
        );

        let response = inner.apply_request(&RaftRequest::ExpireManifest(
            crate::pickle::types::ExpireManifest {
                repository: "myapp".into(),
                digest: digest.clone(),
                untagged_at_unix_ms: 42,
            },
        ));

        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        assert!(
            inner
                .state
                .manifest_catalog
                .get_repository_manifest("myapp", digest.as_str())
                .is_some()
        );
    }

    /// #692: a rollback target keeps its image, even once the app has moved
    /// on to another version: `relish rollback` must still be able to pull it.
    #[test]
    fn expire_manifest_refuses_a_digest_a_rollback_target_pins() {
        let mut inner = StateMachineInner::default();
        let commit = test_manifest_commit();
        let digest = commit.manifest.digest.clone();
        inner.apply_request(&RaftRequest::ManifestCommit(commit));
        inner.apply_request(&RaftRequest::DeleteTag(crate::pickle::types::DeleteTag {
            repository: "myapp".into(),
            tag: "latest".into(),
            deleted_at_unix_ms: 42,
        }));
        let app_id = AppId::new("web", "prod");
        let old = AppSpec {
            image: Some(format!("myapp:latest@{}", digest.as_str())),
            ..default_spec()
        };
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: Box::new(old.clone()),
        });
        inner.apply_request(&RaftRequest::RolloutReleased {
            app_id: app_id.clone(),
            spec: Box::new(old),
        });
        // The app now runs something else; only the rollback target names
        // the old digest.
        inner.apply_request(&RaftRequest::AppSpec {
            app_id,
            spec: Box::new(default_spec()),
        });

        let response = inner.apply_request(&RaftRequest::ExpireManifest(
            crate::pickle::types::ExpireManifest {
                repository: "myapp".into(),
                digest: digest.clone(),
                untagged_at_unix_ms: 42,
            },
        ));

        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        assert!(
            inner
                .state
                .manifest_catalog
                .get_repository_manifest("myapp", digest.as_str())
                .is_some()
        );
    }

    /// #697: a decommissioned node's copies never serve again, so it leaves
    /// every holder set and heal sees the image as under-replicated.
    #[test]
    fn decommission_prunes_the_node_from_registry_holder_sets() {
        let mut inner = StateMachineInner::default();
        let node = "gone-for-good";
        let mut commit = test_manifest_commit();
        commit.holder_nodes = std::collections::BTreeSet::from([
            1,
            crate::cluster::identity::raft_id_from_name(node),
        ]);
        let digests: Vec<_> = commit
            .manifest
            .referenced_digests()
            .into_iter()
            .cloned()
            .collect();
        inner.apply_request(&RaftRequest::ManifestCommit(commit));

        assert!(matches!(
            inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: node.into(),
                retired_by: "operator".into(),
                reason: "disk died".into(),
                retired_at_unix_ms: 20,
                membership_log_id: None,
            }),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));

        for digest in digests {
            assert_eq!(
                inner.state.manifest_catalog.layer_holders(digest.as_str()),
                std::collections::BTreeSet::from([1])
            );
        }
    }

    // --- SecurityState Raft tests ---

    #[test]
    fn apply_security_state_init_sets_cas() {
        let mut inner = StateMachineInner::default();
        let ss = crate::sesame::types::SecurityState {
            next_serial: 42,
            ..Default::default()
        };
        inner.apply_request(&RaftRequest::SecurityStateInit(Box::new(ss)));

        assert_eq!(inner.state.security_state.next_serial, 42);
    }

    /// #477: a recovered council already holds the restored security state
    /// (CAs, API and join tokens, the CRL). The node's init-time bootstrap
    /// file has CAs but no tokens; committing it on top wiped every token.
    #[test]
    fn security_state_init_never_replaces_an_initialised_security_state() {
        let mut inner = StateMachineInner::default();
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("restored", &[3; 32]).unwrap();
        inner.state.security_state = Shared::new(crate::sesame::types::SecurityState {
            certificate_authorities: vec![hierarchy.root.ca.clone()],
            api_tokens: vec![crate::sesame::types::ApiToken {
                fault_grant: None,
                name: "admin".to_string(),
                token_hash: vec![1],
                role: crate::sesame::types::ApiRole::Admin,
                kind: crate::sesame::types::TokenKind::Human,
                scope: crate::sesame::types::TokenScope::default(),
                expires_at: None,
                created_at: std::time::SystemTime::UNIX_EPOCH,
                previous_secret: None,
            }],
            next_serial: 900,
            ..Default::default()
        });
        let bootstrap = crate::sesame::types::SecurityState {
            certificate_authorities: vec![hierarchy.root.ca],
            next_serial: 2,
            ..Default::default()
        };
        let response = inner.apply_request(&RaftRequest::SecurityStateInit(Box::new(bootstrap)));
        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "a second security bootstrap must be refused, got {response:?}"
        );
        assert_eq!(inner.state.security_state.api_tokens.len(), 1);
        assert_eq!(inner.state.security_state.next_serial, 900);
    }

    fn test_age_keypair(
        scope: crate::sesame::types::AgeKeyScope,
        generation: u64,
        read_only: bool,
    ) -> crate::sesame::types::AgeKeypair {
        crate::sesame::types::AgeKeypair {
            scope,
            public_key: format!("pub-{generation}"),
            private_key_wrapped: crate::sesame::types::WrappedKey {
                ciphertext: Vec::new(),
                nonce: [0u8; 12],
                hkdf_salt: [0u8; 32],
                hkdf_info: "test".to_string(),
            },
            generation,
            read_only,
        }
    }

    #[test]
    fn finalize_secret_rotation_retires_old_keys_once_a_replacement_exists() {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        // Two rotations: gens 0 and 1 are read-only, gen 2 is active.
        for (generation, read_only) in [(0, true), (1, true), (2, false)] {
            inner
                .state
                .security_state
                .age_keypairs
                .push(test_age_keypair(
                    AgeKeyScope::ClusterWide,
                    generation,
                    read_only,
                ));
        }

        inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });

        let remaining: Vec<(u64, bool)> = inner
            .state
            .security_state
            .age_keypairs
            .iter()
            .map(|kp| (kp.generation, kp.read_only))
            .collect();
        // Every old generation is retired: nothing is sealed to gen 0 any
        // more, because the root CA backup is the operator's (#709).
        assert_eq!(remaining, [(2, false)]);
    }

    /// F04 R1 through the log: a Node CA rotation begins, a second one is
    /// refused, finalise is refused while a node still holds a leaf from the
    /// retiring CA, and goes through once that node's renewal is allocated.
    #[test]
    fn ca_rotation_through_the_log_waits_for_every_node_leaf() {
        use crate::sesame::types::{CaRole, CertificateAuthority, SerialNumber};
        let mut inner = StateMachineInner::default();
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("rotate", &[4; 32]).unwrap();
        inner.state.security_state = Shared::new(crate::sesame::types::SecurityState {
            certificate_authorities: vec![
                CertificateAuthority {
                    private_key_wrapped: None,
                    ..hierarchy.root.ca.clone()
                },
                hierarchy.node.ca.clone(),
            ],
            next_serial: 10,
            ..Default::default()
        });
        // node-a joins under generation 0.
        inner
            .state
            .security_state
            .join_tokens
            .push(crate::sesame::types::JoinToken {
                token_hash: [9; 32],
                node_id: "node-a".into(),
                expires_at: std::time::SystemTime::now() + std::time::Duration::from_secs(60),
                consumed: false,
                attestation_mode: crate::sesame::types::AttestationMode::None,
            });
        inner.apply_request(&RaftRequest::ConsumeJoinTokenForIssue {
            token_hash: [9; 32],
        });
        assert_eq!(
            inner.state.security_state.node_leaves["node-a"].ca_generation,
            0
        );

        let successor = |generation| {
            let generated = crate::sesame::ca::generate_intermediate_ca(
                CaRole::Node,
                "rotate",
                SerialNumber(50 + generation),
                hierarchy.root.ca.serial,
                &hierarchy.root.signing_keypair,
                &hierarchy.root.certificate_params,
                &[4; 32],
            )
            .unwrap();
            Box::new(CertificateAuthority {
                generation,
                ..generated.ca
            })
        };
        let new_ca = successor(1);
        let begin = inner.apply_request(&RaftRequest::CaRotationBegin {
            role: CaRole::Node,
            ca: new_ca.clone(),
        });
        assert_eq!(begin, None);
        assert_eq!(
            inner
                .state
                .security_state
                .active_ca(CaRole::Node)
                .unwrap()
                .generation,
            1
        );
        let stacked = inner.apply_request(&RaftRequest::CaRotationBegin {
            role: CaRole::Node,
            ca: successor(2),
        });
        assert!(matches!(stacked, Some(CouncilResponse::Refused { .. })));

        let now_unix_ms = new_ca
            .not_before
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 60_000;
        let early = inner.apply_request(&RaftRequest::CaRotationFinalize {
            role: CaRole::Node,
            now_unix_ms,
        });
        let Some(CouncilResponse::Refused { reason }) = early else {
            panic!("finalise must be refused while node-a holds an old leaf: {early:?}");
        };
        assert!(reason.contains("node-a"), "{reason}");

        // F04 R4: node-a says it trusts the new CA, then renews onto it.
        assert_eq!(
            inner.apply_request(&RaftRequest::AcknowledgeNodeTrust {
                node_id: "node-a".into(),
                generation: 1,
                leaf_generation: 0,
            }),
            None
        );
        let still_old_leaf = inner.apply_request(&RaftRequest::CaRotationFinalize {
            role: CaRole::Node,
            now_unix_ms,
        });
        assert!(
            matches!(&still_old_leaf, Some(CouncilResponse::Refused { reason }) if reason.contains("leaves from the retiring CA")),
            "{still_old_leaf:?}"
        );
        inner.apply_request(&RaftRequest::AllocateNodeSerial {
            node_id: "node-a".into(),
        });
        // #2720: an allocation isn't an installed leaf. Finalise waits until
        // node-a acknowledges with a leaf the new CA signed.
        let allocated_only = inner.apply_request(&RaftRequest::CaRotationFinalize {
            role: CaRole::Node,
            now_unix_ms,
        });
        assert!(
            matches!(&allocated_only, Some(CouncilResponse::Refused { reason }) if reason.contains("node-a")),
            "{allocated_only:?}"
        );
        assert_eq!(
            inner.apply_request(&RaftRequest::AcknowledgeNodeTrust {
                node_id: "node-a".into(),
                generation: 1,
                leaf_generation: 1,
            }),
            None
        );
        let done = inner.apply_request(&RaftRequest::CaRotationFinalize {
            role: CaRole::Node,
            now_unix_ms,
        });
        assert_eq!(done, None);
        assert_eq!(
            inner.state.security_state.trusted_cas(CaRole::Node).len(),
            1
        );
    }

    /// #709: a signing-key rotation through the log moves the old key to
    /// retiring with the window the proposer chose, refuses a cluster with
    /// no key, and a later retire drops the old key once its window ends.
    #[test]
    fn oidc_signing_key_rotation_and_retirement_through_the_log() {
        let ikm = [6u8; 32];
        let old = crate::sesame::oidc::generate_oidc_keypair("https://rotate", &ikm).unwrap();
        let new = crate::sesame::oidc::generate_oidc_keypair("https://rotate", &ikm).unwrap();
        let mut inner = StateMachineInner::default();
        let rotate = RaftRequest::RotateOidcSigningKey {
            signing_key: new.clone(),
            retire_after_unix_secs: 2_000,
            now_unix_secs: 1_000,
        };
        assert!(matches!(
            inner.apply_request(&rotate),
            Some(CouncilResponse::Refused { .. })
        ));
        inner.state.security_state.oidc_signing_config = Some(old.clone());
        assert_eq!(inner.apply_request(&rotate), None);
        let security = &inner.state.security_state;
        assert_eq!(security.oidc_signing_config.as_ref(), Some(&new));
        assert_eq!(security.retiring_oidc_keys.len(), 1);
        assert_eq!(security.retiring_oidc_keys[0].key_id, old.key_id);

        let early = RaftRequest::RetireOidcSigningKeys {
            now_unix_secs: 1_999,
        };
        assert_eq!(inner.apply_request(&early), None);
        assert_eq!(inner.state.security_state.retiring_oidc_keys.len(), 1);
        let due = RaftRequest::RetireOidcSigningKeys {
            now_unix_secs: 2_000,
        };
        assert_eq!(inner.apply_request(&due), None);
        assert!(inner.state.security_state.retiring_oidc_keys.is_empty());
    }

    /// F04 R4 through the log: prepare allocates the serial the operator's
    /// certificate must carry and answers with it, a prepare during a
    /// rotation is refused, and so is an acknowledgement from a node the
    /// council has no leaf for.
    #[test]
    fn ca_rotation_prepare_and_trust_acknowledgements_through_the_log() {
        use crate::sesame::types::{CaRole, CertificateAuthority};
        let mut inner = StateMachineInner::default();
        let hierarchy = crate::sesame::ca::generate_ca_hierarchy("rotate", &[4; 32]).unwrap();
        inner.state.security_state = Shared::new(crate::sesame::types::SecurityState {
            certificate_authorities: vec![
                CertificateAuthority {
                    private_key_wrapped: None,
                    ..hierarchy.root.ca.clone()
                },
                hierarchy.node.ca.clone(),
            ],
            next_serial: 10,
            ..Default::default()
        });
        let (csr_der, private_key_wrapped) =
            crate::sesame::ca::create_intermediate_csr(CaRole::Node, &[4; 32]).unwrap();
        let prepare = RaftRequest::CaRotationPrepare {
            role: CaRole::Node,
            generation: 1,
            csr_der,
            private_key_wrapped,
        };
        assert_eq!(
            inner.apply_request(&prepare),
            Some(CouncilResponse::SerialAllocated { serial: 10 })
        );
        assert_eq!(inner.state.security_state.pending_intermediates.len(), 1);

        let stranger = inner.apply_request(&RaftRequest::AcknowledgeNodeTrust {
            node_id: "stranger".into(),
            generation: 0,
            leaf_generation: 0,
        });
        assert!(matches!(stranger, Some(CouncilResponse::Refused { .. })));

        let generated = crate::sesame::ca::generate_intermediate_ca(
            CaRole::Node,
            "rotate",
            crate::sesame::types::SerialNumber(50),
            hierarchy.root.ca.serial,
            &hierarchy.root.signing_keypair,
            &hierarchy.root.certificate_params,
            &[4; 32],
        )
        .unwrap();
        inner.apply_request(&RaftRequest::CaRotationBegin {
            role: CaRole::Node,
            ca: Box::new(CertificateAuthority {
                generation: 1,
                ..generated.ca
            }),
        });
        assert!(inner.state.security_state.pending_intermediates.is_empty());
        assert!(matches!(
            inner.apply_request(&prepare),
            Some(CouncilResponse::Refused { .. })
        ));
    }

    /// Only the cluster-wide generation-0 key opens the root CA backup; a
    /// namespace's old keys are retired as before.
    #[test]
    fn finalize_retires_a_namespaces_generation_zero() {
        use crate::sesame::types::AgeKeyScope;
        let scope = AgeKeyScope::Namespace("team-a".into());
        let mut inner = StateMachineInner::default();
        for (generation, read_only) in [(0, true), (1, false)] {
            inner
                .state
                .security_state
                .age_keypairs
                .push(test_age_keypair(scope.clone(), generation, read_only));
        }
        inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: scope.clone(),
        });
        let remaining: Vec<u64> = inner
            .state
            .security_state
            .age_keypairs
            .iter()
            .map(|kp| kp.generation)
            .collect();
        assert_eq!(remaining, [1]);
    }

    fn app_with_secret(value: &str) -> crate::config::app::AppSpec {
        toml::from_str(&format!(
            "image = \"web:v1\"\n[env]\nDB_PASSWORD = \"{value}\"\nMODE = \"plain\"\n"
        ))
        .unwrap()
    }

    fn reseal(app: &AppId, previous: &str, sealed: &str) -> crate::sesame::types::ResealedSecret {
        crate::sesame::types::ResealedSecret {
            app_id: app.clone(),
            env_key: "DB_PASSWORD".to_string(),
            previous: previous.to_string(),
            sealed: sealed.to_string(),
        }
    }

    /// A state with the cluster key at generation 0 and one app with a
    /// cluster-sealed value in each of team-a and team-b.
    fn two_tenant_state() -> (StateMachineInner, AppId, AppId) {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, false));
        let web = AppId::new("web", "team-a");
        let api = AppId::new("api", "team-b");
        for (app, value) in [(&web, "ENC[AGE:a-old]"), (&api, "ENC[AGE:b-old]")] {
            inner.apply_request(&RaftRequest::AppSpec {
                app_id: app.clone(),
                spec: Box::new(app_with_secret(value)),
            });
        }
        (inner, web, api)
    }

    #[test]
    fn a_namespaces_first_key_reseals_its_values_in_the_same_entry() {
        use crate::sesame::types::AgeKeyScope;
        let (mut inner, web, api) = two_tenant_state();
        let team_a = AgeKeyScope::Namespace("team-a".into());

        let response = inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: team_a.clone(),
            new_keypair: test_age_keypair(team_a.clone(), 0, false),
            resealed: vec![reseal(&web, "ENC[AGE:a-old]", "ENC[AGE:a-new]")],
        });

        assert!(
            !matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        assert_eq!(
            inner.state.apps[&web].env["DB_PASSWORD"].as_str(),
            "ENC[AGE:a-new]"
        );
        assert_eq!(inner.state.apps[&web].env["MODE"].as_str(), "plain");
        assert_eq!(
            inner.state.apps[&api].env["DB_PASSWORD"].as_str(),
            "ENC[AGE:b-old]",
            "another namespace's values are untouched"
        );
        let seal = &inner.state.security_state.secret_seals["team-a/web/DB_PASSWORD"];
        assert_eq!((&seal.scope, seal.generation), (&team_a, 0));
        assert!(
            inner
                .state
                .security_state
                .age_keypairs
                .iter()
                .all(|kp| !kp.read_only),
            "a namespace's first key starts no cluster rotation"
        );
    }

    #[test]
    fn a_stale_reseal_is_refused_and_creates_no_key() {
        use crate::sesame::types::AgeKeyScope;
        let (mut inner, web, _) = two_tenant_state();
        // An apply landed after the leader read the value.
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(app_with_secret("ENC[AGE:a-reapplied]")),
        });
        let team_a = AgeKeyScope::Namespace("team-a".into());

        let response = inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: team_a.clone(),
            new_keypair: test_age_keypair(team_a, 0, false),
            resealed: vec![reseal(&web, "ENC[AGE:a-old]", "ENC[AGE:a-new]")],
        });

        assert!(
            matches!(response, Some(CouncilResponse::Refused { ref reason }) if reason.contains("stale")),
            "{response:?}"
        );
        assert!(!inner.state.security_state.has_namespace_key("team-a"));
        assert_eq!(
            inner.state.apps[&web].env["DB_PASSWORD"].as_str(),
            "ENC[AGE:a-reapplied]"
        );
    }

    #[test]
    fn a_namespace_key_cannot_reseal_another_namespaces_values() {
        use crate::sesame::types::AgeKeyScope;
        let (mut inner, _, api) = two_tenant_state();
        let team_a = AgeKeyScope::Namespace("team-a".into());

        let response = inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: team_a.clone(),
            new_keypair: test_age_keypair(team_a, 0, false),
            resealed: vec![reseal(&api, "ENC[AGE:b-old]", "ENC[AGE:stolen]")],
        });

        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        assert_eq!(
            inner.state.apps[&api].env["DB_PASSWORD"].as_str(),
            "ENC[AGE:b-old]"
        );
        assert!(!inner.state.security_state.has_namespace_key("team-a"));
    }

    #[test]
    fn only_a_namespaces_first_key_reseals() {
        use crate::sesame::types::AgeKeyScope;
        let (mut inner, web, _) = two_tenant_state();
        let team_a = AgeKeyScope::Namespace("team-a".into());
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: team_a.clone(),
            new_keypair: test_age_keypair(team_a.clone(), 0, false),
            resealed: Vec::new(),
        });

        for scope in [team_a.clone(), AgeKeyScope::ClusterWide] {
            let response = inner.apply_request(&RaftRequest::RotateSecretKey {
                scope: scope.clone(),
                new_keypair: test_age_keypair(scope.clone(), 1, false),
                resealed: vec![reseal(&web, "ENC[AGE:a-old]", "ENC[AGE:a-new]")],
            });
            assert!(
                matches!(response, Some(CouncilResponse::Refused { .. })),
                "{scope:?}: {response:?}"
            );
        }
        assert_eq!(
            inner.state.apps[&web].env["DB_PASSWORD"].as_str(),
            "ENC[AGE:a-old]"
        );
    }

    /// A namespace's rotation and finalise touch only its own keys: the
    /// cluster scope neither rotates with it nor waits for its secrets.
    #[test]
    fn namespace_rotation_and_finalise_leave_the_cluster_scope_alone() {
        use crate::sesame::types::AgeKeyScope;
        let (mut inner, web, _) = two_tenant_state();
        let team_a = AgeKeyScope::Namespace("team-a".into());
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: team_a.clone(),
            new_keypair: test_age_keypair(team_a.clone(), 0, false),
            resealed: vec![reseal(&web, "ENC[AGE:a-old]", "ENC[AGE:a-gen0]")],
        });
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: team_a.clone(),
            new_keypair: test_age_keypair(team_a.clone(), 1, false),
            resealed: Vec::new(),
        });
        let cluster_read_only = |inner: &StateMachineInner| {
            inner
                .state
                .security_state
                .age_keypairs
                .iter()
                .filter(|kp| kp.scope == AgeKeyScope::ClusterWide)
                .any(|kp| kp.read_only)
        };
        assert!(!cluster_read_only(&inner));

        // team-a's value is still under generation 0: finalise waits.
        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: team_a.clone(),
        });
        assert!(
            matches!(response, Some(CouncilResponse::Refused { ref reason })
                if reason.contains("team-a/web/DB_PASSWORD") && !reason.contains("team-b")),
            "{response:?}"
        );

        // Re-applied under generation 1, it no longer blocks.
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(app_with_secret("ENC[AGE:a-gen1]")),
        });
        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: team_a.clone(),
        });
        assert!(
            !matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        let left: Vec<(AgeKeyScope, u64)> = inner
            .state
            .security_state
            .age_keypairs
            .iter()
            .map(|kp| (kp.scope.clone(), kp.generation))
            .collect();
        assert_eq!(left, [(AgeKeyScope::ClusterWide, 0), (team_a, 1)]);

        // A cluster rotation waits only for the cluster-sealed team-b value.
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 1, false),
            resealed: Vec::new(),
        });
        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });
        assert!(
            matches!(response, Some(CouncilResponse::Refused { ref reason })
                if reason.contains("team-b/api/DB_PASSWORD") && !reason.contains("team-a")),
            "{response:?}"
        );
    }

    /// #709: the root CA backup is sealed to the operator, so nothing keeps
    /// an old cluster-wide key alive. Finalising a rotation retires every
    /// one, generation 0 included.
    #[test]
    fn secret_rotation_finalise_retires_the_generation_zero_key() {
        use crate::sesame::types::AgeKeyScope;
        let init = crate::sesame::init::initialize_cluster("prod", "node-1").unwrap();
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::SecurityStateInit(Box::new(
            init.security_state.clone(),
        )));
        let (next, _) = crate::sesame::secret::generate_age_keypair(
            AgeKeyScope::ClusterWide,
            &init.master_secret,
            1,
        )
        .unwrap();
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: next,
            resealed: Vec::new(),
        });
        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });
        assert!(
            !matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        let generations: Vec<u64> = inner
            .state
            .security_state
            .age_keypairs
            .iter()
            .filter(|kp| kp.scope == AgeKeyScope::ClusterWide)
            .map(|kp| kp.generation)
            .collect();
        assert_eq!(generations, vec![1]);
    }

    #[test]
    fn finalize_secret_rotation_keeps_keys_when_no_active_replacement() {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        // A stray finalize with only read-only keys must NOT wipe the scope —
        // that would make every secret sealed under it undecryptable (PKI8).
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, true));

        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });

        assert_eq!(
            inner.state.security_state.age_keypairs.len(),
            1,
            "no active key means nothing is retired"
        );
        assert!(
            matches!(response, Some(CouncilResponse::Refused { .. })),
            "the stray finalize is refused, not silently ignored"
        );
    }

    /// App spec with one encrypted and one plain env value.
    fn spec_with_encrypted_env() -> crate::config::app::AppSpec {
        toml::from_str(
            r#"
            image = "t:v1"
            [env]
            DB_PASSWORD = "ENC[AGE:c2VhbGVk]"
            LOG_LEVEL = "info"
            "#,
        )
        .unwrap()
    }

    fn apply_app(inner: &mut StateMachineInner, name: &str, namespace: &str) {
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: crate::meat::types::AppId::new(name, namespace),
            spec: Box::new(spec_with_encrypted_env()),
        });
    }

    /// PKI8: finalising while a stored secret is still sealed under the
    /// old generation is refused, and the refusal names the secret.
    #[test]
    fn finalize_refused_while_a_secret_is_sealed_under_an_old_generation() {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, false));
        // The app (and its seal record at generation 0) lands first…
        apply_app(&mut inner, "web", "default");
        // …then a rotation adds generation 1 and retires generation 0.
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 1, false),
            resealed: Vec::new(),
        });

        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });

        let Some(CouncilResponse::Refused { reason }) = response else {
            panic!("expected a refusal, got {response:?}");
        };
        assert!(
            reason.contains("default/web/DB_PASSWORD"),
            "the refusal names the stale secret: {reason}"
        );
        assert!(
            !reason.contains("LOG_LEVEL"),
            "plain values are not implicated: {reason}"
        );
        assert_eq!(
            inner.state.security_state.age_keypairs.len(),
            2,
            "the old key survives — the secret is still decryptable"
        );
    }

    /// PKI8: after the operator re-encrypts (re-applies the spec under the
    /// new generation), finalize retires the old key as before.
    #[test]
    fn finalize_succeeds_after_secrets_re_encrypted_under_the_new_generation() {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, false));
        apply_app(&mut inner, "web", "default");
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 1, false),
            resealed: Vec::new(),
        });

        // The re-encrypt step: the spec is re-applied, which re-records
        // its seals against the now-active generation 1.
        apply_app(&mut inner, "web", "default");

        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });

        assert!(
            !matches!(response, Some(CouncilResponse::Refused { .. })),
            "finalize proceeds once everything is re-sealed: {response:?}"
        );
        let remaining: Vec<(u64, bool)> = inner
            .state
            .security_state
            .age_keypairs
            .iter()
            .map(|kp| (kp.generation, kp.read_only))
            .collect();
        // Gen 1 is the only key left (#709).
        assert_eq!(remaining, [(1, false)]);
    }

    /// PKI8: a second rotation while one is un-finalised is refused; the
    /// key set is unchanged.
    #[test]
    fn concurrent_second_rotation_refused_until_finalised() {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, false));
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 1, false),
            resealed: Vec::new(),
        });

        let response = inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 2, false),
            resealed: Vec::new(),
        });

        let Some(CouncilResponse::Refused { reason }) = response else {
            panic!("expected a refusal, got {response:?}");
        };
        assert!(reason.contains("finalise"), "tells the operator what to do");
        let generations: Vec<u64> = inner
            .state
            .security_state
            .age_keypairs
            .iter()
            .map(|kp| kp.generation)
            .collect();
        assert_eq!(generations, vec![0, 1], "generation 2 was not added");
    }

    /// PKI8: a duplicate delivery of the *same* rotation (same new
    /// generation) is accepted idempotently — no refusal, no second key.
    #[test]
    fn same_generation_rotation_retry_is_idempotent() {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, false));
        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 1, false),
            resealed: Vec::new(),
        });

        let response = inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 1, false),
            resealed: Vec::new(),
        });

        assert!(
            !matches!(response, Some(CouncilResponse::Refused { .. })),
            "a retry of the same rotation must not be refused"
        );
        assert_eq!(
            inner.state.security_state.age_keypairs.len(),
            2,
            "no duplicate keypair for generation 1"
        );
    }

    /// PKI8: an encrypted secret with no recorded seal has an unknown
    /// generation, so it blocks finalize until re-encrypted.
    #[test]
    fn secret_without_a_recorded_seal_blocks_finalize() {
        use crate::sesame::types::AgeKeyScope;

        let mut inner = StateMachineInner::default();
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, false));
        // Insert the app directly so no seal entry is recorded.
        inner.state.apps.insert(
            crate::meat::types::AppId::new("web", "default"),
            spec_with_encrypted_env(),
        );

        inner.apply_request(&RaftRequest::RotateSecretKey {
            scope: AgeKeyScope::ClusterWide,
            new_keypair: test_age_keypair(AgeKeyScope::ClusterWide, 1, false),
            resealed: Vec::new(),
        });
        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });

        let Some(CouncilResponse::Refused { reason }) = response else {
            panic!("expected a refusal, got {response:?}");
        };
        assert!(reason.contains("default/web/DB_PASSWORD"), "{reason}");

        // Re-encrypting (re-applying the spec) records the seal and
        // unblocks the finalize.
        apply_app(&mut inner, "web", "default");
        let response = inner.apply_request(&RaftRequest::FinalizeSecretRotation {
            scope: AgeKeyScope::ClusterWide,
        });
        assert!(!matches!(response, Some(CouncilResponse::Refused { .. })));
    }

    /// Seals follow the app: deleting it clears them, so a deleted app
    /// can never block a rotation from finalising.
    #[test]
    fn app_delete_clears_its_secret_seals() {
        use crate::sesame::types::AgeKeyScope;
        let mut inner = StateMachineInner::default();
        inner
            .state
            .security_state
            .age_keypairs
            .push(test_age_keypair(AgeKeyScope::ClusterWide, 0, false));
        apply_app(&mut inner, "web", "default");
        assert_eq!(inner.state.security_state.secret_seals.len(), 1);

        inner.apply_request(&RaftRequest::AppDelete {
            app_id: crate::meat::types::AppId::new("web", "default"),
        });
        assert!(inner.state.security_state.secret_seals.is_empty());
    }

    fn cpu_block(namespace: &str) -> crate::meat::quota::QuotaError {
        crate::meat::quota::QuotaError::CpuExceeded {
            namespace: namespace.to_string(),
            current: 0,
            requested: 1600,
            limit: 1000,
        }
    }

    /// The leader replaces the whole set: an app that fits again drops out,
    /// and a reason for an app no longer in desired state is never kept.
    #[test]
    fn quota_blocked_replaces_the_set_and_ignores_unknown_apps() {
        let mut inner = StateMachineInner::default();
        apply_app(&mut inner, "web", "prod");
        apply_app(&mut inner, "api", "prod");
        let web = crate::meat::types::AppId::new("web", "prod");
        let api = crate::meat::types::AppId::new("api", "prod");
        let ghost = crate::meat::types::AppId::new("ghost", "prod");

        inner.apply_request(&RaftRequest::QuotaBlocked {
            blocked: vec![
                (web.clone(), cpu_block("prod")),
                (ghost.clone(), cpu_block("prod")),
            ],
        });
        assert_eq!(
            inner.state.quota_blocked.get(&web),
            Some(&cpu_block("prod"))
        );
        assert!(!inner.state.quota_blocked.contains_key(&ghost));

        inner.apply_request(&RaftRequest::QuotaBlocked {
            blocked: vec![(api.clone(), cpu_block("prod"))],
        });
        assert!(!inner.state.quota_blocked.contains_key(&web));
        assert!(inner.state.quota_blocked.contains_key(&api));
    }

    /// Deleting a blocked app takes its reason with it.
    #[test]
    fn app_delete_clears_its_quota_block() {
        let mut inner = StateMachineInner::default();
        apply_app(&mut inner, "web", "prod");
        let web = crate::meat::types::AppId::new("web", "prod");
        inner.apply_request(&RaftRequest::QuotaBlocked {
            blocked: vec![(web.clone(), cpu_block("prod"))],
        });

        inner.apply_request(&RaftRequest::AppDelete { app_id: web });
        assert!(inner.state.quota_blocked.is_empty());
    }

    /// The reason survives a snapshot, so a follower that catches up from
    /// one answers the same as the leader.
    #[test]
    fn quota_blocked_survives_a_snapshot_round_trip() {
        let mut inner = StateMachineInner::default();
        apply_app(&mut inner, "web", "prod");
        let web = crate::meat::types::AppId::new("web", "prod");
        inner.apply_request(&RaftRequest::QuotaBlocked {
            blocked: vec![(web.clone(), cpu_block("prod"))],
        });
        let json = serde_json::to_vec(&inner.state).unwrap();
        let restored: DesiredState = serde_json::from_slice(&json).unwrap();
        assert_eq!(restored.quota_blocked.get(&web), Some(&cpu_block("prod")));
    }

    fn short_of_room(placed: u32) -> crate::meat::types::Unschedulable {
        crate::meat::types::Unschedulable {
            placed,
            wanted: 3,
            reason: crate::meat::types::UnplacedReason::NoRoom,
        }
    }

    /// #702: the leader replaces the set of short apps, which survives a
    /// snapshot, keeps no ghost and goes with its app.
    #[test]
    fn unschedulable_replaces_the_set_and_goes_with_its_app() {
        let mut inner = StateMachineInner::default();
        apply_app(&mut inner, "web", "prod");
        apply_app(&mut inner, "api", "prod");
        let web = crate::meat::types::AppId::new("web", "prod");
        let api = crate::meat::types::AppId::new("api", "prod");
        let ghost = crate::meat::types::AppId::new("ghost", "prod");

        inner.apply_request(&RaftRequest::Unschedulable {
            apps: vec![
                (web.clone(), short_of_room(2)),
                (ghost.clone(), short_of_room(1)),
            ],
        });
        assert_eq!(inner.state.unschedulable.get(&web), Some(&short_of_room(2)));
        assert!(!inner.state.unschedulable.contains_key(&ghost));

        let json = serde_json::to_vec(&inner.state).unwrap();
        let restored: DesiredState = serde_json::from_slice(&json).unwrap();
        assert_eq!(restored.unschedulable.get(&web), Some(&short_of_room(2)));

        inner.apply_request(&RaftRequest::Unschedulable {
            apps: vec![(api.clone(), short_of_room(0))],
        });
        assert!(!inner.state.unschedulable.contains_key(&web));

        inner.apply_request(&RaftRequest::AppDelete { app_id: api });
        assert!(inner.state.unschedulable.is_empty());
    }

    #[test]
    fn apply_create_join_token() {
        let mut inner = StateMachineInner::default();
        let jt = crate::sesame::types::JoinToken {
            token_hash: [0xAB; 32],
            expires_at: std::time::SystemTime::now(),
            consumed: false,
            attestation_mode: crate::sesame::types::AttestationMode::None,
            node_id: "node-02".to_string(),
        };
        inner.apply_request(&RaftRequest::CreateJoinToken(jt));
        assert_eq!(inner.state.security_state.join_tokens.len(), 1);
        assert!(!inner.state.security_state.join_tokens[0].consumed);
    }

    #[test]
    fn apply_consume_join_token() {
        let mut inner = StateMachineInner::default();
        let jt = crate::sesame::types::JoinToken {
            token_hash: [0xAB; 32],
            expires_at: std::time::SystemTime::now(),
            consumed: false,
            attestation_mode: crate::sesame::types::AttestationMode::None,
            node_id: "node-02".to_string(),
        };
        inner.apply_request(&RaftRequest::CreateJoinToken(jt));
        inner.apply_request(&RaftRequest::ConsumeJoinToken {
            token_hash: [0xAB; 32],
        });
        assert!(inner.state.security_state.join_tokens[0].consumed);
    }

    /// O5: creating a new join token prunes previously-consumed ones so the
    /// list can't grow without bound.
    #[test]
    fn creating_a_join_token_prunes_consumed_ones() {
        let mut inner = StateMachineInner::default();
        let token = |b: u8| crate::sesame::types::JoinToken {
            token_hash: [b; 32],
            expires_at: std::time::SystemTime::now(),
            consumed: false,
            attestation_mode: crate::sesame::types::AttestationMode::None,
            node_id: "node-02".to_string(),
        };
        inner.apply_request(&RaftRequest::CreateJoinToken(token(0xAA)));
        inner.apply_request(&RaftRequest::ConsumeJoinToken {
            token_hash: [0xAA; 32],
        });
        // A second create prunes the consumed one and keeps the new one.
        inner.apply_request(&RaftRequest::CreateJoinToken(token(0xBB)));
        let tokens = &inner.state.security_state.join_tokens;
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].token_hash, [0xBB; 32]);
    }

    /// Recovery identities take their serials from `[2^62, 2^63)` (#3308),
    /// so the council refuses to hand out a serial there: a CRL entry that
    /// records a spent recovery identity can never revoke a real leaf.
    #[test]
    fn serial_allocation_stops_below_the_recovery_serial_range() {
        let mut inner = StateMachineInner::default();
        inner.state.security_state.next_serial = 1 << 62;
        assert!(matches!(
            inner.apply_request(&RaftRequest::AllocateSerial),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(matches!(
            inner.apply_request(&RaftRequest::AllocateNodeSerial {
                node_id: "node-01".into()
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        inner.apply_request(&RaftRequest::CreateJoinToken(
            crate::sesame::types::JoinToken {
                token_hash: [0xAB; 32],
                expires_at: std::time::SystemTime::now() + std::time::Duration::from_secs(600),
                consumed: false,
                attestation_mode: crate::sesame::types::AttestationMode::None,
                node_id: "node-02".to_string(),
            },
        ));
        assert!(matches!(
            inner.apply_request(&RaftRequest::ConsumeJoinTokenForIssue {
                token_hash: [0xAB; 32],
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(
            !inner.state.security_state.join_tokens[0].consumed,
            "a refused join keeps its token"
        );
        assert_eq!(inner.state.security_state.next_serial, 1 << 62);
    }

    #[test]
    fn consume_join_token_for_issue_is_atomic_and_single_use() {
        // PKI5: one atomic entry consumes the token and allocates a serial.
        // A second application of the same entry (a racer / retry) is refused,
        // so a token can only ever mint one serial.
        let mut inner = StateMachineInner::default();
        inner.state.security_state.next_serial = 7;
        let jt = crate::sesame::types::JoinToken {
            token_hash: [0xCD; 32],
            expires_at: std::time::SystemTime::now(),
            consumed: false,
            attestation_mode: crate::sesame::types::AttestationMode::None,
            node_id: "node-02".to_string(),
        };
        inner.apply_request(&RaftRequest::CreateJoinToken(jt));

        let first = inner.apply_request(&RaftRequest::ConsumeJoinTokenForIssue {
            token_hash: [0xCD; 32],
        });
        assert_eq!(
            first,
            Some(CouncilResponse::JoinTokenConsumed { serial: 7 })
        );
        assert!(inner.state.security_state.join_tokens[0].consumed);
        assert_eq!(inner.state.security_state.next_serial, 8);

        // A second (racing) application finds it consumed → Refused, and the
        // serial counter does not advance again.
        let second = inner.apply_request(&RaftRequest::ConsumeJoinTokenForIssue {
            token_hash: [0xCD; 32],
        });
        assert!(matches!(second, Some(CouncilResponse::Refused { .. })));
        assert_eq!(inner.state.security_state.next_serial, 8);
    }

    fn join_token_for(node_id: &str, hash: u8) -> crate::sesame::types::JoinToken {
        crate::sesame::types::JoinToken {
            token_hash: [hash; 32],
            expires_at: std::time::SystemTime::now(),
            consumed: false,
            attestation_mode: crate::sesame::types::AttestationMode::None,
            node_id: node_id.to_string(),
        }
    }

    /// `worker-c0` and `worker-ar` hash to the same Raft id. A second node
    /// under that id would hide the first: a dead voter would look alive
    /// through the other node's gossip. A token for the second name is
    /// refused when it's created.
    #[test]
    fn create_join_token_refuses_a_node_whose_raft_id_is_taken() {
        let mut inner = StateMachineInner::default();
        crate::sesame::ca_rotation::record_node_leaf(
            &mut inner.state.security_state,
            "worker-c0",
            3,
        );

        let resp = inner.apply_request(&RaftRequest::CreateJoinToken(join_token_for(
            "worker-ar",
            0xCE,
        )));

        let Some(CouncilResponse::Refused { reason }) = resp else {
            panic!("expected a refusal, got {resp:?}");
        };
        assert!(reason.contains("worker-c0"), "{reason}");
        assert!(inner.state.security_state.join_tokens.is_empty());
        let again = inner.apply_request(&RaftRequest::CreateJoinToken(join_token_for(
            "worker-c0",
            0xCF,
        )));
        assert_eq!(again, None, "the same name may enrol again");
    }

    /// Two tokens minted before either node joined: whichever consumes
    /// second is refused, and spends neither its token nor a serial.
    #[test]
    fn consume_join_token_for_issue_refuses_a_node_whose_raft_id_is_taken() {
        let mut inner = StateMachineInner::default();
        inner.state.security_state.next_serial = 7;
        inner.apply_request(&RaftRequest::CreateJoinToken(join_token_for(
            "worker-ar",
            0xCE,
        )));
        crate::sesame::ca_rotation::record_node_leaf(
            &mut inner.state.security_state,
            "worker-c0",
            3,
        );

        let resp = inner.apply_request(&RaftRequest::ConsumeJoinTokenForIssue {
            token_hash: [0xCE; 32],
        });

        let Some(CouncilResponse::Refused { reason }) = resp else {
            panic!("expected a refusal, got {resp:?}");
        };
        assert!(reason.contains("worker-c0"), "{reason}");
        assert!(!inner.state.security_state.join_tokens[0].consumed);
        assert_eq!(inner.state.security_state.next_serial, 7);
    }

    /// A serial for a node leaf (renewal, bootstrap) records the node in
    /// `node_leaves` too, so it refuses a name whose Raft id another node
    /// holds, and allocates nothing (#2050). The same name renews as before.
    #[test]
    fn allocate_node_serial_refuses_a_node_whose_raft_id_is_taken() {
        let mut inner = StateMachineInner::default();
        inner.state.security_state.next_serial = 7;
        crate::sesame::ca_rotation::record_node_leaf(
            &mut inner.state.security_state,
            "worker-c0",
            3,
        );

        let resp = inner.apply_request(&RaftRequest::AllocateNodeSerial {
            node_id: "worker-ar".into(),
        });

        let Some(CouncilResponse::Refused { reason }) = resp else {
            panic!("expected a refusal, got {resp:?}");
        };
        assert!(reason.contains("worker-c0"), "{reason}");
        assert_eq!(inner.state.security_state.next_serial, 7);
        assert!(
            !inner
                .state
                .security_state
                .node_leaves
                .contains_key("worker-ar")
        );
        let renewal = inner.apply_request(&RaftRequest::AllocateNodeSerial {
            node_id: "worker-c0".into(),
        });
        assert_eq!(
            renewal,
            Some(CouncilResponse::SerialAllocated { serial: 7 })
        );
    }

    /// The recovered snapshot is written with counter 1, which a store that
    /// already holds a snapshot would skip. Recovery always stages a fresh
    /// store, so a populated one is a caller bug and says so.
    #[test]
    fn a_recovered_snapshot_refuses_a_store_that_already_holds_one() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create(dir.path().join("snapshot.redb")).unwrap();
        persist_snapshot(&db, b"{}", 4).unwrap();

        let result = CouncilStateMachine::persist_recovered_snapshot(&db, DesiredState::default());

        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn consume_join_token_for_issue_refuses_an_unknown_token() {
        let mut inner = StateMachineInner::default();
        let resp = inner.apply_request(&RaftRequest::ConsumeJoinTokenForIssue {
            token_hash: [0x11; 32],
        });
        assert!(matches!(resp, Some(CouncilResponse::Refused { .. })));
    }

    #[test]
    fn apply_create_api_token() {
        let mut inner = StateMachineInner::default();
        let token = crate::sesame::types::ApiToken {
            fault_grant: None,
            name: "ci".to_string(),
            token_hash: vec![1, 2, 3],
            role: crate::sesame::types::ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            scope: crate::sesame::types::TokenScope::default(),
            expires_at: None,
            created_at: std::time::SystemTime::now(),
            previous_secret: None,
        };
        inner.apply_request(&RaftRequest::CreateApiToken(token));
        assert_eq!(inner.state.security_state.api_tokens.len(), 1);
        assert_eq!(inner.state.security_state.api_tokens[0].name, "ci");
    }

    #[test]
    fn apply_revoke_api_token() {
        let mut inner = StateMachineInner::default();
        let token = crate::sesame::types::ApiToken {
            fault_grant: None,
            name: "ci".to_string(),
            token_hash: vec![1, 2, 3],
            role: crate::sesame::types::ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            scope: crate::sesame::types::TokenScope::default(),
            expires_at: None,
            created_at: std::time::SystemTime::now(),
            previous_secret: None,
        };
        inner.apply_request(&RaftRequest::CreateApiToken(token));
        assert_eq!(inner.state.security_state.api_tokens.len(), 1);

        inner.apply_request(&RaftRequest::RevokeApiToken {
            name: "ci".to_string(),
            now_unix_ms: 0,
        });
        assert!(inner.state.security_state.api_tokens.is_empty());
    }

    fn expiring_api_token(
        name: &str,
        role: crate::sesame::types::ApiRole,
        expires_unix_ms: Option<u64>,
    ) -> crate::sesame::types::ApiToken {
        crate::sesame::types::ApiToken {
            fault_grant: None,
            name: name.to_string(),
            token_hash: name.as_bytes().to_vec(),
            role,
            kind: crate::sesame::types::TokenKind::Human,
            scope: crate::sesame::types::TokenScope::default(),
            expires_at: expires_unix_ms
                .map(|ms| std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms)),
            created_at: std::time::UNIX_EPOCH,
            previous_secret: None,
        }
    }

    const SWEEP_DAY_MS: u64 = 24 * 60 * 60 * 1000;
    const SWEEP_NOW_MS: u64 = 2_000 * SWEEP_DAY_MS;

    fn token_names(inner: &StateMachineInner) -> Vec<String> {
        inner
            .state
            .security_state
            .api_tokens
            .iter()
            .map(|token| token.name.clone())
            .collect()
    }

    #[test]
    fn sweep_removes_an_expired_token_past_the_grace_and_keeps_one_inside_it() {
        use crate::sesame::types::ApiRole;
        let mut inner = StateMachineInner::default();
        for token in [
            expiring_api_token("admin", ApiRole::Admin, None),
            expiring_api_token(
                "stale",
                ApiRole::Deployer,
                Some(SWEEP_NOW_MS - 2 * SWEEP_DAY_MS),
            ),
            expiring_api_token("recent", ApiRole::ReadOnly, Some(SWEEP_NOW_MS - 1_000)),
        ] {
            inner.apply_request(&RaftRequest::CreateApiToken(token));
        }

        let response = inner.apply_request(&RaftRequest::SweepExpiredApiTokens {
            now_unix_ms: SWEEP_NOW_MS,
        });

        assert_eq!(
            response,
            Some(CouncilResponse::ApiTokensSwept {
                removed: vec!["stale".to_string()]
            })
        );
        assert_eq!(token_names(&inner), ["admin", "recent"]);
    }

    #[test]
    fn sweep_keeps_the_last_admin_even_when_it_has_expired() {
        use crate::sesame::types::ApiRole;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(expiring_api_token(
            "admin",
            ApiRole::Admin,
            Some(SWEEP_NOW_MS - 30 * SWEEP_DAY_MS),
        )));
        inner.apply_request(&RaftRequest::CreateApiToken(expiring_api_token(
            "ci",
            ApiRole::Deployer,
            Some(SWEEP_NOW_MS - 30 * SWEEP_DAY_MS),
        )));

        inner.apply_request(&RaftRequest::SweepExpiredApiTokens {
            now_unix_ms: SWEEP_NOW_MS,
        });

        assert_eq!(token_names(&inner), ["admin"]);
    }

    #[test]
    fn sweep_never_empties_the_token_store() {
        use crate::sesame::types::ApiRole;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(expiring_api_token(
            "only",
            ApiRole::ReadOnly,
            Some(SWEEP_NOW_MS - 30 * SWEEP_DAY_MS),
        )));

        let response = inner.apply_request(&RaftRequest::SweepExpiredApiTokens {
            now_unix_ms: SWEEP_NOW_MS,
        });

        assert_eq!(
            response,
            Some(CouncilResponse::ApiTokensSwept { removed: vec![] })
        );
        assert_eq!(token_names(&inner), ["only"]);
    }

    #[test]
    fn sweep_is_deterministic_given_now() {
        use crate::sesame::types::ApiRole;
        let tokens = [
            expiring_api_token("a", ApiRole::Admin, Some(SWEEP_NOW_MS - 3 * SWEEP_DAY_MS)),
            expiring_api_token("b", ApiRole::Admin, Some(SWEEP_NOW_MS - 3 * SWEEP_DAY_MS)),
            expiring_api_token(
                "c",
                ApiRole::Deployer,
                Some(SWEEP_NOW_MS - 3 * SWEEP_DAY_MS),
            ),
            expiring_api_token("d", ApiRole::ReadOnly, Some(SWEEP_NOW_MS + SWEEP_DAY_MS)),
        ];
        let replica = || {
            let mut inner = StateMachineInner::default();
            for token in &tokens {
                inner.apply_request(&RaftRequest::CreateApiToken(token.clone()));
            }
            inner.apply_request(&RaftRequest::SweepExpiredApiTokens {
                now_unix_ms: SWEEP_NOW_MS,
            });
            inner
        };
        let (first, second) = (replica(), replica());
        assert_eq!(token_names(&first), token_names(&second));
        assert_eq!(token_names(&first), ["b", "d"]);

        // An earlier `now` leaves everything in place: the clock that
        // decides is the one in the entry, not the replica's.
        let mut early = StateMachineInner::default();
        for token in &tokens {
            early.apply_request(&RaftRequest::CreateApiToken(token.clone()));
        }
        early.apply_request(&RaftRequest::SweepExpiredApiTokens {
            now_unix_ms: SWEEP_NOW_MS - 3 * SWEEP_DAY_MS,
        });
        assert_eq!(token_names(&early), ["a", "b", "c", "d"]);
    }

    #[test]
    fn revoke_refuses_to_remove_the_last_admin_token() {
        use crate::sesame::types::{ApiRole, ApiToken, TokenScope};
        let api_token = |name: &str, role: ApiRole| ApiToken {
            fault_grant: None,
            name: name.to_string(),
            token_hash: vec![1, 2, 3],
            role,
            kind: crate::sesame::types::TokenKind::Human,
            scope: TokenScope::default(),
            expires_at: None,
            created_at: std::time::SystemTime::now(),
            previous_secret: None,
        };

        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(api_token(
            "admin-a",
            ApiRole::Admin,
        )));
        inner.apply_request(&RaftRequest::CreateApiToken(api_token(
            "deployer",
            ApiRole::Deployer,
        )));

        // The sole Admin can't be revoked — the store must never lose its last
        // Admin at runtime (which would reopen the bootstrap allow-all).
        let resp = inner.apply_request(&RaftRequest::RevokeApiToken {
            name: "admin-a".to_string(),
            now_unix_ms: 0,
        });
        assert!(matches!(resp, Some(CouncilResponse::Refused { .. })));
        assert!(
            inner
                .state
                .security_state
                .api_tokens
                .iter()
                .any(|t| t.name == "admin-a"),
            "the last Admin token must survive the refused revoke"
        );

        // A non-Admin token is always revocable, even as the only non-Admin.
        inner.apply_request(&RaftRequest::RevokeApiToken {
            name: "deployer".to_string(),
            now_unix_ms: 0,
        });
        assert!(
            !inner
                .state
                .security_state
                .api_tokens
                .iter()
                .any(|t| t.name == "deployer")
        );

        // With a second Admin present, the first becomes revocable.
        inner.apply_request(&RaftRequest::CreateApiToken(api_token(
            "admin-b",
            ApiRole::Admin,
        )));
        inner.apply_request(&RaftRequest::RevokeApiToken {
            name: "admin-a".to_string(),
            now_unix_ms: 0,
        });
        let admins: Vec<_> = inner
            .state
            .security_state
            .api_tokens
            .iter()
            .filter(|t| t.role == ApiRole::Admin)
            .map(|t| t.name.clone())
            .collect();
        assert_eq!(admins, vec!["admin-b".to_string()]);
    }

    #[test]
    fn revoke_refuses_to_remove_the_last_unexpired_admin_token() {
        use crate::sesame::types::{ApiRole, ApiToken, TokenScope};
        use std::time::{Duration, SystemTime};
        const NOW_MS: u64 = 2_000_000_000_000;
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(NOW_MS);
        let admin = |name: &str, expires_at: Option<SystemTime>| ApiToken {
            fault_grant: None,
            name: name.to_string(),
            token_hash: vec![1, 2, 3],
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            scope: TokenScope::default(),
            expires_at,
            created_at: SystemTime::UNIX_EPOCH,
            previous_secret: None,
        };
        let revoke = |name: &str| RaftRequest::RevokeApiToken {
            name: name.to_string(),
            now_unix_ms: NOW_MS,
        };

        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(admin("live", None)));
        inner.apply_request(&RaftRequest::CreateApiToken(admin(
            "expired",
            Some(now - Duration::from_secs(60)),
        )));

        // Two Admin tokens, but only one anyone can still use: revoking it
        // would lock every operator out (#2014).
        let resp = inner.apply_request(&revoke("live"));
        assert!(
            matches!(resp, Some(CouncilResponse::Refused { .. })),
            "revoking the last unexpired Admin must be refused, got {resp:?}"
        );
        assert_eq!(token_names(&inner), ["live", "expired"]);

        // The expired one can go: the usable Admin stays.
        let resp = inner.apply_request(&revoke("expired"));
        assert!(!matches!(resp, Some(CouncilResponse::Refused { .. })));
        assert_eq!(token_names(&inner), ["live"]);

        // A token expiring later than the entry's time still counts as usable.
        inner.apply_request(&RaftRequest::CreateApiToken(admin(
            "later",
            Some(now + Duration::from_secs(60)),
        )));
        let resp = inner.apply_request(&revoke("live"));
        assert!(!matches!(resp, Some(CouncilResponse::Refused { .. })));
        assert_eq!(token_names(&inner), ["later"]);
    }

    /// Token create and revoke need an unscoped token, so a namespace-scoped
    /// Admin can't replace the root one: revoking root would lock everyone
    /// out of token management (#2014 review).
    #[test]
    fn revoke_refuses_to_remove_the_last_unscoped_admin_token() {
        use crate::sesame::types::{ApiRole, ApiToken, TokenScope};
        let admin = |name: &str, scope: TokenScope| ApiToken {
            fault_grant: None,
            name: name.to_string(),
            token_hash: vec![1, 2, 3],
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            scope,
            expires_at: None,
            created_at: std::time::SystemTime::UNIX_EPOCH,
            previous_secret: None,
        };
        let revoke = |name: &str| RaftRequest::RevokeApiToken {
            name: name.to_string(),
            now_unix_ms: 2_000_000_000_000,
        };
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(admin(
            "root",
            TokenScope::default(),
        )));
        inner.apply_request(&RaftRequest::CreateApiToken(admin(
            "team",
            TokenScope {
                apps: None,
                namespaces: Some(vec!["team".to_string()]),
            },
        )));

        let resp = inner.apply_request(&revoke("root"));
        let Some(CouncilResponse::Refused { reason }) = resp else {
            panic!("revoking the last unscoped Admin must be refused, got {resp:?}");
        };
        assert!(reason.contains("unscoped"), "{reason}");
        assert_eq!(token_names(&inner), ["root", "team"]);

        // The scoped one can go while root stays.
        let resp = inner.apply_request(&revoke("team"));
        assert!(!matches!(resp, Some(CouncilResponse::Refused { .. })));
        assert_eq!(token_names(&inner), ["root"]);
    }

    #[test]
    fn revoke_refuses_to_remove_the_only_admin_even_when_it_has_expired() {
        use crate::sesame::types::{ApiRole, ApiToken, TokenScope};
        use std::time::{Duration, SystemTime};
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(ApiToken {
            fault_grant: None,
            name: "old".to_string(),
            token_hash: vec![1],
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            scope: TokenScope::default(),
            expires_at: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            created_at: SystemTime::UNIX_EPOCH,
            previous_secret: None,
        }));
        let resp = inner.apply_request(&RaftRequest::RevokeApiToken {
            name: "old".to_string(),
            now_unix_ms: 2_000_000_000_000,
        });
        let Some(CouncilResponse::Refused { reason }) = resp else {
            panic!("the only Admin must survive, got {resp:?}");
        };
        // It has expired, so "the last unexpired Admin" would be wrong.
        assert!(reason.contains("the only Admin token"), "{reason}");
        assert!(!reason.contains("unexpired"), "{reason}");
        assert_eq!(token_names(&inner), ["old"]);
    }

    fn rotation_for(name: &str, hash: u8) -> crate::sesame::types::TokenRotation {
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        crate::sesame::types::TokenRotation {
            name: name.to_string(),
            token_hash: vec![hash; 3],
            rotated_at: now,
            expires_at: None,
            previous_valid_until: Some(now + std::time::Duration::from_secs(3_600)),
        }
    }

    #[test]
    fn rotate_replaces_the_secret_and_keeps_the_name_role_and_scope() {
        use crate::sesame::types::{ApiRole, ApiToken, TokenScope};
        let scope = TokenScope {
            apps: Some(vec!["web".into()]),
            namespaces: None,
        };
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(ApiToken {
            fault_grant: None,
            name: "ci".to_string(),
            token_hash: vec![1, 2, 3],
            role: ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            scope: scope.clone(),
            expires_at: None,
            created_at: std::time::SystemTime::UNIX_EPOCH,
            previous_secret: None,
        }));

        let response = inner.apply_request(&RaftRequest::RotateApiToken(rotation_for("ci", 9)));
        assert!(
            !matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        let token = &inner.state.security_state.api_tokens[0];
        assert_eq!(token.name, "ci");
        assert_eq!(token.role, ApiRole::Deployer);
        assert_eq!(token.scope, scope);
        assert_eq!(token.token_hash, vec![9; 3]);
        let previous = token.previous_secret.as_ref().unwrap();
        assert_eq!(previous.token_hash, vec![1, 2, 3]);
    }

    #[test]
    fn rotate_is_allowed_for_the_last_admin() {
        use crate::sesame::types::{ApiRole, ApiToken, TokenScope};
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::CreateApiToken(ApiToken {
            fault_grant: None,
            name: "root".to_string(),
            token_hash: vec![1, 2, 3],
            role: ApiRole::Admin,
            kind: crate::sesame::types::TokenKind::Human,
            scope: TokenScope::default(),
            expires_at: None,
            created_at: std::time::SystemTime::UNIX_EPOCH,
            previous_secret: None,
        }));
        let response = inner.apply_request(&RaftRequest::RotateApiToken(rotation_for("root", 7)));
        assert!(
            !matches!(response, Some(CouncilResponse::Refused { .. })),
            "{response:?}"
        );
        let tokens = &inner.state.security_state.api_tokens;
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].role, ApiRole::Admin);
        assert_eq!(tokens[0].token_hash, vec![7; 3]);
    }

    #[test]
    fn rotate_refuses_an_unknown_name_and_a_leased_test_token() {
        let mut inner = StateMachineInner::default();
        let response = inner.apply_request(&RaftRequest::RotateApiToken(rotation_for("ghost", 1)));
        assert!(matches!(response, Some(CouncilResponse::Refused { .. })));

        inner.state.security_state.api_tokens.push(leased_token());
        let name = inner.state.security_state.api_tokens[0].name.clone();
        let before = inner.state.security_state.api_tokens[0].clone();
        let response = inner.apply_request(&RaftRequest::RotateApiToken(rotation_for(&name, 1)));
        assert!(matches!(response, Some(CouncilResponse::Refused { .. })));
        assert_eq!(inner.state.security_state.api_tokens[0], before);
    }

    #[test]
    fn apply_allocate_serial_increments() {
        let mut inner = StateMachineInner::default();
        assert_eq!(inner.state.security_state.next_serial, 0);

        // Each apply returns the distinct serial it allocated — so two callers
        // never derive the same value.
        let first = inner.apply_request(&RaftRequest::AllocateSerial);
        assert_eq!(first, Some(CouncilResponse::SerialAllocated { serial: 0 }));
        assert_eq!(inner.state.security_state.next_serial, 1);

        let second = inner.apply_request(&RaftRequest::AllocateSerial);
        assert_eq!(second, Some(CouncilResponse::SerialAllocated { serial: 1 }));
        assert_eq!(inner.state.security_state.next_serial, 2);

        assert_ne!(first, second);

        // Requests without a bespoke response return None.
        assert_eq!(inner.apply_request(&RaftRequest::Noop), None);
    }

    // ---- cluster upgrade state (Phase 14) ----

    fn upgrade_state(upgrade_id: &str) -> crate::upgrade::types::ClusterUpgradeState {
        crate::upgrade::types::ClusterUpgradeState {
            upgrade_id: upgrade_id.to_string(),
            target_version: "v0.2.0".parse().unwrap(),
            binaries: Vec::new(),
            parallel: 1,
            direction: crate::upgrade::types::UpgradeDirection::Upgrade,
            phase: crate::upgrade::types::ClusterUpgradePhase::Preparing,
            registry_address: String::new(),
            allow_downgrade: false,
            nodes: vec![],
        }
    }

    #[test]
    fn upgrade_update_replaces_active_state() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });
        let mut advanced = upgrade_state("up-1");
        advanced.phase = crate::upgrade::types::ClusterUpgradePhase::UpgradingWorkers;
        assert_eq!(
            inner.apply_request(&RaftRequest::UpgradeUpdate {
                state: Box::new(advanced.clone()),
            }),
            None
        );

        assert_eq!(inner.state.active_upgrade, Some(advanced));
        assert!(inner.state.upgrade_history.is_empty());
    }

    fn os_rollout(id: &str) -> crate::os::rollout::OsRollout {
        crate::os::rollout::plan(
            id,
            "2026.42.0",
            "https://example/os-channel.json",
            "n1",
            vec![(
                "n1".into(),
                "10.0.0.1:9117".into(),
                true,
                "2026.41.0".into(),
            )],
            0,
        )
    }

    fn is_refused(response: Option<CouncilResponse>) -> bool {
        matches!(response, Some(CouncilResponse::Refused { .. }))
    }

    #[test]
    fn an_os_rollout_and_a_bun_upgrade_never_overlap() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(os_rollout("os-1")),
            replaces: None,
        });
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state("up-1")),
                replaces: None,
            }
        )));
        assert!(
            inner.state.active_upgrade.is_none(),
            "no bun upgrade during an OS rollout"
        );
        assert!(is_refused(inner.apply_request(
            &RaftRequest::OsRolloutStart {
                rollout: Box::new(os_rollout("os-2")),
                replaces: None,
            }
        )));
        assert_eq!(inner.state.os_rollout.as_ref().unwrap().rollout_id, "os-1");

        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        assert!(inner.state.os_rollout.is_none());
        assert_eq!(inner.state.os_rollout_history.len(), 1);

        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });
        assert!(is_refused(inner.apply_request(
            &RaftRequest::OsRolloutStart {
                rollout: Box::new(os_rollout("os-3")),
                replaces: None,
            }
        )));
        assert!(
            inner.state.os_rollout.is_none(),
            "no OS rollout during a bun upgrade"
        );
    }

    #[test]
    fn a_paused_os_rollout_can_be_resumed_under_a_new_id() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(os_rollout("os-1")),
            replaces: None,
        });
        let mut paused = os_rollout("os-1");
        paused.phase = crate::os::rollout::OsRolloutPhase::Paused {
            reason: "n1 fell back".into(),
        };
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(paused.clone()),
        });
        assert_eq!(
            inner.apply_request(&RaftRequest::OsRolloutStart {
                rollout: Box::new(crate::os::rollout::resume(paused, 10, None).unwrap()),
                replaces: Some(ReplacesPaused::Resume { id: "os-1".into() }),
            }),
            None
        );
        assert_eq!(
            inner.state.os_rollout.as_ref().unwrap().rollout_id,
            "os-1-retry"
        );
    }

    /// The leader's loop reads the rollout, waits on a node for up to 30 s
    /// and writes what it learnt. `relish os abort` in that window writes
    /// `Aborted`, then clears it; the late `Running` write must not bring
    /// the rollout back.
    #[test]
    fn a_stale_os_rollout_update_after_an_abort_leaves_it_cleared() {
        let mut inner = StateMachineInner::default();
        let running = os_rollout("os-1");
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(running.clone()),
            replaces: None,
        });
        let mut aborted = running.clone();
        aborted.phase = crate::os::rollout::OsRolloutPhase::Aborted {
            reason: "aborted by the operator".into(),
        };
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(aborted),
        });
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });

        let mut stale = running;
        stale.nodes[0].phase = crate::os::rollout::OsNodePhase::Draining;
        assert!(is_refused(inner.apply_request(
            &RaftRequest::OsRolloutUpdate {
                rollout: Box::new(stale.clone()),
            }
        )));
        assert!(inner.state.os_rollout.is_none(), "the abort stands");
        // Nor can the same id start again.
        assert!(is_refused(inner.apply_request(
            &RaftRequest::OsRolloutStart {
                rollout: Box::new(stale),
                replaces: None,
            }
        )));
        assert!(inner.state.os_rollout.is_none());
    }

    /// The same stale write landing between the abort's two writes.
    #[test]
    fn a_stale_os_rollout_update_between_abort_and_clear_is_refused() {
        let mut inner = StateMachineInner::default();
        let running = os_rollout("os-1");
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(running.clone()),
            replaces: None,
        });
        let mut aborted = running.clone();
        aborted.phase = crate::os::rollout::OsRolloutPhase::Aborted {
            reason: "aborted by the operator".into(),
        };
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(aborted.clone()),
        });

        assert!(is_refused(inner.apply_request(
            &RaftRequest::OsRolloutUpdate {
                rollout: Box::new(running),
            }
        )));
        assert_eq!(inner.state.os_rollout, Some(aborted));
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        assert!(inner.state.os_rollout.is_none());
        assert_eq!(inner.state.os_rollout_history.len(), 1);
    }

    #[test]
    fn an_os_rollout_update_never_starts_a_rollout() {
        let mut inner = StateMachineInner::default();
        assert!(is_refused(inner.apply_request(
            &RaftRequest::OsRolloutUpdate {
                rollout: Box::new(os_rollout("os-1")),
            }
        )));
        assert!(inner.state.os_rollout.is_none());
    }

    // ---- the cordon record (#2106) ----

    use crate::cluster::cordon::CordonReason;

    fn cordon(node: &str, reason: CordonReason, set_by: &str) -> RaftRequest {
        cordon_at(node, reason, set_by, 1_000)
    }

    fn cordon_at(node: &str, reason: CordonReason, set_by: &str, at: u64) -> RaftRequest {
        RaftRequest::Cordon {
            node_id: node.into(),
            reason,
            set_by: set_by.into(),
            set_at_unix_ms: at,
        }
    }

    fn uncordon(node: &str, reason: CordonReason) -> RaftRequest {
        RaftRequest::Uncordon {
            node_id: node.into(),
            reason,
        }
    }

    #[test]
    fn an_operator_cordon_records_who_set_it_until_it_is_cleared() {
        let mut inner = StateMachineInner::default();
        assert_eq!(
            inner.apply_request(&cordon("n1", CordonReason::Operator, "alice")),
            None
        );
        let marks = inner.state.cordons.of_node("n1");
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].reason, CordonReason::Operator);
        assert_eq!(marks[0].set_by, "alice");
        assert_eq!(marks[0].set_at_unix_ms, 1_000, "the entry's time");
        assert_eq!(
            inner.apply_request(&uncordon("n1", CordonReason::Operator)),
            None
        );
        assert!(!inner.state.cordons.is_cordoned("n1"));
        // Clearing again is a no-op, not a refusal: a retried uncordon lands.
        assert_eq!(
            inner.apply_request(&uncordon("n1", CordonReason::Operator)),
            None
        );
    }

    #[test]
    fn a_direct_write_never_sets_or_clears_a_subsystems_reason() {
        let mut inner = StateMachineInner::default();
        for reason in [
            CordonReason::Drain,
            CordonReason::Upgrade,
            CordonReason::OsRollout,
            CordonReason::Fault,
        ] {
            assert!(is_refused(
                inner.apply_request(&cordon("n1", reason, "mallory"))
            ));
        }
        assert!(!inner.state.cordons.is_cordoned("n1"));

        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = crate::os::rollout::OsNodePhase::Draining;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        });
        assert!(is_refused(
            inner.apply_request(&uncordon("n1", CordonReason::OsRollout))
        ));
        assert!(inner.state.cordons.holds("n1", CordonReason::OsRollout));
    }

    #[test]
    fn a_cordon_needs_a_node_and_a_setter_and_refuses_a_retired_node() {
        let mut inner = StateMachineInner::default();
        assert!(is_refused(inner.apply_request(&cordon(
            "",
            CordonReason::Operator,
            "alice"
        ))));
        assert!(is_refused(inner.apply_request(&cordon(
            "n1",
            CordonReason::Operator,
            ""
        ))));
        let long = "x".repeat(crate::cluster::cordon::MAX_SET_BY_BYTES + 1);
        assert!(is_refused(inner.apply_request(&cordon(
            "n1",
            CordonReason::Operator,
            &long
        ))));
        inner.state.security_state.crl.retired_nodes.insert(
            "gone".into(),
            crate::cluster::retirement::NodeRetirement {
                node_id: "gone".into(),
                retired_by: "operator".into(),
                reason: "powered off".into(),
                retired_at_unix_ms: 1,
                released_placements: Default::default(),
                released_registry_writers: Default::default(),
                released_node_fault: None,
                released_endpoint_consumer: false,
                held_copies_lost: Vec::new(),
            },
        );
        assert!(is_refused(inner.apply_request(&cordon(
            "gone",
            CordonReason::Operator,
            "alice"
        ))));
        assert!(inner.state.cordons.is_empty());
    }

    #[test]
    fn a_second_operator_cordon_replaces_the_first_and_anyone_s_uncordon_clears_it() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&cordon_at("n1", CordonReason::Operator, "alice", 1_000));
        assert_eq!(
            inner.apply_request(&cordon_at("n1", CordonReason::Operator, "bob", 2_000)),
            None
        );
        let marks = inner.state.cordons.of_node("n1");
        assert_eq!(marks.len(), 1, "one operator mark per node: {marks:?}");
        assert_eq!(
            (marks[0].set_by.as_str(), marks[0].set_at_unix_ms),
            ("bob", 2_000)
        );
        // An uncordon names no setter: whoever sends it clears the mark.
        assert_eq!(
            inner.apply_request(&uncordon("n1", CordonReason::Operator)),
            None
        );
        assert!(!inner.state.cordons.is_cordoned("n1"));
    }

    #[test]
    fn a_cordon_refuses_a_name_that_is_not_a_node_and_a_setter_with_control_characters() {
        let mut inner = StateMachineInner::default();
        for node in ["Node-1", "n1.example", "n 1", &"n".repeat(64)] {
            assert!(
                is_refused(inner.apply_request(&cordon(node, CordonReason::Operator, "alice"))),
                "{node:?}"
            );
        }
        for set_by in ["alice\u{1b}[2J", "alice\nbob", "alice\u{7f}"] {
            assert!(
                is_refused(inner.apply_request(&cordon("n1", CordonReason::Operator, set_by))),
                "{set_by:?}"
            );
        }
        assert!(is_refused(inner.apply_request(&cordon_at(
            "n1",
            CordonReason::Operator,
            "alice",
            0
        ))));
        assert!(inner.state.cordons.is_empty());
        assert!(is_refused(
            inner.apply_request(&uncordon("N1", CordonReason::Operator))
        ));
    }

    #[test]
    fn the_record_refuses_a_new_node_once_full_but_takes_a_node_it_holds() {
        use crate::cluster::cordon::MAX_CORDONED_NODES;
        let mut inner = StateMachineInner::default();
        for index in 0..MAX_CORDONED_NODES {
            inner
                .state
                .cordons
                .set(&format!("n{index}"), CordonReason::Operator, "alice", 1);
        }
        assert!(is_refused(inner.apply_request(&cordon(
            "extra",
            CordonReason::Operator,
            "alice"
        ))));
        assert!(!inner.state.cordons.is_cordoned("extra"));
        assert_eq!(
            inner.apply_request(&cordon("n7", CordonReason::Operator, "bob")),
            None,
            "a node already held may be cordoned again"
        );
    }

    #[test]
    fn decommissioning_a_node_clears_every_cordon_and_no_run_puts_one_back() {
        use crate::os::rollout::OsNodePhase;
        use crate::upgrade::types::NodeUpgradePhase;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&cordon("n1", CordonReason::Operator, "alice"));
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout.clone()),
            replaces: None,
        });
        // The operator's, the rollout's and its drain's (#661).
        assert_eq!(inner.state.cordons.of_node("n1").len(), 3);
        assert!(matches!(
            inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: "n1".into(),
                retired_by: "operator".into(),
                reason: "powered off".into(),
                retired_at_unix_ms: 20,
                membership_log_id: None,
            }),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        assert!(!inner.state.cordons.is_cordoned("n1"));

        // The rollout's next step still lists n1 as draining: the retired
        // node stays out of the record.
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout),
        });
        assert!(!inner.state.cordons.is_cordoned("n1"));
        assert!(inner.state.drains.is_empty(), "nor a drain for it");
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrading("up-1", &[("n1", NodeUpgradePhase::Directed)])),
            replaces: None,
        });
        assert!(inner.state.cordons.is_empty());
    }

    fn upgrading(
        upgrade_id: &str,
        phases: &[(&str, crate::upgrade::types::NodeUpgradePhase)],
    ) -> crate::upgrade::types::ClusterUpgradeState {
        let mut state = upgrade_state(upgrade_id);
        state.phase = crate::upgrade::types::ClusterUpgradePhase::UpgradingWorkers;
        state.nodes = phases
            .iter()
            .map(|(node, phase)| crate::upgrade::types::NodeUpgradeRecord {
                node_id: (*node).into(),
                address: format!("{node}:9117"),
                role: crate::upgrade::types::NodeRole::Worker,
                platform: None,
                from_version: None,
                phase: phase.clone(),
                since: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(5)),
                directive_retry: None,
            })
            .collect();
        state
    }

    #[test]
    fn a_bun_upgrade_writes_its_cordon_in_the_entry_that_moves_a_node() {
        use crate::upgrade::types::NodeUpgradePhase;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrading(
                "up-1",
                &[
                    ("w1", NodeUpgradePhase::Directed),
                    ("w2", NodeUpgradePhase::Pending),
                ],
            )),
            replaces: None,
        });
        assert_eq!(
            inner.state.cordons.nodes().collect::<Vec<_>>(),
            vec!["w1"],
            "only the node swapping its binary is cordoned"
        );
        assert_eq!(inner.state.cordons.of_node("w1")[0].set_by, "upgrade up-1");
        assert_eq!(
            inner.state.cordons.of_node("w1")[0].set_at_unix_ms,
            5_000,
            "when the run directed the node"
        );

        // w1 is done and w2's turn comes: the same entry moves the mark.
        inner.apply_request(&RaftRequest::UpgradeUpdate {
            state: Box::new(upgrading(
                "up-1",
                &[
                    ("w1", NodeUpgradePhase::Healthy),
                    ("w2", NodeUpgradePhase::Verifying),
                ],
            )),
        });
        assert_eq!(inner.state.cordons.nodes().collect::<Vec<_>>(), vec!["w2"]);

        inner.apply_request(&RaftRequest::UpgradeClear {
            upgrade_id: "up-1".into(),
        });
        assert!(
            inner.state.cordons.is_empty(),
            "a cleared upgrade holds nothing"
        );
    }

    #[test]
    fn a_superseded_upgrade_hands_its_cordon_to_the_new_one() {
        use crate::upgrade::types::NodeUpgradePhase;
        let mut inner = StateMachineInner::default();
        let mut paused = upgrading("up-1", &[("w1", NodeUpgradePhase::Directed)]);
        paused.phase = crate::upgrade::types::ClusterUpgradePhase::Paused {
            reason: "w1 failed".into(),
        };
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(paused),
            replaces: None,
        });
        let response = inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrading("up-2", &[("w2", NodeUpgradePhase::Directed)])),
            replaces: Some(ReplacesPaused::Supersede {
                id: "up-1".into(),
                reason: "operator started another".into(),
            }),
        });
        assert!(!is_refused(response.clone()), "{response:?}");
        assert!(!inner.state.cordons.is_cordoned("w1"));
        assert_eq!(inner.state.cordons.of_node("w2")[0].set_by, "upgrade up-2");
    }

    /// A paused run keeps holding a node it directed (its swap may still be
    /// under way); `abort` refuses until no node is swapping, so an aborted
    /// run holds nothing.
    #[test]
    fn a_paused_upgrade_holds_its_swapping_node_and_an_aborted_one_holds_none() {
        use crate::upgrade::types::{ClusterUpgradePhase, NodeUpgradePhase};
        let mut inner = StateMachineInner::default();
        let mut run = upgrading(
            "up-1",
            &[
                ("w1", NodeUpgradePhase::Directed),
                (
                    "w2",
                    NodeUpgradePhase::Failed {
                        reason: "w2 did not verify".into(),
                    },
                ),
            ],
        );
        run.phase = ClusterUpgradePhase::Paused {
            reason: "w2 failed".into(),
        };
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(run.clone()),
            replaces: None,
        });
        assert!(inner.state.cordons.holds("w1", CordonReason::Upgrade));
        assert!(
            crate::upgrade::orchestrator::abort(run.clone(), "operator").is_err(),
            "abort waits for w1"
        );

        run.nodes[0].phase = NodeUpgradePhase::Failed {
            reason: "w1 reverted".into(),
        };
        let aborted = crate::upgrade::orchestrator::abort(run, "operator").unwrap();
        inner.apply_request(&RaftRequest::UpgradeUpdate {
            state: Box::new(aborted),
        });
        assert!(inner.state.cordons.is_empty());
    }

    #[test]
    fn an_os_rollout_writes_its_cordon_and_ending_it_releases_the_node() {
        use crate::os::rollout::{OsNodePhase, OsRolloutPhase};
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout.clone()),
            replaces: None,
        });
        assert!(inner.state.cordons.is_empty(), "a pending node isn't held");

        rollout.nodes[0].phase = OsNodePhase::Draining;
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout.clone()),
        });
        let marks = inner.state.cordons.of_node("n1");
        let mark = marks
            .iter()
            .find(|mark| mark.reason == CordonReason::OsRollout)
            .expect("the rollout's mark");
        assert_eq!(mark.set_by, "OS rollout os-1");

        // A paused rollout cordons nothing.
        rollout.phase = OsRolloutPhase::Paused {
            reason: "n1 failed".into(),
        };
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout.clone()),
        });
        assert!(inner.state.cordons.is_empty());

        rollout.phase = OsRolloutPhase::Running;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: Some(ReplacesPaused::Resume { id: "os-1".into() }),
        });
        assert!(inner.state.cordons.holds("n1", CordonReason::OsRollout));
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        assert!(inner.state.cordons.is_empty());
    }

    /// #661: the OS rollout drains each node through the same drain
    /// `relish drain` starts. The council writes the node's drain record in
    /// the entry that moves the node to draining, timed from the node's
    /// phase, and removes it in the entry that marks the node done.
    #[test]
    fn an_os_rollout_drains_each_node_it_holds_and_ends_the_drain_when_done() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout.clone()),
            replaces: None,
        });
        assert!(
            inner.state.drains.is_empty(),
            "a pending node isn't drained"
        );

        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout.nodes[0].since = 1_000;
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout.clone()),
        });
        let record = inner.state.drains.get("n1").expect("n1 is drained");
        assert_eq!(record.set_by, "OS rollout os-1");
        assert_eq!(record.started_at_unix_secs, 1_000);
        assert_eq!(
            record.timeout_secs,
            crate::os::rollout::DRAIN_TIMEOUT.as_secs()
        );
        assert!(!record.force, "a rollout never forces a drain");
        assert!(inner.state.cordons.holds("n1", CordonReason::Drain));

        // Rebooting: still drained, so nothing moves back on.
        rollout.nodes[0].phase = OsNodePhase::Updating;
        rollout.nodes[0].since = 1_400;
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout.clone()),
        });
        // The same drain, started when the node started draining: a new
        // start time would read as a second drain of the node in the
        // timeline (the review of #3131).
        assert_eq!(inner.state.drains["n1"].started_at_unix_secs, 1_000);

        rollout.nodes[0].phase = OsNodePhase::Done;
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout),
        });
        assert!(inner.state.drains.is_empty());
        assert!(
            !inner.state.cordons.is_cordoned("n1"),
            "uncordoned once done"
        );
    }

    /// A stalled drain pauses the rollout and keeps the node drained and
    /// cordoned; an abort releases it.
    #[test]
    fn a_rollout_paused_on_a_stalled_drain_keeps_the_node_drained_until_it_ends() {
        use crate::os::rollout::{OsNodePhase, OsRolloutPhase};
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout.clone()),
            replaces: None,
        });
        rollout.nodes[0].phase = OsNodePhase::DrainStalled {
            reason: "n1: its drain didn't finish".into(),
        };
        rollout.phase = OsRolloutPhase::Paused {
            reason: "n1: its drain didn't finish".into(),
        };
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout.clone()),
        });
        assert!(inner.state.drains.contains_key("n1"));
        assert!(inner.state.cordons.holds("n1", CordonReason::Drain));
        assert!(inner.state.cordons.holds("n1", CordonReason::OsRollout));

        rollout.phase = OsRolloutPhase::Aborted {
            reason: "operator".into(),
        };
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout),
        });
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        assert!(inner.state.drains.is_empty());
        assert!(inner.state.cordons.is_empty());
    }

    fn operator_drain(node: &str) -> RaftRequest {
        RaftRequest::DrainStart {
            node_id: node.into(),
            set_by: "alice".into(),
            started_at_unix_secs: 50,
            timeout_secs: 600,
            force: false,
            move_volumes: false,
        }
    }

    /// An operator's own drain is theirs: the rollout waits on it but
    /// never rewrites or ends it, so it outlives the rollout.
    #[test]
    fn an_operators_drain_outlives_the_os_rollout() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&operator_drain("n1"));
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout.clone()),
            replaces: None,
        });
        assert_eq!(inner.state.drains["n1"].set_by, "alice");
        rollout.nodes[0].phase = OsNodePhase::Done;
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout),
        });
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        assert_eq!(inner.state.drains["n1"].set_by, "alice");
        assert!(inner.state.cordons.holds("n1", CordonReason::Drain));
    }

    /// The review of #3106 (R1): an operator's drain on a node the rollout
    /// holds, then `relish uncordon`. The operator's drain ends, and the
    /// rollout's own drain is back in the same entry, so the node never
    /// sits drained by nobody, its replicas moved without a surge.
    #[test]
    fn uncordoning_an_operators_drain_on_a_node_the_rollout_holds_puts_the_rollouts_back() {
        use crate::cluster::drain::DrainOwner;
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout.nodes[0].since = 700;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        });
        inner.apply_request(&operator_drain("n1"));
        assert_eq!(inner.state.drains["n1"].owner, DrainOwner::Operator);
        inner.apply_request(&uncordon("n1", CordonReason::Operator));
        let record = inner
            .state
            .drains
            .get("n1")
            .expect("the rollout's drain is back");
        assert_eq!(
            record.owner,
            DrainOwner::OsRollout {
                rollout_id: "os-1".into()
            }
        );
        assert_eq!(record.started_at_unix_secs, 700);
        assert!(inner.state.cordons.holds("n1", CordonReason::Drain));
    }

    /// The review of #3106 (M1): who owns a drain is a field, not a
    /// prefix of `set_by`. A principal whose name starts like a rollout's
    /// still owns an operator's drain, which the rollout leaves alone.
    #[test]
    fn a_principal_named_like_a_rollout_still_owns_an_operators_drain() {
        use crate::cluster::drain::DrainOwner;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::DrainStart {
            node_id: "n1".into(),
            set_by: "OS rollout os-9".into(),
            started_at_unix_secs: 50,
            timeout_secs: 600,
            force: false,
            move_volumes: false,
        });
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(os_rollout("os-1")),
            replaces: None,
        });
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        assert_eq!(inner.state.drains["n1"].owner, DrainOwner::Operator);
    }

    // ---- one cordon line per drain (#3206) ----

    fn drain_at(node: &str, set_by: &str, started_at_unix_secs: u64, force: bool) -> RaftRequest {
        RaftRequest::DrainStart {
            node_id: node.into(),
            set_by: set_by.into(),
            started_at_unix_secs,
            timeout_secs: 600,
            force,
            move_volumes: false,
        }
    }

    /// The node's drain mark: who set it, and when in Unix milliseconds.
    fn drain_mark(inner: &StateMachineInner, node: &str) -> Option<(String, u64)> {
        inner
            .state
            .cordons
            .of_node(node)
            .into_iter()
            .find(|mark| mark.reason == CordonReason::Drain)
            .map(|mark| (mark.set_by, mark.set_at_unix_ms))
    }

    /// What a leader that looked before `request` records for the cordon
    /// record after it: `(node, set_by, set)` per change.
    fn cordon_lines_of(
        inner: &mut StateMachineInner,
        request: &RaftRequest,
    ) -> Vec<(String, String, bool)> {
        let mut seen = Some(inner.state.cordons.clone());
        assert_eq!(inner.apply_request(request), None);
        crate::cluster::orchestrate::cordon_changes_since(&mut seen, &inner.state.cordons)
            .into_iter()
            .filter(|change| change.reason == CordonReason::Drain)
            .map(|change| (change.node, change.set_by, change.set))
            .collect()
    }

    /// #3206: a drain that timed out and is started again in a later
    /// second, by the same operator, is the same cordon. Its mark keeps the
    /// time the node was first cordoned, so the timeline has no second
    /// "cordoned by a drain" line; the drain record takes the new start.
    #[test]
    fn a_drain_started_again_keeps_its_cordon_mark() {
        let mut inner = StateMachineInner::default();
        let first = cordon_lines_of(&mut inner, &drain_at("n1", "alice", 1_000, false));
        assert_eq!(first, [("n1".to_string(), "alice".to_string(), true)]);
        assert_eq!(drain_mark(&inner, "n1"), Some(("alice".into(), 1_000_000)));

        let again = cordon_lines_of(&mut inner, &drain_at("n1", "alice", 1_700, true));
        assert_eq!(again, [], "the node never stopped being cordoned");
        assert_eq!(drain_mark(&inner, "n1"), Some(("alice".into(), 1_000_000)));
        let record = &inner.state.drains["n1"];
        assert_eq!(record.started_at_unix_secs, 1_700);
        assert!(record.force);
    }

    /// A drain that ended with `relish uncordon` took its mark with it. The
    /// next drain of the node is a new cordon, with its own time and its
    /// own line, whether or not the leader looked in between.
    #[test]
    fn a_new_drain_after_uncordon_is_a_new_cordon() {
        let mut inner = StateMachineInner::default();
        let before = inner.state.cordons.clone();
        let line = |set: bool| [("n1".to_string(), "alice".to_string(), set)];
        let first = cordon_lines_of(&mut inner, &drain_at("n1", "alice", 1_000, false));
        assert_eq!(first, line(true));
        let during = inner.state.cordons.clone();

        let ended = cordon_lines_of(&mut inner, &uncordon("n1", CordonReason::Operator));
        assert_eq!(ended, line(false));
        assert_eq!(drain_mark(&inner, "n1"), None);

        let second = cordon_lines_of(&mut inner, &drain_at("n1", "alice", 1_700, false));
        assert_eq!(second, line(true));
        assert_eq!(drain_mark(&inner, "n1"), Some(("alice".into(), 1_700_000)));

        // A leader that last looked during the first drain, and next looks
        // during the second, still sees a cordon set: the mark's time moved.
        let mut seen = Some(during);
        let changes =
            crate::cluster::orchestrate::cordon_changes_since(&mut seen, &inner.state.cordons);
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert!(changes[0].set);
        // And one that last looked before either sees one cordon.
        let mut seen = Some(before);
        let changes =
            crate::cluster::orchestrate::cordon_changes_since(&mut seen, &inner.state.cordons);
        assert_eq!(changes.len(), 1, "{changes:?}");
    }

    /// Another operator starting the drain again takes it over: the mark
    /// names them from then, so the timeline says who holds the node now.
    #[test]
    fn a_drain_started_again_by_someone_else_is_their_cordon() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&drain_at("n1", "alice", 1_000, false));
        let again = cordon_lines_of(&mut inner, &drain_at("n1", "bob", 1_700, true));
        assert_eq!(again, [("n1".to_string(), "bob".to_string(), true)]);
        assert_eq!(drain_mark(&inner, "n1"), Some(("bob".into(), 1_700_000)));
    }

    /// A node holds one drain mark, and it follows the node's one drain
    /// record. An operator's drain on a node an OS rollout drains replaces
    /// the rollout's record, so the mark becomes the operator's: a cordon
    /// line in their name. Their uncordon ends it and puts the rollout's
    /// drain back in the same entry: a cordon line in the rollout's name,
    /// and no "cleared" line, as the node held a drain mark throughout.
    #[test]
    fn an_operators_drain_on_a_rollouts_node_is_another_cordon_and_so_is_the_rollouts_return() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout.nodes[0].since = 700;
        let rollouts = ("n1".to_string(), "OS rollout os-1".to_string(), true);
        let started = cordon_lines_of(
            &mut inner,
            &RaftRequest::OsRolloutStart {
                rollout: Box::new(rollout),
                replaces: None,
            },
        );
        assert_eq!(started, std::slice::from_ref(&rollouts));
        assert_eq!(
            drain_mark(&inner, "n1"),
            Some(("OS rollout os-1".into(), 700_000))
        );

        let operators = cordon_lines_of(&mut inner, &drain_at("n1", "alice", 1_000, false));
        assert_eq!(operators, [("n1".to_string(), "alice".to_string(), true)]);
        assert_eq!(drain_mark(&inner, "n1"), Some(("alice".into(), 1_000_000)));

        let back = cordon_lines_of(&mut inner, &uncordon("n1", CordonReason::Operator));
        assert_eq!(back, [rollouts]);
        assert_eq!(
            drain_mark(&inner, "n1"),
            Some(("OS rollout os-1".into(), 700_000))
        );
    }

    /// The reverse: an OS rollout reaching a node an operator already
    /// drains leaves their drain and its mark alone, so no drain cordon
    /// line. (The rollout's own `os_rollout` mark is another reason.)
    #[test]
    fn an_os_rollout_on_an_operators_draining_node_sets_no_drain_cordon() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&drain_at("n1", "alice", 1_000, false));
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout.nodes[0].since = 1_700;
        let started = cordon_lines_of(
            &mut inner,
            &RaftRequest::OsRolloutStart {
                rollout: Box::new(rollout),
                replaces: None,
            },
        );
        assert_eq!(started, []);
        assert_eq!(drain_mark(&inner, "n1"), Some(("alice".into(), 1_000_000)));
        assert!(inner.state.cordons.holds("n1", CordonReason::OsRollout));
    }

    /// Whose a drain is decides whether it's the same drain, not the name
    /// on it (#661): an operator whose token is named like the rollout
    /// takes the rollout's drain over, and that's a new cordon with its own
    /// time, as is the rollout's drain coming back.
    #[test]
    fn a_drain_changing_owner_is_a_new_cordon_even_under_the_same_name() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout.nodes[0].since = 700;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        });
        let name = "OS rollout os-1";
        let taken = cordon_lines_of(&mut inner, &drain_at("n1", name, 1_000, false));
        assert_eq!(taken, [("n1".to_string(), name.to_string(), true)]);
        assert_eq!(drain_mark(&inner, "n1"), Some((name.into(), 1_000_000)));

        let back = cordon_lines_of(&mut inner, &uncordon("n1", CordonReason::Operator));
        assert_eq!(back, [("n1".to_string(), name.to_string(), true)]);
        assert_eq!(drain_mark(&inner, "n1"), Some((name.into(), 700_000)));
    }

    /// A new leader has no memory of the cordon record. Its first look
    /// only seeds what it has seen, so taking over in the middle of a drain
    /// logs no cordon, and nor does the drain being started again after.
    #[test]
    fn a_new_leader_mid_drain_logs_no_cordon_for_it() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&drain_at("n1", "alice", 1_000, false));
        let mut seen = None;
        let seeded =
            crate::cluster::orchestrate::cordon_changes_since(&mut seen, &inner.state.cordons);
        assert!(seeded.is_empty(), "{seeded:?}");
        inner.apply_request(&drain_at("n1", "alice", 1_700, true));
        let again =
            crate::cluster::orchestrate::cordon_changes_since(&mut seen, &inner.state.cordons);
        assert!(again.is_empty(), "{again:?}");
    }

    /// `relish uncordon` (`Uncordon` of the operator's reason, #3098) ends a
    /// drain, but not the one a running rollout holds: the node is about to
    /// reboot, so the rollout's drain is back in the same entry. `relish os
    /// abort` ends that.
    #[test]
    fn uncordon_leaves_the_drain_a_running_os_rollout_holds() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        });
        inner.apply_request(&uncordon("n1", CordonReason::Operator));
        assert_eq!(inner.state.drains["n1"].set_by, "OS rollout os-1");
        assert!(inner.state.cordons.holds("n1", CordonReason::Drain));

        // An operator's drain on another node still ends.
        inner.apply_request(&operator_drain("n2"));
        inner.apply_request(&uncordon("n2", CordonReason::Operator));
        assert!(!inner.state.drains.contains_key("n2"));
    }

    /// The review of #3106 round 4 (R4-1): uncordoning a node the rollout
    /// is updating leaves the rollout's drain exactly as it was, start time
    /// included, so the timeline sees one drain and its timeout doesn't
    /// start again.
    #[test]
    fn uncordoning_a_node_the_rollout_is_updating_leaves_its_drain_untouched() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        rollout.nodes[0].since = 1_000;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout.clone()),
            replaces: None,
        });
        rollout.nodes[0].phase = OsNodePhase::Updating;
        rollout.nodes[0].since = 1_400;
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(rollout),
        });
        let before = inner.state.drains["n1"].clone();
        assert_eq!(before.started_at_unix_secs, 1_000);
        inner.apply_request(&uncordon("n1", CordonReason::Operator));
        assert_eq!(inner.state.drains["n1"], before);
        assert!(inner.state.cordons.holds("n1", CordonReason::Drain));
    }

    #[test]
    fn two_reasons_with_one_cleared_leave_the_node_cordoned() {
        use crate::os::rollout::OsNodePhase;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&cordon("n1", CordonReason::Operator, "alice"));
        let mut rollout = os_rollout("os-1");
        rollout.nodes[0].phase = OsNodePhase::Updating;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        });
        // The operator's, the rollout's and its drain's (#661).
        assert_eq!(inner.state.cordons.of_node("n1").len(), 3);

        // The rollout finishes: the operator's cordon still holds the node.
        inner.apply_request(&RaftRequest::OsRolloutClear {
            rollout_id: "os-1".into(),
        });
        assert!(inner.state.cordons.is_cordoned("n1"));
        assert!(inner.state.cordons.holds("n1", CordonReason::Operator));

        // And the other way round: the operator uncordons mid-rollout.
        let mut rollout = os_rollout("os-2");
        rollout.nodes[0].phase = OsNodePhase::Draining;
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(rollout),
            replaces: None,
        });
        inner.apply_request(&uncordon("n1", CordonReason::Operator));
        assert!(inner.state.cordons.is_cordoned("n1"));
        assert!(inner.state.cordons.holds("n1", CordonReason::OsRollout));
    }

    #[tokio::test]
    async fn a_node_drain_fault_cordons_its_target_until_it_is_released() {
        use crate::smoker::reservation::NodeFaultReservation;
        use crate::smoker::types::{FaultRequest, FaultType};
        let mut sm = CouncilStateMachine::new();
        sm.apply_fixture(vec![openraft::Entry {
            log_id: log_id(1, 1),
            payload: EntryPayload::Membership(Membership::new(
                vec![std::collections::BTreeSet::from([1, 2, 3])],
                None::<std::collections::BTreeSet<u64>>,
            )),
        }])
        .await
        .unwrap();
        let grant = |sequence: u64, fault_type: FaultType| NodeFaultReservation {
            sequence,
            boot_id: "boot-a".into(),
            cleanup_after_unix_ms: 1,
            request: FaultRequest {
                workload: Default::default(),
                task_index: None,
                fault_type,
                target_node: Some("node-a".into()),
                target_service: String::new(),
                target_instance: None,
                namespace: None,
                duration: std::time::Duration::from_secs(1),
                injected_by: "operator".into(),
                reason: None,
                include_leader: true,
                override_safety: true,
                acknowledged: true,
                author: None,
            },
        };
        let reserve = |reservation: NodeFaultReservation| RaftRequest::ReserveNodeFault {
            reservation: Box::new(reservation),
            membership_log_id: Some(log_id(1, 1)),
            unavailable_voters: Default::default(),
        };
        sm.apply_fixture(vec![normal_entry(
            1,
            2,
            reserve(grant(1, FaultType::NodeDrain)),
        )])
        .await
        .unwrap();
        let cordons = sm.desired_state().await.cordons;
        assert!(cordons.holds("node-a", CordonReason::Fault));
        assert_eq!(cordons.of_node("node-a")[0].set_by, "node-drain fault 1");

        sm.apply_fixture(vec![normal_entry(
            1,
            3,
            RaftRequest::ReleaseNodeFault { sequence: 1 },
        )])
        .await
        .unwrap();
        assert!(sm.desired_state().await.cordons.is_empty());

        // A kill isn't a cordon: the node is going away, not staying idle.
        sm.apply_fixture(vec![normal_entry(
            1,
            4,
            reserve(grant(
                2,
                FaultType::NodeKill {
                    kill_containers: false,
                },
            )),
        )])
        .await
        .unwrap();
        assert!(sm.desired_state().await.cordons.is_empty());
    }

    #[test]
    fn the_cordon_record_survives_a_snapshot() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&cordon("n1", CordonReason::Operator, "alice"));
        let json = serde_json::to_vec(&inner.state).unwrap();
        let restored: DesiredState = serde_json::from_slice(&json).unwrap();
        assert_eq!(restored.cordons, inner.state.cordons);
    }

    // ---- drains (#656) ----

    fn drain_start(node: &str, set_by: &str, timeout_secs: u64, force: bool) -> RaftRequest {
        RaftRequest::DrainStart {
            node_id: node.into(),
            set_by: set_by.into(),
            started_at_unix_secs: 1_000,
            timeout_secs,
            force,
            move_volumes: false,
        }
    }

    /// A volume app placed on `node`, for a forced drain to stop.
    fn volume_app_on(inner: &mut StateMachineInner, node: &str) -> crate::meat::types::AppId {
        let app = crate::meat::types::AppId::new("db", "default");
        let mut spec: crate::config::AppSpec = toml::from_str(r#"image = "db:1""#).unwrap();
        spec.volumes.push(crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: None,
            size: None,
            holds_devices: false,
        });
        inner.state.apps.insert(app.clone(), spec);
        inner.state.scheduling.insert(
            app.clone(),
            vec![crate::meat::types::Placement {
                node_id: crate::meat::types::NodeId::new(node),
                resources: Default::default(),
                ordinal: 0,
            }],
        );
        app
    }

    #[test]
    fn a_drain_cordons_its_node_in_the_same_entry_until_it_ends() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&cordon("n1", CordonReason::Operator, "alice"));
        assert_eq!(
            inner.apply_request(&drain_start("n1", "bob", 600, false)),
            None
        );
        let record = &inner.state.drains["n1"];
        assert_eq!(record.set_by, "bob");
        assert_eq!(record.deadline_unix_secs(), 1_600);
        assert!(inner.state.cordons.holds("n1", CordonReason::Drain));
        assert_eq!(
            inner
                .state
                .cordons
                .of_node("n1")
                .iter()
                .find(|mark| mark.reason == CordonReason::Drain)
                .map(|mark| mark.set_by.as_str()),
            Some("bob")
        );

        // #3098: one entry ends the drain and clears the operator's cordon.
        assert_eq!(
            inner.apply_request(&uncordon("n1", CordonReason::Operator)),
            None
        );
        assert!(inner.state.drains.is_empty());
        assert!(
            inner.state.cordons.is_empty(),
            "the drain mark and the operator's went in the same entry"
        );
        // Uncordoning again changes nothing: a retried uncordon lands.
        assert_eq!(
            inner.apply_request(&uncordon("n1", CordonReason::Operator)),
            None
        );
    }

    /// #3098: `relish drain` with no `relish cordon` before it leaves no
    /// operator mark, and uncordon still ends the drain. Another
    /// subsystem's mark is not the operator's to clear, and stays.
    #[test]
    fn uncordon_ends_a_drain_with_no_operator_cordon_and_leaves_other_marks() {
        let mut inner = StateMachineInner::default();
        inner
            .state
            .cordons
            .set("n1", CordonReason::Upgrade, "upgrade up-1", 1);
        inner.apply_request(&drain_start("n1", "bob", 600, true));
        inner.apply_request(&drain_start("n2", "bob", 600, false));

        assert_eq!(
            inner.apply_request(&uncordon("n1", CordonReason::Operator)),
            None
        );
        assert!(!inner.state.drains.contains_key("n1"));
        assert!(!inner.state.cordons.holds("n1", CordonReason::Drain));
        assert!(inner.state.cordons.holds("n1", CordonReason::Upgrade));
        assert!(
            inner.state.cordons.holds("n2", CordonReason::Drain),
            "another node's drain is untouched"
        );
        // The drain's own mark still can't be cleared directly: that would
        // leave its record behind.
        assert!(is_refused(
            inner.apply_request(&uncordon("n2", CordonReason::Drain))
        ));
        assert!(inner.state.drains.contains_key("n2"));
    }

    /// Review of #3227: the council settles forced stops after every entry
    /// it applies, so a scale-down retires a stopped replica in the state
    /// itself, whichever request changed the count.
    #[test]
    fn a_scale_down_retires_a_forced_stop_in_the_entry_that_applies_it() {
        let mut inner = StateMachineInner::default();
        let db = volume_app_on(&mut inner, "n1");
        let fixed = crate::config::types::Replicas::Fixed;
        inner.state.apps.get_mut(&db).unwrap().replicas = fixed(2);
        inner.apply_request(&drain_start("n1", "bob", 600, true));
        let stops = &inner.state.drains["n1"].forced_stops;
        assert_eq!((stops.len(), stops[0].replicas_at_stop), (1, 2));

        // Whatever entry lowers the count, the next state has settled.
        inner.state.apps.get_mut(&db).unwrap().replicas = fixed(1);
        inner.apply_request(&RaftRequest::Noop);
        assert!(inner.state.drains["n1"].forced_stops.is_empty());
        assert_eq!(
            crate::cluster::drain::wanted_replicas(&inner.state, &db, &inner.state.apps[&db]),
            Some(1)
        );
    }

    /// Review of #3227: deleting an app drops the stops forced drains hold
    /// for it. Otherwise an app applied again under the same name would run
    /// that many short, until an uncordon nobody connects with it.
    #[test]
    fn deleting_an_app_drops_its_forced_stops() {
        let mut inner = StateMachineInner::default();
        let db = volume_app_on(&mut inner, "n1");
        inner.apply_request(&drain_start("n1", "bob", 600, true));
        assert_eq!(inner.state.drains["n1"].forced_stops.len(), 1);

        inner.apply_request(&RaftRequest::AppDelete { app_id: db.clone() });
        assert!(
            inner.state.drains["n1"].forced_stops.is_empty(),
            "{:?}",
            inner.state.drains["n1"].forced_stops
        );

        // The same name again: a new app, which wants its one replica.
        let spec: crate::config::AppSpec = toml::from_str(r#"image = "db:2""#).unwrap();
        inner.state.apps.insert(db.clone(), spec);
        assert_eq!(
            crate::cluster::drain::wanted_replicas(&inner.state, &db, &inner.state.apps[&db]),
            Some(1)
        );
    }

    /// #3227: the scheduler records that an app is short a pass or two
    /// after the drain starts, so a first forced drain finds no replica
    /// waiting and stops none. Run again once the replica waits, it stops
    /// it and keeps the stops already recorded; run a third time before
    /// the scheduler's next pass, it adds nothing.
    #[test]
    fn a_forced_drain_run_again_stops_the_replica_found_waiting() {
        use crate::cluster::drain::Blocker;
        let mut inner = StateMachineInner::default();
        let db = volume_app_on(&mut inner, "n1");
        let web = crate::meat::types::AppId::new("web", "default");
        inner
            .state
            .apps
            .insert(web.clone(), toml::from_str(r#"image = "web:1""#).unwrap());
        inner.state.scheduling.insert(
            web.clone(),
            vec![crate::meat::types::Placement {
                node_id: crate::meat::types::NodeId::new("n1"),
                resources: Default::default(),
                ordinal: 0,
            }],
        );

        inner.apply_request(&drain_start("n1", "bob", 600, true));
        let stops = inner.state.drains["n1"].forced_stops.clone();
        assert_eq!(stops.len(), 1, "only the volume app: {stops:?}");
        assert_eq!(
            (&stops[0].app, stops[0].blocker),
            (&db, Blocker::ManagedVolume)
        );

        // The scheduler's pass finds no node for web's replacement.
        inner.state.unschedulable.insert(
            web.clone(),
            crate::meat::types::Unschedulable {
                placed: 0,
                wanted: 1,
                reason: crate::meat::types::UnplacedReason::NoLabelMatch,
            },
        );
        for _ in 0..2 {
            inner.apply_request(&drain_start("n1", "bob", 600, true));
            let stops = inner.state.drains["n1"].forced_stops.clone();
            assert_eq!(stops.len(), 2, "{stops:?}");
            assert_eq!(
                (&stops[0].app, stops[0].blocker),
                (&db, Blocker::ManagedVolume)
            );
            assert_eq!((&stops[1].app, stops[1].blocker), (&web, Blocker::NoNode));
            assert_eq!(
                stops[1].reason,
                Some(crate::meat::types::UnplacedReason::NoLabelMatch)
            );
        }
    }

    #[test]
    fn a_drain_needs_a_node_a_setter_and_a_sane_timeout() {
        let mut inner = StateMachineInner::default();
        for request in [
            drain_start("", "bob", 600, false),
            drain_start("n1", "", 600, false),
            drain_start("n1", &"x".repeat(257), 600, false),
            drain_start("n1", "bob", 0, false),
            drain_start(
                "n1",
                "bob",
                crate::cluster::drain::MAX_TIMEOUT_SECS + 1,
                false,
            ),
        ] {
            assert!(is_refused(inner.apply_request(&request)), "{request:?}");
        }
        assert!(inner.state.drains.is_empty());
        assert!(inner.state.cordons.is_empty());
    }

    /// A forced drain records what it stopped, in the entry that forced
    /// it, and those stay stopped if the drain is started again unforced.
    #[test]
    fn a_forced_drain_records_what_it_stops() {
        let mut inner = StateMachineInner::default();
        let db = volume_app_on(&mut inner, "n1");
        inner.apply_request(&drain_start("n1", "bob", 600, false));
        assert!(inner.state.drains["n1"].forced_stops.is_empty());

        inner.apply_request(&drain_start("n1", "bob", 600, true));
        let stops = inner.state.drains["n1"].forced_stops.clone();
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].app, db);
        assert_eq!(
            stops[0].blocker,
            crate::cluster::drain::Blocker::ManagedVolume
        );

        inner.apply_request(&drain_start("n1", "bob", 900, false));
        assert_eq!(inner.state.drains["n1"].forced_stops, stops);
        assert_eq!(inner.state.drains["n1"].timeout_secs, 900);
    }

    /// A stateless app with one replica on each of `nodes`, ordinals from 0.
    fn web_on(inner: &mut StateMachineInner, nodes: &[&str]) -> crate::meat::types::AppId {
        let app = crate::meat::types::AppId::new("web", "default");
        inner.state.apps.insert(app.clone(), *web_spec("web:v1"));
        inner.state.scheduling.insert(
            app.clone(),
            nodes
                .iter()
                .enumerate()
                .map(|(ordinal, node)| crate::meat::types::Placement {
                    node_id: crate::meat::types::NodeId::new(*node),
                    resources: Default::default(),
                    ordinal: ordinal as u32,
                })
                .collect(),
        );
        app
    }

    /// An advance of `app`'s record at `generation` that grants `steps`.
    fn relocate(
        app: &crate::meat::types::AppId,
        generation: u64,
        steps: Vec<crate::meat::deploy_types::ReplicaStep>,
    ) -> RaftRequest {
        RaftRequest::RolloutsAdvanced {
            advances: vec![crate::meat::deploy_types::RolloutAdvance {
                relocate: steps,
                ..crate::meat::deploy_types::RolloutAdvance::new(app.clone(), generation, 5)
            }],
        }
    }

    fn replica_step(
        ordinal: u32,
        from: &str,
        holder: crate::meat::deploy_types::StepHolder,
    ) -> crate::meat::deploy_types::ReplicaStep {
        crate::meat::deploy_types::ReplicaStep {
            ordinal,
            from: from.into(),
            holder,
            unavailable: 1,
            surge: 1,
            granted_at_unix_ms: 5,
        }
    }

    /// #3098: a drain's step is granted with no rollout in flight, only
    /// for a replica committed on a node that is being drained.
    #[test]
    fn a_drain_step_names_a_replica_on_a_draining_node() {
        use crate::meat::deploy_types::StepHolder;
        let mut inner = StateMachineInner::default();
        let web = web_on(&mut inner, &["n1", "n2"]);
        // n1 isn't draining yet.
        assert!(is_refused(inner.apply_request(&relocate(
            &web,
            0,
            vec![replica_step(0, "n1", StepHolder::Drain)]
        ))));
        inner.apply_request(&drain_start("n1", "bob", 600, false));
        // Replica 1 is on n2, not n1.
        assert!(is_refused(inner.apply_request(&relocate(
            &web,
            0,
            vec![replica_step(1, "n1", StepHolder::Drain)]
        ))));
        assert!(!inner.state.rollouts.contains_key(&web));

        assert_eq!(
            inner.apply_request(&relocate(
                &web,
                0,
                vec![replica_step(0, "n1", StepHolder::Drain)]
            )),
            None
        );
        let rollouts = &inner.state.rollouts[&web];
        assert_eq!(rollouts.relocating.len(), 1);
        assert_eq!(rollouts.active, None);
        assert_eq!(rollouts.generation, 1);
        // A move's step is its own planner's to check.
        assert_eq!(
            inner.apply_request(&relocate(
                &web,
                1,
                vec![replica_step(1, "n2", StepHolder::Move { id: 9 })]
            )),
            None
        );
        // The steps are in a snapshot, so a new leader reads them.
        let json = serde_json::to_vec(&inner.state).unwrap();
        let restored: DesiredState = serde_json::from_slice(&json).unwrap();
        assert_eq!(restored.rollouts[&web], inner.state.rollouts[&web]);
    }

    /// A drain that ends (the operator's `Uncordon`) takes its steps with
    /// it, in the same entry, and leaves another drain's and a move's alone. An advance the leader
    /// planned while it ran is then stale.
    #[test]
    fn a_drain_that_ends_takes_its_steps_with_it() {
        use crate::meat::deploy_types::StepHolder;
        let mut inner = StateMachineInner::default();
        let web = web_on(&mut inner, &["n1", "n2", "n3"]);
        inner.apply_request(&drain_start("n1", "bob", 600, false));
        inner.apply_request(&drain_start("n2", "bob", 600, false));
        assert_eq!(
            inner.apply_request(&relocate(
                &web,
                0,
                vec![
                    replica_step(0, "n1", StepHolder::Drain),
                    replica_step(1, "n2", StepHolder::Drain),
                    replica_step(2, "n1", StepHolder::Move { id: 9 }),
                ]
            )),
            None
        );
        assert_eq!(
            inner.apply_request(&uncordon("n1", CordonReason::Operator)),
            None
        );
        let left: Vec<(u32, StepHolder)> = inner.state.rollouts[&web]
            .relocating
            .iter()
            .map(|step| (step.ordinal, step.holder))
            .collect();
        assert_eq!(
            left,
            [(1, StepHolder::Drain), (2, StepHolder::Move { id: 9 })]
        );
        assert_eq!(inner.state.rollouts[&web].generation, 2);
        assert!(is_refused(inner.apply_request(&relocate(&web, 1, vec![]))));

        // A drain started again keeps the other drain's step; ending the
        // last one leaves only the move's.
        inner.apply_request(&drain_start("n1", "bob", 600, false));
        assert_eq!(inner.state.rollouts[&web].relocating.len(), 2);
        assert_eq!(
            inner.apply_request(&uncordon("n2", CordonReason::Operator)),
            None
        );
        assert_eq!(inner.state.rollouts[&web].relocating.len(), 1);
    }

    /// Decommissioning a draining node ends its drain, so the drain's
    /// steps go in that same entry; another drain's stay.
    #[test]
    fn a_decommissioned_node_takes_its_drains_steps_with_it() {
        use crate::meat::deploy_types::StepHolder;
        let mut inner = StateMachineInner::default();
        let web = web_on(&mut inner, &["n1", "n2", "n3"]);
        inner.apply_request(&drain_start("n1", "bob", 600, false));
        inner.apply_request(&drain_start("n2", "bob", 600, false));
        assert_eq!(
            inner.apply_request(&relocate(
                &web,
                0,
                vec![
                    replica_step(0, "n1", StepHolder::Drain),
                    replica_step(1, "n2", StepHolder::Drain),
                ]
            )),
            None
        );
        assert!(matches!(
            inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: "n1".into(),
                retired_by: "operator".into(),
                reason: "powered off".into(),
                retired_at_unix_ms: 20,
                membership_log_id: None,
            }),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        assert!(!inner.state.drains.contains_key("n1"));
        assert!(
            !inner.state.cordons.is_cordoned("n1"),
            "its drain mark went too"
        );
        assert!(inner.state.cordons.holds("n2", CordonReason::Drain));
        let left: Vec<u32> = inner.state.rollouts[&web]
            .relocating
            .iter()
            .map(|step| step.ordinal)
            .collect();
        assert_eq!(left, [1]);
        assert_eq!(inner.state.rollouts[&web].generation, 2);
    }

    /// A deleted app takes its replica steps with its rollout record.
    #[test]
    fn a_deleted_app_takes_its_replica_steps_with_it() {
        use crate::meat::deploy_types::StepHolder;
        let mut inner = StateMachineInner::default();
        let web = web_on(&mut inner, &["n1"]);
        inner.apply_request(&drain_start("n1", "bob", 600, false));
        inner.apply_request(&relocate(
            &web,
            0,
            vec![replica_step(0, "n1", StepHolder::Drain)],
        ));
        assert_eq!(inner.state.rollouts[&web].relocating.len(), 1);
        assert_eq!(
            inner.apply_request(&RaftRequest::AppDelete {
                app_id: web.clone()
            }),
            None
        );
        assert!(!inner.state.rollouts.contains_key(&web));
        // Applied again, the app starts with no step.
        let web = web_on(&mut inner, &["n1"]);
        assert!(!inner.state.rollouts.contains_key(&web));
    }

    #[test]
    fn drains_survive_a_snapshot() {
        let mut inner = StateMachineInner::default();
        volume_app_on(&mut inner, "n1");
        inner.apply_request(&drain_start("n1", "bob", 600, true));
        let json = serde_json::to_vec(&inner.state).unwrap();
        let restored: DesiredState = serde_json::from_slice(&json).unwrap();
        assert_eq!(restored.drains, inner.state.drains);
        assert_eq!(restored.cordons, inner.state.cordons);
    }

    #[test]
    fn the_council_size_is_cluster_state_that_survives_a_snapshot() {
        let mut inner = StateMachineInner::default();
        assert_eq!(inner.state.council_size, None);
        inner.apply_request(&RaftRequest::CouncilSize {
            voters: crate::council::CouncilSize::APPLIANCE,
        });
        assert_eq!(
            inner.state.council_size,
            Some(crate::council::CouncilSize::APPLIANCE)
        );
        let json = serde_json::to_vec(&inner.state).unwrap();
        let restored: DesiredState = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            restored.council_size,
            Some(crate::council::CouncilSize::APPLIANCE)
        );
    }

    #[test]
    fn upgrade_start_refuses_a_concurrent_different_start() {
        // M13: a second start with a *different* upgrade id while one is active
        // must not clobber the first plan (the racy check-then-write let two
        // concurrent starts through).
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state("up-2")),
                replaces: None,
            }
        )));
        assert_eq!(
            inner.state.active_upgrade.as_ref().unwrap().upgrade_id,
            "up-1",
            "a concurrent different-id start must not replace the active upgrade"
        );
    }

    #[test]
    fn upgrade_start_allows_a_resume_of_a_paused_run() {
        // M13 regression guard: `upgrade resume` renames the run to a fresh id
        // and replaces the *paused* active upgrade. That must apply — the race
        // guard only blocks a different-id start against a *non-paused* active
        // upgrade, not a resume.
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });
        let mut paused = upgrade_state("up-1");
        paused.phase = crate::upgrade::types::ClusterUpgradePhase::Paused {
            reason: "worker reverted".to_string(),
        };
        inner.apply_request(&RaftRequest::UpgradeUpdate {
            state: Box::new(paused),
        });
        // Resume: a fresh id, non-paused phase.
        assert_eq!(
            inner.apply_request(&RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state("up-1-resume")),
                replaces: Some(ReplacesPaused::Resume { id: "up-1".into() }),
            }),
            None
        );
        assert_eq!(
            inner.state.active_upgrade.as_ref().unwrap().upgrade_id,
            "up-1-resume",
            "a resume of a paused run must replace the active upgrade"
        );
    }

    /// The bun upgrade has the OS rollout's race: the orchestrator reads
    /// the run, steps it (HTTP to a node), then writes. A run aborted and
    /// cleared in between must stay cleared, and so must one between the
    /// abort's two writes.
    #[test]
    fn a_stale_upgrade_update_cannot_bring_back_an_aborted_run() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });
        let mut aborted = upgrade_state("up-1");
        aborted.phase = crate::upgrade::types::ClusterUpgradePhase::Aborted {
            reason: "aborted by the operator".into(),
        };
        inner.apply_request(&RaftRequest::UpgradeUpdate {
            state: Box::new(aborted.clone()),
        });
        let mut stale = upgrade_state("up-1");
        stale.phase = crate::upgrade::types::ClusterUpgradePhase::UpgradingWorkers;
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeUpdate {
                state: Box::new(stale.clone()),
            }
        )));
        assert_eq!(inner.state.active_upgrade, Some(aborted));

        inner.apply_request(&RaftRequest::UpgradeClear {
            upgrade_id: "up-1".into(),
        });
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeUpdate {
                state: Box::new(stale.clone()),
            }
        )));
        assert!(inner.state.active_upgrade.is_none(), "the abort stands");
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeStart {
                state: Box::new(stale),
                replaces: None,
            }
        )));
        assert!(inner.state.active_upgrade.is_none());
    }

    #[test]
    fn upgrade_clear_archives_to_history() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });

        // A clear for a DIFFERENT id must not touch the active upgrade.
        inner.apply_request(&RaftRequest::UpgradeClear {
            upgrade_id: "up-other".to_string(),
        });
        assert!(inner.state.active_upgrade.is_some());

        inner.apply_request(&RaftRequest::UpgradeClear {
            upgrade_id: "up-1".to_string(),
        });
        assert!(inner.state.active_upgrade.is_none());
        assert_eq!(inner.state.upgrade_history.len(), 1);
        assert_eq!(inner.state.upgrade_history[0].upgrade_id, "up-1");
    }

    #[test]
    fn upgrade_history_is_bounded() {
        let mut inner = StateMachineInner::default();
        for i in 0..25 {
            let id = format!("up-{i}");
            inner.apply_request(&RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state(&id)),
                replaces: None,
            });
            inner.apply_request(&RaftRequest::UpgradeClear { upgrade_id: id });
        }
        assert_eq!(inner.state.upgrade_history.len(), 20);
        assert_eq!(inner.state.upgrade_history[0].upgrade_id, "up-5");
    }

    #[test]
    fn snapshot_with_active_upgrade_roundtrips() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });

        let json = serde_json::to_string(&inner.state).unwrap();
        let reloaded: DesiredState = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded.active_upgrade, inner.state.active_upgrade);
    }

    fn paused_upgrade(inner: &mut StateMachineInner, id: &str) {
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state(id)),
            replaces: None,
        });
        let mut paused = upgrade_state(id);
        paused.phase = crate::upgrade::types::ClusterUpgradePhase::Paused {
            reason: "worker reverted".into(),
        };
        inner.apply_request(&RaftRequest::UpgradeUpdate {
            state: Box::new(paused),
        });
    }

    /// A start that doesn't name the paused run can't replace it: only a
    /// resume or a rollback that saw that run may.
    #[test]
    fn a_paused_run_gives_way_only_to_a_start_that_names_it() {
        let mut inner = StateMachineInner::default();
        paused_upgrade(&mut inner, "up-1");
        for replaces in [
            None,
            Some(ReplacesPaused::Resume {
                id: "up-other".into(),
            }),
        ] {
            assert!(is_refused(inner.apply_request(
                &RaftRequest::UpgradeStart {
                    state: Box::new(upgrade_state("up-2")),
                    replaces,
                }
            )));
            assert_eq!(
                inner.state.active_upgrade.as_ref().unwrap().upgrade_id,
                "up-1"
            );
        }
        // Nor can a resume replace a run that isn't paused any more.
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::UpgradeStart {
            state: Box::new(upgrade_state("up-1")),
            replaces: None,
        });
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state("up-1-retry")),
                replaces: Some(ReplacesPaused::Resume { id: "up-1".into() }),
            }
        )));
        // Or one that has gone.
        let mut inner = StateMachineInner::default();
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state("up-1-retry")),
                replaces: Some(ReplacesPaused::Resume { id: "up-1".into() }),
            }
        )));
        assert!(inner.state.active_upgrade.is_none());
    }

    /// A rollback over a paused upgrade archives the paused run and starts
    /// the rollback in one entry, so an OS rollout can't land between the
    /// two and leave the paused run archived with nothing rolling back.
    #[test]
    fn a_rollback_supersedes_a_paused_run_in_one_entry() {
        let mut inner = StateMachineInner::default();
        paused_upgrade(&mut inner, "up-1");
        assert_eq!(
            inner.apply_request(&RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state("rollback-1")),
                replaces: Some(ReplacesPaused::Supersede {
                    id: "up-1".into(),
                    reason: "replaced by a rollback".into(),
                }),
            }),
            None
        );
        assert_eq!(
            inner.state.active_upgrade.as_ref().unwrap().upgrade_id,
            "rollback-1"
        );
        let archived = &inner.state.upgrade_history[0];
        assert_eq!(archived.upgrade_id, "up-1");
        assert_eq!(
            archived.phase,
            crate::upgrade::types::ClusterUpgradePhase::Aborted {
                reason: "replaced by a rollback".into()
            }
        );

        // Refused as a whole: the paused run stays where it was.
        let mut inner = StateMachineInner::default();
        paused_upgrade(&mut inner, "up-1");
        inner.state.os_rollout = Some(os_rollout("os-1"));
        assert!(is_refused(inner.apply_request(
            &RaftRequest::UpgradeStart {
                state: Box::new(upgrade_state("rollback-1")),
                replaces: Some(ReplacesPaused::Supersede {
                    id: "up-1".into(),
                    reason: "replaced by a rollback".into(),
                }),
            }
        )));
        assert_eq!(
            inner.state.active_upgrade.as_ref().unwrap().upgrade_id,
            "up-1"
        );
        assert!(inner.state.upgrade_history.is_empty());
    }

    /// An OS rollout resume must name the paused rollout too.
    #[test]
    fn a_paused_os_rollout_gives_way_only_to_a_resume_that_names_it() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::OsRolloutStart {
            rollout: Box::new(os_rollout("os-1")),
            replaces: None,
        });
        let mut paused = os_rollout("os-1");
        paused.phase = crate::os::rollout::OsRolloutPhase::Paused {
            reason: "n1 fell back".into(),
        };
        inner.apply_request(&RaftRequest::OsRolloutUpdate {
            rollout: Box::new(paused),
        });
        assert!(is_refused(inner.apply_request(
            &RaftRequest::OsRolloutStart {
                rollout: Box::new(os_rollout("os-2")),
                replaces: None,
            }
        )));
        assert_eq!(inner.state.os_rollout.as_ref().unwrap().rollout_id, "os-1");
    }

    // -- Batch/build durable tracking (12b.2) ---------------------------------

    #[tokio::test]
    async fn whole_placement_pass_has_one_revision_and_no_partial_invalid_writes() {
        let mut sm = CouncilStateMachine::new();
        let decision = |name: &str, duplicate: bool| SchedulingDecision {
            app_id: AppId::new(name, "default"),
            placements: if duplicate {
                vec![
                    Placement {
                        node_id: NodeId::new("home"),
                        resources: Resources::new(1000, 0, 0),
                        ordinal: 0
                    };
                    2
                ]
            } else {
                vec![Placement {
                    node_id: NodeId::new("home"),
                    resources: Resources::new(1000, 0, 0),
                    ordinal: 0,
                }]
            },
        };
        let response = sm
            .apply([normal_entry(
                1,
                1,
                RaftRequest::SchedulingDecisions {
                    expected_log_id: None,
                    decisions: vec![decision("first", false), decision("second", true)],
                },
            )])
            .await
            .unwrap();
        assert!(matches!(response[0], CouncilResponse::Refused { .. }));
        let state = sm.desired_state().await;
        assert!(state.scheduling.is_empty());
        assert!(state.last_placed_nodes.is_empty());
        let response = sm
            .apply([normal_entry(
                1,
                2,
                RaftRequest::SchedulingDecisions {
                    expected_log_id: Some(log_id(1, 1)),
                    decisions: vec![decision("first", false), decision("second", false)],
                },
            )])
            .await
            .unwrap();
        assert!(matches!(response[0], CouncilResponse::Applied { .. }));
        assert_eq!(sm.desired_state().await.scheduling.len(), 2);
        let before = sm.desired_state().await.scheduling;
        let response = sm
            .apply([normal_entry(
                1,
                3,
                RaftRequest::SchedulingDecisions {
                    expected_log_id: Some(log_id(1, 1)),
                    decisions: vec![decision("third", false)],
                },
            )])
            .await
            .unwrap();
        assert!(matches!(response[0], CouncilResponse::Refused { .. }));
        assert_eq!(sm.desired_state().await.scheduling, before);
    }

    /// A pass is held to the limits the leader's planner reads (#2366),
    /// except a pass of one decision: one app is never too big to place.
    #[tokio::test]
    async fn a_pass_over_the_placement_limit_is_admitted_only_alone() {
        use crate::meat::types::{MAX_PASS_DECISIONS, MAX_PASS_PLACEMENTS};
        let decision = |name: &str, replicas: usize| SchedulingDecision {
            app_id: AppId::new(name, "default"),
            placements: (0..replicas)
                .map(|ordinal| Placement {
                    node_id: NodeId::new("home"),
                    resources: Resources::new(1, 0, 0),
                    ordinal: ordinal as u32,
                })
                .collect(),
        };
        let pass = |index: u64, decisions: Vec<SchedulingDecision>| {
            normal_entry(
                1,
                index,
                RaftRequest::SchedulingDecisions {
                    expected_log_id: (index > 1).then(|| log_id(1, index - 1)),
                    decisions,
                },
            )
        };
        let mut sm = CouncilStateMachine::new();

        let half = MAX_PASS_PLACEMENTS / 2 + 1;
        let response = sm
            .apply([pass(1, vec![decision("a", half), decision("b", half)])])
            .await
            .unwrap();
        assert!(matches!(response[0], CouncilResponse::Refused { .. }));

        let response = sm
            .apply([pass(2, vec![decision("big", MAX_PASS_PLACEMENTS + 1)])])
            .await
            .unwrap();
        assert!(
            matches!(response[0], CouncilResponse::Applied { .. }),
            "{response:?}"
        );

        let many = (0..=MAX_PASS_DECISIONS)
            .map(|index| decision(&format!("app-{index}"), 1))
            .collect();
        let response = sm.apply([pass(3, many)]).await.unwrap();
        assert!(matches!(response[0], CouncilResponse::Refused { .. }));
    }

    #[tokio::test]
    async fn unguarded_app_placement_cannot_race_shared_capacity_admission() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "default");
        let responses = sm
            .apply([normal_entry(
                1,
                1,
                RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: app_id.clone(),
                    placements: vec![Placement {
                        node_id: NodeId::new("home"),
                        resources: Resources::new(8000, 0, 0),
                        ordinal: 0,
                    }],
                }),
            )])
            .await
            .unwrap();
        assert!(
            matches!(responses[0], CouncilResponse::Refused { .. }),
            "{responses:?}"
        );
        assert!(!sm.desired_state().await.scheduling.contains_key(&app_id));
    }

    fn build_record(name: &str) -> crate::bun::build_runner::BuildRecord {
        crate::bun::build_runner::BuildRecord {
            name: name.to_string(),
            runner_node: Some("n1".to_string()),
            state: crate::bun::build_runner::BuildState::Running,
            created_at_epoch_secs: 1_000_000,
            repository: None,
        }
    }

    fn task_array_register(count: u32) -> RaftRequest {
        RaftRequest::TaskArray(Box::new(
            crate::meat::task_array_store::TaskArrayWrite::Register {
                name: "render".to_string(),
                namespace: "default".to_string(),
                template: Box::new(crate::config::job::JobSpec {
                    pids: None,
                    runtime: crate::config::job::JobRuntime::Process,
                    image: None,
                    command: None,
                    schedule: None,
                    run_before: Vec::new(),
                    memory: None,
                    cpu: None,
                    env: Default::default(),
                    namespace: None,
                    exec: Some("/usr/bin/true".into()),
                    script: None,
                    firewall: None,
                    egress: None,
                    max_attempts: None,
                    task_timeout_secs: None,
                    overlap: None,
                    replay_unknown: false,
                    provenance: None,
                }),
                spec: crate::meat::task_array::TaskArraySpec {
                    chunk_size: 4,
                    ..crate::meat::task_array::TaskArraySpec::with_count(count)
                },
                submitted_at_epoch_secs: 1_000_000,
            },
        ))
    }

    #[test]
    fn common_job_and_app_names_cannot_alias_in_the_same_namespace() {
        use crate::meat::{
            job::{JobDefinition, JobWrite},
            task_array_store::TaskArrayWrite,
        };
        let config = crate::config::Config::parse("[app.render]\nimage='web:v1'").unwrap();
        let app = RaftRequest::AppSpec {
            app_id: crate::meat::AppId::new("render", "default"),
            spec: Box::new(config.app["render"].clone()),
        };
        let job = RaftRequest::TaskArray(Box::new(TaskArrayWrite::Job(Box::new(JobWrite::Put {
            name: "render".into(),
            namespace: "default".into(),
            definition: Box::new(JobDefinition::from_spec(
                toml::from_str("runtime='process'\nexec='/bin/true'").unwrap(),
            )),
            trigger: None,
            now_epoch_secs: 1,
        }))));
        for (first, second) in [(&app, &job), (&job, &app)] {
            let mut inner = StateMachineInner::default();
            assert!(!matches!(
                inner.apply_request(first),
                Some(CouncilResponse::Refused { .. })
            ));
            let before = inner.state.clone();
            assert!(matches!(
                inner.apply_request(second),
                Some(CouncilResponse::Refused { .. })
            ));
            assert_eq!(
                serde_json::to_value(&inner.state).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
        }
    }

    #[test]
    fn forgetting_a_definition_cannot_alias_its_retained_runs_as_an_app() {
        use crate::meat::{
            job::{JobDefinition, JobWrite, RunTrigger},
            task_array_store::TaskArrayWrite,
        };
        let mut inner = StateMachineInner::default();
        let job = RaftRequest::TaskArray(Box::new(TaskArrayWrite::Job(Box::new(JobWrite::Put {
            name: "reserved".into(),
            namespace: "default".into(),
            definition: Box::new(JobDefinition::from_spec(
                toml::from_str("runtime='process'\nexec='/bin/true'").unwrap(),
            )),
            trigger: Some(RunTrigger::Manual {
                request_id: "one".into(),
            }),
            now_epoch_secs: 1,
        }))));
        assert!(!matches!(
            inner.apply_request(&job),
            Some(CouncilResponse::Refused { .. })
        ));
        inner.apply_request(&RaftRequest::TaskArray(Box::new(
            TaskArrayWrite::StopDefinition {
                name: "reserved".into(),
                namespace: "default".into(),
                forget: true,
                now_epoch_secs: 2,
            },
        )));
        assert!(
            inner
                .state
                .task_arrays
                .jobs()
                .definition("default", "reserved")
                .is_none()
        );
        assert_eq!(inner.state.task_arrays.jobs().runs().count(), 1);
        let app = RaftRequest::AppSpec {
            app_id: crate::meat::AppId::new("reserved", "default"),
            spec: Box::new(
                crate::config::Config::parse("[app.reserved]\nimage='web:v1'")
                    .unwrap()
                    .app["reserved"]
                    .clone(),
            ),
        };
        let before = serde_json::to_value(&inner.state).unwrap();
        assert!(matches!(
            inner.apply_request(&app),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(serde_json::to_value(&inner.state).unwrap(), before);
        inner.state.task_arrays.prune(4_000);
        assert_eq!(inner.state.task_arrays.jobs().runs().count(), 0);
        assert!(!matches!(
            inner.apply_request(&app),
            Some(CouncilResponse::Refused { .. })
        ));
    }

    #[tokio::test]
    async fn task_array_id_exhaustion_refuses_without_partial_registration() {
        use crate::meat::task_array_store::{ManifestCohort, TaskArrayWrite};
        for manifest in [false, true] {
            let mut sm = CouncilStateMachine::new();
            sm.inner.write().await.state.batch_ids.next_batch_id = u64::MAX - u64::from(manifest);
            let before = sm.desired_state().await.batch_ids.next_batch_id;
            let RaftRequest::TaskArray(array) = task_array_register(1) else {
                unreachable!()
            };
            let write = if manifest {
                let TaskArrayWrite::Register { template, spec, .. } = *array else {
                    unreachable!()
                };
                TaskArrayWrite::RegisterManifest {
                    name: "render".into(),
                    namespace: "default".into(),
                    request_id: "render-1".into(),
                    cohorts: vec![ManifestCohort {
                        name: "small".into(),
                        template: *template,
                        spec,
                    }],
                    submitted_at_epoch_secs: 1_000_000,
                }
            } else {
                *array
            };
            let responses = sm
                .apply(vec![normal_entry(
                    1,
                    1,
                    RaftRequest::TaskArray(Box::new(write)),
                )])
                .await
                .unwrap();
            assert!(matches!(responses[0], CouncilResponse::Refused { .. }));
            let state = sm.desired_state().await;
            assert_eq!(state.batch_ids.next_batch_id, before);
            assert!(state.task_arrays.ids().is_empty());
            assert_eq!(state.task_arrays.manifests().count(), 0);
        }
    }

    #[tokio::test]
    async fn common_hooks_gate_app_writes_across_a_leader_change() {
        use crate::meat::{
            index_set::IndexRangeSet, task_array::ChunkId, task_array_state::ChunkResult,
            task_array_store::TaskArrayWrite,
        };
        let mut sm = CouncilStateMachine::new();
        let op = "0123456789abcdef0123456789abcdef".to_string();
        let config = crate::config::Config::parse(
            "[app.web]\nimage='web:v1'\n[job.migrate]\nruntime='process'\nexec='/bin/true'\nrun_before=['app.web']",
        )
        .unwrap();
        sm.apply(vec![normal_entry(
            1,
            1,
            RaftRequest::TaskArray(Box::new(TaskArrayWrite::DeployBegin {
                operation_id: op.clone(),
                config: Box::new(config.clone()),
                declared_images: Default::default(),
                now_epoch_secs: 10,
            })),
        )])
        .await
        .unwrap();
        let responses = sm
            .apply(vec![normal_entry(
                2,
                2,
                RaftRequest::JobApplyCommit {
                    operation_id: op.clone(),
                    now_epoch_secs: 11,
                },
            )])
            .await
            .unwrap();
        assert!(matches!(responses[0], CouncilResponse::Refused { .. }));
        assert!(sm.desired_state().await.apps.is_empty());
        let responses = sm
            .apply(vec![normal_entry(
                2,
                3,
                RaftRequest::AppSpec {
                    app_id: AppId::new("web", "default"),
                    spec: Box::new(config.app["web"].clone()),
                },
            )])
            .await
            .unwrap();
        assert!(matches!(responses[0], CouncilResponse::Refused { .. }));
        let worker = NodeId::new("worker");
        sm.apply(vec![
            normal_entry(
                2,
                4,
                RaftRequest::TaskArray(Box::new(TaskArrayWrite::Sync {
                    batch_id: 1,
                    now_epoch_secs: 11,
                    results: vec![],
                    grants: vec![(worker.clone(), IndexRangeSet::from_range(0..=0))],
                })),
            ),
            normal_entry(
                2,
                5,
                RaftRequest::TaskArray(Box::new(TaskArrayWrite::Sync {
                    batch_id: 1,
                    now_epoch_secs: 12,
                    grants: vec![],
                    results: vec![(
                        worker,
                        ChunkResult {
                            chunk: ChunkId(0),
                            attempt: 1,
                            succeeded: 1,
                            failed_count: 0,
                            failed_indices: IndexRangeSet::new(),
                            not_run: 0,
                            retried: 0,
                            retry_causes: Default::default(),
                            duration_counts: [0; 16],
                        },
                    )],
                })),
            ),
        ])
        .await
        .unwrap();
        let responses = sm
            .apply(vec![normal_entry(
                3,
                6,
                RaftRequest::JobApplyCommit {
                    operation_id: op,
                    now_epoch_secs: 13,
                },
            )])
            .await
            .unwrap();
        assert!(!matches!(responses[0], CouncilResponse::Refused { .. }));
        assert!(
            sm.desired_state()
                .await
                .apps
                .contains_key(&AppId::new("web", "default"))
        );
    }

    fn common_job_request(request_id: &str) -> RaftRequest {
        use crate::meat::job::{JobDefinition, JobWrite, RunTrigger};
        use crate::meat::task_array_store::TaskArrayWrite;
        let RaftRequest::TaskArray(array) = task_array_register(1) else {
            unreachable!()
        };
        let TaskArrayWrite::Register { template, spec, .. } = *array else {
            unreachable!()
        };
        RaftRequest::TaskArray(Box::new(TaskArrayWrite::Job(Box::new(JobWrite::Put {
            name: "render".into(),
            namespace: "default".into(),
            definition: Box::new(JobDefinition {
                template: *template,
                tasks: spec,
                cron: None,
                replay_unknown: false,
                hook: false,
                declared_image: None,
            }),
            trigger: Some(RunTrigger::Manual {
                request_id: request_id.into(),
            }),
            now_epoch_secs: 1_000_000,
        }))))
    }

    #[tokio::test]
    async fn a_common_run_replay_after_term_change_needs_no_new_ids() {
        let mut sm = CouncilStateMachine::new();
        let responses = sm
            .apply(vec![normal_entry(1, 1, common_job_request("original"))])
            .await
            .unwrap();
        assert_eq!(
            responses[0],
            CouncilResponse::TaskArrayRegistered { batch_id: 1 }
        );
        sm.inner.write().await.state.batch_ids.next_batch_id = u64::MAX;
        let original = sm.desired_state().await.task_arrays;
        let responses = sm
            .apply(vec![normal_entry(2, 2, common_job_request("original"))])
            .await
            .unwrap();
        assert_eq!(
            responses[0],
            CouncilResponse::TaskArrayRegistered { batch_id: 1 }
        );
        let state = sm.desired_state().await;
        assert_eq!(state.task_arrays, original);
        assert_eq!(state.batch_ids.next_batch_id, u64::MAX);
    }

    #[tokio::test]
    async fn common_run_id_exhaustion_cannot_publish_a_definition_without_its_run() {
        let mut sm = CouncilStateMachine::new();
        sm.inner.write().await.state.batch_ids.next_batch_id = u64::MAX;
        let original = sm.desired_state().await.task_arrays;
        let responses = sm
            .apply(vec![normal_entry(1, 1, common_job_request("fresh"))])
            .await
            .unwrap();
        assert!(matches!(responses[0], CouncilResponse::Refused { .. }));
        let state = sm.desired_state().await;
        assert_eq!(state.task_arrays, original);
        assert!(
            state
                .task_arrays
                .jobs()
                .definition("default", "render")
                .is_none()
        );
        assert_eq!(state.batch_ids.next_batch_id, u64::MAX);
    }

    #[tokio::test]
    async fn task_arrays_take_consecutive_ids_from_the_shared_counter() {
        let mut sm = CouncilStateMachine::new();
        let responses = sm
            .apply_fixture(vec![
                normal_entry(1, 1, task_array_register(10)),
                normal_entry(1, 2, task_array_register(20)),
            ])
            .await
            .unwrap();
        assert_eq!(
            responses,
            vec![
                CouncilResponse::TaskArrayRegistered { batch_id: 1 },
                CouncilResponse::TaskArrayRegistered { batch_id: 2 },
            ]
        );
        let state = sm.desired_state().await;
        assert_eq!(state.task_arrays.get(2).unwrap().state.spec.count, 20);
        assert_eq!(state.batch_ids.next_batch_id, 3);
    }

    #[tokio::test]
    async fn refused_task_array_writes_leave_the_state_alone() {
        let mut sm = CouncilStateMachine::new();
        let responses = sm
            .apply(vec![
                normal_entry(1, 1, task_array_register(0)),
                normal_entry(
                    1,
                    2,
                    RaftRequest::TaskArray(Box::new(
                        crate::meat::task_array_store::TaskArrayWrite::Cancel {
                            now_epoch_secs: 0,
                            batch_id: 9,
                        },
                    )),
                ),
            ])
            .await
            .unwrap();
        assert!(matches!(responses[0], CouncilResponse::Refused { .. }));
        assert!(matches!(responses[1], CouncilResponse::Refused { .. }));
        let state = sm.desired_state().await;
        assert!(state.task_arrays.ids().is_empty());
        assert_eq!(state.batch_ids.next_batch_id, 1, "no id was burnt");
    }

    #[tokio::test]
    async fn task_array_progress_survives_a_snapshot() {
        use crate::meat::index_set::IndexRangeSet;
        use crate::meat::task_array_store::TaskArrayWrite;
        let mut sm = CouncilStateMachine::new();
        sm.apply(vec![
            normal_entry(1, 1, task_array_register(10)),
            normal_entry(
                1,
                2,
                RaftRequest::TaskArray(Box::new(TaskArrayWrite::Sync {
                    now_epoch_secs: 0,
                    batch_id: 1,
                    results: Vec::new(),
                    grants: vec![(
                        crate::meat::types::NodeId::new("n1"),
                        IndexRangeSet::from_range(0..=1),
                    )],
                })),
            ),
        ])
        .await
        .unwrap();
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let state = restored.desired_state().await;
        let array = state.task_arrays.get(1).unwrap();
        assert_eq!(array.state.summary().held, 8);
        assert_eq!(state.batch_ids.next_batch_id, 2);
    }

    #[tokio::test]
    async fn a_tick_entry_reports_its_refused_arrays() {
        use crate::meat::index_set::IndexRangeSet;
        use crate::meat::task_array_store::TaskArrayWrite;
        let grant = |batch_id| TaskArrayWrite::Sync {
            now_epoch_secs: 0,
            batch_id,
            results: Vec::new(),
            grants: vec![(
                crate::meat::types::NodeId::new("n1"),
                IndexRangeSet::from_range(0..=0),
            )],
        };
        let mut sm = CouncilStateMachine::new();
        let responses = sm
            .apply_fixture(vec![
                normal_entry(1, 1, task_array_register(10)),
                normal_entry(
                    1,
                    2,
                    RaftRequest::TaskArray(Box::new(TaskArrayWrite::Tick {
                        writes: vec![grant(1), grant(9)],
                    })),
                ),
            ])
            .await
            .unwrap();
        let CouncilResponse::TaskArrayTicked { refused } = &responses[1] else {
            panic!("expected a tick, got {:?}", responses[1]);
        };
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].0, 9);
        let state = sm.desired_state().await;
        assert_eq!(state.task_arrays.get(1).unwrap().state.summary().held, 4);
    }

    /// A job lease in Raft and a job in its namespace, as a leased apply
    /// writes them: the lease, its ownership of the job, then the deployment.
    fn leased_job_entries() -> (String, String, Vec<RaftRequest>) {
        use crate::meat::task_array_store::TaskArrayWrite;
        let suffix = "0123456789abcdef0123456789abcdef";
        let lease = crate::testkit::lease::TestLease::new_scoped(
            format!("node-jobs-{suffix}"),
            "token:ci".into(),
            "ci".into(),
            format!("rbtest-node-{suffix}"),
            1_000,
            u64::MAX / 2,
            crate::testkit::lease::LeaseScope::NodeJobs,
        )
        .unwrap();
        let namespace = lease.namespace.clone();
        let lease_id = lease.lease_id.clone();
        let config = crate::config::Config::parse(&format!(
            "[job.migrate]\nimage = 'migration:v1'\nnamespace = '{namespace}'\ncpu = '4'\n"
        ))
        .unwrap();
        let entries = vec![
            RaftRequest::TestLeaseCreate(lease),
            RaftRequest::TestLeaseJobs {
                lease_id: lease_id.clone(),
                observed_at_unix_ms: 5_000,
                jobs: vec![crate::meat::AppId::new("migrate", &namespace)],
            },
            RaftRequest::TaskArray(Box::new(TaskArrayWrite::DeployBegin {
                operation_id: "c".repeat(32),
                config: Box::new(config),
                declared_images: Default::default(),
                now_epoch_secs: 10,
            })),
        ];
        (lease_id, namespace, entries)
    }

    /// Leased applies now take the common job lifecycle (`JobApplyCommit`),
    /// so there is no claim tied to the leadership term that admitted them.
    /// A new leader reads the same lease and deployment, and nothing holds
    /// node capacity for a job no node has been granted yet.
    #[tokio::test]
    async fn leased_job_apply_survives_leader_change_without_reserving_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("leased.redb");
        let (lease_id, namespace, entries) = leased_job_entries();
        {
            let db = std::sync::Arc::new(Database::create(&path).unwrap());
            let mut sm = CouncilStateMachine::with_store(db).unwrap();
            let responses = sm
                .apply_fixture(
                    entries
                        .into_iter()
                        .enumerate()
                        .map(|(index, request)| normal_entry(1, index as u64 + 1, request))
                        .collect::<Vec<_>>(),
                )
                .await
                .unwrap();
            assert!(
                responses
                    .iter()
                    .all(|response| !matches!(response, CouncilResponse::Refused { .. })),
                "{responses:?}"
            );
            let mut builder = sm.get_snapshot_builder().await;
            builder.build_snapshot().await.unwrap();
        }

        // A later term reads the snapshot, as a new leader would.
        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let sm = CouncilStateMachine::with_store(db).unwrap();
        let desired = sm.desired_state().await;
        assert!(desired.test_leases[&lease_id].resources.contains(
            &crate::testkit::lease::LeasedResource::Job {
                job_id: crate::meat::AppId::new("migrate", &namespace),
            }
        ));
        assert!(
            desired
                .task_arrays
                .deployment_owner("migrate", &namespace)
                .is_some()
        );

        let mut cache = crate::meat::ClusterStateCache::new();
        cache.set_node(crate::meat::SchedulerNodeState {
            node_id: crate::meat::NodeId::new("worker"),
            allocatable: crate::meat::Resources::new(8000, 8 << 30, 0),
            allocated: crate::meat::Resources::default(),
            labels: std::collections::BTreeMap::new().into(),
            ready: true,
            cordoned: false,
            capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
            app_replicas: Default::default(),
            uptime_secs: 0,
            cached_images: Default::default(),
        });
        crate::meat::admission::reserve_commitments(&mut cache, &desired);
        assert_eq!(
            cache
                .get_node(&crate::meat::NodeId::new("worker"))
                .unwrap()
                .allocated,
            crate::meat::Resources::default(),
            "an unscheduled leased job reserves nothing"
        );
    }

    /// A job lands in a test lease namespace only when an active job lease
    /// owns it, so the lease's cleanup can always find and stop it.
    #[tokio::test]
    async fn a_job_in_a_lease_namespace_needs_the_lease_to_own_it() {
        let (_, _, entries) = leased_job_entries();
        let mut sm = CouncilStateMachine::new();
        let without_ownership: Vec<_> = entries
            .into_iter()
            .filter(|request| !matches!(request, RaftRequest::TestLeaseJobs { .. }))
            .enumerate()
            .map(|(index, request)| normal_entry(1, index as u64 + 1, request))
            .collect();
        let responses = sm.apply_fixture(without_ownership).await.unwrap();
        assert!(matches!(responses[1], CouncilResponse::Refused { .. }));
        assert_eq!(
            sm.desired_state().await.task_arrays.deployments().count(),
            0
        );
    }

    /// JOB4: the id counters ride the persisted snapshot, so a
    /// restarted leader continues the sequence instead of reusing ids.
    #[tokio::test]
    async fn batch_and_build_ids_survive_a_snapshot_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ids.redb");
        {
            let db = std::sync::Arc::new(Database::create(&path).unwrap());
            let mut sm = CouncilStateMachine::with_store(db).unwrap();
            sm.apply_fixture(vec![
                normal_entry(1, 1, task_array_register(10)),
                normal_entry(
                    1,
                    2,
                    RaftRequest::BuildRegister {
                        build: build_record("b1"),
                    },
                ),
            ])
            .await
            .unwrap();
            let mut builder = sm.get_snapshot_builder().await;
            builder.build_snapshot().await.unwrap();
        }

        let db = std::sync::Arc::new(Database::create(&path).unwrap());
        let mut sm = CouncilStateMachine::with_store(db).unwrap();
        let responses = sm
            .apply_fixture(vec![
                normal_entry(2, 3, task_array_register(10)),
                normal_entry(
                    2,
                    4,
                    RaftRequest::BuildRegister {
                        build: build_record("b2"),
                    },
                ),
            ])
            .await
            .unwrap();
        assert_eq!(
            responses[0],
            CouncilResponse::TaskArrayRegistered { batch_id: 2 }
        );
        assert_eq!(
            responses[1],
            CouncilResponse::BuildRegistered { build_id: 2 }
        );

        // The pre-restart records reloaded too.
        let state = sm.desired_state().await;
        assert!(state.task_arrays.get(1).is_some());
        assert!(state.build_state.get(1).is_some());
    }

    #[tokio::test]
    async fn build_update_refuses_unknown_ids_and_bad_transitions() {
        let mut sm = CouncilStateMachine::new();
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::BuildRegister {
                build: build_record("b1"),
            },
        )])
        .await
        .unwrap();

        let ok = sm
            .apply_fixture(vec![normal_entry(
                1,
                2,
                RaftRequest::BuildUpdate {
                    build_id: 1,
                    state: crate::bun::build_runner::BuildState::Failed {
                        reason: "boom".to_string(),
                    },
                },
            )])
            .await
            .unwrap();
        assert_eq!(ok[0], CouncilResponse::Applied { log_index: 2 });

        let refused = sm
            .apply_fixture(vec![
                normal_entry(
                    1,
                    3,
                    RaftRequest::BuildUpdate {
                        build_id: 1,
                        state: crate::bun::build_runner::BuildState::Completed {
                            image: "b1:v1".to_string(),
                        },
                    },
                ),
                normal_entry(
                    1,
                    4,
                    RaftRequest::BuildUpdate {
                        build_id: 42,
                        state: crate::bun::build_runner::BuildState::Running,
                    },
                ),
            ])
            .await
            .unwrap();
        assert!(matches!(refused[0], CouncilResponse::Refused { .. }));
        assert!(matches!(refused[1], CouncilResponse::Refused { .. }));
    }

    /// JOB7: attaching a signature to a digest the catalogue doesn't
    /// know is refused, not silently dropped — the old no-op let a
    /// build report success with a signature attached to nothing.
    #[tokio::test]
    async fn attach_signature_for_an_unknown_digest_is_refused() {
        let mut sm = CouncilStateMachine::new();
        let attach = crate::pickle::types::AttachSignature {
            manifest_digest: test_digest("unknown"),
            signature: crate::pickle::types::ImageSignature {
                method: crate::pickle::types::SigningMethod::ExternalKey {
                    key_id: "k".to_string(),
                },
                signature: "sig".to_string(),
                verification_material: crate::pickle::types::VerificationMaterial::PublicKey(vec![
                    1, 2, 3,
                ]),
                signed_at: std::time::SystemTime::UNIX_EPOCH,
            },
        };
        let responses = sm
            .apply_fixture(vec![normal_entry(
                1,
                1,
                RaftRequest::AttachSignature(attach),
            )])
            .await
            .unwrap();
        assert!(
            matches!(responses[0], CouncilResponse::Refused { .. }),
            "got: {:?}",
            responses[0]
        );
    }

    fn leased_token() -> crate::sesame::types::ApiToken {
        crate::sesame::types::ApiToken {
            fault_grant: None,
            name: "rbtest-run1-scope".into(),
            token_hash: vec![1; 32],
            role: crate::sesame::types::ApiRole::Deployer,
            kind: crate::sesame::types::TokenKind::Human,
            scope: crate::sesame::types::TokenScope {
                apps: None,
                namespaces: Some(vec!["rbtest-run1".into()]),
            },
            expires_at: Some(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(100),
            ),
            created_at: std::time::SystemTime::UNIX_EPOCH,
            previous_secret: None,
        }
    }

    fn leased_token_request(token: crate::sesame::types::ApiToken) -> RaftRequest {
        RaftRequest::TestLeaseApiToken {
            lease_id: "run1".into(),
            owner_id: "token:ci".into(),
            observed_at_unix_ms: 20,
            token: Box::new(token),
        }
    }

    #[test]
    fn leased_token_refuses_invalid_authority_scope_expiry_and_existing_names() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease("run1", 100)));
        let mut invalid = Vec::new();
        let mut token = leased_token();
        token.role = crate::sesame::types::ApiRole::Admin;
        invalid.push(token);
        let mut token = leased_token();
        token.scope.namespaces = None;
        invalid.push(token);
        let mut token = leased_token();
        token.scope.namespaces = Some(vec!["outside".into()]);
        invalid.push(token);
        let mut token = leased_token();
        token.expires_at = None;
        invalid.push(token);
        let mut token = leased_token();
        token.expires_at =
            Some(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(101));
        invalid.push(token);
        let mut token = leased_token();
        token.expires_at = Some(std::time::SystemTime::UNIX_EPOCH);
        invalid.push(token);
        let mut token = leased_token();
        token.name = "operator-token".into();
        invalid.push(token);
        for token in invalid {
            assert!(matches!(
                inner.apply_request(&leased_token_request(token)),
                Some(CouncilResponse::Refused { .. })
            ));
            assert!(inner.state.security_state.api_tokens.is_empty());
            assert!(inner.state.test_leases["run1"].resources.is_empty());
        }
        for (owner, observed) in [("other", 20), ("token:ci", 100)] {
            assert!(matches!(
                inner.apply_request(&RaftRequest::TestLeaseApiToken {
                    lease_id: "run1".into(),
                    owner_id: owner.into(),
                    observed_at_unix_ms: observed,
                    token: Box::new(leased_token()),
                }),
                Some(CouncilResponse::Refused { .. })
            ));
        }
        inner.state.security_state.api_tokens.push(leased_token());
        assert!(matches!(
            inner.apply_request(&leased_token_request(leased_token())),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.state.test_leases["run1"].resources.is_empty());
    }

    #[test]
    fn leased_token_expiry_does_not_extend_on_renewal_and_revocation_does_not_release_ownership() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease("run1", 100)));
        inner.apply_request(&leased_token_request(leased_token()));
        inner.apply_request(&RaftRequest::TestLeaseRenew {
            lease_id: "run1".into(),
            owner_id: "token:ci".into(),
            renewed_at_unix_ms: 30,
            expires_at_unix_ms: 200,
        });
        assert_eq!(
            inner.state.security_state.api_tokens[0].expires_at,
            leased_token().expires_at
        );
        inner.apply_request(&RaftRequest::RevokeApiToken {
            name: leased_token().name,
            now_unix_ms: 0,
        });
        assert!(inner.state.security_state.api_tokens.is_empty());
        assert!(matches!(
            inner.apply_request(&leased_token_request(leased_token())),
            Some(CouncilResponse::Refused { .. })
        ));
        let mut replacement = leased_token();
        replacement.name = "rbtest-run1-next".into();
        assert!(!matches!(
            inner.apply_request(&leased_token_request(replacement)),
            Some(CouncilResponse::Refused { .. })
        ));
    }

    #[tokio::test]
    async fn leased_token_snapshot_preserves_cleanup_fences_and_exact_credential() {
        let mut sm = CouncilStateMachine::new();
        sm.apply_fixture(vec![
            normal_entry(1, 1, RaftRequest::TestLeaseCreate(test_lease("run1", 100))),
            normal_entry(1, 2, leased_token_request(leased_token())),
        ])
        .await
        .unwrap();
        let state = sm.desired_state().await;
        let resource = state.test_leases["run1"]
            .resources
            .iter()
            .next()
            .unwrap()
            .clone();
        let crate::testkit::lease::LeasedResource::ApiToken { name, fingerprint } = resource else {
            panic!("wrong resource")
        };
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let mut inner = restored.inner.write().await;
        let cleanup = RaftRequest::TestLeaseRevokeApiToken {
            lease_id: "run1".into(),
            name: name.clone(),
            fingerprint,
        };
        assert!(matches!(
            inner.apply_request(&cleanup),
            Some(CouncilResponse::Refused { .. })
        ));
        inner.apply_request(&RaftRequest::TestLeaseBeginCleanup {
            lease_id: "run1".into(),
        });
        assert!(matches!(
            inner.apply_request(&leased_token_request(leased_token())),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(matches!(
            inner.apply_request(&RaftRequest::TestLeaseFinishCleanup {
                lease_id: "run1".into()
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        // Even corrupt/external replacement state must never cause name-only deletion.
        inner.state.security_state.api_tokens[0].token_hash = vec![3; 32];
        assert!(matches!(
            inner.apply_request(&cleanup),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(
            inner.state.security_state.api_tokens[0].token_hash,
            vec![3; 32]
        );
        inner.state.security_state.api_tokens[0] = leased_token();
        assert!(!matches!(
            inner.apply_request(&cleanup),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.state.security_state.api_tokens.is_empty());
        assert!(!matches!(
            inner.apply_request(&cleanup),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(matches!(
            inner.apply_request(&RaftRequest::CreateApiToken(leased_token())),
            Some(CouncilResponse::Refused { .. })
        ));
        inner.apply_request(&RaftRequest::TestLeaseFinishCleanup {
            lease_id: "run1".into(),
        });
        assert!(inner.state.test_leases.is_empty());
    }

    #[test]
    fn ordinary_manifest_commits_cannot_bypass_a_reserved_test_repository() {
        let mut inner = StateMachineInner::default();
        let mut commit = test_manifest_commit();
        commit.manifest.repository = "rbtest-run1/web".into();
        assert!(matches!(
            inner.apply_request(&RaftRequest::ManifestCommit(commit)),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.state.manifest_catalog.manifests.is_empty());
    }

    #[test]
    fn registry_writer_receipts_fence_late_commits_and_delay_lease_completion() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease("run1", 100)));
        let writer = |node, owner: &str| {
            serde_json::from_value::<RaftRequest>(serde_json::json!({
                "TestLeaseRegistryWriter": {
                    "lease_id": "run1", "repository": "rbtest-run1/web", "node_id": node,
                    "owner_id": owner, "observed_at_unix_ms": 20
                }
            }))
            .expect("Raft must record a repository's possible storage owners")
        };
        assert!(matches!(
            inner.apply_request(&writer(1, "wrong")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.apply_request(&writer(1, "token:ci")).is_none());
        assert!(inner.apply_request(&writer(2, "token:ci")).is_none());
        assert!(inner.apply_request(&writer(1, "token:ci")).is_none());
        let mut commit = test_manifest_commit();
        commit.manifest.repository = "rbtest-run1/web".into();
        commit.manifest.pushed_by = 1;
        commit.holder_nodes = std::collections::BTreeSet::from([1]);
        let publish = serde_json::from_value::<RaftRequest>(serde_json::json!({
            "TestLeaseManifestCommit": {"lease_id":"run1", "observed_at_unix_ms":20, "commit":commit}
        })).unwrap();
        assert!(inner.apply_request(&publish).is_none());
        inner.apply_request(&RaftRequest::TestLeaseBeginCleanup {
            lease_id: "run1".into(),
        });
        assert!(matches!(
            inner.apply_request(&writer(3, "token:ci")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(matches!(
            inner.apply_request(&publish),
            Some(CouncilResponse::Refused { .. })
        ));
        let finish = RaftRequest::TestLeaseFinishCleanup {
            lease_id: "run1".into(),
        };
        assert!(matches!(
            inner.apply_request(&finish),
            Some(CouncilResponse::Refused { .. })
        ));
        let ack = |node| {
            serde_json::from_value::<RaftRequest>(serde_json::json!({
            "TestLeaseRegistryRetired": {"lease_id":"run1", "repository":"rbtest-run1/web", "node_id":node}
        })).unwrap()
        };
        // Cleaning alone does not establish that workloads have stopped.
        assert!(matches!(
            inner.apply_request(&ack(1)),
            Some(CouncilResponse::Refused { .. })
        ));
        let ready = serde_json::from_value::<RaftRequest>(serde_json::json!({
            "TestLeaseWorkloadsRetired": {"lease_id":"run1"}
        }))
        .unwrap();
        assert!(inner.apply_request(&ready).is_none());
        assert!(inner.apply_request(&ack(1)).is_none());
        assert!(inner.apply_request(&ack(1)).is_none());
        assert!(matches!(
            inner.apply_request(&finish),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.apply_request(&ack(2)).is_none());
        assert!(inner.apply_request(&finish).is_none());
        assert!(inner.state.test_leases.is_empty());
        assert!(inner.state.manifest_catalog.manifests.is_empty());
    }

    #[tokio::test]
    async fn registry_receipts_survive_snapshots_and_decommission_releases_only_the_retired_node() {
        let mut sm = CouncilStateMachine::new();
        let retired = crate::cluster::identity::raft_id_from_name("old-worker");
        let surviving = crate::cluster::identity::raft_id_from_name("worker");
        let request = |node| RaftRequest::TestLeaseRegistryWriter {
            lease_id: "run1".into(),
            repository: "rbtest-run1/web".into(),
            node_id: node,
            owner_id: Some("token:ci".into()),
            observed_at_unix_ms: 20,
        };
        for (index, request) in [
            RaftRequest::TestLeaseCreate(test_lease("run1", 100)),
            request(retired),
            request(surviving),
        ]
        .into_iter()
        .enumerate()
        {
            let response = sm
                .apply_fixture(vec![normal_entry(1, index as u64 + 1, request)])
                .await
                .unwrap();
            assert!(!matches!(response[0], CouncilResponse::Refused { .. }));
        }
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let mut inner = restored.inner.write().await;
        assert_eq!(
            inner.state.test_leases["run1"].repositories["rbtest-run1/web"].len(),
            2
        );
        let retire = RaftRequest::DecommissionNode {
            node_id: "old-worker".into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 30,
            membership_log_id: None,
        };
        assert!(matches!(
            inner.apply_request(&retire),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        assert_eq!(
            inner.state.test_leases["run1"].repositories["rbtest-run1/web"],
            std::collections::BTreeSet::from([surviving])
        );
        let audit = inner.state.security_state.crl.retired_nodes["old-worker"].clone();
        assert_eq!(audit.released_registry_writers["run1"], 1);
        inner.apply_request(&retire);
        assert_eq!(
            inner.state.security_state.crl.retired_nodes["old-worker"],
            audit
        );
        assert!(matches!(
            inner.apply_request(&request(retired)),
            Some(CouncilResponse::Refused { .. })
        ));
    }

    #[test]
    fn registry_cleanup_waits_for_desired_apps_and_every_former_placement() {
        use crate::testkit::lease::{LeasedPlacement, LeasedResource};
        let mut inner = StateMachineInner::default();
        let mut lease = test_lease("run1", 100);
        let app_id = AppId::new("web", "rbtest-run1");
        lease.resources.insert(LeasedResource::App {
            app_id: app_id.clone(),
        });
        lease.placements.insert(LeasedPlacement {
            app_id: app_id.clone(),
            node_id: NodeId::new("worker"),
        });
        inner.apply_request(&RaftRequest::TestLeaseCreate(lease));
        inner.state.apps.insert(app_id.clone(), default_spec());
        inner.apply_request(&RaftRequest::TestLeaseBeginCleanup {
            lease_id: "run1".into(),
        });
        let ready = RaftRequest::TestLeaseWorkloadsRetired {
            lease_id: "run1".into(),
        };
        assert!(matches!(
            inner.apply_request(&ready),
            Some(CouncilResponse::Refused { .. })
        ));
        inner.apply_request(&RaftRequest::TestLeaseAppDelete {
            lease_id: "run1".into(),
            app_id: app_id.clone(),
        });
        assert!(matches!(
            inner.apply_request(&ready),
            Some(CouncilResponse::Refused { .. })
        ));
        inner.apply_request(&RaftRequest::TestLeasePlacementRetired {
            lease_id: "run1".into(),
            placement: LeasedPlacement {
                app_id,
                node_id: NodeId::new("worker"),
            },
        });
        assert!(inner.apply_request(&ready).is_none());
    }

    #[test]
    fn ordinary_app_specs_cannot_acquire_leased_images() {
        for init in [false, true] {
            let mut inner = StateMachineInner::default();
            let mut spec = default_spec();
            if init {
                spec.init = vec![crate::config::app::InitContainerSpec {
                    image: Some("rbtest-run1/web:latest".into()),
                    command: vec![],
                    env: Default::default(),
                }];
            } else {
                spec.image = Some("registry.example:5050/rbtest-run1/web:latest".into());
            }
            let result = inner.apply_request(&RaftRequest::AppSpec {
                app_id: AppId::new("ordinary", "default"),
                spec: Box::new(spec),
            });
            assert!(
                matches!(result, Some(CouncilResponse::Refused { .. })),
                "ordinary app acquired a disposable image (init={init})"
            );
            assert!(inner.state.apps.is_empty());
        }
    }

    #[test]
    fn leased_images_require_the_same_active_application_lease_and_registered_repository() {
        let mut inner = StateMachineInner::default();
        for id in ["run1", "run2"] {
            inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease(id, 100)));
            inner.apply_request(&RaftRequest::TestLeaseRegistryWriter {
                lease_id: id.into(),
                repository: format!("rbtest-{id}/web"),
                node_id: 1,
                owner_id: Some("token:ci".into()),
                observed_at_unix_ms: 20,
            });
        }
        for init in [false, true] {
            for (image, allowed) in [
                ("nginx:latest", true),
                ("rbtest-run1/web:latest", true),
                ("registry.example:5050/rbtest-run1/web@sha256:content", true),
                ("rbtest-run2/web:latest", false),
                ("rbtest-run1/missing:latest", false),
            ] {
                let mut spec = default_spec();
                if init {
                    spec.init = vec![crate::config::app::InitContainerSpec {
                        image: Some(image.into()),
                        command: vec![],
                        env: Default::default(),
                    }];
                } else {
                    spec.image = Some(image.into());
                }
                let result = inner.apply_request(&RaftRequest::TestLeaseAppSpec {
                    lease_id: "run1".into(),
                    observed_at_unix_ms: 20,
                    app_id: AppId::new(if init { "init" } else { "main" }, "rbtest-run1"),
                    spec: Box::new(spec),
                });
                assert_eq!(
                    result.is_none(),
                    allowed,
                    "{image}, init={init}: {result:?}"
                );
            }
        }
        let owned = &inner.state.test_leases["run1"];
        assert!(
            crate::testkit::lease::authorise_image_references(
                ["rbtest-run1/web:latest"],
                Some((owned, 100))
            )
            .is_err()
        );
        inner.apply_request(&RaftRequest::TestLeaseBeginCleanup {
            lease_id: "run1".into(),
        });
        let owned = &inner.state.test_leases["run1"];
        assert!(
            crate::testkit::lease::authorise_image_references(
                ["rbtest-run1/web:latest"],
                Some((owned, 20))
            )
            .is_err()
        );
    }

    fn rehearsal_record(lease: &str) -> crate::rehearsal::RehearsalRecord {
        crate::rehearsal::RehearsalRecord {
            id: "0a0b0c0d".into(),
            namespace: "default".into(),
            app: "db".into(),
            lease_id: lease.into(),
            scratch_namespace: format!("rbtest-{lease}"),
            node: None,
            requested_by: "ci".into(),
            owner_id: "token:ci".into(),
            lease_expires_at_unix_ms: 100,
            copy_digest: crate::rehearsal::copy_digest(&copy_spec()),
            started_at_unix_ms: 20,
            finished_at_unix_ms: None,
            from: "file:///store".into(),
            archives: vec![crate::rehearsal::RehearsedArchive {
                volume: "/data".into(),
                manifest: "default/db/n1/data/manifests/1.json".into(),
                taken_at_unix_ms: 5,
            }],
            validation: crate::rehearsal::Validation::Health,
            outcome: crate::rehearsal::Outcome::Running,
            timings: Default::default(),
            cleanup: crate::rehearsal::Cleanup::Pending,
            untested: Vec::new(),
        }
    }

    fn copy_spec() -> AppSpec {
        let mut spec: AppSpec =
            toml::from_str("image = \"pg\"\n[[volumes]]\npath = \"/data\"\n").unwrap();
        spec.restore_from = Some(crate::config::app::RestoreFrom {
            from: "file:///store".into(),
            namespace: "default".into(),
            app: "db".into(),
            archives: vec![crate::config::app::RestoreFromArchive {
                volume: "/data".into(),
                manifest: "default/db/n1/data/manifests/1.json".into(),
            }],
        });
        spec
    }

    /// #632: `restore_from` never reaches an ordinary app, so no write can
    /// fill a live volume from an archive through it.
    #[test]
    fn an_ordinary_app_may_not_carry_restore_from() {
        let mut inner = StateMachineInner::default();
        let result = inner.apply_request(&RaftRequest::AppSpec {
            app_id: AppId::new("db", "default"),
            spec: Box::new(copy_spec()),
        });
        assert!(
            matches!(&result, Some(CouncilResponse::Refused { reason }) if reason.contains("restore_from")),
            "{result:?}"
        );
    }

    /// #632: a test lease's app carries `restore_from` only for a running
    /// rehearsal under that lease, and a rehearsal starts only under a live
    /// lease for an app the council holds.
    #[test]
    fn a_rehearsal_admits_its_scratch_copy_and_nothing_else() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease("run1", 100)));
        let copy = || RaftRequest::TestLeaseAppSpec {
            lease_id: "run1".into(),
            observed_at_unix_ms: 20,
            app_id: AppId::new("db", "rbtest-run1"),
            spec: Box::new(copy_spec()),
        };
        assert!(
            matches!(
                inner.apply_request(&copy()),
                Some(CouncilResponse::Refused { .. })
            ),
            "a copy without a rehearsal"
        );
        let unknown_app =
            inner.apply_request(&RaftRequest::Rehearsal(Box::new(rehearsal_record("run1"))));
        assert!(
            matches!(&unknown_app, Some(CouncilResponse::Refused { reason }) if reason.contains("doesn't exist")),
            "{unknown_app:?}"
        );
        let mut production: AppSpec =
            toml::from_str("image = \"pg\"\n[[volumes]]\npath = \"/data\"\n").unwrap();
        production.replicas = crate::config::types::Replicas::Fixed(1);
        assert!(
            inner
                .apply_request(&RaftRequest::AppSpec {
                    app_id: AppId::new("db", "default"),
                    spec: Box::new(production),
                })
                .is_none()
        );
        let no_lease =
            inner.apply_request(&RaftRequest::Rehearsal(Box::new(rehearsal_record("run2"))));
        assert!(
            matches!(&no_lease, Some(CouncilResponse::Refused { reason }) if reason.contains("no live test lease")),
            "{no_lease:?}"
        );
        assert!(
            inner
                .apply_request(&RaftRequest::Rehearsal(Box::new(rehearsal_record("run1"))))
                .is_none()
        );
        assert!(
            inner.apply_request(&copy()).is_none(),
            "the rehearsal's copy"
        );
        let mut altered = copy_spec();
        altered.command = vec!["sh".into()];
        let refused = inner.apply_request(&RaftRequest::TestLeaseAppSpec {
            lease_id: "run1".into(),
            observed_at_unix_ms: 20,
            app_id: AppId::new("db", "rbtest-run1"),
            spec: Box::new(altered),
        });
        assert!(
            matches!(&refused, Some(CouncilResponse::Refused { reason }) if reason.contains("scratch copy")),
            "an altered copy: {refused:?}"
        );
        inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease("run3", 100)));
        let mut second = rehearsal_record("run3");
        second.id = "0e0e0e0e".into();
        let twice = inner.apply_request(&RaftRequest::Rehearsal(Box::new(second)));
        assert!(
            matches!(&twice, Some(CouncilResponse::Refused { reason }) if reason.contains("already being rehearsed")),
            "a second running rehearsal of one app: {twice:?}"
        );
        let mut ended = rehearsal_record("run1");
        ended.outcome = crate::rehearsal::Outcome::Passed;
        ended.finished_at_unix_ms = Some(30);
        let unconfirmed = inner.apply_request(&RaftRequest::Rehearsal(Box::new(ended.clone())));
        assert!(
            matches!(unconfirmed, Some(CouncilResponse::Refused { .. })),
            "a pass with its cleanup pending"
        );
        ended.cleanup = crate::rehearsal::Cleanup::Confirmed;
        assert!(
            inner
                .apply_request(&RaftRequest::Rehearsal(Box::new(ended)))
                .is_none()
        );
        assert!(
            matches!(
                inner.apply_request(&copy()),
                Some(CouncilResponse::Refused { .. })
            ),
            "a finished rehearsal admits no copy"
        );
    }

    fn test_lease(id: &str, expires_at_unix_ms: u64) -> crate::testkit::lease::TestLease {
        crate::testkit::lease::TestLease::new(
            id.to_string(),
            "token:ci".to_string(),
            "ci".to_string(),
            format!("rbtest-{id}"),
            10,
            expires_at_unix_ms,
        )
        .unwrap()
    }

    /// Job leases live in Raft like application leases, so every node and
    /// a later leader can check them. They still own only jobs.
    #[tokio::test]
    async fn job_leases_enter_replicated_state_and_own_only_jobs() {
        let mut sm = CouncilStateMachine::new();
        let suffix = "0123456789abcdef0123456789abcdef";
        let lease = crate::testkit::lease::TestLease::new_scoped(
            format!("node-jobs-{suffix}"),
            "owner".into(),
            "owner".into(),
            format!("rbtest-node-{suffix}"),
            10,
            100,
            crate::testkit::lease::LeaseScope::NodeJobs,
        )
        .unwrap();
        let lease_id = lease.lease_id.clone();
        let namespace = lease.namespace.clone();
        let responses = sm
            .apply_fixture(vec![
                normal_entry(1, 1, RaftRequest::TestLeaseCreate(lease)),
                normal_entry(
                    1,
                    2,
                    RaftRequest::TestLeaseAppSpec {
                        lease_id: lease_id.clone(),
                        observed_at_unix_ms: 20,
                        app_id: AppId::new("web", &namespace),
                        spec: Box::new(default_spec()),
                    },
                ),
            ])
            .await
            .unwrap();
        assert!(!matches!(responses[0], CouncilResponse::Refused { .. }));
        assert!(
            matches!(responses[1], CouncilResponse::Refused { .. }),
            "a job lease cannot own an app"
        );
        let state = sm.desired_state().await;
        assert!(state.test_leases[&lease_id].resources.is_empty());
        assert!(state.apps.is_empty());
    }

    #[tokio::test]
    async fn leased_app_write_atomically_records_ownership() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "rbtest-run1");
        let responses = sm
            .apply_fixture(vec![
                normal_entry(1, 1, RaftRequest::TestLeaseCreate(test_lease("run1", 100))),
                normal_entry(
                    1,
                    2,
                    RaftRequest::TestLeaseAppSpec {
                        lease_id: "run1".to_string(),
                        observed_at_unix_ms: 20,
                        app_id: app_id.clone(),
                        spec: Box::new(default_spec()),
                    },
                ),
            ])
            .await
            .unwrap();
        assert!(
            responses
                .iter()
                .all(|response| { matches!(response, CouncilResponse::Applied { .. }) })
        );
        let state = sm.desired_state().await;
        assert!(state.apps.contains_key(&app_id));
        assert!(state.test_leases["run1"].resources.contains(
            &crate::testkit::lease::LeasedResource::App {
                app_id: app_id.clone()
            }
        ));
    }

    #[tokio::test]
    async fn leased_namespace_write_atomically_records_ownership() {
        let mut sm = CouncilStateMachine::new();
        let responses = sm
            .apply_fixture(vec![
                normal_entry(1, 1, RaftRequest::TestLeaseCreate(test_lease("run1", 100))),
                normal_entry(
                    1,
                    2,
                    RaftRequest::TestLeaseNamespaceSpec {
                        lease_id: "run1".to_string(),
                        observed_at_unix_ms: 20,
                        name: "rbtest-run1".to_string(),
                        spec: Box::new(crate::config::NamespaceSpec {
                            cpu: None,
                            memory: None,
                            gpu: None,
                            max_apps: Some(1),
                            max_replicas: None,
                            secret_key: false,
                        }),
                    },
                ),
            ])
            .await
            .unwrap();
        assert!(
            responses
                .iter()
                .all(|response| matches!(response, CouncilResponse::Applied { .. }))
        );
        let state = sm.desired_state().await;
        assert_eq!(state.namespaces["rbtest-run1"].max_apps, Some(1));
        assert!(state.test_leases["run1"].resources.contains(
            &crate::testkit::lease::LeasedResource::Namespace {
                name: "rbtest-run1".to_string(),
            }
        ));
    }

    #[tokio::test]
    async fn leased_app_refuses_expiry_namespace_mismatch_and_existing_app() {
        let mut sm = CouncilStateMachine::new();
        let existing = AppId::new("existing", "rbtest-run1");
        // Model a pre-lease snapshot containing the now-reserved prefix.
        sm.inner
            .write()
            .await
            .state
            .apps
            .insert(existing.clone(), default_spec());
        sm.apply_fixture(vec![normal_entry(
            1,
            2,
            RaftRequest::TestLeaseCreate(test_lease("run1", 30)),
        )])
        .await
        .unwrap();
        let responses = sm
            .apply_fixture(vec![
                normal_entry(
                    1,
                    3,
                    RaftRequest::TestLeaseAppSpec {
                        lease_id: "run1".to_string(),
                        observed_at_unix_ms: 30,
                        app_id: AppId::new("late", "rbtest-run1"),
                        spec: Box::new(default_spec()),
                    },
                ),
                normal_entry(
                    1,
                    4,
                    RaftRequest::TestLeaseAppSpec {
                        lease_id: "run1".to_string(),
                        observed_at_unix_ms: 20,
                        app_id: AppId::new("wrong", "production"),
                        spec: Box::new(default_spec()),
                    },
                ),
                normal_entry(
                    1,
                    5,
                    RaftRequest::TestLeaseAppSpec {
                        lease_id: "run1".to_string(),
                        observed_at_unix_ms: 20,
                        app_id: existing,
                        spec: Box::new(default_spec()),
                    },
                ),
            ])
            .await
            .unwrap();
        assert!(
            responses
                .iter()
                .all(|response| { matches!(response, CouncilResponse::Refused { .. }) })
        );
    }

    #[tokio::test]
    async fn ordinary_writes_cannot_use_a_reserved_test_namespace() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("probe", "rbtest-unleased");
        let responses = sm
            .apply_fixture(vec![
                normal_entry(
                    1,
                    1,
                    RaftRequest::NamespaceSpec {
                        name: "rbtest-unleased".to_string(),
                        spec: Box::new(crate::config::NamespaceSpec {
                            cpu: None,
                            memory: None,
                            gpu: None,
                            max_apps: Some(1),
                            max_replicas: None,
                            secret_key: false,
                        }),
                    },
                ),
                normal_entry(
                    1,
                    2,
                    RaftRequest::AppSpec {
                        app_id: app_id.clone(),
                        spec: Box::new(default_spec()),
                    },
                ),
            ])
            .await
            .unwrap();
        assert!(
            responses
                .iter()
                .all(|response| matches!(response, CouncilResponse::Refused { .. }))
        );
        let state = sm.desired_state().await;
        assert!(!state.namespaces.contains_key("rbtest-unleased"));
        assert!(!state.apps.contains_key(&app_id));
    }

    #[tokio::test]
    async fn replicated_lease_count_is_bounded() {
        let mut sm = CouncilStateMachine::new();
        let entries: Vec<_> = (0..crate::testkit::lease::MAX_ACTIVE_TEST_LEASES)
            .map(|index| {
                normal_entry(
                    1,
                    index as u64 + 1,
                    RaftRequest::TestLeaseCreate(test_lease(&format!("run{index}"), 100)),
                )
            })
            .collect();
        let responses = sm.apply_fixture(entries).await.unwrap();
        assert!(
            responses
                .iter()
                .all(|response| matches!(response, CouncilResponse::Applied { .. }))
        );
        let responses = sm
            .apply_fixture(vec![normal_entry(
                1,
                100,
                RaftRequest::TestLeaseCreate(test_lease("overflow", 100)),
            )])
            .await
            .unwrap();
        assert!(matches!(responses[0], CouncilResponse::Refused { .. }));
    }

    #[tokio::test]
    async fn interrupted_lease_cleanup_remains_replicated_until_finished() {
        let mut sm = CouncilStateMachine::new();
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::TestLeaseCreate(test_lease("run1", 100)),
        )])
        .await
        .unwrap();
        sm.apply_fixture(vec![normal_entry(
            1,
            2,
            RaftRequest::TestLeaseBeginCleanup {
                lease_id: "run1".to_string(),
            },
        )])
        .await
        .unwrap();
        sm.apply_fixture(vec![normal_entry(
            1,
            3,
            RaftRequest::TestLeaseCleanupFailed {
                lease_id: "run1".to_string(),
                reason: "worker unavailable".to_string(),
            },
        )])
        .await
        .unwrap();
        assert!(matches!(
            sm.desired_state().await.test_leases["run1"].state,
            crate::testkit::lease::TestLeaseState::Cleaning {
                attempts: 1,
                last_error: Some(ref error),
            } if error == "worker unavailable"
        ));
        sm.apply_fixture(vec![normal_entry(
            1,
            4,
            RaftRequest::TestLeaseFinishCleanup {
                lease_id: "run1".to_string(),
            },
        )])
        .await
        .unwrap();
        assert!(sm.desired_state().await.test_leases.is_empty());
    }

    #[test]
    fn lease_placement_limit_refuses_new_owners_without_losing_existing_work() {
        use crate::testkit::lease::{LeasedPlacement, LeasedResource, MAX_LEASED_PLACEMENTS};
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("web", "rbtest-run1");
        let mut lease = test_lease("run1", 100);
        lease.resources.insert(LeasedResource::App {
            app_id: app_id.clone(),
        });
        lease.placements = (0..MAX_LEASED_PLACEMENTS)
            .map(|index| LeasedPlacement {
                app_id: app_id.clone(),
                node_id: NodeId::new(format!("worker-{index}")),
            })
            .collect();
        assert!(lease.validate().is_ok());
        inner.state.apps.insert(app_id.clone(), default_spec());
        inner.state.test_leases.insert("run1".into(), lease);
        let decision = |node: &str| {
            RaftRequest::SchedulingDecision(SchedulingDecision {
                app_id: app_id.clone(),
                placements: vec![Placement {
                    node_id: NodeId::new(node),
                    resources: Resources::new(1, 1, 0),
                    ordinal: 0,
                }],
            })
        };
        assert!(inner.apply_request(&decision("worker-0")).is_none());
        for rejected in ["", "overflow-worker"] {
            assert!(matches!(
                inner.apply_request(&decision(rejected)),
                Some(CouncilResponse::Refused { .. })
            ));
            assert_eq!(
                inner.state.scheduling[&app_id][0].node_id,
                NodeId::new("worker-0")
            );
            assert_eq!(
                inner.state.test_leases["run1"].placements.len(),
                MAX_LEASED_PLACEMENTS
            );
        }
    }

    #[test]
    fn decommission_resolves_only_the_fenced_nodes_fault_obligation() {
        use crate::smoker::{
            reservation::NodeFaultReservation,
            types::{FaultRequest, FaultType},
        };
        let mut inner = StateMachineInner::default();
        inner.state.node_fault_reservations.last_sequence = 1;
        inner.state.node_fault_reservations.active = Some(NodeFaultReservation {
            sequence: 1,
            boot_id: "old-boot".into(),
            cleanup_after_unix_ms: 100,
            request: FaultRequest {
                author: None,
                workload: Default::default(),
                task_index: None,
                fault_type: FaultType::NodeKill {
                    kill_containers: false,
                },
                target_service: String::new(),
                namespace: None,
                target_instance: None,
                target_node: Some("old-worker".into()),
                duration: std::time::Duration::from_secs(30),
                injected_by: "operator".into(),
                reason: None,
                include_leader: true,
                override_safety: true,
                acknowledged: true,
            },
        });
        let retire = |node: &str| RaftRequest::DecommissionNode {
            node_id: node.into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 30,
            membership_log_id: None,
        };
        assert!(matches!(
            inner.apply_request(&retire("other-worker")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.state.node_fault_reservations.active.is_some());
        let response = inner.apply_request(&retire("old-worker"));
        assert!(
            matches!(response, Some(CouncilResponse::NodeDecommissioned { .. })),
            "{response:?}"
        );
        assert!(inner.state.node_fault_reservations.active.is_none());
        assert_eq!(inner.state.node_fault_reservations.last_sequence, 1);
        let record =
            serde_json::to_value(&inner.state.security_state.crl.retired_nodes["old-worker"])
                .unwrap();
        assert_eq!(record["released_node_fault"], 1);
    }

    #[test]
    fn decommission_refuses_stale_membership_and_quorum_loss_without_mutation() {
        let mut inner = StateMachineInner::default();
        let members: std::collections::BTreeMap<_, _> = (1..=3)
            .map(|id| {
                (
                    id,
                    CouncilNodeInfo::new("127.0.0.1:9000".parse().unwrap(), format!("node-{id}")),
                )
            })
            .collect();
        inner.state.last_membership = StoredMembership::new(
            Some(log_id(1, 1)),
            Membership::new(vec![std::collections::BTreeSet::from([1, 2, 3])], members),
        );
        let request = |node: &str, observed| RaftRequest::DecommissionNode {
            node_id: node.into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 30,
            membership_log_id: observed,
        };
        assert!(matches!(
            inner.apply_request(&request("node-3", None)),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.state.security_state.crl.retired_nodes.is_empty());
        assert!(matches!(
            inner.apply_request(&request("node-3", Some(log_id(1, 1)))),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        assert!(matches!(
            inner.apply_request(&request("node-2", Some(log_id(1, 1)))),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(inner.state.security_state.crl.retired_nodes.len(), 1);
        // A repeat keeps its original outcome even after membership has moved.
        assert!(matches!(
            inner.apply_request(&request("node-3", None)),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
    }

    #[test]
    fn decommission_fences_registry_proposals_at_commit_time() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::DecommissionNode {
            node_id: "old-writer".into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 30,
            membership_log_id: None,
        });
        let id = crate::cluster::identity::raft_id_from_name("old-writer");
        let mut commit = test_manifest_commit();
        commit.manifest.pushed_by = id;
        commit.holder_nodes = std::collections::BTreeSet::from([id]);
        for request in [
            RaftRequest::ManifestCommit(commit),
            RaftRequest::GcReport(crate::pickle::types::GcReport {
                node_id: id,
                deleted_layers: vec![test_digest("orphan")],
            }),
        ] {
            assert!(
                matches!(
                    inner.apply_request(&request),
                    Some(CouncilResponse::Refused { .. })
                ),
                "an in-flight proposal was accepted after its writer retired"
            );
        }
        assert!(inner.state.manifest_catalog.manifests.is_empty());
    }

    #[test]
    fn decommission_fences_join_tokens_and_renewal_serials_at_commit_time() {
        let mut inner = StateMachineInner::default();
        let (_, token) = crate::sesame::join::create_join_token(
            std::time::Duration::from_secs(60),
            "old-worker",
        )
        .unwrap();
        inner.apply_request(&RaftRequest::CreateJoinToken(token.clone()));
        inner.apply_request(&RaftRequest::DecommissionNode {
            node_id: "old-worker".into(),
            retired_by: "operator".into(),
            reason: "powered off".into(),
            retired_at_unix_ms: 30,
            membership_log_id: None,
        });
        for request in [
            RaftRequest::CreateJoinToken(token.clone()),
            RaftRequest::ConsumeJoinTokenForIssue {
                token_hash: token.token_hash,
            },
            RaftRequest::AllocateNodeSerial {
                node_id: "old-worker".into(),
            },
        ] {
            assert!(matches!(
                inner.apply_request(&request),
                Some(CouncilResponse::Refused { .. })
            ));
        }
        assert_eq!(inner.state.security_state.next_serial, 0);
        assert!(!inner.state.security_state.join_tokens[0].consumed);
        let (_, fresh) = crate::sesame::join::create_join_token(
            std::time::Duration::from_secs(60),
            "fresh-worker",
        )
        .unwrap();
        assert!(
            inner
                .apply_request(&RaftRequest::CreateJoinToken(fresh.clone()))
                .is_none()
        );
        assert!(matches!(
            inner.apply_request(&RaftRequest::ConsumeJoinTokenForIssue {
                token_hash: fresh.token_hash
            }),
            Some(CouncilResponse::JoinTokenConsumed { .. })
        ));
    }

    #[tokio::test]
    async fn decommission_resolves_all_node_owners_and_survives_snapshot_restoration() {
        use crate::testkit::lease::LeasedPlacement;
        let mut sm = CouncilStateMachine::new();
        let mut requests = Vec::new();
        for lease_id in ["run1", "run2"] {
            let app_id = AppId::new("web", format!("rbtest-{lease_id}"));
            requests.extend([
                RaftRequest::TestLeaseCreate(test_lease(lease_id, 100)),
                RaftRequest::TestLeaseAppSpec {
                    lease_id: lease_id.into(),
                    observed_at_unix_ms: 20,
                    app_id: app_id.clone(),
                    spec: Box::new(default_spec()),
                },
                RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: app_id.clone(),
                    placements: ["retired-worker", "surviving-worker"]
                        .into_iter()
                        .zip(0..)
                        .map(|(node, ordinal)| Placement {
                            node_id: NodeId::new(node),
                            resources: Resources::new(1, 1, 0),
                            ordinal,
                        })
                        .collect(),
                }),
            ]);
        }
        requests.push(RaftRequest::TestLeaseBeginCleanup {
            lease_id: "run1".into(),
        });
        requests.push(RaftRequest::TestLeaseAppDelete {
            lease_id: "run1".into(),
            app_id: AppId::new("web", "rbtest-run1"),
        });
        for (index, request) in requests.into_iter().enumerate() {
            let response = sm
                .apply_fixture(vec![normal_entry(1, index as u64 + 1, request)])
                .await
                .unwrap();
            assert!(!matches!(response[0], CouncilResponse::Refused { .. }));
        }
        let request: RaftRequest = serde_json::from_value(serde_json::json!({
            "DecommissionNode": {"node_id":"retired-worker", "retired_by":"token:operator",
                "reason":"powered off for maintenance", "retired_at_unix_ms":30,
                "membership_log_id":null}
        }))
        .expect("Raft must expose durable node decommissioning");
        let response = sm
            .apply_fixture(vec![normal_entry(1, 20, request.clone())])
            .await
            .unwrap();
        assert!(!matches!(response[0], CouncilResponse::Refused { .. }));
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let mut inner = restored.inner.write().await;
        for lease_id in ["run1", "run2"] {
            let lease = &inner.state.test_leases[lease_id];
            assert_eq!(lease.placements.len(), 1);
            assert_eq!(
                lease.placements.first().unwrap().node_id,
                NodeId::new("surviving-worker")
            );
        }
        let record = serde_json::to_value(&inner.state.security_state.crl).unwrap()["retired_nodes"]["retired-worker"].clone();
        assert_eq!(record["retired_by"], "token:operator");
        assert_eq!(
            record["released_placements"],
            serde_json::json!({"run1":1,"run2":1})
        );
        inner.apply_request(&request);
        assert_eq!(
            serde_json::to_value(&inner.state.security_state.crl).unwrap()["retired_nodes"]["retired-worker"],
            record
        );
        let app_id = AppId::new("web", "rbtest-run2");
        let schedule = |node| {
            RaftRequest::SchedulingDecision(SchedulingDecision {
                app_id: app_id.clone(),
                placements: vec![Placement {
                    node_id: NodeId::new(node),
                    resources: Resources::new(1, 1, 0),
                    ordinal: 0,
                }],
            })
        };
        assert!(matches!(
            inner.apply_request(&schedule("retired-worker")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(
            inner
                .apply_request(&schedule("replacement-worker"))
                .is_none()
        );
        assert!(
            inner.state.test_leases["run2"]
                .placements
                .contains(&LeasedPlacement {
                    app_id,
                    node_id: NodeId::new("replacement-worker"),
                })
        );
    }

    #[tokio::test]
    async fn lease_cleanup_retains_former_placement_owners_after_rescheduling() {
        let mut sm = CouncilStateMachine::new();
        let app_id = AppId::new("web", "rbtest-run1");
        let schedule = |node: &str| {
            RaftRequest::SchedulingDecision(SchedulingDecision {
                app_id: app_id.clone(),
                placements: vec![Placement {
                    node_id: NodeId::new(node),
                    resources: Resources::new(500, 256 * 1024 * 1024, 0),
                    ordinal: 0,
                }],
            })
        };
        let requests = vec![
            RaftRequest::TestLeaseCreate(test_lease("run1", 100)),
            RaftRequest::TestLeaseAppSpec {
                lease_id: "run1".into(),
                observed_at_unix_ms: 20,
                app_id: app_id.clone(),
                spec: Box::new(default_spec()),
            },
            schedule("old-worker"),
            schedule("new-worker"),
            RaftRequest::TestLeaseBeginCleanup {
                lease_id: "run1".into(),
            },
            RaftRequest::TestLeaseAppDelete {
                lease_id: "run1".into(),
                app_id: app_id.clone(),
            },
        ];
        for (index, request) in requests.into_iter().enumerate() {
            let result = sm
                .apply_fixture(vec![normal_entry(1, index as u64 + 1, request)])
                .await
                .unwrap();
            assert!(
                !matches!(result[0], CouncilResponse::Refused { .. }),
                "{result:?}"
            );
        }
        let result = sm
            .apply_fixture(vec![normal_entry(
                1,
                7,
                RaftRequest::TestLeaseFinishCleanup {
                    lease_id: "run1".into(),
                },
            )])
            .await
            .unwrap();
        assert!(
            matches!(result[0], CouncilResponse::Refused { .. }),
            "runtime owners must outlive desired-state deletion: {result:?}"
        );
        assert!(sm.desired_state().await.test_leases.contains_key("run1"));
        let result = sm
            .apply_fixture(vec![normal_entry(1, 8, schedule("late-worker"))])
            .await
            .unwrap();
        assert!(
            matches!(result[0], CouncilResponse::Refused { .. }),
            "cleanup must fence stale scheduling decisions"
        );
        // A new leader must retain former owners even though desired placement
        // now contains neither node. Exercise the real snapshot codec.
        let mut builder = sm.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        let mut inner = restored.inner.write().await;
        assert_eq!(inner.state.test_leases["run1"].placements.len(), 2);
        let acknowledge = |lease: &str, node: &str| RaftRequest::TestLeasePlacementRetired {
            lease_id: lease.into(),
            placement: crate::testkit::lease::LeasedPlacement {
                app_id: app_id.clone(),
                node_id: NodeId::new(node),
            },
        };
        assert!(matches!(
            inner.apply_request(&acknowledge("another-lease", "old-worker")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(inner.state.test_leases["run1"].placements.len(), 2);
        assert!(
            inner
                .apply_request(&acknowledge("run1", "new-worker"))
                .is_none()
        );
        assert!(
            inner
                .apply_request(&acknowledge("run1", "new-worker"))
                .is_none()
        );
        assert!(matches!(
            inner.apply_request(&RaftRequest::TestLeaseFinishCleanup {
                lease_id: "run1".into()
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(
            inner
                .apply_request(&acknowledge("run1", "old-worker"))
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseFinishCleanup {
                    lease_id: "run1".into()
                })
                .is_none()
        );
        let mut replacement = test_lease("run2", 100);
        replacement.namespace = "rbtest-run1".into();
        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseCreate(replacement))
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseAppSpec {
                    lease_id: "run2".into(),
                    observed_at_unix_ms: 20,
                    app_id: app_id.clone(),
                    spec: Box::new(default_spec())
                })
                .is_none()
        );
        assert!(inner.apply_request(&schedule("old-worker")).is_none());
        assert!(matches!(
            inner.apply_request(&acknowledge("run1", "old-worker")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(matches!(
            inner.apply_request(&acknowledge("run2", "old-worker")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(inner.state.test_leases["run2"].placements.len(), 1);
    }

    /// The cleanup-snapshot race made executable. A cleanup driver snapshots
    /// the lease's resources, but an app can attach in the window before
    /// `TestLeaseBeginCleanup` commits. Re-reading desired state after
    /// BeginCleanup must show that app as owned, and `TestLeaseFinishCleanup`
    /// must refuse to destroy the record while the app still exists — otherwise
    /// the app leaks with no record left to reap it.
    #[tokio::test]
    async fn finish_cleanup_refuses_while_a_raced_app_still_exists() {
        let mut sm = CouncilStateMachine::new();
        // A driver would snapshot this lease's (empty) resource set here.
        sm.apply_fixture(vec![normal_entry(
            1,
            1,
            RaftRequest::TestLeaseCreate(test_lease("run1", 100)),
        )])
        .await
        .unwrap();

        // Race: an app attaches to the lease after that snapshot but before
        // cleanup begins. The lease is still Active, so the write is accepted.
        let app_id = AppId::new("web", "rbtest-run1");
        sm.apply_fixture(vec![normal_entry(
            1,
            2,
            RaftRequest::TestLeaseAppSpec {
                lease_id: "run1".to_string(),
                observed_at_unix_ms: 20,
                app_id: app_id.clone(),
                spec: Box::new(default_spec()),
            },
        )])
        .await
        .unwrap();

        // Cleanup begins; BeginCleanup commits and freezes the resource set.
        sm.apply_fixture(vec![normal_entry(
            1,
            3,
            RaftRequest::TestLeaseBeginCleanup {
                lease_id: "run1".to_string(),
            },
        )])
        .await
        .unwrap();

        // Re-reading desired state after BeginCleanup shows the raced app as
        // owned — this is the fresh view `cleanup_cluster_lease` now iterates.
        let state = sm.desired_state().await;
        assert!(state.test_leases["run1"].resources.contains(
            &crate::testkit::lease::LeasedResource::App {
                app_id: app_id.clone(),
            }
        ));
        assert!(state.apps.contains_key(&app_id));

        // Defence in depth: finishing while the app still exists is refused,
        // and the ownership record survives so the next attempt can retry.
        let responses = sm
            .apply_fixture(vec![normal_entry(
                1,
                4,
                RaftRequest::TestLeaseFinishCleanup {
                    lease_id: "run1".to_string(),
                },
            )])
            .await
            .unwrap();
        assert!(
            matches!(responses[0], CouncilResponse::Refused { .. }),
            "got: {:?}",
            responses[0]
        );
        assert!(
            sm.desired_state().await.test_leases.contains_key("run1"),
            "a refused finish must leave the ownership record durable"
        );

        // Resumed cleanup deletes the app (as the re-read set instructs), and
        // only then does FinishCleanup succeed and drop the record.
        sm.apply_fixture(vec![normal_entry(
            1,
            5,
            RaftRequest::TestLeaseAppDelete {
                lease_id: "run1".into(),
                app_id: app_id.clone(),
            },
        )])
        .await
        .unwrap();
        let responses = sm
            .apply_fixture(vec![normal_entry(
                1,
                6,
                RaftRequest::TestLeaseFinishCleanup {
                    lease_id: "run1".to_string(),
                },
            )])
            .await
            .unwrap();
        assert!(
            matches!(responses[0], CouncilResponse::Applied { .. }),
            "got: {:?}",
            responses[0]
        );
        let state = sm.desired_state().await;
        assert!(state.test_leases.is_empty());
        assert!(!state.apps.contains_key(&app_id));
    }

    /// O5: the CRL is replicated in every snapshot and scanned on every TLS
    /// handshake, and nothing ever removed an entry. An expired certificate
    /// fails validation with or without one, so those entries are pure
    /// growth.
    #[test]
    fn revoking_prunes_entries_whose_certificates_have_expired() {
        use crate::sesame::types::{CaRole, CrlEntry, SerialNumber};

        let epoch = std::time::SystemTime::UNIX_EPOCH;
        let at = |secs: u64| epoch + std::time::Duration::from_secs(secs);
        let entry = |serial: u64, revoked: u64, expires: Option<u64>| CrlEntry {
            serial: SerialNumber(serial),
            issuer: CaRole::Node,
            revoked_at: at(revoked),
            reason: format!("node-{serial}"),
            expires_at: expires.map(at),
        };

        let mut inner = StateMachineInner::default();
        // Expires at t=100, revoked early.
        inner.apply_request(&RaftRequest::RevokeCertificate(entry(1, 10, Some(100))));
        // No known expiry: never pruned, the safe direction to be wrong.
        inner.apply_request(&RaftRequest::RevokeCertificate(entry(2, 20, None)));
        assert_eq!(inner.state.security_state.crl.entries.len(), 2);

        // A revocation at t=200 is the logical clock: entry 1's certificate
        // expired 100 seconds ago, so it goes.
        inner.apply_request(&RaftRequest::RevokeCertificate(entry(3, 200, Some(900))));
        let serials: Vec<u64> = inner
            .state
            .security_state
            .crl
            .entries
            .iter()
            .map(|e| e.serial.0)
            .collect();
        assert_eq!(
            serials,
            vec![2, 3],
            "expected the expired entry to be pruned"
        );

        // The version still moves for every revocation — a pruning apply is
        // not a no-op to peers refreshing their copy.
        assert_eq!(inner.state.security_state.crl.version, 3);
    }

    /// The prune must use a timestamp carried in the log, never the wall
    /// clock: every replica applies the same entry, and reading `now()` here
    /// would have them prune different sets and diverge.
    #[test]
    fn crl_pruning_is_deterministic_across_replicas() {
        use crate::sesame::types::{CaRole, CrlEntry, SerialNumber};

        let epoch = std::time::SystemTime::UNIX_EPOCH;
        let at = |secs: u64| epoch + std::time::Duration::from_secs(secs);
        let requests = [
            RaftRequest::RevokeCertificate(CrlEntry {
                serial: SerialNumber(1),
                issuer: CaRole::Node,
                revoked_at: at(10),
                reason: "one".to_string(),
                expires_at: Some(at(50)),
            }),
            RaftRequest::RevokeCertificate(CrlEntry {
                serial: SerialNumber(2),
                issuer: CaRole::Node,
                revoked_at: at(60),
                reason: "two".to_string(),
                expires_at: Some(at(500)),
            }),
        ];

        let apply_all = || {
            let mut inner = StateMachineInner::default();
            for request in &requests {
                inner.apply_request(request);
            }
            inner
                .state
                .security_state
                .crl
                .entries
                .iter()
                .map(|e| e.serial.0)
                .collect::<Vec<_>>()
        };

        assert_eq!(apply_all(), apply_all());
        assert_eq!(apply_all(), vec![2]);
    }

    /// M12: `crl.updated_at` must come from the in-log `revoked_at`, not
    /// `SystemTime::now()`, or replicas store different values and the
    /// replicated state machines diverge on that field.
    #[test]
    fn crl_updated_at_is_the_in_log_timestamp() {
        use crate::sesame::types::{CaRole, CrlEntry, SerialNumber};

        let revoked_at = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1234);
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::RevokeCertificate(CrlEntry {
            serial: SerialNumber(1),
            issuer: CaRole::Node,
            revoked_at,
            reason: "one".to_string(),
            expires_at: None,
        }));
        assert_eq!(inner.state.security_state.crl.updated_at, revoked_at);
    }
    /// A changed request or hard selector keeps the app's assignments: the
    /// node agents roll each replica in place, and the scheduler moves only
    /// the ones whose node no longer admits the spec (#434). Dropping them
    /// here would retire every replica at once.
    #[tokio::test]
    async fn a_spec_change_keeps_its_assignments_so_replicas_roll_in_place() {
        let app_id = AppId::new("web", "default");
        let old: crate::config::app::AppSpec =
            toml::from_str("image='web:v1'\ncpu='600m'\n[placement]\nrequired=['zone=east']")
                .unwrap();
        for constraint in ["resources", "labels", "image"] {
            let mut sm = CouncilStateMachine::new();
            sm.apply_fixture([normal_entry(
                1,
                1,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(old.clone()),
                },
            )])
            .await
            .unwrap();
            sm.apply_fixture([normal_entry(
                1,
                2,
                RaftRequest::SchedulingDecision(crate::meat::types::SchedulingDecision {
                    app_id: app_id.clone(),
                    placements: vec![crate::meat::types::Placement {
                        node_id: crate::meat::NodeId::new("east"),
                        resources: crate::meat::types::Resources::new(600, 0, 0),
                        ordinal: 0,
                    }],
                }),
            )])
            .await
            .unwrap();
            let mut updated = old.clone();
            match constraint {
                "resources" => updated.cpu.as_mut().unwrap().request = 2000,
                "labels" => updated.placement.as_mut().unwrap().required = vec!["zone=west".into()],
                _ => updated.image = Some("web:v2".into()),
            }
            sm.apply_fixture([normal_entry(
                1,
                3,
                RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: Box::new(updated),
                },
            )])
            .await
            .unwrap();
            let state = sm.desired_state().await;
            assert!(
                state.scheduling.contains_key(&app_id),
                "a {constraint} change retired every replica at once"
            );
            assert!(state.last_placed_nodes.contains_key(&app_id));
        }
    }
    // Append inside src/council/state_machine.rs's existing tests module.
    // Prepared OFFTREE only. These snippets have NOT been compiled or executed.

    #[tokio::test]
    async fn a_stale_sync_completion_cannot_consume_a_newer_admitted_webhook() {
        let mut machine = CouncilStateMachine::new();
        machine
            .apply(vec![normal_entry(
                1,
                1,
                RaftRequest::GitOpsSyncRequested { delivery: [1; 32] },
            )])
            .await
            .unwrap();
        let mut captured = machine.desired_state().await.gitops_sync_state.unwrap();
        machine
            .apply(vec![normal_entry(
                1,
                2,
                RaftRequest::GitOpsSyncRequested { delivery: [2; 32] },
            )])
            .await
            .unwrap();
        captured.completed_generation = captured.requested_generation;
        machine
            .apply(vec![normal_entry(
                1,
                3,
                RaftRequest::GitOpsSyncUpdate(Box::new(captured)),
            )])
            .await
            .unwrap();
        let state = machine.desired_state().await.gitops_sync_state.unwrap();
        assert_eq!(
            (state.requested_generation, state.completed_generation),
            (2, 1)
        );
        assert_eq!(state.webhook_receipts.len(), 2);
        let refused = machine
            .apply(vec![normal_entry(
                1,
                4,
                RaftRequest::GitOpsSyncRequested { delivery: [2; 32] },
            )])
            .await
            .unwrap();
        assert!(
            matches!(&refused[0], CouncilResponse::Refused { reason } if reason.contains("replay"))
        );
    }

    #[tokio::test]
    async fn admitted_webhooks_and_their_watch_survive_snapshot_install_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::create(root.path().join("state.redb")).unwrap());
        let mut machine = CouncilStateMachine::with_store(db.clone()).unwrap();
        let mut updates = machine.gitops_trigger_updates();
        machine
            .apply(vec![normal_entry(
                1,
                1,
                RaftRequest::GitOpsSyncRequested { delivery: [7; 32] },
            )])
            .await
            .unwrap();
        updates.changed().await.unwrap();
        assert_eq!(*updates.borrow(), (1, 0));
        let snapshot = machine
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let mut follower = CouncilStateMachine::new();
        let mut followed = follower.gitops_trigger_updates();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        followed.changed().await.unwrap();
        assert_eq!(*followed.borrow(), (1, 0));
        let restarted = CouncilStateMachine::with_store(db).unwrap();
        assert_eq!(*restarted.gitops_trigger_updates().borrow(), (1, 0));
        assert_eq!(
            restarted
                .desired_state()
                .await
                .gitops_sync_state
                .unwrap()
                .webhook_receipts,
            std::collections::VecDeque::from([[7; 32]])
        );
    }

    /// A follower's API refreshed its tokens every 5 s, so a token created on
    /// the leader was refused as "invalid token" by every other node for up
    /// to 5 s (the gym's partitioned-node runs, 9 Nov). The state machine now
    /// says when the tokens change, so a node can refresh at once.
    #[tokio::test]
    async fn token_changes_are_published_on_apply_and_snapshot_install() {
        let token = crate::sesame::types::ApiToken {
            fault_grant: None,
            name: "agent".to_string(),
            token_hash: vec![1, 2, 3],
            role: crate::sesame::types::ApiRole::ReadOnly,
            kind: crate::sesame::types::TokenKind::Human,
            scope: crate::sesame::types::TokenScope::default(),
            expires_at: None,
            created_at: std::time::SystemTime::now(),
            previous_secret: None,
        };
        let mut machine = CouncilStateMachine::new();
        let mut updates = machine.api_token_updates();
        assert!(updates.borrow_and_update().is_empty());

        // An entry that doesn't touch the tokens wakes nobody.
        machine
            .apply(vec![normal_entry(1, 1, RaftRequest::AllocateSerial)])
            .await
            .unwrap();
        assert!(!updates.has_changed().unwrap());

        machine
            .apply(vec![normal_entry(
                1,
                2,
                RaftRequest::CreateApiToken(token.clone()),
            )])
            .await
            .unwrap();
        assert!(updates.has_changed().unwrap());
        assert_eq!(*updates.borrow_and_update(), vec![token.clone()]);

        // A follower that catches up by snapshot hears about them too.
        let snapshot = machine
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let mut follower = CouncilStateMachine::new();
        let mut followed = follower.api_token_updates();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert!(followed.has_changed().unwrap());
        assert_eq!(*followed.borrow_and_update(), vec![token]);
    }

    #[test]
    fn webhook_receipts_are_bounded_and_generation_exhaustion_refuses_admission() {
        let mut inner = StateMachineInner::default();
        for index in 1u64..=1001 {
            let mut delivery = [0; 32];
            delivery[..8].copy_from_slice(&index.to_be_bytes());
            assert!(
                matches!(inner.apply_request(&RaftRequest::GitOpsSyncRequested { delivery }), Some(CouncilResponse::GitOpsSyncRequested { generation }) if generation == index)
            );
        }
        let state = inner.state.gitops_sync_state.as_mut().unwrap();
        assert_eq!(state.webhook_receipts.len(), 1000);
        state.requested_generation = u64::MAX;
        let before = state.clone();
        assert!(matches!(
            inner.apply_request(&RaftRequest::GitOpsSyncRequested {
                delivery: [255; 32]
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(inner.state.gitops_sync_state.unwrap(), before);
    }

    fn gitops_write(term: u64, change: RaftRequest) -> RaftRequest {
        RaftRequest::GitOpsWrite {
            term,
            change: Box::new(change),
        }
    }

    fn namespace_spec() -> Box<crate::config::NamespaceSpec> {
        Box::new(toml::from_str(r#"cpu = "1000m""#).unwrap())
    }

    /// #693: a GitOps write records the resource it wrote in the same
    /// entry, and a manual write of another resource is not recorded.
    #[tokio::test]
    async fn gitops_write_records_ownership() {
        let mut sm = CouncilStateMachine::new();
        let web = AppId::new("web", "prod");
        let manual = AppId::new("manual", "prod");
        let responses = sm
            .apply_fixture(vec![
                normal_entry(
                    3,
                    1,
                    gitops_write(
                        3,
                        RaftRequest::NamespaceSpec {
                            name: "prod".into(),
                            spec: namespace_spec(),
                        },
                    ),
                ),
                normal_entry(
                    3,
                    2,
                    gitops_write(
                        3,
                        RaftRequest::PermissionSpec {
                            name: "deployers".into(),
                            spec: Box::new(crate::config::PermissionSpec {
                                actions: vec!["deploy".into()],
                                apps: vec![],
                                namespaces: None,
                            }),
                        },
                    ),
                ),
                normal_entry(
                    3,
                    3,
                    gitops_write(
                        3,
                        RaftRequest::AppSpec {
                            app_id: web.clone(),
                            spec: Box::new(default_spec()),
                        },
                    ),
                ),
                normal_entry(
                    3,
                    4,
                    RaftRequest::AppSpec {
                        app_id: manual.clone(),
                        spec: Box::new(default_spec()),
                    },
                ),
            ])
            .await
            .unwrap();
        assert!(
            responses
                .iter()
                .all(|r| !matches!(r, CouncilResponse::Refused { .. })),
            "{responses:?}"
        );
        let state = sm.desired_state().await;
        assert!(state.apps.contains_key(&web));
        assert!(state.gitops_owned.apps.contains(&web));
        assert!(!state.gitops_owned.apps.contains(&manual));
        assert!(state.gitops_owned.namespaces.contains("prod"));
        assert!(state.gitops_owned.permissions.contains("deployers"));
    }

    /// #693: pruning a GitOps resource removes it from the ownership set,
    /// and GitOps may never delete a resource it didn't write.
    #[tokio::test]
    async fn prune_clears_ownership() {
        let mut sm = CouncilStateMachine::new();
        let web = AppId::new("web", "default");
        let manual = AppId::new("manual", "default");
        let responses = sm
            .apply_fixture(vec![
                normal_entry(
                    2,
                    1,
                    gitops_write(
                        2,
                        RaftRequest::AppSpec {
                            app_id: web.clone(),
                            spec: Box::new(default_spec()),
                        },
                    ),
                ),
                normal_entry(
                    2,
                    2,
                    RaftRequest::AppSpec {
                        app_id: manual.clone(),
                        spec: Box::new(default_spec()),
                    },
                ),
                normal_entry(
                    2,
                    3,
                    gitops_write(
                        2,
                        RaftRequest::AppDelete {
                            app_id: manual.clone(),
                        },
                    ),
                ),
                normal_entry(
                    2,
                    4,
                    gitops_write(
                        2,
                        RaftRequest::AppDelete {
                            app_id: web.clone(),
                        },
                    ),
                ),
            ])
            .await
            .unwrap();
        assert!(
            matches!(&responses[2], CouncilResponse::Refused { reason } if reason.contains("GitOps")),
            "{:?}",
            responses[2]
        );
        let state = sm.desired_state().await;
        assert!(state.apps.contains_key(&manual), "manual app survives");
        assert!(!state.apps.contains_key(&web));
        assert!(state.gitops_owned.apps.is_empty());
    }

    /// #693 (finding 7): a GitOps write proposed in a different term from
    /// the one its sync read its snapshot in is refused, so an A→B→A
    /// leadership flap can't apply a stale diff.
    #[tokio::test]
    async fn a_gitops_write_from_an_earlier_term_is_refused() {
        let mut sm = CouncilStateMachine::new();
        let web = AppId::new("web", "default");
        let responses = sm
            .apply_fixture(vec![normal_entry(
                5,
                1,
                gitops_write(
                    3,
                    RaftRequest::AppSpec {
                        app_id: web.clone(),
                        spec: Box::new(default_spec()),
                    },
                ),
            )])
            .await
            .unwrap();
        assert!(
            matches!(&responses[0], CouncilResponse::Refused { reason } if reason.contains("term")),
            "{responses:?}"
        );
        let state = sm.desired_state().await;
        assert!(state.apps.is_empty());
        assert!(state.gitops_owned.apps.is_empty());
    }

    fn policy_spec(deny: &str) -> Box<crate::config::PolicySpec> {
        Box::new(crate::config::PolicySpec {
            match_expression: None,
            deny: Some(deny.to_string()),
            message: None,
            action: crate::config::PolicyAction::Deny,
            default: None,
            applies_to: crate::config::PolicyTarget::Apps,
        })
    }

    fn fenced(generation: u64, change: RaftRequest) -> RaftRequest {
        RaftRequest::PolicyFenced {
            generation,
            change: Box::new(change),
            declared: None,
        }
    }

    /// #1118: a fenced write that carries a declared spec keeps it beside
    /// the effective one; the same spec again (a GitOps adoption) keeps
    /// it; a different spec without one (a rollback) clears it; and a
    /// refused write or a delete leaves no stale entry.
    #[test]
    fn a_declared_spec_lives_beside_the_effective_one_until_the_spec_changes() {
        let mut inner = StateMachineInner::default();
        let web = AppId::new("web", "default");
        let declared = default_spec();
        let mut effective = default_spec();
        effective.env.insert(
            "TEAM".into(),
            crate::config::EnvValue::Plain("payments".into()),
        );
        let write = |spec: &crate::config::app::AppSpec| RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: Box::new(spec.clone()),
        };
        let filled = RaftRequest::PolicyFenced {
            generation: 0,
            change: Box::new(write(&effective)),
            declared: Some(Box::new(declared.clone())),
        };
        assert_eq!(inner.apply_request(&filled), None);
        assert_eq!(inner.state.apps[&web], effective);
        assert_eq!(inner.state.declared_apps[&web], declared);

        // The same effective spec again, unfenced: provenance unchanged.
        assert_eq!(inner.apply_request(&write(&effective)), None);
        assert_eq!(inner.state.declared_apps[&web], declared);

        // A different spec with no declared one: it's its own declaration.
        assert_eq!(inner.apply_request(&write(&declared)), None);
        assert!(inner.state.declared_apps.is_empty());

        // A fenced write without a declared spec clears one.
        assert_eq!(inner.apply_request(&filled), None);
        assert_eq!(inner.apply_request(&fenced(0, write(&effective))), None);
        assert!(inner.state.declared_apps.is_empty());

        // A refused write records nothing.
        let refused = RaftRequest::PolicyFenced {
            generation: 0,
            change: Box::new(RaftRequest::AppSpec {
                app_id: AppId::new("web", "rbtest-abc"),
                spec: Box::new(effective.clone()),
            }),
            declared: Some(Box::new(declared.clone())),
        };
        assert!(matches!(
            inner.apply_request(&refused),
            Some(CouncilResponse::Refused { .. })
        ));
        assert!(inner.state.declared_apps.is_empty());

        // Deleting the app drops its declared spec too.
        assert_eq!(inner.apply_request(&filled), None);
        assert_eq!(
            inner.apply_request(&RaftRequest::AppDelete {
                app_id: web.clone()
            }),
            None
        );
        assert!(inner.state.declared_apps.is_empty());
    }

    /// #1117: every policy write moves the generation by one, and so does
    /// every delete; deleting a policy that isn't there is refused and
    /// moves nothing.
    #[test]
    fn every_policy_write_moves_the_generation_by_one() {
        let mut inner = StateMachineInner::default();
        for _ in 0..2 {
            assert_eq!(
                inner.apply_request(&RaftRequest::PolicySpec {
                    name: "no-latest".into(),
                    spec: policy_spec("false"),
                }),
                None
            );
        }
        assert_eq!(inner.state.policy_generation, 2);
        assert_eq!(
            inner.apply_request(&RaftRequest::PolicyDelete {
                name: "no-latest".into()
            }),
            None
        );
        assert_eq!(inner.state.policy_generation, 3);
        assert!(inner.state.policies.is_empty());
        assert!(matches!(
            inner.apply_request(&RaftRequest::PolicyDelete {
                name: "no-latest".into()
            }),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(inner.state.policy_generation, 3);
    }

    /// #1117: an app write evaluated against the current policy generation
    /// applies; one evaluated against an older generation is refused with
    /// the current one, and leaves no trace.
    #[test]
    fn a_fenced_app_write_applies_only_at_the_current_policy_generation() {
        let mut inner = StateMachineInner::default();
        let web = AppId::new("web", "default");
        let app = || RaftRequest::AppSpec {
            app_id: AppId::new("web", "default"),
            spec: Box::new(default_spec()),
        };
        inner.apply_request(&RaftRequest::PolicySpec {
            name: "rule".into(),
            spec: policy_spec("false"),
        });
        assert_eq!(
            inner.apply_request(&fenced(0, app())),
            Some(CouncilResponse::PolicyGenerationMoved { current: 1 })
        );
        assert!(inner.state.apps.is_empty());
        assert_eq!(inner.apply_request(&fenced(1, app())), None);
        assert!(inner.state.apps.contains_key(&web));
    }

    /// #1117: the fence carries only app writes. A policy, permission or
    /// namespace is never fenced, so a policy can always be removed.
    #[test]
    fn a_policy_fence_carries_only_app_writes() {
        let mut inner = StateMachineInner::default();
        for change in [
            RaftRequest::PolicyDelete {
                name: "rule".into(),
            },
            RaftRequest::NamespaceSpec {
                name: "prod".into(),
                spec: namespace_spec(),
            },
            gitops_write(
                0,
                RaftRequest::PolicySpec {
                    name: "rule".into(),
                    spec: policy_spec("true"),
                },
            ),
        ] {
            assert!(
                matches!(
                    inner.apply_request(&fenced(0, change)),
                    Some(CouncilResponse::Refused { .. })
                ),
                "a fence must refuse anything but an app"
            );
        }
        assert_eq!(inner.state.policy_generation, 0);
    }

    /// #1117: a GitOps app write inside a fence checks the policy
    /// generation first, then the term, and records ownership as usual. A
    /// GitOps policy write is owned, and only an owned policy is pruned.
    #[tokio::test]
    async fn gitops_writes_policies_and_fenced_apps() {
        let mut sm = CouncilStateMachine::new();
        let web = AppId::new("web", "default");
        let responses = sm
            .apply_fixture(vec![
                normal_entry(
                    2,
                    1,
                    gitops_write(
                        2,
                        RaftRequest::PolicySpec {
                            name: "rule".into(),
                            spec: policy_spec("false"),
                        },
                    ),
                ),
                normal_entry(
                    2,
                    2,
                    fenced(
                        0,
                        gitops_write(
                            2,
                            RaftRequest::AppSpec {
                                app_id: web.clone(),
                                spec: Box::new(default_spec()),
                            },
                        ),
                    ),
                ),
                normal_entry(
                    2,
                    3,
                    fenced(
                        1,
                        gitops_write(
                            2,
                            RaftRequest::AppSpec {
                                app_id: web.clone(),
                                spec: Box::new(default_spec()),
                            },
                        ),
                    ),
                ),
                normal_entry(
                    2,
                    4,
                    gitops_write(
                        2,
                        RaftRequest::PolicyDelete {
                            name: "manual".into(),
                        },
                    ),
                ),
            ])
            .await
            .unwrap();
        assert_eq!(
            responses[1],
            CouncilResponse::PolicyGenerationMoved { current: 1 }
        );
        assert!(
            matches!(&responses[3], CouncilResponse::Refused { reason } if reason.contains("policy manual")),
            "{responses:?}"
        );
        let state = sm.desired_state().await;
        assert!(state.apps.contains_key(&web));
        assert!(state.gitops_owned.apps.contains(&web));
        assert!(state.gitops_owned.policies.contains("rule"));
    }

    /// Only declarative writes travel inside a GitOps write.
    #[tokio::test]
    async fn a_gitops_write_carries_only_declarative_changes() {
        let mut sm = CouncilStateMachine::new();
        let responses = sm
            .apply_fixture(vec![normal_entry(
                1,
                1,
                gitops_write(
                    1,
                    RaftRequest::ConfigSet {
                        key: "k".into(),
                        value: "v".into(),
                    },
                ),
            )])
            .await
            .unwrap();
        assert!(matches!(&responses[0], CouncilResponse::Refused { .. }));
    }

    /// #2109: GitOps owns the addresses it declares, removes only those,
    /// and can't carry a grant or a release, which only the leader makes.
    /// A manual removal forgets ownership.
    #[tokio::test]
    async fn gitops_owns_the_addresses_it_declares_and_removes_only_those() {
        use crate::address::{AddressChange, AddressPurpose, AddressSpec};
        let declare = |name: &str, network: &str| {
            RaftRequest::Address(Box::new(AddressChange::Declare {
                name: name.parse().unwrap(),
                spec: AddressSpec {
                    network: network.parse().unwrap(),
                    serves: AddressPurpose::Ingress,
                },
            }))
        };
        let remove = |name: &str| {
            RaftRequest::Address(Box::new(AddressChange::Remove {
                name: name.parse().unwrap(),
            }))
        };
        let mut sm = CouncilStateMachine::new();
        let responses = sm
            .apply_fixture(vec![
                normal_entry(1, 1, gitops_write(1, declare("front", "192.168.1.50/24"))),
                normal_entry(1, 2, declare("manual", "192.168.1.60/24")),
                normal_entry(1, 3, gitops_write(1, remove("manual"))),
                normal_entry(
                    1,
                    4,
                    gitops_write(
                        1,
                        RaftRequest::Address(Box::new(AddressChange::Grant {
                            name: "front".parse().unwrap(),
                            node: crate::meat::NodeId("n1".into()),
                            generation: 0,
                            at_unix_ms: 0,
                        })),
                    ),
                ),
            ])
            .await
            .unwrap();
        assert!(
            matches!(&responses[2], CouncilResponse::Refused { reason } if reason.contains("address manual")),
            "{responses:?}"
        );
        assert!(
            matches!(&responses[3], CouncilResponse::Refused { .. }),
            "{responses:?}"
        );
        let state = sm.desired_state().await;
        assert!(state.gitops_owned.addresses.contains("front"));
        assert!(!state.gitops_owned.addresses.contains("manual"));
        assert!(state.addresses.records.len() == 2);
        assert_eq!(
            state.addresses.records[&"front".parse().unwrap()].holder,
            None
        );

        sm.apply_fixture(vec![normal_entry(1, 5, remove("front"))])
            .await
            .unwrap();
        let state = sm.desired_state().await;
        assert!(state.gitops_owned.addresses.is_empty());
    }

    /// A manual delete of a GitOps resource (`relish delete --force`)
    /// leaves the ownership set describing only resources that exist.
    #[tokio::test]
    async fn a_manual_delete_forgets_ownership() {
        let mut sm = CouncilStateMachine::new();
        let web = AppId::new("web", "default");
        sm.apply_fixture(vec![
            normal_entry(
                1,
                1,
                gitops_write(
                    1,
                    RaftRequest::AppSpec {
                        app_id: web.clone(),
                        spec: Box::new(default_spec()),
                    },
                ),
            ),
            normal_entry(
                1,
                2,
                RaftRequest::AppDelete {
                    app_id: web.clone(),
                },
            ),
        ])
        .await
        .unwrap();
        assert!(sm.desired_state().await.gitops_owned.apps.is_empty());
    }

    /// #693 (finding 2): a plain delete can't remove an app or namespace a
    /// live test lease owns; only a delete carrying that lease can.
    #[test]
    fn app_delete_in_a_leased_namespace_needs_the_lease() {
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::TestLeaseCreate(test_lease("run1", 100)));
        let app_id = AppId::new("web", "rbtest-run1");
        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseNamespaceSpec {
                    lease_id: "run1".into(),
                    observed_at_unix_ms: 20,
                    name: "rbtest-run1".into(),
                    spec: namespace_spec(),
                })
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseAppSpec {
                    lease_id: "run1".into(),
                    observed_at_unix_ms: 20,
                    app_id: app_id.clone(),
                    spec: Box::new(default_spec()),
                })
                .is_none()
        );

        for refused in [
            RaftRequest::AppDelete {
                app_id: app_id.clone(),
            },
            RaftRequest::NamespaceDelete {
                name: "rbtest-run1".into(),
            },
            RaftRequest::TestLeaseAppDelete {
                lease_id: "other".into(),
                app_id: app_id.clone(),
            },
        ] {
            assert!(
                matches!(
                    inner.apply_request(&refused),
                    Some(CouncilResponse::Refused { .. })
                ),
                "{refused:?}"
            );
        }
        assert!(inner.state.apps.contains_key(&app_id));
        assert!(inner.state.namespaces.contains_key("rbtest-run1"));

        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseAppDelete {
                    lease_id: "run1".into(),
                    app_id: app_id.clone(),
                })
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::TestLeaseNamespaceDelete {
                    lease_id: "run1".into(),
                    name: "rbtest-run1".into(),
                })
                .is_none()
        );
        assert!(!inner.state.apps.contains_key(&app_id));
        assert!(!inner.state.namespaces.contains_key("rbtest-run1"));
    }

    /// #693: a node's `[gitops]` seeds the cluster's configuration only
    /// when there is none; an explicit set replaces it, and clears it.
    #[test]
    fn a_seed_never_replaces_the_cluster_gitops_config() {
        let stored = |repo: &str| {
            Some(Box::new(crate::lettuce::types::StoredGitOpsConfig {
                config: toml::from_str(&format!("repo = '{repo}'")).unwrap(),
                sealed_credentials: None,
            }))
        };
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::GitOpsConfigSet {
            config: stored("first"),
            seed: true,
        });
        inner.apply_request(&RaftRequest::GitOpsConfigSet {
            config: stored("second"),
            seed: true,
        });
        let repo = |inner: &StateMachineInner| {
            inner
                .state
                .gitops_config
                .as_ref()
                .map(|stored| stored.config.repo.clone())
        };
        assert_eq!(repo(&inner).as_deref(), Some("first"));
        inner.apply_request(&RaftRequest::GitOpsConfigSet {
            config: stored("third"),
            seed: false,
        });
        assert_eq!(repo(&inner).as_deref(), Some("third"));
        inner.apply_request(&RaftRequest::GitOpsConfigSet {
            config: None,
            seed: false,
        });
        assert_eq!(repo(&inner), None);
    }

    fn acme_settings() -> crate::wrapper::acme::AcmeSettings {
        crate::wrapper::acme::AcmeSettings {
            directory: "https://127.0.0.1:14000/dir".to_string(),
            contact: "ops@example.com".to_string(),
            directory_roots_pem: None,
        }
    }

    fn acme_challenge(token: &str) -> RaftRequest {
        RaftRequest::Acme(Box::new(crate::wrapper::acme::AcmeChange::AddChallenge {
            token: token.to_string(),
            challenge: crate::wrapper::acme::state::AcmeChallenge {
                host: "shop.example.com".to_string(),
                key_authorization: format!("{token}.thumbprint"),
                expires_at_unix: i64::MAX,
            },
        }))
    }

    /// #2109: a grant decided at an old generation is answered `Refused`
    /// and changes nothing, so a stale leader's decision can't put the
    /// address on a second node.
    #[test]
    fn a_stale_address_grant_is_answered_and_changes_nothing() {
        use crate::address::{AddressChange, AddressPurpose, AddressSpec};
        let mut inner = StateMachineInner::default();
        let name: crate::address::AddressName = "front".parse().unwrap();
        let declare = RaftRequest::Address(Box::new(AddressChange::Declare {
            name: name.clone(),
            spec: AddressSpec {
                network: "192.168.1.50/24".parse().unwrap(),
                serves: AddressPurpose::Ingress,
            },
        }));
        assert!(inner.apply_request(&declare).is_none());
        let grant = |node: &str| {
            RaftRequest::Address(Box::new(AddressChange::Grant {
                name: name.clone(),
                node: crate::meat::NodeId(node.into()),
                generation: 0,
                at_unix_ms: 0,
            }))
        };
        assert!(inner.apply_request(&grant("n1")).is_none());
        let before = inner.state.addresses.clone();
        assert!(matches!(
            inner.apply_request(&grant("n2")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(inner.state.addresses, before);
        assert_eq!(
            inner.state.addresses.records[&name].holder,
            Some(crate::meat::NodeId("n1".into()))
        );
    }

    /// #1667: a refused ACME change is answered `Refused` and changes
    /// nothing, as every other refused entry is.
    #[test]
    fn a_refused_acme_change_is_answered_and_changes_nothing() {
        let mut inner = StateMachineInner::default();
        let token = "evaGxfADs6pSRb2LAv9IZf17Dt3juxGJ-PCt92wr-oA";
        // No settings yet: an account has nothing to belong to.
        let response = inner.apply_request(&RaftRequest::Acme(Box::new(
            crate::wrapper::acme::AcmeChange::Account(crate::wrapper::acme::state::AcmeAccount {
                directory: acme_settings().directory,
                account_url: "https://127.0.0.1:14000/my-account/1".to_string(),
                sealed_credentials: crate::sesame::crypto::wrap_key(&[1; 32], b"{}", "x").unwrap(),
                created_at_unix: 0,
                contact: "ops@example.com".to_string(),
            }),
        )));
        assert!(matches!(response, Some(CouncilResponse::Refused { .. })));
        assert!(inner.state.acme.account.is_none());

        assert!(
            inner
                .apply_request(&RaftRequest::Acme(Box::new(
                    crate::wrapper::acme::AcmeChange::Settings {
                        settings: acme_settings(),
                        seed: true,
                    }
                )))
                .is_none()
        );
        assert!(inner.apply_request(&acme_challenge(token)).is_none());
        assert!(inner.state.acme.challenges.contains_key(token));
        assert!(matches!(
            inner.apply_request(&acme_challenge("bad/token")),
            Some(CouncilResponse::Refused { .. })
        ));
        assert_eq!(inner.state.acme.challenges.len(), 1);
    }

    /// #1667: every node's ingress answers a challenge as soon as its replica
    /// applies it, including a node that catches up from a snapshot.
    #[tokio::test]
    async fn acme_changes_are_published_on_apply_and_snapshot_install() {
        let token = "evaGxfADs6pSRb2LAv9IZf17Dt3juxGJ-PCt92wr-oA";
        let mut machine = CouncilStateMachine::new();
        let mut updates = machine.acme_updates();
        assert!(updates.borrow_and_update().challenges.is_empty());

        machine
            .apply(vec![normal_entry(1, 1, RaftRequest::AllocateSerial)])
            .await
            .unwrap();
        assert!(!updates.has_changed().unwrap());

        machine
            .apply(vec![
                normal_entry(
                    1,
                    2,
                    RaftRequest::Acme(Box::new(crate::wrapper::acme::AcmeChange::Settings {
                        settings: acme_settings(),
                        seed: true,
                    })),
                ),
                normal_entry(1, 3, acme_challenge(token)),
            ])
            .await
            .unwrap();
        assert!(updates.has_changed().unwrap());
        assert!(updates.borrow_and_update().challenges.contains_key(token));

        let snapshot = machine
            .get_snapshot_builder()
            .await
            .build_snapshot()
            .await
            .unwrap();
        let mut follower = CouncilStateMachine::new();
        let mut followed = follower.acme_updates();
        follower
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert!(followed.has_changed().unwrap());
        assert!(followed.borrow_and_update().challenges.contains_key(token));
    }

    fn owned_spec(owner: Option<&str>, image: &str) -> Box<AppSpec> {
        let mut spec = *web_spec(image);
        spec.owner = owner.map(str::to_string);
        Box::new(spec)
    }

    /// #1125: once a controller owns an app, a write that drops or changes
    /// the owner is refused, whoever proposed it. The owner's own writes
    /// apply.
    #[test]
    fn an_owned_app_refuses_a_write_that_drops_or_changes_its_owner() {
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("db", "pg");
        let write = |inner: &mut StateMachineInner, spec| {
            inner.apply_request(&RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec,
            })
        };
        assert_eq!(write(&mut inner, owned_spec(Some("ctl"), "db:v1")), None);
        assert_eq!(write(&mut inner, owned_spec(Some("ctl"), "db:v2")), None);
        for spec in [
            owned_spec(None, "db:v3"),
            owned_spec(Some("other"), "db:v3"),
        ] {
            assert!(matches!(
                write(&mut inner, spec),
                Some(CouncilResponse::Refused { ref reason }) if reason.contains("owned by \"ctl\"")
            ));
        }
        assert_eq!(
            inner.state.apps[&app_id].image.as_deref(),
            Some("db:v2"),
            "a refused write leaves the owner's spec in place"
        );
    }

    /// #1125: a release clears the owner, after which an ordinary apply
    /// writes the app again. A release of an app that isn't there, or has
    /// no owner, is refused.
    #[test]
    fn a_release_hands_the_app_back() {
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("db", "pg");
        let release = |inner: &mut StateMachineInner| {
            inner.apply_request(&RaftRequest::AppRelease {
                app_id: app_id.clone(),
            })
        };
        assert!(matches!(
            release(&mut inner),
            Some(CouncilResponse::Refused { ref reason }) if reason.contains("not deployed")
        ));
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: owned_spec(Some("ctl"), "db:v1"),
        });
        assert_eq!(release(&mut inner), None);
        assert_eq!(inner.state.apps[&app_id].owner, None);
        assert!(matches!(
            release(&mut inner),
            Some(CouncilResponse::Refused { ref reason }) if reason.contains("no owner")
        ));
        assert_eq!(
            inner.apply_request(&RaftRequest::AppSpec {
                app_id: app_id.clone(),
                spec: owned_spec(None, "db:v2"),
            }),
            None
        );
    }

    /// #1125: claiming an app isn't a new version, so it doesn't answer a
    /// failed rollout the way a changed spec does.
    #[test]
    fn claiming_an_app_keeps_its_rollout_failed() {
        let (mut inner, app_id) = failed_rollout("web:v2");
        let mut claimed = *web_spec("web:v2");
        claimed.owner = Some("ctl".into());
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: app_id.clone(),
            spec: Box::new(claimed),
        });
        assert!(inner.state.rollouts[&app_id].failed.is_some());
    }

    /// #1125: git can't declare an owner, and a controller's claim takes
    /// an app out of the GitOps ownership set, so a later commit that drops
    /// it doesn't prune it.
    #[tokio::test]
    async fn gitops_never_writes_an_owner_and_loses_what_a_controller_claims() {
        let mut sm = CouncilStateMachine::new();
        let web = AppId::new("web", "default");
        let responses = sm
            .apply_fixture(vec![
                normal_entry(
                    3,
                    1,
                    gitops_write(
                        3,
                        RaftRequest::AppSpec {
                            app_id: AppId::new("declared", "default"),
                            spec: owned_spec(Some("ctl"), "x:v1"),
                        },
                    ),
                ),
                normal_entry(
                    3,
                    2,
                    gitops_write(
                        3,
                        RaftRequest::AppSpec {
                            app_id: web.clone(),
                            spec: owned_spec(None, "web:v1"),
                        },
                    ),
                ),
                normal_entry(
                    3,
                    3,
                    RaftRequest::AppSpec {
                        app_id: web.clone(),
                        spec: owned_spec(Some("ctl"), "web:v1"),
                    },
                ),
                normal_entry(
                    3,
                    4,
                    gitops_write(
                        3,
                        RaftRequest::AppDelete {
                            app_id: web.clone(),
                        },
                    ),
                ),
            ])
            .await
            .unwrap();
        assert!(
            matches!(&responses[0], CouncilResponse::Refused { reason } if reason.contains("git can't declare one")),
            "{responses:?}"
        );
        assert!(
            matches!(&responses[3], CouncilResponse::Refused { reason } if reason.contains("GitOps didn't write")),
            "{responses:?}"
        );
        let state = sm.desired_state().await;
        assert!(!state.apps.contains_key(&AppId::new("declared", "default")));
        assert_eq!(state.apps[&web].owner.as_deref(), Some("ctl"));
        assert!(!state.gitops_owned.apps.contains(&web));
    }

    // --- Agent leases (#1686) ---------------------------------------------

    fn lease_holder(name: &str) -> crate::proposal::lease::LeaseHolder {
        crate::proposal::lease::LeaseHolder {
            name: name.to_string(),
            principal_id: format!("token:{name}"),
        }
    }

    fn take_lease(who: &str, at: u64) -> RaftRequest {
        RaftRequest::LeaseTake {
            request: crate::proposal::lease::LeaseRequest {
                target: crate::proposal::lease::LeaseTarget::app("shop", "web"),
                holder: lease_holder(who),
                purpose: format!("{who} at work"),
                ttl_ms: crate::proposal::lease::DEFAULT_LEASE_TTL_MS,
            },
            observed_at_unix_ms: at,
        }
    }

    fn lease_outcome(response: Option<CouncilResponse>) -> crate::proposal::lease::LeaseOutcome {
        match response {
            Some(CouncilResponse::AgentLease(outcome)) => *outcome,
            other => panic!("expected a lease outcome, got {other:?}"),
        }
    }

    /// Every lease entry answers with what it did, judged by the time the
    /// leader stamped in it, and a refusal leaves the leases alone.
    #[test]
    fn lease_entries_take_conflict_renew_release_and_expire_by_the_stamped_clock() {
        use crate::proposal::lease::{
            DEFAULT_LEASE_TTL_MS, LeaseOutcome, LeaseRefusal, LeaseTarget,
        };
        let mut inner = StateMachineInner::default();
        let web = LeaseTarget::app("shop", "web");
        assert!(matches!(
            lease_outcome(inner.apply_request(&take_lease("holmes", 1_000))),
            LeaseOutcome::Taken { .. }
        ));
        match lease_outcome(inner.apply_request(&take_lease("capacity", 2_000))) {
            LeaseOutcome::Refused {
                refusal: LeaseRefusal::Held { lease },
            } => assert_eq!(lease.holder.name, "holmes"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            lease_outcome(inner.apply_request(&RaftRequest::LeaseRenew {
                target: web.clone(),
                holder: lease_holder("capacity"),
                ttl_ms: DEFAULT_LEASE_TTL_MS,
                observed_at_unix_ms: 3_000,
            })),
            LeaseOutcome::Refused {
                refusal: LeaseRefusal::Held { .. }
            }
        ));
        assert!(matches!(
            lease_outcome(inner.apply_request(&RaftRequest::LeaseRenew {
                target: web.clone(),
                holder: lease_holder("holmes"),
                ttl_ms: DEFAULT_LEASE_TTL_MS,
                observed_at_unix_ms: 3_000,
            })),
            LeaseOutcome::Renewed { .. }
        ));
        assert_eq!(inner.state.agent_leases.generation, 1);
        // Not lapsed yet at the stamped time: nothing expires.
        assert_eq!(
            lease_outcome(inner.apply_request(&RaftRequest::LeaseExpire {
                now_unix_ms: 3_000 + DEFAULT_LEASE_TTL_MS - 1,
            })),
            LeaseOutcome::Expired { leases: Vec::new() }
        );
        match lease_outcome(inner.apply_request(&RaftRequest::LeaseExpire {
            now_unix_ms: 3_000 + DEFAULT_LEASE_TTL_MS,
        })) {
            LeaseOutcome::Expired { leases } => assert_eq!(leases.len(), 1),
            other => panic!("{other:?}"),
        }
        assert!(inner.state.agent_leases.leases.is_empty());
        assert_eq!(inner.state.agent_leases.generation, 2);

        inner.apply_request(&take_lease("holmes", 500_000));
        assert!(matches!(
            lease_outcome(inner.apply_request(&RaftRequest::LeaseRelease {
                target: web.clone(),
                holder: lease_holder("capacity"),
                observed_at_unix_ms: 500_001,
            })),
            LeaseOutcome::Refused { .. }
        ));
        assert!(matches!(
            lease_outcome(inner.apply_request(&RaftRequest::LeaseRelease {
                target: web.clone(),
                holder: lease_holder("holmes"),
                observed_at_unix_ms: 500_001,
            })),
            LeaseOutcome::Released { .. }
        ));
        inner.apply_request(&take_lease("holmes", 600_000));
        match lease_outcome(inner.apply_request(&RaftRequest::LeaseBreak {
            target: web.clone(),
            by: lease_holder("alice"),
            observed_at_unix_ms: 600_001,
        })) {
            LeaseOutcome::Broken { lease } => assert_eq!(lease.holder.name, "holmes"),
            other => panic!("{other:?}"),
        }
        assert!(inner.state.agent_leases.leases.is_empty());
    }

    /// Two replicas applying the same lease entries hold the same leases,
    /// whatever their own clocks say, and a snapshot carries them.
    #[tokio::test]
    async fn leases_replay_the_same_everywhere_and_survive_a_snapshot() {
        let entries = || {
            vec![
                normal_entry(1, 1, take_lease("holmes", 10_000)),
                normal_entry(1, 2, take_lease("capacity", 20_000)),
            ]
        };
        let mut first = CouncilStateMachine::new();
        let mut second = CouncilStateMachine::new();
        first.apply_fixture(entries()).await.unwrap();
        second.apply_fixture(entries()).await.unwrap();
        let held = first.desired_state().await.agent_leases;
        assert_eq!(held, second.desired_state().await.agent_leases);
        assert_eq!(held.leases["app:shop/web"].holder.name, "holmes");

        let mut builder = first.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(restored.desired_state().await.agent_leases, held);
    }

    // --- Agent proposals (#1682) ------------------------------------------

    fn proposer(name: &str, kind: crate::sesame::types::TokenKind) -> crate::proposal::Principal {
        crate::proposal::Principal {
            name: name.to_string(),
            principal_id: format!("token:{name}"),
            kind,
            role: crate::sesame::types::ApiRole::Deployer,
        }
    }

    fn shop_web(replicas: u32) -> Box<AppSpec> {
        Box::new(
            toml::from_str(&format!(
                "image = \"web:1.4\"\nreplicas = {replicas}\nnamespace = \"shop\""
            ))
            .unwrap(),
        )
    }

    fn scale_proposal(state: &DesiredState, replicas: u32, at: u64) -> RaftRequest {
        let request = crate::proposal::ProposalRequest {
            kind: crate::proposal::RequestKind::Scale,
            namespace: Some("shop".to_string()),
            app: Some("web".to_string()),
            replicas: Some(replicas),
            config: None,
            of: None,
            fault: None,
            node: None,
            set: Default::default(),
            unset: Vec::new(),
            reason: "p99 over the SLO".to_string(),
            ttl_seconds: None,
            idempotency_key: None,
        };
        let proposal = crate::proposal::build::build(
            state,
            &request,
            &proposer("holmes", crate::sesame::types::TokenKind::Agent),
            at,
            crate::proposal::build::as_declared,
        )
        .unwrap();
        RaftRequest::ProposalCreate {
            proposal: Box::new(proposal),
            observed_at_unix_ms: at,
        }
    }

    fn approve_entry(id: u64, generation: u64, at: u64) -> RaftRequest {
        RaftRequest::ProposalApply {
            id: crate::proposal::ProposalId(id),
            approval: crate::proposal::Approval::Human(proposer(
                "alice",
                crate::sesame::types::TokenKind::Human,
            )),
            policy_generation: generation,
            refusal: None,
            observed_at_unix_ms: at,
        }
    }

    fn proposal_outcome(response: Option<CouncilResponse>) -> crate::proposal::ProposalOutcome {
        match response {
            Some(CouncilResponse::Proposal(outcome)) => *outcome,
            other => panic!("expected a proposal outcome, got {other:?}"),
        }
    }

    fn web_app() -> AppId {
        AppId::new("web", "shop")
    }

    /// #1682: an app write without a restart stamp keeps the stored one,
    /// so applying the same file after a restart restarts nothing. A
    /// proposal writes exactly what it showed, so cancelling the rollout
    /// of a first restart can put the unstamped spec back.
    #[test]
    fn a_write_keeps_the_restart_stamp_but_a_proposal_writes_exactly() {
        use crate::proposal::ProposalOutcome;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(3),
        });
        inner.apply_request(&RaftRequest::RolloutReleased {
            app_id: web_app(),
            spec: shop_web(3),
        });
        let mut stamped = shop_web(3);
        stamped.restarted_at = Some(500);
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: stamped,
        });
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(3),
        });
        assert_eq!(inner.state.apps[&web_app()].restarted_at, Some(500));

        let request = crate::proposal::ProposalRequest {
            kind: crate::proposal::RequestKind::CancelDeploy,
            namespace: Some("shop".to_string()),
            app: Some("web".to_string()),
            replicas: None,
            config: None,
            of: None,
            fault: None,
            node: None,
            set: Default::default(),
            unset: Vec::new(),
            reason: "the restart is failing".to_string(),
            ttl_seconds: None,
            idempotency_key: None,
        };
        let proposal = crate::proposal::build::build(
            &inner.state,
            &request,
            &proposer("holmes", crate::sesame::types::TokenKind::Agent),
            1_000,
            crate::proposal::build::as_declared,
        )
        .unwrap();
        assert!(matches!(
            proposal_outcome(inner.apply_request(&RaftRequest::ProposalCreate {
                proposal: Box::new(proposal),
                observed_at_unix_ms: 1_000,
            })),
            ProposalOutcome::Created { .. }
        ));
        match proposal_outcome(inner.apply_request(&approve_entry(1, 0, 2_000))) {
            ProposalOutcome::Applied { .. } => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(inner.state.apps[&web_app()].restarted_at, None);
    }

    /// The state machine computes the blast radius again from its own
    /// state when a proposal is approved. Placed on a node it didn't show,
    /// the proposal fails and nothing is written.
    #[test]
    fn approval_fails_when_the_blast_radius_grew() {
        use crate::proposal::{FailedReason, ProposalOutcome, ProposalState};
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(3),
        });
        let create = scale_proposal(&inner.state, 5, 1_000);
        inner.apply_request(&create);
        inner.state.scheduling.insert(
            web_app(),
            vec![crate::meat::types::Placement {
                node_id: crate::meat::types::NodeId::new("node-c"),
                resources: crate::meat::types::Resources::default(),
                ordinal: 0,
            }],
        );
        match proposal_outcome(inner.apply_request(&approve_entry(1, 0, 2_000))) {
            ProposalOutcome::Failed { proposal } => match &proposal.state {
                ProposalState::Failed {
                    why: FailedReason::BlastRadiusGrew { what },
                    ..
                } => assert!(what.contains("node-c"), "{what}"),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(
            inner.state.apps[&web_app()].replicas,
            crate::config::Replicas::Fixed(3)
        );
    }

    /// Approval and application are one entry: it writes `after` and
    /// records `Applied`, and a direct undo puts the `before` revision back.
    #[test]
    fn approve_applies_in_one_entry_and_undo_restores_the_before_revision() {
        use crate::proposal::ProposalOutcome;
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(3),
        });
        let before = crate::proposal::revision::current_revision(&inner.state, &web_app());
        let create = scale_proposal(&inner.state, 5, 1_000);
        assert!(matches!(
            proposal_outcome(inner.apply_request(&create)),
            ProposalOutcome::Created { .. }
        ));
        assert_eq!(
            inner.state.apps[&web_app()].replicas,
            crate::config::Replicas::Fixed(3)
        );
        match proposal_outcome(inner.apply_request(&approve_entry(1, 0, 2_000))) {
            ProposalOutcome::Applied { proposal } => {
                assert_eq!(proposal.state.name(), "applied");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            inner.state.apps[&web_app()].replicas,
            crate::config::Replicas::Fixed(5)
        );
        assert!(inner.state.agent_leases.leases.is_empty());
        // A retried approval finds the outcome; it never runs twice.
        assert!(matches!(
            proposal_outcome(inner.apply_request(&approve_entry(1, 0, 3_000))),
            ProposalOutcome::Refused { .. }
        ));
        match proposal_outcome(inner.apply_request(&RaftRequest::ProposalUndo {
            id: crate::proposal::ProposalId(1),
            by: proposer("alice", crate::sesame::types::TokenKind::Human),
            policy_generation: 0,
            observed_at_unix_ms: 4_000,
        })) {
            ProposalOutcome::Undone { .. } => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(
            crate::proposal::revision::current_revision(&inner.state, &web_app()),
            before
        );
    }

    /// A refusal the leader judged, a moved revision or a moved policy
    /// generation writes nothing.
    #[test]
    fn a_failed_or_fenced_approval_writes_nothing() {
        use crate::proposal::{FailedReason, ProposalOutcome};
        let mut inner = StateMachineInner::default();
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(3),
        });
        inner.apply_request(&scale_proposal(&inner.state, 5, 1_000));
        // The policies moved since the leader judged: nothing at all.
        inner.state.policy_generation = 1;
        assert!(matches!(
            inner.apply_request(&approve_entry(1, 0, 2_000)),
            Some(CouncilResponse::PolicyGenerationMoved { current: 1 })
        ));
        assert_eq!(
            inner
                .state
                .proposals
                .get(crate::proposal::ProposalId(1))
                .unwrap()
                .state
                .name(),
            "pending"
        );
        // A guardrail refusal the leader judged: Failed, nothing written.
        let mut guarded = approve_entry(1, 1, 2_000);
        if let RaftRequest::ProposalApply { refusal, .. } = &mut guarded {
            *refusal = Some(FailedReason::Guardrail {
                rule: "policy:never-at-peak".to_string(),
                message: "not now".to_string(),
            });
        }
        assert!(matches!(
            proposal_outcome(inner.apply_request(&guarded)),
            ProposalOutcome::Failed { .. }
        ));
        assert_eq!(
            inner.state.apps[&web_app()].replicas,
            crate::config::Replicas::Fixed(3)
        );

        // A person's write in between makes the next proposal stale.
        inner.apply_request(&scale_proposal(&inner.state, 6, 3_000));
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(4),
        });
        match proposal_outcome(inner.apply_request(&approve_entry(2, 1, 4_000))) {
            ProposalOutcome::Failed { proposal } => match &proposal.state {
                crate::proposal::ProposalState::Failed {
                    why: FailedReason::Stale { app, .. },
                    ..
                } => assert_eq!(*app, web_app()),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(
            inner.state.apps[&web_app()].replicas,
            crate::config::Replicas::Fixed(4)
        );
    }

    /// Two replicas applying the same proposal entries end in the same
    /// state, whatever their own clocks say, and a snapshot carries it.
    #[tokio::test]
    async fn proposals_replay_the_same_everywhere_and_survive_a_snapshot() {
        let mut seed = StateMachineInner::default();
        seed.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(3),
        });
        let create = scale_proposal(&seed.state, 5, 10_000);
        let entries = || {
            vec![
                normal_entry(
                    1,
                    1,
                    RaftRequest::AppSpec {
                        app_id: web_app(),
                        spec: shop_web(3),
                    },
                ),
                normal_entry(1, 2, create.clone()),
                normal_entry(1, 3, approve_entry(1, 0, 20_000)),
            ]
        };
        let mut first = CouncilStateMachine::new();
        let mut second = CouncilStateMachine::new();
        first.apply_fixture(entries()).await.unwrap();
        second.apply_fixture(entries()).await.unwrap();
        let held = first.desired_state().await;
        let other = second.desired_state().await;
        assert_eq!(held.proposals, other.proposals);
        assert_eq!(held.apps[&web_app()], other.apps[&web_app()]);
        match &held
            .proposals
            .get(crate::proposal::ProposalId(1))
            .unwrap()
            .state
        {
            crate::proposal::ProposalState::Applied { log_index, .. } => assert_eq!(*log_index, 3),
            other => panic!("{other:?}"),
        }

        let mut builder = first.get_snapshot_builder().await;
        let snapshot = builder.build_snapshot().await.unwrap();
        let mut restored = CouncilStateMachine::new();
        restored
            .install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .unwrap();
        assert_eq!(restored.desired_state().await.proposals, held.proposals);
    }

    /// A person's write fenced on the lease generation applies while it's
    /// current, waits while a take moved it, and isn't held up by a renewal.
    #[test]
    fn a_lease_fenced_write_applies_only_at_the_generation_it_was_checked_at() {
        use crate::proposal::lease::{DEFAULT_LEASE_TTL_MS, LeaseTarget};
        let mut inner = StateMachineInner::default();
        let web = AppId::new("web", "shop");
        let fenced = |generation| RaftRequest::LeaseFenced {
            lease_generation: generation,
            change: Box::new(RaftRequest::AppSpec {
                app_id: web.clone(),
                spec: web_spec("web:2"),
            }),
        };
        inner.apply_request(&take_lease("holmes", 1_000));
        assert_eq!(inner.state.agent_leases.generation, 1);
        assert!(matches!(
            inner.apply_request(&fenced(0)),
            Some(CouncilResponse::LeaseGenerationMoved { current: 1 })
        ));
        assert!(!inner.state.apps.contains_key(&web));
        // A renewal doesn't move the generation.
        inner.apply_request(&RaftRequest::LeaseRenew {
            target: LeaseTarget::app("shop", "web"),
            holder: lease_holder("holmes"),
            ttl_ms: DEFAULT_LEASE_TTL_MS,
            observed_at_unix_ms: 2_000,
        });
        assert!(inner.apply_request(&fenced(1)).is_none());
        assert_eq!(inner.state.apps[&web].image.as_deref(), Some("web:2"));
        // Only an app write may be fenced.
        assert!(matches!(
            inner.apply_request(&RaftRequest::LeaseFenced {
                lease_generation: 1,
                change: Box::new(RaftRequest::PolicyDelete { name: "x".into() }),
            }),
            Some(CouncilResponse::Refused { .. })
        ));
    }

    /// A stored-spec change fenced on the app's revision applies while the
    /// app is still at the revision it was built from, and changes nothing
    /// once another write moved it (#2872): writing the spec built from
    /// the old one back would undo that write.
    #[test]
    fn a_revision_fenced_write_applies_only_at_the_revision_it_was_built_from() {
        use crate::proposal::revision::current_revision;
        let mut inner = StateMachineInner::default();
        let web = AppId::new("web", "shop");
        let spec_write = |image: &str| RaftRequest::AppSpec {
            app_id: web.clone(),
            spec: web_spec(image),
        };
        let fenced = |revision: String, change: RaftRequest| RaftRequest::RevisionFenced {
            app_id: web.clone(),
            revision,
            change: Box::new(change),
        };
        inner.apply_request(&spec_write("web:1"));
        let read = current_revision(&inner.state, &web);
        // An apply lands between the read and the fenced write.
        inner.apply_request(&spec_write("web:2"));
        assert!(matches!(
            inner.apply_request(&fenced(read, spec_write("web:1"))),
            Some(CouncilResponse::RevisionMoved)
        ));
        assert_eq!(inner.state.apps[&web].image.as_deref(), Some("web:2"));
        // Built from the current revision, through the lease fence, it lands.
        let read = current_revision(&inner.state, &web);
        let through_lease = RaftRequest::LeaseFenced {
            lease_generation: 0,
            change: Box::new(spec_write("web:3")),
        };
        assert!(inner.apply_request(&fenced(read, through_lease)).is_none());
        assert_eq!(inner.state.apps[&web].image.as_deref(), Some("web:3"));
        // It carries only a spec write to its own app.
        let read = current_revision(&inner.state, &web);
        for change in [
            RaftRequest::AppDelete {
                app_id: web.clone(),
            },
            RaftRequest::AppSpec {
                app_id: AppId::new("api", "shop"),
                spec: web_spec("api:1"),
            },
        ] {
            assert!(matches!(
                inner.apply_request(&fenced(read.clone(), change)),
                Some(CouncilResponse::Refused { .. })
            ));
        }
        assert!(inner.state.apps.contains_key(&web));
        assert!(!inner.state.apps.contains_key(&AppId::new("api", "shop")));
    }

    /// A fixed state serialises to the same snapshot bytes, whatever the
    /// in-memory layout of `DesiredState` (#2435): sharing its collections
    /// behind `Arc` must not change the snapshot format.
    /// #3285: every recovery records itself, so its leader holds writer
    /// grants; the leader's note that it served the hold clears only that
    /// recovery's record, and an ordinary state carries none.
    #[test]
    fn a_recovery_is_held_until_its_leader_says_the_hold_is_served() {
        assert_eq!(DesiredState::default().recovered_council, None);
        let mut state = DesiredState::default();
        state.enter_recovery_epoch(4);
        let recovered = state.recovered_council.expect("a recovery is recorded");
        assert_eq!(recovered.recovery_epoch, 5);
        assert!(recovered.at_unix_ms > 0);

        let mut inner = StateMachineInner {
            state,
            ..StateMachineInner::default()
        };
        inner.apply_request(&RaftRequest::RecoveryGrantHoldServed { recovery_epoch: 4 });
        assert_eq!(inner.state.recovered_council, Some(recovered));
        inner.apply_request(&RaftRequest::RecoveryGrantHoldServed { recovery_epoch: 5 });
        assert_eq!(inner.state.recovered_council, None);
    }

    #[test]
    fn a_fixed_state_serialises_to_the_same_snapshot_bytes() {
        let mut inner = StateMachineInner::default();
        let app_id = AppId::new("web", "default");
        assert!(
            inner
                .apply_request(&RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec: web_spec("web:v1"),
                })
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::SchedulingDecisions {
                    expected_log_id: None,
                    decisions: vec![SchedulingDecision {
                        app_id,
                        placements: vec![Placement {
                            node_id: NodeId::new("home"),
                            resources: Resources::new(1000, 0, 0),
                            ordinal: 0,
                        }],
                    }],
                })
                .is_none()
        );
        inner.apply_request(&RaftRequest::ConfigSet {
            key: "colour".into(),
            value: "blue".into(),
        });
        inner.apply_request(&RaftRequest::ManifestCommit(test_manifest_commit()));
        assert!(
            inner
                .apply_request(&publication(
                    &inner.state,
                    0,
                    withdrawal_fixture_catalogue()
                ))
                .is_none()
        );
        insta::assert_snapshot!(
            String::from_utf8(serde_json::to_vec(&inner.state).unwrap()).unwrap()
        );
    }

    /// A state holding one committed image manifest, so a test can tell
    /// whether an entry that never writes the catalogue copied it.
    fn state_with_a_manifest() -> StateMachineInner {
        let mut inner = StateMachineInner::default();
        assert!(
            inner
                .apply_request(&RaftRequest::ManifestCommit(test_manifest_commit()))
                .is_none()
        );
        assert!(!inner.state.manifest_catalog.manifests.is_empty());
        inner
    }

    /// #2435: a placement pass is all or nothing, but it must not get
    /// there by copying the whole desired state. The image catalogue, which
    /// a pass never writes, is the same allocation afterwards.
    #[test]
    fn a_placement_pass_does_not_copy_state_it_does_not_touch() {
        let mut inner = state_with_a_manifest();
        let before = std::ptr::from_ref(&*inner.state.manifest_catalog);
        assert!(
            inner
                .apply_request(&RaftRequest::SchedulingDecisions {
                    expected_log_id: None,
                    decisions: vec![SchedulingDecision {
                        app_id: AppId::new("web", "default"),
                        placements: vec![Placement {
                            node_id: NodeId::new("home"),
                            resources: Resources::new(1000, 0, 0),
                            ordinal: 0,
                        }],
                    }],
                })
                .is_none()
        );
        assert_eq!(inner.state.scheduling.len(), 1);
        assert_eq!(std::ptr::from_ref(&*inner.state.manifest_catalog), before);
    }

    /// #2435: the other three staged entries, a deployment's begin and
    /// commit and an approved proposal, also leave what they don't write
    /// where it was.
    #[test]
    fn deployments_and_proposals_do_not_copy_state_they_do_not_touch() {
        use crate::meat::task_array_store::TaskArrayWrite;
        let mut inner = state_with_a_manifest();
        let before = std::ptr::from_ref(&*inner.state.manifest_catalog);
        let op = "0123456789abcdef0123456789abcdef".to_string();
        let config = crate::config::Config::parse(
            "[app.web]\nimage='web:v1'\n[job.once]\nruntime='process'\nexec='/bin/true'",
        )
        .unwrap();
        let begin = inner.apply_request(&RaftRequest::TaskArray(Box::new(
            TaskArrayWrite::DeployBegin {
                declared_images: Default::default(),
                operation_id: op.clone(),
                config: Box::new(config),
                now_epoch_secs: 10,
            },
        )));
        assert!(
            !matches!(begin, Some(CouncilResponse::Refused { .. })),
            "{begin:?}"
        );
        assert_eq!(std::ptr::from_ref(&*inner.state.manifest_catalog), before);
        let commit = inner.apply_request(&RaftRequest::JobApplyCommit {
            operation_id: op,
            now_epoch_secs: 11,
        });
        assert!(
            !matches!(commit, Some(CouncilResponse::Refused { .. })),
            "{commit:?}"
        );
        assert!(inner.state.apps.contains_key(&AppId::new("web", "default")));
        assert_eq!(std::ptr::from_ref(&*inner.state.manifest_catalog), before);

        inner.apply_request(&RaftRequest::AppSpec {
            app_id: web_app(),
            spec: shop_web(3),
        });
        let create = scale_proposal(&inner.state, 5, 1_000);
        proposal_outcome(inner.apply_request(&create));
        match proposal_outcome(inner.apply_request(&approve_entry(1, 0, 2_000))) {
            crate::proposal::ProposalOutcome::Applied { .. } => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(std::ptr::from_ref(&*inner.state.manifest_catalog), before);
    }

    // --- Cold moves (#657) -------------------------------------------------

    fn placed_web(inner: &mut StateMachineInner, spec: Box<AppSpec>, nodes: &[&str]) -> AppId {
        let app_id = AppId::new("web", "default");
        assert!(
            inner
                .apply_request(&RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec,
                })
                .is_none()
        );
        let placements = nodes
            .iter()
            .enumerate()
            .map(|(ordinal, node)| Placement {
                node_id: NodeId::new(*node),
                resources: Resources::new(100, 0, 0),
                ordinal: ordinal as u32,
            })
            .collect();
        assert!(
            inner
                .apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: app_id.clone(),
                    placements,
                }))
                .is_none()
        );
        app_id
    }

    fn move_request(app_id: &AppId, ordinal: u32, source: &str, target: &str) -> RaftRequest {
        RaftRequest::Move(Box::new(crate::moves::MoveChange::Request {
            replica: crate::moves::Replica {
                app: app_id.clone(),
                ordinal,
            },
            source: NodeId::new(source),
            target: NodeId::new(target),
            mode: crate::moves::MoveMode::Cold,
            requested_by: "alice".into(),
            cause: crate::moves::MoveCause::Operator,
            transport: crate::moves::VolumeTransport::NodeCertificates,
            at_unix_ms: 1,
            council_id: "c1".into(),
            restore: None,
        }))
    }

    fn move_advance(id: u64, epoch: u64, to: crate::moves::MovePhase) -> RaftRequest {
        RaftRequest::Move(Box::new(crate::moves::MoveChange::Advance {
            id: crate::moves::MoveId(id),
            epoch,
            to,
            at_unix_ms: 2,
        }))
    }

    fn refusal(response: Option<CouncilResponse>) -> String {
        match response {
            Some(CouncilResponse::Refused { reason }) => reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn node_of(inner: &StateMachineInner, app_id: &AppId, ordinal: u32) -> String {
        inner.state.scheduling[app_id]
            .iter()
            .find(|placement| placement.ordinal == ordinal)
            .map(|placement| placement.node_id.0.clone())
            .unwrap()
    }

    /// The standby-protected `db`, its replica on `home`.
    fn standby_db(inner: &mut StateMachineInner, home: &str, standby: bool) -> AppId {
        let db = AppId::new("db", "default");
        let text = if standby {
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n"
        } else {
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n"
        };
        let spec: AppSpec = toml::from_str(text).unwrap();
        assert!(
            inner
                .apply_request(&RaftRequest::AppSpec {
                    app_id: db.clone(),
                    spec: Box::new(spec),
                })
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: db.clone(),
                    placements: vec![Placement {
                        node_id: NodeId::new(home),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }))
                .is_none()
        );
        db
    }

    fn standby_assign(app: &AppId, home: &str, node: &str) -> RaftRequest {
        RaftRequest::Standby(Box::new(crate::standby::StandbyChange::Assign {
            app: app.clone(),
            home: NodeId::new(home),
            ordinal: 0,
            epoch: 0,
            node: NodeId::new(node),
            fits: true,
            base: None,
            reason: None,
            at_unix_ms: 1,
        }))
    }

    fn standby_cut(app: &AppId, generation: u64, node: &str, sequence: u64) -> RaftRequest {
        RaftRequest::Standby(Box::new(crate::standby::StandbyChange::Cut {
            app: app.clone(),
            generation,
            node: NodeId::new(node),
            cut: crate::standby::StandbyCut {
                name: format!("g{generation}-{sequence}"),
                sequence,
                taken_at_unix_ms: 10,
                recorded_at_unix_ms: 0,
                epoch: 0,
                bytes: 1,
                volume_ids: Default::default(),
            },
            at_unix_ms: 20,
        }))
    }

    /// `app`'s only replica placed on `node`.
    fn place_db(inner: &mut StateMachineInner, app: &AppId, node: &str) {
        inner.apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: app.clone(),
            placements: vec![Placement {
                node_id: NodeId::new(node),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        }));
    }

    /// What a leader with `b`, `c` and `d` ready would do next for `app`'s
    /// standby.
    fn next_standby(
        state: &DesiredState,
        app: &AppId,
        restored: bool,
    ) -> Option<crate::standby::StandbyChange> {
        next_standby_among(state, app, restored, &["b", "c", "d"])
    }

    /// [`next_standby`], with only the `ready` nodes.
    fn next_standby_among(
        state: &DesiredState,
        app: &AppId,
        restored: bool,
        ready: &[&str],
    ) -> Option<crate::standby::StandbyChange> {
        use crate::standby::place;
        let mut view = place::ClusterView::default();
        for name in ready.iter().copied() {
            view.candidates.insert(
                NodeId::new(name),
                place::Candidate {
                    node: NodeId::new(name),
                    labels: crate::meat::NodeLabels::Heard(Default::default()),
                    ready: true,
                    snapshots: Some(true),
                    cordoned: false,
                    fits: true,
                },
            );
        }
        let (home, epoch) = crate::standby::node::placed(state, app).unwrap();
        place::next(
            place::AppView {
                app,
                spec: state.apps.get(app),
                home: Some((&home, 0, epoch)),
                record: state.standbys.get(app),
                restored,
            },
            &view,
            1,
        )
    }

    /// The received cut `g1-1` of `default/db`, on disk as a standby keeps
    /// it.
    fn received_cut(volumes: &std::path::Path) -> std::path::PathBuf {
        let app_dir = volumes.join(".standby/default/db");
        std::fs::create_dir_all(app_dir.join("data/g1-1")).unwrap();
        let receipt = crate::standby::copy::HeldReceipt {
            schema: 1,
            name: "g1-1".into(),
            generation: 1,
            sequence: 1,
            taken_at_unix_ms: 10,
            epoch: 0,
            home: "a".into(),
            volumes: vec![],
        };
        let path = app_dir.join("g1-1.receipt.json");
        std::fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        path
    }

    /// What `b`'s Bun does with the cuts it received, from its start until
    /// well past the grace: the pruning of every pass, and the sweep of
    /// apps it has no order for.
    fn b_sweeps(state: &DesiredState, volumes: &std::path::Path) {
        use crate::standby::{copy::HeldCuts, node, worker};
        let b = NodeId::new("b");
        let (orders, standing) = (node::node_view(state, &b), node::standing(state, &b));
        worker::prune_now("b", &orders, volumes, &Default::default());
        let cuts = HeldCuts::new(volumes);
        let mut since = Default::default();
        let start = std::time::Instant::now();
        for minutes in [0, 9, 11] {
            let found: Vec<worker::SideApp> = cuts
                .apps()
                .unwrap()
                .into_iter()
                .map(|app| (worker::Side::Held, app))
                .collect();
            let keeps = |side, app: &_| worker::keeps(side, "b", app, &orders, &standing);
            let now = start + std::time::Duration::from_secs(minutes * 60);
            for (_, (namespace, app)) in worker::orphans_due(&found, keeps, &mut since, now) {
                cuts.forget(&namespace, &app).unwrap();
            }
        }
    }

    /// #3453: an app started afresh after its home was written off keeps
    /// the old volume's last copy through a cancelled move, a finished one,
    /// a council restored from a snapshot and a restarted Bun, wherever it
    /// started, the copy's own node included. Dropping `[standby]` ends it.
    #[test]
    fn a_fresh_start_keeps_the_old_copy_through_moves_and_restarts() {
        use crate::moves::{MoveChange, MoveId, MovePhase::*};
        for new_home in ["b", "c"] {
            let volumes = tempfile::tempdir().unwrap();
            let receipt = received_cut(volumes.path());
            let mut inner = StateMachineInner::default();
            let db = standby_db(&mut inner, "a", true);
            inner.apply_request(&standby_assign(&db, "a", "b"));
            assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
            assert!(matches!(
                inner.apply_request(&RaftRequest::DecommissionNode {
                    node_id: "a".into(),
                    retired_by: "operator".into(),
                    reason: "gone".into(),
                    retired_at_unix_ms: 20,
                    membership_log_id: None,
                }),
                Some(CouncilResponse::NodeDecommissioned { .. })
            ));
            place_db(&mut inner, &db, new_home);
            let holds = |state: &DesiredState, when: &str| {
                let when = format!("{when}, started on {new_home}");
                assert_eq!(next_standby(state, &db, false), None, "{when}");
                assert_eq!(next_standby(state, &db, true), None, "{when}");
                let record = state.standbys.get(&db).unwrap();
                assert_eq!(record.new_volume_on, Some(NodeId::new(new_home)), "{when}");
                assert_eq!(record.generation, 1, "{when}");
                b_sweeps(state, volumes.path());
                assert!(receipt.exists(), "b deleted the copy {when}");
                assert!(matches!(
                    crate::standby::failover::manual(state, &db, None),
                    Err(crate::standby::failover::FailoverRefusal::StartedAfresh { .. })
                ));
            };
            holds(&inner.state, "at first");

            assert!(
                inner
                    .apply_request(&move_request(&db, 0, new_home, "d"))
                    .is_none()
            );
            inner.apply_request(&RaftRequest::Move(Box::new(MoveChange::Cancel {
                id: MoveId(1),
                reason: "operator".into(),
                at_unix_ms: 3,
            })));
            holds(&inner.state, "after a cancelled move");

            assert!(
                inner
                    .apply_request(&move_request(&db, 0, new_home, "d"))
                    .is_none()
            );
            for phase in [
                Prepared,
                SourceFenced,
                StateReady,
                ActivationAuthorised,
                Active,
                SourceIndependent,
                Completed,
            ] {
                assert!(inner.apply_request(&move_advance(2, 1, phase)).is_none());
            }
            assert_eq!(node_of(&inner, &db, 0), "d");
            holds(&inner.state, "after a finished move");

            let snapshot = serde_json::to_vec(&inner.state).unwrap();
            let mut restored: DesiredState = serde_json::from_slice(&snapshot).unwrap();
            restored.enter_recovery_epoch(7);
            holds(&restored, "after a council recovery");

            // A stop and a start place it again at the same epoch.
            inner.apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                app_id: db.clone(),
                placements: vec![],
            }));
            b_sweeps(&inner.state, volumes.path());
            place_db(&mut inner, &db, "d");
            holds(&inner.state, "after a stop");

            standby_db(&mut inner, "d", false);
            assert!(inner.state.standbys.get(&db).is_none());
            b_sweeps(&inner.state, volumes.path());
            assert!(!receipt.exists(), "released with [standby]");
            standby_db(&mut inner, "d", true);
            assert!(matches!(
                next_standby(&inner.state, &db, false),
                Some(crate::standby::StandbyChange::Assign { .. })
            ));
        }
    }

    /// Review of #3453: a move that was under way when the home's placement
    /// went is cancelled after it, which hands the replica a later epoch
    /// while it's placed nowhere. The volume went nowhere, so the app's next
    /// start elsewhere is still a fresh one, and the copy stays held.
    #[test]
    fn a_home_retired_during_a_move_leaves_the_old_copy_held() {
        start_afresh_after_an_unplaced_cancel(false, false);
    }

    /// #3473: the same once the council has forgotten the cancelled move,
    /// under as many later ones as it keeps. It can't tell what became of
    /// the volume then, so it keeps the copy.
    #[test]
    fn a_forgotten_cancelled_move_leaves_the_old_copy_held() {
        start_afresh_after_an_unplaced_cancel(false, true);
        start_afresh_after_an_unplaced_cancel(true, true);
    }

    /// As many moves of another app, begun and ended, as the council keeps:
    /// it has forgotten every move that ended before them.
    fn forget_earlier_moves(inner: &mut StateMachineInner) {
        let web = placed_web(inner, web_spec("web:v1"), &["x"]);
        for _ in 0..crate::moves::types::FINISHED_MOVES_KEPT {
            assert!(
                inner
                    .apply_request(&move_request(&web, 0, "x", "d"))
                    .is_none()
            );
            let id = *inner.state.moves.records.keys().last().unwrap();
            inner.apply_request(&RaftRequest::Move(Box::new(
                crate::moves::MoveChange::Cancel {
                    id,
                    reason: "operator".into(),
                    at_unix_ms: 3,
                },
            )));
        }
    }

    /// The same when the app was stopped during the move, and its home
    /// retired after.
    #[test]
    fn a_stop_during_a_move_leaves_the_old_copy_held() {
        start_afresh_after_an_unplaced_cancel(true, false);
    }

    fn start_afresh_after_an_unplaced_cancel(stopped: bool, forgotten: bool) {
        use crate::moves::{MoveChange, MoveId, MovePhase::*};
        let volumes = tempfile::tempdir().unwrap();
        let receipt = received_cut(volumes.path());
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        inner.apply_request(&standby_assign(&db, "a", "b"));
        assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
        // To the node the app later starts on, empty: the cancelled move
        // carried nothing there either.
        assert!(
            inner
                .apply_request(&move_request(&db, 0, "a", "c"))
                .is_none()
        );
        for phase in [Prepared, SourceFenced] {
            assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
        }
        let cancel = RaftRequest::Move(Box::new(MoveChange::Cancel {
            id: MoveId(1),
            reason: "no longer placed on a".into(),
            at_unix_ms: 3,
        }));
        let retire = RaftRequest::DecommissionNode {
            node_id: "a".into(),
            retired_by: "operator".into(),
            reason: "gone".into(),
            retired_at_unix_ms: 20,
            membership_log_id: None,
        };
        if stopped {
            inner.apply_request(&RaftRequest::AppStop { app_id: db.clone() });
            inner.apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                app_id: db.clone(),
                placements: vec![],
            }));
            assert!(inner.apply_request(&cancel).is_none());
        }
        assert!(matches!(
            inner.apply_request(&retire),
            Some(CouncilResponse::NodeDecommissioned { .. })
        ));
        if !stopped {
            assert!(inner.apply_request(&cancel).is_none());
        }
        if forgotten {
            forget_earlier_moves(&mut inner);
            assert!(!inner.state.moves.records.contains_key(&MoveId(1)));
        }
        if stopped {
            standby_db(&mut inner, "c", true);
        } else {
            place_db(&mut inner, &db, "c");
        }
        assert_eq!(
            crate::standby::node::placed(&inner.state, &db),
            Some((NodeId::new("c"), 1))
        );
        let when = format!("stopped: {stopped}, forgotten: {forgotten}");
        assert_eq!(next_standby(&inner.state, &db, false), None, "{when}");
        let record = inner.state.standbys.get(&db).unwrap();
        assert_eq!(record.new_volume_on, Some(NodeId::new("c")), "{when}");
        b_sweeps(&inner.state, volumes.path());
        assert!(receipt.exists(), "b deleted the copy, {when}");
    }

    /// An activated move carries the volume, so it never holds the record,
    /// not even after one that was cancelled.
    #[test]
    fn an_activated_move_is_no_fresh_start() {
        use crate::moves::{MoveChange, MoveId, MovePhase::*};
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        inner.apply_request(&standby_assign(&db, "a", "b"));
        assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
        let to_d = move_request(&db, 0, "a", "d");
        assert!(inner.apply_request(&to_d).is_none());
        inner.apply_request(&RaftRequest::Move(Box::new(MoveChange::Cancel {
            id: MoveId(1),
            reason: "operator".into(),
            at_unix_ms: 3,
        })));
        assert!(inner.apply_request(&to_d).is_none());
        for phase in [Prepared, SourceFenced, StateReady, ActivationAuthorised] {
            assert!(inner.apply_request(&move_advance(2, 1, phase)).is_none());
        }
        assert_eq!(node_of(&inner, &db, 0), "d");
        assert!(!inner.state.standbys.get(&db).unwrap().held_back());
        assert!(next_standby(&inner.state, &db, false).is_some());
    }

    /// #3473: a move's record isn't needed for long. The leader's next
    /// standby pass writes the app's new home into the standby record, even
    /// when no node can take the standby, so a later write of the same
    /// placement is no fresh start once the move is forgotten.
    #[test]
    fn a_moved_app_isnt_held_once_its_move_is_forgotten() {
        use crate::moves::{MoveId, MovePhase::*};
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        inner.apply_request(&standby_assign(&db, "a", "b"));
        assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
        assert!(
            inner
                .apply_request(&move_request(&db, 0, "a", "b"))
                .is_none()
        );
        for phase in [
            Prepared,
            SourceFenced,
            StateReady,
            ActivationAuthorised,
            Active,
            SourceIndependent,
            Completed,
        ] {
            assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
        }
        // Only b is ready, and the app runs there.
        let lost = next_standby_among(&inner.state, &db, false, &["b"]).unwrap();
        assert!(
            matches!(lost, crate::standby::StandbyChange::Lose { .. }),
            "{lost:?}"
        );
        assert!(
            inner
                .apply_request(&RaftRequest::Standby(Box::new(lost)))
                .is_none()
        );
        forget_earlier_moves(&mut inner);
        assert!(!inner.state.moves.records.contains_key(&MoveId(1)));
        place_db(&mut inner, &db, "b");
        let record = inner.state.standbys.get(&db).unwrap();
        assert_eq!((&record.home, record.epoch), (&NodeId::new("b"), 1));
        assert!(!record.held_back());
    }

    /// A move from before the standby copied the app's present volume says
    /// nothing about a later fresh start, back on the node it went to either:
    /// the copy is held.
    #[test]
    fn an_earlier_move_doesnt_hide_a_later_fresh_start() {
        use crate::moves::MovePhase::*;
        for (copied_on, starts_on) in [("d", "c"), ("c", "d")] {
            let mut inner = StateMachineInner::default();
            let db = standby_db(&mut inner, "a", true);
            assert!(
                inner
                    .apply_request(&move_request(&db, 0, "a", "d"))
                    .is_none()
            );
            for phase in [
                Prepared,
                SourceFenced,
                StateReady,
                ActivationAuthorised,
                Active,
                SourceIndependent,
                Completed,
            ] {
                assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
            }
            place_db(&mut inner, &db, copied_on);
            let assign = next_standby_among(&inner.state, &db, false, &["b", copied_on]).unwrap();
            assert!(
                inner
                    .apply_request(&RaftRequest::Standby(Box::new(assign)))
                    .is_none()
            );
            let record = inner.state.standbys.get(&db).unwrap();
            assert_eq!((&record.home, record.epoch), (&NodeId::new(copied_on), 1));
            let mut cut = standby_cut(&db, record.generation, "b", 1);
            if let RaftRequest::Standby(change) = &mut cut
                && let crate::standby::StandbyChange::Cut { cut, .. } = change.as_mut()
            {
                cut.epoch = 1;
            }
            assert!(inner.apply_request(&cut).is_none());
            place_db(&mut inner, &db, starts_on);
            let record = inner.state.standbys.get(&db).unwrap();
            assert_eq!(record.new_volume_on, Some(NodeId::new(starts_on)));
        }
    }

    /// #3473, a known choice: an app restored onto another node while it's
    /// stopped keeps its old standby record, since no pass reads the home of
    /// an app that isn't placed. If the council has forgotten the restore by
    /// the time the app starts, it can't tell that start from a fresh one,
    /// and holds the old copy: the app has no standby until its operator
    /// drops `[standby]`. The other way round it might delete the last copy.
    #[test]
    fn a_stopped_apps_forgotten_restore_is_held_to_be_safe() {
        use crate::moves::{MoveId, MovePhase::*};
        for forgotten in [false, true] {
            let mut inner = StateMachineInner::default();
            let db = standby_db(&mut inner, "a", true);
            inner.apply_request(&standby_assign(&db, "a", "b"));
            assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
            inner.apply_request(&RaftRequest::AppStop { app_id: db.clone() });
            inner.apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                app_id: db.clone(),
                placements: vec![],
            }));
            assert!(
                inner
                    .apply_request(&restore_request(&db, "a", "c", &["/data"]))
                    .is_none()
            );
            for phase in [
                Prepared,
                SourceFenced,
                StateReady,
                ActivationAuthorised,
                Active,
                SourceIndependent,
                Completed,
            ] {
                let said = inner.apply_request(&move_advance(1, 0, phase));
                assert!(said.is_none(), "{phase}: {said:?}");
            }
            if forgotten {
                forget_earlier_moves(&mut inner);
                assert!(!inner.state.moves.records.contains_key(&MoveId(1)));
            }
            standby_db(&mut inner, "c", true);
            assert_eq!(node_of(&inner, &db, 0), "c");
            assert_eq!(
                inner.state.standbys.get(&db).unwrap().held_back(),
                forgotten
            );
        }
    }

    /// Review of #3473: a move says the volume was carried only to the node
    /// it was carried to. A stopped app is restored onto c, c is written off,
    /// and the app starts on d with an empty volume: b's copy is held. So it
    /// is when an earlier restore went to d, since the last one left it.
    #[test]
    fn a_start_off_the_node_a_restore_went_to_keeps_the_old_copy() {
        use crate::moves::MovePhase::*;
        for targets in [&["c"][..], &["d", "c"][..]] {
            let mut inner = StateMachineInner::default();
            let db = standby_db(&mut inner, "a", true);
            inner.apply_request(&standby_assign(&db, "a", "b"));
            assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
            inner.apply_request(&RaftRequest::AppStop { app_id: db.clone() });
            inner.apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                app_id: db.clone(),
                placements: vec![],
            }));
            let mut from = "a";
            for (index, to) in targets.iter().copied().enumerate() {
                let said = inner.apply_request(&restore_request(&db, from, to, &["/data"]));
                assert!(said.is_none(), "{from} to {to}: {said:?}");
                let epoch = index as u64;
                for phase in [
                    Prepared,
                    SourceFenced,
                    StateReady,
                    ActivationAuthorised,
                    Active,
                    SourceIndependent,
                    Completed,
                ] {
                    let said = inner.apply_request(&move_advance(epoch + 1, epoch, phase));
                    assert!(said.is_none(), "{from} to {to}, {phase}: {said:?}");
                }
                from = to;
            }
            assert!(matches!(
                inner.apply_request(&RaftRequest::DecommissionNode {
                    node_id: "c".into(),
                    retired_by: "operator".into(),
                    reason: "gone".into(),
                    retired_at_unix_ms: 20,
                    membership_log_id: None,
                }),
                Some(CouncilResponse::NodeDecommissioned { .. })
            ));
            standby_db(&mut inner, "d", true);
            assert_eq!(
                crate::standby::node::placed(&inner.state, &db),
                Some((NodeId::new("d"), targets.len() as u64))
            );
            let record = inner.state.standbys.get(&db).unwrap();
            assert_eq!(
                record.new_volume_on,
                Some(NodeId::new("d")),
                "restored onto {targets:?}"
            );
            assert_eq!(next_standby(&inner.state, &db, false), None);
        }
    }

    /// The other side: an app moved twice before the leader rewrites its
    /// standby record runs where the last move carried its volume.
    #[test]
    fn an_app_moved_twice_before_a_standby_pass_isnt_held() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        inner.apply_request(&standby_assign(&db, "a", "b"));
        assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
        for (epoch, from, to) in [(0, "a", "c"), (1, "c", "d")] {
            let said = inner.apply_request(&move_request(&db, 0, from, to));
            assert!(said.is_none(), "{said:?}");
            for phase in [
                Prepared,
                SourceFenced,
                StateReady,
                ActivationAuthorised,
                Active,
                SourceIndependent,
                Completed,
            ] {
                let said = inner.apply_request(&move_advance(epoch + 1, epoch, phase));
                assert!(said.is_none(), "{from} to {to}, {phase}: {said:?}");
            }
            place_db(&mut inner, &db, to);
            let record = inner.state.standbys.get(&db).unwrap();
            assert_eq!((&record.home, record.epoch), (&NodeId::new("a"), 0));
            assert!(!record.held_back(), "on {to}");
        }
    }

    /// Review of #3453: the hold starts only when the app is placed again.
    /// Until then, with its home retired, the standby's copy is the last
    /// one all the same, so retiring that node too names the app.
    #[test]
    fn decommissioning_the_copys_node_names_an_app_still_waiting_for_a_node() {
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        inner.apply_request(&standby_assign(&db, "a", "b"));
        assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
        for (node, lost) in [("a", vec![]), ("b", vec![db.clone()])] {
            let response = inner.apply_request(&RaftRequest::DecommissionNode {
                node_id: node.into(),
                retired_by: "operator".into(),
                reason: "gone".into(),
                retired_at_unix_ms: 20,
                membership_log_id: None,
            });
            let Some(CouncilResponse::NodeDecommissioned { retirement }) = response else {
                panic!("{response:?}");
            };
            assert_eq!(retirement.held_copies_lost, lost, "retiring {node}");
        }
    }

    /// #3453: retiring the node that holds an old volume's last copy takes
    /// the copy with it, and the answer, asked again too, names the app. A
    /// standby's ordinary copy isn't the last of anything, so it's not
    /// named.
    #[test]
    fn decommissioning_the_copys_node_names_the_app_that_lost_it() {
        for held in [false, true] {
            let mut inner = StateMachineInner::default();
            let db = standby_db(&mut inner, "a", true);
            inner.apply_request(&standby_assign(&db, "a", "b"));
            assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
            if held {
                place_db(&mut inner, &db, "c");
            }
            let retire = |node: &str| RaftRequest::DecommissionNode {
                node_id: node.into(),
                retired_by: "operator".into(),
                reason: "gone".into(),
                retired_at_unix_ms: 20,
                membership_log_id: None,
            };
            let lost = |response| match response {
                Some(CouncilResponse::NodeDecommissioned { retirement }) => {
                    retirement.held_copies_lost
                }
                other => panic!("{other:?}"),
            };
            assert!(lost(inner.apply_request(&retire("d"))).is_empty());
            let expected = if held { vec![db.clone()] } else { vec![] };
            for _ in 0..2 {
                assert_eq!(lost(inner.apply_request(&retire("b"))), expected);
            }
            // The hold is the operator's to end, lost copy or not.
            assert_eq!(inner.state.standbys.get(&db).unwrap().held_back(), held);
        }
    }

    /// #3453: placed back on the node the copy was taken from, by the
    /// scheduler or by a move, the app may still run on another volume than
    /// the copied one (a wiped disk), so the copy stays held.
    #[test]
    fn an_app_back_on_its_old_home_keeps_the_old_copy() {
        use crate::moves::MovePhase::*;
        for by_move in [false, true] {
            let mut inner = StateMachineInner::default();
            let db = standby_db(&mut inner, "a", true);
            inner.apply_request(&standby_assign(&db, "a", "b"));
            assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
            // Its labels stopped matching a, and then matched again.
            place_db(&mut inner, &db, "c");
            if by_move {
                assert!(
                    inner
                        .apply_request(&move_request(&db, 0, "c", "a"))
                        .is_none()
                );
                for phase in [Prepared, SourceFenced, StateReady, ActivationAuthorised] {
                    assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
                }
            } else {
                place_db(&mut inner, &db, "a");
            }
            assert_eq!(node_of(&inner, &db, 0), "a");
            assert_eq!(next_standby(&inner.state, &db, false), None);
            assert!(
                refusal(inner.apply_request(&standby_cut(&db, 1, "b", 2)))
                    .contains("was started afresh on c")
            );
            let refused = crate::standby::failover::manual(&inner.state, &db, None).unwrap_err();
            assert!(
                refused.to_string().contains("was started afresh on c"),
                "{refused}"
            );
        }
    }

    /// Re-check of #3292, item 3: a failover's order outlives it, and its
    /// new home makes the cut live on every pass it hears of it. Deleting
    /// the app forgets its moves, failover included, so a new app of the
    /// same name on that node is never given the old app's copy; the
    /// replica's epochs stay, so they're never used again.
    #[test]
    fn deleting_an_app_forgets_its_failover_and_keeps_its_epochs() {
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        assert!(
            inner
                .apply_request(&standby_assign(&db, "a", "b"))
                .is_none()
        );
        assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
        let failover = crate::standby::failover::FailoverChange {
            app: db.clone(),
            ordinal: 0,
            from: NodeId::new("a"),
            epoch: 0,
            to: NodeId::new("b"),
            generation: 1,
            cut: "g1-1".into(),
            automatic: false,
            requested_by: "alice".into(),
            home_dead_for_ms: None,
            home_heard_unix_ms: Some(15),
            at_unix_ms: 30,
        };
        assert!(
            inner
                .apply_request(&RaftRequest::Failover(Box::new(failover)))
                .is_none()
        );
        let (_, orders) = crate::moves::node_view(&inner.state, &NodeId::new("b"));
        assert_eq!(orders.incoming.len(), 1);
        assert!(
            inner
                .apply_request(&RaftRequest::AppDelete { app_id: db.clone() })
                .is_none()
        );
        let replica = crate::moves::Replica {
            app: db.clone(),
            ordinal: 0,
        };
        assert!(inner.state.moves.latest_for(&replica).is_none());
        assert_eq!(inner.state.moves.epoch(&replica), 1);
        // Re-created on the failover's target: no order to make it live.
        let again = standby_db(&mut inner, "b", true);
        assert_eq!(again, db);
        let (_, orders) = crate::moves::node_view(&inner.state, &NodeId::new("b"));
        assert!(orders.incoming.is_empty(), "{orders:?}");
        assert!(orders.outgoing.is_empty(), "{orders:?}");
    }

    /// One scheduling pass over `state`, with `alive` nodes carrying the
    /// labels given as `disk=<value>`.
    fn pass_with_disks(
        state: &DesiredState,
        alive: &[(&str, &str)],
    ) -> Vec<crate::meat::types::SchedulingDecision> {
        let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
        for (name, disk) in alive {
            cache.set_node(crate::meat::cluster_state::SchedulerNodeState {
                node_id: NodeId::new(*name),
                allocatable: Resources::new(4000, 8 << 30, 0),
                allocated: Resources::default(),
                labels: std::collections::BTreeMap::from([("disk".to_string(), disk.to_string())])
                    .into(),
                ready: true,
                cordoned: false,
                // Every node could run a standby-protected app.
                capabilities: crate::meat::cluster_state::NodeCapabilities {
                    volume_snapshots: true,
                    writer_lease: true,
                    ..crate::meat::cluster_state::NodeCapabilities::container_runtime()
                },
                app_replicas: Default::default(),
                uptime_secs: 86400,
                cached_images: Default::default(),
            });
        }
        let members = crate::cluster::orchestrate::PassMembers {
            alive: alive.iter().map(|(name, _)| NodeId::new(*name)).collect(),
            ..Default::default()
        };
        let mut quotas = crate::meat::quota::QuotaLedger::default();
        crate::cluster::orchestrate::plan_pass(&mut cache, state, &members, &mut quotas, false)
            .decisions
    }

    /// The nodes `app` is placed on once a pass over `state` is committed. A
    /// pass may commit the same node again, to record new resources.
    fn nodes_after_pass(state: &DesiredState, app: &AppId, alive: &[(&str, &str)]) -> Vec<String> {
        let decided = pass_with_disks(state, alive)
            .into_iter()
            .find(|decision| &decision.app_id == app)
            .map(|decision| decision.placements);
        decided
            .unwrap_or_else(|| state.scheduling[app].clone())
            .into_iter()
            .map(|placement| placement.node_id.0)
            .collect()
    }

    /// #3457: labels never decide where a volume is, and a failover still
    /// does. The dead home's app goes to its standby, and stays there though
    /// that node has lost the label the app requires and another has it.
    #[test]
    fn a_failover_moves_a_volume_app_and_labels_dont_move_it_on() {
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        let mut spec = inner.state.apps[&db].clone();
        spec.placement = Some(toml::from_str("required = ['disk=ssd']").unwrap());
        inner.state.apps.insert(db.clone(), spec);
        inner.apply_request(&standby_assign(&db, "a", "b"));
        inner.apply_request(&standby_cut(&db, 1, "b", 1));
        let survivors = [("b", "hdd"), ("c", "ssd")];
        // `a` is dead: nothing but a failover moves the app off it.
        assert_eq!(nodes_after_pass(&inner.state, &db, &survivors), ["a"]);

        let failover = crate::standby::failover::FailoverChange {
            app: db.clone(),
            ordinal: 0,
            from: NodeId::new("a"),
            epoch: 0,
            to: NodeId::new("b"),
            generation: 1,
            cut: "g1-1".into(),
            automatic: false,
            requested_by: "alice".into(),
            home_dead_for_ms: None,
            home_heard_unix_ms: Some(15),
            at_unix_ms: 30,
        };
        let refused = inner.apply_request(&RaftRequest::Failover(Box::new(failover)));
        assert!(refused.is_none(), "{refused:?}");
        assert_eq!(inner.state.scheduling[&db][0].node_id, NodeId::new("b"));
        // The failover's move ends, so it no longer holds the replica.
        inner.state.moves.records.clear();

        assert_eq!(nodes_after_pass(&inner.state, &db, &survivors), ["b"]);
    }

    /// The manual's way back to a volume left on another node (#3457): the
    /// app's home is where it last ran, so a label naming the other node
    /// makes a stopped app wait. Deleted and applied again it has no home,
    /// and goes where its labels say, onto the volume that's there.
    #[test]
    fn a_deleted_volume_app_applied_again_goes_where_its_labels_say() {
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        let mut spec = inner.state.apps[&db].clone();
        spec.standby = None;
        spec.placement = Some(toml::from_str("required = ['disk=ssd']").unwrap());
        let apply = RaftRequest::AppSpec {
            app_id: db.clone(),
            spec: Box::new(spec),
        };
        let nodes = [("a", "hdd"), ("c", "ssd")];
        inner.apply_request(&RaftRequest::SchedulingDecision(
            crate::meat::types::SchedulingDecision {
                app_id: db.clone(),
                placements: Vec::new(),
            },
        ));
        inner.apply_request(&apply);
        let waiting = pass_with_disks(&inner.state, &nodes);
        assert!(waiting.is_empty(), "{waiting:?}");

        inner.apply_request(&RaftRequest::AppDelete { app_id: db });
        inner.apply_request(&apply);
        let decisions = pass_with_disks(&inner.state, &nodes);
        assert_eq!(decisions.len(), 1, "{decisions:?}");
        assert_eq!(decisions[0].placements[0].node_id, NodeId::new("c"));
    }

    /// #2114: the council admits a standby only for an app whose spec has
    /// one, placed where the change says, and every replica that applies
    /// the same log stores the same record.
    #[test]
    fn a_standby_is_assigned_only_to_an_app_that_declares_one() {
        let log = |inner: &mut StateMachineInner| {
            let plain = placed_web(inner, web_spec("web:v1"), &["a"]);
            assert!(
                refusal(inner.apply_request(&standby_assign(&plain, "a", "b")))
                    .contains("has no [standby]")
            );
            let db = standby_db(inner, "a", true);
            assert!(refusal(inner.apply_request(&standby_assign(&db, "c", "b"))).contains("not c"));
            assert!(
                inner
                    .apply_request(&standby_assign(&db, "a", "b"))
                    .is_none()
            );
            assert!(inner.apply_request(&standby_cut(&db, 1, "b", 1)).is_none());
            db
        };
        let mut first = StateMachineInner::default();
        let mut second = StateMachineInner::default();
        let db = log(&mut first);
        log(&mut second);
        let record = first.state.standbys.get(&db).unwrap();
        assert_eq!(record.node, Some(NodeId::new("b")));
        assert_eq!(record.generation, 1);
        assert_eq!(first.state.standbys, second.state.standbys);
        let json = serde_json::to_string(&first.state).unwrap();
        let back: crate::council::types::DesiredState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.standbys, first.state.standbys);
    }

    /// Review of #3259: deleting the app, or applying it without
    /// `[standby]`, forgets the record in the same entry, and a re-created
    /// standby's generation is new, so a late cut from before lands nowhere.
    #[test]
    fn a_deleted_or_dropped_standby_is_forgotten_and_a_late_cut_lands_nowhere() {
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "a", true);
        assert!(
            inner
                .apply_request(&standby_assign(&db, "a", "b"))
                .is_none()
        );
        standby_db(&mut inner, "a", false);
        assert!(inner.state.standbys.get(&db).is_none());
        standby_db(&mut inner, "a", true);
        assert!(
            inner
                .apply_request(&standby_assign(&db, "a", "b"))
                .is_none()
        );
        assert_eq!(inner.state.standbys.get(&db).unwrap().generation, 2);
        assert!(
            refusal(inner.apply_request(&standby_cut(&db, 1, "b", 1))).contains("generation 2")
        );
        assert!(
            inner
                .apply_request(&RaftRequest::AppDelete { app_id: db.clone() })
                .is_none()
        );
        assert!(inner.state.standbys.get(&db).is_none());
        standby_db(&mut inner, "a", true);
        assert!(
            inner
                .apply_request(&standby_assign(&db, "a", "b"))
                .is_none()
        );
        assert_eq!(inner.state.standbys.get(&db).unwrap().generation, 3);
        assert!(inner.apply_request(&standby_cut(&db, 2, "b", 1)).is_some());
        assert!(inner.state.standbys.get(&db).unwrap().last_cut.is_none());
    }

    #[test]
    fn a_move_activates_by_placing_the_replica_on_its_target() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b", "c"]);
        assert!(
            inner
                .apply_request(&move_request(&app_id, 1, "b", "d"))
                .is_none()
        );
        for phase in [Prepared, SourceFenced, StateReady] {
            assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
            assert_eq!(
                node_of(&inner, &app_id, 1),
                "b",
                "still the source's at {phase}"
            );
        }
        assert!(
            inner
                .apply_request(&move_advance(1, 0, ActivationAuthorised))
                .is_none()
        );
        assert_eq!(node_of(&inner, &app_id, 1), "d");
        assert_eq!(node_of(&inner, &app_id, 0), "a", "other replicas stay");
        assert_eq!(
            inner.state.last_placed_nodes[&app_id],
            [
                (0, NodeId::new("a")),
                (1, NodeId::new("d")),
                (2, NodeId::new("c"))
            ]
            .into()
        );
        let replica = crate::moves::Replica {
            app: app_id.clone(),
            ordinal: 1,
        };
        assert_eq!(inner.state.moves.epoch(&replica), 1);
    }

    fn restore_request(
        app_id: &AppId,
        source: &str,
        target: &str,
        volumes: &[&str],
    ) -> RaftRequest {
        restore_request_off(app_id, source, target, volumes, None)
    }

    /// A restore request; `home_off` is the operator's statement that a
    /// node is powered off. Its transport is unauthenticated on purpose: a
    /// restore pulls nothing from a node, so its admission reads none.
    fn restore_request_off(
        app_id: &AppId,
        source: &str,
        target: &str,
        volumes: &[&str],
        home_off: Option<&str>,
    ) -> RaftRequest {
        RaftRequest::Move(Box::new(crate::moves::MoveChange::Request {
            replica: crate::moves::Replica {
                app: app_id.clone(),
                ordinal: 0,
            },
            source: NodeId::new(source),
            target: NodeId::new(target),
            mode: crate::moves::MoveMode::Restore,
            requested_by: "alice".into(),
            cause: crate::moves::MoveCause::Operator,
            transport: crate::moves::VolumeTransport::Unauthenticated,
            at_unix_ms: 1,
            council_id: "c1".into(),
            restore: Some(Box::new(crate::moves::RestoreSource {
                from: "file:///backups".into(),
                archives: volumes
                    .iter()
                    .map(|volume| crate::moves::RestoreArchive {
                        volume: (*volume).into(),
                        manifest: format!("default/db{volume}/manifests/1-x.json"),
                        size_bytes: None,
                    })
                    .collect(),
                failure: None,
                home_off: home_off.map(str::to_string),
                app_stopped: false,
                writer_lease_until_unix_ms: None,
            })),
        }))
    }

    fn volume_db(inner: &mut StateMachineInner, node: &str) -> AppId {
        let app_id = AppId::new("db", "default");
        let spec: Box<AppSpec> =
            Box::new(toml::from_str("image = \"db:v1\"\n[[volumes]]\npath = \"/data\"\n").unwrap());
        assert!(
            inner
                .apply_request(&RaftRequest::AppSpec {
                    app_id: app_id.clone(),
                    spec,
                })
                .is_none()
        );
        assert!(
            inner
                .apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: app_id.clone(),
                    placements: vec![Placement {
                        node_id: NodeId::new(node),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }))
                .is_none()
        );
        app_id
    }

    /// #2115: a restore of a stopped app is admitted with no placement,
    /// and activation moves the app's home to the target at a new epoch
    /// while the app stays stopped (#3265 review): the operator starts it
    /// there. The record says it was stopped.
    #[test]
    fn a_restore_of_a_stopped_app_moves_its_home_and_leaves_it_stopped() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let app_id = volume_db(&mut inner, "a");
        let running = refusal(inner.apply_request(&restore_request(&app_id, "b", "c", &["/data"])));
        assert!(running.contains("runs on a; stop it first"), "{running}");
        assert!(
            inner
                .apply_request(&RaftRequest::AppStop {
                    app_id: app_id.clone()
                })
                .is_none()
        );
        let wrong = refusal(inner.apply_request(&restore_request(&app_id, "a", "b", &["/logs"])));
        assert!(
            wrong.contains("one archive for each of its volumes"),
            "{wrong}"
        );
        assert!(
            inner
                .apply_request(&restore_request(&app_id, "a", "b", &["/data"]))
                .is_none()
        );
        let record = &inner.state.moves.records[&crate::moves::MoveId(1)];
        assert!(record.is_restore() && record.carries_volumes, "{record:?}");
        assert!(record.restore.as_ref().is_some_and(|r| r.app_stopped));
        for phase in [Prepared, SourceFenced, StateReady] {
            assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
        }
        assert!(
            inner
                .apply_request(&move_advance(1, 0, ActivationAuthorised))
                .is_none()
        );
        assert!(inner.state.stopped_apps.contains(&app_id), "still stopped");
        assert!(
            inner
                .state
                .scheduling
                .get(&app_id)
                .is_none_or(|placements| placements.is_empty()),
            "nothing placed"
        );
        assert_eq!(
            inner.state.last_placed_nodes[&app_id],
            [(0, NodeId::new("b"))].into(),
            "the home is the target"
        );
        let replica = crate::moves::Replica {
            app: app_id.clone(),
            ordinal: 0,
        };
        assert_eq!(inner.state.moves.epoch(&replica), 1);
    }

    /// #3265 review: a running app's restore never waits for its home's
    /// fence, so the council admits it only with the operator's statement
    /// that the home is powered off, naming the home; activation then
    /// places the app on the target, still running.
    #[test]
    fn a_running_apps_restore_needs_the_statement_that_its_home_is_off() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let app_id = volume_db(&mut inner, "a");
        let without = refusal(inner.apply_request(&restore_request(&app_id, "a", "b", &["/data"])));
        assert!(without.contains("--node-is-off a"), "{without}");
        let wrong = refusal(inner.apply_request(&restore_request_off(
            &app_id,
            "a",
            "b",
            &["/data"],
            Some("c"),
        )));
        assert!(
            wrong.contains("--node-is-off names c, but the app's home is a"),
            "{wrong}"
        );
        assert!(
            inner
                .apply_request(&restore_request_off(
                    &app_id,
                    "a",
                    "b",
                    &["/data"],
                    Some("a")
                ))
                .is_none()
        );
        let record = &inner.state.moves.records[&crate::moves::MoveId(1)];
        assert_eq!(
            record.restore.as_ref().and_then(|r| r.home_off.as_deref()),
            Some("a")
        );
        for phase in [Prepared, SourceFenced, StateReady, ActivationAuthorised] {
            assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
        }
        assert_eq!(node_of(&inner, &app_id, 0), "b");
        assert!(!inner.state.stopped_apps.contains(&app_id));
    }

    /// #3309: `relish stop` is how the operator lifts a recovery's hold on
    /// a volume app, so the apply after it starts the app, on a restored
    /// volume or an empty one.
    #[test]
    fn a_stop_lifts_a_recovery_hold_and_the_next_apply_starts_the_app() {
        use crate::cluster::volume_hold::{held_nodes, tests as hold};
        let mut inner = StateMachineInner {
            state: hold::backed_up_council(),
            ..Default::default()
        };
        inner.state.enter_recovery_epoch(0);
        let db = AppId::new("db", "default");
        assert_eq!(held_nodes(&inner.state, &db), vec!["node-01"]);
        // An apply on its own (GitOps re-applying, say) keeps the hold.
        assert!(
            inner
                .apply_request(&RaftRequest::AppSpec {
                    app_id: db.clone(),
                    spec: Box::new(hold::spec(hold::VOLUME_APP)),
                })
                .is_none()
        );
        assert_eq!(held_nodes(&inner.state, &db), vec!["node-01"]);

        inner.apply_request(&RaftRequest::AppStop { app_id: db.clone() });
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: db.clone(),
            spec: Box::new(hold::spec(hold::VOLUME_APP)),
        });
        assert!(inner.state.volume_holds.is_empty());
        let mut desired = inner.state.clone();
        hold::placed(&mut desired, &db, "node-01");
        let assignment = hold::assignment_for(&desired, "db", "node-01");
        assert!(!assignment.existing_volumes_only);
        let volumes = tempfile::tempdir().unwrap();
        assert!(
            crate::cluster::volume_hold::missing_volumes(volumes.path(), &assignment).is_empty()
        );
    }

    /// #3309 review: a home that kept its disk runs the app, the leader
    /// releases its hold, and months later a spec with one more volume
    /// deploys there as any spec would. Kept, the hold would refuse the new,
    /// empty volume, and the new spec would never deploy.
    #[test]
    fn a_released_hold_lets_a_later_spec_with_a_new_volume_deploy() {
        use crate::cluster::volume_hold::{hold_releases, missing_volumes, tests as hold};
        let mut inner = StateMachineInner {
            state: hold::backed_up_council(),
            ..Default::default()
        };
        inner.state.enter_recovery_epoch(0);
        let db = AppId::new("db", "default");
        let volumes = tempfile::tempdir().unwrap();
        crate::grill::volume::VolumeManager::new(volumes.path())
            .create_managed_volume(
                "default",
                "db",
                std::path::Path::new("/var/lib/postgresql/data"),
                None,
            )
            .unwrap();
        let two_volumes = format!("{}[[volumes]]\npath = \"/backups\"\n", hold::VOLUME_APP);

        // Without the release, the second volume would never be made.
        let mut stuck = inner.state.clone();
        stuck.apps.insert(db.clone(), hold::spec(&two_volumes));
        let assignment = hold::assignment_for(&stuck, "db", "node-01");
        assert_eq!(
            missing_volumes(volumes.path(), &assignment),
            vec!["/backups"]
        );

        let reports = std::collections::HashMap::from([(
            crate::meat::NodeId::new("node-01"),
            hold::running("node-01", "db"),
        )]);
        let release = hold_releases(&inner.state, &reports).unwrap();
        assert!(inner.apply_request(&release).is_none());
        assert!(inner.state.volume_holds.is_empty());
        inner.apply_request(&RaftRequest::AppSpec {
            app_id: db.clone(),
            spec: Box::new(hold::spec(&two_volumes)),
        });
        let assignment = hold::assignment_for(&inner.state, "db", "node-01");
        assert!(!assignment.existing_volumes_only);
        assert!(missing_volumes(volumes.path(), &assignment).is_empty());
    }

    #[test]
    fn deleting_an_app_drops_its_recovery_hold() {
        use crate::cluster::volume_hold::tests as hold;
        let mut inner = StateMachineInner {
            state: hold::backed_up_council(),
            ..Default::default()
        };
        inner.state.enter_recovery_epoch(0);
        inner.apply_request(&RaftRequest::AppDelete {
            app_id: AppId::new("db", "default"),
        });
        assert!(inner.state.volume_holds.is_empty());
    }

    /// #3265 review: a restore source with credentials, a query or a
    /// scheme other than file, s3 and gs never reaches the council's state,
    /// which any token may read.
    #[test]
    fn a_restore_source_with_credentials_or_a_query_is_refused() {
        let mut inner = StateMachineInner::default();
        let app_id = volume_db(&mut inner, "a");
        inner.apply_request(&RaftRequest::AppStop {
            app_id: app_id.clone(),
        });
        for from in [
            "s3://key:secret@bucket/prefix",
            "s3://bucket/prefix?X-Amz-Signature=abc",
            "https://bucket.example/prefix",
            "file:///b#frag",
        ] {
            let mut request = restore_request(&app_id, "a", "b", &["/data"]);
            if let RaftRequest::Move(change) = &mut request
                && let crate::moves::MoveChange::Request {
                    restore: Some(restore),
                    ..
                } = change.as_mut()
            {
                restore.from = from.to_string();
            }
            refusal(inner.apply_request(&request));
        }
        assert!(inner.state.moves.records.is_empty());
    }

    /// #2115 (the plan's crash rule): a restore that ends at any phase
    /// before activation, however it ends, leaves the app's home where it
    /// was and the app stopped; from activation on, the home is the target
    /// and only the target. There is never a second home.
    #[test]
    fn a_restore_leaves_exactly_one_home_whichever_phase_it_ends_in() {
        use crate::moves::MovePhase::*;
        let phases = [Requested, Prepared, SourceFenced, StateReady];
        for stop_after in 0..=phases.len() {
            let mut inner = StateMachineInner::default();
            let app_id = volume_db(&mut inner, "a");
            inner.apply_request(&RaftRequest::AppStop {
                app_id: app_id.clone(),
            });
            assert!(
                inner
                    .apply_request(&restore_request(&app_id, "a", "b", &["/data"]))
                    .is_none()
            );
            for phase in &phases[1..stop_after.max(1)] {
                assert!(inner.apply_request(&move_advance(1, 0, *phase)).is_none());
            }
            if stop_after < phases.len() {
                assert!(
                    inner
                        .apply_request(&RaftRequest::Move(Box::new(
                            crate::moves::MoveChange::Cancel {
                                id: crate::moves::MoveId(1),
                                reason: "the target's Bun died".into(),
                                at_unix_ms: 3,
                            }
                        )))
                        .is_none(),
                    "cancelled after {stop_after} phases"
                );
                assert_eq!(
                    inner.state.last_placed_nodes[&app_id],
                    [(0, NodeId::new("a"))].into(),
                    "the old home stays the only one"
                );
                assert!(inner.state.stopped_apps.contains(&app_id));
            } else {
                assert!(
                    inner
                        .apply_request(&move_advance(1, 0, ActivationAuthorised))
                        .is_none()
                );
                let cancel = refusal(inner.apply_request(&RaftRequest::Move(Box::new(
                    crate::moves::MoveChange::Cancel {
                        id: crate::moves::MoveId(1),
                        reason: "too late".into(),
                        at_unix_ms: 3,
                    },
                ))));
                assert!(cancel.contains("past activation"), "{cancel}");
                assert_eq!(
                    inner.state.last_placed_nodes[&app_id],
                    [(0, NodeId::new("b"))].into()
                );
            }
        }
    }

    /// #2115: a target that can't unpack the archive cancels the restore,
    /// and the record keeps the reader's code; the app stays stopped.
    #[test]
    fn a_failed_restore_keeps_the_readers_code_and_the_app_stopped() {
        let mut inner = StateMachineInner::default();
        let app_id = volume_db(&mut inner, "a");
        inner.apply_request(&RaftRequest::AppStop {
            app_id: app_id.clone(),
        });
        assert!(
            inner
                .apply_request(&restore_request(&app_id, "a", "a", &["/data"]))
                .is_none(),
            "a restore in place is a restore too"
        );
        assert!(
            inner
                .apply_request(&RaftRequest::Move(Box::new(
                    crate::moves::MoveChange::RestoreFailed {
                        id: crate::moves::MoveId(1),
                        code: "wrong_key".into(),
                        reason: "sealed under another key".into(),
                        at_unix_ms: 3,
                    }
                )))
                .is_none()
        );
        let record = &inner.state.moves.records[&crate::moves::MoveId(1)];
        assert_eq!(record.phase, crate::moves::MovePhase::Cancelled);
        assert_eq!(
            record.restore.as_ref().and_then(|r| r.failure.as_deref()),
            Some("wrong_key")
        );
        assert!(inner.state.stopped_apps.contains(&app_id));
        assert!(
            move_steps(&inner, &app_id).is_empty(),
            "the cancelled restore gives its step back"
        );
    }

    /// #2114: the leader notes on a restore's record when its home's
    /// writer lease runs out, for `relish move status`, before activation
    /// only, without moving the record's clock.
    #[test]
    fn a_restore_notes_its_wait_for_the_homes_writer_lease_before_activation() {
        let mut inner = StateMachineInner::default();
        let app_id = volume_db(&mut inner, "a");
        inner.apply_request(&RaftRequest::AppStop {
            app_id: app_id.clone(),
        });
        assert!(
            inner
                .apply_request(&restore_request(&app_id, "a", "b", &["/data"]))
                .is_none()
        );
        let id = crate::moves::MoveId(1);
        let note = |until_unix_ms| {
            RaftRequest::Move(Box::new(crate::moves::MoveChange::WriterLeaseWait {
                id,
                epoch: 0,
                until_unix_ms,
            }))
        };
        let changed_at = inner.state.moves.records[&id].changed_at_unix_ms;
        assert!(inner.apply_request(&note(81_000)).is_none());
        let record = &inner.state.moves.records[&id];
        assert_eq!(
            record
                .restore
                .as_ref()
                .and_then(|restore| restore.writer_lease_until_unix_ms),
            Some(81_000)
        );
        assert_eq!(
            record.changed_at_unix_ms, changed_at,
            "a note moves no clock"
        );
        let stale_epoch = RaftRequest::Move(Box::new(crate::moves::MoveChange::WriterLeaseWait {
            id,
            epoch: 7,
            until_unix_ms: 99_000,
        }));
        assert!(inner.apply_request(&stale_epoch).is_none());
        for to in [
            crate::moves::MovePhase::Prepared,
            crate::moves::MovePhase::SourceFenced,
            crate::moves::MovePhase::StateReady,
            crate::moves::MovePhase::ActivationAuthorised,
        ] {
            inner.apply_request(&RaftRequest::Move(Box::new(
                crate::moves::MoveChange::Advance {
                    id,
                    epoch: 0,
                    to,
                    at_unix_ms: 5,
                },
            )));
        }
        assert_eq!(
            inner.state.moves.records[&id].phase,
            crate::moves::MovePhase::ActivationAuthorised
        );
        assert!(inner.apply_request(&note(120_000)).is_none());
        assert_eq!(
            inner.state.moves.records[&id]
                .restore
                .as_ref()
                .and_then(|restore| restore.writer_lease_until_unix_ms),
            Some(81_000),
            "after activation there's nothing left to wait for"
        );
    }

    fn move_steps(inner: &StateMachineInner, app_id: &AppId) -> Vec<(u32, u64)> {
        inner
            .state
            .rollouts
            .get(app_id)
            .map(|rollouts| {
                rollouts
                    .relocating
                    .iter()
                    .filter_map(|step| match step.holder {
                        crate::meat::deploy_types::StepHolder::Move { id } => {
                            Some((step.ordinal, id))
                        }
                        crate::meat::deploy_types::StepHolder::Drain => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// #657 step 4 (#3124's shared budget): a cold move holds a step of its
    /// app's `max_unavailable` from its request until it ends, so a second
    /// move of the app waits for it, and a drain's step counts against it
    /// too.
    #[test]
    fn a_cold_move_holds_a_step_of_its_apps_budget_until_it_ends() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b", "c"]);
        assert!(
            inner
                .apply_request(&move_request(&app_id, 1, "b", "d"))
                .is_none()
        );
        assert_eq!(move_steps(&inner, &app_id), vec![(1, 1)]);
        let reason = refusal(inner.apply_request(&move_request(&app_id, 2, "c", "e")));
        assert!(reason.contains("may have 1 down at once"), "{reason}");

        // Cancelled: its step goes, and the next move may start.
        assert!(
            inner
                .apply_request(&RaftRequest::Move(Box::new(
                    crate::moves::MoveChange::Cancel {
                        id: crate::moves::MoveId(1),
                        reason: "test".into(),
                        at_unix_ms: 3,
                    }
                )))
                .is_none()
        );
        assert!(move_steps(&inner, &app_id).is_empty());
        assert!(
            inner
                .apply_request(&move_request(&app_id, 2, "c", "e"))
                .is_none()
        );
        // Completed: its step goes too.
        for phase in [
            Prepared,
            SourceFenced,
            StateReady,
            ActivationAuthorised,
            Active,
            SourceIndependent,
        ] {
            assert!(inner.apply_request(&move_advance(2, 0, phase)).is_none());
            assert_eq!(move_steps(&inner, &app_id), vec![(2, 2)], "{phase}");
        }
        assert!(
            inner
                .apply_request(&move_advance(2, 0, Completed))
                .is_none()
        );
        assert!(move_steps(&inner, &app_id).is_empty());

        // A drain's step spends the same budget.
        inner
            .state
            .rollouts
            .get_mut(&app_id)
            .unwrap()
            .relocating
            .push(crate::meat::deploy_types::ReplicaStep {
                ordinal: 0,
                from: "a".into(),
                holder: crate::meat::deploy_types::StepHolder::Drain,
                unavailable: 1,
                surge: 0,
                granted_at_unix_ms: 1,
            });
        let reason = refusal(inner.apply_request(&move_request(&app_id, 1, "b", "d")));
        assert!(reason.contains("may have 1 down at once"), "{reason}");
    }

    /// #657 step 4 review, D2: a replica a drain is already surging off its
    /// node (it holds a drain step) can't be moved too; the move would hold
    /// no step of its own and spend the app's budget once for two.
    #[test]
    fn a_replica_a_drain_is_relocating_cannot_be_moved_as_well() {
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b", "c"]);
        inner
            .state
            .rollouts
            .entry(app_id.clone())
            .or_default()
            .relocating
            .push(crate::meat::deploy_types::ReplicaStep {
                ordinal: 1,
                from: "b".into(),
                holder: crate::meat::deploy_types::StepHolder::Drain,
                unavailable: 0,
                surge: 1,
                granted_at_unix_ms: 1,
            });
        let reason = refusal(inner.apply_request(&move_request(&app_id, 1, "b", "d")));
        assert!(reason.contains("already being relocated"), "{reason}");
    }

    /// A forced drain that moves volumes stops a volume replica in place:
    /// its move, not yet activated, is cancelled in the same entry, and its
    /// step released.
    #[test]
    fn a_forced_drain_cancels_a_cold_move_that_has_not_activated() {
        let mut inner = StateMachineInner::default();
        let db = volume_app_on(&mut inner, "n1");
        assert!(
            inner
                .apply_request(&move_request(&db, 0, "n1", "n2"))
                .is_none()
        );
        assert_eq!(move_steps(&inner, &db).len(), 1);
        let forced = RaftRequest::DrainStart {
            node_id: "n1".into(),
            set_by: "bob".into(),
            started_at_unix_secs: 1_000,
            timeout_secs: 600,
            force: true,
            move_volumes: true,
        };
        assert_eq!(inner.apply_request(&forced), None);
        let record = inner.state.moves.records.values().next().unwrap();
        assert_eq!(record.phase, crate::moves::MovePhase::Cancelled);
        assert!(move_steps(&inner, &db).is_empty());
        assert_eq!(inner.state.drains["n1"].forced_stops.len(), 1);
        assert!(inner.state.drains["n1"].move_volumes);
    }

    /// `db` on n1, which a forced drain stops in place, and the scheduler's
    /// pass after it, which drops the placement.
    fn db_stopped_by_a_forced_drain(inner: &mut StateMachineInner) -> AppId {
        let db = volume_app_on(inner, "n1");
        inner.state.scheduling.clear();
        place(inner, &db, "n1");
        inner.apply_request(&drain_start("n1", "bob", 600, true));
        assert_eq!(stopped_ordinals(inner, "n1"), [0]);
        let dropped = SchedulingDecision {
            app_id: db.clone(),
            placements: Vec::new(),
        };
        inner.apply_request(&RaftRequest::SchedulingDecision(dropped));
        db
    }

    /// Place replica 0 of `app` on `node`, as a scheduler's pass does.
    fn place(inner: &mut StateMachineInner, app: &AppId, node: &str) {
        let decision = SchedulingDecision {
            app_id: app.clone(),
            placements: vec![Placement {
                node_id: NodeId::new(node),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        };
        assert_eq!(
            inner.apply_request(&RaftRequest::SchedulingDecision(decision)),
            None
        );
    }

    /// The ordinals `node`'s drain holds stopped.
    fn stopped_ordinals(inner: &StateMachineInner, node: &str) -> Vec<u32> {
        let record = &inner.state.drains[node];
        record
            .forced_stops
            .iter()
            .map(|stop| stop.ordinal)
            .collect()
    }

    /// Where `app` runs once the scheduler has passed over the state.
    fn nodes_after_a_pass(inner: &mut StateMachineInner, app: &AppId) -> Vec<String> {
        let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
        let nodes = ["n1", "n2"].map(NodeId::new);
        for node in &nodes {
            cache.set_node(crate::meat::cluster_state::SchedulerNodeState {
                node_id: node.clone(),
                allocatable: Resources::new(4000, 8 << 30, 0),
                allocated: Resources::default(),
                labels: std::collections::BTreeMap::new().into(),
                ready: true,
                cordoned: false,
                capabilities: crate::meat::cluster_state::NodeCapabilities::container_runtime(),
                app_replicas: Default::default(),
                uptime_secs: 86_400,
                cached_images: Default::default(),
            });
        }
        crate::meat::filter::apply_cordons(&mut cache, &inner.state.cordons);
        let members = crate::cluster::orchestrate::PassMembers {
            alive: nodes.into_iter().collect(),
            ..Default::default()
        };
        let plan = crate::cluster::orchestrate::plan_pass(
            &mut cache,
            &inner.state,
            &members,
            &mut crate::meat::quota::QuotaLedger::default(),
            false,
        );
        for decision in plan.decisions {
            assert_eq!(
                inner.apply_request(&RaftRequest::SchedulingDecision(decision)),
                None
            );
        }
        inner.state.scheduling[app]
            .iter()
            .map(|placement| placement.node_id.0.clone())
            .collect()
    }

    /// Follow-up to #3367: a forced drain stopped the app on n1, and the
    /// operator restores it onto n2 while that drain is still on. The stop
    /// holds until the restore activates, so the app starts nowhere before;
    /// then it's over, or the next pass would stop the restored replica.
    #[test]
    fn a_restore_of_a_force_stopped_app_runs_while_the_drain_is_on() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let db = db_stopped_by_a_forced_drain(&mut inner);
        assert_eq!(
            inner.apply_request(&restore_request(&db, "n1", "n2", &["/data"])),
            None
        );
        for phase in [Prepared, SourceFenced, StateReady] {
            assert_eq!(inner.apply_request(&move_advance(1, 0, phase)), None);
            assert_eq!(stopped_ordinals(&inner, "n1"), [0], "{phase}");
            assert!(nodes_after_a_pass(&mut inner, &db).is_empty(), "{phase}");
        }
        let activate = move_advance(1, 0, ActivationAuthorised);
        assert_eq!(inner.apply_request(&activate), None);
        assert_eq!(nodes_after_a_pass(&mut inner, &db), ["n2"]);
        assert!(stopped_ordinals(&inner, "n1").is_empty());
        let owed =
            crate::cluster::drain::force_stopped_on(&inner.state, &db, &inner.state.apps[&db]);
        assert!(owed.is_empty(), "n1's copy is an old one now: {owed:?}");
        for phase in [Active, SourceIndependent, Completed] {
            assert_eq!(inner.apply_request(&move_advance(1, 0, phase)), None);
        }
        assert_eq!(nodes_after_a_pass(&mut inner, &db), ["n2"]);
    }

    /// While the drained node is alive, a restore needs the app stopped with
    /// `relish stop` too. Activation leaves it stopped, and applying it
    /// starts it on its new home, drain or no drain.
    #[test]
    fn a_force_stopped_app_restored_while_stopped_starts_while_the_drain_is_on() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let db = db_stopped_by_a_forced_drain(&mut inner);
        let stop = RaftRequest::AppStop { app_id: db.clone() };
        assert_eq!(inner.apply_request(&stop), None);
        inner.apply_request(&restore_request(&db, "n1", "n2", &["/data"]));
        for phase in [
            Prepared,
            SourceFenced,
            StateReady,
            ActivationAuthorised,
            Active,
            SourceIndependent,
            Completed,
        ] {
            assert_eq!(inner.apply_request(&move_advance(1, 0, phase)), None);
            assert!(nodes_after_a_pass(&mut inner, &db).is_empty(), "{phase}");
        }
        let apply = RaftRequest::AppSpec {
            app_id: db.clone(),
            spec: Box::new(inner.state.apps[&db].clone()),
        };
        assert_eq!(inner.apply_request(&apply), None);
        assert_eq!(nodes_after_a_pass(&mut inner, &db), ["n2"]);
    }

    /// The other way a restore ends: cancelled before it activates, it has
    /// taken the replica nowhere, so the drain still holds it stopped.
    #[test]
    fn a_cancelled_restore_leaves_a_force_stopped_app_stopped() {
        let mut inner = StateMachineInner::default();
        let db = db_stopped_by_a_forced_drain(&mut inner);
        inner.apply_request(&restore_request(&db, "n1", "n2", &["/data"]));
        let cancel = crate::moves::MoveChange::Cancel {
            id: crate::moves::MoveId(1),
            reason: "test".into(),
            at_unix_ms: 3,
        };
        assert_eq!(
            inner.apply_request(&RaftRequest::Move(Box::new(cancel))),
            None
        );
        assert_eq!(stopped_ordinals(&inner, "n1"), [0]);
        assert!(nodes_after_a_pass(&mut inner, &db).is_empty());
    }

    /// Follow-up to #3367: a cold move requested between the forced drain
    /// and the pass that drops the placement. After that pass there's no
    /// placement left to move.
    #[test]
    fn a_cold_move_of_a_force_stopped_replica_runs_while_the_drain_is_on() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let db = db_stopped_by_a_forced_drain(&mut inner);
        let reason = refusal(inner.apply_request(&move_request(&db, 0, "n1", "n2")));
        assert!(reason.contains("nowhere"), "{reason}");

        place(&mut inner, &db, "n1");
        assert_eq!(inner.apply_request(&move_request(&db, 0, "n1", "n2")), None);
        for phase in [Prepared, SourceFenced, StateReady] {
            assert_eq!(inner.apply_request(&move_advance(1, 0, phase)), None);
            assert_eq!(stopped_ordinals(&inner, "n1"), [0], "{phase}");
        }
        let activate = move_advance(1, 0, ActivationAuthorised);
        assert_eq!(inner.apply_request(&activate), None);
        assert_eq!(nodes_after_a_pass(&mut inner, &db), ["n2"]);
        assert!(stopped_ordinals(&inner, "n1").is_empty());
    }

    /// Follow-up to #3367: the same for a failover, when the drained home
    /// dies before the pass that drops its placement.
    #[test]
    fn a_failover_of_a_force_stopped_app_runs_while_the_drain_is_on() {
        let mut inner = StateMachineInner::default();
        let db = standby_db(&mut inner, "n1", true);
        inner.apply_request(&standby_assign(&db, "n1", "n2"));
        inner.apply_request(&standby_cut(&db, 1, "n2", 1));
        inner.apply_request(&drain_start("n1", "bob", 600, true));
        assert_eq!(stopped_ordinals(&inner, "n1"), [0]);
        let failover = crate::standby::failover::FailoverChange {
            app: db.clone(),
            ordinal: 0,
            from: NodeId::new("n1"),
            epoch: 0,
            to: NodeId::new("n2"),
            generation: 1,
            cut: "g1-1".into(),
            automatic: false,
            requested_by: "alice".into(),
            home_dead_for_ms: None,
            home_heard_unix_ms: Some(15),
            at_unix_ms: 30,
        };
        assert_eq!(
            inner.apply_request(&RaftRequest::Failover(Box::new(failover))),
            None
        );
        assert_eq!(nodes_after_a_pass(&mut inner, &db), ["n2"]);
        assert!(stopped_ordinals(&inner, "n1").is_empty());
    }

    /// A move that's over says nothing about a later stop. `db` moved from
    /// n1 to n2, came back to n1 with no move (n2 was decommissioned, say),
    /// and then n1 was drained by force: its latest move still reads "left
    /// n1", and the drain must hold it stopped all the same.
    #[test]
    fn a_forced_stop_after_an_old_move_off_the_node_holds() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let db = volume_app_on(&mut inner, "n1");
        inner.apply_request(&move_request(&db, 0, "n1", "n2"));
        for phase in [
            Prepared,
            SourceFenced,
            StateReady,
            ActivationAuthorised,
            Active,
            SourceIndependent,
            Completed,
        ] {
            assert_eq!(inner.apply_request(&move_advance(1, 0, phase)), None);
        }
        place(&mut inner, &db, "n1");
        inner.apply_request(&drain_start("n1", "bob", 600, true));
        inner.apply_request(&RaftRequest::Noop);
        assert_eq!(stopped_ordinals(&inner, "n1"), [0]);
        assert!(nodes_after_a_pass(&mut inner, &db).is_empty());
        assert_eq!(
            crate::cluster::drain::force_stopped_on(&inner.state, &db, &inner.state.apps[&db]),
            ["n1"],
            "its data is here, so it's owed a last snapshot"
        );
    }

    #[test]
    fn a_move_request_is_admitted_against_desired_state() {
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b", "c"]);
        let reason = refusal(inner.apply_request(&move_request(&app_id, 1, "a", "d")));
        assert!(reason.contains("runs on b, not a"), "{reason}");
        let reason = refusal(inner.apply_request(&move_request(&app_id, 7, "a", "d")));
        assert!(reason.contains("nowhere"), "{reason}");
        let ghost = AppId::new("ghost", "default");
        let reason = refusal(inner.apply_request(&move_request(&ghost, 0, "a", "d")));
        assert!(reason.contains("doesn't exist"), "{reason}");

        let mut volumes = StateMachineInner::default();
        let spec: Box<AppSpec> = Box::new(
            toml::from_str("image = \"db:v1\"\nreplicas = 2\n[[volumes]]\npath = \"/data\"\n")
                .unwrap(),
        );
        // A volume is per app per node: ordinal 0 can't take its copy to b,
        // where ordinal 1 already uses the app's volume.
        let db = placed_web(&mut volumes, spec, &["a", "b"]);
        let reason = refusal(volumes.apply_request(&move_request(&db, 0, "a", "b")));
        assert!(reason.contains("managed volume"), "{reason}");
        // To a node with no replica of the app, it may, and carries it.
        assert!(
            volumes
                .apply_request(&move_request(&db, 0, "a", "c"))
                .is_none()
        );
        let record = volumes.state.moves.records.values().next().unwrap();
        assert!(record.carries_volumes);
    }

    #[test]
    fn a_move_waits_for_the_apps_rollout_to_end() {
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b"]);
        let rollouts = crate::meat::deploy_types::AppRollouts {
            active: Some(crate::meat::deploy_types::ClusterRollout {
                id: 1,
                fingerprint: "v2".into(),
                image: None,
                kind: crate::meat::deploy_types::RolloutKind::Deploy,
                budget: crate::meat::deploy_types::RolloutBudget {
                    max_surge: 1,
                    max_unavailable: 0,
                },
                started_at_unix_ms: 1,
                steps: Vec::new(),
                steps_dropped: 0,
                outcome: None,
                finished_at_unix_ms: None,
            }),
            ..Default::default()
        };
        inner.state.rollouts.insert(app_id.clone(), rollouts);
        let reason = refusal(inner.apply_request(&move_request(&app_id, 1, "b", "d")));
        assert!(reason.contains("rolling out"), "{reason}");
    }

    #[test]
    fn a_placement_pass_cannot_take_a_moving_replica_elsewhere() {
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b", "c"]);
        assert!(
            inner
                .apply_request(&move_request(&app_id, 1, "b", "d"))
                .is_none()
        );
        let elsewhere = SchedulingDecision {
            app_id: app_id.clone(),
            placements: ["a", "e", "c"]
                .iter()
                .enumerate()
                .map(|(ordinal, node)| Placement {
                    node_id: NodeId::new(*node),
                    resources: Resources::new(100, 0, 0),
                    ordinal: ordinal as u32,
                })
                .collect(),
        };
        let reason = refusal(inner.apply_request(&RaftRequest::SchedulingDecision(elsewhere)));
        assert!(reason.contains("held by a move"), "{reason}");
        assert_eq!(node_of(&inner, &app_id, 1), "b");
        // A scale-in may drop it.
        let scaled_in = SchedulingDecision {
            app_id: app_id.clone(),
            placements: vec![Placement {
                node_id: NodeId::new("a"),
                resources: Resources::new(100, 0, 0),
                ordinal: 0,
            }],
        };
        assert!(
            inner
                .apply_request(&RaftRequest::SchedulingDecision(scaled_in))
                .is_none()
        );
    }

    #[test]
    fn a_move_cannot_activate_onto_a_cordoned_target() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b"]);
        assert!(
            inner
                .apply_request(&move_request(&app_id, 1, "b", "d"))
                .is_none()
        );
        for phase in [Prepared, SourceFenced, StateReady] {
            assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
        }
        assert!(
            inner
                .apply_request(&RaftRequest::Cordon {
                    node_id: "d".into(),
                    reason: crate::cluster::cordon::CordonReason::Operator,
                    set_by: "alice".into(),
                    set_at_unix_ms: 1,
                })
                .is_none()
        );
        let reason = refusal(inner.apply_request(&move_advance(1, 0, ActivationAuthorised)));
        assert!(reason.contains("retired or cordoned"), "{reason}");
        assert_eq!(node_of(&inner, &app_id, 1), "b");
    }

    #[test]
    fn a_move_whose_replica_left_its_source_cannot_activate() {
        use crate::moves::MovePhase::*;
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b"]);
        assert!(
            inner
                .apply_request(&move_request(&app_id, 1, "b", "d"))
                .is_none()
        );
        for phase in [Prepared, SourceFenced, StateReady] {
            assert!(inner.apply_request(&move_advance(1, 0, phase)).is_none());
        }
        // The app is scaled in to one replica before activation.
        assert!(
            inner
                .apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                    app_id: app_id.clone(),
                    placements: vec![Placement {
                        node_id: NodeId::new("a"),
                        resources: Resources::new(100, 0, 0),
                        ordinal: 0,
                    }],
                }))
                .is_none()
        );
        let reason = refusal(inner.apply_request(&move_advance(1, 0, ActivationAuthorised)));
        assert!(reason.contains("no longer placed on b"), "{reason}");
        assert_eq!(inner.state.scheduling[&app_id].len(), 1);
    }

    #[test]
    fn moves_survive_a_snapshot() {
        let mut inner = StateMachineInner::default();
        let app_id = placed_web(&mut inner, web_spec("web:v1"), &["a", "b"]);
        assert!(
            inner
                .apply_request(&move_request(&app_id, 1, "b", "d"))
                .is_none()
        );
        let json = serde_json::to_vec(&inner.state).unwrap();
        let back: DesiredState = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.moves, inner.state.moves);
    }

    /// Applies requests one by one, and says which announced an app spec
    /// to the leader's loop (#3374).
    struct Announcements {
        machine: CouncilStateMachine,
        updates: tokio::sync::watch::Receiver<u64>,
        index: u64,
    }

    impl Announcements {
        fn new() -> Self {
            let machine = CouncilStateMachine::new();
            let updates = machine.app_spec_updates();
            Self {
                machine,
                updates,
                index: 0,
            }
        }

        async fn apply(&mut self, request: RaftRequest) -> (bool, CouncilResponse) {
            let before = *self.updates.borrow();
            self.index += 1;
            let mut responses = self
                .machine
                .apply([openraft::Entry {
                    log_id: LogId::new(openraft::CommittedLeaderId::new(1, 1), self.index),
                    payload: EntryPayload::Normal(request),
                }])
                .await
                .unwrap();
            (*self.updates.borrow() != before, responses.remove(0))
        }
    }

    fn web() -> AppId {
        AppId::new("web", "default")
    }

    fn spec_write(image: &str) -> RaftRequest {
        RaftRequest::AppSpec {
            app_id: web(),
            spec: web_spec(image),
        }
    }

    fn policy_fenced(generation: u64, change: RaftRequest) -> RaftRequest {
        RaftRequest::PolicyFenced {
            generation,
            change: Box::new(change),
            declared: None,
        }
    }

    fn lease_fenced(lease_generation: u64, change: RaftRequest) -> RaftRequest {
        RaftRequest::LeaseFenced {
            lease_generation,
            change: Box::new(change),
        }
    }

    /// What `relish apply`, `relish scale`, `relish set env` and GitOps
    /// write: a spec inside one fence or several.
    #[tokio::test]
    async fn a_spec_announces_itself_through_every_fence_around_it() {
        let git = |term| RaftRequest::GitOpsWrite {
            term,
            change: Box::new(spec_write("web:v1")),
        };
        for (what, request) in [
            ("bare", spec_write("web:v1")),
            ("policy", policy_fenced(0, spec_write("web:v1"))),
            ("lease", lease_fenced(0, spec_write("web:v1"))),
            (
                "lease, policy",
                lease_fenced(0, policy_fenced(0, spec_write("web:v1"))),
            ),
            ("gitops", git(1)),
            ("policy, gitops", policy_fenced(0, git(1))),
        ] {
            let (announced, response) = Announcements::new().apply(request).await;
            assert!(
                matches!(response, CouncilResponse::Applied { .. }),
                "{what}: {response:?}"
            );
            assert!(announced, "{what}");
        }

        // A revision fence needs a stored spec to be built from.
        for nested in [false, true] {
            let mut council = Announcements::new();
            council.apply(spec_write("web:v1")).await;
            let revision = council
                .machine
                .read_desired(|desired| {
                    crate::proposal::revision::current_revision(desired, &web())
                })
                .await;
            let change = if nested {
                lease_fenced(0, policy_fenced(0, spec_write("web:v2")))
            } else {
                spec_write("web:v2")
            };
            let fenced = RaftRequest::RevisionFenced {
                app_id: web(),
                revision,
                change: Box::new(change),
            };
            let (announced, response) = council.apply(fenced.clone()).await;
            assert!(
                matches!(response, CouncilResponse::Applied { .. }),
                "{response:?}"
            );
            assert!(announced, "nested: {nested}");

            // The same entry again: the revision has moved on.
            let (announced, response) = council.apply(fenced).await;
            assert!(
                matches!(response, CouncilResponse::RevisionMoved),
                "{response:?}"
            );
            assert!(!announced, "nested: {nested}");
        }
    }

    #[tokio::test]
    async fn a_spec_write_that_changed_nothing_announces_nothing() {
        let stale_term = RaftRequest::GitOpsWrite {
            term: 7,
            change: Box::new(spec_write("web:v1")),
        };
        for request in [
            policy_fenced(3, spec_write("web:v1")),
            lease_fenced(3, spec_write("web:v1")),
            lease_fenced(0, policy_fenced(3, spec_write("web:v1"))),
            stale_term.clone(),
            policy_fenced(0, stale_term),
        ] {
            let (announced, response) = Announcements::new().apply(request).await;
            assert!(
                matches!(
                    response,
                    CouncilResponse::PolicyGenerationMoved { .. }
                        | CouncilResponse::LeaseGenerationMoved { .. }
                        | CouncilResponse::Refused { .. }
                ),
                "{response:?}"
            );
            assert!(!announced, "{response:?}");
        }
    }

    /// The loop's own writes would wake it for ever, and a fence can carry
    /// more than a spec.
    #[tokio::test]
    async fn a_write_without_a_spec_announces_nothing() {
        let mut council = Announcements::new();
        council.apply(spec_write("web:v1")).await;
        for request in [
            RaftRequest::Noop,
            RaftRequest::SchedulingDecisions {
                expected_log_id: None,
                decisions: Vec::new(),
            },
            // Most of these carry only jobs, so they wait for the tick.
            RaftRequest::JobApplyCommit {
                operation_id: "none".to_string(),
                now_epoch_secs: 1,
            },
            lease_fenced(0, RaftRequest::AppStop { app_id: web() }),
            lease_fenced(0, RaftRequest::AppDelete { app_id: web() }),
        ] {
            let (announced, response) = council.apply(request).await;
            assert!(!announced, "{response:?}");
        }
    }

    // --- A forced drain and a volume's home (#3488) -------------------------

    /// What a test saw of `db`: its placements as `(node, ordinal)`
    /// pairs, and the nodes the council remembers it last ran on.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct HomeView {
        placed: Vec<(String, u32)>,
        last_placed_nodes: Vec<String>,
    }

    /// A cluster for the forced-drain tests: the real state machine, with
    /// the leader's real placement pass committed through it, so
    /// `last_placed_nodes` is what the council writes, not a test's copy.
    struct HomeProbe {
        inner: StateMachineInner,
        db: AppId,
        /// Every node, with its allocatable CPU in millicores.
        nodes: Vec<(&'static str, u64)>,
        /// A node that has just rebooted: it reports ten minutes of uptime,
        /// where every other node reports a day.
        rebooted: Option<&'static str>,
        /// A node out of the cluster, as one that is rebooting is.
        away: Option<&'static str>,
    }

    impl HomeProbe {
        /// `db`, a managed-volume app asking 1000m a replica, with one
        /// replica committed on each of `homes`, in a cluster of `nodes`.
        fn new(homes: &[&str], nodes: &[(&'static str, u64)]) -> Self {
            let db = AppId::new("db", "default");
            let mut spec: Box<AppSpec> = Box::new(
                toml::from_str(&format!(
                    "image = \"db:v1\"\nreplicas = {}\n[[volumes]]\npath = \"/data\"\n",
                    homes.len()
                ))
                .unwrap(),
            );
            spec.cpu = Some(crate::config::types::ResourceRange {
                request: 1000,
                limit: 1000,
            });
            assert!(crate::cluster::orchestrate::has_managed_volume(&spec));
            let resources = crate::meat::admission::app_requests(&spec);
            let mut inner = StateMachineInner::default();
            assert!(
                inner
                    .apply_request(&RaftRequest::AppSpec {
                        app_id: db.clone(),
                        spec,
                    })
                    .is_none()
            );
            let placements = homes
                .iter()
                .zip(0u32..)
                .map(|(node, ordinal)| Placement {
                    node_id: NodeId::new(*node),
                    resources,
                    ordinal,
                })
                .collect();
            assert!(
                inner
                    .apply_request(&RaftRequest::SchedulingDecision(SchedulingDecision {
                        app_id: db.clone(),
                        placements,
                    }))
                    .is_none()
            );
            let mut probe = Self {
                inner,
                db,
                nodes: nodes.to_vec(),
                rebooted: None,
                away: None,
            };
            assert!(
                probe.settle().is_empty(),
                "the starting placements are already converged"
            );
            probe
        }

        /// What one pass of the leader's scheduler over every node, all alive
        /// and freshly reported, comes to. It commits nothing.
        fn plan(&self) -> crate::cluster::orchestrate::PassPlan {
            let mut cache = crate::meat::cluster_state::ClusterStateCache::new();
            // A node gossip has lost isn't in the leader's cache.
            let in_cluster = |name: &str| self.away != Some(name);
            for (name, cpu) in self.nodes.iter().filter(|(name, _)| in_cluster(name)) {
                cache.set_node(crate::meat::cluster_state::SchedulerNodeState {
                    node_id: NodeId::new(*name),
                    allocatable: Resources::new(*cpu, 8 * 1024 * 1024 * 1024, 0),
                    allocated: Resources::default(),
                    labels: std::collections::BTreeMap::<String, String>::new().into(),
                    ready: true,
                    cordoned: false,
                    capabilities: crate::meat::cluster_state::NodeCapabilities {
                        // What an app with a standby needs of its home.
                        writer_lease: true,
                        volume_snapshots: true,
                        ..crate::meat::cluster_state::NodeCapabilities::container_runtime()
                    },
                    app_replicas: Default::default(),
                    uptime_secs: if self.rebooted == Some(*name) {
                        600
                    } else {
                        86400
                    },
                    cached_images: Default::default(),
                });
            }
            crate::meat::filter::apply_cordons(&mut cache, &self.inner.state.cordons);
            let members = crate::cluster::orchestrate::PassMembers {
                alive: self
                    .nodes
                    .iter()
                    .filter(|(name, _)| self.away != Some(*name))
                    .map(|(name, _)| NodeId::new(*name))
                    .collect(),
                ..Default::default()
            };
            crate::cluster::orchestrate::plan_pass(
                &mut cache,
                &self.inner.state,
                &members,
                &mut crate::meat::quota::QuotaLedger::default(),
                false,
            )
        }

        /// One pass, committed as the leader commits it: one guarded entry.
        /// Answers the decisions it committed.
        fn pass(&mut self) -> Vec<SchedulingDecision> {
            let plan = self.plan();
            if !plan.decisions.is_empty() {
                let refused = self.inner.apply_request(&RaftRequest::SchedulingDecisions {
                    expected_log_id: self.inner.state.last_applied_log,
                    decisions: plan.decisions.clone(),
                });
                assert!(refused.is_none(), "{refused:?}");
            }
            let refused = self.inner.apply_request(&RaftRequest::Unschedulable {
                apps: plan.unschedulable.into_iter().collect(),
            });
            assert!(refused.is_none(), "{refused:?}");
            plan.decisions
        }

        /// Passes until one decides nothing. Answers every decision made.
        fn settle(&mut self) -> Vec<SchedulingDecision> {
            let mut all = Vec::new();
            for _ in 0..6 {
                let decisions = self.pass();
                if decisions.is_empty() {
                    return all;
                }
                all.extend(decisions);
            }
            panic!("the scheduler never settled: {all:?}");
        }

        fn view(&self) -> HomeView {
            let mut placed: Vec<(String, u32)> = self
                .inner
                .state
                .scheduling
                .get(&self.db)
                .map(|placements| {
                    placements
                        .iter()
                        .map(|p| (p.node_id.0.clone(), p.ordinal))
                        .collect()
                })
                .unwrap_or_default();
            placed.sort_by_key(|(_, ordinal)| *ordinal);
            HomeView {
                placed,
                last_placed_nodes: self
                    .inner
                    .state
                    .last_placed_nodes
                    .get(&self.db)
                    .map(|homes| homes.values().map(|node| node.0.clone()).collect())
                    .unwrap_or_default(),
            }
        }

        /// `relish drain --force a`, then `relish uncordon a`.
        fn force_drain_a_then_uncordon(&mut self) -> [HomeView; 3] {
            self.force_drain_then_uncordon("a", false)
        }

        /// `relish drain --force <node>`, the scheduler's passes after it,
        /// then `relish uncordon <node>` and the passes after that; with
        /// `reboots`, the node restarts while it is drained. Answers what `db` looked like before, during and after.
        fn force_drain_then_uncordon(
            &mut self,
            node: &'static str,
            reboots: bool,
        ) -> [HomeView; 3] {
            let before = self.view();
            let refused = self.inner.apply_request(&RaftRequest::DrainStart {
                node_id: node.into(),
                set_by: "alice".into(),
                started_at_unix_secs: 50,
                timeout_secs: 600,
                force: true,
                move_volumes: false,
            });
            assert!(refused.is_none(), "{refused:?}");
            self.settle();
            let during = self.view();
            if reboots {
                self.rebooted = Some(node);
            }
            let refused = self.inner.apply_request(&RaftRequest::Uncordon {
                node_id: node.into(),
                reason: crate::cluster::cordon::CordonReason::Operator,
            });
            assert!(refused.is_none(), "{refused:?}");
            assert!(
                self.inner.state.drains.is_empty(),
                "the uncordon ends the drain"
            );
            assert!(!self.inner.state.cordons.is_cordoned(node));
            self.settle();
            let after = self.view();
            [before, during, after]
        }
    }

    fn home_view(placed: &[(&str, u32)], last: &[&str]) -> HomeView {
        HomeView {
            placed: placed
                .iter()
                .map(|(node, ordinal)| ((*node).to_string(), *ordinal))
                .collect(),
            last_placed_nodes: last.iter().map(|node| (*node).to_string()).collect(),
        }
    }

    /// `db` has a managed volume and a replica on each of
    /// `a` and `b`; a third node `c` has room for one. `relish drain --force
    /// a` stops the replica on `a`, whose data stays there. While the drain
    /// lasts it starts nowhere else, and after `relish uncordon a` it is
    /// back on `a`, under its own ordinal: never on `c`, where it would
    /// start on an empty volume.
    #[test]
    fn a_forced_drain_of_one_of_two_volume_replicas_keeps_its_home_when_another_node_has_room() {
        let mut probe = HomeProbe::new(&["a", "b"], &[("a", 4000), ("b", 4000), ("c", 4000)]);
        let [before, during, after] = probe.force_drain_a_then_uncordon();
        assert_eq!(before, home_view(&[("a", 0), ("b", 1)], &["a", "b"]));
        assert_eq!(
            during,
            home_view(&[("b", 1)], &["a", "b"]),
            "stopped on a, started nowhere else while the drain lasts, and a is still a home"
        );
        assert_eq!(
            after.placed,
            [("a".to_string(), 0), ("b".to_string(), 1)],
            "the drained replica comes back to its home, a"
        );
        assert_eq!(after.last_placed_nodes, ["a", "b"]);
    }

    /// As above, but no other node has room for the
    /// replica: `a` and `b` fit one each, and `c` is too small.
    #[test]
    fn a_forced_drain_of_one_of_two_volume_replicas_keeps_its_home_when_no_other_node_has_room() {
        let mut probe = HomeProbe::new(&["a", "b"], &[("a", 1500), ("b", 1500), ("c", 500)]);
        let [before, during, after] = probe.force_drain_a_then_uncordon();
        assert_eq!(before, home_view(&[("a", 0), ("b", 1)], &["a", "b"]));
        assert_eq!(during, home_view(&[("b", 1)], &["a", "b"]));
        assert_eq!(after.placed, [("a".to_string(), 0), ("b".to_string(), 1)]);
        assert_eq!(after.last_placed_nodes, ["a", "b"]);
    }

    /// The same with the drained home holding the higher ordinal,
    /// so the result doesn't hang on which replica is drained.
    #[test]
    fn a_forced_drain_of_the_second_volume_replica_keeps_its_home_when_another_node_has_room() {
        let mut probe = HomeProbe::new(&["b", "a"], &[("a", 4000), ("b", 4000), ("c", 4000)]);
        let [before, during, after] = probe.force_drain_a_then_uncordon();
        assert_eq!(before, home_view(&[("b", 0), ("a", 1)], &["b", "a"]));
        assert_eq!(during, home_view(&[("b", 0)], &["b", "a"]));
        assert_eq!(after.placed, [("b".to_string(), 0), ("a".to_string(), 1)]);
        assert_eq!(after.last_placed_nodes, ["b", "a"]);
    }

    /// The control: with one replica the forced drain leaves no
    /// placement, so the uncordon reads `last_placed_nodes` and the replica
    /// goes home, though `b` and `c` have room.
    #[test]
    fn a_forced_drain_of_a_one_replica_volume_app_keeps_its_home_when_another_node_has_room() {
        let mut probe = HomeProbe::new(&["a"], &[("a", 4000), ("b", 4000), ("c", 4000)]);
        let [before, during, after] = probe.force_drain_a_then_uncordon();
        assert_eq!(before, home_view(&[("a", 0)], &["a"]));
        assert_eq!(
            during,
            home_view(&[], &["a"]),
            "stopped; its home is remembered"
        );
        assert_eq!(after, home_view(&[("a", 0)], &["a"]));
    }

    /// The first set-up again, where the spare node's name sorts before
    /// the drained home's. Every node scores the same, and the scheduler
    /// breaks a tie by node id, so this is the case where nothing but the
    /// home itself can bring the replica back to `z`.
    #[test]
    fn a_forced_drain_of_one_of_two_volume_replicas_keeps_its_home_when_another_node_sorts_first() {
        let mut probe = HomeProbe::new(&["z", "b"], &[("b", 4000), ("c", 4000), ("z", 4000)]);
        let [before, during, after] = probe.force_drain_then_uncordon("z", false);
        assert_eq!(before, home_view(&[("z", 0), ("b", 1)], &["z", "b"]));
        assert_eq!(during, home_view(&[("b", 1)], &["z", "b"]));
        assert_eq!(
            after.placed,
            [("z".to_string(), 0), ("b".to_string(), 1)],
            "the drained replica comes back to its home, z, not to c"
        );
        assert_eq!(after.last_placed_nodes, ["z", "b"]);
    }

    /// The first set-up again, where the drained node was rebooted, which
    /// is what a drain is usually for. It reports ten minutes of uptime and
    /// the spare node a day, so the spare scores higher.
    #[test]
    fn a_forced_drain_of_one_of_two_volume_replicas_keeps_its_home_when_its_node_rebooted() {
        let mut probe = HomeProbe::new(&["a", "b"], &[("a", 4000), ("b", 4000), ("c", 4000)]);
        let [before, during, after] = probe.force_drain_then_uncordon("a", true);
        assert_eq!(before, home_view(&[("a", 0), ("b", 1)], &["a", "b"]));
        assert_eq!(during, home_view(&[("b", 1)], &["a", "b"]));
        assert_eq!(
            after.placed,
            [("a".to_string(), 0), ("b".to_string(), 1)],
            "the drained replica comes back to its home, a, not to c"
        );
        assert_eq!(after.last_placed_nodes, ["a", "b"]);
    }

    /// The first set-up again, where the spare node is bigger than the
    /// home, so it is the emptier one and scores higher.
    #[test]
    fn a_forced_drain_of_one_of_two_volume_replicas_keeps_its_home_when_another_node_is_emptier() {
        let mut probe = HomeProbe::new(&["a", "b"], &[("a", 4000), ("b", 4000), ("c", 16000)]);
        let [before, during, after] = probe.force_drain_a_then_uncordon();
        assert_eq!(before, home_view(&[("a", 0), ("b", 1)], &["a", "b"]));
        assert_eq!(during, home_view(&[("b", 1)], &["a", "b"]));
        assert_eq!(
            after.placed,
            [("a".to_string(), 0), ("b".to_string(), 1)],
            "the drained replica comes back to its home, a, not to c"
        );
        assert_eq!(after.last_placed_nodes, ["a", "b"]);
    }

    /// A second control: one replica on a rebooted home, with a
    /// bigger spare node. The home is read from `last_placed_nodes`, so the
    /// score doesn't come into it.
    #[test]
    fn a_forced_drain_of_a_one_replica_volume_app_keeps_its_home_when_its_node_rebooted() {
        let mut probe = HomeProbe::new(&["a"], &[("a", 4000), ("b", 4000), ("c", 16000)]);
        let [before, during, after] = probe.force_drain_then_uncordon("a", true);
        assert_eq!(before, home_view(&[("a", 0)], &["a"]));
        assert_eq!(during, home_view(&[], &["a"]));
        assert_eq!(after, home_view(&[("a", 0)], &["a"]));
    }

    impl HomeProbe {
        fn apply(&mut self, request: RaftRequest) {
            let response = self.inner.apply_request(&request);
            assert!(
                !matches!(response, Some(CouncilResponse::Refused { .. })),
                "{response:?}"
            );
        }

        /// `relish drain --force <node>` and the passes after it.
        fn force_drain(&mut self, node: &str) {
            self.apply(drain_start(node, "alice", 600, true));
            self.settle();
        }

        /// `relish uncordon <node>` and the passes after it.
        fn uncordon(&mut self, node: &str) {
            self.apply(uncordon(node, CordonReason::Operator));
            self.settle();
        }

        /// Apply `db` with `replicas`, and the passes after it.
        fn scale(&mut self, replicas: u32) {
            let mut spec = self.inner.state.apps[&self.db].clone();
            spec.replicas = crate::config::types::Replicas::Fixed(replicas);
            self.apply(RaftRequest::AppSpec {
                app_id: self.db.clone(),
                spec: Box::new(spec),
            });
            self.settle();
        }

        /// Apply `db` with its managed volume, or without one, and the
        /// passes after it.
        fn set_volume(&mut self, volume: bool) {
            let mut spec = self.inner.state.apps[&self.db].clone();
            spec.volumes = if volume {
                vec![crate::config::types::VolumeSpec {
                    path: "/data".into(),
                    source: None,
                    size: None,
                    holds_devices: false,
                }]
            } else {
                Vec::new()
            };
            self.apply(RaftRequest::AppSpec {
                app_id: self.db.clone(),
                spec: Box::new(spec),
            });
            self.settle();
        }

        /// The leader's row for `db`, with every node but `away` live, after
        /// one more pass.
        fn row(&self) -> crate::bun::diagnostics::DesiredAppEvidence {
            let live = self
                .nodes
                .iter()
                .filter(|(name, _)| self.away != Some(*name))
                .map(|(name, _)| (*name).to_string())
                .collect();
            let look = crate::cluster::home_problem::LastLook::new(
                1,
                std::time::Instant::now(),
                self.plan().home_problems,
                None,
            );
            let mut known = crate::bun::api::LeaderKnowledge::default();
            known.look_at_homes = Some(std::sync::Arc::new(look));
            crate::bun::api::council_app_evidence(&self.inner.state, Some(&live), &known).remove(0)
        }

        /// The node out of the cluster that `db`'s row says it waits for;
        /// `None` when it says nothing is wrong.
        fn home_gone(&self) -> Option<String> {
            use crate::cluster::home_problem::{HomeProblemCode, VolumeHomeProblem};
            match self.row().volume_home_problem {
                VolumeHomeProblem::None => None,
                VolumeHomeProblem::Problem(problem) if problem.code == HomeProblemCode::Away => {
                    Some(problem.node)
                }
                other => panic!("neither away nor fine: {other:?}"),
            }
        }

        /// Who has a claim on the copy of `db`'s volume that `node` holds.
        fn ownership(&self, node: &str) -> crate::bun::volume_retirement::VolumeOwnership {
            crate::bun::volume_retirement::volume_ownership(
                &[self.row()],
                node,
                "default",
                "db",
                "/data",
            )
        }
    }

    const THREE_NODES: [(&str, u64); 3] = [("a", 4000), ("b", 4000), ("c", 16000)];

    /// #3488: while a forced drain holds one of two replicas stopped, its
    /// copy of the volume isn't orphaned, and removing it is refused.
    #[test]
    fn a_force_drained_replicas_volume_is_not_orphaned_while_another_replica_runs() {
        use crate::bun::volume_retirement::{Unclaimed, VolumeClaim, VolumeOwnership};
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        assert_eq!(probe.row().volume_homes, ["a", "b"]);
        assert_eq!(
            probe.ownership("a"),
            VolumeOwnership::Claimed(VolumeClaim::KeptForRestart { node: "a".into() })
        );
        // A scale-down retires the stopped replica, and then it is.
        probe.scale(1);
        assert!(matches!(
            probe.ownership("a"),
            VolumeOwnership::Unclaimed(Unclaimed::LeftBehind { .. })
        ));
    }

    /// #3488: a council recovered in the middle of the drain holds the
    /// drained home too, so a node that came back under its name on an
    /// empty disk doesn't start the replica on an empty volume.
    #[test]
    fn a_recovery_during_a_forced_drain_holds_the_drained_home() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.inner.state.enter_recovery_epoch(0);
        let both = ["a", "b"].map(|node| (probe.db.clone(), NodeId::new(node)));
        assert_eq!(probe.inner.state.volume_holds, both.into());
        assert_eq!(
            crate::cluster::volume_hold::hold_releases(&probe.inner.state, &Default::default()),
            None,
            "the drained home's hold outlasts the drain"
        );
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("a", 0), ("b", 1)], &["a", "b"]));
    }

    /// The uncordon comes before the drained node is back from its reboot:
    /// the replica waits for it, and a change to where the other one runs
    /// (what a move's activation commits) doesn't make the council forget.
    #[test]
    fn an_uncordoned_home_still_away_is_waited_for_and_not_forgotten() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.away = Some("a");
        assert_eq!(
            probe.home_gone(),
            None,
            "the drain holds the replica, not the node's absence"
        );
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["a", "b"]));
        assert_eq!(probe.home_gone().as_deref(), Some("a"));

        let mut moved = probe.inner.state.scheduling[&probe.db].clone();
        moved[0].node_id = NodeId::new("c");
        probe.apply(RaftRequest::SchedulingDecision(SchedulingDecision {
            app_id: probe.db.clone(),
            placements: moved,
        }));
        assert_eq!(probe.view(), home_view(&[("c", 1)], &["a", "c"]));

        probe.away = None;
        probe.settle();
        assert_eq!(probe.view(), home_view(&[("a", 0), ("c", 1)], &["a", "c"]));
    }

    /// The drained node never comes back. Decommissioning it writes its
    /// volumes off, so the replica starts elsewhere and the node is no
    /// home any more.
    #[test]
    fn decommissioning_a_force_drained_home_releases_its_replica() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.away = Some("a");
        probe.settle();
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["a", "b"]));
        probe.apply(RaftRequest::DecommissionNode {
            node_id: "a".into(),
            retired_by: "operator".into(),
            reason: "disk died".into(),
            retired_at_unix_ms: 20,
            membership_log_id: None,
        });
        assert_eq!(probe.row().volume_homes, ["b"]);
        probe.settle();
        assert_eq!(probe.view(), home_view(&[("c", 0), ("b", 1)], &["c", "b"]));
    }

    /// A scale-down during the drain retires the stopped replica, so its
    /// node is no home any more: the uncordon starts nothing, and a later
    /// scale-up is a new replica, which doesn't wait for that node.
    #[test]
    fn a_scale_down_during_a_forced_drain_gives_up_the_drained_home() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.scale(1);
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["b"]));
        probe.scale(2);
        assert_eq!(probe.view(), home_view(&[("c", 0), ("b", 1)], &["c", "b"]));
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("c", 0), ("b", 1)], &["c", "b"]));

        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.scale(1);
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["b"]));
        // The replica left has ordinal 1, and a stop and a start keep it.
        probe.apply(RaftRequest::AppStop {
            app_id: probe.db.clone(),
        });
        probe.settle();
        probe.scale(1);
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["b"]));
    }

    /// An app without a volume loses the node of its second replica, and no
    /// other node has room, so the replica stays committed there. Then its
    /// spec gains a managed volume. Nothing in the council's state says that
    /// the volume is newer than the node's death, so that placement now
    /// counts as a home, as any volume app's does, and the replica waits for
    /// the node until it's decommissioned. It holds nothing else back.
    #[test]
    fn a_volume_added_after_a_nodes_death_waits_only_with_the_replica_placed_there() {
        let mut probe = HomeProbe::new(&["a", "b"], &[("a", 1500), ("b", 1500), ("c", 500)]);
        probe.set_volume(false);
        probe.away = Some("b");
        probe.settle();
        let stranded = home_view(&[("a", 0), ("b", 1)], &["a", "b"]);
        assert_eq!(probe.view(), stranded);
        probe.set_volume(true);
        probe.nodes[2].1 = 4000;
        probe.settle();
        assert_eq!(probe.view(), stranded);
        assert_eq!(probe.home_gone().as_deref(), Some("b"));
        probe.scale(3);
        assert_eq!(
            probe.view(),
            home_view(&[("a", 0), ("b", 1), ("c", 2)], &["a", "b", "c"])
        );
        probe.apply(RaftRequest::DecommissionNode {
            node_id: "b".into(),
            retired_by: "operator".into(),
            reason: "disk died".into(),
            retired_at_unix_ms: 20,
            membership_log_id: None,
        });
        probe.settle();
        assert_eq!(
            probe.view(),
            home_view(&[("a", 0), ("c", 1), ("c", 2)], &["a", "c", "c"])
        );
    }

    /// A forced drain stops a replica without a volume because no other node
    /// can take it, the node dies, and the app gains a volume. The replica left nothing there, so the uncordon doesn't make
    /// the app wait for that node.
    #[test]
    fn a_replica_drained_without_a_volume_leaves_no_home_for_one_added_later() {
        let mut probe = HomeProbe::new(&["a", "b"], &[("a", 1500), ("b", 1500), ("c", 500)]);
        probe.set_volume(false);
        probe.force_drain("a");
        probe.force_drain("a");
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["b"]));
        probe.away = Some("a");
        probe.set_volume(true);
        assert_eq!(probe.row().volume_homes, ["b"]);
        probe.uncordon("a");
        assert_eq!(probe.home_gone(), None);
        probe.nodes[2].1 = 4000;
        probe.settle();
        assert_eq!(probe.view(), home_view(&[("c", 0), ("b", 1)], &["c", "b"]));
    }

    /// The volume is taken out of the spec and put back while a forced drain
    /// holds a replica stopped on it. The data is still there, so the
    /// replica still goes home. Uncordoned in between, with no volume to go
    /// back to, it's placed by score.
    #[test]
    fn a_volume_removed_and_added_again_during_a_forced_drain_keeps_its_home() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.set_volume(false);
        assert!(probe.row().volume_homes.is_empty());
        // Another decision while the volume is out of the spec.
        probe.scale(3);
        probe.set_volume(true);
        assert_eq!(
            probe.view(),
            home_view(&[("b", 1), ("c", 2)], &["a", "b", "c"])
        );
        probe.uncordon("a");
        assert_eq!(
            probe.view(),
            home_view(&[("a", 0), ("b", 1), ("c", 2)], &["a", "b", "c"])
        );

        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.set_volume(false);
        probe.away = Some("a");
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("c", 0), ("b", 1)], &["c", "b"]));
    }

    /// `relish stop` keeps the whole record, with a managed volume and
    /// without one.
    #[test]
    fn a_stop_keeps_every_home_with_and_without_a_volume() {
        for volume in [true, false] {
            let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
            probe.set_volume(volume);
            probe.apply(RaftRequest::AppStop {
                app_id: probe.db.clone(),
            });
            probe.settle();
            assert_eq!(
                probe.view(),
                home_view(&[], &["a", "b"]),
                "volume: {volume}"
            );
        }
    }

    /// The autoscaler's scale-down gives the drained home up as an apply's
    /// does, in the entry that changes the count.
    #[test]
    fn an_autoscaler_scale_down_during_a_forced_drain_gives_up_the_drained_home() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        let mut spec = probe.inner.state.apps[&probe.db].clone();
        spec.autoscale =
            Some(toml::from_str("metric = \"cpu\"\ntarget = \"50%\"\nmin = 1\nmax = 5\n").unwrap());
        probe.apply(RaftRequest::AppSpec {
            app_id: probe.db.clone(),
            spec: Box::new(spec),
        });
        probe.force_drain("a");
        probe.apply(RaftRequest::AutoscaleOverride {
            app_id: probe.db.clone(),
            replicas: 1,
            reason: "test".into(),
        });
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["b"]));
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["b"]));
    }

    /// A scale-up during the drain adds its replica beside the stopped one,
    /// under an ordinal of its own, and the stopped one still goes home.
    #[test]
    fn a_scale_up_during_a_forced_drain_keeps_the_drained_home() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.scale(3);
        assert_eq!(
            probe.view(),
            home_view(&[("b", 1), ("c", 2)], &["a", "b", "c"])
        );
        probe.uncordon("a");
        assert_eq!(
            probe.view(),
            home_view(&[("a", 0), ("b", 1), ("c", 2)], &["a", "b", "c"])
        );
    }

    /// Stopped and applied again during the drain, the app starts only the
    /// replica the drain doesn't hold, where it was and under its own
    /// ordinal; the other follows at the uncordon.
    #[test]
    fn a_stop_and_apply_during_a_forced_drain_starts_only_the_other_replica() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.apply(RaftRequest::AppStop {
            app_id: probe.db.clone(),
        });
        probe.settle();
        assert_eq!(probe.view(), home_view(&[], &["a", "b"]));
        probe.scale(2);
        assert_eq!(probe.view(), home_view(&[("b", 1)], &["a", "b"]));
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("a", 0), ("b", 1)], &["a", "b"]));
    }

    /// Deleting the app gives up its homes. Applied again under the same
    /// name during the drain, it's a new app, which starts at its full
    /// count elsewhere and stays there at the uncordon.
    #[test]
    fn an_app_deleted_and_applied_again_during_a_forced_drain_has_new_homes() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        let spec = probe.inner.state.apps[&probe.db].clone();
        probe.apply(RaftRequest::AppDelete {
            app_id: probe.db.clone(),
        });
        probe.apply(RaftRequest::AppSpec {
            app_id: probe.db.clone(),
            spec: Box::new(spec),
        });
        probe.settle();
        let placed = probe.view();
        let mut nodes = placed.last_placed_nodes.clone();
        nodes.sort();
        assert_eq!(nodes, ["b", "c"]);
        probe.uncordon("a");
        assert_eq!(probe.view(), placed);
    }

    /// Two homes force-drained one after the other, with a spare that
    /// scores higher: both are remembered, and each replica goes back to
    /// its own, whichever node is uncordoned first.
    #[test]
    fn two_homes_force_drained_in_turn_each_get_their_replica_back() {
        for first in ["a", "b"] {
            let second = if first == "a" { "b" } else { "a" };
            let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
            probe.force_drain("a");
            probe.force_drain("b");
            assert_eq!(probe.view(), home_view(&[], &["a", "b"]));
            probe.uncordon(first);
            let ordinal = u32::from(first == "b");
            assert_eq!(
                probe.view(),
                home_view(&[(first, ordinal)], &["a", "b"]),
                "{first} first"
            );
            probe.uncordon(second);
            assert_eq!(
                probe.view(),
                home_view(&[("a", 0), ("b", 1)], &["a", "b"]),
                "{first} first"
            );
        }
    }

    /// An app with a standby: the forced drain of its home and the uncordon
    /// leave its home, its epoch and its standby's record as they were.
    #[test]
    fn a_forced_drain_of_an_app_with_a_standby_keeps_its_home() {
        let mut probe = HomeProbe::new(&["a"], &THREE_NODES);
        probe.inner = StateMachineInner::default();
        standby_db(&mut probe.inner, "a", true);
        probe.apply(standby_assign(&probe.db, "a", "b"));
        probe.apply(standby_cut(&probe.db, 1, "b", 1));
        probe.settle();
        let standby = probe.inner.state.standbys.clone();
        probe.force_drain("a");
        assert_eq!(probe.view(), home_view(&[], &["a"]));
        probe.uncordon("a");
        assert_eq!(probe.view(), home_view(&[("a", 0)], &["a"]));
        assert_eq!(
            serde_json::to_value(&probe.inner.state.standbys).unwrap(),
            serde_json::to_value(&standby).unwrap()
        );
    }

    /// A daemon set has no home to go back to: a forced drain leaves its
    /// copies and their record alone, and so does the uncordon.
    #[test]
    fn a_forced_drain_leaves_a_daemon_set_with_a_volume_as_it_was() {
        let mut probe = HomeProbe::new(&["a", "b", "c"], &THREE_NODES);
        let mut spec = probe.inner.state.apps[&probe.db].clone();
        spec.replicas = crate::config::types::Replicas::DaemonSet;
        probe.apply(RaftRequest::AppSpec {
            app_id: probe.db.clone(),
            spec: Box::new(spec),
        });
        probe.settle();
        let before = probe.view();
        assert_eq!(before.placed.len(), 3);
        probe.force_drain("a");
        assert_eq!(probe.view(), before);
        assert!(probe.row().volume_homes.is_empty());
        probe.uncordon("a");
        assert_eq!(probe.view(), before);
    }

    /// A volume is one per app and node, so no other replica of the app may
    /// move its own onto a home that waits for its replica.
    #[test]
    fn a_move_onto_a_home_that_waits_for_its_replica_is_refused() {
        let mut probe = HomeProbe::new(&["a", "b"], &THREE_NODES);
        probe.force_drain("a");
        probe.away = Some("a");
        probe.uncordon("a");
        let reason = refusal(
            probe
                .inner
                .apply_request(&move_request(&probe.db, 1, "b", "a")),
        );
        assert!(reason.contains("managed volume"), "{reason}");
        probe.apply(move_request(&probe.db, 1, "b", "c"));
    }
}
