//! What the CLI shows about an app's standby (#2114): the node holding it,
//! where it stands, and how old its copy is against the window the app
//! stated.

use serde::{Deserialize, Serialize};

use super::types::{StandbyState, Standbys};
use crate::config::app::AppSpec;
use crate::meat::types::AppId;

/// An app's standby, as the leader reads it now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandbyEvidence {
    /// The node holding the copy, if one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Where it stands now.
    pub state: StandbyState,
    /// The app's `max_loss`, in seconds.
    pub max_loss_secs: u64,
    /// How old the newest complete copy was when the app's node was last
    /// heard from, in seconds: now, while that node is up. `None` before
    /// the first copy. A copy kept of a volume the app no longer runs on
    /// (`new_volume`) is aged to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_age_secs: Option<u64>,
    /// Why it's lost, or why its node was last replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether the app would fit on its standby node today. The standby
    /// reserves nothing, so `false` means a failover there may wait.
    pub fits: bool,
    /// How long the standby has been seeding its first copy, in seconds,
    /// while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeding_for_secs: Option<u64>,
    /// Set when the app was started afresh on another node with a new
    /// volume, and the standby keeps the last copy of the old one
    /// ([`super::StandbyRecord::new_volume_on`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_volume: Option<NewVolume>,
    /// Why the leader would leave the app's failover to an operator if its
    /// node died now (review of #3292), or `None` when it would fail it
    /// over by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld: Option<String>,
    /// The app's latest failover, when it couldn't make the copy live and
    /// needs an operator: `relish move status` and `relish move resolve`
    /// take its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failover_stuck: Option<FailoverStuck>,
    /// How long the leader hasn't heard from the app's node, in seconds,
    /// once that's longer than a writer lease: the age above stopped then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_silent_secs: Option<u64>,
    /// The newest whole copy there is, on whichever node holds it, or
    /// `None` without one. While a new standby seeds, that's an earlier
    /// standby's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_copy: Option<WholeCopy>,
    /// Why `relish volumes failover` would refuse to start the app from
    /// `whole_copy` now, or `None` when it wouldn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_failover: Option<String>,
}

/// The copy a failover would start the app from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WholeCopy {
    /// The node holding it.
    pub node: String,
    /// The most writes a failover onto it may lose, in seconds
    /// ([`super::failover::loss_bound_secs`]).
    pub may_lose_secs: u64,
}

/// A failover that needs recovery: committed, and not started on its new
/// home within the move's deadline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailoverStuck {
    /// The move's id, as `relish move status` takes it.
    pub move_id: String,
    /// The node it failed over to.
    pub target: String,
    /// Why it needs recovery, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What [`failover_evidence`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailoverEvidence {
    /// [`StandbyEvidence::withheld`].
    pub withheld: Option<String>,
    /// [`StandbyEvidence::failover_stuck`].
    pub stuck: Option<FailoverStuck>,
    /// [`StandbyEvidence::no_failover`].
    pub no_failover: Option<String>,
}

