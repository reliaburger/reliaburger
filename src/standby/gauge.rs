//! How each standby stands, as the app's home sees it (#2114).
//!
//! Every collection tick, the home writes into its own metrics, for each
//! standby it's the home of, labelled `app="namespace/name"`:
//!
//! - with a recorded cut, `reliaburger_standby_copy_age_seconds`,
//!   `reliaburger_standby_copy_age_ratio` (the age over the app's
//!   `max_loss`) and `reliaburger_standby_copy_late_ratio` (the age over
//!   the one at which the copy is late, [`super::spec::late_copy_ms`]);
//!   Mayo's `standby_stale` rule fires when that last one passes 1, before
//!   the copy is too old for the leader to fail over onto by itself;
//! - while the first copy of a generation is on its way,
//!   `reliaburger_standby_seeding_ratio`: how long it has been seeding over
//!   `max_loss` plus [`super::types::SEED_ALLOWANCE_SECS`]; `standby_seeding_slow` fires
//!   past 1;
//! - while no node can hold one, `reliaburger_standby_lost` at 1;
//!   `standby_lost` fires on it;
//! - when the app was started afresh on this node with a new volume and
//!   its standby keeps the last copy of the old one,
//!   `reliaburger_standby_new_volume` at 1, instead of the others (the
//!   old home is gone, so this node writes it); `standby_new_volume`
//!   fires on it. A volume made again in place on the home writes the same
//!   series, with `in_place_at="<node>"`.
//!
//! The home, not the standby, because the alerts matter most when the
//! standby is the node that's cut off: the home keeps hearing the leader.
//! The worker stores what the leader last said; the ages are computed when
//! the collector reads them (review of #3288), so a home that stops
//! hearing the leader keeps reporting a copy that grows older, rather than
//! the age it last heard of.
//!
//! A series an alert reads that the home stops writing (it isn't the home
//! any more after a failover, or its standby went from current to seeding)
//! gets one last sample of 0 (#3364). Without it, the alert would fire on
//! for minutes after the leader's record shows a fresh copy: the evaluator
//! keeps a firing alert through ten evaluations with no reading, so that
//! one missed collection can't resolve it.

use std::collections::{BTreeMap, HashSet};
use std::sync::{LazyLock, Mutex};

use super::node::HomeStandby;
use super::types::{StandbyPhase, seed_deadline_ms};
use crate::mayo::collector::CollectedMetric;
use crate::mayo::types::MetricKey;

/// The copy's age, in seconds.
pub const AGE_METRIC: &str = "reliaburger_standby_copy_age_seconds";

/// The copy's age over the app's `max_loss`, for a dashboard: no rule reads
/// it, since a copy is too old for an automatic failover well before 1.
pub const RATIO_METRIC: &str = "reliaburger_standby_copy_age_ratio";

/// The copy's age over the age at which it's late
/// ([`super::spec::late_copy_ms`]): past 1, the next copy is overdue, and
/// this one will soon be too old for the leader to fail over onto. What
/// `standby_stale` reads.
pub const LATE_METRIC: &str = "reliaburger_standby_copy_late_ratio";

/// How long a first copy has been on its way, over `max_loss` plus
/// [`super::types::SEED_ALLOWANCE_SECS`]: past 1, it's slow.
pub const SEEDING_METRIC: &str = "reliaburger_standby_seeding_ratio";

/// 1 while no node can hold the app's standby.
pub const LOST_METRIC: &str = "reliaburger_standby_lost";

/// 1 while the app runs on a new volume and its standby keeps the old
/// one's last copy.
pub const NEW_VOLUME_METRIC: &str = "reliaburger_standby_new_volume";

static HOMES: LazyLock<Mutex<BTreeMap<String, Vec<HomeStandby>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// A `std::sync::Mutex` held only to swap or copy a short list, never
// across an `.await`.
fn homes() -> std::sync::MutexGuard<'static, BTreeMap<String, Vec<HomeStandby>>> {
    HOMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// The samples for `homes` at `now_unix_ms`, on the home's own clock.
