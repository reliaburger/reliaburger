/// Health check scheduling and evaluation.
///
/// Separates the scheduling question ("when to probe") from the probing
/// question ("how to probe"). This module handles scheduling via a
/// priority-queue and evaluates probe results as pure functions. The
/// probing itself is in `probe.rs`.
///
/// One check decides three things (#634). A new instance is *starting*
/// (`HealthWait`) until `threshold_healthy` passes make it *ready*
/// (`Running`), or until `startup_timeout` runs out and it's given up;
/// failures meanwhile change nothing. A ready instance that fails
/// `threshold_unhealthy` probes in a row is *not ready* (`Unhealthy`):
/// withdrawn from traffic, not restarted. `threshold_healthy` passes make it
/// ready again; staying not ready, failing, for `restart_after` restarts it.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fmt;
use std::time::{Duration, Instant};

use crate::config::app::{HealthProtocol, HealthSpec};
use crate::grill::InstanceId;
use crate::grill::state::ContainerState;

/// Seconds between probes when `health.interval` is unset.
pub const DEFAULT_HEALTH_INTERVAL_SECS: u64 = 10;
/// Seconds a probe may take when `health.timeout` is unset, unless the
/// interval is shorter: see [`timeout_secs`].
pub const DEFAULT_HEALTH_TIMEOUT_SECS: u64 = 5;
/// Seconds a new instance has to pass its first check when
/// `health.startup_timeout` is unset: see [`startup_timeout_secs`].
pub const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 300;
/// Seconds an instance may stay not ready before it's restarted when
/// `health.restart_after` is unset: see [`restart_after_secs`].
pub const DEFAULT_RESTART_AFTER_SECS: u64 = 60;

/// The shortest `health.interval` an exec check may have, in seconds: each
/// exec probe starts a process (#634, decision 7).
pub const MIN_EXEC_INTERVAL_SECS: u64 = 5;

/// The longest `health.timeout` an exec check may have, in seconds: each
/// running exec probe holds one of the node's few exec slots for as long as
/// it runs, so a long one would starve every other app's (review of #2958).
pub const MAX_EXEC_TIMEOUT_SECS: u64 = 60;

/// The longest `health.interval`, `health.initial_delay`,
/// `health.startup_timeout` or `health.restart_after` validation accepts,
/// in seconds: one day.
pub const MAX_HEALTH_DELAY_SECS: u64 = 86_400;

/// When a probe `delay` after `now` falls due.
///
/// The delay is cut to [`MAX_HEALTH_DELAY_SECS`]: `Instant + Duration`
/// panics on overflow, and a delay near `u64::MAX` seconds would take the
/// agent loop down with it. Validation already refuses such a delay; this
/// keeps a config that skipped validation from panicking.
fn deadline_after(now: Instant, delay: Duration) -> Instant {
    let delay = delay.min(Duration::from_secs(MAX_HEALTH_DELAY_SECS));
    now.checked_add(delay).unwrap_or(now)
}

/// The probe timeout, in seconds, for a check that probes every
/// `interval_secs`: the `timeout` the user wrote, or else
/// [`DEFAULT_HEALTH_TIMEOUT_SECS`] cut to the interval, so an app that sets
/// only `interval = 2` isn't refused over a 5 s timeout it never wrote.
pub fn timeout_secs(timeout: Option<u64>, interval_secs: u64) -> u64 {
    timeout.unwrap_or(DEFAULT_HEALTH_TIMEOUT_SECS.min(interval_secs))
}

/// The startup window, in seconds: the `startup_timeout` the user wrote,
/// or else [`DEFAULT_STARTUP_TIMEOUT_SECS`], stretched to cover
/// `initial_delay` plus one probe so an app that only sets a long
/// `initial_delay` isn't refused over a window it never wrote.
pub fn startup_timeout_secs(
    startup_timeout: Option<u64>,
    initial_delay_secs: u64,
    timeout_secs: u64,
) -> u64 {
    startup_timeout.unwrap_or(
        DEFAULT_STARTUP_TIMEOUT_SECS.max(initial_delay_secs.saturating_add(timeout_secs)),
    )
}

/// How long an instance may stay not ready before it's restarted, in
/// seconds: the `restart_after` the user wrote, or else
/// [`DEFAULT_RESTART_AFTER_SECS`], stretched to one interval so an app that
/// only sets a long `interval` isn't refused over a value it never wrote.
pub fn restart_after_secs(restart_after: Option<u64>, interval_secs: u64) -> u64 {
    restart_after.unwrap_or(DEFAULT_RESTART_AFTER_SECS.max(interval_secs))
}

/// What a health check probes, with the data that kind of probe needs.
///
/// An enum with data in each variant rather than one struct with optional
/// fields: a `Tcp` probe can't carry a path by accident, and `match` makes
/// every caller handle every kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeKind {
    /// `GET path` on the instance's `port`, over TLS when `tls` is set; a
    /// 2xx answer passes.
    Http {
        /// The path and query to request.
        path: String,
        /// Whether to speak HTTPS (the certificate isn't checked).
        tls: bool,
        /// The port to probe.
        port: u16,
    },
    /// A TCP connect to the instance's `port`; an accepted connection
    /// passes.
    Tcp {
        /// The port to probe.
        port: u16,
    },
    /// A command run inside the instance; exit status 0 passes.
    Exec {
        /// The program and its arguments.
        command: Vec<String>,
    },
}

impl ProbeKind {
    /// The `protocol` value this kind is written as.
    pub fn protocol(&self) -> HealthProtocol {
        match self {
            ProbeKind::Http { tls: false, .. } => HealthProtocol::Http,
            ProbeKind::Http { tls: true, .. } => HealthProtocol::Https,
            ProbeKind::Tcp { .. } => HealthProtocol::Tcp,
            ProbeKind::Exec { .. } => HealthProtocol::Exec,
        }
    }

    /// The port this kind probes, if it probes one.
    pub fn port(&self) -> Option<u16> {
        match self {
            ProbeKind::Http { port, .. } | ProbeKind::Tcp { port } => Some(*port),
            ProbeKind::Exec { .. } => None,
        }
    }
}

impl fmt::Display for ProbeKind {
    /// The probe as evidence shows it: `http port 8080 path /healthz`,
    /// `tcp port 6379`, `exec pg_isready -q`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProbeKind::Http { path, port, .. } => {
                write!(f, "{} port {port} path {path}", self.protocol())
            }
            ProbeKind::Tcp { port } => write!(f, "tcp port {port}"),
            ProbeKind::Exec { command } => write!(f, "exec {}", command.join(" ")),
        }
    }
}

/// Resolved health check configuration with defaults applied.
///
/// Created from a [`HealthSpec`] (which uses `Option` for every field
/// because TOML parsing allows omission) by filling in defaults.
#[derive(Debug, Clone)]
pub struct HealthCheckConfig {
    /// What to probe, and how.
    pub kind: ProbeKind,
    /// Time between probes.
    pub interval: Duration,
    /// Maximum time to wait for a probe response.
    pub timeout: Duration,
    /// Consecutive failures before a ready instance is not ready.
    pub threshold_unhealthy: u32,
    /// Consecutive successes before an instance is ready.
    pub threshold_healthy: u32,
    /// Delay before the first probe after startup.
    pub initial_delay: Duration,
    /// How long a new instance has to become ready before it's given up.
    pub startup_timeout: Duration,
    /// How long an instance may stay not ready before it's restarted;
    /// `None` when `restart = false`, which never restarts on health.
    pub restart_after: Option<Duration>,
}

impl HealthCheckConfig {
    /// Resolve a [`HealthSpec`] into a concrete config, applying defaults.
    ///
    /// `app_port` is the app's declared port, used as the fallback when
    /// the health spec doesn't specify its own port. `None` when the spec
    /// is one validation refuses: an HTTP check with no path, an exec check
    /// with no command.
    pub fn from_spec(spec: &HealthSpec, app_port: u16) -> Option<Self> {
        Self::resolve(spec, Some(spec.port.unwrap_or(app_port)))
    }

