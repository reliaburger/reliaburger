/// Piggyback dissemination queue.
///
/// Membership updates are not sent as dedicated messages. Instead,
/// they piggyback on every PING/ACK exchange, up to
/// [`MAX_PIGGYBACK_UPDATES`] a message, or [`MAX_FAILURE_PIGGYBACK_UPDATES`]
/// when they are failure news (#2605). Each update is broadcast
/// a limited number of times: `3 * ceil(log2(cluster_size))`, and at
/// least 6 (see `broadcast_count`), which is enough for O(log N)
/// convergence across the whole cluster.
///
/// The queue sends urgent updates first (an `Alive` that overturns a
/// failure claim: a refutation, or a restarted node's return), then
/// failure-related updates (Dead, Suspect), then joins (Alive), so a
/// falsely suspected node's name is cleared at every hop before anything
/// else goes out, and failures propagate faster than joins. A newer update about a node
/// supersedes an older one still queued, which is then never sent.
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::time::Instant;

use crate::meat::NodeId;

use super::NodeState;
use super::message::{MAX_FAILURE_PIGGYBACK_UPDATES, MAX_PIGGYBACK_UPDATES, MembershipUpdate};
use super::stats::{GossipStats, RumourClass};

/// An update waiting to be piggybacked onto outgoing messages.
#[derive(Debug, Clone)]
struct QueuedUpdate {
    /// The update to disseminate.
    update: MembershipUpdate,
    /// How many more times this update should be piggybacked.
    remaining_broadcasts: u32,
    /// Whether this update goes ahead of everything else: an `Alive` that
    /// overturns a failure claim (#696, #2441).
    urgent: bool,
    /// When the queue took it, for the wait to its first send (#2605).
    enqueued_at: Instant,
    /// Whether it has gone out at least once.
    sent: bool,
}

/// Which failure-rumour counters an update counts towards, if any.
fn rumour_class(state: NodeState) -> Option<RumourClass> {
    match state {
        NodeState::Dead | NodeState::Left => Some(RumourClass::Down),
        NodeState::Suspect => Some(RumourClass::Suspect),
        NodeState::Alive => None,
    }
}

/// How SWIM ranks two updates about the same node: incarnation first, then
/// state (Dead/Left over Suspect over Alive). Mirrors
/// [`crate::mustard::state::resolve_conflict`].
type Rank = (u64, u8);

fn rank(update: &MembershipUpdate) -> Rank {
    (update.incarnation, update.state.dissemination_priority())
}

impl Eq for QueuedUpdate {}

impl PartialEq for QueuedUpdate {
    fn eq(&self, other: &Self) -> bool {
        self.update.node_id == other.update.node_id
            && self.update.incarnation == other.update.incarnation
            && self.update.state == other.update.state
    }
}

/// Priority ordering: urgent updates first, then higher dissemination
/// priority, then more remaining broadcasts (fresher updates).
impl Ord for QueuedUpdate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.urgent
            .cmp(&other.urgent)
            .then_with(|| {
                self.update
                    .state
                    .dissemination_priority()
                    .cmp(&other.update.state.dissemination_priority())
            })
            .then_with(|| self.remaining_broadcasts.cmp(&other.remaining_broadcasts))
    }
}

impl PartialOrd for QueuedUpdate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Smallest queue length that can trigger compaction (O5).
///
/// Nothing bounded this heap: `enqueue` pushed unconditionally while
/// `select_updates` drains at most [`MAX_PIGGYBACK_UPDATES`] per outgoing
/// message, so repeated updates about the same nodes could accumulate
/// faster than the queue drains, forever.
///
/// The trigger scales with cluster size rather than being a flat ceiling,
/// because one entry per member *is* the normal shape of a first
/// dissemination: a 10,000-member cluster legitimately queues ~10,000
/// updates and every one of them has to go out. A flat cap would silently
/// throw away most of the cluster's initial view. This floor only matters
/// for small clusters, where churn about a handful of nodes is the growth
/// worth catching.
const MIN_COMPACT_THRESHOLD: usize = 1024;

/// Absolute backstop, far above any plausible cluster.
///
/// Coalescing bounds the queue at the number of distinct node ids, which a
/// real cluster's membership bounds in turn. This only trips if something
/// is feeding us updates about ids that don't correspond to members — and
/// unlike the old flat cap it is loud about it, because a queue that has to
/// discard real updates is an incident, not routine housekeeping.
const HARD_CAP: usize = 65_536;

