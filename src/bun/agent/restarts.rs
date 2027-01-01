//! Restarts whose runtime steps run off the agent loop (#351, stage 2).
//!
//! A restart used to run start to finish inside one health tick: kill the
//! old container and wait for its exit (up to twice the stop-confirmation
//! timeout), create the replacement, start it. Every command waited for all
//! of it. Now each runtime step runs in its own task in `restart_steps`, and
//! its result comes back through a `select!` branch. The loop keeps
//! everything in between (discovery withdrawal, the job ledger, artifact
//! retirement, network preparation, the service map), so the invariants that
//! cross instances still hold because only the loop changes state.
//!
//! ```text
//!  tick            branch            branch             branch
//!  Pending ─Clear─▶ (Pending) ─Create─▶ (Preparing) ─Start─▶ (Starting) ─▶ HealthWait
//!                                         └─refused─Refuse─▶ Failed    └─Publish─┘
//!  Stopping ─Cleanup─▶ Stopped ─▶ Pending (backoff permitting)
//! ```
//!
//! `Publish` touches no runtime. It only waits 100 ms, when the replacement
//! backend's journal write outlasted its turn, so the loop looks again once
//! the write may have landed (#1263).
//!
//! Each restart has at most one step in flight, recorded in `restarts`, so a
//! tick never starts a second restart of the same instance. A stop or a
//! retirement takes the instance back through its [`RestartGate`]: it
//! cancels the restart, waits for the step already running to finish, and
//! only then signals the runtime. A cancelled step never touches the runtime,
//! and the loop drops the result of one that finished anyway.
//!
//! This is a narrow slice of the per-instance supervisor the agent-loop
//! review called option (b): the step vocabulary here is the event
//! vocabulary such a supervisor would report, so it can absorb this instead
//! of replacing it.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::launch_evidence::{EgressResolution, EgressResolver, LaunchEvidence, retains_network};
use super::*;
use super::{BunAgent, BunError, ContainerState, Grill, InstanceId, kill_runtime_instance};
use crate::bun::restart::RestartCause;
use crate::grill::oci::OciSpec;
use crate::grill::runc_intent::NetworkReference;

/// At most this many restarts have a runtime step in flight at once. A node
/// that lost every container restarts them a batch at a time, rather than
/// asking the runtime to kill and create dozens of containers at once.
pub(super) const RESTARTS_IN_FLIGHT_LIMIT: usize = 8;

/// The runtime half of one restart step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestartStep {
    /// Kill what a failed attempt left behind and confirm its exit.
    Cleanup,
    /// Kill the crashed predecessor and confirm its exit, so the
    /// replacement can reuse its id.
    Clear,
    /// Create the replacement from its stored OCI spec.
    Create,
    /// Start the replacement and read its address.
    Start,
    /// Stop a created replacement whose network preparation was refused.
    Refuse,
    /// Look again at a started replacement whose backend's journal write
    /// outlasted its turn (#1263). No runtime call: the step only waits.
    Publish,
}

/// What a restart carries from one step to the next.
#[derive(Debug, Clone)]
pub(super) struct RestartLaunch {
    pub(super) oci_spec: OciSpec,
    pub(super) app_name: String,
    pub(super) namespace: String,
    pub(super) host_port: Option<u16>,
}

/// How a stop or retirement takes an instance back from its restart.
///
/// The step task holds `lane` for as long as it talks to the runtime, and
/// checks `cancelled` once it holds it. So after `cancel`, waiting for the
/// lane ([`RestartGate::settled`]) means no step of this restart touches the
/// runtime again.
#[derive(Debug, Clone, Default)]
pub(super) struct RestartGate {
    cancelled: CancellationToken,
    lane: Arc<tokio::sync::Mutex<()>>,
}

impl RestartGate {
    pub(super) fn cancel(&self) {
        self.cancelled.cancel();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.is_cancelled()
    }

    /// Wait until the step running now, if any, is done with the runtime.
    pub(super) async fn settled(&self) {
        let _lane = self.lane.lock().await;
    }
}

/// A restart taken back by a stop or retirement, whose in-flight step the
/// caller must let finish before it signals the runtime itself.
#[derive(Debug, Clone)]
pub(crate) struct TakenRestart {
    id: InstanceId,
    gate: RestartGate,
}

impl TakenRestart {
    /// Wait, at most `timeout`, for the restart's in-flight runtime step.
    /// A step that outlasts it fails the stop, which can be retried: better
    /// than signalling a container the step may be creating or starting.
    pub(crate) async fn settle(&self, timeout: Duration) -> Result<(), BunError> {
        tokio::time::timeout(timeout, self.gate.settled())
            .await
            .map_err(|_| BunError::StopUnconfirmed {
                instance_id: self.id.clone(),
                reason: "a restart's runtime step did not finish",
            })
    }
}

/// Settle every taken restart in turn, stopping at the first that won't.
pub(super) async fn settle_all(taken: &[TakenRestart], timeout: Duration) -> Result<(), BunError> {
    for restart in taken {
        restart.settle(timeout).await?;
    }
    Ok(())
}

/// One restart with a runtime step in flight.
#[derive(Debug)]
pub(super) struct RestartInFlight {
    step: RestartStep,
    launch: Option<RestartLaunch>,
    gate: RestartGate,
    task: tokio::task::Id,
}

/// How a step ended.
#[derive(Debug)]
pub(super) enum StepResult {
    /// The runtime did it.
    Done,
    /// The runtime created the replacement. One that publishes an address
    /// had its network reference retained too, or the retain failed, and
    /// its egress allowlist was resolved for the loop to program (#419).
    Created {
        retained: Result<Option<NetworkReference>, BunError>,
        egress: Box<EgressResolution>,
    },
    /// The runtime started the replacement, and said what it started.
    Started(Box<LaunchEvidence>),
    /// The runtime refused or didn't confirm.
    Failed(BunError),
    /// The node gate refused the replacement before the runtime saw it:
    /// `node.toml` no longer allows a runtime knob or host path the stored
    /// spec uses (#1316). Retrying can't help, so it fails with the reason.
    Refused(String),
    /// A stop or retirement took the instance back before the step began.
    Cancelled,
}

