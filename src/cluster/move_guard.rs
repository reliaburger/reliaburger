//! The node's half of a move (#657), in its placement reconciler.
//!
//! Every placement poll passes through [`MoveGuard::admit`] before the
//! reconciler acts on it. The guard writes the fences the leader's moves
//! ask for, durably, and only then strips from the assignment every
//! replica the node's fence no longer lets it run. The reconciler then
//! does what it always does: a replica missing from its app's ordinals is
//! scaled in, and an app left with none retires. Once a pass has run, the
//! guard tells the leader what it sees ([`MoveGuard::reports`]).

use std::path::PathBuf;

use crate::bun::agent::InstanceStatus;
use crate::cluster::orchestrate::NodeAssignments;
use crate::grill::InstanceIdentity;
use crate::meat::NodeId;
use crate::moves::fence::{self, Binding, MoveFence};
use crate::moves::node::{self, MoveReport, NodeMoves, Observed};
use crate::moves::types::Replica;

/// The node's fence, and where it lives.
#[derive(Debug, Default)]
pub struct MoveGuard {
    /// `None` for an ephemeral test node with no state directory: its fence
    /// lives in memory only.
    path: Option<PathBuf>,
    fence: MoveFence,
    /// The node whose fence problems `relish wtf` hears of, once set.
    node: Option<String>,
    /// Answers in a row that named a council the fence has left.
    stale_answers: u32,
}

impl MoveGuard {
    /// Load the fence from the node's state directory. An unreadable fence
    /// is an error: reading it as empty could start a replica the node gave
    /// up. Blocking I/O.
    pub fn load(state_dir: Option<&std::path::Path>) -> std::io::Result<Self> {
        let path = state_dir.map(fence::path);
        let fence = match &path {
            Some(path) => fence::load(path)?,
            None => MoveFence::default(),
        };
        Ok(Self {
            path,
            fence,
            node: None,
            stale_answers: 0,
        })
    }

    /// Record this guard's fence problems under `node`, for the
    /// diagnostics `relish wtf` reads.
    pub fn reporting_as(mut self, node: &str) -> Self {
        self.node = Some(node.to_string());
        self
    }

    fn record_problem(&self, problem: Option<fence::FenceProblem>) {
        if let Some(node) = &self.node {
            fence::record_problem(node, problem, unix_now());
        }
    }

    /// The fence as it stands.
    pub fn fence(&self) -> &MoveFence {
        &self.fence
    }

