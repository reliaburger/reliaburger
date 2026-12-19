//! Retiring instances and workloads: killing off the loop, the artifacts
//! an instance leaves behind, and the final shutdown.

use super::*;

/// What fencing an old instance for retirement hands the deploy worker.
pub(super) struct BegunRetirement {
    /// The restart in flight this retirement took the instance back from.
    /// The worker lets its runtime step finish before it signals anything.
    pub(super) restart: Option<restarts::TakenRestart>,
    /// How the instance's launch spec says it stops (#1121).
    pub(super) stop: Option<crate::grill::stop::StopPolicy>,
    /// Its sidecars, each with its own stop policy (#1315), which stop
    /// once it has exited (#1120).
    pub(super) sidecars: Vec<(InstanceId, Option<crate::grill::stop::StopPolicy>)>,
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Retire a workload inline: the same steps a `Retire` command takes, for
    /// tests that drive the agent without running its loop.
    #[cfg(test)]
    pub(super) async fn retire_workload(
        &mut self,
        app_name: &str,
        namespace: &str,
    ) -> Result<(), BunError> {
        self.refuse_while_deploying(app_name, namespace).await?;
        match self.stop_app(app_name, namespace).await {
            Ok(()) | Err(BunError::AppNotFound { .. }) => {}
            Err(error) => return Err(error),
        }
        self.release_retired_workload(app_name, namespace).await
    }

    /// Forget a workload's ownership once its stop has confirmed every exit.
    pub(super) async fn release_retired_workload(
        &mut self,
        app_name: &str,
        namespace: &str,
    ) -> Result<(), BunError> {
        let instances: Vec<_> = self
            .supervisor
            .list_instances()
            .into_iter()
            .filter(|instance| instance.app_name == app_name && instance.namespace == namespace)
            .map(|instance| instance.id.clone())
            .collect();
        for id in instances {
            // LOOP-INLINE: in-memory lock, no I/O
            self.supervisor.retire_instance(&id).await;
            self.forget_runtime_metadata(&id);
        }
        self.deployed_specs
            .remove(&(app_name.to_string(), namespace.to_string()));
        self.forget_outdated_instances(app_name, namespace);
        Ok(())
    }

    /// Managed storage retirement only ever touches an owned test namespace.
    pub(super) fn require_test_namespace(app_name: &str, namespace: &str) -> Result<(), BunError> {
        if crate::testkit::lease::valid_test_namespace(namespace) {
            return Ok(());
        }
        Err(BunError::RetirementState {
            instance_id: InstanceId(format!("{namespace}/{app_name}")),
            reason: "managed storage retirement requires an owned test namespace".into(),
        })
    }

