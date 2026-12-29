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
                        LeasePush::Revoke { .. } => {
                            crate::diag!(
                                "writer lease: the leader no longer grants {instance}; its owner \
                                 stops it now (#2114)"
                            );
                            grill.revoke_writer_lease(&instance).await
                        }
                        LeasePush::Lapsed { .. } => Ok(()),
                    };
                    if let Err(error) = result {
                        crate::diag!("writer lease: {error}");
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
        for instance in instances_of(&self.supervisor.list_instances(), replica) {
            let message = format!(
                "writer lease on {instance} runs out in {left_seconds} s and no leader has \
                 renewed it, so its owner stops it now; it starts again once a leader grants \
                 the lease"
            );
            crate::diag!("writer lease: {message} (#3352)");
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

/// Every instance the supervisor holds of `replica` whose workload may
/// still run: one the reconciler is already stopping still has an owner,
/// and a failover's revoke must reach it (review of #3263, C), since a stop
/// with its full grace could outlast the moment the standby starts
/// writing. An instance leaves the supervisor only once its exit is
/// confirmed. One `Stopped` or `Failed` has exited, so it holds no lease to
/// push to: its launcher is retired or unbound (#3352).
pub(super) fn instances_of(
    instances: &[&crate::bun::supervisor::WorkloadInstance],
    replica: &crate::moves::Replica,
) -> Vec<InstanceId> {
    instances
        .iter()
        .filter(|instance| {
            !matches!(
                instance.state,
                crate::grill::state::ContainerState::Stopped
                    | crate::grill::state::ContainerState::Failed
            ) && instance.app_name == replica.app.name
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

    /// #3352: an instance whose workload has exited (`Stopped`, as a
    /// cut-off home's is once its lease ran out) holds nothing a push could
    /// reach: its launcher is retired or unbound, so a revoke only logged
    /// "the runtime role has no bound command". It gets no push.
    #[tokio::test]
    async fn an_instance_whose_workload_exited_gets_no_push() {
        let mut supervisor = WorkloadSupervisor::new(
            MockGrill::new(),
            crate::grill::port::PortAllocator::new(30000, 31000),
        );
        let spec: crate::config::app::AppSpec = toml::from_str("image = 'postgres:17'\n").unwrap();
        supervisor
            .deploy_app("db", "default", &spec, std::time::Instant::now())
            .await
            .unwrap();
        let id = supervisor.list_instances()[0].id.clone();
        let replica = crate::moves::Replica {
            app: AppId::new("db", "default"),
            ordinal: 0,
        };
        for (state, reached) in [
            (ContainerState::Stopped, false),
            (ContainerState::Failed, false),
            (ContainerState::Pending, true),
        ] {
            supervisor.get_instance_mut(&id).unwrap().state = state;
            assert_eq!(
                instances_of(&supervisor.list_instances(), &replica).len(),
                usize::from(reached),
                "{state:?}"
            );
        }
    }
}
