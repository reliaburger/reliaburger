//! Alert evaluation engine.
//!
//! Evaluates threshold-based alert rules against the MayoStore.
//! State machine: Inactive → Pending → Firing. Five built-in rules
//! cover the most common failure modes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use super::types::MetricKey;
use crate::config::node::AlertThresholds;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// An alert rule definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertRule {
    /// Unique name (e.g. `cpu_throttle`).
    pub name: String,
    /// The metric to check.
    pub metric_name: String,
    /// Threshold value.
    pub threshold: f64,
    /// Comparison operator.
    pub operator: AlertOperator,
    /// How long the condition must hold before firing.
    pub for_duration: Duration,
    /// Severity level.
    pub severity: AlertSeverity,
    /// Human-readable description.
    pub description: String,
}

/// Comparison operator for alert thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlertOperator {
    GreaterThan,
    LessThan,
}

impl AlertOperator {
    /// Evaluate the operator.
    pub fn eval(&self, value: f64, threshold: f64) -> bool {
        match self {
            AlertOperator::GreaterThan => value > threshold,
            AlertOperator::LessThan => value < threshold,
        }
    }
}

/// Alert severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlertSeverity {
    Warning,
    Critical,
}

/// The state of a single alert instance.
#[derive(Debug, Clone, PartialEq)]
pub enum AlertState {
    /// Condition not met.
    Inactive,
    /// Condition met, waiting for `for_duration` to elapse.
    Pending { since: SystemTime },
    /// Condition held for the required duration. Alert is active.
    /// `missed` counts the evaluations in a row with no reading for it.
    Firing { since: SystemTime, missed: u32 },
}

/// Evaluations in a row a firing alert may go without a reading before it
/// resolves. A series that stops for good (its app was deleted) would
/// otherwise stay firing until Bun restarts (#2387).
pub const MAX_MISSED_EVALUATIONS: u32 = 10;

/// A state transition detected during evaluation.
///
/// Returned by `evaluate()` when an alert changes from non-firing to
/// firing, or from firing to resolved. Used to trigger webhook
/// notifications.
#[derive(Debug, Clone)]
pub struct AlertTransition {
    /// Labels identifying the metric series that changed state.
    pub labels: BTreeMap<String, String>,
    pub rule_name: String,
    pub severity: AlertSeverity,
    pub description: String,
    pub kind: TransitionKind,
    /// The metric value that triggered the transition.
    pub value: Option<f64>,
    /// When the alert started firing (for firing transitions).
    pub fired_at: Option<SystemTime>,
}

/// The kind of state transition.
#[derive(Debug, Clone, PartialEq)]
pub enum TransitionKind {
    /// Alert became active (transitioned to Firing).
    Firing,
    /// Alert was resolved (transitioned from Firing to Inactive).
    Resolved,
}

/// Alert phase carried by the public API, without the evaluator's clock state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertPhase {
    /// The condition is not currently met.
    Inactive,
    /// The condition is waiting for its configured duration.
    Pending,
    /// The condition has held long enough to alert.
    Firing,
}

/// Complete response from the alert inventory endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertsResponse {
    /// Observed statuses; a missing field is not evidence of an empty list.
    pub alerts: Vec<AlertStatus>,
}

/// A snapshot of an alert for API responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertStatus {
    /// Labels identifying this independent alert instance.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Name of the evaluated rule.
    pub rule_name: String,
    /// Observed phase of this labelled instance.
    pub state: AlertPhase,
    /// Severity configured by the rule.
    pub severity: AlertSeverity,
    /// Human-readable explanation of the condition.
    pub description: String,
    /// Unix seconds when the current pending or firing phase began.
    pub since: Option<u64>,
}

/// Identity of one rule evaluated against one labelled metric series.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct AlertInstance {
    rule_name: String,
    labels: BTreeMap<String, String>,
}

/// The alerts that were firing, as Bun keeps them across a restart in
/// `<data dir>/alerts-firing.json` (#2478). Node-local state, not Raft
/// state or a wire format.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FiringAlerts {
    alerts: Vec<FiringRecord>,
}

/// One firing alert instance in [`FiringAlerts`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FiringRecord {
    rule_name: String,
    labels: BTreeMap<String, String>,
    since_unix_secs: u64,
}

impl FiringAlerts {
    /// Write to `path` atomically (temporary file, then rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        crate::sesame::identity::atomic_write(path, &json)
    }

    /// Read `path`; a missing file is empty, and so is an unreadable one,
    /// with a line on stderr, so a bad file can't stop Bun starting.
    pub fn load(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(error) => {
                crate::diag!(
                    "mayo: reading {}: {error}; no alert restored",
                    path.display()
                );
                return Self::default();
            }
        };
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            crate::diag!(
                "mayo: {} is not valid: {error}; no alert restored",
                path.display()
            );
            Self::default()
        })
    }
}

/// Evaluates alert rules independently for each labelled metric series.
pub struct AlertEvaluator {
    rules: Vec<AlertRule>,
    states: BTreeMap<AlertInstance, AlertState>,
}

impl AlertEvaluator {
    /// Create an evaluator with the given rules.
    pub fn new(rules: Vec<AlertRule>) -> Self {
        Self {
            rules,
            states: BTreeMap::new(),
        }
    }

    /// Create an evaluator with the five built-in rules at `thresholds`.
    pub fn with_thresholds(thresholds: &AlertThresholds) -> Self {
        Self::new(builtin_rules(thresholds))
    }