    /// Write the fences the assignment's moves ask for, then strip what the
    /// fence no longer lets this node run. An error leaves the assignment
    /// untouched and must stop the pass: the node can't act on a move it
    /// couldn't fence.
    pub async fn admit(&mut self, assignments: &mut NodeAssignments) -> std::io::Result<()> {
        let mut next = self.fence.clone();
        let mut binding = if assignments.move_generation.is_empty() {
            Binding::Same
        } else {
            next.bind(&assignments.move_generation)
        };
        if binding == Binding::Stale {
            self.stale_answers = self.stale_answers.saturating_add(1);
            // An earlier generation of the council the fence follows comes
            // only from a leader whose state lags, however long it lags:
            // following it could start a replica the fence gave up while
            // its target runs it. That stays stale for good.
            if !next.may_follow(&assignments.move_generation) {
                self.record_problem(Some(fence::FenceProblem::StaleCouncil));
                return Err(std::io::Error::other(format!(
                    "the answer names council {}, an earlier state of the council this node's \
                     move fence follows ({}); a leader whose state lags sent it, so the node \
                     waits for a fresh one",
                    assignments.move_generation,
                    next.generation().unwrap_or("-")
                )));
            }
            if self.stale_answers < fence::STALE_REBIND_AFTER {
                self.record_problem(Some(fence::FenceProblem::StaleCouncil));
                return Err(std::io::Error::other(format!(
                    "the answer names council {}, which this node's move fence has already left; \
                     it came from older state, so the node waits for a fresh one ({} of {} in a \
                     row before it follows that council anyway)",
                    assignments.move_generation,
                    self.stale_answers,
                    fence::STALE_REBIND_AFTER
                )));
            }
            // No lagging answer lasts this long: the cluster runs that
            // council now (#694's two recoveries at one epoch, say).
            crate::diag!(
                "moves: {} answers in a row named council {}, which this node's move fence had \
                 left; following it, and dropping the fence's entries",
                self.stale_answers,
                assignments.move_generation
            );
            binding = Binding::Bound {
                dropped: next.rebind(&assignments.move_generation),
            };
        }
        self.stale_answers = 0;
        self.record_problem(None);
        match binding {
            Binding::Stale => {}
            Binding::Bound { dropped } if dropped > 0 => crate::diag!(
                "moves: this node's move fence belongs to another council (it was recovered or \
                 restored, or this data directory came from another cluster); dropping its \
                 {dropped} entries and following council {}",
                assignments.move_generation
            ),
            Binding::Same | Binding::Bound { .. } => {}
        }
        let rebound = binding != Binding::Same;
        let due = node::fences_due(&assignments.moves, &next);
        if rebound || !due.is_empty() {
            for (replica, epoch) in &due {
                next.retire(replica, *epoch);
            }
            if let Some(path) = self.path.clone() {
                let to_save = next.clone();
                tokio::task::spawn_blocking(move || fence::save(&path, &to_save))
                    .await
                    .map_err(std::io::Error::other)??;
            }
            for (replica, epoch) in &due {
                crate::diag!("moves: fenced {replica} at epoch {epoch}; it stops here");
            }
            self.fence = next;
        }
        strip_fenced(assignments, &self.fence);
        Ok(())
    }

