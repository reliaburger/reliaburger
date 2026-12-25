//! Work a turn hands to a task and finishes when the task reports back
//! (#351, stage 3).
//!
//! Some work needs the loop at both ends but not in the middle. An upgrade
//! must stop taking new work before it downloads the next binary, and exec it
//! once the download is staged; the download itself can take minutes. The
//! perimeter firewall is decided from the loop's view of membership, but the
//! `nft` subprocess that applies it can take half a second. Egress allowlists
//! are re-resolved against DNS, which can take seconds a host, and the
//! answers must be applied to the bindings as they are by then. So the turn that
//! starts such work spawns its slow middle into `follow_ups`, and the task's
//! result comes back as a [`FollowUp`] through its own `select!` branch. The
//! loop applies it there, one turn at a time like everything else.
//!
//! The pattern is the restart steps' and the state sweeps' (stage 2), with
//! one enum for every kind of work instead of a `JoinSet` each.

use tokio::sync::oneshot;

use super::{BunAgent, BunError, ContainerState, Grill, InstanceId};

/// The result of work a turn spawned, for the loop to finish.
pub(super) enum FollowUp {
    /// An upgrade or rollback fetched, verified and staged its binary.
    UpgradePrepared(UpgradePreparation),
    /// `nft` applied, or refused, the ruleset for these inputs.
    FirewallApplied {
        inputs: crate::firewall::rules::PerimeterInputs,
        result: Result<(), crate::firewall::rules::FirewallError>,
    },
    /// A kill, pause or resume fault's signals were sent, or weren't.
    Signalled(super::signal_faults::Signalled),
    /// A CPU, memory or disk I/O fault's cgroup writes landed, or didn't.
    CgroupFaultWritten(super::resource_faults::CgroupFaultWritten),
    /// The cgroups of the callers an injection couldn't name in its turn
    /// were read, or ran out of time.
    CallersRead(super::fault_coverage::CallersRead),
    /// A node-pressure helper started or stopped.
    NodePressure(super::node_pressure_work::PressureDone),
    /// A crashed sidecar was started again on its own, or wasn't (#1120).
    SidecarRelaunched(super::sidecars::Relaunched),
    /// A sidecar's health probe ended (#1315).
    SidecarProbed(super::sidecar_health::SidecarProbed),
    /// The kill of a sidecar that failed its health check ended (#1315).
    SidecarHealthKilled(super::sidecar_health::SidecarHealthKilled),
    /// A verified upgrade's commit that outlived its turn has landed (#1381).
    UpgradeCommitted(UpgradeCommit),
    /// The egress allowlists were re-resolved.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    EgressResolved(Vec<super::egress_resolution::Resolution>),
    /// `nft` applied, or refused, a forward-path isolation ruleset.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    IsolationApplied {
        ruleset: String,
        result: Result<(), crate::firewall::rules::FirewallError>,
    },
}

/// How a follow-up task ended, as `JoinSet::join_next_with_id` yields it.
pub(super) type FollowUpOutcome = Result<(tokio::task::Id, FollowUp), tokio::task::JoinError>;

/// Which upgrade command a preparation answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UpgradeKind {
    /// `UpgradeApply` for this upgrade id.
    Apply { upgrade_id: String },
    /// `UpgradeRollback`.
    Rollback,
}

/// A finished upgrade preparation and the caller waiting on it.
pub(super) struct UpgradePreparation {
    kind: UpgradeKind,
    /// `Ok(None)`: the same upgrade was already in flight on this node.
    prepared:
        Result<Option<crate::upgrade::manager::PreparedUpgrade>, crate::upgrade::UpgradeError>,
    response: oneshot::Sender<Result<(), BunError>>,
    /// Resolves once the answer has reached the caller.
    answer_delivered: Option<crate::sesame::connection::ConnectionClosed>,
}

/// A verified upgrade's commit and the caller waiting on it.
pub(super) struct UpgradeCommit {
    marker: crate::upgrade::marker::UpgradeMarker,
    committed: Result<(), crate::upgrade::UpgradeError>,
    response: oneshot::Sender<Result<bool, BunError>>,
}

/// How a commit task ended: a panicked or cancelled task is an I/O failure
/// as far as the caller is concerned, and the marker stays for the next boot.
fn commit_outcome(
    joined: Result<Result<(), crate::upgrade::UpgradeError>, tokio::task::JoinError>,
) -> Result<(), crate::upgrade::UpgradeError> {
    joined.map_err(|error| crate::upgrade::UpgradeError::Io(std::io::Error::other(error)))?
}

