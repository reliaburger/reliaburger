//! `relish move`: move one replica of an app to another node, cold, and
//! follow or cancel the move (#657).

use crate::moves::{MoveCommand, MoveId, MoveMode, MovePhase, MoveRecord};

use super::RelishError;
use super::client::BunClient;
use super::output::OutputFormat;

/// `relish move NAMESPACE/APP --to NODE [--replica N]`: ask the council to
/// move the replica. Prints the move as committed.
pub async fn move_request(
    target: &str,
    to: &str,
    replica: Option<u32>,
    mode: MoveMode,
    output: OutputFormat,
) -> Result<(), RelishError> {
    let (namespace, app) = match target.split_once('/') {
        Some((namespace, app)) => (namespace.to_string(), app.to_string()),
        None => ("default".to_string(), target.to_string()),
    };
    let command = MoveCommand {
        app,
        namespace,
        replica,
        to: to.to_string(),
        mode,
    };
    let record = BunClient::default_local().move_request(&command).await?;
    super::output::print_output(&Shown::now(record), output)
}

/// `relish move status [ID]`: one move, or every move the cluster keeps,
/// newest first.
pub async fn move_status(id: Option<&str>, output: OutputFormat) -> Result<(), RelishError> {
    let listing = BunClient::default_local().moves().await?;
    match id {
        Some(id) => {
            let id = parse_id(id)?;
            let record = listing
                .moves
                .into_iter()
                .find(|record| record.id == id)
                .ok_or_else(|| RelishError::InvalidArgument {
                    argument: "ID".into(),
                    reason: format!("the cluster keeps no move {id}"),
                })?;
            super::output::print_output(&Shown::now(record), output)
        }
        None => super::output::print_output(&Listed(listing), output),
    }
}

/// `relish move cancel ID`: stop a move before activation.
pub async fn move_cancel(id: &str, output: OutputFormat) -> Result<(), RelishError> {
    let id = parse_id(id)?;
    BunClient::default_local().move_cancel(id).await?;
    super::output::print_output(
        &serde_json::json!({ "id": id, "status": "cancelled" }),
        output,
    )
}

fn parse_id(id: &str) -> Result<MoveId, RelishError> {
    id.parse().map_err(|reason| RelishError::InvalidArgument {
        argument: "ID".into(),
        reason,
    })
}

/// `relish move resolve ID`: release a move's hold on its replica after
/// activation, so ordinary scheduling takes it.
pub async fn move_resolve(id: &str, output: OutputFormat) -> Result<(), RelishError> {
    let id = parse_id(id)?;
    BunClient::default_local().move_resolve(id).await?;
    super::output::print_output(
        &serde_json::json!({ "id": id, "status": "released" }),
        output,
    )
}

/// One move, as `relish move` and `relish move status ID` print it, at a
/// moment (milliseconds since the Unix epoch) that says how long ago its
/// transfer last grew. The JSON is the record alone.
#[derive(Debug, serde::Serialize)]
#[serde(transparent)]
pub struct Shown(pub MoveRecord, #[serde(skip)] pub u64);

impl Shown {
    /// `record`, shown now.
    pub fn now(record: MoveRecord) -> Self {
        let now_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or_default();
        Shown(record, now_unix_ms)
    }
}

impl std::fmt::Display for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let record = &self.0;
        writeln!(
            f,
            "{} {}: {} -> {}, {}",
            record.id,
            record.replica,
            from_label(record),
            record.target,
            outcome(record)
        )?;
        if let Some(restore) = &record.restore {
            writeln!(f, "  restore from: {}", restore.from)?;
            writeln!(f, "  old home:     {}", record.source)?;
            if let Some(off) = &restore.home_off {
                writeln!(
                    f,
                    "  stated off:   {off} ({})",
                    crate::moves::restore::node_is_off_flag()
                )?;
            }
            for archive in &restore.archives {
                writeln!(f, "  archive:      {} {}", archive.volume, archive.manifest)?;
            }
            if let Some(failure) = &restore.failure {
                writeln!(f, "  failure:      {failure}")?;
            }
        }
        writeln!(f, "  phase:        {}", record.phase)?;
        writeln!(f, "  epoch:        {}", record.epoch)?;
        writeln!(f, "  requested by: {}", record.requested_by)?;
        if let Some(reason) = &record.reason {
            writeln!(f, "  why:          {reason}")?;
        }
        if let Some(transfer) = transfer_line(record, self.1) {
            writeln!(f, "  transfer:     {transfer}")?;
        }
        if let Some(unresolved) = unresolved(record, self.1) {
            writeln!(f, "  unresolved:   {unresolved}")?;
        }
        Ok(())
    }
}