    /// The health check `app` runs, if any: the `[health]` it declares,
    /// probing `health.port` or else the app's port; or, for an app with a
    /// `port` and no `[health]`, the implicit check ([`Self::implicit_tcp`]).
    /// `None` for an app with neither, or with a check validation refuses
    /// (an HTTP or TCP check with no port at all, an HTTP check with no
    /// path, an exec check with no command).
    pub fn for_app(app: &crate::config::app::AppSpec) -> Option<Self> {
        let Some(health) = app.health.as_ref() else {
            return app.port.map(Self::implicit_tcp);
        };
        Self::resolve(health, health.port.or(app.port))
    }

    /// The health check a sidecar's `health` runs (#1315), probing the
    /// `port` it names: a sidecar has no port of its own to fall back on.
    /// `None` for a check validation refuses.
    pub fn for_sidecar(health: &HealthSpec) -> Option<Self> {
        Self::resolve(health, health.port)
    }

    /// The check an app with a `port` and no `[health]` gets (#634,
    /// decision 6): a TCP connect to `port`, at the default timings. It
    /// decides readiness only. It never restarts the instance
    /// (`restart_after` is `None`), and a startup that never passes is given
    /// up after [`DEFAULT_STARTUP_TIMEOUT_SECS`], as any check's is.
    pub fn implicit_tcp(port: u16) -> Self {
        let interval = DEFAULT_HEALTH_INTERVAL_SECS;
        let timeout = timeout_secs(None, interval);
        Self {
            kind: ProbeKind::Tcp { port },
            interval: Duration::from_secs(interval),
            timeout: Duration::from_secs(timeout),
            threshold_unhealthy: 3,
            threshold_healthy: 1,
            initial_delay: Duration::ZERO,
            startup_timeout: Duration::from_secs(startup_timeout_secs(None, 0, timeout)),
            restart_after: None,
        }
    }

    fn resolve(spec: &HealthSpec, port: Option<u16>) -> Option<Self> {
        let kind = match spec.protocol {
            HealthProtocol::Http | HealthProtocol::Https => ProbeKind::Http {
                path: spec.path.clone()?,
                tls: spec.protocol == HealthProtocol::Https,
                port: port?,
            },
            HealthProtocol::Tcp => ProbeKind::Tcp { port: port? },
            HealthProtocol::Exec => ProbeKind::Exec {
                command: spec.command.clone().filter(|command| !command.is_empty())?,
            },
        };
        let interval = spec.interval.unwrap_or(DEFAULT_HEALTH_INTERVAL_SECS);
        let timeout = timeout_secs(spec.timeout, interval);
        let initial_delay = spec.initial_delay.unwrap_or(0);
        let restart_after = (spec.restart != Some(false))
            .then(|| Duration::from_secs(restart_after_secs(spec.restart_after, interval)));
        Some(Self {
            kind,
            interval: Duration::from_secs(interval),
            timeout: Duration::from_secs(timeout),
            threshold_unhealthy: spec.threshold_unhealthy.unwrap_or(3),
            threshold_healthy: spec.threshold_healthy.unwrap_or(1),
            initial_delay: Duration::from_secs(initial_delay),
            startup_timeout: Duration::from_secs(startup_timeout_secs(
                spec.startup_timeout,
                initial_delay,
                timeout,
            )),
            restart_after,
        })
    }
}

/// Tracks one instance's run of probe results, and when its current
/// health phase began.
///
/// The two clocks are `Instant`s set by the caller's `now`, never read from
/// the system clock here, so the tests stay deterministic.
#[derive(Debug, Clone)]
pub struct HealthCounters {
    /// Consecutive successful probes.
    pub consecutive_healthy: u32,
    /// Consecutive failed probes.
    pub consecutive_unhealthy: u32,
    /// When the instance entered its startup phase (`HealthWait`): the
    /// start of its `startup_timeout`. `None` outside that phase.
    pub starting_since: Option<Instant>,
    /// When the instance was withdrawn (`Unhealthy`): the start of its
    /// `restart_after`. Only a return to ready clears it, not a pass short
    /// of `threshold_healthy` (maintainer, 13 Dec 2026). `None` outside that
    /// phase.
    pub not_ready_since: Option<Instant>,
    /// Why the last probe couldn't run, if it couldn't (a local error,
    /// never counted against the app); a probe that runs clears it. It's
    /// evidence for the decision that gives the instance up or restarts it.
    pub last_probe_error: Option<String>,
    /// What the last exec probe's command said (its exit and the start of
    /// its output), as evidence. The app wrote it. `None` for the network
    /// kinds.
    pub last_probe_output: Option<String>,
    /// When the instance was withdrawn (became not ready) in the last hour,
    /// oldest first: how a flapping instance shows itself (#634). A restart
    /// starts it afresh.
    pub withdrawals: std::collections::VecDeque<Instant>,
    /// The status the last HTTP probe was answered with, if it was one.
    pub last_http_status: Option<u16>,
    /// Why the last failed probe failed, in the node's words: see
    /// [`failure_words`].
    pub last_failure: Option<String>,
    /// When the current run of failed probes began. `None` while the last
    /// probe passed.
    pub failing_since: Option<Instant>,
}

impl HealthCounters {
    /// Create counters at zero, with no phase clock running.
    pub fn new() -> Self {
        Self {
            consecutive_healthy: 0,
            consecutive_unhealthy: 0,
            starting_since: None,
            not_ready_since: None,
            last_probe_error: None,
            last_probe_output: None,
            withdrawals: std::collections::VecDeque::new(),
            last_http_status: None,
            last_failure: None,
            failing_since: None,
        }
    }

    /// Record a successful probe. Resets the unhealthy streak.
    pub fn record_healthy(&mut self) {
        self.consecutive_healthy += 1;
        self.consecutive_unhealthy = 0;
        self.failing_since = None;
    }

    /// Record a probe that failed at `now`. Resets the healthy streak.
    pub fn record_unhealthy(&mut self, now: Instant) {
        self.consecutive_unhealthy += 1;
        self.consecutive_healthy = 0;
        self.failing_since.get_or_insert(now);
    }

    /// Reset both counters to zero and stop both clocks.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Start the startup clock: the instance has just entered `HealthWait`
    /// at `now`. Its counters start again too.
    pub fn start_startup(&mut self, now: Instant) {
        *self = Self::new();
        self.starting_since = Some(now);
    }

    /// Move the phase clocks on after a probe that left the instance in
    /// `state` at `now`. Whether the probe passed doesn't matter: each
    /// clock runs for as long as its phase lasts.
    pub fn advance_clocks(&mut self, state: ContainerState, now: Instant) {
        match state {
            ContainerState::HealthWait => {
                self.not_ready_since = None;
                self.starting_since.get_or_insert(now);
            }
            ContainerState::Unhealthy => {
                // Only a return to ready (the arm below) stops this clock. A
                // pass short of `threshold_healthy` doesn't, so a hung app
                // that answers now and then is still restarted (maintainer,
                // 13 Dec 2026).
                self.starting_since = None;
                self.not_ready_since.get_or_insert(now);
            }
            _ => {
                self.starting_since = None;
                self.not_ready_since = None;
            }
        }
    }
}

impl HealthCounters {
    /// Note a withdrawal at `now`, forgetting those over an hour old.
    pub fn record_withdrawal(&mut self, now: Instant) {
        self.withdrawals.push_back(now);
        self.forget_old_withdrawals(now);
    }

    /// How many times the instance was withdrawn in the hour before `now`.
    pub fn withdrawals_in_the_last_hour(&self, now: Instant) -> u32 {
        let count = self
            .withdrawals
            .iter()
            .filter(|at| now.saturating_duration_since(**at) < WITHDRAWAL_MEMORY)
            .count();
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    fn forget_old_withdrawals(&mut self, now: Instant) {
        while self
            .withdrawals
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= WITHDRAWAL_MEMORY)
        {
            self.withdrawals.pop_front();
        }
    }
}

/// Withdrawals in an hour, without a restart, that make an instance
/// flapping: `relish wtf` warns, and the node stops recording each one as
/// an event (#634).
pub const FLAPPING_WITHDRAWALS_PER_HOUR: u32 = 4;

/// How long a withdrawal counts towards an instance flapping.
const WITHDRAWAL_MEMORY: Duration = Duration::from_secs(3600);

/// Where an instance is in its health lifecycle, as `relish`, `wtf` and the
/// dashboard name it. The runtime's states keep their
/// names (`health-wait`, `running`, `unhealthy`); these are what they mean
/// for traffic.
// #634, decision 11.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum HealthPhase {
    /// In its startup window: no traffic yet, failures don't count.
    Starting,
    /// Passing its check, and routed to.
    Ready,
    /// Failing its check: withdrawn from traffic, still running.
    NotReady,
}

