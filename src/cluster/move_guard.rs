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
use crate::moves::fence::{self, MoveFence};
use crate::moves::node::{self, MoveReport, Observed};
use crate::moves::types::Replica;

/// The node's fence, and where it lives.
#[derive(Debug, Default)]
pub struct MoveGuard {
    /// `None` for an ephemeral test node with no state directory: its fence
    /// lives in memory only.
    path: Option<PathBuf>,
    fence: MoveFence,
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
        Ok(Self { path, fence })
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
        let due = node::fences_due(&assignments.moves, &self.fence);
        if !due.is_empty() {
            let mut next = self.fence.clone();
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
        let observed = observed(statuses);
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

/// The replicas the runtime has a live instance of: one starting, running
/// or about to, as the reconciler counts them.
fn observed(statuses: &[InstanceStatus]) -> Vec<Observed> {
    statuses
        .iter()
        .filter(|status| {
            matches!(
                status.state.as_str(),
                "pending" | "preparing" | "initialising" | "starting" | "ready" | "not-ready"
            )
        })
        .filter_map(|status| {
            let identity = InstanceIdentity::parse(&status.id)?;
            (identity.app == status.app_name && identity.namespace == status.namespace).then(|| {
                Observed {
                    replica: Replica {
                        app: crate::meat::types::AppId::new(&status.app_name, &status.namespace),
                        ordinal: identity.ordinal,
                    },
                    healthy: status.state == "ready",
                }
            })
        })
        .collect()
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

    #[test]
    fn only_live_instances_of_the_right_app_are_observed() {
        let status = |id: &str, app: &str, state: &str| -> InstanceStatus {
            serde_json::from_value(serde_json::json!({
                "id": id, "app_name": app, "namespace": "default", "state": state,
                "restart_count": 0, "host_port": null, "pid": null,
            }))
            .unwrap()
        };
        let seen = observed(&[
            status("default__web-0", "web", "ready"),
            status("default__web-1", "web", "stopped"),
            status("default__web-g3-2", "web", "starting"),
            status("default__other-4", "web", "ready"),
        ]);
        assert_eq!(
            seen,
            vec![
                Observed {
                    replica: web(0),
                    healthy: true
                },
                Observed {
                    replica: web(2),
                    healthy: false
                },
            ]
        );
    }
}