/// What `state` says about `app`'s failover that an operator should
/// know: why the leader would leave it to them, whether they could do it
/// themselves (as the council and `relish volumes failover` would judge
/// it), and a failover that needs recovery. `live` names the cluster's live
/// members, `None` when the caller can't tell. Reads the copy's age at `home_heard_unix_ms`, when the leader
/// last heard from the app's home, as its failover does (review of #3385):
/// while it waits out a dead home the copy goes on ageing, but nothing more
/// is there to lose. Reads the standby's fencing from
/// `fencing` ([`super::failover::fencing_map`]). A standby not heard from
/// yet, within its grace, is a wait, not a reason (review of #3363).
pub fn failover_evidence(
    state: &crate::council::types::DesiredState,
    app: &AppId,
    home_heard_unix_ms: u64,
    fencing: &super::failover::FencingMap,
    live: Option<&std::collections::HashSet<String>>,
) -> FailoverEvidence {
    let (withheld, no_failover) = match super::failover::manual(state, app, None) {
        Err(refusal) => (None, Some(refusal.to_string())),
        Ok(change) => {
            let target = super::failover::TargetFencing::of(fencing, &change.to);
            let reasons: Vec<_> =
                super::failover::withheld_all(state, &change, home_heard_unix_ms, target)
                    .into_iter()
                    .filter(|why| !why.waits_for_report())
                    .collect();
            let refused = reasons
                .iter()
                .find(|why| !why.by_hand_possible())
                .map(ToString::to_string);
            let away = live
                .is_some_and(|live| !live.contains(&change.to.0))
                .then(|| format!("{}, which holds the copy, is out of the cluster", change.to));
            (reasons.first().map(ToString::to_string), refused.or(away))
        }
    };
    let stuck = state
        .moves
        .records
        .values()
        .rev()
        .find(|record| &record.replica.app == app)
        .filter(|record| {
            record.mode == crate::moves::MoveMode::Failover
                && record.phase == crate::moves::MovePhase::RecoveryRequired
        })
        .map(|record| FailoverStuck {
            move_id: record.id.to_string(),
            target: record.target.0.clone(),
            reason: record.reason.clone(),
        });
    FailoverEvidence {
        withheld,
        stuck,
        no_failover,
    }
}

/// An app started afresh elsewhere, whose standby keeps the old volume's
/// last copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewVolume {
    /// The node the copied volume was on.
    pub old_home: String,
    /// The node the app runs on now, with a new volume.
    pub now_on: String,
    /// The volume made again in place on `now_on`, when it's the same node
    /// ([`super::StandbyRecord::new_volume_in_place`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_place_volume: Option<String>,
}

impl NewVolume {
    /// Whether the app is back on the node its copy was taken from, after
    /// running elsewhere: on its old volume or another one, which the
    /// council can't tell (#3453).
    pub fn back_home(&self) -> bool {
        self.in_place_volume.is_none() && self.now_on == self.old_home
    }
}

impl StandbyEvidence {
    /// Whether the copy is too old for the leader to fail over onto by
    /// itself, were the app's node to die now.
    pub fn too_old(&self) -> bool {
        self.copy_age_secs.is_some_and(|secs| {
            secs.saturating_mul(1000)
                > super::spec::oldest_usable_copy_ms(self.max_loss_secs.saturating_mul(1000))
        })
    }

    /// Whether `relish apps` and `status` should note it: a copy that's
    /// late, no standby, a first copy that's slow, a copy kept of a volume
    /// the app no longer runs on, or a state this release doesn't know.
    pub fn needs_attention(&self) -> bool {
        matches!(
            self.state,
            StandbyState::Stale | StandbyState::Lost | StandbyState::Unknown
        ) || self.seeding_slow()
            || self.new_volume.is_some()
    }

    /// Whether a first copy has been on its way longer than its window
    /// plus [`super::types::SEED_ALLOWANCE_SECS`].
    pub fn seeding_slow(&self) -> bool {
        self.state == StandbyState::Seeding
            && self.seeding_for_secs.is_some_and(|secs| {
                secs.saturating_mul(1000)
                    > super::types::seed_deadline_ms(self.max_loss_secs.saturating_mul(1000))
            })
    }
}