impl HealthPhase {
    /// The phase of an instance in `state`, if that state has one.
    pub fn of(state: ContainerState) -> Option<Self> {
        match state {
            ContainerState::HealthWait => Some(Self::Starting),
            ContainerState::Running => Some(Self::Ready),
            ContainerState::Unhealthy => Some(Self::NotReady),
            _ => None,
        }
    }

    /// The name people read: `starting`, `ready` or `not-ready`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::NotReady => "not-ready",
        }
    }
}

/// An instance's state as its status names it (#634, decision 11): the
/// health phase's word for `HealthWait`, `Running` and `Unhealthy`, and the
/// runtime's own word for every other state.
pub fn state_word(state: ContainerState) -> String {
    HealthPhase::of(state).map_or_else(|| state.to_string(), |phase| phase.word().to_string())
}

impl fmt::Display for HealthPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.word())
    }
}

/// One instance's health as its node reports it: the phase, how long it's
/// been there against the phase's bound, the check and why its last probe
/// failed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstanceHealth {
    /// Starting, ready or not ready.
    pub phase: HealthPhase,
    /// Seconds in this phase, while starting or not ready; `None` when
    /// ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_seconds: Option<u64>,
    /// The phase's bound in seconds: `startup_timeout` while starting (a
    /// rollout's replacement: how long its deploy waits for it),
    /// `restart_after` while not ready. `None` when ready, and when not
    /// ready with `restart = false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_seconds: Option<u64>,
    /// The check, as `tcp port 6379` or `exec pg_isready -q`.
    pub probe: String,
    /// Why the last probe failed, in the node's words (`refused`,
    /// `timed out`, `404`, `exited 2`), while it's failing. Never the app's own
    /// output, which only the decisions carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<String>,
    /// Seconds since the first of the failed probes in a row, while it's
    /// failing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_seconds: Option<u64>,
    /// Failed probes in a row; left out when the last one passed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed_probes: u32,
    /// How many failed probes in a row end its deploy early: `[deploy]
    /// max_failed_probes`, on a rollout's replacement whose app sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_failed_probes: Option<u32>,
    /// Times it was withdrawn in the last hour without a restart.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub withdrawals_last_hour: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl InstanceHealth {
    /// `starting 2m10s/5m`, `ready` or `not-ready 40s (restart in 20s):
    /// exited 2`: the phase, how long against its bound, and why.
    pub fn describe(&self) -> String {
        let mut text = self.phase.word().to_string();
        if let Some(seconds) = self.for_seconds {
            text.push(' ');
            text.push_str(&compact_duration(seconds));
            match (self.phase, self.limit_seconds) {
                (HealthPhase::Starting, Some(limit)) => {
                    text.push('/');
                    text.push_str(&compact_duration(limit));
                }
                (HealthPhase::NotReady, Some(limit)) => text.push_str(&format!(
                    " (restart in {})",
                    compact_duration(limit.saturating_sub(seconds))
                )),
                (HealthPhase::NotReady, None) => text.push_str(" (never restarted)"),
                _ => {}
            }
        }
        if let Some(why) = &self.last_failure {
            text.push_str(": ");
            text.push_str(why);
        }
        text
    }
}

/// `40s`, `2m10s`, `5m`, `1h2m`: seconds the way `relish` shows a phase.
pub fn compact_duration(seconds: u64) -> String {
    let (hours, minutes, secs) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    match (hours, minutes, secs) {
        (0, 0, s) => format!("{s}s"),
        (0, m, 0) => format!("{m}m"),
        (0, m, s) => format!("{m}m{s}s"),
        (h, 0, _) => format!("{h}h"),
        (h, m, _) => format!("{h}h{m}m"),
    }
}

/// How a failing probe failed, in the node's words. For an exec probe it's
/// the start of its evidence (`exited 2`, `couldn't start`), never the
/// command's output; for an HTTP probe the status it was answered with
/// (`404`), never the answer's text.
pub fn failure_words(
    status: HealthStatus,
    exec_evidence: Option<&str>,
    http_status: Option<u16>,
) -> Option<String> {
    match status {
        HealthStatus::Healthy => None,
        HealthStatus::Timeout => Some("timed out".to_string()),
        HealthStatus::ConnectionRefused => Some("refused".to_string()),
        HealthStatus::Unhealthy => Some(match (exec_evidence, http_status) {
            (Some(evidence), _) => evidence.split(':').next().unwrap_or(evidence).to_string(),
            (None, Some(status)) => status.to_string(),
            (None, None) => "answered with an error".to_string(),
        }),
    }
}

/// The health view of an instance in `state` at `now`, for its status.
/// `None` when the state has no health phase.
pub fn instance_health(
    state: ContainerState,
    counters: &HealthCounters,
    config: &HealthCheckConfig,
    now: Instant,
) -> Option<InstanceHealth> {
    let phase = HealthPhase::of(state)?;
    let since = |at: Option<Instant>| at.map(|at| now.saturating_duration_since(at).as_secs());
    let (for_seconds, limit_seconds) = match phase {
        HealthPhase::Starting => (
            since(counters.starting_since).or(Some(0)),
            Some(config.startup_timeout.as_secs()),
        ),
        HealthPhase::Ready => (None, None),
        HealthPhase::NotReady => (
            since(counters.not_ready_since).or(Some(0)),
            config.restart_after.map(|after| after.as_secs()),
        ),
    };
    Some(InstanceHealth {
        phase,
        for_seconds,
        limit_seconds,
        probe: config.kind.to_string(),
        last_failure: (counters.consecutive_unhealthy > 0)
            .then(|| counters.last_failure.clone())
            .flatten(),
        failing_seconds: since(counters.failing_since),
        failed_probes: counters.consecutive_unhealthy,
        max_failed_probes: None,
        withdrawals_last_hour: counters.withdrawals_in_the_last_hour(now),
    })
}

/// How a rollout's wait for one replacement to become ready is going, as
/// the deploy worker last saw it (#3375).
///
/// The worker probes a replacement itself, before the node's own checks take
/// it over, so it tells the agent loop what it found: the instance's status
/// would otherwise say "starting" and nothing else until the rollback.
#[derive(Debug, Clone)]
pub struct RolloutCheck {
    /// The check.
    pub probe: String,
    /// When the wait began.
    pub since: Instant,
    /// How long the deploy waits.
    pub limit: Duration,
    /// Failed probes in a row that end the wait early, if the app says.
    pub max_failed_probes: Option<u32>,
    /// Failed probes in a row so far.
    pub failed_probes: u32,
    /// When the first of them ran.
    pub failing_since: Option<Instant>,
    /// Why the last one failed.
    pub last_failure: Option<String>,
}

impl RolloutCheck {
    /// The wait as an instance's status shows it at `now`.
    pub fn health(&self, now: Instant) -> InstanceHealth {
        let since = |at: Instant| now.saturating_duration_since(at).as_secs();
        InstanceHealth {
            phase: HealthPhase::Starting,
            for_seconds: Some(since(self.since)),
            limit_seconds: Some(self.limit.as_secs()),
            probe: self.probe.clone(),
            last_failure: self.last_failure.clone(),
            failing_seconds: self.failing_since.map(since),
            failed_probes: self.failed_probes,
            max_failed_probes: self.max_failed_probes,
            withdrawals_last_hour: 0,
        }
    }

    /// Count one probe that ran at `now`: `failure` says why it failed.
    pub fn record(&mut self, failure: Option<String>, now: Instant) {
        if failure.is_some() {
            self.failed_probes += 1;
            self.failing_since.get_or_insert(now);
        } else {
            self.failed_probes = 0;
            self.failing_since = None;
        }
        self.last_failure = failure;
    }

    /// Whether the app asked its deploys to give up after this many failed
    /// probes in a row.
    pub fn gives_up(&self) -> bool {
        self.max_failed_probes
            .is_some_and(|most| self.failed_probes >= most)
    }
}

impl Default for HealthCounters {
    fn default() -> Self {
        Self::new()
    }
}

/// The result of a single health probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthStatus {
    /// The probe passed: a 2xx answer, an accepted connection.
    Healthy,
    /// The probe got an answer that fails: an error HTTP status.
    Unhealthy,
    /// The probe timed out.
    Timeout,
    /// The probe could not connect.
    ConnectionRefused,
}