/// How long the exec waits for the "upgrading" answer to reach the caller.
///
/// Writing a short answer to a local socket takes milliseconds; the bound
/// only matters when the caller stops reading, and then the node upgrades
/// anyway rather than stay on the old version.
const ANSWER_DELIVERY_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// A running workload the upgrade marker must find alive after the swap,
/// before its pid is known.
struct InventoryEntry {
    id: InstanceId,
    namespace: String,
    app_name: String,
}

/// Read each workload's pid. A workload whose runtime reports none is left
/// out, as it always was: the marker can only check pids it has.
async fn read_inventory<G: Grill>(
    grill: &G,
    entries: Vec<InventoryEntry>,
) -> Vec<crate::upgrade::marker::InstanceInventory> {
    let mut inventory = Vec::new();
    for entry in entries {
        let Ok(Some(pid)) = grill.pid(&entry.id).await else {
            continue;
        };
        let replica_index = crate::grill::InstanceIdentity::parse(&entry.id.0)
            .map(|ident| ident.ordinal)
            .unwrap_or(0);
        inventory.push(crate::upgrade::marker::InstanceInventory {
            namespace: entry.namespace,
            app_name: entry.app_name,
            instance_id: replica_index,
            pid,
            full_id: entry.id.0,
        });
    }
    inventory
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Finish whatever a spawned task reported.
    pub(super) async fn apply_follow_up(&mut self, done: FollowUpOutcome) {
        match done {
            Ok((_, FollowUp::UpgradePrepared(preparation))) => {
                self.finish_upgrade_preparation(preparation).await;
            }
            Ok((_, FollowUp::FirewallApplied { inputs, result })) => {
                self.firewall_applying = None;
                match result {
                    Ok(()) => self.last_firewall_inputs = Some(inputs),
                    Err(error) => crate::diag!("warning: firewall reconciliation failed: {error}"),
                }
            }
            Ok((_, FollowUp::Signalled(done))) => self.finish_signal_fault(done),
            Ok((_, FollowUp::CgroupFaultWritten(done))) => self.finish_cgroup_fault(done),
            Ok((_, FollowUp::CallersRead(read))) => self.finish_callers_read(read).await,
            Ok((_, FollowUp::NodePressure(done))) => {
                self.finish_node_pressure(done).await;
            }
            Ok((_, FollowUp::SidecarRelaunched(relaunched))) => {
                self.finish_sidecar_relaunch(relaunched).await;
            }
            Ok((_, FollowUp::SidecarProbed(probed))) => {
                self.finish_sidecar_probe(probed).await;
            }
            Ok((_, FollowUp::SidecarHealthKilled(killed))) => {
                self.finish_sidecar_health_kill(killed);
            }
            Ok((_, FollowUp::UpgradeCommitted(commit))) => finish_upgrade_commit(commit),
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            Ok((_, FollowUp::EgressResolved(resolutions))) => {
                self.egress_resolving = None;
                self.apply_egress_resolutions(resolutions).await;
            }
            #[cfg(all(feature = "ebpf", target_os = "linux"))]
            Ok((_, FollowUp::IsolationApplied { ruleset, result })) => {
                self.isolation_rules.applying = None;
                match result {
                    Ok(()) => self.isolation_rules.applied = Some(ruleset),
                    Err(error) => {
                        // The next reconcile (at the latest, the sweep) retries.
                        crate::diag!("sesame: forward-path isolation rules failed: {error}");
                        self.isolation_rules.applied = None;
                    }
                }
                if let Some(next) = self.isolation_rules.waiting.take() {
                    self.apply_isolation_rules(next);
                }
            }
            Err(error) => {
                // A panicked task drops its caller's answer, which the caller
                // sees as a closed channel; say why here.
                crate::diag!("bun: a task the agent loop started failed: {error}");
                if self
                    .upgrade_preparing
                    .as_ref()
                    .is_some_and(|(_, task)| *task == error.id())
                {
                    self.upgrade_preparing = None;
                    self.draining
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
                if self.firewall_applying == Some(error.id()) {
                    self.firewall_applying = None;
                }
                if self.egress_resolving == Some(error.id()) {
                    self.egress_resolving = None;
                }
            }
        }
    }

    /// Whether gossip shows this node any live peer as an upgrade starts,
    /// for its marker (#2607). A node without a cluster has no gossip, and
    /// its replacement no rejoin check, so it records the default.
    fn upgrade_membership_at_start(&self) -> crate::upgrade::marker::MembershipAtStart {
        let Some(handle) = &self.cluster else {
            return crate::upgrade::marker::MembershipAtStart::default();
        };
        crate::upgrade::rejoin::membership_at_start(
            &handle.local_node_id,
            &handle.membership_rx.borrow(),
        )
    }

    /// The running workloads an upgrade's marker records, without pids yet.
    fn upgrade_inventory_entries(&self) -> Vec<InventoryEntry> {
        self.supervisor
            .list_instances()
            .into_iter()
            .filter(|instance| instance.state == ContainerState::Running)
            .map(|instance| InventoryEntry {
                id: instance.id.clone(),
                namespace: instance.namespace.clone(),
                app_name: instance.app_name.clone(),
            })
            .collect()
    }

    /// Refuse a second upgrade or rollback while one is still preparing.
    /// A re-delivered `UpgradeApply` for the upgrade in flight is answered
    /// `Ok`, as a re-delivery after the marker was written always was.
    fn refuse_concurrent_upgrade(
        &self,
        kind: &UpgradeKind,
        response: oneshot::Sender<Result<(), BunError>>,
    ) -> Option<oneshot::Sender<Result<(), BunError>>> {
        let Some((preparing, _)) = &self.upgrade_preparing else {
            return Some(response);
        };
        let answer = match (preparing, kind) {
            (UpgradeKind::Apply { upgrade_id }, UpgradeKind::Apply { upgrade_id: asked })
                if upgrade_id == asked =>
            {
                Ok(())
            }
            (UpgradeKind::Apply { upgrade_id }, _) => Err(BunError::Upgrade(
                crate::upgrade::UpgradeError::AlreadyInFlight {
                    upgrade_id: upgrade_id.clone(),
                },
            )),
            (UpgradeKind::Rollback, _) => Err(BunError::Upgrade(
                crate::upgrade::UpgradeError::AlreadyInFlight {
                    upgrade_id: "rollback".into(),
                },
            )),
        };
        let _ = response.send(answer);
        None
    }

    /// Node-level upgrade: stop taking new work, then fetch, verify and
    /// stage the binary off the loop (#351, decision 4). The loop answers
    /// and execs when the preparation reports back. On any failure the node
    /// keeps running the current version, undrained.
    pub(super) fn begin_upgrade_apply(
        &mut self,
        directive: crate::upgrade::types::UpgradeDirective,
        response: oneshot::Sender<Result<(), BunError>>,
        answer_delivered: Option<crate::sesame::connection::ConnectionClosed>,
    ) {
        #[cfg(test)]
        eprintln!("upgrade-fixture phase=agent-command-received");
        let Some(manager) = self.upgrade.clone() else {
            let _ = response.send(Err(BunError::UpgradesUnavailable));
            return;
        };
        let kind = UpgradeKind::Apply {
            upgrade_id: directive.upgrade_id.clone(),
        };
        let Some(response) = self.refuse_concurrent_upgrade(&kind, response) else {
            return;
        };
        // Stop taking new work while the swap is in progress. Running
        // workloads are untouched (and survive the exec; see grill).
        self.draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let entries = self.upgrade_inventory_entries();
        let membership = self.upgrade_membership_at_start();
        let grill = self.supervisor.grill().clone();
        let preparing = kind.clone();
        let task = self.follow_ups.spawn(async move {
            #[cfg(test)]
            let fixture_started = std::time::Instant::now();
            #[cfg(test)]
            eprintln!("upgrade-fixture phase=inventory-begin");
            let inventory = read_inventory(&grill, entries).await;
            #[cfg(test)]
            eprintln!(
                "upgrade-fixture phase=inventory-end-prepare-begin elapsed={:?}",
                fixture_started.elapsed()
            );
            let prepared = manager.prepare(&directive, inventory, membership).await;
            #[cfg(test)]
            eprintln!(
                "upgrade-fixture phase=prepare-end elapsed={:?} successful={}",
                fixture_started.elapsed(),
                prepared.is_ok()
            );
            FollowUp::UpgradePrepared(UpgradePreparation {
                kind,
                prepared,
                response,
                answer_delivered,
            })
        });
        self.upgrade_preparing = Some((preparing, task.id()));
    }

    /// Node-level rollback: the same swap, with no download or re-verify.
    /// Staging the old binary and writing the marker still touch the disk,
    /// so they run off the loop too.
    pub(super) fn begin_upgrade_rollback(
        &mut self,
        version: Option<crate::upgrade::BinaryVersion>,
        response: oneshot::Sender<Result<(), BunError>>,
        answer_delivered: Option<crate::sesame::connection::ConnectionClosed>,
    ) {
        let Some(manager) = self.upgrade.clone() else {
            let _ = response.send(Err(BunError::UpgradesUnavailable));
            return;
        };
        let kind = UpgradeKind::Rollback;
        let Some(response) = self.refuse_concurrent_upgrade(&kind, response) else {
            return;
        };
        self.draining
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let entries = self.upgrade_inventory_entries();
        let membership = self.upgrade_membership_at_start();
        let grill = self.supervisor.grill().clone();
        let preparing = kind.clone();
        let task = self.follow_ups.spawn(async move {
            let inventory = read_inventory(&grill, entries).await;
            let prepared = manager
                .prepare_rollback(version, inventory, membership)
                .await;
            FollowUp::UpgradePrepared(UpgradePreparation {
                kind,
                prepared,
                response,
                answer_delivered,
            })
        });
        self.upgrade_preparing = Some((preparing, task.id()));
    }

    /// Commit a verified upgrade: record its history entry (fsync'd), prune
    /// old binaries, then remove the marker, all on a blocking thread
    /// (#1381). A slow disk held one `upgrade_verify` turn for 2,260 ms
    /// when this ran inline. The turn waits for the commit only until its
    /// deadline; a commit still going lands in a follow-up turn, which
    /// answers the caller. Until it lands the marker is still on disk, so
    /// the node reports the upgrade in flight and refuses the next one.
    pub(super) async fn commit_verified_upgrade(
        &mut self,
        manager: crate::upgrade::manager::UpgradeManager,
        marker: crate::upgrade::marker::UpgradeMarker,
        response: oneshot::Sender<Result<bool, BunError>>,
    ) {
        #[cfg(test)]
        let stalls = std::sync::Arc::clone(&self.loop_stalls);
        let committing = marker.clone();
        let mut commit = tokio::spawn(async move {
            #[cfg(test)]
            stalls.hold(super::LoopStall::UpgradeCommit).await;
            commit_outcome(tokio::task::spawn_blocking(move || manager.commit(&committing)).await)
        });
        match tokio::time::timeout_at(self.turn_deadline(), &mut commit).await {
            Ok(joined) => finish_upgrade_commit(UpgradeCommit {
                marker,
                committed: commit_outcome(joined),
                response,
            }),
            Err(_) => {
                self.follow_ups.spawn(async move {
                    FollowUp::UpgradeCommitted(UpgradeCommit {
                        marker,
                        committed: commit_outcome(commit.await),
                        response,
                    })
                });
            }
        }
    }

    /// Answer the caller, then exec the staged binary. Only the exec, and
    /// the wait before it for the answer to reach the caller, stay on the
    /// loop.
    async fn finish_upgrade_preparation(&mut self, preparation: UpgradePreparation) {
        self.upgrade_preparing = None;
        let UpgradePreparation {
            kind,
            prepared,
            response,
            answer_delivered,
        } = preparation;
        let Some(manager) = self.upgrade.clone() else {
            let _ = response.send(Err(BunError::UpgradesUnavailable));
            return;
        };
        let prepared = match prepared {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                // Same upgrade already in flight: idempotent OK. Nothing
                // new starts, so the node takes work again; a re-delivery to
                // a node that has already exec'd must not leave it draining.
                self.draining
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = response.send(Ok(()));
                return;
            }
            Err(error) => {
                self.draining
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                let _ = response.send(Err(BunError::Upgrade(error)));
                return;
            }
        };

        match &kind {
            UpgradeKind::Apply { upgrade_id } => crate::diag_stdout!(
                "bun: upgrading to {} (upgrade {upgrade_id})",
                prepared.target_version()
            ),
            UpgradeKind::Rollback => {
                crate::diag_stdout!("bun: rolling back to {}", prepared.target_version())
            }
        }
        // Respond before the point of no return, and wait until the answer
        // has reached the caller: exec closes every socket. A fixed 200 ms
        // pause used to stand in for that wait, and on a loaded host the
        // exec sometimes won, so the caller saw a dropped connection for an
        // upgrade that went ahead (#526).
        #[cfg(test)]
        eprintln!("upgrade-fixture phase=answer-send");
        let _ = response.send(Ok(()));
        if let Some(delivered) = answer_delivered {
            // LOOP-INLINE: the exec must follow the delivered answer, and ANSWER_DELIVERY_BOUND caps the wait
            let _ = tokio::time::timeout(ANSWER_DELIVERY_BOUND, delivered.wait()).await;
        }

        // Only returns on failure (the symlink is already reverted then).
        #[cfg(test)]
        eprintln!("upgrade-fixture phase=answer-wait-ended-exec-begin");
        // `execute` writes and fsyncs the marker, swaps the symlink and, if
        // the exec fails, puts the old one back and fsyncs a history entry:
        // blocking work, so it runs on a blocking thread, and the exec
        // replaces the process from there just as well.
        let executing = manager.clone();
        // LOOP-INLINE: the exec turn: the node is draining, and either becomes the new binary or reports why not
        let error = tokio::task::spawn_blocking(move || executing.execute(prepared))
            .await
            .unwrap_or_else(|error| crate::upgrade::UpgradeError::ExecFailed {
                reason: format!("the exec task ended without an answer: {error}"),
            });
        self.draining
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let what = match kind {
            UpgradeKind::Apply { .. } => "upgrade",
            UpgradeKind::Rollback => "rollback",
        };
        crate::diag!(
            "bun: {what} exec failed, still on {}: {error}",
            manager.running_version()
        );
        // The upgrade route handed this node's failover addresses over
        // before the exec; still here, the node may hold them again (#2109).
        if let Some(handover) = &self.address_handover {
            handover.resume_now();
        }
    }

    /// Apply a forward-path isolation ruleset with `nft`, off the loop.
    /// One apply runs at a time; a newer ruleset waits for it, and an
    /// unchanged one is not applied again.
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    pub(super) fn apply_isolation_rules(&mut self, ruleset: String) {
        if self.isolation_rules.applying.is_some() {
            self.isolation_rules.waiting = Some(ruleset);
            return;
        }
        if self.isolation_rules.applied.as_ref() == Some(&ruleset) {
            return;
        }
        let task = self.follow_ups.spawn(async move {
            let result = crate::firewall::rules::apply_ruleset(&ruleset).await;
            FollowUp::IsolationApplied { ruleset, result }
        });
        self.isolation_rules.applying = Some(task.id());
    }

    /// Rebuild the perimeter off the loop: the `published` set renders
    /// with the allocator's ports as they are when the apply takes its lock,
    /// which `inputs.published` then records. A test that stalls the
    /// firewall stands in for `nft` entirely, so the harness never rewrites
    /// the host's firewall.
    pub(super) fn spawn_perimeter_apply(
        &mut self,
        config: crate::firewall::rules::PerimeterConfig,
        mut inputs: crate::firewall::rules::PerimeterInputs,
    ) {
        #[cfg(test)]
        let stalls = std::sync::Arc::clone(&self.loop_stalls);
        let published = self.published_ports.clone();
        let task = self.follow_ups.spawn(async move {
            #[cfg(test)]
            if stalls.hold(super::LoopStall::Firewall).await {
                return FollowUp::FirewallApplied {
                    inputs,
                    result: Ok(()),
                };
            }
            let nodes = inputs.nodes.clone();
            let result = published
                .rebuild(|ports| crate::firewall::rules::generate_ruleset(&config, &nodes, ports))
                .await
                .map(|ports| inputs.published = ports);
            FollowUp::FirewallApplied { inputs, result }
        });
        self.firewall_applying = Some(task.id());
    }
}

/// Answer the verification once its commit has landed.
fn finish_upgrade_commit(commit: UpgradeCommit) {
    let UpgradeCommit {
        marker,
        committed,
        response,
    } = commit;
    match committed {
        Ok(()) => {
            crate::diag_stdout!(
                "bun: upgrade to {} verified and committed",
                marker.target_version
            );
            let _ = response.send(Ok(true));
        }
        Err(error) => {
            crate::diag!(
                "bun: committing the upgrade to {} failed: {error}",
                marker.target_version
            );
            let _ = response.send(Err(BunError::Upgrade(error)));
        }
    }
}