    /// Evaluate fresh readings without combining different label sets.
    /// Missing readings cancel inconclusive pending alerts. A firing alert
    /// recovers on an in-range reading from that same series, or after
    /// [`MAX_MISSED_EVALUATIONS`] evaluations in a row without one.
    pub fn evaluate(&mut self, latest_values: &HashMap<MetricKey, f64>) -> Vec<AlertTransition> {
        let now = SystemTime::now();
        let mut transitions = Vec::new();
        for rule in &self.rules {
            let observed: BTreeMap<_, _> = latest_values
                .iter()
                .filter(|(key, _)| counts_for(rule, key))
                .map(|(key, value)| (key.labels.clone(), *value))
                .collect();
            let labels: BTreeSet<_> = observed
                .keys()
                .cloned()
                .chain(
                    self.states
                        .keys()
                        .filter(|key| key.rule_name == rule.name)
                        .map(|key| key.labels.clone()),
                )
                .collect();
            for labels in labels {
                let instance = AlertInstance {
                    rule_name: rule.name.clone(),
                    labels,
                };
                let previous = self
                    .states
                    .get(&instance)
                    .cloned()
                    .unwrap_or(AlertState::Inactive);
                let value = observed
                    .get(&instance.labels)
                    .copied()
                    .filter(|value| value.is_finite());
                let next = next_state(rule, &previous, value, now);
                let was_firing = matches!(previous, AlertState::Firing { .. });
                let is_firing = matches!(next, AlertState::Firing { .. });
                if was_firing != is_firing {
                    transitions.push(AlertTransition {
                        labels: instance.labels.clone(),
                        rule_name: rule.name.clone(),
                        severity: rule.severity,
                        description: rule.description.clone(),
                        kind: if is_firing {
                            TransitionKind::Firing
                        } else {
                            TransitionKind::Resolved
                        },
                        value,
                        fired_at: match next {
                            AlertState::Firing { since, .. } => Some(since),
                            _ => None,
                        },
                    });
                }
                // Retired inactive series do not grow the state map indefinitely.
                // A firing series stays until its telemetry proves recovery
                // or it has been missing for MAX_MISSED_EVALUATIONS.
                if value.is_none() && next == AlertState::Inactive {
                    self.states.remove(&instance);
                } else {
                    self.states.insert(instance, next);
                }
            }
        }
        transitions
    }

    /// The firing alerts, for [`FiringAlerts::save`]. Pending ones aren't
    /// kept: after a restart their timer starts again, which can only delay
    /// a firing, never lose a resolve.
    pub fn firing_records(&self) -> FiringAlerts {
        FiringAlerts {
            alerts: self
                .states
                .iter()
                .filter_map(|(instance, state)| match state {
                    AlertState::Firing { since, .. } => Some(FiringRecord {
                        rule_name: instance.rule_name.clone(),
                        labels: instance.labels.clone(),
                        since_unix_secs: since
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs(),
                    }),
                    _ => None,
                })
                .collect(),
        }
    }

    /// The metric series each firing alert reads: its rule's metric with
    /// the alert's labels.
    pub fn firing_series(&self) -> Vec<MetricKey> {
        self.states
            .iter()
            .filter(|(_, state)| matches!(state, AlertState::Firing { .. }))
            .filter_map(|(instance, _)| {
                let rule = self
                    .rules
                    .iter()
                    .find(|rule| rule.name == instance.rule_name)?;
                Some(MetricKey::with_labels(
                    &rule.metric_name,
                    instance.labels.clone(),
                ))
            })
            .collect()
    }

    /// Save the firing alerts to `path` (#2478). Blocking file I/O.
    pub fn save_firing(&self, path: &Path) -> std::io::Result<()> {
        self.firing_records().save(path)
    }

    /// Mark the alerts saved at `path` as firing again, skipping any whose
    /// rule no longer exists. Returns how many were restored. A missing or
    /// unreadable file restores nothing. Blocking file I/O.
    pub fn restore_firing(&mut self, path: &Path) -> usize {
        let mut restored = 0;
        for record in FiringAlerts::load(path).alerts {
            if !self.rules.iter().any(|rule| rule.name == record.rule_name) {
                continue;
            }
            let instance = AlertInstance {
                rule_name: record.rule_name,
                labels: record.labels,
            };
            let since = SystemTime::UNIX_EPOCH + Duration::from_secs(record.since_unix_secs);
            self.states
                .insert(instance, AlertState::Firing { since, missed: 0 });
            restored += 1;
        }
        restored
    }

    /// Get all firing labelled alert instances.
    pub fn firing_alerts(&self) -> Vec<AlertStatus> {
        self.all_statuses()
            .into_iter()
            .filter(|status| status.state == AlertPhase::Firing)
            .collect()
    }

    /// Get every known series; an unobserved rule has one inactive status.
    pub fn all_statuses(&self) -> Vec<AlertStatus> {
        let mut statuses = Vec::new();
        for rule in &self.rules {
            let mut found = false;
            for (instance, state) in self
                .states
                .iter()
                .filter(|(key, _)| key.rule_name == rule.name)
            {
                found = true;
                statuses.push(status_for(rule, instance.labels.clone(), state));
            }
            if !found {
                statuses.push(status_for(rule, BTreeMap::new(), &AlertState::Inactive));
            }
        }
        statuses
    }
}

