//! Health on the loop: the probes each tick runs, what their results do to
//! an instance, and the exits the tick notices.

use super::discovery_ownership::{Landing, WriteOwner};
use super::*;
use crate::bun::restart::{EXITED_BEFORE_READY, ProcessExit};

/// What [`BunAgent::publish_instance_health`] did with an instance's health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HealthPublication {
    /// The service map already says it, or the instance isn't routable.
    Current,
    /// Journalled and installed in this turn.
    Published,
    /// Not installed in this turn. Either a discovery journal write was
    /// already in flight off the loop, so publishing would have waited for
    /// it (#1100), or this publication's own write outlasted the turn's
    /// runtime budget and goes on off the loop (#1255). `service_map` is
    /// unchanged until the write lands, so nothing restarts meanwhile.
    Deferred,
}

/// A health publication whose journal write outlasted its turn: what to
/// install once the write lands (#1255).
#[derive(Debug, Clone)]
pub(super) struct HealthWrite {
    instance_id: InstanceId,
    /// The registration the probe was for; a replaced instance's next
    /// probe publishes afresh.
    created_at: Instant,
    service: crate::onion::service_id::ServiceId,
    healthy: bool,
}

/// The health wait a deploy gets when its `health_timeout` is too large to
/// add to the clock: the most config accepts.
const HEALTH_WAIT_FALLBACK: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// How long a deploy waits for one replacement to become ready, and what
/// makes it give up sooner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HealthGate {
    /// The longest it waits.
    pub(super) wait: std::time::Duration,
    /// Failed probes in a row that end the wait early (`[deploy]
    /// max_failed_probes`).
    pub(super) max_failed_probes: Option<u32>,
}

impl HealthGate {
    /// The gate for rolling `spec` out.
    pub(super) fn rollout(spec: &AppSpec) -> Self {
        Self {
            wait: super::deploy_worker::effective_health_wait(spec),
            max_failed_probes: spec
                .deploy
                .as_ref()
                .and_then(|deploy| deploy.max_failed_probes),
        }
    }

    /// The gate for bringing `spec` back after a failed rollout. It never
    /// gives up early: that would leave the app short of the version that
    /// worked.
    pub(super) fn restore(spec: &AppSpec) -> Self {
        Self {
            max_failed_probes: None,
            ..Self::rollout(spec)
        }
    }
}

/// Wait for a replacement instance to become healthy, on the deploy worker
/// (M5): first for the runtime to report `Running`, then — when the app
/// declares a health check — for the HTTP probe itself to pass
/// `threshold_healthy` consecutive times.
///
/// The old wait stopped at `Running`, the runtime's "process alive" view. A
/// version that started but failed its probe was announced healthy, published
/// as a routable backend, and allowed to replace instances that were
/// genuinely serving; its first real probe only ran after the deploy
/// finalised. Apps without a health check keep the `Running`-only wait.
///
/// Probes use the same config as steady-state monitoring afterwards
/// (`HealthCheckConfig::from_spec` on the spec's container port, probed at
/// `probe_host`), honouring `initial_delay` and re-probing at `interval`
/// capped to 500 ms — a deploy gate wants responsiveness, not the
/// steady-state cadence — all bounded by the deploy's `health_timeout`
/// deadline. Returns the failure message for the deploy's error event.
///
/// A replacement whose process exits fails at once, whatever its exit code
/// (#3444). Nothing restarts it until its rollout is over, so it can't
/// become ready however long the gate waits.
///
/// An app that sets `[deploy] max_failed_probes` fails sooner, after that
/// many failed probes in a row. Each failed probe is noted to the agent loop
/// through `notes`, so the instance's status says what's failing while the
/// deploy still waits (#3375).
pub(super) async fn wait_instance_healthy<G: Grill>(
    grill: &G,
    id: &InstanceId,
    spec: &AppSpec,
    container_ip: Option<std::net::Ipv4Addr>,
    gate: HealthGate,
    notes: Option<&DeployOps>,
) -> Result<(), String> {
    let exited = |exit: ProcessExit| {
        Err(format!(
            "{} {exit}{EXITED_BEFORE_READY}, rolling back",
            id.0
        ))
    };
    tokio::select! {
        // The exit first: a probe may be answered by something else that
        // listens on the port.
        biased;
        exit = watch_for_exit(grill, id) => exited(exit),
        outcome = probe_until_healthy(grill, id, spec, container_ip, gate, notes) => {
            // An exec probe of a process that has just gone fails before the
            // watch looks again. The exit is the reason, not the probe.
            let Err(why) = outcome else {
                return Ok(());
            };
            // The gate's time may be up, so a runtime that hangs here is
            // left behind rather than waited for.
            answered_exit(grill, id).await.map_or(Err(why), exited)
        }
    }
}

