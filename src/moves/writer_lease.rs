//! The writer lease: what keeps a standby-protected app's old home from
//! writing once its standby takes over (#2114, spike F1).
//!
//! A failover can't assume a node gossip calls dead really is dead. A home
//! cut off by a partition, or whose Bun crashed, still runs its container,
//! and the leader can't tell it from a powered-off one. So the home may run
//! a standby-protected app only while it holds a lease, and the leader fails
//! the app over only once that lease has run out on any clock. Spike F1
//! (`docs/plans/2026-12-26-spike-f1-writer-lease.md`) found five conditions
//! that make this safe, and its model (`lease_model_tests.rs`) runs the
//! pieces in this file:
//!
//! 1. **The workload owner enforces the lease**, not Bun: it outlives Bun.
//!    [`OwnerLease`] is its half. It stops the app [`STOP_BUDGET`] before
//!    the lease runs out and kills it [`KILL_BUDGET`] before, so the app is
//!    gone by expiry even when Bun is dead.
//! 2. **The lease runs from when Bun sent the renewal**, on this boot's
//!    `CLOCK_BOOTTIME` ([`crate::onion::lease::boot_clock_ns`]), never
//!    shrinks, and lives in memory only. [`WriterLease::grant`] is the rule,
//!    and [`LeaseBook`] is Bun's copy, which a start of a protected app must
//!    find valid.
//! 3. **The leader grants only after proving it leads, and only to the
//!    placement**: [`grant_decision`], called after a leadership proof that
//!    started after the renewal arrived.
//! 4. **The leader counts silence on its own clock, from its own takeover**,
//!    and refuses renewals while a failover of the app is committing:
//!    [`WriterContacts`].
//! 5. **Failover waits for both clocks**: [`should_fail_over`].
//!
//! Neither side reads the other's clock. The home's lease starts before the
//! leader's count does and is shorter than the leader's wait, by [`MARGIN`],
//! which covers clocks up to a seventh apart ([`required_margin`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::app::AppSpec;
use crate::council::term_contacts::TermContacts;
use crate::meat::NodeId;
use crate::meat::types::AppId;

use super::node::ReplicaGrant;
use super::types::Replica;

/// How long a grant lets the home run the app, from when Bun sent the
/// renewal. Onion's view lease (`CONSUMER_VIEW_LEASE`) is the same: it rides
/// out about 40 s without a leader.
pub const LEASE: Duration = Duration::from_secs(60);

/// How often Bun renews a lease it holds: six chances per lease.
pub const RENEW_EVERY: Duration = Duration::from_secs(10);

/// How often Bun asks while it holds no valid lease for a protected app.
pub const RETRY_EVERY: Duration = Duration::from_secs(1);

/// How long before expiry the workload owner sends the app its stop signal.
/// It must cover the longest stop plus one late check on a fast clock:
/// `STOP_BUDGET >= (stop + check interval) × (1 + drift)`.
pub const STOP_BUDGET: Duration = Duration::from_secs(10);

/// How long before expiry the owner kills an app that hasn't stopped yet,
/// and kills at once one it finds past this point. What's left of
/// [`STOP_BUDGET`] after this is the app's grace.
pub const KILL_BUDGET: Duration = Duration::from_secs(5);

/// The longest the owner sleeps between two looks at its lease. A sleep is
/// measured on a clock that stops while the machine is suspended, and the
/// lease on one that doesn't, so a long sleep could outlast the lease.
pub const OWNER_CHECK_EVERY: Duration = Duration::from_secs(1);

/// How much longer than [`LEASE`] the leader waits in silence before a
/// failover. Onion's `CONSUMER_DISCHARGE_MARGIN`; it covers clocks up to a
/// seventh apart, where real ones are within 0.05%.
pub const MARGIN: Duration = Duration::from_secs(20);

/// The silence, on the leader's clock, after which the home's lease has run
/// out on its own clock.
pub const SILENCE_BEFORE_FAILOVER: Duration =
    Duration::from_secs(LEASE.as_secs() + MARGIN.as_secs());

/// How long the leader of a recovered council holds every writer-lease
/// grant, from its own takeover (#3285): one lease plus the margin, the same
/// wait as a failover's. The lost council's grants aren't in the restored
/// state, so a lease it gave the node it promoted may still run; once this
/// has passed on the leader's clock, every such lease has run out on the
/// holder's.
pub const RECOVERY_GRANT_HOLD: Duration = SILENCE_BEFORE_FAILOVER;

/// A council started by a recovery whose leader hasn't yet held writer
/// grants for [`RECOVERY_GRANT_HOLD`] (#3285). Kept in council state
/// (`DesiredState::recovered_council`) until a leader has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveredCouncil {
    /// The recovery epoch the recovery started.
    pub recovery_epoch: u64,
    /// When the recovery ran, on the recovering node's wall clock. Shown to
    /// people only: the hold counts on the leader's own clock.
    pub at_unix_ms: u64,
}

/// The councils a renewal passes between, by recovery epoch (#3294): the
/// generation `relish council recover`, from a backup or with `--force`,
/// starts (`DesiredState::recovery_epoch`). A council an operator replaced
/// while its majority was only partitioned still has quorum on its side and
/// still answers; the epoch is how a node that has heard both tells them
/// apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryEpochs {
    /// The leader's own council's recovery epoch.
    pub leader: u64,
    /// The newest one the node that asked has had an answer from.
    pub node_seen: u64,
}

/// How long gossip must call the home Dead before the leader fails an app
/// over (the plan's question 2). At least the lease plus its margin, so the
/// lease costs no downtime.
pub const FAILOVER_AFTER: Duration = Duration::from_secs(120);

/// The most any clock's rate may differ from true time, in parts per
/// million, that the design assumes: 1%.
pub const MAX_DRIFT_PPM: u64 = 10_000;

const PPM: u128 = 1_000_000;

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// The least margin that keeps the home's lease and the leader's wait
/// disjoint when every clock runs within `drift_ppm` of true time.
///
/// The home's lease runs out at most `lease / (1 − ρ)` of true time after
/// Bun sent the renewal. The leader served that renewal later, and waits at
/// least `(lease + margin) / (1 + ρ)`. The second must not be shorter than
/// the first, which gives `margin ≥ lease × 2ρ / (1 − ρ)`.
pub fn required_margin(lease: Duration, drift_ppm: u64) -> Duration {
    let drift = u128::from(drift_ppm.min(999_999));
    let numerator = lease.as_nanos() * 2 * drift;
    let margin = numerator.div_ceil(PPM - drift);
    Duration::from_nanos(u64::try_from(margin).unwrap_or(u64::MAX))
}

/// A node's lease on one replica, at one ownership epoch, on this boot's
/// clock. Held in memory only: a lease read back after a reboot would be
/// measured against a clock that started again near zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterLease {
    /// The replica's ownership epoch the grant was for.
    pub epoch: u64,
    /// Expiry in nanoseconds on [`crate::onion::lease::boot_clock_ns`].
    pub expires_ns: u64,
    /// The recovery epoch of the council whose grant last extended it
    /// (#3294). The workload owner takes no extension from an older
    /// council than one it has already taken one from.
    pub recovery_epoch: u64,
}

impl WriterLease {
    /// Apply a grant for a renewal Bun sent at `sent_ns`. A grant never
    /// shortens a lease, and an older epoch's grant never replaces a newer
    /// one's.
    pub fn grant(held: Option<Self>, epoch: u64, sent_ns: u64, lease: Duration) -> Self {
        let fresh = Self {
            epoch,
            expires_ns: sent_ns.saturating_add(nanos(lease)),
            recovery_epoch: 0,
        };
        match held {
            Some(held) if held.epoch > epoch => held,
            Some(held) if held.epoch == epoch => Self {
                expires_ns: held.expires_ns.max(fresh.expires_ns),
                ..held
            },
            _ => fresh,
        }
    }

    /// Whether the app may start or keep running at `epoch` at `now_ns`:
    /// the owner stops it `stop_budget` early, so it's gone by expiry.
    pub fn allows(&self, epoch: u64, now_ns: u64, stop_budget: Duration) -> bool {
        self.epoch == epoch && now_ns.saturating_add(nanos(stop_budget)) < self.expires_ns
    }
}

/// What a workload owner starts under: its lease, and the cgroup the
/// kernel must empty if the owner dies (#3269). The cgroup is the
/// container's for a runc launcher, whose own process is `runc run`, not
/// the container; `None` lets the owner use its workload's own cgroup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeasedStart {
    /// The lease.
    pub lease: WriterLease,
    /// The cgroup that holds every process of the workload, if any.
    pub cgroup: Option<std::path::PathBuf>,
}

impl From<WriterLease> for LeasedStart {
    fn from(lease: WriterLease) -> Self {
        Self {
            lease,
            cgroup: None,
        }
    }
}

/// What the workload owner does about its lease now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerVerdict {
    /// Keep running; look again by `look_by_ns` at the latest.
    Run {
        /// When the owner must look at its lease again.
        look_by_ns: u64,
    },
    /// Send the app its stop signal now; kill it at `kill_at_ns`.
    Stop {
        /// When an app still running is killed.
        kill_at_ns: u64,
    },
    /// Kill the app now: the lease is too close to its end for a grace.
    Kill,
}

/// The workload owner's half of the lease: an expiry on this boot's clock
/// for the one ownership epoch the workload was started at, which only ever
/// moves later, until it's revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerLease {
    epoch: u64,
    expires_ns: u64,
    revoked: bool,
    /// The newest council recovery epoch an extension has come from
    /// (#3294). The owner outlives Bun, so it remembers this when a
    /// restarted Bun doesn't.
    recovery_epoch: u64,
}

/// Why the owner refused an extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ExtendRefusal {
    /// A grant for another epoch than the one the owner's workload runs at.
    #[error("this workload runs at epoch {held}, and the lease is for epoch {offered}")]
    WrongEpoch {
        /// The epoch the workload was started at.
        held: u64,
        /// The epoch the extension named.
        offered: u64,
    },
    /// A grant from a council older than one this owner has taken a grant
    /// from: a council an operator replaced with `relish council recover`
    /// (#3294).
    #[error(
        "the lease is from a council at recovery epoch {offered}, and this workload has had \
         one from recovery epoch {seen}"
    )]
    OlderCouncil {
        /// The newest recovery epoch the owner has taken a grant from.
        seen: u64,
        /// The recovery epoch the extension came from.
        offered: u64,
    },
}

impl OwnerLease {
    /// The lease a workload starts under.
    pub fn new(lease: WriterLease) -> Self {
        Self {
            epoch: lease.epoch,
            expires_ns: lease.expires_ns,
            revoked: false,
            recovery_epoch: lease.recovery_epoch,
        }
    }

    /// Extend the lease to `lease.expires_ns`, never shortening it, never
    /// after a revocation, only for the epoch the workload runs at (a
    /// grant at another epoch is for another instance of the replica), and
    /// never from a council older than one it has had a grant from.
    /// Returns the expiry now held.
    pub fn extend(&mut self, lease: WriterLease) -> Result<u64, ExtendRefusal> {
        if lease.epoch != self.epoch {
            return Err(ExtendRefusal::WrongEpoch {
                held: self.epoch,
                offered: lease.epoch,
            });
        }
        if lease.recovery_epoch < self.recovery_epoch {
            return Err(ExtendRefusal::OlderCouncil {
                seen: self.recovery_epoch,
                offered: lease.recovery_epoch,
            });
        }
        self.recovery_epoch = lease.recovery_epoch;
        if !self.revoked {
            self.expires_ns = self.expires_ns.max(lease.expires_ns);
        }
        Ok(self.expires_ns)
    }

    /// End the lease now, for good: the leader said this node no longer
    /// holds the app, so a grant still on its way means nothing.
    pub fn revoke(&mut self) {
        self.revoked = true;
        self.expires_ns = 0;
    }

    /// The expiry on the boot clock.
    pub fn expires_ns(&self) -> u64 {
        self.expires_ns
    }

    /// What to do at boot-clock time `now_ns`.
    pub fn verdict(&self, now_ns: u64) -> OwnerVerdict {
        let kill_at = self.expires_ns.saturating_sub(nanos(KILL_BUDGET));
        let stop_at = self.expires_ns.saturating_sub(nanos(STOP_BUDGET));
        if now_ns >= kill_at {
            OwnerVerdict::Kill
        } else if now_ns >= stop_at {
            OwnerVerdict::Stop {
                kill_at_ns: kill_at,
            }
        } else {
            OwnerVerdict::Run {
                look_by_ns: stop_at.min(now_ns.saturating_add(nanos(OWNER_CHECK_EVERY))),
            }
        }
    }
}

/// What the leader knows when it considers failing an app over, all on its
/// own clock.
#[derive(Debug, Clone, Copy)]
pub struct FailoverView {
    /// How long gossip has called the home Dead, if it does.
    pub home_dead_for: Option<Duration>,
    /// How long since this leader last granted the home's lease, or since
    /// it took over if it never has ([`WriterContacts::silence`]).
    pub home_silence: Duration,
    /// The leader has proved its quorum.
    pub quorum: bool,
    /// The standby holds a complete cut and is reachable.
    pub standby_ready: bool,
}

/// The waits a failover decision uses.
#[derive(Debug, Clone, Copy)]
pub struct FailoverTimings {
    /// How long the home must be Dead in gossip.
    pub failover_after: Duration,
    /// The lease the home was granted.
    pub lease: Duration,
    /// How much longer than the lease the leader waits in silence.
    pub margin: Duration,
}

impl Default for FailoverTimings {
    fn default() -> Self {
        Self {
            failover_after: FAILOVER_AFTER,
            lease: LEASE,
            margin: MARGIN,
        }
    }
}

/// Whether the leader may fail an app over now. Gossip is the policy: the
/// home has been Dead for `failover_after`. The lease is the safety: the
/// leader hasn't granted it for the lease plus the margin, so the home's
/// own clock has run its lease out.
pub fn should_fail_over(view: &FailoverView, timings: &FailoverTimings) -> bool {
    view.quorum
        && view.standby_ready
        && view
            .home_dead_for
            .is_some_and(|dead| dead >= timings.failover_after)
        && view.home_silence >= timings.lease.saturating_add(timings.margin)
}

/// Why the leader refused to grant a replica's lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum WriterRefusal {
    /// The app has no standby, so it needs no lease.
    #[error("the app has no standby, so it needs no writer lease")]
    NotProtected,
    /// The council doesn't place the replica on the node that asked.
    #[error("the council doesn't place this replica on the node that asked")]
    NotPlacedHere,
    /// The node asked at an epoch the council has moved on from, or not
    /// reached.
    #[error("the replica is at epoch {current}, not {asked}")]
    EpochMoved {
        /// The epoch the node asked at.
        asked: u64,
        /// The council's epoch.
        current: u64,
    },
    /// The leader is committing a failover of the app.
    #[error("the app is failing over")]
    FailingOver,
    /// A failover has handed the replica to another node at a newer epoch:
    /// the node that asked is the old home.
    #[error("the replica failed over at epoch {current}; this node asked at {asked}")]
    FailedOver {
        /// The epoch the node asked at.
        asked: u64,
        /// The epoch the failover handed the replica on at.
        current: u64,
    },
    /// The council was recovered from a backup or with `--force`, and its
    /// leader holds every grant until any lease the lost council granted
    /// has run out (#3285). The replica stops when its own lease does, and
    /// is granted again once the hold is over.
    #[error(
        "the council was recovered and grants no writer lease for {remaining_ms} ms more, \
         until every lease the lost council granted has run out"
    )]
    RecoveryHold {
        /// How long the hold has left, on the leader's clock.
        remaining_ms: u64,
    },
    /// The node has had an answer from a council a newer recovery started,
    /// so this leader's council is the one an operator replaced with
    /// `relish council recover` (#3294): its majority is cut off, not
    /// stopped. It grants nothing, and the node ignores what it says.
    #[error(
        "this leader's council is at recovery epoch {leader}, and the node has heard from one \
         at recovery epoch {seen}: this council was replaced by a recovery"
    )]
    OlderCouncil {
        /// The leader's own recovery epoch.
        leader: u64,
        /// The newest one the node has heard from.
        seen: u64,
    },
}

