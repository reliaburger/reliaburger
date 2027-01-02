//! What a check says: the `[check.NAME]` table, and the rules it has to
//! meet before anything starts.
//!
//! [`CheckSpec`] is the table as written. [`CheckSpec::resolve`] holds it
//! against the change it came with and the apps it names, and answers with a
//! [`ResolvedCheck`] the judge can use, or the first rule it breaks.
//!
//! `Config` doesn't have the table yet, so a manifest with one is still
//! refused as an unknown key. It goes in together with the leader's loop:
//! before that, every path that takes a manifest would accept a check and
//! never run it.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::judge::{Bounds, PartsPerMillion};
use crate::config::app::AppSpec;
use crate::wrapper::app_metrics::LATENCY_BUCKETS_MS;

/// Most apps one checked change may touch, the limit proposals have.
pub const MAX_CHECKED_APPS: usize = 8;

/// How long a window may be.
const WINDOW: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(60 * 60));

/// How long a fault may last.
const FAULT: (Duration, Duration) = (Duration::from_secs(60), Duration::from_secs(15 * 60));

/// The longest delay a check may add. The slowest `p99` a check can ask for
/// is as long, so more than this can't tell it anything.
const MAX_DELAY: Duration = Duration::from_secs(10);

/// Why a check can't run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CheckError {
    /// More than one `[check.*]` table.
    #[error("one manifest holds one check, and this one has {}; split it into one manifest per check", names.join(", "))]
    TooMany {
        /// The checks, by name.
        names: Vec<String>,
    },
    /// The name ends up in council state and in every message.
    #[error(
        "[check.{check:?}] needs a shorter or simpler name: lowercase letters, digits and dashes, at most 63"
    )]
    BadName {
        /// The name as written.
        check: String,
    },
    /// Nothing for the check to judge.
    #[error("[check.{check}] needs an app to check: the manifest has no [app.*] table")]
    NoApps {
        /// The check.
        check: String,
    },
    /// Too large a change to undo in one go.
    #[error("[check.{check}] covers {count} apps; a checked change has at most {MAX_CHECKED_APPS}")]
    TooManyApps {
        /// The check.
        check: String,
        /// How many apps the manifest has.
        count: usize,
    },
    /// A changed app is in another namespace.
    #[error(
        "[check.{check}] is in namespace {expected}, and the manifest changes {app} in {namespace}; a checked change stays in one namespace"
    )]
    OtherNamespace {
        /// The check.
        check: String,
        /// The check's namespace.
        expected: String,
        /// The app outside it.
        app: String,
        /// Where that app is.
        namespace: String,
    },
    /// The check has nothing to hold the app to.
    #[error(
        "[check.{check}] has no bound: add restarts = 0, which works for any app, or error_rate = \"1%\" for one with an ingress"
    )]
    NoBound {
        /// The check.
        check: String,
    },
    /// A fast error would pass.
    #[error(
        "[check.{check}] has a p99 and no error_rate, and an app that fails fast has a good p99; add a line such as error_rate = \"1%\""
    )]
    P99Alone {
        /// The check.
        check: String,
    },
    /// No window length.
    #[error("[check.{check}] doesn't say for how long; add a line such as for = \"5m\"")]
    NoWindow {
        /// The check.
        check: String,
    },
    /// A length outside what's allowed.
    #[error("[check.{check}] {field} is {}, and it has to be from {} to {}", show(*value), show(*min), show(*max))]
    OutOfRange {
        /// The check.
        check: String,
        /// The field, as it's written.
        field: &'static str,
        /// What it says.
        value: Duration,
        /// The shortest allowed.
        min: Duration,
        /// The longest allowed.
        max: Duration,
    },
    /// An app that neither the change nor the cluster has.
    #[error("[check.{check}] {field} names app {app}, which isn't in namespace {namespace}")]
    UnknownApp {
        /// The check.
        check: String,
        /// The field that names it.
        field: &'static str,
        /// The app.
        app: String,
        /// Where it was looked for.
        namespace: String,
    },
    /// Requests can't be counted for an app the ingress doesn't serve.
    #[error(
        "[check.{check}] {field} counts requests at the ingress, and {app} has no [app.{app}.ingress]; add one, or use restarts = 0 instead, which works for any app"
    )]
    NoIngress {
        /// The check.
        check: String,
        /// The bound that needs requests.
        field: &'static str,
        /// The measured app.
        app: String,
    },
    /// A field the fault's type doesn't have.
    #[error("[check.{check}.fault] {field} is only for type = \"delay\"")]
    OnlyForDelay {
        /// The check.
        check: String,
        /// The field.
        field: &'static str,
    },
    /// A delay of no stated length.
    #[error(
        "[check.{check}.fault] has type = \"delay\" and no delay; add a line such as delay = \"50ms\""
    )]
    NoDelay {
        /// The check.
        check: String,
    },
    /// A killed instance is a restart.
    #[error(
        "[check.{check}] has a restarts bound and kills an instance of {app}, which is a restart; drop the bound, or kill an instance of another app"
    )]
    KillAndRestarts {
        /// The check.
        check: String,
        /// The app both are about.
        app: String,
    },
    /// A paused instance is restarted once its health check has failed for
    /// long enough.
    #[error(
        "[check.{check}] has a restarts bound and pauses an instance of {app}, which its failing health check restarts; drop the bound, or pause an instance of another app"
    )]
    PauseAndRestarts {
        /// The check.
        check: String,
        /// The app both are about.
        app: String,
    },
    /// Nothing would show that the pause did anything.
    #[error(
        "[check.{check}.fault] pauses {app}, which has no health check, so nothing would show that it stopped"
    )]
    PauseWithoutHealth {
        /// The check.
        check: String,
        /// The app to pause.
        app: String,
    },
}

