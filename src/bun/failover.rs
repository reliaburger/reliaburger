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

/// How long the leader may go without a passing leadership proof before it
/// counts every home's death afresh. A late round or two stays well under
/// it. A longer gap means the quorum was lost, so the nodes coming back may
/// include the home, seconds behind the standby (#3440).
pub const PROOF_GAP: Duration = Duration::from_secs(30);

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
    /// The Raft term the counts belong to.
    term: Option<u64>,
    /// When this node last proved that it leads.
    proved: Option<Instant>,
    since: HashMap<NodeId, Instant>,
    /// What this leader last said about each app it leaves to an operator,
    /// so it says it once, not every round.
    noted: HashMap<String, String>,
}

/// The members gossip doesn't call dead.
fn not_dead(members: &[MembershipSnapshot]) -> BTreeSet<NodeId> {
    members
        .iter()
        .filter(|member| matches!(member.state, NodeState::Alive | NodeState::Suspect))
        .map(|member| member.node_id.clone())
        .collect()
}

impl HomeWatch {
    /// Start a round in `term` at `now`; `leads` says whether this node
    /// proved that it leads. A new term forgets every count: this node may
    /// not have led in between. The same term keeps them, so followers that
    /// answer a proof late don't add a whole `failover_after` (#3440),
    /// unless the last proof is over [`PROOF_GAP`] old. A home in `not_dead`
    /// stops counting even in a round that goes on to decide nothing.
    pub fn begin_round(
        &mut self,
        term: u64,
        leads: bool,
        now: Instant,
        not_dead: &BTreeSet<NodeId>,
    ) {
        if self.term != Some(term) {
            self.clear();
            self.term = Some(term);
            self.proved = None;
        }
        self.since.retain(|node, _| {
            let dead = !not_dead.contains(node);
            if !dead {
                crate::diag!("failover: {node} is back, so it's no longer counted as dead");
            }
            dead
        });
        if leads {
            let gap = self
                .proved
                .map(|proved| now.saturating_duration_since(proved));
            if gap.is_some_and(|gap| gap > PROOF_GAP) && !self.since.is_empty() {
                crate::diag!(
                    "failover: this leader had no quorum for a while, so it counts again how long \
                     each home has been dead"
                );
                self.since.clear();
            }
            self.proved = Some(now);
        }
    }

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
                let since = *self.since.entry(node.clone()).or_insert_with(|| {
                    crate::diag!("failover: counting how long {node} has been dead, from now");
                    now
                });
                (node.clone(), now.saturating_duration_since(since))
            })
            .collect()
    }

    /// Forget every count, and what was logged.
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
        let leads = council.is_leader().await;
        let members: Vec<MembershipSnapshot> = membership_rx.borrow().clone();
        watch.begin_round(
            council.current_term(),
            leads,
            Instant::now(),
            &not_dead(&members),
        );
        if !leads {
            continue;
        }
        settle_pending(&council).await;
        // Copied out of the watch in one statement: never hold its borrow.
        let fences = crate::standby::failover::fencing_map(
            &reports_rx.borrow(),
            tokio::time::Instant::now(),
        );
        leader_round(&council, &members, &fences, &timings, &mut watch).await;
    }
}