impl WriterRefusal {
    /// Whether the refusal means the node must kill the replica now: only
    /// a failover, committing or committed, does. Then the standby is
    /// about to write, or already writes, and every second the old home
    /// runs is a second of writes the failover loses. Any other refusal
    /// (the replica scaled in, rescheduled or moved by a planned move)
    /// leaves the reconciler to stop it with its full grace, and the lease
    /// nobody renews bounds how long that can take.
    pub fn revokes(&self) -> bool {
        matches!(
            self,
            WriterRefusal::FailingOver | WriterRefusal::FailedOver { .. }
        )
    }
}

/// What a node's workload owners must be told after a renewal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeasePush {
    /// Extend the running replica's lease, at its epoch.
    Extend {
        /// The replica.
        replica: Replica,
        /// The epoch and the new expiry on the boot clock.
        lease: WriterLease,
    },
    /// End the running replica's lease now: its owner kills it.
    Revoke {
        /// The replica.
        replica: Replica,
    },
    /// Nothing to send: no leader renewed the replica's lease, and its
    /// owner stops it now on its own (#3352). Bun logs it, so the stop
    /// shows in its journal when it happens.
    Lapsed {
        /// The replica.
        replica: Replica,
        /// The lease that ran out.
        lease: WriterLease,
    },
}

/// Where the council places one replica, as the leader sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementView {
    /// The node the council places it on, if any.
    pub home: Option<NodeId>,
    /// Its ownership epoch.
    pub epoch: u64,
    /// Its app has a standby.
    pub protected: bool,
    /// The epoch the latest failover handed the replica to its home at,
    /// if a failover has ([`crate::moves::Moves::failed_over_at`]).
    pub failed_over_at: Option<u64>,
    /// The replica's latest move and where it stands, if it has one: a
    /// restore fence ([`WriterContacts::try_begin_restore`]) whose move has
    /// activated, ended or been replaced is settled from it.
    pub latest_move: Option<(crate::moves::MoveId, crate::moves::MovePhase)>,
}

/// Whether the leader, having just proved it leads, may grant `node` a
/// lease on a replica at `asked_epoch`: only for a protected app, only to
/// the node the council places it on, at that epoch.
pub fn grant_decision(
    view: &PlacementView,
    node: &NodeId,
    asked_epoch: u64,
) -> Result<(), WriterRefusal> {
    // First of all: the old home of a failover isn't placed any more, and
    // its app may have dropped [standby] since, but its refusal is the one
    // that must kill at once (review of #3292).
    if let Some(current) = view.failed_over_at
        && asked_epoch < current
    {
        return Err(WriterRefusal::FailedOver {
            asked: asked_epoch,
            current,
        });
    }
    if !view.protected {
        return Err(WriterRefusal::NotProtected);
    }
    if view.home.as_ref() != Some(node) {
        return Err(WriterRefusal::NotPlacedHere);
    }
    if view.epoch != asked_epoch {
        return Err(WriterRefusal::EpochMoved {
            asked: asked_epoch,
            current: view.epoch,
        });
    }
    Ok(())
}

/// The leader's answer to a renewal from `node`, once it has proved it
/// leads: each replica asked for, with where the council places it, is
/// granted only to its placed home at its epoch, and never while its
/// failover is committing. `now` is taken after the proof, and each grant
/// is recorded at it.
///
/// `hold` is what's left of a recovered council's hold
/// ([`WriterContacts::recovery_hold`]): while there is any, a replica that
/// would be granted is refused with [`WriterRefusal::RecoveryHold`]
/// instead, and nothing is recorded.
///
/// The answer names the leader's recovery epoch, and a node that has heard
/// from a newer council than this one has every replica refused with
/// [`WriterRefusal::OlderCouncil`] (#3294): this council was replaced.
pub fn answer_renewal(
    asked: &[(ReplicaGrant, PlacementView)],
    node: &NodeId,
    contacts: &mut WriterContacts,
    now: Instant,
    hold: Option<Duration>,
    epochs: RecoveryEpochs,
) -> WriterRenewAnswer {
    let mut answer = WriterRenewAnswer {
        recovery_epoch: epochs.leader,
        ..WriterRenewAnswer::default()
    };
    if epochs.node_seen > epochs.leader {
        answer.refused = asked
            .iter()
            .map(|(grant, _)| WriterRefused {
                replica: grant.replica.clone(),
                refusal: WriterRefusal::OlderCouncil {
                    leader: epochs.leader,
                    seen: epochs.node_seen,
                },
            })
            .collect();
        return answer;
    }
    for (grant, view) in asked {
        // A restore fence this node began and never learned the outcome
        // of (it lost the lead) ends here if the state read after this
        // proof says how the restore ended, so a home whose restore was
        // cancelled under another leader isn't told it's failing over,
        // which would revoke its lease, before the move loop's first round
        // of this term settles it (laptop review of #3331). Failovers keep
        // their own rule.
        contacts.settle_restore(&grant.replica, view.latest_move, now);
        let decided = grant_decision(view, node, grant.epoch).and_then(|()| {
            if let Some(remaining) = hold {
                return Err(WriterRefusal::RecoveryHold {
                    remaining_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
                });
            }
            if contacts.record(&grant.replica, now) {
                Ok(())
            } else {
                Err(WriterRefusal::FailingOver)
            }
        });
        match decided {
            Ok(()) => answer.granted.push(grant.clone()),
            Err(refusal) => answer.refused.push(WriterRefused {
                replica: grant.replica.clone(),
                refusal,
            }),
        }
    }
    answer
}

/// The leader's whole answer to a renewal, under the contacts lock.
///
/// `read` reads where the council places each replica asked for, and runs
/// while this holds `contacts`. A failover takes the same lock only to start
/// ([`WriterContacts::try_begin_failover`]) and to end
/// ([`WriterContacts::finish_failover`]), never across its Raft write: in
/// between, the replica is marked as committing, and [`WriterContacts::record`]
/// refuses every renewal of it. So a renewal either reads and records before
/// the failover starts, and its grant resets the silence the failover then
/// finds too short, or it's refused while the failover commits, or it reads
/// the placement after this node has applied the failover. A read before the
/// lock could see the old placement, wait while a failover commits and ends,
/// and then grant the old home a minute past its failover.
///
/// `recovered` is the council state's record of the recovery that started
/// this council, if its hold isn't served yet (#3285). It may be read
/// before the lock: a live council only ever clears it, so a stale read
/// can only hold longer. `epochs` names this council's recovery epoch and
/// the newest the node has seen (#3294); a running council's never
/// changes, so it may be read before the lock too.
pub async fn renew_locked<F, Fut>(
    contacts: &tokio::sync::Mutex<WriterContacts>,
    term: u64,
    node: &NodeId,
    asked: &[ReplicaGrant],
    recovered: Option<&RecoveredCouncil>,
    epochs: RecoveryEpochs,
    read: F,
) -> Renewed
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Vec<PlacementView>>,
{
    let mut contacts = contacts.lock().await;
    contacts.observe_term(term, Instant::now());
    let views = read().await;
    let paired: Vec<(ReplicaGrant, PlacementView)> = asked.iter().cloned().zip(views).collect();
    // After the read: a grant is recorded no earlier than the placement it
    // rests on was known, which can only make the failover wait longer.
    let now = Instant::now();
    let hold = contacts.recovery_hold(recovered, now);
    let answer = answer_renewal(&paired, node, &mut contacts, now, hold, epochs);
    let hold_served = recovered
        .filter(|_| hold.is_none() && !contacts.hold_write_sent)
        .map(|recovered| recovered.recovery_epoch);
    if hold_served.is_some() {
        contacts.hold_write_sent = true;
    }
    Renewed {
        answer,
        hold_served,
    }
}

/// The leader's answer to one renewal, and what it learned on the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renewed {
    /// What the node is told.
    pub answer: WriterRenewAnswer,
    /// The recovery epoch whose grant hold this leader has now served, if
    /// council state still records one (#3285) and this term hasn't asked
    /// yet: the handler writes `RecoveryGrantHoldServed` for it, so the
    /// next leader doesn't hold again, and calls
    /// [`WriterContacts::hold_write_failed`] if the write fails.
    pub hold_served: Option<u64>,
}

/// Where the council places `replica`, and whether its app has a standby,
/// in committed state.
pub fn placement_view(
    desired: &crate::council::types::DesiredState,
    replica: &Replica,
) -> PlacementView {
    let home = desired.scheduling.get(&replica.app).and_then(|placements| {
        placements
            .iter()
            .find(|placement| placement.ordinal == replica.ordinal)
            .map(|placement| placement.node_id.clone())
    });
    PlacementView {
        home,
        epoch: desired.moves.epoch(replica),
        protected: desired
            .apps
            .get(&replica.app)
            .is_some_and(standby_protected),
        failed_over_at: desired.moves.failed_over_at(replica),
        latest_move: desired
            .moves
            .latest_for(replica)
            .map(|record| (record.id, record.phase)),
    }
}

/// Whether an app's replicas run under a writer lease: whether it has a
/// standby (`[app.x.standby]`, #2114).
pub fn standby_protected(spec: &AppSpec) -> bool {
    spec.standby.is_some()
}

/// Why an app with a standby can't run as declared, if it can't: its
/// writer lease fences only the main container (#2114), and every init
/// container and sidecar mounts the same volumes, so each would be a
/// writer nothing stops. Refused at apply time until each can run under the
/// lease too.
pub fn unfenced_containers(spec: &AppSpec) -> Option<String> {
    let mut unfenced = Vec::new();
    if !spec.init.is_empty() {
        unfenced.push(format!("{} init container(s)", spec.init.len()));
    }
    if !spec.sidecar.is_empty() {
        unfenced.push(format!("{} sidecar(s)", spec.sidecar.len()));
    }
    (!unfenced.is_empty()).then(|| {
        format!(
            "an app with a standby can't have {}: they mount its volumes, and its writer lease \
             stops only the app's own container",
            unfenced.join(" or ")
        )
    })
}

/// Why an apply can't give `app` a standby, if it can't (#3284 review): a
/// replica already placed on a node that reports it can't fence a writer
/// (`writes_fenced` answers `Some(false)`; `None` is a node that hasn't
/// reported, which isn't judged).
pub fn standby_on_unfenced_node(
    app: &crate::meat::types::AppId,
    placements: &[crate::meat::types::Placement],
    writes_fenced: impl Fn(&NodeId) -> Option<bool>,
) -> Option<String> {
    let unfenced = placements
        .iter()
        .find(|placement| writes_fenced(&placement.node_id) == Some(false))?;
    let name = format!("{}/{}", app.namespace, app.name);
    Some(format!(
        "app {name} can't have a standby yet: its replica {ordinal} runs on {node}, which can't \
         stop it if its workload owner dies (rootless runc has no cgroup to kill), so its \
         writer lease wouldn't hold there; move it to a node that can fence its writer first: \
         relish move {name} --replica {ordinal} --to NODE",
        ordinal = unfenced.ordinal,
        node = unfenced.node_id.0,
    ))
}

/// The leader's memory of the writer leases it granted, this term, and of
/// the failovers it is committing.
///
/// Volatile on purpose, as [`crate::onion::lease::ConsumerContacts`] is: a
/// new leader has granted nothing, so it counts every replica's silence
/// from the moment it took over, and can only fail over later than a leader
/// with full memory would, never sooner.
#[derive(Debug, Clone, Default)]
pub struct WriterContacts {
    granted: TermContacts<Replica, Instant>,
    committing: BTreeSet<Replica>,
    /// The restores this node is activating without their home's fence,
    /// by replica, each refusing its replica's renewals as `committing`
    /// does until its outcome is known (#2114).
    restoring: BTreeMap<Replica, crate::moves::MoveId>,
    /// This term's leader has asked for the write that records a served
    /// recovery hold (#3285), so it doesn't ask on every renewal.
    hold_write_sent: bool,
}

impl WriterContacts {
    /// No term yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Note the current Raft term. A new term forgets every grant and
    /// counts silence from `now`. A failover in flight keeps refusing
    /// renewals until its outcome is known.
    pub fn observe_term(&mut self, term: u64, now: Instant) {
        if self.granted.observe_term(term, now) {
            self.hold_write_sent = false;
        }
    }

    /// Record that `replica` was granted at `now`, to the node the council
    /// places it on. Returns `false`, recording nothing, while a failover
    /// of `replica` is committing: granting it then could hand the old home
    /// a lease the failover is about to stop waiting for.
    pub fn record(&mut self, replica: &Replica, now: Instant) -> bool {
        if self.committing.contains(replica) {
            return false;
        }
        self.granted.record(replica.clone(), now);
        true
    }

    /// How much of a recovered council's grant hold is left at `now`, on
    /// this leader's clock (#3285): [`RECOVERY_GRANT_HOLD`] from when this
    /// leader took over, as a failover's silence counts. `None` when
    /// `recovered` is (the council wasn't recovered, or a leader has served
    /// the hold) or the hold has passed; the whole hold before any term.
    pub fn recovery_hold(
        &self,
        recovered: Option<&RecoveredCouncil>,
        now: Instant,
    ) -> Option<Duration> {
        recovered?;
        let Some(since) = self.granted.leader_since() else {
            return Some(RECOVERY_GRANT_HOLD);
        };
        let held = now.saturating_duration_since(since);
        (held < RECOVERY_GRANT_HOLD).then(|| RECOVERY_GRANT_HOLD - held)
    }

    /// The write that records a served recovery hold failed: report the
    /// hold as served again on the next renewal, so it's written again.
    pub fn hold_write_failed(&mut self) {
        self.hold_write_sent = false;
    }

    /// Whether a failover of `replica` is committing.
    pub fn failing_over(&self, replica: &Replica) -> bool {
        self.committing.contains(replica)
    }

    /// How long `replica` has gone without a grant from this leader:
    /// since its last one, or since this leader took over. Zero before any
    /// term, so nothing fails over before the leader has counted.
    pub fn silence(&self, replica: &Replica, now: Instant) -> Duration {
        self.granted
            .last_heard(replica)
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
    }

    /// [`silence`](Self::silence) for a reader that mustn't start the count:
    /// zero unless these contacts already count in `term`. Only the leader's
    /// own rounds observe a term, since a failover waits from that moment
    /// (review of #3385).
    pub fn silence_in_term(&self, term: u64, replica: &Replica, now: Instant) -> Duration {
        if self.granted.term() == Some(term) {
            self.silence(replica, now)
        } else {
            Duration::ZERO
        }
    }

    /// Start committing a failover of `replica`, if it has been silent for
    /// at least `bound` at `now`, and refuse its renewals from here until
    /// [`finish_failover`](Self::finish_failover). Returns whether the
    /// failover may go ahead.
    ///
    /// The check and the refusal happen in one call, under the lock the
    /// renewal handler holds for its whole answer ([`renew_locked`]), so a
    /// grant can't land between the leader deciding the home is silent and
    /// the leader starting to refuse it. The failover then lets the lock go,
    /// writes the failover and waits until this node has applied it, and
    /// only then calls [`finish_failover`](Self::finish_failover). Until
    /// then every renewal is refused, whatever happens to the write: an
    /// outcome the leader doesn't know (a timeout, a lost leadership) keeps
    /// the refusal until [`PendingFailovers`] learns it.
    pub fn try_begin_failover(&mut self, replica: &Replica, now: Instant, bound: Duration) -> bool {
        if self.committing.contains(replica) || self.silence(replica, now) < bound {
            return false;
        }
        self.committing.insert(replica.clone());
        true
    }

