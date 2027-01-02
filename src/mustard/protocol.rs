/// SWIM probe cycle protocol.
///
/// Each protocol period, the node:
/// 1. Picks a random alive peer to probe.
/// 2. Sends a PING (with piggybacked membership updates).
/// 3. Waits for an ACK within `probe_timeout`.
/// 4. If no ACK, sends PING-REQ to up to `indirect_probe_count` random peers.
/// 5. Waits one more `probe_timeout` for a relayed or late direct ACK
///    (even when no relay exists), then marks the target as Suspect.
/// 6. Promotes expired suspects to Dead.
///
/// Every message received while waiting goes through `handle_message`, so a
/// node answers PINGs and serves relays in the middle of its own probe. A
/// relay never waits inline: it records the request and forwards the
/// target's ACK when it arrives.
///
/// Each message carries the sender's sequence number under the HMAC, and a
/// node drops any message whose sequence isn't above the highest it has
/// seen from that sender, so a replayed datagram can't move a member's
/// address or roll its directory fields back.
///
/// Every `push_pull_interval` (and on the first cycle, so a joining node
/// syncs straight away) it also exchanges its membership table with one
/// random live peer: anti-entropy for whatever piggybacking missed.
///
/// The `MustardNode` struct owns the membership table, dissemination
/// queue, and transport, and drives the protocol as an async task.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::seq::IndexedRandom;
use tokio_util::sync::CancellationToken;

use tokio::sync::watch;

use crate::meat::{NodeId, NodeLabels};

use super::MustardError;
use super::config::GossipConfig;
use super::directory::NodeDirectory;
use super::dissemination::DisseminationQueue;
use super::membership::{MembershipSnapshot, MembershipTable};
use super::message::{
    DirectoryExtension, GossipMessage, GossipPayload, LeaderHint, MAX_PIGGYBACK_UPDATES,
    MAX_SYNC_DATAGRAMS, MAX_SYNC_ENTRIES, MembershipUpdate, SequenceFloor,
};
use super::state::NodeState;
use super::transport::MustardTransport;

/// Most indirect probes a relay serves at once. A PING-REQ beyond this
/// displaces the oldest, so a flood of requests can't grow memory.
const MAX_PENDING_RELAYS: usize = 64;

/// Shortest gap between two log lines about failed gossip sends.
const SEND_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// How long a node keeps a reaped member's sequence floor. Until it expires,
/// an old datagram from the departed member stays old.
const SEQUENCE_FLOOR_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Most sequence floors a node keeps. Past this, the floor closest to
/// expiring goes first, so a burst of departures can't grow memory.
const MAX_SEQUENCE_FLOORS: usize = 1024;

/// Most floors one side sends in a single anti-entropy exchange; a larger
/// set goes out as a rotating window, like the membership table.
const MAX_SYNC_FLOORS: usize = MAX_PIGGYBACK_UPDATES * 2;

/// Most datagrams in one page of a join sync (#2442). A peer whose table is
/// under half ours is joining, and one 64-entry window per exchange made
/// its join time grow with the cluster. A page is 512 entries, about
/// 90 KB: small enough for a default UDP receive buffer to take as one
/// burst, so a joiner learns a 10,000-member cluster in 20 exchanges, one
/// per protocol period, instead of hundreds at the 10 s anti-entropy
/// interval.
const MAX_JOIN_SYNC_DATAGRAMS: usize = 64;

/// Most entries in one page of a join sync.
const MAX_JOIN_SYNC_ENTRIES: usize = MAX_PIGGYBACK_UPDATES * MAX_JOIN_SYNC_DATAGRAMS;

/// Most exchanges a node spends sweeping one peer's table (#1413): enough
/// for 64-entry windows over 10,000 members.
const MAX_SWEEP_EXCHANGES: usize = 160;

/// Most joining peers whose page cursor a node keeps. Past this the one
/// served longest ago is forgotten, and restarts from the first page.
const MAX_JOIN_CURSORS: usize = 64;

/// Shortest gap between two membership publishes from [`MustardNode::run`]
/// (#1413). Changes that arrive closer together go out in one publish, at
/// most this late: well inside the suspicion timeout and the probe period.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(200);

/// Shortest gap between two [`GossipPayload::Stale`] answers to one sender,
/// so a stream of old datagrams draws one answer a second, not one each.
const STALE_ANSWER_INTERVAL: Duration = Duration::from_secs(1);

/// The highest incarnation a node accepts from the wire (#2395).
///
/// Incarnations start at 1 and rise by one per refutation or restart, so
/// no real node gets near half of `u64`'s range. A datagram, update, `Stale`
/// answer or floor above this is dropped: without the bound one claim at
/// `u64::MAX` left its subject with no higher incarnation to refute it with.
pub const MAX_INCARNATION: u64 = u64::MAX / 2;

/// Shortest gap between two log lines about dropped implausible incarnations.
const IMPLAUSIBLE_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// How fresh a sender's datagram is: its incarnation, then its sequence.
/// The derived ordering compares the fields in declaration order, so a
/// higher incarnation wins whatever the sequence. That's what lets a
/// restarted node, whose counter may start lower, refute its way back in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Freshness {
    incarnation: u64,
    sequence: u64,
}

impl Freshness {
    /// Below every real datagram: the floor of a member we never heard
    /// from directly, which holds only a tombstone.
    const UNHEARD: Freshness = Freshness {
        incarnation: 0,
        sequence: 0,
    };

    fn of(message: &GossipMessage) -> Self {
        Self {
            incarnation: message.incarnation,
            sequence: message.sequence,
        }
    }
}

/// A reaped member's sequence floor, as this node keeps it.
#[derive(Debug, Clone)]
struct RetainedFloor {
    /// The freshest datagram accepted from the member. Zero for a member
    /// this node reaped without ever hearing from it directly: then the
    /// floor holds only its tombstone.
    freshness: Freshness,
    /// The incarnation the member had when this node reaped it: a
    /// tombstone (#2474). A rumour that the member is `Alive` at or below
    /// it is from before its death, and doesn't bring it back. `None` for
    /// a floor learned from a peer.
    reaped_incarnation: Option<u64>,
    /// When the floor stops applying.
    expires: Instant,
    /// Whether we've already logged a datagram dropped below this floor,
    /// so a stream of them is one log line.
    logged: bool,
}

/// Where a peer behind us stands in our table (#2442, #1413).
#[derive(Debug, Clone, Copy)]
struct PeerCursor {
    /// Where its next page or window starts, in name order.
    next: usize,
    /// When we last answered it with more than a window.
    served: Instant,
}

/// An indirect probe this node is running for a peer: when `target`
/// acknowledges our PING before `expires`, we forward the ACK to
/// `requester`.
#[derive(Debug, Clone)]
struct PendingRelay {
    target: NodeId,
    requester: NodeId,
    expires: tokio::time::Instant,
}

/// Rate-limited reporting of failed gossip sends. A send that fails used
/// to vanish (`let _ =`), so a node whose datagrams were refused stopped
/// acknowledging without a trace. Now every failure is counted, and one
/// line goes to stderr at most every [`SEND_FAILURE_LOG_INTERVAL`].
#[derive(Debug, Default)]
struct SendFailureLog {
    /// Failures since the node started.
    total: u64,
    /// Failures since the last line we printed.
    unreported: u64,
    last_logged: Option<Instant>,
}

impl SendFailureLog {
    /// Count a failure. Returns the line to log, or `None` while the last
    /// line is too recent.
    fn record(&mut self, now: Instant, target: SocketAddr, error: &MustardError) -> Option<String> {
        self.total += 1;
        self.unreported += 1;
        if self
            .last_logged
            .is_some_and(|last| now.duration_since(last) < SEND_FAILURE_LOG_INTERVAL)
        {
            return None;
        }
        let line = format!(
            "mustard: gossip send to {target} failed: {error} ({} failure(s) since the last report)",
            self.unreported
        );
        self.unreported = 0;
        self.last_logged = Some(now);
        Some(line)
    }
}

/// Rate-limited reporting of incarnations dropped as above
/// [`MAX_INCARNATION`]: every refusal is counted, and one line goes to
/// stderr at most every [`IMPLAUSIBLE_LOG_INTERVAL`].
#[derive(Debug, Default)]
struct ImplausibleLog {
    /// Refusals since the node started.
    total: u64,
    /// Refusals since the last line we printed.
    unreported: u64,
    last_logged: Option<Instant>,
}

impl ImplausibleLog {
    /// Count a refusal of `what` from `sender`, and log it unless the last
    /// line is too recent.
    fn record(&mut self, now: Instant, sender: &NodeId, what: &str) {
        self.total += 1;
        self.unreported += 1;
        if self
            .last_logged
            .is_some_and(|last| now.duration_since(last) < IMPLAUSIBLE_LOG_INTERVAL)
        {
            return;
        }
        crate::diag!(
            "mustard: dropped {what} from {sender} with an incarnation above {MAX_INCARNATION} \
             ({} refusal(s) since the last report)",
            self.unreported
        );
        self.unreported = 0;
        self.last_logged = Some(now);
    }
}

/// Record where `requester`'s next page or window starts and when it was
/// served, forgetting the requester served longest ago if `cursors` is
/// full: at most [`MAX_JOIN_CURSORS`] per map.
fn remember_cursor(
    cursors: &mut HashMap<NodeId, PeerCursor>,
    requester: &NodeId,
    next: usize,
    now: Instant,
) {
    if cursors.len() >= MAX_JOIN_CURSORS && !cursors.contains_key(requester) {
        let oldest = cursors
            .iter()
            .min_by_key(|(_, cursor)| cursor.served)
            .map(|(node, _)| node.clone());
        if let Some(oldest) = oldest {
            cursors.remove(&oldest);
        }
    }
    cursors.insert(requester.clone(), PeerCursor { next, served: now });
}

