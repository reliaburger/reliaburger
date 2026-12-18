//! Counters the gossip layer keeps about itself, for `relish status`.
//!
//! The Mustard node owns its membership table outright (it's driven by
//! one task, with `&mut self`), so nothing else can read it in place. These
//! counters are the exception: atomics behind an `Arc`, which the gossip
//! task bumps and the API reads without a lock or a channel. A
//! `watch` channel would also work, but every received datagram would then
//! publish a new value to wake nobody; an atomic store is one instruction.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// A shared handle on one node's gossip counters. Cloning it shares them.
#[derive(Debug, Clone, Default)]
pub struct GossipStats {
    inner: Arc<Counters>,
}

#[derive(Debug, Default)]
struct Counters {
    updates_received: AtomicU64,
    updates_sent: AtomicU64,
    /// Unix milliseconds of the last membership change. Zero means none
    /// yet: the atomic can't hold an `Option`, and no real change happens
    /// at the epoch. [`GossipStats::last_change_unix_ms`] turns it back
    /// into an `Option`.
    last_change_unix_ms: AtomicU64,
    /// Snapshots published to the live-membership watch (#1413).
    membership_publishes: AtomicU64,
    /// Directories published to the directory watch (#1413).
    directory_publishes: AtomicU64,
    /// Probes this node gave up on and turned into a suspicion.
    suspicions: AtomicU64,
    /// `Dead` and `Left` rumours through the dissemination queue (#2605).
    down_rumours: RumourCounters,
    /// `Suspect` rumours through the dissemination queue (#2605).
    suspect_rumours: RumourCounters,
    /// Datagrams that drew piggybacked updates from the queue (#2605).
    piggyback_datagrams: AtomicU64,
    /// Updates those datagrams carried.
    piggyback_updates: AtomicU64,
    /// Datagrams that ran out of slots or bytes with updates still queued.
    piggyback_full: AtomicU64,
    /// The queue's length as each of those datagrams was built, summed, so
    /// the mean backlog is this over `piggyback_datagrams`.
    queue_depth_total: AtomicU64,
}

/// What happened to one class of failure rumour in the dissemination
/// queue (#2605).
#[derive(Debug, Default)]
struct RumourCounters {
    queued: AtomicU64,
    first_sends: AtomicU64,
    first_send_wait_ms_total: AtomicU64,
    first_send_wait_ms_max: AtomicU64,
    waited_over_1s: AtomicU64,
    waited_over_5s: AtomicU64,
    sends: AtomicU64,
    spent: AtomicU64,
    superseded: AtomicU64,
}

impl RumourCounters {
    fn snapshot(&self) -> RumourCounts {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        RumourCounts {
            queued: load(&self.queued),
            first_sends: load(&self.first_sends),
            first_send_wait_ms_total: load(&self.first_send_wait_ms_total),
            first_send_wait_ms_max: load(&self.first_send_wait_ms_max),
            waited_over_1s: load(&self.waited_over_1s),
            waited_over_5s: load(&self.waited_over_5s),
            sends: load(&self.sends),
            spent: load(&self.spent),
            superseded: load(&self.superseded),
        }
    }
}

/// Which failure rumours a counter is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RumourClass {
    /// `Dead` or `Left`.
    Down,
    /// `Suspect`.
    Suspect,
}

/// A copy of one class's rumour counters (#2605). A rumour is one queued
/// update about one member; it goes out on up to `3 * ceil(log2(N))`
/// datagrams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RumourCounts {
    /// Rumours the queue took (a rumour it already outranked is not one).
    pub queued: u64,
    /// Rumours that went out at least once.
    pub first_sends: u64,
    /// Milliseconds from queued to first send, summed over `first_sends`.
    pub first_send_wait_ms_total: u64,
    /// The longest of those waits.
    pub first_send_wait_ms_max: u64,
    /// First sends that waited over 1 s, and over 5 s.
    pub waited_over_1s: u64,
    pub waited_over_5s: u64,
    /// Datagram slots these rumours took.
    pub sends: u64,
    /// Rumours retired after their last broadcast.
    pub spent: u64,
    /// Rumours discarded because a newer one about the member outranked
    /// them, sent or not.
    pub superseded: u64,
}

/// A copy of the piggyback counters (#2605).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PiggybackCounts {
    /// Datagrams that drew updates from the queue.
    pub datagrams: u64,
    /// Updates they carried.
    pub updates: u64,
    /// Datagrams that ran out of room with updates still queued.
    pub full: u64,
    /// The queue's length as each datagram was built, summed.
    pub queue_depth_total: u64,
}

impl GossipStats {
    /// Count `count` membership updates received in one message.
    pub fn record_updates(&self, count: usize) {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        // Relaxed: a counter read for display needs no ordering with any
        // other memory.
        self.inner
            .updates_received
            .fetch_add(count, Ordering::Relaxed);
    }

    /// Count `count` membership updates sent in one message.
    pub fn record_sent(&self, count: usize) {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        self.inner.updates_sent.fetch_add(count, Ordering::Relaxed);
    }

    /// Stamp a membership change at `unix_ms`.
    pub fn record_change(&self, unix_ms: u64) {
        self.inner
            .last_change_unix_ms
            .store(unix_ms.max(1), Ordering::Relaxed);
    }