/// Restarts with a step in flight, by instance.
pub(super) type Restarts = std::collections::HashMap<InstanceId, RestartInFlight>;

/// The outcome of one step task, as `JoinSet::join_next_with_id` yields it.
pub(super) type RestartStepOutcome = Result<(tokio::task::Id, StepResult), tokio::task::JoinError>;

/// What the Create step needs to recreate an instance and prepare its start.
struct CreateInput {
    /// The stored runtime specification to create it from.
    oci_spec: OciSpec,
    /// The app's deployed spec: whether it holds an address, and the egress
    /// allowlist the loop will program before the start.
    app_spec: Option<AppSpec>,
    egress: EgressResolver,
    /// Who the instance is, for the secret providers it calls.
    app_name: String,
    namespace: String,
    /// The node's secret providers: a restart asks them again (#1123).
    secrets: crate::sesame::secret_provider::SecretProviders,
    /// The perimeter's `published` set, which the restart's create covers
    /// its host port in first (#2537).
    perimeter: crate::firewall::published::PublishedPorts,
    /// The node gate's verdict on the stored spec's runtime knobs, taken
    /// on the loop from this node's allowlist as it is now (#1316).
    knobs: Result<(), crate::grill::knobs::KnobRefusal>,
    /// The node's host-path policy, to approve the stored spec's host
    /// paths again off the loop: resolving them can block (#797, #1316).
    host_paths: crate::bun::host_paths::HostPathPolicy,
}

impl CreateInput {
    /// Ask the node gate again whether the replacement may be created.
    ///
    /// The restart builds it from the OCI spec stored at deploy, which
    /// skipped the gates a deploy passes. A node restarted with a narrower
    /// `node.toml` must refuse what it no longer allows (#1316). The host
    /// paths asked about are the ones this spec mounts, not the app's
    /// current spec's: mid-rollout that's the new one, while this instance
    /// is old (#2335). The check waits at most `bound`.
    ///
    /// `None` admits it; otherwise the step ends with the result returned.
    async fn admit(&self, id: &InstanceId, bound: Duration) -> Option<StepResult> {
        if let Err(refusal) = &self.knobs {
            return Some(StepResult::Refused(refusal.to_string()));
        }
        match recheck_host_paths(&self.host_paths, &self.oci_spec, bound).await {
            Ok(()) => None,
            Err(HostPathDenial::Refused(refusal)) => {
                Some(StepResult::Refused(restart_refusal("restart", &refusal)))
            }
            Err(HostPathDenial::Unanswered(reason)) => {
                Some(StepResult::Failed(BunError::HostPathUnanswered {
                    instance_id: id.clone(),
                    reason,
                }))
            }
        }
    }
}

/// Why a restart's host-path check didn't admit a stored spec (#2335).
#[derive(Debug)]
pub(super) enum HostPathDenial {
    /// The node's policy refused a source. Asking again fails the same way.
    Refused(crate::bun::host_paths::HostPathRefusal),
    /// The check gave no answer: it ran out of time, as on a source whose
    /// NFS or autofs server isn't answering, or its blocking thread failed.
    /// A later attempt may get one.
    Unanswered(String),
}

/// Ask `policy` again about the host paths `spec` mounts, waiting at most
/// `bound`.
///
/// Resolving a source can block on a filesystem that doesn't answer. The
/// caller holds the restart's lane meanwhile, and a stop waits for that
/// lane, so an unbounded check would fail every stop of the instance
/// until the filesystem came back (#2335). The blocking thread itself can't
/// be cancelled, and is left to finish on its own.
pub(super) async fn recheck_host_paths(
    policy: &crate::bun::host_paths::HostPathPolicy,
    spec: &OciSpec,
    bound: Duration,
) -> Result<(), HostPathDenial> {
    use crate::bun::host_paths::HostPathRefusal;
    let check = policy.approve_sources_off_runtime(&spec.host_path_sources);
    match tokio::time::timeout(bound, check).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(HostPathRefusal::CheckFailed { reason })) => Err(HostPathDenial::Unanswered(
            format!("its blocking thread failed: {reason}"),
        )),
        // The earlier check's thread is still stuck: another would only join
        // it (#2335).
        Ok(Err(refusal @ HostPathRefusal::StillResolving { .. })) => {
            Err(HostPathDenial::Unanswered(refusal.to_string()))
        }
        Ok(Err(refusal)) => Err(HostPathDenial::Refused(refusal)),
        Err(_) => Err(HostPathDenial::Unanswered(format!(
            "no answer within {bound:?}; a source on NFS or autofs may not be responding"
        ))),
    }
}

/// The reason a restart refused by the host-path policy records, for the
/// instance or one of its sidecars (`subject`): where it happened, and the
/// policy's own refusal, which names the path and the rule.
///
/// It doesn't say what changed. The node's `allowed_host_paths` may have,
/// or a symlink in a listed prefix may now resolve somewhere else; either
/// way the path the deploy approved isn't allowed now.
pub(super) fn restart_refusal(
    subject: &str,
    refusal: &crate::bun::host_paths::HostPathRefusal,
) -> String {
    format!(
        "{subject} refused: a host path it mounts isn't allowed on this node any more, \
         though the deploy was: {refusal}"
    )
}

/// What a restart step does to the instance's sidecars (#1120): the Clear
/// and Cleanup steps kill them after the instance, and the Start step
/// starts them before it.
struct RestartSidecars {
    /// The registered sidecars, killed after the instance.
    ids: Vec<InstanceId>,
    /// What the Start step creates and starts before the instance.
    launches: Vec<super::sidecars::SidecarLaunch>,
    secrets: crate::sesame::secret_provider::SecretProviders,
    perimeter: crate::firewall::published::PublishedPorts,
    app_name: String,
    namespace: String,
    /// The loop, to bind each sidecar's cgroup before it starts (#1315).
    network: Option<super::deploy_ops::DeployOps>,
}