pub fn samples_for(homes: &[HomeStandby], now_unix_ms: u64) -> Vec<(MetricKey, f64)> {
    let mut samples = Vec::new();
    for home in homes {
        let key = |name: &str| {
            MetricKey::with_labels(
                name,
                BTreeMap::from([("app".to_string(), home.app.to_string())]),
            )
        };
        let window = home.max_loss_ms.max(1) as f64;
        if home.new_volume {
            let mut labels = BTreeMap::from([("app".to_string(), home.app.to_string())]);
            if let Some(node) = &home.in_place_at {
                labels.insert("in_place_at".to_string(), node.0.clone());
            }
            samples.push((MetricKey::with_labels(NEW_VOLUME_METRIC, labels), 1.0));
            continue;
        }
        match (home.phase, home.taken_at_unix_ms) {
            (StandbyPhase::Lost, _) => samples.push((key(LOST_METRIC), 1.0)),
            (_, Some(taken_at)) => {
                let age_ms = now_unix_ms.saturating_sub(taken_at);
                samples.push((key(AGE_METRIC), age_ms as f64 / 1000.0));
                samples.push((key(RATIO_METRIC), age_ms as f64 / window));
                let late_ms = super::spec::late_copy_ms(home.max_loss_ms).max(1) as f64;
                samples.push((key(LATE_METRIC), age_ms as f64 / late_ms));
            }
            (_, None) => {
                let seeding_ms = now_unix_ms.saturating_sub(home.assigned_at_unix_ms);
                let deadline = seed_deadline_ms(home.max_loss_ms).max(1) as f64;
                samples.push((key(SEEDING_METRIC), seeding_ms as f64 / deadline));
            }
        }
    }
    samples
}

/// The series an alert rule reads: the ones that end on a 0 when the home
/// stops writing them.
const ALERTED: [&str; 4] = [LATE_METRIC, SEEDING_METRIC, LOST_METRIC, NEW_VOLUME_METRIC];

/// The samples for `homes` at `now_unix_ms`, plus a 0 for each alerted
/// series in `written` (what the last call wrote) that isn't written now,
/// and the alerted series written this time, for the next call (#3364).
pub fn samples_after(
    written: &HashSet<MetricKey>,
    homes: &[HomeStandby],
    now_unix_ms: u64,
) -> (Vec<(MetricKey, f64)>, HashSet<MetricKey>) {
    let mut samples = samples_for(homes, now_unix_ms);
    let now: HashSet<MetricKey> = samples
        .iter()
        .map(|(key, _)| key)
        .filter(|key| ALERTED.contains(&key.name.0.as_str()))
        .cloned()
        .collect();
    samples.extend(written.difference(&now).map(|ended| (ended.clone(), 0.0)));
    (samples, now)
}

static WRITTEN: LazyLock<Mutex<BTreeMap<String, HashSet<MetricKey>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// As `homes()`: a short swap, never held across an `.await`.
fn written() -> std::sync::MutexGuard<'static, BTreeMap<String, HashSet<MetricKey>>> {
    WRITTEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Count `series` among what `node` last wrote, so each alerted one it
/// doesn't write on its next tick ends on a 0. Bun passes the series of
/// the alerts it restored as firing at startup: a node restarted after it
/// stopped being an app's home would otherwise keep that app's
/// `standby_stale` firing for ten evaluations (review of #3364).
///
/// They count only once the node has heard the leader (the first
/// [`record`] for it): until then it doesn't know which standbys it's the
/// home of, and a node that still is, with a copy that really is stale,
/// would end its own alert with a false all-clear.
pub fn remember_written(node: &str, series: impl IntoIterator<Item = MetricKey>) {
    let alerted: Vec<MetricKey> = series
        .into_iter()
        .filter(|key| ALERTED.contains(&key.name.0.as_str()))
        .collect();
    if alerted.is_empty() {
        return;
    }
    restored()
        .entry(node.to_string())
        .or_default()
        .extend(alerted);
}

static RESTORED: LazyLock<Mutex<BTreeMap<String, HashSet<MetricKey>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// As `homes()`: a short swap, never held across an `.await`.
fn restored() -> std::sync::MutexGuard<'static, BTreeMap<String, HashSet<MetricKey>>> {
    RESTORED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Store what the leader last said of the standbys `node` is the home of.
pub fn record(node: &str, current: &[HomeStandby]) {
    homes().insert(node.to_string(), current.to_vec());
}

