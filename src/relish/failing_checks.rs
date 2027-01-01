//! The health checks an app's new instances are failing, as `relish apply
//! --wait` reports them while it still waits (#3375).
//!
//! A slow starter's first probes fail too, so a check named here isn't a
//! failed deploy: the words are "starting, failing CHECK", never "failed",
//! and the wait goes on. What the check is and why it fails are the node's
//! own words. The instance's last log lines are the app's, so they're
//! fetched apart from everything else and travel only inside
//! [`Untrusted`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::RelishError;
use super::agent::untrusted::{Origin, Untrusted};
use super::apply_wait::AppReadiness;
use super::client::BunClient;
use crate::bun::agent::ClusterInstanceStatus;
use crate::bun::health::{HealthPhase, InstanceHealth, compact_duration};
use crate::bun::restart::EXITED_BEFORE_READY;

/// How many of an app's failing instances are listed one by one. The rest
/// are counted: the same wrong path fails every replica the same way.
pub const LISTED_CHECKS: usize = 3;

/// How many of an instance's last log lines are shown.
pub const LOG_LINES: usize = 5;

/// The longest a node may take to answer with an instance's log lines.
/// Nothing waits for them, and the next look after that asks again.
const LOG_TIMEOUT: Duration = Duration::from_secs(5);

/// How long fetched lines are shown before they're fetched again.
const LOG_REFRESH: Duration = Duration::from_secs(5);

/// A health check one of an app's instances is failing. The instance may
/// still pass: a slow starter fails its first probes too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct FailingCheck {
    /// The instance.
    pub instance: String,
    /// The node it's on.
    pub node: String,
    /// `starting` before it was ever ready, `not-ready` once it stopped
    /// passing.
    pub phase: HealthPhase,
    /// The check: `http port 8080 path /healthz`.
    pub check: String,
    /// Why the last probe failed, in the node's words: `404`, `refused`,
    /// `timed out`, `exited 2`. `exited with code 1` when the app's own
    /// process has exited.
    pub reason: String,
    /// Seconds since the first of the failed probes in a row.
    pub failing_seconds: Option<u64>,
    /// Failed probes in a row; 0 from a node that doesn't count them.
    pub failed_probes: u32,
    /// Failed probes in a row that end the deploy early, when the app sets
    /// `[deploy] max_failed_probes`.
    pub max_failed_probes: Option<u32>,
    /// Seconds in this phase.
    pub phase_seconds: Option<u64>,
    /// When the phase ends: a starting instance is given up after this many
    /// seconds, a not-ready one restarted.
    pub limit_seconds: Option<u64>,
    /// `true` while the instance is failing it. `false` once the instance
    /// is gone, after a rollback say: this is the last thing seen of it.
    pub current: bool,
    /// Its last log lines, oldest first; `null` when its node didn't show
    /// any in time, or when they'd take the answer over 24 KiB.
    pub logs: Option<Untrusted>,
}

/// One instance on one node.
pub type InstanceKey = (String, String);

/// The last log lines of the instances failing their checks, as their nodes
/// sent them.
pub type LogTails = HashMap<InstanceKey, Vec<String>>;

/// The health of an instance failing its check and why it fails, or `None`
/// when it passes or hasn't been probed yet.
///
/// An exited process explains its refused probes, so its exit is the reason
/// (#3444). An HTTP status outranks it: something answered, so the process
/// that started since is up, and the status is what to fix.
fn failing(row: &ClusterInstanceStatus) -> Option<(&InstanceHealth, String)> {
    let health = row.instance.health.as_ref()?;
    if health.phase == HealthPhase::Ready {
        return None;
    }
    let probe = health.last_failure.clone();
    let answered = probe
        .as_deref()
        .is_some_and(|why| why.parse::<u16>().is_ok());
    let exit = row.instance.exit_words().filter(|_| !answered);
    Some((health, exit.or(probe)?))
}

/// Whether `row` is failing its check.
pub fn is_failing(row: &ClusterInstanceStatus) -> bool {
    failing(row).is_some()
}

/// The checks `rows` are failing, with the lines in `tails`, the first
/// [`LISTED_CHECKS`] of them.
pub fn failing_checks(rows: &[&ClusterInstanceStatus], tails: &LogTails) -> Vec<FailingCheck> {
    rows.iter()
        .filter_map(|row| {
            let (health, reason) = failing(row)?;
            let key = (row.node.clone(), row.instance.id.clone());
            Some(FailingCheck {
                instance: row.instance.id.clone(),
                node: row.node.clone(),
                phase: health.phase,
                check: check_words(health),
                reason,
                failing_seconds: health.failing_seconds,
                failed_probes: health.failed_probes,
                max_failed_probes: health.max_failed_probes,
                phase_seconds: health.for_seconds,
                limit_seconds: health.limit_seconds,
                current: true,
                logs: tails.get(&key).and_then(|lines| wrap(lines)),
            })
        })
        .take(LISTED_CHECKS)
        .collect()
}

