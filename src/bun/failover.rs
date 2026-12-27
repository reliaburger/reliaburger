//! The leader's failover loop (#2114), and the one way a failover is
//! written, for the loop and for `relish volumes failover` alike.
//!
//! Every node runs [`run_failover_leader`]; only the leader acts. Each round
//! it proves it leads, settles the failovers it proposed whose outcome it
//! didn't learn ([`PendingFailovers`]), then asks
//! [`crate::standby::failover::decide`] which standby-protected apps to fail
//! over: their home Dead in gossip for `failover_after` by this leader's own
//! count, silent for the writer lease and its margin by this leader's
//! memory of its grants, with the leader's quorum just proved and a standby
//! alive holding a whole cut. Then [`commit`] writes each.
//!
//! [`commit`] keeps the order spike F1 and the review of #3263 require:
//! under the contacts lock, check the silence and start refusing the
//! replica's renewals in one step; let the lock go; write the entry and
//! wait for this node to apply it; take the lock again to end the
//! refusals. An outcome the write doesn't tell (a timeout, a lost
//! leadership) keeps refusing until a later round learns it.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::council::node::CouncilNode;
use crate::council::types::{CouncilResponse, RaftRequest};
use crate::meat::NodeId;
use crate::moves::writer_lease::{FailoverOutcome, FailoverTimings};
use crate::mustard::membership::MembershipSnapshot;
use crate::mustard::state::NodeState;
use crate::standby::failover::{Candidate, FailoverChange};

/// How often the leader looks for apps to fail over. The waits it counts
/// are minutes long; a couple of seconds is all the precision they need.
pub const ROUND_EVERY: Duration = Duration::from_secs(2);

/// How long the leader waits for a failover's write before it treats the
/// outcome as unknown.
pub const WRITE_WITHIN: Duration = Duration::from_secs(5);

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// When this leader first saw each home dead in gossip, in memory: a new
/// leader starts counting again, which only delays a failover.
#[derive(Debug, Default)]
pub struct HomeWatch {
    since: HashMap<NodeId, Instant>,
}

impl HomeWatch {
    /// How long each of `homes` has been dead (not `Alive` or `Suspect` in
    /// `not_dead`) as of `now`, counting from this leader's first sight;
    /// `None` for a home that isn't.
    pub fn dead_for(
        &mut self,
        homes: &BTreeSet<NodeId>,
        not_dead: &BTreeSet<NodeId>,
        now: Instant,
    ) -> HashMap<NodeId, Duration> {
        self.since
            .retain(|node, _| homes.contains(node) && !not_dead.contains(node));
        homes
            .iter()
            .filter(|node| !not_dead.contains(*node))
            .map(|node| {
                let since = *self.since.entry(node.clone()).or_insert(now);
                (node.clone(), now.saturating_duration_since(since))
            })
            .collect()
    }

    /// Forget every count: this node stopped leading.
    pub fn clear(&mut self) {
        self.since.clear();
    }
}

/// Write `change`, a failover the caller has decided on, keeping the
/// writer lease's order. `bound` is the silence the replica must have had
/// from this leader: the lease and its margin for the leader's own
/// decision, zero for an operator's word that the home is off. Returns the
/// outcome, or why it didn't start.
pub async fn commit(
    council: &CouncilNode,
    change: FailoverChange,
    bound: Duration,
) -> Result<FailoverOutcome, String> {
    let replica = change.replica();
    let term = council.current_term();
    {
        let mut contacts = council.writer_contacts().lock().await;
        contacts.observe_term(term, Instant::now());
        if !contacts.try_begin_failover(&replica, Instant::now(), bound) {
            return Err(if contacts.failing_over(&replica) {
                format!("a failover of {replica} is already being committed")
            } else {
                format!(
                    "{} renewed {replica}'s writer lease within the last {}s, so it may still \
                     be writing",
                    change.from,
                    bound.as_secs()
                )
            });
        }
    }
    // The lock is free while the entry commits: every renewal of the
    // replica is refused as failing over meanwhile.
    let written = council
        .write_within(
            WRITE_WITHIN,
            RaftRequest::Failover(Box::new(change.clone())),
        )
        .await;
    let (outcome, said) = match written {
        Ok(CouncilResponse::Refused { reason }) => (FailoverOutcome::Refused, Some(reason)),
        Ok(_) => (FailoverOutcome::Applied, None),
        Err(error) => (FailoverOutcome::Unknown, Some(error.to_string())),
    };
    {
        let mut contacts = council.writer_contacts().lock().await;
        let mut pending = council.pending_failovers().lock().await;
        pending.settle(
            &mut contacts,
            &replica,
            change.clone(),
            term,
            outcome,
            Instant::now(),
        );
    }
    match (outcome, said) {
        (FailoverOutcome::Refused, Some(reason)) => Err(format!("the council refused: {reason}")),
        (outcome, said) => {
            if let Some(said) = said {
                crate::diag!(
                    "failover: {replica}'s failover to {} may or may not have committed \
                     ({said}); its lease stays refused until that's known",
                    change.to
                );
            }
            Ok(outcome)
        }
    }
}