/// A `[check.NAME]` table as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSpec {
    /// Where the apps are; `default` when it isn't said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The app to measure. The change may be to another one.
    pub app: String,
    /// 5xx answers as a share of all answers, at most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_rate: Option<ErrorRate>,
    /// 99 of 100 requests get their response head within this, at most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99: Option<P99>,
    /// Restarts of the app's instances, at most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts: Option<u32>,
    /// How long each window is.
    #[serde(rename = "for", default, skip_serializing_if = "Option::is_none")]
    pub window: Option<Span>,
    /// What to break while the bounds have to hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<FaultSpec>,
}

/// A `[check.NAME.fault]` table as written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FaultSpec {
    /// What to do.
    #[serde(rename = "type")]
    pub kind: FaultKind,
    /// The app it's done to.
    pub on: String,
    /// The one caller whose requests are delayed; every caller otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// How much later each packet arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Span>,
    /// How long the fault lasts.
    #[serde(rename = "for")]
    pub window: Span,
}

/// The faults that leave evidence we can read, so a check can use them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum FaultKind {
    /// Connections to the app get slower.
    Delay,
    /// One instance is killed.
    Kill,
    /// One instance stops without exiting.
    Pause,
}

impl TryFrom<String> for FaultKind {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "delay" => Ok(Self::Delay),
            "kill" => Ok(Self::Kill),
            "pause" => Ok(Self::Pause),
            other => Err(format!(
                "a check can't use the fault {other:?}: only delay, kill and pause leave \
                 something that shows they took effect"
            )),
        }
    }
}

impl From<FaultKind> for String {
    fn from(kind: FaultKind) -> Self {
        match kind {
            FaultKind::Delay => "delay",
            FaultKind::Kill => "kill",
            FaultKind::Pause => "pause",
        }
        .to_string()
    }
}

/// An error rate written as a percentage, such as `"1%"` or `"0.25%"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ErrorRate(PartsPerMillion);