/// Whether `key` is a series `rule` judges: one with the rule's metric
/// name, and, for a rule on a node metric (`node_*`), only the node's own
/// series. Anything with an `app` label is an app's, and an app must not
/// raise the node's alerts (#2387).
fn counts_for(rule: &AlertRule, key: &MetricKey) -> bool {
    key.name.0 == rule.metric_name
        && !(rule.metric_name.starts_with("node_") && key.labels.contains_key("app"))
}

fn next_state(
    rule: &AlertRule,
    previous: &AlertState,
    value: Option<f64>,
    now: SystemTime,
) -> AlertState {
    match (previous, value) {
        (AlertState::Firing { since, missed }, None) => {
            if missed + 1 >= MAX_MISSED_EVALUATIONS {
                AlertState::Inactive
            } else {
                AlertState::Firing {
                    since: *since,
                    missed: missed + 1,
                }
            }
        }
        (_, None) => AlertState::Inactive,
        (AlertState::Inactive, Some(value)) if rule.operator.eval(value, rule.threshold) => {
            AlertState::Pending { since: now }
        }
        (AlertState::Pending { since }, Some(value))
            if rule.operator.eval(value, rule.threshold) =>
        {
            if now.duration_since(*since).unwrap_or_default() >= rule.for_duration {
                AlertState::Firing {
                    since: *since,
                    missed: 0,
                }
            } else {
                previous.clone()
            }
        }
        (AlertState::Firing { since, .. }, Some(value))
            if rule.operator.eval(value, rule.threshold) =>
        {
            AlertState::Firing {
                since: *since,
                missed: 0,
            }
        }
        (_, Some(_)) => AlertState::Inactive,
    }
}

fn status_for(
    rule: &AlertRule,
    labels: BTreeMap<String, String>,
    state: &AlertState,
) -> AlertStatus {
    let (phase, since) = match state {
        AlertState::Inactive => (AlertPhase::Inactive, None),
        AlertState::Pending { since } => (AlertPhase::Pending, Some(since)),
        AlertState::Firing { since, .. } => (AlertPhase::Firing, Some(since)),
    };
    AlertStatus {
        rule_name: rule.name.clone(),
        labels,
        state: phase,
        severity: rule.severity,
        description: rule.description.clone(),
        since: since
            .and_then(|since| since.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs()),
    }
}

/// The 8 built-in alert rules, at `thresholds` (`[alerts.thresholds]` in
/// node.toml, #2757). Each pressure rule's description quotes its
/// threshold.
///
/// The first four are node-level and fire on pressure, never on idleness:
/// an idle node is spare capacity, not a fault (#2171). The last four
/// (#2114) read what a home node writes of its apps' standbys
/// ([`crate::standby::gauge`]): `standby_stale`, a copy that's late, before
/// it's too old for its app to fail over onto by itself (#3385), at once;
/// and for a minute each, `standby_seeding_slow`, a first copy
/// still on its way past `max_loss` plus an hour; `standby_lost`, no node
/// able to hold one; and `standby_new_volume`, an app started afresh on a
/// new volume while its standby keeps the old one's last copy.
pub fn builtin_rules(thresholds: &AlertThresholds) -> Vec<AlertRule> {
    let rule = |name: &str,
                metric_name: &str,
                threshold: f64,
                minutes: u64,
                severity: AlertSeverity,
                what: &str| AlertRule {
        name: name.to_string(),
        metric_name: metric_name.to_string(),
        threshold,
        operator: AlertOperator::GreaterThan,
        for_duration: Duration::from_secs(minutes * 60),
        severity,
        description: format!("{what} usage above {threshold}% for {minutes} minutes"),
    };
    vec![
        rule(
            "cpu_throttle",
            "node_cpu_usage_percent",
            thresholds.cpu_throttle,
            5,
            AlertSeverity::Critical,
            "CPU",
        ),
        rule(
            "oom_risk",
            "node_memory_usage_percent",
            thresholds.oom_risk,
            2,
            AlertSeverity::Critical,
            "Memory",
        ),
        rule(
            "memory_high",
            "node_memory_usage_percent",
            thresholds.memory_high,
            10,
            AlertSeverity::Warning,
            "Memory",
        ),
        rule(
            "disk_high",
            "node_disk_usage_percent",
            thresholds.disk_high,
            5,
            AlertSeverity::Warning,
            "Disk",
        ),
        AlertRule {
            // No hold: it has to be out before the copy is too old to fail
            // over onto, and two evaluations already take their time
            // ([`crate::standby::spec::LATE_WARNING`]).
            for_duration: Duration::ZERO,
            ..standby_rule(
                "standby_stale",
                crate::standby::gauge::LATE_METRIC,
                1.0,
                "A standby copy is late: too old for its app to fail over onto by itself, or \
                 soon to be",
            )
        },
        standby_rule(
            "standby_seeding_slow",
            crate::standby::gauge::SEEDING_METRIC,
            1.0,
            "A standby's first copy still on its way an hour past its app's max_loss",
        ),
        standby_rule(
            "standby_lost",
            crate::standby::gauge::LOST_METRIC,
            0.0,
            "No node can hold an app's standby copy, for 1 minute",
        ),
        AlertRule {
            // Five minutes, not one: a move's placement can reach the
            // node before the epoch its activation hands the replica, and
            // for that moment the app looks started afresh.
            for_duration: NEW_VOLUME_FOR,
            ..standby_rule(
                "standby_new_volume",
                crate::standby::gauge::NEW_VOLUME_METRIC,
                0.0,
                "An app runs on a new volume while its standby keeps the old one's last copy, \
                 for 5 minutes",
            )
        },
    ]
}