/// Whether `queued` should replace `existing` when coalescing the same node's
/// updates: a strictly higher incarnation, or the same incarnation with a
/// strictly higher-priority state (Dead/Left/Suspect over Alive). This mirrors
/// [`crate::mustard::state::resolve_conflict`]'s precedence.
fn queued_supersedes(queued: &QueuedUpdate, existing: &QueuedUpdate) -> bool {
    rank(&queued.update) > rank(&existing.update)
}

/// What the queue holds about one node.
#[derive(Debug, Clone, Copy)]
struct NodeEntries {
    /// The best rank queued about the node.
    best: Rank,
    /// How many entries about the node are still in the heap.
    queued: usize,
}

/// The dissemination queue that selects updates to piggyback on messages.
pub struct DisseminationQueue {
    queue: BinaryHeap<QueuedUpdate>,
    /// The best-ranked update queued about each node. A queued entry that
    /// ranks below it is stale: selection discards it instead of sending
    /// it. Removing it from the heap on enqueue would cost a scan of the
    /// whole heap per update, which a 10,000-member first dissemination
    /// can't afford. A node's record goes when its last entry leaves the
    /// heap, so this never outgrows the queue.
    newest: HashMap<NodeId, NodeEntries>,
    /// Where the queue counts its failure rumours and datagram draws
    /// (#2605).
    stats: GossipStats,
}

impl DisseminationQueue {
    /// Create an empty dissemination queue with counters of its own.
    pub fn new() -> Self {
        Self::with_stats(GossipStats::default())
    }

    /// Create an empty dissemination queue that counts into `stats`.
    pub fn with_stats(stats: GossipStats) -> Self {
        Self {
            queue: BinaryHeap::new(),
            newest: HashMap::new(),
            stats,
        }
    }

    /// Enqueue an update for dissemination.
    ///
    /// The update will be piggybacked on `3 * ceil(log2(cluster_size))`
    /// outgoing messages (at least 6). It supersedes any queued update
    /// about the same node that it outranks, and is itself dropped if a
    /// queued update already outranks it.
    pub fn enqueue(&mut self, update: MembershipUpdate, cluster_size: usize) {
        self.push(update, cluster_size, false);
    }

    /// Enqueue an `Alive` that overturns a failure claim, ahead of every
    /// other update, Dead and Suspect included: a node's own refutation, or
    /// a relayed one (a member this node held Suspect, Dead or Left, now
    /// Alive at a higher incarnation). A node that peers suspect has the
    /// most to lose from waiting behind a backlog, and that holds at every
    /// hop, not only its own: a relay that queued the refutation behind a
    /// rack failure's rumours passed it on only after the suspicion timers
    /// had run out (#2441). A plain join stays at normal priority, or a
    /// mass join would starve failure news.
    pub fn enqueue_urgent(&mut self, update: MembershipUpdate, cluster_size: usize) {
        self.push(update, cluster_size, true);
    }

    fn push(&mut self, update: MembershipUpdate, cluster_size: usize, urgent: bool) {
        let update_rank = rank(&update);
        // Look up before inserting, so the common case (a node we already
        // track) doesn't clone its id.
        match self.newest.get_mut(&update.node_id) {
            Some(entries) if entries.best > update_rank => return,
            Some(entries) => {
                entries.best = update_rank;
                entries.queued += 1;
            }
            None => {
                self.newest.insert(
                    update.node_id.clone(),
                    NodeEntries {
                        best: update_rank,
                        queued: 1,
                    },
                );
            }
        }
        let broadcasts = broadcast_count(cluster_size);
        if let Some(class) = rumour_class(update.state) {
            self.stats.record_rumour_queued(class);
        }
        self.queue.push(QueuedUpdate {
            update,
            remaining_broadcasts: broadcasts,
            urgent,
            enqueued_at: Instant::now(),
            sent: false,
        });
        // Scale the trigger with the cluster: one queued update per member is
        // normal, so compacting at a flat threshold would fire constantly on a
        // large cluster and discard its first dissemination.
        let threshold = cluster_size.saturating_mul(2).max(MIN_COMPACT_THRESHOLD);
        if self.queue.len() > threshold {
            self.compact();
        }
    }