/// How often the gate asks whether its replacement's process is still there:
/// as often as it probes the network. Each ask is a few small reads, never a
/// `runc` process once the launcher's pid is known.
const EXIT_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// How long the gate waits for the runtime to say how a process that's gone
/// ended, once there's nothing else to wait for.
const EXIT_ANSWER_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Wait until `id`'s process has exited. A runtime that doesn't answer isn't
/// an exit: it's asked again. One that hangs is asked once, and holds up
/// neither the probes nor the deploy.
async fn watch_for_exit<G: Grill>(grill: &G, id: &InstanceId) -> ProcessExit {
    loop {
        if let Some(exit) = process_exit(grill, id).await {
            return exit;
        }
        tokio::time::sleep(EXIT_WATCH_INTERVAL).await;
    }
}

/// How `id`'s process ended, or `None` while it runs or when the runtime
/// doesn't answer.
pub(super) async fn process_exit<G: Grill>(grill: &G, id: &InstanceId) -> Option<ProcessExit> {
    if !matches!(grill.has_exited(id).await, Ok(true)) {
        return None;
    }
    // It has exited, whether or not the runtime says with which code.
    let code = tokio::time::timeout(EXIT_ANSWER_LIMIT / 2, grill.exit_code(id)).await;
    Some(ProcessExit {
        code: code.ok().and_then(Result::ok).flatten(),
    })
}

/// [`process_exit`], for a caller with more to do than wait: a runtime that
/// hasn't answered in [`EXIT_ANSWER_LIMIT`] hasn't said that it exited.
pub(super) async fn answered_exit<G: Grill>(grill: &G, id: &InstanceId) -> Option<ProcessExit> {
    tokio::time::timeout(EXIT_ANSWER_LIMIT, process_exit(grill, id))
        .await
        .ok()
        .flatten()
}

/// Why a rollout can't go on, if one of the replacements that `passed` their
/// gates has exited since (#3451). Nothing restarts it until its rollout is
/// over, so it's as dead as one that exits before it's ready.
pub(super) async fn exited_since_ready<G: Grill>(
    grill: &G,
    passed: &[InstanceId],
) -> Option<String> {
    let exits = passed
        .iter()
        .map(|id| async move { Some(exited_after_ready(id, answered_exit(grill, id).await?)) });
    futures_util::future::join_all(exits)
        .await
        .into_iter()
        .flatten()
        .next()
}

/// Wait until one of the replacements that `passed` exits, and say so as
/// [`exited_since_ready`] does. With none it waits for ever.
pub(super) async fn watch_passed<G: Grill>(grill: &G, passed: &[InstanceId]) -> String {
    let mut watches: futures_util::stream::FuturesUnordered<_> = passed
        .iter()
        .map(|id| async move { exited_after_ready(id, watch_for_exit(grill, id).await) })
        .collect();
    match futures_util::StreamExt::next(&mut watches).await {
        Some(why) => why,
        None => std::future::pending().await,
    }
}

fn exited_after_ready(id: &InstanceId, exit: ProcessExit) -> String {
    format!("{id} {exit} after it was ready, before its rollout finished, rolling back")
}

