//! Sidecar health checks (#1315): a sidecar's own `health`, probed while it
//! runs beside its instance.
//!
//! The startup half lives in [`super::sidecars::launch_sidecars`]: a checked
//! sidecar holds its app's start until it passes. This is the other half.
//! Once the app runs, each checked sidecar is probed at its interval, the
//! way an app is ([`super::health_checks`]), with the same counters and the
//! same rules: `threshold_unhealthy` failures in a row make it not ready,
//! and `restart_after` seconds not ready get it restarted. A sidecar takes
//! no traffic of its own, so not ready only shows in its status; the
//! restart is the crash path's: Bun kills it, confirms the exit, and the
//! sidecar comes back on its own after its backoff while the app runs on.

use std::time::Instant;

use super::*;
use crate::bun::health::{HealthCheckConfig, HealthCounters, HealthStatus};

/// One sidecar's health check and where it stands.
#[derive(Debug, Clone)]
pub(super) struct SidecarHealth {
    config: HealthCheckConfig,
    counters: HealthCounters,
    /// `Running` while it passes, `Unhealthy` once it has failed
    /// `threshold_unhealthy` probes in a row, until it passes
    /// `threshold_healthy` again. The startup wait already saw it pass, so
    /// it starts `Running`.
    state: ContainerState,
    /// When it's next probed.
    next_probe: Instant,
    /// Which runtime of the sidecar this is: every start and every exit
    /// moves it on, so a probe or a kill of an earlier one changes nothing.
    epoch: u64,
    /// A probe is in flight.
    probing: bool,
    /// Its restart's kill is in flight. Only the kill's end clears it,
    /// whatever runtime it was of: until then the sidecar's identity isn't
    /// free, and nothing may start it again.
    killing: bool,
}

/// What one probe's result did to a sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SidecarProbeOutcome {
    /// Its state, when the result changed it: `Unhealthy` or `Running`.
    pub(super) became: Option<ContainerState>,
    /// It has been not ready for `restart_after`: kill it, so it restarts.
    pub(super) restart: bool,
}

impl SidecarHealth {
    /// A check for a sidecar that has just started, at `now`.
    pub(super) fn new(config: HealthCheckConfig, now: Instant) -> Self {
        Self {
            next_probe: now + config.interval,
            config,
            counters: HealthCounters::new(),
            state: ContainerState::Running,
            epoch: 0,
            probing: false,
            killing: false,
        }
    }

    /// The sidecar started again at `now`, a new runtime: its check starts
    /// over.
    pub(super) fn restarted(&mut self, now: Instant) {
        self.stopped();
        self.counters = HealthCounters::new();
        self.state = ContainerState::Running;
        self.next_probe = now + self.config.interval;
    }

    /// The sidecar's runtime is gone: what's in flight is about it no more.
    pub(super) fn stopped(&mut self) {
        self.epoch += 1;
        self.probing = false;
    }

    /// Whether a probe is due at `now`.
    pub(super) fn due(&self, now: Instant) -> bool {
        !self.probing && !self.killing && self.next_probe <= now
    }

    /// Not probed this time (its instance isn't running): ask again after
    /// an interval.
    pub(super) fn skip(&mut self, now: Instant) {
        self.next_probe = now + self.config.interval;
    }

    /// A probe begins: what to probe with, and the runtime it's for.
    pub(super) fn begin_probe(&mut self) -> (HealthCheckConfig, u64) {
        self.probing = true;
        (self.config.clone(), self.epoch)
    }

    /// Apply a probe of runtime `epoch` that ended at `now`: `Err` when it
    /// couldn't run, which isn't the sidecar's failure but still moves its
    /// clock. `None` when the probe was of an earlier runtime.
    pub(super) fn apply(
        &mut self,
        epoch: u64,
        status: Result<HealthStatus, String>,
        now: Instant,
    ) -> Option<SidecarProbeOutcome> {
        if epoch != self.epoch {
            return None;
        }
        self.probing = false;
        self.next_probe = now + self.config.interval;
        let before = self.state;
        match status {
            Ok(status) => {
                self.counters.last_probe_error = None;
                if status.is_healthy() {
                    self.counters.record_healthy();
                } else {
                    self.counters.record_unhealthy(now);
                }
                if let Some(next @ (ContainerState::Unhealthy | ContainerState::Running)) =
                    crate::bun::health::evaluate_result(
                        status,
                        &self.counters,
                        self.state,
                        &self.config,
                        now,
                    )
                {
                    self.state = next;
                }
            }
            Err(error) => self.counters.last_probe_error = Some(error),
        }
        self.counters.advance_clocks(self.state, now);
        let restart = !self.killing
            && crate::bun::health::restart_due(self.state, &self.counters, &self.config, now);
        self.killing |= restart;
        Some(SidecarProbeOutcome {
            became: (self.state != before).then_some(self.state),
            restart,
        })
    }

