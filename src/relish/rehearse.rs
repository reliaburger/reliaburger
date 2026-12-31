//! `relish snapshot rehearse` and `relish snapshot rehearsals` (#632).
//!
//! A rehearsal proves an app's archives bring it back. This drives one:
//!
//! 1. Pick the archives from the store, as `relish snapshot restore --from`
//!    does: the newest readable one of each volume, or the ones named.
//! 2. Ask the council to start the rehearsal: it builds the scratch copy,
//!    creates the test lease that owns it and records the rehearsal
//!    running ([`crate::bun`]'s `POST /v1/rehearsals`).
//! 3. Apply the copy under the lease. Its node provisions fresh test
//!    volumes and fills them from the archives before it starts it.
//! 4. Wait for the copy to run (and pass its health check), then run the
//!    `--validate` command inside it.
//! 5. Release the lease, which removes the copy and its volumes and
//!    answers once the cluster has confirmed that, and record the end.
//!
//! Nothing here touches the production app: its volume, its instances and
//! its service name are left alone, and the copy has its own namespace.
//! If this process dies part-way, the lease's expiry removes the copy and
//! the record reads as abandoned.

use std::time::{Duration, Instant};

use super::RelishError;
use super::client::BunClient;
use super::output::OutputFormat;
use crate::rehearsal::{
    Outcome, RehearsalFinish, RehearsalRecord, RehearsalStart, RehearsedArchive, Timings,
    Validation, codes,
};

/// How long a rehearsal waits for its copy to run, by default.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

/// How often it looks.
const POLL: Duration = Duration::from_millis(500);

/// The lease outlives the rehearsal's own deadline by this much, so the
/// check and the cleanup finish under it.
const LEASE_MARGIN: Duration = Duration::from_secs(300);

/// How long the copy may stay unschedulable before the rehearsal gives up.
const UNSCHEDULABLE_GRACE: Duration = Duration::from_secs(20);

/// The most output of a failed check a report quotes, in bytes.
const OUTPUT_TAIL_BYTES: usize = 200;

/// What `relish snapshot rehearse` was asked to do.
#[derive(Debug, Clone)]
pub struct RehearseOptions {
    pub app: String,
    pub namespace: String,
    /// The object store.
    pub from: String,
    /// Manifest or archive keys, one per volume; empty = the newest.
    pub archives: Vec<String>,
    /// The command to run inside the copy; `None` = its health check.
    pub validate: Option<Vec<String>>,
    /// Keep the app's own egress instead of denying it.
    pub allow_egress: bool,
    /// How long to wait for the copy to run.
    pub timeout: Duration,
}

/// Where a copy stands, from one look at the cluster's instances.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Nothing yet, or still being prepared (image pulled, archives
    /// unpacked).
    Preparing,
    /// Past preparation, not yet ready.
    Starting,
    /// Ready, on `node`.
    Ready { node: String },
    /// The archives didn't restore: the reader's `code`, final unless
    /// `retry`.
    RestoreFailed {
        code: String,
        reason: String,
        retry: bool,
    },
    /// The copy failed to start for another reason.
    StartFailed { reason: String },
}

/// Read where the copy `copy` in `namespace` stands from the cluster's
/// instances.
pub fn progress(
    rows: &[crate::bun::agent::ClusterInstanceStatus],
    namespace: &str,
    copy: &str,
) -> Progress {
    let ours: Vec<_> = rows
        .iter()
        .filter(|row| row.instance.namespace == namespace && row.instance.app_name == copy)
        .collect();
    if let Some(row) = ours.iter().find(|row| row.instance.is_ready()) {
        return Progress::Ready {
            node: row.node.clone(),
        };
    }
    for row in &ours {
        let Some(reason) = &row.instance.reason else {
            continue;
        };
        if let Some((code, retry)) = crate::rehearsal::seed::failure_code(reason) {
            return Progress::RestoreFailed {
                code,
                reason: reason.clone(),
                retry,
            };
        }
        if row.instance.state == "failed" {
            return Progress::StartFailed {
                reason: reason.clone(),
            };
        }
    }
    if ours
        .iter()
        .any(|row| !matches!(row.instance.state.as_str(), "pending" | "preparing"))
    {
        Progress::Starting
    } else {
        Progress::Preparing
    }
}

/// The last `OUTPUT_TAIL_BYTES` of `output`, with anything that looks like
/// a credential redacted.
fn output_tail(output: &str) -> String {
    let mut counts = crate::redact::RedactionCounts::default();
    let redacted = crate::redact::redact(output.trim(), &mut counts);
    if redacted.len() <= OUTPUT_TAIL_BYTES {
        return redacted;
    }
    let mut start = redacted.len() - OUTPUT_TAIL_BYTES;
    while !redacted.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", &redacted[start..])
}

