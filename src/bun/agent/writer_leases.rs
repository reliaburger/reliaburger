//! Writer leases (#2114): hand each new expiry, or a revocation, to the
//! workload owner of every running instance of the replica it names.
//!
//! The owner enforces the lease whatever Bun does, so a push that fails
//! costs nothing but time: the owner stops the app when the lease it holds
//! runs out. The calls run off the loop, one task per instance.
//!
//! A lease that ran out with no leader to renew it needs no call: its owner
//! stops the app on its own. Bun logs it and records it on the timeline
//! then, so a cut-off home's journal says why its app stopped (#3352).

use super::*;
use crate::grill::GrillError;
use crate::moves::writer_lease::LeasePush;

impl<G: Grill + Clone + 'static> BunAgent<G> {
    pub(super) async fn push_writer_leases(&self, pushes: Vec<LeasePush>) {
        for push in pushes {
            let replica = match &push {
                LeasePush::Extend { replica, .. } | LeasePush::Revoke { replica } => replica,
                LeasePush::Lapsed { replica, lease } => {
                    self.note_lapsed_lease(replica, lease).await;
                    continue;
                }
            };
            let instances = instances_of(&self.supervisor.list_instances(), replica);
            for instance in instances {
                let grill = self.supervisor.grill().clone();
                let push = push.clone();
                tokio::spawn(async move {
                    let result = match push {
                        LeasePush::Extend { lease, .. } => {
                            grill.renew_writer_lease(&instance, lease).await.map(|_| ())
                        }
                        LeasePush::Revoke { .. } => grill.revoke_writer_lease(&instance).await,
                        LeasePush::Lapsed { .. } => Ok(()),
                    };
                    if let Some(line) = push_outcome(&push, &instance, &result) {
                        crate::diag!("{line}");
                    }
                });
            }
        }
    }

    /// Log and record that `lease` is running out on every instance of `replica`
    /// still running here: no leader renewed it, so its owner stops it now.
    async fn note_lapsed_lease(
        &self,
        replica: &crate::moves::Replica,
        lease: &crate::moves::writer_lease::WriterLease,
    ) {
        let left_seconds = lease
            .expires_ns
            .saturating_sub(crate::onion::lease::boot_clock_ns())
            .div_ceil(1_000_000_000);
        let instances = self.supervisor.list_instances();
        // One that has already exited has nothing left to stop.
        let running = instances
            .iter()
            .copied()
            .filter(|instance| {
                !matches!(
                    instance.state,
                    crate::grill::state::ContainerState::Stopped
                        | crate::grill::state::ContainerState::Failed
                )
            })
            .collect::<Vec<_>>();
        for instance in instances_of(&running, replica) {
            let message = format!(
                "writer lease on {instance} runs out in {left_seconds} s and no leader has \
                 renewed it, so its owner stops it now; it starts again once a leader grants \
                 the lease"
            );
            // #3352: the cut-off home stops its workload before the lease runs out.
            crate::diag!("writer lease: {message}");
            self.record_event(
                crate::bun::events::EventKind::Stop,
                crate::bun::events::EventSeverity::Warning,
                Some(replica.app.name.clone()),
                Some(replica.app.namespace.clone()),
                message,
            )
            .await;
        }
    }
}

/// The line Bun logs for one push's `result` on `instance`, if any.
///
/// [`GrillError::NoLeaseHolder`] logs nothing (#3352): the push reached an
/// instance whose start hasn't reached its owner yet, and takes its lease
/// from the book when it does, or one whose workload has already exited,
/// as a cut-off home's has by the time the link returns and the leader's
/// revoke arrives. Before, each logged `the runtime role has no bound
/// command`.
fn push_outcome(
    push: &LeasePush,
    instance: &InstanceId,
    result: &Result<(), GrillError>,
) -> Option<String> {
    match (push, result) {
        (_, Err(GrillError::NoLeaseHolder { .. })) => None,
        (_, Err(error)) => Some(format!("writer lease: {error}")),
        // #2114: a revoked lease stops the workload on its owner.
        (LeasePush::Revoke { .. }, Ok(())) => Some(format!(
            "writer lease: the leader no longer grants {instance}; its owner stops it now"
        )),
        (LeasePush::Extend { .. } | LeasePush::Lapsed { .. }, Ok(())) => None,
    }
}

/// Every instance the supervisor still holds of `replica`, whatever its
/// state: one the reconciler is already stopping still has an owner, and a
/// failover's revoke must reach it (review of #3263, C), since a stop with
/// its full grace could outlast the moment the standby starts writing. One
/// still starting may already have an owner that needs its extension. An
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
    use super::{instances_of, push_outcome};
    use crate::bun::supervisor::WorkloadSupervisor;
    use crate::grill::mock::MockGrill;
    use crate::grill::state::ContainerState;
    use crate::grill::{GrillError, InstanceId};
    use crate::meat::types::AppId;
    use crate::moves::writer_lease::LeasePush;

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

    /// #3352: a push that finds no command holding the lease, before the
    /// instance's start reached its owner or after its workload exited,
    /// logs nothing. Any other failure, and a revoke that landed, still do.
    #[test]
    fn a_push_to_no_lease_holder_logs_nothing() {
        let instance = InstanceId("default__db-0".into());
        let replica = crate::moves::Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        };
        let extend = LeasePush::Extend {
            replica: replica.clone(),
            lease: crate::moves::writer_lease::WriterLease {
                epoch: 0,
                expires_ns: 1,
                recovery_epoch: 0,
            },
        };
        let revoke = LeasePush::Revoke { replica };
        let no_holder = Err(GrillError::NoLeaseHolder {
            instance: instance.clone(),
        });
        assert_eq!(push_outcome(&extend, &instance, &no_holder), None);
        assert_eq!(push_outcome(&revoke, &instance, &no_holder), None);
        let other = Err(GrillError::WriterLease {
            instance: instance.clone(),
            reason: "the owner refused".into(),
        });
        let line = push_outcome(&extend, &instance, &other).unwrap();
        assert!(line.contains("the owner refused"), "{line}");
        assert_eq!(push_outcome(&extend, &instance, &Ok(())), None);
        let line = push_outcome(&revoke, &instance, &Ok(())).unwrap();
        assert!(line.contains("no longer grants default__db-0"), "{line}");
    }
}
