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
    /// What this leader last said about each app it leaves to an operator,
    /// so it says it once, not every round.
    noted: HashMap<String, String>,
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
        self.noted.clear();
    }

    /// What this leader last logged about `key`.
    pub fn noted(&self, key: &str) -> Option<&str> {
        self.noted.get(key).map(String::as_str)
    }

    /// Log `line` about `key`, unless it's what was logged about it last.
    pub fn note(&mut self, key: &str, line: &str) {
        if self.noted.get(key).map(String::as_str) != Some(line) {
            crate::diag!("failover: {line}");
            self.noted.insert(key.to_string(), line.to_string());
        }
    }
}

/// Write `change`, a failover the caller has decided on, keeping the
/// writer lease's order. `bound` is the silence the replica must have had
/// from this leader: the lease and its margin, for the leader's own
/// decision and for an operator's alike (an operator's word skips only
/// gossip's wait). Returns the outcome, or why it didn't start.
pub async fn commit(
    council: &CouncilNode,
    mut change: FailoverChange,
    bound: Duration,
) -> Result<FailoverOutcome, String> {
    let replica = change.replica();
    let term = council.current_term();
    let recovered = council.read_desired(|state| state.recovered_council).await;
    {
        let now = Instant::now();
        let mut contacts = council.writer_contacts().lock().await;
        contacts.observe_term(term, now);
        // A recovered council can't know what the lost one granted (#3285).
        if let Some(left) = contacts.recovery_hold(recovered.as_ref(), now) {
            return Err(format!(
                "the council was recovered, and it can't know what leases the lost council \
                 granted: wait {}s more",
                left.as_secs().max(1)
            ));
        }
        if contacts.failing_over(&replica) {
            return Err(format!(
                "a failover of {replica} is already being committed"
            ));
        }
        // When the home last heard from this leader, on its clock: what the
        // failover loses is bounded by the writes before it.
        let silence = contacts.silence(&replica, now);
        if change.home_heard_unix_ms.is_none() {
            change.home_heard_unix_ms = Some(
                now_unix_ms()
                    .saturating_sub(u64::try_from(silence.as_millis()).unwrap_or(u64::MAX)),
            );
        }
        if !contacts.try_begin_failover(&replica, now, bound) {
            let left = bound.saturating_sub(contacts.silence(&replica, now));
            return Err(format!(
                "{}'s writer lease on {replica} may still be running: it was last renewed, or \
                 this leader took over, less than {}s ago. Wait {}s more and ask again",
                change.from,
                bound.as_secs().max(1),
                left.as_secs().max(1)
            ));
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
    reports_rx: watch::Receiver<crate::reporting::aggregator::AggregatedState>,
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
        // Copied out of the watch in one statement: never hold its borrow.
        let fences: std::collections::HashMap<NodeId, bool> = reports_rx
            .borrow()
            .capabilities
            .iter()
            .map(|(node, report)| (node.clone(), report.capabilities.writer_lease))
            .collect();
        leader_round(&council, &members, &fences, &timings, &mut watch).await;
    }
}

/// What the leader logs about `change` when it holds it back for `why`.
/// Only a reason an operator can act on names the failover by hand: a
/// standby's node this leader hasn't heard from yet reports within seconds,
/// and advising a failover by hand then would race the leader's own
/// (#3363).
pub fn withheld_line(change: &FailoverChange, why: &crate::standby::failover::Withheld) -> String {
    if why.waits_for_report() {
        return format!("{} waits to fail over: {why}", change.app);
    }
    format!(
        "{} won't fail over by itself: {why}; once you know {} is off, \
         `relish volumes failover {} -n {} --yes`",
        change.app, change.from, change.app.name, change.app.namespace
    )
}

/// One round, once this node has proved it leads.
pub async fn leader_round(
    council: &CouncilNode,
    members: &[MembershipSnapshot],
    fences: &std::collections::HashMap<NodeId, bool>,
    timings: &FailoverTimings,
    watch: &mut HomeWatch,
) {
    let (state, in_flight) = council
        .read_desired(|state| (state.clone(), crate::standby::failover::in_flight(state)))
        .await;
    let changes = crate::standby::failover::candidates(&state, true);
    if changes.is_empty() {
        watch.clear();
        return;
    }
    // A home missing from the member list counts as dead too: gossip
    // forgets a member gone long enough. Gossip is only the policy; the
    // writer lease's silence, below, is the safety.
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
    let now_ms = now_unix_ms();
    let dead = watch.dead_for(&homes, &not_dead, now);
    let (candidates, waiting) = {
        let mut contacts = council.writer_contacts().lock().await;
        contacts.observe_term(council.current_term(), now);
        // A council recovered from a backup holds every grant for a lease
        // and its margin (#3285): it can't know what the lost council
        // granted, so it can't count any home's silence yet either.
        if let Some(left) = contacts.recovery_hold(state.recovered_council.as_ref(), now) {
            watch.note(
                "*",
                &format!(
                    "the council was recovered; no failover for another {}s",
                    left.as_secs()
                ),
            );
            return;
        }
        let pending = council.pending_failovers().lock().await;
        let mut candidates = Vec::new();
        for change in changes {
            if pending.is_pending(&change.replica()) {
                continue;
            }
            let silence = contacts.silence(&change.replica(), now);
            if dead.contains_key(&change.from) {
                // When the home was last heard from, on this clock: the
                // copy's age then is what a failover would lose.
                let heard =
                    now_ms.saturating_sub(u64::try_from(silence.as_millis()).unwrap_or(u64::MAX));
                if let Some(why) = crate::standby::failover::withheld(
                    &state,
                    &change,
                    heard,
                    fences.get(&change.to).copied(),
                ) {
                    watch.note(&change.app.to_string(), &withheld_line(&change, &why));
                    continue;
                }
            }
            candidates.push(Candidate {
                home_dead_for: dead.get(&change.from).copied(),
                home_silence: silence,
                standby_alive: alive.contains(&change.to),
                change,
            });
        }
        (candidates, pending.len())
    };
    // Called only after this round's leadership proof: the quorum holds.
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