impl HealthStatus {
    /// Whether this result counts as a success.
    pub fn is_healthy(self) -> bool {
        matches!(self, HealthStatus::Healthy)
    }
}

/// Evaluate a probe result and determine whether a state transition is needed.
///
/// Pure function: takes the probe result, the instance's counters (already
/// updated with this result), its current state, its config and the time.
/// Returns `Some(new_state)` if a transition should happen, `None`
/// otherwise. Whether a not-ready instance is restarted is a separate
/// question, [`restart_due`], asked once its withdrawal is published.
pub fn evaluate_result(
    status: HealthStatus,
    counters: &HealthCounters,
    current_state: ContainerState,
    config: &HealthCheckConfig,
    now: Instant,
) -> Option<ContainerState> {
    match (current_state, status.is_healthy()) {
        // Starting: enough consecutive passes → ready.
        (ContainerState::HealthWait, true)
            if counters.consecutive_healthy >= config.threshold_healthy =>
        {
            Some(ContainerState::Running)
        }
        // Starting, and the startup window has run out without the
        // instance becoming ready: give it up so it doesn't sit in
        // HealthWait for ever. Failures inside the window change nothing.
        // Its process may still be running (a probe aimed at the wrong path
        // answers no matter how long it waits), so it goes to Stopping: the
        // agent kills it, then marks it Failed without restarting it. A
        // process that exits during the window never gets here; the agent's
        // state sweep sees the exit and restarts it.
        (ContainerState::HealthWait, _) if startup_expired(counters, config, now) => {
            Some(ContainerState::Stopping)
        }
        // Ready: enough consecutive failures → not ready.
        (ContainerState::Running, false)
            if counters.consecutive_unhealthy >= config.threshold_unhealthy =>
        {
            Some(ContainerState::Unhealthy)
        }
        // Not ready: enough consecutive passes → ready again, no restart.
        (ContainerState::Unhealthy, true)
            if counters.consecutive_healthy >= config.threshold_healthy =>
        {
            Some(ContainerState::Running)
        }
        // All other combinations: no state change
        _ => None,
    }
}

/// Whether a starting instance's `startup_timeout` has run out at `now`.
pub fn startup_expired(
    counters: &HealthCounters,
    config: &HealthCheckConfig,
    now: Instant,
) -> bool {
    counters
        .starting_since
        .is_some_and(|since| now.saturating_duration_since(since) >= config.startup_timeout)
}

/// Whether a not-ready instance has been not ready long enough to restart:
/// it's `Unhealthy`, its check restarts (`restart` isn't `false`), and it
/// was withdrawn at least `restart_after` before `now` without becoming
/// ready since.
pub fn restart_due(
    state: ContainerState,
    counters: &HealthCounters,
    config: &HealthCheckConfig,
    now: Instant,
) -> bool {
    let Some(restart_after) = config.restart_after else {
        return false;
    };
    state == ContainerState::Unhealthy
        && counters
            .not_ready_since
            .is_some_and(|since| now.saturating_duration_since(since) >= restart_after)
}

// ---------------------------------------------------------------------------
// Priority-queue scheduler
// ---------------------------------------------------------------------------

/// An entry in the health check priority queue.
#[derive(Debug, Clone, Eq, PartialEq)]
struct HealthCheckEntry {
    deadline: Instant,
    instance_id: InstanceId,
}

impl Ord for HealthCheckEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deadline.cmp(&other.deadline)
    }
}

impl PartialOrd for HealthCheckEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Schedules health checks using a min-heap ordered by deadline.
///
/// Uses explicit `Instant` parameters (instead of calling `Instant::now()`
/// internally) so tests can be deterministic without time-mocking libraries.
///
/// Unregistered entries are lazily skipped in `pop_due` rather than eagerly
/// removed from the heap — simpler and efficient enough for our scale.
pub struct HealthChecker {
    /// Min-heap: earliest deadline first via `Reverse`.
    heap: BinaryHeap<Reverse<HealthCheckEntry>>,
    /// Config per instance. Also serves as the "registered" set for
    /// lazy deletion: if an instance_id isn't here, stale heap entries
    /// are skipped.
    configs: HashMap<InstanceId, HealthCheckConfig>,
}

impl HealthChecker {
    /// Create an empty health checker.
    pub fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
            configs: HashMap::new(),
        }
    }

    /// Register an instance for health checking.
    ///
    /// The first probe is scheduled at `now + config.initial_delay`.
    pub fn register(&mut self, instance_id: InstanceId, config: HealthCheckConfig, now: Instant) {
        let deadline = deadline_after(now, config.initial_delay);
        self.configs.insert(instance_id.clone(), config);
        self.heap.push(Reverse(HealthCheckEntry {
            deadline,
            instance_id,
        }));
    }

    /// Remove an instance from health checking.
    ///
    /// Stale entries in the heap are skipped lazily by `pop_due`.
    pub fn unregister(&mut self, instance_id: &InstanceId) {
        self.configs.remove(instance_id);
    }

    /// The earliest deadline in the queue, or `None` if empty.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.heap.peek().map(|Reverse(entry)| entry.deadline)
    }

    /// Pop the next due check if its deadline has passed.
    ///
    /// Skips entries for unregistered instances (lazy deletion).
    /// Returns the instance ID and a clone of its config.
    pub fn pop_due(&mut self, now: Instant) -> Option<(InstanceId, HealthCheckConfig)> {
        while let Some(top) = self.heap.peek_mut() {
            if top.0.deadline > now {
                return None;
            }
            let Reverse(entry) = std::collections::binary_heap::PeekMut::pop(top);
            // Skip stale entries from unregistered instances
            if let Some(config) = self.configs.get(&entry.instance_id) {
                return Some((entry.instance_id, config.clone()));
            }
        }
        None
    }

    /// Schedule the next check for an instance at `now + interval`.
    ///
    /// Call this after processing a health check result.
    pub fn schedule_next(&mut self, instance_id: InstanceId, now: Instant) {
        if let Some(config) = self.configs.get(&instance_id) {
            let deadline = deadline_after(now, config.interval);
            self.heap.push(Reverse(HealthCheckEntry {
                deadline,
                instance_id,
            }));
        }
    }

    /// Schedule the next check for an instance at `deadline`, whatever its
    /// interval: for a check that fell due before its instance could be
    /// probed.
    pub fn schedule_at(&mut self, instance_id: InstanceId, deadline: Instant) {
        if self.configs.contains_key(&instance_id) {
            self.heap.push(Reverse(HealthCheckEntry {
                deadline,
                instance_id,
            }));
        }
    }

    /// Number of currently registered instances.
    pub fn registered_count(&self) -> usize {
        self.configs.len()
    }
}

impl Default for HealthChecker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {

    mod lifecycle_view {
        use super::super::*;

        fn config() -> HealthCheckConfig {
            HealthCheckConfig {
                kind: ProbeKind::Exec {
                    command: vec!["pg_isready".into(), "-q".into()],
                },
                interval: Duration::from_secs(10),
                timeout: Duration::from_secs(5),
                threshold_unhealthy: 3,
                threshold_healthy: 1,
                initial_delay: Duration::ZERO,
                startup_timeout: Duration::from_secs(600),
                restart_after: Some(Duration::from_secs(60)),
            }
        }

        #[test]
        fn a_starting_instance_says_how_long_of_its_window() {
            let now = Instant::now();
            let mut counters = HealthCounters::new();
            counters.start_startup(now);
            let health = instance_health(
                ContainerState::HealthWait,
                &counters,
                &config(),
                now + Duration::from_secs(130),
            )
            .unwrap();
            assert_eq!(health.phase, HealthPhase::Starting);
            assert_eq!(health.describe(), "starting 2m10s/10m");
        }