    /// Count one snapshot published to the live-membership watch.
    pub fn record_membership_publish(&self) {
        self.inner
            .membership_publishes
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Count one directory published to the directory watch.
    pub fn record_directory_publish(&self) {
        self.inner
            .directory_publishes
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Count one suspicion this node raised about a peer.
    pub fn record_suspicion(&self) {
        self.inner.suspicions.fetch_add(1, Ordering::Relaxed);
    }

    fn rumours(&self, class: RumourClass) -> &RumourCounters {
        match class {
            RumourClass::Down => &self.inner.down_rumours,
            RumourClass::Suspect => &self.inner.suspect_rumours,
        }
    }

    /// Count one failure rumour the dissemination queue took.
    pub fn record_rumour_queued(&self, class: RumourClass) {
        self.rumours(class).queued.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one send of a failure rumour; `first_wait` is how long it
    /// waited in the queue if this is its first send.
    pub fn record_rumour_sent(&self, class: RumourClass, first_wait: Option<Duration>) {
        let counters = self.rumours(class);
        counters.sends.fetch_add(1, Ordering::Relaxed);
        let Some(wait) = first_wait else {
            return;
        };
        let wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        counters.first_sends.fetch_add(1, Ordering::Relaxed);
        counters
            .first_send_wait_ms_total
            .fetch_add(wait_ms, Ordering::Relaxed);
        counters
            .first_send_wait_ms_max
            .fetch_max(wait_ms, Ordering::Relaxed);
        if wait > Duration::from_secs(1) {
            counters.waited_over_1s.fetch_add(1, Ordering::Relaxed);
        }
        if wait > Duration::from_secs(5) {
            counters.waited_over_5s.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Count one failure rumour retired after its last broadcast.
    pub fn record_rumour_spent(&self, class: RumourClass) {
        self.rumours(class).spent.fetch_add(1, Ordering::Relaxed);
    }

    /// Count one failure rumour a newer one about its member replaced.
    pub fn record_rumour_superseded(&self, class: RumourClass) {
        self.rumours(class)
            .superseded
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Count one datagram's draw from the queue: `depth` updates queued as
    /// it started, `updates` taken, and whether it ran out of room with
    /// some left behind.
    pub fn record_piggyback(&self, depth: usize, updates: usize, full: bool) {
        let to_u64 = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        let counters = &self.inner;
        counters.piggyback_datagrams.fetch_add(1, Ordering::Relaxed);
        counters
            .piggyback_updates
            .fetch_add(to_u64(updates), Ordering::Relaxed);
        counters
            .queue_depth_total
            .fetch_add(to_u64(depth), Ordering::Relaxed);
        if full {
            counters.piggyback_full.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The rumour counters for `class` since the node started (#2605).
    pub fn rumour_counts(&self, class: RumourClass) -> RumourCounts {
        self.rumours(class).snapshot()
    }

    /// The piggyback counters since the node started (#2605).
    pub fn piggyback_counts(&self) -> PiggybackCounts {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let counters = &self.inner;
        PiggybackCounts {
            datagrams: load(&counters.piggyback_datagrams),
            updates: load(&counters.piggyback_updates),
            full: load(&counters.piggyback_full),
            queue_depth_total: load(&counters.queue_depth_total),
        }
    }

    /// Snapshots published to the live-membership watch since the node
    /// started. Each costs O(N) here and in every subscriber, so the rate
    /// is what a fleet measurement watches (#1413).
    pub fn membership_publishes(&self) -> u64 {
        self.inner.membership_publishes.load(Ordering::Relaxed)
    }

    /// Directories published to the directory watch since the node started.
    pub fn directory_publishes(&self) -> u64 {
        self.inner.directory_publishes.load(Ordering::Relaxed)
    }

    /// Suspicions this node has raised since it started.
    pub fn suspicions(&self) -> u64 {
        self.inner.suspicions.load(Ordering::Relaxed)
    }

    /// Membership updates received since the node started.
    pub fn updates_received(&self) -> u64 {
        self.inner.updates_received.load(Ordering::Relaxed)
    }

    /// Membership updates sent since the node started: those in every
    /// datagram that left the node. A datagram the network lost still
    /// counts; one the node couldn't send at all doesn't.
    pub fn updates_sent(&self) -> u64 {
        self.inner.updates_sent.load(Ordering::Relaxed)
    }

    /// When membership last changed, Unix milliseconds; `None` before the
    /// first change.
    pub fn last_change_unix_ms(&self) -> Option<u64> {
        match self.inner.last_change_unix_ms.load(Ordering::Relaxed) {
            0 => None,
            unix_ms => Some(unix_ms),
        }
    }
}

/// The wall clock in Unix milliseconds.
pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_node_has_received_and_sent_nothing_and_seen_no_change() {
        let stats = GossipStats::default();
        assert_eq!(stats.updates_received(), 0);
        assert_eq!(stats.updates_sent(), 0);
        assert_eq!(stats.last_change_unix_ms(), None);
    }

    #[test]
    fn clones_share_the_counters() {
        let stats = GossipStats::default();
        let reader = stats.clone();
        stats.record_updates(3);
        stats.record_updates(2);
        stats.record_sent(4);
        stats.record_change(1_700_000_000_000);
        assert_eq!(reader.updates_received(), 5);
        assert_eq!(reader.updates_sent(), 4);
        assert_eq!(reader.last_change_unix_ms(), Some(1_700_000_000_000));
    }
}