    /// How much longer `replica`'s home may hold its writer lease at
    /// `now` by this leader's count, before a restore that skips its fence
    /// may activate: `bound` (the lease and its margin) less the replica's
    /// silence, or what's left of a recovered council's `hold`, whichever
    /// is longer. Zero once this node is activating it.
    pub fn restore_wait_left(
        &self,
        replica: &Replica,
        now: Instant,
        bound: Duration,
        hold: Option<Duration>,
    ) -> Duration {
        if self.restoring.contains_key(replica) {
            return Duration::ZERO;
        }
        bound
            .saturating_sub(self.silence(replica, now))
            .max(hold.unwrap_or_default())
    }

    /// Whether this leader has granted `replica` a lease since it took
    /// over: its home is renewing.
    pub fn renewed_this_term(&self, replica: &Replica) -> bool {
        self.granted.get(replica).is_some()
    }

    /// Start activating move `id`, a restore of `replica` that skips its
    /// home's fence: if the home's lease has run out by this leader's
    /// count (and no recovered council's `hold` is left), refuse its
    /// renewals from here on and return `Ok`; otherwise how much longer it
    /// may run. The check and the refusal are one step, as
    /// [`try_begin_failover`](Self::try_begin_failover)'s are. A restore
    /// this node is already activating (a write whose outcome it didn't
    /// learn) goes ahead again: its renewals are still refused.
    pub fn try_begin_restore(
        &mut self,
        replica: &Replica,
        id: crate::moves::MoveId,
        now: Instant,
        bound: Duration,
        hold: Option<Duration>,
    ) -> Result<(), Duration> {
        if self.restoring.get(replica) == Some(&id) {
            return Ok(());
        }
        if let Some(hold) = hold.filter(|hold| !hold.is_zero()) {
            return Err(hold);
        }
        if self.restoring.contains_key(replica) || !self.try_begin_failover(replica, now, bound) {
            return Err(self
                .restore_wait_left(replica, now, bound, None)
                .max(Duration::from_millis(1)));
        }
        self.restoring.insert(replica.clone(), id);
        Ok(())
    }

    /// Whether this node is activating a restore of `replica`.
    pub fn restoring(&self, replica: &Replica) -> bool {
        self.restoring.contains_key(replica)
    }

    /// The council answered the activation of `replica`'s restore, applied
    /// or refused: its renewals are answered again, from where the council
    /// now places it.
    pub fn finish_restore(&mut self, replica: &Replica, now: Instant) {
        if self.restoring.remove(replica).is_some() {
            self.finish_failover(replica, now);
        }
    }

    /// End `replica`'s restore fence if `latest`, its latest move in this
    /// node's applied state, says how the restore's activation ended: the
    /// move activated or ended, a newer move replaced it, or it's gone. A
    /// move still before activation keeps it. Applied state only moves
    /// forward, so a fence is never dropped on an old read.
    pub fn settle_restore(
        &mut self,
        replica: &Replica,
        latest: Option<(crate::moves::MoveId, crate::moves::MovePhase)>,
        now: Instant,
    ) {
        let Some(id) = self.restoring.get(replica).copied() else {
            return;
        };
        let pending = latest.is_some_and(|(latest, phase)| {
            latest == id && !phase.past_activation() && !phase.is_finished()
        });
        if !pending {
            self.finish_restore(replica, now);
        }
    }

    /// Settle every restore fence from `phases`, each move's phase in this
    /// node's applied state ([`settle_restore`](Self::settle_restore)).
    pub fn settle_restores(
        &mut self,
        phases: &BTreeMap<crate::moves::MoveId, crate::moves::MovePhase>,
        now: Instant,
    ) {
        let fences: Vec<(Replica, crate::moves::MoveId)> = self
            .restoring
            .iter()
            .map(|(replica, id)| (replica.clone(), *id))
            .collect();
        for (replica, id) in fences {
            let latest = phases.get(&id).map(|phase| (id, *phase));
            self.settle_restore(&replica, latest, now);
        }
    }

    /// The failover of `replica` committed, and this node has applied it,
    /// or it is known never to commit, at `now`. Its silence counts from
    /// now: the new home has been granted nothing yet. Never call this on
    /// an outcome the leader doesn't know: [`PendingFailovers`] holds those.
    pub fn finish_failover(&mut self, replica: &Replica, now: Instant) {
        self.committing.remove(replica);
        self.granted.record(replica.clone(), now);
    }
}

/// What a failover's Raft write came to, as the leader that proposed it saw
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverOutcome {
    /// Committed, and applied on this node.
    Applied,
    /// The council refused it: nothing changed.
    Refused,
    /// The write timed out, or leadership moved while it waited: the entry
    /// may still commit, or may never.
    Unknown,
}

/// How long the leader waits, in the term it proposed a failover in, for
/// one whose outcome it doesn't know before it proposes it again. The
/// change is idempotent, and the replica has been refused renewals the
/// whole time, so a second proposal is as safe as the first; it only
/// covers a write that never reached the log.
pub const RETRY_PENDING_AFTER: Duration = Duration::from_secs(30);

/// One failover whose outcome the leader doesn't know yet.
#[derive(Debug, Clone)]
struct Pending<C> {
    /// The Raft term the leader proposed it in.
    term: u64,
    /// When it was last proposed.
    proposed: Instant,
    /// The change, to propose again.
    change: C,
}

/// The failovers this leader began and doesn't know the outcome of
/// (review of #3263, B).
///
/// A failover's write can time out, or the leader can lose its leadership
/// while it waits, and either way the entry may still commit. Until the
/// leader knows, the replica stays marked as committing in
/// [`WriterContacts`], and every renewal of it is refused: granting the old
/// home a lease now could let it write beside a standby that the entry, once
/// it commits, starts. The outcome is known once this node, proved leader
/// (whose proof waits until its state machine has applied every entry
/// committed before its term), finds the failover applied, or finds it not
/// applied in a later term than the one it was proposed in: an entry from an
/// earlier term that isn't applied by then never will be. A node that isn't
/// leader answers no renewals, so its marks harm nothing while they wait.
#[derive(Debug, Clone)]
pub struct PendingFailovers<C> {
    pending: BTreeMap<Replica, Pending<C>>,
}

impl<C> Default for PendingFailovers<C> {
    fn default() -> Self {
        Self {
            pending: BTreeMap::new(),
        }
    }
}

impl<C: Clone> PendingFailovers<C> {
    /// Whether a failover of `replica` waits for its outcome.
    pub fn is_pending(&self, replica: &Replica) -> bool {
        self.pending.contains_key(replica)
    }

    /// How many failovers wait for their outcome.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether none does.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Settle the write of `change`, a failover of `replica` proposed in
    /// `term`: a known outcome ends the failover's refusals; an unknown one
    /// keeps them, and waits.
    pub fn settle(
        &mut self,
        contacts: &mut WriterContacts,
        replica: &Replica,
        change: C,
        term: u64,
        outcome: FailoverOutcome,
        now: Instant,
    ) {
        match outcome {
            FailoverOutcome::Applied | FailoverOutcome::Refused => {
                self.pending.remove(replica);
                contacts.finish_failover(replica, now);
            }
            FailoverOutcome::Unknown => {
                // A retry of one already waiting keeps the term it was
                // first proposed in: only a later term settles it.
                let term = self.pending.get(replica).map_or(term, |held| held.term);
                self.pending.insert(
                    replica.clone(),
                    Pending {
                        term,
                        proposed: now,
                        change,
                    },
                );
            }
        }
    }

    /// Learn what can be learnt, once this node has just proved it leads in
    /// `term`. `applied` says whether a failover's change is in the state
    /// this node has applied. Each failover found applied, or not applied in
    /// a later term than its own, ends its refusals. Returns the ones of
    /// this term proposed [`RETRY_PENDING_AFTER`] ago or longer, to propose
    /// again.
    pub fn resolve(
        &mut self,
        contacts: &mut WriterContacts,
        term: u64,
        applied: impl Fn(&C) -> bool,
        now: Instant,
    ) -> Vec<(Replica, C)> {
        let mut retry = Vec::new();
        let mut known = Vec::new();
        for (replica, pending) in &mut self.pending {
            if applied(&pending.change) || term > pending.term {
                known.push(replica.clone());
            } else if now.saturating_duration_since(pending.proposed) >= RETRY_PENDING_AFTER {
                pending.proposed = now;
                retry.push((replica.clone(), pending.change.clone()));
            }
        }
        for replica in known {
            self.pending.remove(&replica);
            contacts.finish_failover(&replica, now);
        }
        retry
    }
}

/// A node's renewal of the writer leases on the protected replicas the
/// council places on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterRenewRequest {
    /// The node asking.
    pub node_id: String,
    /// Each replica it asks for, at the epoch it was placed at.
    pub replicas: Vec<ReplicaGrant>,
    /// The newest council recovery epoch this Bun has had an answer from
    /// (#3294); 0 before any, or after no recovery. A leader whose own is
    /// older refuses every replica.
    pub recovery_epoch: u64,
}

/// One replica the leader didn't grant, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterRefused {
    /// The replica.
    pub replica: Replica,
    /// Why.
    pub refusal: WriterRefusal,
}

/// The leader's answer to a renewal. A replica in `granted` holds its lease
/// until [`LEASE`] after the node *sent* the request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterRenewAnswer {
    /// The replicas granted, at the epoch asked.
    pub granted: Vec<ReplicaGrant>,
    /// The replicas refused.
    pub refused: Vec<WriterRefused>,
    /// The recovery epoch of the leader's council (#3294). A node that has
    /// had an answer from a newer council ignores this one.
    pub recovery_epoch: u64,
}

/// Why Bun won't start a protected replica.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StartRefusal {
    /// The council hasn't told this Bun that it places the replica here,
    /// at an epoch, since it started.
    #[error("{0} is standby-protected and this node hasn't been placed it since Bun started")]
    NotPlaced(Replica),
    /// No grant, or none that runs long enough.
    #[error("{replica} is standby-protected and has no writer lease to start under ({detail})")]
    NoLease {
        /// The replica.
        replica: Replica,
        /// What the book holds.
        detail: String,
    },
}

/// One protected replica this node renews, and its lease.
#[derive(Debug, Clone, Copy)]
struct BookEntry {
    epoch: u64,
    lease: Option<WriterLease>,
    /// The council places it here. `false` for a replica the placement
    /// poll has just taken away while its lease still runs: Bun asks for it
    /// once more, so that a failover's refusal still reaches its owner.
    placed: bool,
    /// [`LeaseBook::take_lapsed`] has returned this lease's end (#3352).
    /// A grant clears it.
    lapse_noted: bool,
}

/// Bun's copy of its writer leases, in memory, for this Bun process.
///
/// The placement reconciler says which protected replicas the council
/// places here ([`LeaseBook::place`]), the renewal loop applies the
/// leader's answers ([`LeaseBook::apply`]), and every start of a protected
/// replica asks for a lease to start under ([`LeaseBook::start_lease`]). A
/// fresh Bun knows nothing, so it starts nothing protected until the
/// council has placed the replica and granted it: never from a checkpoint
/// alone.
///
/// It also remembers the newest council recovery epoch it has had an answer
/// from (#3294), and ignores every answer from an older council: after
/// `relish council recover --force` with the old majority only cut off, the
/// old council still has quorum and still grants, and a node that reaches
/// both must take its leases from the new one only.
#[derive(Debug, Default)]
pub struct LeaseBook {
    entries: Mutex<BTreeMap<Replica, BookEntry>>,
    /// Taken before `entries` whenever both are held.
    recovery_epoch: Mutex<u64>,
}

