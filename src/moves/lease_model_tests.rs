//! Spike F1 as a property test (#2114): a writer lease that holds when Bun
//! doesn't.
//!
//! S12's model ([`super::model_tests`]) proves that a cold move never leaves
//! two nodes running a replica, but it assumes one thing it can't check: a
//! node gossip declares dead really is dead. Failover can't assume that. A
//! home cut off by a partition, or whose Bun crashed, still runs its
//! container, and the leader can't tell it from a powered-off one. This
//! model replaces that assumption with a lease:
//!
//! - **The home node's workload owner** holds a writer lease for the app,
//!   granted through the leader and measured on the home's own boot clock
//!   from when Bun *sent* the renewal. The owner outlives Bun, and stops the
//!   app `stop_budget` before the lease runs out, so it's gone by expiry
//!   even when Bun is dead. The lease lives in memory: a reboot loses it.
//! - **The leader** grants a renewal only after proving it still leads (a
//!   quorum round that starts after the request arrived, as
//!   `council::proof::SharedProof` runs one), and only to the node the
//!   council places the app on, at that epoch. It remembers, on its own
//!   clock, when it last served the home, counting from its own takeover
//!   when it served nobody yet, as Onion's `ConsumerContacts` does.
//! - **Failover** commits a new epoch on the standby only once the home has
//!   been Dead in gossip for `failover_after` and silent for the lease plus
//!   a margin, by the leader's clock.
//!
//! Neither side reads the other's clock. Over three nodes (the home, the
//! standby and a bystander) the model interleaves:
//!
//! - Bun crashes, its container kept running by the workload owner;
//! - partitions into two islands, the council's quorum on at most one, and a
//!   deposed leader cut off on the other that still believes it leads;
//! - zombies: a node cut off with its Bun dead and its container running
//!   (Smoker's `node-kill` without `kill_containers`);
//! - leaders stepping down and slow elections;
//! - power cuts, and a node that powers back on with a fresh boot clock and
//!   starts Bun from its placement checkpoint, sometimes inside a partition,
//!   before it has heard the leader;
//! - messages delayed (some past the whole lease), duplicated and lost;
//! - every node's clock running at its own rate, within `drift_ppm` of true
//!   time, and changing rate from time to time.
//!
//! The invariants, checked after every step:
//!
//! - **I1, one writer:** at no instant do two nodes run the app.
//! - **I2, the owner's promise:** no node runs the app at a time, on its own
//!   clock, at or past the expiry of its lease for that epoch.
//! - **I3, disjoint leases:** when a failover commits, the old home holds no
//!   lease that is still valid by its own clock, counting grants still in
//!   flight to it.
//!
//! - **I4, the window** (#3385, where a run has a `max_loss`): when an
//!   automatic failover commits, the loss its record claims is inside the
//!   app's `max_loss`, and what the old home really wrote after the cut, in
//!   true time, is no more than the record claims.
//!
//! For I4 the standby copies the home's volume as the product's worker does:
//! a cut every half of `max_loss`, counted from when the last was asked for,
//! a send that takes up to `send_max`, a retry of the same cut after a
//! failure. It reports each cut as taken no later than it first asked for it
//! ([`crate::standby::worker::reported_taken_ms`]). The nodes' wall clocks
//! differ by up to `wall_skew` in total, one of them by minutes more in some
//! runs (`fast_clock`), and the leader judges the copy with the product's rule
//! ([`crate::standby::failover::within_window`]).
//!
//! I3 is the lease's own property, and the one whose margin bound is tight:
//! it holds whenever `margin >= lease * 2ρ / (1 - ρ)` for clocks within ρ of
//! true time ([`required_margin_us`]). I2 and I3 together give I1.
//!
//! Then the faults stop, and the app must end running on exactly one node,
//! the council's home, and stay there (liveness).
//!
//! What the model assumes, and doesn't test: a node's boot clock keeps
//! counting while its processes are paused (the freeze tests below show
//! what happens when it doesn't), a stop finishes within `stop_max`, and
//! after the faults stop, messages arrive within `max_delay` and a leader
//! stays elected.
//!
//! The pieces group 4 lifted into product code run here as the product
//! runs them (`super::writer_lease`): the lease's grant and its check
//! ([`product::WriterLease`]), the margin bound
//! ([`product::required_margin`]), the leader's grant decision
//! ([`product::grant_decision`]), its memory of grants per term
//! ([`product::WriterContacts`]) and the failover decision
//! ([`product::should_fail_over`]). A change to any of them that breaks
//! the design fails these tests. The knobs in [`Params`] that switch a
//! piece of the design off exist so the tests can show the model catches
//! each one.

use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::types::Replica;
use super::writer_lease as product;
use crate::meat::NodeId;
use crate::meat::types::AppId;

const NODES: usize = 3;
const MS: u64 = 1_000;
const SECOND: u64 = 1_000_000;
/// Parts per million: a clock rate of `PPM` is true time.
const PPM: u64 = 1_000_000;

/// The home the app starts on, its standby, and the node that leads first.
const HOME: usize = 0;
const STANDBY: usize = 1;
const BYSTANDER: usize = 2;

/// The lease, its margin and the timings around them, all in microseconds.
#[derive(Debug, Clone, Copy)]
struct Params {
    /// How long a grant lets the home run, from when Bun sent the renewal.
    lease_us: u64,
    /// How much longer than the lease the leader waits in silence.
    margin_us: u64,
    /// How often Bun renews while its lease holds.
    renew_every_us: u64,
    /// How long before expiry the owner starts stopping the app.
    stop_budget_us: u64,
    /// The longest a stop takes, in true time.
    stop_max_us: u64,
    /// How long the home must be Dead in gossip before a failover.
    failover_after_us: u64,
    /// How long unreachable before gossip calls a node Dead.
    detect_us: u64,
    /// How long a new standby must be reachable before it holds a cut.
    seed_us: u64,
    /// The most any clock's rate differs from true time.
    drift_ppm: u64,
    /// The longest an ordinary message takes once the faults stop.
    max_delay_us: u64,
    /// The model's step, in true time.
    step_us: u64,
    /// Grants need a leadership proof. Off: a deposed leader still grants.
    confirm_quorum: bool,
    /// The workload owner enforces the lease. Off: only Bun does.
    owner_enforces: bool,
    /// The lease is kept on disk without its boot. Off: a reboot loses it.
    lease_survives_reboot: bool,
    /// A node's clock counts while its processes are frozen.
    clock_counts_while_frozen: bool,
    /// The failover's Raft write takes time, sometimes longer than the
    /// leader waits for it, and a leader can lose its leadership while it
    /// waits. Off: it commits in the step it's decided, as in spike F1.
    slow_commits: bool,
    /// A leader that doesn't learn its write's outcome ends the refusals
    /// anyway (the review of #3263's B, broken). Off: it keeps refusing
    /// until it knows.
    finish_on_unknown: bool,
    /// How long every failover's write takes, for a directed case; `None`
    /// draws it.
    commit_delay_us: Option<u64>,
    /// The app's `max_loss`. `None`: the run models no copies, and a seeded
    /// standby is good for any failover.
    max_loss_us: Option<u64>,
    /// The longest one cut takes to send and record.
    send_max_us: u64,
    /// The most two nodes' wall clocks differ.
    wall_skew_us: u64,
    /// The longest an election takes once the leader is gone, past its
    /// first second.
    election_max_us: u64,
    /// How far past `max_loss` the leader lets a loss go: 0.4.2's slack.
    loss_slack_us: u64,
    /// One node whose wall clock is this far ahead of the others, past
    /// `wall_skew_us`: NTP broken there.
    fast_clock: Option<(usize, u64)>,
}

impl Params {
    /// The parameters this spike recommends, with clocks allowed to run up
    /// to 1% apart from true time (real ones are within 0.05%).
    fn recommended() -> Self {
        Self {
            lease_us: 60 * SECOND,
            margin_us: 20 * SECOND,
            renew_every_us: 10 * SECOND,
            stop_budget_us: 10 * SECOND,
            stop_max_us: 5 * SECOND,
            failover_after_us: 120 * SECOND,
            detect_us: 10 * SECOND,
            seed_us: 20 * SECOND,
            drift_ppm: 10_000,
            max_delay_us: 1_500 * MS,
            step_us: 100 * MS,
            confirm_quorum: true,
            owner_enforces: true,
            lease_survives_reboot: false,
            clock_counts_while_frozen: true,
            slow_commits: true,
            finish_on_unknown: false,
            commit_delay_us: None,
            max_loss_us: None,
            send_max_us: 15 * SECOND,
            wall_skew_us: 3 * SECOND,
            election_max_us: 10 * SECOND,
            loss_slack_us: 0,
            fast_clock: None,
        }
    }
}

/// The least margin that keeps leases disjoint (I3) when every clock runs
/// within `drift_ppm` of true time.
///
/// The home's lease runs out at most `lease / (1 - ρ)` of true time after
/// it sent the renewal; the leader, which served that renewal later, waits
/// at least `(lease + margin) / (1 + ρ)`. The second must not be shorter
/// than the first.
fn required_margin_us(lease_us: u64, drift_ppm: u64) -> u64 {
    let margin = product::required_margin(Duration::from_micros(lease_us), drift_ppm);
    u64::try_from(margin.as_nanos().div_ceil(1_000)).unwrap_or(u64::MAX)
}

/// The workload owner's lease for one app, on one boot of its node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WriterLease {
    boot: u64,
    epoch: u64,
    /// Expiry on this boot's clock.
    expires_us: u64,
}

impl WriterLease {
    /// Apply a grant for a renewal sent at `sent_us` on boot `boot`'s clock.
    /// A grant never shortens a lease, an older epoch's grant never replaces
    /// a newer one, and a grant from another boot means nothing.
    fn grant(
        held: Option<WriterLease>,
        boot: u64,
        epoch: u64,
        sent_us: u64,
        lease_us: u64,
    ) -> Option<WriterLease> {
        // The product's lease lives in memory, so it never sees another
        // boot's: the model drops one before asking.
        let held = held
            .filter(|held| held.boot == boot)
            .map(|held| product::WriterLease {
                epoch: held.epoch,
                expires_ns: held.expires_us * 1_000,
                recovery_epoch: 0,
            });
        let lease = product::WriterLease::grant(
            held,
            epoch,
            sent_us * 1_000,
            Duration::from_micros(lease_us),
        );
        Some(WriterLease {
            boot,
            epoch: lease.epoch,
            expires_us: lease.expires_ns / 1_000,
        })
    }

