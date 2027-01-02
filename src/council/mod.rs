pub mod admission;
pub mod append_gate;
/// Raft consensus for the council (3–7 nodes).
///
/// The council is a small group of nodes that replicate desired state
/// (app specs, scheduling decisions, configuration) using the Raft
/// protocol. While Mustard gossip runs on all nodes for membership
/// and failure detection, Raft runs only on council members for
/// strong consistency.
///
/// We wrap the `openraft` crate with three adapter implementations:
/// - `MemLogStore` — in-memory Raft log storage
/// - `CouncilStateMachine` — applies entries to desired cluster state
/// - `InMemoryRaftRouter` — in-memory network for testing
pub mod apply;
pub mod backup;
pub(crate) mod connection_pool;
pub mod divergence;
pub mod durable_log;
pub mod fence;
pub mod handover;
pub mod log_store;
pub mod network;
pub mod node;
pub mod owner;
pub mod proof;
pub mod recovery;
pub(crate) mod recovery_storage;
pub mod return_hold;
pub mod selection;
pub mod state_machine;
pub mod term_contacts;
pub mod types;

pub use apply::{config_to_desired_writes, config_to_leased_writes};
pub use node::{CouncilNode, LEADER_CONFIRMATION};
pub use selection::{
    CouncilSelectionConfig, CouncilSize, CouncilSizeError, select_council_candidates,
};
pub use state_machine::SnapshotStoreError;
pub use types::{
    CouncilConfig, CouncilNodeInfo, CouncilResponse, DesiredState, RaftRequest, TypeConfig,
};

/// How long a test waits for a council to elect, or for a follower to learn
/// its leader. That takes milliseconds, and a re-election one or two
/// election timeouts, but a busy host stretches both, so the bound only
/// catches a council that never elects (#2955).
#[cfg(test)]
pub(crate) const ELECTION_HANG_GUARD: std::time::Duration = std::time::Duration::from_secs(60);

/// Wait until `node`, a council that has just initialised itself as its
/// only voter, leads. Missing [`ELECTION_HANG_GUARD`] panics here, rather
/// than surfacing later as a confusing refused write.
#[cfg(test)]
pub(crate) async fn wait_until_leading(node: &CouncilNode) {
    let deadline = tokio::time::Instant::now() + ELECTION_HANG_GUARD;
    while !node.is_leader().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the single-voter council never became leader"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Validate the snapshot/log purge boundary before Raft starts.
///
/// Once the durable log purges its compacted prefix, the persisted snapshot
/// is the only copy of that state. A log that records a purge past what the
/// loaded snapshot covers (or with no snapshot at all) cannot be
/// reconstructed, so startup must refuse rather than silently boot with a
/// gap in the applied state (CP3).
// openraft's `StorageError` inside `SnapshotStoreError` is large but dictated
// by the crate; boxing it here buys nothing.
#[allow(clippy::result_large_err)]
pub async fn validate_purge_boundary(
    log_store: &durable_log::DurableLogStore,
    state_machine: &state_machine::CouncilStateMachine,
) -> Result<(), SnapshotStoreError> {
    let Some(purged) = log_store.last_purged_log_id()? else {
        return Ok(());
    };
    match state_machine.snapshot_last_applied().await {
        Some(applied) if applied.index >= purged.index => Ok(()),
        Some(applied) => Err(SnapshotStoreError::PurgedBeyondSnapshot {
            purged_index: purged.index,
            snapshot_index: applied.index,
        }),
        None => Err(SnapshotStoreError::PurgedWithoutSnapshot {
            purged_index: purged.index,
        }),
    }
}

/// Errors from the council subsystem.
#[derive(Debug, thiserror::Error)]
pub enum CouncilError {
    #[error("raft fatal: {0}")]
    Fatal(String),
    /// A write reached a follower. `leader` is the leader's node name, when
    /// this node knows it.
    #[error("not the leader{}", match leader {
        Some(name) => format!(" (the leader is {name})"),
        None => ", and no leader is known".to_string(),
    })]
    ForwardToLeader { leader: Option<String> },
    #[error("raft initialisation failed: {0}")]
    InitError(String),
    #[error("raft write failed: {0}")]
    WriteFailed(String),
    /// A write too large to replicate, refused before it reached the log
    /// (#2370).
    #[error("raft write refused: the request is {bytes} bytes, over the {limit}-byte entry limit")]
    EntryTooLarge { bytes: usize, limit: usize },
    /// A write didn't commit within its deadline. It may still commit:
    /// the caller has to check, or repeat an idempotent write.
    #[error("raft write outcome unknown: not committed within {waited:?}")]
    WriteTimedOut { waited: std::time::Duration },
    #[error("linearizable read failed: {0}")]
    ReadFailed(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("security operation failed: {0}")]
    SecurityError(String),
    /// This node's council was replaced by `relish council recover` (#424).
    #[error(
        "this node is fenced: its council (recovery epoch {epoch}) was replaced by a recovery at \
         epoch {newer_epoch}; re-enrol it with a fresh data directory"
    )]
    Fenced { epoch: u64, newer_epoch: u64 },
    /// Two recoveries landed on this node's epoch (#694).
    #[error(
        "this node is fenced: another council claims its recovery epoch {epoch} from a different \
         recovery (a split); recover one side again with `relish council recover` and re-enrol \
         the other"
    )]
    Split { epoch: u64 },
    /// EXPERIMENT: this node applied an entry its council replaced.
    #[error(
        "this node is fenced: it applied log entry {}, and its council replaced it with {}, so \
         its state is no longer the council's; keep a copy of its data directory (it may hold the \
         only copy of an accepted change), then re-enrol it",
        .0.ours, .0.theirs
    )]
    Diverged(divergence::Divergence),
    /// A voter campaigned to take over leadership, and nobody but the
    /// previous leader led before the deadline (#755).
    #[error("leadership did not move off {previous} within {waited:?}")]
    HandoverTimedOut {
        previous: String,
        waited: std::time::Duration,
    },
}

