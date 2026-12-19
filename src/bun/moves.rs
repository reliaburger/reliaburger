//! The leader's move loop (#657).
//!
//! Every node runs [`run_move_leader`]; only the leader acts. Each round it
//! reads the moves in flight from the council, asks
//! [`crate::moves::plan::next`] for each one's next step from the reports
//! nodes have sent, and writes it. A refused write is a stale plan: the
//! next round plans again from fresh state.
//!
//! The reports live in memory ([`CouncilNode::move_reports`]). A new leader
//! starts with none and learns them within a reconciler pass, since every
//! node sends its reports again on each pass while they hold.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::council::node::CouncilNode;
use crate::council::types::{CouncilResponse, RaftRequest};
use crate::moves::plan;

/// How often the leader looks at its moves.
pub const ROUND_EVERY: Duration = Duration::from_secs(1);

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// The leader's loop. Every node runs it; followers only wait.
pub async fn run_move_leader(council: Arc<CouncilNode>, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval(ROUND_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        leader_round(&council).await;
    }
}

/// One pass of the leader's loop.
pub async fn leader_round(council: &CouncilNode) {
    let live = council
        .read_desired(|desired| {
            desired
                .moves
                .live()
                .map(|record| {
                    let fingerprint = desired
                        .apps
                        .get(&record.replica.app)
                        .map(crate::meat::deploy_types::rollout_fingerprint);
                    let placed_on = desired
                        .scheduling
                        .get(&record.replica.app)
                        .and_then(|placements| {
                            placements
                                .iter()
                                .find(|placement| placement.ordinal == record.replica.ordinal)
                        })
                        .map(|placement| placement.node_id.clone());
                    (record.clone(), fingerprint, placed_on)
                })
                .collect::<Vec<_>>()
        })
        .await;
    // A background loop: a round followers answer late only skips a tick
    // (#1393).
    if live.is_empty() || !council.is_leader().await {
        return;
    }
    let changes: Vec<_> = {
        let mut reports = council.move_reports().lock().await;
        // Reports about moves that have ended can't matter any more.
        reports.retain(|report| live.iter().any(|(record, _, _)| record.id == report.id()));
        live.iter()
            .filter_map(|(record, fingerprint, placed_on)| {
                plan::next(
                    record,
                    plan::Context {
                        reports: &reports,
                        spec_fingerprint: fingerprint.as_deref(),
                        placed_on: placed_on.as_ref(),
                        now_unix_ms: now_unix_ms(),
                    },
                )
            })
            .collect()
    };
    for change in changes {
        let described = describe(&change);
        match council
            .write_within(Duration::from_secs(3), RaftRequest::Move(Box::new(change)))
            .await
        {
            Ok(CouncilResponse::Refused { reason }) => {
                crate::diag!("moves: refused {described}: {reason}");
            }
            Ok(_) => crate::diag!("moves: {described}"),
            Err(error) => {
                crate::diag!("moves: could not write {described}: {error}");
                return;
            }
        }
    }
}

fn describe(change: &crate::moves::MoveChange) -> String {
    use crate::moves::MoveChange;
    match change {
        MoveChange::Request {
            replica, target, ..
        } => format!("move {replica} to {target}"),
        MoveChange::Advance { id, to, .. } => format!("{id} is {to}"),
        MoveChange::Cancel { id, reason, .. } => format!("{id} cancelled: {reason}"),
        MoveChange::RecoveryRequired { id, reason, .. } => {
            format!("{id} needs recovery: {reason}")
        }
    }
}