/// Sleep until `due`; with nothing due, never wake.
async fn sleep_until_due(due: Option<tokio::time::Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// A participant in the Mustard gossip protocol.
///
/// Owns the membership table, dissemination queue, and transport.
/// Call `run()` to start the protocol loop, or `run_one_cycle()` to
/// drive a single probe period (useful for testing).
pub struct MustardNode<T: MustardTransport> {
    /// This node's identity.
    pub node_id: NodeId,
    /// This node's cluster address.
    pub address: SocketAddr,
    /// This node's incarnation number (bumped on refutation).
    pub incarnation: u64,
    /// Cluster membership.
    pub membership: MembershipTable,
    /// Pending updates to piggyback on outgoing messages.
    pub dissemination: DisseminationQueue,
    /// Protocol configuration.
    pub config: GossipConfig,
    /// Network transport.
    pub transport: T,
    /// Optional watch channel for publishing membership snapshots.
    /// Set when running inside the agent, None in standalone tests.
    membership_watch: Option<watch::Sender<Vec<MembershipSnapshot>>>,
    /// Optional watch channel for publishing every member, down ones
    /// included, until gossip reaps them. Reporting only: see
    /// [`MembershipTable::roster`].
    roster_watch: Option<watch::Sender<Vec<MembershipSnapshot>>>,
    /// The membership table's roster version at the last roster publish,
    /// or `None` before the first (#2439).
    last_published_version: Option<u64>,
    /// The table's active version at the last snapshot publish (#1413).
    last_published_active_version: Option<u64>,
    /// Whether `run` paces its publishes (#1413). Set by `run`; a node
    /// driven step by step publishes at once, as the tests expect.
    pace_publishes: bool,
    /// When `run` last published, to pace the next.
    last_publish_at: Option<tokio::time::Instant>,
    /// A directory change that a paced node hasn't published yet.
    directory_dirty: bool,
    /// How many membership snapshots `publish_membership` has built.
    #[cfg(test)]
    snapshots_taken: usize,
    /// Process-local proof that a peer has acknowledged our gossip.
    rejoin_watch: Option<watch::Sender<bool>>,
    /// Flips to `true` the first time a peer's membership table arrives in
    /// a `Sync` exchange: gossip has joined and synced (#694).
    synced_watch: Option<watch::Sender<bool>>,
    /// Whether this node has announced its own departure.
    ///
    /// Once it has, a `Left` about us echoing back off a peer is our own
    /// announcement coming home, not a replay to refute — resurrecting
    /// ourselves there would undo a deliberate shutdown (O9).
    left: bool,
    /// Seed addresses to (re-)contact while this node has no live peers.
    /// Used to bootstrap a join by address without inserting a placeholder
    /// member: we ping the seed, and learn its real identity from the reply.
    seeds: Vec<SocketAddr>,
    /// Bounded, previously contacted peers retained after dead-member reaping.
    /// Bootstrap has no configured seeds, but still needs a way back after isolation.
    rejoin_contacts: VecDeque<(NodeId, SocketAddr)>,
    /// This node's advertised control-plane endpoints (API, reporting),
    /// stamped on every outgoing datagram. `None` until the runtime wires
    /// them in — then no extension is sent (pre-12b.2 behaviour).
    advertised: Option<(SocketAddr, SocketAddr)>,
    /// This node's placement labels, advertised (bounded) on every
    /// datagram alongside the endpoints so remote members learn them
    /// (CP7). Empty until the runtime wires them in.
    advertised_labels: BTreeMap<String, String>,
    /// The local leader hint: `Some` only while THIS node is the Raft
    /// leader (published by the cluster runtime). Everyone else relays the
    /// best hint they have heard instead.
    leader_hint_rx: Option<watch::Receiver<Option<LeaderHint>>>,
    /// This node's own sustained-disk-pressure verdict, published by the
    /// cluster runtime (12b.2 T3). `true` stamps `disk_pressured` on every
    /// outgoing extension so the leader learns this voter should resign.
    /// `None` until wired — then the bit is always `false`.
    disk_pressured_rx: Option<watch::Receiver<bool>>,
    /// The kinds of job this node runs (#788), published once its task
    /// executor exists. Every outgoing extension advertises the latest value,
    /// and the local directory lists it under this node. `None` until wired.
    job_capabilities_rx:
        Option<watch::Receiver<Option<crate::meat::job_capability::JobCapabilities>>>,
    /// Whether this node's `[ingress]` is enabled, for every outgoing
    /// extension. `true` until wired: a node that might serve ingress is
    /// asked for its counts, and one that says it doesn't never is.
    ingress: bool,
    /// This node's recovery fence (#424), whose claimed epoch every outgoing
    /// extension advertises. `None` until wired: then no epoch is claimed.
    recovery_fence_rx: Option<watch::Receiver<crate::council::fence::FenceSnapshot>>,
    /// Live council voter set and leader by name, published by the cluster
    /// runtime from Raft metrics. Applied to the membership table each publish
    /// cycle so `is_council`/`is_leader` are correct. `None` on a single-node
    /// process, where the flags stay `false`.
    council_roles_rx: Option<watch::Receiver<super::membership::CouncilRoles>>,
    /// Directory accumulated from received extensions.
    directory: NodeDirectory,
    /// Optional watch channel publishing the directory on change.
    directory_watch: Option<watch::Sender<NodeDirectory>>,
    /// The Smoker node-kill switch shared with this node's transports.
    /// While it is closed this node is "dead": it forms no opinions about
    /// its peers, so it has no stale suspicions to spread once it reopens.
    node_gate: crate::smoker::node_fault::NodeTransportGate,
    /// Source of randomness for probe-target and relay selection. Seeded
    /// from the OS in production; tests can pin it to replay one schedule.
    rng: StdRng,
    /// When the next anti-entropy push-pull is due. Starts at creation, so
    /// the first cycle with a live peer syncs: that is the join sync.
    next_push_pull: Instant,
    /// When the last anti-entropy exchange started.
    last_push_pull_at: Instant,
    /// A peer whose table the last exchange showed to be larger than ours,
    /// and how many more exchanges we spend sweeping through it (#1413).
    sweep: Option<(SocketAddr, usize)>,
    /// The peer the last sweep went to, and when it began. Another sweep of
    /// that peer waits a whole `push_pull_interval`, so a gap that never
    /// closes costs one sweep's budget per interval, not an exchange every
    /// cycle.
    last_sweep: Option<(SocketAddr, Instant)>,
    /// The peer our last push-pull went to: only its datagrams can be the
    /// reply (#1413).
    awaiting_reply: Option<SocketAddr>,
    /// The peer of the last push-pull this node started, and how many
    /// members it knew then. While each exchange teaches it at least a
    /// window's worth of new members it is still joining: it syncs again
    /// on the next cycle, with the same peer, for that peer's next page.
    last_push_pull: Option<(SocketAddr, usize)>,
    /// Per peer behind us: where its next page or window of our table
    /// starts, and when we last served it one.
    join_cursors: HashMap<NodeId, PeerCursor>,
    /// Per peer catching up with us: where its next window starts, and when
    /// we last answered it. Kept apart from `join_cursors`, so peers
    /// catching up can't evict a joiner part-way through our table.
    catch_up_cursors: HashMap<NodeId, PeerCursor>,
    /// Where the next outgoing window of the membership table starts, for
    /// tables larger than one exchange carries (`MAX_SYNC_ENTRIES`).
    sync_cursor: usize,
    /// The freshest datagram accepted from each sender, by incarnation and
    /// then sequence. A datagram no fresher is a replay or a duplicate and
    /// is dropped. Moved to `sequence_floors` when the sender is reaped.
    sequences: HashMap<NodeId, Freshness>,
    /// Sequence floors for reaped members, ours and those learned in
    /// anti-entropy. A reap forgets the member, not what it last sent, so an
    /// old datagram from it is still old after the reap.
    sequence_floors: HashMap<NodeId, RetainedFloor>,
    /// Where the next outgoing window of `sequence_floors` starts.
    floor_cursor: usize,
    /// When we last sent each sender a `Stale` answer.
    stale_answers: HashMap<NodeId, Instant>,
    /// The highest sequence this node has sent, to tell a `Stale` answer
    /// that means we restarted from one about a duplicate of our own.
    highest_sent: u64,
    /// Indirect probes this node is relaying, waiting for the target's ACK.
    pending_relays: VecDeque<PendingRelay>,
    /// Failed sends, reported at a bounded rate.
    send_failures: SendFailureLog,
    /// Incarnations dropped as implausible (#2395).
    implausible: ImplausibleLog,
    /// Whether we've already said that our directory extension is too big
    /// to send, so the line appears once rather than on every datagram.
    oversize_extension_logged: bool,
    /// Updates received and the last membership change, for the API.
    stats: super::stats::GossipStats,
}

impl<T: MustardTransport> MustardNode<T> {
    /// Publish fresh process-local rejoin evidence after a direct peer ACK.
    /// Seed entries and piggybacked membership never count as proof.
    pub fn set_rejoin_watch(&mut self, sender: watch::Sender<bool>) {
        self.rejoin_watch = Some(sender);
    }

    /// Publish `true` once a peer's table first arrives in a push-pull
    /// exchange. The recovery fence opens its startup probe window then,
    /// not at process start (#694).
    pub fn set_synced_watch(&mut self, sender: watch::Sender<bool>) {
        self.synced_watch = Some(sender);
    }

    /// Maximum number of peers to notify during graceful leave.
    const MAX_LEAVE_FANOUT: usize = 10;
    const MAX_REJOIN_CONTACTS: usize = 16;

    /// Create a new Mustard node.
    pub fn new(node_id: NodeId, address: SocketAddr, config: GossipConfig, transport: T) -> Self {
        let mut membership = MembershipTable::new();
        // Register ourselves
        membership.add_node(
            node_id.clone(),
            address,
            1,
            NodeLabels::Unheard,
            Instant::now(),
        );
        let stats = super::stats::GossipStats::default();

        Self {
            node_id,
            address,
            incarnation: 1,
            membership,
            dissemination: DisseminationQueue::with_stats(stats.clone()),
            config,
            transport,
            membership_watch: None,
            roster_watch: None,
            last_published_version: None,
            last_published_active_version: None,
            pace_publishes: false,
            last_publish_at: None,
            directory_dirty: false,
            #[cfg(test)]
            snapshots_taken: 0,
            rejoin_watch: None,
            synced_watch: None,
            left: false,
            seeds: Vec::new(),
            rejoin_contacts: VecDeque::new(),
            advertised: None,
            advertised_labels: BTreeMap::new(),
            leader_hint_rx: None,
            disk_pressured_rx: None,
            job_capabilities_rx: None,
            ingress: true,
            recovery_fence_rx: None,
            council_roles_rx: None,
            directory: NodeDirectory::default(),
            directory_watch: None,
            node_gate: crate::smoker::node_fault::NodeTransportGate::new(),
            rng: rand::make_rng(),
            next_push_pull: Instant::now(),
            last_push_pull_at: Instant::now(),
            sweep: None,
            last_sweep: None,
            awaiting_reply: None,
            last_push_pull: None,
            join_cursors: HashMap::new(),
            catch_up_cursors: HashMap::new(),
            sync_cursor: 0,
            sequences: HashMap::new(),
            sequence_floors: HashMap::new(),
            floor_cursor: 0,
            stale_answers: HashMap::new(),
            highest_sent: 0,
            pending_relays: VecDeque::new(),
            send_failures: SendFailureLog::default(),
            implausible: ImplausibleLog::default(),
            oversize_extension_logged: false,
            stats,
        }
    }

    /// A handle on this node's gossip counters, which the API reads.
    pub fn stats(&self) -> super::stats::GossipStats {
        self.stats.clone()
    }

    /// Share the Smoker node-kill switch that also gates this node's
    /// transports, so failure detection pauses while the node plays dead.
    pub fn set_node_gate(&mut self, gate: crate::smoker::node_fault::NodeTransportGate) {
        self.node_gate = gate;
    }

    /// Advertise this node's control-plane endpoints (API and reporting
    /// ports on the gossip IP) and placement labels. From here on, every
    /// outgoing datagram carries a directory extension, and the local
    /// directory and membership resolve this node's own endpoints and
    /// labels. Labels are bounded on the wire (see
    /// [`bounded_labels`](super::message::bounded_labels)); the local copy
    /// keeps the full set.
    pub fn set_advertised_endpoints(
        &mut self,
        api_port: u16,
        reporting_port: u16,
        labels: BTreeMap<String, String>,
    ) {
        let api_address = SocketAddr::new(self.address.ip(), api_port);
        let reporting_address = SocketAddr::new(self.address.ip(), reporting_port);
        self.advertised = Some((api_address, reporting_address));
        self.advertised_labels = labels.clone();
        self.directory.endpoints.insert(
            self.node_id.clone(),
            super::directory::NodeEndpoints {
                api_address,
                reporting_address,
            },
        );
        self.directory
            .labels
            .insert(self.node_id.clone(), labels.clone());
        // Keep our own membership record's labels in sync so a snapshot of
        // the local table already carries them (the scheduler reads labels
        // from the membership snapshot).
        self.membership.set_labels(&self.node_id, &labels);
        self.publish_directory();
    }

    /// Wire the local leader hint: the cluster runtime publishes
    /// `Some(hint)` while this node is the Raft leader, `None` otherwise.
    pub fn set_leader_hint_watch(&mut self, rx: watch::Receiver<Option<LeaderHint>>) {
        self.leader_hint_rx = Some(rx);
    }

    /// Wire this node's own disk-pressure verdict: the cluster runtime
    /// publishes `true` once the node's disk has been over its threshold for
    /// the whole hold-down window, and every outgoing extension then advertises
    /// `disk_pressured` so the leader's reconciler can replace this voter.
    pub fn set_disk_pressured_watch(&mut self, rx: watch::Receiver<bool>) {
        self.disk_pressured_rx = Some(rx);
    }

    /// Wire the kinds of job this node runs (#788): the runtime publishes
    /// them once its task executor exists, and every outgoing extension then
    /// advertises the latest value, so the leader can refuse a run no live
    /// node could take at submission.
    pub fn set_job_capabilities_watch(
        &mut self,
        rx: watch::Receiver<Option<crate::meat::job_capability::JobCapabilities>>,
    ) {
        self.job_capabilities_rx = Some(rx);
        self.refresh_own_job_capabilities();
    }

    /// Say whether this node's `[ingress]` is enabled. Its own directory
    /// lists it too, since its own extension never comes back.
    pub fn set_ingress(&mut self, enabled: bool) {
        self.ingress = enabled;
        self.directory.ingress.insert(self.node_id.clone(), enabled);
        self.publish_directory();
    }

    /// Wire this node's recovery fence (#424): every outgoing extension then
    /// advertises the epoch it claims, so restarted voters can tell whether a
    /// recovery replaced their council before they serve Raft. The directory
    /// also stops taking leader hints from an older epoch (#1997).
    pub fn set_recovery_fence_watch(
        &mut self,
        rx: watch::Receiver<crate::council::fence::FenceSnapshot>,
    ) {
        self.recovery_fence_rx = Some(rx);
        if self.refresh_recovery_floor() {
            self.publish_directory();
        }
    }

    /// Copy this node's recovery epochs from its fence into the directory:
    /// the floor (the newest epoch the fence knows) and the epoch its own
    /// Raft term belongs to. Returns `true` if the directory changed.
    fn refresh_recovery_floor(&mut self) -> bool {
        // Copied out in one statement, so the fence borrow ends here.
        let Some(fence) = self.recovery_fence_rx.as_ref().map(|rx| *rx.borrow()) else {
            return false;
        };
        let floor = self
            .directory
            .raise_recovery_floor(fence.newest_known_epoch());
        let local = self.directory.set_local_recovery_epoch(fence.epoch);
        floor || local
    }

    /// Wire the live council roles (voter set + leader by name) the cluster
    /// runtime derives from Raft metrics. Applied to the membership table on
    /// each publish so `is_council`/`is_leader` reflect reality. Without a
    /// producer the flags stay `false`, the pre-wiring behaviour.
    pub fn set_council_roles_watch(
        &mut self,
        rx: watch::Receiver<super::membership::CouncilRoles>,
    ) {
        self.council_roles_rx = Some(rx);
    }

    /// Set the directory watch channel, publishing endpoint and leader-hint
    /// changes learned from gossip.
    pub fn set_directory_watch(&mut self, tx: watch::Sender<NodeDirectory>) {
        let _ = tx.send(self.directory.clone());
        self.directory_watch = Some(tx);
    }

    /// Read access to the accumulated directory (mainly for tests).
    pub fn directory(&self) -> &NodeDirectory {
        &self.directory
    }

    /// Build the extension for an outgoing datagram: our advertised
    /// endpoints plus the best leader hint we can offer — our own if we
    /// lead (it carries the freshest term), otherwise the best relayed one.
    fn local_extension(&self) -> Option<DirectoryExtension> {
        let (api_address, reporting_address) = self.advertised?;
        let own = self
            .leader_hint_rx
            .as_ref()
            .and_then(|rx| rx.borrow().clone());
        let relayed = self.directory.leader.clone();
        let relayed_age = self.directory.leader_age(Instant::now());
        // Our own hint is fresh by definition; a relayed one goes on with
        // the age we hold for it (#2406).
        let (leader, leader_age) = match (own, relayed) {
            (Some(a), Some(b)) => {
                if (a.recovery_epoch, a.term) >= (b.recovery_epoch, b.term) {
                    (Some(a), Duration::ZERO)
                } else {
                    (Some(b), relayed_age)
                }
            }
            (Some(a), None) => (Some(a), Duration::ZERO),
            (None, b) => (b, relayed_age),
        };
        let leader_age_ms = u32::try_from(leader_age.as_millis()).unwrap_or(u32::MAX);
        let recovery_claim = self
            .recovery_fence_rx
            .as_ref()
            .and_then(|rx| rx.borrow().claim());
        let disk_pressured = self
            .disk_pressured_rx
            .as_ref()
            .map(|rx| *rx.borrow())
            .unwrap_or(false);
        Some(DirectoryExtension {
            node_id: self.node_id.clone(),
            api_address,
            reporting_address,
            leader,
            leader_age_ms,
            labels: super::message::bounded_labels(&self.advertised_labels),
            disk_pressured,
            recovery_epoch: recovery_claim.map(|claim| claim.epoch),
            recovery_id: recovery_claim.and_then(|claim| claim.id),
            jobs: self.own_job_capabilities(),
            hmac: [0u8; 32],
            ingress: self.ingress,
        })
    }

    /// The kinds of job this node runs, as its runtime last published them.
    fn own_job_capabilities(&self) -> Option<crate::meat::job_capability::JobCapabilities> {
        self.job_capabilities_rx
            .as_ref()
            .and_then(|rx| *rx.borrow())
    }

    /// List this node's own job summary in its directory, publishing on a
    /// change. Its own extension never comes back over the wire, and the
    /// leader counts itself among the nodes that might run a job (#788).
    fn refresh_own_job_capabilities(&mut self) {
        let own = self.own_job_capabilities();
        let changed = match own {
            Some(jobs) => self.directory.jobs.insert(self.node_id.clone(), jobs) != Some(jobs),
            None => self.directory.jobs.remove(&self.node_id).is_some(),
        };
        if changed {
            self.publish_directory();
        }
    }

    /// Build an outgoing probe (Ping, PingReq or Ack) from this node:
    /// stamp our directory extension, then fill whatever room the datagram
    /// has left with piggybacked updates, so it never exceeds
    /// [`MAX_DATAGRAM_BYTES`](super::message::MAX_DATAGRAM_BYTES).
    ///
    /// `payload` arrives with no updates. When `peer` names a member we
    /// hold Suspect, Dead or Left, our claim about it goes first: a
    /// directly contacted peer must learn it even after ordinary piggyback
    /// retransmissions have run out, so it can refute it.
    fn probe_message(&mut self, payload: GossipPayload, peer: Option<&NodeId>) -> GossipMessage {
        let mut message = GossipMessage::new(self.node_id.clone(), self.incarnation, payload);
        let mut room = match self.local_extension() {
            Some(extension) => message.attach_extension(extension),
            None => message.piggyback_room(),
        };
        if self.advertised.is_some()
            && message.extension.is_none()
            && !self.oversize_extension_logged
        {
            self.oversize_extension_logged = true;
            crate::diag!(
                "mustard: directory extension does not fit a gossip datagram; \
                 sending membership without it (shorten the node name or labels)"
            );
        }

        // Our claim about the peer, if it fits, then whatever else fits.
        let claim = peer
            .and_then(|peer| self.membership.get(peer))
            .filter(|member| member.state != NodeState::Alive)
            .map(|member| MembershipUpdate {
                node_id: member.node_id.clone(),
                address: member.address,
                state: member.state,
                incarnation: member.incarnation,
            })
            .filter(|claim| claim.encoded_len() <= room);
        let mut slots = MAX_PIGGYBACK_UPDATES;
        if let Some(claim) = &claim {
            room -= claim.encoded_len();
            slots -= 1;
        }
        let mut updates = self.dissemination.select_updates_within(room, slots);
        if let Some(claim) = claim {
            updates.retain(|update| update.node_id != claim.node_id);
            updates.insert(0, claim);
        }
        *message.payload.updates_mut() = updates;
        message
    }

    /// Send one datagram. A failure is counted and logged at a bounded
    /// rate, never dropped silently: a node whose ACKs can't leave looks
    /// dead to its peers, and the log is how an operator finds out why.
    ///
    /// Only a datagram the transport took counts its updates as sent: a
    /// local error such as no route means it never left the node.
    async fn send(&mut self, target: SocketAddr, message: &GossipMessage) {
        self.note_sent(message);
        match self.transport.send(target, message).await {
            Ok(()) => self.stats.record_sent(message.payload.updates().len()),
            Err(error) => {
                if let Some(line) = self.send_failures.record(Instant::now(), target, &error) {
                    crate::diag!("{line}");
                }
            }
        }
    }

    /// Remember `message` as sent, for [`Self::behind`].
    fn note_sent(&mut self, message: &GossipMessage) {
        self.highest_sent = self.highest_sent.max(message.sequence);
    }

    /// Whether a peer holds a fresher datagram from us than anything this
    /// run has sent: then it's from an earlier run, and we restarted. A
    /// duplicate or a reordered datagram of ours is at most our newest, so
    /// it never counts, and nor does one of ours sent again.
    fn behind(&self, held: Freshness) -> bool {
        let ours = Freshness {
            incarnation: self.incarnation,
            sequence: self.highest_sent,
        };
        ours < held
    }

    /// Whether `message` is the freshest we've seen from its sender, by
    /// incarnation and then sequence, and records it if so. A replayed or
    /// duplicated datagram is no fresher than the last one we accepted from
    /// that sender, or than its floor if the sender has been reaped since.
    /// On a drop, returns what we hold, for the `Stale` answer.
    fn admit_sequence(&mut self, message: &GossipMessage, now: Instant) -> Result<(), Freshness> {
        let fresh = Freshness::of(message);
        if let Some(floor) = self.sequence_floors.get_mut(&message.sender)
            && floor.expires > now
        {
            if fresh <= floor.freshness {
                // Tell a restarted member to refute past its tombstone too,
                // so its next rumoured Alive isn't dropped as a stale one.
                let held = Freshness {
                    incarnation: floor
                        .freshness
                        .incarnation
                        .max(floor.reaped_incarnation.unwrap_or(0)),
                    sequence: floor.freshness.sequence,
                };
                if !floor.logged {
                    floor.logged = true;
                    crate::diag!(
                        "mustard: dropping an old datagram from departed node {} (at or below \
                         what we heard before reaping it); answering with incarnation {}",
                        message.sender,
                        held.incarnation
                    );
                }
                return Err(held);
            }
            // Fresher: the member really is back. Track it as a live sender
            // from here on.
            self.sequence_floors.remove(&message.sender);
        }
        match self.sequences.get_mut(&message.sender) {
            Some(last) if fresh <= *last => Err(*last),
            Some(last) => {
                *last = fresh;
                Ok(())
            }
            None => {
                self.sequences.insert(message.sender.clone(), fresh);
                Ok(())
            }
        }
    }

    /// Tell the sender of a dropped datagram what we hold for it, at most
    /// once per [`STALE_ANSWER_INTERVAL`] per sender. If it's the node
    /// itself, restarted, it refutes past `held` and its next datagram is
    /// heard; if it's a recording, nobody acts on the answer.
    async fn answer_stale(
        &mut self,
        to: SocketAddr,
        sender: &NodeId,
        held: Freshness,
        now: Instant,
    ) {
        if let Some(last) = self.stale_answers.get(sender)
            && now.duration_since(*last) < STALE_ANSWER_INTERVAL
        {
            return;
        }
        if self.stale_answers.len() >= MAX_SEQUENCE_FLOORS {
            self.stale_answers
                .retain(|_, last| now.duration_since(*last) < STALE_ANSWER_INTERVAL);
        }
        self.stale_answers.insert(sender.clone(), now);
        let answer = self.probe_message(
            GossipPayload::Stale {
                held_incarnation: held.incarnation,
                held_sequence: held.sequence,
                updates: vec![],
            },
            None,
        );
        self.send(to, &answer).await;
    }

    /// Fold a received extension into the directory and publish on change.
    /// The extension's labels are also mirrored onto the stamping node's
    /// membership record, so a membership snapshot carries them for the
    /// scheduler (a `MembershipUpdate` never has).
    fn ingest_extension(&mut self, extension: &DirectoryExtension) {
        // The fence may have learned a newer epoch since the last datagram:
        // raise the floor first, so a stale hint here is refused.
        let mut changed = self.refresh_recovery_floor();
        changed |= self.directory.observe(extension);
        self.membership
            .set_labels(&extension.node_id, &extension.labels);
        if changed {
            self.publish_directory();
        }
    }

    /// Publish the directory, or, under `run`'s pacing, mark it for the
    /// next paced publish (#1413).
    fn publish_directory(&mut self) {
        if self.pace_publishes {
            self.directory_dirty = true;
            return;
        }
        if let Some(tx) = &self.directory_watch {
            drop(tx.send_replace(self.directory.clone()));
            self.stats.record_directory_publish();
        }
    }

    /// Set seed addresses used to bootstrap a join.
    ///
    /// While this node knows no live peers, each probe cycle pings these
    /// addresses directly. We never insert a placeholder member for a seed:
    /// the seed's reply carries its real `NodeId`, so membership stays free
    /// of phantom entries even though we joined knowing only an address.
    pub fn set_seeds(&mut self, seeds: Vec<SocketAddr>) {
        self.seeds = seeds;
    }

    /// Whether this node has any seed to join through.
    pub fn has_seeds(&self) -> bool {
        !self.seeds.is_empty()
    }

    /// Probe configured seeds while isolated.
    async fn ping_seeds(&mut self) {
        let addresses = self.seeds.clone();
        for address in addresses {
            let peer = self
                .membership
                .iter()
                .find(|member| member.address == address)
                .map(|member| member.node_id.clone());
            let ping = self.probe_message(GossipPayload::Ping { updates: vec![] }, peer.as_ref());
            self.send(address, &ping).await;
        }
    }

    /// Repair partial membership loss as well as complete isolation. One
    /// retained contact per cycle bounds traffic without depending on which
    /// other peers are currently alive.
    async fn ping_rejoin_contact(&mut self) {
        let Some((node, address)) = self.rejoin_contacts.pop_front() else {
            return;
        };
        self.rejoin_contacts.push_back((node.clone(), address));
        if self
            .membership
            .get(&node)
            .is_some_and(|member| member.state == NodeState::Alive)
        {
            return;
        }
        let ping = self.probe_message(GossipPayload::Ping { updates: vec![] }, Some(&node));
        self.send(address, &ping).await;
    }

    /// Set the membership watch channel for publishing snapshots.
    pub fn set_membership_watch(&mut self, tx: watch::Sender<Vec<MembershipSnapshot>>) {
        self.membership_watch = Some(tx);
    }

    /// Set the roster watch channel, which also reports Dead and Left
    /// members until they are reaped.
    pub fn set_roster_watch(&mut self, tx: watch::Sender<Vec<MembershipSnapshot>>) {
        self.roster_watch = Some(tx);
    }

    /// Publish the current membership to the watch channels if what they
    /// show changed: the live members to the membership watch, every member
    /// to the roster watch. State transitions like Alive→Suspect, which keep
    /// the count constant until the reap, publish promptly to the council
    /// reconciler and `relish nodes`.
    ///
    /// The table counts its own changes ([`MembershipTable::version`] for
    /// the roster, [`MembershipTable::active_version`] for the live view),
    /// so this returns straight away when neither moved and the council
    /// roles didn't change (#2439), and builds only the view that changed.
    /// It used to build both views, then digest and sort them to compare
    /// with the last publish: O(N log N) per publish, which per received
    /// datagram during a mass join was most of a hollow fleet's CPU
    /// (#1413). Public so a benchmark can drive the same step.
    pub fn publish_membership(&mut self) {
        if !self.membership_needs_publish() {
            return;
        }
        // Refresh council/leader flags from the latest Raft-derived roles before
        // snapshotting: a member added since the roles last changed needs its
        // flags too. Clone the value out first so the watch borrow is released
        // before taking `&mut self.membership` (different fields, but the borrow
        // checker can't see that through method calls).
        if let Some(roles) = self
            .council_roles_rx
            .as_mut()
            .map(|rx| rx.borrow_and_update().clone())
        {
            self.membership.set_roles(&roles);
        }
        let active_version = self.membership.active_version();
        if self.last_published_active_version != Some(active_version) {
            self.last_published_active_version = Some(active_version);
            self.stats.record_change(super::stats::now_unix_ms());
            if let Some(tx) = &self.membership_watch {
                #[cfg(test)]
                {
                    self.snapshots_taken += 1;
                }
                // `send_replace` hands the old snapshot back, so it's freed
                // here and not under the channel's lock, where every reader
                // would wait for it.
                drop(tx.send_replace(self.membership.snapshot()));
                self.stats.record_membership_publish();
            }
        }
        let version = self.membership.version();
        if self.last_published_version != Some(version) {
            self.last_published_version = Some(version);
            if let Some(tx) = &self.roster_watch {
                #[cfg(test)]
                {
                    self.snapshots_taken += 1;
                }
                drop(tx.send_replace(self.membership.roster()));
            }
        }
    }

    /// Whether [`Self::publish_membership`] has anything to publish.
    fn membership_needs_publish(&self) -> bool {
        let roles_changed = self
            .council_roles_rx
            .as_ref()
            .is_some_and(|rx| rx.has_changed().unwrap_or(false));
        roles_changed
            || self.last_published_version != Some(self.membership.version())
            || self.last_published_active_version != Some(self.membership.active_version())
    }

    /// Publish the membership and any pending directory change, if there is
    /// one, unless `run` published less than [`PUBLISH_INTERVAL`] ago: then
    /// return when to publish instead (#1413).
    ///
    /// `run` used to publish after every datagram that changed the table.
    /// A join sync arrives as a burst of up to 64 datagrams, each adding
    /// members, and every publish costs O(N) here and again in each
    /// subscriber (the council's membership filter, the report aggregator,
    /// the reconcilers), so a node joining a cluster of N did O(N²) work.
    /// Paced, it does O(N) per interval at most, whatever the datagram rate.
    fn publish_paced(&mut self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        if !self.directory_dirty && !self.membership_needs_publish() {
            return None;
        }
        if let Some(last) = self.last_publish_at
            && now < last + PUBLISH_INTERVAL
        {
            return Some(last + PUBLISH_INTERVAL);
        }
        self.last_publish_at = Some(now);
        self.publish_membership();
        if std::mem::take(&mut self.directory_dirty)
            && let Some(tx) = &self.directory_watch
        {
            drop(tx.send_replace(self.directory.clone()));
            self.stats.record_directory_publish();
        }
        None
    }

    /// Add a seed node to bootstrap cluster discovery.
    pub fn add_seed(&mut self, node_id: NodeId, address: SocketAddr) {
        self.membership
            .add_node(node_id, address, 1, NodeLabels::Unheard, Instant::now());
    }

    /// Announce graceful departure from the cluster.
    ///
    /// Sets own state to Left, enqueues the update for dissemination,
    /// and sends a best-effort burst of PINGs to spread the update
    /// quickly. The node does not wait for acknowledgement.
    pub async fn leave(&mut self) {
        let now = Instant::now();
        self.left = true;

        // Mark ourselves as Left
        if let Some(member) = self.membership.get_mut(&self.node_id) {
            member.state = NodeState::Left;
            member.state_changed = now;
        }

        // Enqueue Left update for dissemination
        self.dissemination.enqueue(
            MembershipUpdate {
                node_id: self.node_id.clone(),
                address: self.address,
                state: NodeState::Left,
                incarnation: self.incarnation,
            },
            self.membership.len(),
        );

        // Best-effort fanout to accelerate propagation
        let peers: Vec<SocketAddr> = self
            .membership
            .alive_members()
            .into_iter()
            .filter(|m| m.node_id != self.node_id)
            .map(|m| m.address)
            .take(Self::MAX_LEAVE_FANOUT)
            .collect();

        for peer_addr in peers {
            let ping = self.probe_message(GossipPayload::Ping { updates: vec![] }, None);
            self.send(peer_addr, &ping).await;
        }
    }

    /// Run the protocol loop until cancelled.
    ///
    /// On shutdown, announces graceful departure via [`Self::leave()`] before
    /// returning, so other nodes learn about the departure immediately
    /// rather than waiting for the suspicion timeout.
    pub async fn run(&mut self, shutdown: CancellationToken) {
        let mut interval = tokio::time::interval(self.config.protocol_interval);
        self.pace_publishes = true;
        // When a deferred publish is due, if one is.
        let mut publish_due: Option<tokio::time::Instant> = None;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    self.leave().await;
                    break;
                }
                _ = interval.tick() => {
                    self.run_one_cycle().await;
                }
                msg = self.transport.recv() => {
                    if let Some((from, message)) = msg {
                        self.handle_message(from, message).await;
                    }
                }
                () = sleep_until_due(publish_due) => {}
            }
            publish_due = self.publish_paced(tokio::time::Instant::now());
        }
    }

    /// Run a single probe cycle.
    ///
    /// Picks a random peer, pings it, waits for ACK (or does indirect
    /// probing), and promotes expired suspects to dead. Exposed publicly
    /// so tests can drive the protocol step-by-step.
    pub async fn run_one_cycle(&mut self) {
        // A node-kill fault makes this node play dead. A dead process runs
        // no failure detector, and every probe would fail anyway, so any
        // verdict reached now would be about the gate, not the peer.
        if self.node_gate.is_quiesced() {
            return;
        }
        self.refresh_own_job_capabilities();
        // An explicit departure retires a contact; a failure does not. Inspect
        // Left before reaping, while that distinction still exists.
        self.rejoin_contacts.retain(|(node, _)| {
            self.membership
                .get(node)
                .is_none_or(|member| member.state != NodeState::Left)
        });
        self.promote_expired_suspects();
        let now = Instant::now();
        self.reap_departed(now);
        self.ping_rejoin_contact().await;

        // An isolated node stays due, so it syncs with the first peer it
        // finds rather than a whole interval later. A joiner still learning
        // a page per exchange syncs again straight away (#2442).
        let joining = self.last_push_pull.is_some_and(|(_, known)| {
            self.membership.len() >= known.saturating_add(MAX_SYNC_ENTRIES)
        });
        // News is flowing: members arrived since the last exchange. Pull
        // again sooner, from a random peer, and push our newest (#1413).
        let news = self.has_news();
        let due = if news {
            self.next_push_pull
                .min(self.last_push_pull_at + self.news_push_pull_interval())
        } else {
            self.next_push_pull
        };
        let sweeping = self.sweep.is_some_and(|(_, left)| left > 0);
        if (joining || sweeping || now >= due) && self.push_pull(joining || sweeping).await {
            self.next_push_pull = now + self.config.push_pull_interval;
            self.last_push_pull_at = now;
            if sweeping {
                self.sweep = self
                    .sweep
                    .and_then(|(peer, left)| (left > 1).then_some((peer, left - 1)));
            }
        }

        let target = self.pick_probe_target();
        let Some((target_id, target_addr)) = target else {
            // Bootstrap may have no configured seeds. Remembered direct
            // contacts give it a route back even after every member is reaped.
            self.ping_seeds().await;
            return;
        };

        // Carry our claim about the target, if it isn't Alive to us, so a
        // suspected target hears it from its suspecter and refutes (#2441).
        let ping = self.probe_message(GossipPayload::Ping { updates: vec![] }, Some(&target_id));
        self.send(target_addr, &ping).await;

        // Wait for ACK
        let got_ack = self
            .wait_for_ack(&target_id, self.config.probe_timeout)
            .await;
        if got_ack {
            return;
        }

        // No direct ACK — try indirect probes
        let relays = self.pick_relays(&target_id);
        for relay_addr in relays {
            let ping_req = self.probe_message(
                GossipPayload::PingReq {
                    target: target_id.clone(),
                    requester: self.node_id.clone(),
                    updates: vec![],
                },
                None,
            );
            self.send(relay_addr, &ping_req).await;
        }

        // Wait for an indirect ACK, or a late direct one. Wait even with no
        // relays: in a three-node cluster that has lost one member, the lost
        // member is the only possible relay, and suspecting the healthy peer
        // after a single `probe_timeout` would halve the evidence every other
        // probe gets. One slow ACK on a loaded host was enough.
        let got_late_or_indirect = self
            .wait_for_ack(&target_id, self.config.probe_timeout)
            .await;
        if got_late_or_indirect {
            return;
        }

        // No ACK at all — mark as suspect, unless the gate closed while we
        // waited: then the silence is ours, not the target's.
        if !self.node_gate.is_quiesced() && self.membership.suspect(&target_id) {
            self.stats.record_suspicion();
            self.dissemination.enqueue(
                MembershipUpdate {
                    node_id: target_id.clone(),
                    address: target_addr,
                    state: NodeState::Suspect,
                    // The suspicion is about `target_id`, so it must carry the
                    // target's incarnation — not the prober's (`ping.sender` is
                    // this node). A wrong incarnation is either discarded by
                    // peers (detection stops propagating) or wrongly overrides
                    // fresher Alive state.
                    incarnation: self.membership_incarnation_of(&target_id),
                },
                self.membership.len(),
            );
        }
    }

    /// Reap members that have been Dead or Left past `cleanup_timeout`, and
    /// expire old sequence floors.
    ///
    /// A reaped member's last accepted sequence becomes its floor, kept for
    /// [`SEQUENCE_FLOOR_RETENTION`]. Forgetting it with the member would make
    /// the member's old datagrams count as fresh again. The same node really coming back is still heard: its
    /// counter carries on from where it was, or restarts from the wall
    /// clock, above the floor either way.
    fn reap_departed(&mut self, now: Instant) {
        // A leader hint nobody has re-advertised for a minute goes, even
        // with no datagram to trigger it (#2406).
        if self.directory.expire_leader(now) {
            self.publish_directory();
        }
        self.sequence_floors.retain(|_, floor| floor.expires > now);
        let reaped = self
            .membership
            .reap_expired_dead(self.config.cleanup_timeout, now);
        if reaped.is_empty() {
            return;
        }
        let reaped: Vec<NodeId> = reaped
            .into_iter()
            .map(|(node, incarnation)| {
                // A member we never heard from directly has no sequence to
                // keep, only its tombstone.
                let freshness = self.sequences.remove(&node).unwrap_or(Freshness::UNHEARD);
                self.retain_floor(
                    node.clone(),
                    freshness,
                    Some(incarnation),
                    now + SEQUENCE_FLOOR_RETENTION,
                );
                self.stale_answers.remove(&node);
                node
            })
            .collect();
        if self.directory.prune(&reaped) {
            self.publish_directory();
        }
    }

    /// Keep a sequence floor for `node`, raising an existing one (and its
    /// tombstone, if `reaped_incarnation` gives one). When the table is
    /// full, the floor closest to expiring makes room.
    fn retain_floor(
        &mut self,
        node: NodeId,
        freshness: Freshness,
        reaped_incarnation: Option<u64>,
        expires: Instant,
    ) {
        if let Some(floor) = self.sequence_floors.get_mut(&node) {
            floor.freshness = floor.freshness.max(freshness);
            floor.reaped_incarnation = floor.reaped_incarnation.max(reaped_incarnation);
            floor.expires = floor.expires.max(expires);
            return;
        }
        if self.sequence_floors.len() >= MAX_SEQUENCE_FLOORS {
            let soonest = self
                .sequence_floors
                .iter()
                .min_by_key(|(_, floor)| floor.expires)
                .map(|(node, _)| node.clone());
            if let Some(soonest) = soonest {
                self.sequence_floors.remove(&soonest);
            }
        }
        self.sequence_floors.insert(
            node,
            RetainedFloor {
                freshness,
                reaped_incarnation,
                expires,
                logged: false,
            },
        );
    }

    /// Fold floors a peer sent in anti-entropy into ours.
    ///
    /// For a member that's down but not yet reaped, a peer's floor raises
    /// our sequence for it, so by the reap every node agrees on the highest
    /// sequence any of them accepted: a datagram the member sent to someone
    /// else is no newer than our floor. A floor for a sender we hear
    /// directly and consider up is ignored (our own record is what counts),
    /// and so is a floor about this node.
    fn merge_floors(&mut self, sender: &NodeId, floors: &[SequenceFloor], now: Instant) {
        for floor in floors {
            if floor.node_id == self.node_id {
                continue;
            }
            if floor.incarnation > MAX_INCARNATION {
                self.implausible.record(now, sender, "a sequence floor");
                continue;
            }
            let freshness = Freshness {
                incarnation: floor.incarnation,
                sequence: floor.sequence,
            };
            if let Some(last) = self.sequences.get_mut(&floor.node_id) {
                let departing = self
                    .membership
                    .get(&floor.node_id)
                    .is_some_and(|member| member.state.is_down());
                if departing {
                    *last = (*last).max(freshness);
                }
                continue;
            }
            let remaining =
                Duration::from_secs(u64::from(floor.expires_in_secs)).min(SEQUENCE_FLOOR_RETENTION);
            if remaining.is_zero() {
                continue;
            }
            self.retain_floor(floor.node_id.clone(), freshness, None, now + remaining);
        }
    }

    /// The floors for one exchange, each with its remaining time: all of
    /// them when they fit in [`MAX_SYNC_FLOORS`], otherwise the next window,
    /// rotating through them (sorted by node id) one exchange at a time.
    ///
    /// Members that are down but not yet reaped go too, at the full
    /// retention: they'll be floors once reaped, and sharing them now lets
    /// the cluster agree on each one first.
    fn floor_window(&mut self, now: Instant) -> Vec<SequenceFloor> {
        let retention_secs = u32::try_from(SEQUENCE_FLOOR_RETENTION.as_secs()).unwrap_or(u32::MAX);
        let departing: Vec<SequenceFloor> = self
            .membership
            .iter()
            .filter(|member| member.state.is_down())
            .filter_map(|member| {
                self.sequences
                    .get(&member.node_id)
                    .map(|freshness| SequenceFloor {
                        node_id: member.node_id.clone(),
                        incarnation: freshness.incarnation,
                        sequence: freshness.sequence,
                        expires_in_secs: retention_secs,
                    })
            })
            .collect();
        let mut floors: Vec<SequenceFloor> = self
            .sequence_floors
            .iter()
            .filter(|(_, floor)| floor.expires > now && floor.freshness != Freshness::UNHEARD)
            .map(|(node, floor)| SequenceFloor {
                node_id: node.clone(),
                incarnation: floor.freshness.incarnation,
                sequence: floor.freshness.sequence,
                expires_in_secs: u32::try_from(floor.expires.duration_since(now).as_secs())
                    .unwrap_or(u32::MAX),
            })
            .chain(departing)
            .collect();
        floors.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));
        if floors.len() <= MAX_SYNC_FLOORS {
            return floors;
        }
        let start = self.floor_cursor % floors.len();
        self.floor_cursor = start + MAX_SYNC_FLOORS;
        floors
            .iter()
            .cycle()
            .skip(start)
            .take(MAX_SYNC_FLOORS)
            .cloned()
            .collect()
    }

    /// Handle an incoming gossip message. Returns `false` if it was dropped
    /// unread: a different protocol generation, a datagram naming this node
    /// as its sender, or a sequence number at or below the last one
    /// accepted from its sender, or its floor (a replay or duplicate).
    pub async fn handle_message(&mut self, from: SocketAddr, message: GossipMessage) -> bool {
        if message.version != GossipMessage::VERSION
            || message.state_format != crate::compatibility::CURRENT.state
        {
            return false;
        }
        // A datagram in our own name tells us nothing we don't know: it's
        // our own PING to a seed list that names us, or an old one of ours
        // come back. There's no sequence to check it against (we don't track
        // our own), and applying it could only move our own address or roll
        // our directory entry back.
        if message.sender == self.node_id {
            return false;
        }
        let now = Instant::now();
        if message.incarnation > MAX_INCARNATION {
            self.implausible.record(now, &message.sender, "a datagram");
            return false;
        }
        // Replay protection comes before anything is applied. The HMAC proves
        // the sender wrote these bytes once, not that it wrote them just now:
        // a captured datagram replayed from another socket would otherwise
        // move the sender's address there, and an old extension would roll
        // its directory fields (recovery epoch included) back.
        if let Err(held) = self.admit_sequence(&message, now) {
            self.answer_stale(from, &message.sender, held, now).await;
            return false;
        }

        // Fold the directory extension in first — endpoint knowledge and the
        // leader hint are useful even if the membership payload is stale.
        // Only the sender's own extension counts: it's the one the sequence
        // number above vouches for.
        let extension = message
            .extension
            .as_ref()
            .filter(|extension| extension.node_id == message.sender);
        if let Some(extension) = extension {
            self.ingest_extension(extension);
        }

        // Register the sender at the socket it came from. A relayed ACK's
        // sender is the relay itself, so this records the relay at its own
        // socket, never the probed node at the relay's (M13).
        if from != self.address {
            self.rejoin_contacts
                .retain(|(node, _)| node != &message.sender);
            self.rejoin_contacts
                .push_back((message.sender.clone(), from));
            if self.rejoin_contacts.len() > Self::MAX_REJOIN_CONTACTS {
                self.rejoin_contacts.pop_front();
            }
        }
        // Whether the sender was down or suspect to us at a lower
        // incarnation: then this datagram is its refutation or its return,
        // which `add_node` applies directly, so nothing below would re-queue
        // it (#2441).
        let overturned = self.membership.get(&message.sender).is_some_and(|member| {
            member.state != NodeState::Alive
                && member.state != NodeState::Left
                && message.incarnation > member.incarnation
        });
        let is_new = self.membership.add_node(
            message.sender.clone(),
            from,
            message.incarnation,
            NodeLabels::Unheard,
            now,
        );

        // Mirror the freshly-registered sender's advertised labels onto its
        // membership record. `ingest_extension` above ran before `add_node`,
        // so a first-contact sender wouldn't yet have a record to label;
        // do it here now the record exists.
        if let Some(extension) = extension {
            self.membership
                .set_labels(&extension.node_id, &extension.labels);
        }

        // Disseminate newly discovered nodes so the whole cluster learns,
        // and a peer's refutation or return ahead of everything else.
        if is_new || overturned {
            let update = MembershipUpdate {
                node_id: message.sender.clone(),
                address: from,
                state: NodeState::Alive,
                incarnation: message.incarnation,
            };
            let size = self.membership.len();
            if overturned {
                self.dissemination.enqueue_urgent(update, size);
            } else {
                self.dissemination.enqueue(update, size);
            }
        }

        // Process piggybacked updates
        self.stats.record_updates(message.payload.updates().len());
        for update in message.payload.updates() {
            if update.incarnation > MAX_INCARNATION {
                self.implausible
                    .record(now, &message.sender, "a membership update");
                continue;
            }
            if self.tombstoned(update, now) {
                continue;
            }
            let was_down_or_suspect = self
                .membership
                .get(&update.node_id)
                .is_some_and(|member| member.state != NodeState::Alive);
            let changed = self.membership.apply_update(update, now);
            if changed {
                // Re-disseminate to other nodes. An Alive that overturns a
                // failure claim goes first at every hop (#2441), or the
                // suspicion timers win the race while it waits behind a
                // correlated failure's rumours.
                let size = self.membership.len();
                if was_down_or_suspect && update.state == NodeState::Alive {
                    self.dissemination.enqueue_urgent(update.clone(), size);
                } else {
                    self.dissemination.enqueue(update.clone(), size);
                }
            }

            // If we're being suspected, declared dead, or reported as having
            // left, refute it. Refuting Dead matters as much as Suspect:
            // without it a false Dead about us is unrecoverable until the 60s
            // reap (we'd be invisible to scheduling and the council the whole
            // time). A higher incarnation resurrects us — see
            // `resolve_conflict`.
            //
            // Left is here for the same reason (O9). We only ever announce our
            // own departure on the way down, so a Left about us arriving at a
            // running node is a replay of an older one; refuting it at a higher
            // incarnation is the only way back, and it's a route nobody else
            // can take — peers can't mint our incarnation numbers.
            let refutable = match update.state {
                NodeState::Suspect | NodeState::Dead => true,
                NodeState::Left => !self.left,
                NodeState::Alive => false,
            };
            // A claim below our incarnation has already lost to our own
            // record (the higher incarnation wins), so refuting it would
            // only raise the incarnation and spread a refutation for nothing.
            if update.node_id == self.node_id && refutable && update.incarnation >= self.incarnation
            {
                self.refute(update.incarnation);
            }
        }

        // Handle the message type
        match &message.payload {
            GossipPayload::Ping { .. } => {
                // A returning peer can refute a retained Dead claim even when
                // ordinary dissemination has already forgotten that update.
                let ack = self.probe_message(
                    GossipPayload::Ack {
                        updates: vec![],
                        relayed_for: None,
                    },
                    Some(&message.sender),
                );
                self.send(from, &ack).await;
            }
            GossipPayload::PingReq {
                target, requester, ..
            } => {
                // Probe the target on the requester's behalf. We don't wait
                // for the answer here: a relay that waited inline stopped
                // answering everyone else for a whole probe timeout. The
                // target's ACK arrives through this function like any other
                // message, and the Ack arm forwards it.
                if let Some(target_addr) = self.membership.get(target).map(|m| m.address) {
                    let ping = self.probe_message(GossipPayload::Ping { updates: vec![] }, None);
                    self.send(target_addr, &ping).await;
                    self.expect_relay_ack(target.clone(), requester.clone());
                }
            }
            GossipPayload::Sync {
                floors,
                wants_reply,
                known_members,
                ..
            } => {
                if let Some(sender) = &self.synced_watch {
                    sender.send_if_modified(|synced| !std::mem::replace(synced, true));
                }
                self.merge_floors(&message.sender, floors, now);
                self.note_sync_datagram(from, *wants_reply, *known_members, now);
                // The entries were merged above like any piggybacked update.
                // Answer a request with our own table; never answer a reply,
                // or two nodes would bounce their tables back and forth.
                if *wants_reply {
                    self.answer_sync(from, &message.sender, *known_members, now)
                        .await;
                }
            }
            GossipPayload::Stale {
                held_incarnation,
                held_sequence,
                ..
            } => {
                // A peer dropped one of our datagrams as no fresher than
                // what it holds. If what it holds is fresher than anything
                // we've sent, it's from an earlier run: we restarted, and our
                // counter may have started lower. Refute past it so our next
                // datagram is heard. Otherwise it was a duplicate or a
                // reordered datagram of ours, and there's nothing to do.
                let held = Freshness {
                    incarnation: *held_incarnation,
                    sequence: *held_sequence,
                };
                if *held_incarnation > MAX_INCARNATION {
                    self.implausible
                        .record(now, &message.sender, "a stale answer");
                } else if !self.left && self.behind(held) {
                    self.refute(*held_incarnation);
                }
            }
            GossipPayload::Ack { relayed_for, .. } => {
                if relayed_for.is_none()
                    && let Some(sender) = &self.rejoin_watch
                {
                    sender.send_replace(true);
                }
                // Mark the acknowledged node alive: the sender itself, or the
                // probed node a relay vouches for.
                let acknowledged = relayed_for.as_ref().unwrap_or(&message.sender);
                self.membership.acknowledge(acknowledged, now);
                if relayed_for.is_none() {
                    self.forward_relay_acks(&message.sender).await;
                }
            }
        }
        true
    }

    /// Whether `update` is a stale `Alive` about a member this node reaped:
    /// one at or below the incarnation it was reaped at, about a member not
    /// in the table (#2474). A peer that missed the death (it was cut off,
    /// or the rotating sync window never showed it) still says `Alive`, and
    /// without the tombstone one such rumour re-added the member on every
    /// node. A higher incarnation is a real return, and passes.
    fn tombstoned(&self, update: &MembershipUpdate, now: Instant) -> bool {
        update.state == NodeState::Alive
            && self.membership.get(&update.node_id).is_none()
            && self
                .sequence_floors
                .get(&update.node_id)
                .filter(|floor| floor.expires > now)
                .and_then(|floor| floor.reaped_incarnation)
                .is_some_and(|tombstone| update.incarnation <= tombstone)
    }

    /// Remember that we pinged `target` for `requester`, so its ACK can be
    /// forwarded when it arrives within one probe timeout.
    fn expect_relay_ack(&mut self, target: NodeId, requester: NodeId) {
        let now = tokio::time::Instant::now();
        self.pending_relays.retain(|relay| relay.expires > now);
        if self.pending_relays.len() >= MAX_PENDING_RELAYS {
            self.pending_relays.pop_front();
        }
        self.pending_relays.push_back(PendingRelay {
            target,
            requester,
            expires: now + self.config.probe_timeout,
        });
    }

    /// `target` just acknowledged us directly: forward an ACK vouching for
    /// it to everyone whose indirect probe of it we are still running.
    async fn forward_relay_acks(&mut self, target: &NodeId) {
        let now = tokio::time::Instant::now();
        let mut requesters = Vec::new();
        self.pending_relays.retain(|relay| {
            if relay.expires <= now {
                return false;
            }
            if relay.target == *target {
                requesters.push(relay.requester.clone());
                return false;
            }
            true
        });
        for requester in requesters {
            let Some(address) = self.membership.get(&requester).map(|m| m.address) else {
                continue;
            };
            let ack = self.probe_message(
                GossipPayload::Ack {
                    updates: vec![],
                    relayed_for: Some(target.clone()),
                },
                Some(&requester),
            );
            self.send(address, &ack).await;
        }
    }

    /// Bump incarnation and disseminate an Alive update to refute suspicion.
    /// Refute a Suspect/Dead claim about this node by broadcasting a fresh
    /// Alive at a higher incarnation.
    ///
    /// `offending_incarnation` is the incarnation of the claim being refuted.
    /// We jump *past* it — `max(local, offending) + 1` — rather than merely
    /// `local + 1` (M12). A node that reached incarnation 50, crashed while
    /// peers held it Dead@50, and restarted at 1 would otherwise need ~49
    /// refutes (often longer than the 60s reap) before its Alive out-ranks the
    /// stale Dead. Seeding from the seen value means a single refute wins.
    ///
    /// The step saturates at [`MAX_INCARNATION`]: a claim at the ceiling
    /// burns this node's headroom (it can't out-rank it), but nothing wraps.
    fn refute(&mut self, offending_incarnation: u64) {
        self.incarnation = self
            .incarnation
            .max(offending_incarnation)
            .saturating_add(1)
            .min(MAX_INCARNATION);
        let update = MembershipUpdate {
            node_id: self.node_id.clone(),
            address: self.address,
            state: NodeState::Alive,
            incarnation: self.incarnation,
        };
        // Apply the refutation to our own record too, not just the outbound
        // queue (O9). The claim we're refuting was applied a moment ago, so
        // without this a node tells the cluster it's Alive while its own
        // membership table — the one its scheduler and council reads see —
        // still holds it Suspect, Dead or Left.
        self.membership.apply_update(&update, Instant::now());
        // Ahead of every queued Suspect and Dead: a falsely suspected node
        // that waits behind a rack failure's backlog flaps.
        self.dissemination
            .enqueue_urgent(update, self.membership.len());
    }

    /// Start an anti-entropy exchange with one random live peer.
    ///
    /// Pushes our membership table (or the next window of it, see
    /// `membership_window`) and asks the peer to push its own back.
    /// Both sides merge under the ordinary SWIM precedence, so a stale entry
    /// can't resurrect a dead node or undo a refutation. Returns `false` when
    /// there is no live peer to sync with.
    ///
    /// `same_peer` asks for the peer of the last exchange, while it's still
    /// alive: a joiner pages through one peer's table (#2442).
    pub async fn push_pull(&mut self, same_peer: bool) -> bool {
        let mut candidates: Vec<_> = self
            .membership
            .alive_members()
            .into_iter()
            .filter(|m| m.node_id != self.node_id)
            .map(|m| (m.node_id.clone(), m.address))
            .collect();
        candidates.sort_unstable();
        let last = self
            .last_push_pull
            .map(|(address, _)| address)
            .filter(|address| same_peer && candidates.iter().any(|(_, a)| a == address));
        let Some(address) = last.or_else(|| {
            candidates
                .choose(&mut self.rng)
                .map(|(_, address)| *address)
        }) else {
            return false;
        };
        // What we push: our newest members while news is flowing, so the
        // peer learns them as we learn its (#1413); otherwise the next
        // window of the table, the rotation that repairs anything missed.
        let window = if self.has_news() {
            self.newest_members(MAX_SYNC_ENTRIES)
        } else {
            self.membership_window()
        };
        self.last_push_pull = Some((address, self.membership.len()));
        self.awaiting_reply = Some(address);
        self.send_membership(address, true, window, MAX_SYNC_DATAGRAMS)
            .await;
        true
    }

    /// Sort a `Sync` datagram from `from` into a reply to our last push-pull
    /// or not, and note what a reply says (#1413).
    ///
    /// Nothing on the wire marks a reply: a request is a burst whose first
    /// datagram wants a reply and whose others don't, like a reply's. So a
    /// datagram counts as the reply only if it comes from the peer we last
    /// asked and that peer hasn't sent a request of its own since; when it
    /// has, the two bursts can't be told apart, and neither is read as a
    /// reply until we ask again.
    fn note_sync_datagram(
        &mut self,
        from: SocketAddr,
        wants_reply: bool,
        known_members: u32,
        now: Instant,
    ) {
        let Some(peer) = self.awaiting_reply else {
            return;
        };
        if peer != from {
            return;
        }
        if wants_reply {
            self.awaiting_reply = None;
            return;
        }
        self.note_sync_reply(from, known_members, now);
    }

    /// Note what a reply to our push-pull says about its sender's table:
    /// how many live members it holds. A peer that holds more than we do
    /// has some we lack, and they needn't be its newest; so we sweep its
    /// table, one exchange per cycle with the same peer, and stop as soon as
    /// a reply shows we've caught up (#1413).
    ///
    /// Live counts, on both sides: a table also holds down members until
    /// they're reaped, and an update can't introduce a member as down, so a
    /// gap made of them never closes. And one budget per sweep, enough
    /// exchanges for windows to cover the peer's table, with the next sweep
    /// of the same peer a whole `push_pull_interval` later: a gap that can't
    /// close (members we hold as dead at a higher incarnation, or a 0.3.4
    /// peer that counts its down members) costs one sweep per exchange we
    /// start, not an exchange every cycle. Another peer may start one
    /// sooner: during a mass join every peer keeps learning members, and a
    /// node that had to wait out the interval after each budget joined more
    /// slowly.
    fn note_sync_reply(&mut self, from: SocketAddr, known_members: u32, now: Instant) {
        let theirs = usize::try_from(known_members).unwrap_or(usize::MAX);
        if theirs <= self.membership.active_len() {
            self.sweep = None;
            return;
        }
        let rested = self.last_sweep.is_none_or(|(peer, at)| {
            peer != from || now.saturating_duration_since(at) >= self.config.push_pull_interval
        });
        if self.sweep.is_none() && rested {
            let exchanges = theirs.div_ceil(MAX_SYNC_ENTRIES).min(MAX_SWEEP_EXCHANGES);
            self.sweep = Some((from, exchanges));
            self.last_sweep = Some((from, now));
        }
    }

    /// Whether members arrived since the last anti-entropy exchange.
    fn has_news(&self) -> bool {
        self.last_push_pull
            .is_some_and(|(_, known)| self.membership.len() > known)
    }

    /// How soon a node with news syncs again: a fifth of
    /// `push_pull_interval`, 2 s by default (#1413).
    ///
    /// After a mass join every node is missing the members that joined
    /// after it, and the rumours that carry them queue behind thousands of
    /// others: a node relays each about once per pass through its queue,
    /// so they spread one hop per pass, and the join took 140 s at 500
    /// nodes and 250 s at 1,000. Anti-entropy at 10 s spread news little
    /// faster. A node that is still learning members pulls five times as
    /// often, and pushes what it learnt last, so the news travels by
    /// exchange as well as by rumour; once a whole exchange interval brings
    /// nothing new, it's back to every 10 s.
    fn news_push_pull_interval(&self) -> Duration {
        self.config.push_pull_interval / 5
    }

    /// Answer a push-pull request from `requester`, which holds
    /// `known_members` live members (a 0.3.4 node counts its down ones too,
    /// which only makes it look less behind). Compared with our live count:
    ///
    /// - a page of our whole table if it's joining (it knows more than a
    ///   page fewer members than we hold live, or it's part-way through
    ///   paging), paged through with a cursor (#2442);
    /// - a catch-up answer if it's behind by less than that: our newest
    ///   members, as many as it lacks, then the next window of our table
    ///   from a cursor kept apart from the joiners' (#1413);
    /// - otherwise one anti-entropy window.
    ///
    /// A peer behind us is missing members, and the ones it's most likely
    /// missing are the newest: whatever joined after its last full sync.
    /// A rotating window found those by chance, one window per exchange,
    /// which after a mass join left the last members to be learnt waiting
    /// minutes; and a page in name order started from the first names,
    /// which a node that joined early already had. A requester gets at most
    /// one page or newest-first answer per half protocol period, so a peer
    /// repeating requests can't turn one datagram into a page every time.
    async fn answer_sync(
        &mut self,
        to: SocketAddr,
        requester: &NodeId,
        known_members: u32,
        now: Instant,
    ) {
        let ours = self.membership.len();
        let live = self.membership.active_len();
        let known = usize::try_from(known_members).unwrap_or(usize::MAX);
        let page_cursor = self.join_cursors.get(requester).copied();
        let catch_up_cursor = self.catch_up_cursors.get(requester).copied();
        // A joiner part-way through our table carries on paging to the end,
        // however few members it lacks by then.
        let paging = page_cursor.is_some_and(|c| c.next > 0 && c.next < ours);
        let joining = ours > MAX_SYNC_ENTRIES
            && (known.saturating_add(MAX_JOIN_SYNC_ENTRIES.min(ours / 2)) < live
                || (paging && known.saturating_add(MAX_SYNC_ENTRIES) < live));
        let behind = ours > MAX_SYNC_ENTRIES && known < live;
        let paced = [page_cursor, catch_up_cursor]
            .iter()
            .flatten()
            .any(|c| now.saturating_duration_since(c.served) < self.config.protocol_interval / 2);
        if !behind || paced {
            let window = self.membership_window();
            self.send_membership(to, false, window, MAX_SYNC_DATAGRAMS)
                .await;
            return;
        }
        if !joining {
            let start = catch_up_cursor.map_or(0, |c| c.next);
            let (answer, next) = self.catch_up_answer(live - known, start);
            self.send_membership(to, false, answer, MAX_JOIN_SYNC_DATAGRAMS)
                .await;
            remember_cursor(&mut self.catch_up_cursors, requester, next, now);
            return;
        }
        let mut entries: Vec<MembershipUpdate> = self
            .membership
            .iter()
            .map(|m| MembershipUpdate {
                node_id: m.node_id.clone(),
                address: m.address,
                state: m.state,
                incarnation: m.incarnation,
            })
            .collect();
        entries.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));
        let start = page_cursor.map_or(0, |c| c.next);
        let start = if start >= entries.len() { 0 } else { start };
        let page: Vec<MembershipUpdate> = entries
            .into_iter()
            .skip(start)
            .take(MAX_JOIN_SYNC_ENTRIES)
            .collect();
        let sent = self
            .send_membership(to, false, page, MAX_JOIN_SYNC_DATAGRAMS)
            .await;
        remember_cursor(&mut self.join_cursors, requester, start + sent, now);
    }

    /// What a peer behind us by `missing` members gets (#1413): our newest
    /// `missing` members, which are most likely the ones it lacks, then the
    /// next 64 of our table in name order from `cursor`, which a peer that
    /// lacks older members sweeps through exchange by exchange. Returns the
    /// entries and where the requester's next window starts.
    fn catch_up_answer(&self, missing: usize, cursor: usize) -> (Vec<MembershipUpdate>, usize) {
        let newest = self.newest_members(missing.min(MAX_JOIN_SYNC_ENTRIES - MAX_SYNC_ENTRIES));
        let mut table: Vec<&super::membership::NodeMembership> = self.membership.iter().collect();
        table.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));
        let start = if cursor >= table.len() { 0 } else { cursor };
        let window: Vec<MembershipUpdate> = table
            .iter()
            .cycle()
            .skip(start)
            .take(MAX_SYNC_ENTRIES.min(table.len()))
            .filter(|m| !newest.iter().any(|n| n.node_id == m.node_id))
            .map(|m| MembershipUpdate {
                node_id: m.node_id.clone(),
                address: m.address,
                state: m.state,
                incarnation: m.incarnation,
            })
            .collect();
        let next = (start + MAX_SYNC_ENTRIES) % table.len().max(1);
        let mut answer = newest;
        answer.extend(window);
        (answer, next)
    }

    /// Up to `count` (and at most a page) of our members, the ones we first
    /// saw most recently first (#1413).
    fn newest_members(&self, count: usize) -> Vec<MembershipUpdate> {
        let mut members: Vec<&super::membership::NodeMembership> = self.membership.iter().collect();
        members.sort_unstable_by(|a, b| {
            b.first_seen
                .cmp(&a.first_seen)
                .then_with(|| b.node_id.cmp(&a.node_id))
        });
        members
            .into_iter()
            .take(count.min(MAX_JOIN_SYNC_ENTRIES))
            .map(|m| MembershipUpdate {
                node_id: m.node_id.clone(),
                address: m.address,
                state: m.state,
                incarnation: m.incarnation,
            })
            .collect()
    }

    /// Send our membership table to `target` as a burst of `Sync` datagrams,
    /// then our sequence floors in datagrams of their own. Only the first
    /// datagram carries `wants_reply`, so the peer answers once.
    ///
    /// Sync datagrams go out unstamped: the directory extension can take
    /// ~1,100 bytes with a full label set, and every probe already carries it,
    /// so the whole UDP budget goes to membership entries instead.
    ///
    /// Sends `entries` in at most `max_datagrams` datagrams, and returns how
    /// many of them went.
    async fn send_membership(
        &mut self,
        target: SocketAddr,
        wants_reply: bool,
        entries: Vec<MembershipUpdate>,
        max_datagrams: usize,
    ) -> usize {
        // Live members only: a table also holds down ones until they're
        // reaped, which a peer can't learn from us (#1413).
        let known_members = u32::try_from(self.membership.active_len()).unwrap_or(u32::MAX);
        let mut syncs = self.sync_datagrams(entries, |entries, first| GossipPayload::Sync {
            entries,
            floors: vec![],
            wants_reply: wants_reply && first,
            known_members,
        });
        syncs.truncate(max_datagrams);
        let sent = syncs.iter().map(|sync| sync.payload.updates().len()).sum();
        let floors = self.floor_window(Instant::now());
        syncs.extend(
            self.sync_datagrams(floors, |floors, _| GossipPayload::Sync {
                entries: vec![],
                floors,
                wants_reply: false,
                known_members,
            }),
        );
        for sync in &syncs {
            self.send(target, sync).await;
        }
        sent
    }

    /// Pack `items` in order into `Sync` datagrams of at most
    /// [`MAX_PIGGYBACK_UPDATES`] items that each fit
    /// [`MAX_DATAGRAM_BYTES`](super::message::MAX_DATAGRAM_BYTES) (#2394).
    /// Cutting by count alone assumed short node names; a long one made
    /// every datagram too large to send. An item too large for a datagram
    /// of its own is left out, since no datagram could carry it.
    /// `payload` builds a datagram's payload, told whether it's the first.
    fn sync_datagrams<Item: Clone>(
        &self,
        items: Vec<Item>,
        payload: impl Fn(Vec<Item>, bool) -> GossipPayload,
    ) -> Vec<GossipMessage> {
        let message = |batch: &[Item], first: bool| {
            GossipMessage::new(
                self.node_id.clone(),
                self.incarnation,
                payload(batch.to_vec(), first),
            )
        };
        let fits = |batch: &[Item], first: bool| {
            batch.len() <= MAX_PIGGYBACK_UPDATES
                && message(batch, first).encoded_len() <= super::message::MAX_DATAGRAM_BYTES
        };
        let mut datagrams = Vec::new();
        let mut batch: Vec<Item> = Vec::new();
        for item in items {
            batch.push(item);
            if fits(&batch, datagrams.is_empty()) {
                continue;
            }
            // The newest item overflowed: send the rest, start again with it.
            let Some(item) = batch.pop() else { continue };
            if !batch.is_empty() {
                datagrams.push(message(&batch, datagrams.is_empty()));
                batch.clear();
            }
            batch.push(item);
            if !fits(&batch, datagrams.is_empty()) {
                batch.clear();
            }
        }
        if !batch.is_empty() {
            datagrams.push(message(&batch, datagrams.is_empty()));
        }
        datagrams
    }

    /// The membership entries for one exchange: the whole table when it fits
    /// in [`MAX_SYNC_ENTRIES`], otherwise the next window of that many,
    /// rotating through the table (sorted by node id) one exchange at a time.
    ///
    /// Every entry goes, whatever its state. A peer that missed a `Dead` or
    /// `Left` needs to hear it as much as one that missed a join.
    fn membership_window(&mut self) -> Vec<MembershipUpdate> {
        let mut entries: Vec<MembershipUpdate> = self
            .membership
            .iter()
            .map(|m| MembershipUpdate {
                node_id: m.node_id.clone(),
                address: m.address,
                state: m.state,
                incarnation: m.incarnation,
            })
            .collect();
        if entries.len() <= MAX_SYNC_ENTRIES {
            return entries;
        }
        entries.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));
        let start = self.sync_cursor % entries.len();
        self.sync_cursor = start + MAX_SYNC_ENTRIES;
        entries
            .iter()
            .cycle()
            .skip(start)
            .take(MAX_SYNC_ENTRIES)
            .cloned()
            .collect()
    }

    /// Promote suspects whose suspicion timeout has expired to Dead.
    fn promote_expired_suspects(&mut self) {
        let timeout = self.config.suspicion_timeout;
        let now = Instant::now();
        let mut newly_dead = Vec::new();

        for member in self.membership.iter() {
            // Measure from when suspicion *started* (`state_changed`), not from
            // the last ACK. For a gossip-learned peer `last_ack` can be
            // arbitrarily stale, which would promote it to Dead on the first
            // failed probe — skipping the refutation window entirely.
            if member.state == NodeState::Suspect
                && member.node_id != self.node_id
                && now.duration_since(member.state_changed) > timeout
            {
                newly_dead.push((member.node_id.clone(), member.address));
            }
        }

        for (node_id, node_addr) in newly_dead {
            if self.membership.declare_dead(&node_id) {
                let inc = self.membership_incarnation_of(&node_id);
                self.dissemination.enqueue(
                    MembershipUpdate {
                        node_id,
                        address: node_addr,
                        state: NodeState::Dead,
                        incarnation: inc,
                    },
                    self.membership.len(),
                );
            }
        }
    }

    /// Pick a random alive peer to probe (not ourselves).
    pub fn pick_probe_target(&mut self) -> Option<(NodeId, SocketAddr)> {
        let mut candidates: Vec<_> = self
            .membership
            .active_members()
            .into_iter()
            .filter(|m| m.node_id != self.node_id)
            .collect();
        // The table is a HashMap, whose order differs per process; sorting
        // makes the choice depend only on the RNG, so a seeded RNG replays.
        candidates.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));

        let target = candidates.choose(&mut self.rng)?;
        Some((target.node_id.clone(), target.address))
    }

    /// Pick random relay nodes for indirect probing (not ourselves, not the target).
    fn pick_relays(&mut self, target: &NodeId) -> Vec<SocketAddr> {
        let mut candidates: Vec<_> = self
            .membership
            .alive_members()
            .into_iter()
            .filter(|m| m.node_id != self.node_id && m.node_id != *target)
            .collect();
        candidates.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));

        let count = self.config.indirect_probe_count.min(candidates.len());
        candidates
            .sample(&mut self.rng, count)
            .map(|m| m.address)
            .collect()
    }

    /// Replace the OS-seeded RNG with a fixed seed, so a test replays
    /// exactly one probe schedule.
    #[cfg(test)]
    fn seed_rng(&mut self, seed: u64) {
        use rand::SeedableRng;
        self.rng = StdRng::seed_from_u64(seed);
    }

    /// Wait for an ACK from (or about) the target within the timeout.
    ///
    /// Every message that arrives meanwhile goes through `handle_message`:
    /// PINGs are answered, relays served and syncs merged while we wait.
    /// An ACK counts only if `handle_message` accepted it, so a replayed
    /// old ACK can't stand in for a fresh one.
    async fn wait_for_ack(&mut self, target_id: &NodeId, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }

            match tokio::time::timeout(remaining, self.transport.recv()).await {
                Ok(Some((from, message))) => {
                    let acknowledges_target = match &message.payload {
                        GossipPayload::Ack {
                            relayed_for: Some(vouched),
                            ..
                        } => vouched == target_id,
                        GossipPayload::Ack {
                            relayed_for: None, ..
                        } => message.sender == *target_id,
                        _ => false,
                    };

                    let accepted = self.handle_message(from, message).await;

                    if accepted && acknowledges_target {
                        return true;
                    }
                }
                Ok(None) => return false, // Transport shut down
                Err(_) => return false,   // Timeout
            }
        }
    }

    fn membership_incarnation_of(&self, node_id: &NodeId) -> u64 {
        self.membership
            .get(node_id)
            .map(|m| m.incarnation)
            .unwrap_or(0)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mustard::transport::{InMemoryNetwork, InMemoryTransport};
    use std::time::Duration;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn fast_config() -> GossipConfig {
        GossipConfig {
            protocol_interval: Duration::from_millis(50),
            probe_timeout: Duration::from_millis(20),
            suspicion_timeout: Duration::from_millis(100),
            indirect_probe_count: 2,
            cleanup_timeout: Duration::from_millis(200),
            push_pull_interval: Duration::from_millis(500),
        }
    }

    #[tokio::test]
    async fn rejoin_contacts_are_bounded_and_retire_explicit_departures() {
        let net = InMemoryNetwork::new();
        let transport = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("root"), addr(1), fast_config(), transport);
        for number in 2..100 {
            node.handle_message(
                addr(number),
                GossipMessage::new(
                    NodeId::new(format!("peer-{number}")),
                    1,
                    GossipPayload::Ping { updates: vec![] },
                ),
            )
            .await;
        }
        assert_eq!(node.rejoin_contacts.len(), 16);
        for member in node
            .membership
            .iter()
            .filter(|member| member.node_id != node.node_id)
            .map(|member| MembershipUpdate {
                node_id: member.node_id.clone(),
                address: member.address,
                state: NodeState::Left,
                incarnation: member.incarnation,
            })
            .collect::<Vec<_>>()
        {
            node.membership.apply_update(&member, Instant::now());
        }
        node.config.cleanup_timeout = std::time::Duration::ZERO;
        node.run_one_cycle().await;
        assert!(
            node.rejoin_contacts.is_empty(),
            "explicit departures must not become fallback seeds"
        );
    }

    #[tokio::test]
    async fn reaped_contact_is_probed_even_with_another_live_peer() {
        let net = InMemoryNetwork::new();
        let transport = net.register(addr(1)).await;
        let returning = net.register(addr(3)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), transport);
        node.handle_message(
            addr(3),
            GossipMessage::new(
                NodeId::new("returning"),
                1,
                GossipPayload::Ping { updates: vec![] },
            ),
        )
        .await;
        returning.recv().await.unwrap(); // Consume the original acknowledgement.
        node.membership.declare_dead(&NodeId::new("returning"));
        node.membership.reap_dead();
        node.add_seed(NodeId::new("other"), addr(2));
        node.run_one_cycle().await;
        let probe =
            tokio::time::timeout(std::time::Duration::from_millis(100), returning.recv()).await;
        assert!(
            probe.is_ok(),
            "a live neighbour must not suppress rediscovery of a reaped peer"
        );
    }

    #[tokio::test]
    async fn seedless_bootstrap_rejoins_after_all_peers_are_reaped() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        // Gossip's suspicion and reaping run on the std clock, so a paused
        // tokio clock can't stand in for a slow host. Give an ack a
        // generous wait instead, so that a starved host doesn't declare a
        // live node dead again, and the test a 30 s hang guard (#2801).
        let mut config = fast_config();
        config.probe_timeout = Duration::from_millis(500);
        config.suspicion_timeout = Duration::from_secs(5);
        let mut root = MustardNode::new(NodeId::new("root"), addr(1), config.clone(), t1);
        let mut peer = MustardNode::new(NodeId::new("peer"), addr(2), config, t2);
        // Bootstrap has no configured seeds, but has previously heard a real
        // peer. Both sides then lose contact long enough to declare death.
        root.handle_message(
            addr(2),
            GossipMessage::new(
                NodeId::new("peer"),
                1,
                GossipPayload::Ping { updates: vec![] },
            ),
        )
        .await;
        peer.add_seed(NodeId::new("root"), addr(1));
        peer.membership.declare_dead(&NodeId::new("root"));
        root.membership.declare_dead(&NodeId::new("peer"));
        root.membership.reap_dead();
        // Exhausting ordinary piggyback retransmissions must not make a Dead
        // claim impossible for the returning sender to discover and refute.
        for _ in 0..100 {
            peer.dissemination.select_updates();
        }
        let (root_tx, root_rx) = watch::channel(Vec::new());
        let (peer_tx, peer_rx) = watch::channel(Vec::new());
        root.set_membership_watch(root_tx);
        peer.set_membership_watch(peer_tx);
        let shutdown = CancellationToken::new();
        let root_shutdown = shutdown.clone();
        let peer_shutdown = shutdown.clone();
        let root_task = tokio::spawn(async move {
            root.run(root_shutdown).await;
            root
        });
        let peer_task = tokio::spawn(async move {
            peer.run(peer_shutdown).await;
            peer
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let converged =
            loop {
                let root_live = root_rx.borrow().iter().any(|node| {
                    node.node_id == NodeId::new("peer") && node.state == NodeState::Alive
                });
                let peer_live = peer_rx.borrow().iter().any(|node| {
                    node.node_id == NodeId::new("root") && node.state == NodeState::Alive
                });
                if root_live && peer_live {
                    break true;
                }
                if tokio::time::Instant::now() >= deadline {
                    break false;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            };
        shutdown.cancel();
        root_task.await.unwrap();
        peer_task.await.unwrap();
        assert!(
            converged,
            "both nodes must rediscover each other before graceful shutdown"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ping_receives_ack() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);

        let (rejoin_tx, rejoin_rx) = watch::channel(false);
        node1.set_rejoin_watch(rejoin_tx);

        // n1 knows about n2
        node1.add_seed(NodeId::new("n2"), addr(2));

        assert!(
            !*rejoin_rx.borrow(),
            "seed membership is not rejoin evidence"
        );

        // n1 runs one probe cycle — should ping n2 and get ACK
        probe_answered_by(&mut node1, answer(&mut node2)).await;

        assert!(
            *rejoin_rx.borrow(),
            "a responding peer proves gossip rejoin"
        );

        // n2 should still be alive (not suspected)
        let n2_state = node1.membership.get(&NodeId::new("n2")).unwrap().state;
        assert_eq!(n2_state, NodeState::Alive);
    }

    #[tokio::test]
    async fn unreachable_node_becomes_suspect() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        // Don't register addr(2) — n2 is unreachable

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let (rejoin_tx, rejoin_rx) = watch::channel(false);
        node1.set_rejoin_watch(rejoin_tx);
        // Tell n1 about n2 (but n2 isn't actually there)
        node1.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now(),
        );

        // Run a probe cycle — PING to n2 will timeout, no relays available
        node1.run_one_cycle().await;

        let n2_state = node1.membership.get(&NodeId::new("n2")).unwrap().state;
        assert_eq!(n2_state, NodeState::Suspect);
        assert!(
            !*rejoin_rx.borrow(),
            "unreachable membership cannot prove rejoin"
        );
    }

    #[tokio::test]
    async fn quiesced_node_forms_no_opinions_about_its_peers() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        // n2 is unreachable, exactly as every peer is while n1's node-kill
        // gate drops all of its datagrams.
        let gate = crate::smoker::node_fault::NodeTransportGate::new();
        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node1.set_node_gate(gate.clone());
        node1.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now(),
        );

        gate.quiesce();
        for _ in 0..3 {
            node1.run_one_cycle().await;
            tokio::time::sleep(fast_config().suspicion_timeout).await;
        }

        // A killed node runs no failure detector. Suspicions formed while it
        // was cut off would spread after the gate reopens and knock healthy
        // peers out of everyone's live membership.
        let n2 = node1.membership.get(&NodeId::new("n2")).unwrap();
        assert_eq!(n2.state, NodeState::Alive);
        assert!(
            node1
                .dissemination
                .select_updates()
                .iter()
                .all(|update| update.node_id != NodeId::new("n2")),
            "no rumour about n2 may be queued while n1 is quiesced"
        );

        gate.restore();
        node1.run_one_cycle().await;
        assert_eq!(
            node1.membership.get(&NodeId::new("n2")).unwrap().state,
            NodeState::Suspect,
            "failure detection resumes once the gate reopens"
        );
    }

    #[tokio::test]
    async fn disseminated_suspect_carries_target_incarnation() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        // n2 unreachable.

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        // Add n2 with a distinctive incarnation of 5.
        node1.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            5,
            BTreeMap::new(),
            Instant::now(),
        );

        node1.run_one_cycle().await;

        // The disseminated Suspect update must carry n2's incarnation (5), not
        // the prober's — otherwise peers discard it or it overrides fresh state.
        let updates = node1.dissemination.select_updates();
        let suspect = updates
            .iter()
            .find(|u| u.node_id == NodeId::new("n2") && u.state == NodeState::Suspect)
            .expect("no Suspect update enqueued for n2");
        assert_eq!(suspect.incarnation, 5);
    }

    #[tokio::test]
    async fn membership_watch_publishes_state_transitions() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);

        let (tx, rx) = tokio::sync::watch::channel(Vec::new());
        node1.set_membership_watch(tx);

        node1.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        node1.publish_membership();
        assert!(
            rx.borrow()
                .iter()
                .any(|m| m.node_id == NodeId::new("n2") && m.state == NodeState::Alive)
        );

        // Suspect n2 — the active-member count is unchanged, but the watch must
        // still see the transition (the whole point of H7).
        node1.membership.suspect(&NodeId::new("n2"));
        node1.publish_membership();
        assert!(
            rx.borrow()
                .iter()
                .any(|m| m.node_id == NodeId::new("n2") && m.state == NodeState::Suspect),
            "state transition not published without a count change"
        );
    }

    /// #2439: `run` publishes after every datagram, and each publish built
    /// and sorted two full snapshots even when nothing had changed.
    #[tokio::test]
    async fn a_datagram_that_changes_nothing_takes_no_snapshot() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        for i in 0..100u16 {
            node.membership.add_node(
                NodeId::new(format!("m{i}")),
                addr(1000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        let (tx, _rx) = tokio::sync::watch::channel(Vec::new());
        node.set_membership_watch(tx);
        let (tx, _roster) = tokio::sync::watch::channel(Vec::new());
        node.set_roster_watch(tx);
        let (_roles_tx, roles_rx) =
            watch::channel(super::super::membership::CouncilRoles::default());
        node.set_council_roles_watch(roles_rx);
        node.handle_message(addr(1000), ping_from("m0")).await;
        node.publish_membership();
        let before = node.snapshots_taken;
        for _ in 0..50 {
            node.handle_message(addr(1000), ping_from("m0")).await;
            node.publish_membership();
        }
        assert_eq!(node.snapshots_taken - before, 0);
    }

    /// #1413: `run` published after every datagram that changed the table,
    /// and a join page is 64 datagrams. Paced, changes closer together than
    /// `PUBLISH_INTERVAL` go out in one publish, which still comes.
    #[tokio::test]
    async fn run_publishes_a_burst_of_changes_once_and_on_time() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let (tx, rx) = tokio::sync::watch::channel(Vec::new());
        node.set_membership_watch(tx);
        let (directory_tx, directory_rx) = watch::channel(NodeDirectory::default());
        node.set_directory_watch(directory_tx);
        node.pace_publishes = true;
        let start = tokio::time::Instant::now();
        assert_eq!(node.publish_paced(start), None);
        let first = node.snapshots_taken;

        let mut due = None;
        for i in 0..64u16 {
            node.membership.add_node(
                NodeId::new(format!("m{i}")),
                addr(1000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
            node.directory.observe(&DirectoryExtension {
                node_id: NodeId::new(format!("m{i}")),
                api_address: addr(2000 + i),
                reporting_address: addr(3000 + i),
                leader: None,
                leader_age_ms: 0,
                labels: BTreeMap::new(),
                disk_pressured: false,
                recovery_epoch: None,
                recovery_id: None,
                jobs: None,
                ingress: true,
                hmac: [0u8; 32],
            });
            node.publish_directory();
            due = node.publish_paced(start + Duration::from_millis(u64::from(i)));
        }
        assert_eq!(node.snapshots_taken, first, "published inside the interval");
        assert_eq!(due, Some(start + PUBLISH_INTERVAL));
        assert!(
            !directory_rx
                .borrow()
                .endpoints
                .contains_key(&NodeId::new("m0"))
        );

        assert_eq!(node.publish_paced(start + PUBLISH_INTERVAL), None);
        assert_eq!(node.snapshots_taken, first + 1);
        assert_eq!(rx.borrow().len(), 65);
        assert_eq!(directory_rx.borrow().endpoints.len(), 64);
        // Nothing changed since: nothing more to publish, nothing due.
        assert_eq!(node.publish_paced(start + PUBLISH_INTERVAL * 3), None);
        assert_eq!(node.snapshots_taken, first + 1);
    }

    /// The other side of skipping: whatever a snapshot shows still
    /// publishes, including an ACK that clears a suspicion, a label change
    /// with no state change, and new council roles.
    #[tokio::test]
    async fn every_visible_change_still_publishes() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        let (tx, rx) = tokio::sync::watch::channel(Vec::new());
        node.set_membership_watch(tx);
        let (roles_tx, roles_rx) =
            watch::channel(super::super::membership::CouncilRoles::default());
        node.set_council_roles_watch(roles_rx);
        node.publish_membership();
        let n2 = |rx: &watch::Receiver<Vec<MembershipSnapshot>>| {
            rx.borrow()
                .iter()
                .find(|member| member.node_id == NodeId::new("n2"))
                .cloned()
                .unwrap()
        };

        node.membership.suspect(&NodeId::new("n2"));
        node.publish_membership();
        assert_eq!(n2(&rx).state, NodeState::Suspect);

        let ack = GossipMessage::new(
            NodeId::new("n2"),
            1,
            GossipPayload::Ack {
                updates: vec![],
                relayed_for: None,
            },
        );
        node.handle_message(addr(2), ack).await;
        node.publish_membership();
        assert_eq!(n2(&rx).state, NodeState::Alive);

        node.membership.set_labels(
            &NodeId::new("n2"),
            &BTreeMap::from([("zone".to_string(), "b".to_string())]),
        );
        node.publish_membership();
        assert_eq!(
            n2(&rx)
                .labels
                .heard()
                .unwrap()
                .get("zone")
                .map(String::as_str),
            Some("b")
        );

        roles_tx.send_replace(super::super::membership::CouncilRoles {
            council: [NodeId::new("n2")].into(),
            leader: Some(NodeId::new("n2")),
        });
        node.publish_membership();
        assert!(n2(&rx).is_council && n2(&rx).is_leader);
    }

    /// The active watch drops a member the moment it goes down; the roster
    /// keeps reporting it, with its state, until gossip reaps it. That is how
    /// the API tells a crashed node from one that left on purpose.
    #[tokio::test]
    async fn roster_watch_reports_down_members_the_active_watch_drops() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let (active_tx, active_rx) = tokio::sync::watch::channel(Vec::new());
        let (roster_tx, roster_rx) = tokio::sync::watch::channel(Vec::new());
        node1.set_membership_watch(active_tx);
        node1.set_roster_watch(roster_tx);
        for (name, port) in [("dead", 2), ("gone", 3)] {
            node1.membership.add_node(
                NodeId::new(name),
                addr(port),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        node1.membership.declare_dead(&NodeId::new("dead"));
        node1.membership.apply_update(
            &MembershipUpdate {
                node_id: NodeId::new("gone"),
                address: addr(3),
                state: NodeState::Left,
                incarnation: 2,
            },
            Instant::now(),
        );
        node1.publish_membership();

        let state = |rx: &tokio::sync::watch::Receiver<Vec<MembershipSnapshot>>, name: &str| {
            rx.borrow()
                .iter()
                .find(|m| m.node_id == NodeId::new(name))
                .map(|m| m.state)
        };
        assert_eq!(state(&active_rx, "dead"), None);
        assert_eq!(state(&active_rx, "gone"), None);
        assert_eq!(state(&roster_rx, "dead"), Some(NodeState::Dead));
        assert_eq!(state(&roster_rx, "gone"), Some(NodeState::Left));
        assert_eq!(state(&roster_rx, "n1"), Some(NodeState::Alive));

        node1.membership.reap_dead();
        node1.publish_membership();
        assert_eq!(state(&roster_rx, "dead"), None);
        assert_eq!(state(&roster_rx, "gone"), None);
    }

    #[tokio::test]
    async fn suspect_node_promoted_to_dead_after_timeout() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;

        let mut config = fast_config();
        config.suspicion_timeout = Duration::from_millis(50);

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), config, t1);

        // Add n2 and suspect it (suspect() sets state_changed to now).
        node1.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        node1.membership.suspect(&NodeId::new("n2"));

        // Wait for the suspicion timeout (measured from state_changed) to elapse.
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Run a cycle — should promote n2 to Dead
        node1.run_one_cycle().await;

        let n2_state = node1.membership.get(&NodeId::new("n2")).unwrap().state;
        assert_eq!(n2_state, NodeState::Dead);
    }

    #[tokio::test]
    async fn fresh_suspect_not_promoted_despite_stale_ack() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;

        let mut config = fast_config();
        config.suspicion_timeout = Duration::from_millis(50);
        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), config, t1);

        // n2's last ACK is ancient, but it was only *just* suspected. The
        // suspicion timer must run from suspicion start, not last_ack — so it
        // stays Suspect (gets its refutation window), not immediately Dead.
        node1.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now() - Duration::from_secs(10),
        );
        node1.membership.suspect(&NodeId::new("n2"));

        node1.run_one_cycle().await;

        let n2_state = node1.membership.get(&NodeId::new("n2")).unwrap().state;
        assert_eq!(n2_state, NodeState::Suspect);
    }

    #[tokio::test]
    async fn suspect_refutation_bumps_incarnation() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);

        assert_eq!(node2.incarnation, 1);

        // Simulate receiving a gossip message that says we're suspected
        let suspect_msg = GossipMessage::new(
            NodeId::new("n1"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n2"),
                    address: addr(2),
                    state: NodeState::Suspect,
                    incarnation: 1,
                }],
            },
        );

        node2.handle_message(addr(1), suspect_msg).await;

        // Should have bumped incarnation to refute
        assert_eq!(node2.incarnation, 2);

        // The refutation Alive update was enqueued but then consumed
        // by the ACK reply (PING handler calls select_updates). The
        // important thing is that the incarnation was bumped — the
        // Alive update was already sent in the ACK.

        drop(t1); // suppress unused warning
    }

    #[tokio::test]
    async fn dead_refutation_bumps_incarnation() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        assert_eq!(node2.incarnation, 1);

        // A gossip message that falsely declares us Dead.
        let dead_msg = GossipMessage::new(
            NodeId::new("n1"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n2"),
                    address: addr(2),
                    state: NodeState::Dead,
                    incarnation: 1,
                }],
            },
        );

        node2.handle_message(addr(1), dead_msg).await;

        // We must refute a false Dead (not just Suspect) by bumping incarnation.
        assert_eq!(node2.incarnation, 2);

        drop(t1);
    }

    #[tokio::test]
    async fn piggybacked_updates_propagate_membership() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);

        // n1 knows about n3 but n2 doesn't
        node1.membership.add_node(
            NodeId::new("n3"),
            addr(3),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        node1.dissemination.enqueue(
            MembershipUpdate {
                node_id: NodeId::new("n3"),
                address: addr(3),
                state: NodeState::Alive,
                incarnation: 1,
            },
            3,
        );

        // n1 sends a PING to n2 with piggybacked n3 info
        node1.add_seed(NodeId::new("n2"), addr(2));

        let updates = node1.dissemination.select_updates();
        let ping = GossipMessage::new(NodeId::new("n1"), 1, GossipPayload::Ping { updates });
        node1.transport.send(addr(2), &ping).await.unwrap();

        // n2 receives and processes it
        let (from, msg) = node2.transport.recv().await.unwrap();
        node2.handle_message(from, msg).await;

        // n2 should now know about n3
        assert!(node2.membership.get(&NodeId::new("n3")).is_some());
    }

    #[tokio::test]
    async fn received_updates_are_counted_and_a_membership_change_is_stamped() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        let stats = node2.stats();
        node2.publish_membership();
        let first_change = stats.last_change_unix_ms();
        assert!(first_change.is_some(), "joining is the first change");

        let updates = vec![MembershipUpdate {
            node_id: NodeId::new("n3"),
            address: addr(3),
            state: NodeState::Alive,
            incarnation: 1,
        }];
        let ping = GossipMessage::new(NodeId::new("n1"), 1, GossipPayload::Ping { updates });
        node1.transport.send(addr(2), &ping).await.unwrap();
        let (from, message) = node2.transport.recv().await.unwrap();
        node2.handle_message(from, message).await;
        node2.publish_membership();

        assert_eq!(stats.updates_received(), 1);
        assert!(stats.last_change_unix_ms() >= first_change);
    }

    #[tokio::test]
    async fn sent_updates_are_counted_as_they_leave() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        let stats = node2.stats();
        assert_eq!(stats.updates_sent(), 0);

        let updates = vec![MembershipUpdate {
            node_id: NodeId::new("n3"),
            address: addr(3),
            state: NodeState::Alive,
            incarnation: 1,
        }];
        let ping = GossipMessage::new(NodeId::new("n1"), 1, GossipPayload::Ping { updates });
        node1.transport.send(addr(2), &ping).await.unwrap();
        let (from, message) = node2.transport.recv().await.unwrap();
        node2.handle_message(from, message).await;

        // node2 answers the ping, and the answer carries what it has queued.
        let (_, reply) = node1.transport.recv().await.unwrap();
        let carried = u64::try_from(reply.payload.updates().len()).unwrap();
        assert!(carried > 0, "the answer piggybacks the news about n3");
        assert_eq!(stats.updates_sent(), carried);
    }

    #[tokio::test]
    async fn an_update_whose_send_fails_is_not_counted_as_sent() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let stats = node.stats();
        let updates = vec![MembershipUpdate {
            node_id: NodeId::new("n3"),
            address: addr(3),
            state: NodeState::Alive,
            incarnation: 1,
        }];
        let ping = GossipMessage::new(NodeId::new("n1"), 1, GossipPayload::Ping { updates });

        // Nobody is registered at addr(9): the update never leaves, so a
        // node whose sends all fail shows "out" standing still.
        node.send(addr(9), &ping).await;
        assert_eq!(node.send_failures.total, 1);
        assert_eq!(stats.updates_sent(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn ping_timeout_triggers_ping_req() {
        // 3 nodes: A, B, C. Partition A↔B. When A probes B, the direct
        // PING times out. A should then send a PingReq to C (the only
        // alive relay). C forwards a Ping to B on A's behalf.
        //
        // Why C must be a responsive node (spawned with `node_c.run()`):
        //
        // `pick_probe_target()` selects a random member each cycle. If A
        // probes C first and nobody is draining C's inbox, C never sends
        // an ACK. A's `wait_for_ack` times out, and A marks C as Suspect.
        // Later, when A probes B and needs a relay, `alive_members()`
        // excludes the now-Suspect C. No relays are available, so A never
        // sends a PingReq and the test fails. This happened ~50% of the
        // time in CI.
        //
        // By spawning C as a real running node, C always responds to
        // PINGs and stays Alive, so it's always available as a relay.
        //
        // We verify the PingReq path by checking B's inbox (not C's):
        // C already consumed and processed the PingReq, so it's gone
        // from C's transport. But as part of handling it, C sent a Ping
        // to B. Since A↔B is partitioned but C↔B is not, B's inbox
        // should contain a Ping with sender=C — proof that the full
        // relay path (A → PingReq → C → Ping → B) was exercised.
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tb = net.register(addr(2)).await;
        let tc = net.register(addr(3)).await;

        let mut node_a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let mut node_c = MustardNode::new(NodeId::new("c"), addr(3), fast_config(), tc);
        node_a.add_seed(NodeId::new("b"), addr(2));
        node_a.add_seed(NodeId::new("c"), addr(3));
        node_c.add_seed(NodeId::new("a"), addr(1));
        node_c.add_seed(NodeId::new("b"), addr(2));

        // Partition A↔B so direct PING is dropped
        net.partition(addr(1), addr(2)).await;

        // Run cycles until A picks B and marks it Suspect, with C answering
        // A's pings and PingReqs on the same task.
        for _ in 0..20 {
            probe_answered_by(&mut node_a, answer(&mut node_c)).await;
            if node_a
                .membership
                .get(&NodeId::new("b"))
                .is_some_and(|m| m.state == NodeState::Suspect)
            {
                break;
            }
        }

        // A should have marked B as Suspect
        assert_eq!(
            node_a.membership.get(&NodeId::new("b")).unwrap().state,
            NodeState::Suspect,
        );

        // C processed the PingReq by sending a Ping to B on A's behalf.
        // Since B is partitioned from A (but not from C), B's inbox should
        // contain at least one Ping from C — proof that the PingReq path
        // was exercised.
        let mut saw_forwarded_ping = false;
        while let Some((_from, msg)) = tb.try_recv() {
            if matches!(&msg.payload, GossipPayload::Ping { .. }) && msg.sender == NodeId::new("c")
            {
                saw_forwarded_ping = true;
            }
        }
        assert!(
            saw_forwarded_ping,
            "B should have received a Ping from C (relayed PingReq)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ping_req_relay_forwards_to_target_and_requester() {
        // When C receives a PingReq from A asking to probe B, C should:
        // 1. Send a Ping to B
        // 2. When B's Ack arrives, forward an Ack to A that C sends in its
        //    own name and that vouches for B
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tb = net.register(addr(2)).await;
        let tc = net.register(addr(3)).await;

        let mut node_b = MustardNode::new(NodeId::new("b"), addr(2), fast_config(), tb);
        let mut node_c = MustardNode::new(NodeId::new("c"), addr(3), fast_config(), tc);
        node_b.add_seed(NodeId::new("c"), addr(3));
        node_c.add_seed(NodeId::new("a"), addr(1));
        node_c.add_seed(NodeId::new("b"), addr(2));

        // A sends a PingReq to C
        let ping_req = GossipMessage::new(
            NodeId::new("a"),
            1,
            GossipPayload::PingReq {
                target: NodeId::new("b"),
                requester: NodeId::new("a"),
                updates: vec![],
            },
        );
        ta.send(addr(3), &ping_req).await.unwrap();

        // C handles the PingReq (sends Ping to B, then forwards B's ACK to A
        // when it arrives) while B answers on the same task.
        let _ = tokio::time::timeout(fast_config().probe_timeout, async {
            tokio::join!(answer(&mut node_b), answer(&mut node_c));
        })
        .await;

        // A should have received C's forwarded ACK vouching for B.
        let mut saw_forwarded_ack = false;
        while let Some((from, msg)) = ta.try_recv() {
            if let GossipPayload::Ack {
                relayed_for: Some(vouched),
                ..
            } = &msg.payload
                && *vouched == NodeId::new("b")
            {
                assert_eq!(msg.sender, NodeId::new("c"), "the relay signs for itself");
                assert_eq!(from, addr(3));
                saw_forwarded_ack = true;
            }
        }
        assert!(
            saw_forwarded_ack,
            "A should have received a forwarded ACK vouching for B"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn indirect_probe_success_prevents_suspect() {
        // A↔B partitioned, but A↔C and B↔C are fine. When A probes B,
        // the direct PING fails, but C relays successfully. B should
        // remain Alive in A's membership.
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tb = net.register(addr(2)).await;
        let tc = net.register(addr(3)).await;

        let mut node_b = MustardNode::new(NodeId::new("b"), addr(2), fast_config(), tb);
        let mut node_c = MustardNode::new(NodeId::new("c"), addr(3), fast_config(), tc);
        node_b.add_seed(NodeId::new("c"), addr(3));
        node_c.add_seed(NodeId::new("a"), addr(1));
        node_c.add_seed(NodeId::new("b"), addr(2));

        // Partition A↔B only
        net.partition(addr(1), addr(2)).await;

        let mut node_a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        node_a.add_seed(NodeId::new("b"), addr(2));
        node_a.add_seed(NodeId::new("c"), addr(3));

        // B and C answer while A runs its probe cycles. A's cycle will:
        // PING B (dropped), timeout, PingReq to C, C probes B (succeeds),
        // C forwards ACK to A, A receives it.
        //
        // Run cycles until A probes B. If A picks C, the cycle succeeds
        // normally. We keep going until A has probed B at least once.
        for _ in 0..20 {
            let peers = async {
                tokio::join!(answer(&mut node_b), answer(&mut node_c));
            };
            probe_answered_by(&mut node_a, peers).await;
        }

        // B should still be Alive (indirect probe via C saved it)
        let b_state = node_a.membership.get(&NodeId::new("b")).unwrap().state;
        assert_eq!(
            b_state,
            NodeState::Alive,
            "B should be Alive thanks to indirect probe via C, but was {b_state}"
        );
    }

    /// Answer everything that reaches `node` for as long as it is polled.
    async fn answer(node: &mut MustardNode<InMemoryTransport>) {
        while let Some((from, message)) = node.transport.recv().await {
            node.handle_message(from, message).await;
        }
    }

    /// Run one probe cycle on `prober` while `peers` answer on the same task.
    ///
    /// Spawned peer `run` loops let a loaded host starve them past the
    /// prober's 20 ms probe window. Here `biased` polls the peers first, so
    /// every message already delivered is answered before the prober looks
    /// again, and under paused time the clock only moves once both sides are
    /// idle.
    async fn probe_answered_by(
        prober: &mut MustardNode<InMemoryTransport>,
        peers: impl std::future::Future<Output = ()>,
    ) {
        tokio::select! {
            biased;
            () = peers => {}
            () = prober.run_one_cycle() => {}
        }
    }

    /// Probe `b` from `a` once, with `b` answering the PING after `delay`.
    /// Neither node has a relay for the other, like a three-node cluster
    /// that has already lost one member. Paused time and no spawned task
    /// make the ACK's lateness exact.
    async fn probe_without_relays(delay: Duration) -> NodeState {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tb = net.register(addr(2)).await;
        let mut a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let mut b = MustardNode::new(NodeId::new("b"), addr(2), fast_config(), tb);
        a.add_seed(NodeId::new("b"), addr(2));
        a.next_push_pull = Instant::now() + Duration::from_secs(3600);

        let b_answers = async {
            let (from, ping) = b.transport.recv().await.expect("a pings b");
            tokio::time::sleep(delay).await;
            b.handle_message(from, ping).await;
        };
        tokio::join!(a.run_one_cycle(), b_answers);
        a.membership.get(&NodeId::new("b")).unwrap().state
    }

    #[tokio::test(start_paused = true)]
    async fn late_ack_without_relays_keeps_the_target_alive() {
        let late = fast_config().probe_timeout * 3 / 2;
        assert_eq!(probe_without_relays(late).await, NodeState::Alive);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_past_both_probe_windows_without_relays_suspects_the_target() {
        let too_late = fast_config().probe_timeout * 5 / 2;
        assert_eq!(probe_without_relays(too_late).await, NodeState::Suspect);
    }

    /// Rounds between anti-entropy exchanges in the manual simulations: the
    /// default 10 s `push_pull_interval` over the default 500 ms probe period.
    const PUSH_PULL_EVERY_ROUNDS: usize = 20;

    #[tokio::test]
    async fn gossip_convergence_five_nodes() {
        // 5 nodes in a ring topology (each knows the next). After enough
        // rounds, every node should know about every other.
        //
        // We manually drive PING/ACK exchanges rather than spawning
        // concurrent tasks (tokio::spawn + start_paused is unreliable
        // under parallel test load; see tokio #3709), and use try_recv()
        // to drain messages without timers.
        //
        // Before anti-entropy, 82 schedules in 100,000 stranded a member for
        // good: every update about it spent its bounded re-broadcasts before
        // reaching some node, the queues drained, and no later round helped.
        // With push-pull all 100,000 converged by round 22, two rounds
        // after the first exchange. (Measured with rand 0.10; under 0.8 the
        // same seeds gave 73 and round 23.) So this runs 2,000 fresh schedules every
        // time, from an OS-random base, and allows two exchanges' worth of
        // rounds; a failure prints the seed that replays it.
        let base: u64 = rand::random();
        for offset in 0..2_000u64 {
            let seed = base.wrapping_add(offset);
            let rounds = converge_five_node_ring(seed, Some(PUSH_PULL_EVERY_ROUNDS)).await;
            assert!(
                rounds.is_some_and(|round| round < 2 * PUSH_PULL_EVERY_ROUNDS),
                "seed {seed}: five-node ring took {rounds:?} rounds to converge"
            );
        }
    }

    #[tokio::test]
    async fn a_stranding_schedule_is_rescued_by_push_pull() {
        // Seed 160 is the first of the 82 schedules in 0..100,000 that
        // strand a member permanently with piggybacking alone. (It was 830
        // until rand 0.10 changed how `choose` turns random bits into an
        // index, which reshuffled every seeded schedule.) The
        // simulation leaves the first exchange until round 20, so up to then
        // this replays the stranding schedule exactly, and push-pull has to
        // do the rescue.
        assert_eq!(
            converge_five_node_ring(160, None).await,
            None,
            "seed 160 no longer strands without anti-entropy; pick another stranding seed"
        );
        let rounds = converge_five_node_ring(160, Some(PUSH_PULL_EVERY_ROUNDS)).await;
        assert!(
            rounds.is_some_and(|round| round >= PUSH_PULL_EVERY_ROUNDS),
            "push-pull did not rescue the stranded member: {rounds:?}"
        );
    }

    /// Drive a seeded five-node ring until every node sees five active
    /// members. Returns the round it converged in, or `None` after 100.
    ///
    /// With `push_pull_every = Some(n)`, every node also starts an
    /// anti-entropy exchange on rounds n, 2n, 3n, … Round 0 is left to
    /// piggybacking so a schedule replays identically up to the first
    /// exchange, whichever way it is run.
    async fn converge_five_node_ring(seed: u64, push_pull_every: Option<usize>) -> Option<usize> {
        let net = InMemoryNetwork::new();
        let config = fast_config();

        let mut nodes = Vec::new();
        let mut addresses = Vec::new();

        for i in 0u16..5 {
            let a = addr(100 + i);
            addresses.push(a);
            let t = net.register(a).await;
            let mut node = MustardNode::new(NodeId::new(format!("n{i}")), a, config.clone(), t);
            node.seed_rng(seed.wrapping_mul(5).wrapping_add(u64::from(i)));
            nodes.push(node);
        }

        // Wire each node to know the next one (ring)
        for i in 0..nodes.len() {
            let next = (i + 1) % nodes.len();
            let id = NodeId::new(format!("n{next}"));
            let a = addresses[next];
            nodes[i].add_seed(id, a);
        }

        // Simulate gossip rounds. Each round:
        // 1. Every node picks a random peer and sends a PING (and, when an
        //    exchange is due, a push-pull request to another random peer)
        // 2. Every node drains its inbox (processing PINGs → sending
        //    ACKs, sync requests → sending its table, applying entries)
        // 3. Every node drains again (picking up the ACKs and sync replies)
        for round in 0..100 {
            let push_pull_due =
                push_pull_every.is_some_and(|every| round > 0 && round % every == 0);
            for node in &mut nodes {
                if let Some((_target_id, target_addr)) = node.pick_probe_target() {
                    let updates = node.dissemination.select_updates();
                    let ping = GossipMessage::new(
                        node.node_id.clone(),
                        node.incarnation,
                        GossipPayload::Ping { updates },
                    );
                    let _ = node.transport.send(target_addr, &ping).await;
                }
                if push_pull_due {
                    node.push_pull(false).await;
                }
            }

            for _ in 0..2 {
                for node in &mut nodes {
                    while let Some((from, msg)) = node.transport.try_recv() {
                        node.handle_message(from, msg).await;
                    }
                }
            }

            if nodes
                .iter()
                .all(|node| node.membership.active_members().len() == 5)
            {
                return Some(round);
            }
        }
        None
    }

    // -- anti-entropy push-pull (C6.5) ----------------------------------------

    fn entry(node: &str, port: u16, state: NodeState, incarnation: u64) -> MembershipUpdate {
        MembershipUpdate {
            node_id: NodeId::new(node),
            address: addr(port),
            state,
            incarnation,
        }
    }

    fn sync_from(sender: &str, entries: Vec<MembershipUpdate>, wants_reply: bool) -> GossipMessage {
        GossipMessage::new(
            NodeId::new(sender),
            1,
            GossipPayload::Sync {
                entries,
                floors: vec![],
                wants_reply,
                known_members: 1,
            },
        )
    }

    fn state_of<T: MustardTransport>(node: &MustardNode<T>, id: &str) -> Option<(NodeState, u64)> {
        node.membership
            .get(&NodeId::new(id))
            .map(|member| (member.state, member.incarnation))
    }

    /// Answer everything that reaches `node` for `duration`. Returns how many
    /// push-pull requests arrived.
    /// Handle every message already queued at `client` and `server`, until
    /// neither has one left, and count the push-pull requests `server`
    /// received. A reply that missed the client's ack wait on a slow host
    /// is still in its inbox after the cycle (#2801).
    async fn settle(
        client: &mut MustardNode<InMemoryTransport>,
        server: &mut MustardNode<InMemoryTransport>,
    ) -> usize {
        let mut requests = 0;
        loop {
            let mut handled = false;
            while let Some((from, message)) = server.transport.try_recv() {
                if matches!(
                    message.payload,
                    GossipPayload::Sync {
                        wants_reply: true,
                        ..
                    }
                ) {
                    requests += 1;
                }
                server.handle_message(from, message).await;
                handled = true;
            }
            while let Some((from, message)) = client.transport.try_recv() {
                client.handle_message(from, message).await;
                handled = true;
            }
            if !handled {
                return requests;
            }
        }
    }

    async fn serve(node: &mut MustardNode<InMemoryTransport>, duration: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + duration;
        let mut requests = 0;
        while tokio::time::Instant::now() < deadline {
            let Some((from, message)) = node.transport.try_recv() else {
                tokio::time::sleep(Duration::from_millis(1)).await;
                continue;
            };
            if matches!(
                message.payload,
                GossipPayload::Sync {
                    wants_reply: true,
                    ..
                }
            ) {
                requests += 1;
            }
            node.handle_message(from, message).await;
        }
        requests
    }

    #[tokio::test]
    async fn push_pull_cannot_resurrect_a_dead_node() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);
        node.membership.add_node(
            NodeId::new("m"),
            addr(3),
            3,
            BTreeMap::new(),
            Instant::now(),
        );
        node.membership.declare_dead(&NodeId::new("m"));

        // A peer that never heard of the death still holds m Alive, at the
        // same or an older incarnation. Neither may bring m back.
        let stale = vec![
            entry("m", 3, NodeState::Alive, 3),
            entry("m", 3, NodeState::Alive, 2),
        ];
        node.handle_message(addr(2), sync_from("peer", stale, false))
            .await;

        assert_eq!(state_of(&node, "m"), Some((NodeState::Dead, 3)));
    }

    #[tokio::test]
    async fn push_pull_cannot_override_a_refutation() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);
        // m refuted a suspicion by moving to incarnation 5.
        node.membership.add_node(
            NodeId::new("m"),
            addr(3),
            5,
            BTreeMap::new(),
            Instant::now(),
        );

        let stale = vec![
            entry("m", 3, NodeState::Suspect, 4),
            entry("m", 3, NodeState::Dead, 4),
        ];
        node.handle_message(addr(2), sync_from("peer", stale, false))
            .await;

        assert_eq!(state_of(&node, "m"), Some((NodeState::Alive, 5)));
    }

    #[tokio::test]
    async fn push_pull_does_not_introduce_a_member_we_only_hear_is_down() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);

        let down = vec![
            entry("gone", 3, NodeState::Dead, 1),
            entry("left", 4, NodeState::Left, 1),
        ];
        node.handle_message(addr(2), sync_from("peer", down, false))
            .await;

        assert_eq!(state_of(&node, "gone"), None);
        assert_eq!(state_of(&node, "left"), None);
    }

    #[tokio::test]
    async fn push_pull_claim_about_ourselves_is_refuted() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);

        let claim = vec![entry("observer", 1, NodeState::Suspect, 1)];
        node.handle_message(addr(2), sync_from("peer", claim, false))
            .await;

        assert_eq!(node.incarnation, 2);
        assert_eq!(state_of(&node, "observer"), Some((NodeState::Alive, 2)));
    }

    #[tokio::test]
    async fn push_pull_request_is_answered_once_with_the_whole_table() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let requester = net.register(addr(2)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);
        // Twenty others plus the observer and requester: three datagrams.
        for i in 0..20u16 {
            node.membership.add_node(
                NodeId::new(format!("m{i}")),
                addr(10 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }

        node.handle_message(addr(2), sync_from("requester", vec![], true))
            .await;

        let mut datagrams = 0;
        let mut seen = std::collections::HashSet::new();
        while let Some((_, reply)) = requester.try_recv() {
            let GossipPayload::Sync {
                entries,
                wants_reply,
                ..
            } = reply.payload
            else {
                panic!("expected only sync datagrams, got {:?}", reply.payload);
            };
            assert!(!wants_reply, "a reply must never ask for a reply");
            assert!(entries.len() <= MAX_PIGGYBACK_UPDATES);
            datagrams += 1;
            seen.extend(entries.into_iter().map(|entry| entry.node_id));
        }
        assert_eq!(datagrams, 3);
        assert_eq!(seen.len(), node.membership.len());

        // A reply is merged, never answered, or two nodes would bounce
        // their tables back and forth forever.
        node.handle_message(addr(2), sync_from("requester", vec![], false))
            .await;
        assert!(requester.try_recv().is_none());
    }

    #[tokio::test]
    async fn sync_datagrams_fit_the_udp_budget_with_long_names() {
        // Sync datagrams were cut by count alone, so long node names made
        // every one too large to send and anti-entropy stopped (#2394).
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let peer = net.register(addr(2)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);
        for i in 0..16u16 {
            node.membership.add_node(
                NodeId::new(format!("{}{}", "m".repeat(197), 100 + i)),
                addr(10 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }

        let window = node.membership_window();

        node.send_membership(addr(2), false, window, MAX_SYNC_DATAGRAMS)
            .await;

        let mut seen = std::collections::HashSet::new();
        while let Some((_, message)) = peer.try_recv() {
            assert!(
                message.encoded_len() <= super::super::message::MAX_DATAGRAM_BYTES,
                "a {}-byte sync datagram",
                message.encoded_len()
            );
            if let GossipPayload::Sync { entries, .. } = message.payload {
                seen.extend(entries.into_iter().map(|entry| entry.node_id));
            }
        }
        // Sixteen long names plus the observer itself.
        assert_eq!(seen.len(), 17);
    }

    #[tokio::test]
    async fn joining_node_learns_the_whole_cluster_on_its_first_cycle() {
        let net = InMemoryNetwork::new();
        let joiner_transport = net.register(addr(1)).await;
        let seed_transport = net.register(addr(2)).await;
        let mut seed =
            MustardNode::new(NodeId::new("seed"), addr(2), fast_config(), seed_transport);
        // The seed learnt these long ago: its dissemination queue has
        // nothing left to say about them, so only a full sync can teach
        // the joiner.
        for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
            seed.membership.add_node(
                NodeId::new(name),
                addr(10 + i as u16),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        assert!(seed.dissemination.is_empty());

        // A 5 s exchange interval: the third cycle below must come inside
        // it, and a loaded host can take far longer than fast_config's
        // 500 ms between two cycles (#2801).
        let mut joiner_config = fast_config();
        joiner_config.push_pull_interval = Duration::from_secs(5);
        let mut joiner = MustardNode::new(
            NodeId::new("joiner"),
            addr(1),
            joiner_config,
            joiner_transport,
        );
        joiner.add_seed(NodeId::new("seed"), addr(2));
        let (synced_tx, synced_rx) = watch::channel(false);
        joiner.set_synced_watch(synced_tx);

        let ((), requests) = tokio::join!(
            joiner.run_one_cycle(),
            serve(&mut seed, Duration::from_millis(100))
        );
        let requests = requests + settle(&mut joiner, &mut seed).await;
        assert_eq!(requests, 1, "the first cycle must start a push-pull");
        // #694: the recovery fence's probe window opens on this signal.
        assert!(
            *synced_rx.borrow(),
            "the join sync did not report gossip as synced"
        );
        for name in ["seed", "a", "b", "c"] {
            assert_eq!(
                state_of(&joiner, name).map(|(state, _)| state),
                Some(NodeState::Alive),
                "joiner did not learn {name} from the join sync"
            );
        }
        assert!(state_of(&seed, "joiner").is_some());

        // The join taught it members, so the next exchange comes after the
        // news interval (#1413); that one teaches it nothing, and the one
        // after waits for `push_pull_interval`.
        // The peer it picks may be any member it now knows, so watch when
        // its exchanges start rather than which peer answers.
        let joined = joiner.last_push_pull_at;
        tokio::time::sleep(joiner.news_push_pull_interval()).await;
        let ((), _) = tokio::join!(
            joiner.run_one_cycle(),
            serve(&mut seed, Duration::from_millis(100))
        );
        settle(&mut joiner, &mut seed).await;
        let news = joiner.last_push_pull_at;
        assert!(news > joined, "no exchange after news");
        let ((), _) = tokio::join!(
            joiner.run_one_cycle(),
            serve(&mut seed, Duration::from_millis(100))
        );
        settle(&mut joiner, &mut seed).await;
        assert_eq!(
            joiner.last_push_pull_at, news,
            "push-pull ran again before its interval"
        );
    }

    /// #2442: a joiner learnt at most one 64-entry window per exchange, one
    /// exchange per 10 s, so its join time grew with the cluster.
    #[tokio::test]
    async fn a_joiner_learns_a_cluster_larger_than_one_sync_window_promptly() {
        let net = InMemoryNetwork::new();
        let joiner_transport = net.register(addr(1)).await;
        let seed_transport = net.register(addr(2)).await;
        let mut seed =
            MustardNode::new(NodeId::new("seed"), addr(2), fast_config(), seed_transport);
        for i in 0..500u16 {
            seed.membership.add_node(
                NodeId::new(format!("m{i:04}")),
                addr(1000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        assert!(seed.dissemination.is_empty());
        let mut joiner = MustardNode::new(
            NodeId::new("joiner"),
            addr(1),
            fast_config(),
            joiner_transport,
        );
        joiner.add_seed(NodeId::new("seed"), addr(2));
        let ((), requests) = tokio::join!(
            joiner.run_one_cycle(),
            serve(&mut seed, Duration::from_millis(100))
        );
        serve(&mut joiner, Duration::from_millis(50)).await;
        let requests = requests + settle(&mut joiner, &mut seed).await;
        assert_eq!(requests, 1);
        assert!(
            joiner.membership.len() >= 500,
            "the joiner knows {} members after one exchange",
            joiner.membership.len()
        );
    }

    /// A table bigger than one join page is swept page by page, one per
    /// cycle, with the same peer, and the joiner then falls back to the
    /// anti-entropy interval.
    #[tokio::test]
    async fn a_joiner_pages_through_a_table_larger_than_a_join_page() {
        // The joiner's probes of members it can't reach mustn't kill them:
        // a joiner holding members dead would look behind the seed (#1413).
        let mut joiner_config = fast_config();
        joiner_config.suspicion_timeout = Duration::from_secs(60);
        // After it catches up, the joiner's next exchange waits a fifth of
        // this; 5 s keeps a slow host's cycles inside it (#2801).
        joiner_config.push_pull_interval = Duration::from_secs(5);
        let net = InMemoryNetwork::new();
        let joiner_transport = net.register(addr(1)).await;
        let seed_transport = net.register(addr(2)).await;
        let mut seed =
            MustardNode::new(NodeId::new("seed"), addr(2), fast_config(), seed_transport);
        let size = MAX_JOIN_SYNC_ENTRIES * 2 + 100;
        for i in 0..size {
            seed.membership.add_node(
                NodeId::new(format!("m{i:05}")),
                addr(1000 + i as u16),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        let mut joiner = MustardNode::new(
            NodeId::new("joiner"),
            addr(1),
            joiner_config,
            joiner_transport,
        );
        joiner.add_seed(NodeId::new("seed"), addr(2));
        let mut exchanges = 0;
        for _ in 0..5 {
            let ((), requests) = tokio::join!(
                joiner.run_one_cycle(),
                serve(&mut seed, Duration::from_millis(100))
            );
            exchanges += requests;
            serve(&mut joiner, Duration::from_millis(50)).await;
            // A request or a page that missed those windows on a slow host
            // is still queued (#2801).
            exchanges += settle(&mut joiner, &mut seed).await;
        }
        assert!(
            joiner.membership.len() >= size,
            "the joiner knows {} of {size} members after {exchanges} exchanges",
            joiner.membership.len()
        );
        assert!(
            exchanges <= 4,
            "{exchanges} exchanges: it kept syncing after it caught up"
        );
    }

    /// A peer that knows every live member gets the ordinary window, and a
    /// peer behind us asking again inside half a protocol period gets the
    /// window too, so one request can't keep drawing whole pages.
    #[tokio::test]
    async fn a_join_page_goes_only_to_a_peer_behind_us_and_is_paced() {
        let net = InMemoryNetwork::new();
        let requester = net.register(addr(1)).await;
        let seed_transport = net.register(addr(2)).await;
        let mut config = fast_config();
        config.protocol_interval = Duration::from_secs(60);
        let mut seed = MustardNode::new(NodeId::new("seed"), addr(2), config, seed_transport);
        for i in 0..500u16 {
            seed.membership.add_node(
                NodeId::new(format!("m{i:04}")),
                addr(1000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        let request = |known_members| {
            GossipMessage::new(
                NodeId::new("asker"),
                1,
                GossipPayload::Sync {
                    entries: vec![],
                    floors: vec![],
                    wants_reply: true,
                    known_members,
                },
            )
        };
        let entries_for = async |seed: &mut MustardNode<InMemoryTransport>, known| {
            seed.handle_message(addr(1), request(known)).await;
            let mut entries = 0;
            while let Some((_, reply)) = requester.try_recv() {
                entries += reply.payload.updates().len();
            }
            entries
        };
        // The asker counts as a member once the seed has heard from it.
        seed.membership.add_node(
            NodeId::new("asker"),
            addr(1),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        let live = seed.membership.active_len() as u32;
        assert_eq!(entries_for(&mut seed, live).await, MAX_SYNC_ENTRIES);
        assert!(entries_for(&mut seed, 1).await > MAX_SYNC_ENTRIES);
        assert_eq!(entries_for(&mut seed, 1).await, MAX_SYNC_ENTRIES);
        assert_eq!(entries_for(&mut seed, live - 20).await, MAX_SYNC_ENTRIES);
    }

    /// #1413: after a mass join the last few members took minutes to reach
    /// the last few nodes. Those members needn't be a peer's newest, so a
    /// node whose peer holds more members than it does sweeps the peer's
    /// table, one exchange per cycle, until it has caught up.
    #[tokio::test]
    async fn a_node_missing_old_members_sweeps_a_larger_peers_table() {
        let net = InMemoryNetwork::new();
        let behind_transport = net.register(addr(1)).await;
        let peer_transport = net.register(addr(2)).await;
        let mut config = fast_config();
        // Probes of the members below go unanswered; keep them in the table.
        config.suspicion_timeout = Duration::from_secs(60);
        config.cleanup_timeout = Duration::from_secs(60);
        let mut peer =
            MustardNode::new(NodeId::new("peer"), addr(2), config.clone(), peer_transport);
        let mut behind = MustardNode::new(NodeId::new("behind"), addr(1), config, behind_transport);
        behind.add_seed(NodeId::new("peer"), addr(2));
        peer.membership.add_node(
            NodeId::new("behind"),
            addr(1),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        let lost = ["m0000", "m0400", "m0800"];
        for i in 0..1000u16 {
            let name = format!("m{i:04}");
            peer.membership.add_node(
                NodeId::new(name.as_str()),
                addr(3000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
            if !lost.contains(&name.as_str()) {
                behind.membership.add_node(
                    NodeId::new(name.as_str()),
                    addr(3000 + i),
                    1,
                    BTreeMap::new(),
                    Instant::now(),
                );
            }
        }
        // The first exchange goes to `peer`; the sweep keeps to it.
        behind.last_push_pull = Some((addr(2), 0));
        let (synced, _) = tokio::join!(
            behind.push_pull(true),
            serve(&mut peer, Duration::from_millis(60))
        );
        assert!(synced);
        serve(&mut behind, Duration::from_millis(30)).await;
        // Datagrams that missed those windows on a slow host are still
        // queued: handle them too, so each cycle's exchange completes
        // (#2955, as #2801).
        settle(&mut behind, &mut peer).await;
        let knows_all = |node: &MustardNode<InMemoryTransport>| {
            lost.iter()
                .all(|name| node.membership.get(&NodeId::new(*name)).is_some())
        };
        let mut cycles = 0;
        while !knows_all(&behind) && cycles < 20 {
            tokio::join!(
                behind.run_one_cycle(),
                serve(&mut peer, Duration::from_millis(60))
            );
            serve(&mut behind, Duration::from_millis(30)).await;
            settle(&mut behind, &mut peer).await;
            cycles += 1;
        }
        assert!(
            knows_all(&behind),
            "still missing members after {cycles} cycles"
        );
        assert_eq!(behind.last_push_pull.map(|(peer, _)| peer), Some(addr(2)));
    }

    /// A node and a peer that share `shared` members, for the sweep tests:
    /// slow timers, so nothing is suspected away or reaped mid-test, and
    /// anti-entropy that is never due by the clock.
    async fn sweep_pair(
        shared: u16,
    ) -> (
        MustardNode<InMemoryTransport>,
        MustardNode<InMemoryTransport>,
    ) {
        let net = InMemoryNetwork::new();
        let behind_transport = net.register(addr(1)).await;
        let peer_transport = net.register(addr(2)).await;
        let mut config = fast_config();
        config.suspicion_timeout = Duration::from_secs(600);
        config.cleanup_timeout = Duration::from_secs(600);
        config.push_pull_interval = Duration::from_secs(600);
        let mut peer =
            MustardNode::new(NodeId::new("peer"), addr(2), config.clone(), peer_transport);
        let mut behind = MustardNode::new(NodeId::new("behind"), addr(1), config, behind_transport);
        behind.add_seed(NodeId::new("peer"), addr(2));
        peer.membership.add_node(
            NodeId::new("behind"),
            addr(1),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        for i in 0..shared {
            for node in [&mut peer, &mut behind] {
                node.membership.add_node(
                    NodeId::new(format!("m{i:04}")),
                    addr(3000 + i),
                    1,
                    BTreeMap::new(),
                    Instant::now(),
                );
            }
        }
        behind.last_push_pull = Some((addr(2), 0));
        behind.next_push_pull = Instant::now() + Duration::from_secs(600);
        (behind, peer)
    }

    /// Run `cycles` probe cycles of `behind` against `peer` after one
    /// exchange with it, and count the exchanges `peer` answered.
    async fn sweep_exchanges(
        behind: &mut MustardNode<InMemoryTransport>,
        peer: &mut MustardNode<InMemoryTransport>,
        cycles: usize,
    ) -> usize {
        let (_, mut exchanges) = tokio::join!(
            behind.push_pull(true),
            serve(peer, Duration::from_millis(60))
        );
        serve(behind, Duration::from_millis(30)).await;
        for _ in 0..cycles {
            let ((), requests) = tokio::join!(
                behind.run_one_cycle(),
                serve(peer, Duration::from_millis(60))
            );
            exchanges += requests;
            serve(behind, Duration::from_millis(30)).await;
        }
        exchanges
    }

    /// Review of #1413: both sides compared table sizes that count down
    /// members, so a peer holding ten more `Dead` entries looked ten members
    /// ahead for ever (an update can't introduce a member as down), and the
    /// node swept it every cycle. Live counts on both sides: no sweep.
    #[tokio::test]
    async fn a_peer_ahead_only_in_down_members_draws_no_sweep() {
        let (mut behind, mut peer) = sweep_pair(200).await;
        for i in 0..10u16 {
            let name = NodeId::new(format!("x{i}"));
            peer.membership.add_node(
                name.clone(),
                addr(5000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
            peer.membership.declare_dead(&name);
        }
        let exchanges = sweep_exchanges(&mut behind, &mut peer, 20).await;
        assert_eq!(exchanges, 1, "swept a peer that had nothing to teach");
        assert!(behind.sweep.is_none());
    }

    /// Review of #1413: a gap that can't close (live members the node holds
    /// as dead at a higher incarnation) re-armed the sweep with every reply.
    /// A sweep gets one budget, and the next waits a whole anti-entropy
    /// interval.
    #[tokio::test]
    async fn a_sweep_that_cannot_catch_up_stops_at_its_budget() {
        let (mut behind, mut peer) = sweep_pair(200).await;
        for i in 0..10u16 {
            let name = NodeId::new(format!("x{i}"));
            peer.membership.add_node(
                name.clone(),
                addr(5000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
            behind.membership.add_node(
                name.clone(),
                addr(5000 + i),
                5,
                BTreeMap::new(),
                Instant::now(),
            );
            behind.membership.declare_dead(&name);
        }
        let budget = peer.membership.active_len().div_ceil(MAX_SYNC_ENTRIES);
        let exchanges = sweep_exchanges(&mut behind, &mut peer, 20).await;
        assert!(
            exchanges <= budget + 1,
            "{exchanges} exchanges for a budget of {budget}"
        );
        assert!(behind.sweep.is_none());
    }

    /// Review of #1413: a peer whose sweep is spent can't start another
    /// until the interval has passed; a different peer can.
    #[tokio::test]
    async fn a_spent_sweep_rests_its_peer_but_not_others() {
        let (mut behind, _peer) = sweep_pair(10).await;
        let now = Instant::now();
        behind.note_sync_reply(addr(2), 1_000, now);
        assert!(behind.sweep.is_some_and(|(peer, _)| peer == addr(2)));
        behind.sweep = None;
        behind.note_sync_reply(addr(2), 1_000, now + Duration::from_secs(1));
        assert!(behind.sweep.is_none(), "the same peer swept again at once");
        behind.note_sync_reply(addr(3), 1_000, now + Duration::from_secs(1));
        assert!(behind.sweep.is_some_and(|(peer, _)| peer == addr(3)));
        behind.sweep = None;
        let rested = now + behind.config.push_pull_interval;
        behind.note_sync_reply(addr(2), 1_000, rested);
        assert!(behind.sweep.is_some_and(|(peer, _)| peer == addr(2)));
    }

    /// Review of #1413: a 0.3.4 peer answers a join page whenever the
    /// requester knows a window fewer members than its whole table, down
    /// ones included, and says its whole table's size. A 0.3.5 node short
    /// of its down members by more than a window draws a page per exchange;
    /// the sweep's budget bounds how many, once per interval.
    #[tokio::test]
    async fn an_old_peer_paging_on_down_members_draws_a_bounded_sweep() {
        let (mut behind, peer) = sweep_pair(200).await;
        let peer_transport = peer.transport;
        let mut table: Vec<MembershipUpdate> = (0..200u16)
            .map(|i| MembershipUpdate {
                node_id: NodeId::new(format!("m{i:04}")),
                address: addr(3000 + i),
                state: NodeState::Alive,
                incarnation: 1,
            })
            .collect();
        table.extend((0..100u16).map(|i| MembershipUpdate {
            node_id: NodeId::new(format!("x{i:03}")),
            address: addr(5000 + i),
            state: NodeState::Dead,
            incarnation: 1,
        }));
        let total = table.len() as u32 + 2;
        let mut sequence = 0u64;
        // The 0.3.4 rule: a page if the requester knows a window fewer than
        // our whole table, else a window; every reply states the whole size.
        let mut old_peer = async |duration: Duration| -> (usize, usize) {
            let deadline = tokio::time::Instant::now() + duration;
            let (mut requests, mut pages) = (0, 0);
            while tokio::time::Instant::now() < deadline {
                let Some((from, message)) = peer_transport.try_recv() else {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                };
                let reply = |payload, sequence: u64| {
                    let mut reply = GossipMessage::new(NodeId::new("peer"), 1, payload);
                    reply.sequence = sequence;
                    reply
                };
                match message.payload {
                    GossipPayload::Ping { .. } => {
                        sequence += 1;
                        let ack = reply(
                            GossipPayload::Ack {
                                updates: vec![],
                                relayed_for: None,
                            },
                            sequence,
                        );
                        peer_transport.send(from, &ack).await.unwrap();
                    }
                    GossipPayload::Sync {
                        wants_reply: true,
                        known_members,
                        ..
                    } => {
                        requests += 1;
                        let page = (known_members as usize + MAX_SYNC_ENTRIES) < total as usize;
                        pages += usize::from(page);
                        let count = if page {
                            MAX_JOIN_SYNC_ENTRIES
                        } else {
                            MAX_SYNC_ENTRIES
                        };
                        for chunk in table
                            .iter()
                            .cycle()
                            .take(count)
                            .cloned()
                            .collect::<Vec<_>>()
                            .chunks(MAX_PIGGYBACK_UPDATES)
                        {
                            sequence += 1;
                            let sync = reply(
                                GossipPayload::Sync {
                                    entries: chunk.to_vec(),
                                    floors: vec![],
                                    wants_reply: false,
                                    known_members: total,
                                },
                                sequence,
                            );
                            peer_transport.send(from, &sync).await.unwrap();
                        }
                    }
                    _ => {}
                }
            }
            (requests, pages)
        };
        let (_, (mut requests, mut pages)) =
            tokio::join!(behind.push_pull(true), old_peer(Duration::from_millis(60)));
        serve(&mut behind, Duration::from_millis(30)).await;
        for _ in 0..20 {
            let ((), (r, p)) =
                tokio::join!(behind.run_one_cycle(), old_peer(Duration::from_millis(60)));
            requests += r;
            pages += p;
            serve(&mut behind, Duration::from_millis(30)).await;
        }
        let budget = (total as usize).div_ceil(MAX_SYNC_ENTRIES);
        assert!(
            requests <= budget + 1,
            "{requests} requests ({pages} pages) for a budget of {budget}"
        );
    }

    /// Review of #1413: after our request to a peer, the peer's own request
    /// to us (a burst whose later datagrams don't want a reply either) must
    /// not read as its reply and start a sweep.
    #[tokio::test]
    async fn a_peers_request_is_not_taken_for_its_reply() {
        let (mut behind, _peer) = sweep_pair(10).await;
        // We have just asked `peer`; what arrives next is its own request.
        behind.awaiting_reply = Some(addr(2));
        for (sequence, wants_reply) in [(1, true), (2, false)] {
            let mut request = GossipMessage::new(
                NodeId::new("peer"),
                1,
                GossipPayload::Sync {
                    entries: vec![],
                    floors: vec![],
                    wants_reply,
                    known_members: 1_000,
                },
            );
            request.sequence = sequence;
            behind.handle_message(addr(2), request).await;
        }
        assert!(behind.sweep.is_none(), "a request started a sweep");
    }

    /// Review of #1413: catch-up answers kept their cursors in the joiners'
    /// 64 slots, so a busy responder evicted a joiner part-way through the
    /// table and it started again from the first page.
    #[tokio::test]
    async fn catching_up_peers_do_not_evict_a_joiners_cursor() {
        let net = InMemoryNetwork::new();
        let seed_transport = net.register(addr(2)).await;
        let joiner = net.register(addr(1)).await;
        let mut seed =
            MustardNode::new(NodeId::new("seed"), addr(2), fast_config(), seed_transport);
        for i in 0..1200u16 {
            seed.membership.add_node(
                NodeId::new(format!("m{i:04}")),
                addr(3000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        let request = |sender: &str, known_members: u32| {
            GossipMessage::new(
                NodeId::new(sender),
                1,
                GossipPayload::Sync {
                    entries: vec![],
                    floors: vec![],
                    wants_reply: true,
                    known_members,
                },
            )
        };
        seed.handle_message(addr(1), request("joiner", 1)).await;
        while joiner.try_recv().is_some() {}
        let live = seed.membership.active_len() as u32;
        for i in 0..(MAX_JOIN_CURSORS as u16 + 10) {
            let name = format!("z{i:03}");
            seed.membership.add_node(
                NodeId::new(name.as_str()),
                addr(9000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
            seed.handle_message(addr(9000 + i), request(&name, live - 3))
                .await;
        }
        tokio::time::sleep(fast_config().protocol_interval).await;
        seed.handle_message(addr(1), request("joiner", 513)).await;
        let mut first = None;
        while let Some((_, reply)) = joiner.try_recv() {
            if first.is_none() {
                first = reply.payload.updates().first().map(|u| u.node_id.0.clone());
            }
        }
        let mut names: Vec<String> = seed
            .membership
            .iter()
            .map(|m| m.node_id.0.clone())
            .collect();
        names.sort();
        assert_eq!(
            first.as_deref(),
            Some(names[MAX_JOIN_SYNC_ENTRIES].as_str())
        );
    }

    /// #1413: while members keep arriving, a node pulls again after a fifth
    /// of the anti-entropy interval, and pushes its newest members; with
    /// nothing new it waits the whole interval.
    #[tokio::test]
    async fn a_node_learning_members_syncs_sooner_and_pushes_its_newest() {
        let net = InMemoryNetwork::new();
        let transport = net.register(addr(1)).await;
        let peer = net.register(addr(2)).await;
        let mut config = fast_config();
        // Long enough that the down members below aren't reaped mid-test.
        config.cleanup_timeout = Duration::from_secs(60);
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), config, transport);
        node.membership.add_node(
            NodeId::new("peer"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        // Down members, so `peer` is the only one to sync with, but enough
        // of them that a rotating window can't carry the whole table.
        for i in 0..100u16 {
            let name = NodeId::new(format!("old{i:03}"));
            node.membership.add_node(
                name.clone(),
                addr(3000 + i),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
            node.membership.declare_dead(&name);
        }
        let requests = |peer: &InMemoryTransport| {
            let mut pushed = Vec::new();
            let mut count = 0;
            while let Some((_, message)) = peer.try_recv() {
                if let GossipPayload::Sync {
                    wants_reply,
                    entries,
                    ..
                } = &message.payload
                {
                    count += usize::from(*wants_reply);
                    pushed.extend(entries.iter().map(|entry| entry.node_id.0.clone()));
                }
            }
            (count, pushed)
        };
        node.last_push_pull = Some((addr(2), node.membership.len()));
        node.last_push_pull_at = Instant::now();
        node.next_push_pull = Instant::now() + fast_config().push_pull_interval;

        // Nothing new: no exchange before the interval.
        tokio::time::sleep(node.news_push_pull_interval() + Duration::from_millis(20)).await;
        assert!(!node.has_news());
        node.run_one_cycle().await;
        assert_eq!(requests(&peer).0, 0, "an exchange with no news");
        // `peer` never answers probes; the cycle suspected it.
        node.membership
            .acknowledge(&NodeId::new("peer"), Instant::now());

        // A member arrives: the next exchange is due a fifth of the way in,
        // and pushes the newcomer.
        // Sorted by name it's last, past the first rotating window; down,
        // so `peer` stays the one to sync with.
        node.membership.add_node(
            NodeId::new("zz-new"),
            addr(4000),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        node.membership.declare_dead(&NodeId::new("zz-new"));
        assert!(node.has_news());
        node.run_one_cycle().await;
        let (count, pushed) = requests(&peer);
        assert_eq!(count, 1, "no early exchange with news");
        assert!(pushed.contains(&"zz-new".to_string()), "pushed {pushed:?}");
    }

    /// #1413: after a mass join, a node that joined early lacks the members
    /// that joined after it, and those are the ones its peers saw last. A
    /// rotating window found them by chance, 64 entries every 10 s, and a
    /// page in name order started from names it already had; so the last
    /// few members took minutes to reach everyone. Behind by a few or by
    /// hundreds, one exchange with a peer that has them now brings them.
    #[tokio::test]
    async fn a_member_behind_by_late_joiners_learns_them_in_one_exchange() {
        for missing in [10u16, 100, 400] {
            let net = InMemoryNetwork::new();
            let behind_transport = net.register(addr(1)).await;
            let peer_transport = net.register(addr(2)).await;
            let mut peer =
                MustardNode::new(NodeId::new("peer"), addr(2), fast_config(), peer_transport);
            let mut behind = MustardNode::new(
                NodeId::new("behind"),
                addr(1),
                fast_config(),
                behind_transport,
            );
            behind.add_seed(NodeId::new("peer"), addr(2));
            peer.membership.add_node(
                NodeId::new("behind"),
                addr(1),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
            // Members join in name order; `behind` heard of all but the
            // last `missing` of them.
            for i in 0..1000u16 {
                let name = NodeId::new(format!("m{i:04}"));
                let at = Instant::now();
                peer.membership
                    .add_node(name.clone(), addr(3000 + i), 1, BTreeMap::new(), at);
                if i < 1000 - missing {
                    behind
                        .membership
                        .add_node(name, addr(3000 + i), 1, BTreeMap::new(), at);
                }
            }
            // Sync with `peer` itself, not a random member.
            behind.last_push_pull = Some((addr(2), 0));
            let (synced, requests) = tokio::join!(
                behind.push_pull(true),
                serve(&mut peer, Duration::from_millis(100))
            );
            assert!(synced);
            serve(&mut behind, Duration::from_millis(50)).await;
            // A request or reply that missed those windows on a slow host
            // is still queued (#2955, as #2801).
            let requests = requests + settle(&mut behind, &mut peer).await;
            assert_eq!(requests, 1);
            assert_eq!(
                behind.membership.active_len(),
                peer.membership.active_len(),
                "missing {missing}: one exchange left it behind"
            );
        }
    }

    // -- directory extension propagation (12b.2) ------------------------------

    #[tokio::test(start_paused = true)]
    async fn ack_carries_advertised_endpoints_to_the_prober() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        node2.set_advertised_endpoints(9117, 9445, BTreeMap::new());
        node1.add_seed(NodeId::new("n2"), addr(2));

        // n1 probes n2; n2's ACK carries its directory extension.
        probe_answered_by(&mut node1, answer(&mut node2)).await;

        let endpoints = node1
            .directory()
            .endpoints
            .get(&NodeId::new("n2"))
            .expect("n1 should learn n2's endpoints from the ACK");
        assert_eq!(endpoints.api_address, addr(9117));
        assert_eq!(endpoints.reporting_address, addr(9445));
    }

    /// #2406: a relay passes a hint on with the age it holds, and a hint
    /// older than the expiry isn't adopted, so a forged one nobody
    /// re-advertises ages out everywhere.
    #[tokio::test]
    async fn a_relayed_hint_carries_its_age_and_an_expired_one_is_refused() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.set_advertised_endpoints(9117, 9445, BTreeMap::new());
        let hint = |name: &str, term| LeaderHint {
            node_id: NodeId::new(name),
            term,
            recovery_epoch: 0,
            api_address: addr(9200),
            reporting_address: addr(9201),
        };
        let from = |sender: &str, leader: LeaderHint, age_ms| {
            let mut message = ping_from(sender);
            message.extension = Some(DirectoryExtension {
                node_id: NodeId::new(sender),
                api_address: addr(9300),
                reporting_address: addr(9301),
                leader: Some(leader),
                leader_age_ms: age_ms,
                labels: BTreeMap::new(),
                disk_pressured: false,
                recovery_epoch: None,
                recovery_id: None,
                jobs: None,
                ingress: true,
                hmac: [0u8; 32],
            });
            message
        };
        let expiry =
            u32::try_from(super::super::directory::LEADER_HINT_EXPIRY.as_millis()).unwrap();
        node.handle_message(addr(2), from("p1", hint("stale", 99), expiry))
            .await;
        assert_eq!(node.directory().leader, None);

        // Half the expiry: a hint a second short of it expired before the
        // relay read it whenever a busy host took that second (#2955).
        node.handle_message(addr(3), from("p2", hint("leader", 4), 30_000))
            .await;
        let relayed = node.local_extension().unwrap();
        assert_eq!(relayed.leader.unwrap().node_id, NodeId::new("leader"));
        assert!(relayed.leader_age_ms >= 30_000, "{}", relayed.leader_age_ms);
    }

    #[tokio::test]
    async fn leader_hint_relays_through_a_non_leader() {
        // n1 is the leader (local hint set); n2 learns the hint from n1's
        // PING and relays it to n3 — a node that never talks to the leader
        // directly still learns where it is. This is the H1 propagation
        // path for workers outside the council.
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let t3 = net.register(addr(3)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        let mut node3 = MustardNode::new(NodeId::new("n3"), addr(3), fast_config(), t3);
        node1.set_advertised_endpoints(9117, 9445, BTreeMap::new());
        node2.set_advertised_endpoints(9127, 9455, BTreeMap::new());
        node3.set_advertised_endpoints(9137, 9465, BTreeMap::new());

        let hint = LeaderHint {
            node_id: NodeId::new("n1"),
            term: 4,
            recovery_epoch: 0,
            api_address: addr(9117),
            reporting_address: addr(9445),
        };
        let (hint_tx, hint_rx) = watch::channel(Some(hint.clone()));
        node1.set_leader_hint_watch(hint_rx);

        // n1 pings n2 directly.
        let ping = node1.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        node1.transport.send(addr(2), &ping).await.unwrap();
        let (from, msg) = node2.transport.try_recv().unwrap();
        node2.handle_message(from, msg).await;
        assert_eq!(node2.directory().leader, Some(hint.clone()));

        // n2 (not a leader — no local hint) relays it to n3.
        let ping = node2.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        node2.transport.send(addr(3), &ping).await.unwrap();
        let (from, msg) = node3.transport.try_recv().unwrap();
        node3.handle_message(from, msg).await;
        assert_eq!(node3.directory().leader, Some(hint));
        // n3 also learned n2's endpoints from the same datagram.
        assert!(node3.directory().endpoints.contains_key(&NodeId::new("n2")));

        drop(hint_tx);
    }

    #[tokio::test]
    async fn newer_leader_hint_overrides_the_old_one_after_failover() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("w"), addr(1), fast_config(), t1);

        let old = LeaderHint {
            node_id: NodeId::new("old-leader"),
            term: 3,
            recovery_epoch: 0,
            api_address: addr(9117),
            reporting_address: addr(9445),
        };
        let new = LeaderHint {
            node_id: NodeId::new("new-leader"),
            term: 4,
            recovery_epoch: 0,
            api_address: addr(9217),
            reporting_address: addr(9545),
        };

        let ext = |node_name: &str, hint: &LeaderHint| DirectoryExtension {
            node_id: NodeId::new(node_name),
            api_address: addr(1),
            reporting_address: addr(2),
            leader: Some(hint.clone()),
            leader_age_ms: 0,
            labels: BTreeMap::new(),
            disk_pressured: false,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        };

        let mut msg = GossipMessage::new(
            NodeId::new("peer-a"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        msg.extension = Some(ext("peer-a", &old));
        node.handle_message(addr(2), msg).await;
        assert_eq!(node.directory().leader, Some(old.clone()));

        // The new leader's hint (higher term) wins; a stale replay loses.
        let mut msg = GossipMessage::new(
            NodeId::new("peer-b"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        msg.extension = Some(ext("peer-b", &new));
        node.handle_message(addr(3), msg).await;
        assert_eq!(node.directory().leader, Some(new.clone()));

        let mut msg = GossipMessage::new(
            NodeId::new("peer-c"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        msg.extension = Some(ext("peer-c", &old));
        node.handle_message(addr(4), msg).await;
        assert_eq!(node.directory().leader, Some(new));
    }

    /// #1997: after `council recover`, survivors still relay the replaced
    /// council's hint for a while, with a term from the old term line. A
    /// node whose fence holds the new epoch must not adopt it, or a
    /// recovered leader would follow the fenced one.
    #[tokio::test]
    async fn a_leader_hint_from_an_older_recovery_epoch_is_ignored() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("survivor"), addr(1), fast_config(), t1);
        let fence = crate::council::fence::RecoveryFence::serving(1);
        node.set_recovery_fence_watch(fence.subscribe());
        assert_eq!(
            (
                node.directory().recovery_floor,
                node.directory().local_recovery_epoch
            ),
            (1, 1)
        );
        let with_hint = |sender: &str, recovery_epoch: u64, term: u64| {
            let mut message = ping_from(sender);
            message.extension = Some(DirectoryExtension {
                node_id: NodeId::new(sender),
                api_address: addr(9117),
                reporting_address: addr(9445),
                leader: Some(LeaderHint {
                    node_id: NodeId::new("leader"),
                    term,
                    recovery_epoch,
                    api_address: addr(9217),
                    reporting_address: addr(9545),
                }),
                leader_age_ms: 0,
                labels: BTreeMap::new(),
                disk_pressured: false,
                recovery_epoch: None,
                recovery_id: None,
                jobs: None,
                ingress: true,
                hmac: [0u8; 32],
            });
            message
        };

        node.handle_message(addr(2), with_hint("old-worker", 0, 9))
            .await;
        assert_eq!(
            node.directory().leader,
            None,
            "a hint from the replaced council was adopted"
        );

        node.handle_message(addr(3), with_hint("new-voter", 1, 3))
            .await;
        let leader = node.directory().leader.clone().expect("the new hint");
        assert_eq!((leader.recovery_epoch, leader.term), (1, 3));
    }

    #[tokio::test]
    async fn directory_watch_publishes_on_change() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let (tx, rx) = watch::channel(NodeDirectory::default());
        node.set_directory_watch(tx);
        node.set_advertised_endpoints(9117, 9445, BTreeMap::new());

        // Own endpoints published immediately.
        assert!(rx.borrow().endpoints.contains_key(&NodeId::new("n1")));

        let mut msg = GossipMessage::new(
            NodeId::new("n2"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        msg.extension = Some(DirectoryExtension {
            node_id: NodeId::new("n2"),
            api_address: addr(9127),
            reporting_address: addr(9455),
            leader: None,
            leader_age_ms: 0,
            labels: BTreeMap::new(),
            disk_pressured: false,
            recovery_epoch: None,
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        });
        node.handle_message(addr(2), msg).await;
        assert!(rx.borrow().endpoints.contains_key(&NodeId::new("n2")));
    }

    #[tokio::test(start_paused = true)]
    async fn advertised_disk_pressure_reaches_a_remote_member_via_gossip() {
        // n2 advertises disk pressure; n1 probes it and must record n2 in its
        // directory's `disk_pressured` set — the wire path the leader's
        // reconciler reads to replace a pressured voter (12b.2 T3).
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        node2.set_advertised_endpoints(9117, 9445, BTreeMap::new());
        let (pressure_tx, pressure_rx) = watch::channel(true);
        node2.set_disk_pressured_watch(pressure_rx);
        node1.add_seed(NodeId::new("n2"), addr(2));

        probe_answered_by(&mut node1, answer(&mut node2)).await;
        drop(pressure_tx);

        assert!(
            node1
                .directory()
                .disk_pressured
                .contains(&NodeId::new("n2")),
            "n1 must learn n2's advertised disk pressure from gossip"
        );
    }

    fn job_summary(mount_isolation: bool) -> crate::meat::job_capability::JobCapabilities {
        crate::meat::job_capability::JobCapabilities {
            host: true,
            host_limits: true,
            containers: false,
            singleton_images: false,
            singleton_image_limits: false,
            encrypted_env: true,
            network_policy: false,
            mount_isolation,
            binaries: true,
        }
    }

    /// #788: n2 advertises the kinds of job it runs; n1 probes it and
    /// learns them, which is what the leader's admission reads.
    #[tokio::test(start_paused = true)]
    async fn advertised_job_capabilities_reach_a_remote_member_via_gossip() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        node2.set_advertised_endpoints(9117, 9445, BTreeMap::new());
        let (_jobs_tx, jobs_rx) = watch::channel(Some(job_summary(true)));
        node2.set_job_capabilities_watch(jobs_rx);
        node1.add_seed(NodeId::new("n2"), addr(2));

        probe_answered_by(&mut node1, answer(&mut node2)).await;

        assert_eq!(
            node1.directory().jobs.get(&NodeId::new("n2")),
            Some(&job_summary(true)),
            "n1 must learn n2's job capabilities from gossip"
        );
    }

    /// A query for an app's request counts asks the nodes that say here that
    /// they serve ingress, this one included.
    #[tokio::test(start_paused = true)]
    async fn whether_a_node_serves_ingress_reaches_a_remote_member_via_gossip() {
        for enabled in [true, false] {
            let net = InMemoryNetwork::new();
            let t1 = net.register(addr(1)).await;
            let t2 = net.register(addr(2)).await;
            let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
            let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
            node2.set_advertised_endpoints(9117, 9445, BTreeMap::new());
            node2.set_ingress(enabled);
            node1.set_ingress(!enabled);
            node1.add_seed(NodeId::new("n2"), addr(2));
            assert_eq!(node1.directory().ingress.get(&NodeId::new("n2")), None);

            probe_answered_by(&mut node1, answer(&mut node2)).await;

            let heard = &node1.directory().ingress;
            assert_eq!(heard.get(&NodeId::new("n2")), Some(&enabled));
            assert_eq!(heard.get(&NodeId::new("n1")), Some(&!enabled));
        }
    }

    /// #788: a node counts itself. The leader is a member too, and its own
    /// summary never arrives over the wire, so it goes in the local
    /// directory, and a change to it is published.
    #[tokio::test]
    async fn a_node_lists_its_own_job_capabilities_and_republishes_a_change() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let (directory_tx, directory_rx) = watch::channel(NodeDirectory::default());
        node.set_directory_watch(directory_tx);
        node.set_advertised_endpoints(9117, 9445, BTreeMap::new());
        let (jobs_tx, jobs_rx) = watch::channel(None);
        node.set_job_capabilities_watch(jobs_rx);

        node.run_one_cycle().await;
        assert!(!directory_rx.borrow().jobs.contains_key(&NodeId::new("n1")));

        jobs_tx.send(Some(job_summary(true))).unwrap();
        node.run_one_cycle().await;
        assert_eq!(
            directory_rx.borrow().jobs.get(&NodeId::new("n1")),
            Some(&job_summary(true))
        );
        let ping = node.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        assert_eq!(
            ping.extension.and_then(|extension| extension.jobs),
            Some(job_summary(true))
        );

        jobs_tx.send(Some(job_summary(false))).unwrap();
        node.run_one_cycle().await;
        assert_eq!(
            directory_rx.borrow().jobs.get(&NodeId::new("n1")),
            Some(&job_summary(false))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn advertised_labels_reach_a_remote_member_via_gossip() {
        // n2 advertises a zone label; n1 probes it and must learn that
        // label on n2's membership record — the wire path that makes
        // label filtering and zone-aware council selection live (CP7).
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        node2.set_advertised_endpoints(
            9117,
            9445,
            BTreeMap::from([("zone".to_string(), "us-east".to_string())]),
        );
        node1.add_seed(NodeId::new("n2"), addr(2));

        probe_answered_by(&mut node1, answer(&mut node2)).await;

        let member = node1
            .membership
            .get(&NodeId::new("n2"))
            .expect("n1 should know n2");
        assert_eq!(
            member
                .labels
                .heard()
                .unwrap()
                .get("zone")
                .map(String::as_str),
            Some("us-east"),
            "n1 must learn n2's advertised zone label from gossip"
        );
        // The directory carries it too (what council selection reads).
        assert_eq!(
            node1
                .directory()
                .labels
                .get(&NodeId::new("n2"))
                .and_then(|l| l.get("zone"))
                .map(String::as_str),
            Some("us-east")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_without_labels_says_so() {
        // #3454: every datagram a node sends says what labels it has, none
        // included, so an app that requires one doesn't wait for a node
        // without labels for ever.
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        node2.set_advertised_endpoints(9117, 9445, BTreeMap::new());
        node1.add_seed(NodeId::new("n2"), addr(2));
        let labels = |node: &MustardNode<_>| {
            let n2 = node.membership.get(&NodeId::new("n2"));
            n2.expect("n1 should know n2").labels.clone()
        };
        assert_eq!(labels(&node1), NodeLabels::Unheard);

        probe_answered_by(&mut node1, answer(&mut node2)).await;

        assert_eq!(labels(&node1), NodeLabels::Heard(BTreeMap::new()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_relabelled_member_is_republished_without_a_state_change() {
        // V02 soak bug 5: a node restarted with new labels (same state,
        // same incarnation) and `relish nodes` kept its old ones for good,
        // because the snapshot digest ignored labels.
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        let (tx, rx) = watch::channel(Vec::new());
        node1.set_membership_watch(tx);
        let zone = |labels: BTreeMap<String, String>| {
            BTreeMap::from([("zone".to_string(), labels["zone"].clone())])
        };
        node2.set_advertised_endpoints(
            9117,
            9445,
            zone(BTreeMap::from([("zone".into(), "us-east".into())])),
        );
        node1.add_seed(NodeId::new("n2"), addr(2));
        probe_answered_by(&mut node1, answer(&mut node2)).await;
        node1.publish_membership();

        node2.set_advertised_endpoints(
            9117,
            9445,
            zone(BTreeMap::from([("zone".into(), "us-west".into())])),
        );
        probe_answered_by(&mut node1, answer(&mut node2)).await;
        node1.publish_membership();

        let published = rx.borrow().clone();
        let n2 = published
            .iter()
            .find(|member| member.node_id == NodeId::new("n2"))
            .expect("n2 published");
        assert_eq!(
            n2.labels.heard().unwrap().get("zone").map(String::as_str),
            Some("us-west"),
            "the snapshot kept n2's old labels"
        );
    }

    // -- graceful leave -------------------------------------------------------

    #[tokio::test]
    async fn leave_broadcasts_left_state() {
        // When a node calls leave(), it should send PINGs containing
        // a Left update for itself to its peers.
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node1.add_seed(NodeId::new("n2"), addr(2));

        node1.leave().await;

        // n1 should now be Left in its own table
        assert_eq!(
            node1.membership.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Left,
        );

        // n2's inbox should contain a PING with a Left update for n1
        let mut saw_left_update = false;
        while let Some((_from, msg)) = t2.try_recv() {
            for update in msg.payload.updates() {
                if update.node_id == NodeId::new("n1") && update.state == NodeState::Left {
                    saw_left_update = true;
                }
            }
        }
        assert!(
            saw_left_update,
            "n2 should have received a Left update for n1"
        );
    }

    #[tokio::test]
    async fn other_node_applies_left_update() {
        // When n2 receives n1's Left update, it should mark n1 as Left.
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        node1.add_seed(NodeId::new("n2"), addr(2));
        node2.add_seed(NodeId::new("n1"), addr(1));

        node1.leave().await;

        // n2 handles the incoming message
        while let Some((from, msg)) = node2.transport.try_recv() {
            node2.handle_message(from, msg).await;
        }

        assert_eq!(
            node2.membership.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Left,
        );
    }

    #[tokio::test]
    async fn left_node_not_selected_as_probe_target() {
        // A node in the Left state should not be picked for probing.
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let _t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node1.add_seed(NodeId::new("n2"), addr(2));

        // Mark n2 as Left
        node1.membership.get_mut(&NodeId::new("n2")).unwrap().state = NodeState::Left;

        // n1 should have no probe targets (only itself is alive)
        assert!(node1.pick_probe_target().is_none());
    }

    #[tokio::test]
    async fn graceful_shutdown_sends_leave() {
        // When run() exits via CancellationToken, it should call leave()
        // and the peer should receive a Left update.
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;

        let mut node1 = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut node2 = MustardNode::new(NodeId::new("n2"), addr(2), fast_config(), t2);
        node1.add_seed(NodeId::new("n2"), addr(2));
        node2.add_seed(NodeId::new("n1"), addr(1));

        // Run n1 briefly then cancel
        let shutdown = CancellationToken::new();
        let shutdown1 = shutdown.clone();
        shutdown.cancel();
        node1.run(shutdown1).await;

        // n2 handles whatever n1 sent during shutdown
        while let Some((from, msg)) = node2.transport.try_recv() {
            node2.handle_message(from, msg).await;
        }

        assert_eq!(
            node2.membership.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Left,
        );
    }

    /// M12: a node that restarts at incarnation 1 while peers hold it Dead at a
    /// far higher incarnation refutes past that value in a single step, so its
    /// Alive immediately out-ranks the stale Dead instead of needing dozens of
    /// refutes.
    #[tokio::test]
    async fn refute_seeds_incarnation_past_a_stale_dead() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        assert_eq!(node.incarnation, 1);

        // A peer gossips that we are Dead at incarnation 50 (we crashed there
        // and restarted at 1).
        let stale_dead = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n1"),
                    address: addr(1),
                    state: NodeState::Dead,
                    incarnation: 50,
                }],
            },
        );
        node.handle_message(addr(9), stale_dead).await;

        assert_eq!(
            node.incarnation, 51,
            "refute must jump past the stale Dead's incarnation in one step"
        );
    }

    /// #2395: a claim at `u64::MAX` used to make `refute` overflow: a panic
    /// in a test build, and in a release build a wrap to incarnation 0 that
    /// lost to the claim everywhere. Now the claim is dropped at the door.
    #[tokio::test]
    async fn a_claim_at_the_highest_incarnation_does_not_wrap_ours() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let claim = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n1"),
                    address: addr(1),
                    state: NodeState::Dead,
                    incarnation: u64::MAX,
                }],
            },
        );
        node.handle_message(addr(9), claim).await;

        assert!(node.incarnation >= 1);
        assert_eq!(
            node.membership.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Alive
        );
        assert_eq!(node.implausible.total, 1, "the refusal went uncounted");
    }

    /// A claim at the ceiling itself is plausible, and refuting it can't go
    /// past the ceiling: the node stays at the highest incarnation a peer
    /// accepts instead of wrapping or stepping out of range.
    #[tokio::test]
    async fn a_claim_at_the_ceiling_saturates_instead_of_wrapping() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let claim = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n1"),
                    address: addr(1),
                    state: NodeState::Suspect,
                    incarnation: MAX_INCARNATION,
                }],
            },
        );
        node.handle_message(addr(9), claim).await;
        assert_eq!(node.incarnation, MAX_INCARNATION);
    }

    /// Every other way an incarnation arrives from the wire is bounded too:
    /// a datagram's own incarnation, a `Stale` answer and a floor.
    #[tokio::test]
    async fn a_datagram_a_stale_answer_and_a_floor_above_the_ceiling_are_dropped() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);

        let mut ping = ping_from("loud");
        ping.incarnation = MAX_INCARNATION + 1;
        assert!(!node.handle_message(addr(9), ping).await);
        assert!(node.membership.get(&NodeId::new("loud")).is_none());

        let stale = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Stale {
                held_incarnation: u64::MAX,
                held_sequence: u64::MAX,
                updates: vec![],
            },
        );
        node.handle_message(addr(2), stale).await;
        assert_eq!(node.incarnation, 1, "an implausible Stale moved us");

        let sync = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Sync {
                entries: vec![],
                floors: vec![SequenceFloor {
                    node_id: NodeId::new("victim"),
                    incarnation: u64::MAX,
                    sequence: u64::MAX,
                    expires_in_secs: 60,
                }],
                wants_reply: false,
                known_members: 0,
            },
        );
        node.handle_message(addr(2), sync).await;
        assert!(
            !node.sequence_floors.contains_key(&NodeId::new("victim")),
            "an implausible floor was kept"
        );
        assert_eq!(node.implausible.total, 3);
    }

    /// #2441: a relay that hears a refutation passes it on ahead of a
    /// correlated failure's Dead rumours, as the refuting node does.
    #[tokio::test]
    async fn an_alive_that_overturns_a_failure_is_relayed_before_unrelated_failures() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut relay = MustardNode::new(NodeId::new("relay"), addr(1), fast_config(), t);
        for (name, port) in [("h", 3), ("peer", 2)] {
            relay.membership.add_node(
                NodeId::new(name),
                addr(port),
                1,
                BTreeMap::new(),
                Instant::now(),
            );
        }
        relay.membership.suspect(&NodeId::new("h"));
        for i in 0..16 {
            relay.dissemination.enqueue(
                MembershipUpdate {
                    node_id: NodeId::new(format!("n{i}")),
                    address: addr(100 + i),
                    state: NodeState::Dead,
                    incarnation: 1,
                },
                100,
            );
        }
        let refutation = MembershipUpdate {
            node_id: NodeId::new("h"),
            address: addr(3),
            state: NodeState::Alive,
            incarnation: 2,
        };
        let ping = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping {
                updates: vec![refutation.clone()],
            },
        );
        relay.handle_message(addr(2), ping).await;
        let selected = relay.dissemination.select_updates();
        assert_eq!(selected.first(), Some(&refutation));
    }

    /// #2441: the peers a refuting node reaches directly applied its
    /// refutation in `add_node` and passed nothing on, so it spread only as
    /// fast as the node itself could ping. They now pass it on first.
    #[tokio::test]
    async fn a_refutation_heard_from_the_node_itself_is_passed_on_first() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut relay = MustardNode::new(NodeId::new("relay"), addr(1), fast_config(), t);
        relay.membership.add_node(
            NodeId::new("h"),
            addr(3),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        relay.membership.suspect(&NodeId::new("h"));
        for i in 0..16 {
            relay.dissemination.enqueue(
                MembershipUpdate {
                    node_id: NodeId::new(format!("n{i}")),
                    address: addr(100 + i),
                    state: NodeState::Dead,
                    incarnation: 1,
                },
                100,
            );
        }
        let ping = GossipMessage::new(NodeId::new("h"), 2, GossipPayload::Ping { updates: vec![] });
        relay.handle_message(addr(3), ping).await;
        let selected = relay.dissemination.select_updates();
        let first = selected.first().expect("something to send");
        assert_eq!(
            (&first.node_id, first.state, first.incarnation),
            (&NodeId::new("h"), NodeState::Alive, 2)
        );
    }

    /// #2441: a prober that holds its target Suspect says so in the probe,
    /// so the target hears the claim from its suspecter and refutes, as the
    /// ACK path already did.
    #[tokio::test]
    async fn a_direct_probe_carries_the_claim_about_its_target() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let t2 = net.register(addr(2)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.membership.add_node(
            NodeId::new("n2"),
            addr(2),
            3,
            BTreeMap::new(),
            Instant::now(),
        );
        node.membership.suspect(&NodeId::new("n2"));
        node.next_push_pull = Instant::now() + Duration::from_secs(3600);
        node.run_one_cycle().await;
        let (_, probe) = t2.try_recv().expect("n2 was probed");
        assert!(matches!(probe.payload, GossipPayload::Ping { .. }));
        let claim = &probe.payload.updates()[0];
        assert_eq!(claim.node_id, NodeId::new("n2"));
        assert_eq!(claim.state, NodeState::Suspect);
        assert_eq!(claim.incarnation, 3);
    }

    /// O9: refuting told the cluster we're alive but left our own record
    /// holding the claim we'd just refuted, so the node disagreed with
    /// everyone else about itself — including the scheduler and council reads
    /// that go through the membership table.
    /// A claim about us below our incarnation has already lost (the higher
    /// incarnation wins), so refuting it would only spread a needless bump.
    #[tokio::test]
    async fn a_claim_below_our_incarnation_is_not_refuted() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.refute(4);
        assert_eq!(node.incarnation, 5);
        let claim = |state, incarnation| {
            GossipMessage::new(
                NodeId::new("peer"),
                1,
                GossipPayload::Ping {
                    updates: vec![MembershipUpdate {
                        node_id: NodeId::new("n1"),
                        address: addr(1),
                        state,
                        incarnation,
                    }],
                },
            )
        };
        for (state, incarnation) in [
            (NodeState::Suspect, 3),
            (NodeState::Dead, 4),
            (NodeState::Left, 2),
        ] {
            node.handle_message(addr(9), claim(state, incarnation))
                .await;
            assert_eq!(node.incarnation, 5, "refuted a stale {state:?}");
            assert_eq!(
                node.membership.get(&NodeId::new("n1")).unwrap().state,
                NodeState::Alive
            );
        }
        // A claim at our incarnation is current, and is refuted.
        node.handle_message(addr(9), claim(NodeState::Suspect, 5))
            .await;
        assert_eq!(node.incarnation, 6);
    }

    #[tokio::test]
    async fn refute_marks_this_node_alive_in_its_own_table() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.membership.add_node(
            NodeId::new("n1"),
            addr(1),
            1,
            BTreeMap::new(),
            Instant::now(),
        );

        let suspected = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n1"),
                    address: addr(1),
                    state: NodeState::Suspect,
                    incarnation: 4,
                }],
            },
        );
        node.handle_message(addr(9), suspected).await;

        assert_eq!(
            node.membership.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Alive,
            "a node that refuted suspicion still saw itself as Suspect"
        );
    }

    /// O9: `Left` was the one claim a node could not refute about itself, so a
    /// replayed departure (gossip is authenticated, so replayable but not
    /// forgeable) took a healthy node out until the 60s reap.
    #[tokio::test]
    async fn a_replayed_left_does_not_evict_a_running_node() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.membership.add_node(
            NodeId::new("n1"),
            addr(1),
            1,
            BTreeMap::new(),
            Instant::now(),
        );

        let replayed_left = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n1"),
                    address: addr(1),
                    state: NodeState::Left,
                    incarnation: 1,
                }],
            },
        );
        node.handle_message(addr(9), replayed_left).await;

        assert_eq!(
            node.membership.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Alive,
            "a replayed Left evicted a node that never left"
        );
        assert!(
            node.incarnation > 1,
            "refuting a Left must bump the incarnation so peers prefer it"
        );
    }

    /// …but a node that really did leave must stay left. Its own departure
    /// echoing back off a peer is not a replay to refute.
    #[tokio::test]
    async fn a_departed_node_does_not_resurrect_itself_on_its_own_echo() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.membership.add_node(
            NodeId::new("n1"),
            addr(1),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        node.leave().await;

        let echoed = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping {
                updates: vec![MembershipUpdate {
                    node_id: NodeId::new("n1"),
                    address: addr(1),
                    state: NodeState::Left,
                    incarnation: node.incarnation,
                }],
            },
        );
        node.handle_message(addr(9), echoed).await;

        assert_eq!(
            node.membership.get(&NodeId::new("n1")).unwrap().state,
            NodeState::Left,
            "a deliberate shutdown was undone by its own gossip echo"
        );
    }

    /// M13: a relayed ACK (forwarded by a relay on the target's behalf) must
    /// not record the target at the relay's socket — doing so made the next
    /// direct probe hit the relay and falsely evict the healthy target. The
    /// relay now sends the ACK in its own name, vouching for the target, so
    /// the only address it can teach is its own.
    #[tokio::test]
    async fn relayed_ack_does_not_rewrite_the_targets_address() {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let mut node_a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        // A knows B at its real address (addr 2), and suspects it.
        node_a.membership.add_node(
            NodeId::new("b"),
            addr(2),
            1,
            BTreeMap::new(),
            Instant::now(),
        );
        node_a.membership.suspect(&NodeId::new("b"));

        // A relay C (socket addr 3) forwards B's ACK to A.
        let relayed = GossipMessage::new(
            NodeId::new("c"),
            1,
            GossipPayload::Ack {
                updates: vec![],
                relayed_for: Some(NodeId::new("b")),
            },
        );
        assert!(node_a.handle_message(addr(3), relayed).await);

        let b = node_a.membership.get(&NodeId::new("b")).unwrap();
        assert_eq!(
            b.address,
            addr(2),
            "a relayed ACK must not record the target at the relay's address"
        );
        assert_eq!(b.state, NodeState::Alive, "the relay's word clears B");
        assert_eq!(
            node_a.membership.get(&NodeId::new("c")).unwrap().address,
            addr(3),
            "the relay is recorded at its own socket"
        );
    }

    // -- replay protection, relay waits, send failures (#696) -----------------

    fn ping_from(sender: &str) -> GossipMessage {
        GossipMessage::new(
            NodeId::new(sender),
            1,
            GossipPayload::Ping { updates: vec![] },
        )
    }

    #[tokio::test]
    async fn replayed_ping_from_another_address_does_not_move_the_member() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);

        let captured = ping_from("peer");
        assert!(node.handle_message(addr(2), captured.clone()).await);

        // An attacker on the LAN replays the signed datagram from its own IP.
        assert!(
            !node.handle_message(addr(66), captured).await,
            "a replayed datagram must be dropped"
        );
        assert_eq!(
            node.membership.get(&NodeId::new("peer")).unwrap().address,
            addr(2),
            "a replay moved the member to the attacker's address"
        );

        // A genuinely newer message may still move it: nodes do change
        // address.
        assert!(node.handle_message(addr(7), ping_from("peer")).await);
        assert_eq!(
            node.membership.get(&NodeId::new("peer")).unwrap().address,
            addr(7)
        );
    }

    #[tokio::test]
    async fn replayed_extension_cannot_roll_a_recovery_epoch_back() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let with_epoch = |epoch: u64| {
            let mut message = ping_from("voter");
            message.extension = Some(DirectoryExtension {
                node_id: NodeId::new("voter"),
                api_address: addr(9117),
                reporting_address: addr(9445),
                leader: None,
                leader_age_ms: 0,
                labels: BTreeMap::new(),
                disk_pressured: false,
                recovery_epoch: Some(epoch),
                recovery_id: None,
                jobs: None,
                ingress: true,
                hmac: [0u8; 32],
            });
            message
        };
        let old = with_epoch(1);
        let new = with_epoch(2);
        assert!(node.handle_message(addr(2), new).await);

        node.handle_message(addr(2), old).await;
        let claim = node.directory().recovery_claims[&NodeId::new("voter")];
        assert_eq!(
            claim.map(|claim| claim.epoch),
            Some(2),
            "a replayed extension rolled the recovery epoch back"
        );
    }

    #[tokio::test]
    async fn an_extension_about_another_node_is_ignored() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut message = ping_from("peer");
        message.extension = Some(DirectoryExtension {
            node_id: NodeId::new("victim"),
            api_address: addr(9117),
            reporting_address: addr(9445),
            leader: None,
            leader_age_ms: 0,
            labels: BTreeMap::new(),
            disk_pressured: true,
            recovery_epoch: Some(9),
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        });
        node.handle_message(addr(2), message).await;
        assert!(
            !node
                .directory()
                .endpoints
                .contains_key(&NodeId::new("victim"))
        );
        assert!(
            !node
                .directory()
                .disk_pressured
                .contains(&NodeId::new("victim"))
        );
    }

    // -- freshness across a reap, and datagrams in our own name ---------------

    /// An instant past `fast_config`'s cleanup timeout for anything that
    /// went down now.
    fn after_the_reap() -> Instant {
        Instant::now() + fast_config().cleanup_timeout + Duration::from_millis(1)
    }

    /// `node` hears `datagrams` from "peer", then declares it dead and reaps
    /// it, as it would 60 s after a real failure.
    async fn hear_then_reap(
        node: &mut MustardNode<InMemoryTransport>,
        datagrams: &[GossipMessage],
    ) {
        for datagram in datagrams {
            assert!(node.handle_message(addr(2), datagram.clone()).await);
        }
        node.membership.declare_dead(&NodeId::new("peer"));
        node.reap_departed(after_the_reap());
        assert!(node.membership.get(&NodeId::new("peer")).is_none());
    }

    #[tokio::test]
    async fn a_departed_members_recorded_datagrams_do_not_bring_it_back_after_the_reap() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let recorded: Vec<_> = (0..3).map(|_| ping_from("peer")).collect();
        hear_then_reap(&mut node, &recorded).await;

        // Someone who recorded them replays them, in order, from elsewhere.
        for datagram in recorded {
            assert!(
                !node.handle_message(addr(66), datagram).await,
                "a datagram recorded before the reap was accepted after it"
            );
        }
        assert!(
            node.membership.get(&NodeId::new("peer")).is_none(),
            "a replay brought a departed member back"
        );
    }

    #[tokio::test]
    async fn a_reaped_member_that_really_comes_back_is_heard() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        hear_then_reap(&mut node, &[ping_from("peer")]).await;

        // A restarted process's counter starts above everything it sent
        // before, and it may come back at a new incarnation.
        let restarted = GossipMessage::new(
            NodeId::new("peer"),
            2,
            GossipPayload::Ping { updates: vec![] },
        );
        assert!(node.handle_message(addr(7), restarted).await);
        let member = node.membership.get(&NodeId::new("peer")).unwrap();
        assert_eq!(member.state, NodeState::Alive);
        assert_eq!(member.address, addr(7));
        assert_eq!(member.incarnation, 2);
        // From here on it's an ordinary live sender at its new incarnation,
        // and its old one is behind it.
        let next = GossipMessage::new(
            NodeId::new("peer"),
            2,
            GossipPayload::Ping { updates: vec![] },
        );
        assert!(node.handle_message(addr(7), next).await);
        assert!(!node.handle_message(addr(7), ping_from("peer")).await);
    }

    /// #2474: a peer that missed a member's death still says it's `Alive`.
    /// Without a tombstone, one such rumour re-added the reaped member on
    /// every node.
    #[tokio::test]
    async fn a_stale_alive_about_a_reaped_member_does_not_bring_it_back() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);
        node.membership.add_node(
            NodeId::new("x"),
            addr(3),
            4,
            BTreeMap::new(),
            Instant::now(),
        );
        node.membership.declare_dead(&NodeId::new("x"));
        node.reap_departed(after_the_reap());
        assert!(node.membership.get(&NodeId::new("x")).is_none());

        node.handle_message(
            addr(2),
            sync_from("peer", vec![entry("x", 3, NodeState::Alive, 4)], false),
        )
        .await;
        assert_eq!(state_of(&node, "x"), None);
        assert!(
            node.dissemination.is_empty() || {
                let queued = node.dissemination.select_updates();
                queued
                    .iter()
                    .all(|update| update.node_id != NodeId::new("x"))
            },
            "the stale Alive was passed on"
        );

        // A real return, at a higher incarnation, is still heard.
        node.handle_message(
            addr(2),
            sync_from("peer", vec![entry("x", 3, NodeState::Alive, 5)], false),
        )
        .await;
        assert_eq!(state_of(&node, "x"), Some((NodeState::Alive, 5)));
    }

    /// The tombstone lives in the floor table, so it shares its bound
    /// (`MAX_SEQUENCE_FLOORS`) and its expiry, and isn't sent in anti-entropy
    /// as a floor with nothing in it.
    #[tokio::test]
    async fn a_tombstone_expires_with_its_floor() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("observer"), addr(1), fast_config(), t);
        node.membership.add_node(
            NodeId::new("x"),
            addr(3),
            4,
            BTreeMap::new(),
            Instant::now(),
        );
        node.membership.declare_dead(&NodeId::new("x"));
        node.reap_departed(after_the_reap());
        assert!(node.floor_window(Instant::now()).is_empty());

        node.reap_departed(after_the_reap() + SEQUENCE_FLOOR_RETENTION);
        node.handle_message(
            addr(2),
            sync_from("peer", vec![entry("x", 3, NodeState::Alive, 4)], false),
        )
        .await;
        assert_eq!(state_of(&node, "x"), Some((NodeState::Alive, 4)));
    }

    /// A member reaped at a higher incarnation than its last datagram to us
    /// (it refuted by rumour, then died) restarts at 1. The `Stale` answer
    /// names the tombstone, so it refutes past it and its rumoured `Alive`
    /// isn't then dropped as a stale one.
    #[tokio::test]
    async fn a_restarted_member_refutes_past_its_tombstone() {
        let net = InMemoryNetwork::new();
        let t = net.register(addr(1)).await;
        let peer_transport = net.register(addr(2)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t);
        let old = GossipMessage::new(
            NodeId::new("peer"),
            3,
            GossipPayload::Ping { updates: vec![] },
        );
        assert!(node.handle_message(addr(2), old).await);
        node.membership
            .apply_update(&entry("peer", 2, NodeState::Alive, 6), Instant::now());
        node.membership.declare_dead(&NodeId::new("peer"));
        node.reap_departed(after_the_reap());

        let mut restarted =
            MustardNode::new(NodeId::new("peer"), addr(2), fast_config(), peer_transport);
        let first = GossipMessage::new(
            NodeId::new("peer"),
            1,
            GossipPayload::Ping { updates: vec![] },
        );
        // Its datagram is from incarnation 1, below the floor: answered Stale.
        assert!(!node.handle_message(addr(2), first).await);
        deliver(&mut restarted).await;
        assert!(
            restarted.incarnation > 6,
            "refuted only to {}, not past the tombstone",
            restarted.incarnation
        );
    }

    #[tokio::test]
    async fn a_node_that_never_heard_the_departed_member_learns_its_floor_in_push_pull() {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tj = net.register(addr(3)).await;
        let mut old_hand = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let mut joiner = MustardNode::new(NodeId::new("j"), addr(3), fast_config(), tj);
        let recorded = ping_from("peer");
        hear_then_reap(&mut old_hand, std::slice::from_ref(&recorded)).await;

        // The joiner's first anti-entropy exchange with a member.
        let window = old_hand.membership_window();
        old_hand
            .send_membership(addr(3), false, window, MAX_SYNC_DATAGRAMS)
            .await;
        let mut floors_seen = 0;
        while let Some((from, message)) = joiner.transport.try_recv() {
            if let GossipPayload::Sync {
                floors, entries, ..
            } = &message.payload
            {
                assert!(floors.is_empty() || entries.is_empty());
                floors_seen += floors.len();
            }
            joiner.handle_message(from, message).await;
        }
        assert_eq!(floors_seen, 1, "the exchange must carry the floor");

        assert!(
            !joiner.handle_message(addr(66), recorded).await,
            "a node that joined after the reap accepted the recorded datagram"
        );
        assert!(joiner.membership.get(&NodeId::new("peer")).is_none());
        // The real member coming back is still heard by the joiner.
        assert!(joiner.handle_message(addr(7), ping_from("peer")).await);
    }

    #[tokio::test]
    async fn peers_agree_on_a_departing_members_floor_before_the_reap() {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tb = net.register(addr(3)).await;
        let mut a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let mut b = MustardNode::new(NodeId::new("b"), addr(3), fast_config(), tb);
        // The member's last datagram to `a`, then a later one to `b`.
        let to_a = ping_from("peer");
        let to_b = ping_from("peer");
        assert!(a.handle_message(addr(2), to_a).await);
        assert!(b.handle_message(addr(2), to_b.clone()).await);
        a.membership.declare_dead(&NodeId::new("peer"));
        b.membership.declare_dead(&NodeId::new("peer"));

        // An exchange while the member is down but not yet reaped.
        let window = b.membership_window();
        b.send_membership(addr(1), false, window, MAX_SYNC_DATAGRAMS)
            .await;
        while let Some((from, message)) = a.transport.try_recv() {
            a.handle_message(from, message).await;
        }
        a.reap_departed(after_the_reap());

        assert!(
            !a.handle_message(addr(66), to_b).await,
            "a datagram the departed member sent to another node was accepted after the reap"
        );
        assert!(a.membership.get(&NodeId::new("peer")).is_none());
    }

    /// The restarted "peer": a fresh process at incarnation 1 whose wall
    /// clock went backwards, so its sequences start below everything its
    /// previous run sent. `sequence` stands in for that clock.
    fn from_the_restarted(
        node: &mut MustardNode<InMemoryTransport>,
        sequence: u64,
    ) -> GossipMessage {
        let mut message = node.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        message.sequence = sequence;
        // As `send` would: this is now the newest datagram the node sent.
        node.note_sent(&message);
        message
    }

    /// Deliver everything waiting for `node`.
    async fn deliver(node: &mut MustardNode<InMemoryTransport>) {
        while let Some((from, message)) = node.transport.try_recv() {
            node.handle_message(from, message).await;
        }
    }

    async fn restart_with_the_clock_set_back(reap_first: bool) {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tb = net.register(addr(2)).await;
        let mut a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let recorded: Vec<_> = (0..3).map(|_| ping_from("peer")).collect();
        if reap_first {
            hear_then_reap(&mut a, &recorded).await;
        } else {
            for datagram in &recorded {
                assert!(a.handle_message(addr(2), datagram.clone()).await);
            }
        }
        let mut restarted = MustardNode::new(NodeId::new("peer"), addr(2), fast_config(), tb);
        // The old process's ACKs from `a` are no concern of the new one.
        while restarted.transport.try_recv().is_some() {}

        // Its first datagram is older than what `a` holds, so it's dropped,
        // and `a` answers with the incarnation it holds.
        let first = from_the_restarted(&mut restarted, 1);
        assert!(!a.handle_message(addr(2), first).await);
        deliver(&mut restarted).await;
        assert!(
            restarted.incarnation > 1,
            "the restarted node must refute the incarnation its peer holds"
        );

        // Its next datagram, still from the clock that went back, is heard.
        let next = from_the_restarted(&mut restarted, 2);
        assert!(
            a.handle_message(addr(2), next).await,
            "a restart whose clock went backwards was not heard"
        );
        let member = a.membership.get(&NodeId::new("peer")).unwrap();
        assert_eq!(member.state, NodeState::Alive);
        assert_eq!(member.address, addr(2));

        // The old run's datagrams carry the old incarnation: still refused.
        for datagram in recorded {
            assert!(!a.handle_message(addr(66), datagram).await);
        }
        assert_eq!(
            a.membership.get(&NodeId::new("peer")).unwrap().address,
            addr(2)
        );
    }

    #[tokio::test]
    async fn a_restart_with_its_clock_set_back_is_heard_after_its_reap() {
        restart_with_the_clock_set_back(true).await;
    }

    #[tokio::test]
    async fn a_restart_with_its_clock_set_back_is_heard_before_its_reap() {
        restart_with_the_clock_set_back(false).await;
    }

    /// A duplicate, a reordered datagram, or one of a live node's own
    /// datagrams sent again from its address is dropped, and the answer
    /// must not make the healthy node refute.
    #[tokio::test]
    async fn a_duplicated_datagram_from_a_live_node_does_not_raise_its_incarnation() {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tb = net.register(addr(2)).await;
        let mut a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let mut b = MustardNode::new(NodeId::new("b"), addr(2), fast_config(), tb);
        let older = b.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        b.send(addr(1), &older).await;
        let newest = b.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        b.send(addr(1), &newest).await;
        deliver(&mut a).await;
        deliver(&mut b).await;

        for again in [newest, older] {
            assert!(!a.handle_message(addr(2), again).await);
            deliver(&mut b).await;
            assert_eq!(
                b.incarnation, 1,
                "a live node refuted over its own duplicated datagram"
            );
            // Let the next one draw an answer too.
            a.stale_answers.clear();
        }
    }

    /// The old run reached different incarnations at different peers'
    /// view; the restarted node refutes past each in turn.
    #[tokio::test]
    async fn a_restart_recovers_when_peers_hold_different_incarnations() {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tc = net.register(addr(3)).await;
        let tb = net.register(addr(2)).await;
        let mut a = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let mut c = MustardNode::new(NodeId::new("c"), addr(3), fast_config(), tc);
        let at = |incarnation| {
            GossipMessage::new(
                NodeId::new("peer"),
                incarnation,
                GossipPayload::Ping { updates: vec![] },
            )
        };
        assert!(a.handle_message(addr(2), at(3)).await);
        assert!(c.handle_message(addr(2), at(5)).await);
        let mut restarted = MustardNode::new(NodeId::new("peer"), addr(2), fast_config(), tb);
        while restarted.transport.try_recv().is_some() {}

        let mut sequence = 1;
        for peer in [&mut a, &mut c] {
            let first = from_the_restarted(&mut restarted, sequence);
            sequence += 1;
            assert!(!peer.handle_message(addr(2), first).await);
            deliver(&mut restarted).await;
        }
        assert!(restarted.incarnation > 5);
        for peer in [&mut a, &mut c] {
            let next = from_the_restarted(&mut restarted, sequence);
            sequence += 1;
            assert!(
                peer.handle_message(addr(2), next).await,
                "a restart wasn't heard by every peer"
            );
        }
    }

    #[tokio::test]
    async fn a_restart_recovers_at_a_peer_that_learned_its_floor_in_push_pull() {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tj = net.register(addr(3)).await;
        let tb = net.register(addr(2)).await;
        let mut old_hand = MustardNode::new(NodeId::new("a"), addr(1), fast_config(), ta);
        let mut joiner = MustardNode::new(NodeId::new("j"), addr(3), fast_config(), tj);
        let recorded = ping_from("peer");
        hear_then_reap(&mut old_hand, std::slice::from_ref(&recorded)).await;
        let window = old_hand.membership_window();
        old_hand
            .send_membership(addr(3), false, window, MAX_SYNC_DATAGRAMS)
            .await;
        deliver(&mut joiner).await;

        let mut restarted = MustardNode::new(NodeId::new("peer"), addr(2), fast_config(), tb);
        while restarted.transport.try_recv().is_some() {}
        let first = from_the_restarted(&mut restarted, 1);
        assert!(!joiner.handle_message(addr(2), first).await);
        deliver(&mut restarted).await;
        let next = from_the_restarted(&mut restarted, 2);
        assert!(
            joiner.handle_message(addr(2), next).await,
            "a restart wasn't heard by a peer that only had the floor from push-pull"
        );
        assert!(!joiner.handle_message(addr(66), recorded).await);
    }

    #[tokio::test]
    async fn stale_answers_are_rate_limited() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let reflector = net.register(addr(66)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let recorded: Vec<_> = (0..10).map(|_| ping_from("peer")).collect();
        hear_then_reap(&mut node, &recorded).await;

        for datagram in recorded {
            assert!(!node.handle_message(addr(66), datagram).await);
        }
        let mut answers = 0;
        while let Some((_, message)) = reflector.try_recv() {
            assert!(matches!(message.payload, GossipPayload::Stale { .. }));
            answers += 1;
        }
        assert_eq!(answers, 1, "one answer per sender per interval");
    }

    #[tokio::test]
    async fn a_stale_answer_only_raises_our_incarnation_when_it_has_to() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        node.incarnation = 5;
        let stale = |held_incarnation| {
            GossipMessage::new(
                NodeId::new("peer"),
                1,
                GossipPayload::Stale {
                    held_incarnation,
                    held_sequence: u64::MAX,
                    updates: vec![],
                },
            )
        };
        assert!(node.handle_message(addr(2), stale(3)).await);
        assert_eq!(
            node.incarnation, 5,
            "we're already past what the peer holds"
        );
        assert!(node.handle_message(addr(2), stale(5)).await);
        assert_eq!(node.incarnation, 6);

        // A node that has left stays left.
        node.leave().await;
        let left_at = node.incarnation;
        assert!(node.handle_message(addr(2), stale(40)).await);
        assert_eq!(node.incarnation, left_at);
    }

    #[tokio::test]
    async fn a_shared_floor_keeps_its_original_expiry() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let now = Instant::now();
        let freshness = Freshness {
            incarnation: 2,
            sequence: 5,
        };
        node.retain_floor(
            NodeId::new("gone"),
            freshness,
            None,
            now + Duration::from_secs(100),
        );

        let window = node.floor_window(now + Duration::from_secs(40));
        assert_eq!(window.len(), 1);
        assert_eq!((window[0].incarnation, window[0].sequence), (2, 5));
        assert_eq!(
            window[0].expires_in_secs, 60,
            "a floor must travel with its remaining time, not a fresh one"
        );
        // Expired floors are neither sent nor kept.
        assert!(node.floor_window(now + Duration::from_secs(101)).is_empty());
        node.reap_departed(now + Duration::from_secs(101));
        assert!(node.sequence_floors.is_empty());
    }

    #[tokio::test]
    async fn floors_from_a_peer_never_cover_this_node_or_a_live_sender() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        assert!(node.handle_message(addr(2), ping_from("live")).await);
        let floor = |name: &str| SequenceFloor {
            node_id: NodeId::new(name),
            incarnation: MAX_INCARNATION,
            sequence: u64::MAX,
            expires_in_secs: u32::MAX,
        };
        node.merge_floors(
            &NodeId::new("peer"),
            &[floor("n1"), floor("live"), floor("gone")],
            Instant::now(),
        );

        assert_eq!(
            node.sequence_floors.keys().cloned().collect::<Vec<_>>(),
            vec![NodeId::new("gone")]
        );
        // However long the sender says, a floor lasts at most the retention.
        assert!(
            node.sequence_floors[&NodeId::new("gone")].expires
                <= Instant::now() + SEQUENCE_FLOOR_RETENTION
        );
        assert!(node.handle_message(addr(2), ping_from("live")).await);
    }

    #[tokio::test]
    async fn the_floor_table_is_bounded_and_drops_the_soonest_to_expire() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let now = Instant::now();
        for i in 0..=MAX_SEQUENCE_FLOORS as u64 {
            node.retain_floor(
                NodeId::new(format!("gone-{i}")),
                Freshness {
                    incarnation: 1,
                    sequence: i,
                },
                None,
                now + Duration::from_secs(i + 1),
            );
        }
        assert_eq!(node.sequence_floors.len(), MAX_SEQUENCE_FLOORS);
        assert!(!node.sequence_floors.contains_key(&NodeId::new("gone-0")));
        assert!(node.floor_window(now).len() <= MAX_SYNC_FLOORS);
    }

    #[tokio::test]
    async fn a_datagram_in_this_nodes_own_name_is_dropped() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let reflector = net.register(addr(66)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);
        let mut own = ping_from("n1");
        own.extension = Some(DirectoryExtension {
            node_id: NodeId::new("n1"),
            api_address: addr(9117),
            reporting_address: addr(9445),
            leader: None,
            leader_age_ms: 0,
            labels: BTreeMap::from([("zone".to_string(), "recorded".to_string())]),
            disk_pressured: true,
            recovery_epoch: Some(1),
            recovery_id: None,
            jobs: None,
            ingress: true,
            hmac: [0u8; 32],
        });

        for _ in 0..2 {
            assert!(
                !node.handle_message(addr(66), own.clone()).await,
                "a datagram in our own name was applied"
            );
        }
        let me = node.membership.get(&NodeId::new("n1")).unwrap();
        assert_eq!(me.address, addr(1), "our own address moved");
        assert!(
            me.labels.heard().is_none_or(BTreeMap::is_empty),
            "our own labels were rolled back"
        );
        assert!(!node.directory().disk_pressured.contains(&NodeId::new("n1")));
        assert!(reflector.try_recv().is_none(), "we answered our own ping");
    }

    /// Poll `done` every 10 ms for up to 30 seconds: a hang guard, since two
    /// real-time gossip loops on a busy host can take far longer than on a
    /// quiet one (#2955).
    async fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Normal operation across a failure: a node dies, its peer reaps it and
    /// keeps its floor, and the same node restarted (incarnation 1 again,
    /// with a fresh counter) rejoins through its seed.
    #[tokio::test]
    async fn a_restarted_node_rejoins_after_its_reap() {
        let net = InMemoryNetwork::new();
        let mut a = MustardNode::new(
            NodeId::new("a"),
            addr(1),
            fast_config(),
            net.register(addr(1)).await,
        );
        let (roster_tx, roster_rx) = watch::channel(Vec::new());
        let (members_tx, members_rx) = watch::channel(Vec::new());
        a.set_roster_watch(roster_tx);
        a.set_membership_watch(members_tx);
        let start_b = |transport| {
            let mut b = MustardNode::new(NodeId::new("b"), addr(2), fast_config(), transport);
            b.add_seed(NodeId::new("a"), addr(1));
            let shutdown = CancellationToken::new();
            let task_shutdown = shutdown.clone();
            let task = tokio::spawn(async move { b.run(task_shutdown).await });
            (shutdown, task)
        };
        let a_shutdown = CancellationToken::new();
        let a_task = {
            let shutdown = a_shutdown.clone();
            tokio::spawn(async move {
                a.run(shutdown).await;
                a
            })
        };
        let b_alive = |rx: &watch::Receiver<Vec<MembershipSnapshot>>| {
            rx.borrow()
                .iter()
                .any(|m| m.node_id == NodeId::new("b") && m.state == NodeState::Alive)
        };

        let (b_shutdown, b_task) = start_b(net.register(addr(2)).await);
        wait_until("b joins", || b_alive(&members_rx)).await;

        // b crashes: it stops without announcing anything.
        b_task.abort();
        let _ = b_task.await;
        drop(b_shutdown);
        wait_until("a reaps b", || {
            !roster_rx
                .borrow()
                .iter()
                .any(|m| m.node_id == NodeId::new("b"))
        })
        .await;

        let (b_shutdown, b_task) = start_b(net.register(addr(2)).await);
        wait_until("b rejoins", || b_alive(&members_rx)).await;

        b_shutdown.cancel();
        a_shutdown.cancel();
        b_task.await.unwrap();
        a_task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn ping_during_a_relay_wait_is_acknowledged() {
        // C relays A's probe of B, but B is silent. While C would have been
        // waiting for B, D pings C. C must answer D at once: a relay that
        // ignored everyone else for a probe timeout got itself suspected.
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let _tb = net.register(addr(2)).await;
        let tc = net.register(addr(3)).await;
        let td = net.register(addr(4)).await;
        let mut node_c = MustardNode::new(NodeId::new("c"), addr(3), fast_config(), tc);
        node_c.add_seed(NodeId::new("a"), addr(1));
        node_c.add_seed(NodeId::new("b"), addr(2));

        let ping_req = GossipMessage::new(
            NodeId::new("a"),
            1,
            GossipPayload::PingReq {
                target: NodeId::new("b"),
                requester: NodeId::new("a"),
                updates: vec![],
            },
        );
        ta.send(addr(3), &ping_req).await.unwrap();
        td.send(addr(3), &ping_from("d")).await.unwrap();

        let _ = tokio::time::timeout(fast_config().probe_timeout * 3, answer(&mut node_c)).await;

        let mut acked = false;
        while let Some((_, message)) = td.try_recv() {
            acked |= matches!(message.payload, GossipPayload::Ack { .. })
                && message.sender == NodeId::new("c");
        }
        assert!(acked, "C left D's ping unanswered while relaying");
    }

    #[tokio::test(start_paused = true)]
    async fn relayed_ack_arriving_after_the_probe_timeout_is_not_forwarded() {
        let net = InMemoryNetwork::new();
        let ta = net.register(addr(1)).await;
        let tc = net.register(addr(3)).await;
        let mut node_c = MustardNode::new(NodeId::new("c"), addr(3), fast_config(), tc);
        node_c.add_seed(NodeId::new("a"), addr(1));
        node_c.add_seed(NodeId::new("b"), addr(2));
        node_c
            .handle_message(
                addr(1),
                GossipMessage::new(
                    NodeId::new("a"),
                    1,
                    GossipPayload::PingReq {
                        target: NodeId::new("b"),
                        requester: NodeId::new("a"),
                        updates: vec![],
                    },
                ),
            )
            .await;
        tokio::time::sleep(fast_config().probe_timeout * 2).await;
        let late_ack = GossipMessage::new(
            NodeId::new("b"),
            1,
            GossipPayload::Ack {
                updates: vec![],
                relayed_for: None,
            },
        );
        node_c.handle_message(addr(2), late_ack).await;
        assert!(
            ta.try_recv().is_none(),
            "an expired relay must not vouch for the target"
        );
    }

    #[tokio::test]
    async fn send_failure_is_logged_not_silent() {
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(NodeId::new("n1"), addr(1), fast_config(), t1);

        // Nobody is registered at addr(9): the transport refuses the send.
        let ping = node.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        node.send(addr(9), &ping).await;
        node.send(addr(9), &ping).await;
        assert_eq!(node.send_failures.total, 2, "a failed send went uncounted");

        // The log is rate-limited: one line, then quiet within the interval,
        // then a line again that reports what it held back.
        let mut log = SendFailureLog::default();
        let error = MustardError::SendFailed {
            reason: "refused".into(),
        };
        let start = Instant::now();
        assert!(log.record(start, addr(9), &error).is_some());
        assert!(log.record(start, addr(9), &error).is_none());
        let later = log
            .record(start + SEND_FAILURE_LOG_INTERVAL, addr(9), &error)
            .expect("a line after the interval");
        assert!(later.contains("2 failure(s)"), "{later}");
    }

    #[tokio::test]
    async fn probes_from_a_maximally_labelled_node_fit_the_datagram() {
        // 63-byte names and a full label set: the probe must still fit, with
        // its piggyback trimmed to the room the extension leaves.
        let long = |tag: &str| NodeId::new(format!("{}{tag}", "n".repeat(63 - tag.len())));
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(long("self"), addr(1), fast_config(), t1);
        let labels = (0..16)
            .map(|i| (format!("{i:0>16}"), "v".repeat(16)))
            .collect();
        node.set_advertised_endpoints(9117, 9445, labels);
        for i in 0..20 {
            node.dissemination.enqueue(
                MembershipUpdate {
                    node_id: long(&i.to_string()),
                    address: addr(100 + i),
                    state: NodeState::Suspect,
                    incarnation: u64::MAX,
                },
                20,
            );
        }
        let queued = node.dissemination.len();
        let ping_req = node.probe_message(
            GossipPayload::PingReq {
                target: long("t"),
                requester: long("self"),
                updates: vec![],
            },
            None,
        );
        assert!(ping_req.extension.is_some());
        assert!(ping_req.encoded_len() <= super::super::message::MAX_DATAGRAM_BYTES);
        let ping = node.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        assert!(ping.encoded_len() <= super::super::message::MAX_DATAGRAM_BYTES);
        assert!(!ping.payload.updates().is_empty());
        assert!(
            ping.payload.updates().len() < MAX_PIGGYBACK_UPDATES,
            "the byte budget, not the count, must have stopped selection"
        );
        assert_eq!(node.dissemination.len(), queued, "nothing was dropped");
    }

    /// #788: the job summary joins a full label set and 63-byte names
    /// without pushing the extension out of the probe, and the probe still
    /// carries a membership update.
    #[tokio::test]
    async fn probes_from_a_maximally_labelled_node_with_job_capabilities_fit_the_datagram() {
        let long = |tag: &str| NodeId::new(format!("{}{tag}", "n".repeat(63 - tag.len())));
        let net = InMemoryNetwork::new();
        let t1 = net.register(addr(1)).await;
        let mut node = MustardNode::new(long("self"), addr(1), fast_config(), t1);
        let labels = (0..16)
            .map(|i| (format!("{i:0>16}"), "v".repeat(16)))
            .collect();
        node.set_advertised_endpoints(9117, 9445, labels);
        let every = crate::meat::job_capability::JobCapabilities {
            host: true,
            host_limits: true,
            containers: true,
            singleton_images: true,
            singleton_image_limits: true,
            encrypted_env: true,
            network_policy: true,
            mount_isolation: true,
            binaries: true,
        };
        let (_jobs_tx, jobs_rx) = watch::channel(Some(every));
        node.set_job_capabilities_watch(jobs_rx);
        for i in 0..20 {
            node.dissemination.enqueue(
                MembershipUpdate {
                    node_id: long(&i.to_string()),
                    address: addr(100 + i),
                    state: NodeState::Suspect,
                    incarnation: u64::MAX,
                },
                20,
            );
        }
        let ping = node.probe_message(GossipPayload::Ping { updates: vec![] }, None);
        assert_eq!(
            ping.extension.as_ref().and_then(|extension| extension.jobs),
            Some(every)
        );
        assert!(ping.encoded_len() <= super::super::message::MAX_DATAGRAM_BYTES);
        assert!(!ping.payload.updates().is_empty());
    }
}