fn failed(code: &str, reason: impl Into<String>) -> Outcome {
    Outcome::Failed {
        code: code.to_string(),
        reason: reason.into(),
    }
}

/// What the run found, before the cleanup.
struct Ran {
    outcome: Outcome,
    node: Option<String>,
    timings: Timings,
}

/// Run one rehearsal through `client` and record it; the finished record.
/// A rehearsal that ran and failed is still `Ok`: its record says why.
pub async fn rehearse(
    client: &BunClient,
    options: &RehearseOptions,
) -> Result<RehearsalRecord, RelishError> {
    let store = crate::grill::archive::ArchiveStore::from_url(&options.from)
        .map_err(|e| RelishError::Rehearsal(format!("{}: {e}", e.code())))?;
    let listed = store
        .list(&options.namespace, &options.app)
        .await
        .map_err(|e| RelishError::Rehearsal(format!("{}: {e}", e.code())))?;
    let taken: std::collections::BTreeMap<String, u64> = listed
        .iter()
        .filter_map(|archive| {
            let manifest = archive.manifest.as_ref().ok()?;
            let ms = manifest
                .created_at
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis();
            Some((archive.manifest_key.clone(), u64::try_from(ms).ok()?))
        })
        .collect();
    super::commands::require_a_readable_archive(&listed).map_err(|error| match error {
        RelishError::SnapshotRestore(reason) => RelishError::Rehearsal(reason),
        other => other,
    })?;
    let declared = super::commands::declared_volumes(client, &options.app, &options.namespace)
        .await
        .map_err(|error| match error {
            RelishError::SnapshotRestore(reason) => RelishError::Rehearsal(reason),
            other => other,
        })?;
    let history = if options.archives.is_empty() {
        super::commands::app_history(client, &options.app, &options.namespace).await?
    } else {
        super::commands::AppHistory::default()
    };
    // `choose_archives` speaks for a restore; say it's the rehearsal.
    let chosen = super::commands::choose_archives(listed, &options.archives, &declared, &history)
        .map_err(|error| match error {
        RelishError::SnapshotRestore(reason) => RelishError::Rehearsal(reason),
        other => other,
    })?;
    chosen.report_skipped();
    let archives: Vec<RehearsedArchive> = chosen
        .archives
        .into_iter()
        .map(|choice| RehearsedArchive {
            taken_at_unix_ms: taken.get(&choice.manifest).copied().unwrap_or_default(),
            volume: choice.volume,
            manifest: choice.manifest,
        })
        .collect();
    let source = crate::config::app::RestoreFrom {
        from: options.from.clone(),
        namespace: options.namespace.clone(),
        app: options.app.clone(),
        archives: archives
            .iter()
            .map(
                |archive: &RehearsedArchive| crate::config::app::RestoreFromArchive {
                    volume: archive.volume.clone(),
                    manifest: archive.manifest.clone(),
                },
            )
            .collect(),
    };
    crate::rehearsal::check_restore_from(&source).map_err(|reason| {
        RelishError::InvalidArgument {
            argument: "--from".into(),
            reason,
        }
    })?;
    let start = RehearsalStart {
        id: format!("{:016x}", rand::random::<u64>()),
        app: options.app.clone(),
        namespace: options.namespace.clone(),
        from: options.from.clone(),
        archives,
        validation: match &options.validate {
            Some(command) => crate::rehearsal::command_validation(command),
            None => Validation::Health,
        },
        allow_egress: options.allow_egress,
        ttl_seconds: (options.timeout + LEASE_MARGIN).as_secs().min(3_600),
    };
    let asked = Instant::now();
    let started = client.rehearsal_start(&start).await?;
    let lease_id = started.lease.lease_id.clone();
    let scratch = started.record.scratch_namespace.clone();

    let ran = tokio::select! {
        ran = run_copy(client, options, &started, asked) => ran,
        _ = tokio::signal::ctrl_c() => Ran {
            outcome: failed(codes::CANCELLED, "interrupted before it finished"),
            node: None,
            timings: Timings::default(),
        },
    };

    let cleanup_started = Instant::now();
    let cleanup_note = match client.release_test_lease(&lease_id).await {
        Ok(()) => None,
        Err(error) => Some(format!(
            "releasing lease {lease_id} ({scratch}) failed: {error}; its expiry removes the copy"
        )),
    };
    let mut timings = ran.timings;
    timings.cleanup_ms = Some(elapsed_ms(cleanup_started));
    let finish = RehearsalFinish {
        app: options.app.clone(),
        namespace: options.namespace.clone(),
        node: ran.node,
        outcome: ran.outcome,
        timings,
        cleanup_note,
    };
    client.rehearsal_finish(&started.record.id, &finish).await
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Wait for the copy the council wrote, then run its check. `asked` is
/// when the rehearsal was asked for.
async fn run_copy(
    client: &BunClient,
    options: &RehearseOptions,
    started: &crate::rehearsal::RehearsalStarted,
    asked: Instant,
) -> Ran {
    let mut timings = Timings::default();
    let scratch = &started.record.scratch_namespace;
    let copy = &started.copy_name;
    let deadline = asked + options.timeout;
    let mut restored: Option<Instant> = None;
    let mut unschedulable_since: Option<Instant> = None;
    let mut last_retry: Option<(String, String)> = None;
    let node = loop {
        if Instant::now() >= deadline {
            let outcome = match last_retry {
                Some((code, reason)) => failed(&code, reason),
                None => failed(
                    codes::START_TIMEOUT,
                    format!(
                        "the copy wasn't running{} after {}s",
                        if restored.is_some() {
                            " and healthy"
                        } else {
                            ""
                        },
                        options.timeout.as_secs()
                    ),
                ),
            };
            return Ran {
                outcome,
                node: None,
                timings,
            };
        }
        let rows = client.cluster_status().await.unwrap_or_default();
        match progress(&rows, scratch, copy) {
            Progress::Preparing => {}
            Progress::Starting => {
                if restored.is_none() {
                    restored = Some(Instant::now());
                    timings.restore_ms = Some(elapsed_ms(asked));
                }
            }
            Progress::Ready { node } => {
                let now = Instant::now();
                let restored_at = *restored.get_or_insert(now);
                timings.restore_ms.get_or_insert(elapsed_ms(asked));
                timings.start_ms = Some(
                    u64::try_from(now.duration_since(restored_at).as_millis()).unwrap_or(u64::MAX),
                );
                break node;
            }
            Progress::RestoreFailed {
                code,
                reason,
                retry: false,
            } => {
                return Ran {
                    outcome: failed(&code, reason),
                    node: None,
                    timings,
                };
            }
            Progress::RestoreFailed {
                code,
                reason,
                retry: true,
            } => last_retry = Some((code, reason)),
            Progress::StartFailed { reason } => {
                return Ran {
                    outcome: failed(codes::START_FAILED, reason),
                    node: None,
                    timings,
                };
            }
        }
        if let Some(reason) = unschedulable(client, scratch, copy).await {
            let since = *unschedulable_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= UNSCHEDULABLE_GRACE {
                let hint = if options.allow_egress {
                    String::new()
                } else {
                    "; the copy's egress is denied, which needs a node that enforces egress \
                     allowlists (rootful runc with eBPF): `--allow-egress` runs it with the \
                     app's own"
                        .to_string()
                };
                return Ran {
                    outcome: failed(codes::UNSCHEDULABLE, format!("{reason}{hint}")),
                    node: None,
                    timings,
                };
            }
        } else {
            unschedulable_since = None;
        }
        tokio::time::sleep(POLL).await;
    };

    let checked = Instant::now();
    // The record keeps only the program and a digest; the command itself
    // is this process's own.
    let outcome = match &options.validate {
        None => Outcome::Passed,
        Some(command) => {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_secs(30));
            let on_node = client.via_node(&node).unwrap_or_else(|_| client.clone());
            match on_node
                .exec_with_timeout(copy, scratch, command, Some(remaining))
                .await
            {
                Ok(output) if output.start_failure.is_some() => failed(
                    codes::VALIDATION_ERROR,
                    format!("the check couldn't start: {}", output_tail(&output.output)),
                ),
                Ok(output) if output.exit_code == 0 => Outcome::Passed,
                Ok(output) => failed(
                    codes::VALIDATION_FAILED,
                    format!(
                        "the check exited {}: {}",
                        output.exit_code,
                        output_tail(&output.output)
                    ),
                ),
                Err(error) => failed(
                    codes::VALIDATION_ERROR,
                    format!("the check couldn't run: {error}"),
                ),
            }
        }
    };
    timings.validate_ms = Some(elapsed_ms(checked));
    Ran {
        outcome,
        node: Some(node),
        timings,
    }
}

