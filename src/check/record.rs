//! What the council keeps of a check: DRAFT shapes, in no stored state yet.
//!
//! A check outlives the leader that started it, so everything the next
//! leader needs is here: the changed apps before and after, the phase, and
//! the edges of each window. The counts themselves stay on the nodes that
//! took them.
//!
//! These types become part of a format we keep from 1.0.0 on. Every one
//! refuses a field it doesn't know, and the enums hold each outcome the
//! design names, because a later release can't add one without a new format.
//! The answer `relish` prints is a type of its own (#3434), never this one.
//!
//! They're JSON only. A field that isn't there is left out, which a positional
//! encoding such as postcard can't read back, so they never go into gossip.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::bounded::{Capped, ShortText};
use super::judge::{Bounds, Judgement, Latency, PartsPerMillion};
use crate::meat::{AppId, NodeId};
use crate::proposal::{AppChange, Principal, ProposalId};

// The limits, all of them here.
//
// The counts are applied with the entry, because only there are they exact:
// two starts in flight would both pass a check the leader made. So they're
// part of the format. TODO(#3404): to change one after 1.0.0, a release
// carries both values, and picks by the format level that's active at that
// entry in the log, never by its own release. A lower limit refuses new
// checks and leaves the stored ones alone.
//
// The size is the leader's alone (`within_size`), measured before it proposes
// the entry. Two releases can write one record a few bytes apart, so a node
// that measured while applying could refuse what its peers stored. Loading
// stored state checks no limit at all.

/// How many finished checks the council keeps, without their specs.
pub const MAX_FINISHED_KEPT: usize = 256;

/// How many of them may be about one measured app.
pub const MAX_FINISHED_PER_APP: usize = 10;

/// How many checks may run at once. A running one holds its apps' specs, so
/// this bounds them to 2 MiB of council state.
pub const MAX_RUNNING: usize = 32;

/// The largest serialised check, in bytes: a proposal's limit. It's the whole
/// record, with the specs of every changed app before and after.
pub const MAX_CHECK_BYTES: usize = 64 * 1024;

/// A check's number, from a council counter. Never reused on one cluster.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(transparent)]
pub struct CheckId(pub u64);

impl std::fmt::Display for CheckId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "chk-{}", self.0)
    }
}

/// Every check the council keeps, and the counter that numbers them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checks {
    /// Checks by id.
    pub checks: BTreeMap<CheckId, CheckRecord>,
    /// The last id handed out. Never goes down.
    pub last_id: u64,
}

/// One check, from the change it came with to its verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRecord {
    /// Its number.
    pub id: CheckId,
    /// Its name in the manifest, `web` in `[check.web]`.
    pub name: String,
    /// The measured app.
    pub app: AppId,
    /// What has to hold, with the namespace's floor already in it: a later
    /// change to the floor doesn't touch a check that has begun.
    pub bounds: StoredBounds,
    /// How long the windows before and after the change are.
    pub window_ms: u64,
    /// What gets broken, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<StoredFault>,
    /// Who made the change. Their rights are checked again when a fault
    /// starts.
    pub by: Principal,
    /// The proposal the change came from, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ProposalId>,
    /// Every changed app, before and after. The specs go once the check is
    /// finished; the revisions stay.
    pub changes: Vec<AppChange>,
    /// The changed apps with volumes: an undo doesn't bring their data back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with_volumes: Vec<AppId>,
    /// The nodes the check needs that were unreachable before its first window
    /// began. They never got the change, so they may keep their counts to
    /// themselves, and every verdict names them. With more than the list
    /// holds, the check is inconclusive.
    #[serde(default, skip_serializing_if = "Capped::is_empty")]
    pub unreachable: Capped<NodeId>,
    /// When the change was written, on the leader's clock.
    pub started_at_unix_ms: u64,
    /// Where it is.
    pub phase: Phase,
    /// The edges of the windows so far.
    #[serde(default)]
    pub windows: Windows,
    /// How it ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<CheckResult>,
}

