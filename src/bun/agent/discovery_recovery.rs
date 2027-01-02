//! Startup recovery of original standalone discovery ownership.

use super::{BunAgent, BunError, ContainerState, DiscoveryOwnership, Grill};
use crate::bun::discovery_owners::{DiscoveryInventory, DiscoveryJournal, ReferencePhase};
use crate::grill::{RuntimeLaunch, records::InstanceRecord};
use crate::onion::{service_id::ServiceId, service_map::ServiceMap};

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Recover standalone ownership at startup after all previous node consumers stop.
    /// Exclude runtime registration until adoption finishes. Historical health is never
    /// published; runtime adoption and current policy must independently succeed.
    pub async fn recover_discovery_ownership(
        &mut self,
        directory: &std::path::Path,
    ) -> Result<(), BunError> {
        self.recover_discovery(directory, None).await
    }

    pub(super) async fn recover_discovery(
        &mut self,
        directory: &std::path::Path,
        consumer: Option<crate::bun::consumer_owners::ConsumerIdentity>,
    ) -> Result<(), BunError> {
        if !matches!(self.discovery_ownership, DiscoveryOwnership::Disabled)
            || !self.service_map.resolve_all().is_empty()
            || !self.supervisor.list_instances().is_empty()
            || self.cluster.is_some() != consumer.is_some()
            || self.records_dir.is_none()
        {
            return Err(BunError::AdoptionState(
                "discovery recovery requires an empty standalone agent at startup".into(),
            ));
        }
        self.discovery_ownership = DiscoveryOwnership::Uncertain;
        let mut journal = DiscoveryJournal::open_async(directory)
            .await
            .map_err(|error| BunError::AdoptionState(error.to_string()))?;
        if let Some(identity) = &consumer {
            match &journal.inventory().consumer {
                Some(original) if original.identity != *identity => {
                    return Err(BunError::AdoptionState(
                        "consumer enrolment identity changed".into(),
                    ));
                }
                None => {
                    if !journal.inventory().services.is_empty()
                        || !journal.inventory().references.is_empty()
                    {
                        return Err(BunError::AdoptionState(
                            "standalone ownership cannot become a cluster consumer".into(),
                        ));
                    }
                    let mut next = journal.inventory().clone();
                    next.consumer = Some(crate::bun::consumer_owners::ConsumerOwnership {
                        identity: identity.clone(),
                        publications: vec![],
                        phase: crate::bun::consumer_owners::ConsumerPhase::Withdrawn,
                        receipts: Default::default(),
                    });
                    journal = journal
                        .persist(next)
                        .await
                        .map_err(|error| BunError::AdoptionState(error.to_string()))?;
                }
                Some(_) => {}
            }
        }
        // A wedged runtime must not hold startup forever.
        let launches = self
            .complete_runtime_inventory(super::RUNTIME_INVENTORY_TIMEOUT, |reason| {
                BunError::AdoptionState(format!("discovery recovery {reason}"))
            })
            .await?;
        let inventory = match &consumer {
            Some(identity) => journal.reconcile_consumer_runtime_inventory(&launches, identity),
            None => journal.reconcile_runtime_inventory(&launches),
        }
        .map_err(|error| BunError::AdoptionState(error.to_string()))?;
        self.validate_discovery_kernel_inventory(&inventory).await?;
        let entries: Vec<_> = inventory
            .services
            .iter()
            .map(|owner| {
                let mut entry = owner.entry.clone();
                entry.backends.clear();
                entry
            })
            .collect();
        let reserved = ServiceMap::from_snapshot(&entries)
            .map_err(|error| BunError::AdoptionState(error.to_string()))?;
        let journal = journal
            .persist(inventory)
            .await
            .map_err(|error| BunError::AdoptionState(error.to_string()))?;
        self.service_map = reserved;
        // Keep the agent fenced until every original kernel key and destination
        // grant is withdrawn. A failed or cancelled step cannot enable adoption.
        for entry in &entries {
            self.withdraw_service_ebpf(&ServiceId::new(&entry.namespace, &entry.app_name))
                .await?;
        }
        self.network_references = journal
            .inventory()
            .references
            .iter()
            .map(|owner| (owner.reference.instance_id.clone(), owner.reference.clone()))
            .collect();
        self.discovery_ownership = DiscoveryOwnership::Recovered(journal);
        Ok(())
    }

    /// Refuse changed startup evidence before any runtime or release mutation.
    pub(super) fn validate_recovered_discovery(
        &self,
        records: &[InstanceRecord],
        launches: Option<&[RuntimeLaunch]>,
    ) -> Result<(), BunError> {
        if self.discovery_write_in_flight() {
            return Err(BunError::AdoptionState(
                "a discovery journal write is still in flight".into(),
            ));
        }
        let DiscoveryOwnership::Recovered(journal) = &self.discovery_ownership else {
            return Ok(());
        };
        let launches = launches.ok_or_else(|| {
            BunError::AdoptionState("complete runtime inventory is missing".into())
        })?;
        let reconciled = match &journal.inventory().consumer {
            Some(consumer) => {
                journal.reconcile_consumer_runtime_inventory(launches, &consumer.identity)
            }
            None => journal.reconcile_runtime_inventory(launches),
        }
        .map_err(|error| BunError::AdoptionState(error.to_string()))?;
        if reconciled.references.len() != journal.inventory().references.len() {
            return Err(BunError::AdoptionState(
                "runtime inventory changed during discovery recovery".into(),
            ));
        }
        for record in records {
            if !launches.iter().any(|launch| {
                launch.instance_id.0 == record.instance_id && launch.launched(&record.oci_spec)
            }) {
                return Err(BunError::AdoptionState(
                    "adoption record conflicts with original runtime inventory".into(),
                ));
            }
        }
        Ok(())
    }

    /// Complete exact permissions whose runtime acknowledgement may have been lost.
    pub(super) async fn replay_discovery_releases(&mut self) -> Result<(), BunError> {
        self.settle_discovery_write().await;
        let DiscoveryOwnership::Recovered(journal) = &self.discovery_ownership else {
            return Ok(());
        };
        let pending: Vec<_> = journal
            .inventory()
            .references
            .iter()
            .filter(|owner| owner.phase == ReferencePhase::ReleaseAuthorised)
            .map(|owner| owner.reference.instance_id.clone())
            .collect();
        for id in pending {
            self.release_network_reference(&id, None).await?;
        }
        Ok(())
    }

    /// Publish only positively adopted runtimes and retire confirmed empty allocations.
    ///
    /// Adoption runs this before the loop, and waits out every write. The
    /// health tick runs it once the last startup retirement has gone, and
    /// there it waits for no write in flight and for its own only until the
    /// turn's deadline (#1336): it answers `StillRunning`, and the next tick
    /// goes on from what the journal records. A backend already in
    /// `service_map` was published by an earlier pass, so it isn't touched
    /// again.
    pub(super) async fn finish_discovery_recovery(&mut self) -> Result<(), BunError> {
        let settled = self.settle_discovery_write_outside_turn().await;
        super::discovery_ownership::still_running_unless_landed(settled, || {
            "a discovery journal write in flight".into()
        })?;
        if !matches!(self.discovery_ownership, DiscoveryOwnership::Recovered(_)) {
            return Ok(());
        }
        let entries: Vec<_> = self
            .service_map
            .resolve_all()
            .into_iter()
            .cloned()
            .collect();
        for entry in entries {
            let service = ServiceId::new(&entry.namespace, &entry.app_name);
            let instances: Vec<_> = self
                .supervisor
                .list_instances()
                .into_iter()
                .filter(|instance| {
                    instance.namespace == service.namespace
                        && instance.app_name == service.name
                        && matches!(
                            instance.state,
                            ContainerState::Running | ContainerState::HealthWait
                        )
                })
                .map(|instance| {
                    (
                        instance.id.clone(),
                        instance.host_port,
                        instance.health_config.is_some(),
                    )
                })
                .collect();
            if instances.is_empty() {
                if !self.startup_retirements.is_empty() {
                    // The live loop will finish retirement after receipt delivery starts.
                    continue;
                }
                self.retire_discovery_service(&service).await?;
                self.service_map
                    .unregister(&service)
                    .map_err(|error| BunError::AdoptionState(error.to_string()))?;
                continue;
            }
            let mut candidate = self.service_map.clone();
            let mut adopted = Vec::new();
            for (id, port, has_health) in instances {
                if entry
                    .backends
                    .iter()
                    .any(|backend| backend.instance_id == id.0)
                {
                    continue;
                }
                // A runtime that can't answer within the turn's budget leaves
                // recovery for the next tick, like any other uncertainty.
                let late = || {
                    BunError::AdoptionState(format!(
                        "runtime did not report {id}'s address within the turn"
                    ))
                };
                let deadline = self.turn_deadline();
                let ip =
                    tokio::time::timeout_at(deadline, self.supervisor.grill().container_ip(&id))
                        .await
                        .map_err(|_| late())?;
                let rootless_forward = match ip {
                    Some(_) => None,
                    None => tokio::time::timeout_at(
                        deadline,
                        self.supervisor.grill().rootless_network_record(&id),
                    )
                    .await
                    .map_err(|_| late())?,
                };
                if ip.is_none()
                    && !rootless_forward.is_some_and(|network| {
                        network.port_mapping.is_some_and(|mapping| {
                            Some(mapping.host_port) == port && mapping.container_port == entry.port
                        })
                    })
                {
                    return Err(BunError::AdoptionState(format!(
                        "adopted runtime {id} has no confirmed container address or rootless forward"
                    )));
                }
                let port = port.ok_or_else(|| {
                    BunError::AdoptionState(format!(
                        "adopted runtime {id} has no original published port"
                    ))
                })?;
                let backend = self.local_backend(&id, &service, ip, port, !has_health);
                candidate
                    .add_backend(&service, backend)
                    .map_err(|error| BunError::AdoptionState(error.to_string()))?;
                adopted.push((id, ip, has_health));
            }
            if adopted.is_empty() {
                continue;
            }
            let landing = self
                .journal_publication_within_turn(
                    &service,
                    &candidate,
                    crate::bun::loop_meter::LoopBranch::HealthTick,
                    "discovery_recovery/landed",
                )
                .await?;
            super::discovery_ownership::still_running_unless_landed(landing, || {
                format!("journalling {service}'s adopted backends")
            })?;
            self.publish_journalled_backends(&service, &candidate)
                .await?;
            self.service_map = candidate;
            for (id, ip, has_health) in adopted {
                if let Some(instance) = self.supervisor.get_instance_mut(&id) {
                    instance.container_ip = ip;
                    if has_health {
                        instance.state = ContainerState::HealthWait;
                        instance
                            .health_counters
                            .start_startup(std::time::Instant::now());
                    }
                }
            }
        }
        self.sync_firewall_ebpf().await;
        self.rebuild_routing_table().await;
        Ok(())
    }

    async fn validate_discovery_kernel_inventory(
        &self,
        inventory: &DiscoveryInventory,
    ) -> Result<(), BunError> {
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        if let Some(handle) = &self.onion_ebpf {
            use crate::onion::types::{BackendKey, BackendValue};
            let mut handle = handle.lock().await;
            let map = handle
                .bpf
                .map_mut("backend_map")
                .ok_or_else(|| BunError::AdoptionState("kernel backend map is missing".into()))?;
            let map: aya::maps::HashMap<_, BackendKey, BackendValue> =
                aya::maps::HashMap::try_from(map)
                    .map_err(|error| BunError::AdoptionState(error.to_string()))?;
            for entry in map.iter() {
                let (key, value) =
                    entry.map_err(|error| BunError::AdoptionState(error.to_string()))?;
                let local = inventory.services.iter().map(|owner| &owner.entry);
                let remote = inventory
                    .consumer
                    .iter()
                    .flat_map(|owner| &owner.publications)
                    .flat_map(|publication| &publication.effective_services);
                if !local.chain(remote).any(|entry| {
                    entry.vip.to_network_byte_order() == key.vip
                        && entry.port.to_be() == key.port
                        && entry.app_identity() == value.app
                        && entry.namespace_identity() == value.namespace
                }) {
                    return Err(BunError::AdoptionState(
                        "kernel backend has no original discovery owner".into(),
                    ));
                }
            }
            return Ok(());
        }
        let _ = inventory;
        if self.supervisor.grill().honours_cgroup_path() {
            return Err(BunError::AdoptionState(
                "owned container discovery recovery requires kernel inspection".into(),
            ));
        }
        Ok(())
    }
}