    /// Whether the app may start or keep running at `now_us`: the owner
    /// stops it `stop_budget_us` early, so it's gone by expiry.
    fn allows(&self, boot: u64, epoch: u64, now_us: u64, stop_budget_us: u64) -> bool {
        let lease = product::WriterLease {
            epoch: self.epoch,
            expires_ns: self.expires_us * 1_000,
            recovery_epoch: 0,
        };
        self.boot == boot
            && lease.allows(epoch, now_us * 1_000, Duration::from_micros(stop_budget_us))
    }
}

/// What the leader knows when it considers failing an app over, all on its
/// own clock.
#[derive(Debug, Clone, Copy)]
struct FailoverView {
    /// How long gossip has called the home Dead, if it does.
    home_dead_for_us: Option<u64>,
    /// How long since this leader last served the home a renewal, or since
    /// it took over if it never has.
    home_silence_us: u64,
    /// The leader has proved its quorum.
    quorum: bool,
    /// The standby holds a complete cut and is reachable.
    standby_ready: bool,
}

/// The leader's failover decision: the product's.
fn should_fail_over(view: &FailoverView, params: &Params) -> bool {
    product::should_fail_over(
        &product::FailoverView {
            home_dead_for: view.home_dead_for_us.map(Duration::from_micros),
            home_silence: Duration::from_micros(view.home_silence_us),
            quorum: view.quorum,
            standby_ready: view.standby_ready,
        },
        &product::FailoverTimings {
            failover_after: Duration::from_micros(params.failover_after_us),
            lease: Duration::from_micros(params.lease_us),
            margin: Duration::from_micros(params.margin_us),
        },
    )
}

/// The one replica the model's app has.
fn replica() -> Replica {
    Replica {
        app: AppId::new("db", "default"),
        ordinal: 0,
    }
}

fn node_id(node: usize) -> NodeId {
    NodeId(format!("n{node}"))
}

/// The product's grant decision, for a renewal from `from` at `epoch`
/// against the placement a leader believes in.
fn grants(view: Placement, from: usize, epoch: u64) -> bool {
    let placed = product::PlacementView {
        home: Some(node_id(view.home)),
        epoch: view.epoch,
        protected: true,
        // Every epoch move in the model is a failover.
        failed_over_at: (view.epoch > 0).then_some(view.epoch),
        latest_move: None,
    };
    product::grant_decision(&placed, &node_id(from), epoch).is_ok()
}

/// A small deterministic random source, seeded by proptest.
struct Rng(u64);

impl Rng {
    /// Spread the seed with splitmix64 first: xorshift needs a non-zero
    /// state, and `seed | 1` would give seeds 2k and 2k + 1 the same run.
    fn seeded(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Self((z ^ (z >> 31)).max(1))
    }

    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Where the council places the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Placement {
    home: usize,
    epoch: u64,
}

/// The app's container on one node.
#[derive(Debug, Clone, Copy)]
struct Container {
    epoch: u64,
    /// True time a stop in progress finishes.
    stopping_until: Option<u64>,
}

struct Node {
    powered: bool,
    boot: u64,
    /// This boot's clock in microseconds times `PPM`, so a rate in parts
    /// per million adds up exactly.
    clock_scaled: u64,
    rate_ppm: u64,
    /// Nodes talk only within an island.
    island: u8,
    /// Every process on the node is paused (a frozen VM).
    frozen: bool,
    bun_alive: bool,
    /// True time Bun comes back after a crash.
    bun_back_at: Option<u64>,
    /// True time the node powers back on, if it will before the faults stop.
    power_on_at: Option<u64>,
    lease: Option<WriterLease>,
    container: Option<Container>,
    /// The placement Bun acts on, lost when Bun dies.
    assignment: Option<Placement>,
    /// The placement Bun last heard, on disk.
    checkpoint: Option<Placement>,
    next_renew_us: u64,
    /// Bun started from its checkpoint and hasn't been granted a lease yet.
    waiting_from_checkpoint: bool,
}

impl Node {
    fn now_us(&self) -> u64 {
        self.clock_scaled / PPM
    }
}

/// A leader, or a deposed one that still believes it leads.
#[derive(Clone)]
struct Leader {
    node: usize,
    /// Its Raft term.
    term: u64,
    /// When it granted the app's lease, on its clock, counting from its
    /// takeover: the product's memory, which a new term starts afresh.
    /// It lives as long as the node's Bun, so a node that leads again
    /// keeps the failovers it was committing.
    contacts: product::WriterContacts,
    /// The failovers it proposed and doesn't know the outcome of: the
    /// product's, keyed by the epoch they failed over from.
    pending: product::PendingFailovers<u64>,
    /// When it first saw each node unreachable, on its clock.
    unreachable_since: std::collections::BTreeMap<usize, u64>,
    /// The placement it believes in (a deposed leader's goes stale).
    view: Placement,
}

#[derive(Clone, Copy)]
enum Message {
    Renew { boot: u64, epoch: u64, sent_us: u64 },
    Grant { boot: u64, epoch: u64, sent_us: u64 },
    Assign(Placement),
}

/// A failover's Raft entry, proposed and not yet committed or lost.
#[derive(Debug, Clone, Copy)]
struct Proposal {
    /// The leader that proposed it, and its term.
    leader: usize,
    term: u64,
    /// The placement it fails over from.
    from: Placement,
    /// True time it was proposed, and when it commits if its leader holds.
    proposed_at: u64,
    commit_at: u64,
    /// The leader stopped waiting for the answer: the outcome is unknown
    /// to it.
    timed_out: bool,
    /// The cut it starts from, and the most its record says it may lose.
    loss: Option<(Cut, u64)>,
}

/// A cut of the home's volume.
#[derive(Debug, Clone, Copy)]
struct Cut {
    /// When it was taken, in true time.
    taken_at: u64,
    /// The same, as recorded: the home's stamp, no later than the standby's
    /// first ask for it nor than the leader's clock, in milliseconds.
    taken_unix_ms: u64,
    /// The home's own stamp, which a retry gets again.
    home_unix_ms: u64,
    /// The standby's Bun restarted after it asked for the cut, and then got
    /// it again: nobody knows any more when it was first asked for.
    first_ask_lost: bool,
}

/// A copy on its way from the home to the standby.
#[derive(Debug, Clone, Copy)]
struct Copying {
    cut: Cut,
    /// True time the standby holds it whole.
    done_at: u64,
}

/// The standby's copy loop, as [`crate::standby::worker`] runs it.
#[derive(Debug, Default)]
struct Copies {
    /// The newest cut the council recorded.
    held: Option<Cut>,
    copying: Option<Copying>,
    /// When the cut now wanted was first asked for, and that cut: a retry
    /// gets it again.
    asked: Option<(u64, Cut)>,
    /// When the last cut recorded had been first asked for.
    last_asked_at: Option<u64>,
    retry_at: u64,
    next_pass_at: u64,
}

/// The model's start on every wall clock, so no time before it is negative.
const WALL_START_US: u64 = 1_000_000 * SECOND;

/// How often the standby's worker and the leader's failover loop run.
const PASS_US: u64 = 2 * SECOND;

/// How long the standby waits after a failed copy: the product's.
const COPY_RETRY_US: u64 = 30 * SECOND;

/// How long the model's leader waits for a failover's write, in true time:
/// the product's `WRITE_WITHIN`.
const WRITE_WITHIN_US: u64 = 5 * SECOND;

struct InFlight {
    deliver_at: u64,
    from: usize,
    to: usize,
    to_boot: u64,
    message: Message,
}

/// What happened, so the tests can show the faults really ran.
#[derive(Debug, Default, Clone, Copy)]
struct Stats {
    failovers: u64,
    grants: u64,
    stale_refusals: u64,
    epoch_refusals: u64,
    /// The owner stopped the app because its lease ran short.
    lease_stops: u64,
    /// ... while Bun was dead.
    zombie_stops: u64,
    /// The owner found the lease already past and killed at once.
    overdue_kills: u64,
    /// A Bun started from its checkpoint believing it's home, and waited
    /// for a lease instead of starting the app.
    checkpoint_waits: u64,
    leader_changes: u64,
    power_cuts: u64,
    /// A failover write the leader stopped waiting for.
    unknown_outcomes: u64,
    /// A failover that committed after its leader stopped leading.
    late_commits: u64,
    /// Renewals refused while a failover committed.
    committing_refusals: u64,
    /// Steps a leader left a failover to a person because it may lose more
    /// than the window.
    withheld: u64,
    /// The largest share of its window a failover really lost, in percent.
    most_lost_percent: u64,
}

struct Simulation {
    rng: Rng,
    params: Params,
    placement: Placement,
    standby: usize,
    seeded: bool,
    seed_progress_us: u64,
    nodes: Vec<Node>,
    leader: Option<Leader>,
    stale: Option<Leader>,
    election_at: Option<u64>,
    in_flight: Vec<InFlight>,
    now: u64,
    faults: bool,
    stats: Stats,
    /// The node running the app and since when, for the liveness check.
    writer: Option<(usize, u64)>,
    /// When a node other than the first home first ran the app.
    standby_serving_at: Option<u64>,
    /// Raft terms so far: each new leader takes the next.
    terms: u64,
    /// Where every node's clock reads zero, as the product's `Instant`.
    epoch: Instant,
    /// The failover entry in flight, if one is.
    proposal: Option<Proposal>,
    /// An invariant broken where no `Result` could carry it (an election).
    violation: Option<String>,
    /// Each node's leader memory, kept while its Bun lives, for when it
    /// leads again.
    memory: Vec<Option<(product::WriterContacts, product::PendingFailovers<u64>)>>,
    copies: Copies,
    /// The copies' own random source, so a run without a window draws the
    /// same faults it always did.
    copy_rng: Rng,
    /// How far each node's wall clock is ahead of the slowest one's.
    wall_ahead_us: Vec<u64>,
    /// When the app last ran at the placement's epoch, in true time: the
    /// model's app writes all the time it runs.
    last_write_at: u64,
}

impl Simulation {
    fn new(seed: u64, params: Params) -> Self {
        let nodes = (0..NODES)
            .map(|index| Node {
                powered: true,
                boot: 0,
                clock_scaled: (index as u64 + 1) * 1_000 * SECOND * PPM,
                rate_ppm: PPM,
                island: 0,
                frozen: false,
                bun_alive: true,
                bun_back_at: None,
                power_on_at: None,
                lease: None,
                container: None,
                assignment: Some(Placement {
                    home: HOME,
                    epoch: 0,
                }),
                checkpoint: Some(Placement {
                    home: HOME,
                    epoch: 0,
                }),
                next_renew_us: 0,
                waiting_from_checkpoint: false,
            })
            .collect();
        let mut simulation = Self {
            rng: Rng::seeded(seed),
            params,
            placement: Placement {
                home: HOME,
                epoch: 0,
            },
            standby: STANDBY,
            seeded: true,
            seed_progress_us: 0,
            nodes,
            leader: None,
            stale: None,
            election_at: None,
            in_flight: Vec::new(),
            now: 0,
            faults: true,
            stats: Stats::default(),
            writer: None,
            standby_serving_at: None,
            terms: 0,
            epoch: Instant::now(),
            proposal: None,
            violation: None,
            memory: (0..NODES).map(|_| None).collect(),
            copies: Copies::default(),
            copy_rng: Rng::seeded(!seed),
            wall_ahead_us: vec![0; NODES],
            last_write_at: 0,
        };
        for node in 0..NODES {
            simulation.wall_ahead_us[node] = simulation.copy_rng.below(params.wall_skew_us + 1);
        }
        if let Some((node, ahead_us)) = params.fast_clock {
            simulation.wall_ahead_us[node] += ahead_us;
        }
        if params.max_loss_us.is_some() {
            simulation.seeded = false;
        }
        for node in 0..NODES {
            simulation.nodes[node].rate_ppm = simulation.draw_rate();
        }
        let leader = simulation.new_leader(BYSTANDER);
        simulation.leader = Some(leader);
        simulation
    }