/// A bound, and who asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredBound<T> {
    /// The most the measure may be.
    pub at_most: T,
    /// Who set it.
    pub set_by: BoundSource,
}

/// Who set a bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundSource {
    /// The manifest the change came in.
    Change,
    /// The namespace's floor.
    Namespace,
}

/// What has to hold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredBounds {
    /// 5xx answers as a share of all answers, in parts per million.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_rate_ppm: Option<StoredBound<PartsPerMillion>>,
    /// The p99, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_ms: Option<StoredBound<u64>>,
    /// Restarts of the app's instances, all together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts: Option<StoredBound<u64>>,
}

impl StoredBounds {
    /// The bounds alone, for the judge.
    pub fn plain(&self) -> Bounds {
        Bounds {
            error_rate: self.error_rate_ppm.map(|bound| bound.at_most),
            p99_ms: self.p99_ms.map(|bound| bound.at_most),
            restarts: self.restarts.map(|bound| bound.at_most),
        }
    }
}

/// What the check breaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredFault {
    /// What to do.
    pub action: StoredFaultAction,
    /// The app it's done to.
    pub on: AppId,
    /// How long it lasts.
    pub window_ms: u64,
}

/// What a fault does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StoredFaultAction {
    /// Connections to the app get slower.
    Delay {
        /// By how many milliseconds.
        by_ms: u64,
        /// For this caller only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<AppId>,
    },
    /// One instance is killed.
    Kill,
    /// One instance stops without exiting.
    Pause,
}

/// Where a check is. It only ever moves down this list, and may skip, so the
/// order is part of the format. A phase added after 1.0.0 needs a new format
/// level, and a cluster on the old one never enters it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The changed apps aren't all ready on the new spec yet.
    RollingOut,
    /// The window after the rollout.
    Calm,
    /// Written before the fault is ordered, so a leader that finds this
    /// knows to ask the nodes whether it's there.
    FaultStarting,
    /// The window with the fault.
    Fault,
    /// The fault is being cleared, and the app gets the time a restart is
    /// allowed before its readiness counts.
    FaultClearing,
    /// It has a result.
    Finished,
}

/// A stretch of time on the leader's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeSpan {
    /// Its start.
    pub from_unix_ms: u64,
    /// Its end, planned as long as it's in the future.
    pub until_unix_ms: u64,
}

/// The windows, each set when it begins.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Windows {
    /// Before the change; `None` for a new app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<TimeSpan>,
    /// After the rollout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calm: Option<TimeSpan>,
    /// With the fault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<TimeSpan>,
}

/// What a window measured, small enough to keep: the histogram is reduced to
/// its p99.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measured {
    /// The ingress's counts; `None` when a node couldn't give them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<MeasuredRequests>,
    /// Restarts; `None` when a node couldn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts: Option<u64>,
    /// Whether every replica was ready at the end.
    pub ready: bool,
}

/// The ingress's counts for one window, over all nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredRequests {
    /// Requests that got an answer.
    pub answered: u64,
    /// The 5xx answers among them.
    pub errors: u64,
    /// Requests whose client left first.
    pub abandoned: u64,
    /// Requests the ingress answered itself, which the app never saw.
    pub intercepted: u64,
    /// The p99; `None` when nothing was timed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99: Option<Latency>,
}

/// The verdict, and the numbers it rests on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Findings {
    /// The verdict.
    pub judgement: Judgement,
    /// The window before the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Measured>,
    /// The window after the rollout; `None` when the rollout failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calm: Option<Measured>,
    /// The window with the fault, if it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<Measured>,
}

/// How a check ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckResult {
    /// The verdict, and the numbers it rests on.
    pub findings: Findings,
    /// Whether the change was put back.
    pub undo: Undo,
    /// When, on the leader's clock.
    pub at_unix_ms: u64,
}