impl LeaseBook {
    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<Replica, BookEntry>> {
        // A panic while holding this lock leaves the map whole: every
        // change is one insert, update or remove.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The newest council recovery epoch this book has had an answer from.
    pub fn recovery_epoch(&self) -> u64 {
        *self.recovery_epoch_lock()
    }

    /// Raise the newest council recovery epoch to `epoch`, if it's newer:
    /// what an earlier Bun on this boot had seen (#3313).
    pub fn note_recovery_epoch(&self, epoch: u64) {
        let mut newest = self.recovery_epoch_lock();
        *newest = (*newest).max(epoch);
    }

    fn recovery_epoch_lock(&self) -> std::sync::MutexGuard<'_, u64> {
        // A plain number: a panic can't leave it half-written.
        self.recovery_epoch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The protected replicas the council places here now, at their
    /// epochs, as of boot-clock time `now_ns`.
    ///
    /// A replica placed at a newer epoch starts again with no lease; an
    /// older epoch than the one held is taken as a stale answer and changes
    /// nothing here. If the council really went back, the leader's next
    /// refusal says so, and [`apply`](Self::apply) follows it.
    /// A replica no longer placed here, whose lease still runs, stays in
    /// the next renewal, unplaced: the placement poll can beat the renewal
    /// to the news of a failover, and the failover's refusal is what kills
    /// the old home at once (#3251). It goes once an answer names it, or
    /// once its lease has run out.
    pub fn place(&self, placed: &BTreeMap<Replica, u64>, now_ns: u64) {
        let mut entries = self.entries();
        entries.retain(|replica, entry| {
            if placed.contains_key(replica) {
                return true;
            }
            entry.placed = false;
            entry.lease.is_some_and(|lease| now_ns < lease.expires_ns)
        });
        for (replica, epoch) in placed {
            let fresh = BookEntry {
                epoch: *epoch,
                lease: None,
                placed: true,
                lapse_noted: false,
            };
            let entry = entries.entry(replica.clone()).or_insert(fresh);
            if *epoch > entry.epoch {
                *entry = fresh;
            } else if *epoch == entry.epoch {
                entry.placed = true;
            }
        }
    }

    /// The replicas to renew, at the epochs they were placed at: every one
    /// placed here, and every one just taken away whose lease still runs.
    pub fn renewals(&self) -> Vec<ReplicaGrant> {
        self.entries()
            .iter()
            .map(|(replica, entry)| ReplicaGrant {
                replica: replica.clone(),
                epoch: entry.epoch,
            })
            .collect()
    }

    /// Whether every protected replica placed here holds a lease valid at
    /// `now_ns`.
    pub fn all_leased(&self, now_ns: u64) -> bool {
        self.entries()
            .values()
            .filter(|entry| entry.placed)
            .all(|entry| {
                entry
                    .lease
                    .is_some_and(|lease| lease.allows(entry.epoch, now_ns, STOP_BUDGET))
            })
    }

    /// Apply a grant for a renewal sent at `sent_ns`. Returns the lease if
    /// the grant is for a replica placed here, at its epoch.
    pub fn grant(&self, replica: &Replica, epoch: u64, sent_ns: u64) -> Option<WriterLease> {
        let recovery_epoch = *self.recovery_epoch_lock();
        self.grant_from(replica, epoch, sent_ns, recovery_epoch)
    }

    /// [`LeaseBook::grant`], from a council at `recovery_epoch`, which the
    /// caller has checked is the newest this book has seen.
    fn grant_from(
        &self,
        replica: &Replica,
        epoch: u64,
        sent_ns: u64,
        recovery_epoch: u64,
    ) -> Option<WriterLease> {
        let mut entries = self.entries();
        let entry = entries.get_mut(replica)?;
        if !entry.placed || entry.epoch != epoch {
            return None;
        }
        let lease = WriterLease {
            recovery_epoch,
            ..WriterLease::grant(entry.lease, epoch, sent_ns, LEASE)
        };
        entry.lease = Some(lease);
        entry.lapse_noted = false;
        Some(lease)
    }

    /// The leases held here that no longer let their replica run at
    /// `now_ns`, each once until a grant renews it: their owners stop
    /// them now (#3352). A lease a refusal dropped isn't one of them.
    /// A grant that lands already past its stop moment is noted again,
    /// once per such answer; only a Bun stalled between a renewal and its
    /// answer gets one, since a request gives up after two seconds (#3359).
    pub fn take_lapsed(&self, now_ns: u64) -> Vec<LeasePush> {
        let mut lapsed = Vec::new();
        for (replica, entry) in self.entries().iter_mut() {
            let Some(lease) = entry.lease else { continue };
            if entry.lapse_noted || lease.allows(entry.epoch, now_ns, STOP_BUDGET) {
                continue;
            }
            entry.lapse_noted = true;
            lapsed.push(LeasePush::Lapsed {
                replica: replica.clone(),
                lease,
            });
        }
        lapsed
    }

    /// When the next lease held here, not yet noted as lapsed, reaches the
    /// moment its owner stops its replica, if any does.
    pub fn next_stop_ns(&self) -> Option<u64> {
        self.entries()
            .values()
            .filter(|entry| !entry.lapse_noted)
            .filter_map(|entry| entry.lease)
            .map(|lease| lease.expires_ns.saturating_sub(nanos(STOP_BUDGET)))
            .min()
    }

    /// Drop `replica`'s lease: the leader said it's failing over. It stays
    /// placed if it was, so a later grant at its epoch can lease it again.
    pub fn revoke(&self, replica: &Replica) {
        if let Some(entry) = self.entries().get_mut(replica) {
            entry.lease = None;
        }
    }

    /// Apply the leader's answer to a renewal Bun sent at `sent_ns`, and
    /// return what the workload owners must be told.
    ///
    /// Every refusal drops the book's lease, so nothing starts the replica
    /// here again until a grant. A refusal that says the replica is
    /// failing over, or has, also revokes the running one's lease at once,
    /// placed here or just taken away: a home that wakes from a frozen VM
    /// with time left on its own clock stops at its next renewal, not when
    /// that time runs out (#3251). Any other refusal leaves the running
    /// replica to the reconciler's graceful stop, which the lease nobody
    /// renews still bounds. A refusal naming a lower epoch than the one
    /// held means the council went back, and the book follows it.
    ///
    /// `not_protected` drops the lease too, on purpose. It means the app no
    /// longer has a standby, so the reconciler's next pass takes the replica
    /// out of the book and nothing needs a lease to start it again. The
    /// instance that's running keeps the lease its owner holds, which nobody
    /// renews now, so it stops when that runs out and Bun starts it again
    /// without one: one restart, as declaring the standby cost one. In the
    /// moment between the leader's spec changing and the node's poll, the
    /// refusal is transient, and a restart then waits a poll for its
    /// placement.
    ///
    /// An answer from a council older than one this book has had an answer
    /// from changes nothing at all (#3294): that council was replaced by a
    /// recovery, and only cut off from the new one. A lease it granted
    /// isn't revoked; nobody extends it, so it runs out.
    pub fn apply(&self, answer: &WriterRenewAnswer, sent_ns: u64) -> Vec<LeasePush> {
        // Held to the end, so two answers can't interleave around it.
        let mut newest = self.recovery_epoch_lock();
        if answer.recovery_epoch < *newest {
            return Vec::new();
        }
        *newest = answer.recovery_epoch;
        let mut pushes = Vec::new();
        for granted in &answer.granted {
            if let Some(lease) = self.grant_from(
                &granted.replica,
                granted.epoch,
                sent_ns,
                answer.recovery_epoch,
            ) {
                pushes.push(LeasePush::Extend {
                    replica: granted.replica.clone(),
                    lease,
                });
            }
        }
        for refused in &answer.refused {
            let mut entries = self.entries();
            let Some(entry) = entries.get_mut(&refused.replica) else {
                continue;
            };
            // Any refusal ends the lease here: a restart mustn't start the
            // replica again on a node the leader just said isn't its home.
            // Only a failover's also kills the running one at once.
            entry.lease = None;
            // An epoch below the one held means the council went back
            // (`relish council recover --force`, a restore): follow it, or
            // the placement poll's lower epoch would look stale for ever.
            if let WriterRefusal::EpochMoved { asked, current } = refused.refusal
                && asked == entry.epoch
                && current < asked
            {
                entry.epoch = current;
            }
            if refused.refusal.revokes() {
                pushes.push(LeasePush::Revoke {
                    replica: refused.replica.clone(),
                });
            }
        }
        // A replica taken away has had its last word.
        let answered: BTreeSet<&Replica> = answer
            .granted
            .iter()
            .map(|granted| &granted.replica)
            .chain(answer.refused.iter().map(|refused| &refused.replica))
            .collect();
        self.entries()
            .retain(|replica, entry| entry.placed || !answered.contains(replica));
        pushes
    }

    /// Whether a replica of `app` placed here holds a lease that lets it
    /// run at `now_ns`: what a scheduled snapshot of the app's volumes
    /// needs, so that a home cut off from the cluster stops taking them
    /// when it stops writing (#3367).
    pub fn leases_app(&self, app: &AppId, now_ns: u64) -> bool {
        self.entries().iter().any(|(replica, entry)| {
            &replica.app == app
                && entry.placed
                && entry
                    .lease
                    .is_some_and(|lease| lease.allows(entry.epoch, now_ns, STOP_BUDGET))
        })
    }

    /// Whether `replica` is protected and placed here.
    pub fn is_placed(&self, replica: &Replica) -> bool {
        self.entries()
            .get(replica)
            .is_some_and(|entry| entry.placed)
    }

    /// The lease to start `replica` under at `now_ns`, if one allows a
    /// start at the epoch it's placed at.
    pub fn start_lease(&self, replica: &Replica, now_ns: u64) -> Result<WriterLease, StartRefusal> {
        let entries = self.entries();
        let entry = entries
            .get(replica)
            .filter(|entry| entry.placed)
            .ok_or_else(|| StartRefusal::NotPlaced(replica.clone()))?;
        Self::lease_of(replica, entry, now_ns)
    }

    /// The lease a start of `replica` that has already launched still runs
    /// under at `now_ns` (#3352, #3359): its check, once the workload's
    /// owner runs, that no revoke slipped past it.
    ///
    /// Unlike [`start_lease`](Self::start_lease), a replica the last
    /// placement poll left out still has its lease here while the book
    /// keeps its entry. A poll can leave a replica out for a pass while the
    /// leader still grants it, and killing the start then would cost a
    /// restart for nothing. Nothing the leader said has ended that lease:
    /// any refusal drops it, and any answer that names the replica while
    /// it's left out takes it out of the book. Its owner still stops the
    /// workload when the lease runs out, as it always does.
    ///
    /// This spares a left-out start only if no renewal answer lands in the
    /// gap. An answer that does, even a grant, takes the unplaced entry out
    /// of the book, and the next poll places it again with no lease, so
    /// this refuses and the start is killed: conservative, not unsafe. The
    /// start's retry brings it back once a grant arrives.
    pub fn confirm_lease(
        &self,
        replica: &Replica,
        now_ns: u64,
    ) -> Result<WriterLease, StartRefusal> {
        let entries = self.entries();
        let entry = entries
            .get(replica)
            .ok_or_else(|| StartRefusal::NotPlaced(replica.clone()))?;
        Self::lease_of(replica, entry, now_ns)
    }

    fn lease_of(
        replica: &Replica,
        entry: &BookEntry,
        now_ns: u64,
    ) -> Result<WriterLease, StartRefusal> {
        match entry.lease {
            Some(lease) if lease.allows(entry.epoch, now_ns, STOP_BUDGET) => Ok(lease),
            Some(lease) => Err(StartRefusal::NoLease {
                replica: replica.clone(),
                detail: if lease.epoch != entry.epoch {
                    format!("its lease is for epoch {}", lease.epoch)
                } else {
                    "its lease runs out too soon".into()
                },
            }),
            None => Err(StartRefusal::NoLease {
                replica: replica.clone(),
                detail: "the leader hasn't granted one yet".into(),
            }),
        }
    }
}

/// This Bun process's lease book.
///
/// One per process, like the boot clock it's measured on: the reconciler,
/// the renewal loop and every runtime start share it, and none of them
/// holds its lock across an `.await`.
pub fn book() -> &'static LeaseBook {
    static BOOK: OnceLock<LeaseBook> = OnceLock::new();
    BOOK.get_or_init(LeaseBook::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;

    const SECOND: u64 = 1_000_000_000;

    fn replica(ordinal: u32) -> Replica {
        Replica {
            app: AppId::new("db", "default"),
            ordinal,
        }
    }

    #[test]
    fn the_parameters_meet_the_spikes_bounds() {
        // The margin covers the drift the design assumes, and more.
        assert!(required_margin(LEASE, MAX_DRIFT_PPM) <= MARGIN);
        assert!(required_margin(LEASE, 142_000) <= MARGIN);
        assert!(required_margin(LEASE, 143_000) > MARGIN);
        // The lease costs no downtime: gossip's wait hides it.
        assert!(SILENCE_BEFORE_FAILOVER <= FAILOVER_AFTER);
        assert_eq!(SILENCE_BEFORE_FAILOVER, LEASE + MARGIN);
        // The kill comes after the stop, and both before expiry.
        assert!(KILL_BUDGET < STOP_BUDGET);
        assert!(OWNER_CHECK_EVERY < KILL_BUDGET);
        // Six renewals per lease, and a retry well inside one.
        assert_eq!(LEASE.as_secs() / RENEW_EVERY.as_secs(), 6);
        assert!(RETRY_EVERY < RENEW_EVERY);
    }

    #[test]
    fn the_margin_bound_is_the_spikes() {
        // 60 s at 1%: 1.2 s, rounded up; at 10%: 13.3 s.
        assert_eq!(
            required_margin(LEASE, 10_000),
            Duration::from_nanos(1_212_121_213)
        );
        assert_eq!(
            required_margin(LEASE, 100_000).as_millis(),
            13_333,
            "60 s at 10% drift"
        );
        assert_eq!(required_margin(LEASE, 0), Duration::ZERO);
    }

    #[test]
    fn a_grant_runs_from_the_send_and_never_shortens_a_lease() {
        let lease = WriterLease::grant(None, 3, 100 * SECOND, LEASE);
        assert_eq!(lease.expires_ns, 160 * SECOND);
        // A slow answer to an older renewal lands after a newer one.
        let lease = WriterLease::grant(Some(lease), 3, 90 * SECOND, LEASE);
        assert_eq!(lease.expires_ns, 160 * SECOND);
        let lease = WriterLease::grant(Some(lease), 3, 110 * SECOND, LEASE);
        assert_eq!(lease.expires_ns, 170 * SECOND);
    }

    #[test]
    fn an_older_epochs_grant_never_replaces_a_newer_one() {
        let newer = WriterLease::grant(None, 4, 100 * SECOND, LEASE);
        let after = WriterLease::grant(Some(newer), 3, 200 * SECOND, LEASE);
        assert_eq!(after, newer);
        // A newer epoch's grant replaces an older lease outright.
        let newest = WriterLease::grant(Some(newer), 5, 50 * SECOND, LEASE);
        assert_eq!(
            newest,
            WriterLease {
                epoch: 5,
                expires_ns: 110 * SECOND,
                recovery_epoch: 0,
            }
        );
    }

    #[test]
    fn a_lease_allows_only_its_epoch_and_only_before_the_stop_budget() {
        let lease = at(2, 100 * SECOND);
        assert!(lease.allows(2, 89 * SECOND, STOP_BUDGET));
        assert!(!lease.allows(2, 90 * SECOND, STOP_BUDGET));
        assert!(!lease.allows(1, 10 * SECOND, STOP_BUDGET));
        assert!(!lease.allows(3, 10 * SECOND, STOP_BUDGET));
    }

    fn at(epoch: u64, expires_ns: u64) -> WriterLease {
        WriterLease {
            epoch,
            expires_ns,
            recovery_epoch: 0,
        }
    }

    #[test]
    fn the_owner_stops_ten_seconds_early_and_kills_five_seconds_early() {
        let mut lease = OwnerLease::new(at(2, 100 * SECOND));
        assert_eq!(
            lease.verdict(10 * SECOND),
            OwnerVerdict::Run {
                look_by_ns: 11 * SECOND
            }
        );
        assert_eq!(
            lease.verdict(89_500_000_000),
            OwnerVerdict::Run {
                look_by_ns: 90 * SECOND
            }
        );
        assert_eq!(
            lease.verdict(90 * SECOND),
            OwnerVerdict::Stop {
                kill_at_ns: 95 * SECOND
            }
        );
        assert_eq!(lease.verdict(95 * SECOND), OwnerVerdict::Kill);
        // Found already past: killed at once, no grace.
        assert_eq!(lease.verdict(500 * SECOND), OwnerVerdict::Kill);
        // An extension never shortens it.
        assert_eq!(lease.extend(at(2, 50 * SECOND)), Ok(100 * SECOND));
        assert_eq!(lease.extend(at(2, 130 * SECOND)), Ok(130 * SECOND));
        assert!(matches!(
            lease.verdict(95 * SECOND),
            OwnerVerdict::Run { .. }
        ));
        // A revoked lease kills at once, and no late grant revives it.
        lease.revoke();
        assert_eq!(lease.verdict(95 * SECOND), OwnerVerdict::Kill);
        assert_eq!(lease.extend(at(2, 1_000 * SECOND)), Ok(0));
        assert_eq!(lease.verdict(95 * SECOND), OwnerVerdict::Kill);
    }

    #[test]
    fn the_owner_takes_extensions_only_for_its_own_epoch() {
        let mut lease = OwnerLease::new(at(2, 100 * SECOND));
        // A grant for the replica at another epoch is for another
        // instance of it, before a move or after a failover.
        assert_eq!(
            lease.extend(at(3, 500 * SECOND)),
            Err(ExtendRefusal::WrongEpoch {
                held: 2,
                offered: 3
            })
        );
        assert_eq!(
            lease.extend(at(1, 500 * SECOND)),
            Err(ExtendRefusal::WrongEpoch {
                held: 2,
                offered: 1
            })
        );
        assert_eq!(lease.expires_ns(), 100 * SECOND);
    }

    #[test]
    fn a_lease_that_starts_near_zero_never_underflows() {
        let lease = OwnerLease::new(at(0, 3 * SECOND));
        assert_eq!(lease.verdict(0), OwnerVerdict::Kill);
    }

    fn view(dead: Option<u64>, silence: u64) -> FailoverView {
        FailoverView {
            home_dead_for: dead.map(Duration::from_secs),
            home_silence: Duration::from_secs(silence),
            quorum: true,
            standby_ready: true,
        }
    }

    #[test]
    fn failover_waits_for_every_condition() {
        let timings = FailoverTimings::default();
        assert!(should_fail_over(&view(Some(120), 80), &timings));
        assert!(!should_fail_over(&view(Some(119), 500), &timings));
        assert!(!should_fail_over(&view(None, 500), &timings));
        assert!(
            !should_fail_over(&view(Some(500), 79), &timings),
            "the lease plus its margin, not the lease alone"
        );
        let no_quorum = FailoverView {
            quorum: false,
            ..view(Some(500), 500)
        };
        assert!(!should_fail_over(&no_quorum, &timings));
        let no_cut = FailoverView {
            standby_ready: false,
            ..view(Some(500), 500)
        };
        assert!(!should_fail_over(&no_cut, &timings));
    }

    fn node(name: &str) -> NodeId {
        NodeId(name.into())
    }

    #[test]
    fn the_leader_grants_only_the_placed_home_at_its_epoch() {
        let placed = PlacementView {
            home: Some(node("n1")),
            epoch: 4,
            protected: true,
            failed_over_at: None,
            latest_move: None,
        };
        assert_eq!(grant_decision(&placed, &node("n1"), 4), Ok(()));
        assert_eq!(
            grant_decision(&placed, &node("n2"), 4),
            Err(WriterRefusal::NotPlacedHere)
        );
        assert_eq!(
            grant_decision(&placed, &node("n1"), 3),
            Err(WriterRefusal::EpochMoved {
                asked: 3,
                current: 4
            })
        );
        let unprotected = PlacementView {
            protected: false,
            ..placed
        };
        assert_eq!(
            grant_decision(&unprotected, &node("n1"), 4),
            Err(WriterRefusal::NotProtected)
        );
        let unplaced = PlacementView {
            home: None,
            epoch: 4,
            protected: true,
            failed_over_at: None,
            latest_move: None,
        };
        assert_eq!(
            grant_decision(&unplaced, &node("n1"), 4),
            Err(WriterRefusal::NotPlacedHere)
        );
    }

    #[test]
    fn the_old_home_of_a_failover_is_told_so_and_only_that_revokes() {
        // n2 took the replica over at epoch 5; n1, the old home, renews
        // at the epoch it had.
        let failed_over = PlacementView {
            home: Some(node("n2")),
            epoch: 5,
            protected: true,
            failed_over_at: Some(5),
            latest_move: None,
        };
        let refusal = grant_decision(&failed_over, &node("n1"), 4).unwrap_err();
        assert_eq!(
            refusal,
            WriterRefusal::FailedOver {
                asked: 4,
                current: 5
            }
        );
        assert!(refusal.revokes());
        // The new home is granted as usual.
        assert_eq!(grant_decision(&failed_over, &node("n2"), 5), Ok(()));
        // A replica scaled in or moved away by a planned move is stopped
        // by the reconciler, with its grace: those refusals don't revoke.
        let moved = PlacementView {
            failed_over_at: None,
            latest_move: None,
            ..failed_over
        };
        let refusal = grant_decision(&moved, &node("n1"), 4).unwrap_err();
        assert_eq!(refusal, WriterRefusal::NotPlacedHere);
        assert!(!refusal.revokes());
    }

    #[test]
    fn a_new_leader_counts_silence_from_its_own_takeover() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        assert_eq!(contacts.silence(&replica(0), start), Duration::ZERO);
        contacts.observe_term(3, start);
        assert!(contacts.record(&replica(0), start));
        let later = start + Duration::from_secs(70);
        assert_eq!(
            contacts.silence(&replica(0), later),
            Duration::from_secs(70)
        );
        // A new leader trusts no silence it didn't see.
        contacts.observe_term(4, later);
        assert_eq!(contacts.silence(&replica(0), later), Duration::ZERO);
        assert_eq!(
            contacts.silence(&replica(0), later + SILENCE_BEFORE_FAILOVER),
            SILENCE_BEFORE_FAILOVER
        );
    }

