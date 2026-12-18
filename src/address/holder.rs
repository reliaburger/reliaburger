//! One node's state machine for one failover address (#2109).
//!
//! The machine is pure: it takes an event and the time, changes state, and
//! returns the actions for the node to carry out in order. The node-side
//! task feeds it renewal answers, probe results and ticks, and runs the
//! actions on an [`AddressLayer`](super::layer::AddressLayer).
//!
//! ```text
//!   Idle ──granted──▶ Probing ──clear──▶ Holding ──lease ran out──▶ Idle
//!                        │                  │
//!                     conflict         leave / move
//!                        ▼                  ▼
//!                    Releasing ◀────────────┘ ──committed──▶ Idle
//! ```
//!
//! Every state has a way out to `Idle`, and every way out of `Holding`
//! removes the address first.

use std::time::Instant;

use super::LEASE;
use super::types::ReleaseReason;

/// Where a node stands with one address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HolderState {
    /// Not granted to this node.
    Idle,
    /// Granted: checking that no other device answers for it.
    Probing {
        /// The generation granted.
        generation: u64,
        /// When the lease runs out on this node's clock.
        lease_until: Instant,
    },
    /// On the interface and announced.
    Holding {
        /// The generation held.
        generation: u64,
        /// When the lease runs out on this node's clock.
        lease_until: Instant,
    },
    /// Giving the address up: taking it off the interface, then telling the
    /// council. The council hears of it only once the address is off, so the
    /// next holder's probe never finds this node still answering.
    Releasing {
        /// The generation given up.
        generation: u64,
        /// Why.
        reason: ReleaseReason,
        /// While the removal isn't confirmed, when the kernel drops the
        /// address by itself (the lease's end); `None` once it's off.
        removing_until: Option<Instant>,
    },
}

/// Something that happened to the address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HolderEvent {
    /// The leader answered a renewal sent at `sent_at`. `held` is this
    /// address as the answer lists it for this node, or `None` when the
    /// answer doesn't list it.
    Answered {
        /// The generation and whether the holder should hand over.
        held: Option<Granted>,
        /// When this node sent the renewal.
        sent_at: Instant,
    },
    /// No other device answered the probe.
    ProbeClear,
    /// Another device answered the probe.
    ProbeConflict {
        /// Its hardware address.
        mac: String,
    },
    /// Time passed: check the lease.
    Tick,
    /// This node is giving the address up: stopping, upgrading, unhealthy.
    Leave(ReleaseReason),
    /// The council committed the release.
    ReleaseCommitted,
    /// The address came off the interface.
    Removed,
}

/// An address the leader says this node holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Granted {
    /// The generation.
    pub generation: u64,
    /// The holder should hand it over.
    pub release_requested: bool,
}

/// What the node must do, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HolderAction {
    /// Check that no other device answers for the address.
    Probe,
    /// Put the address on the interface, to expire by itself when the
    /// lease ends. The lifetime is worked out from `lease_until` just before
    /// the kernel is told, not when the action was decided, so a stall in
    /// between can't stretch it past the lease.
    Add {
        /// When the lease runs out on this node's clock.
        lease_until: Instant,
    },
    /// Announce the address: gratuitous ARP or unsolicited neighbour
    /// advertisements.
    Announce,
    /// Move the address's expiry to the lease's new end.
    Refresh {
        /// When the lease runs out on this node's clock.
        lease_until: Instant,
    },
    /// Serve requests in flight, then stop taking new keep-alive requests.
    Drain,
    /// Take the address off the interface. Success comes back as
    /// [`HolderEvent::Removed`].
    Remove,
    /// Tell the council the address was given up.
    CommitRelease {
        /// The generation given up.
        generation: u64,
        /// Why.
        reason: ReleaseReason,
    },
}

/// One address's machine on one node.
#[derive(Debug, Clone)]
pub struct Holder {
    state: HolderState,
}

impl Default for Holder {
    fn default() -> Self {
        Self::new()
    }
}

impl Holder {
    /// A machine for an address this node doesn't hold.
    pub fn new() -> Self {
        Self {
            state: HolderState::Idle,
        }
    }