impl StandbyEvidence {
    /// One line for `relish inspect` and `relish apps`: `standby on b,
    /// copy 2m 10s old (max_loss 5m)`.
    pub fn describe(&self) -> String {
        let window = super::spec::MaxLoss::new(std::time::Duration::from_secs(self.max_loss_secs))
            .map_or_else(
                |_| format!("{}s", self.max_loss_secs),
                |loss| loss.to_string(),
            );
        let then = match self.home_silent_secs {
            Some(_) => " when its node was last heard from",
            None => "",
        };
        let age = self
            .copy_age_secs
            .map(|secs| format!("copy {} old{then}", short_duration(secs)));
        if let Some(moved) = &self.new_volume
            && let Some(volume) = &moved.in_place_volume
        {
            return format!(
                "new volume in place at {}: {volume} was made again there, and the standby on \
                 {} keeps the last copy of the old one, {}; nothing copies the new one (max_loss \
                 {window})",
                moved.now_on,
                self.node.as_deref().unwrap_or("?"),
                age.unwrap_or_else(|| "no copy".to_string()),
            );
        }
        if let Some(moved) = &self.new_volume
            && moved.back_home()
        {
            return format!(
                "standby on {} keeps a copy of the volume the app had on {home} before it was \
                 started afresh, {}; the app runs on {home} again, where nothing has copied its \
                 volume since, so it has no standby (max_loss {window})",
                self.node.as_deref().unwrap_or("?"),
                age.unwrap_or_else(|| "no copy".to_string()),
                home = moved.old_home,
            );
        }
        if let Some(moved) = &self.new_volume {
            return format!(
                "standby on {} keeps the last copy of the volume the app had on {}, {}; the app \
                 now runs on {} with a new volume that has no standby (max_loss {window})",
                self.node.as_deref().unwrap_or("?"),
                moved.old_home,
                age.unwrap_or_else(|| "no copy".to_string()),
                moved.now_on,
            );
        }
        let line = match (self.state, &self.node, age) {
            (StandbyState::Lost, _, _) => format!(
                "no standby: {} (max_loss {window})",
                self.reason.as_deref().unwrap_or("no node can hold it")
            ),
            (StandbyState::Seeding, Some(node), _) => match self.seeding_for_secs {
                Some(secs) if secs > 0 => format!(
                    "standby on {node}, seeding its first copy for {} (max_loss {window})",
                    short_duration(secs)
                ),
                _ => format!("standby on {node}, seeding its first copy (max_loss {window})"),
            },
            (StandbyState::Seeding, None, _) => {
                format!("standby not placed yet (max_loss {window})")
            }
            (state, node, age) => format!(
                "standby on {}, {}{} (max_loss {window})",
                node.as_deref().unwrap_or("?"),
                age.unwrap_or_else(|| "no copy yet".to_string()),
                match state {
                    StandbyState::Stale if self.too_old() => ", too old to fail over by itself",
                    StandbyState::Stale => ", late: soon too old to fail over by itself",
                    StandbyState::Unknown => ", in a state this release doesn't know",
                    _ => "",
                },
            ),
        };
        if self.node.is_some() && !self.fits {
            format!("{line}; the app wouldn't fit there today")
        } else {
            line
        }
    }
}

