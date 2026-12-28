//! Retain runtime addresses, host ports and original records until committed remote release.

use super::runtime_inventory::InventoryRead;
use super::{BunAgent, BunError, DiscoveryOwnership, Grill, InstanceId};
use crate::cluster::producer::ProducerRelease;
use crate::onion::producer::ProducerReleaseConfirmation;

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Keep a stopped, withdrawn old instance until the leader confirms that
    /// every node has stopped routing to it. Its rollout carries on.
    pub(super) fn defer_retirement(&mut self, id: &InstanceId) {
        self.retain_stopped_instance(id);
        if self.deferred_retirements.insert(id.clone()) {
            crate::diag!(
                "bun: {} stopped; its addresses are released once every node confirms the withdrawal",
                id.0
            );
        }
    }

    /// Release the addresses of instances a finished rollout left behind,
    /// as soon as the leader confirms their withdrawal.
    pub(super) async fn drive_deferred_retirements(&mut self) {
        let deferred: Vec<InstanceId> = self.deferred_retirements.iter().cloned().collect();
        for id in deferred {
            if self.supervisor.get_instance(&id).is_none() {
                self.deferred_retirements.remove(&id);
                continue;
            }
            // The backend was withdrawn when the rollout stopped it; what's
            // left is the release itself and the bookkeeping after it.
            match self.retire_instance_artifacts(&id).await {
                Ok(()) => {
                    // LOOP-INLINE: in-memory lock, no I/O
                    self.supervisor.retire_instance(&id).await;
                    self.forget_runtime_metadata(&id);
                    self.deferred_retirements.remove(&id);
                    self.sync_firewall_ebpf().await;
                    self.rebuild_routing_table().await;
                }
                Err(BunError::ProducerReleasePending { .. } | BunError::StillRunning { .. }) => {}
                Err(error) => crate::diag!("bun: releasing {} awaits retry: {error}", id.0),
            }
        }
    }
    /// Configure enrolled leader transport. Durable discovery enables the release gate.
    /// Forward workload CSRs through the leader when this node isn't it.
    pub fn set_workload_csr_client(
        &mut self,
        client: crate::cluster::workload_identity::WorkloadCsrClient,
    ) {
        self.workload_csr_client = Some(client);
    }

    pub fn set_producer_release_client(
        &mut self,
        client: crate::cluster::producer::ProducerReleaseClient,
    ) {
        self.producer_release_client = Some(client);
        // Requests in flight belong to the previous transport.
        self.producer_releases.clear();
    }

    /// Whether this node asks a leader to release a producer's addresses,
    /// so other nodes may still route to its backends.
    pub(super) fn releases_through_leader(&self) -> bool {
        !matches!(self.discovery_ownership, DiscoveryOwnership::Disabled)
            && self.cluster.is_some()
            && self.producer_release_client.is_some()
    }

    /// Ask the leader whether every node has dropped `id`'s backend.
    ///
    /// A confirmation releases addresses only when the caller has observed
    /// runtime exit and local request drainage. A rolling retirement also
    /// asks once before the stop, while the instance still serves, only to
    /// learn when other nodes have stopped routing to it (#1355); the
    /// leader's fence and answer are the same either way.
    pub(super) async fn confirm_producer_release(
        &mut self,
        id: &InstanceId,
    ) -> Result<Option<ProducerReleaseConfirmation>, BunError> {
        if matches!(self.discovery_ownership, DiscoveryOwnership::Disabled)
            || self.cluster.is_none()
        {
            return Ok(None);
        }
        let refuse = |reason: String| BunError::RetirementState {
            instance_id: id.clone(),
            reason,
        };
        if matches!(self.discovery_ownership, DiscoveryOwnership::Uncertain) {
            return Err(refuse(
                "discovery ownership is uncertain; producer release refused".into(),
            ));
        }
        // Normally this node's own withdrawal receipt already proves it. But
        // once the leader discharges this node, nobody waits for that receipt,
        // and a lapsed view still routes to local backends: this check is
        // what keeps a local address from being reused while it's routed.
        if self.own_view_names(id) {
            return Err(BunError::ProducerReleasePending {
                instance_id: id.clone(),
                reason: "this node's own view still routes to it",
            });
        }
        let instance = self.supervisor.get_instance(id);
        if instance.is_some_and(|instance| instance.host_port.is_none())
            && !self.network_references.contains_key(id)
        {
            return Ok(None);
        }
        // A read that runs out of time says nothing about the launch, so it's
        // pending like an unanswered leader, not refused. A turn that has
        // spent its budget times the read out at once, which is what failed
        // a blue-green finalisation on a node just back from a reboot, and
        // each retry started another green fleet (#2710).
        let launches = match self
            .read_runtime_inventory(super::LOOP_RUNTIME_INVENTORY_TIMEOUT)
            .await?
        {
            InventoryRead::Answered(Some(launches)) => launches,
            InventoryRead::Answered(None) => {
                return Err(refuse("producer runtime inventory is incomplete".into()));
            }
            InventoryRead::TimedOut => {
                return Err(BunError::ProducerReleasePending {
                    instance_id: id.clone(),
                    reason: "the runtime inventory did not answer in time",
                });
            }
        };
        let mut originals = launches.iter().filter(|launch| launch.instance_id == *id);
        let original = originals
            .next()
            .ok_or_else(|| refuse("original producer execution is missing".into()))?;
        if originals.next().is_some()
            || instance.is_some_and(|instance| {
                instance.host_port
                    != original
                        .spec
                        .port_mapping
                        .as_ref()
                        .map(|mapping| mapping.host_port)
                    || instance
                        .oci_spec
                        .as_ref()
                        .is_some_and(|spec| !original.launched(spec))
            })
        {
            return Err(refuse(
                "original producer execution conflicts with owned allocation".into(),
            ));
        }
        if original.spec.port_mapping.is_none() && !self.network_references.contains_key(id) {
            return Ok(None);
        }
        if matches!(original.network_reference,
            Some(crate::grill::runc_intent::NetworkReferenceState::Released(ref reference))
                if reference.instance_id == *id
                    && original.generation == crate::grill::RuntimeGeneration::runc(reference.generation.as_str()))
        {
            return Ok(None);
        }
        let execution = crate::grill::RuntimeExecution {
            instance_id: id.clone(),
            generation: original.generation.clone(),
        };
        let client = self
            .producer_release_client
            .as_ref()
            .ok_or_else(|| refuse("producer release transport is unavailable".into()))?;
        let node_id = &self
            .cluster
            .as_ref()
            .ok_or_else(|| refuse("producer cluster identity is unavailable".into()))?
            .local_node_id
            .0;
        // The request runs as its own task, so a slow or unreachable leader
        // can't hold the agent loop for the client's whole timeout. Callers
        // treat the refusal as "retry later"; the next attempt collects the
        // answer instead of asking again.
        // Inside a turn the wait ends with the turn's deadline. A whole
        // `PRODUCER_RELEASE_WAIT` was the 0.1.3 final tier's 1008 ms health
        // tick (#418): a node back first after a whole-cluster stop asked
        // its remembered leader, still booting, to release a startup
        // retirement's address.
        let deadline =
            (tokio::time::Instant::now() + PRODUCER_RELEASE_WAIT).min(self.turn_deadline());
        let requested = self.producer_releases.contains_key(&execution);
        let pending = self
            .producer_releases
            .entry(execution.clone())
            .or_insert_with(|| {
                let client = client.clone();
                let node_id = node_id.clone();
                let execution = execution.clone();
                tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                    client
                        .confirm(&node_id, &execution)
                        .await
                        .map_err(|error| error.to_string())
                }))
            });
        let awaiting = |reason| BunError::ProducerReleasePending {
            instance_id: id.clone(),
            reason,
        };
        // Only a fresh request waits; a retry just collects a finished answer.
        if requested && !pending.is_finished() {
            return Err(awaiting("producer release awaits leader confirmation"));
        }
        let outcome = tokio::select! {
            _ = self.shutdown.cancelled() => {
                return Err(refuse("producer release interrupted; ownership retained".into()));
            }
            outcome = tokio::time::timeout_at(deadline, &mut *pending) => outcome,
        };
        let Ok(joined) = outcome else {
            return Err(awaiting("producer release awaits leader confirmation"));
        };
        self.producer_releases.remove(&execution);
        match joined
            .map_err(|error| refuse(error.to_string()))?
            .map_err(refuse)?
        {
            ProducerRelease::Confirmed(confirmation) => Ok(Some(confirmation)),
            ProducerRelease::Pending => Err(awaiting(
                "other nodes have not yet confirmed the endpoint's withdrawal",
            )),
        }
    }
}

/// How long a caller waits for the leader before retiring on a later attempt.
/// A healthy leader answers well within it; a slow one no longer stalls the
/// single agent loop for every pending retirement. Inside a turn the wait
/// also ends at the turn's deadline, which comes sooner.
const PRODUCER_RELEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
