//! Volume leases: reserving an app's volumes for a snapshot or restore, and
//! preparing storage for a launch.

use super::*;

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Reserve an app's volumes for a snapshot operation.
    pub(super) fn reserve_volumes(
        &mut self,
        namespace: &str,
        app: &str,
        operation: crate::bun::volume_maintenance::VolumeOperation,
    ) -> Option<crate::bun::volume_maintenance::VolumeLease> {
        self.volume_maintenance.reserve(namespace, app, operation)
    }

    /// Hand a snapshot operation's volumes back, then answer it. The order
    /// matters: once the caller has the answer it may send its next
    /// snapshot request straight away, and that request must not find this
    /// finished operation still holding the volumes (#340). The work is done
    /// by now, so releasing first can't let anything overlap it.
    pub(super) fn release_then_answer<T>(
        lease: crate::bun::volume_maintenance::VolumeLease,
        response: oneshot::Sender<Result<T, BunError>>,
        result: Result<T, BunError>,
    ) {
        drop(lease);
        let _ = response.send(result);
    }

    /// Test hook: park a snapshot task that has already answered until
    /// the test releases its write lock on `hold`.
    #[cfg(test)]
    pub(super) fn hold_after_answer(hold: Option<&tokio::sync::RwLock<()>>) {
        if let Some(hold) = hold {
            let _parked = hold.blocking_read();
        }
    }

    pub(super) fn volumes_busy(namespace: &str, app: &str) -> BunError {
        crate::grill::snapshot::SnapshotError::Busy {
            namespace: namespace.to_string(),
            app: app.to_string(),
        }
        .into()
    }

    /// The first app in `config` whose volumes a restore or a removal owns,
    /// with that operation.
    pub(super) fn blocked_target(
        &self,
        config: &Config,
    ) -> Option<(
        String,
        String,
        crate::bun::volume_maintenance::VolumeOperation,
    )> {
        config.app.iter().find_map(|(name, spec)| {
            let namespace = spec.namespace.as_deref().unwrap_or("default");
            self.volume_maintenance
                .blocking_start(namespace, name)
                .map(|operation| (namespace.to_string(), name.clone(), operation))
        })
    }

    /// Whether `namespace/app_name` is stopped on this standalone node: it
    /// has instances, and `relish stop` stopped every one (they stay owned
    /// after a stop). A crashed instance or one waiting to restart isn't
    /// stopped. Its volume may then be removed (#2121).
    pub(super) fn app_is_stopped(&self, app_name: &str, namespace: &str) -> bool {
        let mut instances = self
            .supervisor
            .list_instances()
            .into_iter()
            .filter(|instance| instance.app_name == app_name && instance.namespace == namespace)
            .peekable();
        instances.peek().is_some()
            && instances.all(|instance| {
                instance.state == ContainerState::Stopped && !instance.retry_pending
            })
    }

    /// Remove one managed volume of `namespace/app_name` (#2121), off the
    /// loop. Refused while any instance of the app is on this node, running
    /// or waiting to restart, and while a deploy or snapshot operation has
    /// its volumes. From the reservation until the task ends, nothing may
    /// start the app here, so nothing mounts the volume as it goes.
    pub(super) fn remove_volume(
        &mut self,
        namespace: String,
        app_name: String,
        path: String,
        node: String,
        response: oneshot::Sender<
            Result<
                crate::grill::volume::RetiredVolume,
                crate::bun::volume_retirement::VolumeRemovalError,
            >,
        >,
    ) {
        use crate::bun::volume_retirement::VolumeRemovalError;

        let present = self
            .supervisor
            .list_instances()
            .into_iter()
            .any(|instance| {
                instance.app_name == app_name
                    && instance.namespace == namespace
                    && (instance.retry_pending
                        || !matches!(
                            instance.state,
                            ContainerState::Stopped | ContainerState::Failed
                        ))
            });
        if present {
            let _ = response.send(Err(VolumeRemovalError::InstanceRunning {
                namespace,
                app: app_name,
                path,
                node,
            }));
            return;
        }
        let busy = || VolumeRemovalError::Busy {
            namespace: namespace.clone(),
            app: app_name.clone(),
        };
        if self.off_loop_work.provisioning(&namespace, &app_name) {
            let _ = response.send(Err(busy()));
            return;
        }
        // Reserve before dispatching, with no await in between.
        let Some(lease) = self.reserve_volumes(
            &namespace,
            &app_name,
            crate::bun::volume_maintenance::VolumeOperation::Remove,
        ) else {
            let _ = response.send(Err(busy()));
            return;
        };
        let manager = crate::grill::volume::VolumeManager::new(self.volumes_dir.clone());
        tokio::task::spawn_blocking(move || {
            let result = manager
                .retire_managed_volume(&namespace, &app_name, &path)
                .map_err(VolumeRemovalError::from);
            // Hand the volumes back before answering, as a snapshot does
            // (#340).
            drop(lease);
            let _ = response.send(result);
        });
    }

    /// Claim test storage and create managed volumes before launch. The disk
    /// work runs in a task ([`off_loop_work`]); `StillRunning` means ask again,
    /// and a snapshot restore of the app waits until it has finished.
    pub(super) async fn prepare_storage(
        &mut self,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
    ) -> Result<(), BunError> {
        // A deploy accepted before the restore still can't mount the volume
        // while the restore is swapping it.
        if let Some(operation) = self.volume_maintenance.blocking_start(namespace, app_name) {
            return Err(BunError::DeployFailed {
                app_name: app_name.into(),
                reason: format!(
                    "volumes of {namespace}/{app_name} are {}",
                    operation.describe()
                ),
            });
        }
        let manager = crate::grill::volume::VolumeManager::new(self.volumes_dir.clone());
        let key = off_loop_work::WorkKey::ProvisionStorage {
            namespace: namespace.to_string(),
            app: app_name.to_string(),
            volumes: format!("{:?}", spec.volumes),
        };
        let (namespace, app) = (namespace.to_string(), app_name.to_string());
        let spec = spec.clone();
        // A refusal that names a command to run on this node names it.
        let node = self
            .cluster
            .as_ref()
            .map(|cluster| cluster.local_node_id.0.clone());
        // A rehearsal's scratch copy is filled from its archives once its
        // test storage exists, before it first starts (#632). The council
        // only lets a test lease's app carry `restore_from`.
        let seeding = spec
            .restore_from
            .clone()
            .filter(|_| crate::testkit::lease::valid_test_namespace(&namespace))
            .map(|restore_from| {
                let node = self
                    .cluster
                    .as_ref()
                    .map(|cluster| cluster.local_node_id.0.clone())
                    .unwrap_or_default();
                (
                    restore_from,
                    crate::moves::restore::archive_seal(&node),
                    self.volumes_dir.clone(),
                    namespace.clone(),
                    app.clone(),
                )
            });
        let provisioning = async move {
            let provisioned = tokio::task::spawn_blocking(move || {
                crate::grill::volume::validate_managed_volume_layout(&spec.volumes).map_err(
                    |reason| crate::grill::volume::VolumeError::CreateFailed {
                        path: app.clone(),
                        reason,
                    },
                )?;
                if crate::testkit::lease::valid_test_namespace(&namespace) {
                    manager.prepare_test_storage(&namespace, &app, &spec)?;
                } else {
                    for volume in spec.volumes.iter().filter(|volume| volume.source.is_none()) {
                        manager
                            .create_managed_volume(
                                &namespace,
                                &app,
                                &volume.path,
                                volume.size.as_deref(),
                            )
                            .map_err(|error| match &node {
                                Some(node) => error.on_node(node),
                                None => error,
                            })?;
                    }
                }
                Ok::<(), crate::grill::volume::VolumeError>(())
            })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string());
            provisioned?;
            if let Some((restore_from, seal, volumes_dir, namespace, app)) = seeding {
                crate::rehearsal::seed::fill_volumes(
                    volumes_dir,
                    seal,
                    &namespace,
                    &app,
                    &restore_from,
                )
                .await
                .map_err(|failure| failure.to_string())?;
            }
            Ok(())
        };
        self.finish_off_loop_work(key, None, provisioning)
            .await?
            .map_err(|reason| BunError::DeployFailed {
                app_name: app_name.into(),
                reason,
            })
    }
}