    #[test]
    fn renewals_are_refused_while_a_failover_commits() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        // Not silent long enough: no failover starts.
        assert!(!contacts.try_begin_failover(&replica(0), start, SILENCE_BEFORE_FAILOVER));
        assert!(!contacts.failing_over(&replica(0)));
        let silent = start + SILENCE_BEFORE_FAILOVER;
        assert!(contacts.try_begin_failover(&replica(0), silent, SILENCE_BEFORE_FAILOVER));
        assert!(contacts.failing_over(&replica(0)));
        // One failover at a time.
        assert!(!contacts.try_begin_failover(&replica(0), silent, SILENCE_BEFORE_FAILOVER));
        assert!(!contacts.record(&replica(0), start));
        // Another replica isn't held up.
        assert!(contacts.record(&replica(1), start));
        // A new term doesn't end a failover in flight.
        contacts.observe_term(2, start);
        assert!(contacts.failing_over(&replica(0)));
        let done = silent + Duration::from_secs(5);
        contacts.finish_failover(&replica(0), done);
        assert!(!contacts.failing_over(&replica(0)));
        // The new home's silence counts from the failover.
        assert_eq!(
            contacts.silence(&replica(0), done + Duration::from_secs(1)),
            Duration::from_secs(1)
        );
        assert!(contacts.record(&replica(0), done));
    }

    #[test]
    fn the_leader_answers_each_replica_and_records_only_grants() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        let home = |epoch| PlacementView {
            home: Some(node("n1")),
            epoch,
            protected: true,
            failed_over_at: None,
            latest_move: None,
        };
        let asked = |ordinal, epoch| ReplicaGrant {
            replica: replica(ordinal),
            epoch,
        };
        assert!(contacts.try_begin_failover(&replica(2), start, Duration::ZERO));
        let now = start + Duration::from_secs(30);
        let answer = answer_renewal(
            &[
                (asked(0, 1), home(1)),
                (asked(1, 1), home(2)),
                (asked(2, 1), home(1)),
            ],
            &node("n1"),
            &mut contacts,
            now,
            None,
            RecoveryEpochs::default(),
        );
        assert_eq!(answer.granted, vec![asked(0, 1)]);
        assert_eq!(
            answer
                .refused
                .iter()
                .map(|refused| refused.refusal.clone())
                .collect::<Vec<_>>(),
            vec![
                WriterRefusal::EpochMoved {
                    asked: 1,
                    current: 2
                },
                WriterRefusal::FailingOver
            ]
        );
        assert_eq!(contacts.silence(&replica(0), now), Duration::ZERO);
        // A refused replica's silence still runs from the takeover.
        assert_eq!(contacts.silence(&replica(1), now), Duration::from_secs(30));
    }

    fn recovered() -> Option<RecoveredCouncil> {
        Some(RecoveredCouncil {
            recovery_epoch: 3,
            at_unix_ms: 1_800_000_000_000,
        })
    }

    fn placed_home() -> PlacementView {
        PlacementView {
            home: Some(node("n1")),
            epoch: 1,
            protected: true,
            failed_over_at: None,
            latest_move: None,
        }
    }

    /// #3285: a council recovered from a backup or with `--force` doesn't
    /// know what the lost council granted, so its leader holds every grant
    /// for one lease plus the margin from its own takeover. The refusal
    /// says why and doesn't revoke; after the hold, the home is granted.
    #[test]
    fn a_recovered_council_holds_every_grant_until_a_lease_and_margin_have_passed() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        let asked = ReplicaGrant {
            replica: replica(0),
            epoch: 1,
        };
        let early = start + Duration::from_secs(30);
        let hold = contacts_hold(&contacts, recovered(), early);
        let answer = answer_renewal(
            &[(asked.clone(), placed_home())],
            &node("n1"),
            &mut contacts,
            early,
            hold,
            RecoveryEpochs::default(),
        );
        assert!(answer.granted.is_empty());
        let refusal = &answer.refused[0].refusal;
        assert_eq!(
            refusal,
            &WriterRefusal::RecoveryHold {
                remaining_ms: (RECOVERY_GRANT_HOLD - Duration::from_secs(30)).as_millis() as u64
            }
        );
        assert!(!refusal.revokes());
        assert!(refusal.to_string().contains("recovered"), "{refusal}");
        // A held renewal isn't a grant: silence still runs from the takeover.
        assert_eq!(
            contacts.silence(&replica(0), early),
            Duration::from_secs(30)
        );

        let just_before = start + RECOVERY_GRANT_HOLD - Duration::from_millis(1);
        assert!(contacts_hold(&contacts, recovered(), just_before).is_some());
        let served = start + RECOVERY_GRANT_HOLD;
        assert_eq!(contacts_hold(&contacts, recovered(), served), None);
        let answer = answer_renewal(
            &[(asked.clone(), placed_home())],
            &node("n1"),
            &mut contacts,
            served,
            None,
            RecoveryEpochs::default(),
        );
        assert_eq!(answer.granted, vec![asked]);
    }

    fn contacts_hold(
        contacts: &WriterContacts,
        recovered: Option<RecoveredCouncil>,
        now: Instant,
    ) -> Option<Duration> {
        contacts.recovery_hold(recovered.as_ref(), now)
    }

    /// #3285: a new leader of a recovered council whose hold isn't served
    /// yet holds again from its own takeover: it can't know how long its
    /// predecessor held.
    #[test]
    fn a_new_leader_of_a_recovered_council_holds_from_its_own_takeover() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        let takeover = start + Duration::from_secs(70);
        contacts.observe_term(2, takeover);
        assert_eq!(
            contacts_hold(&contacts, recovered(), start + RECOVERY_GRANT_HOLD),
            Some(Duration::from_secs(70))
        );
        assert_eq!(
            contacts_hold(&contacts, recovered(), takeover + RECOVERY_GRANT_HOLD),
            None
        );
        // Before any term, the whole hold is still ahead.
        assert_eq!(
            contacts_hold(&WriterContacts::new(), recovered(), start),
            Some(RECOVERY_GRANT_HOLD)
        );
    }

    /// #3285: a council that was never recovered, or whose hold was served,
    /// grants at once after an ordinary leader change.
    #[test]
    fn a_normal_leader_change_holds_no_grant() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        contacts.observe_term(2, start + Duration::from_secs(1));
        assert_eq!(
            contacts_hold(&contacts, None, start + Duration::from_secs(1)),
            None
        );
        let asked = ReplicaGrant {
            replica: replica(0),
            epoch: 1,
        };
        let answer = answer_renewal(
            &[(asked.clone(), placed_home())],
            &node("n1"),
            &mut contacts,
            start + Duration::from_secs(1),
            None,
            RecoveryEpochs::default(),
        );
        assert_eq!(answer.granted, vec![asked]);
    }

    /// #3285: the hold refuses only what would have been granted. The old
    /// home of a failover is still told so, and that still revokes.
    #[test]
    fn the_hold_never_hides_a_failover() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        let failed_over = PlacementView {
            home: Some(node("n2")),
            epoch: 2,
            protected: true,
            failed_over_at: Some(2),
            latest_move: None,
        };
        let answer = answer_renewal(
            &[(
                ReplicaGrant {
                    replica: replica(0),
                    epoch: 1,
                },
                failed_over,
            )],
            &node("n1"),
            &mut contacts,
            start,
            Some(RECOVERY_GRANT_HOLD),
            RecoveryEpochs::default(),
        );
        assert_eq!(
            answer.refused[0].refusal,
            WriterRefusal::FailedOver {
                asked: 1,
                current: 2
            }
        );
    }

    /// #3285: the renewal path tells the handler when a recovered council's
    /// hold is over, so it can clear the record; never while it holds, and
    /// never for a council that wasn't recovered.
    #[tokio::test]
    async fn the_renewal_says_when_the_recovery_hold_is_served() {
        let contacts = tokio::sync::Mutex::new(WriterContacts::new());
        let renewed = renew_locked(
            &contacts,
            1,
            &node("n1"),
            &asked_at_1(),
            recovered().as_ref(),
            RecoveryEpochs::default(),
            || async { vec![placed_home()] },
        )
        .await;
        assert!(renewed.answer.granted.is_empty());
        assert_eq!(renewed.hold_served, None);

        // The same term, its takeover a hold ago.
        let takeover = Instant::now() - RECOVERY_GRANT_HOLD;
        let contacts = tokio::sync::Mutex::new(WriterContacts::new());
        contacts.lock().await.observe_term(1, takeover);
        let renewed = renew_locked(
            &contacts,
            1,
            &node("n1"),
            &asked_at_1(),
            recovered().as_ref(),
            RecoveryEpochs::default(),
            || async { vec![placed_home()] },
        )
        .await;
        assert_eq!(renewed.answer.granted, asked_at_1());
        assert_eq!(renewed.hold_served, Some(3));

        let renewed = renew_locked(
            &contacts,
            1,
            &node("n1"),
            &asked_at_1(),
            None,
            RecoveryEpochs::default(),
            || async { vec![placed_home()] },
        )
        .await;
        assert_eq!(renewed.hold_served, None);
    }

    /// #3293 review: the served hold is reported once per term, so the
    /// handler writes it once rather than on every renewal until it
    /// applies; a write that failed is reported again.
    #[tokio::test]
    async fn the_served_hold_is_reported_once_unless_its_write_failed() {
        let takeover = Instant::now() - RECOVERY_GRANT_HOLD;
        let contacts = tokio::sync::Mutex::new(WriterContacts::new());
        contacts.lock().await.observe_term(1, takeover);
        let (home, asked, recovered) = (node("n1"), asked_at_1(), recovered());
        let renew = |term| {
            renew_locked(
                &contacts,
                term,
                &home,
                &asked,
                recovered.as_ref(),
                RecoveryEpochs::default(),
                || async { vec![placed_home()] },
            )
        };
        assert_eq!(renew(1).await.hold_served, Some(3));
        let again = renew(1).await;
        assert_eq!(again.answer.granted, asked_at_1());
        assert_eq!(again.hold_served, None);
        contacts.lock().await.hold_write_failed();
        assert_eq!(renew(1).await.hold_served, Some(3));
        // A new term reports it again: the old term's write may be lost.
        contacts.lock().await.observe_term(2, takeover);
        assert_eq!(renew(2).await.hold_served, Some(3));
    }

    /// A failover as the leader runs it: the silence check and the refusal
    /// start together under the lock, the lock goes while the write commits
    /// (`write` long), and the failover ends under the lock once it's
    /// applied (review of #3263, A).
    async fn fail_over(
        contacts: &tokio::sync::Mutex<WriterContacts>,
        placement: &std::sync::Mutex<PlacementView>,
        bound: Duration,
        write: Duration,
    ) -> bool {
        if !contacts
            .lock()
            .await
            .try_begin_failover(&replica(0), Instant::now(), bound)
        {
            return false;
        }
        tokio::time::sleep(write).await;
        *placement.lock().unwrap() = PlacementView {
            home: Some(node("n2")),
            epoch: 2,
            protected: true,
            failed_over_at: Some(2),
            latest_move: None,
        };
        contacts
            .lock()
            .await
            .finish_failover(&replica(0), Instant::now());
        true
    }

    fn placed_on_n1() -> std::sync::Arc<std::sync::Mutex<PlacementView>> {
        std::sync::Arc::new(std::sync::Mutex::new(PlacementView {
            home: Some(node("n1")),
            epoch: 1,
            protected: true,
            failed_over_at: None,
            latest_move: None,
        }))
    }

    fn asked_at_1() -> Vec<ReplicaGrant> {
        vec![ReplicaGrant {
            replica: replica(0),
            epoch: 1,
        }]
    }

    /// Review of #3263: a renewal that read the placement, then waited
    /// while a failover committed, granted the old home from what it had
    /// read. Now the read happens under the lock a failover holds, so the
    /// two never interleave. Here the renewal reads first: the failover
    /// waits for it, and then finds the home just renewed.
    #[tokio::test]
    async fn a_failover_waits_out_a_renewal_that_is_reading() {
        let contacts = std::sync::Arc::new(tokio::sync::Mutex::new(WriterContacts::new()));
        contacts.lock().await.observe_term(1, Instant::now());
        let placement = placed_on_n1();
        let bound = Duration::from_millis(50);
        tokio::time::sleep(bound * 2).await;
        let failover = std::cell::RefCell::new(None);
        let (for_failover, placement_for_failover) = (contacts.clone(), placement.clone());
        let renewed = renew_locked(
            &contacts,
            1,
            &node("n1"),
            &asked_at_1(),
            None,
            RecoveryEpochs::default(),
            || async {
                // The failover starts while this read is in flight.
                let task = tokio::spawn(async move {
                    fail_over(
                        &for_failover,
                        &placement_for_failover,
                        bound,
                        Duration::ZERO,
                    )
                    .await
                });
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert!(!task.is_finished(), "a failover ran during the read");
                *failover.borrow_mut() = Some(task);
                vec![placement.lock().unwrap().clone()]
            },
        )
        .await;
        assert_eq!(renewed.answer.granted, asked_at_1());
        let failed_over = failover.into_inner().unwrap().await.unwrap();
        assert!(
            !failed_over,
            "the home renewed just now, so it isn't silent"
        );
    }

    /// The other order: the failover starts first and lets the lock go
    /// while its write commits. A renewal in that window is refused as
    /// failing over, which revokes, without the failover holding the lock;
    /// one after it reads what the failover committed.
    #[tokio::test]
    async fn a_renewal_during_a_failover_is_refused_and_after_it_reads_what_it_committed() {
        let contacts = std::sync::Arc::new(tokio::sync::Mutex::new(WriterContacts::new()));
        contacts.lock().await.observe_term(1, Instant::now());
        let placement = placed_on_n1();
        let bound = Duration::from_millis(50);
        tokio::time::sleep(bound * 2).await;
        let failover = {
            let (contacts, placement) = (contacts.clone(), placement.clone());
            tokio::spawn(async move {
                fail_over(&contacts, &placement, bound, Duration::from_millis(200)).await
            })
        };
        // Let the failover start; its write takes 200 ms.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            contacts.try_lock().is_ok(),
            "the failover holds the lock across its write"
        );
        let during = renew_locked(
            &contacts,
            1,
            &node("n1"),
            &asked_at_1(),
            None,
            RecoveryEpochs::default(),
            || async { vec![placement.lock().unwrap().clone()] },
        )
        .await
        .answer;
        assert!(during.granted.is_empty());
        assert_eq!(during.refused[0].refusal, WriterRefusal::FailingOver);
        assert!(during.refused[0].refusal.revokes());
        assert!(failover.await.unwrap());
        let after = renew_locked(
            &contacts,
            1,
            &node("n1"),
            &asked_at_1(),
            None,
            RecoveryEpochs::default(),
            || async { vec![placement.lock().unwrap().clone()] },
        )
        .await
        .answer;
        assert!(after.granted.is_empty());
        assert_eq!(
            after.refused[0].refusal,
            WriterRefusal::FailedOver {
                asked: 1,
                current: 2
            }
        );
    }

    /// Review of #3263, B: a write whose outcome is unknown keeps the
    /// replica's renewals refused. Proved leader in the same term, the
    /// failover waits (and is proposed again after a while); applied, or
    /// not applied in a later term, it ends.
    #[test]
    fn an_unknown_outcome_keeps_refusing_until_it_is_known() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        let silent = start + SILENCE_BEFORE_FAILOVER;
        let mut pending: PendingFailovers<&str> = PendingFailovers::default();
        assert!(contacts.try_begin_failover(&replica(0), silent, SILENCE_BEFORE_FAILOVER));
        pending.settle(
            &mut contacts,
            &replica(0),
            "fail over",
            3,
            FailoverOutcome::Unknown,
            silent,
        );
        assert!(pending.is_pending(&replica(0)));
        assert!(contacts.failing_over(&replica(0)));
        assert!(!contacts.record(&replica(0), silent));
        // Same term, not applied yet: keep waiting, and refusing.
        let soon = silent + Duration::from_secs(1);
        assert!(
            pending
                .resolve(&mut contacts, 3, |_| false, soon)
                .is_empty()
        );
        assert!(contacts.failing_over(&replica(0)));
        // Same term, long after: propose it again, still refusing.
        let later = silent + RETRY_PENDING_AFTER;
        assert_eq!(
            pending.resolve(&mut contacts, 3, |_| false, later),
            vec![(replica(0), "fail over")]
        );
        assert!(contacts.failing_over(&replica(0)));
        // A retry that times out too keeps the first term.
        pending.settle(
            &mut contacts,
            &replica(0),
            "fail over",
            3,
            FailoverOutcome::Unknown,
            later,
        );
        // Leadership moved, and the term with it: not applied by now means
        // never. The failover ends, and silence counts from here.
        let lost = later + Duration::from_secs(2);
        contacts.observe_term(4, lost);
        assert!(
            contacts.failing_over(&replica(0)),
            "a new term ends nothing"
        );
        assert!(
            pending
                .resolve(&mut contacts, 4, |_| false, lost)
                .is_empty()
        );
        assert!(!pending.is_pending(&replica(0)));
        assert!(!contacts.failing_over(&replica(0)));
        assert_eq!(contacts.silence(&replica(0), lost), Duration::ZERO);

        // Applied, found in the same term: it ends.
        assert!(contacts.try_begin_failover(
            &replica(1),
            lost + SILENCE_BEFORE_FAILOVER,
            SILENCE_BEFORE_FAILOVER
        ));
        pending.settle(
            &mut contacts,
            &replica(1),
            "fail over 1",
            4,
            FailoverOutcome::Unknown,
            lost,
        );
        assert!(
            pending
                .resolve(&mut contacts, 4, |change| *change == "fail over 1", lost)
                .is_empty()
        );
        assert!(!contacts.failing_over(&replica(1)));
        assert!(pending.is_empty());
    }

    /// A known outcome, applied or refused, ends the refusals at once.
    #[test]
    fn a_known_outcome_ends_the_failover() {
        let start = Instant::now();
        for outcome in [FailoverOutcome::Applied, FailoverOutcome::Refused] {
            let mut contacts = WriterContacts::new();
            contacts.observe_term(1, start);
            let mut pending: PendingFailovers<()> = PendingFailovers::default();
            assert!(contacts.try_begin_failover(&replica(0), start, Duration::ZERO));
            pending.settle(&mut contacts, &replica(0), (), 1, outcome, start);
            assert!(!contacts.failing_over(&replica(0)), "{outcome:?}");
            assert!(pending.is_empty());
        }
    }

    #[test]
    fn a_fresh_book_starts_nothing() {
        let book = LeaseBook::default();
        assert_eq!(
            book.start_lease(&replica(0), 0),
            Err(StartRefusal::NotPlaced(replica(0)))
        );
        // Placed, but not granted: it waits for the leader.
        book.place(&BTreeMap::from([(replica(0), 2)]), 0);
        assert!(matches!(
            book.start_lease(&replica(0), 0),
            Err(StartRefusal::NoLease { .. })
        ));
        assert!(!book.all_leased(0));
    }

    /// #3352: a lease that runs out here with no renewal is noted once, at
    /// the moment its owner starts to stop the replica, so Bun can log it
    /// then and not when the link returns. A grant that renews it starts
    /// the count again; a refusal's dropped lease is no lapse (the revoke
    /// says so itself).
    #[test]
    fn a_lease_that_runs_out_unrenewed_is_noted_once_when_its_owner_stops() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 2)]), 0);
        assert!(book.take_lapsed(0).is_empty());
        let lease = book.grant(&replica(0), 2, 100 * SECOND).unwrap();
        // The owner stops it STOP_BUDGET before expiry.
        let stop_at = lease.expires_ns - nanos(STOP_BUDGET);
        assert_eq!(book.next_stop_ns(), Some(stop_at));
        assert!(book.take_lapsed(stop_at - 1).is_empty());
        assert_eq!(
            book.take_lapsed(stop_at),
            vec![LeasePush::Lapsed {
                replica: replica(0),
                lease
            }]
        );
        assert!(book.take_lapsed(stop_at + SECOND).is_empty());
        assert_eq!(book.next_stop_ns(), None);
        // A renewal that comes back later leases it again, and its own end
        // is noted again.
        let renewed = book.grant(&replica(0), 2, 200 * SECOND).unwrap();
        let next_stop = renewed.expires_ns - nanos(STOP_BUDGET);
        assert_eq!(book.next_stop_ns(), Some(next_stop));
        assert!(book.take_lapsed(next_stop - 1).is_empty());
        assert_eq!(book.take_lapsed(next_stop).len(), 1);
        // A refused renewal drops the lease: nothing lapses then.
        book.grant(&replica(0), 2, 300 * SECOND).unwrap();
        book.apply(
            &WriterRenewAnswer {
                granted: Vec::new(),
                refused: vec![WriterRefused {
                    replica: replica(0),
                    refusal: WriterRefusal::FailingOver,
                }],
                recovery_epoch: 0,
            },
            300 * SECOND,
        );
        assert!(book.take_lapsed(400 * SECOND).is_empty());
        assert_eq!(book.next_stop_ns(), None);
    }

    /// #3359: a placement poll can leave a running replica out for one
    /// pass while the leader still grants it. A fresh start doesn't start
    /// then, but one already launched, checking its lease again, keeps
    /// running: the book still holds the leader's last grant, and nothing
    /// the leader said has ended it. A revoke, a refusal, an answer that
    /// names it while it's left out, or a newer epoch each end it.
    #[test]
    fn a_launched_start_survives_a_pass_that_leaves_its_replica_out_but_not_a_revoke() {
        let now = 120 * SECOND;
        let launched = |book: &LeaseBook| {
            book.place(&BTreeMap::from([(replica(0), 2)]), 0);
            book.grant(&replica(0), 2, 100 * SECOND).unwrap();
            assert_eq!(book.start_lease(&replica(0), now), Ok(at(2, 160 * SECOND)));
        };
        let left_out = |book: &LeaseBook| book.place(&BTreeMap::new(), now);

        let book = LeaseBook::default();
        launched(&book);
        left_out(&book);
        assert_eq!(
            book.start_lease(&replica(0), now),
            Err(StartRefusal::NotPlaced(replica(0))),
            "nothing new starts while it's left out"
        );
        assert_eq!(
            book.confirm_lease(&replica(0), now),
            Ok(at(2, 160 * SECOND)),
            "a launched one keeps its lease"
        );
        // The next pass places it again: nothing was lost.
        book.place(&BTreeMap::from([(replica(0), 2)]), now);
        assert_eq!(book.start_lease(&replica(0), now), Ok(at(2, 160 * SECOND)));

        // A revoke ends it, placed or left out.
        for leave_out in [false, true] {
            let book = LeaseBook::default();
            launched(&book);
            if leave_out {
                left_out(&book);
            }
            book.revoke(&replica(0));
            assert!(matches!(
                book.confirm_lease(&replica(0), now),
                Err(StartRefusal::NoLease { .. })
            ));
        }

        // Any refusal ends it.
        let book = LeaseBook::default();
        launched(&book);
        book.apply(
            &WriterRenewAnswer {
                granted: Vec::new(),
                refused: vec![WriterRefused {
                    replica: replica(0),
                    refusal: WriterRefusal::NotPlacedHere,
                }],
                recovery_epoch: 0,
            },
            now,
        );
        assert!(book.confirm_lease(&replica(0), now).is_err());

        // An answer that names it while it's left out takes it out of the
        // book, so a revoke the answer carried can't be missed.
        let book = LeaseBook::default();
        launched(&book);
        left_out(&book);
        book.apply(
            &WriterRenewAnswer {
                granted: Vec::new(),
                refused: vec![WriterRefused {
                    replica: replica(0),
                    refusal: WriterRefusal::FailingOver,
                }],
                recovery_epoch: 0,
            },
            now,
        );
        assert_eq!(
            book.confirm_lease(&replica(0), now),
            Err(StartRefusal::NotPlaced(replica(0)))
        );

        // Even a grant that lands while it's left out takes it out of the
        // book, and the next pass places it again with no lease: the
        // launched start is refused then, conservatively (review of #3397).
        let book = LeaseBook::default();
        launched(&book);
        left_out(&book);
        book.apply(
            &WriterRenewAnswer {
                granted: vec![ReplicaGrant {
                    replica: replica(0),
                    epoch: 2,
                }],
                refused: Vec::new(),
                recovery_epoch: 0,
            },
            now,
        );
        book.place(&BTreeMap::from([(replica(0), 2)]), now);
        assert!(matches!(
            book.confirm_lease(&replica(0), now),
            Err(StartRefusal::NoLease { .. })
        ));

        // Placed at a newer epoch: the launched one's lease is gone.
        let book = LeaseBook::default();
        launched(&book);
        book.place(&BTreeMap::from([(replica(0), 3)]), now);
        assert!(book.confirm_lease(&replica(0), now).is_err());

        // A lease past its stop moment ends it too.
        let book = LeaseBook::default();
        launched(&book);
        left_out(&book);
        assert!(book.confirm_lease(&replica(0), 150 * SECOND).is_err());
    }

    #[test]
    fn a_book_grants_only_the_placed_epoch_and_forgets_on_a_new_one() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 2)]), 0);
        assert_eq!(book.grant(&replica(0), 1, 100 * SECOND), None);
        assert_eq!(book.grant(&replica(1), 2, 100 * SECOND), None);
        assert_eq!(
            book.grant(&replica(0), 2, 100 * SECOND),
            Some(at(2, 160 * SECOND))
        );
        assert_eq!(
            book.start_lease(&replica(0), 120 * SECOND),
            Ok(at(2, 160 * SECOND))
        );
        assert!(book.all_leased(120 * SECOND));
        // Too close to expiry to start.
        assert!(book.start_lease(&replica(0), 150 * SECOND).is_err());
        assert_eq!(
            book.renewals(),
            vec![ReplicaGrant {
                replica: replica(0),
                epoch: 2
            }]
        );
        // A stale answer at an older epoch changes nothing.
        book.place(&BTreeMap::from([(replica(0), 1)]), 120 * SECOND);
        assert_eq!(
            book.start_lease(&replica(0), 120 * SECOND),
            Ok(at(2, 160 * SECOND))
        );
        // Failed over and back: a new epoch needs a new grant.
        book.place(&BTreeMap::from([(replica(0), 4)]), 120 * SECOND);
        assert!(book.start_lease(&replica(0), 120 * SECOND).is_err());
        // No longer placed here, with no lease: forgotten.
        book.place(&BTreeMap::new(), 120 * SECOND);
        assert!(!book.is_placed(&replica(0)));
        assert!(book.renewals().is_empty());
    }

    /// Spike F1's m3, in the product's book and owner: a renewal sent at
    /// 10 s, whose grant is held up past the whole silence and lands at
    /// 150 s, the instant the home is back in touch and before it has
    /// heard of the failover (its book still places it). The lease runs
    /// from the send, so the grant extends it only to 70 s, already past:
    /// nothing may start, and the owner that takes the extension kills at
    /// once. The `failover-recovery` profile's `late-grant` scenario does
    /// the same to a real Bun with `SIGSTOP`.
    #[test]
    fn a_grant_that_lands_after_the_whole_silence_starts_nothing() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 2)]), 0);
        assert_eq!(
            book.grant(&replica(0), 2, 0),
            Some(at(2, LEASE.as_nanos() as u64))
        );
        let mut owner = OwnerLease::new(at(2, LEASE.as_nanos() as u64));
        let back = 150 * SECOND;
        assert_eq!(owner.verdict(back), OwnerVerdict::Kill);

        let late = WriterRenewAnswer {
            granted: vec![grant_at(2)],
            refused: vec![],
            recovery_epoch: 0,
        };
        let pushes = book.apply(&late, 10 * SECOND);
        assert_eq!(
            pushes,
            vec![LeasePush::Extend {
                replica: replica(0),
                lease: at(2, 70 * SECOND)
            }]
        );
        assert!(!book.all_leased(back));
        assert!(matches!(
            book.start_lease(&replica(0), back),
            Err(StartRefusal::NoLease { .. })
        ));
        for push in pushes {
            if let LeasePush::Extend { lease, .. } = push {
                assert_eq!(owner.extend(lease), Ok(70 * SECOND));
            }
        }
        assert_eq!(owner.verdict(back), OwnerVerdict::Kill);
    }

    #[test]
    fn an_answer_extends_grants_and_revokes_only_a_failover() {
        let book = LeaseBook::default();
        book.place(
            &BTreeMap::from([
                (replica(0), 2),
                (replica(1), 2),
                (replica(2), 2),
                (replica(3), 2),
            ]),
            0,
        );
        let refused = |ordinal, refusal| WriterRefused {
            replica: replica(ordinal),
            refusal,
        };
        let answer = WriterRenewAnswer {
            granted: vec![ReplicaGrant {
                replica: replica(0),
                epoch: 2,
            }],
            refused: vec![
                refused(
                    1,
                    WriterRefusal::FailedOver {
                        asked: 2,
                        current: 3,
                    },
                ),
                // Scaled in: the reconciler stops it, with its grace.
                refused(2, WriterRefusal::NotPlacedHere),
                refused(
                    3,
                    WriterRefusal::EpochMoved {
                        asked: 2,
                        current: 3,
                    },
                ),
                // Not this node's: nothing to tell an owner.
                refused(7, WriterRefusal::FailingOver),
            ],
            recovery_epoch: 0,
        };
        book.grant(&replica(1), 2, 0);
        book.grant(&replica(2), 2, 0);
        let pushes = book.apply(&answer, 100 * SECOND);
        assert_eq!(
            pushes,
            vec![
                LeasePush::Extend {
                    replica: replica(0),
                    lease: at(2, 160 * SECOND)
                },
                LeasePush::Revoke {
                    replica: replica(1)
                },
            ]
        );
        assert!(book.start_lease(&replica(1), 1).is_err());
        assert!(book.is_placed(&replica(1)));
        // Not revoked, so not killed: the reconciler stops it with its
        // grace. But the lease is gone, so a restart can't start it again
        // on a node the leader just said isn't its home.
        assert!(book.start_lease(&replica(2), 1).is_err());
        assert!(book.is_placed(&replica(2)));
        assert!(book.start_lease(&replica(3), 1).is_err());
    }

    /// `relish council recover --force`, or a restore from a backup, can
    /// put a replica's epoch back. The placement poll's lower epoch looks
    /// stale and changes nothing, but the leader's answer says the epoch it
    /// holds is lower than the one asked: the book follows it, and the
    /// next renewal leases the replica again.
    #[test]
    fn a_council_whose_epochs_went_back_is_followed_from_its_answer() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 5)]), 0);
        book.grant(&replica(0), 5, 0);
        book.place(&BTreeMap::from([(replica(0), 2)]), 0);
        assert_eq!(
            book.renewals(),
            vec![ReplicaGrant {
                replica: replica(0),
                epoch: 5
            }]
        );
        let went_back = WriterRenewAnswer {
            recovery_epoch: 0,
            granted: Vec::new(),
            refused: vec![WriterRefused {
                replica: replica(0),
                refusal: WriterRefusal::EpochMoved {
                    asked: 5,
                    current: 2,
                },
            }],
        };
        assert!(book.apply(&went_back, 0).is_empty());
        assert_eq!(
            book.renewals(),
            vec![ReplicaGrant {
                replica: replica(0),
                epoch: 2
            }]
        );
        assert_eq!(book.grant(&replica(0), 2, 0), Some(at(2, 60 * SECOND)));
        assert!(book.start_lease(&replica(0), SECOND).is_ok());
        // A newer epoch than the one held is a move this node hasn't been
        // placed at yet: the placement poll brings it, not the answer.
        let ahead = WriterRenewAnswer {
            recovery_epoch: 0,
            granted: Vec::new(),
            refused: vec![WriterRefused {
                replica: replica(0),
                refusal: WriterRefusal::EpochMoved {
                    asked: 2,
                    current: 3,
                },
            }],
        };
        book.apply(&ahead, 0);
        assert_eq!(book.renewals()[0].epoch, 2);
    }

    /// The whole path after a council recovery, in the order a node sees
    /// it: the placement poll brings the lower epoch first (ignored), the
    /// leader's refusal names it (followed), the next poll repeats it
    /// (now the same epoch), and the next renewal is granted.
    #[test]
    fn after_a_council_recovery_the_next_renewal_leases_the_replica() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 7)]), 0);
        book.grant(&replica(0), 7, 0);
        book.place(&BTreeMap::from([(replica(0), 3)]), SECOND);
        assert_eq!(book.renewals()[0].epoch, 7);
        let refused = WriterRenewAnswer {
            recovery_epoch: 0,
            granted: Vec::new(),
            refused: vec![WriterRefused {
                replica: replica(0),
                refusal: WriterRefusal::EpochMoved {
                    asked: 7,
                    current: 3,
                },
            }],
        };
        assert!(book.apply(&refused, SECOND).is_empty());
        book.place(&BTreeMap::from([(replica(0), 3)]), 2 * SECOND);
        assert!(book.is_placed(&replica(0)));
        let renewals = book.renewals();
        assert_eq!(renewals[0].epoch, 3);
        let granted = WriterRenewAnswer {
            recovery_epoch: 0,
            granted: renewals,
            refused: Vec::new(),
        };
        assert_eq!(
            book.apply(&granted, 3 * SECOND),
            vec![LeasePush::Extend {
                replica: replica(0),
                lease: at(3, 63 * SECOND)
            }]
        );
        assert_eq!(
            book.start_lease(&replica(0), 4 * SECOND),
            Ok(at(3, 63 * SECOND))
        );
    }

    /// #3251 with the placement poll first: the poll takes the replica
    /// away before the renewal hears of the failover. The book still asks
    /// for it once, and the failover's refusal still revokes it.
    #[test]
    fn a_replica_taken_away_is_asked_for_once_more_and_a_failover_still_revokes_it() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 2)]), 0);
        book.grant(&replica(0), 2, 0);
        book.place(&BTreeMap::new(), 10 * SECOND);
        assert!(!book.is_placed(&replica(0)));
        assert!(book.start_lease(&replica(0), 10 * SECOND).is_err());
        assert!(
            book.all_leased(10 * SECOND),
            "nothing placed is left unleased"
        );
        assert_eq!(
            book.renewals(),
            vec![ReplicaGrant {
                replica: replica(0),
                epoch: 2
            }]
        );
        // A grant for it now extends nothing: it's no longer placed here.
        let granted = WriterRenewAnswer {
            granted: book.renewals(),
            refused: Vec::new(),
            recovery_epoch: 0,
        };
        let failed_over = WriterRenewAnswer {
            granted: Vec::new(),
            refused: vec![WriterRefused {
                replica: replica(0),
                refusal: WriterRefusal::FailedOver {
                    asked: 2,
                    current: 3,
                },
            }],
            recovery_epoch: 0,
        };
        let pushes = book.apply(&failed_over, 10 * SECOND);
        assert_eq!(
            pushes,
            vec![LeasePush::Revoke {
                replica: replica(0)
            }]
        );
        // Its last word heard, it's gone.
        assert!(book.renewals().is_empty());
        assert!(book.apply(&granted, 10 * SECOND).is_empty());

        // Taken away with its lease already over: forgotten at once.
        book.place(&BTreeMap::from([(replica(1), 2)]), 0);
        book.grant(&replica(1), 2, 0);
        book.place(&BTreeMap::new(), 60 * SECOND);
        assert!(book.renewals().is_empty());
    }

    #[test]
    fn only_a_failover_revokes() {
        assert!(!WriterRefusal::NotProtected.revokes());
        assert!(!WriterRefusal::NotPlacedHere.revokes());
        assert!(
            !WriterRefusal::EpochMoved {
                asked: 1,
                current: 2
            }
            .revokes()
        );
        assert!(WriterRefusal::FailingOver.revokes());
        assert!(
            WriterRefusal::FailedOver {
                asked: 1,
                current: 2
            }
            .revokes()
        );
    }

    /// #3284 review: an app already running on a node that can't fence
    /// its writer (rootless runc) can't gain a standby by a later apply:
    /// its next start there would be refused with its volume stuck on
    /// that node. The refusal names the replica, the node and the move
    /// that fixes it. A node that hasn't reported isn't judged.
    #[test]
    fn a_standby_is_refused_for_a_replica_on_a_node_that_cant_fence_it() {
        let app = crate::meat::types::AppId::new("db", "shop");
        let placement = |node: &str, ordinal| crate::meat::types::Placement {
            node_id: NodeId::new(node),
            resources: crate::meat::types::Resources::new(0, 0, 0),
            ordinal,
        };
        let fences = |node: &str| match node {
            "rootful" => Some(true),
            "rootless" => Some(false),
            _ => None,
        };
        let placements = [placement("rootful", 0), placement("rootless", 1)];
        let refusal = standby_on_unfenced_node(&app, &placements, |node| fences(&node.0))
            .expect("a replica on rootless runc is refused");
        for words in [
            "shop/db",
            "replica 1",
            "rootless",
            "move it to a node that can fence its writer first",
            "relish move shop/db --replica 1 --to NODE",
        ] {
            assert!(refusal.contains(words), "{words:?} not in {refusal}");
        }
        assert_eq!(
            standby_on_unfenced_node(&app, &[placement("rootful", 0)], |node| fences(&node.0)),
            None
        );
        assert_eq!(
            standby_on_unfenced_node(&app, &[placement("unreported", 0)], |node| fences(&node.0)),
            None
        );
    }

    #[test]
    fn an_app_with_a_standby_may_have_no_unfenced_containers() {
        let plain: AppSpec = toml::from_str("image = 'postgres:17'\n").unwrap();
        assert_eq!(unfenced_containers(&plain), None);
        let crowded: AppSpec = toml::from_str(
            "image = 'postgres:17'\n[[init]]\ncommand = ['true']\n[[sidecar]]\nname = 'proxy'\n",
        )
        .unwrap();
        let reason = unfenced_containers(&crowded).unwrap();
        assert!(
            reason.contains("1 init container(s) or 1 sidecar(s)"),
            "{reason}"
        );
    }

    /// Review of #3292: an app whose `[standby]` was dropped after a
    /// failover still revokes its old home: the failover's refusal comes
    /// before "not protected", which wouldn't kill a thawed old home.
    #[test]
    fn a_failed_over_home_is_revoked_even_once_the_standby_is_dropped() {
        let view = PlacementView {
            home: Some(node("n2")),
            epoch: 2,
            protected: false,
            failed_over_at: Some(2),
            latest_move: None,
        };
        let refusal = grant_decision(&view, &node("n1"), 1).unwrap_err();
        assert_eq!(
            refusal,
            WriterRefusal::FailedOver {
                asked: 1,
                current: 2
            }
        );
        assert!(refusal.revokes());
        assert_eq!(
            grant_decision(&view, &node("n2"), 2),
            Err(WriterRefusal::NotProtected)
        );
    }

    #[test]
    fn only_an_app_with_a_standby_is_protected() {
        let plain: AppSpec = toml::from_str("image = 'postgres:17'\n").unwrap();
        assert!(!standby_protected(&plain));
        let protected: AppSpec = toml::from_str(
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
        )
        .unwrap();
        assert!(standby_protected(&protected));
    }

    fn grant_at(epoch: u64) -> ReplicaGrant {
        ReplicaGrant {
            replica: replica(0),
            epoch,
        }
    }

    /// An answer from a council at `recovery_epoch`, granting `granted`.
    fn answer_from(
        recovery_epoch: u64,
        granted: Vec<ReplicaGrant>,
        refused: Vec<WriterRefused>,
    ) -> WriterRenewAnswer {
        WriterRenewAnswer {
            granted,
            refused,
            recovery_epoch,
        }
    }

    fn epochs(leader: u64, node_seen: u64) -> RecoveryEpochs {
        RecoveryEpochs { leader, node_seen }
    }

    const RESTORE: crate::moves::MoveId = crate::moves::MoveId(7);

    /// #2114: a restore that skips its home's fence activates only once
    /// the home has gone the lease and its margin without a grant, counted
    /// from its last one, and from the check on every renewal is refused,
    /// as a failover's are, until the activation's outcome is known.
    #[test]
    fn a_restore_fence_waits_out_the_lease_and_then_refuses_renewals() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        assert!(
            contacts.record(&replica(0), start),
            "the home's last renewal"
        );
        assert!(contacts.renewed_this_term(&replica(0)));
        let bound = SILENCE_BEFORE_FAILOVER;
        let ten = start + Duration::from_secs(10);
        let left = bound - Duration::from_secs(10);
        assert_eq!(
            contacts.restore_wait_left(&replica(0), ten, bound, None),
            left
        );
        assert_eq!(
            contacts.try_begin_restore(&replica(0), RESTORE, ten, bound, None),
            Err(left)
        );
        assert!(!contacts.failing_over(&replica(0)));
        let done = start + bound;
        assert_eq!(
            contacts.try_begin_restore(&replica(0), RESTORE, done, bound, None),
            Ok(())
        );
        assert!(contacts.restoring(&replica(0)));
        assert!(
            !contacts.record(&replica(0), done),
            "the renewal is refused"
        );
        assert_eq!(
            contacts.restore_wait_left(&replica(0), done, bound, None),
            Duration::ZERO
        );
        assert_eq!(
            contacts.try_begin_restore(&replica(0), RESTORE, done, bound, None),
            Ok(()),
            "an activation whose write was lost is written again"
        );
        contacts.finish_restore(&replica(0), done);
        assert!(!contacts.failing_over(&replica(0)));
        assert!(!contacts.restoring(&replica(0)));
    }

    /// A new leader counts the home's silence from its takeover, and a
    /// recovered council's hold counts too (#3285).
    #[test]
    fn a_restore_fence_counts_from_a_takeover_and_waits_for_a_recovery_hold() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        contacts.record(&replica(0), start);
        let takeover = start + Duration::from_secs(70);
        contacts.observe_term(4, takeover);
        assert!(!contacts.renewed_this_term(&replica(0)));
        let bound = SILENCE_BEFORE_FAILOVER;
        let at = takeover + Duration::from_secs(30);
        assert_eq!(
            contacts.restore_wait_left(&replica(0), at, bound, None),
            bound - Duration::from_secs(30)
        );
        let silent = takeover + bound;
        let hold = Some(Duration::from_secs(25));
        assert_eq!(
            contacts.restore_wait_left(&replica(0), silent, bound, hold),
            Duration::from_secs(25)
        );
        assert_eq!(
            contacts.try_begin_restore(&replica(0), RESTORE, silent, bound, hold),
            Err(Duration::from_secs(25))
        );
        assert!(!contacts.failing_over(&replica(0)));
    }

    /// A fence ends once applied state says how its activation ended: it
    /// activated, the restore was cancelled, a newer move replaced it, or
    /// it's gone. One still before activation keeps refusing.
    #[test]
    fn a_restore_fence_is_settled_only_by_how_its_move_ended() {
        use crate::moves::MovePhase;
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        let bound = SILENCE_BEFORE_FAILOVER;
        // Each finish counts as a grant, so each case starts a bound later.
        let mut at = start;
        for (latest, settled) in [
            (Some((RESTORE, MovePhase::StateReady)), false),
            (Some((RESTORE, MovePhase::ActivationAuthorised)), true),
            (Some((RESTORE, MovePhase::Cancelled)), true),
            (Some((crate::moves::MoveId(8), MovePhase::Requested)), true),
            (None, true),
        ] {
            at += bound;
            contacts
                .try_begin_restore(&replica(0), RESTORE, at, bound, None)
                .unwrap();
            contacts.settle_restore(&replica(0), latest, at);
            assert_eq!(!contacts.restoring(&replica(0)), settled, "{latest:?}");
            assert_eq!(!contacts.failing_over(&replica(0)), settled, "{latest:?}");
            contacts.finish_restore(&replica(0), at);
        }
        at += bound;
        contacts
            .try_begin_restore(&replica(0), RESTORE, at, bound, None)
            .unwrap();
        contacts.settle_restores(&BTreeMap::from([(RESTORE, MovePhase::Cancelled)]), at);
        assert!(!contacts.restoring(&replica(0)));
    }

    /// Laptop review of #3331: a leader begins a restore's activation and
    /// loses its lead before it learns the outcome; another leader cancels
    /// the restore, and the app runs on its home again. When this node
    /// leads again, the home's first renewal may arrive before its move
    /// loop's first round. The renewal settles the stale fence from the
    /// state it reads after the proof and is granted, rather than told the
    /// replica is failing over, which would revoke a healthy home's lease.
    #[test]
    fn a_renewal_settles_a_stale_restore_fence_before_it_is_answered() {
        use crate::moves::MovePhase;
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(3, start);
        let begun = start + SILENCE_BEFORE_FAILOVER;
        contacts
            .try_begin_restore(&replica(0), RESTORE, begun, SILENCE_BEFORE_FAILOVER, None)
            .unwrap();
        // The write's outcome is unknown, and this node stops leading.
        let again = begun + Duration::from_secs(300);
        contacts.observe_term(5, again);
        let home_again = PlacementView {
            latest_move: Some((RESTORE, MovePhase::Cancelled)),
            ..placed_home()
        };
        let answer = answer_renewal(
            &[(grant_at(1), home_again)],
            &node("n1"),
            &mut contacts,
            again,
            None,
            epochs(0, 0),
        );
        assert_eq!(answer, answer_from(0, vec![grant_at(1)], Vec::new()));
        assert!(!contacts.restoring(&replica(0)));
        assert!(!contacts.failing_over(&replica(0)));

        // A restore still waiting to activate keeps refusing.
        let later = again + SILENCE_BEFORE_FAILOVER;
        contacts
            .try_begin_restore(&replica(0), RESTORE, later, SILENCE_BEFORE_FAILOVER, None)
            .unwrap();
        let waiting = PlacementView {
            latest_move: Some((RESTORE, MovePhase::StateReady)),
            ..placed_home()
        };
        let answer = answer_renewal(
            &[(grant_at(1), waiting)],
            &node("n1"),
            &mut contacts,
            later,
            None,
            epochs(0, 0),
        );
        assert_eq!(answer.refused[0].refusal, WriterRefusal::FailingOver);
        assert!(contacts.restoring(&replica(0)));
    }

    /// #3294: every answer names the leader's recovery epoch, granting or
    /// refusing, and a node that's behind the leader is answered as usual.
    #[test]
    fn every_answer_names_the_leaders_recovery_epoch() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        let answer = answer_renewal(
            &[(grant_at(1), placed_home())],
            &node("n1"),
            &mut contacts,
            start,
            None,
            epochs(2, 0),
        );
        assert_eq!(answer, answer_from(2, vec![grant_at(1)], Vec::new()));
        let answer = answer_renewal(
            &[(grant_at(1), placed_home())],
            &node("n2"),
            &mut contacts,
            start,
            None,
            epochs(2, 2),
        );
        assert_eq!(answer.recovery_epoch, 2);
        assert_eq!(answer.refused[0].refusal, WriterRefusal::NotPlacedHere);
    }

    /// #3294: a leader whose council is older than one the node has heard
    /// from is the council a recovery replaced. It refuses every replica,
    /// says why, revokes nothing and records nothing, so it gives the node
    /// no lease to keep writing under.
    #[test]
    fn a_leader_refuses_a_node_that_has_heard_from_a_newer_council() {
        let start = Instant::now();
        let mut contacts = WriterContacts::new();
        contacts.observe_term(1, start);
        let failed_over = PlacementView {
            home: Some(node("n2")),
            epoch: 2,
            protected: true,
            failed_over_at: Some(2),
            latest_move: None,
        };
        let now = start + Duration::from_secs(30);
        let answer = answer_renewal(
            &[
                (grant_at(1), placed_home()),
                (
                    ReplicaGrant {
                        replica: replica(1),
                        epoch: 1,
                    },
                    failed_over,
                ),
            ],
            &node("n1"),
            &mut contacts,
            now,
            None,
            epochs(1, 2),
        );
        assert!(answer.granted.is_empty());
        assert_eq!(answer.recovery_epoch, 1);
        let older = WriterRefusal::OlderCouncil { leader: 1, seen: 2 };
        assert_eq!(
            answer
                .refused
                .iter()
                .map(|refused| refused.refusal.clone())
                .collect::<Vec<_>>(),
            vec![older.clone(), older.clone()]
        );
        assert!(!older.revokes());
        assert!(older.to_string().contains("replaced"), "{older}");
        // Nothing granted, so its silence still runs from the takeover.
        assert_eq!(contacts.silence(&replica(0), now), Duration::from_secs(30));
    }

    /// #3294, the leader's side through the whole renewal path.
    #[tokio::test]
    async fn the_renewal_refuses_a_node_ahead_of_the_leaders_council() {
        let contacts = tokio::sync::Mutex::new(WriterContacts::new());
        let renewed = renew_locked(
            &contacts,
            1,
            &node("n1"),
            &asked_at_1(),
            None,
            epochs(1, 2),
            || async { vec![placed_home()] },
        )
        .await;
        assert!(renewed.answer.granted.is_empty());
        assert!(matches!(
            renewed.answer.refused[0].refusal,
            WriterRefusal::OlderCouncil { leader: 1, seen: 2 }
        ));
    }

    /// #3294: once the book has had an answer from a council at recovery
    /// epoch 2, an answer from one at 1 changes nothing: no grant extends
    /// a lease, and no refusal revokes one.
    #[test]
    fn the_book_ignores_every_answer_from_an_older_council() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 1), (replica(1), 1)]), 0);
        assert_eq!(book.recovery_epoch(), 0);
        let pushes = book.apply(
            &answer_from(
                2,
                vec![
                    grant_at(1),
                    ReplicaGrant {
                        replica: replica(1),
                        epoch: 1,
                    },
                ],
                Vec::new(),
            ),
            100 * SECOND,
        );
        assert_eq!(
            pushes[0],
            LeasePush::Extend {
                replica: replica(0),
                lease: WriterLease {
                    recovery_epoch: 2,
                    ..at(1, 160 * SECOND)
                },
            }
        );
        assert_eq!(book.recovery_epoch(), 2);

        let old = answer_from(
            1,
            vec![grant_at(1)],
            vec![WriterRefused {
                replica: replica(1),
                refusal: WriterRefusal::FailedOver {
                    asked: 1,
                    current: 2,
                },
            }],
        );
        assert!(book.apply(&old, 130 * SECOND).is_empty());
        assert_eq!(book.recovery_epoch(), 2);
        assert_eq!(
            book.start_lease(&replica(0), 120 * SECOND)
                .map(|lease| lease.expires_ns),
            Ok(160 * SECOND)
        );
        assert!(book.start_lease(&replica(1), 120 * SECOND).is_ok());
        // A newer council still is taken.
        assert_eq!(
            book.apply(&answer_from(3, vec![grant_at(1)], Vec::new()), 140 * SECOND)
                .len(),
            1
        );
        assert_eq!(book.recovery_epoch(), 3);
    }

    /// #3294: a lease the old council granted isn't revoked when the new
    /// council's first answer arrives (here, its recovery hold). Nobody
    /// extends it after that, so it runs out, and the new council's grant
    /// after its hold leases the replica again.
    #[test]
    fn the_old_councils_lease_runs_out_once_the_new_council_has_answered() {
        let book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 1)]), 0);
        assert_eq!(
            book.apply(&answer_from(1, vec![grant_at(1)], Vec::new()), 0)
                .len(),
            1
        );
        let hold = WriterRefused {
            replica: replica(0),
            refusal: WriterRefusal::RecoveryHold {
                remaining_ms: 80_000,
            },
        };
        assert!(
            book.apply(&answer_from(2, Vec::new(), vec![hold]), 10 * SECOND)
                .is_empty()
        );
        // The running workload keeps its lease (nothing was pushed), but
        // like any refusal (#3283) the hold drops the book's, so nothing
        // starts the replica again here until the new council grants.
        assert!(book.start_lease(&replica(0), 40 * SECOND).is_err());
        assert!(
            book.apply(&answer_from(1, vec![grant_at(1)], Vec::new()), 30 * SECOND)
                .is_empty()
        );
        assert!(!book.all_leased(50 * SECOND));
        assert!(book.start_lease(&replica(0), 50 * SECOND).is_err());
        let pushes = book.apply(&answer_from(2, vec![grant_at(1)], Vec::new()), 90 * SECOND);
        assert_eq!(
            pushes,
            vec![LeasePush::Extend {
                replica: replica(0),
                lease: WriterLease {
                    recovery_epoch: 2,
                    ..at(1, 150 * SECOND)
                },
            }]
        );
    }

    /// #3294: the owner outlives Bun, so it is what remembers the newest
    /// council across a Bun restart: it takes no extension from a council
    /// older than one it has had a grant from, or started under.
    #[test]
    fn the_owner_takes_no_extension_from_an_older_council() {
        let from = |recovery_epoch, expires_ns| WriterLease {
            recovery_epoch,
            ..at(2, expires_ns)
        };
        let mut lease = OwnerLease::new(from(1, 100 * SECOND));
        assert_eq!(lease.extend(from(1, 110 * SECOND)), Ok(110 * SECOND));
        assert_eq!(lease.extend(from(2, 120 * SECOND)), Ok(120 * SECOND));
        assert_eq!(
            lease.extend(from(1, 500 * SECOND)),
            Err(ExtendRefusal::OlderCouncil {
                seen: 2,
                offered: 1
            })
        );
        assert_eq!(lease.expires_ns(), 120 * SECOND);
        let mut started_new = OwnerLease::new(from(3, 100 * SECOND));
        let refusal = started_new
            .extend(from(2, 500 * SECOND))
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("recovery epoch 2"), "{refusal}");
    }

    /// One step of the two-council model below.
    #[derive(Debug, Clone)]
    enum CouncilStep {
        /// Bun renews through one council's leader; the answer arrives
        /// `delay` steps later.
        Renew { new: bool, delay: usize },
        /// The old council fails the replica over to another node.
        OldFailsOver,
        /// The new council's recovery hold ends.
        NewHoldEnds,
        /// Bun restarts with an empty book; the workload and its owner
        /// keep running.
        BunRestarts,
    }

    fn council_step() -> impl proptest::strategy::Strategy<Value = CouncilStep> {
        use proptest::prelude::*;
        prop_oneof![
            8 => (any::<bool>(), 0usize..6).prop_map(|(new, delay)| CouncilStep::Renew { new, delay }),
            1 => Just(CouncilStep::OldFailsOver),
            1 => Just(CouncilStep::NewHoldEnds),
            1 => Just(CouncilStep::BunRestarts),
        ]
    }

    /// The model: one node runs a protected replica under a lease from the
    /// old council (recovery epoch 1). An operator ran `relish council
    /// recover --force` while the old majority was only cut off, so a new
    /// council (recovery epoch 2) answers too, and the node can reach both.
    /// Answers are delayed and reordered, the old council may fail the
    /// replica over, the new one holds its grants for a while, and Bun may
    /// restart. Returns the first broken rule.
    fn run_two_councils(steps: &[CouncilStep]) -> Result<(), String> {
        let start = Instant::now();
        let home = node("n1");
        let mut old_contacts = WriterContacts::new();
        old_contacts.observe_term(5, start);
        let mut new_contacts = WriterContacts::new();
        new_contacts.observe_term(1, start);
        let mut old_view = placed_home();
        let mut new_held = true;
        let mut book = LeaseBook::default();
        book.place(&BTreeMap::from([(replica(0), 1)]), 0);
        let first = book.apply(&answer_from(1, vec![grant_at(1)], Vec::new()), 0);
        let [LeasePush::Extend { lease, .. }] = first.as_slice() else {
            return Err(format!("the first grant pushed {first:?}"));
        };
        let mut owner = OwnerLease::new(*lease);
        // Whether the owner has taken a grant from the new council.
        let mut owner_seen_new = false;
        let mut in_flight: Vec<(usize, u64, WriterRenewAnswer)> = Vec::new();
        for (step, action) in steps.iter().enumerate() {
            let now_ns = (step as u64 + 1) * SECOND;
            match action {
                CouncilStep::Renew { new, delay } => {
                    let node_seen = book.recovery_epoch();
                    let asked: Vec<(ReplicaGrant, PlacementView)> = book
                        .renewals()
                        .into_iter()
                        .map(|grant| {
                            (
                                grant,
                                if *new {
                                    placed_home()
                                } else {
                                    old_view.clone()
                                },
                            )
                        })
                        .collect();
                    let at = start + Duration::from_secs(step as u64);
                    let answer = if *new {
                        let hold = new_held.then_some(RECOVERY_GRANT_HOLD);
                        answer_renewal(
                            &asked,
                            &home,
                            &mut new_contacts,
                            at,
                            hold,
                            epochs(2, node_seen),
                        )
                    } else {
                        let answer = answer_renewal(
                            &asked,
                            &home,
                            &mut old_contacts,
                            at,
                            None,
                            epochs(1, node_seen),
                        );
                        if node_seen >= 2 && !answer.granted.is_empty() {
                            return Err(format!(
                                "step {step}: the old council granted a node that had heard from the new one"
                            ));
                        }
                        answer
                    };
                    in_flight.push((step + delay, now_ns, answer));
                }
                CouncilStep::OldFailsOver => {
                    old_view = PlacementView {
                        home: Some(node("n2")),
                        epoch: 2,
                        protected: true,
                        failed_over_at: Some(2),
                        latest_move: None,
                    };
                }
                CouncilStep::NewHoldEnds => new_held = false,
                CouncilStep::BunRestarts => {
                    book = LeaseBook::default();
                    book.place(&BTreeMap::from([(replica(0), 1)]), now_ns);
                }
            }
            let (due, later): (Vec<_>, Vec<_>) = in_flight
                .drain(..)
                .partition(|(arrives, _, _)| *arrives <= step);
            in_flight = later;
            for (_, sent_ns, answer) in due {
                let book_seen_new = book.recovery_epoch() >= 2;
                let held_before = book
                    .entries()
                    .get(&replica(0))
                    .and_then(|entry| entry.lease);
                let pushes = book.apply(&answer, sent_ns);
                let held_after = book
                    .entries()
                    .get(&replica(0))
                    .and_then(|entry| entry.lease);
                if answer.recovery_epoch == 1 && book_seen_new {
                    if !pushes.is_empty() {
                        return Err(format!("step {step}: an old answer pushed {pushes:?}"));
                    }
                    if held_after != held_before {
                        return Err(format!(
                            "step {step}: an old answer changed the book's lease"
                        ));
                    }
                }
                for push in pushes {
                    match push {
                        LeasePush::Extend { lease, .. } => {
                            let before = owner.expires_ns();
                            let taken = owner.extend(lease);
                            if lease.recovery_epoch == 2 && taken.is_ok() {
                                owner_seen_new = true;
                            }
                            if lease.recovery_epoch == 1
                                && owner_seen_new
                                && owner.expires_ns() != before
                            {
                                return Err(format!(
                                    "step {step}: the owner took an old council's grant after a new one's"
                                ));
                            }
                        }
                        LeasePush::Revoke { .. } => owner.revoke(),
                        // Nothing reaches the owner: it stops on its own.
                        LeasePush::Lapsed { .. } => {}
                    }
                }
            }
        }
        Ok(())
    }

    proptest::proptest! {
        /// #3294: with an old and a new council both answering, delayed
        /// and out of order, through Bun restarts, a node never holds a
        /// grant from the old council after it has seen the new one: the
        /// book never takes one once it has had a newer answer, the owner
        /// never extends by one once it has taken a newer grant, and the
        /// old council grants nothing to a node that names the new one.
        #[test]
        fn a_node_never_holds_an_old_councils_grant_after_the_new_ones(
            steps in proptest::collection::vec(council_step(), 1..80)
        ) {
            if let Err(broken) = run_two_councils(&steps) {
                return Err(proptest::test_runner::TestCaseError::fail(broken));
            }
        }
    }

    /// The model reaches the case it's for: the old council's delayed
    /// grant landing after the new council's answer.
    #[test]
    fn the_two_council_model_lands_an_old_grant_after_a_new_answer() {
        use CouncilStep::*;
        // An old renewal sent first, answered (a grant) at once, but
        // delivered after the new council's hold refusal and its grant.
        let steps = [
            Renew {
                new: false,
                delay: 4,
            },
            Renew {
                new: true,
                delay: 0,
            },
            NewHoldEnds,
            Renew {
                new: true,
                delay: 0,
            },
            Renew {
                new: false,
                delay: 0,
            },
            BunRestarts,
            Renew {
                new: false,
                delay: 0,
            },
        ];
        assert_eq!(run_two_councils(&steps), Ok(()));
    }
}