    /// The kill of runtime `epoch` ended. Whether that runtime is still the
    /// current one.
    pub(super) fn kill_ended(&mut self, epoch: u64) -> bool {
        self.killing = false;
        epoch == self.epoch
    }

    /// Whether its restart's kill is in flight.
    pub(super) fn killing(&self) -> bool {
        self.killing
    }

    /// Whether it's failing its check: not ready.
    pub(super) fn not_ready(&self) -> bool {
        self.state == ContainerState::Unhealthy
    }

    /// Move its clocks back by `by`, as if that long had passed. For
    /// tests, which can't wait out an interval or `restart_after`.
    #[cfg(test)]
    pub(super) fn age(&mut self, by: std::time::Duration) {
        fn back(at: Instant, by: std::time::Duration) -> Instant {
            at.checked_sub(by).unwrap_or(at)
        }
        self.next_probe = back(self.next_probe, by);
        self.counters.not_ready_since = self.counters.not_ready_since.map(|at| back(at, by));
    }

    /// What its check probes, for a decision's evidence.
    pub(super) fn config(&self) -> &HealthCheckConfig {
        &self.config
    }
}

/// The longest a sidecar restarted for failing its health check gets to
/// exit after its stop signal before it's killed (#3089): enough for a log
/// shipper's final flush, short enough that a hung sidecar comes back soon.
pub(super) const HEALTH_RESTART_MAX_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// How a sidecar failing its health check is stopped to restart it
/// (#3089): its own stop signal, then its own grace, at most
/// [`HEALTH_RESTART_MAX_GRACE`], then the kill. Its `pre_stop` command isn't
/// run: a sidecar that's failing its check may hang in it, and the restart
/// would wait out the command's whole bound first.
pub(super) fn health_restart_stop(own: Option<InstanceStop>) -> InstanceStop {
    let grace = own
        .as_ref()
        .map_or(HEALTH_RESTART_MAX_GRACE, |stop| stop.grace)
        .min(HEALTH_RESTART_MAX_GRACE);
    InstanceStop {
        grace,
        pre_stop: None,
        sidecars: Vec::new(),
    }
}

/// A sidecar probe that ended, for the loop to apply.
#[derive(Debug)]
pub(crate) struct SidecarProbed {
    parent: InstanceId,
    sidecar: InstanceId,
    epoch: u64,
    status: Result<HealthStatus, String>,
}

/// The kill of a sidecar that failed its check for `restart_after`.
#[derive(Debug)]
pub(crate) struct SidecarHealthKilled {
    parent: InstanceId,
    sidecar: InstanceId,
    epoch: u64,
    result: Result<(), String>,
}