/// How long `standby_new_volume` waits before it fires.
pub const NEW_VOLUME_FOR: Duration = Duration::from_secs(300);

/// One of the standby rules: a warning once `metric_name` has stayed above
/// `threshold` for a minute.
fn standby_rule(name: &str, metric_name: &str, threshold: f64, description: &str) -> AlertRule {
    AlertRule {
        name: name.to_string(),
        metric_name: metric_name.to_string(),
        threshold,
        operator: AlertOperator::GreaterThan,
        for_duration: Duration::from_secs(60),
        severity: AlertSeverity::Warning,
        description: description.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_values(pairs: &[(&str, f64)]) -> HashMap<MetricKey, f64> {
        pairs
            .iter()
            .map(|(k, v)| (MetricKey::simple(*k), *v))
            .collect()
    }

    fn simple_rule(name: &str, metric: &str, threshold: f64, op: AlertOperator) -> AlertRule {
        AlertRule {
            name: name.to_string(),
            metric_name: metric.to_string(),
            threshold,
            operator: op,
            for_duration: Duration::from_secs(0), // fires immediately for tests
            severity: AlertSeverity::Warning,
            description: "test rule".to_string(),
        }
    }

    /// The built-in rules describe the node. A series with an `app` label is
    /// an app's, whatever it is called (#2387).
    #[test]
    fn a_default_rule_ignores_series_that_carry_an_app_label() {
        let mut evaluator = AlertEvaluator::with_thresholds(&AlertThresholds::default());
        let forged = HashMap::from([(
            MetricKey::with_labels(
                "node_cpu_usage_percent",
                BTreeMap::from([("app".into(), "default/evil".into())]),
            ),
            99.0,
        )]);
        assert!(evaluator.evaluate(&forged).is_empty());
        // Past the rule's five minutes, as if the reading had held.
        for state in evaluator.states.values_mut() {
            if let AlertState::Pending { since } = state {
                *since -= Duration::from_secs(600);
            }
        }
        assert!(evaluator.evaluate(&forged).is_empty());
        assert!(evaluator.firing_alerts().is_empty());

        // The node's own reading still counts.
        let own = make_values(&[("node_cpu_usage_percent", 99.0)]);
        evaluator.evaluate(&own);
        assert!(evaluator.all_statuses().iter().any(
            |status| status.rule_name == "cpu_throttle" && status.state == AlertPhase::Pending
        ));
    }

    /// A firing alert whose series stopped reporting (the app that exported
    /// it was deleted) used to stay firing until Bun restarted (#2387).
    #[test]
    fn a_firing_alert_whose_series_is_gone_resolves_after_the_absence_limit() {
        let mut evaluator = AlertEvaluator::new(vec![simple_rule(
            "m-high",
            "m",
            50.0,
            AlertOperator::GreaterThan,
        )]);
        evaluator.evaluate(&make_values(&[("m", 99.0)]));
        let fired = evaluator.evaluate(&make_values(&[("m", 99.0)]));
        assert_eq!(fired.len(), 1);
        for _ in 1..MAX_MISSED_EVALUATIONS {
            assert!(evaluator.evaluate(&HashMap::new()).is_empty());
            assert_eq!(evaluator.firing_alerts().len(), 1);
        }
        let resolved = evaluator.evaluate(&HashMap::new());
        assert_eq!(resolved.len(), 1, "{resolved:?}");
        assert_eq!(resolved[0].kind, TransitionKind::Resolved);
        assert_eq!(resolved[0].value, None);
        assert!(evaluator.firing_alerts().is_empty());
        assert!(evaluator.states.is_empty(), "the state is dropped");
    }

    /// One missing reading doesn't reset the count of a later absence.
    #[test]
    fn a_reading_between_gaps_restarts_the_absence_count() {
        let mut evaluator = AlertEvaluator::new(vec![simple_rule(
            "m-high",
            "m",
            50.0,
            AlertOperator::GreaterThan,
        )]);
        evaluator.evaluate(&make_values(&[("m", 99.0)]));
        evaluator.evaluate(&make_values(&[("m", 99.0)]));
        for _ in 0..3 {
            for _ in 1..MAX_MISSED_EVALUATIONS {
                assert!(evaluator.evaluate(&HashMap::new()).is_empty());
            }
            assert!(evaluator.evaluate(&make_values(&[("m", 99.0)])).is_empty());
        }
        assert_eq!(evaluator.firing_alerts().len(), 1);
    }

    /// Bun restarted while an alert fired; afterwards the reading was back
    /// in range, and with nothing remembered no resolve was ever sent
    /// (#2478).
    #[test]
    fn a_restored_firing_alert_sends_a_resolve_when_its_reading_is_back_in_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts-firing.json");
        let rule = || simple_rule("m-high", "m", 50.0, AlertOperator::GreaterThan);
        let mut before = AlertEvaluator::new(vec![rule()]);
        before.evaluate(&make_values(&[("m", 99.0)]));
        assert_eq!(before.evaluate(&make_values(&[("m", 99.0)])).len(), 1);
        let since = before.firing_alerts()[0].since;
        before.save_firing(&path).unwrap();

        let mut after = AlertEvaluator::new(vec![rule()]);
        assert_eq!(after.restore_firing(&path), 1);
        assert_eq!(after.firing_alerts().len(), 1);
        assert_eq!(after.firing_alerts()[0].since, since);
        let transitions = after.evaluate(&make_values(&[("m", 1.0)]));
        assert_eq!(transitions.len(), 1, "{transitions:?}");
        assert_eq!(transitions[0].rule_name, "m-high");
        assert_eq!(transitions[0].kind, TransitionKind::Resolved);
    }

    /// Only firing alerts are kept, and only for rules that still exist.
    #[test]
    fn only_firing_alerts_of_known_rules_are_restored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts-firing.json");
        let mut before = AlertEvaluator::new(vec![
            simple_rule("gone", "g", 50.0, AlertOperator::GreaterThan),
            AlertRule {
                for_duration: Duration::from_secs(3600),
                ..simple_rule("slow", "s", 50.0, AlertOperator::GreaterThan)
            },
        ]);
        before.evaluate(&make_values(&[("g", 99.0), ("s", 99.0)]));
        before.evaluate(&make_values(&[("g", 99.0), ("s", 99.0)]));
        before.save_firing(&path).unwrap();

        let mut after = AlertEvaluator::new(vec![AlertRule {
            for_duration: Duration::from_secs(3600),
            ..simple_rule("slow", "s", 50.0, AlertOperator::GreaterThan)
        }]);
        assert_eq!(after.restore_firing(&path), 0);
        assert!(after.firing_alerts().is_empty());
    }

    /// A bad file mustn't stop Bun starting.
    #[test]
    fn a_missing_or_corrupt_alert_state_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut evaluator = AlertEvaluator::with_thresholds(&AlertThresholds::default());
        assert_eq!(evaluator.restore_firing(&dir.path().join("absent.json")), 0);
        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, b"{not json").unwrap();
        assert_eq!(evaluator.restore_firing(&corrupt), 0);
        assert!(evaluator.firing_alerts().is_empty());
    }

    #[test]
    fn label_sets_have_independent_pending_firing_and_recovery() {
        let a = MetricKey::with_labels(
            "cpu",
            BTreeMap::from([
                ("namespace".into(), "a".into()),
                ("app".into(), "web".into()),
            ]),
        );
        let b = MetricKey::with_labels(
            "cpu",
            BTreeMap::from([
                ("namespace".into(), "b".into()),
                ("app".into(), "web".into()),
            ]),
        );
        let mut evaluator = AlertEvaluator::new(vec![simple_rule(
            "cpu-high",
            "cpu",
            80.0,
            AlertOperator::GreaterThan,
        )]);
        assert!(
            evaluator
                .evaluate(&HashMap::from([(a.clone(), 95.0)]))
                .is_empty()
        );
        let first = evaluator.evaluate(&HashMap::from([(a.clone(), 95.0), (b.clone(), 96.0)]));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].labels, a.labels);
        assert_eq!(first[0].kind, TransitionKind::Firing);
        assert!(
            evaluator
                .all_statuses()
                .iter()
                .any(|status| status.labels == b.labels && status.state == AlertPhase::Pending)
        );
        let second = evaluator.evaluate(&HashMap::from([(b.clone(), 96.0)]));
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].labels, b.labels);
        assert_eq!(
            evaluator.firing_alerts().len(),
            2,
            "missing a-series data must not resolve it"
        );
        let recovery = evaluator.evaluate(&HashMap::from([(a.clone(), 10.0), (b.clone(), 96.0)]));
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0].labels, a.labels);
        assert_eq!(recovery[0].kind, TransitionKind::Resolved);
        assert_eq!(evaluator.firing_alerts()[0].labels, b.labels);
        assert!(
            evaluator
                .evaluate(&HashMap::from([(b, f64::NAN)]))
                .is_empty()
        );
        assert_eq!(
            evaluator.firing_alerts().len(),
            1,
            "invalid data cannot prove recovery"
        );
    }

    #[test]
    fn inactive_to_pending_on_breach() {
        let rule = AlertRule {
            for_duration: Duration::from_secs(60), // needs 60s to fire
            ..simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan)
        };
        let mut eval = AlertEvaluator::new(vec![rule]);
        eval.evaluate(&make_values(&[("cpu", 95.0)]));

        let statuses = eval.all_statuses();
        assert_eq!(statuses[0].state, AlertPhase::Pending);
    }

    #[test]
    fn pending_to_firing_after_duration() {
        let rule = simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan);
        // for_duration = 0, so fires immediately
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 95.0)])); // pending
        eval.evaluate(&make_values(&[("cpu", 95.0)])); // firing (duration=0)

        let firing = eval.firing_alerts();
        assert_eq!(firing.len(), 1);
        assert_eq!(firing[0].rule_name, "test");
    }

    #[test]
    fn firing_to_inactive_on_recovery() {
        let rule = simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan);
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 95.0)]));
        eval.evaluate(&make_values(&[("cpu", 95.0)])); // firing
        assert_eq!(eval.firing_alerts().len(), 1);

        eval.evaluate(&make_values(&[("cpu", 50.0)])); // recovery
        assert_eq!(eval.firing_alerts().len(), 0);

        let statuses = eval.all_statuses();
        assert_eq!(statuses[0].state, AlertPhase::Inactive);
    }

    #[test]
    fn pending_to_inactive_on_recovery() {
        let rule = AlertRule {
            for_duration: Duration::from_secs(3600), // long duration
            ..simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan)
        };
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 95.0)])); // pending
        assert_eq!(eval.all_statuses()[0].state, AlertPhase::Pending);

        eval.evaluate(&make_values(&[("cpu", 50.0)])); // recovery
        assert_eq!(eval.all_statuses()[0].state, AlertPhase::Inactive);
    }

    #[test]
    fn missing_metric_does_not_fire() {
        let rule = simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan);
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&HashMap::new()); // no metrics at all
        assert_eq!(eval.firing_alerts().len(), 0);
    }

    #[test]
    fn pending_with_missing_metric_falls_back_to_inactive() {
        // OBS4: a *pending* alert whose data vanishes is inconclusive — we don't
        // fire on nothing, so it drops back to inactive (only a firing alert is
        // held through stale telemetry).
        let rule = AlertRule {
            for_duration: Duration::from_secs(3600), // long, so it stays pending
            ..simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan)
        };
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 95.0)])); // pending
        assert_eq!(eval.all_statuses()[0].state, AlertPhase::Pending);

        // Data disappears while pending.
        let t = eval.evaluate(&HashMap::new());
        assert!(t.is_empty(), "pending→inactive is not a firing transition");
        assert_eq!(eval.all_statuses()[0].state, AlertPhase::Inactive);
    }

    #[test]
    fn stale_telemetry_does_not_resolve_a_firing_alert() {
        // OBS4: an app that dies and stops emitting must not silently clear its
        // own alert. Once firing, a *missing* metric keeps it firing (we can't
        // prove recovery); only a real in-range reading resolves it.
        let rule = simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan);
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 95.0)])); // pending
        eval.evaluate(&make_values(&[("cpu", 95.0)])); // firing
        assert_eq!(eval.firing_alerts().len(), 1);

        // Telemetry stops (app died). No transition, still firing.
        let t = eval.evaluate(&HashMap::new());
        assert!(t.is_empty(), "stale telemetry must not emit a Resolved");
        assert_eq!(
            eval.firing_alerts().len(),
            1,
            "firing alert wrongly resolved on stale telemetry"
        );

        // A genuine in-range reading finally resolves it.
        let t = eval.evaluate(&make_values(&[("cpu", 10.0)]));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].kind, TransitionKind::Resolved);
        assert_eq!(eval.firing_alerts().len(), 0);
    }

    #[test]
    fn less_than_operator() {
        let rule = simple_rule("test", "cpu", 5.0, AlertOperator::LessThan);
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 2.0)]));
        eval.evaluate(&make_values(&[("cpu", 2.0)]));
        assert_eq!(eval.firing_alerts().len(), 1);
    }

    #[test]
    fn multiple_rules_independent() {
        let rules = vec![
            simple_rule("cpu_high", "cpu", 80.0, AlertOperator::GreaterThan),
            simple_rule("mem_high", "mem", 70.0, AlertOperator::GreaterThan),
        ];
        let mut eval = AlertEvaluator::new(rules);

        // Only CPU is high
        eval.evaluate(&make_values(&[("cpu", 95.0), ("mem", 50.0)]));
        eval.evaluate(&make_values(&[("cpu", 95.0), ("mem", 50.0)]));

        let firing = eval.firing_alerts();
        assert_eq!(firing.len(), 1);
        assert_eq!(firing[0].rule_name, "cpu_high");
    }

    #[test]
    fn default_rules_count() {
        let rules = builtin_rules(&AlertThresholds::default());
        assert_eq!(rules.len(), 8);
    }

    /// The built-in rules at their default thresholds: memory warns at 85%
    /// and is critical at 95%, CPU at 90% and disk at 80% (#2757).
    #[test]
    fn the_builtin_rules_default_to_their_documented_thresholds() {
        let rules: Vec<(String, f64, String)> = builtin_rules(&AlertThresholds::default())
            .into_iter()
            .map(|rule| (rule.name, rule.threshold, rule.description))
            .collect();
        assert_eq!(
            rules,
            vec![
                (
                    "cpu_throttle".into(),
                    90.0,
                    "CPU usage above 90% for 5 minutes".into()
                ),
                (
                    "oom_risk".into(),
                    95.0,
                    "Memory usage above 95% for 2 minutes".into()
                ),
                (
                    "memory_high".into(),
                    85.0,
                    "Memory usage above 85% for 10 minutes".into()
                ),
                (
                    "disk_high".into(),
                    80.0,
                    "Disk usage above 80% for 5 minutes".into()
                ),
                (
                    "standby_stale".into(),
                    1.0,
                    "A standby copy is late: too old for its app to fail over onto by itself, or soon to be"
                        .into()
                ),
                (
                    "standby_seeding_slow".into(),
                    1.0,
                    "A standby's first copy still on its way an hour past its app's max_loss"
                        .into()
                ),
                (
                    "standby_lost".into(),
                    0.0,
                    "No node can hold an app's standby copy, for 1 minute".into()
                ),
                (
                    "standby_new_volume".into(),
                    0.0,
                    "An app runs on a new volume while its standby keeps the old one's last copy, for 5 minutes"
                        .into()
                ),
            ]
        );
    }

    /// Configured thresholds reach every rule and its description.
    #[test]
    fn the_builtin_rules_take_the_configured_thresholds() {
        let thresholds = AlertThresholds {
            cpu_throttle: 95.0,
            oom_risk: 97.5,
            memory_high: 90.0,
            disk_high: 70.0,
        };
        let descriptions: Vec<(f64, String)> = builtin_rules(&thresholds)
            .into_iter()
            .map(|rule| (rule.threshold, rule.description))
            .collect();
        assert_eq!(
            descriptions,
            vec![
                (95.0, "CPU usage above 95% for 5 minutes".into()),
                (97.5, "Memory usage above 97.5% for 2 minutes".into()),
                (90.0, "Memory usage above 90% for 10 minutes".into()),
                (70.0, "Disk usage above 70% for 5 minutes".into()),
                (
                    1.0,
                    "A standby copy is late: too old for its app to fail over onto by itself, or soon to be"
                        .into()
                ),
                (
                    1.0,
                    "A standby's first copy still on its way an hour past its app's max_loss"
                        .into()
                ),
                (
                    0.0,
                    "No node can hold an app's standby copy, for 1 minute".into()
                ),
                (
                    0.0,
                    "An app runs on a new volume while its standby keeps the old one's last copy, for 5 minutes"
                        .into()
                ),
            ]
        );
    }

    /// A node configured with `memory_high = 90` stays quiet at 88% and
    /// fires above 90, where the default rule would already have fired.
    #[test]
    fn memory_high_fires_at_the_configured_threshold() {
        let thresholds = AlertThresholds {
            oom_risk: 99.0,
            memory_high: 90.0,
            ..AlertThresholds::default()
        };
        let rules = builtin_rules(&thresholds)
            .into_iter()
            .filter(|rule| rule.name == "memory_high")
            .map(|rule| AlertRule {
                for_duration: Duration::from_secs(0),
                ..rule
            })
            .collect();
        let mut evaluator = AlertEvaluator::new(rules);
        let at = |percent| make_values(&[("node_memory_usage_percent", percent)]);
        evaluator.evaluate(&at(88.0));
        assert!(evaluator.evaluate(&at(88.0)).is_empty());
        assert!(evaluator.firing_alerts().is_empty());

        evaluator.evaluate(&at(91.0));
        evaluator.evaluate(&at(91.0));
        let firing = evaluator.firing_alerts();
        assert_eq!(firing.len(), 1, "{firing:?}");
        assert_eq!(firing[0].rule_name, "memory_high");
        assert_eq!(
            firing[0].description,
            "Memory usage above 90% for 10 minutes"
        );
    }

    /// #2114: `standby_stale` fires for an app whose standby copy has
    /// passed its window, names the app in its labels, and clears once a
    /// newer copy brings the ratio back under 1.
    #[test]
    fn standby_stale_fires_past_the_window_and_clears_after_a_new_copy() {
        let rules = builtin_rules(&AlertThresholds::default())
            .into_iter()
            .filter(|rule| rule.name == "standby_stale")
            .map(|rule| AlertRule {
                for_duration: Duration::from_secs(0),
                ..rule
            })
            .collect();
        let mut evaluator = AlertEvaluator::new(rules);
        let ratio = |value: f64| {
            HashMap::from([(
                MetricKey::with_labels(
                    crate::standby::gauge::LATE_METRIC,
                    BTreeMap::from([("app".to_string(), "default/db".to_string())]),
                ),
                value,
            )])
        };
        evaluator.evaluate(&ratio(0.4));
        assert!(evaluator.firing_alerts().is_empty());
        evaluator.evaluate(&ratio(1.2));
        evaluator.evaluate(&ratio(1.2));
        let firing = evaluator.firing_alerts();
        assert_eq!(firing.len(), 1, "{firing:?}");
        assert_eq!(firing[0].rule_name, "standby_stale");
        evaluator.evaluate(&ratio(0.1));
        assert!(evaluator.firing_alerts().is_empty());
    }

    /// Follow-up to #3288: `standby_new_volume` waits five minutes, so a
    /// move's placement reaching a node before its new epoch can't fire it.
    #[test]
    fn the_new_volume_rule_waits_five_minutes() {
        let rule = builtin_rules(&AlertThresholds::default())
            .into_iter()
            .find(|rule| rule.name == "standby_new_volume")
            .unwrap();
        assert_eq!(rule.for_duration, Duration::from_secs(300));
        assert!(
            builtin_rules(&AlertThresholds::default())
                .iter()
                .filter(
                    |rule| ["standby_seeding_slow", "standby_lost"].contains(&rule.name.as_str())
                )
                .all(|rule| rule.for_duration == Duration::from_secs(60))
        );
    }

    /// #3385: `standby_stale` has to be out before the copy is too old for
    /// an automatic failover. Collection and two evaluations already take
    /// up to 70 s, so the rule holds for nothing more, and reads the series
    /// that says when a copy is late, not when it's past the window.
    #[test]
    fn the_stale_rule_fires_on_a_late_copy_without_a_hold() {
        let rule = builtin_rules(&AlertThresholds::default())
            .into_iter()
            .find(|rule| rule.name == "standby_stale")
            .unwrap();
        assert_eq!(rule.for_duration, Duration::ZERO);
        assert_eq!(rule.metric_name, crate::standby::gauge::LATE_METRIC);
    }

    /// Review of #3288: a first copy slow past its deadline, and a lost
    /// standby, each fire their own rule from the series the home writes.
    #[test]
    fn a_slow_seed_and_a_lost_standby_fire_their_own_rules() {
        let rules = builtin_rules(&AlertThresholds::default())
            .into_iter()
            .filter(|rule| rule.name.starts_with("standby_"))
            .map(|rule| AlertRule {
                for_duration: Duration::from_secs(0),
                ..rule
            })
            .collect();
        let mut evaluator = AlertEvaluator::new(rules);
        let series = |name: &str, value: f64| {
            HashMap::from([(
                MetricKey::with_labels(
                    name,
                    BTreeMap::from([("app".to_string(), "default/db".to_string())]),
                ),
                value,
            )])
        };
        for (name, quiet, loud, rule) in [
            (
                crate::standby::gauge::SEEDING_METRIC,
                0.9,
                1.1,
                "standby_seeding_slow",
            ),
            (crate::standby::gauge::LOST_METRIC, 0.0, 1.0, "standby_lost"),
            (
                crate::standby::gauge::NEW_VOLUME_METRIC,
                0.0,
                1.0,
                "standby_new_volume",
            ),
        ] {
            evaluator.evaluate(&series(name, quiet));
            assert!(evaluator.firing_alerts().is_empty(), "{rule}");
            evaluator.evaluate(&series(name, loud));
            evaluator.evaluate(&series(name, loud));
            let firing = evaluator.firing_alerts();
            assert_eq!(firing.len(), 1, "{firing:?}");
            assert_eq!(firing[0].rule_name, rule);
            evaluator.evaluate(&series(name, quiet));
            assert!(evaluator.firing_alerts().is_empty(), "{rule}");
        }
    }

    /// An idle node is spare capacity, not a fault (#2171). With every
    /// default rule's `for` window zeroed, a node reading near-zero CPU
    /// and modest memory and disk must raise nothing, or `relish status`
    /// and `relish wtf` would call a quiet cluster DEGRADED.
    #[test]
    fn idle_healthy_node_fires_no_default_rule() {
        let rules = builtin_rules(&AlertThresholds::default())
            .into_iter()
            .map(|rule| AlertRule {
                for_duration: Duration::from_secs(0),
                ..rule
            })
            .collect();
        let mut eval = AlertEvaluator::new(rules);
        let idle = make_values(&[
            ("node_cpu_usage_percent", 0.5),
            ("node_memory_usage_percent", 20.0),
            ("node_disk_usage_percent", 30.0),
        ]);
        eval.evaluate(&idle);
        let transitions = eval.evaluate(&idle);
        assert!(transitions.is_empty(), "{transitions:?}");
        assert!(
            eval.firing_alerts().is_empty(),
            "{:?}",
            eval.firing_alerts()
        );
        assert!(
            eval.all_statuses()
                .iter()
                .all(|s| s.state == AlertPhase::Inactive)
        );
    }

    #[test]
    fn evaluator_with_defaults_starts_inactive() {
        let eval = AlertEvaluator::with_thresholds(&AlertThresholds::default());
        let firing = eval.firing_alerts();
        assert!(firing.is_empty());
    }

    #[test]
    fn all_statuses_includes_every_rule() {
        let eval = AlertEvaluator::with_thresholds(&AlertThresholds::default());
        let statuses = eval.all_statuses();
        assert_eq!(statuses.len(), 8);
        assert!(statuses.iter().all(|s| s.state == AlertPhase::Inactive));
    }

    #[test]
    fn operator_eval_greater_than() {
        assert!(AlertOperator::GreaterThan.eval(90.0, 80.0));
        assert!(!AlertOperator::GreaterThan.eval(70.0, 80.0));
        assert!(!AlertOperator::GreaterThan.eval(80.0, 80.0)); // not strictly greater
    }

    #[test]
    fn operator_eval_less_than() {
        assert!(AlertOperator::LessThan.eval(3.0, 5.0));
        assert!(!AlertOperator::LessThan.eval(7.0, 5.0));
        assert!(!AlertOperator::LessThan.eval(5.0, 5.0)); // not strictly less
    }

    #[test]
    fn alert_status_serialises() {
        let status = AlertStatus {
            labels: BTreeMap::new(),
            rule_name: "test".to_string(),
            state: AlertPhase::Firing,
            severity: AlertSeverity::Critical,
            description: "test".to_string(),
            since: Some(1000),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains("firing"));
        assert!(json.contains("Critical"));
    }

    #[test]
    fn evaluate_returns_firing_transition() {
        let rule = simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan);
        let mut eval = AlertEvaluator::new(vec![rule]);

        let t1 = eval.evaluate(&make_values(&[("cpu", 95.0)])); // pending
        assert!(t1.is_empty()); // no transition yet

        let t2 = eval.evaluate(&make_values(&[("cpu", 95.0)])); // firing
        assert_eq!(t2.len(), 1);
        assert_eq!(t2[0].rule_name, "test");
        assert_eq!(t2[0].kind, TransitionKind::Firing);
        assert_eq!(t2[0].value, Some(95.0));
        assert!(t2[0].fired_at.is_some());
    }

    #[test]
    fn evaluate_returns_resolved_transition() {
        let rule = simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan);
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 95.0)])); // pending
        eval.evaluate(&make_values(&[("cpu", 95.0)])); // firing

        let t = eval.evaluate(&make_values(&[("cpu", 50.0)])); // resolved
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].rule_name, "test");
        assert_eq!(t[0].kind, TransitionKind::Resolved);
    }

    #[test]
    fn evaluate_no_transition_when_stable() {
        let rule = simple_rule("test", "cpu", 80.0, AlertOperator::GreaterThan);
        let mut eval = AlertEvaluator::new(vec![rule]);

        eval.evaluate(&make_values(&[("cpu", 95.0)])); // pending
        eval.evaluate(&make_values(&[("cpu", 95.0)])); // firing

        // Stays firing — no transition
        let t = eval.evaluate(&make_values(&[("cpu", 95.0)]));
        assert!(t.is_empty());

        // Resolved
        eval.evaluate(&make_values(&[("cpu", 50.0)]));

        // Stays inactive — no transition
        let t = eval.evaluate(&make_values(&[("cpu", 50.0)]));
        assert!(t.is_empty());
    }
}