    fn new_leader(&mut self, node: usize) -> Leader {
        self.terms += 1;
        let (mut contacts, pending) = self.memory[node]
            .take()
            .unwrap_or_else(|| (product::WriterContacts::new(), Default::default()));
        contacts.observe_term(self.terms, self.instant(self.nodes[node].now_us()));
        Leader {
            node,
            term: self.terms,
            contacts,
            pending,
            unreachable_since: std::collections::BTreeMap::new(),
            view: self.placement,
        }
    }

    /// A time on some node's clock, as the product's `Instant`.
    fn instant(&self, clock_us: u64) -> Instant {
        self.epoch + Duration::from_micros(clock_us)
    }

    /// `node`'s wall clock, in milliseconds: kept by NTP, so it's off by a
    /// constant and doesn't drift.
    fn wall_ms(&self, node: usize) -> u64 {
        (WALL_START_US + self.now + self.wall_ahead_us[node]) / MS
    }

    /// A clock rate within the drift bound, at either extreme two times in
    /// three, since the extremes are where the bound bites.
    fn draw_rate(&mut self) -> u64 {
        let drift = self.params.drift_ppm;
        match self.rng.below(3) {
            0 => PPM - drift,
            1 => PPM + drift,
            _ => PPM - drift + self.rng.below(2 * drift + 1),
        }
    }

    /// True on average once every `mean_us` of true time.
    fn every(&mut self, mean_us: u64) -> bool {
        self.rng.below(mean_us / self.params.step_us) == 0
    }

    /// Whether `node`'s Bun can take part in the cluster now.
    fn up(&self, node: usize) -> bool {
        let node = &self.nodes[node];
        node.powered && node.bun_alive && !node.frozen
    }

    fn can_talk(&self, a: usize, b: usize) -> bool {
        self.up(a) && self.up(b) && self.nodes[a].island == self.nodes[b].island
    }

    /// The island holding a quorum of the council (two of three), if any.
    fn quorum_island(&self) -> Option<u8> {
        [0u8, 1].into_iter().find(|island| {
            (0..NODES)
                .filter(|&node| self.up(node) && self.nodes[node].island == *island)
                .count()
                >= 2
        })
    }

    fn delay(&mut self) -> u64 {
        let max = self.params.max_delay_us;
        if !self.faults {
            return self.rng.below(max + 1);
        }
        match self.rng.below(100) {
            0..=89 => self.rng.below(max + 1),
            90..=97 => max + self.rng.below(20 * SECOND),
            // Later than the whole lease.
            _ => 20 * SECOND + self.rng.below(100 * SECOND),
        }
    }

    fn send(&mut self, from: usize, to: usize, message: Message) {
        if !self.can_talk(from, to) {
            return;
        }
        let copies = if self.faults && self.rng.chance(3) {
            2
        } else {
            1
        };
        for _ in 0..copies {
            let delay = self.delay();
            self.in_flight.push(InFlight {
                deliver_at: self.now + delay,
                from,
                to,
                to_boot: self.nodes[to].boot,
                message,
            });
        }
    }

    // ---------------------------------------------------------------- faults

    /// `node`'s Bun is gone, and if it's the standby, all it knew of its
    /// copies with it.
    fn forget_copies(&mut self, node: usize) {
        if node != self.standby {
            return;
        }
        self.copies.copying = None;
        self.copies.last_asked_at = None;
        if let Some((_, cut)) = &mut self.copies.asked {
            cut.first_ask_lost = true;
        }
    }

    fn crash_bun(&mut self, index: usize, back_after_us: u64) {
        let node = &mut self.nodes[index];
        if !node.powered {
            return;
        }
        node.bun_alive = false;
        node.assignment = None;
        node.bun_back_at = Some(self.now + back_after_us);
        self.memory[index] = None;
        self.forget_copies(index);
    }

    fn power_off(&mut self, node: usize, on_after_us: Option<u64>) {
        self.stats.power_cuts += 1;
        self.memory[node] = None;
        self.forget_copies(node);
        let now = self.now;
        let node = &mut self.nodes[node];
        node.powered = false;
        node.bun_alive = false;
        node.frozen = false;
        node.container = None;
        node.assignment = None;
        node.bun_back_at = None;
        node.power_on_at = on_after_us.map(|after| now + after);
    }

    /// Power a node back on: a new boot with its clock near zero, Bun up
    /// after `bun_after_us`, reading its checkpoint before it hears anyone.
    fn power_on(&mut self, node: usize, bun_after_us: u64) {
        let rate = self.draw_rate();
        let offset = self.rng.below(5 * SECOND);
        let keep = self.params.lease_survives_reboot;
        let now = self.now;
        let node = &mut self.nodes[node];
        node.powered = true;
        node.boot += 1;
        node.clock_scaled = offset * PPM;
        node.rate_ppm = rate;
        node.power_on_at = None;
        node.bun_alive = false;
        node.bun_back_at = Some(now + bun_after_us);
        node.lease = match node.lease {
            // On disk without the boot it belongs to: read back as this
            // boot's, against a clock that started again near zero.
            Some(lease) if keep => Some(WriterLease {
                boot: node.boot,
                ..lease
            }),
            _ => None,
        };
    }

    fn inject_faults(&mut self) {
        if self.every(120 * SECOND) {
            let node = self.rng.below(NODES as u64) as usize;
            let back = SECOND + self.rng.below(90 * SECOND);
            self.crash_bun(node, back);
        }
        let partitioned = self.nodes.iter().any(|node| node.island != 0);
        if !partitioned && self.every(90 * SECOND) {
            for node in 0..NODES {
                self.nodes[node].island = self.rng.below(2) as u8;
            }
        }
        // A partition lasts until it heals, two minutes on average: the
        // long ones are the ones that outlast a lease.
        if partitioned && self.every(120 * SECOND) {
            for node in &mut self.nodes {
                node.island = 0;
            }
        }
        if self.every(300 * SECOND) {
            // A zombie: cut off, Bun dead, its container still running.
            let zombie = self.rng.below(NODES as u64) as usize;
            for (index, node) in self.nodes.iter_mut().enumerate() {
                node.island = u8::from(index == zombie);
            }
            let back = 60 * SECOND + self.rng.below(180 * SECOND);
            self.crash_bun(zombie, back);
        }
        if self.every(300 * SECOND) {
            let node = self.rng.below(NODES as u64) as usize;
            if self.nodes[node].powered {
                let on_after =
                    (!self.rng.chance(20)).then(|| 20 * SECOND + self.rng.below(280 * SECOND));
                self.power_off(node, on_after);
            }
        }
        // A leader steps down now and then, and more often while a
        // failover it proposed is in flight, the window the commit's
        // outcome is unknown in.
        let committing = self.proposal.is_some();
        if (self.every(120 * SECOND) || (committing && self.every(10 * SECOND)))
            && let Some(mut leader) = self.leader.take()
        {
            // It steps down: whatever it was committing commits or is lost
            // by Raft's rules, and its node keeps its memory.
            self.end_proposal_of(&mut leader);
            self.memory[leader.node] = Some((leader.contacts, leader.pending));
            self.election_at = Some(self.now + SECOND + self.rng.below(30 * SECOND));
        }
        if self.every(30 * SECOND) {
            let node = self.rng.below(NODES as u64) as usize;
            self.nodes[node].rate_ppm = self.draw_rate();
        }
    }

    /// Stop the faults: every node on, connected and running Bun. Clocks
    /// keep their rates.
    fn heal(&mut self) {
        self.faults = false;
        for node in 0..NODES {
            if !self.nodes[node].powered {
                self.power_on(node, 0);
            }
            let node = &mut self.nodes[node];
            node.island = 0;
            node.frozen = false;
            if !node.bun_alive {
                node.bun_back_at = Some(self.now);
            }
        }
    }

    // ---------------------------------------------------------------- a step

    fn tick(&mut self) -> Result<(), String> {
        if self.faults {
            self.inject_faults();
        }
        self.now += self.params.step_us;
        self.advance_clocks();
        self.finish_stops();
        self.restart();
        self.elect();
        self.deliver();
        self.owners();
        self.buns();
        self.lead()?;
        self.check()
    }

    fn advance_clocks(&mut self) {
        let step = self.params.step_us;
        let counts_frozen = self.params.clock_counts_while_frozen;
        for node in &mut self.nodes {
            if node.powered && (!node.frozen || counts_frozen) {
                node.clock_scaled += step * node.rate_ppm;
            }
        }
    }

    fn finish_stops(&mut self) {
        let now = self.now;
        let step = self.params.step_us;
        for node in &mut self.nodes {
            let Some(container) = node.container.as_mut() else {
                continue;
            };
            let Some(until) = container.stopping_until else {
                continue;
            };
            if node.frozen {
                // Nothing on a frozen node makes progress, a stop included.
                container.stopping_until = Some(until + step);
            } else if until <= now {
                node.container = None;
            }
        }
    }

    fn restart(&mut self) {
        let now = self.now;
        for index in 0..NODES {
            if !self.nodes[index].powered {
                if self.nodes[index].power_on_at.is_some_and(|at| at <= now) {
                    let bun_after = self.rng.below(41 * SECOND);
                    self.power_on(index, bun_after);
                    if self.faults && self.rng.chance(50) {
                        // Boots into a partition, before it hears the leader.
                        self.nodes[index].island = 1;
                    }
                }
                continue;
            }
            let node = &mut self.nodes[index];
            if !node.bun_alive && node.bun_back_at.is_some_and(|at| at <= now) {
                node.bun_alive = true;
                node.bun_back_at = None;
                node.assignment = node.checkpoint;
                node.next_renew_us = node.now_us();
                node.waiting_from_checkpoint =
                    node.checkpoint.is_some_and(|p| p.home == index) && node.container.is_none();
            }
        }
    }