    /// Where it stands.
    pub fn state(&self) -> &HolderState {
        &self.state
    }

    /// Whether the address should be on this node's interface now.
    pub fn should_be_present(&self, now: Instant) -> bool {
        matches!(self.state, HolderState::Holding { lease_until, .. } if now < lease_until)
    }

    /// Take one event at `now`; return the actions to carry out, in order.
    pub fn on(&mut self, event: HolderEvent, now: Instant) -> Vec<HolderAction> {
        use HolderAction as Do;
        use HolderEvent as On;
        use HolderState as S;
        let state = std::mem::replace(&mut self.state, S::Idle);
        let (next, actions) = match (state, event) {
            // Not ours: a grant starts a probe, unless it must go at once.
            (S::Idle, On::Answered { held: None, .. }) => (S::Idle, vec![]),
            (
                S::Idle,
                On::Answered {
                    held: Some(granted),
                    sent_at,
                },
            ) => start(granted, sent_at + LEASE, now),
            (S::Idle, On::Leave(_) | On::Tick | On::ReleaseCommitted | On::Removed) => {
                (S::Idle, vec![])
            }
            (S::Idle, On::ProbeClear | On::ProbeConflict { .. }) => (S::Idle, vec![]),

            // Probing: a clear probe puts it on, a conflict gives it back.
            (
                S::Probing {
                    generation,
                    lease_until,
                },
                On::ProbeClear,
            ) => {
                if now < lease_until {
                    (
                        S::Holding {
                            generation,
                            lease_until,
                        },
                        vec![Do::Add { lease_until }, Do::Announce],
                    )
                } else {
                    (S::Idle, vec![])
                }
            }
            (S::Probing { generation, .. }, On::ProbeConflict { mac }) => {
                commit(generation, ReleaseReason::Conflict { mac })
            }
            (
                S::Probing {
                    generation,
                    lease_until,
                },
                On::Answered { held, sent_at },
            ) => {
                match held {
                    Some(granted) if granted.generation == generation => {
                        if granted.release_requested {
                            commit(generation, ReleaseReason::Moved)
                        } else {
                            let lease_until = lease_until.max(sent_at + LEASE);
                            (
                                S::Probing {
                                    generation,
                                    lease_until,
                                },
                                vec![],
                            )
                        }
                    }
                    // An answer from before the grant: no news.
                    Some(granted) if granted.generation < generation => (
                        S::Probing {
                            generation,
                            lease_until,
                        },
                        vec![],
                    ),
                    Some(granted) => start(granted, sent_at + LEASE, now),
                    None => (S::Idle, vec![]),
                }
            }
            (
                S::Probing {
                    generation,
                    lease_until,
                },
                On::Tick,
            ) => {
                if now < lease_until {
                    (
                        S::Probing {
                            generation,
                            lease_until,
                        },
                        vec![],
                    )
                } else {
                    (S::Idle, vec![])
                }
            }
            (S::Probing { generation, .. }, On::Leave(reason)) => commit(generation, reason),
            (state @ S::Probing { .. }, On::ReleaseCommitted | On::Removed) => (state, vec![]),

            // Holding: renewals extend the lease; anything else removes it
            // before it does anything more.
            (
                S::Holding {
                    generation,
                    lease_until,
                },
                On::Answered { held, sent_at },
            ) => {
                match held {
                    Some(granted) if granted.generation == generation => {
                        if granted.release_requested {
                            giving_up(generation, ReleaseReason::Moved, lease_until)
                        } else {
                            let lease_until = lease_until.max(sent_at + LEASE);
                            if now < lease_until {
                                (
                                    S::Holding {
                                        generation,
                                        lease_until,
                                    },
                                    vec![Do::Refresh { lease_until }],
                                )
                            } else {
                                (S::Idle, vec![Do::Remove])
                            }
                        }
                    }
                    // A stale answer, from before this generation: refused,
                    // and the lease isn't extended.
                    Some(granted) if granted.generation < generation => (
                        S::Holding {
                            generation,
                            lease_until,
                        },
                        vec![],
                    ),
                    // Taken and granted again: start over from a probe.
                    Some(granted) => {
                        let (next, mut actions) = start(granted, sent_at + LEASE, now);
                        actions.insert(0, Do::Remove);
                        (next, actions)
                    }
                    None => (S::Idle, vec![Do::Remove]),
                }
            }
            (
                S::Holding {
                    generation,
                    lease_until,
                },
                On::Tick,
            ) => {
                if now < lease_until {
                    (
                        S::Holding {
                            generation,
                            lease_until,
                        },
                        vec![],
                    )
                } else {
                    // Fence 1: the lease ran out, so the address goes
                    // before anything else happens.
                    (S::Idle, vec![Do::Remove])
                }
            }
            (
                S::Holding {
                    generation,
                    lease_until,
                },
                On::Leave(reason),
            ) => giving_up(generation, reason, lease_until),
            (
                state @ S::Holding { .. },
                On::ProbeClear | On::ProbeConflict { .. } | On::ReleaseCommitted | On::Removed,
            ) => (state, vec![]),

            // Releasing: first the address comes off, confirmed or by the
            // kernel's own clock; then the release is retried until it
            // commits, or until the council shows it moved on without us.
            (S::Releasing { .. }, On::ReleaseCommitted) => (S::Idle, vec![]),
            (
                S::Releasing {
                    generation,
                    reason,
                    removing_until: Some(_),
                },
                On::Removed,
            ) => commit(generation, reason),
            (
                S::Releasing {
                    generation,
                    reason,
                    removing_until: Some(until),
                },
                On::Tick,
            ) => {
                if now >= until {
                    // The kernel has dropped it by now, removed or not.
                    commit(generation, reason)
                } else {
                    (
                        S::Releasing {
                            generation,
                            reason,
                            removing_until: Some(until),
                        },
                        vec![Do::Remove],
                    )
                }
            }
            (
                S::Releasing {
                    generation,
                    reason,
                    removing_until: None,
                },
                On::Tick,
            ) => commit(generation, reason),
            (
                S::Releasing {
                    generation,
                    reason,
                    removing_until,
                },
                On::Answered { held, .. },
            ) => match held {
                Some(granted) if granted.generation <= generation => (
                    S::Releasing {
                        generation,
                        reason,
                        removing_until,
                    },
                    vec![],
                ),
                // The council moved on without us. Nothing to commit, but
                // the address may still be on: try once more; the sweep and
                // the kernel's lifetime see to the rest.
                _ => match removing_until {
                    Some(_) => (S::Idle, vec![Do::Remove]),
                    None => (S::Idle, vec![]),
                },
            },
            (
                state @ S::Releasing { .. },
                On::Leave(_) | On::ProbeClear | On::ProbeConflict { .. } | On::Removed,
            ) => (state, vec![]),
        };
        self.state = next;
        actions
    }
}