    /// What this node tells the leader about its moves, from what its
    /// runtime reports once the pass has acted.
    pub fn reports(
        &self,
        node_name: &str,
        assignments: &NodeAssignments,
        statuses: &[InstanceStatus],
    ) -> Vec<MoveReport> {
        if assignments.moves.is_empty() {
            return Vec::new();
        }
        let observed = observed(statuses, &assignments.moves);
        // Say why a source holds back `Fenced` when its replica's instance
        // failed and the runtime can't confirm it exited: otherwise the move
        // just times out.
        for status in statuses {
            if status.state == "failed"
                && status.exit_code.is_none()
                && assignments
                    .moves
                    .outgoing
                    .iter()
                    .any(|order| order.replica.app.name == status.app_name)
            {
                crate::diag!(
                    "moves: {} failed and its exit isn't confirmed, so it may still run; this \
                     node won't report it stopped until the runtime does",
                    status.id
                );
            }
        }
        let placed = |replica: &Replica| {
            assignments.apps.iter().any(|app| {
                app.name == replica.app.name
                    && app.namespace == replica.app.namespace
                    && app.ordinals.contains(&replica.ordinal)
            })
        };
        node::reports(
            &NodeId(node_name.to_string()),
            &assignments.epochs,
            &assignments.moves,
            &self.fence,
            &observed,
            placed,
            // The target pulls the image when it starts the replica.
            // TODO(#657): pull it while the move is prepared, step 2.
            |_| true,
        )
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Remove from each app's ordinals every replica the fence doesn't let this
/// node run at its granted epoch, and drop apps left with none.
pub fn strip_fenced(assignments: &mut NodeAssignments, fence: &MoveFence) {
    if fence.is_empty() {
        return;
    }
    let grants = assignments.epochs.clone();
    for app in &mut assignments.apps {
        let id = crate::meat::types::AppId::new(&app.name, &app.namespace);
        app.ordinals.retain(|ordinal| {
            let replica = Replica {
                app: id.clone(),
                ordinal: *ordinal,
            };
            let allowed = node::may_run(&grants, fence, &replica);
            if !allowed {
                crate::diag!("moves: {replica} is fenced on this node; not running it");
            }
            allowed
        });
    }
    assignments.apps.retain(|app| !app.ordinals.is_empty());
}

/// The replicas the runtime has an instance of that may still run: every
/// instance but one the runtime says has stopped (#657 review, H1). A
/// stopping instance, a failed one whose exit isn't confirmed and one the
/// runtime can't account for all count, so a source never reports `Fenced`
/// while any copy of its replica might still be alive. An instance of the
/// app whose id doesn't name an ordinal counts against every replica of
/// the app this node is giving up.
fn observed(statuses: &[InstanceStatus], moves: &NodeMoves) -> Vec<Observed> {
    let mut seen = Vec::new();
    for status in statuses {
        if !node::may_still_run(
            &status.state,
            status.exit_code.is_some(),
            status.runtime_unknown,
        ) {
            continue;
        }
        let app = crate::meat::types::AppId::new(&status.app_name, &status.namespace);
        let healthy = status.state == "ready";
        match InstanceIdentity::parse(&status.id).filter(|identity| {
            identity.app == status.app_name && identity.namespace == status.namespace
        }) {
            Some(identity) => seen.push(Observed {
                replica: Replica {
                    app,
                    ordinal: identity.ordinal,
                },
                healthy,
            }),
            None => seen.extend(
                moves
                    .outgoing
                    .iter()
                    .filter(|order| order.replica.app == app)
                    .map(|order| Observed {
                        replica: order.replica.clone(),
                        healthy: false,
                    }),
            ),
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::orchestrate::NodeAssignment;
    use crate::meat::types::AppId;
    use crate::moves::node::{MoveOrder, NodeMoves, ReplicaGrant};
    use crate::moves::{MoveId, MovePhase};

    fn web(ordinal: u32) -> Replica {
        Replica {
            app: AppId::new("web", "default"),
            ordinal,
        }
    }

    fn assigned(ordinals: Vec<u32>, phase: Option<MovePhase>) -> NodeAssignments {
        let spec: crate::config::app::AppSpec =
            toml::from_str("image = \"web:v1\"\nreplicas = 2\n").unwrap();
        NodeAssignments {
            apps: vec![NodeAssignment {
                name: "web".into(),
                namespace: "default".into(),
                ordinals,
                spec,
                held: false,
            }],
            moves: NodeMoves {
                outgoing: phase
                    .map(|phase| MoveOrder {
                        id: MoveId(1),
                        replica: web(1),
                        epoch: 0,
                        phase,
                    })
                    .into_iter()
                    .collect(),
                incoming: vec![],
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_move_that_tells_the_source_to_stop_fences_it_on_disk_first() {
        let root = tempfile::tempdir().unwrap();
        let mut guard = MoveGuard::load(Some(root.path())).unwrap();
        let mut assignments = assigned(vec![0, 1], Some(MovePhase::Prepared));
        guard.admit(&mut assignments).await.unwrap();
        assert_eq!(assignments.apps[0].ordinals, vec![0], "ordinal 1 stops");
        let on_disk = fence::load(&fence::path(root.path())).unwrap();
        assert_eq!(on_disk.retired_at(&web(1)), Some(0));

        // After a restart the fence still holds, whatever the leader says.
        let mut restarted = MoveGuard::load(Some(root.path())).unwrap();
        let mut late = assigned(vec![0, 1], None);
        restarted.admit(&mut late).await.unwrap();
        assert_eq!(late.apps[0].ordinals, vec![0]);
    }

    #[tokio::test]
    async fn a_fence_from_another_council_never_strips_a_replica_for_good() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut first = assigned(vec![0, 1], Some(MovePhase::Prepared));
        first.move_generation = "c1:0".into();
        guard.admit(&mut first).await.unwrap();
        assert_eq!(first.apps[0].ordinals, vec![0]);
        // The council is recovered from a backup taken before the move: its
        // epochs start over, and it places ordinal 1 here at epoch 0.
        let mut restored = assigned(vec![0, 1], None);
        restored.move_generation = "c1:1".into();
        guard.admit(&mut restored).await.unwrap();
        assert_eq!(restored.apps[0].ordinals, vec![0, 1]);
    }

    /// #3099 (R2-2): a poll answered from state older than one the node
    /// has acted on names a council its fence has left. The node doesn't
    /// act on it, and the fence keeps its entries.
    #[tokio::test]
    async fn an_answer_from_a_council_the_fence_left_is_not_acted_on() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut old = assigned(vec![0, 1], None);
        old.move_generation = "c1:0".into();
        guard.admit(&mut old).await.unwrap();
        let mut new = assigned(vec![0, 1], Some(MovePhase::Prepared));
        new.move_generation = "c1:1".into();
        guard.admit(&mut new).await.unwrap();
        assert_eq!(new.apps[0].ordinals, vec![0]);

        let mut lagging = assigned(vec![0, 1], None);
        lagging.move_generation = "c1:0".into();
        assert!(guard.admit(&mut lagging).await.is_err());
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0), "kept");
        assert_eq!(guard.fence().generation(), Some("c1:1"));
    }

    /// #3099 review F1: answers that keep naming a council the fence left
    /// aren't lagging state. Two recoveries landed on one epoch and the
    /// node polled the loser first, say. After `STALE_REBIND_AFTER` in a
    /// row the node follows that council, and `relish wtf` saw the problem
    /// meanwhile. A later recovery binds at once.
    #[tokio::test]
    async fn answers_that_keep_naming_a_council_the_fence_left_are_followed_in_the_end() {
        let node = "stale-then-recovery-node";
        let mut guard = MoveGuard::load(None).unwrap().reporting_as(node);
        let mut winner = assigned(vec![0, 1], None);
        winner.move_generation = "r:1:w:c".into();
        guard.admit(&mut winner).await.unwrap();
        let mut loser = assigned(vec![0, 1], Some(MovePhase::Prepared));
        loser.move_generation = "r:1:l:c".into();
        guard.admit(&mut loser).await.unwrap();
        assert_eq!(guard.fence().retired_at(&web(1)), Some(0));

        for _ in 1..fence::STALE_REBIND_AFTER {
            let mut again = assigned(vec![0, 1], None);
            again.move_generation = "r:1:w:c".into();
            assert!(guard.admit(&mut again).await.is_err());
        }
        assert_eq!(
            fence::problem(node).map(|(problem, _)| problem),
            Some(fence::FenceProblem::StaleCouncil)
        );
        let mut followed = assigned(vec![0, 1], None);
        followed.move_generation = "r:1:w:c".into();
        guard.admit(&mut followed).await.unwrap();
        assert_eq!(
            followed.apps[0].ordinals,
            vec![0, 1],
            "the old fence is gone"
        );
        assert_eq!(guard.fence().generation(), Some("r:1:w:c"));
        assert_eq!(fence::problem(node), None);

        // One stale answer, then the council is recovered again: it binds
        // at once, and the count starts over.
        let mut lagging = assigned(vec![0, 1], None);
        lagging.move_generation = "r:1:l:c".into();
        assert!(guard.admit(&mut lagging).await.is_err());
        let mut recovered = assigned(vec![0, 1], None);
        recovered.move_generation = "r:2:r:c".into();
        guard.admit(&mut recovered).await.unwrap();
        assert_eq!(guard.stale_answers, 0);
        assert_eq!(fence::problem(node), None);
    }

    /// #3099 review round 2: answers from an earlier state of the same
    /// council (a lower recovery epoch, or the council before its first
    /// move) come only from a lagging leader, and stay stale however many
    /// arrive: the node keeps its fence.
    #[tokio::test]
    async fn answers_from_an_earlier_state_of_the_council_stay_stale_for_good() {
        for older in ["root:1:old:c1", "root:2:id:-"] {
            let mut guard = MoveGuard::load(None).unwrap();
            let mut first = assigned(vec![0, 1], None);
            first.move_generation = older.into();
            guard.admit(&mut first).await.unwrap();
            let mut bound = assigned(vec![0, 1], Some(MovePhase::Prepared));
            bound.move_generation = "root:2:id:c1".into();
            guard.admit(&mut bound).await.unwrap();
            for _ in 0..fence::STALE_REBIND_AFTER * 2 {
                let mut lagging = assigned(vec![0, 1], None);
                lagging.move_generation = older.into();
                assert!(guard.admit(&mut lagging).await.is_err(), "{older}");
            }
            assert_eq!(guard.fence().generation(), Some("root:2:id:c1"));
            assert_eq!(guard.fence().retired_at(&web(1)), Some(0), "{older}");
        }
    }

    #[tokio::test]
    async fn a_move_still_preparing_changes_nothing_on_the_source() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut assignments = assigned(vec![0, 1], Some(MovePhase::Requested));
        guard.admit(&mut assignments).await.unwrap();
        assert_eq!(assignments.apps[0].ordinals, vec![0, 1]);
        assert!(guard.fence().is_empty());
    }

    #[tokio::test]
    async fn an_app_left_with_no_replica_here_drops_out_and_retires() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut assignments = assigned(vec![1], Some(MovePhase::Prepared));
        guard.admit(&mut assignments).await.unwrap();
        assert!(assignments.apps.is_empty());
    }

    #[tokio::test]
    async fn a_replica_granted_above_its_fence_runs_again() {
        let mut guard = MoveGuard::load(None).unwrap();
        let mut first = assigned(vec![0, 1], Some(MovePhase::Prepared));
        guard.admit(&mut first).await.unwrap();
        let mut back = assigned(vec![0, 1], None);
        back.epochs = vec![ReplicaGrant {
            replica: web(1),
            epoch: 2,
        }];
        guard.admit(&mut back).await.unwrap();
        assert_eq!(back.apps[0].ordinals, vec![0, 1]);
    }

    fn status(id: &str, state: &str) -> InstanceStatus {
        serde_json::from_value(serde_json::json!({
            "id": id, "app_name": "web", "namespace": "default", "state": state,
            "restart_count": 0, "host_port": null, "pid": null,
        }))
        .unwrap()
    }

    #[test]
    fn every_instance_not_confirmed_stopped_counts_as_running() {
        let none = NodeMoves::default();
        let seen = observed(
            &[
                status("default__web-0", "ready"),
                status("default__web-1", "stopped"),
                status("default__web-g3-2", "starting"),
                status("default__web-3", "stopping"),
                status("default__web-4", "failed"),
                status("default__web-5", "some-new-word"),
            ],
            &none,
        );
        let ordinals: Vec<u32> = seen.iter().map(|o| o.replica.ordinal).collect();
        assert_eq!(ordinals, vec![0, 2, 3, 4, 5]);
        assert!(seen[0].healthy && !seen[1].healthy);
    }

    #[tokio::test]
    async fn a_source_whose_replica_is_still_stopping_doesnt_report_fenced() {
        // The retirement timed out: the instance is still `stopping`, and
        // the pass ends anyway.
        let mut guard = MoveGuard::load(None).unwrap();
        let mut assignments = assigned(vec![0, 1], Some(MovePhase::Prepared));
        guard.admit(&mut assignments).await.unwrap();
        let stopping = [status("default__web-1", "stopping")];
        assert!(guard.reports("a", &assignments, &stopping).is_empty());
        let unknown = [status("default__web-junk", "ready")];
        assert!(
            guard.reports("a", &assignments, &unknown).is_empty(),
            "an instance with no ordinal might be the replica"
        );
        let gone = [status("default__web-1", "stopped")];
        assert_eq!(guard.reports("a", &assignments, &gone).len(), 1);
    }
}
