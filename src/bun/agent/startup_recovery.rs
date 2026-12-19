//! Keep startup cleanup owned while cluster receipt delivery becomes available.

use super::{BunAgent, BunError, Grill, InstanceId};

fn startup_refusal(reason: String) -> BunError {
    BunError::AdoptionState(format!("startup cleanup {reason}"))
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    pub(super) async fn defer_startup_retirement(
        &mut self,
        id: &InstanceId,
    ) -> Result<bool, BunError> {
        if self.consumer_owner().is_none() {
            return Ok(false);
        }
        let launches = self
            .complete_runtime_inventory(super::RUNTIME_INVENTORY_TIMEOUT, startup_refusal)
            .await?;
        let launch = launches
            .into_iter()
            .find(|launch| launch.instance_id == *id)
            .ok_or_else(|| {
                BunError::AdoptionState("startup cleanup lost original runtime".into())
            })?;
        if matches!(
            launch.network_reference,
            Some(crate::grill::runc_intent::NetworkReferenceState::Released(
                _
            ))
        ) || (launch.spec.port_mapping.is_none() && !self.network_references.contains_key(id))
        {
            return Ok(false);
        }
        if self
            .startup_retirements
            .iter()
            .any(|pending| pending.instance_id == *id)
        {
            return Ok(true);
        }
        if let Some(port) = launch.spec.port_mapping {
            self.hold_retiring_port(port.host_port, &launch.spec)
                .await?;
        }
        self.startup_retirements.push_back(launch);
        self.startup_cleanup_pending = true;
        if let Some(readiness) = &self.readiness {
            readiness.register("discovery:startup-cleanup", true).await;
        }
        Ok(true)
    }

    /// Hold the port an instance awaiting startup retirement was published
    /// on, until [`Self::release_retiring_port`], so nothing else takes it
    /// and the perimeter keeps it closed to outsiders while the old process
    /// may still listen (#2537).
    ///
    /// A container's port is reserved in the allocator, so the allocator
    /// can't hand it to another container meanwhile. A host app's port is
    /// the one it declared, not one from the allocator, and takes no claim
    /// there (#2601). Its app, or another host app, may already share it,
    /// or Bun may serve on it itself by now; a claim refused for either
    /// would stop Bun starting, and the instance is on its way out anyway.
    /// The perimeter keeps it as a lingering port instead, which no one can
    /// refuse. While a host process lingers the allocator's own probe of the
    /// host skips its port.
    pub(super) async fn hold_retiring_port(
        &self,
        port: u16,
        spec: &crate::grill::oci::OciSpec,
    ) -> Result<(), BunError> {
        if spec.host_process {
            // LOOP-INLINE: in-memory lock, no I/O
            self.published_ports.keep_lingering(port).await;
            return Ok(());
        }
        self.supervisor.hold_surviving_port(port, None).await?;
        Ok(())
    }

    /// Let go of what [`Self::hold_retiring_port`] held, once the
    /// retirement has confirmed the instance exited.
    pub(super) async fn release_retiring_port(
        &self,
        port: u16,
        spec: &crate::grill::oci::OciSpec,
    ) -> Result<(), BunError> {
        if spec.host_process {
            // LOOP-INLINE: in-memory lock, no I/O
            self.published_ports.forget_lingering(port).await;
            return Ok(());
        }
        // LOOP-INLINE: in-memory lock, no I/O
        self.supervisor.port_allocator.release(port).await?;
        Ok(())
    }

    pub(super) async fn drive_startup_retirements(&mut self) {
        let Some(original) = self.startup_retirements.front().cloned() else {
            self.finish_startup_retirements().await;
            return;
        };
        let cleanup = async {
            let launches = self
                .complete_runtime_inventory(super::RUNTIME_INVENTORY_TIMEOUT, startup_refusal)
                .await?;
            if !launches.iter().any(|current| {
                current.instance_id == original.instance_id
                    && current.generation == original.generation
                    && current.launched(&original.spec)
            }) {
                return Err(BunError::AdoptionState(
                    "startup cleanup execution changed".into(),
                ));
            }
            self.retire_instance_artifacts(&original.instance_id)
                .await?;
            if let Some(port) = original.spec.port_mapping {
                self.release_retiring_port(port.host_port, &original.spec)
                    .await?;
            }
            Ok::<(), BunError>(())
        }
        .await;
        match cleanup {
            Ok(()) => {
                // Journalling the release took two writes. The discovery
                // recovery that follows the last retirement takes two more,
                // so it waits for the next tick: four in one turn come near
                // two runtime budgets on a slow disk (#422).
                self.startup_retirements.pop_front();
                self.forget_runtime_metadata(&original.instance_id);
            }
            // Its disk cleanup is running off the loop; the next tick
            // collects it. Nothing is wrong, so readiness stays as it is.
            Err(BunError::StillRunning { .. }) => {}
            Err(error) => {
                // Rotate ownership so one unavailable producer does not starve others.
                if let Some(pending) = self.startup_retirements.pop_front() {
                    self.startup_retirements.push_back(pending);
                }
                if let Some(readiness) = &self.readiness {
                    // LOOP-INLINE: in-memory lock, no I/O
                    readiness
                        .degraded("discovery:startup-cleanup", error.to_string())
                        .await;
                }
            }
        }
    }

    async fn finish_startup_retirements(&mut self) {
        if self.startup_cleanup_pending && self.startup_retirements.is_empty() {
            let result = self.finish_discovery_recovery().await;
            // A retirement's journal write is still in flight (#1263): the
            // next tick goes on from it. Nothing is wrong.
            if matches!(result, Err(BunError::StillRunning { .. })) {
                return;
            }
            if result.is_ok() {
                self.startup_cleanup_pending = false;
            }
            if let Some(readiness) = &self.readiness {
                // LOOP-INLINE: in-memory lock, no I/O
                match result {
                    Ok(()) => readiness.ready("discovery:startup-cleanup").await,
                    Err(error) => {
                        // LOOP-INLINE: in-memory lock, no I/O
                        readiness
                            .degraded("discovery:startup-cleanup", error.to_string())
                            .await
                    }
                }
            }
        }
    }
}