/// `90` as `1m 30s`, `7200` as `2h`, `45` as `45s`.
pub fn short_duration(secs: u64) -> String {
    let (hours, minutes, seconds) = (secs / 3600, secs % 3600 / 60, secs % 60);
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

/// The standby evidence of `app`, whose spec is `spec` and whose replica
/// is now on `placed`, if it's placed; `None` when it has no `[standby]`.
///
/// `now_unix_ms` is the leader's wall clock as it answers. Every time in a
/// record is on the leader's clock too: when it assigned the standby, and
/// when the home took each cut, clamped to the leader's clock when it
/// recorded it. So the ages here never compare two nodes' clocks.
///
/// Whether the copy is late is judged at `home_heard_unix_ms`, when the
/// leader last heard from the app's home: a dead home writes nothing more to
/// lose while the leader waits to fail the app over (review of #3385).
pub fn evidence(
    standbys: &Standbys,
    app: &AppId,
    spec: &AppSpec,
    placed: Option<&crate::meat::NodeId>,
    now_unix_ms: u64,
    home_heard_unix_ms: u64,
) -> Option<StandbyEvidence> {
    let max_loss = spec.standby?.max_loss;
    let max_loss_secs = max_loss.duration().as_secs();
    let Some(record) = standbys.get(app) else {
        return Some(StandbyEvidence {
            node: None,
            state: StandbyState::Seeding,
            max_loss_secs,
            copy_age_secs: None,
            reason: None,
            fits: true,
            seeding_for_secs: None,
            new_volume: None,
            withheld: None,
            failover_stuck: None,
            home_silent_secs: None,
            whole_copy: None,
            no_failover: None,
        });
    };
    let state = record.state(home_heard_unix_ms, max_loss.as_millis());
    let new_volume = match (&record.new_volume_on, &record.new_volume_in_place) {
        (Some(first), _) => Some(NewVolume {
            old_home: record.home.0.clone(),
            now_on: placed.unwrap_or(first).0.clone(),
            in_place_volume: None,
        }),
        (None, Some(held)) => Some(NewVolume {
            old_home: held.node.0.clone(),
            now_on: held.node.0.clone(),
            in_place_volume: Some(held.volume.clone()),
        }),
        (None, None) => None,
    };
    // Once the app has failed over, the cut it started from is on its own
    // node: no copy to fall back on.
    let whole_copy = record
        .usable_cut()
        .filter(|(holder, _)| new_volume.is_some() || *holder != &record.home)
        .map(|(holder, cut)| WholeCopy {
            node: holder.0.clone(),
            may_lose_secs: super::failover::loss_bound_secs(
                cut.taken_at_unix_ms,
                home_heard_unix_ms,
            ),
        });
    if new_volume.is_some()
        && let Some((holder, cut)) = record.usable_cut()
    {
        // The copy that matters is the old volume's last whole one,
        // wherever the record's current generation stands.
        return Some(StandbyEvidence {
            node: Some(holder.0.clone()),
            state: if home_heard_unix_ms.saturating_sub(cut.taken_at_unix_ms)
                <= super::spec::late_copy_ms(max_loss.as_millis())
            {
                StandbyState::Current
            } else {
                StandbyState::Stale
            },
            max_loss_secs,
            copy_age_secs: Some(now_unix_ms.saturating_sub(cut.taken_at_unix_ms) / 1000),
            reason: record.reason.clone(),
            fits: record.fits,
            seeding_for_secs: None,
            new_volume,
            withheld: None,
            failover_stuck: None,
            home_silent_secs: None,
            whole_copy,
            no_failover: None,
        });
    }
    let silent_secs = now_unix_ms.saturating_sub(home_heard_unix_ms) / 1000;
    Some(StandbyEvidence {
        node: record.node.as_ref().map(|node| node.0.clone()),
        state,
        max_loss_secs,
        copy_age_secs: record.cut_age_ms(home_heard_unix_ms).map(|age| age / 1000),
        reason: record.reason.clone(),
        fits: record.fits,
        seeding_for_secs: (state == StandbyState::Seeding)
            .then(|| now_unix_ms.saturating_sub(record.assigned_at_unix_ms) / 1000),
        new_volume,
        withheld: None,
        failover_stuck: None,
        home_silent_secs: (silent_secs > crate::moves::writer_lease::LEASE.as_secs())
            .then_some(silent_secs),
        whole_copy,
        no_failover: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::standby::types::{StandbyAdmission, StandbyChange, StandbyCut};

    fn db() -> AppId {
        AppId::new("db", "default")
    }

    fn spec() -> AppSpec {
        toml::from_str(
            "image = 'postgres:17'\n[[volumes]]\npath = '/data'\n[standby]\nmax_loss = '5m'\n",
        )
        .unwrap()
    }

    fn on_a() -> StandbyAdmission {
        StandbyAdmission {
            has_standby: true,
            placed_on: Some(NodeId::new("a")),
            epoch: 0,
            volumes: vec!["/data".to_string()],
        }
    }

    fn assigned() -> Standbys {
        let mut standbys = Standbys::default();
        standbys
            .apply(
                &StandbyChange::Assign {
                    app: db(),
                    home: NodeId::new("a"),
                    ordinal: 0,
                    epoch: 0,
                    node: NodeId::new("b"),
                    fits: true,
                    base: None,
                    reason: None,
                    at_unix_ms: 1,
                },
                &on_a(),
            )
            .unwrap();
        standbys
    }

    #[test]
    fn an_app_without_a_standby_has_no_evidence() {
        let mut plain = spec();
        plain.standby = None;
        assert_eq!(evidence(&assigned(), &db(), &plain, None, 0, 0), None);
    }

    #[test]
    fn evidence_follows_the_record_from_unplaced_to_stale() {
        let unplaced = evidence(&Standbys::default(), &db(), &spec(), None, 0, 0).unwrap();
        assert_eq!(unplaced.state, StandbyState::Seeding);
        assert_eq!(unplaced.describe(), "standby not placed yet (max_loss 5m)");

        let mut standbys = assigned();
        let seeding = evidence(&standbys, &db(), &spec(), None, 0, 0).unwrap();
        assert_eq!(
            seeding.describe(),
            "standby on b, seeding its first copy (max_loss 5m)"
        );

        standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: NodeId::new("b"),
                    cut: StandbyCut {
                        name: "g1-1".into(),
                        sequence: 1,
                        recorded_at_unix_ms: 0,
                        taken_at_unix_ms: 1_000,
                        epoch: 0,
                        bytes: 5,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 2_000,
                },
                &on_a(),
            )
            .unwrap();
        let current = evidence(&standbys, &db(), &spec(), None, 131_000, 131_000).unwrap();
        assert_eq!(current.state, StandbyState::Current);
        assert_eq!(current.copy_age_secs, Some(130));
        assert_eq!(
            current.describe(),
            "standby on b, copy 2m 10s old (max_loss 5m)"
        );
        // #3385: past 2m 50s the next copy is overdue, and past 4m the
        // leader won't fail over onto this one by itself.
        let late = evidence(&standbys, &db(), &spec(), None, 201_000, 201_000).unwrap();
        assert_eq!(late.state, StandbyState::Stale);
        assert_eq!(
            late.describe(),
            "standby on b, copy 3m 20s old, late: soon too old to fail over by itself (max_loss 5m)"
        );
        let stale = evidence(&standbys, &db(), &spec(), None, 401_000, 401_000).unwrap();
        assert_eq!(stale.state, StandbyState::Stale);
        assert_eq!(
            stale.describe(),
            "standby on b, copy 6m 40s old, too old to fail over by itself (max_loss 5m)"
        );
    }

    /// A copy's age, and what it may lose, stop where the app's node was
    /// last heard from: that's what a failover is judged by.
    #[test]
    fn a_silent_homes_copy_keeps_the_age_it_had_at_its_last_word() {
        let mut standbys = assigned();
        standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: NodeId::new("b"),
                    cut: StandbyCut {
                        name: "g1-1".into(),
                        sequence: 1,
                        recorded_at_unix_ms: 0,
                        taken_at_unix_ms: 1_000,
                        epoch: 0,
                        bytes: 5,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 2_000,
                },
                &on_a(),
            )
            .unwrap();
        let (heard, now) = (159_400, 357_000);
        let silent = evidence(&standbys, &db(), &spec(), None, now, heard).unwrap();
        assert_eq!(
            silent.describe(),
            "standby on b, copy 2m 38s old when its node was last heard from (max_loss 5m)"
        );
        assert_eq!(silent.home_silent_secs, Some(197));
        assert_eq!(
            silent.whole_copy,
            Some(WholeCopy {
                node: "b".into(),
                may_lose_secs: 219,
            })
        );
        // Within a lease the node may just be between two renewals.
        let up = evidence(&standbys, &db(), &spec(), None, heard + 9_000, heard).unwrap();
        assert_eq!(up.home_silent_secs, None);
    }

    /// Review of #3288: a first copy says how long it has been on its way,
    /// on the leader's clock, and counts as slow an hour past its window.
    #[test]
    fn a_seeding_standby_says_for_how_long_and_when_it_is_slow() {
        let standbys = assigned();
        let early = evidence(&standbys, &db(), &spec(), None, 1 + 190_000, 1 + 190_000).unwrap();
        assert_eq!(early.seeding_for_secs, Some(190));
        assert_eq!(
            early.describe(),
            "standby on b, seeding its first copy for 3m 10s (max_loss 5m)"
        );
        assert!(!early.seeding_slow());
        let deadline = 1 + 300_000 + crate::standby::types::SEED_ALLOWANCE_SECS * 1000;
        assert!(
            !evidence(&standbys, &db(), &spec(), None, deadline, deadline)
                .unwrap()
                .seeding_slow()
        );
        assert!(
            evidence(
                &standbys,
                &db(),
                &spec(),
                None,
                deadline + 1_000,
                deadline + 1_000
            )
            .unwrap()
            .seeding_slow()
        );
    }

    /// Review of #3288, check 5: a replica started afresh on another node
    /// says its standby keeps the old volume's last copy.
    #[test]
    fn a_replica_started_afresh_elsewhere_says_the_standby_keeps_the_old_copy() {
        let mut standbys = assigned();
        standbys
            .apply(
                &StandbyChange::Cut {
                    app: db(),
                    generation: 1,
                    node: NodeId::new("b"),
                    cut: StandbyCut {
                        name: "g1-1".into(),
                        sequence: 1,
                        recorded_at_unix_ms: 0,
                        taken_at_unix_ms: 1_000,
                        epoch: 0,
                        bytes: 5,
                        volume_ids: Default::default(),
                    },
                    at_unix_ms: 2_000,
                },
                &on_a(),
            )
            .unwrap();
        let c = NodeId::new("c");
        standbys.note_placement(&db(), &c, 0, &Default::default());
        let moved = evidence(&standbys, &db(), &spec(), Some(&c), 61_000, 61_000).unwrap();
        assert_eq!(
            moved.new_volume,
            Some(NewVolume {
                old_home: "a".into(),
                now_on: "c".into(),
                in_place_volume: None,
            })
        );
        assert_eq!(
            moved.describe(),
            "standby on b keeps the last copy of the volume the app had on a, copy 1m old; the \
             app now runs on c with a new volume that has no standby (max_loss 5m)"
        );
        // #3453: back on its old home, which may have a new volume of its
        // own, it says so, and that nothing has copied it.
        let a = NodeId::new("a");
        let back = evidence(&standbys, &db(), &spec(), Some(&a), 61_000, 61_000).unwrap();
        assert_eq!(
            back.describe(),
            "standby on b keeps a copy of the volume the app had on a before it was started \
             afresh, copy 1m old; the app runs on a again, where nothing has copied its volume \
             since, so it has no standby (max_loss 5m)"
        );
        assert!(back.needs_attention());

        // Review of #3288, B: a new standby d seeding when the app started
        // afresh still names b's copy, the one that holds the data.
        standbys
            .apply(
                &StandbyChange::Assign {
                    app: db(),
                    home: NodeId::new("a"),
                    ordinal: 0,
                    epoch: 0,
                    node: NodeId::new("d"),
                    fits: true,
                    base: None,
                    reason: None,
                    at_unix_ms: 3_000,
                },
                &on_a(),
            )
            .unwrap();
        let reseeding = evidence(&standbys, &db(), &spec(), Some(&c), 61_000, 61_000).unwrap();
        assert_eq!(reseeding.node.as_deref(), Some("b"));
        assert_eq!(reseeding.copy_age_secs, Some(60));
    }

    #[test]
    fn a_standby_that_wouldnt_fit_says_so() {
        let mut standbys = assigned();
        standbys.records.get_mut(&db()).unwrap().fits = false;
        let evidence = evidence(&standbys, &db(), &spec(), None, 0, 0).unwrap();
        assert!(!evidence.fits);
        assert!(
            evidence
                .describe()
                .ends_with("; the app wouldn't fit there today"),
            "{}",
            evidence.describe()
        );
    }

    #[test]
    fn a_lost_standby_says_why() {
        let mut standbys = Standbys::default();
        standbys
            .apply(
                &StandbyChange::Lose {
                    app: db(),
                    home: NodeId::new("a"),
                    ordinal: 0,
                    epoch: 0,
                    reason: "no other node is ready".into(),
                    at_unix_ms: 1,
                },
                &on_a(),
            )
            .unwrap();
        let lost = evidence(&standbys, &db(), &spec(), None, 2, 2).unwrap();
        assert_eq!(
            lost.describe(),
            "no standby: no other node is ready (max_loss 5m)"
        );
    }

    #[test]
    fn short_durations_drop_empty_units() {
        for (secs, shown) in [
            (0, "0s"),
            (45, "45s"),
            (90, "1m 30s"),
            (7200, "2h"),
            (3661, "1h 1m 1s"),
        ] {
            assert_eq!(short_duration(secs), shown);
        }
    }
}