    fn elect(&mut self) {
        let quorum = self.quorum_island();
        let leads = |simulation: &Self, node: usize| {
            simulation.up(node) && Some(simulation.nodes[node].island) == quorum
        };
        let deposed = self
            .leader
            .as_ref()
            .is_some_and(|leader| !leads(self, leader.node));
        if deposed && let Some(mut leader) = self.leader.take() {
            self.end_proposal_of(&mut leader);
            let node = &self.nodes[leader.node];
            if node.powered && node.bun_alive {
                self.memory[leader.node] = Some((leader.contacts.clone(), leader.pending.clone()));
            }
            let node = &self.nodes[leader.node];
            if node.powered && node.bun_alive {
                // Cut off or frozen: it still believes it leads.
                self.stale = Some(Leader {
                    view: self.placement,
                    ..leader
                });
            }
            let election = self.rng.below(self.params.election_max_us);
            self.election_at = Some(self.now + SECOND + election);
        }
        if let Some(stale) = &self.stale {
            let node = &self.nodes[stale.node];
            let rejoined = quorum == Some(node.island) && !node.frozen;
            if !node.powered || !node.bun_alive || rejoined {
                self.stale = None;
            }
        }
        if self.leader.is_none() && self.election_at.is_none_or(|at| at <= self.now) {
            let candidates: Vec<usize> = (0..NODES).filter(|&node| leads(self, node)).collect();
            if candidates.is_empty() {
                self.election_at = Some(self.now + SECOND);
            } else {
                let node = candidates[self.rng.below(candidates.len() as u64) as usize];
                let leader = self.new_leader(node);
                self.leader = Some(leader);
                self.election_at = None;
                self.stats.leader_changes += 1;
                if self.stale.as_ref().is_some_and(|stale| stale.node == node) {
                    self.stale = None;
                }
            }
        }
    }

    fn deliver(&mut self) {
        let now = self.now;
        let (due, later): (Vec<InFlight>, Vec<InFlight>) = std::mem::take(&mut self.in_flight)
            .into_iter()
            .partition(|message| message.deliver_at <= now);
        self.in_flight = later;
        for message in due {
            if !self.can_talk(message.from, message.to)
                || self.nodes[message.to].boot != message.to_boot
            {
                continue;
            }
            match message.message {
                Message::Renew {
                    boot,
                    epoch,
                    sent_us,
                } => self.serve_renewal(message.from, message.to, boot, epoch, sent_us),
                Message::Grant {
                    boot,
                    epoch,
                    sent_us,
                } => {
                    let lease_us = self.params.lease_us;
                    let node = &mut self.nodes[message.to];
                    if node.boot == boot {
                        node.lease = WriterLease::grant(node.lease, boot, epoch, sent_us, lease_us);
                    }
                }
                Message::Assign(placement) => {
                    let node = &mut self.nodes[message.to];
                    if node
                        .assignment
                        .is_none_or(|held| held.epoch <= placement.epoch)
                    {
                        node.assignment = Some(placement);
                        node.checkpoint = Some(placement);
                    }
                }
            }
        }
    }

    fn serve_renewal(&mut self, from: usize, to: usize, boot: u64, epoch: u64, sent_us: u64) {
        let leader_now = self.nodes[to].now_us();
        if self.leader.as_ref().is_some_and(|leader| leader.node == to) {
            // The real leader: its proof succeeds, since it holds a quorum.
            if !grants(self.placement, from, epoch) {
                self.stats.epoch_refusals += 1;
                return;
            }
            let now = self.instant(leader_now);
            let recorded = self
                .leader
                .as_mut()
                .is_some_and(|leader| leader.contacts.record(&replica(), now));
            if !recorded {
                // A failover is committing: the product refuses (and
                // revokes).
                self.stats.committing_refusals += 1;
                return;
            }
        } else if self.stale.as_ref().is_some_and(|stale| stale.node == to) {
            // A deposed leader: its proof fails, unless it skips the proof.
            if self.params.confirm_quorum {
                self.stats.stale_refusals += 1;
                return;
            }
            if self
                .stale
                .as_ref()
                .is_some_and(|stale| !grants(stale.view, from, epoch))
            {
                return;
            }
        } else {
            return;
        }
        self.stats.grants += 1;
        self.send(
            to,
            from,
            Message::Grant {
                boot,
                epoch,
                sent_us,
            },
        );
    }

    /// Each node's workload owner enforces its lease, Bun or no Bun.
    fn owners(&mut self) {
        let params = self.params;
        let now = self.now;
        for index in 0..NODES {
            let stop_after = self.rng.below(params.stop_max_us + 1);
            let node = &mut self.nodes[index];
            if !node.powered || node.frozen || !(params.owner_enforces || node.bun_alive) {
                continue;
            }
            let Some(container) = node.container else {
                continue;
            };
            if container.stopping_until.is_some() {
                continue;
            }
            let local = node.now_us();
            let allowed = node.lease.is_some_and(|lease| {
                lease.allows(node.boot, container.epoch, local, params.stop_budget_us)
            });
            if allowed {
                continue;
            }
            let overdue = node.lease.is_none_or(|lease| {
                lease.boot != node.boot
                    || lease.epoch != container.epoch
                    || local >= lease.expires_us
            });
            self.stats.lease_stops += 1;
            if !node.bun_alive {
                self.stats.zombie_stops += 1;
            }
            if overdue {
                // Already past: no grace, SIGKILL. Even that takes a
                // moment, so the app still runs to the end of this step.
                self.stats.overdue_kills += 1;
                if let Some(container) = node.container.as_mut() {
                    container.stopping_until = Some(now);
                }
            } else if let Some(container) = node.container.as_mut() {
                container.stopping_until = Some(now + stop_after);
            }
        }
    }

    fn buns(&mut self) {
        let params = self.params;
        for index in 0..NODES {
            if !self.up(index) {
                continue;
            }
            let stop_after = self.rng.below(params.stop_max_us + 1);
            let now = self.now;
            let node = &mut self.nodes[index];
            let local = node.now_us();
            let Some(assignment) = node.assignment else {
                continue;
            };
            // Placed elsewhere, or at a newer epoch: stop.
            if let Some(container) = node.container.as_mut()
                && container.stopping_until.is_none()
                && (assignment.home != index || assignment.epoch > container.epoch)
            {
                container.stopping_until = Some(now + stop_after);
            }
            if assignment.home != index {
                node.waiting_from_checkpoint = false;
                continue;
            }
            let leased = node.lease.is_some_and(|lease| {
                lease.allows(node.boot, assignment.epoch, local, params.stop_budget_us)
            });
            if node.container.is_none() {
                if leased {
                    node.container = Some(Container {
                        epoch: assignment.epoch,
                        stopping_until: None,
                    });
                    node.waiting_from_checkpoint = false;
                } else if node.waiting_from_checkpoint {
                    self.stats.checkpoint_waits += 1;
                    node.waiting_from_checkpoint = false;
                }
            }
            let node = &mut self.nodes[index];
            if local >= node.next_renew_us {
                node.next_renew_us = local
                    + if leased {
                        params.renew_every_us
                    } else {
                        SECOND
                    };
                let message = Message::Renew {
                    boot: node.boot,
                    epoch: assignment.epoch,
                    sent_us: local,
                };
                let leader = [
                    self.leader.as_ref().map(|leader| leader.node),
                    self.stale.as_ref().map(|stale| stale.node),
                ]
                .into_iter()
                .flatten()
                .find(|&leader| self.can_talk(index, leader));
                if let Some(leader) = leader {
                    self.send(index, leader, message);
                }
            }
        }
    }

    /// Take a cut of the home's volume now, for the standby's first ask for
    /// it. Its time is what the standby will report.
    fn cut(&self) -> Cut {
        let stamp = self.wall_ms(self.placement.home);
        let asked = self.wall_ms(self.standby);
        Cut {
            taken_at: self.now,
            taken_unix_ms: crate::standby::worker::reported_taken_ms(stamp, Some(asked)),
            home_unix_ms: stamp,
            first_ask_lost: false,
        }
    }

    /// The standby's copy loop, once a pass: record a copy that arrived,
    /// then start the one that's due.
    fn copy(&mut self, leader: usize) {
        let Some(max_loss_us) = self.params.max_loss_us else {
            return;
        };
        // The council refuses a failover that names an older cut than the
        // newest it recorded, so none is recorded while one commits.
        if !self.seeded || self.proposal.is_some() {
            return;
        }
        let home = self.placement.home;
        let reachable = self.can_talk(self.standby, home);
        if let Some(copying) = self.copies.copying
            && copying.done_at > self.now
            && !reachable
        {
            self.copies.copying = None;
            self.copies.retry_at = self.now + COPY_RETRY_US;
        }
        if self.now < self.copies.next_pass_at || !self.can_talk(self.standby, leader) {
            return;
        }
        self.copies.next_pass_at = self.now + PASS_US;
        if let Some(copying) = self
            .copies
            .copying
            .filter(|copying| copying.done_at <= self.now)
        {
            let recorded_ms = self.wall_ms(leader);
            self.copies.held = Some(Cut {
                taken_unix_ms: copying.cut.taken_unix_ms.min(recorded_ms),
                ..copying.cut
            });
            self.copies.last_asked_at = self.copies.asked.take().map(|(at, _)| at);
            self.copies.copying = None;
        }
        let due = self
            .copies
            .last_asked_at
            .is_none_or(|at| self.now - at >= max_loss_us / 2);
        if self.copies.copying.is_none() && due && reachable && self.now >= self.copies.retry_at {
            let fresh = self.cut();
            // The home hands a cut out again while it's within an interval,
            // then takes another.
            let (at, cut) = self
                .copies
                .asked
                .filter(|(_, cut)| self.now - cut.taken_at <= max_loss_us / 2)
                .map_or((self.now, fresh), |(at, mut cut)| {
                    if !cut.first_ask_lost {
                        return (at, cut);
                    }
                    let asked = self.wall_ms(self.standby);
                    cut.taken_unix_ms =
                        crate::standby::worker::reported_taken_ms(cut.home_unix_ms, Some(asked));
                    (self.now, cut)
                });
            self.copies.asked = Some((at, cut));
            let send = self.copy_rng.below(self.params.send_max_us + 1);
            self.copies.copying = Some(Copying {
                cut,
                done_at: self.now + send,
            });
        }
    }