/// Run one step against the runtime, unless the restart was cancelled.
async fn run_step<G: Grill>(
    grill: G,
    id: InstanceId,
    step: RestartStep,
    create: Option<CreateInput>,
    sidecars: RestartSidecars,
    gate: RestartGate,
    confirmation_timeout: Duration,
) -> StepResult {
    let _lane = gate.lane.lock().await;
    if gate.is_cancelled() {
        return StepResult::Cancelled;
    }
    let done = match step {
        RestartStep::Cleanup | RestartStep::Clear => {
            match kill_runtime_instance(&grill, &id, confirmation_timeout).await {
                Ok(()) if sidecars.ids.is_empty() => Ok(()),
                // Its network outlived it for its sidecars (#1315); with
                // them gone, asking for the instance again releases it.
                Ok(()) => {
                    match super::sidecars::kill_sidecars(
                        &grill,
                        &sidecars.ids,
                        confirmation_timeout,
                    )
                    .await
                    {
                        Ok(()) => kill_runtime_instance(&grill, &id, confirmation_timeout).await,
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            }
        }
        RestartStep::Start if !sidecars.launches.is_empty() => {
            match super::sidecars::launch_sidecars(
                &grill,
                &sidecars.secrets,
                &sidecars.perimeter,
                &sidecars.app_name,
                &sidecars.namespace,
                &sidecars.launches,
                sidecars.network.as_ref(),
                None,
                &|| gate.is_cancelled(),
            )
            .await
            {
                Ok(()) => match grill.start(&id).await {
                    Ok(()) => {
                        return StepResult::Started(Box::new(
                            LaunchEvidence::read(&grill, &id).await,
                        ));
                    }
                    Err(error) => Err(error.into()),
                },
                Err(failure) => Err((*failure.error).into()),
            }
        }
        RestartStep::Create => match create {
            Some(create) => {
                if let Some(denied) = create.admit(&id, confirmation_timeout).await {
                    return denied;
                }
                match super::launch::create_with_secrets(
                    &grill,
                    &create.secrets,
                    &create.perimeter,
                    super::launch::LaunchTarget {
                        instance_id: &id,
                        app_name: &create.app_name,
                        namespace: &create.namespace,
                    },
                    &create.oci_spec,
                )
                .await
                {
                    Ok(_) => {
                        let retained = if retains_network(create.app_spec.as_ref()) {
                            grill
                                .retain_network_reference(&id)
                                .await
                                .map_err(BunError::from)
                        } else {
                            Ok(None)
                        };
                        let egress = create.egress.resolve(create.app_spec.as_ref()).await;
                        return StepResult::Created {
                            retained,
                            egress: Box::new(egress),
                        };
                    }
                    Err(error) => Err(error.into()),
                }
            }
            None => Err(BunError::DeployFailed {
                app_name: id.0.clone(),
                reason: "restart has no stored OCI spec".into(),
            }),
        },
        RestartStep::Start => match grill.start(&id).await {
            // A re-created container may get a fresh IP and pid.
            Ok(()) => {
                return StepResult::Started(Box::new(LaunchEvidence::read(&grill, &id).await));
            }
            Err(error) => Err(error.into()),
        },
        RestartStep::Refuse => grill.stop(&id).await.map_err(BunError::from),
        // Spawned by `recheck_restart_publication`, never here.
        RestartStep::Publish => Ok(()),
    };
    match done {
        Ok(()) => StepResult::Done,
        Err(error) => StepResult::Failed(error),
    }
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Hand one runtime step of `id`'s restart to a task.
    fn spawn_restart_step(
        &mut self,
        id: InstanceId,
        step: RestartStep,
        launch: Option<RestartLaunch>,
        gate: RestartGate,
    ) {
        let create = match (step, launch.as_ref()) {
            (RestartStep::Create, Some(launch)) => Some(CreateInput {
                oci_spec: launch.oci_spec.clone(),
                // The instance's own version, not a newer one its app may
                // record by now (#2619): its OCI spec is that version's too.
                app_spec: self.launch_spec_of(&id),
                egress: self.egress_resolver(),
                app_name: launch.app_name.clone(),
                namespace: launch.namespace.clone(),
                secrets: self.secret_providers.clone(),
                perimeter: self.published_ports.clone(),
                knobs: self
                    .supervisor
                    .check_runtime_knobs(launch.oci_spec.runtime_knobs.as_ref()),
                host_paths: self.supervisor.host_path_policy(),
            }),
            _ => None,
        };
        if let (RestartStep::Create, Some(launch)) = (step, launch.as_ref()) {
            // An adopted instance took no hold when it first launched.
            self.supervisor
                .hold_workload_cgroup(&launch.app_name, &launch.namespace);
        }
        let sidecars = self.restart_sidecars(&id, step, launch.as_ref());
        let task = self
            .restart_steps
            .spawn(run_step(
                self.supervisor.grill().clone(),
                id.clone(),
                step,
                create,
                sidecars,
                gate.clone(),
                self.stop_confirmation_timeout,
            ))
            .id();
        self.restarts.insert(
            id,
            RestartInFlight {
                step,
                launch,
                gate,
                task,
            },
        );
    }

    /// What `step` of `id`'s restart does to its sidecars (#1120).
    fn restart_sidecars(
        &self,
        id: &InstanceId,
        step: RestartStep,
        launch: Option<&RestartLaunch>,
    ) -> RestartSidecars {
        let ids = self.sidecars.of(id);
        if ids.is_empty() {
            return RestartSidecars {
                ids,
                launches: Vec::new(),
                secrets: Default::default(),
                perimeter: self.published_ports.clone(),
                app_name: String::new(),
                namespace: String::new(),
                network: None,
            };
        }
        let launches = match (step, launch) {
            (RestartStep::Start, Some(launch)) => self.sidecar_launches_of(id, &launch.oci_spec),
            _ => Vec::new(),
        };
        RestartSidecars {
            ids,
            launches,
            secrets: self.secret_providers.clone(),
            perimeter: self.published_ports.clone(),
            app_name: launch.map(|l| l.app_name.clone()).unwrap_or_default(),
            namespace: launch.map(|l| l.namespace.clone()).unwrap_or_default(),
            network: self.sidecar_network(),
        }
    }

    /// Take the restart's Create result again after a short wait, off the
    /// loop, so the turn between Create and Start runs again once the
    /// network reference's journal write may have landed (#1266). A stop or
    /// retirement that takes the instance back meanwhile cancels it as it
    /// would any step.
    fn recheck_restart_create(
        &mut self,
        id: InstanceId,
        launch: RestartLaunch,
        gate: RestartGate,
        retained: Option<NetworkReference>,
        egress: EgressResolution,
    ) {
        let task = self
            .restart_steps
            .spawn(async move {
                tokio::time::sleep(deploy_ops::STILL_RUNNING_RECHECK).await;
                StepResult::Created {
                    retained: Ok(retained),
                    egress: Box::new(egress),
                }
            })
            .id();
        self.restarts.insert(
            id,
            RestartInFlight {
                step: RestartStep::Create,
                launch: Some(launch),
                gate,
                task,
            },
        );
    }

    /// Take the restart's Start result again after a short wait, off the
    /// loop, so the turn after Start runs again once the replacement's
    /// adoption record may have landed (#1853). Everything that turn does
    /// before the record write is safe to repeat.
    fn recheck_restart_start(
        &mut self,
        id: InstanceId,
        launch: RestartLaunch,
        gate: RestartGate,
        evidence: LaunchEvidence,
    ) {
        let task = self
            .restart_steps
            .spawn(async move {
                tokio::time::sleep(deploy_ops::STILL_RUNNING_RECHECK).await;
                StepResult::Started(Box::new(evidence))
            })
            .id();
        self.restarts.insert(
            id,
            RestartInFlight {
                step: RestartStep::Start,
                launch: Some(launch),
                gate,
                task,
            },
        );
    }

    /// Look at a started replacement's publication again after a short
    /// wait, off the loop, once its backend's journal write may have landed
    /// (#1263). A stop or retirement that takes the instance back meanwhile
    /// cancels it as it would any step.
    fn recheck_restart_publication(
        &mut self,
        id: InstanceId,
        launch: RestartLaunch,
        gate: RestartGate,
    ) {
        let task = self
            .restart_steps
            .spawn(async {
                tokio::time::sleep(deploy_ops::STILL_RUNNING_RECHECK).await;
                StepResult::Done
            })
            .id();
        self.restarts.insert(
            id,
            RestartInFlight {
                step: RestartStep::Publish,
                launch: Some(launch),
                gate,
                task,
            },
        );
    }

    /// Whether `id` has a restart step in flight.
    pub(super) fn restarting(&self, id: &InstanceId) -> bool {
        self.restarts.contains_key(id)
    }

    /// Which step of `id`'s restart is in flight, for tests that hand the
    /// loop one step's result at a time.
    #[cfg(test)]
    pub(super) fn restart_step_of(&self, id: &InstanceId) -> Option<RestartStep> {
        self.restarts.get(id).map(|restart| restart.step)
    }

    /// Room for another restart step this tick.
    pub(super) fn restart_capacity_left(&self) -> bool {
        self.restarts.len() < RESTARTS_IN_FLIGHT_LIMIT
    }

    /// Take `id` back from its restart, if one is in flight. The restart
    /// won't touch the runtime again once the step already running is done,
    /// and the caller must wait for that ([`TakenRestart::settle`]) before
    /// it signals the runtime itself.
    pub(super) fn take_back_from_restart(&mut self, id: &InstanceId) -> Option<TakenRestart> {
        // Whatever the restart had launched is no longer its report's to name.
        self.reported_executions.remove(id);
        let restart = self.restarts.get(id)?;
        restart.gate.cancel();
        Some(TakenRestart {
            id: id.clone(),
            gate: restart.gate.clone(),
        })
    }

    /// Take every instance back from its restart, for shutdown.
    pub(super) fn take_back_all_restarts(&mut self) -> Vec<TakenRestart> {
        let ids: Vec<InstanceId> = self.restarts.keys().cloned().collect();
        ids.iter()
            .filter_map(|id| self.take_back_from_restart(id))
            .collect()
    }

    /// Begin cleaning up the runtime a failed restart attempt, or a startup
    /// that never passed its health check, left behind.
    pub(super) async fn begin_restart_cleanup(&mut self, id: InstanceId) {
        self.reported_executions.remove(&id);
        // A sidecar restart still in flight would start its sidecar after
        // the Cleanup step killed it; cancelled, it kills what it started
        // instead, as it does after `observe_app_exit` (#1120, #1999).
        self.sidecars.cancel_relaunches(&id);
        self.spawn_restart_step(id, RestartStep::Cleanup, None, RestartGate::default());
    }

    /// Begin a restart of a Pending instance: kill the predecessor first.
    ///
    /// The predecessor's execution leaves the state reports here. Until the
    /// replacement's own is recorded, a report that can't read the runtime
    /// names none: a fence of the replacement's generation would leave a
    /// backend still named for the predecessor's in the catalogue (#1855).
    pub(super) async fn begin_restart_launch(&mut self, id: InstanceId, launch: RestartLaunch) {
        self.reported_executions.remove(&id);
        self.spawn_restart_step(id, RestartStep::Clear, Some(launch), RestartGate::default());
    }

    /// Apply a finished restart step and start the next one.
    pub(super) async fn finish_restart_step(&mut self, outcome: RestartStepOutcome) {
        let (task, result) = match outcome {
            Ok(finished) => finished,
            Err(error) => (
                error.id(),
                StepResult::Failed(BunError::DeployFailed {
                    app_name: String::new(),
                    reason: format!("restart step task failed: {error}"),
                }),
            ),
        };
        let Some(id) = self
            .restarts
            .iter()
            .find(|(_, restart)| restart.task == task)
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        let Some(restart) = self.restarts.remove(&id) else {
            return;
        };
        // A stop or retirement owns the instance now. It waited for this
        // step before signalling the runtime, and it cleans up what the
        // step made.
        if restart.gate.is_cancelled() || matches!(result, StepResult::Cancelled) {
            return;
        }
        let RestartInFlight {
            step, launch, gate, ..
        } = restart;
        match (step, result, launch) {
            (RestartStep::Cleanup, StepResult::Done, _) => {
                self.restart_after_cleanup(&id).await;
            }
            (RestartStep::Cleanup, StepResult::Failed(error), _) => {
                crate::diag!("bun: failed restart of {id} awaits runtime cleanup: {error}");
            }
            (RestartStep::Clear, StepResult::Done, Some(launch)) => {
                self.restart_after_clear(id, launch, gate).await;
            }
            (RestartStep::Clear, StepResult::Failed(error), _) => {
                crate::diag!("bun: restart of {id} awaits runtime cleanup: {error}");
            }
            (RestartStep::Create, StepResult::Created { retained, egress }, Some(launch)) => {
                self.restart_after_create(id, launch, gate, retained, *egress)
                    .await;
            }
            (RestartStep::Start, StepResult::Started(evidence), Some(launch)) => {
                self.restart_after_start(id, launch, gate, &evidence).await;
            }
            (RestartStep::Publish, StepResult::Done, Some(launch)) => {
                self.publish_restarted_backend(id, launch, gate).await;
            }
            (RestartStep::Create | RestartStep::Start, StepResult::Failed(error), _) => {
                // A binary that's gone fails every attempt the same way, so
                // spending the restart budget on it only hides why (#905).
                match error.launch_problem() {
                    Some(problem) => {
                        self.record_launch_failure(&id, problem.to_string()).await;
                    }
                    None => self.record_failed_restart(&id, &error.to_string()).await,
                }
            }
            (RestartStep::Create, StepResult::Refused(reason), _) => {
                crate::diag!("bun: restart of {id} refused by the node gate: {reason}");
                self.record_launch_failure(&id, reason).await;
            }
            (step, StepResult::Refused(reason), _) => {
                crate::diag!("bun: restart of {id} got a refusal after {step:?}: {reason}");
            }
            (RestartStep::Refuse, StepResult::Done, _) => {
                if let Some(instance) = self.supervisor.get_instance_mut(&id)
                    && let Ok(state) = instance.state.transition_to(ContainerState::Failed)
                {
                    instance.state = state;
                }
            }
            (RestartStep::Publish, StepResult::Failed(error), _) => {
                crate::diag!(
                    "bun: restart of {id} got an unexpected failure looking again: {error}"
                );
            }
            (RestartStep::Refuse, StepResult::Failed(error), _) => {
                // The replacement is created but not stopped. Keep the
                // cleanup owed instead of abandoning it as Failed.
                self.record_failed_restart(
                    &id,
                    &format!("refused restart could not stop its created container: {error}"),
                )
                .await;
            }
            (step, StepResult::Done | StepResult::Created { .. } | StepResult::Started(_), _) => {
                crate::diag!("bun: restart of {id} got an unexpected result after {step:?}");
            }
            (_, StepResult::Cancelled, _) => {}
        }
    }

    /// The loop's step between Cleanup and a new attempt: the failed
    /// attempt's runtime is gone, so the instance may restart again.
    async fn restart_after_cleanup(&mut self, id: &InstanceId) {
        let Some(instance) = self.supervisor.get_instance_mut(id) else {
            return;
        };
        if !instance.retry_pending {
            return;
        }
        let Ok(stopped) = instance.state.transition_to(ContainerState::Stopped) else {
            return;
        };
        instance.state = stopped;
        self.retry_restart(id).await;
    }

    /// The loop's step between Clear and Create: settle the predecessor's
    /// artifacts, then hand the create to a task.
    async fn restart_after_clear(
        &mut self,
        id: InstanceId,
        launch: RestartLaunch,
        gate: RestartGate,
    ) {
        let Some(instance) = self.supervisor.get_instance(&id) else {
            return;
        };
        if instance.state != ContainerState::Pending {
            return;
        }
        if let Err(error) = self.retire_restart_artifacts(&id).await {
            crate::diag!(
                "bun: application restart retains predecessor artifacts for {id}: {error}"
            );
            return;
        }

        if let Some(instance) = self.supervisor.get_instance_mut(&id) {
            match instance.state.transition_to(ContainerState::Preparing) {
                Ok(state) => instance.state = state,
                Err(_) => return,
            }
        }
        self.spawn_restart_step(id, RestartStep::Create, Some(launch), gate);
    }

    /// The loop's step between Create and Start: program the recreated
    /// cgroup's network before anything runs in it.
    async fn restart_after_create(
        &mut self,
        id: InstanceId,
        launch: RestartLaunch,
        gate: RestartGate,
        retained: Result<Option<NetworkReference>, BunError>,
        egress: EgressResolution,
    ) {
        if self
            .supervisor
            .get_instance(&id)
            .is_none_or(|instance| instance.state != ContainerState::Preparing)
        {
            // A reference the step retained for an instance that moved on
            // is handed back, as a refused one is, unless an earlier turn's
            // write recorded it or may be recording it (#1266): then it is
            // the journal's, and only retirement releases it.
            if let Ok(Some(reference)) = retained
                && !self.journal_holds(&reference)
                && !self.reference_write_in_flight(&id)
            {
                self.hand_back_network_reference(reference);
            }
            return;
        }
        // Close the restart window too: the recreated cgroup gets its egress
        // programmed before start (the crash gave the instance a fresh cgroup
        // id). The AppSpec is the one the instance was launched from, the
        // cgroup path from the stored OCI spec. On failure the created container is
        // stopped and the restart refused — fail closed, same as a fresh
        // deploy.
        let restart_spec = self.launch_spec_of(&id);
        let cgroup_path = launch.oci_spec.linux.host_cgroup_path();
        if cgroup_path.is_none()
            && let Ok(Some(reference)) = retained.as_ref()
        {
            // Network preparation needs the cgroup path, so nothing records
            // this hold; give it back rather than leave it untracked.
            self.hand_back_network_reference(reference.clone());
        }
        // What asking again needs, if the reference's journal write
        // outlasts this turn. A failed retain never reaches the journal.
        let again = retained
            .as_ref()
            .ok()
            .map(|retained| (retained.clone(), egress.clone()));
        let restart_egress = match cgroup_path {
            Some(cgroup_path) => {
                self.apply_network_pre_start(
                    &id,
                    &launch.app_name,
                    restart_spec.as_ref(),
                    &cgroup_path,
                    retained,
                    egress,
                )
                .await
            }
            None if (self.supervisor.grill().honours_cgroup_path()
                && !restart_spec
                    .as_ref()
                    .is_some_and(|s| s.exec.is_some() || s.script.is_some()))
                || restart_spec
                    .as_ref()
                    .and_then(|spec| spec.egress.as_ref())
                    .is_some_and(|policy| !policy.allow.is_empty()) =>
            {
                Err(BunError::DeployFailed {
                    app_name: launch.app_name.clone(),
                    reason: "restart has no original cgroup path for network preparation".into(),
                })
            }
            None => Ok(()),
        };
        if let (Err(BunError::StillRunning { .. }), Some((retained, egress))) =
            (&restart_egress, again)
        {
            // The recreated instance's network reference is still being
            // journalled (#1266). It mustn't start before that lands, so ask
            // again shortly, as a deploy worker does, rather than refuse.
            self.recheck_restart_create(id, launch, gate, retained, egress);
            return;
        }
        if let Err(error) = restart_egress {
            crate::diag!("bun: restart of {} refused: {error}", id.0);
            self.spawn_restart_step(id, RestartStep::Refuse, Some(launch), gate);
            return;
        }

        // The durable job permit must precede every retry's start too.
        if let Err(error) = self
            .transition_deploy_state(&id, ContainerState::Starting)
            .await
        {
            self.record_failed_restart(&id, &error.to_string()).await;
            return;
        }
        self.spawn_restart_step(id, RestartStep::Start, Some(launch), gate);
    }

    /// The loop's step after Start: record the replacement for adoption,
    /// stream its logs, then publish its backend. The record write holds the
    /// turn only until its deadline (#1853); while it is in flight the step
    /// looks again after a short wait.
    async fn restart_after_start(
        &mut self,
        id: InstanceId,
        launch: RestartLaunch,
        gate: RestartGate,
        evidence: &LaunchEvidence,
    ) {
        if self
            .supervisor
            .get_instance(&id)
            .is_none_or(|instance| instance.state != ContainerState::Starting)
        {
            return;
        }
        // Its sidecars started again before it did (#1120).
        self.sidecars.started_with(&id);
        if let Err(error) = self.record_launch_execution(&id, &evidence.execution) {
            self.record_failed_restart(&id, &error.to_string()).await;
            return;
        }
        match self.persist_instance_record(&id, evidence).await {
            Ok(()) => {}
            Err(BunError::StillRunning { .. }) => {
                self.recheck_restart_start(id, launch, gate, evidence.clone());
                return;
            }
            Err(error) => {
                self.record_failed_restart(&id, &error.to_string()).await;
                return;
            }
        }
        self.spawn_log_forwarder(&id, &launch.app_name, &launch.namespace);
        if let Some(instance) = self.supervisor.get_instance_mut(&id) {
            instance.container_ip = evidence.container_ip;
        }
        self.publish_restarted_backend(id, launch, gate).await;
    }

    /// Route to a started replacement's address. Its journal write waits
    /// only until the turn's deadline, and a write already in flight isn't
    /// waited for (#1263). Until the journal records the backend the
    /// replacement stays `Starting` and out of `service_map`, and a
    /// `Publish` step looks again after 100 ms.
    async fn publish_restarted_backend(
        &mut self,
        id: InstanceId,
        launch: RestartLaunch,
        gate: RestartGate,
    ) {
        let Some(instance) = self
            .supervisor
            .get_instance(&id)
            .filter(|instance| instance.state == ContainerState::Starting)
        else {
            return;
        };
        let (container_ip, healthy) = (instance.container_ip, instance.health_config.is_none());
        let service_id =
            crate::onion::service_id::ServiceId::new(&launch.namespace, &launch.app_name);
        let mut candidate = self.service_map.clone();
        if let Some(port) = launch.host_port {
            let backend = self.local_backend(&id, &service_id, container_ip, port, healthy);
            if let Err(error) = candidate.add_backend(&service_id, backend) {
                self.record_failed_restart(&id, &error.to_string()).await;
                return;
            }
        }
        // Keep every reader on the confirmed view. A runtime restart can
        // change its address, but does not establish application health.
        let journalled = self
            .journal_publication_within_turn(
                &service_id,
                &candidate,
                LoopBranch::RestartStep,
                "restart_step/landed",
            )
            .await;
        let published = match journalled {
            Ok(discovery_ownership::Landing::InFlight) => {
                self.recheck_restart_publication(id, launch, gate);
                return;
            }
            Ok(discovery_ownership::Landing::Landed) => {
                self.publish_journalled_backends(&service_id, &candidate)
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = published {
            self.record_failed_restart(&id, &error.to_string()).await;
            return;
        }
        self.service_map = candidate;
        self.sync_firewall_ebpf().await;
        self.rebuild_routing_table().await;

        // Starting → HealthWait, then Running if no health checks
        if let Some(instance) = self.supervisor.get_instance_mut(&id) {
            if let Ok(state) = instance.state.transition_to(ContainerState::HealthWait) {
                instance.state = state;
                // Its startup window starts again (#634).
                instance.health_counters.start_startup(Instant::now());
            }
            if instance.health_config.is_none()
                && let Ok(state) = instance.state.transition_to(ContainerState::Running)
            {
                instance.state = state;
                instance.became_ready = true;
            }
        }
    }

    /// Drive every restart step now in flight to its end, the next steps
    /// included, the way the loop's branch would. For tests that drive the
    /// agent without running its loop.
    #[cfg(test)]
    pub(super) async fn settle_restart_steps(&mut self) {
        while let Some(outcome) = self.restart_steps.join_next_with_id().await {
            self.finish_restart_step(outcome).await;
        }
    }
}

/// The last instance each phase of `drive_pending_restarts` handled.
#[derive(Debug, Default)]
pub(super) struct RestartRotation {
    /// Failed restarts whose partial runtime is still being cleaned up.
    pub(super) cleanup: Option<InstanceId>,
    /// Pending instances being started again.
    pub(super) launch: Option<InstanceId>,
}

/// Order `items` by instance id, starting just after `last`, so a tick that
/// runs out of budget part-way through leaves the rest for the next tick.
pub(super) fn rotate_after<T>(
    mut items: Vec<T>,
    last: Option<&InstanceId>,
    id: impl Fn(&T) -> &InstanceId,
) -> Vec<T> {
    items.sort_by(|a, b| id(a).0.cmp(&id(b).0));
    if let Some(last) = last {
        let start = items.partition_point(|item| id(item).0 <= last.0);
        items.rotate_left(start);
    }
    items
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Re-drive instances that are in Pending state after a restart, and
    /// clean up after failed attempts.
    ///
    /// The runtime work (kill, create, start) runs in per-restart tasks
    /// (`restarts`); this only starts them. Each phase handles at least one
    /// instance per tick, then stops once `PENDING_RESTART_TICK_BUDGET` is
    /// spent or `RESTARTS_IN_FLIGHT_LIMIT` restarts are in flight.
    /// `restart_rotation` remembers where it stopped, so every instance gets
    /// its turn.
    pub(super) async fn drive_pending_restarts(&mut self) {
        self.begin_restart_cleanups().await;
        self.begin_restart_launches().await;
    }

    /// Partial startup can have changed the runtime even when its call
    /// failed. Keep ownership until cleanup is observed; then apply the same
    /// budget and backoff as any other failed execution.
    pub(super) async fn begin_restart_cleanups(&mut self) {
        let deadline = tokio::time::Instant::now() + PENDING_RESTART_TICK_BUDGET;
        let retrying: Vec<_> = self
            .supervisor
            .list_instances()
            .iter()
            .filter(|instance| {
                instance.retry_pending
                    && matches!(
                        instance.state,
                        ContainerState::Stopping | ContainerState::Stopped
                    )
                    && !self.restarting(&instance.id)
                    // Deferred, not dropped: it restarts once the restore or
                    // removal ends.
                    && self
                        .volume_maintenance
                        .blocking_start(&instance.namespace, &instance.app_name)
                        .is_none()
            })
            .map(|instance| (instance.id.clone(), instance.state))
            .collect();
        let retrying = rotate_after(retrying, self.restart_rotation.cleanup.as_ref(), |entry| {
            &entry.0
        });
        for (index, (id, state)) in retrying.into_iter().enumerate() {
            if index > 0 && tokio::time::Instant::now() >= deadline {
                break;
            }
            if state == ContainerState::Stopped {
                self.restart_rotation.cleanup = Some(id.clone());
                self.retry_restart(&id).await;
                continue;
            }
            if !self.restart_capacity_left() {
                break;
            }
            self.restart_rotation.cleanup = Some(id.clone());
            match self.poll_instance_withdrawal(&id, self.stop_grace).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    crate::diag!(
                        "bun: failed restart of {id} awaits discovery withdrawal: {error}"
                    );
                    continue;
                }
            }
            self.begin_restart_cleanup(id).await;
        }
    }

    /// Start every pending restart the budget allows. Each begins by killing
    /// what's left of the old container, off the loop. Without that, the
    /// same-id create is rejected (ProcessGrill: stale-Running entry) or
    /// fails (runc/apple: container still exists), leaving the instance
    /// wedged in Preparing and the old process leaked.
    pub(super) async fn begin_restart_launches(&mut self) {
        let deadline = tokio::time::Instant::now() + PENDING_RESTART_TICK_BUDGET;
        let pending_restarts: Vec<(InstanceId, restarts::RestartLaunch)> = self
            .supervisor
            .list_instances()
            .iter()
            .filter(|i| {
                i.state == ContainerState::Pending
                    && i.restart_count > 0
                    && !self.restarting(&i.id)
                    // A sidecar restart still in flight could create a
                    // sidecar after the Clear step killed them (#1120).
                    && !self.sidecars.relaunching(&i.id)
            })
            .filter_map(|i| {
                i.oci_spec.as_ref().map(|spec| {
                    (
                        i.id.clone(),
                        restarts::RestartLaunch {
                            oci_spec: spec.clone(),
                            app_name: i.app_name.clone(),
                            namespace: i.namespace.clone(),
                            host_port: i.host_port,
                        },
                    )
                })
            })
            .collect();
        let pending_restarts = rotate_after(
            pending_restarts,
            self.restart_rotation.launch.as_ref(),
            |entry| &entry.0,
        );

        for (index, (id, launch)) in pending_restarts.into_iter().enumerate() {
            if index > 0 && tokio::time::Instant::now() >= deadline {
                break;
            }
            if !self.restart_capacity_left() {
                break;
            }
            self.restart_rotation.launch = Some(id.clone());
            match self.poll_instance_withdrawal(&id, self.stop_grace).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    crate::diag!("bun: restart of {id} awaits discovery withdrawal: {error}");
                    continue;
                }
            }
            self.begin_restart_launch(id, launch).await;
        }
    }

    /// Whether `id` runs under a writer lease (#2114) that this node's
    /// book won't start it under: its lease ran out on a home cut off from
    /// the leader, or the app failed over elsewhere. Starting it would only
    /// be refused, so it waits, stopped, with its restart still owed, and
    /// starts once a leader grants the lease. Those refusals aren't
    /// restarts: counted as restarts, `relish wtf` called a failover a
    /// crash loop (#3351). The first wait is logged and recorded.
    async fn awaits_writer_lease(&mut self, id: &InstanceId) -> bool {
        let Some(instance) = self.supervisor.get_instance(id) else {
            return false;
        };
        let leased = instance
            .oci_spec
            .as_ref()
            .is_some_and(|spec| spec.writer_lease);
        let refusal = leased.then(|| writer_lease_refusal(id)).flatten();
        let Some(refusal) = refusal else {
            self.writer_lease_waits.remove(id);
            return false;
        };
        let (app, namespace) = (instance.app_name.clone(), instance.namespace.clone());
        let created_at = instance.created_at;
        if self.writer_lease_waits.get(id) == Some(&created_at) {
            return true;
        }
        // Notes of instances gone since, retired mid-wait, go first.
        let supervisor = &self.supervisor;
        self.writer_lease_waits.retain(|waiting, created| {
            supervisor
                .get_instance(waiting)
                .is_some_and(|instance| instance.created_at == *created)
        });
        self.writer_lease_waits.insert(id.clone(), created_at);
        // #3351: a restart waits for the leader to grant its writer lease.
        crate::diag!("bun: {id} waits for a writer lease to start again: {refusal}");
        let decision = crate::bun::decisions::Decision::new("restart.awaits_writer_lease")
            .with("instance", &id.0)
            .with("refusal", refusal.to_string());
        self.record_decision(
            crate::bun::events::EventKind::Stop,
            crate::bun::events::EventSeverity::Warning,
            Some(app),
            Some(namespace),
            format!(
                "instance {id} isn't started again until a leader grants its writer lease: \
                 {refusal}"
            ),
            decision,
        )
        .await;
        true
    }

    /// Move a Stopped instance whose execution failed back to Pending, if
    /// its restart budget and backoff allow, and a writer lease it runs
    /// under lets it start.
    pub(super) async fn retry_restart(&mut self, id: &InstanceId) {
        if self.awaits_writer_lease(id).await {
            return;
        }
        // A restart for a missing identity carries the probe evidence, so an
        // operator can tell a signer outage from a wrong probe. It is read
        // here because the restart resets the counters.
        let probe_evidence = self
            .supervisor
            .get_instance(id)
            .filter(|instance| instance.restart_cause == Some(RestartCause::IdentityMissing))
            .map(super::health_checks::health_evidence)
            .unwrap_or_default();
        // LOOP-INLINE: in-memory lock, no I/O
        match self.supervisor.maybe_restart(id, Instant::now()).await {
            Ok(true) => {
                let Some(instance) = self.supervisor.get_instance_mut(id) else {
                    return;
                };
                // Only an exit or a failed start sets `retry_pending`, and
                // each names itself; an unnamed stop is taken as an exit.
                let cause = instance
                    .restart_cause
                    .take()
                    .unwrap_or(RestartCause::ProcessExited);
                let rule = match cause {
                    RestartCause::ProcessExited => "restart.process_exited",
                    RestartCause::StartFailed => "restart.start_failed",
                    RestartCause::IdentityMissing => "restart.identity_missing",
                    // `maybe_restart` marks a never-healthy instance Failed
                    // instead of restarting it, so none gets here.
                    RestartCause::NeverHealthy => return,
                };
                // Its process was running all along, so an earlier exit
                // isn't why it starts again.
                if cause == RestartCause::IdentityMissing {
                    instance.last_exit = None;
                }
                let exit = instance.last_exit;
                let mut decision = crate::bun::restart::restart_decision(
                    rule,
                    &id.0,
                    instance.restart_count,
                    &instance.restart_policy,
                );
                for (key, value) in probe_evidence
                    .into_iter()
                    .filter(|(key, _)| *key != "threshold")
                {
                    decision = decision.with(key, value);
                }
                if let Some(code) = exit.and_then(|exit| exit.code) {
                    decision = decision.with("exit_code", code);
                }
                let after = exit.map_or_else(String::new, |exit| format!(" after it {exit}"));
                let (app, namespace, attempt) = (
                    instance.app_name.clone(),
                    instance.namespace.clone(),
                    instance.restart_count,
                );
                self.record_decision(
                    crate::bun::events::EventKind::Restart,
                    crate::bun::events::EventSeverity::Warning,
                    Some(app),
                    Some(namespace),
                    format!("instance {id} restarted (attempt {attempt}){after}"),
                    decision,
                )
                .await;
            }
            Ok(false) => {}
            Err(BunError::RestartLimitExceeded { .. }) => {
                if let Some(instance) = self.supervisor.get_instance_mut(id)
                    && let Ok(failed) = instance.state.transition_to(ContainerState::Failed)
                {
                    instance.state = failed;
                    instance.retry_pending = false;
                    instance.restart_cause = None;
                }
                if let Some(instance) = self.supervisor.get_instance(id) {
                    let decision = crate::bun::decisions::Decision::new("restart.budget_exhausted")
                        .with("instance", &id.0)
                        .with("attempts", instance.restart_count)
                        .with(
                            "restart_limit",
                            crate::bun::restart::restart_limit(&instance.restart_policy),
                        );
                    self.record_decision(
                        crate::bun::events::EventKind::JobFailed,
                        crate::bun::events::EventSeverity::Warning,
                        Some(instance.app_name.clone()),
                        Some(instance.namespace.clone()),
                        format!(
                            "workload {} exhausted its restart budget",
                            instance.app_name
                        ),
                        decision,
                    )
                    .await;
                }
            }
            Err(error) => crate::diag!("bun: cannot retry {id}: {error}"),
        }
    }

    /// Run one tick's restart work to completion, runtime steps included,
    /// the way the old inline restart did, and give each restarted
    /// instance's TCP check its first probe (`settle_tcp_checks`). For tests
    /// that drive the agent without running its loop.
    #[cfg(test)]
    pub(super) async fn drive_pending_restarts_to_completion(&mut self) {
        self.begin_restart_cleanups().await;
        self.settle_restart_steps().await;
        self.begin_restart_launches().await;
        self.settle_restart_steps().await;
        self.settle_tcp_checks().await;
    }

    /// Retain a partially created runtime for observed cleanup and bounded retry.
    pub(super) async fn record_failed_restart(&mut self, id: &InstanceId, reason: &str) {
        if let Some(instance) = self.supervisor.get_instance_mut(id)
            && let Ok(stopping) = instance.state.transition_to(ContainerState::Stopping)
        {
            instance.state = stopping;
            instance.retry_pending = true;
            instance.restart_cause = Some(RestartCause::StartFailed);
        }
        if let Some(instance) = self.supervisor.get_instance(id) {
            self.record_event(
                crate::bun::events::EventKind::Restart,
                crate::bun::events::EventSeverity::Warning,
                Some(instance.app_name.clone()),
                Some(instance.namespace.clone()),
                format!("restart of {id} failed and awaits cleanup: {reason}"),
            )
            .await;
        }
    }
}

/// Why this node's lease book won't start `id`, a replica under a writer
/// lease, now; `None` if it would.
fn writer_lease_refusal(id: &InstanceId) -> Option<String> {
    let Some(identity) = crate::grill::InstanceIdentity::parse(&id.0) else {
        return Some("a workload under a writer lease needs a replica's instance id".into());
    };
    let replica = crate::moves::Replica {
        app: crate::meat::types::AppId::new(&identity.app, &identity.namespace),
        ordinal: identity.ordinal,
    };
    crate::moves::writer_lease::book()
        .start_lease(&replica, crate::onion::lease::boot_clock_ns())
        .err()
        .map(|refusal| refusal.to_string())
}