    /// Drop queued updates that nothing is waiting for (O5).
    ///
    /// Coalesce to the highest-incarnation entry per node. An older update
    /// about a node is exactly what the newer one supersedes, so sending
    /// both spends datagram space telling peers something they immediately
    /// overwrite. This is the whole bound in practice: the queue can hold at
    /// most one entry per distinct node, and a real cluster's membership
    /// bounds that.
    ///
    /// Nothing legitimate is discarded here, which is the point — the
    /// earlier version of this capped the queue at a flat 4096 and truncated
    /// the excess, which quietly threw away 6,000 members' updates on a
    /// 10,000-member cluster. The `gossip_10k` acceptance test caught it.
    ///
    /// [`HARD_CAP`] remains as a backstop against updates about ids that
    /// aren't members at all, and it complains rather than trimming in
    /// silence.
    fn compact(&mut self) {
        let drained: Vec<QueuedUpdate> = self.queue.drain().collect();
        let mut newest: HashMap<NodeId, QueuedUpdate> = HashMap::with_capacity(drained.len());
        for queued in drained {
            match newest.get(&queued.update.node_id) {
                // Keep the surviving update per SWIM precedence: a higher
                // incarnation always wins, and at an *equal* incarnation the
                // higher-priority state does (Dead/Left/Suspect over Alive).
                // `BinaryHeap::drain()` yields arbitrary order, so the old
                // `existing.incarnation >= queued.incarnation` kept whichever
                // was drained first — silently dropping a Dead/Suspect in
                // favour of an Alive at equal incarnation (inverting
                // `resolve_conflict`, so a failure notification vanished).
                Some(existing) if !queued_supersedes(&queued, existing) => {}
                _ => {
                    newest.insert(queued.update.node_id.clone(), queued);
                }
            }
        }

        let mut remaining: Vec<QueuedUpdate> = newest.into_values().collect();
        if remaining.len() > HARD_CAP {
            // Descending: highest priority first, so what goes is `Alive`
            // chatter rather than a `Dead`/`Suspect` someone is waiting on.
            remaining.sort_by(|a, b| b.cmp(a));
            let dropped = remaining.len() - HARD_CAP;
            remaining.truncate(HARD_CAP);
            crate::diag!(
                "mustard: dissemination queue exceeded {HARD_CAP} distinct nodes; \
                 dropped {dropped} update(s) — this implies updates about non-members"
            );
        }
        self.newest = remaining
            .iter()
            .map(|queued| {
                let entries = NodeEntries {
                    best: rank(&queued.update),
                    queued: 1,
                };
                (queued.update.node_id.clone(), entries)
            })
            .collect();
        self.queue = remaining.into_iter().collect();
    }

    /// Select up to [`MAX_PIGGYBACK_UPDATES`] updates for a message with
    /// unlimited room. A caller that builds a real datagram uses
    /// [`Self::select_updates_within`] with the room the datagram has left.
    pub fn select_updates(&mut self) -> Vec<MembershipUpdate> {
        self.select_updates_within(usize::MAX, MAX_PIGGYBACK_UPDATES)
    }

    /// Select at most `max_count` updates whose encoded size adds up to at
    /// most `byte_budget`, to piggyback on the next outgoing message.
    /// Failure rumours and urgent refutations may go past `max_count`, by
    /// up to `MAX_FAILURE_PIGGYBACK_UPDATES - MAX_PIGGYBACK_UPDATES` more,
    /// while the bytes last (#2605).
    ///
    /// Highest-priority updates are selected first. Selection stops at the
    /// first update that doesn't fit, which stays queued with its broadcast
    /// count untouched, so priority order holds across messages. Each
    /// selected update has its remaining broadcast count decremented, and
    /// one that has been broadcast enough times is dropped. A superseded
    /// update is discarded without being sent.
    pub fn select_updates_within(
        &mut self,
        byte_budget: usize,
        max_count: usize,
    ) -> Vec<MembershipUpdate> {
        // A slot the caller kept back for itself comes off both counts.
        let failure_count =
            max_count.saturating_add(MAX_FAILURE_PIGGYBACK_UPDATES - MAX_PIGGYBACK_UPDATES);
        let mut selected = Vec::with_capacity(failure_count.min(MAX_FAILURE_PIGGYBACK_UPDATES));
        let mut sent = Vec::new();
        let mut room = byte_budget;
        let depth = self.queue.len();
        let now = Instant::now();

        while selected.len() < failure_count {
            let Some(mut entry) = self.queue.pop() else {
                break;
            };
            let class = rumour_class(entry.update.state);
            // The heap hands out urgent updates and failure rumours first,
            // so the first ordinary update past the ordinary count ends the
            // datagram.
            if class.is_none() && !entry.urgent && selected.len() >= max_count {
                self.queue.push(entry);
                break;
            }
            let stale = self
                .newest
                .get(&entry.update.node_id)
                .is_some_and(|entries| entries.best > rank(&entry.update));
            if stale {
                if let Some(class) = class {
                    self.stats.record_rumour_superseded(class);
                }
                self.forget(&entry.update.node_id);
                continue;
            }
            let cost = entry.update.encoded_len();
            if cost > room {
                self.queue.push(entry);
                break;
            }
            room -= cost;
            selected.push(entry.update.clone());
            if let Some(class) = class {
                let first_wait =
                    (!entry.sent).then(|| now.saturating_duration_since(entry.enqueued_at));
                self.stats.record_rumour_sent(class, first_wait);
            }
            entry.sent = true;
            entry.remaining_broadcasts -= 1;
            if entry.remaining_broadcasts > 0 {
                sent.push(entry);
            } else {
                if let Some(class) = class {
                    self.stats.record_rumour_spent(class);
                }
                self.forget(&entry.update.node_id);
            }
        }
        // Whatever is still queued here (and not merely waiting for its
        // next turn in `sent`) had no room in this datagram.
        self.stats
            .record_piggyback(depth, selected.len(), !self.queue.is_empty());

        // Re-queue what still has broadcasts left only now, so one message
        // never carries the same update twice.
        self.queue.extend(sent);
        selected
    }