/// [`wait_instance_healthy`]'s probes, which know nothing of an exit.
async fn probe_until_healthy<G: Grill>(
    grill: &G,
    id: &InstanceId,
    spec: &AppSpec,
    container_ip: Option<std::net::Ipv4Addr>,
    gate: HealthGate,
    notes: Option<&DeployOps>,
) -> Result<(), String> {
    let wait = gate.wait;
    // `Instant + Duration` panics when the sum doesn't fit the clock
    // (#2378). Config caps `health_timeout` at a day, so a wait too large
    // to add gets that day.
    let now = std::time::Instant::now();
    let deadline = now
        .checked_add(wait)
        .or_else(|| now.checked_add(HEALTH_WAIT_FALLBACK))
        .unwrap_or(now);
    let mut state = grill.state(id).await;
    while std::time::Instant::now() < deadline
        && !matches!(state, Ok(crate::grill::state::ContainerState::Running))
    {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        state = grill.state(id).await;
    }
    match state {
        Ok(crate::grill::state::ContainerState::Running) => {}
        Ok(state) => {
            return Err(format!(
                "{} not healthy (state: {state}), rolling back",
                id.0
            ));
        }
        Err(_) => return Err(format!("{} state unknown, rolling back", id.0)),
    }

    let Some(config) = crate::bun::health::HealthCheckConfig::for_app(spec) else {
        return Ok(());
    };

    let host = probe_host(container_ip);
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    tokio::time::sleep(config.initial_delay.min(remaining)).await;
    let mut consecutive = 0u32;
    let mut check = crate::bun::health::RolloutCheck {
        probe: config.kind.to_string(),
        since: now,
        limit: wait,
        max_failed_probes: gate.max_failed_probes,
        failed_probes: 0,
        failing_since: None,
        last_failure: None,
    };
    if let Some(ops) = notes {
        ops.note_rollout_check(id, &check);
    }
    // At least one probe runs even if `initial_delay` consumed the deadline,
    // so a tight `health_timeout` degrades to a single-shot check rather than
    // failing without ever asking the app.
    let mut target = crate::bun::probe::ProbeTarget {
        grill,
        instance: id,
        host: &host,
        exec_slots: crate::bun::probe::exec_probe_slots(),
        slot_patience: std::time::Duration::ZERO,
    };
    // A deploy gate wants responsiveness, so network probes repeat at up to
    // 500 ms. An exec probe is a process, so it keeps its own interval: a
    // process every 500 ms per replacement is a cost the node pays in the
    // busiest minute it has.
    let cadence = match config.kind {
        crate::bun::health::ProbeKind::Exec { .. } => config.interval,
        _ => config.interval.min(std::time::Duration::from_millis(500)),
    };
    loop {
        // A probe waits for its exec slots no longer than the gate has
        // left (review of #2958): a slot another app holds can't stretch a
        // deploy past its bound. One that can't get a slot in time fails
        // the gate like the app not answering.
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        target.slot_patience = remaining;
        let failure = match crate::bun::probe::probe_instance(&config, &target).await {
            Ok(report) => report.failure(),
            Err(crate::bun::probe::ProbeError::Exec(reason)) => {
                return Err(format!(
                    "{} failed its health check ({reason}), rolling back",
                    id.0
                ));
            }
            Err(error) => return Err(format!("{}: {error}", id.0)),
        };
        let probed_at = std::time::Instant::now();
        check.record(failure, probed_at);
        if let Some(ops) = notes {
            ops.note_rollout_check(id, &check);
        }
        let Some(why) = &check.last_failure else {
            consecutive += 1;
            if consecutive >= config.threshold_healthy {
                return Ok(());
            }
            if probed_at >= deadline {
                return Err(format!(
                    "{} passed its health check only {consecutive} of the {} times in a row it \
                     needs ({} at {host}), rolling back",
                    id.0, config.threshold_healthy, config.kind
                ));
            }
            tokio::time::sleep(cadence.min(deadline.saturating_duration_since(probed_at))).await;
            continue;
        };
        consecutive = 0;
        if check.gives_up() {
            return Err(format!(
                "{} failed its health check {} times in a row, its max_failed_probes ({why}, {} \
                 at {host}), rolling back",
                id.0, check.failed_probes, config.kind
            ));
        }
        if probed_at >= deadline {
            return Err(format!(
                "{} failed its health check ({why}, {} at {host}), rolling back",
                id.0, config.kind
            ));
        }
        tokio::time::sleep(
            cadence.min(deadline.saturating_duration_since(std::time::Instant::now())),
        )
        .await;
    }
}

/// The state `instance_id` is in, if the supervisor knows it.
fn instance_state<G: Grill>(
    supervisor: &crate::bun::supervisor::WorkloadSupervisor<G>,
    instance_id: &InstanceId,
) -> Option<ContainerState> {
    supervisor
        .get_instance(instance_id)
        .map(|instance| instance.state)
}