/// Whether a check put its change back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Undo {
    /// Only a `failed` check is undone.
    NotDue,
    /// Every app is back on the spec it had, in the same council entry as
    /// the verdict.
    Done {
        /// Whether the old version is known to have done better. If not, the
        /// answer has to say so: the errors may not come from the change.
        old_version_was_better: bool,
    },
    /// It was due, and the change is still in place.
    Blocked(UndoBlock),
}

/// Why a failed change stayed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum UndoBlock {
    /// Someone changed this app since.
    ChangedSince {
        /// The app.
        app: AppId,
    },
    /// The old version was at least as bad.
    OldVersionAsBad,
    /// This app is new, so there's nothing to put back.
    NewApp {
        /// The app.
        app: AppId,
    },
    /// A policy refuses the old version.
    PolicyRefused {
        /// The policy.
        policy: ShortText,
        /// What it says.
        message: ShortText,
    },
    /// Git owns this app now.
    OwnedByGit {
        /// The app.
        app: AppId,
    },
    /// The council refused one of the writes, so none were made.
    WriteRefused {
        /// Why.
        reason: ShortText,
    },
}

/// The leader's half of `CheckFinish`. Whether an app changed since is for
/// the council to see when it applies the entry, so `Restore` can still end
/// as [`Undo::Blocked`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum UndoOrder {
    /// Nothing is due.
    NotDue,
    /// Put every app back, or none.
    Restore {
        /// See [`Undo::Done`].
        old_version_was_better: bool,
    },
    /// It's due, and the leader already knows it can't be done.
    Blocked(UndoBlock),
}

/// The three council requests, as they'd be added to `RaftRequest`. Its
/// variants aren't in snake_case, so these aren't either.
///
/// Applying one never asks a policy. The leader did, and says at which policy
/// generation. If that has moved on, the entry is refused and changes nothing,
/// and the leader judges again. Otherwise two releases could decide one entry
/// differently.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum CheckRequest {
    /// Write every changed app and the check, or nothing. The council
    /// numbers the check.
    CheckStart {
        /// The check, with id 0.
        check: Box<CheckRecord>,
        /// The policy generation the leader judged the change at.
        policy_generation: u64,
    },
    /// Move a check on. Refused when it isn't in `from` any more, so a
    /// repeated or late entry changes nothing.
    CheckAdvance {
        /// The check.
        id: CheckId,
        /// Where the leader saw it.
        from: Phase,
        /// Where it goes: further down, and never `Finished`.
        to: Phase,
        /// Every window so far, this one included.
        windows: Windows,
    },
    /// The verdict and the undo, in one entry. Refused like `CheckAdvance`.
    CheckFinish {
        /// The check.
        id: CheckId,
        /// Where the leader saw it.
        from: Phase,
        /// The verdict, and the numbers it rests on.
        findings: Box<Findings>,
        /// What to do with the change.
        undo: UndoOrder,
        /// The policy generation the undo was judged at.
        policy_generation: u64,
        /// The leader's clock.
        observed_at_unix_ms: u64,
    },
}

/// Why the council won't start a check. Nothing was written, the change
/// included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StartRefusal {
    /// As many run as may.
    #[error(
        "{running} checks are running, and at most {limit} may; nothing was changed, so try again when one has finished"
    )]
    TooManyRunning {
        /// How many run now.
        running: u64,
        /// How many may.
        limit: u64,
    },
    /// The record wouldn't fit.
    #[error(
        "the changed apps' old and new specs come to {bytes} bytes with the check, over the limit of {limit}; nothing was changed, so change fewer apps at a time"
    )]
    TooLarge {
        /// How large it is.
        bytes: u64,
        /// How large it may be.
        limit: u64,
    },
}

