//! How many of the leader's AppendEntries a follower lets into Raft at once
//! (#2888).
//!
//! openraft gives each AppendEntries the leader's heartbeat interval,
//! 150 ms, to come back, then drops it and sends the same batch again on a
//! new connection. A follower hands every request it reads to its Raft core
//! through an unbounded queue, and the core works through them one at a
//! time, waiting on each log write. While a write is stuck (a slow disk,
//! the soak's `node-slow-fsync`), the leader's retries pile up in that
//! queue, each with its own copy of the batch: a three-minute stall queued
//! hundreds of copies and cost the follower 60-130 MiB, which glibc then
//! kept.
//!
//! Dropping the request on our side doesn't take it back out of openraft's
//! queue, so the gate counts a request as inside Raft until Raft has
//! answered it, not until the connection that brought it gives up. It
//! admits [`APPENDS_IN_RAFT`]: the one the core is working on and a few
//! behind it, so the core never waits for the network between two batches
//! and a log write that's merely slow (a busy disk taking 300 ms over a
//! 150 ms deadline) doesn't turn the leader away. At most four batches of
//! at most `LOG_READ_BUDGET_BYTES` (4 MiB) each is a bound a 2 GiB node can
//! afford; hundreds weren't.
//!
//! Heartbeats (appends with no entries) have [`HEARTBEATS_IN_RAFT`] slots
//! of their own, so batches can't crowd them out. One costs a few hundred
//! bytes, and it's what tells a follower whose write has just landed that
//! the leader is still there. On the VM, a follower that turned heartbeats
//! away along with batches started an election and bumped the term.
//!
//! The server closes any other append at once, unanswered. The leader reads
//! that as an unreachable peer, backs off briefly and sends again, which is
//! what it does for a peer that's down: nothing is lost, because the
//! leader keeps every entry until a follower acknowledges it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use openraft::Raft;
use openraft::error::{Infallible, RaftError};
use openraft::raft::{AppendEntriesRequest, AppendEntriesResponse};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::divergence::Divergence;
use super::types::TypeConfig;

/// How many AppendEntries one follower lets into Raft at once: one being
/// written and up to three waiting behind it.
pub const APPENDS_IN_RAFT: usize = 4;

/// How many heartbeats one follower lets into Raft at once, beside the
/// batches.
pub const HEARTBEATS_IN_RAFT: usize = 2;

/// The follower's limit on AppendEntries inside Raft. Cheap to clone; every
/// clone shares the same limit, so one gate serves all of a listener's
/// connections.
#[derive(Debug, Clone)]
pub struct AppendGate {
    slots: Arc<Semaphore>,
    heartbeats: Arc<Semaphore>,
    /// Appends turned away since the last one let in, for the log line
    /// that reports them.
    refused: Arc<AtomicU64>,
}

impl Default for AppendGate {
    fn default() -> Self {
        Self::new(APPENDS_IN_RAFT)
    }
}

/// A place inside Raft for one append, held until Raft answers it.
#[derive(Debug)]
pub struct AppendSlot {
    _permit: OwnedSemaphorePermit,
}

impl AppendGate {
    /// A gate letting `limit` appends into Raft at once.
    pub fn new(limit: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(limit)),
            heartbeats: Arc::new(Semaphore::new(HEARTBEATS_IN_RAFT)),
            refused: Arc::new(AtomicU64::new(0)),
        }
    }

    /// A slot for one more append carrying entries, or `None` when Raft
    /// already holds the limit. The first append let in after some were
    /// refused reports how many on stderr: one line per stall, not one per
    /// retry.
    pub fn try_enter(&self) -> Option<AppendSlot> {
        self.enter(&self.slots)
    }

    /// A slot for one more heartbeat (an append with no entries), from the
    /// heartbeats' own [`HEARTBEATS_IN_RAFT`].
    pub fn try_enter_heartbeat(&self) -> Option<AppendSlot> {
        self.enter(&self.heartbeats)
    }

    fn enter(&self, slots: &Arc<Semaphore>) -> Option<AppendSlot> {
        match slots.clone().try_acquire_owned() {
            Ok(permit) => {
                let refused = self.refused.swap(0, Ordering::Relaxed);
                if refused > 0 {
                    crate::diag!(
                        "raft: refused {refused} of the leader's appends while earlier ones \
                         waited on this node's log write"
                    );
                }
                Some(AppendSlot { _permit: permit })
            }
            Err(_) => {
                self.refused.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }
}

/// Hand `request` to `raft` in `slot`, and wait for the answer.
///
/// EXPERIMENT: first compares the request with what this member committed
/// ([`super::divergence`]); one that contradicts it never reaches Raft.
///
/// The request runs on a task of its own that keeps the slot until Raft
/// answers, so a caller that gives up (the connection's deadline) frees
/// the slot only when Raft is done with the request, not before.
pub async fn append_in_slot(
    raft: &Raft<TypeConfig>,
    request: AppendEntriesRequest<TypeConfig>,
    slot: AppendSlot,
) -> Option<Result<Result<AppendEntriesResponse<u64>, RaftError<u64, Infallible>>, Divergence>> {
    let raft = raft.clone();
    let task = tokio::spawn(async move {
        let answer = match super::divergence::check_append(&raft, &request).await {
            Some(divergence) => Err(divergence),
            None => Ok(raft.append_entries(request).await),
        };
        drop(slot);
        answer
    });
    // A join error means the runtime is shutting down.
    task.await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_lets_in_its_limit_and_refuses_the_rest() {
        let gate = AppendGate::default();
        let slots: Vec<_> = (0..APPENDS_IN_RAFT).map(|_| gate.try_enter()).collect();
        assert!(slots.iter().all(Option::is_some));
        assert!(gate.try_enter().is_none());
        assert_eq!(gate.slots.available_permits(), 0);
    }

    #[test]
    fn a_slot_returns_to_the_gate_when_dropped() {
        let gate = AppendGate::new(2);
        let first = gate.try_enter();
        let _second = gate.try_enter();
        assert!(gate.try_enter().is_none());
        drop(first);
        assert_eq!(gate.slots.available_permits(), 1);
        assert!(gate.try_enter().is_some());
    }

    #[test]
    fn clones_share_one_limit() {
        let gate = AppendGate::new(2);
        let other = gate.clone();
        let _first = gate.try_enter();
        let _second = other.try_enter();
        assert!(gate.try_enter().is_none());
        assert!(other.try_enter().is_none());
    }

    #[test]
    fn heartbeats_have_slots_of_their_own() {
        let gate = AppendGate::new(1);
        let _batch = gate.try_enter();
        assert!(gate.try_enter().is_none());
        let heartbeats: Vec<_> = (0..HEARTBEATS_IN_RAFT)
            .map(|_| gate.try_enter_heartbeat())
            .collect();
        assert!(heartbeats.iter().all(Option::is_some));
        assert!(gate.try_enter_heartbeat().is_none());
    }

    #[test]
    fn refusals_are_counted_until_the_next_append_gets_in() {
        let gate = AppendGate::new(1);
        let held = gate.try_enter();
        assert!(gate.try_enter().is_none());
        assert!(gate.try_enter().is_none());
        assert_eq!(gate.refused.load(Ordering::Relaxed), 2);
        drop(held);
        assert!(gate.try_enter().is_some());
        assert_eq!(gate.refused.load(Ordering::Relaxed), 0);
    }
}
