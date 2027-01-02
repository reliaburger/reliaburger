//! `[app.x.standby]`: what an app states about its standby copy (#2114).
//!
//! The app states one number, `max_loss`: how much recent data it accepts
//! to lose when its node dies (the 0.4.2 plan's decided question 4). The
//! copy interval is half of it, and the downtime bound is computed and
//! shown, never configured. Everything else about the standby (which node
//! holds it, when it's re-seeded) is the leader's.
//!
//! The rules that need nothing but the spec are checked here, so a config
//! that can't have a standby is refused when it's parsed or applied
//! ([`refusal`]): a standby copies one replica's managed volumes, so the
//! app runs one replica, has a managed volume, and reads no host path. The
//! rule that needs the cluster (the volumes are on Btrfs) is the leader's,
//! at apply time.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Replicas;
use crate::config::app::AppSpec;
use crate::moves::writer_lease::LEASE;

/// How much longer than its interval a copy's age gets on a quiet cluster
/// before the next one is recorded, not counting the send: the standby
/// starts a due copy on its next placement pass and reports a finished one
/// on the pass after (every two seconds each), and the report is a Raft
/// write.
pub const COPY_POLLS: Duration = Duration::from_secs(5);

/// How long sending one interval's changes may take at the shortest window.
/// A longer window leaves half of it more.
pub const COPY_SEND: Duration = Duration::from_secs(15);

/// How long after a home that was also the leader dies the next leader
/// takes over: what that leader counts the home's silence from, since it
/// can't know when the last one heard it.
pub const LEADER_TAKEOVER: Duration = Duration::from_secs(10);

/// The shortest window an app may state: the shortest one a healthy standby
/// always fits (#3385). A copy starts every half of it, so at the home's
/// last word the newest one is at most half the window old, plus
/// [`COPY_POLLS`], [`COPY_SEND`] and [`LEADER_TAKEOVER`]; and the home may
/// write for a whole [`LEASE`] after that word. So the other half must hold
/// those four: 5 + 15 + 10 + 60 = 90 s, and the window is twice that, three
/// minutes.
pub const MIN_MAX_LOSS: Duration = Duration::from_secs(
    2 * (COPY_POLLS.as_secs() + COPY_SEND.as_secs() + LEADER_TAKEOVER.as_secs() + LEASE.as_secs()),
);

/// The longest window an app may state. Past a day, an archive in the
/// object store says the same thing more cheaply.
pub const MAX_MAX_LOSS: Duration = Duration::from_secs(24 * 3600);

/// How old a copy may be, at its home's last word, for the leader to fail
/// over onto it by itself in a window of `max_loss_ms`, in milliseconds:
/// the window less the writer lease the home may go on writing under.
pub fn oldest_usable_copy_ms(max_loss_ms: u64) -> u64 {
    max_loss_ms.saturating_sub(millis(LEASE))
}