/// Why the scheduler couldn't place the copy, if it says so.
async fn unschedulable(client: &BunClient, namespace: &str, copy: &str) -> Option<String> {
    let apps = client.desired_apps().await.ok()?;
    apps.into_iter()
        .find(|app| app.namespace == namespace && app.app == copy)
        .and_then(|app| app.unschedulable)
        .map(|short| short.to_string())
}

/// A rehearsal's report, for people and as JSON.
pub struct Report(pub RehearsalRecord);

impl serde::Serialize for Report {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

fn when(ms: u64) -> String {
    super::commands::rfc3339(ms / 1000).unwrap_or_else(|| "-".to_string())
}

fn seconds(ms: Option<u64>) -> String {
    ms.map_or_else(
        || "-".to_string(),
        |ms| format!("{:.1}s", ms as f64 / 1000.0),
    )
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let record = &self.0;
        let outcome = match &record.outcome {
            Outcome::Running => "running".to_string(),
            Outcome::Passed => "passed".to_string(),
            Outcome::Failed { code, reason } => format!("failed ({code}): {reason}"),
        };
        writeln!(
            f,
            "Rehearsal {} of {}/{}: {outcome}",
            record.id, record.namespace, record.app
        )?;
        writeln!(f, "  Started:   {}", when(record.started_at_unix_ms))?;
        if let Some(point) = record.recovery_point_unix_ms() {
            let age = record
                .started_at_unix_ms
                .saturating_sub(point)
                .checked_div(1000)
                .unwrap_or_default();
            writeln!(
                f,
                "  Recovery point: {} ({age}s before the rehearsal; crash-consistent)",
                when(point)
            )?;
        }
        for archive in &record.archives {
            writeln!(f, "  Archive:   {} {}", archive.volume, archive.manifest)?;
        }
        writeln!(f, "  From:      {}", record.from)?;
        if let Some(node) = &record.node {
            writeln!(f, "  Copy:      {} in {}", node, record.scratch_namespace)?;
        } else {
            writeln!(f, "  Copy:      {}", record.scratch_namespace)?;
        }
        let check = match &record.validation {
            Validation::Health => "the copy runs and passes its health check".to_string(),
            Validation::Command { program, sha256 } => {
                format!(
                    "{program} ... (command line sha256:{})",
                    &sha256[..12.min(sha256.len())]
                )
            }
        };
        writeln!(f, "  Check:     {check}")?;
        writeln!(
            f,
            "  Took:      restore {}, start {}, check {}, cleanup {}",
            seconds(record.timings.restore_ms),
            seconds(record.timings.start_ms),
            seconds(record.timings.validate_ms),
            seconds(record.timings.cleanup_ms)
        )?;
        let cleanup = match &record.cleanup {
            crate::rehearsal::Cleanup::Confirmed => "confirmed".to_string(),
            crate::rehearsal::Cleanup::Pending => "pending".to_string(),
            crate::rehearsal::Cleanup::Unconfirmed { reason } => {
                format!("not confirmed: {reason}")
            }
        };
        writeln!(f, "  Cleanup:   {cleanup}")?;
        for untested in &record.untested {
            writeln!(f, "  Untested:  {untested}")?;
        }
        Ok(())
    }
}