        /// #3375: how long a check has been failing is measured from the
        /// first failure in a row, and a pass ends it. An HTTP failure is
        /// named by its status.
        #[test]
        fn a_failing_check_counts_from_its_first_failure_in_a_row() {
            let now = Instant::now();
            let mut counters = HealthCounters::new();
            counters.start_startup(now);
            counters.record_unhealthy(now);
            counters.record_healthy();
            counters.record_unhealthy(now + Duration::from_secs(5));
            counters.record_unhealthy(now + Duration::from_secs(8));
            counters.last_failure = failure_words(HealthStatus::Unhealthy, None, Some(503));
            let health = |counters: &HealthCounters| {
                instance_health(
                    ContainerState::HealthWait,
                    counters,
                    &config(),
                    now + Duration::from_secs(12),
                )
                .unwrap()
            };
            let failing = health(&counters);
            assert_eq!(failing.for_seconds, Some(12));
            assert_eq!(failing.failing_seconds, Some(7));
            assert_eq!(failing.failed_probes, 2);
            assert_eq!(failing.last_failure.as_deref(), Some("503"));
            counters.record_healthy();
            let passing = health(&counters);
            assert_eq!(passing.failing_seconds, None);
            assert_eq!(passing.failed_probes, 0);
        }

        #[test]
        fn a_not_ready_instance_says_when_it_restarts_and_why() {
            let now = Instant::now();
            let mut counters = HealthCounters::new();
            counters.record_unhealthy(now);
            counters.last_failure =
                failure_words(HealthStatus::Unhealthy, Some("exited 2: no"), None);
            counters.advance_clocks(ContainerState::Unhealthy, now);
            let health = instance_health(
                ContainerState::Unhealthy,
                &counters,
                &config(),
                now + Duration::from_secs(40),
            )
            .unwrap();
            assert_eq!(
                health.describe(),
                "not-ready 40s (restart in 20s): exited 2"
            );
            let mut never = config();
            never.restart_after = None;
            let health =
                instance_health(ContainerState::Unhealthy, &counters, &never, now).unwrap();
            assert_eq!(
                health.describe(),
                "not-ready 0s (never restarted): exited 2"
            );
        }

        #[test]
        fn a_ready_instance_is_just_ready_and_states_without_a_phase_have_none() {
            let counters = HealthCounters::new();
            let health = instance_health(
                ContainerState::Running,
                &counters,
                &config(),
                Instant::now(),
            )
            .unwrap();
            assert_eq!(health.describe(), "ready");
            assert!(
                instance_health(
                    ContainerState::Stopped,
                    &counters,
                    &config(),
                    Instant::now()
                )
                .is_none()
            );
        }

        #[test]
        fn withdrawals_older_than_an_hour_stop_counting() {
            let start = Instant::now();
            let mut counters = HealthCounters::new();
            for minute in [0, 10, 50] {
                counters.record_withdrawal(start + Duration::from_secs(minute * 60));
            }
            assert_eq!(
                counters.withdrawals_in_the_last_hour(start + Duration::from_secs(55 * 60)),
                3
            );
            assert_eq!(
                counters.withdrawals_in_the_last_hour(start + Duration::from_secs(65 * 60)),
                2
            );
        }

        #[test]
        fn the_phase_words_are_the_agent_contracts() {
            assert_eq!(
                serde_json::to_value(HealthPhase::NotReady).unwrap(),
                "not-ready"
            );
            assert_eq!(compact_duration(3720), "1h2m");
            assert_eq!(compact_duration(300), "5m");
        }
    }

    use super::*;
    use proptest::prelude::*;

    // -- HealthCheckConfig resolution -----------------------------------------

    fn make_spec(path: &str) -> HealthSpec {
        HealthSpec {
            path: Some(path.to_string()),
            port: None,
            protocol: HealthProtocol::Http,
            command: None,
            interval: None,
            timeout: None,
            threshold_unhealthy: None,
            threshold_healthy: None,
            initial_delay: None,
            startup_timeout: None,
            restart_after: None,
            restart: None,
        }
    }

    fn resolve(spec: &HealthSpec, app_port: u16) -> HealthCheckConfig {
        HealthCheckConfig::from_spec(spec, app_port).unwrap()
    }

    #[test]
    fn config_from_spec_applies_defaults() {
        let spec = make_spec("/healthz");
        let config = resolve(&spec, 8080);
        assert_eq!(
            config.kind,
            ProbeKind::Http {
                path: "/healthz".to_string(),
                tls: false,
                port: 8080
            }
        );
        assert_eq!(config.interval, Duration::from_secs(10));
        assert_eq!(config.timeout, Duration::from_secs(5));
        assert_eq!(config.threshold_unhealthy, 3);
        assert_eq!(config.threshold_healthy, 1);
        assert_eq!(config.initial_delay, Duration::ZERO);
        assert_eq!(config.startup_timeout, Duration::from_secs(300));
        assert_eq!(config.restart_after, Some(Duration::from_secs(60)));
    }

    #[test]
    fn an_interval_alone_caps_the_default_timeout_at_the_interval() {
        // The gym's health-restart scenario set only `interval = 2` and was
        // refused over a 5 s timeout it never wrote.
        for (interval, timeout) in [(1, 1), (2, 2), (5, 5), (10, 5)] {
            let spec = HealthSpec {
                interval: Some(interval),
                ..make_spec("/healthz")
            };
            let config = resolve(&spec, 8080);
            assert_eq!(config.interval, Duration::from_secs(interval));
            assert_eq!(
                config.timeout,
                Duration::from_secs(timeout),
                "interval {interval}"
            );
        }
    }

    #[test]
    fn an_explicit_timeout_is_kept_as_written() {
        let spec = HealthSpec {
            interval: Some(2),
            timeout: Some(2),
            ..make_spec("/healthz")
        };
        assert_eq!(resolve(&spec, 8080).timeout, Duration::from_secs(2));
        let spec = HealthSpec {
            interval: Some(30),
            timeout: Some(20),
            ..make_spec("/healthz")
        };
        assert_eq!(resolve(&spec, 8080).timeout, Duration::from_secs(20));
    }

    #[test]
    fn config_from_spec_uses_custom_values() {
        let spec = HealthSpec {
            path: Some("/ready".to_string()),
            port: Some(9090),
            protocol: HealthProtocol::Https,
            command: None,
            interval: Some(30),
            timeout: Some(10),
            threshold_unhealthy: Some(5),
            threshold_healthy: Some(2),
            initial_delay: Some(15),
            startup_timeout: Some(900),
            restart_after: Some(120),
            restart: None,
        };
        let config = resolve(&spec, 8080);
        assert_eq!(
            config.kind,
            ProbeKind::Http {
                path: "/ready".to_string(),
                tls: true,
                port: 9090
            }
        );
        assert_eq!(config.kind.protocol(), HealthProtocol::Https);
        assert_eq!(config.interval, Duration::from_secs(30));
        assert_eq!(config.timeout, Duration::from_secs(10));
        assert_eq!(config.threshold_unhealthy, 5);
        assert_eq!(config.threshold_healthy, 2);
        assert_eq!(config.initial_delay, Duration::from_secs(15));
        assert_eq!(config.startup_timeout, Duration::from_secs(900));
        assert_eq!(config.restart_after, Some(Duration::from_secs(120)));
    }

    #[test]
    fn config_from_spec_falls_back_to_app_port() {
        let config = resolve(&make_spec("/health"), 3000);
        assert_eq!(config.kind.port(), Some(3000));
    }

    #[test]
    fn a_tcp_check_resolves_to_a_tcp_probe_on_the_port() {
        let spec = HealthSpec {
            path: None,
            protocol: HealthProtocol::Tcp,
            ..make_spec("/")
        };
        let config = resolve(&spec, 6379);
        assert_eq!(config.kind, ProbeKind::Tcp { port: 6379 });
        assert_eq!(config.kind.to_string(), "tcp port 6379");
    }

    #[test]
    fn an_exec_check_resolves_to_its_command() {
        let spec = HealthSpec {
            path: None,
            protocol: HealthProtocol::Exec,
            command: Some(vec!["pg_isready".into(), "-q".into()]),
            ..make_spec("/")
        };
        let config = resolve(&spec, 5432);
        assert_eq!(
            config.kind,
            ProbeKind::Exec {
                command: vec!["pg_isready".into(), "-q".into()]
            }
        );
        assert_eq!(config.kind.port(), None);
        assert_eq!(config.kind.to_string(), "exec pg_isready -q");
    }

    #[test]
    fn a_spec_validation_refuses_resolves_to_nothing() {
        let no_path = HealthSpec {
            path: None,
            ..make_spec("/")
        };
        assert!(HealthCheckConfig::from_spec(&no_path, 80).is_none());
        let no_command = HealthSpec {
            path: None,
            protocol: HealthProtocol::Exec,
            ..make_spec("/")
        };
        assert!(HealthCheckConfig::from_spec(&no_command, 80).is_none());
        let empty_command = HealthSpec {
            command: Some(Vec::new()),
            ..no_command
        };
        assert!(HealthCheckConfig::from_spec(&empty_command, 80).is_none());
    }