/// Settle the failovers this node proposed whose outcome it didn't learn,
/// after it has just proved it leads, and propose again the ones of this
/// term that have waited long.
async fn settle_pending(council: &CouncilNode) {
    if council.pending_failovers().lock().await.is_empty() {
        return;
    }
    let term = council.current_term();
    // Read after the proof: every entry committed before this term is
    // applied here, so "not applied" in a later term means never.
    let state = council.read_desired(Clone::clone).await;
    let retries = {
        let mut contacts = council.writer_contacts().lock().await;
        let mut pending = council.pending_failovers().lock().await;
        contacts.observe_term(term, Instant::now());
        pending.resolve(
            &mut contacts,
            term,
            |change| change.applied_in(&state),
            Instant::now(),
        )
    };
    for (replica, change) in retries {
        let written = council
            .write_within(
                WRITE_WITHIN,
                RaftRequest::Failover(Box::new(change.clone())),
            )
            .await;
        let outcome = match written {
            Ok(CouncilResponse::Refused { .. }) => FailoverOutcome::Refused,
            Ok(_) => FailoverOutcome::Applied,
            Err(_) => FailoverOutcome::Unknown,
        };
        let mut contacts = council.writer_contacts().lock().await;
        let mut pending = council.pending_failovers().lock().await;
        pending.settle(
            &mut contacts,
            &replica,
            change,
            term,
            outcome,
            Instant::now(),
        );
    }
}

/// Run the leader's failover loop until `shutdown`, with `timings` (the
/// product's defaults, or a test's shorter `failover_after`).
pub async fn run_failover_leader(
    council: Arc<CouncilNode>,
    membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    timings: FailoverTimings,
    shutdown: CancellationToken,
) {
    let mut interval = tokio::time::interval(ROUND_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut watch = HomeWatch::default();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        // The proof is the quorum the decision needs, and it waits until
        // this node has applied everything committed before its term. A
        // background loop: a round followers answer late skips a tick (#1393).
        if !council.is_leader().await {
            watch.clear();
            continue;
        }
        settle_pending(&council).await;
        let members: Vec<MembershipSnapshot> = membership_rx.borrow().clone();
        leader_round(&council, &members, &timings, &mut watch).await;
    }
}

/// One round, once this node has proved it leads.
pub async fn leader_round(
    council: &CouncilNode,
    members: &[MembershipSnapshot],
    timings: &FailoverTimings,
    watch: &mut HomeWatch,
) {
    let (changes, in_flight) = council
        .read_desired(|state| {
            (
                crate::standby::failover::candidates(state, true),
                crate::standby::failover::in_flight(state),
            )
        })
        .await;
    if changes.is_empty() {
        watch.clear();
        return;
    }
    let not_dead: BTreeSet<NodeId> = members
        .iter()
        .filter(|member| matches!(member.state, NodeState::Alive | NodeState::Suspect))
        .map(|member| member.node_id.clone())
        .collect();
    let alive: BTreeSet<NodeId> = members
        .iter()
        .filter(|member| member.state == NodeState::Alive)
        .map(|member| member.node_id.clone())
        .collect();
    let homes: BTreeSet<NodeId> = changes.iter().map(|change| change.from.clone()).collect();
    let now = Instant::now();
    let dead = watch.dead_for(&homes, &not_dead, now);
    let (candidates, waiting) = {
        let mut contacts = council.writer_contacts().lock().await;
        contacts.observe_term(council.current_term(), now);
        let pending = council.pending_failovers().lock().await;
        let candidates: Vec<Candidate> = changes
            .into_iter()
            .filter(|change| !pending.is_pending(&change.replica()))
            .map(|change| Candidate {
                home_dead_for: dead.get(&change.from).copied(),
                home_silence: contacts.silence(&change.replica(), now),
                standby_alive: alive.contains(&change.to),
                change,
            })
            .collect();
        (candidates, pending.len())
    };
    let decided = crate::standby::failover::decide(candidates, in_flight + waiting, true, timings);
    for candidate in decided {
        let mut change = candidate.change;
        change.at_unix_ms = now_unix_ms();
        change.home_dead_for_ms = candidate
            .home_dead_for
            .map(|dead| u64::try_from(dead.as_millis()).unwrap_or(u64::MAX));
        let (app, from, to, cut) = (
            change.app.clone(),
            change.from.clone(),
            change.to.clone(),
            change.cut.clone(),
        );
        let bound = timings.lease.saturating_add(timings.margin);
        match commit(council, change, bound).await {
            Ok(FailoverOutcome::Applied) => crate::diag!(
                "failover: {app} failed over from {from} to {to}, starting from cut {cut}"
            ),
            Ok(_) => {}
            Err(reason) => crate::diag!("failover: {app} didn't fail over to {to}: {reason}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(names: &[&str]) -> BTreeSet<NodeId> {
        names.iter().map(|name| NodeId::new(*name)).collect()
    }

    /// The leader counts a home's death from its own first sight of it, and
    /// starts again when the home comes back.
    #[test]
    fn a_homes_death_is_counted_from_this_leaders_first_sight() {
        let mut watch = HomeWatch::default();
        let start = Instant::now();
        let homes = nodes(&["a", "b"]);
        let alive = nodes(&["b"]);
        let first = watch.dead_for(&homes, &alive, start);
        assert_eq!(first.get(&NodeId::new("a")), Some(&Duration::ZERO));
        assert!(!first.contains_key(&NodeId::new("b")));
        let later = watch.dead_for(&homes, &alive, start + Duration::from_secs(90));
        assert_eq!(later.get(&NodeId::new("a")), Some(&Duration::from_secs(90)));
        let back = watch.dead_for(&homes, &nodes(&["a", "b"]), start + Duration::from_secs(91));
        assert!(back.is_empty());
        let again = watch.dead_for(&homes, &alive, start + Duration::from_secs(100));
        assert_eq!(again.get(&NodeId::new("a")), Some(&Duration::ZERO));
        watch.clear();
        let fresh = watch.dead_for(&homes, &alive, start + Duration::from_secs(200));
        assert_eq!(fresh.get(&NodeId::new("a")), Some(&Duration::ZERO));
    }
}