    /// One entry about `node` has left the heap.
    fn forget(&mut self, node: &NodeId) {
        if let Some(entries) = self.newest.get_mut(node) {
            entries.queued = entries.queued.saturating_sub(1);
            if entries.queued == 0 {
                self.newest.remove(node);
            }
        }
    }

    /// Number of pending updates in the queue.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Returns `true` if no updates are pending.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

impl Default for DisseminationQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// Calculate how many times an update should be broadcast.
///
/// Uses `3 * ceil(log2(cluster_size))` — the multiplier of 3 (lambda
/// in the SWIM paper) compensates for the fact that each gossip round
/// burns a broadcast on both the PING and ACK, and not every broadcast
/// reaches a node that hasn't seen the update yet. A minimum of 6
/// ensures updates survive long enough during early cluster formation.
fn broadcast_count(cluster_size: usize) -> u32 {
    if cluster_size <= 1 {
        return 6;
    }
    // ceil(log2(n)) = 64 - leading_zeros(n - 1) for n > 1
    let bits = usize::BITS - (cluster_size - 1).leading_zeros();
    (bits * 3).max(6)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::mustard::NodeState;

    fn update(node: &str, state: NodeState) -> MembershipUpdate {
        MembershipUpdate {
            node_id: NodeId::new(node),
            address: std::net::SocketAddr::from(([127, 0, 0, 1], 9000)),
            state,
            incarnation: 1,
        }
    }

    fn queued(node: &str, state: NodeState, incarnation: u64) -> QueuedUpdate {
        let mut u = update(node, state);
        u.incarnation = incarnation;
        QueuedUpdate {
            update: u,
            remaining_broadcasts: 3,
            urgent: false,
            enqueued_at: Instant::now(),
            sent: false,
        }
    }

    // -- rumour-queue counters (#2605) ------------------------------------------

    #[test]
    fn failure_rumours_are_counted_from_queue_to_retirement() {
        let stats = GossipStats::default();
        let mut queue = DisseminationQueue::with_stats(stats.clone());
        // Two members: broadcast_count(2) is 6.
        queue.enqueue(update("a", NodeState::Alive), 2);
        queue.enqueue(update("s", NodeState::Suspect), 2);
        queue.enqueue(update("d", NodeState::Dead), 2);

        // Room for one update per datagram: Dead goes first, then Suspect,
        // then Alive.
        let one = update("d", NodeState::Dead).encoded_len();
        let first = queue.select_updates_within(one, MAX_PIGGYBACK_UPDATES);
        assert_eq!(first[0].node_id, NodeId::new("d"));
        // The Suspect about `s` is superseded by a Dead before it is sent.
        queue.enqueue(update("s", NodeState::Dead), 2);
        for _ in 0..20 {
            queue.select_updates_within(one, MAX_PIGGYBACK_UPDATES);
        }
        assert!(queue.is_empty());

        let down = stats.rumour_counts(RumourClass::Down);
        assert_eq!(down.queued, 2);
        assert_eq!(down.first_sends, 2);
        assert_eq!(down.sends, 12, "two Dead rumours, six broadcasts each");
        assert_eq!(down.spent, 2);
        assert_eq!(down.superseded, 0);
        let suspect = stats.rumour_counts(RumourClass::Suspect);
        assert_eq!(suspect.queued, 1);
        assert_eq!(suspect.first_sends, 0);
        assert_eq!(suspect.sends, 0);
        assert_eq!(suspect.superseded, 1);

        let piggyback = stats.piggyback_counts();
        assert_eq!(piggyback.datagrams, 21);
        // 12 Dead sends and 6 Alive ones, one per datagram.
        assert_eq!(piggyback.updates, 18);
        // The first datagram and the eleven other Dead sends each left
        // another update behind; the Alive sends had the queue to
        // themselves once the stale Suspect was discarded.
        assert_eq!(piggyback.full, 12, "{piggyback:?}");
        assert!(piggyback.queue_depth_total > 0);
    }

    #[test]
    fn a_rumours_first_send_records_how_long_it_waited() {
        let stats = GossipStats::default();
        let mut queue = DisseminationQueue::with_stats(stats.clone());
        queue.enqueue(update("d", NodeState::Dead), 2);
        std::thread::sleep(std::time::Duration::from_millis(20));
        queue.select_updates();
        queue.select_updates();

        let down = stats.rumour_counts(RumourClass::Down);
        assert_eq!(down.first_sends, 1, "only the first send records a wait");
        assert_eq!(down.sends, 2);
        assert!(down.first_send_wait_ms_total >= 20);
        assert_eq!(down.first_send_wait_ms_max, down.first_send_wait_ms_total);
        assert_eq!(down.waited_over_1s, 0);
    }

    // -- failure rumours' bigger budget (#2605) --------------------------------

    #[test]
    fn failure_rumours_fill_more_slots_than_ordinary_updates() {
        let mut queue = DisseminationQueue::new();
        for i in 0..40 {
            queue.enqueue(update(&format!("d{i}"), NodeState::Dead), 1_000);
        }
        for i in 0..10 {
            queue.enqueue(update(&format!("a{i}"), NodeState::Alive), 1_000);
        }
        let selected = queue.select_updates_within(usize::MAX, MAX_PIGGYBACK_UPDATES);
        assert_eq!(selected.len(), MAX_FAILURE_PIGGYBACK_UPDATES);
        assert!(
            selected
                .iter()
                .all(|update| update.state == NodeState::Dead),
            "failure rumours go first and take the extra slots"
        );
    }

    #[test]
    fn ordinary_updates_still_stop_at_the_ordinary_count() {
        let mut queue = DisseminationQueue::new();
        for i in 0..3 {
            queue.enqueue(update(&format!("s{i}"), NodeState::Suspect), 1_000);
        }
        for i in 0..20 {
            queue.enqueue(update(&format!("a{i}"), NodeState::Alive), 1_000);
        }
        // Three Suspects, then Alives up to the ordinary count.
        let selected = queue.select_updates_within(usize::MAX, MAX_PIGGYBACK_UPDATES);
        assert_eq!(selected.len(), MAX_PIGGYBACK_UPDATES);
        let suspects = selected
            .iter()
            .filter(|update| update.state == NodeState::Suspect)
            .count();
        assert_eq!(suspects, 3);
    }

    #[test]
    fn a_slot_the_caller_kept_back_comes_off_the_failure_budget_too() {
        let mut queue = DisseminationQueue::new();
        for i in 0..40 {
            queue.enqueue(update(&format!("d{i}"), NodeState::Dead), 1_000);
        }
        // `probe_message` keeps one slot for its claim about the peer.
        let selected = queue.select_updates_within(usize::MAX, MAX_PIGGYBACK_UPDATES - 1);
        assert_eq!(selected.len(), MAX_FAILURE_PIGGYBACK_UPDATES - 1);
    }

    #[test]
    fn urgent_refutations_take_the_failure_budget() {
        let mut queue = DisseminationQueue::new();
        for i in 0..20 {
            queue.enqueue_urgent(update(&format!("r{i}"), NodeState::Alive), 1_000);
        }
        let selected = queue.select_updates_within(usize::MAX, MAX_PIGGYBACK_UPDATES);
        assert_eq!(selected.len(), 20);
    }

    #[test]
    fn failure_rumours_still_stop_at_the_byte_budget() {
        let mut queue = DisseminationQueue::new();
        for i in 0..40 {
            queue.enqueue(update(&format!("d{i:02}"), NodeState::Dead), 1_000);
        }
        let cost = update("d10", NodeState::Dead).encoded_len();
        let selected = queue.select_updates_within(cost * 12, MAX_PIGGYBACK_UPDATES);
        assert_eq!(selected.len(), 12);
    }

    // -- byte budget, refutation priority, superseding (#696) -----------------

    #[test]
    fn selection_stops_at_the_byte_budget_and_keeps_the_rest_queued() {
        let mut queue = DisseminationQueue::new();
        for i in 0..5 {
            queue.enqueue(update(&format!("n{i}"), NodeState::Alive), 100);
        }
        let cost = update("n0", NodeState::Alive).encoded_len();

        // Room for two and a half updates: two go, and nothing is lost.
        let selected = queue.select_updates_within(cost * 5 / 2, MAX_PIGGYBACK_UPDATES);
        assert_eq!(selected.len(), 2);
        assert_eq!(queue.len(), 5, "unsent updates must stay queued");

        // A message with no room carries nothing and costs no broadcasts.
        assert!(
            queue
                .select_updates_within(cost - 1, MAX_PIGGYBACK_UPDATES)
                .is_empty()
        );

        // The three that didn't fit go out next, before the two already
        // sent once (they have more broadcasts left).
        let next = queue.select_updates_within(cost * 3, MAX_PIGGYBACK_UPDATES);
        assert_eq!(next.len(), 3);
        let mut everyone: Vec<_> = selected.iter().chain(&next).map(|u| &u.node_id).collect();
        everyone.sort();
        everyone.dedup();
        assert_eq!(everyone.len(), 5, "every update went out exactly once");
    }

    #[test]
    fn own_refutation_goes_out_before_suspect_and_dead() {
        let mut queue = DisseminationQueue::new();
        for i in 0..MAX_PIGGYBACK_UPDATES * 2 {
            let state = if i % 2 == 0 {
                NodeState::Dead
            } else {
                NodeState::Suspect
            };
            queue.enqueue(update(&format!("n{i}"), state), 100);
        }
        let mut refutation = update("me", NodeState::Alive);
        refutation.incarnation = 2;
        queue.enqueue_urgent(refutation.clone(), 100);

        // Room for one update: it's the refutation.
        let room = refutation.encoded_len();
        let selected = queue.select_updates_within(room, MAX_PIGGYBACK_UPDATES);
        assert_eq!(selected, vec![refutation]);
    }

    /// #2441: what a relay does with a refutation it hears. Before, it went
    /// in with plain `enqueue`, behind sixteen Dead rumours that each had
    /// 21 broadcasts left.
    #[test]
    fn an_alive_that_overturns_a_failure_goes_out_before_unrelated_failures() {
        let mut queue = DisseminationQueue::new();
        for i in 0..16 {
            queue.enqueue(update(&format!("n{i}"), NodeState::Dead), 100);
        }
        queue.enqueue(update("h", NodeState::Suspect), 100);
        let mut alive = update("h", NodeState::Alive);
        alive.incarnation = 2;
        queue.enqueue_urgent(alive.clone(), 100);

        let selected = queue.select_updates_within(usize::MAX, MAX_PIGGYBACK_UPDATES);
        assert_eq!(selected.first(), Some(&alive));
    }

    #[test]
    fn newer_incarnation_supersedes_a_queued_update() {
        let mut queue = DisseminationQueue::new();
        let mut suspect = update("n1", NodeState::Suspect);
        suspect.incarnation = 5;
        let mut alive = update("n1", NodeState::Alive);
        alive.incarnation = 6;
        queue.enqueue(suspect.clone(), 100);
        queue.enqueue(alive.clone(), 100);
        // A late, older claim is not queued behind the newer one either.
        queue.enqueue(suspect.clone(), 100);

        let mut sent = Vec::new();
        while !queue.is_empty() {
            sent.extend(queue.select_updates());
        }
        assert!(sent.contains(&alive));
        assert!(
            !sent.contains(&suspect),
            "a superseded Suspect must never go out"
        );
    }

    #[test]
    fn a_superseded_update_stays_unsent_after_the_newer_one_expires() {
        // The stale Alive ranks below the Dead in the heap, so the Dead
        // spends all its broadcasts first. The Alive must still be known to
        // be stale when it finally pops.
        let mut queue = DisseminationQueue::new();
        let mut alive = update("n1", NodeState::Alive);
        alive.incarnation = 5;
        let mut dead = update("n1", NodeState::Dead);
        dead.incarnation = 6;
        queue.enqueue(alive.clone(), 2);
        queue.enqueue(dead.clone(), 2);

        let mut sent = Vec::new();
        while !queue.is_empty() {
            sent.extend(queue.select_updates_within(usize::MAX, 1));
        }
        assert_eq!(sent.len(), 6, "the Dead goes out its six times");
        assert!(sent.iter().all(|u| *u == dead));
        assert!(queue.newest.is_empty(), "bookkeeping outlived the queue");
    }

    // -- coalescing precedence (M11) ------------------------------------------

    #[test]
    fn coalescing_keeps_the_failure_state_at_equal_incarnation() {
        // A Dead and an Alive for the same node at the same incarnation must
        // resolve to Dead — the old compaction kept whichever the arbitrary
        // heap-drain yielded first, silently dropping the failure notification.
        let dead = queued("n1", NodeState::Dead, 5);
        let alive = queued("n1", NodeState::Alive, 5);
        assert!(queued_supersedes(&dead, &alive));
        assert!(!queued_supersedes(&alive, &dead));
    }

    #[test]
    fn coalescing_prefers_the_higher_incarnation() {
        // A higher incarnation always wins, even an Alive over a Dead.
        let fresh_alive = queued("n1", NodeState::Alive, 9);
        let stale_dead = queued("n1", NodeState::Dead, 5);
        assert!(queued_supersedes(&fresh_alive, &stale_dead));
        assert!(!queued_supersedes(&stale_dead, &fresh_alive));
    }

    // -- broadcast_count ------------------------------------------------------

    #[test]
    fn broadcast_count_zero_cluster() {
        assert_eq!(broadcast_count(0), 6);
    }

    #[test]
    fn broadcast_count_single_node() {
        assert_eq!(broadcast_count(1), 6);
    }

    #[test]
    fn broadcast_count_two_nodes() {
        assert_eq!(broadcast_count(2), 6);
    }

    #[test]
    fn broadcast_count_four_nodes() {
        assert_eq!(broadcast_count(4), 6);
    }

    #[test]
    fn broadcast_count_eight_nodes() {
        assert_eq!(broadcast_count(8), 9);
    }

    #[test]
    fn broadcast_count_hundred_nodes() {
        assert_eq!(broadcast_count(100), 21);
    }

    #[test]
    fn broadcast_count_ten_thousand_nodes() {
        assert_eq!(broadcast_count(10_000), 42);
    }

    // -- enqueue and select ---------------------------------------------------

    #[test]
    fn enqueue_and_select_single_update() {
        let mut queue = DisseminationQueue::new();
        queue.enqueue(update("n1", NodeState::Alive), 8);

        let selected = queue.select_updates();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].node_id, NodeId::new("n1"));
    }

    #[test]
    fn select_returns_empty_when_queue_empty() {
        let mut queue = DisseminationQueue::new();
        let selected = queue.select_updates();
        assert!(selected.is_empty());
    }

    #[test]
    fn updates_expire_after_broadcast_count() {
        let mut queue = DisseminationQueue::new();
        // cluster_size=2 -> broadcast_count=6 (minimum)
        queue.enqueue(update("n1", NodeState::Alive), 2);

        // Should be selectable 6 times (minimum broadcast count)
        for _ in 0..6 {
            let selected = queue.select_updates();
            assert_eq!(selected.len(), 1);
        }
        // Seventh time should be empty
        let selected = queue.select_updates();
        assert!(selected.is_empty());
    }

    #[test]
    fn update_broadcast_multiple_times_for_larger_cluster() {
        let mut queue = DisseminationQueue::new();
        // cluster_size=100 -> broadcast_count=21 (3 * ceil(log2(100)))
        queue.enqueue(update("n1", NodeState::Alive), 100);

        // Should be selectable 21 times
        for _ in 0..21 {
            let selected = queue.select_updates();
            assert_eq!(selected.len(), 1);
        }
        // 22nd time should be empty
        let selected = queue.select_updates();
        assert!(selected.is_empty());
    }

    #[test]
    fn dead_updates_prioritised_over_alive() {
        let mut queue = DisseminationQueue::new();
        queue.enqueue(update("alive-node", NodeState::Alive), 8);
        queue.enqueue(update("dead-node", NodeState::Dead), 8);

        let selected = queue.select_updates();
        assert_eq!(selected.len(), 2);
        // Dead should come first
        assert_eq!(selected[0].state, NodeState::Dead);
        assert_eq!(selected[1].state, NodeState::Alive);
    }

    #[test]
    fn suspect_updates_prioritised_over_alive() {
        let mut queue = DisseminationQueue::new();
        queue.enqueue(update("alive-node", NodeState::Alive), 8);
        queue.enqueue(update("suspect-node", NodeState::Suspect), 8);

        let selected = queue.select_updates();
        assert_eq!(selected[0].state, NodeState::Suspect);
        assert_eq!(selected[1].state, NodeState::Alive);
    }

    #[test]
    fn select_bounded_to_max_piggyback_updates() {
        let mut queue = DisseminationQueue::new();
        for i in 0..20 {
            queue.enqueue(update(&format!("n{i}"), NodeState::Alive), 100);
        }

        let selected = queue.select_updates();
        assert_eq!(selected.len(), MAX_PIGGYBACK_UPDATES);
    }

    #[test]
    fn unselected_updates_remain_in_queue() {
        let mut queue = DisseminationQueue::new();
        for i in 0..12 {
            queue.enqueue(update(&format!("n{i}"), NodeState::Alive), 100);
        }

        let first_batch = queue.select_updates();
        assert_eq!(first_batch.len(), MAX_PIGGYBACK_UPDATES);

        // The remaining 4 + the re-queued 8 (minus decremented) should still be there
        assert!(!queue.is_empty());

        let second_batch = queue.select_updates();
        assert!(!second_batch.is_empty());
    }

    #[test]
    fn len_tracks_pending_updates() {
        let mut queue = DisseminationQueue::new();
        assert_eq!(queue.len(), 0);
        assert!(queue.is_empty());

        queue.enqueue(update("n1", NodeState::Alive), 2);
        queue.enqueue(update("n2", NodeState::Dead), 2);
        assert_eq!(queue.len(), 2);
    }

    // -- bounded growth (O5) --------------------------------------------------

    /// The queue drains at most `MAX_PIGGYBACK_UPDATES` per outgoing message
    /// but accepted enqueues without limit, so churn about one node could
    /// outrun it forever.
    #[test]
    fn repeated_updates_about_one_node_do_not_grow_without_bound() {
        let mut queue = DisseminationQueue::new();
        let churn = MIN_COMPACT_THRESHOLD as u64 + 100;
        for incarnation in 1..churn {
            let mut u = update("n1", NodeState::Alive);
            u.incarnation = incarnation;
            queue.enqueue(u, 3);
        }
        let newest = churn - 1;

        // Compaction is amortised — it runs when the threshold is crossed,
        // not on every enqueue — so the queue sits under the threshold rather
        // than at 1. What matters is that it stops growing.
        assert!(
            queue.len() <= MIN_COMPACT_THRESHOLD,
            "queue grew to {} past the {MIN_COMPACT_THRESHOLD} threshold",
            queue.len()
        );
        // …and that coalescing keeps the newest incarnation. Losing that
        // would make the bound a correctness bug rather than a memory fix.
        let mut seen_newest = false;
        while !queue.is_empty() {
            if queue
                .select_updates()
                .iter()
                .any(|u| u.incarnation == newest)
            {
                seen_newest = true;
                break;
            }
        }
        assert!(seen_newest, "compaction dropped the newest incarnation");
    }

    /// The regression that CI caught. One queued update per member is the
    /// normal shape of a first dissemination, so a large cluster must keep
    /// *every* one of them — the first version of this bound capped the queue
    /// at a flat 4096 and silently threw away the rest, which on a
    /// 10,000-member cluster meant 6,000 members never disseminated at all.
    #[test]
    fn a_large_clusters_first_dissemination_keeps_every_member() {
        let cluster_size = 10_000;
        let mut queue = DisseminationQueue::new();
        for i in 0..cluster_size {
            queue.enqueue(update(&format!("n{i}"), NodeState::Alive), cluster_size);
        }
        assert_eq!(
            queue.len(),
            cluster_size,
            "a legitimate one-per-member queue was trimmed"
        );

        // And every member is actually exposed by repeated selection, which is
        // the property `tests/gossip_10k.rs` asserts end to end.
        let mut seen = std::collections::HashSet::new();
        while seen.len() < cluster_size && !queue.is_empty() {
            let batch = queue.select_updates();
            assert!(!batch.is_empty(), "updates expired before first broadcast");
            seen.extend(batch.into_iter().map(|u| u.node_id));
        }
        assert_eq!(seen.len(), cluster_size);
    }

    /// Compaction never discards a distinct node's update below the hard
    /// backstop, so a `Dead` buried under a flood of `Alive` still goes out.
    #[test]
    fn compaction_keeps_distinct_nodes_including_urgent_ones() {
        let mut queue = DisseminationQueue::new();
        queue.enqueue(update("critical", NodeState::Dead), 3);
        // A small declared cluster size, so the floor threshold is what
        // triggers compaction rather than the scaled one.
        for i in 0..(MIN_COMPACT_THRESHOLD + 500) {
            queue.enqueue(update(&format!("n{i}"), NodeState::Alive), 3);
        }

        let mut seen = std::collections::HashSet::new();
        while !queue.is_empty() {
            seen.extend(queue.select_updates().into_iter().map(|u| u.node_id));
        }
        assert!(
            seen.contains(&NodeId::new("critical")),
            "compaction dropped a Dead update"
        );
        assert_eq!(
            seen.len(),
            MIN_COMPACT_THRESHOLD + 501,
            "compaction dropped distinct nodes below the hard backstop"
        );
    }
}