    /// The most a failover now may lose, by the product's sum, and whether
    /// its rule lets the leader do it: `None` without a window to judge.
    fn judge_loss(&self, leader: usize, silence: Duration) -> Option<(Cut, u64, bool)> {
        use crate::standby::failover::{loss_bound_ms, within_window};
        let max_loss_ms = (self.params.max_loss_us? + self.params.loss_slack_us) / MS;
        let cut = self.copies.held?;
        let silence_ms = u64::try_from(silence.as_millis()).unwrap_or(u64::MAX);
        let heard = self.wall_ms(leader).saturating_sub(silence_ms);
        Some((
            cut,
            loss_bound_ms(cut.taken_unix_ms, heard),
            within_window(cut.taken_unix_ms, heard, max_loss_ms),
        ))
    }

    fn lead(&mut self) -> Result<(), String> {
        let Some(mut leader) = self.leader.take() else {
            return Ok(());
        };
        let leader_now = self.nodes[leader.node].now_us();
        for node in 0..NODES {
            if self.can_talk(leader.node, node) {
                leader.unreachable_since.remove(&node);
            } else {
                leader.unreachable_since.entry(node).or_insert(leader_now);
            }
        }
        if self.every(SECOND) {
            for node in 0..NODES {
                self.send(leader.node, node, Message::Assign(self.placement));
            }
        }
        if !self.seeded {
            if self.can_talk(leader.node, self.standby) {
                self.seed_progress_us += self.params.step_us;
                self.seeded = self.seed_progress_us >= self.params.seed_us;
                if self.seeded {
                    // The first copy, of a cut taken as the seeding began.
                    let mut cut = self.cut();
                    cut.taken_at -= self.seed_progress_us;
                    cut.taken_unix_ms -= self.seed_progress_us / MS;
                    self.copies = Copies {
                        held: Some(cut),
                        last_asked_at: Some(cut.taken_at),
                        ..Copies::default()
                    };
                }
            } else {
                self.seed_progress_us = 0;
            }
        }
        self.copy(leader.node);
        let home = self.placement.home;
        if home != leader.node {
            let dead_for = leader
                .unreachable_since
                .get(&home)
                .map(|since| leader_now - since)
                .and_then(|unreachable| unreachable.checked_sub(self.params.detect_us));
            let silence = leader
                .contacts
                .silence(&replica(), self.instant(leader_now));
            let view = FailoverView {
                home_dead_for_us: dead_for,
                home_silence_us: u64::try_from(silence.as_micros()).unwrap_or(u64::MAX),
                quorum: true,
                standby_ready: self.seeded && self.can_talk(leader.node, self.standby),
            };
            let loss = self.judge_loss(leader.node, silence);
            let fits = loss.is_none_or(|(_, _, fits)| fits);
            if !fits && should_fail_over(&view, &self.params) {
                self.stats.withheld += 1;
            }
            if fits
                && self.proposal.is_none()
                && !leader.pending.is_pending(&replica())
                && should_fail_over(&view, &self.params)
            {
                // The product's order: the silence check and the refusals
                // start together; the write goes out; the refusals end only
                // once the outcome is known.
                let now = self.instant(leader_now);
                let bound = Duration::from_micros(self.params.lease_us + self.params.margin_us);
                if !leader.contacts.try_begin_failover(&replica(), now, bound) {
                    return Err("the product refused a failover the model decided".into());
                }
                let delay = if let Some(delay) = self.params.commit_delay_us {
                    delay
                } else if !self.params.slow_commits {
                    0
                } else {
                    match self.rng.below(100) {
                        0..=69 => self.rng.below(2 * SECOND),
                        // Longer than the leader waits: the outcome is unknown.
                        _ => WRITE_WITHIN_US + self.rng.below(20 * SECOND),
                    }
                };
                self.proposal = Some(Proposal {
                    leader: leader.node,
                    term: leader.term,
                    from: self.placement,
                    proposed_at: self.now,
                    commit_at: self.now + delay,
                    timed_out: false,
                    loss: loss.map(|(cut, bound_ms, _)| (cut, bound_ms)),
                });
            }
        }
        self.drive_proposal(&mut leader)?;
        leader.view = self.placement;
        self.leader = Some(leader);
        Ok(())
    }

    /// Learn what the leader can of its failovers, and take the one in
    /// flight a step further: it commits when its time comes, and the
    /// leader stops waiting for the answer after [`WRITE_WITHIN_US`].
    fn drive_proposal(&mut self, leader: &mut Leader) -> Result<(), String> {
        let leader_now = self.instant(self.nodes[leader.node].now_us());
        let epoch_now = self.placement.epoch;
        // The model's leader holds a quorum, so its proof holds.
        let _ = leader.pending.resolve(
            &mut leader.contacts,
            leader.term,
            |from| epoch_now > *from,
            leader_now,
        );
        let Some(mut proposal) = self
            .proposal
            .filter(|proposal| proposal.leader == leader.node && proposal.term == leader.term)
        else {
            return Ok(());
        };
        if self.now >= proposal.commit_at {
            self.proposal = None;
            self.commit(proposal)?;
            if !proposal.timed_out {
                leader.pending.settle(
                    &mut leader.contacts,
                    &replica(),
                    proposal.from.epoch,
                    leader.term,
                    product::FailoverOutcome::Applied,
                    leader_now,
                );
            }
            return Ok(());
        }
        if !proposal.timed_out && self.now >= proposal.proposed_at + WRITE_WITHIN_US {
            proposal.timed_out = true;
            self.proposal = Some(proposal);
            self.stats.unknown_outcomes += 1;
            if self.params.finish_on_unknown {
                leader.contacts.finish_failover(&replica(), leader_now);
            } else {
                leader.pending.settle(
                    &mut leader.contacts,
                    &replica(),
                    proposal.from.epoch,
                    leader.term,
                    product::FailoverOutcome::Unknown,
                    leader_now,
                );
            }
        }
        Ok(())
    }

    /// `leader` stops leading with a failover in flight: by Raft's rules the
    /// entry commits (it reached a quorum, and the next leader's first entry
    /// commits it) or is lost. Either way the leader never heard.
    fn end_proposal_of(&mut self, leader: &mut Leader) {
        let Some(proposal) = self
            .proposal
            .filter(|proposal| proposal.leader == leader.node && proposal.term == leader.term)
        else {
            return;
        };
        self.proposal = None;
        if !proposal.timed_out {
            let now = self.instant(self.nodes[leader.node].now_us());
            if self.params.finish_on_unknown {
                leader.contacts.finish_failover(&replica(), now);
            } else {
                leader.pending.settle(
                    &mut leader.contacts,
                    &replica(),
                    proposal.from.epoch,
                    leader.term,
                    product::FailoverOutcome::Unknown,
                    now,
                );
            }
        }
        if self.rng.chance(50) {
            self.stats.late_commits += 1;
            if let Err(violation) = self.commit(proposal) {
                self.violation.get_or_insert(violation);
            }
        }
    }

    /// The failover entry commits: the standby is the home at the next
    /// epoch, once I3 holds.
    fn commit(&mut self, proposal: Proposal) -> Result<(), String> {
        if self.placement != proposal.from {
            return Err("a failover committed against a placement that had changed".into());
        }
        self.check_old_lease_expired()?;
        self.check_loss(&proposal)?;
        self.copies = Copies::default();
        let home = self.placement.home;
        self.placement = Placement {
            home: self.standby,
            epoch: self.placement.epoch + 1,
        };
        self.standby = home;
        self.seeded = false;
        self.seed_progress_us = 0;
        self.stats.failovers += 1;
        for node in 0..NODES {
            self.send(proposal.leader, node, Message::Assign(self.placement));
        }
        Ok(())
    }

    /// I3: when a failover commits, the old home's lease has run out by its
    /// own clock, and so has every grant still on its way to it.
    fn check_old_lease_expired(&self) -> Result<(), String> {
        let home = self.placement.home;
        let epoch = self.placement.epoch;
        let node = &self.nodes[home];
        if !node.powered {
            return Ok(());
        }
        let local = node.now_us();
        let lease_us = self.params.lease_us;
        let held = node
            .lease
            .filter(|lease| lease.boot == node.boot && lease.epoch == epoch)
            .map(|lease| lease.expires_us);
        let in_flight = self
            .in_flight
            .iter()
            .filter(|message| message.to == home && message.to_boot == node.boot)
            .filter_map(|message| match message.message {
                Message::Grant {
                    boot,
                    epoch: granted,
                    sent_us,
                } if boot == node.boot && granted == epoch => Some(sent_us + lease_us),
                _ => None,
            })
            .max();
        if let Some(expires) = held.max(in_flight)
            && expires > local
        {
            return Err(format!(
                "I3: failover from n{home} at epoch {epoch} committed at {} µs while its lease \
                 runs {} µs more by its own clock",
                self.now,
                expires - local
            ));
        }
        Ok(())
    }

    /// I4: the record's loss is inside the window, and the real one inside
    /// the record's.
    fn check_loss(&mut self, proposal: &Proposal) -> Result<(), String> {
        let (Some(max_loss_us), Some((cut, bound_ms))) = (self.params.max_loss_us, proposal.loss)
        else {
            return Ok(());
        };
        let lost_us = self.last_write_at.saturating_sub(cut.taken_at);
        self.stats.most_lost_percent = self
            .stats
            .most_lost_percent
            .max(lost_us * 100 / max_loss_us);
        if bound_ms * MS > max_loss_us {
            return Err(format!(
                "I4: an automatic failover may lose {bound_ms} ms, past its max_loss of {} ms \
                 (it lost {} ms)",
                max_loss_us / MS,
                lost_us / MS
            ));
        }
        // A Bun that forgot its first ask can't correct a fast clock for a
        // cut it gets again, which is at most an interval old.
        let unknown_us = if cut.first_ask_lost && self.params.fast_clock.is_some() {
            max_loss_us / 2
        } else {
            0
        };
        if lost_us > bound_ms * MS + unknown_us {
            return Err(format!(
                "I4: a failover lost {} ms, more than the {bound_ms} ms its record says",
                lost_us / MS
            ));
        }
        Ok(())
    }

    /// I1 and I2, after every step.
    fn check(&mut self) -> Result<(), String> {
        if let Some(violation) = self.violation.take() {
            return Err(violation);
        }
        let writers: Vec<usize> = (0..NODES)
            .filter(|&index| {
                let node = &self.nodes[index];
                node.powered && !node.frozen && node.container.is_some()
            })
            .collect();
        if writers.len() > 1 {
            return Err(format!(
                "I1: nodes {writers:?} both run the app at {} µs (placement {:?})",
                self.now, self.placement
            ));
        }
        for &index in &writers {
            let node = &self.nodes[index];
            let Some(container) = node.container else {
                continue;
            };
            if index == self.placement.home && container.epoch == self.placement.epoch {
                self.last_write_at = self.now;
            }
            let local = node.now_us();
            let valid = node.lease.is_some_and(|lease| {
                lease.boot == node.boot
                    && lease.epoch == container.epoch
                    && local < lease.expires_us
            });
            if !valid {
                return Err(format!(
                    "I2: n{index} runs the app at epoch {} at {local} µs on its clock past its \
                     lease {:?}",
                    container.epoch, node.lease
                ));
            }
        }
        let writer = writers.first().copied();
        if writer != self.writer.map(|(node, _)| node) {
            self.writer = writer.map(|node| (node, self.now));
            if writer.is_some_and(|node| node != HOME) {
                self.standby_serving_at.get_or_insert(self.now);
            }
        }
        Ok(())
    }