/// How `instance` exited, when a failed rollout's `reason` says it did
/// (#3444). Its node discards a replacement moments after it exits, so the
/// last look at it may have seen only a refused probe.
fn exit_in(reason: &str, instance: &str) -> Option<String> {
    let (_, rest) = reason.split_once(&format!("{instance} exited"))?;
    let (code, _) = rest.split_once(EXITED_BEFORE_READY)?;
    Some(format!("exited{code}"))
}

/// The check, without a secret its path or command may carry.
fn check_words(health: &InstanceHealth) -> String {
    crate::redact::redact_secrets(&health.probe)
}

/// The last [`LOG_LINES`] of `lines` as the app's text, or `None` for an
/// app that said nothing.
fn wrap(lines: &[String]) -> Option<Untrusted> {
    if lines.is_empty() {
        return None;
    }
    let left_out = lines.len().saturating_sub(LOG_LINES);
    let wrapped = Untrusted::new(Origin::WorkloadLog, &lines[left_out..]);
    Some(if left_out > 0 {
        wrapped.mark_truncated()
    } else {
        wrapped
    })
}

/// What the failing instances among `rows` are doing, one phrase for each
/// check that fails one way: `2 starting on node-1, node-2, failing http
/// port 8080 path /healthz: 404 (12s of 60s)`.
pub fn phrases(rows: &[&ClusterInstanceStatus]) -> Vec<String> {
    #[derive(Default)]
    struct Group<'a> {
        count: u32,
        nodes: BTreeSet<&'a str>,
        /// The furthest along, `(seconds in the phase, its limit)`.
        progress: Option<(u64, u64)>,
        /// The most failed probes in a row, against the most allowed.
        probes: Option<(u32, u32)>,
    }
    let mut groups: BTreeMap<(bool, String, String), Group<'_>> = BTreeMap::new();
    for row in rows {
        let Some((health, reason)) = failing(row) else {
            continue;
        };
        let not_ready = health.phase == HealthPhase::NotReady;
        let group = groups
            .entry((not_ready, check_words(health), reason))
            .or_default();
        group.count += 1;
        group.nodes.insert(row.node.as_str());
        group.progress = group
            .progress
            .max(health.for_seconds.zip(health.limit_seconds));
        group.probes = group.probes.max(
            health
                .max_failed_probes
                .map(|most| (health.failed_probes, most)),
        );
    }
    groups
        .into_iter()
        .map(|((not_ready, check, reason), group)| {
            let nodes: Vec<&str> = group.nodes.into_iter().collect();
            let mut limits = Vec::new();
            if let Some((seconds, limit)) = group.progress {
                let (seconds, limit) = (compact_duration(seconds), compact_duration(limit));
                limits.push(if not_ready {
                    format!("{seconds}, restarted at {limit}")
                } else {
                    format!("{seconds} of {limit}")
                });
            }
            if let Some((failed, most)) = group.probes {
                limits.push(format!("{failed} of {most} failed probes"));
            }
            let limits = if limits.is_empty() {
                String::new()
            } else {
                format!(" ({})", limits.join(", "))
            };
            format!(
                "{} {} on {}, failing {check}: {reason}{limits}",
                group.count,
                if not_ready { "not ready" } else { "starting" },
                nodes.join(", "),
            )
        })
        .collect()
}

/// The lines people see under a failing check: the app's last log lines,
/// each marked as its own words. Empty without any.
pub fn render_logs(check: &FailingCheck) -> String {
    let mut out = String::new();
    if let Some(logs) = &check.logs {
        let _ = writeln!(out, "    {}'s last log lines:", check.instance);
        for line in logs.lines() {
            let _ = writeln!(out, "      | {line}");
        }
    }
    out
}

/// The last failing checks seen of each app, so the final answer after a
/// rollback, when the failing instance is gone, still says what it was.
#[derive(Debug, Default)]
pub struct Remembered(HashMap<(String, String), Vec<FailingCheck>>);