impl Checks {
    /// Whether one more check may run. The council asks when it applies
    /// `CheckStart`, before it writes the first changed app.
    pub fn may_start(&self) -> Result<(), StartRefusal> {
        let running = self
            .checks
            .values()
            .filter(|check| check.phase != Phase::Finished)
            .count();
        if running >= MAX_RUNNING {
            return Err(StartRefusal::TooManyRunning {
                running: running as u64,
                limit: MAX_RUNNING as u64,
            });
        }
        Ok(())
    }

    /// Drop the oldest finished checks beyond the limits, by id. A running
    /// one is never dropped.
    pub fn forget_oldest(&mut self) {
        let mut kept = 0;
        let mut kept_per_app: BTreeMap<AppId, usize> = BTreeMap::new();
        let mut drop = Vec::new();
        for (id, check) in self.checks.iter().rev() {
            if check.phase != Phase::Finished {
                continue;
            }
            let of_app = kept_per_app.entry(check.app.clone()).or_default();
            if kept >= MAX_FINISHED_KEPT || *of_app >= MAX_FINISHED_PER_APP {
                drop.push(*id);
            } else {
                kept += 1;
                *of_app += 1;
            }
        }
        for id in drop {
            self.checks.remove(&id);
        }
    }
}

impl CheckRecord {
    /// Drop the changed apps' specs, as a finished check does. The
    /// revisions still say what was there.
    pub fn drop_specs(&mut self) {
        for change in &mut self.changes {
            change.before.spec = None;
            change.after.spec = None;
        }
    }