/// Start on a grant: probe it, or hand it straight back if asked to.
fn start(granted: Granted, lease_until: Instant, now: Instant) -> (HolderState, Vec<HolderAction>) {
    if granted.release_requested {
        return commit(granted.generation, ReleaseReason::Moved);
    }
    if now >= lease_until {
        return (HolderState::Idle, vec![]);
    }
    (
        HolderState::Probing {
            generation: granted.generation,
            lease_until,
        },
        vec![HolderAction::Probe],
    )
}

/// Give up an address that is on the interface: drain and remove it. The
/// commit waits for [`HolderEvent::Removed`], or for the lease's end, when
/// the kernel drops it by itself.
fn giving_up(
    generation: u64,
    reason: ReleaseReason,
    lease_until: Instant,
) -> (HolderState, Vec<HolderAction>) {
    (
        HolderState::Releasing {
            generation,
            reason,
            removing_until: Some(lease_until),
        },
        vec![HolderAction::Drain, HolderAction::Remove],
    )
}

/// The address is off: tell the council.
fn commit(generation: u64, reason: ReleaseReason) -> (HolderState, Vec<HolderAction>) {
    (
        HolderState::Releasing {
            generation,
            reason: reason.clone(),
            removing_until: None,
        },
        vec![HolderAction::CommitRelease { generation, reason }],
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn granted(generation: u64) -> Option<Granted> {
        Some(Granted {
            generation,
            release_requested: false,
        })
    }

    fn answered(held: Option<Granted>, sent_at: Instant) -> HolderEvent {
        HolderEvent::Answered { held, sent_at }
    }

    /// A machine holding generation 3, its lease from a renewal sent at `t`.
    fn holding(t: Instant) -> Holder {
        let mut holder = Holder::new();
        assert_eq!(
            holder.on(answered(granted(3), t), t),
            vec![HolderAction::Probe]
        );
        let actions = holder.on(HolderEvent::ProbeClear, t);
        assert_eq!(
            actions,
            vec![
                HolderAction::Add {
                    lease_until: t + LEASE
                },
                HolderAction::Announce
            ]
        );
        holder
    }

    #[test]
    fn a_grant_probes_then_adds_with_what_is_left_of_the_lease_and_announces() {
        let t = Instant::now();
        let mut holder = Holder::new();
        assert_eq!(
            holder.on(answered(granted(1), t), t),
            vec![HolderAction::Probe]
        );
        let later = t + Duration::from_secs(1);
        assert_eq!(
            holder.on(HolderEvent::ProbeClear, later),
            vec![
                HolderAction::Add {
                    lease_until: t + LEASE
                },
                HolderAction::Announce
            ]
        );
        assert!(holder.should_be_present(later));
    }

    #[test]
    fn a_probe_that_finishes_after_the_lease_adds_nothing() {
        let t = Instant::now();
        let mut holder = Holder::new();
        holder.on(answered(granted(1), t), t);
        assert!(holder.on(HolderEvent::ProbeClear, t + LEASE).is_empty());
        assert_eq!(holder.state(), &HolderState::Idle);
    }

    #[test]
    fn a_conflict_gives_the_grant_back_without_adding_anything() {
        let t = Instant::now();
        let mut holder = Holder::new();
        holder.on(answered(granted(1), t), t);
        let reason = ReleaseReason::Conflict {
            mac: "aa:bb:cc:dd:ee:ff".into(),
        };
        assert_eq!(
            holder.on(
                HolderEvent::ProbeConflict {
                    mac: "aa:bb:cc:dd:ee:ff".into()
                },
                t
            ),
            vec![HolderAction::CommitRelease {
                generation: 1,
                reason
            }]
        );
    }

    #[test]
    fn renewals_extend_the_lease_and_refresh_the_kernel_lifetime() {
        let t = Instant::now();
        let mut holder = holding(t);
        let sent = t + Duration::from_secs(3);
        let answered_at = sent + Duration::from_millis(100);
        assert_eq!(
            holder.on(answered(granted(3), sent), answered_at),
            vec![HolderAction::Refresh {
                lease_until: sent + LEASE
            }]
        );
        assert!(holder.should_be_present(t + Duration::from_secs(7)));
    }

    #[test]
    fn the_lease_runs_from_when_the_renewal_was_sent() {
        let t = Instant::now();
        let mut holder = holding(t);
        // The answer took four seconds to come back.
        let late = t + Duration::from_secs(4);
        holder.on(answered(granted(3), t), late);
        assert!(!holder.should_be_present(t + LEASE));
    }

    #[test]
    fn the_holder_removes_the_address_when_its_lease_runs_out() {
        let t = Instant::now();
        let mut holder = holding(t);
        assert!(
            holder
                .on(HolderEvent::Tick, t + LEASE - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(
            holder.on(HolderEvent::Tick, t + LEASE),
            vec![HolderAction::Remove]
        );
        assert_eq!(holder.state(), &HolderState::Idle);
    }

    #[test]
    fn a_renewal_for_an_older_generation_is_refused() {
        let t = Instant::now();
        let mut holder = holding(t);
        let sent = t + Duration::from_secs(2);
        assert!(holder.on(answered(granted(2), sent), sent).is_empty());
        // The lease wasn't extended by it.
        assert_eq!(
            holder.on(HolderEvent::Tick, t + LEASE),
            vec![HolderAction::Remove]
        );
    }

    #[test]
    fn an_answer_that_no_longer_lists_the_address_removes_it() {
        let t = Instant::now();
        let mut holder = holding(t);
        assert_eq!(holder.on(answered(None, t), t), vec![HolderAction::Remove]);
        assert_eq!(holder.state(), &HolderState::Idle);
    }

    #[test]
    fn a_newer_generation_removes_and_probes_again() {
        let t = Instant::now();
        let mut holder = holding(t);
        assert_eq!(
            holder.on(answered(granted(5), t), t),
            vec![HolderAction::Remove, HolderAction::Probe]
        );
    }

    #[test]
    fn leaving_drains_removes_then_commits_once_the_address_is_off() {
        let t = Instant::now();
        let mut holder = holding(t);
        assert_eq!(
            holder.on(HolderEvent::Leave(ReleaseReason::Stopping), t),
            vec![HolderAction::Drain, HolderAction::Remove]
        );
        assert!(!holder.should_be_present(t));
        // The council hears only once the address is off.
        assert_eq!(
            holder.on(HolderEvent::Removed, t),
            vec![HolderAction::CommitRelease {
                generation: 3,
                reason: ReleaseReason::Stopping
            }]
        );
        // Retried on every tick until committed.
        assert_eq!(
            holder.on(HolderEvent::Tick, t),
            vec![HolderAction::CommitRelease {
                generation: 3,
                reason: ReleaseReason::Stopping
            }]
        );
        assert!(holder.on(HolderEvent::ReleaseCommitted, t).is_empty());
        assert_eq!(holder.state(), &HolderState::Idle);
    }

    #[test]
    fn a_move_request_hands_over_like_a_leave() {
        let t = Instant::now();
        let mut holder = holding(t);
        let actions = holder.on(
            answered(
                Some(Granted {
                    generation: 3,
                    release_requested: true,
                }),
                t,
            ),
            t,
        );
        assert_eq!(actions, vec![HolderAction::Drain, HolderAction::Remove]);
        assert_eq!(
            holder.on(HolderEvent::Removed, t),
            vec![HolderAction::CommitRelease {
                generation: 3,
                reason: ReleaseReason::Moved
            }]
        );
    }

    /// A removal that fails isn't a release: committing it would let the
    /// next holder's probe find this node still answering. The holder
    /// retries, and commits once the kernel has dropped the address by
    /// itself, at the lease's end.
    #[test]
    fn a_failed_removal_holds_the_commit_back_until_the_lease_ends() {
        let t = Instant::now();
        let mut holder = holding(t);
        holder.on(HolderEvent::Leave(ReleaseReason::Stopping), t);
        // No `Removed`: the removal failed.
        let early = t + Duration::from_secs(1);
        assert_eq!(
            holder.on(HolderEvent::Tick, early),
            vec![HolderAction::Remove]
        );
        assert_eq!(
            holder.on(HolderEvent::Tick, t + LEASE),
            vec![HolderAction::CommitRelease {
                generation: 3,
                reason: ReleaseReason::Stopping
            }]
        );
    }

    #[test]
    fn a_release_the_council_already_moved_past_stops_retrying() {
        let t = Instant::now();
        let mut holder = holding(t);
        holder.on(HolderEvent::Leave(ReleaseReason::Stopping), t);
        // The leader took it as expired meanwhile: it's no longer listed.
        holder.on(answered(None, t), t);
        assert_eq!(holder.state(), &HolderState::Idle);
    }

    #[test]
    fn leaving_while_probing_commits_without_removing() {
        let t = Instant::now();
        let mut holder = Holder::new();
        holder.on(answered(granted(1), t), t);
        assert_eq!(
            holder.on(HolderEvent::Leave(ReleaseReason::Stopping), t),
            vec![HolderAction::CommitRelease {
                generation: 1,
                reason: ReleaseReason::Stopping
            }]
        );
    }

    #[test]
    fn an_idle_node_ignores_everything_but_a_grant() {
        let t = Instant::now();
        let mut holder = Holder::new();
        for event in [
            HolderEvent::Tick,
            HolderEvent::ProbeClear,
            HolderEvent::ReleaseCommitted,
            HolderEvent::Leave(ReleaseReason::Stopping),
            answered(None, t),
        ] {
            assert!(holder.on(event, t).is_empty());
            assert_eq!(holder.state(), &HolderState::Idle);
        }
    }
}