/// The age past which a copy is late: the next one should have replaced it,
/// and it will soon be too old for the leader to fail over onto
/// ([`oldest_usable_copy_ms`]). [`LATE_WARNING`] before that age at least,
/// so an alert is out before the app loses its automatic failover.
///
/// A window under five minutes has no room for that: so long before it's too
/// old, a healthy copy (its interval, [`COPY_POLLS`] and [`COPY_SEND`]) isn't
/// due to be replaced yet. There a copy is late only once it's too old. A
/// threshold in between would come too late to warn, and a send a second over
/// [`COPY_SEND`] would cross it each time, for a copy that's still good.
pub fn late_copy_ms(max_loss_ms: u64) -> u64 {
    let interval_ms = max_loss_ms / 2;
    let too_old_ms = oldest_usable_copy_ms(max_loss_ms);
    // A long window warns once half the time between the two has gone.
    let warning_ms = millis(LATE_WARNING).max(too_old_ms.saturating_sub(interval_ms) / 2);
    let healthy_ms = interval_ms.saturating_add(millis(COPY_POLLS) + millis(COPY_SEND));
    let warned_ms = too_old_ms.saturating_sub(warning_ms);
    if warned_ms < healthy_ms {
        too_old_ms
    } else {
        warned_ms
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// How long before a copy is too old its lateness shows, where the window
/// has room: `standby_stale` takes up to 70 s to fire (metrics are
/// collected every 10 s, and a rule fires on its second evaluation, 30 s
/// apart).
pub const LATE_WARNING: Duration = Duration::from_secs(70);

/// `[app.x.standby]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandbySpec {
    /// The data-loss window the app accepts, such as `"5m"`.
    pub max_loss: MaxLoss,
    /// Who fails the app over when its home dies: the leader, by itself,
    /// once the home has been dead for two minutes (`"auto"`, the default),
    /// or only an operator, with `relish volumes failover` (`"manual"`).
    #[serde(default, skip_serializing_if = "FailoverMode::is_auto")]
    pub failover: FailoverMode,
}

/// Who fails a standby-protected app over (the plan's decided question 2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailoverMode {
    /// The leader, once the home has been dead for `failover_after` and
    /// silent for the writer lease and its margin.
    #[default]
    Auto,
    /// Only `relish volumes failover`.
    Manual,
}

impl FailoverMode {
    /// Whether it's the default.
    pub fn is_auto(&self) -> bool {
        *self == FailoverMode::Auto
    }

    /// The word the spec and `relish inspect` use.
    pub fn as_str(self) -> &'static str {
        match self {
            FailoverMode::Auto => "auto",
            FailoverMode::Manual => "manual",
        }
    }
}

impl StandbySpec {
    /// What a node's share of the app, and the app's rollout version, keep
    /// of its standby: that it has one, with the window normalised to
    /// [`MAX_MAX_LOSS`]. A replica of a standby-protected app is started
    /// under the writer lease, and the process owner takes a lease only for
    /// a workload started leased (#2114, group 4's #3263), so declaring or
    /// removing a standby rolls each replica once. The window is the
    /// leader's and the copy loop's, so changing it restarts nothing; nor
    /// does choosing who fails it over.
    pub fn protection_marker(standby: Option<&StandbySpec>) -> Option<StandbySpec> {
        standby.map(|_| StandbySpec {
            max_loss: MaxLoss(MAX_MAX_LOSS),
            failover: FailoverMode::Auto,
        })
    }

    /// How often the home node takes a cut and sends it: half the window.
    /// The other half is for sending it, and for what the home may write
    /// after its last word ([`MIN_MAX_LOSS`]).
    pub fn copy_interval(&self) -> Duration {
        self.max_loss.duration() / 2
    }
}

/// An app's data-loss window: written like the other durations in an app
/// (`"90s"`, `"5m"`, `"1h"`) and written back as seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MaxLoss(Duration);

/// Why a `max_loss` was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MaxLossError {
    /// It isn't a duration.
    #[error("max_loss {0:?} isn't a duration such as \"5m\", \"90s\" or \"1h\"")]
    Unparseable(String),
    /// It's shorter than [`MIN_MAX_LOSS`].
    #[error(
        "max_loss {0:?} is shorter than 3m, the shortest window a standby can keep: the copy is \
         half of it old before the next one starts, and a node cut off from the cluster may go \
         on writing for a minute before its app is stopped"
    )]
    TooShort(String),
    /// It's longer than [`MAX_MAX_LOSS`].
    #[error(
        "max_loss {0:?} is longer than 24h; for a window that long, schedule snapshots to the \
         object store instead"
    )]
    TooLong(String),
}