/// Every move, as `relish move status` prints them.
#[derive(Debug, serde::Serialize)]
#[serde(transparent)]
pub struct Listed(pub crate::moves::MoveListing);

impl std::fmt::Display for Listed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&render_moves(&self.0.moves))
    }
}

/// Where a move's data comes from, for a listing: its source, or for a
/// restore the archive (#2115).
fn from_label(record: &MoveRecord) -> String {
    if record.mode == MoveMode::Restore {
        "archive".to_string()
    } else {
        record.source.to_string()
    }
}

/// The outcome in words, which `relish move status` leads with.
pub fn outcome(record: &MoveRecord) -> &'static str {
    // The mode says it's a restore. Its source is left out of the answer
    // to a scoped token, and with it whether the app was stopped.
    if record.mode == MoveMode::Restore {
        let app_stopped = record
            .restore
            .as_ref()
            .is_some_and(|restore| restore.app_stopped);
        return match record.phase {
            MovePhase::Completed if app_stopped => {
                "restored; the app stays stopped on its new home: apply it again (`relish apply`) to start it"
            }
            MovePhase::Completed => "restored",
            MovePhase::Cancelled => "cancelled; the app's volumes are as they were",
            MovePhase::RecoveryRequired => "needs recovery",
            MovePhase::Released => "released; ordinary scheduling places the replica",
            phase if phase.activated() => "the restored copy is the app's; finishing",
            _ => "in progress; nothing has changed yet",
        };
    }
    match record.phase {
        MovePhase::Completed => "moved",
        MovePhase::Cancelled => "cancelled; it stays on its source",
        MovePhase::RecoveryRequired => "needs recovery",
        MovePhase::Released => "released; ordinary scheduling places the replica",
        phase if phase.activated() => "activated on the target; finishing",
        _ => "in progress; the source still owns it",
    }
}

/// How far a move's volumes have got and when that last grew, at
/// `now_unix_ms`, while they're carried (#3178): `the source is hashing
/// the volumes: 5.0 GiB and 340 entries read; last grew 20s ago`.
pub fn transfer_line(record: &MoveRecord, now_unix_ms: u64) -> Option<String> {
    let transfer = record
        .transfer
        .as_ref()
        .filter(|_| record.phase == MovePhase::SourceFenced)?;
    let ago = super::apply_wait::human_duration(std::time::Duration::from_millis(
        now_unix_ms.saturating_sub(transfer.grew_at_unix_ms),
    ));
    Some(format!("{}; last grew {ago} ago", transfer.describe()))
}

/// What's still open about a move at `now_unix_ms`, if anything.
pub fn unresolved(record: &MoveRecord, now_unix_ms: u64) -> Option<String> {
    use MovePhase::*;
    if record.mode == MoveMode::Restore {
        match record.phase {
            Prepared => {
                return Some(format!(
                    "waiting for {} to fence the replica (a dead home is skipped)",
                    record.source
                ));
            }
            // The leader's count, noted on the record (#2114).
            StateReady => {
                return Some(
                    match record
                        .restore
                        .as_ref()
                        .and_then(|restore| restore.writer_lease_until_unix_ms)
                        .filter(|until| *until > now_unix_ms)
                    {
                        Some(until) => format!(
                            "waiting {} for {home}'s writer lease to run out: {home} was stated \
                             off, and a node that's only cut off runs the app until its lease \
                             does",
                            super::apply_wait::human_duration(std::time::Duration::from_millis(
                                until - now_unix_ms
                            )),
                            home = record.source
                        ),
                        None => "waiting for activation".to_string(),
                    },
                );
            }
            SourceFenced => {
                return Some(format!(
                    "waiting for {} to unpack the archives",
                    record.target
                ));
            }
            _ => {}
        }
    }
    Some(match record.phase {
        Requested => format!("waiting for {} to get ready", record.target),
        Prepared => format!(
            "waiting for {} to stop and fence the replica",
            record.source
        ),
        SourceFenced if record.carries_volumes => format!(
            "waiting for {} to copy the volumes from {}",
            record.target, record.source
        ),
        SourceFenced | StateReady => "waiting for activation".to_string(),
        ActivationAuthorised => format!("waiting for {} to start the replica", record.target),
        Active | SourceIndependent => {
            format!(
                "waiting for the replica to turn healthy on {}",
                record.target
            )
        }
        RecoveryRequired => format!(
            "{} keeps {} and keeps trying it, and no other node gets it; \
             `relish move resolve {}` releases it to ordinary scheduling",
            record.target, record.replica, record.id
        ),
        Completed | Cancelled | Released => return None,
    })
}

