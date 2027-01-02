//! Service routing this node publishes: backends and firewall rules in the
//! eBPF maps, the service catalogue, the routing table and the firewall.

use super::*;

#[cfg(all(test, not(all(feature = "ebpf", target_os = "linux"))))]
thread_local! {
    /// The VIPs whose whole kernel entry an agent on this thread withdrew,
    /// so tests without the eBPF data path can still see a withdrawal.
    /// Tests run on a current-thread runtime, and a thread runs one test at
    /// a time; read it with [`take_whole_entry_withdrawals`].
    static WHOLE_ENTRY_WITHDRAWALS: std::cell::RefCell<Vec<crate::onion::vip::VirtualIP>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Drain the whole-entry withdrawals recorded on this thread.
#[cfg(all(test, not(all(feature = "ebpf", target_os = "linux"))))]
pub(super) fn take_whole_entry_withdrawals() -> Vec<crate::onion::vip::VirtualIP> {
    WHOLE_ENTRY_WITHDRAWALS.with_borrow_mut(std::mem::take)
}

#[cfg(all(test, not(all(feature = "ebpf", target_os = "linux"))))]
thread_local! {
    /// The services each kernel publication on this thread would have
    /// written under one hold of the eBPF handle's lock, so tests without
    /// the eBPF data path can count the holds (#1622).
    static KERNEL_PUBLICATIONS: std::cell::RefCell<Vec<Vec<crate::onion::service_id::ServiceId>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Drain the kernel publications recorded on this thread, one list of
/// services per hold of the eBPF handle's lock.
#[cfg(all(test, not(all(feature = "ebpf", target_os = "linux"))))]
pub(super) fn take_kernel_publications() -> Vec<Vec<crate::onion::service_id::ServiceId>> {
    KERNEL_PUBLICATIONS.with_borrow_mut(std::mem::take)
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Republish the current `DnsNxdomain` fault set to the DNS responder.
    ///
    /// Rebuilt from the fault registry so it always reflects reality after an
    /// apply, clear, or expiry. Namespace-qualified identities prevent an
    /// authorised fault in one tenant from affecting another tenant's service.
    pub(super) fn publish_dns_faults(&self) {
        let faults = self
            .fault_registry
            .iter()
            .filter(|rule| {
                matches!(
                    rule.fault_type,
                    crate::smoker::types::FaultType::DnsNxdomain
                )
            })
            .filter_map(|rule| {
                Some((
                    crate::onion::service_id::ServiceId::new(
                        rule.namespace.as_ref()?,
                        &rule.target_service,
                    ),
                    rule.expires_at_ns,
                ))
            });
        let _ = self
            .dns_faults_tx
            .send(crate::onion::dns::DnsFaultState::from_faults(faults));
    }

    /// Journal and publish `service_map`'s entry for `id`, waiting for the
    /// write inline. Every loop writer now journals within its turn's
    /// deadline (#1263, #1336); tests use this to publish a fixture.
    #[cfg(test)]
    pub(super) async fn publish_backend_ebpf(
        &mut self,
        id: &crate::onion::service_id::ServiceId,
    ) -> Result<(), BunError> {
        let services = self.service_map.clone();
        self.publish_backend_snapshot(id, &services).await
    }

    /// Journal `services` and wait for the write inline, then publish `id`
    /// to the kernel, for tests that set up a publication directly.
    #[cfg(test)]
    pub(super) async fn publish_backend_snapshot(
        &mut self,
        id: &crate::onion::service_id::ServiceId,
        services: &crate::onion::service_map::ServiceMap,
    ) -> Result<(), BunError> {
        self.persist_discovery_publication(id, services).await?;
        self.publish_journalled_backends(id, services).await
    }

    /// Publish a candidate the discovery journal already records: to the
    /// kernel, or, while the consumer controls the views, by marking its
    /// view stale.
    pub(super) async fn publish_journalled_backends(
        &mut self,
        id: &crate::onion::service_id::ServiceId,
        services: &crate::onion::service_map::ServiceMap,
    ) -> Result<(), BunError> {
        if self.consumer_controls_views() {
            return self.mark_consumer_view_stale();
        }
        self.publish_backend_kernel(id, services).await
    }

    /// Take the eBPF handle's lock, timing the wait as the turn's kernel
    /// lock wait: job tasks, faults and traces hold it too (#890).
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub(super) async fn lock_kernel<'a>(
        &self,
        handle: &'a tokio::sync::Mutex<crate::onion::ebpf::loader::OnionEbpf>,
    ) -> tokio::sync::MutexGuard<'a, crate::onion::ebpf::loader::OnionEbpf> {
        let started = std::time::Instant::now();
        let guard = handle.lock().await;
        self.loop_meter.add_part(
            crate::bun::loop_meter::TurnPart::KernelLock,
            started.elapsed(),
        );
        guard
    }

    /// Publish a validated candidate before exposing it to userspace readers.
    pub(super) async fn publish_backend_kernel(
        &self,
        id: &crate::onion::service_id::ServiceId,
        services: &crate::onion::service_map::ServiceMap,
    ) -> Result<(), BunError> {
        self.publish_backends_kernel(std::slice::from_ref(id), services)
            .await
    }

    /// Publish each of `ids`' validated candidates from `services` to the
    /// kernel under one hold of the eBPF handle's lock. Job tasks take that
    /// lock thousands of times a second and tokio's lock is fair, so taking
    /// it once per service would queue behind them once per service (#1622).
    /// Stops at the first write that fails, as one write at a time did.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub(super) async fn publish_backends_kernel(
        &self,
        ids: &[crate::onion::service_id::ServiceId],
        services: &crate::onion::service_map::ServiceMap,
    ) -> Result<(), BunError> {
        let Some(handle) = self.onion_ebpf.as_ref() else {
            return Ok(());
        };
        let entries: Vec<_> = ids
            .iter()
            .filter_map(|id| services.resolve(id).map(|entry| (id, entry)))
            .collect();
        if entries.is_empty() {
            return Ok(());
        }
        let bpf = crate::onion::ebpf::maps::BpfServiceMap::for_consumer(
            self.cluster
                .as_ref()
                .map_or("", |cluster| cluster.local_node_id.0.as_str()),
        );
        let mut ebpf = self.lock_kernel(handle).await;
        for (id, entry) in entries {
            bpf.update_backends_bpf(&mut ebpf, entry.vip, entry.port, entry)
                .map_err(|error| BunError::BackendPublication {
                    service: id.clone(),
                    reason: error.to_string(),
                })?;
        }
        Ok(())
    }

    #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
    pub(super) async fn publish_backends_kernel(
        &self,
        _ids: &[crate::onion::service_id::ServiceId],
        _services: &crate::onion::service_map::ServiceMap,
    ) -> Result<(), BunError> {
        #[cfg(test)]
        {
            let published: Vec<_> = _ids
                .iter()
                .filter(|id| _services.resolve(id).is_some())
                .cloned()
                .collect();
            if !published.is_empty() {
                KERNEL_PUBLICATIONS.with_borrow_mut(|holds| holds.push(published));
            }
        }
        Ok(())
    }

    /// Withdraw a service's backend and destination grants before releasing
    /// its allocated VIP. A failed removal retains the original service entry.
    /// A no-op without the eBPF data path loaded.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub(super) async fn withdraw_service_ebpf(
        &mut self,
        id: &crate::onion::service_id::ServiceId,
    ) -> Result<(), BunError> {
        // Read the VIP + port straight from the live entry: the VIP is
        // whatever the map allocated (which may have probed off the natural
        // hash on a collision), so we must not re-derive it here.
        let Some(entry) = self.service_map.resolve(id).cloned() else {
            return Ok(());
        };
        self.withdraw_discovery_entry(&entry).await
    }

    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub(super) async fn withdraw_discovery_entry(
        &mut self,
        entry: &crate::onion::types::ServiceEntry,
    ) -> Result<(), BunError> {
        let Some(handle) = self.onion_ebpf.clone() else {
            return Ok(());
        };
        let id = crate::onion::service_id::ServiceId::new(&entry.namespace, &entry.app_name);
        let (vip, port, destination) = (entry.vip, entry.port, entry.app_identity());
        let bpf = crate::onion::ebpf::maps::BpfServiceMap::new();
        let mut ebpf = self.lock_kernel(&handle).await;
        bpf.remove_backends_bpf(&mut ebpf, vip, port)
            .map_err(|error| BunError::BackendRetirement {
                service: id.clone(),
                reason: error.to_string(),
            })?;
        // Whatever this deleted, the reconcile must write again if the
        // destination comes back, even with the same grants.
        let deleted =
            crate::sesame::firewall::delete_destination_firewall_state(&mut ebpf.bpf, destination);
        drop(ebpf);
        self.firewall_writes
            .firewall
            .forget_where(|key| key.dst == destination);
        deleted.map_err(|error| BunError::DestinationRetirement {
            service: id.clone(),
            reason: error.to_string(),
        })
    }

    #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
    pub(super) async fn withdraw_service_ebpf(
        &mut self,
        id: &crate::onion::service_id::ServiceId,
    ) -> Result<(), BunError> {
        let Some(entry) = self.service_map.resolve(id).cloned() else {
            return Ok(());
        };
        self.withdraw_discovery_entry(&entry).await
    }

    #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
    pub(super) async fn withdraw_discovery_entry(
        &mut self,
        _entry: &crate::onion::types::ServiceEntry,
    ) -> Result<(), BunError> {
        #[cfg(test)]
        WHOLE_ENTRY_WITHDRAWALS.with_borrow_mut(|withdrawn| withdrawn.push(_entry.vip));
        Ok(())
    }

    /// Reconcile the namespace-firewall eBPF maps against current state
    /// (NET5), timed as the turn's firewall sync (#890).
    pub(super) async fn sync_firewall_ebpf(&mut self) {
        let started = std::time::Instant::now();
        self.reconcile_namespace_firewall().await;
        self.loop_meter.add_part(
            crate::bun::loop_meter::TurnPart::FirewallSync,
            started.elapsed(),
        );
    }

    /// Writes `cgroup_namespace_map` (cgroup → namespace) for every running
    /// instance — which is what makes the connect hook enforce cross-namespace
    /// isolation at all: with the source's namespace unknown the hook lets
    /// every connection through. Writes `firewall_map` for each explicit
    /// cross-namespace `allow_from` rule: one per source cgroup for an app,
    /// and one per named job's run identity, which matches every task cgroup
    /// the delegated runtime bound to it. Both maps are rebuilt from scratch
    /// each call (a new instance of app A changes rules wherever A is a
    /// *source*), deleting keys no longer desired. A no-op without eBPF.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    async fn reconcile_namespace_firewall(&mut self) {
        if self.egress_store_uncertain {
            return;
        }
        let Some(handle) = self.onion_ebpf.clone() else {
            return;
        };

        // cgroup id(s) per (namespace, app), from currently-running instances.
        // Keying by the namespace-qualified identity — not the bare app name —
        // is what stops same-named apps in different namespaces from sharing a
        // firewall rule or a namespace mapping (H9). Collect the pairs first so
        // the `list_instances` borrow is released before the async workload-identity lookups.
        // A sidecar's cgroup is its own, beside its app's, so it is bound
        // under its app's identity: the same namespace and the same
        // `allow_from` grants (#1426). Every sidecar not known to have
        // exited is asked about, whatever its instance is doing (#1315).
        let mut pairs: Vec<((String, String), InstanceId, bool)> = Vec::new();
        for instance in self.supervisor.list_instances() {
            let key = (instance.namespace.clone(), instance.app_name.clone());
            pairs.push((key, instance.id.clone(), instance.is_being_created()));
        }
        let sidecar_ids = self.sidecars_to_bind();
        let mut cgroup_ids: std::collections::HashMap<(String, String), Vec<u64>> =
            std::collections::HashMap::new();
        // Until a sync completes, the tick tries again (#351, stage 3).
        self.namespace_firewall_stale = true;
        let deadline = self.turn_deadline();
        for (key, id, being_created) in pairs {
            if let Some(owner) = self.egress_bindings.get(&id)
                && owner.phase == PolicyPhase::Owned
                && owner.source_namespace.is_some()
            {
                cgroup_ids.entry(key).or_default().push(owner.cgroup_id);
                continue;
            }
            // No cgroup exists yet, and asking the runtime would hold the
            // agent loop until the instance's image pull finishes (Z6.7).
            if being_created {
                continue;
            }
            let cgroup =
                tokio::time::timeout_at(deadline, self.supervisor.grill().workload_cgroup(&id))
                    .await;
            match cgroup {
                Ok(Ok(Some(cgroup))) => cgroup_ids.entry(key).or_default().push(cgroup),
                Ok(Ok(None)) => {}
                // Unavailable source evidence cannot authorise erasing
                // previously installed namespace/firewall bindings.
                Ok(Err(error)) => {
                    crate::diag!("sesame: source identity for {id} is unavailable: {error}");
                    return;
                }
                Err(_) => {
                    crate::diag!(
                        "sesame: source identity for {id} did not arrive within the turn; the next tick retries"
                    );
                    return;
                }
            }
        }

        // A sidecar whose cgroup isn't there yet (still being created, or
        // just restarted) is bound on a later tick: until then it keeps the
        // sync stale, so the tick tries again.
        let mut sidecar_unbound = false;
        let mut live_sidecars: std::collections::HashMap<
            InstanceId,
            ((String, String), std::collections::BTreeSet<u64>),
        > = std::collections::HashMap::new();
        for (key, parent, id) in sidecar_ids {
            // Remembered while the sidecar runs: the runtime is asked once
            // per runtime, not once per tick (#2727).
            let cgroup = tokio::time::timeout_at(deadline, self.sidecar_cgroup(&id)).await;
            match cgroup {
                Ok(Ok(Some(cgroup))) => {
                    live_sidecars
                        .entry(parent)
                        .or_insert_with(|| (key, std::collections::BTreeSet::new()))
                        .1
                        .insert(cgroup);
                }
                Ok(Ok(None)) | Ok(Err(crate::grill::GrillError::NotFound { .. })) => {
                    sidecar_unbound = true;
                }
                Ok(Err(error)) => {
                    crate::diag!(
                        "sesame: source identity for sidecar {id} is unavailable: {error}"
                    );
                    return;
                }
                Err(_) => {
                    crate::diag!(
                        "sesame: source identity for sidecar {id} did not arrive within the turn; the next tick retries"
                    );
                    return;
                }
            }
        }
        // A launch whose cgroup Bun made and bound before it started is
        // bound from memory until the runtime names it (#1315): a sidecar
        // restarting alone, or one beside an instance still starting, isn't
        // asked about above, and its entries and allowlist must stay.
        for (parent, cgroup) in self.sidecars.prestarted() {
            let Some(instance) = self.supervisor.get_instance(&parent) else {
                continue;
            };
            let key = (instance.namespace.clone(), instance.app_name.clone());
            live_sidecars
                .entry(parent)
                .or_insert_with(|| (key, std::collections::BTreeSet::new()))
                .1
                .insert(cgroup);
        }
        match self
            .record_sidecar_sources(live_sidecars, &mut cgroup_ids, deadline)
            .await
        {
            Ok(pending) => sidecar_unbound |= pending,
            Err(error) => {
                crate::diag!("sesame: sidecar source ownership was not recorded: {error}");
                return;
            }
        }

        let services: Vec<crate::onion::types::ServiceEntry> = self
            .merged_service_map()
            .resolve_all()
            .into_iter()
            .cloned()
            .collect();
        // LOOP-INLINE: in-memory lock held only to copy a small map, no I/O
        let delegated = self.delegated_network.snapshot().await;
        // Every job runs as a delegated task, so its address and grants live
        // in the delegated network.
        let jobs: Vec<(String, String, Vec<String>)> = delegated
            .addresses
            .values()
            .filter_map(|task| {
                Some((
                    task.namespace.clone(),
                    task.owner.clone(),
                    task.allow_from.clone()?,
                ))
            })
            .collect();
        let destinations: Vec<_> = services
            .iter()
            .map(crate::sesame::firewall::IsolatedDestination::from)
            .chain(jobs.iter().map(|(namespace, name, allow_from)| {
                crate::sesame::firewall::IsolatedDestination {
                    namespace,
                    name,
                    identity: crate::onion::identity::KernelIdentity::of_destination(
                        namespace, name,
                    ),
                    allow_from: Some(allow_from),
                }
            }))
            .collect();
        let ns_entries = crate::sesame::firewall::resolve_cgroup_namespace_entries(&cgroup_ids);
        // Apps are granted by their cgroups; a job's tasks by the run
        // identity their runtime binds each task cgroup to (#737).
        let mut rules =
            crate::sesame::firewall::resolve_destination_rules(&destinations, &cgroup_ids);
        rules.extend(crate::sesame::firewall::resolve_job_source_rules(
            &destinations,
        ));
        let fw_entries = crate::sesame::firewall::rules_to_bpf_entries(&rules);
        let mut workloads = self.local_workloads(&services);
        workloads.extend(
            delegated
                .addresses
                .iter()
                .map(|(address, task)| task.local_workload(*address)),
        );
        let addresses = crate::sesame::firewall::destination_entries(
            &services,
            &self.cluster_catalog,
            &workloads,
        );
        let isolation = crate::firewall::isolation::generate_ruleset(
            &crate::sesame::firewall::isolation_plan(&workloads, &destinations),
        );

        let mut ebpf = self.lock_kernel(&handle).await;
        // Grants and source identities first, then the destinations they
        // protect: a new destination never appears before its grants.
        let reconciled = crate::sesame::firewall::reconcile_firewall_maps(
            &mut ebpf.bpf,
            &ns_entries,
            &fw_entries,
            &mut self.cgroup_ns_bpf_keys,
            &mut self.firewall_bpf_keys,
            &mut self.firewall_writes,
        )
        .and_then(|()| {
            crate::sesame::firewall::reconcile_destination_map(
                &mut ebpf.bpf,
                &addresses,
                &mut self.destination_bpf_keys,
                &mut self.firewall_writes.destinations,
            )
        });
        drop(ebpf);
        if let Err(error) = reconciled {
            crate::diag!("sesame: firewall reconciliation failed: {error}");
        } else {
            self.namespace_firewall_stale = sidecar_unbound;
        }
        self.apply_isolation_rules(isolation);
    }

    /// Bind each instance's live sidecar cgroups (`live`) under its app's
    /// identity in `cgroup_ids`, once its source owner records them
    /// (#2693). The owner records a sidecar's cgroup before its first
    /// entry is written, and keeps an old one until reconciliation has
    /// deleted its entries, so a restarted Bun accounts for every entry it
    /// finds. An instance with no source owner has nothing to record them
    /// under, and its sidecars are bound as its own cgroup is. `true` means
    /// something is left for a later sync: a sidecar whose record hasn't
    /// landed yet, or a departed cgroup still to drop from a record.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    async fn record_sidecar_sources(
        &mut self,
        mut live: std::collections::HashMap<
            InstanceId,
            ((String, String), std::collections::BTreeSet<u64>),
        >,
        cgroup_ids: &mut std::collections::HashMap<(String, String), Vec<u64>>,
        deadline: tokio::time::Instant,
    ) -> Result<bool, BunError> {
        use super::discovery_ownership::Landing;
        // Owners with sidecar cgroups recorded and none live, too: a record
        // shrinks only here.
        let mut parents: Vec<InstanceId> = live.keys().cloned().collect();
        parents.extend(
            self.egress_bindings
                .iter()
                .filter(|(id, owner)| {
                    owner.phase == PolicyPhase::Owned
                        && !owner.sidecar_cgroups.is_empty()
                        && !live.contains_key(*id)
                })
                .map(|(id, _)| id.clone()),
        );
        let mut pending = false;
        // The cgroup directories a leftover is looked for in, read at most
        // once a sync (#3089).
        let mut directories: Option<std::collections::HashMap<u64, Vec<std::path::PathBuf>>> = None;
        for parent in parents {
            let (key, sidecars) = match live.remove(&parent) {
                Some(live) => live,
                None => {
                    let Some(instance) = self.supervisor.get_instance(&parent) else {
                        // Nothing to bind it under: its record stays.
                        continue;
                    };
                    (
                        (instance.namespace.clone(), instance.app_name.clone()),
                        std::collections::BTreeSet::new(),
                    )
                }
            };
            let Some(mut owner) = self
                .egress_bindings
                .get(&parent)
                .filter(|owner| {
                    owner.phase == PolicyPhase::Owned && owner.source_namespace.is_some()
                })
                .cloned()
            else {
                cgroup_ids.entry(key).or_default().extend(sidecars);
                continue;
            };
            // One that still holds a process stays recorded and bound,
            // whatever the bookkeeping says: its allowlist and namespace
            // identity go only once it's gone or empty (#1315, #3089).
            let plan = crate::bun::egress_owners::plan_sidecar_record(
                &owner.sidecar_cgroups,
                &sidecars,
                &self.cgroup_ns_bpf_keys,
                |cgroup| {
                    let directories = directories.get_or_insert_with(|| {
                        // BLOCKING-OK: cgroupfs stats, an in-memory kernel interface
                        crate::bun::egress_owners::cgroup_directories(
                            self.egress_cgroup_candidates(),
                            crate::sesame::egress::cgroup_id_of_path,
                        )
                    });
                    // BLOCKING-OK: cgroupfs reads, an in-memory kernel interface
                    crate::bun::egress_owners::populated_cgroup(cgroup, directories)
                },
            );
            // A held cgroup is looked at again by the next sync, whenever
            // that is; it doesn't keep every tick syncing.
            pending |= !plan
                .record
                .iter()
                .all(|cgroup| sidecars.contains(cgroup) || plan.held.contains(cgroup));
            if plan.changed {
                owner.sidecar_cgroups = plan.record;
                let landing = self
                    .checkpoint_egress_owner(&parent, Some(owner), Some(deadline))
                    .await?;
                pending |= landing == Landing::InFlight;
                // A departed sidecar's allowlist goes once no owner answers
                // for its cgroup (#1315). One left behind by a crash
                // denies more, not less, and the sweep scrubs it.
                for cgroup in plan.departed {
                    if let Err(error) = self.reprogram_cgroup_egress(cgroup, None).await {
                        crate::diag!(
                            "sesame: egress state of departed sidecar cgroup {cgroup} kept: {error}"
                        );
                    }
                }
            }
            let recorded = self
                .egress_bindings
                .get(&parent)
                .map(|owner| owner.sidecar_cgroups.clone())
                .unwrap_or_default();
            for cgroup in sidecars.into_iter().chain(plan.held) {
                if recorded.contains(&cgroup) {
                    cgroup_ids.entry(key.clone()).or_default().push(cgroup);
                } else {
                    pending = true;
                }
            }
        }
        Ok(pending)
    }

    /// Every local workload address and its owner: each instance with its
    /// own container address belongs, on every port, to its namespace. A
    /// workload that publishes a service carries the service's identity, so
    /// one `allow_from` grant covers its VIP and its real addresses alike.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    fn local_workloads(
        &self,
        services: &[crate::onion::types::ServiceEntry],
    ) -> Vec<crate::sesame::firewall::LocalWorkload> {
        self.supervisor
            .list_instances()
            .into_iter()
            .filter(|instance| !matches!(instance.state, ContainerState::Stopped))
            .filter_map(|instance| {
                let address = instance.container_ip?;
                let identity = services
                    .iter()
                    .find(|service| {
                        service.namespace == instance.namespace
                            && service.app_name == instance.app_name
                    })
                    .map_or_else(
                        || {
                            crate::onion::identity::KernelIdentity::of_destination(
                                &instance.namespace,
                                &instance.app_name,
                            )
                        },
                        crate::onion::types::ServiceEntry::app_identity,
                    );
                Some(crate::sesame::firewall::LocalWorkload {
                    address,
                    namespace: instance.namespace.clone(),
                    name: instance.app_name.clone(),
                    identity,
                })
            })
            .collect()
    }

    #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
    async fn reconcile_namespace_firewall(&mut self) {}

    /// Whether a delegated job runtime changed its addresses or allowlists
    /// since the last look, so the kernel maps need reconciling.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub(super) fn delegated_network_changed(&self) -> bool {
        self.delegated_network.take_changed()
    }

    /// No delegated runtime shares network state without the eBPF data path.
    #[cfg(not(all(feature = "ebpf", target_os = "linux")))]
    pub(super) fn delegated_network_changed(&self) -> bool {
        false
    }

    /// Register a rolled-out app's service and its replacement backends. The
    /// caller restores the previous reservation if this refuses.
    pub(super) fn register_replacement_service(
        &mut self,
        service_id: &crate::onion::service_id::ServiceId,
        port: u16,
        spec: &AppSpec,
        new_ids: &[InstanceId],
        new_ports: &std::collections::HashMap<InstanceId, Option<u16>>,
        new_ips: &std::collections::HashMap<InstanceId, Option<std::net::Ipv4Addr>>,
    ) -> Result<(), BunError> {
        let firewall = spec
            .firewall
            .as_ref()
            .filter(|firewall| !firewall.allow_from.is_empty())
            .map(|firewall| firewall.allow_from.clone());
        self.register_local_service(service_id, port, firewall)?;
        for new_id in new_ids {
            let Some(host_port) = new_ports.get(new_id).copied().flatten() else {
                continue;
            };
            let backend = self.local_backend(
                new_id,
                service_id,
                new_ips.get(new_id).copied().flatten(),
                host_port,
                true,
            );
            self.service_map
                .add_backend(service_id, backend)
                .map_err(|error| BunError::BackendPublication {
                    service: service_id.clone(),
                    reason: error.to_string(),
                })?;
        }
        Ok(())
    }

    /// Prepare every view before replacing any confirmed cluster publication.
    pub(super) async fn publish_cluster_catalogue(
        &mut self,
        generation: u64,
        catalog: crate::onion::catalog::EndpointCatalog,
        ingress: Vec<crate::cluster::orchestrate::IngressAssignment>,
    ) -> Result<(), BunError> {
        if self.consumer_controls_views() {
            return Err(BunError::ClusterPublication(
                "durable consumer publication requires withdrawal instructions".into(),
            ));
        }
        if (generation == 0 && !catalog.is_empty())
            || self.cluster_catalog_generation.is_some_and(|confirmed| {
                generation < confirmed
                    || (generation == confirmed && catalog != self.cluster_catalog)
            })
        {
            return Err(BunError::ClusterPublication(
                "catalogue generation is stale or conflicts with confirmed publication".into(),
            ));
        }
        catalog
            .validate_allocations()
            .map_err(|error| BunError::ClusterPublication(error.to_string()))?;
        let cluster_ingress: std::collections::HashMap<_, _> = ingress
            .into_iter()
            .map(|route| ((route.namespace, route.name), route.config))
            .collect();
        let local_name = self
            .cluster
            .as_ref()
            .map(|cluster| cluster.local_node_id.0.as_str());
        let merged = self
            .service_map
            .with_cluster_catalog_excluding_node(&catalog, local_name);
        let entries: Vec<_> = merged.resolve_all().into_iter().cloned().collect();
        crate::onion::service_map::ServiceMap::from_snapshot(&entries)
            .map_err(|error| BunError::ClusterPublication(error.to_string()))?;
        if self.cluster_catalog == catalog && self.cluster_ingress_configs == cluster_ingress {
            // An empty cluster's first catalogue changes nothing, but it is
            // still the first view: a miss is a real 404 from now on (#3213).
            if self.cluster_catalog_generation.is_none() {
                self.routing_table.write().await.cluster_view_loaded();
            }
            // Even an identical catalogue can advance after an intermediate
            // publication. Delayed replies must not regress that confirmation.
            self.cluster_catalog_generation = Some(generation);
            return Ok(());
        }
        let mut ingress = self.ingress_configs.clone();
        ingress.extend(cluster_ingress.clone());
        let mut candidate = crate::wrapper::routing::RoutingTable::new();
        // One app's invalid route must not refuse the whole generation: that
        // froze discovery and ingress for every app in the cluster (#700).
        // The rebuild already left the bad route out.
        if let Err(error) = candidate.rebuild(&merged, &ingress) {
            crate::diag!("wrapper: cluster catalogue {generation} skipped invalid routes: {error}");
        }

        // Readers may retain old request guards. This commits the new views,
        // but is not evidence that those older requests have drained.
        let mut table = self.routing_table.write().await;
        table.replace(candidate);
        let clamps = self.new_body_clamps(&mut table);
        drop(table);
        self.report_body_clamps(clamps).await;
        self.cluster_catalog = catalog;
        self.cluster_catalog_generation = Some(generation);
        self.cluster_ingress_configs = cluster_ingress;
        self.service_map_tx.send_replace(merged);
        Ok(())
    }

    /// The routes newly asking for a larger request body than this node
    /// allows, if its ingress is enabled.
    fn new_body_clamps(
        &self,
        table: &mut crate::wrapper::routing::RoutingTable,
    ) -> Vec<crate::wrapper::routing::BodyLimitClamp> {
        match self.ingress_body_cap {
            Some(cap) => table.take_new_body_clamps(cap),
            None => Vec::new(),
        }
    }

    /// Record a warning event for each route the node clamps to its body
    /// cap, so a tenant whose uploads get 413 early can see why (#1215).
    async fn report_body_clamps(&self, clamps: Vec<crate::wrapper::routing::BodyLimitClamp>) {
        for clamp in clamps {
            let message = format!(
                "ingress route {host} asks for max_request_body {requested} bytes, over this \
                 node's [ingress] max_request_body_bytes of {cap}; bodies over {cap} bytes get 413 here",
                host = clamp.host,
                requested = clamp.requested,
                cap = clamp.node_cap,
            );
            crate::diag!("wrapper: {}/{}: {message}", clamp.namespace, clamp.app_name);
            self.record_event(
                crate::bun::events::EventKind::Deploy,
                crate::bun::events::EventSeverity::Warning,
                Some(clamp.app_name),
                Some(clamp.namespace),
                message,
            )
            .await;
        }
    }

    pub(super) fn merged_service_map(&self) -> crate::onion::service_map::ServiceMap {
        if self.consumer_controls_views() {
            return self.service_map_tx.borrow().clone();
        }
        // Membership can lag or omit a non-voter. Local retirement must not
        // depend on the council having already learned this node's identity.
        let local_name = self
            .cluster
            .as_ref()
            .map(|cluster| cluster.local_node_id.0.as_str());
        self.service_map
            .with_cluster_catalog_excluding_node(&self.cluster_catalog, local_name)
    }

    /// Use the container port for direct netns traffic, and the published port
    /// when the runtime shares the host network.
    pub(super) fn local_backend(
        &self,
        instance_id: &InstanceId,
        service: &crate::onion::service_id::ServiceId,
        container_ip: Option<std::net::Ipv4Addr>,
        host_port: u16,
        healthy: bool,
    ) -> crate::onion::types::BackendInstance {
        let port = if container_ip.is_some() {
            self.deployed_specs
                .get(&(service.name.clone(), service.namespace.clone()))
                .and_then(|spec| spec.port)
                .unwrap_or(host_port)
        } else {
            host_port
        };
        crate::onion::types::BackendInstance {
            instance_id: instance_id.0.clone(),
            node_ip: container_ip.unwrap_or(std::net::Ipv4Addr::LOCALHOST),
            host_port: port,
            healthy,
            local: true,
        }
    }

    /// Rebuild the Wrapper routing table from the current service map
    /// and ingress configs.
    ///
    /// Resolution uses the *merged* view: the local service map overlaid
    /// with the replicated cluster catalogue (12b.4), so both DNS and the
    /// ingress routing table can reach services whose backends live on other
    /// nodes. The local map alone still drives eBPF backend-map syncing —
    /// this merge only affects what DNS/ingress resolve.
    pub(super) async fn rebuild_routing_table(&self) {
        if self.consumer_controls_views() {
            return;
        }
        let merged = self.merged_service_map();

        let mut table = self.routing_table.write().await;
        // Invalid ingress configs (unsupported TLS mode, zero/overflow rate)
        // are rejected here: their routes are skipped rather than installed,
        // so a bad app can't serve TLS traffic in plaintext or divide by zero.
        let mut ingress = self.ingress_configs.clone();
        ingress.extend(self.cluster_ingress_configs.clone());
        if let Err(e) = table.rebuild(&merged, &ingress) {
            crate::diag!("wrapper: ingress routing rebuild rejected some routes: {e}");
        }
        let clamps = self.new_body_clamps(&mut table);
        drop(table);
        self.report_body_clamps(clamps).await;

        // Retain the latest view even before the first DNS subscriber attaches.
        self.service_map_tx.send_replace(merged);
    }

    /// Reconcile the perimeter firewall if cluster membership or the
    /// published host ports changed. The `nft` subprocess runs off the loop;
    /// until it reports back, the tick leaves the firewall alone.
    ///
    /// A released port leaves the `published` set here, at the next tick,
    /// even one a failed launch covered after the last rebuild. A newly
    /// allocated one is added by its launch before the runtime creates it
    /// (`PublishedPorts::cover`), and the next tick's rebuild keeps it.
    pub(super) async fn reconcile_firewall(&mut self) {
        if !self.perimeter_config.enabled || self.firewall_applying.is_some() {
            return;
        }

        // Collect cluster node IPs from gossip membership. Reconcile when
        // the *set* changes — a node swap keeps the count constant (M18) —
        // and always on the first pass (`None`), so a standalone node with
        // no peers still gets the firewall applied.
        let inputs = crate::firewall::rules::PerimeterInputs {
            nodes: self.collect_cluster_node_ips(),
            admitted: self.join_windows.active(std::time::Instant::now()),
            // Copied out of the borrow in one statement (the `watch` rule).
            failover: self
                .failover_addresses
                .as_ref()
                .map(|addresses| addresses.borrow().clone())
                .unwrap_or_default(),
            // LOOP-INLINE: in-memory lock, no I/O
            published: self.published_ports.wanted().await,
        };
        // The inputs record what the last rebuild rendered, not what covers
        // added since: a launch that covered its port and then failed puts
        // the allocator back where it was, with the port still in the
        // kernel's set. So the set's own view is compared too.
        if self.last_firewall_inputs.as_ref() == Some(&inputs)
            && !self.published_ports.needs_rebuild_for(&inputs.published)
        {
            return;
        }

        // A malformed operator CIDR never reaches nft (NET8); the previous
        // ruleset stays in force. The apply renders again with the ports
        // the allocator holds by then.
        let config = inputs.config(&self.perimeter_config);
        if let Err(e) =
            crate::firewall::rules::generate_ruleset(&config, &inputs.nodes, &inputs.published)
        {
            crate::diag!("warning: firewall ruleset generation failed: {e}");
            return;
        }
        self.spawn_perimeter_apply(config, inputs);
    }

    /// Withdraw local routing and poll request release without blocking the agent loop.
    pub(super) async fn poll_instance_withdrawal(
        &mut self,
        id: &InstanceId,
        timeout: std::time::Duration,
    ) -> Result<bool, BunError> {
        self.withdraw_instance_backend(id).await?;
        // LOOP-INLINE: in-memory lock, no I/O
        Ok(self
            .drains
            .drain_all(&[crate::wrapper::draining::DrainCommand {
                app_name: String::new(),
                instance_id: id.0.clone(),
                timeout,
            }])
            .await)
    }

    /// Journal `candidate` as `id`'s publication for a deploy op, then
    /// publish it to the kernel. The journal write, and any write already in
    /// flight, holds the turn only until its deadline (#1263):
    /// `StillRunning` means nothing was published, and the deploy worker's
    /// next ask publishes once the journal records `candidate`. The landing
    /// turn is named `deploy_op (detail)`.
    pub(super) async fn publish_backend_within_turn(
        &mut self,
        id: &crate::onion::service_id::ServiceId,
        candidate: &crate::onion::service_map::ServiceMap,
        detail: &'static str,
    ) -> Result<(), BunError> {
        let landing = self
            .journal_publication_within_turn(id, candidate, LoopBranch::DeployOp, detail)
            .await?;
        discovery_ownership::still_running_unless_landed(landing, || {
            format!("journalling {id}'s publication")
        })?;
        self.publish_journalled_backends(id, candidate).await
    }

    /// Register a local service, journal it and publish it to the kernel,
    /// for a deploy op. A journal write still in flight at the turn's
    /// deadline leaves `service_map` as it was and answers `StillRunning`
    /// (#1263): registering again on the next ask gives the same entry,
    /// which the journal then records.
    pub(super) async fn register_and_publish_service(
        &mut self,
        id: &crate::onion::service_id::ServiceId,
        port: u16,
        firewall: Option<Vec<String>>,
        detail: &'static str,
    ) -> Result<(), BunError> {
        let before = self.service_map.clone();
        self.register_local_service(id, port, firewall)?;
        let candidate = self.service_map.clone();
        let published = self
            .publish_backend_within_turn(id, &candidate, detail)
            .await;
        if let Err(BunError::StillRunning { .. }) = &published {
            self.service_map = before;
        }
        published?;
        self.sync_firewall_ebpf().await;
        Ok(())
    }

    /// Add one freshly-healthy replacement to the service map and rebuild the
    /// routing table, so traffic moves onto it before anything old retires (M7).
    /// The journal write holds the turn only until its deadline (#1263).
    pub(super) async fn publish_new_backend(
        &mut self,
        app_name: &str,
        namespace: &str,
        new_id: &InstanceId,
        host_port: Option<u16>,
        container_ip: Option<std::net::Ipv4Addr>,
        has_port: bool,
    ) -> Result<(), BunError> {
        if !has_port {
            return Ok(());
        }
        let Some(host_port) = host_port else {
            return Err(BunError::BackendPublication {
                service: crate::onion::service_id::ServiceId::new(namespace, app_name),
                reason: "replacement has no allocated port".into(),
            });
        };
        let service_id = crate::onion::service_id::ServiceId::new(namespace, app_name);
        let backend = self.local_backend(new_id, &service_id, container_ip, host_port, true);
        let mut candidate = self.service_map.clone();
        candidate
            .add_backend(&service_id, backend)
            .map_err(|error| BunError::BackendPublication {
                service: service_id.clone(),
                reason: error.to_string(),
            })?;
        self.publish_backend_within_turn(&service_id, &candidate, "publish_new_backend/landed")
            .await?;
        self.service_map = candidate;
        self.rebuild_routing_table().await;
        Ok(())
    }

    /// Confirm one backend's withdrawal before runtime cleanup can reuse its address.
    pub(super) async fn withdraw_instance_backend(
        &mut self,
        id: &InstanceId,
    ) -> Result<(), BunError> {
        let Some(owner) = self.supervisor.get_instance(id) else {
            return Ok(());
        };
        let service = crate::onion::service_id::ServiceId::new(&owner.namespace, &owner.app_name);
        let Some(mut entry) = self.service_map.resolve(&service).cloned() else {
            return Ok(());
        };
        let had_backend = entry
            .backends
            .iter()
            .any(|backend| backend.instance_id == id.0);
        entry.backends.retain(|backend| backend.instance_id != id.0);
        if self.consumer_controls_views() {
            self.mark_consumer_view_stale()?;
            // A prior attempt may have removed the local backend before remote
            // consumers confirmed. Remote receipts, not this return, prove release.
            if had_backend {
                self.service_map
                    .remove_backend(&service, &id.0)
                    .map_err(|error| BunError::BackendRetirement {
                        service,
                        reason: error.to_string(),
                    })?;
            }
            return Ok(());
        }
        // Keep the original userspace owner on refusal. A retry must still know
        // the exact allocated key and the backend whose removal is outstanding.
        #[cfg(all(feature = "ebpf", target_os = "linux"))]
        if let Some(handle) = self.onion_ebpf.as_ref() {
            let mut ebpf = handle.lock().await;
            let map = crate::onion::ebpf::maps::BpfServiceMap::for_consumer(
                self.cluster
                    .as_ref()
                    .map_or("", |cluster| cluster.local_node_id.0.as_str()),
            );
            let failure =
                |error: crate::onion::ebpf::maps::BpfMapError| BunError::BackendRetirement {
                    service: service.clone(),
                    reason: error.to_string(),
                };
            // A missing userspace backend is not evidence that an earlier kernel
            // rewrite succeeded. Conversely, never recreate a confirmed absent key.
            if map
                .read_backends(&mut ebpf, entry.vip, entry.port)
                .map_err(failure)?
                .is_some()
            {
                map.update_backends_bpf(&mut ebpf, entry.vip, entry.port, &entry)
                    .map_err(failure)?;
            }
        }
        if had_backend {
            self.service_map
                .remove_backend(&service, &id.0)
                .map_err(|error| BunError::BackendRetirement {
                    service,
                    reason: error.to_string(),
                })?;
        }
        self.rebuild_routing_table().await;
        Ok(())
    }
}
