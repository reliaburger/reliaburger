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
    /// How old the newest complete copy is, in seconds: the data a failover
    /// now would lose. `None` before the first copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_age_secs: Option<u64>,
    /// Why it's lost, or why its node was last replaced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Whether the app would fit on its standby node today. The standby
    /// reserves nothing, so `false` means a failover there may wait.
    pub fits: bool,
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
        let age = self
            .copy_age_secs
            .map(|secs| format!("copy {} old", short_duration(secs)));
        let line = match (self.state, &self.node, age) {
            (StandbyState::Lost, _, _) => format!(
                "no standby: {} (max_loss {window})",
                self.reason.as_deref().unwrap_or("no node can hold it")
            ),
            (StandbyState::Seeding, Some(node), _) => {
                format!("standby on {node}, seeding its first copy (max_loss {window})")
            }
            (StandbyState::Seeding, None, _) => {
                format!("standby not placed yet (max_loss {window})")
            }
            (state, node, age) => format!(
                "standby on {}, {}{} (max_loss {window})",
                node.as_deref().unwrap_or("?"),
                age.unwrap_or_else(|| "no copy yet".to_string()),
                if state == StandbyState::Stale {
                    ", older than its window"
                } else {
                    ""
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

/// The standby evidence of `app`, whose spec is `spec`, at `now_unix_ms`;
/// `None` when it has no `[standby]`.
pub fn evidence(
    standbys: &Standbys,
    app: &AppId,
    spec: &AppSpec,
    now_unix_ms: u64,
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
        });
    };
    Some(StandbyEvidence {
        node: record.node.as_ref().map(|node| node.0.clone()),
        state: record.state(now_unix_ms, max_loss.as_millis()),
        max_loss_secs,
        copy_age_secs: record.cut_age_ms(now_unix_ms).map(|age| age / 1000),
        reason: record.reason.clone(),
        fits: record.fits,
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
        assert_eq!(evidence(&assigned(), &db(), &plain, 0), None);
    }

    #[test]
    fn evidence_follows_the_record_from_unplaced_to_stale() {
        let unplaced = evidence(&Standbys::default(), &db(), &spec(), 0).unwrap();
        assert_eq!(unplaced.state, StandbyState::Seeding);
        assert_eq!(unplaced.describe(), "standby not placed yet (max_loss 5m)");

        let mut standbys = assigned();
        let seeding = evidence(&standbys, &db(), &spec(), 0).unwrap();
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
                    },
                    at_unix_ms: 2_000,
                },
                &on_a(),
            )
            .unwrap();
        let current = evidence(&standbys, &db(), &spec(), 131_000).unwrap();
        assert_eq!(current.state, StandbyState::Current);
        assert_eq!(current.copy_age_secs, Some(130));
        assert_eq!(
            current.describe(),
            "standby on b, copy 2m 10s old (max_loss 5m)"
        );
        let stale = evidence(&standbys, &db(), &spec(), 401_000).unwrap();
        assert_eq!(stale.state, StandbyState::Stale);
        assert_eq!(
            stale.describe(),
            "standby on b, copy 6m 40s old, older than its window (max_loss 5m)"
        );
    }

    #[test]
    fn a_standby_that_wouldnt_fit_says_so() {
        let mut standbys = assigned();
        standbys.records.get_mut(&db()).unwrap().fits = false;
        let evidence = evidence(&standbys, &db(), &spec(), 0).unwrap();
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
        let lost = evidence(&standbys, &db(), &spec(), 2).unwrap();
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
