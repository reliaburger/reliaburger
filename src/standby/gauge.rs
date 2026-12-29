//! How each standby stands, as the app's home sees it (#2114).
//!
//! Every collection tick, the home writes into its own metrics, for each
//! standby it's the home of, labelled `app="namespace/name"`:
//!
//! - with a recorded cut, `reliaburger_standby_copy_age_seconds` and
//!   `reliaburger_standby_copy_age_ratio` (the age over the app's
//!   `max_loss`); Mayo's `standby_stale` rule fires when the ratio passes 1;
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

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

use super::node::HomeStandby;
use super::types::{StandbyPhase, seed_deadline_ms};
use crate::mayo::collector::CollectedMetric;
use crate::mayo::types::MetricKey;

/// The copy's age, in seconds.
pub const AGE_METRIC: &str = "reliaburger_standby_copy_age_seconds";

/// The copy's age over the app's `max_loss`: past 1, a failover now would
/// lose more than the app accepted.
pub const RATIO_METRIC: &str = "reliaburger_standby_copy_age_ratio";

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

/// Store what the leader last said of the standbys `node` is the home of.
pub fn record(node: &str, current: &[HomeStandby]) {
    homes().insert(node.to_string(), current.to_vec());
}

/// What `node` writes on its collection tick, computed now.
pub fn samples(node: &str) -> Vec<CollectedMetric> {
    let current = homes().get(node).cloned().unwrap_or_default();
    samples_for(&current, now_unix_ms())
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
        assert_eq!(named.len(), 2);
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
        assert!(samples("gauge-test-a").is_empty());
    }
}