impl TryFrom<String> for ErrorRate {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let refused = || {
            format!(
                "{value:?} isn't an error rate: write a percentage under 100 with at most four \
                 decimals, such as \"1%\" or \"0.25%\""
            )
        };
        let number = value.strip_suffix('%').ok_or_else(refused)?;
        let (whole, decimals) = match number.split_once('.') {
            Some((_, "")) => return Err(refused()),
            Some(parts) => parts,
            None => (number, ""),
        };
        let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
        if whole.is_empty()
            || whole.len() > 2
            || decimals.len() > 4
            || !digits(whole)
            || !digits(decimals)
        {
            return Err(refused());
        }
        // One percent is 10,000 parts per million, so the four decimals are
        // its last four digits.
        format!("{whole}{decimals:0<4}")
            .parse()
            .map(|parts| Self(PartsPerMillion(parts)))
            .map_err(|_| refused())
    }
}

impl fmt::Display for ErrorRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let PartsPerMillion(parts) = self.0;
        let decimals = format!("{:04}", parts % 10_000);
        match decimals.trim_end_matches('0') {
            "" => write!(f, "{}%", parts / 10_000),
            decimals => write!(f, "{}.{decimals}%", parts / 10_000),
        }
    }
}

impl From<ErrorRate> for String {
    fn from(rate: ErrorRate) -> Self {
        rate.to_string()
    }
}

/// A latency bound. A histogram answers exactly only at its bucket edges, so
/// it's always one of [`LATENCY_BUCKETS_MS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct P99(u64);

impl TryFrom<String> for P99 {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let Span(time) = Span::try_from(value.clone())?;
        let edge = |index: usize| {
            LATENCY_BUCKETS_MS
                .get(index)
                .map(|ms| show(Duration::from_millis(*ms)))
        };
        let wanted = time.as_millis();
        let above = LATENCY_BUCKETS_MS.partition_point(|ms| u128::from(*ms) < wanted);
        if let Some(ms) = LATENCY_BUCKETS_MS.get(above)
            && u128::from(*ms) == wanted
        {
            return Ok(Self(*ms));
        }
        let nearest: Vec<String> = [above.checked_sub(1).and_then(edge), edge(above)]
            .into_iter()
            .flatten()
            .collect();
        Err(format!(
            "a p99 of {value} can't be measured exactly; the nearest that can: {}",
            nearest.join(" and ")
        ))
    }
}

impl From<P99> for String {
    fn from(P99(ms): P99) -> Self {
        show(Duration::from_millis(ms))
    }
}

/// A length of time with its unit, such as `"300ms"`, `"90s"` or `"5m"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Span(Duration);

impl TryFrom<String> for Span {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let refused =
            || format!("{value:?} isn't a length of time: write a whole number and ms, s, m or h");
        let unit_at = value
            .find(|c: char| !c.is_ascii_digit())
            .ok_or_else(refused)?;
        let (number, unit) = value.split_at(unit_at);
        let unit_ms: u64 = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            _ => return Err(refused()),
        };
        number
            .parse::<u64>()
            .ok()
            .and_then(|number| number.checked_mul(unit_ms))
            .map(|ms| Self(Duration::from_millis(ms)))
            .ok_or_else(refused)
    }
}

impl From<Span> for String {
    fn from(Span(time): Span) -> Self {
        show(time)
    }
}

/// `time` in the largest unit that keeps it a whole number.
fn show(time: Duration) -> String {
    let ms = time.as_millis();
    for (unit_ms, unit) in [(3_600_000, "h"), (60_000, "m"), (1_000, "s")] {
        if ms > 0 && ms.is_multiple_of(unit_ms) {
            return format!("{}{unit}", ms / unit_ms);
        }
    }
    format!("{ms}ms")
}

/// A check that can run: every rule holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCheck {
    /// Its name.
    pub name: String,
    /// Where its apps are.
    pub namespace: String,
    /// The app to measure.
    pub app: String,
    /// What has to hold.
    pub bounds: Bounds,
    /// How long each window is.
    pub window: Duration,
    /// What to break, if anything.
    pub fault: Option<ResolvedFault>,
}

/// A fault with only the fields its type has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFault {
    /// What to do.
    pub action: FaultAction,
    /// The app it's done to.
    pub on: String,
    /// How long it lasts.
    pub window: Duration,
}