    #[test]
    fn restart_false_never_restarts_on_health() {
        let spec = HealthSpec {
            restart: Some(false),
            ..make_spec("/healthz")
        };
        assert_eq!(resolve(&spec, 80).restart_after, None);
    }

    fn app(toml_str: &str) -> crate::config::app::AppSpec {
        toml::from_str(toml_str).unwrap()
    }

    /// #634, decision 6: an app with a `port` and no `[health]` is ready
    /// once the port accepts a connection. The check only decides
    /// readiness: it never restarts, and a startup that never passes is
    /// given up after the default window.
    #[test]
    fn an_app_with_a_port_and_no_health_gets_an_implicit_tcp_check() {
        let config =
            HealthCheckConfig::for_app(&app("image = \"redis:7\"\nport = 6379\n")).unwrap();
        assert_eq!(config.kind, ProbeKind::Tcp { port: 6379 });
        assert_eq!(config.restart_after, None);
        assert_eq!(
            config.startup_timeout,
            Duration::from_secs(DEFAULT_STARTUP_TIMEOUT_SECS)
        );
        assert_eq!(
            config.interval,
            Duration::from_secs(DEFAULT_HEALTH_INTERVAL_SECS)
        );
        assert_eq!(config.threshold_healthy, 1);
        assert_eq!(config.threshold_unhealthy, 3);
        assert_eq!(config.initial_delay, Duration::ZERO);
    }

    #[test]
    fn an_app_without_a_port_has_no_implicit_check() {
        assert!(HealthCheckConfig::for_app(&app("image = \"worker:1\"\n")).is_none());
    }

    #[test]
    fn an_explicit_health_check_wins_over_the_implicit_one() {
        let config = HealthCheckConfig::for_app(&app(
            "image = \"web:1\"\nport = 8080\n[health]\npath = \"/healthz\"\n",
        ))
        .unwrap();
        assert_eq!(
            config.kind,
            ProbeKind::Http {
                path: "/healthz".to_string(),
                tls: false,
                port: 8080
            }
        );
        assert_eq!(config.restart_after, Some(Duration::from_secs(60)));
    }

    #[test]
    fn the_default_restart_after_stretches_to_one_interval() {
        let spec = HealthSpec {
            interval: Some(90),
            ..make_spec("/healthz")
        };
        assert_eq!(
            resolve(&spec, 80).restart_after,
            Some(Duration::from_secs(90))
        );
    }

    #[test]
    fn the_default_startup_timeout_stretches_to_cover_the_initial_delay() {
        let spec = HealthSpec {
            initial_delay: Some(400),
            ..make_spec("/healthz")
        };
        assert_eq!(resolve(&spec, 80).startup_timeout, Duration::from_secs(405));
    }

    #[test]
    fn an_existing_health_block_resolves_to_the_same_probe_as_before() {
        // A 0.3.x `[health]` block: path, port, protocol and timings.
        let spec: HealthSpec = toml::from_str(
            "path = \"/healthz\"\nport = 8081\nprotocol = \"https\"\ninterval = 15\n\
             timeout = 3\nthreshold_unhealthy = 5\nthreshold_healthy = 2\ninitial_delay = 10\n",
        )
        .unwrap();
        let config = resolve(&spec, 8080);
        assert_eq!(
            config.kind.to_string(),
            "https port 8081 path /healthz",
            "the probe evidence reads as it did"
        );
        assert_eq!(config.interval, Duration::from_secs(15));
        assert_eq!(config.timeout, Duration::from_secs(3));
        assert_eq!(config.threshold_unhealthy, 5);
        assert_eq!(config.threshold_healthy, 2);
        assert_eq!(config.initial_delay, Duration::from_secs(10));
    }

    // -- HealthCounters -------------------------------------------------------

    #[test]
    fn counters_start_at_zero() {
        let counters = HealthCounters::new();
        assert_eq!(counters.consecutive_healthy, 0);
        assert_eq!(counters.consecutive_unhealthy, 0);
        assert_eq!(counters.starting_since, None);
        assert_eq!(counters.not_ready_since, None);
    }

    #[test]
    fn record_healthy_increments_and_resets_unhealthy() {
        let mut counters = HealthCounters::new();
        counters.record_unhealthy(Instant::now());
        counters.record_unhealthy(Instant::now());
        counters.record_healthy();
        assert_eq!(counters.consecutive_healthy, 1);
        assert_eq!(counters.consecutive_unhealthy, 0);
    }

    #[test]
    fn record_unhealthy_increments_and_resets_healthy() {
        let mut counters = HealthCounters::new();
        counters.record_healthy();
        counters.record_healthy();
        counters.record_unhealthy(Instant::now());
        assert_eq!(counters.consecutive_unhealthy, 1);
        assert_eq!(counters.consecutive_healthy, 0);
    }

    #[test]
    fn reset_clears_both_counters_and_both_clocks() {
        let mut counters = HealthCounters::new();
        counters.record_healthy();
        counters.record_healthy();
        counters.starting_since = Some(Instant::now());
        counters.not_ready_since = Some(Instant::now());
        counters.reset();
        assert_eq!(counters.consecutive_healthy, 0);
        assert_eq!(counters.consecutive_unhealthy, 0);
        assert_eq!(counters.starting_since, None);
        assert_eq!(counters.not_ready_since, None);
    }

    #[test]
    fn the_not_ready_clock_runs_until_the_instance_is_ready_again() {
        let t0 = Instant::now();
        let mut counters = HealthCounters::new();
        counters.advance_clocks(ContainerState::Unhealthy, t0);
        assert_eq!(counters.not_ready_since, Some(t0));
        // A later failure keeps the run's start.
        counters.advance_clocks(ContainerState::Unhealthy, t0 + secs(10));
        assert_eq!(counters.not_ready_since, Some(t0));
        // A pass that isn't enough to make it ready leaves the clock alone
        // (maintainer, 13 Dec 2026): a hung app that answers now and then
        // is still restarted.
        counters.advance_clocks(ContainerState::Unhealthy, t0 + secs(20));
        assert_eq!(counters.not_ready_since, Some(t0));
        counters.advance_clocks(ContainerState::Unhealthy, t0 + secs(30));
        assert_eq!(counters.not_ready_since, Some(t0));
        // Ready again: both clocks stop.
        counters.advance_clocks(ContainerState::Running, t0 + secs(40));
        assert_eq!(counters.not_ready_since, None);
        assert_eq!(counters.starting_since, None);
    }

    #[test]
    fn start_startup_starts_the_clock_and_clears_the_counters() {
        let t0 = Instant::now();
        let mut counters = HealthCounters::new();
        counters.record_unhealthy(Instant::now());
        counters.start_startup(t0);
        assert_eq!(counters.starting_since, Some(t0));
        assert_eq!(counters.consecutive_unhealthy, 0);
    }

    // -- HealthStatus ---------------------------------------------------------

    #[test]
    fn healthy_is_healthy() {
        assert!(HealthStatus::Healthy.is_healthy());
    }

    #[test]
    fn unhealthy_statuses_are_not_healthy() {
        assert!(!HealthStatus::Unhealthy.is_healthy());
        assert!(!HealthStatus::Timeout.is_healthy());
        assert!(!HealthStatus::ConnectionRefused.is_healthy());
    }

    // -- evaluate_result and restart_due --------------------------------------