impl Remembered {
    /// Bring `app` up to date with the look it came from: remember what it's
    /// failing, or give it back what `rows`, every instance seen in that
    /// look, don't show as passing since.
    /// Lines in `tails` that arrived since go with the check they're for.
    pub fn update(
        &mut self,
        app: &mut AppReadiness,
        rows: &[ClusterInstanceStatus],
        tails: &LogTails,
    ) {
        let key = (app.namespace.clone(), app.app.clone());
        if app.ready {
            self.0.remove(&key);
            return;
        }
        let last = self.0.remove(&key).unwrap_or_default();
        if app.failing.is_empty() {
            app.failing = last
                .into_iter()
                .filter(|check| {
                    !rows.iter().any(|row| {
                        row.node == check.node
                            && row.instance.id == check.instance
                            && row.instance.is_ready()
                    })
                })
                .map(|check| {
                    let key = (check.node.clone(), check.instance.clone());
                    FailingCheck {
                        current: false,
                        reason: app
                            .reason
                            .as_deref()
                            .and_then(|why| exit_in(why, &check.instance))
                            .unwrap_or(check.reason),
                        logs: check
                            .logs
                            .or_else(|| tails.get(&key).and_then(|lines| wrap(lines))),
                        ..check
                    }
                })
                .collect();
        } else {
            for check in &mut app.failing {
                if check.logs.is_none() {
                    check.logs = last
                        .iter()
                        .find(|old| old.node == check.node && old.instance == check.instance)
                        .and_then(|old| old.logs.clone());
                }
            }
        }
        if !app.failing.is_empty() {
            self.0.insert(key, app.failing.clone());
        }
    }
}

/// Reads the log lines of instances failing their checks in the background,
/// so a slow answer never delays naming a check, and keeps them a few
/// seconds: the wait looks every second, and the lines rarely change.
///
/// Dropping it stops the reads still going.
#[derive(Debug, Default)]
pub struct TailReader {
    /// The lines read so far, and when.
    read: HashMap<InstanceKey, (Instant, Vec<String>)>,
    /// The instances being asked about now.
    asking: HashSet<InstanceKey>,
    /// Those reads; `None` for one that failed or ran out of time.
    answers: JoinSet<(InstanceKey, Option<Vec<String>>)>,
}

impl TailReader {
    /// The lines read so far, without waiting. Asks for those of the first
    /// [`LISTED_CHECKS`] failing instances of each app `wanted` names, among
    /// `rows`, for a later call to return. An instance whose node doesn't
    /// answer has none: that never hides its check.
    pub fn read(
        &mut self,
        client: &BunClient,
        rows: &[ClusterInstanceStatus],
        wanted: impl Fn(&str, &str) -> bool,
    ) -> LogTails {
        let now = Instant::now();
        while let Some(answer) = self.answers.try_join_next() {
            if let Ok((key, lines)) = answer {
                self.asking.remove(&key);
                // A failed read keeps the lines it had.
                if let Some(lines) = lines {
                    self.read.insert(key, (now, lines));
                }
            }
        }
        let mut listed: HashMap<(&str, &str), usize> = HashMap::new();
        for row in rows {
            let app = (
                row.instance.namespace.as_str(),
                row.instance.app_name.as_str(),
            );
            if !is_failing(row) || !wanted(app.0, app.1) {
                continue;
            }
            let listed = listed.entry(app).or_default();
            *listed += 1;
            let key = (row.node.clone(), row.instance.id.clone());
            let fresh = self.read.get(&key).is_some_and(|(read, lines)| {
                !lines.is_empty() && now.duration_since(*read) < LOG_REFRESH
            });
            if *listed > LISTED_CHECKS || fresh || !self.asking.insert(key.clone()) {
                continue;
            }
            let (client, row) = (client.clone(), row.clone());
            self.answers.spawn(async move {
                let answer = tokio::time::timeout(LOG_TIMEOUT, log_tail(&client, &row)).await;
                (key, answer.ok().and_then(Result::ok))
            });
        }
        self.read
            .iter()
            .map(|(key, (_, lines))| (key.clone(), lines.clone()))
            .collect()
    }
}

/// The last lines `row`'s instance wrote, one more than is shown, from the
/// node it's on: the cluster-wide query would wait for every other node.
async fn log_tail(
    client: &BunClient,
    row: &ClusterInstanceStatus,
) -> Result<Vec<String>, RelishError> {
    let instance = &row.instance;
    let read = |client: BunClient| async move {
        client
            .instance_log_tail(
                &instance.app_name,
                &instance.namespace,
                &instance.id,
                LOG_LINES + 1,
            )
            .await
    };
    match read(client.via_node(&row.node)?).await {
        // A standalone node relays nothing and answers for itself. An entry
        // node that doesn't relay the read says 404 too, but its own lines
        // for this instance would be another run's.
        Err(RelishError::ApiError { status: 404, .. }) if client.nodes().await?.is_empty() => {
            read(client.clone()).await
        }
        answer => answer,
    }
}