impl MaxLoss {
    /// A window of `duration`, if it's in range.
    pub fn new(duration: Duration) -> Result<Self, MaxLossError> {
        let shown = || format!("{}s", duration.as_secs());
        if duration < MIN_MAX_LOSS {
            return Err(MaxLossError::TooShort(shown()));
        }
        if duration > MAX_MAX_LOSS {
            return Err(MaxLossError::TooLong(shown()));
        }
        Ok(Self(duration))
    }

    /// The window itself.
    pub fn duration(self) -> Duration {
        self.0
    }

    /// The window in milliseconds, as record ages are counted.
    pub fn as_millis(self) -> u64 {
        u64::try_from(self.0.as_millis()).unwrap_or(u64::MAX)
    }
}

impl FromStr for MaxLoss {
    type Err = MaxLossError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let duration = crate::meat::deploy_types::parse_duration(value)
            .ok_or_else(|| MaxLossError::Unparseable(value.to_string()))?;
        Self::new(duration).map_err(|error| match error {
            MaxLossError::TooShort(_) => MaxLossError::TooShort(value.to_string()),
            MaxLossError::TooLong(_) => MaxLossError::TooLong(value.to_string()),
            other => other,
        })
    }
}

impl TryFrom<String> for MaxLoss {
    type Error = MaxLossError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<MaxLoss> for String {
    fn from(value: MaxLoss) -> Self {
        format!("{}s", value.0.as_secs())
    }
}

impl fmt::Display for MaxLoss {
    /// The shortest of `1h`, `5m` or `90s` that says it exactly.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0.as_secs();
        if secs.is_multiple_of(3600) {
            write!(f, "{}h", secs / 3600)
        } else if secs.is_multiple_of(60) {
            write!(f, "{}m", secs / 60)
        } else {
            write!(f, "{secs}s")
        }
    }
}