    fn default_config() -> HealthCheckConfig {
        resolve(&make_spec("/healthz"), 8080)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn counters(healthy: u32, unhealthy: u32) -> HealthCounters {
        HealthCounters {
            consecutive_healthy: healthy,
            consecutive_unhealthy: unhealthy,
            ..HealthCounters::new()
        }
    }

    /// One row of the transition table: the phase, the probe, the counters
    /// after it, how long the phase's clock has run, and what must follow.
    struct Row {
        state: ContainerState,
        status: HealthStatus,
        healthy: u32,
        unhealthy: u32,
        elapsed: u64,
        expect: Option<ContainerState>,
        why: &'static str,
    }

    #[test]
    fn evaluate_result_follows_the_lifecycle_table() {
        use ContainerState as C;
        use HealthStatus as H;
        let rows = [
            Row {
                state: C::HealthWait,
                status: H::Healthy,
                healthy: 1,
                unhealthy: 0,
                elapsed: 0,
                expect: Some(C::Running),
                why: "first pass ends startup",
            },
            Row {
                state: C::HealthWait,
                status: H::Healthy,
                healthy: 1,
                unhealthy: 0,
                elapsed: 400,
                expect: Some(C::Running),
                why: "a pass that makes it ready wins over the window",
            },
            Row {
                state: C::HealthWait,
                status: H::ConnectionRefused,
                healthy: 0,
                unhealthy: 3,
                elapsed: 10,
                expect: None,
                why: "failures in startup don't withdraw",
            },
            Row {
                state: C::HealthWait,
                status: H::Timeout,
                healthy: 0,
                unhealthy: 500,
                elapsed: 299,
                expect: None,
                why: "any number of failures inside the window",
            },
            Row {
                state: C::HealthWait,
                status: H::Timeout,
                healthy: 0,
                unhealthy: 5,
                elapsed: 300,
                expect: Some(C::Stopping),
                why: "the window ran out",
            },
            Row {
                state: C::HealthWait,
                status: H::Unhealthy,
                healthy: 0,
                unhealthy: 1,
                elapsed: 3_000,
                expect: Some(C::Stopping),
                why: "however few probes ran",
            },
            Row {
                state: C::Running,
                status: H::Unhealthy,
                healthy: 0,
                unhealthy: 2,
                elapsed: 0,
                expect: None,
                why: "below threshold_unhealthy",
            },
            Row {
                state: C::Running,
                status: H::Unhealthy,
                healthy: 0,
                unhealthy: 3,
                elapsed: 0,
                expect: Some(C::Unhealthy),
                why: "threshold_unhealthy withdraws",
            },
            Row {
                state: C::Running,
                status: H::Timeout,
                healthy: 0,
                unhealthy: 3,
                elapsed: 0,
                expect: Some(C::Unhealthy),
                why: "a timeout is a failure",
            },
            Row {
                state: C::Running,
                status: H::ConnectionRefused,
                healthy: 0,
                unhealthy: 3,
                elapsed: 0,
                expect: Some(C::Unhealthy),
                why: "a refusal is a failure",
            },
            Row {
                state: C::Running,
                status: H::Healthy,
                healthy: 9,
                unhealthy: 0,
                elapsed: 0,
                expect: None,
                why: "ready stays ready",
            },
            Row {
                state: C::Unhealthy,
                status: H::Healthy,
                healthy: 1,
                unhealthy: 0,
                elapsed: 0,
                expect: Some(C::Running),
                why: "a pass puts it back",
            },
            Row {
                state: C::Unhealthy,
                status: H::Unhealthy,
                healthy: 0,
                unhealthy: 40,
                elapsed: 3_000,
                expect: None,
                why: "not ready never transitions on failure: restart is restart_due's",
            },
            Row {
                state: C::Pending,
                status: H::Healthy,
                healthy: 10,
                unhealthy: 0,
                elapsed: 0,
                expect: None,
                why: "pending ignores probes",
            },
            Row {
                state: C::Stopping,
                status: H::Unhealthy,
                healthy: 0,
                unhealthy: 10,
                elapsed: 3_000,
                expect: None,
                why: "stopping ignores probes",
            },
        ];
        let config = default_config();
        let t0 = Instant::now();
        for row in rows {
            let mut counters = counters(row.healthy, row.unhealthy);
            counters.starting_since = (row.state == C::HealthWait).then_some(t0);
            counters.not_ready_since = (row.state == C::Unhealthy).then_some(t0);
            let got = evaluate_result(
                row.status,
                &counters,
                row.state,
                &config,
                t0 + secs(row.elapsed),
            );
            assert_eq!(
                got, row.expect,
                "{}: {:?} {:?}",
                row.why, row.state, row.status
            );
        }
    }

    #[test]
    fn health_wait_no_transition_below_threshold() {
        let mut config = default_config();
        config.threshold_healthy = 3;
        let mut counters = counters(2, 0);
        let t0 = Instant::now();
        counters.starting_since = Some(t0);
        let result = evaluate_result(
            HealthStatus::Healthy,
            &counters,
            ContainerState::HealthWait,
            &config,
            t0,
        );
        assert_eq!(result, None);
    }

    #[test]
    fn unhealthy_below_threshold_healthy_stays_not_ready() {
        let mut config = default_config();
        config.threshold_healthy = 2;
        let result = evaluate_result(
            HealthStatus::Healthy,
            &counters(1, 0),
            ContainerState::Unhealthy,
            &config,
            Instant::now(),
        );
        assert_eq!(result, None);
    }

    #[test]
    fn the_startup_window_is_a_time_whatever_the_interval() {
        // Today's grace counted 60 probes, so it depended on the interval
        // and on how long each probe took. A window of 300 s ends at 300 s.
        let t0 = Instant::now();
        for interval in [1, 2, 10, 30] {
            let config = resolve(
                &HealthSpec {
                    interval: Some(interval),
                    ..make_spec("/healthz")
                },
                80,
            );
            let mut counters = counters(0, 1);
            counters.starting_since = Some(t0);
            let at = |elapsed| {
                evaluate_result(
                    HealthStatus::Timeout,
                    &counters,
                    ContainerState::HealthWait,
                    &config,
                    t0 + secs(elapsed),
                )
            };
            assert_eq!(at(299), None, "interval {interval}");
            assert_eq!(
                at(300),
                Some(ContainerState::Stopping),
                "interval {interval}"
            );
        }
    }

    #[test]
    fn restart_waits_for_restart_after_of_continuous_failure() {
        let config = default_config();
        let t0 = Instant::now();
        let mut counters = counters(0, 3);
        counters.not_ready_since = Some(t0);
        let due = |elapsed| {
            restart_due(
                ContainerState::Unhealthy,
                &counters,
                &config,
                t0 + secs(elapsed),
            )
        };
        assert!(!due(0));
        assert!(!due(59));
        assert!(due(60));
        assert!(due(600));
    }

    #[test]
    fn restart_is_never_due_outside_not_ready() {
        let config = default_config();
        let t0 = Instant::now();
        let mut counters = counters(0, 3);
        counters.not_ready_since = Some(t0);
        for state in [
            ContainerState::HealthWait,
            ContainerState::Running,
            ContainerState::Stopping,
            ContainerState::Stopped,
        ] {
            assert!(
                !restart_due(state, &counters, &config, t0 + secs(600)),
                "{state:?}"
            );
        }
    }

    #[test]
    fn restart_is_never_due_with_no_failure_run() {
        // The instance hasn't been not ready at all: no clock.
        let config = default_config();
        assert!(!restart_due(
            ContainerState::Unhealthy,
            &counters(1, 0),
            &config,
            Instant::now()
        ));
    }

    #[test]
    fn restart_false_is_never_due() {
        let mut config = default_config();
        config.restart_after = None;
        let t0 = Instant::now();
        let mut counters = counters(0, 3);
        counters.not_ready_since = Some(t0);
        assert!(!restart_due(
            ContainerState::Unhealthy,
            &counters,
            &config,
            t0 + secs(86_400)
        ));
    }

    #[test]
    fn a_hung_app_that_passes_now_and_then_is_still_restarted() {
        // fail, fail, pass, fail, fail, ... every 10 s, with
        // `threshold_healthy = 2`: a single pass never makes it ready, so
        // it's restarted `restart_after` after it was withdrawn.
        let mut config = default_config();
        config.threshold_healthy = 2;
        config.threshold_unhealthy = 1;
        // Two passes to become ready first.
        let mut steps = vec![(true, 1), (true, 1)];
        for index in 0..20 {
            steps.push((index % 3 == 2, 10));
        }
        let trace = simulate(&config, &steps);
        let withdrawn = trace
            .iter()
            .find(|(_, state, _, _)| *state == ContainerState::Unhealthy)
            .unwrap()
            .0;
        let (restarted_at, _, _, _) = trace.iter().find(|step| step.3).expect("never restarted");
        assert_eq!(restarted_at.saturating_duration_since(withdrawn), secs(60));
    }

    #[test]
    fn a_return_to_ready_resets_the_restart_clock() {
        // With `threshold_healthy = 1` the pass makes it ready, so the next
        // withdrawal starts a fresh minute: that's intended.
        let mut config = default_config();
        config.threshold_unhealthy = 1;
        let mut steps = vec![(true, 1)];
        for index in 0..20 {
            steps.push((index % 3 == 2, 10));
        }
        let trace = simulate(&config, &steps);
        assert!(
            trace.iter().all(|step| !step.3),
            "restarted although it kept returning to ready"
        );
    }

    /// One step of a simulated instance: what the probe said and how long
    /// it took to come back after the last one.
    fn simulate(
        config: &HealthCheckConfig,
        steps: &[(bool, u64)],
    ) -> Vec<(Instant, ContainerState, bool, bool)> {
        // (time, state after, routable, restarted)
        let t0 = Instant::now();
        let mut now = t0;
        let mut state = ContainerState::HealthWait;
        let mut counters = HealthCounters::new();
        counters.start_startup(t0);
        let mut trace = Vec::new();
        for (passed, gap) in steps {
            now += secs(*gap);
            let status = if *passed {
                HealthStatus::Healthy
            } else {
                HealthStatus::Timeout
            };
            if *passed {
                counters.record_healthy();
            } else {
                counters.record_unhealthy(now);
            }
            if let Some(next) = evaluate_result(status, &counters, state, config, now) {
                state = next;
            }
            counters.advance_clocks(state, now);
            let restarted = restart_due(state, &counters, config, now);
            trace.push((now, state, state == ContainerState::Running, restarted));
            if restarted || state == ContainerState::Stopping {
                break;
            }
        }
        trace
    }

    proptest! {
        /// Over any run of probe results and gaps between them: an instance
        /// is routable only after a pass; it's restarted exactly when it has
        /// been not ready for `restart_after`, since the clock resets only on
        /// a return to ready; and its startup
        /// ends within `startup_timeout` plus one probe.
        #[test]
        fn the_lifecycle_holds_over_any_probe_sequence(
            steps in proptest::collection::vec((any::<bool>(), 1u64..40), 1..200),
            threshold_healthy in 1u32..4,
            threshold_unhealthy in 1u32..5,
        ) {
            let mut config = default_config();
            config.threshold_healthy = threshold_healthy;
            config.threshold_unhealthy = threshold_unhealthy;
            let trace = simulate(&config, &steps);
            let t0 = trace[0].0 - secs(steps[0].1);
            let mut passed_once = false;
            let mut failing_since: Option<Instant> = None;
            let mut left_startup = false;
            for (index, (now, state, routable, restarted)) in trace.iter().enumerate() {
                let (passed, gap) = steps[index];
                passed_once |= passed;
                if *routable {
                    prop_assert!(passed_once, "routable before any pass");
                }
                // The clock starts when the instance is withdrawn and only a
                // return to ready stops it: no pass in between resets it.
                if *state == ContainerState::Unhealthy {
                    failing_since.get_or_insert(*now);
                    let not_ready = now.saturating_duration_since(failing_since.unwrap());
                    prop_assert_eq!(
                        *restarted,
                        not_ready >= secs(60),
                        "restart due {} after withdrawal",
                        not_ready.as_secs()
                    );
                } else {
                    failing_since = None;
                }
                if *restarted {
                    let since = failing_since.expect("restart with no failure run");
                    prop_assert!(now.saturating_duration_since(since) >= secs(60));
                }
                if *state == ContainerState::HealthWait {
                    // Still starting: the window hasn't run out before this
                    // probe, give or take the probe that reported it.
                    prop_assert!(now.saturating_duration_since(t0) < config.startup_timeout + secs(gap));
                    prop_assert!(!left_startup, "back to starting");
                } else {
                    left_startup = true;
                }
                if *state == ContainerState::Stopping {
                    prop_assert!(now.saturating_duration_since(t0) >= config.startup_timeout);
                    prop_assert!(
                        now.saturating_duration_since(t0) < config.startup_timeout + secs(gap)
                    );
                }
            }
        }
    }

    // -- HealthChecker scheduling ---------------------------------------------

    #[test]
    fn register_schedules_first_check_after_initial_delay() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let mut config = default_config();
        config.initial_delay = Duration::from_secs(5);

        checker.register(InstanceId("web-0".to_string()), config, now);

        assert_eq!(checker.registered_count(), 1);
        let deadline = checker.next_deadline().unwrap();
        assert_eq!(deadline, now + Duration::from_secs(5));
    }