/// What a fault does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultAction {
    /// Connections to the app get slower.
    Delay {
        /// By how much.
        by: Duration,
        /// For this caller only.
        from: Option<String>,
    },
    /// One instance is killed.
    Kill,
    /// One instance stops without exiting.
    Pause,
}

/// The check in a manifest whose `[check.*]` tables are `checks` and whose
/// `[app.*]` tables are `changed`, or `None` when it has no check.
///
/// `deployed` finds an app the cluster already runs, by name, in the check's
/// namespace: a check may measure or break one the change leaves alone.
pub fn resolve<'a>(
    checks: &BTreeMap<String, CheckSpec>,
    changed: &'a BTreeMap<String, AppSpec>,
    deployed: impl Fn(&str) -> Option<&'a AppSpec>,
) -> Result<Option<ResolvedCheck>, CheckError> {
    if checks.len() > 1 {
        return Err(CheckError::TooMany {
            names: checks.keys().cloned().collect(),
        });
    }
    checks
        .first_key_value()
        .map(|(name, spec)| spec.resolve(name, changed, deployed))
        .transpose()
}

impl CheckSpec {
    fn resolve<'a>(
        &self,
        name: &str,
        changed: &'a BTreeMap<String, AppSpec>,
        deployed: impl Fn(&str) -> Option<&'a AppSpec>,
    ) -> Result<ResolvedCheck, CheckError> {
        let check = || name.to_string();
        let namespace = self.namespace.as_deref().unwrap_or("default");
        if !crate::config::valid_workload_label(name) {
            return Err(CheckError::BadName { check: check() });
        }
        if changed.is_empty() {
            return Err(CheckError::NoApps { check: check() });
        }
        if changed.len() > MAX_CHECKED_APPS {
            return Err(CheckError::TooManyApps {
                check: check(),
                count: changed.len(),
            });
        }
        for (app, spec) in changed {
            let other = spec.namespace.as_deref().unwrap_or("default");
            if other != namespace {
                return Err(CheckError::OtherNamespace {
                    check: check(),
                    expected: namespace.to_string(),
                    app: app.clone(),
                    namespace: other.to_string(),
                });
            }
        }
        // The change's own spec comes first: it's what will run.
        let find = |field: &'static str, app: &str| {
            changed
                .get(app)
                .or_else(|| deployed(app))
                .ok_or_else(|| CheckError::UnknownApp {
                    check: check(),
                    field,
                    app: app.to_string(),
                    namespace: namespace.to_string(),
                })
        };

        let measured = find("app", &self.app)?;
        if self.error_rate.is_none() && self.p99.is_none() && self.restarts.is_none() {
            return Err(CheckError::NoBound { check: check() });
        }
        let needs_requests = [
            ("error_rate", self.error_rate.is_some()),
            ("p99", self.p99.is_some()),
        ];
        if measured.ingress.is_none()
            && let Some((field, _)) = needs_requests.into_iter().find(|(_, set)| *set)
        {
            return Err(CheckError::NoIngress {
                check: check(),
                field,
                app: self.app.clone(),
            });
        }
        if self.p99.is_some() && self.error_rate.is_none() {
            return Err(CheckError::P99Alone { check: check() });
        }
        let Some(Span(window)) = self.window else {
            return Err(CheckError::NoWindow { check: check() });
        };
        let within = |field, value, (min, max): (Duration, Duration)| {
            if (min..=max).contains(&value) {
                Ok(())
            } else {
                Err(CheckError::OutOfRange {
                    check: check(),
                    field,
                    value,
                    min,
                    max,
                })
            }
        };
        within("for", window, WINDOW)?;

        let fault = match &self.fault {
            None => None,
            Some(fault) => {
                within("fault.for", fault.window.0, FAULT)?;
                let target = find("fault.on", &fault.on)?;
                if let Some(from) = &fault.from {
                    find("fault.from", from)?;
                }
                if fault.kind != FaultKind::Delay {
                    let extra = [
                        ("from", fault.from.is_some()),
                        ("delay", fault.delay.is_some()),
                    ];
                    if let Some((field, _)) = extra.into_iter().find(|(_, set)| *set) {
                        return Err(CheckError::OnlyForDelay {
                            check: check(),
                            field,
                        });
                    }
                }
                let action = match fault.kind {
                    FaultKind::Delay => {
                        let Some(Span(by)) = fault.delay else {
                            return Err(CheckError::NoDelay { check: check() });
                        };
                        within("fault.delay", by, (Duration::from_millis(1), MAX_DELAY))?;
                        FaultAction::Delay {
                            by,
                            from: fault.from.clone(),
                        }
                    }
                    FaultKind::Kill if fault.on == self.app && self.restarts.is_some() => {
                        return Err(CheckError::KillAndRestarts {
                            check: check(),
                            app: self.app.clone(),
                        });
                    }
                    FaultKind::Kill => FaultAction::Kill,
                    FaultKind::Pause if target.health.is_none() => {
                        return Err(CheckError::PauseWithoutHealth {
                            check: check(),
                            app: fault.on.clone(),
                        });
                    }
                    // `restart = false` leaves it running however long it fails.
                    FaultKind::Pause
                        if fault.on == self.app
                            && self.restarts.is_some()
                            && target
                                .health
                                .as_ref()
                                .is_some_and(|health| health.restart != Some(false)) =>
                    {
                        return Err(CheckError::PauseAndRestarts {
                            check: check(),
                            app: self.app.clone(),
                        });
                    }
                    FaultKind::Pause => FaultAction::Pause,
                };
                Some(ResolvedFault {
                    action,
                    on: fault.on.clone(),
                    window: fault.window.0,
                })
            }
        };

        Ok(ResolvedCheck {
            name: name.to_string(),
            namespace: namespace.to_string(),
            app: self.app.clone(),
            bounds: Bounds {
                error_rate: self.error_rate.map(|rate| rate.0),
                p99_ms: self.p99.map(|p99| p99.0),
                restarts: self.restarts.map(u64::from),
            },
            window,
            fault,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A manifest's two tables, as `Config` will hold them.
    #[derive(Debug, Deserialize)]
    struct Manifest {
        #[serde(default)]
        app: BTreeMap<String, AppSpec>,
        #[serde(default)]
        check: BTreeMap<String, CheckSpec>,
    }

    const WEB: &str = r#"
        [app.web]
        namespace = "shop"
        image = "web:v8"
        port = 8080
        [app.web.ingress]
        host = "shop.test"
    "#;

    /// Resolve `text`, in a cluster that runs `shop/db` (a health check, no
    /// ingress) and `shop/cache` (neither).
    fn resolve_text(text: &str) -> Result<Option<ResolvedCheck>, String> {
        let manifest: Manifest = toml::from_str(text).map_err(|error| error.to_string())?;
        let deployed: BTreeMap<String, AppSpec> = toml::from_str(
            r#"
            [db]
            namespace = "shop"
            image = "db:v1"
            port = 5432
            [db.health]
            path = "/"
            [cache]
            namespace = "shop"
            image = "cache:v1"
            "#,
        )
        .unwrap();
        let apps: BTreeMap<String, AppSpec> = manifest.app;
        resolve(&manifest.check, &apps, |name| {
            // Leaked so the closure can hand out references for the test.
            deployed
                .get(name)
                .map(|spec| &*Box::leak(Box::new(spec.clone())))
        })
        .map_err(|error| error.to_string())
    }

    /// `[check.web]` on `shop/web` with `lines` in it, and the change.
    fn check(lines: &str) -> Result<ResolvedCheck, String> {
        let text = format!("{WEB}\n[check.web]\nnamespace = \"shop\"\napp = \"web\"\n{lines}");
        resolve_text(&text).map(Option::unwrap)
    }

    fn refusal(lines: &str) -> String {
        check(lines).unwrap_err()
    }

    #[test]
    fn a_full_check_gives_the_judge_its_bounds() {
        let check = check(
            "error_rate = \"1%\"\np99 = \"300ms\"\nrestarts = 0\nfor = \"5m\"\n\
             [check.web.fault]\ntype = \"delay\"\non = \"db\"\nfrom = \"web\"\ndelay = \"50ms\"\nfor = \"2m\"",
        )
        .unwrap();
        assert_eq!(
            check,
            ResolvedCheck {
                name: "web".into(),
                namespace: "shop".into(),
                app: "web".into(),
                bounds: Bounds {
                    error_rate: Some(PartsPerMillion(10_000)),
                    p99_ms: Some(300),
                    restarts: Some(0),
                },
                window: Duration::from_secs(300),
                fault: Some(ResolvedFault {
                    action: FaultAction::Delay {
                        by: Duration::from_millis(50),
                        from: Some("web".into()),
                    },
                    on: "db".into(),
                    window: Duration::from_secs(120),
                }),
            }
        );
    }

    #[test]
    fn a_manifest_without_a_check_has_none() {
        assert_eq!(resolve_text(WEB), Ok(None));
    }

    #[test]
    fn an_unknown_field_is_refused() {
        assert!(refusal("eror_rate = \"1%\"\nfor = \"5m\"").contains("eror_rate"));
    }

    #[test]
    fn one_manifest_holds_one_check() {
        let one = "namespace = \"shop\"\napp = \"web\"\nrestarts = 0\nfor = \"5m\"\n";
        let error = resolve_text(&format!("{WEB}\n[check.a]\n{one}[check.b]\n{one}")).unwrap_err();
        assert!(error.contains("a, b"), "{error}");
    }

    #[test]
    fn a_checked_change_has_one_to_eight_apps() {
        let check = "[check.a]\nnamespace = \"shop\"\napp = \"db\"\nrestarts = 0\nfor = \"5m\"\n";
        let apps = |count: usize| -> String {
            (0..count)
                .map(|n| format!("[app.a{n}]\nnamespace = \"shop\"\nimage = \"a:v1\"\n"))
                .collect()
        };
        assert!(resolve_text(check).unwrap_err().contains("no [app.*]"));
        assert!(resolve_text(&format!("{}{check}", apps(8))).is_ok());
        let error = resolve_text(&format!("{}{check}", apps(9))).unwrap_err();
        assert!(error.contains("9 apps"), "{error}");
    }

    #[test]
    fn a_checked_change_stays_in_one_namespace() {
        // No namespace on the app means `default`, not the check's.
        let error = resolve_text(
            "[app.api]\nimage = \"api:v1\"\n\
             [check.a]\nnamespace = \"shop\"\napp = \"db\"\nrestarts = 0\nfor = \"5m\"",
        )
        .unwrap_err();
        assert!(error.contains("api in default"), "{error}");
    }

    #[test]
    fn a_check_needs_a_bound_and_a_window() {
        assert!(refusal("for = \"5m\"").contains("has no bound"));
        assert!(refusal("restarts = 0").contains("for = \"5m\""));
    }

    #[test]
    fn a_p99_alone_is_refused_with_the_line_to_add() {
        let error = refusal("p99 = \"300ms\"\nrestarts = 0\nfor = \"5m\"");
        assert!(error.contains("error_rate = \"1%\""), "{error}");
    }

    #[test]
    fn a_window_is_from_one_minute_to_one_hour() {
        for good in ["60s", "1m", "1h", "60m"] {
            assert!(check(&format!("restarts = 0\nfor = \"{good}\"")).is_ok());
        }
        for bad in ["59s", "61m", "2h"] {
            let error = refusal(&format!("restarts = 0\nfor = \"{bad}\""));
            assert!(error.contains("from 1m to 1h"), "{error}");
        }
    }

    #[test]
    fn requests_cannot_be_counted_without_an_ingress() {
        for bound in [
            "error_rate = \"1%\"",
            "error_rate = \"1%\"\np99 = \"300ms\"",
        ] {
            let error = resolve_text(&format!(
                "{WEB}\n[check.a]\nnamespace = \"shop\"\napp = \"db\"\n{bound}\nfor = \"5m\""
            ))
            .unwrap_err();
            assert!(error.contains("[app.db.ingress]"), "{error}");
            // The way out it offers works, so nobody goes in a circle.
            assert!(error.contains("restarts = 0"), "{error}");
            assert!(
                resolve_text(&format!(
                    "{WEB}\n[check.a]\nnamespace = \"shop\"\napp = \"db\"\nrestarts = 0\nfor = \"5m\""
                ))
                .is_ok()
            );
        }
    }

    #[test]
    fn a_check_names_apps_that_exist() {
        let bound = "restarts = 0\nfor = \"5m\"";
        let measured = resolve_text(&format!(
            "{WEB}\n[check.a]\nnamespace = \"shop\"\napp = \"wbe\"\n{bound}"
        ))
        .unwrap_err();
        assert!(measured.contains("app names app wbe"), "{measured}");
        for (fault, field) in [
            ("on = \"dbb\"", "fault.on"),
            ("on = \"db\"\nfrom = \"wbe\"", "fault.from"),
        ] {
            let error = refusal(&format!(
                "{bound}\n[check.web.fault]\ntype = \"delay\"\ndelay = \"50ms\"\nfor = \"2m\"\n{fault}"
            ));
            assert!(error.contains(field), "{error}");
        }
    }

    fn with_fault(bound: &str, fault: &str) -> Result<ResolvedCheck, String> {
        check(&format!(
            "{bound}\nfor = \"5m\"\n[check.web.fault]\n{fault}"
        ))
    }

    #[test]
    fn a_fault_that_leaves_no_evidence_is_refused() {
        let error =
            with_fault("restarts = 0", "type = \"drop\"\non = \"db\"\nfor = \"2m\"").unwrap_err();
        assert!(error.contains("drop"), "{error}");
        assert!(error.contains("delay, kill and pause"), "{error}");
    }

    #[test]
    fn a_pause_cannot_be_held_to_a_restarts_bound_while_health_restarts_the_app() {
        let pause = |bound: &str, health: &str| {
            resolve_text(&format!(
                "{WEB}\n[app.web.health]\npath = \"/\"\n{health}\n[check.a]\nnamespace = \"shop\"\napp = \"web\"\n{bound}\nfor = \"5m\"\n[check.a.fault]\ntype = \"pause\"\non = \"web\"\nfor = \"2m\""
            ))
        };
        let error = pause("restarts = 0", "").unwrap_err();
        assert!(error.contains("health check restarts"), "{error}");
        assert!(pause("restarts = 0", "restart = false").is_ok());
        assert!(pause("error_rate = \"1%\"", "").is_ok());
    }

    #[test]
    fn a_check_has_a_name_that_fits_everywhere() {
        let named = |name: &str| {
            resolve_text(&format!(
                "{WEB}\n[check.{name}]\nnamespace = \"shop\"\napp = \"web\"\nrestarts = 0\nfor = \"5m\""
            ))
        };
        assert!(named(&"a".repeat(63)).is_ok());
        for bad in [&"a".repeat(64), "Web", "\"a b\""] {
            let error = named(bad).unwrap_err();
            assert!(error.contains("at most 63"), "{error}");
        }
    }

    #[test]
    fn a_fault_lasts_from_one_to_fifteen_minutes() {
        let fault = |time| format!("type = \"kill\"\non = \"db\"\nfor = \"{time}\"");
        assert!(with_fault("restarts = 0", &fault("15m")).is_ok());
        let error = with_fault("restarts = 0", &fault("16m")).unwrap_err();
        assert!(error.contains("fault.for is 16m"), "{error}");
    }

    #[test]
    fn a_delay_says_how_long_and_nothing_else_takes_one() {
        let delay = |line: &str| {
            with_fault(
                "restarts = 0",
                &format!("type = \"delay\"\non = \"db\"\nfor = \"2m\"\n{line}"),
            )
        };
        assert!(delay("").unwrap_err().contains("delay = \"50ms\""));
        assert!(delay("delay = \"0ms\"").unwrap_err().contains("from 1ms"));
        assert!(delay("delay = \"11s\"").unwrap_err().contains("to 10s"));
        for line in ["delay = \"50ms\"", "from = \"web\""] {
            let error = with_fault(
                "restarts = 0",
                &format!("type = \"kill\"\non = \"db\"\nfor = \"2m\"\n{line}"),
            )
            .unwrap_err();
            assert!(error.contains("only for type = \"delay\""), "{error}");
        }
    }

    #[test]
    fn a_kill_cannot_be_held_to_a_restarts_bound_on_the_same_app() {
        let kill = |on| format!("type = \"kill\"\non = \"{on}\"\nfor = \"2m\"");
        let error = with_fault("restarts = 0", &kill("web")).unwrap_err();
        assert!(error.contains("which is a restart"), "{error}");
        assert!(with_fault("restarts = 0", &kill("db")).is_ok());
        assert!(with_fault("error_rate = \"1%\"", &kill("web")).is_ok());
    }

    #[test]
    fn a_pause_needs_a_health_check_to_show_it() {
        let pause = |on| format!("type = \"pause\"\non = \"{on}\"\nfor = \"2m\"");
        assert!(with_fault("restarts = 0", &pause("db")).is_ok());
        let error = with_fault("restarts = 0", &pause("cache")).unwrap_err();
        assert!(error.contains("no health check"), "{error}");
    }

    #[test]
    fn an_error_rate_is_a_percentage() {
        for (text, parts) in [
            ("0%", 0),
            ("1%", 10_000),
            ("0.25%", 2_500),
            ("0.0001%", 1),
            ("99.9999%", 999_999),
        ] {
            let rate = ErrorRate::try_from(text.to_string()).unwrap();
            assert_eq!(rate.0, PartsPerMillion(parts), "{text}");
            assert_eq!(rate.to_string(), text);
        }
        for text in [
            "1", "%", "100%", "-1%", "+1%", "1.%", ".5%", "0.00001%", "1 %", "1e1%",
        ] {
            assert!(ErrorRate::try_from(text.to_string()).is_err(), "{text}");
        }
    }

    #[test]
    fn a_p99_is_a_bucket_edge_and_a_refusal_names_the_nearest() {
        assert_eq!(P99::try_from("300ms".to_string()), Ok(P99(300)));
        assert_eq!(P99::try_from("1s".to_string()), Ok(P99(1_000)));
        for (text, nearest) in [
            ("250ms", "200ms and 300ms"),
            ("1ms", "can: 5ms"),
            ("11s", "can: 10s"),
        ] {
            let error = P99::try_from(text.to_string()).unwrap_err();
            assert!(error.ends_with(nearest), "{error}");
        }
    }

    #[test]
    fn a_length_of_time_needs_its_unit() {
        for text in [
            "",
            "5",
            "ms",
            "1.5s",
            "-5m",
            "5 m",
            "5d",
            "99999999999999999999s",
        ] {
            assert!(Span::try_from(text.to_string()).is_err(), "{text}");
        }
        // Overflows in milliseconds, not in hours.
        assert!(Span::try_from(format!("{}h", u64::MAX / 1_000)).is_err());
    }

    proptest! {
        /// What's stored or sent reads back as the same value.
        #[test]
        fn values_survive_being_written(parts in 0u32..1_000_000, ms in 0u64..10_000_000) {
            let rate = ErrorRate(PartsPerMillion(parts));
            prop_assert_eq!(ErrorRate::try_from(String::from(rate)), Ok(rate));
            let span = Span(Duration::from_millis(ms));
            prop_assert_eq!(Span::try_from(String::from(span)), Ok(span));
        }

        /// A table never panics, whatever its values are.
        #[test]
        fn any_text_is_read_or_refused(text in "\\PC*") {
            let _ = ErrorRate::try_from(text.clone());
            let _ = P99::try_from(text.clone());
            let _ = Span::try_from(text);
        }
    }
}
