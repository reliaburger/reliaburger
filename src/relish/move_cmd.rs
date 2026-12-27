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
    super::output::print_output(&Shown(record), output)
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
            super::output::print_output(&Shown(record), output)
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

/// One move, as `relish move` and `relish move status ID` print it.
#[derive(Debug, serde::Serialize)]
#[serde(transparent)]
pub struct Shown(pub MoveRecord);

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
        if let Some(unresolved) = unresolved(record) {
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
    if record.is_restore() {
        "archive".to_string()
    } else {
        record.source.to_string()
    }
}

/// The outcome in words, which `relish move status` leads with.
pub fn outcome(record: &MoveRecord) -> &'static str {
    if let Some(restore) = &record.restore {
        return match record.phase {
            MovePhase::Completed if restore.app_stopped => {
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

/// What's still open about a move, if anything.
pub fn unresolved(record: &MoveRecord) -> Option<String> {
    use MovePhase::*;
    if record.is_restore() {
        match record.phase {
            Prepared => {
                return Some(format!(
                    "waiting for {} to fence the replica (a dead home is skipped)",
                    record.source
                ));
            }
            SourceFenced | StateReady => {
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
