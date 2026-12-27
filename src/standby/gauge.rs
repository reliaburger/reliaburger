//! How old each standby copy is, as the app's home sees it (#2114).
//!
//! The home writes the age of the newest cut the leader recorded into its
//! own metrics every collection tick: `reliaburger_standby_copy_age_seconds`
//! and `reliaburger_standby_copy_age_ratio` (the age over the app's
//! `max_loss`), each labelled `app="namespace/name"`. The home, not the
//! standby, because the alert matters most when the standby is the node
//! that's cut off: the home keeps hearing the leader, and the copy it last
//! heard of keeps getting older. Mayo's built-in `standby_stale` rule fires
//! when the ratio passes 1.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

use super::node::StandbyOrder;
use crate::mayo::collector::CollectedMetric;
use crate::mayo::types::MetricKey;

/// The copy's age, in seconds.
pub const AGE_METRIC: &str = "reliaburger_standby_copy_age_seconds";

/// The copy's age over the app's `max_loss`: past 1, a failover now would
/// lose more than the app accepted.
pub const RATIO_METRIC: &str = "reliaburger_standby_copy_age_ratio";

type Readings = Vec<(MetricKey, f64)>;

static AGES: LazyLock<Mutex<BTreeMap<String, Readings>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

// A `std::sync::Mutex` held only to swap or copy a short list, never
// across an `.await`.
fn ages() -> std::sync::MutexGuard<'static, BTreeMap<String, Readings>> {
    AGES.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The samples `node` should write for `orders` at `now_unix_ms`: one age
/// and one ratio per app it's the home of, once a cut is recorded.
pub fn samples_for(node: &str, orders: &[StandbyOrder], now_unix_ms: u64) -> Readings {
    let mut samples = Vec::new();
    for order in orders.iter().filter(|order| order.home.0 == node) {
        let Some(cut) = &order.last_cut else {
            continue;
        };
        let age_ms = now_unix_ms.saturating_sub(cut.taken_at_unix_ms);
        let labels = BTreeMap::from([("app".to_string(), order.app.to_string())]);
        samples.push((
            MetricKey::with_labels(AGE_METRIC, labels.clone()),
            age_ms as f64 / 1000.0,
        ));
        samples.push((
            MetricKey::with_labels(RATIO_METRIC, labels),
            age_ms as f64 / order.max_loss_ms.max(1) as f64,
        ));
    }
    samples
}

/// Record what `node` writes on its next collection tick.
pub fn record(node: &str, orders: &[StandbyOrder], now_unix_ms: u64) {
    ages().insert(node.to_string(), samples_for(node, orders, now_unix_ms));
}

/// What `node` writes on its collection tick.
pub fn samples(node: &str) -> Vec<CollectedMetric> {
    ages()
        .get(node)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|(key, value)| CollectedMetric { key, value })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::meat::types::AppId;
    use crate::standby::StandbyCut;

    fn order(home: &str, taken_at: Option<u64>) -> StandbyOrder {
        StandbyOrder {
            app: AppId::new("db", "default"),
            home: NodeId::new(home),
            node: NodeId::new("b"),
            generation: 1,
            interval_ms: 150_000,
            max_loss_ms: 300_000,
            epoch: 0,
            volumes: vec!["/data".into()],
            last_cut: taken_at.map(|taken| StandbyCut {
                name: "g1-1".into(),
                sequence: 1,
                taken_at_unix_ms: taken,
                recorded_at_unix_ms: taken,
                epoch: 0,
                bytes: 1,
            }),
        }
    }

    #[test]
    fn the_home_reports_its_copys_age_and_its_share_of_the_window() {
        let readings = samples_for("a", &[order("a", Some(1_000))], 451_000);
        let by_name: BTreeMap<String, f64> = readings
            .iter()
            .map(|(key, value)| (key.name.0.clone(), *value))
            .collect();
        assert_eq!(by_name[AGE_METRIC], 450.0);
        assert_eq!(by_name[RATIO_METRIC], 1.5);
        assert!(
            readings
                .iter()
                .all(|(key, _)| key.labels.get("app").map(String::as_str) == Some("default/db"))
        );
    }

    #[test]
    fn nothing_before_the_first_cut_or_on_the_standby() {
        assert!(samples_for("a", &[order("a", None)], 1).is_empty());
        assert!(samples_for("b", &[order("a", Some(1))], 2).is_empty());
    }

    #[test]
    fn each_node_reads_back_only_its_own() {
        record("gauge-test-a", &[order("gauge-test-a", Some(1))], 1_001);
        assert_eq!(samples("gauge-test-a").len(), 2);
        assert!(samples("gauge-test-other").is_empty());
        record("gauge-test-a", &[], 1_002);
        assert!(samples("gauge-test-a").is_empty());
    }
}