impl<G: Grill + Clone + 'static> BunAgent<G> {
    /// Probe every checked sidecar that's due, each in a task of its own
    /// that reports back as a [`follow_ups::FollowUp::SidecarProbed`]. A
    /// sidecar is probed only beside a started instance, at the instance's
    /// address, which it shares.
    pub(super) fn probe_due_sidecars(&mut self) {
        let now = Instant::now();
        for (parent, sidecar) in self.sidecars.health_due(now) {
            let host = match self.supervisor.get_instance(&parent) {
                Some(instance) if sidecars::runs_beside(instance.state) => {
                    health_checks::probe_host(instance.container_ip)
                }
                _ => {
                    self.sidecars.skip_probe(&sidecar, now);
                    continue;
                }
            };
            let Some((config, epoch)) = self.sidecars.begin_probe(&sidecar) else {
                continue;
            };
            let grill = self.supervisor.grill().clone();
            self.follow_ups.spawn(async move {
                // A steady probe waits at most one interval for its exec
                // slots, as an app's does.
                let target = crate::bun::probe::ProbeTarget {
                    grill: &grill,
                    instance: &sidecar,
                    host: &host,
                    exec_slots: crate::bun::probe::exec_probe_slots(),
                    slot_patience: config.interval,
                };
                let status = crate::bun::probe::probe_instance(&config, &target)
                    .await
                    .map(|report| report.status)
                    .map_err(|error| error.to_string());
                follow_ups::FollowUp::SidecarProbed(SidecarProbed {
                    parent,
                    sidecar,
                    epoch,
                    status,
                })
            });
        }
    }

    /// Apply a sidecar probe's result. One not ready for `restart_after` is
    /// killed, in a task, so it restarts on its own.
    pub(super) async fn finish_sidecar_probe(&mut self, probed: SidecarProbed) {
        let SidecarProbed {
            parent,
            sidecar,
            epoch,
            status,
        } = probed;
        if let Err(error) = &status {
            crate::diag!("bun: {sidecar}: {error}");
        }
        let Some(outcome) = self
            .sidecars
            .apply_probe(&sidecar, epoch, status, Instant::now())
        else {
            return;
        };
        if !outcome.restart {
            return;
        }
        // An instance that's stopping stops its sidecars its own way.
        let beside = self
            .supervisor
            .get_instance(&parent)
            .is_some_and(|instance| sidecars::runs_beside(instance.state));
        if !beside {
            self.sidecars.health_kill_ended(&sidecar, epoch);
            return;
        }
        if let Some(instance) = self.supervisor.get_instance(&parent) {
            let (app, namespace) = (instance.app_name.clone(), instance.namespace.clone());
            let probe = self
                .sidecars
                .health_of(&sidecar)
                .map(|health| {
                    (
                        health.config().kind.to_string(),
                        health
                            .config()
                            .restart_after
                            .map_or(0, |after| after.as_secs()),
                    )
                })
                .unwrap_or_default();
            let decision = crate::bun::decisions::Decision::new("restart.sidecar_unhealthy")
                .with("instance", &parent.0)
                .with("sidecar", &sidecar)
                .with("probe", &probe.0)
                .with("restart_after_seconds", probe.1);
            self.record_decision(
                crate::bun::events::EventKind::Restart,
                crate::bun::events::EventSeverity::Warning,
                Some(app),
                Some(namespace),
                format!(
                    "sidecar {sidecar} of {parent} failed its health check for {}s, so it \
                     was restarted on its own",
                    probe.1
                ),
                decision,
            )
            .await;
        }
        let grill = self.supervisor.grill().clone();
        let confirmation = self.stop_confirmation_timeout;
        let stop = health_restart_stop(
            self.sidecars
                .stops_of(&parent, HEALTH_RESTART_MAX_GRACE)
                .into_iter()
                .find(|(id, _)| *id == sidecar)
                .map(|(_, stop)| stop),
        );
        self.follow_ups.spawn(async move {
            let result = match stop_instance_alone(&grill, &sidecar, &stop, confirmation).await {
                Err(BunError::Grill(crate::grill::GrillError::NotFound { .. })) => Ok(()),
                other => other,
            }
            .map_err(|error| error.to_string());
            follow_ups::FollowUp::SidecarHealthKilled(SidecarHealthKilled {
                parent,
                sidecar,
                epoch,
                result,
            })
        });
    }

    /// The kill of an unhealthy sidecar ended. A confirmed exit is the
    /// crash path's from here: it's down, and due again after its backoff.
    /// An unconfirmed one leaves it running and bound; its next failed
    /// probe kills it again.
    pub(super) fn finish_sidecar_health_kill(&mut self, killed: SidecarHealthKilled) {
        let SidecarHealthKilled {
            parent,
            sidecar,
            epoch,
            result,
        } = killed;
        if !self.sidecars.health_kill_ended(&sidecar, epoch) {
            return;
        }
        if let Err(error) = result {
            crate::diag!(
                "bun: {sidecar}: the kill of an unhealthy sidecar wasn't confirmed: {error}"
            );
            return;
        }
        let beside = self
            .supervisor
            .get_instance(&parent)
            .is_some_and(|instance| sidecars::runs_beside(instance.state));
        if beside && self.sidecars.mark_exited(&sidecar, Instant::now()) {
            // Its count and backoff outlive a Bun restart (#2336).
            self.record_sidecar_restarts(&sidecar);
        }
    }

    /// Probe every due checked sidecar and apply the results, the way the
    /// loop's follow-up branch would. For tests that drive the agent
    /// without running its loop.
    #[cfg(test)]
    pub(super) async fn probe_due_sidecars_to_completion(&mut self) {
        self.probe_due_sidecars();
        while let Some(done) = self.follow_ups.join_next_with_id().await {
            self.apply_follow_up(done).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn check(restart_after: Option<u64>) -> HealthCheckConfig {
        let spec: crate::config::app::HealthSpec = toml::from_str(&format!(
            "protocol = \"tcp\"\nport = 9901\ninterval = 1\nthreshold_unhealthy = 2\n\
             threshold_healthy = 2\n{}",
            match restart_after {
                Some(after) => format!("restart_after = {after}\n"),
                None => "restart = false\n".to_string(),
            }
        ))
        .unwrap();
        HealthCheckConfig::for_sidecar(&spec).unwrap()
    }

    fn probe(
        health: &mut SidecarHealth,
        status: HealthStatus,
        now: Instant,
    ) -> SidecarProbeOutcome {
        let (_, epoch) = health.begin_probe();
        health.apply(epoch, Ok(status), now).unwrap()
    }

    /// #1315: a sidecar is not ready after `threshold_unhealthy` failures in
    /// a row, ready again after `threshold_healthy` passes, and only shows
    /// it: nothing restarts before `restart_after`.
    #[test]
    fn a_sidecar_goes_not_ready_and_back_by_its_thresholds() {
        let start = Instant::now();
        let mut health = SidecarHealth::new(check(Some(30)), start);
        assert!(
            !health.due(start),
            "first probe an interval after it started"
        );
        assert!(health.due(start + Duration::from_secs(1)));

        let first = probe(&mut health, HealthStatus::ConnectionRefused, start);
        assert_eq!(first.became, None);
        let second = probe(&mut health, HealthStatus::ConnectionRefused, start);
        assert_eq!(second.became, Some(ContainerState::Unhealthy));
        assert!(!second.restart);
        assert!(health.not_ready());

        assert_eq!(
            probe(&mut health, HealthStatus::Healthy, start).became,
            None
        );
        let back = probe(&mut health, HealthStatus::Healthy, start);
        assert_eq!(back.became, Some(ContainerState::Running));
        assert!(!health.not_ready());
    }

    /// #1315: one not ready for `restart_after` is restarted once: a second
    /// result while its kill is in flight asks for nothing more. With
    /// `restart = false` it never is.
    #[test]
    fn a_sidecar_not_ready_for_restart_after_is_restarted_once() {
        let start = Instant::now();
        let mut health = SidecarHealth::new(check(Some(30)), start);
        probe(&mut health, HealthStatus::Timeout, start);
        probe(&mut health, HealthStatus::Timeout, start);
        let early = probe(
            &mut health,
            HealthStatus::Timeout,
            start + Duration::from_secs(29),
        );
        assert!(!early.restart);
        let due = probe(
            &mut health,
            HealthStatus::Timeout,
            start + Duration::from_secs(30),
        );
        assert!(due.restart);
        assert!(
            !health.due(start + Duration::from_secs(60)),
            "its kill is in flight"
        );
        let (_, epoch) = health.begin_probe();
        let again = health
            .apply(
                epoch,
                Ok(HealthStatus::Timeout),
                start + Duration::from_secs(31),
            )
            .unwrap();
        assert!(!again.restart, "asked to restart twice");

        let mut reporting = SidecarHealth::new(check(None), start);
        for seconds in [0, 0, 3600] {
            let outcome = probe(
                &mut reporting,
                HealthStatus::Timeout,
                start + Duration::from_secs(seconds),
            );
            assert!(!outcome.restart, "restart = false restarted it");
        }
        assert!(reporting.not_ready());
    }

    /// #1315: a probe or kill of a runtime that has since exited or been
    /// restarted changes nothing, and a restarted sidecar starts ready.
    #[test]
    fn results_about_an_earlier_runtime_are_ignored() {
        let start = Instant::now();
        let mut health = SidecarHealth::new(check(Some(30)), start);
        let (_, old) = health.begin_probe();
        health.stopped();
        assert_eq!(health.apply(old, Ok(HealthStatus::Timeout), start), None);
        assert!(!health.kill_ended(old));
        assert!(!health.killing());

        probe(&mut health, HealthStatus::Timeout, start);
        probe(&mut health, HealthStatus::Timeout, start);
        assert!(health.not_ready());
        health.restarted(start);
        assert!(!health.not_ready());
        assert!(health.due(start + Duration::from_secs(1)));
    }

    /// #3089 (review, round 4): a health restart signals the sidecar its
    /// own way, with its own grace up to the cap, and skips its pre-stop.
    #[test]
    fn a_health_restart_uses_its_own_grace_up_to_the_cap_and_no_pre_stop() {
        let own = |grace: u64| InstanceStop {
            grace: Duration::from_secs(grace),
            pre_stop: Some(crate::grill::stop::PreStop {
                command: vec!["flush".to_string()],
                timeout: Duration::from_secs(30),
            }),
            sidecars: Vec::new(),
        };
        let short = health_restart_stop(Some(own(5)));
        assert_eq!(short.grace, Duration::from_secs(5));
        assert!(short.pre_stop.is_none());
        assert_eq!(
            health_restart_stop(Some(own(3600))).grace,
            HEALTH_RESTART_MAX_GRACE
        );
        assert_eq!(health_restart_stop(None).grace, HEALTH_RESTART_MAX_GRACE);
    }

    /// A probe that couldn't run isn't the sidecar's failure: its streak
    /// stands.
    #[test]
    fn a_probe_that_could_not_run_counts_for_nothing() {
        let start = Instant::now();
        let mut health = SidecarHealth::new(check(Some(30)), start);
        probe(&mut health, HealthStatus::Timeout, start);
        let (_, epoch) = health.begin_probe();
        let outcome = health
            .apply(epoch, Err("no exec slot".into()), start)
            .unwrap();
        assert_eq!(outcome.became, None);
        assert!(!health.not_ready());
    }
}