/// `relish snapshot rehearse`: run one rehearsal and print its report.
/// Exits non-zero when it failed, so a cron job's run fails with it.
pub async fn snapshot_rehearse(
    options: &RehearseOptions,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let record = rehearse(&BunClient::default_local(), options).await?;
    super::output::print_output(&Report(record.clone()), output)?;
    match record.outcome {
        Outcome::Passed => Ok(()),
        Outcome::Failed { code, .. } => Err(RelishError::Rehearsal(format!(
            "rehearsal {} of {}/{} failed ({code})",
            record.id, record.namespace, record.app
        ))),
        Outcome::Running => Ok(()),
    }
}

/// The listing `relish snapshot rehearsals` prints.
pub struct Listing(pub Vec<RehearsalRecord>);

impl serde::Serialize for Listing {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl std::fmt::Display for Listing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return writeln!(f, "no rehearsals");
        }
        writeln!(
            f,
            "{:<20} {:<24} {:<24} {:<20} {:>8} {:>8} {:>8}  CLEANUP",
            "STARTED (UTC)", "APP", "OUTCOME", "RECOVERY POINT", "RESTORE", "START", "CHECK"
        )?;
        for record in &self.0 {
            let outcome = match &record.outcome {
                Outcome::Running => "running".to_string(),
                Outcome::Passed => "passed".to_string(),
                Outcome::Failed { code, .. } => format!("failed ({code})"),
            };
            let cleanup = match &record.cleanup {
                crate::rehearsal::Cleanup::Confirmed => "confirmed",
                crate::rehearsal::Cleanup::Pending => "pending",
                crate::rehearsal::Cleanup::Unconfirmed { .. } => "unconfirmed",
            };
            writeln!(
                f,
                "{:<20} {:<24} {:<24} {:<20} {:>8} {:>8} {:>8}  {cleanup}",
                when(record.started_at_unix_ms),
                format!("{}/{}", record.namespace, record.app),
                outcome,
                record
                    .recovery_point_unix_ms()
                    .map_or_else(|| "-".to_string(), when),
                seconds(record.timings.restore_ms),
                seconds(record.timings.start_ms),
                seconds(record.timings.validate_ms),
            )?;
        }
        Ok(())
    }
}