/// What `node` writes on its collection tick, computed now.
pub fn samples(node: &str) -> Vec<CollectedMetric> {
    let heard = homes().get(node).cloned();
    let mut before = written().remove(node).unwrap_or_default();
    if heard.is_some() {
        before.extend(restored().remove(node).unwrap_or_default());
    }
    let current = heard.unwrap_or_default();
    let mut written = written();
    let (samples, now) = samples_after(&before, &current, now_unix_ms());
    if !now.is_empty() {
        written.insert(node.to_string(), now);
    }
    drop(written);
    samples
        .into_iter()
        .map(|(key, value)| CollectedMetric { key, value })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::types::AppId;
    use crate::standby::types::SEED_ALLOWANCE_SECS;

    fn home(phase: StandbyPhase, taken_at: Option<u64>) -> HomeStandby {
        HomeStandby {
            app: AppId::new("db", "default"),
            phase,
            max_loss_ms: 300_000,
            assigned_at_unix_ms: 1_000,
            taken_at_unix_ms: taken_at,
            new_volume: false,
            in_place_at: None,
        }
    }

    fn by_name(readings: &[(MetricKey, f64)]) -> BTreeMap<String, f64> {
        readings
            .iter()
            .map(|(key, value)| (key.name.0.clone(), *value))
            .collect()
    }

    #[test]
    fn the_home_reports_its_copys_age_and_its_share_of_the_window() {
        let readings = samples_for(&[home(StandbyPhase::Current, Some(1_000))], 451_000);
        let named = by_name(&readings);
        assert_eq!(named[AGE_METRIC], 450.0);
        assert_eq!(named[RATIO_METRIC], 1.5);
        // #3385: against the 2m 50s at which a 5m window's copy is late.
        assert_eq!(named[LATE_METRIC], 450.0 / 170.0);
        assert_eq!(named.len(), 3);
        assert!(
            readings
                .iter()
                .all(|(key, _)| key.labels.get("app").map(String::as_str) == Some("default/db"))
        );
    }

    /// Review of #3288: a standby being seeded, or replaced, reports how
    /// long it has been seeding against its deadline, and a lost one says
    /// so, so neither goes quiet when things get worse.
    #[test]
    fn seeding_and_lost_standbys_have_their_own_series() {
        let deadline = (300_000 + SEED_ALLOWANCE_SECS * 1000) as f64;
        let seeding = by_name(&samples_for(
            &[home(StandbyPhase::Seeding, None)],
            1_000 + 390_000,
        ));
        assert_eq!(seeding.len(), 1);
        assert_eq!(seeding[SEEDING_METRIC], 390_000.0 / deadline);
        let lost = by_name(&samples_for(&[home(StandbyPhase::Lost, None)], 5));
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[LOST_METRIC], 1.0);
        // Review of #3288: an app started afresh on a new volume, whose
        // standby keeps the old copy, says only that.
        let mut pinned = home(StandbyPhase::Current, Some(1_000));
        pinned.new_volume = true;
        let pinned = by_name(&samples_for(&[pinned], 999_999));
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[NEW_VOLUME_METRIC], 1.0);
        // Follow-up to #3288: made again in place, it says where.
        let mut in_place = home(StandbyPhase::Current, Some(1_000));
        in_place.new_volume = true;
        in_place.in_place_at = Some(crate::meat::NodeId::new("a"));
        let readings = samples_for(&[in_place], 5);
        assert_eq!(
            readings[0].0.labels.get("in_place_at").map(String::as_str),
            Some("a")
        );
    }

    /// #3364: a series the home stops writing (it isn't the home any more
    /// after a failover, or its standby went back to seeding) ends on a
    /// zero, once, so the alert on it resolves at the next evaluation
    /// instead of firing on for minutes after the leader's record shows a
    /// fresh copy.
    #[test]
    fn a_series_the_home_stops_writing_ends_on_zero_once() {
        let stale = home(StandbyPhase::Current, Some(1_000));
        let (first, written) = samples_after(&HashSet::new(), &[stale], 451_000);
        assert_eq!(by_name(&first)[LATE_METRIC], 450.0 / 170.0);
        // No longer the home: the ratio ends on 0; the age, which no rule
        // reads, just stops.
        let (ended, written) = samples_after(&written, &[], 452_000);
        assert_eq!(ended.len(), 1, "{ended:?}");
        assert_eq!(ended[0].0.name.0, LATE_METRIC);
        assert_eq!(
            ended[0].0.labels.get("app").map(String::as_str),
            Some("default/db")
        );
        assert_eq!(ended[0].1, 0.0);
        let (after, written) = samples_after(&written, &[], 453_000);
        assert!(after.is_empty(), "{after:?}");
        assert!(written.is_empty());
        // A new generation seeding: the ratio ends, the seeding series starts.
        let (_, written) = samples_after(
            &HashSet::new(),
            &[home(StandbyPhase::Current, Some(1_000))],
            451_000,
        );
        let (switched, _) = samples_after(&written, &[home(StandbyPhase::Seeding, None)], 452_000);
        let named = by_name(&switched);
        assert_eq!(named[LATE_METRIC], 0.0);
        assert!(named.contains_key(SEEDING_METRIC));
    }

    /// Review of #3364: a node restarted with a `standby_stale` restored
    /// as firing, for an app it's no longer the home of, ends the series
    /// on a 0 at its first tick, so the alert resolves at once.
    #[test]
    fn a_restored_standby_alert_ends_on_zero_when_its_series_isnt_written() {
        use crate::mayo::alert::AlertEvaluator;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts-firing.json");
        // What the node saved before it restarted: a stale standby, and an
        // alert no standby series answers for.
        let saved = r#"{"alerts":[{"rule_name":"standby_stale","labels":{"app":"default/db"},"since_unix_secs":1},{"rule_name":"disk_high","labels":{},"since_unix_secs":1}]}"#;
        std::fs::write(&path, saved).unwrap();
        let mut after = AlertEvaluator::with_thresholds(&Default::default());
        assert_eq!(after.restore_firing(&path), 2);
        remember_written("gauge-test-restored", after.firing_series());
        // Before the node hears the leader it doesn't know: nothing ends.
        assert!(samples("gauge-test-restored").is_empty());
        // The leader says it isn't the home any more.
        record("gauge-test-restored", &[]);
        let first = samples("gauge-test-restored");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].key.name.0, LATE_METRIC);
        assert_eq!(first[0].value, 0.0);
        let latest = first
            .into_iter()
            .map(|sample| (sample.key, sample.value))
            .collect();
        after.evaluate(&latest);
        assert!(
            after
                .firing_alerts()
                .iter()
                .all(|alert| alert.rule_name != "standby_stale")
        );
        assert!(samples("gauge-test-restored").is_empty());
    }

    /// Review of #3364: a node restarted while it's still the home of an
    /// app whose copy really is stale keeps its restored alert firing: no
    /// 0 before it hears the leader, and none after, as it still writes
    /// the series.
    #[test]
    fn a_restored_standby_alert_on_a_node_still_the_home_keeps_firing() {
        let node = "gauge-test-still-home";
        let ratio = MetricKey::with_labels(
            LATE_METRIC,
            BTreeMap::from([("app".to_string(), "default/db".to_string())]),
        );
        remember_written(node, [ratio.clone()]);
        assert!(samples(node).is_empty());
        // The copy was taken at 1 s since the epoch: decades old now.
        record(node, &[home(StandbyPhase::Current, Some(1_000))]);
        for _ in 0..2 {
            let ticks = samples(node);
            let ratios: Vec<f64> = ticks
                .iter()
                .filter(|sample| sample.key == ratio)
                .map(|sample| sample.value)
                .collect();
            assert_eq!(ratios.len(), 1);
            assert!(ratios[0] > 1.0);
        }
    }

    /// #3364: the old home's `standby_stale` resolves at the first
    /// evaluation after the leader tells it the app's home is elsewhere.
    #[test]
    fn the_old_homes_stale_alert_resolves_once_it_isnt_the_home() {
        use crate::mayo::alert::{AlertEvaluator, AlertRule, builtin_rules};
        let rules: Vec<AlertRule> = builtin_rules(&Default::default())
            .into_iter()
            .filter(|rule| rule.name.starts_with("standby_"))
            .map(|rule| AlertRule {
                for_duration: std::time::Duration::ZERO,
                ..rule
            })
            .collect();
        let mut evaluator = AlertEvaluator::new(rules);
        let latest = |samples: Vec<(MetricKey, f64)>| samples.into_iter().collect();
        let stale = home(StandbyPhase::Current, Some(1_000));
        let (cut_off, written) = samples_after(&HashSet::new(), &[stale], 451_000);
        evaluator.evaluate(&latest(cut_off.clone()));
        evaluator.evaluate(&latest(cut_off));
        assert_eq!(evaluator.firing_alerts().len(), 1);
        let (moved, _) = samples_after(&written, &[], 452_000);
        evaluator.evaluate(&latest(moved));
        assert!(evaluator.firing_alerts().is_empty());
    }

    /// Review of #3288: the age is computed when it's read, so it keeps
    /// growing while the home hears nothing new from the leader.
    #[test]
    fn the_age_grows_between_polls() {
        record("gauge-test-a", &[home(StandbyPhase::Current, Some(1_000))]);
        let read = |samples: Vec<CollectedMetric>| {
            samples
                .iter()
                .find(|sample| sample.key.name.0 == AGE_METRIC)
                .map(|sample| sample.value)
                .unwrap()
        };
        let first = read(samples("gauge-test-a"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(read(samples("gauge-test-a")) > first);
        assert!(samples("gauge-test-other").is_empty());
        record("gauge-test-a", &[]);
        // The ratio ends on one 0 (#3364), then nothing.
        let ended = samples("gauge-test-a");
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].value, 0.0);
        assert!(samples("gauge-test-a").is_empty());
    }
}