    /// Whether the check is small enough to record. For the leader, before it
    /// proposes `CheckStart`: a change that can't be recorded never begins.
    /// Never for applying an entry or loading state.
    pub fn within_size(&self) -> Result<(), StartRefusal> {
        // One that can't be written at all can't be stored either.
        let bytes = serde_json::to_vec(self).map_or(usize::MAX, |bytes| bytes.len());
        if bytes > MAX_CHECK_BYTES {
            return Err(StartRefusal::TooLarge {
                bytes: bytes as u64,
                limit: MAX_CHECK_BYTES as u64,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::judge::{Disturbance, Doubt, Failure, Measure, Stage, Verdict};
    use super::*;
    use crate::proposal::AppRevision;
    use crate::sesame::types::{ApiRole, TokenKind};

    fn span(from: u64, until: u64) -> TimeSpan {
        TimeSpan {
            from_unix_ms: from,
            until_unix_ms: until,
        }
    }

    fn measured(errors: u64, p99: Latency) -> Measured {
        Measured {
            requests: Some(MeasuredRequests {
                answered: 9_044,
                errors,
                abandoned: 2,
                intercepted: 12,
                p99: Some(p99),
            }),
            restarts: Some(0),
            ready: true,
        }
    }

    /// A check with every optional part, which failed under its fault.
    pub(in crate::check) fn full() -> CheckRecord {
        let spec = |image: &str| toml::from_str(&format!("image = \"{image}\"")).unwrap();
        let web = AppId::new("web", "shop");
        CheckRecord {
            id: CheckId(41),
            name: "web".into(),
            app: web.clone(),
            bounds: StoredBounds {
                error_rate_ppm: Some(StoredBound {
                    at_most: PartsPerMillion(10_000),
                    set_by: BoundSource::Namespace,
                }),
                p99_ms: Some(StoredBound {
                    at_most: 300,
                    set_by: BoundSource::Change,
                }),
                restarts: Some(StoredBound {
                    at_most: 0,
                    set_by: BoundSource::Change,
                }),
            },
            window_ms: 300_000,
            fault: Some(StoredFault {
                action: StoredFaultAction::Delay {
                    by_ms: 50,
                    from: Some(web.clone()),
                },
                on: AppId::new("db", "shop"),
                window_ms: 120_000,
            }),
            by: Principal {
                name: "ci".into(),
                principal_id: "token:1".into(),
                kind: TokenKind::Human,
                role: ApiRole::Deployer,
            },
            proposal: Some(ProposalId(17)),
            changes: vec![AppChange {
                app: web.clone(),
                before: AppRevision::new(Some(spec("web:v7")), false),
                after: AppRevision::new(Some(spec("web:v8")), false),
            }],
            with_volumes: vec![web],
            unreachable: Capped::of(&[NodeId::new("n7")]),
            started_at_unix_ms: 1_000_000,
            phase: Phase::Finished,
            windows: Windows {
                before: Some(span(700_000, 1_000_000)),
                calm: Some(span(1_060_000, 1_360_000)),
                fault: Some(span(1_370_000, 1_490_000)),
            },
            result: Some(CheckResult {
                findings: Findings {
                    judgement: Judgement {
                        verdict: Verdict::Failed(vec![Failure::Broken(Measure::P99)]),
                        stage: Stage::Fault,
                        ready: true,
                        rate_compared: true,
                    },
                    before: Some(measured(0, Latency::AtMostMs(150))),
                    calm: Some(measured(3, Latency::AtMostMs(150))),
                    fault: Some(measured(9, Latency::OverHighest)),
                },
                undo: Undo::Done {
                    old_version_was_better: true,
                },
                at_unix_ms: 1_500_000,
            }),
        }
    }

    fn round_trip<T>(value: &T)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let text = serde_json::to_string(value).unwrap();
        assert_eq!(&serde_json::from_str::<T>(&text).unwrap(), value, "{text}");
    }

    #[test]
    fn a_full_check_reads_back_as_it_was_written() {
        let mut checks = Checks {
            last_id: 41,
            ..Checks::default()
        };
        checks.checks.insert(CheckId(41), full());
        round_trip(&checks);
    }

    /// What isn't there isn't written, so a field added before the format is
    /// fixed costs nothing while it's unused.
    #[test]
    fn a_plain_running_check_writes_no_empty_fields() {
        let mut check = full();
        check.fault = None;
        check.proposal = None;
        check.with_volumes.clear();
        check.unreachable = Capped::default();
        check.result = None;
        check.windows = Windows::default();
        check.phase = Phase::RollingOut;
        round_trip(&check);
        let value = serde_json::to_value(&check).unwrap();
        for absent in ["fault", "proposal", "with_volumes", "unreachable", "result"] {
            assert!(value.get(absent).is_none(), "{absent} in {value}");
        }
    }

    /// An older release that met a newer check must stop, not lose a part
    /// of it (#3403).
    #[test]
    fn an_unknown_field_is_refused_at_every_level() {
        let value = serde_json::to_value(full()).unwrap();
        // Every object the record owns. `by` and `changes` are proposals'
        // types and follow their rule; `app` is an id.
        for path in [
            "",
            "/bounds",
            "/bounds/p99_ms",
            "/unreachable",
            "/fault",
            "/fault/action/delay",
            "/windows",
            "/windows/calm",
            "/result",
            "/result/findings",
            "/result/findings/judgement",
            "/result/findings/calm",
            "/result/findings/calm/requests",
        ] {
            let mut changed = value.clone();
            changed
                .pointer_mut(path)
                .and_then(serde_json::Value::as_object_mut)
                .unwrap_or_else(|| panic!("no object at {path:?} in {value}"))
                .insert("from_the_future".into(), 1.into());
            let error = serde_json::from_value::<CheckRecord>(changed).unwrap_err();
            assert!(error.to_string().contains("from_the_future"), "{path}");
        }
    }

    #[test]
    fn every_ending_reads_back() {
        let app = || AppId::new("web", "shop");
        for doubt in [
            Doubt::EventsMissing(Capped::of(&[NodeId::new("n7")])),
            Doubt::CountsMissing(Capped::of(&[NodeId::new("n7")])),
            Doubt::TooManyUnreachable { nodes: 17 },
            Doubt::FaultHadNoEffect,
            Doubt::TooFewRequests {
                measure: Measure::ErrorRate,
                seen: 4,
                needed: 100,
            },
            Doubt::AbandonedDecide {
                measure: Measure::P99,
                abandoned: 31,
            },
            Doubt::RateChanged,
            Doubt::FaultRefused {
                reason: ShortText::new("the node doesn't allow faults"),
            },
            Doubt::FaultEndedEarly,
            Doubt::JudgedTooLate,
        ] {
            round_trip(&Verdict::Inconclusive(doubt));
        }
        for failure in [
            Failure::NotReady,
            Failure::RolloutFailed { app: app() },
            Failure::RolloutTimedOut { app: app() },
        ] {
            round_trip(&Verdict::Failed(vec![failure]));
        }
        round_trip(&Verdict::Held);
        for block in [
            UndoBlock::ChangedSince { app: app() },
            UndoBlock::OldVersionAsBad,
            UndoBlock::NewApp { app: app() },
            UndoBlock::PolicyRefused {
                policy: ShortText::new("signed"),
                message: ShortText::new("unsigned image"),
            },
            UndoBlock::OwnedByGit { app: app() },
            UndoBlock::WriteRefused {
                reason: ShortText::new("quota"),
            },
        ] {
            round_trip(&Undo::Blocked(block.clone()));
            round_trip(&UndoOrder::Blocked(block));
        }
    }

    #[test]
    fn every_request_reads_back() {
        let result = full().result.unwrap();
        for request in [
            CheckRequest::CheckStart {
                check: Box::new(full()),
                policy_generation: 3,
            },
            CheckRequest::CheckAdvance {
                id: CheckId(41),
                from: Phase::Calm,
                to: Phase::FaultStarting,
                windows: full().windows,
            },
            CheckRequest::CheckFinish {
                id: CheckId(41),
                from: Phase::FaultClearing,
                findings: Box::new(result.findings),
                undo: UndoOrder::Restore {
                    old_version_was_better: true,
                },
                policy_generation: 3,
                observed_at_unix_ms: 2,
            },
        ] {
            round_trip(&request);
        }
    }

    #[test]
    fn a_finished_check_keeps_the_revisions_and_drops_the_specs() {
        let mut check = full();
        let before = check.changes[0].before.revision.clone();
        check.drop_specs();
        assert_eq!(check.changes[0].before.spec, None);
        assert_eq!(check.changes[0].after.spec, None);
        assert_eq!(check.changes[0].before.revision, before);
        // 256 of these are the steady state, so they have to stay small.
        let bytes = serde_json::to_vec(&check).unwrap().len();
        assert!(bytes < 4 * 1024, "{bytes} bytes");
    }

    /// `count` checks of `app_of(n)`, numbered from 1, all in `phase`.
    fn checks(count: u64, phase: Phase, app_of: impl Fn(u64) -> String) -> Checks {
        let checks = (1..=count)
            .map(|n| {
                let mut check = full();
                check.id = CheckId(n);
                check.app = AppId::new(app_of(n), "shop");
                check.phase = phase;
                (CheckId(n), check)
            })
            .collect();
        Checks {
            checks,
            last_id: count,
        }
    }

    #[test]
    fn the_33rd_running_check_is_refused_with_the_count_and_the_limit() {
        let app = |n| format!("a{n}");
        assert_eq!(checks(31, Phase::Calm, app).may_start(), Ok(()));
        // Finished ones don't count.
        assert_eq!(checks(40, Phase::Finished, app).may_start(), Ok(()));
        let refusal = checks(32, Phase::RollingOut, app)
            .may_start()
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("32 checks are running, and at most 32 may"),
            "{refusal}"
        );
    }

    #[test]
    fn a_change_too_large_to_record_is_refused_with_its_size() {
        // The limit counts every byte, so pad the old spec up to it.
        let size = |check: &CheckRecord| serde_json::to_vec(check).unwrap().len();
        let of_size = |bytes: usize| {
            let mut check = full();
            let padding = "x".repeat(bytes - size(&check));
            let spec = check.changes[0].before.spec.as_mut().unwrap();
            spec.image.as_mut().unwrap().push_str(&padding);
            assert_eq!(size(&check), bytes);
            check
        };
        assert_eq!(of_size(MAX_CHECK_BYTES).within_size(), Ok(()));
        let too_large = of_size(MAX_CHECK_BYTES + 1);
        let refusal = too_large.within_size().unwrap_err();
        assert_eq!(
            refusal,
            StartRefusal::TooLarge {
                bytes: 65_537,
                limit: 65_536
            }
        );
        assert!(refusal.to_string().contains("65537 bytes"), "{refusal}");
    }

    /// What one node stored, every node reads: a limit guards the way in.
    #[test]
    fn stored_checks_over_every_limit_still_load() {
        let mut over = checks(40, Phase::Calm, |_| "web".into());
        let spec = over.checks.get_mut(&CheckId(1)).unwrap().changes[0]
            .before
            .spec
            .as_mut()
            .unwrap();
        spec.image = Some("x".repeat(2 * MAX_CHECK_BYTES));
        round_trip(&over);
    }

    #[test]
    fn the_newest_finished_checks_are_kept_up_to_both_limits() {
        // One app's checks: the newest ten.
        let mut one_app = checks(25, Phase::Finished, |_| "web".into());
        one_app.forget_oldest();
        let left: Vec<u64> = one_app.checks.keys().map(|id| id.0).collect();
        assert_eq!(left, (16..=25).collect::<Vec<_>>());
        assert_eq!(one_app.last_id, 25);

        // Many apps' checks: the newest 256.
        let mut many = checks(300, Phase::Finished, |n| format!("a{n}"));
        many.forget_oldest();
        assert_eq!(many.checks.len(), MAX_FINISHED_KEPT);
        assert_eq!(many.checks.keys().next(), Some(&CheckId(45)));
    }

    #[test]
    fn a_running_check_is_never_forgotten() {
        let mut all = checks(25, Phase::Finished, |_| "web".into());
        all.checks.get_mut(&CheckId(1)).unwrap().phase = Phase::Calm;
        all.forget_oldest();
        assert!(all.checks.contains_key(&CheckId(1)));
        assert_eq!(all.checks.len(), MAX_FINISHED_PER_APP + 1);
    }

    /// Nothing measures a `CheckFinish`, because a check can't stay
    /// unfinished: its parts are cut instead. This is the longest there is.
    #[test]
    fn the_longest_finish_is_small() {
        let app = || AppId::new("a".repeat(63), "n".repeat(63));
        let text = || ShortText::new(&"\u{1}".repeat(10_000));
        let disturbances = vec![
            Disturbance::OtherFault {
                app: app(),
                fault: text(),
            };
            40
        ];
        let result = full().result.unwrap();
        let finish = CheckRequest::CheckFinish {
            id: CheckId(u64::MAX),
            from: Phase::FaultClearing,
            findings: Box::new(Findings {
                judgement: Judgement {
                    verdict: Verdict::Inconclusive(Doubt::Disturbed(Capped::of(&disturbances))),
                    ..result.findings.judgement
                },
                ..result.findings
            }),
            undo: UndoOrder::Blocked(UndoBlock::PolicyRefused {
                policy: text(),
                message: text(),
            }),
            policy_generation: u64::MAX,
            observed_at_unix_ms: u64::MAX,
        };
        let bytes = serde_json::to_vec(&finish).unwrap().len();
        assert!(bytes < MAX_CHECK_BYTES, "{bytes} bytes");
    }

    #[test]
    fn phases_are_in_the_order_a_check_moves_through_them() {
        let order = [
            Phase::RollingOut,
            Phase::Calm,
            Phase::FaultStarting,
            Phase::Fault,
            Phase::FaultClearing,
            Phase::Finished,
        ];
        assert!(order.is_sorted());
    }
}
