//! Writer leases (#2114): hand each new expiry, or a revocation, to the
//! workload owner of every running instance of the replica it names.
//!
//! The owner enforces the lease whatever Bun does, so a push that fails
//! costs nothing but time: the owner stops the app when the lease it holds
//! runs out. The calls run off the loop, one task per instance.

use super::*;
use crate::moves::writer_lease::LeasePush;

impl<G: Grill + Clone + 'static> BunAgent<G> {
    pub(super) fn push_writer_leases(&self, pushes: Vec<LeasePush>) {
        for push in pushes {
            let replica = match &push {
                LeasePush::Extend { replica, .. } | LeasePush::Revoke { replica } => replica,
            };
            let listed = self.supervisor.list_instances();
            let listed: Vec<_> = listed
                .into_iter()
                .filter(|instance| reaches(&push, instance.state))
                .collect();
            let instances = instances_of(&listed, replica);
            for instance in instances {
                let grill = self.supervisor.grill().clone();
                let push = push.clone();
                tokio::spawn(async move {
                    let result = match push {
                        LeasePush::Extend { lease, .. } => {
                            grill.renew_writer_lease(&instance, lease).await.map(|_| ())
                        }
                        LeasePush::Revoke { .. } => {
                            crate::diag!(
                                "writer lease: the leader no longer grants {instance}; its owner \
                                 stops it now (#2114)"
                            );
                            grill.revoke_writer_lease(&instance).await
                        }
                    };
                    if let Err(error) = result {
                        crate::diag!("writer lease: {error}");
                    }
                });
            }
        }
    }
}

/// Whether `push` goes to an instance in `state`. An extension skips one
/// whose workload owner isn't running yet (#3347): its start takes its
/// lease from the book, which applied the extension before this push went
/// out, and if the owner started a moment earlier on an older grant, the
/// next renewal reaches it well inside that grant. A revoke goes to every
/// instance, so none outruns a failover.
pub(super) fn reaches(push: &LeasePush, state: crate::grill::state::ContainerState) -> bool {
    use crate::grill::state::ContainerState;
    match push {
        LeasePush::Revoke { .. } => true,
        LeasePush::Extend { .. } => !matches!(
            state,
            ContainerState::Pending
                | ContainerState::Preparing
                | ContainerState::Initialising
                | ContainerState::Starting
        ),
    }
}

/// Every instance the supervisor still holds of `replica`, whatever its
/// state: one the reconciler is already stopping still has an owner, and a
/// failover's revoke must reach it (review of #3263, C), since a stop with
/// its full grace could outlast the moment the standby starts writing. An
/// instance leaves the supervisor only once its exit is confirmed.
pub(super) fn instances_of(
    instances: &[&crate::bun::supervisor::WorkloadInstance],
    replica: &crate::moves::Replica,
) -> Vec<InstanceId> {
    instances
        .iter()
        .filter(|instance| {
            instance.app_name == replica.app.name
                && instance.namespace == replica.app.namespace
                && crate::grill::InstanceIdentity::parse(&instance.id.0)
                    .is_some_and(|identity| identity.ordinal == replica.ordinal)
        })
        .map(|instance| instance.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::instances_of;
    use crate::bun::supervisor::WorkloadSupervisor;
    use crate::grill::mock::MockGrill;
    use crate::grill::state::ContainerState;
    use crate::meat::types::AppId;

    /// Review of #3263, C: the reconciler has begun stopping the old
    /// home's replica when the leader's "failed over" arrives. The revoke
    /// must still find it, or the stop's grace outlasts the lease's purpose.
    #[tokio::test]
    async fn a_revoke_reaches_an_instance_that_is_already_stopping() {
        let mut supervisor = WorkloadSupervisor::new(
            MockGrill::new(),
            crate::grill::port::PortAllocator::new(30000, 31000),
        );
        let spec: crate::config::app::AppSpec = toml::from_str("image = 'postgres:17'\n").unwrap();
        supervisor
            .deploy_app("db", "default", &spec, std::time::Instant::now())
            .await
            .unwrap();
        supervisor.stop_app("db", "default").await.unwrap();
        let listed = supervisor.list_instances();
        assert!(
            listed
                .iter()
                .all(|instance| instance.state == ContainerState::Stopping),
            "{:?}",
            listed
                .iter()
                .map(|instance| instance.state)
                .collect::<Vec<_>>()
        );
        let replica = crate::moves::Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        };
        assert_eq!(instances_of(&listed, &replica).len(), 1);
        let other = crate::moves::Replica {
            app: AppId::new("db", "default"),
            ordinal: 1,
        };
        assert!(instances_of(&listed, &other).is_empty());
    }

    /// #3347: an extension pushed between an instance's create and its
    /// start found no owner to hand it to ("the runtime role has no bound
    /// command"). That start takes its lease from the book, which already
    /// holds the extension, so an extension skips an instance whose owner
    /// isn't running yet. A revoke still reaches it.
    #[test]
    fn an_extension_skips_an_instance_not_started_yet_and_a_revoke_does_not() {
        use super::reaches;
        use crate::moves::writer_lease::{LeasePush, WriterLease};
        let replica = crate::moves::Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        };
        let extend = LeasePush::Extend {
            replica: replica.clone(),
            lease: WriterLease {
                epoch: 0,
                expires_ns: 1,
                recovery_epoch: 0,
            },
        };
        let revoke = LeasePush::Revoke { replica };
        for state in [
            ContainerState::Pending,
            ContainerState::Preparing,
            ContainerState::Initialising,
            ContainerState::Starting,
        ] {
            assert!(!reaches(&extend, state), "{state:?}");
            assert!(reaches(&revoke, state), "{state:?}");
        }
        for state in [
            ContainerState::HealthWait,
            ContainerState::Running,
            ContainerState::Unhealthy,
            ContainerState::Stopping,
            ContainerState::Stopped,
            ContainerState::Failed,
        ] {
            assert!(reaches(&extend, state), "{state:?}");
            assert!(reaches(&revoke, state), "{state:?}");
        }
    }
}