/// What the leader logs about `change` when it holds it back for
/// `reasons` (never empty). It names the failover by hand only when
/// `relish volumes failover` would take it: a standby's node this leader
/// hasn't heard from yet reports within seconds, and advising a failover by
/// hand then would race the leader's own (#3363); one that can't fence, or
/// whose reports are overdue, is refused by hand too.
pub fn withheld_line(
    change: &FailoverChange,
    reasons: &[crate::standby::failover::Withheld],
) -> String {
    let why = reasons
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    if reasons.iter().all(|reason| reason.waits_for_report()) {
        return format!("{} waits to fail over: {why}", change.app);
    }
    if !reasons.iter().all(|reason| reason.by_hand_possible()) {
        return format!(
            "{} won't fail over, by itself or by hand: {why}",
            change.app
        );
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
    fences: &crate::standby::failover::FencingMap,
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
    let not_dead = not_dead(members);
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
                let reasons = crate::standby::failover::withheld_all(
                    &state,
                    &change,
                    heard,
                    crate::standby::failover::TargetFencing::of(fences, &change.to),
                );
                if !reasons.is_empty() {
                    watch.note(&change.app.to_string(), &withheld_line(&change, &reasons));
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

    /// Review of #3363: the leader names the failover by hand only when the
    /// manual path would take it, and a wait for a report is only a wait.
    #[test]
    fn the_withheld_line_advises_a_failover_by_hand_only_when_one_would_work() {
        use crate::standby::failover::Withheld;
        let change = FailoverChange {
            app: crate::meat::types::AppId::new("db", "default"),
            ordinal: 0,
            from: NodeId::new("a"),
            epoch: 0,
            to: NodeId::new("b"),
            generation: 1,
            cut: "g1-1".into(),
            automatic: true,
            requested_by: String::new(),
            home_dead_for_ms: None,
            home_heard_unix_ms: None,
            at_unix_ms: 0,
        };
        let manual = withheld_line(&change, &[Withheld::Manual]);
        assert!(
            manual.contains("relish volumes failover db -n default"),
            "{manual}"
        );
        let waits = withheld_line(&change, &[Withheld::TargetNotReported("b".into())]);
        assert!(
            waits.starts_with("default/db waits to fail over"),
            "{waits}"
        );
        assert!(!waits.contains("relish volumes failover"), "{waits}");
        for blocked in [
            vec![Withheld::TargetCannotFence("b".into())],
            vec![
                Withheld::Manual,
                Withheld::TargetReportOverdue {
                    node: "b".into(),
                    overdue_secs: 90,
                },
            ],
            vec![Withheld::Manual, Withheld::TargetNotReported("b".into())],
        ] {
            let line = withheld_line(&change, &blocked);
            assert!(line.contains("by itself or by hand"), "{line}");
            assert!(!line.contains("relish volumes failover"), "{line}");
        }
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

    /// A watch that has counted `a` dead since `start`, in term 7.
    fn counting(start: Instant) -> HomeWatch {
        let mut watch = HomeWatch::default();
        watch.begin_round(7, true, start, &nodes(&[]));
        watch.dead_for(&nodes(&["a"]), &nodes(&[]), start);
        watch.note("default/db", "db waits");
        watch
    }

    fn counted(watch: &mut HomeWatch, now: Instant) -> Duration {
        watch.dead_for(&nodes(&["a"]), &nodes(&[]), now)[&NodeId::new("a")]
    }

    /// #3440: one late answer from the followers made the leader wait its
    /// two minutes again, and repeat what it had logged.
    #[test]
    fn failed_leadership_checks_in_the_same_term_keep_the_count() {
        let start = Instant::now();
        let mut watch = counting(start);
        for failed in [2, 4, 6, 20] {
            let at = start + Duration::from_secs(failed);
            watch.begin_round(7, false, at, &nodes(&[]));
        }
        let proved = start + PROOF_GAP;
        watch.begin_round(7, true, proved, &nodes(&[]));
        assert_eq!(counted(&mut watch, proved), PROOF_GAP);
        assert_eq!(watch.noted("default/db"), Some("db waits"));
    }

    /// The home and the standby lose power together, so nobody stands for
    /// election and the term stays. The standby boots first and completes
    /// the quorum. The home, seconds behind with all its data, still gets
    /// the whole wait to come back in.
    #[test]
    fn a_long_gap_without_a_proof_starts_the_count_again() {
        let start = Instant::now();
        // With failed rounds in the gap, and with a loop too slow to run any.
        for failed_rounds in [true, false] {
            let mut watch = counting(start);
            if failed_rounds {
                for at in (2..180).step_by(2) {
                    let at = start + Duration::from_secs(at);
                    watch.begin_round(7, false, at, &nodes(&[]));
                }
            }
            let back = start + Duration::from_secs(180);
            watch.begin_round(7, true, back, &nodes(&[]));
            assert_eq!(counted(&mut watch, back), Duration::ZERO);
            let booted = back + Duration::from_secs(10);
            watch.begin_round(7, true, booted, &nodes(&["a"]));
            let dead = watch.dead_for(&nodes(&["a"]), &nodes(&["a"]), booted);
            assert!(dead.is_empty());
        }
    }

    /// A node that lost the lead and won it back wasn't the leader all
    /// along, so it starts again, whether or not a round ran in between.
    #[test]
    fn a_new_term_starts_the_count_again() {
        let start = Instant::now();
        let soon = start + Duration::from_secs(10);
        for lost in [true, false] {
            let mut watch = counting(start);
            if lost {
                watch.begin_round(8, false, soon, &nodes(&[]));
            }
            watch.begin_round(9, true, soon, &nodes(&[]));
            assert_eq!(counted(&mut watch, soon), Duration::ZERO);
            assert_eq!(watch.noted("default/db"), None);
        }
    }

    /// Rounds whose check fails decide nothing, but still see a home that
    /// came back: the time it was alive is never counted as dead.
    #[test]
    fn a_home_back_during_a_failed_check_is_counted_afresh() {
        let start = Instant::now();
        let soon = start + Duration::from_secs(10);
        let mut watch = counting(start);
        watch.begin_round(7, false, start + Duration::from_secs(5), &nodes(&["a"]));
        watch.begin_round(7, true, soon, &nodes(&[]));
        assert_eq!(counted(&mut watch, soon), Duration::ZERO);
    }
}