/// Why an app's spec can't have a standby, from the spec alone, or `None`
/// when it can (or has no `[standby]`). The words name the fix.
pub fn refusal(spec: &AppSpec) -> Option<String> {
    spec.standby.as_ref()?;
    // A standby keeps one copy of one replica's volumes (decided question
    // 6): an app with replicas usually replicates its own data.
    if spec.replicas == Replicas::DaemonSet {
        return Some(
            "a standby copies one replica's volumes, and a daemon set runs one on every node; \
             give it replicas = 1, or drop [standby]"
                .to_string(),
        );
    }
    if spec.autoscale.is_some() {
        return Some(
            "a standby copies one replica's volumes, and an autoscaled app may run several; \
             drop [autoscale] or the standby"
                .to_string(),
        );
    }
    if let Replicas::Fixed(count) = spec.replicas
        && count != 1
    {
        return Some(format!(
            "a standby copies one replica's volumes, and this app runs {count}; give it \
             replicas = 1, or let its replicas copy their own data"
        ));
    }
    if let Some(volume) = spec.volumes.iter().find(|volume| volume.source.is_some()) {
        return Some(format!(
            "volume {} is a host path, whose data stays on its node: a standby copies only \
             managed volumes (drop `source`)",
            volume.path.display()
        ));
    }
    if !spec.volumes.iter().any(|volume| volume.source.is_none()) {
        return Some(
            "the app has no managed volume, so there's nothing for a standby to copy; add a \
             [[volumes]] entry without `source`, or drop [standby]"
                .to_string(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(text: &str) -> AppSpec {
        toml::from_str(text).unwrap()
    }

    const DB: &str = "image = 'postgres:17'\n\
                      [[volumes]]\npath = '/var/lib/postgresql/data'\nsize = '10Gi'\n";

    #[test]
    fn max_loss_reads_the_usual_durations_and_writes_seconds() {
        let spec = app(&format!("{DB}[standby]\nmax_loss = '5m'\n"));
        let standby = spec.standby.unwrap();
        assert_eq!(standby.max_loss.duration(), Duration::from_secs(300));
        assert_eq!(standby.copy_interval(), Duration::from_secs(150));
        assert_eq!(standby.max_loss.to_string(), "5m");
        let json = serde_json::to_string(&standby).unwrap();
        assert_eq!(json, r#"{"max_loss":"300s"}"#);
        let back: StandbySpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, standby);
    }

    #[test]
    fn max_loss_out_of_range_or_unreadable_is_refused_with_the_value() {
        for (value, expected) in [
            ("30s", MaxLossError::TooShort("30s".into())),
            ("2m", MaxLossError::TooShort("2m".into())),
            ("179s", MaxLossError::TooShort("179s".into())),
            ("2d", MaxLossError::Unparseable("2d".into())),
            ("25h", MaxLossError::TooLong("25h".into())),
            ("soon", MaxLossError::Unparseable("soon".into())),
        ] {
            assert_eq!(value.parse::<MaxLoss>(), Err(expected), "{value}");
        }
        assert!("3m".parse::<MaxLoss>().is_ok());
        assert!("24h".parse::<MaxLoss>().is_ok());
        let error = toml::from_str::<AppSpec>(&format!("{DB}[standby]\nmax_loss = '2m'\n"))
            .unwrap_err()
            .to_string();
        for part in ["\"2m\" is shorter than 3m", "on writing for a minute"] {
            assert!(error.contains(part), "{part}: {error}");
        }
    }

    /// #3385: the shortest window is the shortest one whose healthy copy,
    /// at its oldest, still fits with the lease the home may write under.
    #[test]
    fn a_healthy_copy_at_its_oldest_fits_the_shortest_window() {
        let shortest = StandbySpec {
            max_loss: MaxLoss::new(MIN_MAX_LOSS).unwrap(),
            failover: FailoverMode::Auto,
        };
        let oldest = shortest.copy_interval() + COPY_POLLS + COPY_SEND + LEADER_TAKEOVER;
        assert_eq!(
            u64::try_from(oldest.as_millis()).unwrap(),
            oldest_usable_copy_ms(shortest.max_loss.as_millis())
        );
        assert_eq!(MIN_MAX_LOSS, Duration::from_secs(180));
    }

    /// #3385: from five minutes up a copy is called late well before it's
    /// too old to fail over onto, and never while it's as young as a healthy
    /// one gets. Under five minutes late means too old, so a send a little
    /// over its time doesn't turn the warning on and off.
    #[test]
    fn a_copy_is_late_before_it_is_too_old_and_after_a_healthy_one() {
        for secs in (180..=1200).chain([3600, 7200, 86_400]) {
            let window = secs * 1000;
            let (late, too_old) = (late_copy_ms(window), oldest_usable_copy_ms(window));
            let healthy = window / 2 + millis(COPY_POLLS + COPY_SEND);
            assert!(late >= healthy, "{secs}s: {late} against {healthy}");
            if secs >= 300 {
                assert!(too_old - late >= millis(LATE_WARNING), "{secs}s");
            } else {
                assert_eq!(late, too_old, "{secs}s");
            }
        }
        assert_eq!(late_copy_ms(180_000), 120_000);
        assert_eq!(late_copy_ms(300_000), 170_000);
        assert_eq!(late_copy_ms(600_000), 420_000);
        assert_eq!(late_copy_ms(3_600_000), 2_670_000);
    }

    #[test]
    fn a_standby_table_takes_only_max_loss_and_failover() {
        let error =
            toml::from_str::<AppSpec>(&format!("{DB}[standby]\nmax_loss = '5m'\nnode = 'b'\n"))
                .unwrap_err()
                .to_string();
        assert!(error.contains("unknown field"), "{error}");
        assert!(toml::from_str::<AppSpec>(&format!("{DB}[standby]\n")).is_err());
    }

    /// #2114, the plan's question 2: an app may say only an operator fails
    /// it over. The leader's default isn't written back.
    #[test]
    fn failover_is_automatic_unless_the_app_says_manual() {
        let auto = app(&format!("{DB}[standby]\nmax_loss = '5m'\n"))
            .standby
            .unwrap();
        assert_eq!(auto.failover, FailoverMode::Auto);
        assert_eq!(
            serde_json::to_string(&auto).unwrap(),
            r#"{"max_loss":"300s"}"#
        );
        let manual = app(&format!(
            "{DB}[standby]\nmax_loss = '5m'\nfailover = 'manual'\n"
        ))
        .standby
        .unwrap();
        assert_eq!(manual.failover, FailoverMode::Manual);
        assert_eq!(
            serde_json::to_string(&manual).unwrap(),
            r#"{"max_loss":"300s","failover":"manual"}"#
        );
        let error = toml::from_str::<AppSpec>(&format!(
            "{DB}[standby]\nmax_loss = '5m'\nfailover = 'sometimes'\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("unknown variant"), "{error}");
        // Who fails it over is the leader's business: it restarts nothing.
        assert_eq!(
            StandbySpec::protection_marker(Some(&auto)),
            StandbySpec::protection_marker(Some(&manual))
        );
    }

    #[test]
    fn the_protection_marker_keeps_that_there_is_a_standby_not_its_window() {
        let five = StandbySpec {
            max_loss: "5m".parse().unwrap(),
            failover: FailoverMode::Auto,
        };
        let hour = StandbySpec {
            max_loss: "1h".parse().unwrap(),
            failover: FailoverMode::Auto,
        };
        assert_eq!(
            StandbySpec::protection_marker(Some(&five)),
            StandbySpec::protection_marker(Some(&hour))
        );
        assert!(StandbySpec::protection_marker(Some(&five)).is_some());
        assert_eq!(StandbySpec::protection_marker(None), None);
    }

    #[test]
    fn display_picks_the_shortest_exact_unit() {
        for (secs, shown) in [(180, "3m"), (190, "190s"), (3600, "1h"), (5400, "90m")] {
            assert_eq!(
                MaxLoss::new(Duration::from_secs(secs)).unwrap().to_string(),
                shown
            );
        }
    }

    #[test]
    fn one_replica_with_a_managed_volume_may_have_a_standby() {
        assert_eq!(
            refusal(&app(&format!("{DB}[standby]\nmax_loss = '5m'\n"))),
            None
        );
        // Two managed volumes are fine; their cuts are taken one after
        // the other (decided question 6).
        assert_eq!(
            refusal(&app(&format!(
                "{DB}[[volumes]]\npath = '/wal'\n[standby]\nmax_loss = '5m'\n"
            ))),
            None
        );
        // No [standby], nothing to refuse.
        assert_eq!(refusal(&app("image = 'a:1'\nreplicas = 3\n")), None);
    }

    #[test]
    fn each_shape_a_standby_cant_copy_is_refused_by_name() {
        let cases = [
            ("replicas = 3\n", "", "this app runs 3"),
            ("replicas = '*'\n", "", "daemon set"),
            (
                "",
                "[autoscale]\nmin = 1\nmax = 3\nmetric = 'cpu'\ntarget = '70%'\n",
                "autoscaled",
            ),
        ];
        for (top, table, expected) in cases {
            let spec = app(&format!("{top}{DB}{table}[standby]\nmax_loss = '5m'\n"));
            let reason = refusal(&spec).unwrap_or_default();
            assert!(reason.contains(expected), "{top}{table}: {reason}");
        }
        let host = app(
            "image = 'a:1'\n[[volumes]]\npath = '/data'\nsource = '/srv/data'\n\
             [standby]\nmax_loss = '5m'\n",
        );
        let reason = refusal(&host).unwrap_or_default();
        assert!(reason.contains("/data is a host path"), "{reason}");
        let none = app("image = 'a:1'\n[standby]\nmax_loss = '5m'\n");
        let reason = refusal(&none).unwrap_or_default();
        assert!(reason.contains("no managed volume"), "{reason}");
    }
}