/// The address to probe an instance's health check at.
///
/// A container with its own IP (runc/apple per-container netns) is probed at
/// that IP; ProcessGrill shares the host network, so it falls back to loopback.
/// Previously hardcoded to loopback, which flapped every runc app unhealthy.
pub(super) fn probe_host(container_ip: Option<std::net::Ipv4Addr>) -> String {
    container_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Run any due health checks.
    pub(super) async fn run_health_checks(&mut self) {
        let now = Instant::now();
        let mut due = Vec::new();
        while let Some(check) = self.supervisor.health_checker_mut().pop_due(now) {
            due.push(check);
        }
        for (instance_id, config) in due {
            let Some(instance) = self.supervisor.get_instance(&instance_id) else {
                continue;
            };
            // A check is registered before its process starts. One that falls
            // due while the instance is still on its way up is looked at
            // again next tick, so its first probe comes as soon as it starts
            // rather than a whole interval later (#634: every app with a
            // `port` is probed now).
            if matches!(
                instance.state,
                ContainerState::Pending
                    | ContainerState::Preparing
                    | ContainerState::Initialising
                    | ContainerState::Starting
            ) {
                self.supervisor
                    .health_checker_mut()
                    .schedule_at(instance_id, now + HEALTH_TICK_INTERVAL);
                continue;
            }
            if !matches!(
                instance.state,
                ContainerState::HealthWait | ContainerState::Running | ContainerState::Unhealthy
            ) || !self.health_inflight.insert(instance_id.clone())
            {
                self.supervisor
                    .health_checker_mut()
                    .schedule_next(instance_id, now);
                continue;
            }
            let host = probe_host(instance.container_ip);
            let created_at = instance.created_at;
            let results = self.deploy_ops_tx.clone();
            let shutdown = self.shutdown.clone();
            let grill = self.supervisor.grill().clone();
            // The probe runs in its own task and reports back over the
            // deploy-op channel: the turn only processes results, and never
            // waits on a connection, a process or a free exec slot.
            tokio::spawn(async move {
                // A steady probe waits at most one interval for its exec
                // slots; the next one is due by then anyway.
                let target = crate::bun::probe::ProbeTarget {
                    grill: &grill,
                    instance: &instance_id,
                    host: &host,
                    exec_slots: crate::bun::probe::exec_probe_slots(),
                    slot_patience: config.interval,
                };
                let report = tokio::select! {
                    _ = shutdown.cancelled() => return,
                    report = crate::bun::probe::probe_instance(&config, &target) => report,
                };
                let result = DeployOp::HealthProbeResult {
                    instance_id,
                    created_at,
                    report,
                };
                tokio::select! {
                    _ = shutdown.cancelled() => {},
                    _ = results.send(result) => {},
                }
            });
        }
    }

    /// Probe, for real, every starting instance whose check is a TCP
    /// connect, and apply the result, as the next health tick would. For
    /// tests that drive the agent without running its loop: an instance
    /// whose app listens on its port (#634) is ready afterwards, and one
    /// whose port nothing listens on is still starting. An instance with
    /// an address of its own isn't on this host, so it's left for the test
    /// to deliver its probe's result.
    #[cfg(test)]
    pub(super) async fn settle_tcp_checks(&mut self) {
        let starting: Vec<(
            InstanceId,
            Instant,
            crate::bun::health::HealthCheckConfig,
            String,
        )> = self
            .supervisor
            .list_instances()
            .into_iter()
            .filter(|instance| {
                instance.state == ContainerState::HealthWait && instance.container_ip.is_none()
            })
            .filter_map(|instance| {
                let config = instance.health_config.clone()?;
                matches!(config.kind, crate::bun::health::ProbeKind::Tcp { .. }).then(|| {
                    (
                        instance.id.clone(),
                        instance.created_at,
                        config,
                        probe_host(None),
                    )
                })
            })
            .collect();
        for (id, created_at, config, host) in starting {
            let status = crate::bun::probe::probe(&config, &host).await;
            self.complete_health_probe(id, created_at, status).await;
        }
    }

    /// Apply one network probe's result to its instance. For tests that
    /// deliver results without an exec probe's output.
    #[cfg(test)]
    pub(super) async fn complete_health_probe(
        &mut self,
        instance_id: InstanceId,
        created_at: Instant,
        status: Result<crate::bun::health::HealthStatus, crate::bun::probe::ProbeError>,
    ) {
        self.complete_probe(instance_id, created_at, status.map(Into::into))
            .await;
    }

    /// Apply one probe's result to its instance: [`Self::complete_health_probe`]
    /// with what an exec probe's command said, kept as evidence.
    pub(super) async fn complete_probe(
        &mut self,
        instance_id: InstanceId,
        created_at: Instant,
        report: Result<crate::bun::probe::ProbeReport, crate::bun::probe::ProbeError>,
    ) {
        self.health_inflight.remove(&instance_id);
        let now = Instant::now();
        let Some(instance) = self.supervisor.get_instance(&instance_id) else {
            return;
        };
        // A newer registration owns the cadence of a replaced instance.
        if instance.created_at != created_at {
            return;
        }
        if !matches!(
            instance.state,
            ContainerState::HealthWait | ContainerState::Running | ContainerState::Unhealthy
        ) {
            // The instance left the probed states while this probe was in
            // flight (killed, restarting). Discard the result but keep its
            // cadence, as `run_health_checks` does for a skipped check: a
            // restart reuses this registration, so dropping it here would
            // leave the restarted instance in HealthWait with no probes.
            self.supervisor
                .health_checker_mut()
                .schedule_next(instance_id, now);
            return;
        }
        // A probe that couldn't run says nothing about what the command
        // prints, so it clears the last output rather than leave a stale one
        // as evidence (review of #2958).
        if let Some(instance) = self.supervisor.get_instance_mut(&instance_id) {
            let ran = report.as_ref().ok();
            instance.health_counters.last_probe_output =
                ran.and_then(|report| report.output.clone());
            instance.health_counters.last_http_status = ran.and_then(|report| report.http_status);
        }
        // A probe that couldn't run isn't the app's failure, but it still
        // moves the startup and restart clocks, so a spec no probe can run
        // doesn't leave the instance starting for ever.
        let before = instance_state(&self.supervisor, &instance_id);
        let transition = match report {
            Ok(report) => self
                .supervisor
                .process_health_result(&instance_id, report.status, now),
            Err(error) => {
                crate::diag!("bun: {}: {error}", instance_id.0);
                self.supervisor
                    .process_probe_error(&instance_id, &error.to_string(), now)
            }
        };

        if let Ok(Some(ContainerState::Stopping)) = transition {
            if self.awaits_workload_identity(&instance_id) {
                self.restart_for_missing_identity(&instance_id);
            } else {
                self.record_never_healthy(&instance_id).await;
            }
        }
        if let Ok(Some(next @ (ContainerState::Unhealthy | ContainerState::Running))) = transition
            && matches!(
                before,
                Some(ContainerState::Running | ContainerState::Unhealthy)
            )
        {
            self.record_readiness_change(&instance_id, next, now).await;
        }
        // Retry publication even when health state already changed on an earlier
        // probe. A refused or deferred withdrawal must not advance the restart
        // state machine.
        match self.publish_instance_health(&instance_id).await {
            Ok(HealthPublication::Current | HealthPublication::Published) => {}
            Ok(HealthPublication::Deferred) => {
                self.supervisor
                    .health_checker_mut()
                    .schedule_next(instance_id, now);
                return;
            }
            Err(error) => {
                crate::diag!("bun: {error}");
                self.supervisor
                    .health_checker_mut()
                    .schedule_next(instance_id, now);
                return;
            }
        }

        // A later probe can complete publication that the transition probe
        // failed. Withdrawal comes first; the restart waits until the
        // instance has been not ready for `restart_after` (#634).
        self.restart_published_unhealthy(&instance_id, now).await;

        self.supervisor
            .health_checker_mut()
            .schedule_next(instance_id, now);
    }

    /// Record a ready instance's withdrawal (`health.not_ready`) or a
    /// not-ready one's return (`health.ready`) (#634).
    ///
    /// Rate-limited per instance, so a flapping app doesn't flood the event
    /// log: only the first [`FLAPPING_WITHDRAWALS_PER_HOUR`] withdrawals in
    /// an hour, and the returns after them, are recorded. The withdrawal
    /// that reaches the limit records `health.flapping` instead, and the
    /// rest are left to `relish wtf` and the instance's status.
    ///
    /// [`FLAPPING_WITHDRAWALS_PER_HOUR`]: crate::bun::health::FLAPPING_WITHDRAWALS_PER_HOUR
    async fn record_readiness_change(
        &self,
        instance_id: &InstanceId,
        now_state: ContainerState,
        now: Instant,
    ) {
        use crate::bun::health::FLAPPING_WITHDRAWALS_PER_HOUR;
        let Some(instance) = self.supervisor.get_instance(instance_id) else {
            return;
        };
        let withdrawals = instance.health_counters.withdrawals_in_the_last_hour(now);
        let (rule, severity, message) = match now_state {
            ContainerState::Unhealthy if withdrawals < FLAPPING_WITHDRAWALS_PER_HOUR => (
                "health.not_ready",
                crate::bun::events::EventSeverity::Warning,
                format!(
                    "instance {} is not ready: withdrawn from service; {}",
                    instance_id.0,
                    match instance
                        .health_config
                        .as_ref()
                        .and_then(|config| config.restart_after)
                    {
                        Some(after) => format!(
                            "restarted unless it's ready again within {}s",
                            after.as_secs()
                        ),
                        None => "it won't be restarted (restart = false)".to_string(),
                    }
                ),
            ),
            ContainerState::Unhealthy if withdrawals == FLAPPING_WITHDRAWALS_PER_HOUR => (
                "health.flapping",
                crate::bun::events::EventSeverity::Warning,
                format!(
                    "instance {} was withdrawn {withdrawals} times in the last hour without a \
                     restart; further withdrawals aren't recorded as events this hour",
                    instance_id.0
                ),
            ),
            ContainerState::Running if withdrawals < FLAPPING_WITHDRAWALS_PER_HOUR => (
                "health.ready",
                crate::bun::events::EventSeverity::Info,
                format!(
                    "instance {} is ready again: back in service, not restarted",
                    instance_id.0
                ),
            ),
            _ => return,
        };
        let mut decision =
            crate::bun::decisions::Decision::new(rule).with("instance", &instance_id.0);
        for (key, value) in health_evidence(instance) {
            decision = decision.with(key, value);
        }
        decision = decision.with("withdrawals_last_hour", withdrawals.to_string());
        self.record_decision(
            crate::bun::events::EventKind::Health,
            severity,
            Some(instance.app_name.clone()),
            Some(instance.namespace.clone()),
            message,
            decision,
        )
        .await;
    }

    /// Restart a not-ready instance whose withdrawal is published, once it
    /// has been not ready for its `restart_after` (#634).
    async fn restart_published_unhealthy(&mut self, instance_id: &InstanceId, now: Instant) {
        if !self.supervisor.health_restart_due(instance_id, now) {
            return;
        }
        // The probe evidence is read before the restart, which resets the
        // counters.
        let Some(probe) = self
            .supervisor
            .get_instance(instance_id)
            .map(|instance| restart_evidence(instance, now))
        else {
            return;
        };
        // LOOP-INLINE: in-memory lock, no I/O
        if self
            .supervisor
            .maybe_restart(instance_id, now)
            .await
            .unwrap_or(false)
            && let Some(instance) = self.supervisor.get_instance(instance_id)
        {
            let mut decision = crate::bun::restart::restart_decision(
                "restart.health_failed",
                &instance_id.0,
                instance.restart_count,
                &instance.restart_policy,
            );
            for (key, value) in probe {
                decision = decision.with(key, value);
            }
            self.record_decision(
                crate::bun::events::EventKind::Restart,
                crate::bun::events::EventSeverity::Warning,
                Some(instance.app_name.clone()),
                Some(instance.namespace.clone()),
                format!(
                    "instance {} restarted (attempt {})",
                    instance_id.0, instance.restart_count
                ),
                decision,
            )
            .await;
        }
    }

    /// Whether `instance_id` still has no workload identity in a cluster
    /// that issues them: the leader hasn't signed its CSR yet.
    fn awaits_workload_identity(&self, instance_id: &InstanceId) -> bool {
        let issues_identities = self
            .cluster
            .as_ref()
            .is_some_and(|cluster| cluster.council.is_some());
        issues_identities
            && self
                .supervisor
                .get_instance(instance_id)
                .is_some_and(|instance| instance.identity.is_none())
    }

    /// Restart a never-healthy instance that has no identity yet, instead
    /// of failing it (#2756). The app may be waiting for its certificate
    /// before it serves its health check, so its probe says nothing about
    /// the probe itself. Its restart is recorded when it runs, under its
    /// restart policy and back-off, and the rotation tick keeps retrying the
    /// identity meanwhile.
    fn restart_for_missing_identity(&mut self, instance_id: &InstanceId) {
        if let Some(instance) = self.supervisor.get_instance_mut(instance_id) {
            instance.restart_cause = Some(crate::bun::restart::RestartCause::IdentityMissing);
            crate::diag!(
                "bun: {instance_id} never passed its health check and has no workload \
                 identity yet; restarting it, not failing it"
            );
        }
    }

    /// Record that `instance_id` never passed its health check during its
    /// startup grace, so the node is stopping it and will mark it failed
    /// without restarting it.
    async fn record_never_healthy(&self, instance_id: &InstanceId) {
        let Some(instance) = self.supervisor.get_instance(instance_id) else {
            return;
        };
        let mut decision = crate::bun::decisions::Decision::new("restart.never_healthy")
            .with("instance", &instance_id.0);
        for (key, value) in health_evidence(instance)
            .into_iter()
            .filter(|(key, _)| *key != "threshold")
        {
            decision = decision.with(key, value);
        }
        if let Some(config) = &instance.health_config {
            decision = decision.with(
                "startup_timeout_seconds",
                config.startup_timeout.as_secs().to_string(),
            );
        }
        let failures = instance.health_counters.consecutive_unhealthy;
        self.record_decision(
            crate::bun::events::EventKind::Health,
            crate::bun::events::EventSeverity::Warning,
            Some(instance.app_name.clone()),
            Some(instance.namespace.clone()),
            format!(
                "instance {} never passed its health check within its startup_timeout \
                 ({failures} probes failed in a row); stopping it and marking it failed",
                instance_id.0
            ),
            decision,
        )
        .await;
    }

    /// Confirm health publication before routing changes or automatic restart.
    pub(super) async fn publish_instance_health(
        &mut self,
        id: &InstanceId,
    ) -> Result<HealthPublication, BunError> {
        let instance =
            self.supervisor
                .get_instance(id)
                .ok_or_else(|| BunError::InstanceNotFound {
                    instance_id: id.clone(),
                })?;
        if instance.host_port.is_none() {
            return Ok(HealthPublication::Current);
        }
        let service =
            crate::onion::service_id::ServiceId::new(&instance.namespace, &instance.app_name);
        let healthy = instance.state == ContainerState::Running;
        // `service_map` changes only after a successful publication, so a
        // failed attempt still differs here and the next probe retries it.
        let published = self
            .service_map
            .resolve(&service)
            .and_then(|entry| {
                entry
                    .backends
                    .iter()
                    .find(|backend| backend.instance_id == id.0)
            })
            .is_some_and(|backend| backend.healthy == healthy);
        if published {
            return Ok(HealthPublication::Current);
        }
        // Journalling waits for a write a consumer step left in flight, which
        // held a turn for 5 s on a busy disk (#1100). The next probe retries.
        if self.discovery_write_in_flight() {
            return Ok(HealthPublication::Deferred);
        }
        let write = HealthWrite {
            instance_id: id.clone(),
            created_at: instance.created_at,
            service: service.clone(),
            healthy,
        };
        let candidate = self.health_candidate(&write)?;
        // Its own write waits only until the turn's runtime budget runs
        // out, as a consumer step's does: a host disk stall held one probe's
        // turn for 3.9 s (#1255). A write still going then is installed once
        // it lands (`finish_health_publication`).
        let deadline = self.turn_deadline();
        let landing = self
            .journal_discovery_publication(
                &service,
                &candidate,
                Some(deadline),
                WriteOwner::HealthProbe(write),
            )
            .await?;
        if landing == Landing::InFlight {
            return Ok(HealthPublication::Deferred);
        }
        self.install_health_candidate(&service, candidate).await?;
        Ok(HealthPublication::Published)
    }

    /// The service map with `write`'s health in it.
    fn health_candidate(
        &self,
        write: &HealthWrite,
    ) -> Result<crate::onion::service_map::ServiceMap, BunError> {
        let mut candidate = self.service_map.clone();
        candidate
            .set_backend_health(&write.service, &write.instance_id.0, write.healthy)
            .map_err(|error| BunError::BackendPublication {
                service: write.service.clone(),
                reason: error.to_string(),
            })?;
        Ok(candidate)
    }

    /// Publish a journalled health candidate and make it the service map.
    async fn install_health_candidate(
        &mut self,
        service: &crate::onion::service_id::ServiceId,
        candidate: crate::onion::service_map::ServiceMap,
    ) -> Result<(), BunError> {
        self.publish_journalled_backends(service, &candidate)
            .await?;
        self.service_map = candidate;
        self.rebuild_routing_table().await;
        Ok(())
    }

    /// Install a health publication whose journal write outlasted its turn
    /// and has now landed, then restart the instance if the publication
    /// withdrew it, as the probe would have (#1255). An instance that went
    /// or was replaced meanwhile gets nothing: its next probe publishes
    /// whatever its health is then.
    pub(super) async fn finish_health_publication(&mut self, write: HealthWrite) {
        let now = Instant::now();
        if self
            .supervisor
            .get_instance(&write.instance_id)
            .is_none_or(|instance| instance.created_at != write.created_at)
        {
            return;
        }
        let installed = match self.health_candidate(&write) {
            Ok(candidate) => {
                self.install_health_candidate(&write.service, candidate)
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = installed {
            crate::diag!("bun: {error}");
            return;
        }
        if !write.healthy {
            self.restart_published_unhealthy(&write.instance_id, now)
                .await;
        }
    }

    /// A started app's process has exited, running or still waiting for its
    /// first healthy probe, which a health check would catch late or never.
    /// Mark it Stopped and route it through the
    /// restart path. `retry_restart` records the `restart` event when it
    /// restarts the instance at once; an exit inside the backoff keeps
    /// `retry_pending`, and the later retry records it instead (#1652).
    pub(super) async fn observe_app_exit(&mut self, id: &InstanceId, exit: ProcessExit) {
        // Its sidecars restart with it, not on their own (#1120).
        self.sidecars.cancel_relaunches(id);
        if let Some(instance) = self.supervisor.get_instance_mut(id) {
            instance.retry_pending = true;
            instance.restart_cause = Some(crate::bun::restart::RestartCause::ProcessExited);
            instance.last_exit = Some(exit);
            if let Ok(s) = instance.state.transition_to(ContainerState::Stopping) {
                instance.state = s;
            }
            if let Ok(s) = instance.state.transition_to(ContainerState::Stopped) {
                instance.state = s;
            }
        }
        self.retry_restart(id).await;
    }

    /// Read every running app's state and apply what the reads saw, inline.
    /// For tests that drive the agent without running its loop.
    #[cfg(test)]
    pub(super) async fn check_apps(&mut self) {
        let reads = self.plan_state_reads(|_| true);
        let grill = self.supervisor.grill().clone();
        let unfinished = std::mem::take(&mut self.unfinished_state_reads);
        let sweep = state_sweep::sweep_states(grill, reads, unfinished).await;
        self.apply_state_sweep(Ok(sweep)).await;
    }
}

/// The health-check evidence a `restart.health_failed` decision carries:
/// the failures in a row, the threshold, the probe and its interval.
pub(super) fn health_evidence(
    instance: &crate::bun::supervisor::WorkloadInstance,
) -> Vec<(&'static str, String)> {
    let mut evidence = vec![(
        "consecutive_failures",
        instance.health_counters.consecutive_unhealthy.to_string(),
    )];
    if let Some(config) = &instance.health_config {
        evidence.push(("threshold", config.threshold_unhealthy.to_string()));
        evidence.push(("probe", config.kind.to_string()));
        evidence.push(("interval_seconds", config.interval.as_secs().to_string()));
    }
    if let Some(error) = &instance.health_counters.last_probe_error {
        evidence.push(("probe_error", error.clone()));
    }
    // The app wrote this: `relish` shows it inside `untrusted`.
    if let Some(output) = &instance.health_counters.last_probe_output {
        evidence.push(("probe_output", output.clone()));
    }
    evidence
}

/// The evidence a `restart.health_failed` decision carries: the probe's,
/// plus how long the instance had been failing while not ready and the
/// `restart_after` that restarted it (#634).
fn restart_evidence(
    instance: &crate::bun::supervisor::WorkloadInstance,
    now: Instant,
) -> Vec<(&'static str, String)> {
    let mut evidence = health_evidence(instance);
    if let Some(since) = instance.health_counters.not_ready_since {
        evidence.push((
            "not_ready_seconds",
            now.saturating_duration_since(since).as_secs().to_string(),
        ));
    }
    if let Some(after) = instance
        .health_config
        .as_ref()
        .and_then(|config| config.restart_after)
    {
        evidence.push(("restart_after_seconds", after.as_secs().to_string()));
    }
    evidence
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grill::mock::MockGrill;

    /// A deploy's health wait too large to add to the clock still waits,
    /// rather than panicking the deploy worker (#2378, #2527). Passed in
    /// directly: config refuses such a `health_timeout` before it gets here.
    #[tokio::test]
    async fn a_health_wait_too_large_to_add_to_the_clock_does_not_panic() {
        let grill = MockGrill::new();
        let id = InstanceId("default__web-0".into());
        let spec: AppSpec = toml::from_str("image = \"web:1\"").unwrap();
        let gate = HealthGate {
            wait: std::time::Duration::MAX,
            max_failed_probes: None,
        };
        let answer = wait_instance_healthy(&grill, &id, &spec, None, gate, None);
        assert_eq!(answer.await, Ok(()));
    }

    /// #3375: the gate's notes to the agent loop are only for the status. A
    /// loop that has stopped taking them doesn't hold the gate past its wait.
    #[tokio::test]
    async fn a_stalled_agent_loop_doesnt_hold_the_health_gate() {
        let grill = MockGrill::new();
        let id = InstanceId("default__web-0".into());
        let port = crate::refused_address::refused_address().port();
        let spec: AppSpec = toml::from_str(&format!(
            "image = \"web:1\"\nport = {port}\n[health]\npath = \"/\""
        ))
        .unwrap();
        // Room for one note, and nobody reading.
        let (tx, _unread) = tokio::sync::mpsc::channel(1);
        let ops = DeployOps { tx };
        let gate = HealthGate {
            wait: std::time::Duration::from_secs(1),
            max_failed_probes: None,
        };
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            wait_instance_healthy(&grill, &id, &spec, None, gate, Some(&ops)),
        )
        .await
        .expect("the gate waited for the agent loop");
        assert!(answer.unwrap_err().contains("refused"));
    }

    /// A spec whose implicit TCP check probes `port` on this host.
    fn listening_on(port: u16) -> AppSpec {
        toml::from_str(&format!("image = \"web:1\"\nport = {port}")).unwrap()
    }

    fn gate_of(wait: std::time::Duration) -> HealthGate {
        HealthGate {
            wait,
            max_failed_probes: None,
        }
    }

    /// #3444: a container the runtime hasn't started yet hasn't exited, and
    /// neither has one it can't tell about. Both get their `health_timeout`.
    #[tokio::test]
    async fn a_container_that_hasnt_started_yet_hasnt_exited() {
        let grill = MockGrill::new();
        let id = InstanceId("default__web-0".into());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let spec = listening_on(listener.local_addr().unwrap().port());
        grill.set_state(&id, ContainerState::Pending);
        grill.set_state_unavailable_times(&id, 3);
        let gate = gate_of(std::time::Duration::from_secs(20));
        let wait = wait_instance_healthy(&grill, &id, &spec, None, gate, None);
        let start = async {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            grill.set_state(&id, ContainerState::Running);
        };
        let (answer, ()) = tokio::join!(wait, start);
        assert_eq!(answer, Ok(()));
    }

    /// #3444: a runtime that stops answering while an app starts can't say
    /// that it exited. The probes go on without it, so an app that answers
    /// them is healthy, and one that doesn't fails at its `health_timeout`.
    #[tokio::test]
    async fn a_runtime_that_hangs_holds_up_neither_the_probes_nor_the_deadline() {
        for listens in [true, false] {
            let grill = MockGrill::new();
            let id = InstanceId("default__web-0".into());
            // Bound and not listening: it refuses until it's told to listen.
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let spec = listening_on(socket.local_addr().unwrap().port());
            let gate = gate_of(std::time::Duration::from_secs(4));
            let wait = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                wait_instance_healthy(&grill, &id, &spec, None, gate, None),
            );
            let hang = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let forever = Some(std::time::Duration::from_secs(600));
                grill.set_call_delay(crate::grill::mock::MockCall::State, forever);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if listens {
                    (Some(socket.listen(16).unwrap()), None)
                } else {
                    (None, Some(socket))
                }
            };
            let (answer, _held) = tokio::join!(wait, hang);
            let answer = answer.expect("the gate waited for the runtime");
            match listens {
                true => assert_eq!(answer, Ok(())),
                false => {
                    let why = answer.unwrap_err();
                    assert!(why.contains("failed its health check"), "{why}");
                }
            }
        }
    }

    /// #3444: an exit whose code the runtime doesn't give is still an exit.
    #[tokio::test]
    async fn an_exit_code_that_never_comes_doesnt_hide_the_exit() {
        let grill = MockGrill::new();
        let id = InstanceId("default__web-0".into());
        let spec = listening_on(crate::refused_address::refused_address().port());
        grill.set_state(&id, ContainerState::Stopped);
        grill.set_call_delay(
            crate::grill::mock::MockCall::ExitCode,
            Some(std::time::Duration::from_secs(600)),
        );
        let gate = gate_of(std::time::Duration::from_secs(10));
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            wait_instance_healthy(&grill, &id, &spec, None, gate, None),
        )
        .await
        .expect("the gate waited for the exit code");
        assert_eq!(
            answer.unwrap_err(),
            "default__web-0 exited before it was ready, rolling back"
        );
    }
}