    /// Remove a retired lease's disposable managed storage.
    /// The removal runs in a task ([`off_loop_work`]); `StillRunning` means ask
    /// again.
    pub(super) async fn retire_test_storage(
        &mut self,
        app_name: &str,
        namespace: &str,
    ) -> Result<(), BunError> {
        let manager = crate::grill::volume::VolumeManager::new(self.volumes_dir.clone());
        let key = off_loop_work::WorkKey::RetireTestStorage {
            namespace: namespace.to_string(),
            app: app_name.to_string(),
        };
        let (namespace, app) = (namespace.to_string(), app_name.to_string());
        let removal = async move {
            tokio::task::spawn_blocking(move || manager.retire_test_storage(&namespace, &app))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())
        };
        self.finish_off_loop_work(key, None, removal)
            .await?
            .map_err(|reason| BunError::DeployFailed {
                app_name: app_name.into(),
                reason,
            })
    }

    /// Remove predecessor execution/policy evidence before an automatic restart.
    /// Runtime retirement must already be confirmed. The same logical workload
    /// keeps its identity bundle and mount; final retirement removes those too.
    pub(super) async fn retire_restart_artifacts(
        &mut self,
        instance_id: &InstanceId,
    ) -> Result<(), BunError> {
        let remote = self.confirm_producer_release(instance_id).await?;
        self.clear_egress(instance_id).await?;
        self.release_network_reference(instance_id, remote.as_ref())
            .await?;
        if let Some(directory) = self.records_dir.clone() {
            self.remove_restart_record(instance_id, directory).await?;
        }
        self.forget_retired_egress_owner(instance_id).await?;
        // Validate the mount source before a new runtime can consume it. The
        // preparation is idempotent and preserves this workload's credentials.
        self.prepare_instance_identity(instance_id).await
    }

    /// Remove a restarted instance's previous adoption record from a task
    /// ([`off_loop_work`]), waiting for it only until the turn's deadline
    /// (#1853). `StillRunning` means ask again: the next pass of the restart
    /// collects the same removal. A write of the record still in flight goes
    /// first, so it can't land after the removal.
    async fn remove_restart_record(
        &mut self,
        instance_id: &InstanceId,
        directory: PathBuf,
    ) -> Result<(), BunError> {
        if self.record_write_in_flight(instance_id) {
            return Err(BunError::StillRunning {
                work: off_loop_work::WorkKey::PersistRecord(instance_id.clone()).to_string(),
            });
        }
        self.forget_landed_record_write(instance_id);
        let key = off_loop_work::WorkKey::RemoveRestartRecord(instance_id.clone());
        let incarnation = self.incarnation_of(instance_id);
        #[cfg(test)]
        let delay = (!self.off_loop_work.started(&key, incarnation))
            .then(|| self.loop_stalls.reach(LoopStall::RecordWrite))
            .flatten();
        let id = instance_id.0.clone();
        let removal = async move {
            #[cfg(test)]
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            tokio::task::spawn_blocking(move || {
                crate::grill::records::remove_record(&directory, &id)
            })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
        };
        self.finish_off_loop_work(key, incarnation, removal)
            .await?
            .map_err(|reason| BunError::RetirementState {
                instance_id: instance_id.clone(),
                reason,
            })
    }

    pub(super) async fn retire_initialisers(
        &mut self,
        parent: &InstanceId,
    ) -> Result<(), BunError> {
        let children = self.initialisers.get(parent).cloned().unwrap_or_default();
        // An initialiser has normally exited long before its parent retires,
        // so confirming that is quick. One the runtime can't confirm within
        // the turn fails the retirement, which retries; the kill is
        // idempotent.
        let deadline = self.turn_deadline();
        for child in children {
            tokio::time::timeout_at(
                deadline,
                kill_runtime_instance(
                    self.supervisor.grill(),
                    &child,
                    self.stop_confirmation_timeout,
                ),
            )
            .await
            .map_err(|_| BunError::StopUnconfirmed {
                instance_id: child.clone(),
                reason: "initialiser exit was not confirmed within the turn",
            })??;
            if let Some(remaining) = self.initialisers.get_mut(parent) {
                remaining.remove(&child);
            }
        }
        self.initialisers.remove(parent);
        Ok(())
    }

    /// Retire durable artifacts before allowing the caller to forget an owner.
    ///
    /// The identity directory and adoption record go last, from a task
    /// ([`off_loop_work`]): `Err(BunError::StillRunning)` means that removal
    /// hasn't finished within the turn, and asking again picks it up where
    /// it is without repeating the steps before it.
    pub(super) async fn retire_instance_artifacts(
        &mut self,
        instance_id: &InstanceId,
    ) -> Result<(), BunError> {
        // A write that lands after the removal would leave a record or an
        // identity for an instance that no longer exists (#1853).
        if self.record_write_in_flight(instance_id) || self.identity_store_in_flight(instance_id) {
            return Err(BunError::StillRunning {
                work: format!("writing {instance_id}'s adoption record or identity"),
            });
        }
        self.forget_landed_record_write(instance_id);
        let key = off_loop_work::WorkKey::RetireArtifacts(instance_id.clone());
        let incarnation = self.incarnation_of(instance_id);
        if !self.off_loop_work.started(&key, incarnation) {
            self.retire_instance_artifacts_up_to_disk(instance_id)
                .await?;
        }
        let identity_dir = self.instance_identity_dir(instance_id);
        // The instance's own copies of its inline config files (#701).
        let config_dir = self.supervisor.get_instance(instance_id).map(|instance| {
            crate::grill::oci::inline_config_dir(
                &self.volumes_dir,
                &instance.namespace,
                &instance.app_name,
                &instance_id.0,
            )
        });
        let records_dir = self.records_dir.clone();
        let id = instance_id.0.clone();
        #[cfg(test)]
        let stalls = Arc::clone(&self.loop_stalls);
        let cleanup = async move {
            #[cfg(test)]
            stalls.hold(LoopStall::ArtifactCleanup).await;
            tokio::task::spawn_blocking(move || {
                crate::sesame::identity::cleanup_identity_dir(&identity_dir)?;
                if let Some(directory) = config_dir {
                    match std::fs::remove_dir_all(&directory) {
                        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                            return Err(error);
                        }
                        _ => {}
                    }
                }
                if let Some(directory) = records_dir {
                    crate::grill::records::remove_record(&directory, &id)?;
                }
                Ok::<(), std::io::Error>(())
            })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
        };
        self.finish_off_loop_work(key, incarnation, cleanup)
            .await?
            .map_err(|reason| BunError::RetirementState {
                instance_id: instance_id.clone(),
                reason,
            })?;
        self.forget_retired_egress_owner(instance_id).await?;
        self.launch_executions.remove(instance_id);
        self.reported_executions.remove(instance_id);
        if let Some(instance) = self.supervisor.get_instance_mut(instance_id) {
            instance.identity = None;
            instance.identity_mount = None;
        }
        Ok(())
    }

    /// Retirement up to the disk cleanup: initialisers, routing, producer
    /// release, egress and the network reference.
    pub(super) async fn retire_instance_artifacts_up_to_disk(
        &mut self,
        instance_id: &InstanceId,
    ) -> Result<(), BunError> {
        self.retire_initialisers(instance_id).await?;
        self.retire_sidecars(instance_id).await?;
        self.require_network_released(instance_id).await?;
        if !self
            .poll_instance_withdrawal(instance_id, std::time::Duration::ZERO)
            .await?
        {
            return Err(BunError::RetirementState {
                instance_id: instance_id.clone(),
                reason: "captured ingress requests still require confirmed release".into(),
            });
        }
        let remote = self.confirm_producer_release(instance_id).await?;
        self.clear_egress(instance_id).await?;
        self.release_network_reference(instance_id, remote.as_ref())
            .await
    }

    /// Refuse to go on retiring `instance_id` while the runtime still holds
    /// its network for a sidecar (#1315). Its sidecars have been killed by
    /// now, so asking for the instance again normally releases it; if it's
    /// still held, a sidecar the agent doesn't know runs in it, and the
    /// retirement asks again on a later turn, until the runtime's own bound
    /// lets the network go.
    async fn require_network_released(&mut self, instance_id: &InstanceId) -> Result<(), BunError> {
        let grill = self.supervisor.grill();
        // LOOP-INLINE: in-memory lock, no I/O
        if !grill.holds_network_for_sidecars(instance_id).await {
            return Ok(());
        }
        let deadline = self.turn_deadline();
        let confirmation = self.stop_confirmation_timeout;
        tokio::time::timeout_at(
            deadline,
            sidecars::kill_unless_forgotten(grill, instance_id, confirmation),
        )
        .await
        .map_err(|_| BunError::StopUnconfirmed {
            instance_id: instance_id.clone(),
            reason: "the instance's network release was not confirmed within the turn",
        })??;
        // LOOP-INLINE: in-memory lock, no I/O
        if grill.holds_network_for_sidecars(instance_id).await {
            return Err(BunError::StillRunning {
                work: format!("releasing {instance_id}'s network, which a sidecar still holds"),
            });
        }
        Ok(())
    }

    /// Retire an instance's artifacts outside the loop (startup adoption),
    /// where nothing else is waiting, so a slow disk is simply waited out.
    /// Nothing adopts the instance afterwards, so its runtime metadata goes
    /// too.
    pub(super) async fn retire_instance_artifacts_fully(
        &mut self,
        instance_id: &InstanceId,
    ) -> Result<(), BunError> {
        loop {
            match self.retire_instance_artifacts(instance_id).await {
                Err(BunError::StillRunning { .. }) => continue,
                Ok(()) => {
                    self.forget_runtime_metadata(instance_id);
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Ask the runtime to forget an instance whose retirement is proven and
    /// that nothing owns any more: its ownership journal, its route and their
    /// lock files (#738). Without this, every app instance ever deleted,
    /// scaled away or replaced left them behind.
    ///
    /// Call it only once the supervisor has let the instance go, or startup
    /// has decided not to adopt it. A stopped replica that `relish stop`
    /// keeps owned must keep its metadata, since a later apply rolls over it.
    ///
    /// Its init containers go too (#850), each by the generation it
    /// launched: an immediate redeploy can reuse an initialiser's identity,
    /// and its own init container's exit code must survive a forget that
    /// lands late. One a live or pending parent has registered again is
    /// left alone.
    ///
    /// The deletion runs in a task, so no turn waits on its fsyncs. The
    /// runtime refuses, and keeps everything, while the identity may still
    /// own a process or an address, including when a successor generation
    /// of the same identity has started since. What a refusal or a crash
    /// leaves is retired and forgotten again by the next start's adoption.
    pub(super) fn forget_runtime_metadata(&mut self, instance_id: &InstanceId) {
        let initialisers: Vec<_> = self
            .initialiser_generations
            .remove(instance_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|(initialiser, _)| {
                !self
                    .initialisers
                    .values()
                    .any(|children| children.contains(initialiser))
            })
            .collect();
        let grill = self.supervisor.grill().clone();
        let id = instance_id.clone();
        tokio::spawn(async move {
            if let Err(error) = grill.forget_retired(&id).await {
                crate::diag!("bun: {id}: runtime metadata kept: {error}");
            }
            for (initialiser, generation) in initialisers {
                if let Err(error) = grill
                    .forget_retired_generation(&initialiser, &generation)
                    .await
                {
                    crate::diag!("bun: {initialiser}: runtime metadata kept: {error}");
                }
            }
        });
    }

    /// Force-kill `id` and confirm its exit from a task, as `key`'s work
    /// (#351, stage 3). A restart in flight gives the instance up first, and
    /// the task lets its runtime step finish before it signals anything.
    /// Ownership stays put until the kill is confirmed: the outer `Err` is
    /// `StillRunning` while it isn't yet, and the inner one says why the
    /// runtime didn't confirm it.
    #[cfg_attr(
        not(any(test, all(feature = "ebpf", target_os = "linux"))),
        allow(dead_code)
    )]
    pub(super) async fn kill_off_the_loop(
        &mut self,
        key: off_loop_work::WorkKey,
        id: &InstanceId,
    ) -> Result<Result<(), String>, BunError> {
        let incarnation = self.incarnation_of(id);
        let taken = if self.off_loop_work.started(&key, incarnation) {
            None
        } else {
            self.take_back_from_restart(id)
        };
        let grill = self.supervisor.grill().clone();
        let confirmation = self.stop_confirmation_timeout;
        let target = id.clone();
        let kill = async move {
            if let Some(restart) = taken {
                restart
                    .settle(confirmation)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            kill_runtime_instance(&grill, &target, confirmation)
                .await
                .map_err(|error| error.to_string())
        };
        self.finish_off_loop_work(key, incarnation, kill).await
    }

    /// Kill `id` off the loop and wait until it's confirmed, the way a
    /// caller that keeps asking would. For tests that drive the agent
    /// without its loop.
    #[cfg(test)]
    pub(super) async fn kill_and_wait_for_exit(&mut self, id: &InstanceId) -> Result<(), BunError> {
        loop {
            match self
                .kill_off_the_loop(off_loop_work::WorkKey::FenceExecution(id.clone()), id)
                .await
            {
                Err(BunError::StillRunning { .. }) => tokio::task::yield_now().await,
                Err(error) => return Err(error),
                Ok(result) => return result.map_err(|reason| BunError::StopIncomplete { reason }),
            }
        }
    }

    /// Withdraw traffic before fencing supervision and permitting an off-loop stop.
    pub(super) async fn begin_instance_retirement(
        &mut self,
        id: &InstanceId,
    ) -> Result<BegunRetirement, BunError> {
        let Some(instance) = self.supervisor.get_instance(id) else {
            return Err(BunError::InstanceNotFound {
                instance_id: id.clone(),
            });
        };
        // The stop policy the instance was launched with, not its app's
        // current one: a deploy retires the old spec's instances (#1121).
        let stop = instance
            .oci_spec
            .as_ref()
            .and_then(|spec| spec.stop.clone());
        self.withdraw_instance_backend(id).await?;
        if let Some(instance) = self.supervisor.get_instance_mut(id) {
            instance.retry_pending = false;
            if instance.state.can_transition_to(ContainerState::Stopping) {
                instance.state = ContainerState::Stopping;
            }
        }
        self.supervisor.health_checker_mut().unregister(id);
        self.sidecars.cancel_relaunches(id);
        Ok(BegunRetirement {
            restart: self.take_back_from_restart(id),
            stop,
            sidecars: self.sidecars.policies_of(id),
        })
    }

    /// Drain, stop and forget one old instance (M7).
    ///
    /// The fast `&mut self` bookkeeping half of retiring one old instance: the
    /// worker has already drained and stopped it off the command loop (M7), so
    /// this only lifts egress, cleans identity, and drops the record and
    /// supervisor entry. Interleaving it with replacement is what gives
    /// `max_surge` and `max_unavailable` their meaning.
    pub(super) async fn finish_retire_bookkeeping(
        &mut self,
        old_id: &InstanceId,
    ) -> Result<(), BunError> {
        // The worker already observed exit. Preserve a stopped cleanup owner,
        // so a filesystem failure cannot make the restart driver revive it.
        self.retain_stopped_instance(old_id);
        self.withdraw_instance_backend(old_id).await?;
        self.retire_instance_artifacts(old_id).await?;
        // LOOP-INLINE: in-memory lock, no I/O
        self.supervisor.retire_instance(old_id).await;
        self.forget_runtime_metadata(old_id);
        self.sync_firewall_ebpf().await;
        self.rebuild_routing_table().await;
        Ok(())
    }

    /// Retain cleanup ownership after observed runtime exit without restarting it.
    pub(super) fn retain_stopped_instance(&mut self, old_id: &InstanceId) {
        if let Some(instance) = self.supervisor.get_instance_mut(old_id) {
            instance.state = ContainerState::Stopped;
            instance.retry_pending = false;
        }
        self.supervisor.health_checker_mut().unregister(old_id);
    }

    /// Gracefully stop all instances, within the shutdown budget.
    pub(super) async fn shutdown_all(&mut self) {
        // One budget for the whole shutdown, so Bun is done before systemd's
        // `TimeoutStopSec` runs out and kills it with its workloads still up.
        let deadline = tokio::time::Instant::now() + self.shutdown_budget;
        // Reverse every owned fault before the process goes away. The
        // node-pressure helper also has PR_SET_PDEATHSIG and startup sweeping
        // for crash recovery, but graceful shutdown should leave no helper or
        // cgroup behind in the first place.
        let faults = self.fault_registry.clear();
        for rule in &faults {
            self.reverse_fault(rule).await;
        }
        // A pressure helper stops in a task; this last turn waits for every
        // one, a start still in flight included, for a few seconds at most.
        let pressure = Arc::clone(&self.node_pressure);
        // LOOP-INLINE: shutdown's last turn; no caller waits for another
        let _ = tokio::time::timeout(SHUTDOWN_PRESSURE_CLEAR, async move {
            pressure.lock().await.clear_all().await;
        })
        .await;
        self.reconcile_network_faults().await;
        self.publish_dns_faults();

        let mut ids: Vec<InstanceId> = self
            .supervisor
            .list_instances()
            .iter()
            .map(|i| i.id.clone())
            .collect();

        ids.extend(
            self.initialisers
                .values()
                .flat_map(|children| children.iter().cloned()),
        );

        // A restart step still creating or starting a container would race
        // the signals below. Take every instance back and let those finish.
        for restart in self.take_back_all_restarts() {
            // LOOP-INLINE: shutdown's last turn; settle carries its own deadline
            if let Err(error) = restart.settle(self.stop_confirmation_timeout).await {
                crate::diag!("bun: shutting down despite a restart in flight: {error}");
            }
        }

        // Sidecars outlive their apps here too (#1120): they get their own
        // round once every app has exited, with a share of the budget kept
        // back for it.
        // Each sidecar stops its own way (#1315).
        let sidecar_stops = self.sidecars.all_stops(self.stop_grace);
        // The apps whose network outlives them for their sidecars (#1315).
        let parents: Vec<InstanceId> = ids
            .iter()
            .filter(|id| !self.sidecars.of(id).is_empty())
            .cloned()
            .collect();
        for id in &ids {
            self.sidecars.cancel_relaunches(id);
        }
        let apps_deadline = if sidecar_stops.is_empty() {
            deadline
        } else {
            let share = SHUTDOWN_SIDECAR_SHARE.min(self.shutdown_budget / 4);
            deadline.checked_sub(share).unwrap_or(deadline)
        };
        // Each app stops as an ordinary stop would (#2118): its pre-stop
        // command, its own signal, then its own grace.
        let app_stops: Vec<(InstanceId, InstanceStop)> = ids
            .into_iter()
            .map(|id| {
                let stop = InstanceStop {
                    sidecars: Vec::new(),
                    ..self.instance_stop(&id, self.stop_grace)
                };
                (id, stop)
            })
            .collect();
        // LOOP-INLINE: shutdown's last turn; nothing is queued behind it
        self.stop_round(&app_stops, apps_deadline).await;
        // LOOP-INLINE: shutdown's last turn; nothing is queued behind it
        self.stop_round(&sidecar_stops, deadline).await;
        // With their sidecars stopped, their apps' networks go too (#1315).
        let grill = self.supervisor.grill();
        let confirmation = self.stop_confirmation_timeout;
        // LOOP-INLINE: shutdown's last turn; bounded by the shutdown deadline
        let released = tokio::time::timeout_at(
            deadline,
            futures_util::future::join_all(parents.iter().map(|id| async move {
                super::sidecars::release_parent_network(grill, id, confirmation).await;
            })),
        )
        .await;
        if released.is_err() {
            crate::diag!("bun: shutdown budget spent; leaving apps' networks to the next Bun");
        }
        // LOOP-INLINE: shutdown's last turn; bounded by the nft timeout
        self.remove_perimeter_if_nothing_runs(&app_stops, &sidecar_stops)
            .await;
    }

    /// Take the perimeter's nftables tables down once every workload has
    /// stopped, so a Bun that's stopped for good doesn't leave its drops
    /// loaded until a reboot (#2479). While anything still runs they stay:
    /// they guard its host ports, and the next Bun takes them over.
    async fn remove_perimeter_if_nothing_runs(
        &self,
        app_stops: &[(InstanceId, InstanceStop)],
        sidecar_stops: &[(InstanceId, InstanceStop)],
    ) {
        if !self.perimeter_config.enabled {
            return;
        }
        let grill = self.supervisor.grill();
        for (id, _) in app_stops.iter().chain(sidecar_stops) {
            // LOOP-INLINE: shutdown's last turn; bounded by the confirmation timeout
            let state = tokio::time::timeout(self.stop_confirmation_timeout, grill.state(id)).await;
            match state {
                Ok(Ok(ContainerState::Stopped))
                | Ok(Err(crate::grill::GrillError::NotFound { .. })) => {}
                _ => return,
            }
        }
        let removal = crate::firewall::rules::removal_ruleset();
        // LOOP-INLINE: shutdown's last turn; `apply_ruleset` bounds nft itself
        match crate::firewall::rules::apply_ruleset(&removal).await {
            Ok(()) => crate::diag!("bun: every workload stopped; perimeter firewall removed"),
            Err(error) => crate::diag!("warning: removing the perimeter firewall failed: {error}"),
        }
    }

    /// Stop every instance in `stops` at once, each its own way, until
    /// `deadline`; then force-kill whatever still runs so nothing is
    /// orphaned. Running them side by side means one app's long grace costs
    /// the others nothing.
    async fn stop_round(
        &self,
        stops: &[(InstanceId, InstanceStop)],
        deadline: tokio::time::Instant,
    ) {
        if stops.is_empty() {
            return;
        }
        let grill = self.supervisor.grill();
        let confirmation_timeout = self.stop_confirmation_timeout;
        let graceful = futures_util::future::join_all(stops.iter().map(|(id, stop)| async move {
            // One that has already gone needs no pre-stop and no signal.
            match tokio::time::timeout(confirmation_timeout, grill.state(id)).await {
                Ok(Ok(ContainerState::Stopped))
                | Ok(Err(crate::grill::GrillError::NotFound { .. })) => return,
                _ => {}
            }
            if let Err(error) = stop_instance_alone(grill, id, stop, confirmation_timeout).await {
                crate::diag!("bun: {id}: shutdown stop not confirmed: {error}");
            }
        }));
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        // LOOP-INLINE: shutdown's last turn; bounded by the shutdown budget
        if tokio::time::timeout(left, graceful).await.is_err() {
            crate::diag!("bun: shutdown budget spent; killing what still runs");
        }
        let kills = futures_util::future::join_all(stops.iter().map(|(id, _)| async move {
            if !matches!(grill.state(id).await, Ok(ContainerState::Stopped)) {
                let _ = grill.kill(id).await;
            }
        }));
        // LOOP-INLINE: shutdown's last turn; bounded by SHUTDOWN_KILL_BOUND
        if tokio::time::timeout(SHUTDOWN_KILL_BOUND, kills)
            .await
            .is_err()
        {
            crate::diag!("bun: shutdown kills not all answered; leaving the rest");
        }
    }
}
