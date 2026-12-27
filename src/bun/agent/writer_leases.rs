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
            let instances: Vec<InstanceId> = self
                .supervisor
                .list_instances()
                .into_iter()
                .filter(|instance| {
                    instance.app_name == replica.app.name
                        && instance.namespace == replica.app.namespace
                        && crate::grill::InstanceIdentity::parse(&instance.id.0)
                            .is_some_and(|identity| identity.ordinal == replica.ordinal)
                })
                .map(|instance| instance.id.clone())
                .collect();
            for instance in instances {
                let grill = self.supervisor.grill().clone();
                let push = push.clone();
                tokio::spawn(async move {
                    let result = match push {
                        LeasePush::Extend { expires_ns, .. } => grill
                            .renew_writer_lease(&instance, expires_ns)
                            .await
                            .map(|_| ()),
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