/// `relish snapshot rehearsals [APP]`: the rehearsals the cluster keeps,
/// newest first, for one app or all.
pub async fn snapshot_rehearsals(
    app: Option<&str>,
    namespace: &str,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let listing = BunClient::default_local().rehearsals().await?;
    let rehearsals = listing
        .rehearsals
        .into_iter()
        .filter(|record| app.is_none_or(|app| record.app == app && record.namespace == namespace))
        .collect();
    super::output::print_output(&Listing(rehearsals), output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bun::agent::{ClusterInstanceStatus, InstanceStatus};

    fn row(namespace: &str, app: &str, state: &str, reason: Option<&str>) -> ClusterInstanceStatus {
        let mut instance: InstanceStatus = serde_json::from_value(serde_json::json!({
            "id": format!("{app}-0"),
            "app_name": app,
            "namespace": namespace,
            "state": state,
            "restart_count": 0,
        }))
        .unwrap();
        instance.reason = reason.map(str::to_string);
        ClusterInstanceStatus {
            node: "n2".into(),
            instance,
        }
    }

    const SCRATCH: &str = "rbtest-0123456789ab";

    /// #632: the copy's progress reads from its own instances only; the
    /// production app of the same name is never mistaken for it.
    #[test]
    fn the_copy_is_followed_by_its_own_namespace_only() {
        let production = row("default", "db", "ready", None);
        assert_eq!(
            progress(std::slice::from_ref(&production), SCRATCH, "db"),
            Progress::Preparing
        );
        assert_eq!(
            progress(
                &[production.clone(), row(SCRATCH, "db", "preparing", None)],
                SCRATCH,
                "db"
            ),
            Progress::Preparing
        );
        assert_eq!(
            progress(&[row(SCRATCH, "db", "starting", None)], SCRATCH, "db"),
            Progress::Starting
        );
        assert_eq!(
            progress(
                &[production, row(SCRATCH, "db", "ready", None)],
                SCRATCH,
                "db"
            ),
            Progress::Ready { node: "n2".into() }
        );
    }

    /// An archive that won't restore ends the rehearsal with the reader's
    /// code; a store that didn't answer is worth waiting for.
    #[test]
    fn a_restore_failure_on_the_node_reads_back_with_its_code() {
        let wrong_key = row(
            SCRATCH,
            "db",
            "failed",
            Some("deploy failed: rehearsal restore failed (wrong_key): sealed under another key"),
        );
        assert!(matches!(
            progress(&[wrong_key], SCRATCH, "db"),
            Progress::RestoreFailed { code, retry: false, .. } if code == "wrong_key"
        ));
        let store = row(
            SCRATCH,
            "db",
            "pending",
            Some("rehearsal restore failed (object_store): timed out"),
        );
        assert!(matches!(
            progress(&[store], SCRATCH, "db"),
            Progress::RestoreFailed { retry: true, .. }
        ));
        let crashed = row(SCRATCH, "db", "failed", Some("exited 1"));
        assert_eq!(
            progress(&[crashed], SCRATCH, "db"),
            Progress::StartFailed {
                reason: "exited 1".into()
            }
        );
    }

    /// A failed check's output is quoted short, and credentials in it are
    /// redacted.
    #[test]
    fn a_failed_checks_output_is_short_and_redacted() {
        let long = format!("{}\nend", "x".repeat(1000));
        let tail = output_tail(&long);
        assert!(tail.len() <= OUTPUT_TAIL_BYTES + 3, "{}", tail.len());
        assert!(tail.ends_with("end"));
        let secret = output_tail("password=hunter2hunter2");
        assert!(!secret.contains("hunter2hunter2"), "{secret}");
    }
}