/// The table `relish move status` prints.
pub fn render_moves(moves: &[MoveRecord]) -> String {
    if moves.is_empty() {
        return "no moves\n".to_string();
    }
    let mut out =
        String::from("ID    REPLICA                        FROM -> TO            PHASE\n");
    for record in moves {
        out.push_str(&format!(
            "{:<5} {:<30} {:<21} {}\n",
            record.id.to_string(),
            record.replica.to_string(),
            format!("{} -> {}", from_label(record), record.target),
            record.phase
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meat::NodeId;
    use crate::meat::types::AppId;
    use crate::moves::{MoveCause, MoveId, Replica, Transfer, TransferStage};

    fn fenced(transfer: Option<Transfer>) -> MoveRecord {
        MoveRecord {
            id: MoveId(4),
            replica: Replica {
                app: AppId::new("db", "default"),
                ordinal: 0,
            },
            source: NodeId("node-1".into()),
            target: NodeId("node-3".into()),
            mode: MoveMode::Cold,
            epoch: 3,
            spec_fingerprint: "v1".into(),
            phase: MovePhase::SourceFenced,
            carries_volumes: true,
            volumes: vec!["/data".into()],
            sized_volumes: false,
            requested_by: "alice".into(),
            cause: MoveCause::Operator,
            requested_at_unix_ms: 1_000,
            changed_at_unix_ms: 1_000,
            imported_bytes: 0,
            imported_entries: 0,
            transfer,
            restore: None,
            failover: None,
            reason: None,
            stopped_in: None,
        }
    }

    /// #3178: while the source hashes, the status says so, with its counts
    /// and when they last grew, instead of "waiting for activation" for
    /// hours.
    #[test]
    fn a_move_whose_source_hashes_shows_how_far_it_is() {
        let hashing = Transfer {
            stage: TransferStage::Hashing,
            bytes: 5 << 30,
            entries: 340,
            attempt: 1,
            started_at_unix_ms: 1,
            hashing_started_at_unix_ms: None,
            grew_at_unix_ms: 100_000,
        };
        assert_eq!(
            Shown(fenced(Some(hashing)), 120_000).to_string(),
            "m4 default/db-0: node-1 -> node-3, in progress; the source still owns it\n\
             \x20 phase:        source-fenced\n\
             \x20 epoch:        3\n\
             \x20 requested by: alice\n\
             \x20 transfer:     the source is hashing the volumes: 5.0 GiB and 340 entries \
             read; last grew 20s ago\n\
             \x20 unresolved:   waiting for node-3 to copy the volumes from node-1\n"
        );
    }

    /// The copy and the gap between the two read the same way.
    #[test]
    fn the_copy_and_the_end_of_the_hash_show_too() {
        let line = |stage, bytes, entries| {
            let record = fenced(Some(Transfer {
                stage,
                bytes,
                entries,
                attempt: 1,
                started_at_unix_ms: 1,
                hashing_started_at_unix_ms: None,
                grew_at_unix_ms: 100_000,
            }));
            transfer_line(&record, 400_000).unwrap()
        };
        assert_eq!(
            line(TransferStage::Hashed, 5 << 30, 1),
            "the source has hashed the volumes (5.0 GiB in 1 entry); the copy hasn't started; \
             last grew 5m ago"
        );
        assert_eq!(
            line(TransferStage::Copying, 1 << 30, 12),
            "the target is copying the volumes: 1.0 GiB and 12 entries written; last grew 5m \
             ago"
        );
    }

    /// #3175: a transfer that started again says so, rather than seeming
    /// to go back.
    #[test]
    fn a_transfer_that_started_again_says_which_attempt() {
        let record = fenced(Some(Transfer {
            stage: TransferStage::Copying,
            bytes: 1 << 20,
            entries: 2,
            attempt: 2,
            started_at_unix_ms: 1,
            hashing_started_at_unix_ms: None,
            grew_at_unix_ms: 100_000,
        }));
        assert_eq!(
            transfer_line(&record, 100_000).unwrap(),
            "the target is copying the volumes (attempt 2, from zero): 1.0 MiB and 2 entries \
             written; last grew 0s ago"
        );
    }

    /// Before the leader has heard of either stage, and once the move has
    /// left source-fenced, there's no transfer line.
    #[test]
    fn no_transfer_line_before_the_transfer_or_after_it() {
        assert_eq!(transfer_line(&fenced(None), 5_000), None);
        let mut done = fenced(Some(Transfer {
            stage: TransferStage::Copying,
            bytes: 1,
            entries: 1,
            attempt: 1,
            started_at_unix_ms: 1,
            hashing_started_at_unix_ms: None,
            grew_at_unix_ms: 1,
        }));
        done.phase = MovePhase::StateReady;
        assert_eq!(transfer_line(&done, 5_000), None);
    }

    /// #2114: a restore that skips its home's fence says, while it waits
    /// for the home's writer lease to run out, how long it has left, and
    /// once that has passed, that it waits for activation.
    #[test]
    fn a_restore_waiting_for_the_homes_writer_lease_says_how_long() {
        let mut record = fenced(None);
        record.mode = MoveMode::Restore;
        record.phase = MovePhase::StateReady;
        record.restore = Some(crate::moves::RestoreSource {
            from: "s3://backups/volumes".into(),
            archives: Vec::new(),
            failure: None,
            home_off: Some("node-1".into()),
            app_stopped: false,
            writer_lease_until_unix_ms: Some(150_000),
        });
        assert_eq!(
            unresolved(&record, 108_000).as_deref(),
            Some(
                "waiting 42s for node-1's writer lease to run out: node-1 was stated off, and a \
                 node that's only cut off runs the app until its lease does"
            )
        );
        assert!(
            Shown(record.clone(), 108_000)
                .to_string()
                .contains("unresolved:   waiting 42s for node-1's writer lease"),
        );
        assert_eq!(
            unresolved(&record, 151_000).as_deref(),
            Some("waiting for activation")
        );
    }

    /// A token scoped to some apps reads its own restore without the
    /// archive's details (`restore` is left out). It's still shown as a
    /// restore, not as a move carrying volumes from the old home.
    #[test]
    fn a_restore_read_without_its_source_still_reads_as_a_restore() {
        let mut record = fenced(None);
        record.mode = MoveMode::Restore;
        record.restore = None;
        assert_eq!(
            Shown(record.clone(), 120_000).to_string(),
            "m4 default/db-0: archive -> node-3, in progress; nothing has changed yet\n\
             \x20 phase:        source-fenced\n\
             \x20 epoch:        3\n\
             \x20 requested by: alice\n\
             \x20 unresolved:   waiting for node-3 to unpack the archives\n"
        );
        assert!(
            render_moves(std::slice::from_ref(&record)).contains("archive -> node-3"),
            "{}",
            render_moves(std::slice::from_ref(&record))
        );
        record.phase = MovePhase::Completed;
        assert_eq!(outcome(&record), "restored");
        record.phase = MovePhase::Cancelled;
        assert_eq!(
            outcome(&record),
            "cancelled; the app's volumes are as they were"
        );
        record.phase = MovePhase::StateReady;
        assert_eq!(
            unresolved(&record, 1).as_deref(),
            Some("waiting for activation")
        );
    }
}