    /// Liveness, once the faults have stopped: exactly one node runs the
    /// app, the council's home, and has for at least `steady_us`.
    fn settled(&self, steady_us: u64) -> Result<(), String> {
        let Some((node, since)) = self.writer else {
            return Err(format!(
                "nobody runs the app after healing (placement {:?})",
                self.placement
            ));
        };
        if node != self.placement.home {
            return Err(format!(
                "n{node} runs the app but the council places it on {:?}",
                self.placement
            ));
        }
        let container = self.nodes[node].container.ok_or("no container")?;
        if container.epoch != self.placement.epoch || container.stopping_until.is_some() {
            return Err(format!(
                "n{node}'s app isn't the placement's: {container:?}"
            ));
        }
        if self.now - since < steady_us {
            return Err(format!(
                "n{node} has run the app for only {} µs",
                self.now - since
            ));
        }
        Ok(())
    }

    fn run_for(&mut self, duration_us: u64) -> Result<(), String> {
        let until = self.now + duration_us;
        while self.now < until {
            self.tick()?;
        }
        Ok(())
    }
}

/// Faults for `fault_us`, then heal and check liveness.
fn run(seed: u64, params: Params, fault_us: u64) -> Result<Stats, String> {
    let mut simulation = Simulation::new(seed, params);
    simulation.run_for(fault_us)?;
    simulation.heal();
    simulation.run_for(90 * SECOND)?;
    simulation.settled(30 * SECOND)?;
    Ok(simulation.stats)
}

/// The recommended parameters with the clock drift and the failover delay
/// chosen by the test. A `failover_after` of zero leaves the lease as the
/// only thing between a cut-off home and a failover.
fn params_with(drift_ppm: u64, failover_after_us: u64) -> Params {
    Params {
        drift_ppm,
        failover_after_us,
        detect_us: failover_after_us.min(10 * SECOND),
        ..Params::recommended()
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// The recommended lease and margin, with clocks up to 10% apart from
    /// true time (ten times the bound we recommend, a hundred times what a
    /// crystal and NTP allow).
    #[test]
    fn one_writer_with_the_recommended_lease(
        seed in any::<u64>(),
        drift in prop::sample::select(vec![0u64, 10_000, 100_000]),
        failover_after in prop::sample::select(vec![0u64, 10 * SECOND, 120 * SECOND]),
        fault_us in (200 * SECOND)..=(900 * SECOND),
    ) {
        let outcome = run(seed, params_with(drift, failover_after), fault_us);
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }

    /// Any lease holds with the margin [`required_margin_us`] gives it, plus
    /// two steps for the model's own rounding: the bound is enough.
    #[test]
    fn one_writer_with_any_lease_and_the_required_margin(
        seed in any::<u64>(),
        lease_s in 10u64..=120,
        drift in 0u64..=200_000,
        fault_us in (200 * SECOND)..=(600 * SECOND),
    ) {
        let lease_us = lease_s * SECOND;
        let step_us = 100 * MS;
        let params = Params {
            lease_us,
            margin_us: required_margin_us(lease_us, drift) + 2 * step_us,
            renew_every_us: lease_us / 6,
            stop_budget_us: lease_us / 6,
            stop_max_us: lease_us / 12,
            failover_after_us: 0,
            detect_us: 0,
            drift_ppm: drift,
            ..Params::recommended()
        };
        let outcome = run(seed, params, fault_us);
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }
}

/// The lease as it ships, an app with this window, and clocks as NTP keeps
/// them: 500 parts per million is the most it lets a clock run off, and two
/// nodes' wall clocks are within three seconds.
fn windowed(max_loss_us: u64) -> Params {
    Params {
        max_loss_us: Some(max_loss_us),
        drift_ppm: 500,
        ..Params::recommended()
    }
}

/// [`run`], for an app with a window. A failover left to a person doesn't
/// end the run with nobody serving: [`Simulation::heal`] powers every node
/// back on, the home included.
fn run_windowed(seed: u64, params: Params, fault_us: u64) -> Result<Stats, String> {
    run_led(seed, params, fault_us, false)
}

/// [`run_windowed`], with the home leading at first when `home_leads`.
fn run_led(seed: u64, params: Params, fault_us: u64, home_leads: bool) -> Result<Stats, String> {
    let mut simulation = Simulation::new(seed, params);
    simulation.faults = false;
    if home_leads {
        let leader = simulation.new_leader(HOME);
        simulation.leader = Some(leader);
    }
    // The standby's first copies, before anything fails.
    simulation.run_for(60 * SECOND)?;
    simulation.faults = true;
    simulation.run_for(fault_us)?;
    simulation.heal();
    simulation.run_for(90 * SECOND)?;
    simulation.settled(30 * SECOND)?;
    Ok(simulation.stats)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// #3385: whatever fails, and whenever, an automatic failover loses no
    /// more than its record says, and its record never says more than the
    /// app's `max_loss`.
    #[test]
    fn no_automatic_failover_loses_more_than_the_window(
        seed in any::<u64>(),
        max_loss_s in 180u64..=600,
        send_max_s in 1u64..=90,
        failover_after in prop::sample::select(vec![0u64, 10 * SECOND, 120 * SECOND]),
        fault_us in (200 * SECOND)..=(900 * SECOND),
    ) {
        let params = Params {
            send_max_us: send_max_s * SECOND,
            failover_after_us: failover_after,
            detect_us: failover_after.min(10 * SECOND),
            ..windowed(max_loss_s * SECOND)
        };
        let outcome = run_windowed(seed, params, fault_us);
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }

    /// #3385: at the shortest window an app may state, a home that dies on a
    /// healthy cluster fails over by itself whenever it dies, whether or not
    /// it was the leader too.
    #[test]
    fn a_healthy_standby_always_fails_over_at_the_shortest_window(
        seed in any::<u64>(),
        home_leads in any::<bool>(),
        dies_after_us in (60 * SECOND)..=(500 * SECOND),
    ) {
        let outcome = dies_healthy(seed, home_leads, dies_after_us);
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }
}

/// A quiet cluster whose home loses power for good after `dies_after_us`,
/// with the shortest window and sends of up to the time it allows for one.
fn dies_healthy(seed: u64, home_leads: bool, dies_after_us: u64) -> Result<Stats, String> {
    use crate::standby::spec::{COPY_SEND, LEADER_TAKEOVER, MIN_MAX_LOSS};
    let micros = |duration: Duration| u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
    let params = Params {
        send_max_us: micros(COPY_SEND),
        election_max_us: micros(LEADER_TAKEOVER) - 2 * SECOND,
        ..windowed(micros(MIN_MAX_LOSS))
    };
    let mut simulation = Simulation::new(seed, params);
    simulation.faults = false;
    if home_leads {
        let leader = simulation.new_leader(HOME);
        simulation.leader = Some(leader);
    }
    simulation.run_for(dies_after_us)?;
    simulation.power_off(HOME, None);
    // Plus the takeover, and a write that takes its longest to commit.
    let slowest_write = WRITE_WITHIN_US + 20 * SECOND;
    simulation.run_for(failover_bound_us(&params) + micros(LEADER_TAKEOVER) + slowest_write)?;
    if simulation.placement.home != STANDBY {
        return Err(format!(
            "left to a person: {:?} at {} µs, {:?}",
            simulation.copies, simulation.now, simulation.stats
        ));
    }
    Ok(simulation.stats)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Review of #3385: one node's wall clock minutes ahead, whichever node
    /// it is and whether or not the home leads, never lets a failover lose
    /// more than its record says, or its record say more than `max_loss`.
    /// Only a standby whose Bun restarted in the middle of a copy can be out,
    /// and by no more than an interval ([`Simulation::check_loss`]).
    #[test]
    fn one_clock_minutes_ahead_never_hides_a_loss(
        seed in any::<u64>(),
        fast in 0usize..NODES,
        ahead_s in 60u64..=1200,
        home_leads in any::<bool>(),
        max_loss_s in 180u64..=600,
        send_max_s in 1u64..=200,
        failover_after in prop::sample::select(vec![0u64, 120 * SECOND]),
    ) {
        let params = Params {
            send_max_us: send_max_s * SECOND,
            failover_after_us: failover_after,
            detect_us: failover_after.min(10 * SECOND),
            fast_clock: Some((fast, ahead_s * SECOND)),
            ..windowed(max_loss_s * SECOND)
        };
        let outcome = run_led(seed, params, 600 * SECOND, home_leads);
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }
}

/// Review of #3385: the home leads, its clock is ten minutes ahead, its
/// copies have failed for nine minutes and then it dies. Both stamps of its
/// last cut came from that one clock, so nothing but the standby's own first
/// ask says how old the copy is. The app must wait for a person.
#[test]
fn a_leading_home_with_a_fast_clock_cant_pass_off_an_old_copy_as_fresh() {
    let params = Params {
        fast_clock: Some((HOME, 600 * SECOND)),
        ..windowed(300 * SECOND)
    };
    let mut simulation = Simulation::new(7, params);
    simulation.faults = false;
    let leader = simulation.new_leader(HOME);
    simulation.leader = Some(leader);
    simulation.run_for(60 * SECOND).unwrap();
    assert!(simulation.copies.held.is_some());
    simulation.copies.copying = None;
    simulation.copies.retry_at = u64::MAX;
    simulation.run_for(540 * SECOND).unwrap();
    simulation.power_off(HOME, None);
    simulation.run_for(300 * SECOND).unwrap();
    assert_eq!(simulation.placement.home, HOME);
    assert!(simulation.stats.withheld > 0);
}

/// The window's test isn't vacuous: over these runs, failovers happen, some
/// are left to a person, and some use most of their window.
#[test]
fn the_window_is_reached_and_held() {
    let mut total = Stats::default();
    for seed in 0..600 {
        let params = Params {
            failover_after_us: 0,
            detect_us: 0,
            ..windowed(300 * SECOND)
        };
        let stats = run_windowed(seed, params, 600 * SECOND).unwrap();
        total.failovers += stats.failovers;
        total.withheld += stats.withheld;
        total.most_lost_percent = total.most_lost_percent.max(stats.most_lost_percent);
    }
    assert!(total.failovers >= 25, "{total:?}");
    assert!(total.withheld >= 100, "{total:?}");
    assert!(total.most_lost_percent >= 75, "{total:?}");
}

/// The model catches the rule 0.4.2 had, which let a copy be a minute older
/// than the window, and let the lease's last minute come on top.
#[test]
fn a_minute_of_slack_loses_more_than_the_window() {
    let params = Params {
        loss_slack_us: 60 * SECOND,
        failover_after_us: 0,
        detect_us: 0,
        ..windowed(180 * SECOND)
    };
    let broken = (0..200)
        .filter_map(|seed| run_windowed(seed, params, 600 * SECOND).err())
        .find(|violation| violation.starts_with("I4"));
    assert!(broken.is_some(), "no run broke I4");
}

// ------------------------------------------------------------ directed cases

/// A quiet cluster keeps its app on its home and never fails over.
#[test]
fn a_quiet_cluster_keeps_the_app_on_its_home() {
    let mut simulation = Simulation::new(3, Params::recommended());
    simulation.heal();
    simulation.run_for(600 * SECOND).unwrap();
    simulation.settled(500 * SECOND).unwrap();
    assert_eq!(simulation.placement.home, HOME);
    assert_eq!(simulation.stats.failovers, 0);
}

/// The time from losing the home to the standby serving, at most, in true
/// time: gossip's detection plus the longer of `failover_after` and the
/// lease wait, both on a leader clock that may run slow, plus a few seconds
/// of messages, a lease grant and a start.
fn failover_bound_us(params: &Params) -> u64 {
    let wait = params
        .failover_after_us
        .max(params.lease_us + params.margin_us)
        .max(params.detect_us + params.failover_after_us);
    wait * PPM / (PPM - params.drift_ppm) + params.detect_us + 10 * SECOND
}

/// The exit test's shape: the home loses power for good, the standby serves
/// within the bound, and when the old home comes back it never runs the app
/// and becomes the standby, so the app can fail back.
#[test]
fn a_powered_off_home_fails_over_and_comes_back_as_the_standby() {
    let params = Params::recommended();
    let mut simulation = Simulation::new(5, params);
    simulation.faults = false;
    simulation.run_for(60 * SECOND).unwrap();
    simulation.settled(30 * SECOND).unwrap();

    let cut_at = simulation.now;
    simulation.power_off(HOME, None);
    simulation.run_for(failover_bound_us(&params)).unwrap();
    let serving = simulation
        .standby_serving_at
        .expect("the standby never served");
    let downtime = serving - cut_at;
    assert!(downtime <= failover_bound_us(&params), "{downtime} µs");
    assert!(
        downtime >= params.failover_after_us * PPM / (PPM + params.drift_ppm),
        "failed over before failover_after: {downtime} µs"
    );
    assert_eq!(simulation.placement.home, STANDBY);

    // The old home comes back, hears it isn't home, and seeds as standby.
    simulation.power_on(HOME, 0);
    simulation.run_for(60 * SECOND).unwrap();
    assert!(simulation.nodes[HOME].container.is_none());
    assert_eq!(simulation.standby, HOME);
    assert!(simulation.seeded);

    // And the app fails back when the new home dies.
    simulation.power_off(STANDBY, None);
    simulation.run_for(failover_bound_us(&params)).unwrap();
    assert_eq!(simulation.placement.home, HOME);
    assert_eq!(simulation.writer.map(|(node, _)| node), Some(HOME));
    assert_eq!(simulation.stats.failovers, 2);
}

/// The zombie: the home is cut off with its Bun dead and its container
/// running. Its owner stops the app by its own lease, and the standby
/// starts only after that.
#[test]
fn a_zombie_home_stops_itself_before_the_standby_starts() {
    let params = params_with(10_000, 0);
    let mut simulation = Simulation::new(7, params);
    simulation.faults = false;
    simulation.run_for(60 * SECOND).unwrap();
    simulation.settled(30 * SECOND).unwrap();

    simulation.nodes[HOME].island = 1;
    simulation.crash_bun(HOME, 3_600 * SECOND);
    let mut stopped_at = None;
    for _ in 0..(300 * SECOND / params.step_us) {
        simulation.tick().unwrap();
        if stopped_at.is_none() && simulation.nodes[HOME].container.is_none() {
            stopped_at = Some(simulation.now);
        }
    }
    let stopped_at = stopped_at.expect("the zombie kept running");
    let serving = simulation
        .standby_serving_at
        .expect("the standby never served");
    assert!(stopped_at < serving);
    assert!(simulation.stats.zombie_stops >= 1);
    assert_eq!(simulation.writer.map(|(node, _)| node), Some(STANDBY));
}

/// A home that loses power, is failed over, and boots back into a partition
/// with Bun reading its old checkpoint, before it hears any leader. It
/// believes it's home, but it has no lease on this boot, so it waits.
#[test]
fn a_home_that_reboots_into_a_partition_waits_for_a_lease() {
    let outcome = reboot_into_partition(Params::recommended());
    let stats = outcome.unwrap();
    assert!(stats.checkpoint_waits >= 1);
}

fn reboot_into_partition(params: Params) -> Result<Stats, String> {
    let mut simulation = Simulation::new(9, params);
    simulation.faults = false;
    simulation.run_for(60 * SECOND)?;
    simulation.power_off(HOME, None);
    simulation.run_for(failover_bound_us(&params))?;
    assert_eq!(simulation.placement.home, STANDBY);
    simulation.power_on(HOME, 0);
    simulation.nodes[HOME].island = 1;
    simulation.run_for(120 * SECOND)?;
    Ok(simulation.stats)
}

/// The same reboot with the lease kept on disk and read back against the
/// new boot's clock: the old home starts the app beside the standby. A
/// lease is only good for the boot that was granted it.
#[test]
fn a_lease_that_survives_a_reboot_makes_a_second_writer() {
    let params = Params {
        lease_survives_reboot: true,
        ..Params::recommended()
    };
    let error = reboot_into_partition(params).unwrap_err();
    assert!(error.starts_with("I1"), "{error}");
}

/// Cut the home off together with the leader. The leader is deposed but
/// believes it still leads; the majority elects another and fails over.
/// A deposed leader that proves its quorum before granting refuses the
/// home; one that doesn't keeps a second writer alive.
fn deposed_leader_case(confirm_quorum: bool) -> Result<Stats, String> {
    let params = Params {
        confirm_quorum,
        ..params_with(0, 0)
    };
    let mut simulation = Simulation::new(11, params);
    simulation.faults = false;
    let leader = simulation.new_leader(HOME);
    simulation.leader = Some(leader);
    simulation.run_for(60 * SECOND)?;
    simulation.nodes[HOME].island = 1;
    simulation.run_for(300 * SECOND)?;
    assert!(simulation.stats.failovers >= 1, "{:?}", simulation.stats);
    Ok(simulation.stats)
}

#[test]
fn a_deposed_leader_that_proves_its_quorum_grants_nothing() {
    let stats = deposed_leader_case(true).unwrap();
    assert!(stats.stale_refusals >= 1);
}

#[test]
fn a_deposed_leader_that_skips_the_proof_makes_a_second_writer() {
    let error = deposed_leader_case(false).unwrap_err();
    assert!(
        error.starts_with("I3") || error.starts_with("I1"),
        "{error}"
    );
}

/// Question 3's option (b): a lease only Bun enforces. A zombie whose Bun
/// is dead never stops.
#[test]
fn a_lease_only_bun_enforces_lets_a_zombie_write() {
    let params = Params {
        owner_enforces: false,
        ..params_with(0, 0)
    };
    let mut simulation = Simulation::new(13, params);
    simulation.faults = false;
    simulation.run_for(60 * SECOND).unwrap();
    simulation.nodes[HOME].island = 1;
    simulation.crash_bun(HOME, 3_600 * SECOND);
    let error = simulation.run_for(300 * SECOND).unwrap_err();
    assert!(error.starts_with("I2"), "{error}");
}

/// A frozen VM: every process on the home paused long enough for the
/// standby to take over, then thawed. Returns the first violation.
/// What a frozen VM did: the violation before the thaw, if any, or the
/// one after it with how long after the thaw it came, and how long the old
/// home ran beside the standby.
enum Freeze {
    BeforeThaw(String),
    AfterThaw {
        error: String,
        after_us: u64,
        overlap_us: u64,
    },
    Clean,
}

/// A frozen VM: every process on the home paused long enough for the
/// standby to take over, then thawed.
fn freeze_case(clock_counts_while_frozen: bool) -> Freeze {
    let params = Params {
        clock_counts_while_frozen,
        ..params_with(0, 0)
    };
    let mut simulation = Simulation::new(15, params);
    simulation.faults = false;
    simulation.run_for(60 * SECOND).unwrap();
    simulation.nodes[HOME].frozen = true;
    if let Err(error) = simulation.run_for(200 * SECOND) {
        return Freeze::BeforeThaw(error);
    }
    assert_eq!(simulation.placement.home, STANDBY);
    simulation.nodes[HOME].frozen = false;
    let thawed_at = simulation.now;
    let mut first = None;
    let mut overlap_us = 0;
    while simulation.now < thawed_at + 120 * SECOND {
        if let Err(error) = simulation.tick() {
            first.get_or_insert((error, simulation.now - thawed_at));
            overlap_us += params.step_us;
        }
    }
    match first {
        Some((error, after_us)) => Freeze::AfterThaw {
            error,
            after_us,
            overlap_us,
        },
        None => Freeze::Clean,
    }
}

/// The assumption the lease rests on: a clock that stops while the VM is
/// paused still shows time left on the lease when the standby takes over,
/// and the old home writes beside it for the rest of that lease once it
/// thaws. `CLOCK_BOOTTIME` counts through a suspend; whether it counts
/// through a hypervisor's pause is what group 4 must measure.
#[test]
fn a_vm_whose_clock_stops_while_frozen_breaks_the_lease() {
    match freeze_case(false) {
        Freeze::BeforeThaw(error) => assert!(error.starts_with("I3"), "{error}"),
        _ => panic!("a frozen clock went unnoticed"),
    }
}

/// With a clock that counts through the pause, the leases stay disjoint,
/// and the owner's first check after the thaw finds the lease long gone and
/// kills the app. The kill itself is the only overlap: one step.
#[test]
fn a_vm_whose_clock_counts_while_frozen_overlaps_only_for_the_kill() {
    match freeze_case(true) {
        Freeze::AfterThaw {
            error,
            after_us,
            overlap_us,
        } => {
            assert!(error.starts_with("I1"), "{error}");
            let step = Params::recommended().step_us;
            assert_eq!(after_us, step, "{error}");
            assert_eq!(overlap_us, step, "{error}");
        }
        Freeze::BeforeThaw(error) => panic!("{error}"),
        Freeze::Clean => panic!("the thaw should overlap for the kill"),
    }
}

/// A grant that arrives very late, after the home was cut off and failed
/// over, runs from when the renewal was sent, so it's already over. Had it
/// run from when it arrived, the old home would start the app again.
#[test]
fn a_grant_that_arrives_after_the_failover_restarts_nothing() {
    let params = params_with(10_000, 0);
    let mut simulation = Simulation::new(21, params);
    simulation.faults = false;
    simulation.run_for(60 * SECOND).unwrap();
    simulation.settled(30 * SECOND).unwrap();
    let is_grant_home =
        |message: &InFlight| message.to == HOME && matches!(message.message, Message::Grant { .. });
    while !simulation.in_flight.iter().any(is_grant_home) {
        simulation.tick().unwrap();
    }
    let arrives = simulation.now + 150 * SECOND;
    for message in simulation.in_flight.iter_mut() {
        if is_grant_home(message) {
            message.deliver_at = arrives;
        }
    }
    simulation.nodes[HOME].island = 1;
    while simulation.now + params.step_us < arrives {
        simulation.tick().unwrap();
    }
    assert_eq!(simulation.placement.home, STANDBY);
    // Back in touch just as the old grant lands, before any new assignment.
    simulation.nodes[HOME].island = 0;
    simulation.run_for(60 * SECOND).unwrap();
    assert_eq!(simulation.writer.map(|(node, _)| node), Some(STANDBY));
}

/// The first violation random faults find in `seeds` runs, if any.
fn unknown_outcome_case(finish_on_unknown: bool) -> Result<Stats, String> {
    let params = Params {
        failover_after_us: 0,
        detect_us: 0,
        commit_delay_us: Some(20 * SECOND),
        finish_on_unknown,
        ..Params::recommended()
    };
    let mut simulation = Simulation::new(5, params);
    simulation.faults = false;
    while simulation.nodes[HOME].container.is_none() {
        simulation.tick()?;
    }
    // Cut the home off until the leader decides, then heal it while the
    // failover's write is still on its way: the home asks for its lease
    // again at once.
    simulation.nodes[HOME].island = 1;
    for _ in 0..10_000 {
        if simulation.proposal.is_some() {
            break;
        }
        simulation.tick()?;
    }
    assert!(simulation.proposal.is_some(), "the leader never decided");
    simulation.nodes[HOME].island = 0;
    simulation.run_for(60 * SECOND)?;
    Ok(simulation.stats)
}

/// Review of #3263, B: a failover whose write the leader stopped waiting
/// for keeps the old home's renewals refused until the outcome is known.
/// The home, back in touch while the entry is still on its way, gets
/// nothing, and the entry commits with its lease long gone. A leader that
/// ended the refusals on the unknown outcome grants it a fresh lease, and
/// the commit lands on a home that may write: I3 breaks.
#[test]
fn an_unknown_outcome_keeps_the_old_home_refused_until_it_is_known() {
    let stats = unknown_outcome_case(false).unwrap();
    assert_eq!(stats.failovers, 1);
    assert!(stats.unknown_outcomes >= 1);
    assert!(stats.committing_refusals > 0, "{stats:?}");
    let error = unknown_outcome_case(true).unwrap_err();
    assert!(error.starts_with("I3"), "{error}");
}

fn random_runs_find(params: Params, seeds: u64) -> Option<String> {
    (0..seeds).find_map(|seed| run(seed, params, 900 * SECOND).err())
}

/// The random faults alone, with no directed schedule, find each piece of
/// the design switched off.
#[test]
fn random_faults_find_each_missing_piece() {
    // Spike F1's search, with its failovers committing in the step they're
    // decided: a slow commit's outcome has its own directed case
    // (`an_unknown_outcome_keeps_the_old_home_refused_until_it_is_known`),
    // and the proptests run both together.
    let base = Params {
        slow_commits: false,
        ..params_with(10_000, 0)
    };
    for (name, params) in [
        (
            "a deposed leader that skips the proof",
            Params {
                confirm_quorum: false,
                ..base
            },
        ),
        (
            "a lease only Bun enforces",
            Params {
                owner_enforces: false,
                ..base
            },
        ),
        (
            "a lease that survives a reboot",
            Params {
                lease_survives_reboot: true,
                ..base
            },
        ),
        (
            "no margin, clocks 10% apart",
            Params {
                margin_us: 0,
                drift_ppm: 100_000,
                ..base
            },
        ),
    ] {
        assert!(
            random_runs_find(params, 256).is_some(),
            "256 random runs missed {name}"
        );
    }
}

/// The bound on the margin is tight. At a 1 ms step, with the home's clock
/// as slow and the leader's as fast as the drift allows, no message delay,
/// and the home cut off right after its one renewal is served: the
/// required margin keeps the leases disjoint, and 10 ms less doesn't.
#[test]
fn the_required_margin_is_tight() {
    for drift in [1_000u64, 10_000, 50_000, 100_000, 200_000] {
        let lease_us = 10 * SECOND;
        let required = required_margin_us(lease_us, drift);
        let adversarial = |margin_us: u64| {
            let params = Params {
                lease_us,
                margin_us,
                // One renewal only.
                renew_every_us: 3_600 * SECOND,
                stop_budget_us: SECOND,
                stop_max_us: 500 * MS,
                failover_after_us: 0,
                detect_us: 0,
                seed_us: 0,
                drift_ppm: drift,
                max_delay_us: 0,
                step_us: MS,
                // The bound is about the instant the failover commits.
                slow_commits: false,
                ..Params::recommended()
            };
            let mut simulation = Simulation::new(17, params);
            simulation.faults = false;
            simulation.nodes[HOME].rate_ppm = PPM - drift;
            simulation.nodes[BYSTANDER].rate_ppm = PPM + drift;
            simulation.nodes[STANDBY].rate_ppm = PPM;
            while simulation.nodes[HOME].container.is_none() {
                simulation.tick().unwrap();
            }
            simulation.nodes[HOME].island = 1;
            simulation.run_for(2 * lease_us)
        };
        assert!(
            adversarial(required + 3 * MS).is_ok(),
            "drift {drift} ppm: the required margin {required} µs isn't enough"
        );
        let error = adversarial(required.saturating_sub(10 * MS)).unwrap_err();
        assert!(error.starts_with("I3"), "drift {drift} ppm: {error}");
    }
}

#[test]
fn the_recommended_margin_covers_a_seventh_of_drift() {
    let params = Params::recommended();
    assert!(required_margin_us(params.lease_us, params.drift_ppm) <= params.margin_us);
    // 20 s over a 60 s lease covers rates up to 1/7 apart from true time.
    assert!(required_margin_us(params.lease_us, 142_000) <= params.margin_us);
    assert!(required_margin_us(params.lease_us, 143_000) > params.margin_us);
    // The leader waits no longer than failover_after, so the lease costs no
    // downtime.
    assert!(params.lease_us + params.margin_us <= params.failover_after_us);
    // The owner's stop budget covers a stop and one late check on a fast
    // clock.
    let late = (params.stop_max_us + params.step_us) * (PPM + params.drift_ppm) / PPM;
    assert!(late <= params.stop_budget_us);
}

#[test]
fn a_grant_never_shortens_a_lease_or_crosses_a_boot() {
    let lease = WriterLease::grant(None, 1, 4, 100 * SECOND, 60 * SECOND).unwrap();
    assert_eq!(lease.expires_us, 160 * SECOND);
    let late = WriterLease::grant(Some(lease), 1, 4, 90 * SECOND, 60 * SECOND).unwrap();
    assert_eq!(late.expires_us, 160 * SECOND);
    let older_epoch = WriterLease::grant(Some(lease), 1, 3, 150 * SECOND, 60 * SECOND).unwrap();
    assert_eq!(older_epoch, lease);
    let next_boot = WriterLease::grant(Some(lease), 2, 4, 5 * SECOND, 60 * SECOND).unwrap();
    assert_eq!(next_boot.boot, 2);
    assert_eq!(next_boot.expires_us, 65 * SECOND);
    assert!(lease.allows(1, 4, 149 * SECOND, 10 * SECOND));
    assert!(!lease.allows(1, 4, 150 * SECOND, 10 * SECOND));
    assert!(!lease.allows(2, 4, 100 * SECOND, 10 * SECOND));
    assert!(!lease.allows(1, 5, 100 * SECOND, 10 * SECOND));
}

#[test]
fn failover_waits_for_every_condition() {
    let params = Params::recommended();
    let ready = FailoverView {
        home_dead_for_us: Some(params.failover_after_us),
        home_silence_us: params.lease_us + params.margin_us,
        quorum: true,
        standby_ready: true,
    };
    assert!(should_fail_over(&ready, &params));
    for view in [
        FailoverView {
            home_dead_for_us: None,
            ..ready
        },
        FailoverView {
            home_dead_for_us: Some(params.failover_after_us - 1),
            ..ready
        },
        FailoverView {
            home_silence_us: params.lease_us + params.margin_us - 1,
            ..ready
        },
        FailoverView {
            quorum: false,
            ..ready
        },
        FailoverView {
            standby_ready: false,
            ..ready
        },
    ] {
        assert!(!should_fail_over(&view, &params), "{view:?}");
    }
}

/// The model isn't safe because nothing happens: across seeds, every fault
/// the design must survive really does happen.
#[test]
fn the_model_reaches_every_fault() {
    let mut total = Stats::default();
    for seed in 0..64 {
        let stats = run(seed, params_with(10_000, 0), 600 * SECOND)
            .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
        total.failovers += stats.failovers;
        total.zombie_stops += stats.zombie_stops;
        total.lease_stops += stats.lease_stops;
        total.stale_refusals += stats.stale_refusals;
        total.epoch_refusals += stats.epoch_refusals;
        total.checkpoint_waits += stats.checkpoint_waits;
        total.leader_changes += stats.leader_changes;
        total.power_cuts += stats.power_cuts;
        total.grants += stats.grants;
        total.unknown_outcomes += stats.unknown_outcomes;
        total.late_commits += stats.late_commits;
        total.committing_refusals += stats.committing_refusals;
    }
    for (name, count) in [
        ("failovers", total.failovers),
        ("zombie stops", total.zombie_stops),
        ("lease stops", total.lease_stops),
        ("deposed-leader refusals", total.stale_refusals),
        ("old-epoch refusals", total.epoch_refusals),
        ("checkpoint waits", total.checkpoint_waits),
        ("leader changes", total.leader_changes),
        ("power cuts", total.power_cuts),
        ("unknown failover outcomes", total.unknown_outcomes),
        (
            "failovers committed after their leader went",
            total.late_commits,
        ),
        (
            "renewals refused while a failover committed",
            total.committing_refusals,
        ),
    ] {
        assert!(count > 0, "no {name} in 64 runs: {total:?}");
    }
}