#[cfg(test)]
mod tests {
    use openraft::storage::{RaftLogStorage, RaftStateMachine};
    use openraft::{CommittedLeaderId, EntryPayload, LogId, RaftSnapshotBuilder};

    use super::durable_log::DurableLogStore;
    use super::state_machine::CouncilStateMachine;
    use super::*;

    fn log_id(term: u64, index: u64) -> LogId<u64> {
        LogId::new(CommittedLeaderId::new(term, 0), index)
    }

    fn blank_entry(term: u64, index: u64) -> openraft::Entry<TypeConfig> {
        openraft::Entry {
            log_id: log_id(term, index),
            payload: EntryPayload::Blank,
        }
    }

    /// A durable log store purged up to `index`.
    async fn purged_log_store(dir: &std::path::Path, index: u64) -> DurableLogStore {
        let mut store = DurableLogStore::open(dir.join("log.redb")).unwrap();
        store.purge(log_id(1, index)).await.unwrap();
        store
    }

    /// A state machine whose snapshot covers up to `index` (None = no snapshot).
    async fn snapshotted_state_machine(index: Option<u64>) -> CouncilStateMachine {
        let mut sm = CouncilStateMachine::new();
        if let Some(index) = index {
            sm.apply(vec![blank_entry(1, index)]).await.unwrap();
            let mut builder = sm.get_snapshot_builder().await;
            builder.build_snapshot().await.unwrap();
        }
        sm
    }

    #[tokio::test]
    async fn purge_boundary_accepts_fresh_stores() {
        let dir = tempfile::tempdir().unwrap();
        let log = DurableLogStore::open(dir.path().join("log.redb")).unwrap();
        let sm = snapshotted_state_machine(None).await;
        assert!(validate_purge_boundary(&log, &sm).await.is_ok());
    }

    #[tokio::test]
    async fn purge_boundary_accepts_a_snapshot_covering_the_purged_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let log = purged_log_store(dir.path(), 3).await;
        let sm = snapshotted_state_machine(Some(5)).await;
        assert!(validate_purge_boundary(&log, &sm).await.is_ok());
    }

    #[tokio::test]
    async fn purge_boundary_rejects_a_missing_snapshot_after_compaction() {
        // The log says entries up to 3 were compacted away, but there is no
        // snapshot holding that state: nothing can reconstruct it, so
        // startup must refuse instead of booting empty.
        let dir = tempfile::tempdir().unwrap();
        let log = purged_log_store(dir.path(), 3).await;
        let sm = snapshotted_state_machine(None).await;
        let err = validate_purge_boundary(&log, &sm).await.unwrap_err();
        assert!(
            matches!(
                err,
                SnapshotStoreError::PurgedWithoutSnapshot { purged_index: 3 }
            ),
            "expected purged-without-snapshot, got: {err}"
        );
    }

    #[tokio::test]
    async fn purge_boundary_rejects_a_stale_snapshot_after_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let log = purged_log_store(dir.path(), 5).await;
        let sm = snapshotted_state_machine(Some(3)).await;
        let err = validate_purge_boundary(&log, &sm).await.unwrap_err();
        assert!(
            matches!(
                err,
                SnapshotStoreError::PurgedBeyondSnapshot {
                    purged_index: 5,
                    snapshot_index: 3
                }
            ),
            "expected purged-beyond-snapshot, got: {err}"
        );
    }
}