    #[test]
    fn register_with_zero_delay_schedules_immediately() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let config = default_config();

        checker.register(InstanceId("web-0".to_string()), config, now);
        assert_eq!(checker.next_deadline().unwrap(), now);
    }

    #[test]
    fn pop_due_returns_none_before_deadline() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let mut config = default_config();
        config.initial_delay = Duration::from_secs(10);

        checker.register(InstanceId("web-0".to_string()), config, now);

        // 5 seconds later: not yet due
        assert!(checker.pop_due(now + Duration::from_secs(5)).is_none());
    }

    #[test]
    fn pop_due_returns_entry_at_deadline() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let config = default_config();

        checker.register(InstanceId("web-0".to_string()), config, now);

        let (id, _cfg) = checker.pop_due(now).unwrap();
        assert_eq!(id, InstanceId("web-0".to_string()));
    }

    #[test]
    fn pop_due_returns_earliest_first() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();

        let mut early_config = default_config();
        early_config.initial_delay = Duration::from_secs(1);
        let mut late_config = default_config();
        late_config.initial_delay = Duration::from_secs(5);

        checker.register(InstanceId("late-0".to_string()), late_config, now);
        checker.register(InstanceId("early-0".to_string()), early_config, now);

        let after_both = now + Duration::from_secs(10);
        let (first_id, _) = checker.pop_due(after_both).unwrap();
        assert_eq!(first_id, InstanceId("early-0".to_string()));

        let (second_id, _) = checker.pop_due(after_both).unwrap();
        assert_eq!(second_id, InstanceId("late-0".to_string()));
    }

    #[test]
    fn unregister_causes_lazy_skip() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let config = default_config();

        checker.register(InstanceId("web-0".to_string()), config.clone(), now);
        checker.register(InstanceId("web-1".to_string()), config, now);
        checker.unregister(&InstanceId("web-0".to_string()));

        assert_eq!(checker.registered_count(), 1);

        let (id, _) = checker.pop_due(now).unwrap();
        assert_eq!(id, InstanceId("web-1".to_string()));
    }

    #[test]
    fn schedule_next_adds_interval() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let config = default_config(); // interval = 10s

        checker.register(InstanceId("web-0".to_string()), config, now);
        // Pop the initial entry
        let _ = checker.pop_due(now).unwrap();

        // Schedule next
        checker.schedule_next(InstanceId("web-0".to_string()), now);

        let deadline = checker.next_deadline().unwrap();
        assert_eq!(deadline, now + Duration::from_secs(10));
    }

    #[test]
    fn an_initial_delay_past_the_clock_is_cut_to_the_maximum() {
        // Validation refuses this, but a config that skipped it must not
        // panic the agent loop on `Instant + Duration` overflow.
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let mut config = default_config();
        config.initial_delay = Duration::from_secs(i64::MAX as u64);

        checker.register(InstanceId("web-0".to_string()), config, now);

        assert_eq!(
            checker.next_deadline().unwrap(),
            now + Duration::from_secs(MAX_HEALTH_DELAY_SECS)
        );
    }

    #[test]
    fn an_interval_past_the_clock_is_cut_to_the_maximum() {
        let mut checker = HealthChecker::new();
        let now = Instant::now();
        let mut config = default_config();
        config.interval = Duration::from_secs(u64::MAX);

        checker.register(InstanceId("web-0".to_string()), config, now);
        let _ = checker.pop_due(now).unwrap();
        checker.schedule_next(InstanceId("web-0".to_string()), now);

        assert_eq!(
            checker.next_deadline().unwrap(),
            now + Duration::from_secs(MAX_HEALTH_DELAY_SECS)
        );
    }

    #[test]
    fn empty_checker_has_no_deadline() {
        let checker = HealthChecker::new();
        assert!(checker.next_deadline().is_none());
        assert_eq!(checker.registered_count(), 0);
    }

    #[test]
    fn pop_due_on_empty_returns_none() {
        let mut checker = HealthChecker::new();
        assert!(checker.pop_due(Instant::now()).is_none());
    }
}
