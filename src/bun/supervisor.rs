/// Workload supervisor.
///
/// Manages all workload instances on a single node: creating instances
/// from app specs, tracking their lifecycle state, processing health
/// check results, and deciding when to restart failed instances.
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::time::Instant;

use crate::config::app::AppSpec;
use crate::grill::oci::OciSpec;
use crate::grill::port::PortAllocator;
use crate::grill::state::ContainerState;
use crate::grill::{Grill, InstanceId};

use super::BunError;
use super::health::{
    HealthCheckConfig, HealthChecker, HealthCounters, HealthStatus, evaluate_result, restart_due,
    startup_expired,
};
use super::restart::RestartPolicy;

/// Tracks the runtime state of a single workload instance.
#[derive(Debug)]
pub struct WorkloadInstance {
    /// Unique identifier for this instance.
    pub id: InstanceId,
    /// Name of the app this instance belongs to.
    pub app_name: String,
    /// Namespace of the app.
    pub namespace: String,
    /// Current lifecycle state.
    pub state: ContainerState,
    /// Health check counters for this instance.
    pub health_counters: HealthCounters,
    /// Number of times this instance has been restarted, over its life:
    /// what `relish apps` shows as RESTARTS.
    pub restart_count: u32,
    /// How far up its backoff the instance is: like `restart_count`, but
    /// back to 0 once a run lasts [`RESTART_FORGIVEN_AFTER`] (#2373).
    ///
    /// [`RESTART_FORGIVEN_AFTER`]: crate::bun::restart::RESTART_FORGIVEN_AFTER
    pub backoff_step: u32,
    /// When the last restart occurred.
    pub last_restart: Option<Instant>,
    /// Host port allocated for this instance, if any.
    pub host_port: Option<u16>,
    /// Container IP address (set when per-container networking is active).
    /// Used for health checks and service discovery. `None` for ProcessGrill
    /// or when the container shares the host network.
    pub container_ip: Option<Ipv4Addr>,
    /// When this instance was created.
    pub created_at: Instant,
    /// Restart policy governing this instance.
    pub restart_policy: RestartPolicy,
    /// Health check config, if any. Stored here to avoid borrow conflicts
    /// when the supervisor needs both the instance and the health checker.
    pub health_config: Option<HealthCheckConfig>,
    /// A failed execution needs cleanup or retry, rather than an explicit stop.
    pub retry_pending: bool,
    /// OCI image reference, e.g. "docker.io/library/nginx:latest".
    pub image: String,
    /// Stored OCI spec for restart re-drive. Set during initial startup.
    pub oci_spec: Option<OciSpec>,
    /// The app spec this instance was launched from (#2619). A restart
    /// keeps it, as it keeps `oci_spec`, so the instance and its adoption
    /// record go on naming the version it runs after a newer spec is
    /// recorded for its app. `None` only for an instance adopted from a
    /// record that names no spec.
    pub launch_spec: Option<AppSpec>,
    /// Workload identity (SPIFFE cert + OIDC JWT), if issued.
    /// `None` until the first CSR is signed by the council.
    pub identity: Option<crate::sesame::types::WorkloadIdentity>,
    /// Path to the host directory where identity files are written.
    /// Bind-mounted into the container at `/run/reliaburger/identity/`.
    pub identity_mount: Option<std::path::PathBuf>,
    /// Why the runtime refused to launch this instance (#881), shown by
    /// `relish apps` and `relish wtf`. Set only on a `Failed` instance.
    pub launch_failure: Option<String>,
    /// Why it's waiting to restart, set when it stops and cleared when the
    /// restart records its decision.
    pub restart_cause: Option<crate::bun::restart::RestartCause>,
    /// How its process ended, when that's why it isn't ready: set when an
    /// exit is seen and kept while the instance starts again, so its status
    /// says why it's restarting (#3444). Cleared by a restart for any other
    /// reason.
    pub last_exit: Option<crate::bun::restart::ProcessExit>,
    /// The instance has been ready (`Running`) at least once. A restart
    /// keeps it. A deploy replaces replicas that never were in place,
    /// instead of rolling over them: they have nothing to keep serving
    /// (#2951). An adopted instance with a health check earns it again
    /// with a probe after the restart; one without counts as ready.
    pub became_ready: bool,
    /// How its rollout's wait for it is going, while it's a replacement the
    /// deploy worker still probes (#3375). `None` for every other instance.
    pub rollout_check: Option<crate::bun::health::RolloutCheck>,
}

impl WorkloadInstance {
    /// How its process ended, while that's why it isn't ready: it waits to
    /// restart, or it's starting again. `None` for one that has been ready
    /// since, and for one an operator stopped.
    pub fn exit_to_report(&self) -> Option<crate::bun::restart::ProcessExit> {
        let restarting = match self.state {
            ContainerState::Stopped => self.retry_pending,
            ContainerState::Pending
            | ContainerState::Preparing
            | ContainerState::Initialising
            | ContainerState::Starting
            | ContainerState::HealthWait => true,
            _ => false,
        };
        self.last_exit.filter(|_| restarting)
    }

    /// Whether the runtime may be creating this instance right now: pulling
    /// its image, building its network. It has no process yet, and asking
    /// the runtime about it waits until the create finishes, which for a
    /// first image pull takes tens of seconds.
    pub fn is_being_created(&self) -> bool {
        matches!(
            self.state,
            ContainerState::Pending | ContainerState::Preparing
        )
    }
}

/// What the runtime on this node can actually enforce.
///
/// The supervisor refuses a workload up front when the node can't honour
/// what it asks for, rather than starting it under weaker isolation than
/// requested (the D15/M22 "silent lie" the review flagged).
#[derive(Debug, Clone, Copy, Default)]
pub struct PlatformCapabilities {
    /// GPUs the detector found on this node. A workload requesting a GPU on
    /// a zero-GPU node is refused.
    pub gpu_count: u32,
    /// Whether `[resources] gpu_enabled` is set. When false, any
    /// GPU-requesting workload is refused regardless of detected hardware.
    pub gpu_enabled: bool,
    /// Whether this node runs rootless (non-root uid). Rootless runc can't
    /// set cgroup resource limits without a systemd user scope we don't
    /// wire, so a limit-requiring workload is refused rather than run
    /// silently unlimited.
    pub rootless: bool,
    /// Live hooks and runtime behaviour needed for pre-start, dual-stack
    /// egress enforcement.
    pub egress: crate::sesame::egress::EgressEnforcementCapability,
    /// Live `.internal` resolver readiness for this runtime's workload path.
    pub dns: crate::onion::dns::DnsCapability,
}

/// Manages all workload instances on this node.
///
/// Generic over `G: Grill` so tests can inject a mock runtime without
/// mocking frameworks. The compiler monomorphises this struct for each
/// concrete `G`, so there's no virtual dispatch cost.
pub struct WorkloadSupervisor<G: Grill> {
    pub(crate) grill: G,
    pub(crate) port_allocator: PortAllocator,
    pub(crate) instances: HashMap<InstanceId, WorkloadInstance>,
    health_checker: HealthChecker,
    /// Secondary index: (app_name, namespace) → instance IDs.
    /// Enables O(1) lookup by app without scanning all instances.
    pub(crate) app_instances: HashMap<(String, String), Vec<InstanceId>>,
    /// Process workload manager — validates exec binaries against the
    /// allowlist and manages script temp file lifecycle.
    process_manager: crate::grill::process_workload::ProcessManager,
    /// Which host paths a volume or config-file `source` may mount
    /// (`[storage] allowed_host_paths`); refuses every one by default.
    host_paths: super::host_paths::HostPathPolicy,
    /// Which runtime knobs an app may use here (`[runtime]` in `node.toml`,
    /// #1122); allows none by default.
    runtime_knobs: crate::grill::knobs::RuntimeAllowlist,
    /// What this node can actually enforce (GPU, rootless limits).
    capabilities: PlatformCapabilities,
    budget: std::sync::Arc<super::execution_budget::ExecutionBudget>,
    resource_leases: HashMap<InstanceId, super::execution_budget::ResourceLease>,
    /// The cgroup hierarchy's app groups, shared with the job runner and the
    /// executor pools so a namespace cgroup is removed only once none of
    /// them launches into it (#2324).
    workload_groups: std::sync::Arc<crate::grill::workload_groups::WorkloadGroups>,
    /// This node's claim on each app's cgroup group, keyed like
    /// `app_instances`. Taken before an instance's cgroup is made, dropped
    /// when the app's last instance retires.
    cgroup_holds: HashMap<(String, String), crate::grill::workload_groups::WorkloadGroupHold>,
}

impl<G: Grill> WorkloadSupervisor<G> {
    /// Create a new supervisor with the given runtime and port allocator.
    ///
    /// Uses the default (deny-by-default) process-workloads policy and no
    /// special platform capabilities. The binary calls
    /// [`with_process_config`](Self::with_process_config) to feed the parsed
    /// `[process_workloads]` config and [`set_capabilities`](Self::set_capabilities)
    /// to record detected GPUs and rootless mode.
    pub fn new(grill: G, port_allocator: PortAllocator) -> Self {
        Self::with_process_config(
            grill,
            port_allocator,
            crate::config::process_workloads::ProcessWorkloadsConfig::default(),
        )
    }

    /// Create a supervisor with a custom process workloads config.
    pub fn with_process_config(
        grill: G,
        port_allocator: PortAllocator,
        process_config: crate::config::process_workloads::ProcessWorkloadsConfig,
    ) -> Self {
        Self {
            grill,
            port_allocator,
            instances: HashMap::new(),
            health_checker: HealthChecker::new(),
            app_instances: HashMap::new(),
            process_manager: crate::grill::process_workload::ProcessManager::new(process_config),
            host_paths: super::host_paths::HostPathPolicy::default(),
            runtime_knobs: Default::default(),
            capabilities: PlatformCapabilities::default(),
            budget: super::execution_budget::ExecutionBudget::new(crate::meat::Resources::new(
                u64::MAX,
                u64::MAX,
                u32::MAX,
            )),
            resource_leases: HashMap::new(),
            workload_groups: crate::grill::workload_groups::WorkloadGroups::shared(),
            cgroup_holds: HashMap::new(),
        }
    }

    /// Point the app cgroup groups at a stand-in hierarchy.
    #[cfg(test)]
    pub(crate) fn set_workload_groups(
        &mut self,
        groups: std::sync::Arc<crate::grill::workload_groups::WorkloadGroups>,
    ) {
        self.workload_groups = groups;
    }

    /// Whether this runtime puts workloads in cgroups under the Reliaburger
    /// hierarchy, the ones [`Self::hold_workload_cgroup`] guards.
    fn places_workload_cgroups(&self) -> bool {
        self.grill.honours_cgroup_path() || self.grill.places_host_processes()
    }

    /// Keep `app_name`'s cgroup group, and its namespace's, while an
    /// instance of it is launched and runs. Call before the instance's
    /// cgroup is made; the app's last [`Self::retire_instance`] releases it.
    pub(crate) fn hold_workload_cgroup(&mut self, app_name: &str, namespace: &str) {
        if !self.places_workload_cgroups() {
            return;
        }
        let key = (app_name.to_string(), namespace.to_string());
        if !self.cgroup_holds.contains_key(&key) {
            let hold = self.workload_groups.hold(namespace, app_name);
            self.cgroup_holds.insert(key, hold);
        }
    }

    /// The budget shared with node-local delegated task execution.
    pub fn execution_budget(&self) -> std::sync::Arc<super::execution_budget::ExecutionBudget> {
        self.budget.clone()
    }

    /// Reserve a rolling or blue-green replacement's request.
    ///
    /// A refusal job work could make room for claims that room, as a fresh
    /// placement's does (#1967, #2699): the refusal is `Yielding`, and the
    /// deploy worker asks again while job work gives the room back. The
    /// claim names this one replacement's request, all the rollout needs
    /// here at a time. A refusal job work leaving couldn't fix is `Full`
    /// and claims nothing.
    pub(crate) fn reserve_execution(
        &mut self,
        id: InstanceId,
        app: &crate::meat::AppId,
        resources: crate::meat::Resources,
    ) -> Result<(), BunError> {
        if self.resource_leases.contains_key(&id) {
            return Ok(());
        }
        let Some(lease) = self.budget.try_acquire_app(app, resources) else {
            let available = self.budget.available();
            return Err(BunError::Capacity {
                requested: resources,
                available,
                kind: self.budget.claim_for_app(app, resources),
            });
        };
        self.resource_leases.insert(id, lease);
        Ok(())
    }

    /// Recover already owned work before considering any fresh admission.
    pub(crate) fn reserve_adopted_execution(
        &mut self,
        id: InstanceId,
        resources: crate::meat::Resources,
    ) {
        self.resource_leases
            .entry(id)
            .or_insert_with(|| self.budget.adopt(resources));
    }

    /// Record what this node can enforce (detected GPUs, rootless mode).
    ///
    /// The binary calls this at startup after GPU detection so the
    /// supervisor can refuse workloads the node can't honour.
    pub fn set_capabilities(&mut self, capabilities: PlatformCapabilities) {
        self.capabilities = capabilities;
    }

    /// GPUs this node offers: the detected cards when `[resources]
    /// gpu_enabled` is set, none otherwise.
    pub fn schedulable_gpus(&self) -> u32 {
        if self.capabilities.gpu_enabled {
            self.capabilities.gpu_count
        } else {
            0
        }
    }

    /// Refresh the live egress enforcement capability without disturbing
    /// the independently detected GPU and rootless values.
    pub fn set_egress_capability(
        &mut self,
        capability: crate::sesame::egress::EgressEnforcementCapability,
    ) {
        self.capabilities.egress = capability;
    }

    /// Return the DNS capability bound to this runtime.
    pub fn dns_capability(&self) -> crate::onion::dns::DnsCapability {
        self.capabilities.dns
    }

    /// The host process workloads this node runs, as `admit_app` judges
    /// them: the runtime must run host processes, mount isolation must be
    /// off (#714), and only the allowlisted binaries run. The leader
    /// places `exec` and `script` apps on this (#702).
    pub fn process_capability(&self) -> crate::meat::cluster_state::ProcessWorkloadCapability {
        let config = self.process_manager.config();
        crate::meat::cluster_state::ProcessWorkloadCapability {
            enabled: self
                .grill
                .supports_runtime(crate::grill::records::RuntimeKind::Process)
                && !config.mount_isolation,
            allowed_binaries: config.allowed_binaries.clone(),
        }
    }

    /// Whether this node's runtime runs containers, which an image app
    /// needs (#914). The leader places image apps only where it does.
    pub fn runs_containers(&self) -> bool {
        self.grill.runs_containers()
    }

    /// Whether this node's runtime can run an app's sidecars in its
    /// instance's network namespace (#1120). The leader places apps with
    /// sidecars only where it can.
    pub fn shares_network(&self) -> bool {
        self.grill.shares_network_namespaces()
    }

    /// Whether this node's runtime can run an app with a standby (#3284):
    /// its workload owner enforces the writer lease and the app dies with
    /// the owner. The leader places such apps only where it can.
    pub fn enforces_writer_lease(&self) -> bool {
        self.grill.enforces_writer_lease()
    }

    /// Refuse an app with a standby (`protected`) on a runtime that can't
    /// stop it when its workload owner dies, before anything is allocated
    /// for it (#3284). The leader's placement keeps such an app away; this
    /// is the standalone node's and a stale view's guard.
    fn admit_writer_lease(&self, app_name: &str, protected: bool) -> Result<(), BunError> {
        if !protected || self.enforces_writer_lease() {
            return Ok(());
        }
        let runtime = format!("{:?}", self.grill.runtime_kind()).to_lowercase();
        Err(BunError::DeployFailed {
            app_name: app_name.to_string(),
            reason: format!(
                "an app with a standby runs under a writer lease, and this node's runtime \
                 ({runtime}) can't stop it if its workload owner dies (rootless runc has no \
                 cgroup to kill); run it on rootful runc"
            ),
        })
    }

    /// Refuse an app with sidecars on a runtime that can't share a network
    /// namespace, before anything is allocated for it, with the reason the
    /// operator needs: the leader's placement normally keeps such an app
    /// away, so this is the standalone node's and a stale view's guard.
    fn admit_sidecars(&self, app_name: &str, spec: &AppSpec) -> Result<(), BunError> {
        if spec.sidecar.is_empty() || self.shares_network() {
            return Ok(());
        }
        let runtime = format!("{:?}", self.grill.runtime_kind()).to_lowercase();
        Err(BunError::DeployFailed {
            app_name: app_name.to_string(),
            reason: format!(
                "sidecars join their app's network namespace, and this node's runtime \
                 ({runtime}) can't share one; run it on rootful runc"
            ),
        })
    }

    /// Replace the process-workloads policy (host-exec/script allowlist,
    /// mount isolation, script dir). The binary feeds the parsed
    /// `[process_workloads]` config here so the deny-by-default allowlist
    /// comes from `node.toml`, not the constructor default.
    pub fn set_process_config(
        &mut self,
        config: crate::config::process_workloads::ProcessWorkloadsConfig,
    ) {
        self.process_manager = crate::grill::process_workload::ProcessManager::new(config);
    }

    /// Replace the host-path policy. The binary feeds the one built from
    /// `node.toml` here; without it every host-path `source` is refused.
    pub fn set_host_path_policy(&mut self, policy: super::host_paths::HostPathPolicy) {
        self.host_paths = policy;
    }

    /// Replace the runtime knob allowlist. The binary feeds the one from
    /// `node.toml`'s `[runtime]` section here; without it every knob is
    /// refused.
    pub fn set_runtime_allowlist(&mut self, allowlist: crate::grill::knobs::RuntimeAllowlist) {
        self.runtime_knobs = allowlist;
    }

    /// The runtime knobs this node advertises to the scheduler: its
    /// allowlist when its runtime applies knobs, nothing otherwise.
    pub fn runtime_knob_capability(&self) -> crate::grill::knobs::RuntimeAllowlist {
        if self.grill.applies_runtime_knobs() {
            self.runtime_knobs.clone()
        } else {
            Default::default()
        }
    }

    /// The node gate for runtime knobs (#1122): refuse an app whose
    /// `[app.x.runtime]` asks for a knob this node's runtime can't apply,
    /// or one its `[runtime]` allowlist doesn't list. The token gate
    /// (`host-exec`) was checked at apply.
    pub(crate) fn admit_runtime_knobs(
        &self,
        app_name: &str,
        spec: &AppSpec,
    ) -> Result<(), BunError> {
        self.check_runtime_knobs(spec.runtime.as_ref())
            .map_err(|refusal| BunError::DeployFailed {
                app_name: app_name.to_string(),
                reason: refusal.to_string(),
            })
    }

    /// The node gate for a set of runtime knobs, as this node judges it
    /// now. A restart asks again with the knobs its stored OCI spec
    /// carries, because `node.toml` may have dropped one since the deploy
    /// (#1316).
    pub(crate) fn check_runtime_knobs(
        &self,
        knobs: Option<&crate::grill::knobs::RuntimeKnobs>,
    ) -> Result<(), crate::grill::knobs::KnobRefusal> {
        let Some(knobs) = knobs.filter(|knobs| !knobs.is_empty()) else {
            return Ok(());
        };
        if !self.grill.applies_runtime_knobs() {
            let runtime = match self.grill.runtime_kind_for_host(false) {
                crate::grill::records::RuntimeKind::Process => "the process runtime",
                crate::grill::records::RuntimeKind::Apple => "Apple Container",
                crate::grill::records::RuntimeKind::Runc => "rootless runc",
            };
            return Err(crate::grill::knobs::KnobRefusal::Unsupported {
                knobs: knobs.uses().collect(),
                runtime,
            });
        }
        self.runtime_knobs.check(knobs)
    }

    /// The node's host-path policy, for a check that runs off the agent
    /// loop: a restart approves its app's sources again (#1316).
    pub(crate) fn host_path_policy(&self) -> super::host_paths::HostPathPolicy {
        self.host_paths.clone()
    }

    /// Full admission check for an app: host-exec/script allowlist (for the
    /// app and its host init containers), host-path allowlist, runtime knobs, GPU
    /// availability, rootless resource limits and egress enforcement.
    /// Returns the first refusal.
    fn admit_app(&self, app_name: &str, spec: &AppSpec) -> Result<(), BunError> {
        self.admit_process_workload(app_name, spec.exec.as_deref(), spec.script.as_deref())?;
        self.admit_host_inits(app_name, spec)?;
        self.admit_sidecars(app_name, spec)?;
        self.admit_writer_lease(
            app_name,
            crate::moves::writer_lease::standby_protected(spec),
        )?;
        self.admit_runtime_knobs(app_name, spec)?;
        self.admit_gpu(app_name, spec.gpu.unwrap_or(0))?;
        self.admit_rootless_limits(
            app_name,
            spec.memory.is_some() || spec.cpu.is_some() || spec.pids.is_some(),
            spec.exec.is_some() || spec.script.is_some(),
        )?;
        self.admit_egress(
            app_name,
            spec.egress.as_ref(),
            spec.exec.is_some() || spec.script.is_some(),
        )?;
        self.admit_allow_from(app_name, spec.firewall.as_ref())?;
        self.admit_dns(app_name)?;
        Ok(())
    }

    /// Check every host-path `source` of `spec` again, just before its
    /// container is built, and return the spec to build it from: one whose
    /// sources are the resolved paths the check approved (#797). Every path
    /// that builds an OCI spec for an app (a fresh instance, a rolling or
    /// blue-green replacement) goes through this, so what runc mounts is what
    /// the policy checked, not whatever a symlink points at by then.
    ///
    /// It resolves symlinks, so it runs on a blocking thread
    /// ([`HostPathPolicy::approve_app_off_runtime`]).
    ///
    /// [`HostPathPolicy::approve_app_off_runtime`]: super::host_paths::HostPathPolicy::approve_app_off_runtime
    pub(crate) async fn approve_host_paths<'a>(
        &self,
        app_name: &str,
        spec: &'a AppSpec,
    ) -> Result<std::borrow::Cow<'a, AppSpec>, BunError> {
        self.host_paths
            .approve_app_off_runtime(spec)
            .await
            .map_err(|refusal| BunError::DeployFailed {
                app_name: app_name.to_string(),
                reason: format!("host path refused: {refusal}"),
            })
    }

    /// Refuse `allow_from` on a node that can't enforce namespace isolation.
    /// Without the eBPF hooks every namespace already reaches every other,
    /// so a grant would describe a boundary that isn't there; refusing it
    /// is the same fail-closed rule an egress allowlist follows.
    fn admit_allow_from(
        &self,
        name: &str,
        firewall: Option<&crate::config::app::FirewallSpec>,
    ) -> Result<(), BunError> {
        if firewall.is_none_or(|firewall| firewall.allow_from.is_empty())
            || self.capabilities.egress.can_enforce_isolation()
        {
            return Ok(());
        }
        Err(BunError::DeployFailed {
            app_name: name.to_string(),
            reason: "allow_from requires namespace isolation, which needs the eBPF connect and sendmsg hooks and a runtime that binds the namespace before start (rootful Linux runc with [ebpf] enabled)"
                .to_string(),
        })
    }

    /// A DNS-enabled node may not create workloads until the resolver is both
    /// bound and reachable through the selected runtime. Bun normally proves
    /// this before constructing the supervisor; this check is the admission
    /// backstop for live tests and future runtime reconfiguration.
    fn admit_dns(&self, app_name: &str) -> Result<(), BunError> {
        let dns = self.capabilities.dns;
        if !dns.enabled || dns.can_resolve_internal() {
            return Ok(());
        }
        Err(BunError::DeployFailed {
            app_name: app_name.to_string(),
            reason:
                "internal DNS requires a ready responder and a workload-reachable resolver address"
                    .to_string(),
        })
    }

    /// Refuse an allowlist unless the node can install it before start on
    /// both address families. A warning is not a security boundary.
    fn admit_egress(
        &self,
        app_name: &str,
        policy: Option<&crate::config::app::EgressSpec>,
        host: bool,
    ) -> Result<(), BunError> {
        let Some(policy) = policy else {
            return Ok(());
        };
        if !policy.allow_franchise.is_empty() {
            return Err(BunError::DeployFailed {
                app_name: app_name.to_string(),
                reason: "cross-cluster egress is not implemented; refusing allow_franchise rather than running it unenforced"
                    .to_string(),
            });
        }
        if policy.allow.is_empty() || (!host && self.capabilities.egress.can_enforce_allowlist()) {
            return Ok(());
        }
        Err(BunError::DeployFailed {
            app_name: app_name.to_string(),
            reason: "egress allowlist requires live connect4/connect6/sendmsg4/sendmsg6 hooks and a runtime that supports pre-start cgroup programming"
                .to_string(),
        })
    }

    /// Refuse an un-allowlisted host binary or script (D17/H8). Also refuses a
    /// host workload that requests mount isolation, which is documented and on
    /// by default but not yet implemented — see [`admit_process_workload`]'s
    /// mount-isolation guard.
    fn admit_process_workload(
        &self,
        app_name: &str,
        exec: Option<&std::path::Path>,
        script: Option<&str>,
    ) -> Result<(), BunError> {
        let reject =
            |e: crate::grill::process_workload::ProcessWorkloadError| BunError::DeployFailed {
                app_name: app_name.to_string(),
                reason: format!("process workload rejected: {e}"),
            };

        if let Some(exec_path) = exec {
            self.process_manager
                .prepare_exec(exec_path)
                .map_err(reject)?;
        }
        if script.is_some() && !self.process_manager.is_script_allowed() {
            return Err(reject(
                crate::grill::process_workload::ProcessWorkloadError::BinaryNotAllowed {
                    path: std::path::PathBuf::from(
                        crate::grill::process_workload::SCRIPT_INTERPRETER,
                    ),
                },
            ));
        }
        // Mount-namespace isolation for host `exec`/`script` workloads is
        // documented and on by default (on Linux), but it is NOT implemented:
        // the process is spawned with no namespace of its own. Refuse a host
        // workload that requests isolation rather than run it unprotected while
        // signalling that it's contained — such a process reads every other
        // workload's volumes and the node's identity/secret material as root.
        // An operator who accepts an unisolated host process must say so
        // explicitly with `mount_isolation = false`.
        let is_host_workload = exec.is_some() || script.is_some();
        if is_host_workload && self.process_manager.config().mount_isolation {
            return Err(BunError::DeployFailed {
                app_name: app_name.to_string(),
                reason: "process workload requests mount isolation \
                         ([process_workloads] mount_isolation, on by default on Linux) but \
                         mount-namespace isolation is not yet implemented; set \
                         mount_isolation = false to run it unisolated on the host, or run it \
                         as a container instead"
                    .to_string(),
            });
        }
        Ok(())
    }

    /// Refuse a host app whose image-less init container, pre-stop command
    /// or exec health check runs a binary the allowlist doesn't name. All
    /// run on the host, like their app (#935, #1121, #634), so the same
    /// deny-by-default rule applies.
    fn admit_host_inits(&self, app_name: &str, spec: &AppSpec) -> Result<(), BunError> {
        for binary in crate::meat::filter::host_init_binaries(spec) {
            self.process_manager
                .prepare_exec(binary)
                .map_err(|e| BunError::DeployFailed {
                    app_name: app_name.to_string(),
                    reason: format!("init container rejected: {e}"),
                })?;
        }
        // A host app's pre-stop command runs on the host too (#1121).
        if let Some(binary) = crate::meat::filter::host_pre_stop_binary(spec) {
            self.process_manager
                .prepare_exec(binary)
                .map_err(|e| BunError::DeployFailed {
                    app_name: app_name.to_string(),
                    reason: format!("pre_stop rejected: {e}"),
                })?;
        }
        // So does its exec health check: the probe has the same exposure
        // as the workload it checks (#634, decision 8).
        if let Some(binary) = crate::meat::filter::host_health_binary(spec) {
            self.process_manager
                .prepare_exec(binary)
                .map_err(|e| BunError::DeployFailed {
                    app_name: app_name.to_string(),
                    reason: format!("exec health check rejected: {e}"),
                })?;
        }
        Ok(())
    }

    /// Refuse every GPU-requesting workload (D41). Nothing passes a device
    /// into the container yet and nothing counts which card a workload holds,
    /// so admitting one would start it without its GPU. `relish apply`
    /// refuses the request first; this is the node's second line, whatever
    /// its `gpu_enabled` setting or detected cards say.
    fn admit_gpu(&self, app_name: &str, requested: u32) -> Result<(), BunError> {
        if requested == 0 {
            return Ok(());
        }
        // GPU support is #359.
        Err(BunError::DeployFailed {
            app_name: app_name.to_string(),
            reason: format!(
                "workload requests {requested} gpu(s), but GPU workloads aren't supported yet"
            ),
        })
    }

    /// Refuse a limit-requiring workload the node can't enforce (M22).
    ///
    /// Two cases silently drop a declared cpu/memory limit rather than enforce
    /// it, so both fail loudly instead:
    /// - a rootless node (rootless runc can't set cgroup limits without a
    ///   systemd user scope we don't wire); and
    /// - a ProcessGrill node (the process runtime never reads
    ///   `spec.linux.resources` at all — a rootful node without runc falls back
    ///   to it and would otherwise accept and ignore the limit).
    fn admit_rootless_limits(
        &self,
        app_name: &str,
        has_limits: bool,
        host: bool,
    ) -> Result<(), BunError> {
        if !has_limits {
            return Ok(());
        }
        if self.capabilities.rootless {
            return Err(BunError::DeployFailed {
                app_name: app_name.to_string(),
                reason: "workload declares cpu/memory limits but this node is rootless and \
                         cannot enforce cgroup limits; run bun as root or drop the limits"
                    .to_string(),
            });
        }
        if self.grill.runtime_kind_for_host(host) == crate::grill::records::RuntimeKind::Process {
            return Err(BunError::DeployFailed {
                app_name: app_name.to_string(),
                reason: "workload declares cpu/memory limits but this node runs the process \
                         runtime (ProcessGrill), which cannot enforce cgroup limits; install a \
                         container runtime (runc) or drop the limits"
                    .to_string(),
            });
        }
        Ok(())
    }

    /// Register an instance's health check with the health checker.
    ///
    /// `deploy_app` does this for fresh deploys; the agent's rolling-redeploy
    /// path (which creates instances directly) calls this so replacement
    /// instances are actually probed.
    pub fn register_health(&mut self, id: InstanceId, config: HealthCheckConfig, now: Instant) {
        self.health_checker.register(id, config, now);
    }

    /// Keep textual IDs from replacing a different structured workload owner.
    fn admit_instance_identity(
        &self,
        id: &InstanceId,
        name: &str,
        namespace: &str,
    ) -> Result<(), BunError> {
        if let Some(owner) = self.instances.get(id)
            && (owner.app_name != name || owner.namespace != namespace)
        {
            return Err(BunError::DeployFailed {
                app_name: name.into(),
                reason: format!(
                    "instance {id} is still owned by {}/{}; choose a different workload name or retire the existing owner",
                    owner.namespace, owner.app_name,
                ),
            });
        }
        Ok(())
    }

    /// Deploy an app, creating workload instances in Pending state.
    ///
    /// Creates one instance per replica, named after the ordinal the
    /// leader assigned it ([`AppSpec::replica_ordinals`]). A standalone
    /// node numbers them from 0, and runs one replica of a daemon set.
    pub async fn deploy_app(
        &mut self,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        now: Instant,
    ) -> Result<Vec<InstanceId>, BunError> {
        let indices = spec.replica_ordinals();
        let instance_ids = self
            .create_app_instances(app_name, namespace, spec, &indices, now)
            .await?;
        self.app_instances.insert(
            (app_name.to_string(), namespace.to_string()),
            instance_ids.clone(),
        );
        Ok(instance_ids)
    }

    /// The ordinals [`WorkloadSupervisor::add_app_replicas`] gives `count` replicas
    /// added to an app: the assigned ordinals no owned instance uses, or on
    /// a standalone node the lowest unused ones.
    pub fn ordinals_to_add(
        &self,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        count: u32,
    ) -> Vec<u32> {
        // An ordinal is in use whatever generation its instance is in: after
        // a rolling deploy the replicas are `{app}-g{gen}-{ordinal}`.
        let used: std::collections::HashSet<u32> = self
            .instances
            .values()
            .filter(|instance| instance.app_name == app_name && instance.namespace == namespace)
            .filter_map(|instance| crate::grill::InstanceIdentity::parse(&instance.id.0))
            .map(|identity| identity.ordinal)
            .collect();
        // Without an assignment, `count` of the first `used + count`
        // ordinals are always free.
        let candidates: Vec<u32> = match &spec.ordinals {
            Some(ordinals) => ordinals.clone(),
            None => (0..used.len() as u32 + count).collect(),
        };
        candidates
            .into_iter()
            .filter(|index| !used.contains(index))
            .take(count as usize)
            .collect()
    }

    /// Add `count` Pending replicas to an app that already runs, beside its
    /// existing ones, for a deploy that only raises the replica count. They
    /// take the assigned ordinals no owned instance uses, or on a standalone
    /// node the lowest unused ones.
    pub async fn add_app_replicas(
        &mut self,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        count: u32,
        now: Instant,
    ) -> Result<Vec<InstanceId>, BunError> {
        let indices = self.ordinals_to_add(app_name, namespace, spec, count);
        let added = self
            .create_app_instances(app_name, namespace, spec, &indices, now)
            .await?;
        self.app_instances
            .entry((app_name.to_string(), namespace.to_string()))
            .or_default()
            .extend(added.iter().cloned());
        Ok(added)
    }

    /// Admit an app and create one Pending instance per ordinal in
    /// `indices`, all or none. The caller records them in `app_instances`.
    async fn create_app_instances(
        &mut self,
        app_name: &str,
        namespace: &str,
        spec: &AppSpec,
        indices: &[u32],
        now: Instant,
    ) -> Result<Vec<InstanceId>, BunError> {
        // Refuse anything this node can't honour before we allocate a thing:
        // an un-allowlisted host binary/script, a GPU we don't have, or a
        // resource limit rootless can't enforce.
        self.admit_app(app_name, spec)?;
        // A volume or config-file `source` this node's
        // `[storage] allowed_host_paths` doesn't cover, or one that overlaps
        // the node's own storage and security directories, refuses the app.
        self.approve_host_paths(app_name, spec).await?;

        // Preflight the whole fleet before reserving a port for any replica.
        for index in indices {
            let id = crate::grill::InstanceIdentity::new(namespace, app_name, *index).instance_id();
            self.admit_instance_identity(&id, app_name, namespace)?;
        }

        // Build every replica into locals FIRST, committing nothing to
        // `self` until they all succeed (M24). If a later replica's port
        // allocation fails, the `?` used to bail after earlier replicas were
        // already inserted into `self.instances` and their ports allocated —
        // but `app_instances` was only written after the loop, so `remove_app`
        // couldn't find them and their ports leaked until agent restart.
        // The app's own requests and its sidecars' (#1120).
        let request = crate::meat::admission::app_requests(spec);
        let app = crate::meat::AppId::new(app_name, namespace);
        let mut leases = HashMap::new();
        for index in indices {
            let id = crate::grill::InstanceIdentity::new(namespace, app_name, *index).instance_id();
            let Some(lease) = self.budget.try_acquire_app(&app, request) else {
                // Every replica is admitted at once, so a refusal claims room
                // for all of them (#1967). Leases taken so far drop with
                // `leases`.
                let share = indices
                    .iter()
                    .fold(crate::meat::Resources::default(), |share, _| {
                        share.saturating_add(&request)
                    });
                drop(leases);
                return Err(BunError::Capacity {
                    requested: request,
                    available: self.budget.available(),
                    kind: self.budget.claim_for_app(&app, share),
                });
            };
            leases.insert(id, lease);
        }
        let mut prepared: Vec<WorkloadInstance> = Vec::with_capacity(indices.len());
        let mut allocated_ports: Vec<u16> = Vec::new();
        for &i in indices {
            let instance_id =
                crate::grill::InstanceIdentity::new(namespace, app_name, i).instance_id();

            // Allocate a host port if the app declares one. On failure, release
            // every port already allocated in this pass before returning, so a
            // partial deploy leaks nothing.
            let host_port = match self.claim_host_port(spec, &app).await {
                Ok(port) => {
                    allocated_ports.extend(port);
                    port
                }
                Err(e) => {
                    for port in &allocated_ports {
                        let _ = self.port_allocator.release(*port).await;
                    }
                    return Err(e.into());
                }
            };

            // `health.port` is enough; only a health check with no port at
            // all (which validation refuses) can't be probed.
            let health_config = HealthCheckConfig::for_app(spec);
            if spec.health.is_some() && health_config.is_none() {
                for port in &allocated_ports {
                    let _ = self.port_allocator.release(*port).await;
                }
                return Err(BunError::NoPortForHealthCheck {
                    app_name: app_name.to_string(),
                });
            }

            prepared.push(WorkloadInstance {
                id: instance_id,
                app_name: app_name.to_string(),
                namespace: namespace.to_string(),
                state: ContainerState::Pending,
                health_counters: HealthCounters::new(),
                restart_count: 0,
                backoff_step: 0,
                last_restart: None,
                host_port,
                container_ip: None,
                created_at: now,
                restart_policy: RestartPolicy::default(),
                health_config,
                retry_pending: false,
                image: spec.image.clone().unwrap_or_default(),
                oci_spec: None,
                launch_spec: Some(spec.clone()),
                identity: None,
                identity_mount: None,
                launch_failure: None,
                restart_cause: None,
                last_exit: None,
                became_ready: false,
                rollout_check: None,
            });
        }

        // Every replica prepared successfully: commit them together, so the
        // instances, the app index and the health registrations are always
        // consistent — there is no half-applied state to leak.
        let mut instance_ids = Vec::with_capacity(prepared.len());
        for instance in prepared {
            let instance_id = instance.id.clone();
            if let Some(config) = &instance.health_config {
                self.health_checker
                    .register(instance_id.clone(), config.clone(), now);
            }
            self.instances.insert(instance_id.clone(), instance);
            instance_ids.push(instance_id);
        }

        self.resource_leases.extend(leases);
        Ok(instance_ids)
    }

    /// Claim the port a new instance of `spec` is published on, or `None`
    /// for an app without a `port`.
    ///
    /// An image app gets a fresh port from the allocator, which the runtime
    /// maps onto the container's `port`. A host app (`exec` or `script`)
    /// runs on the node itself and listens on its own `port`, and nothing
    /// maps another port onto it, so that port is the one it's published on
    /// (#2601). Sharing it keeps the allocator from handing it to an image
    /// app, and refuses it to another host app or to a port Bun serves on.
    /// Every instance of one host app on this node claims the same port.
    /// Placement puts at most one instance of a host app on a node, and no
    /// other host app on its port (#2611), but the claims are still counted,
    /// so releasing one never frees a port another instance holds.
    pub(crate) async fn claim_host_port(
        &self,
        spec: &AppSpec,
        app: &crate::meat::AppId,
    ) -> Result<Option<u16>, crate::grill::port::PortError> {
        let Some(port) = spec.port else {
            return Ok(None);
        };
        if spec.runs_on_host() {
            self.port_allocator.share(port, app).await?;
            return Ok(Some(port));
        }
        self.port_allocator.allocate().await.map(Some)
    }

    /// Hold the port a surviving instance was published on, when Bun
    /// restarts and finds it still running. A host app's instance names its
    /// app in `host_app`, and shares the port with the app's other instances
    /// as [`Self::claim_host_port`] does; a container's port is its own.
    pub(crate) async fn hold_surviving_port(
        &self,
        port: u16,
        host_app: Option<&crate::meat::AppId>,
    ) -> Result<(), crate::grill::port::PortError> {
        match host_app {
            Some(app) => self.port_allocator.share(port, app).await,
            None => self.port_allocator.reserve(port).await,
        }
    }

    /// Cancel retries and move nonterminal instances towards observed shutdown.
    pub async fn stop_app(&mut self, app_name: &str, namespace: &str) -> Result<(), BunError> {
        let key = (app_name.to_string(), namespace.to_string());
        let ids = self
            .app_instances
            .get(&key)
            .ok_or_else(|| BunError::AppNotFound {
                app_name: app_name.to_string(),
                namespace: namespace.to_string(),
            })?
            .clone();

        for id in &ids {
            let instance =
                self.instances
                    .get_mut(id)
                    .ok_or_else(|| BunError::InstanceNotFound {
                        instance_id: id.clone(),
                    })?;

            instance.retry_pending = false;
            if instance.state.can_transition_to(ContainerState::Stopping) {
                instance.state = instance.state.transition_to(ContainerState::Stopping)?;
                self.health_checker.unregister(id);
            }
        }

        Ok(())
    }

    /// Forget one confirmed retired instance without touching the rest of its app.
    ///
    /// The caller has already observed runtime exit and completed durable artifact
    /// cleanup. This releases the host port, unregisters health checks and removes
    /// the instance from both inventories. Until this call, a stopped instance can
    /// retain ownership so failed cleanup remains retryable.
    pub async fn retire_instance(&mut self, id: &InstanceId) {
        self.health_checker.unregister(id);
        if let Some(instance) = self.instances.get(id) {
            let key = (instance.app_name.clone(), instance.namespace.clone());
            if let Some(ids) = self.app_instances.get_mut(&key) {
                ids.retain(|existing| existing != id);
            }
            if let Some(port) = instance.host_port {
                let _ = self.port_allocator.release(port).await;
            }
        }
        let owner = self
            .instances
            .remove(id)
            .map(|instance| (instance.app_name, instance.namespace));
        self.resource_leases.remove(id);
        if let Some(key) = owner {
            self.release_workload_cgroup(key);
        }
    }

    /// Remove an app's empty cgroup group, and then its namespace's, once
    /// no instance of the app is left on this node (#2324). The runtime has
    /// already removed the instance's own leaf.
    fn release_workload_cgroup(&mut self, key: (String, String)) {
        let (app_name, namespace) = &key;
        if self
            .instances
            .values()
            .any(|instance| &instance.app_name == app_name && &instance.namespace == namespace)
        {
            return;
        }
        // BLOCKING-OK: a few rmdirs on cgroupfs, an in-memory kernel interface: no disk behind it
        match self.cgroup_holds.remove(&key) {
            Some(hold) => hold.release(),
            // An instance adopted from an earlier run never took a hold.
            None if self.places_workload_cgroups() => {
                self.workload_groups.remove_if_idle(namespace, app_name)
            }
            None => {}
        }
    }

    /// Get a reference to an instance by ID.
    pub fn get_instance(&self, id: &InstanceId) -> Option<&WorkloadInstance> {
        self.instances.get(id)
    }

    /// Get a mutable reference to an instance by ID.
    pub fn get_instance_mut(&mut self, id: &InstanceId) -> Option<&mut WorkloadInstance> {
        self.instances.get_mut(id)
    }

    /// List all instances.
    pub fn list_instances(&self) -> Vec<&WorkloadInstance> {
        self.instances.values().collect()
    }

    /// Process a health check result for an instance.
    ///
    /// Updates the instance's health counters, then evaluates whether
    /// a state transition is needed. Returns `Some(new_state)` if the
    /// instance's state changed.
    pub fn process_health_result(
        &mut self,
        instance_id: &InstanceId,
        status: HealthStatus,
        now: Instant,
    ) -> Result<Option<ContainerState>, BunError> {
        let instance =
            self.instances
                .get_mut(instance_id)
                .ok_or_else(|| BunError::InstanceNotFound {
                    instance_id: instance_id.clone(),
                })?;

        instance.health_counters.last_probe_error = None;
        instance.health_counters.last_failure = crate::bun::health::failure_words(
            status,
            instance.health_counters.last_probe_output.as_deref(),
            instance.health_counters.last_http_status,
        );
        // Update counters
        if status.is_healthy() {
            instance.health_counters.record_healthy();
        } else {
            instance.health_counters.record_unhealthy(now);
        }

        // Check for state transition
        let config = match &instance.health_config {
            Some(c) => c,
            None => return Ok(None),
        };

        // An instance that reached HealthWait by a path that didn't start
        // its startup clock starts it now, so the window still ends.
        if instance.state == ContainerState::HealthWait {
            instance.health_counters.starting_since.get_or_insert(now);
        }
        let transition = evaluate_result(
            status,
            &instance.health_counters,
            instance.state,
            config,
            now,
        );
        if let Some(new_state) = transition {
            instance.state = instance.state.transition_to(new_state)?;
            if new_state == ContainerState::Unhealthy {
                instance.health_counters.record_withdrawal(now);
            }
        }
        // Ready is `Running` after a passing probe. An adopted instance is
        // `Running` before its first probe here, so the state alone doesn't
        // earn it (#2951).
        instance.became_ready |= instance.state == ContainerState::Running && status.is_healthy();
        instance.health_counters.advance_clocks(instance.state, now);

        if let Some(new_state) = transition {
            // Only a startup that never passed a probe goes to Stopping.
            // The agent's cleanup kills it, and `maybe_restart` then marks
            // it Failed instead of restarting it, unless the agent finds it
            // still had no workload identity and names that cause instead
            // (#2756).
            if new_state == ContainerState::Stopping {
                instance.retry_pending = true;
                instance.restart_cause = Some(crate::bun::restart::RestartCause::NeverHealthy);
            }
            Ok(Some(new_state))
        } else {
            Ok(None)
        }
    }

    /// Record a probe of `instance_id` that couldn't run at `now`: a local
    /// error, which never counts as the app failing. The phase clocks still
    /// move, so a starting instance is given up when its `startup_timeout`
    /// runs out (returning `Stopping`, as a failed probe would) and a
    /// not-ready one stays due its restart. A ready instance is left ready.
    pub fn process_probe_error(
        &mut self,
        instance_id: &InstanceId,
        error: &str,
        now: Instant,
    ) -> Result<Option<ContainerState>, BunError> {
        let instance =
            self.instances
                .get_mut(instance_id)
                .ok_or_else(|| BunError::InstanceNotFound {
                    instance_id: instance_id.clone(),
                })?;
        instance.health_counters.last_probe_error = Some(error.to_string());
        let Some(config) = &instance.health_config else {
            return Ok(None);
        };
        match instance.state {
            ContainerState::HealthWait => {
                instance.health_counters.starting_since.get_or_insert(now);
                if !startup_expired(&instance.health_counters, config, now) {
                    return Ok(None);
                }
                instance.state = instance.state.transition_to(ContainerState::Stopping)?;
                instance.health_counters.advance_clocks(instance.state, now);
                instance.retry_pending = true;
                instance.restart_cause = Some(crate::bun::restart::RestartCause::NeverHealthy);
                Ok(Some(ContainerState::Stopping))
            }
            ContainerState::Unhealthy => {
                instance.health_counters.not_ready_since.get_or_insert(now);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Whether `instance_id` is not ready and has been failing its check
    /// for its `restart_after`, so a failing check should now restart it
    /// (#634). `false` for an instance with no check, or `restart = false`.
    pub fn health_restart_due(&self, instance_id: &InstanceId, now: Instant) -> bool {
        self.instances.get(instance_id).is_some_and(|instance| {
            instance.health_config.as_ref().is_some_and(|config| {
                restart_due(instance.state, &instance.health_counters, config, now)
            })
        })
    }

    /// Mark `instance_id` as starting at `now`: it has just entered
    /// `HealthWait`, so its startup window begins and its probe counters
    /// start again.
    pub fn start_health_wait(&mut self, instance_id: &InstanceId, now: Instant) {
        if let Some(instance) = self.instances.get_mut(instance_id) {
            instance.health_counters.start_startup(now);
        }
    }

    /// Check whether an instance should be restarted, and if so,
    /// transition it back to Pending.
    ///
    /// Returns `true` if the restart was initiated, `false` if the
    /// instance isn't eligible (not in a restartable state, inside its
    /// backoff, or never healthy, which marks it `Failed`).
    pub async fn maybe_restart(
        &mut self,
        instance_id: &InstanceId,
        now: Instant,
    ) -> Result<bool, BunError> {
        let instance =
            self.instances
                .get_mut(instance_id)
                .ok_or_else(|| BunError::InstanceNotFound {
                    instance_id: instance_id.clone(),
                })?;

        // Only restart from Unhealthy or Stopped states
        if !matches!(
            instance.state,
            ContainerState::Unhealthy | ContainerState::Stopped
        ) {
            return Ok(false);
        }

        // A stopped instance that never passed its startup health check is
        // given up, not restarted.
        if instance.state == ContainerState::Stopped
            && instance.restart_cause == Some(crate::bun::restart::RestartCause::NeverHealthy)
        {
            instance.state = instance.state.transition_to(ContainerState::Failed)?;
            instance.retry_pending = false;
            instance.restart_cause = None;
            return Ok(false);
        }

        if !instance
            .restart_policy
            .should_restart(instance.restart_count)
        {
            let max = instance.restart_policy.max_restarts.unwrap_or(0);
            return Err(BunError::RestartLimitExceeded {
                instance_id: instance_id.clone(),
                restart_count: instance.restart_count,
                max_restarts: max,
            });
        }

        // A long run since the last restart forgives the earlier ones, so a
        // crash after months of uptime waits seconds, not five minutes.
        if instance.last_restart.is_some_and(|last| {
            now.saturating_duration_since(last) >= crate::bun::restart::RESTART_FORGIVEN_AFTER
        }) {
            instance.backoff_step = 0;
        }
        let required_backoff = instance
            .restart_policy
            .compute_backoff(instance.backoff_step);
        if let Some(last) = instance.last_restart
            && now.duration_since(last) < required_backoff
        {
            return Ok(false);
        }

        // For Unhealthy, we need to go through Stopping → Stopped → Pending.
        // For Stopped, go directly to Pending.
        if instance.state == ContainerState::Unhealthy {
            instance.state = instance.state.transition_to(ContainerState::Stopping)?;
            instance.state = instance.state.transition_to(ContainerState::Stopped)?;
            instance.last_exit = None;
        }

        instance.state = instance.state.transition_to(ContainerState::Pending)?;
        instance.retry_pending = false;
        instance.restart_count += 1;
        instance.backoff_step = instance.backoff_step.saturating_add(1);
        instance.last_restart = Some(now);
        instance.health_counters.reset();

        Ok(true)
    }

    /// Access the health checker (e.g. to query next deadline).
    pub fn health_checker(&self) -> &HealthChecker {
        &self.health_checker
    }

    /// Mutable access to the health checker (e.g. to pop due checks).
    pub fn health_checker_mut(&mut self) -> &mut HealthChecker {
        &mut self.health_checker
    }

    /// Access the underlying runtime.
    pub fn grill(&self) -> &G {
        &self.grill
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::app::{HealthProtocol, HealthSpec};
    use crate::config::types::Replicas;
    use crate::grill::mock::MockGrill;
    use std::time::Duration;

    // -- Helpers --------------------------------------------------------------

    fn test_supervisor() -> WorkloadSupervisor<MockGrill> {
        let grill = MockGrill::new();
        let port_allocator = PortAllocator::new(30000, 31000);
        WorkloadSupervisor::new(grill, port_allocator)
    }

    #[tokio::test]
    async fn deploy_app_leaks_nothing_when_a_replica_port_allocation_fails() {
        // M24: a 3-replica app with a port, but a pool of only 2 ports. The
        // third replica's allocation fails; the deploy must roll back cleanly
        // — no orphaned instances, no leaked ports.
        let grill = MockGrill::new();
        let allocator = PortAllocator::new(40000, 40002); // exactly 2 ports
        let mut sup = WorkloadSupervisor::new(grill, allocator.clone());

        let mut spec = basic_app_spec(Some(8080));
        spec.replicas = Replicas::Fixed(3);

        let err = sup
            .deploy_app("web", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(
            matches!(err, BunError::Port(_)),
            "expected a port error, got {err:?}"
        );

        assert_eq!(sup.list_instances().len(), 0, "no orphaned instances");
        assert!(
            !sup.app_instances
                .contains_key(&("web".to_string(), "default".to_string())),
            "no app index entry"
        );
        assert_eq!(
            allocator.allocated_count().await,
            0,
            "every allocated port must be released on rollback"
        );
    }

    /// A supervisor whose process policy allowlists the given host binaries.
    fn supervisor_with_allowlist(
        binaries: Vec<std::path::PathBuf>,
    ) -> WorkloadSupervisor<MockGrill> {
        let grill = MockGrill::new();
        let port_allocator = PortAllocator::new(30000, 31000);
        WorkloadSupervisor::with_process_config(
            grill,
            port_allocator,
            crate::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: binaries,
                mount_isolation: false,
            },
        )
    }

    fn basic_app_spec(port: Option<u16>) -> AppSpec {
        AppSpec {
            image: Some("nginx:latest".to_string()),
            command: Vec::new(),
            exec: None,
            script: None,
            replicas: Replicas::Fixed(1),
            ordinals: None,
            port,
            health: None,
            memory: None,
            cpu: None,
            pids: None,
            gpu: None,
            env: Default::default(),
            config_file: Vec::new(),
            volumes: Vec::new(),
            init: Vec::new(),
            sidecar: Vec::new(),
            ingress: None,
            placement: None,
            deploy: None,
            stop_signal: None,
            stop_grace: None,
            pre_stop: Vec::new(),
            pre_stop_timeout: None,
            runtime: None,
            owner: None,
            restarted_at: None,
            restore_from: None,
            standby: None,
            firewall: None,
            egress: None,
            autoscale: None,
            metrics: None,
            namespace: None,
            args: Vec::new(),
            working_dir: None,
            run_as_user: None,
            run_as_group: None,
            provenance: None,
        }
    }

    /// The audit scenario (#676): a deployer in `team-a` names team B's
    /// managed volume as a host-path source. Even an operator who allowlists a
    /// parent of the volumes directory can't open that path.
    #[tokio::test]
    async fn a_host_path_into_another_namespaces_volume_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let mut node = crate::config::NodeConfig::default();
        node.storage.volumes = root.path().join("volumes");
        node.storage.allowed_host_paths = vec![root.path().to_path_buf()];
        std::fs::create_dir_all(node.storage.volumes.join("team-b/db")).unwrap();
        let mut sup = WorkloadSupervisor::new(MockGrill::new(), PortAllocator::new(30000, 31000));
        sup.set_host_path_policy(super::super::host_paths::HostPathPolicy::from_node_config(
            &node,
        ));
        let mut thief = basic_app_spec(None);
        thief.volumes = vec![crate::config::types::VolumeSpec {
            path: "/steal".into(),
            source: Some(node.storage.volumes.join("team-b/db")),
            size: None,
            holds_devices: false,
        }];
        let error = sup
            .deploy_app("thief", "team-a", &thief, Instant::now())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("no workload may mount"),
            "{error}"
        );
        assert!(sup.list_instances().is_empty());
    }

    /// The same refusal on a real runc node (#676): nothing reaches runc, so
    /// no bundle is written and runc owns no container for the app.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires runc and RELIABURGER_RUNC_TESTS=1; run with make test-linux"]
    async fn runc_refuses_to_start_an_app_whose_host_path_is_not_allowlisted() {
        assert!(
            std::env::var("RELIABURGER_RUNC_TESTS").is_ok(),
            "set RELIABURGER_RUNC_TESTS=1 after installing runc"
        );
        let root = tempfile::tempdir().unwrap();
        let owner =
            crate::testkit::bun_binary::bun_binary().unwrap_or_else(|error| panic!("{error}"));
        let grill = crate::grill::runc::RuncGrill::new(
            root.path().join("bundles"),
            crate::grill::ImageStore::new(root.path().join("images")),
            false,
            root.path().join("state"),
            owner,
        )
        .unwrap();
        let mut node = crate::config::NodeConfig::default();
        node.storage.volumes = root.path().join("volumes");
        std::fs::create_dir_all(node.storage.volumes.join("team-b/db")).unwrap();
        std::fs::create_dir_all(root.path().join("import")).unwrap();
        let mut sup = WorkloadSupervisor::new(grill, PortAllocator::new(42000, 43000));
        let thief = |source: std::path::PathBuf| {
            let mut spec = basic_app_spec(None);
            spec.volumes = vec![crate::config::types::VolumeSpec {
                path: "/steal".into(),
                source: Some(source),
                size: None,
                holds_devices: false,
            }];
            spec
        };

        let unlisted = thief(root.path().join("import"));
        let error = sup
            .deploy_app("thief", "team-a", &unlisted, Instant::now())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("allowed_host_paths"), "{error}");

        node.storage.allowed_host_paths = vec![root.path().to_path_buf()];
        sup.set_host_path_policy(super::super::host_paths::HostPathPolicy::from_node_config(
            &node,
        ));
        let crossing = thief(node.storage.volumes.join("team-b/db"));
        let error = sup
            .deploy_app("thief", "team-a", &crossing, Instant::now())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("no workload may mount"),
            "{error}"
        );

        assert!(sup.list_instances().is_empty());
        assert!(
            sup.grill()
                .launch_inventory()
                .await
                .unwrap()
                .unwrap_or_default()
                .is_empty()
        );
        // The runtime pins its subnet in `.network-leases.json` (and its
        // lock) when it's built (#2420); no refused app may leave a bundle.
        assert!(
            std::fs::read_dir(root.path().join("bundles"))
                .map(|entries| entries.filter_map(Result::ok).all(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".network-leases")
                }))
                .unwrap_or(true)
        );
    }

    #[tokio::test]
    async fn a_host_path_source_is_refused_without_an_allowlist_and_admitted_under_one() {
        let root = tempfile::tempdir().unwrap();
        let import = root.path().join("import");
        let mut sup = WorkloadSupervisor::new(MockGrill::new(), PortAllocator::new(30000, 31000));
        let mut app = basic_app_spec(None);
        app.config_file = vec![crate::config::types::ConfigFileSpec {
            path: "/etc/app.yaml".into(),
            content: None,
            source: Some(import.join("app.yaml").to_string_lossy().into_owned()),
        }];
        let error = sup.approve_host_paths("web", &app).await.unwrap_err();
        assert!(error.to_string().contains("allowed_host_paths"), "{error}");
        sup.set_host_path_policy(super::super::host_paths::HostPathPolicy::new(
            vec![import],
            vec![root.path().join("volumes")],
        ));
        sup.approve_host_paths("web", &app).await.unwrap();
        // A managed volume needs no allowlist entry at all.
        let mut managed = basic_app_spec(None);
        managed.volumes = vec![crate::config::types::VolumeSpec {
            path: "/data".into(),
            source: None,
            size: None,
            holds_devices: false,
        }];
        WorkloadSupervisor::new(MockGrill::new(), PortAllocator::new(30000, 31000))
            .approve_host_paths("db", &managed)
            .await
            .unwrap();
    }

    fn knob_allowlist(runtime_section: &str) -> crate::grill::knobs::RuntimeAllowlist {
        crate::config::NodeConfig::parse(&format!("[runtime]\n{runtime_section}"))
            .unwrap()
            .runtime
            .knob_allowlist()
    }

    fn app_with_knobs(knobs: &str) -> AppSpec {
        let mut app = basic_app_spec(None);
        app.runtime = Some(toml::from_str(knobs).unwrap());
        app
    }

    /// #1122: the node gate refuses on its own, naming the field, the value
    /// and the gate; a runtime that can't apply knobs refuses them whatever
    /// the node lists; and both keys together admit the app.
    #[tokio::test]
    async fn runtime_knobs_pass_only_the_node_gate_of_a_runtime_that_applies_them() {
        let app = app_with_knobs("capabilities = [\"IPC_OWNER\"]\n");

        let grill = MockGrill::new();
        grill.set_applies_runtime_knobs(true);
        let mut sup = WorkloadSupervisor::new(grill, PortAllocator::new(30000, 31000));
        let error = sup.admit_app("lb", &app).unwrap_err().to_string();
        assert!(
            error.contains("runtime.capabilities CAP_IPC_OWNER"),
            "{error}"
        );
        assert!(error.contains("node gate"), "{error}");
        assert!(error.contains("allowed_capabilities"), "{error}");

        sup.set_runtime_allowlist(knob_allowlist("allowed_capabilities = [\"IPC_OWNER\"]\n"));
        sup.admit_app("lb", &app).unwrap();
        assert_eq!(
            sup.runtime_knob_capability().capabilities.len(),
            1,
            "the node advertises what it allows"
        );
        let error = sup
            .admit_app(
                "fs",
                &app_with_knobs("devices = [{ path = \"/dev/fuse\" }]\n"),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("runtime.devices /dev/fuse"), "{error}");

        // An app with no knobs, or an empty table, needs neither key.
        sup.admit_app("plain", &basic_app_spec(None)).unwrap();
        sup.admit_app("empty", &app_with_knobs("")).unwrap();
    }

    #[tokio::test]
    async fn a_runtime_that_cannot_apply_knobs_refuses_them_and_advertises_none() {
        let mut sup = WorkloadSupervisor::new(MockGrill::new(), PortAllocator::new(30000, 31000));
        sup.set_runtime_allowlist(knob_allowlist("allowed_capabilities = [\"IPC_OWNER\"]\n"));
        let error = sup
            .admit_app("lb", &app_with_knobs("capabilities = [\"IPC_OWNER\"]\n"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("runtime.capabilities CAP_IPC_OWNER"),
            "{error}"
        );
        assert!(error.contains("the process runtime"), "{error}");
        assert!(error.contains("can't apply runtime knobs"), "{error}");
        assert!(sup.runtime_knob_capability().is_empty());
    }

    /// #1316: a runtime that can't apply knobs names every knob the app
    /// asks for, not only the first.
    #[tokio::test]
    async fn a_runtime_that_cannot_apply_knobs_names_every_knob() {
        let sup = WorkloadSupervisor::new(MockGrill::new(), PortAllocator::new(30000, 31000));
        let error = sup
            .admit_app(
                "fs",
                &app_with_knobs(
                    "capabilities = [\"IPC_OWNER\"]\ndevices = [{ path = \"/dev/fuse\" }]\n",
                ),
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("runtime.capabilities CAP_IPC_OWNER"),
            "{error}"
        );
        assert!(error.contains("runtime.devices /dev/fuse"), "{error}");
        assert!(error.contains("the process runtime"), "{error}");
    }

    fn app_spec_with_health(port: u16) -> AppSpec {
        let mut spec = basic_app_spec(Some(port));
        spec.health = Some(HealthSpec {
            path: Some("/healthz".to_string()),
            port: None,
            protocol: HealthProtocol::Http,
            command: None,
            interval: None,
            timeout: None,
            threshold_unhealthy: Some(3),
            threshold_healthy: Some(1),
            initial_delay: None,
            startup_timeout: None,
            restart_after: None,
            restart: None,
        });
        spec
    }

    fn app_spec_with_replicas(n: u32, port: Option<u16>) -> AppSpec {
        let mut spec = basic_app_spec(port);
        spec.replicas = Replicas::Fixed(n);
        spec
    }

    #[tokio::test]
    async fn retirement_releases_allocated_ports() {
        let mut sup = test_supervisor();
        let spec = app_spec_with_replicas(3, Some(8080));
        sup.deploy_app("web", "default", &spec, Instant::now())
            .await
            .unwrap();
        assert_eq!(
            sup.port_allocator.allocated_count().await,
            3,
            "each replica should allocate a port"
        );

        let ids: Vec<_> = sup
            .list_instances()
            .iter()
            .map(|instance| instance.id.clone())
            .collect();
        for id in ids {
            sup.grill().kill(&id).await.unwrap();
            assert_eq!(
                sup.grill().state(&id).await.unwrap(),
                ContainerState::Stopped
            );
            sup.retire_instance(&id).await;
        }
        assert_eq!(
            sup.port_allocator.allocated_count().await,
            0,
            "removing the app should release its ports"
        );
    }

    // -- app and namespace cgroups (#2324) -------------------------------------

    /// A supervisor whose runtime places workloads in cgroups, under a
    /// stand-in hierarchy of plain directories.
    fn cgroup_supervisor() -> (tempfile::TempDir, WorkloadSupervisor<MockGrill>) {
        let root = tempfile::tempdir().unwrap();
        let grill = MockGrill::new();
        grill.set_honours_cgroup_path(true);
        let mut sup = WorkloadSupervisor::new(grill, PortAllocator::new(30000, 31000));
        sup.set_workload_groups(crate::grill::workload_groups::WorkloadGroups::new(
            root.path(),
        ));
        (root, sup)
    }

    /// Deploy `app` into `namespace` as the agent does: hold its cgroup
    /// group, then let the "runtime" make each instance's parents. Returns
    /// the instance IDs.
    async fn deploy_with_cgroups(
        sup: &mut WorkloadSupervisor<MockGrill>,
        root: &std::path::Path,
        app: &str,
        namespace: &str,
    ) -> Vec<InstanceId> {
        let ids = sup
            .deploy_app(
                app,
                namespace,
                &app_spec_with_replicas(2, None),
                Instant::now(),
            )
            .await
            .unwrap();
        for id in &ids {
            sup.hold_workload_cgroup(app, namespace);
            let leaf = crate::grill::cgroup::instance_cgroup_path(namespace, app, id).unwrap();
            let relative = leaf
                .strip_prefix(crate::grill::cgroup::CGROUP_ROOT)
                .unwrap();
            std::fs::create_dir_all(root.join(relative).parent().unwrap()).unwrap();
        }
        ids
    }

    async fn retire_all(sup: &mut WorkloadSupervisor<MockGrill>, ids: &[InstanceId]) {
        for id in ids {
            sup.retire_instance(id).await;
        }
    }

    #[tokio::test]
    async fn retiring_the_last_app_removes_its_empty_namespace_cgroup() {
        let (root, mut sup) = cgroup_supervisor();
        let ids = deploy_with_cgroups(&mut sup, root.path(), "cfg-app", "rbtest-run-01").await;
        // One replica retiring leaves the app's group for the other.
        retire_all(&mut sup, &ids[..1]).await;
        assert!(root.path().join("rbtest-run-01/cfg-app").exists());
        retire_all(&mut sup, &ids[1..]).await;
        assert!(
            !root.path().join("rbtest-run-01").exists(),
            "the namespace's last app took its empty cgroups with it"
        );
    }

    #[tokio::test]
    async fn a_namespace_with_another_app_keeps_its_cgroup() {
        let (root, mut sup) = cgroup_supervisor();
        let web = deploy_with_cgroups(&mut sup, root.path(), "web", "shop").await;
        let api = deploy_with_cgroups(&mut sup, root.path(), "api", "shop").await;
        retire_all(&mut sup, &web).await;
        assert!(!root.path().join("shop/web").exists(), "web's group went");
        assert!(root.path().join("shop/api").exists(), "api's stays");
        retire_all(&mut sup, &api).await;
        assert!(!root.path().join("shop").exists());
    }

    #[tokio::test]
    async fn an_app_joining_the_namespace_keeps_its_cgroup() {
        // A deploy into the namespace has taken its hold, but its runtime
        // hasn't made the app's cgroup yet, when the last other app retires.
        let (root, mut sup) = cgroup_supervisor();
        let web = deploy_with_cgroups(&mut sup, root.path(), "web", "shop").await;
        sup.hold_workload_cgroup("api", "shop");
        retire_all(&mut sup, &web).await;
        assert!(root.path().join("shop").exists());
    }

    #[tokio::test]
    async fn an_adopted_app_without_a_hold_still_removes_its_cgroups() {
        let (root, mut sup) = cgroup_supervisor();
        let ids = sup
            .deploy_app(
                "web",
                "rbtest-run-02",
                &app_spec_with_replicas(1, None),
                Instant::now(),
            )
            .await
            .unwrap();
        std::fs::create_dir_all(root.path().join("rbtest-run-02/web")).unwrap();
        retire_all(&mut sup, &ids).await;
        assert!(!root.path().join("rbtest-run-02").exists());
    }

    #[tokio::test]
    async fn a_runtime_without_cgroups_never_touches_the_hierarchy() {
        let (root, mut sup) = cgroup_supervisor();
        sup.grill().set_honours_cgroup_path(false);
        let ids = sup
            .deploy_app(
                "web",
                "shop",
                &app_spec_with_replicas(1, None),
                Instant::now(),
            )
            .await
            .unwrap();
        sup.hold_workload_cgroup("web", "shop");
        std::fs::create_dir_all(root.path().join("shop/web")).unwrap();
        retire_all(&mut sup, &ids).await;
        assert!(root.path().join("shop/web").exists());
    }

    // -- deploy_app -----------------------------------------------------------

    #[tokio::test]
    async fn same_app_name_in_two_namespaces_coexists() {
        // DEP1 regression: `default/api` and `payments/api` used to key the
        // same `api-0`, so deploying the second clobbered the first. With
        // namespace-qualified identities they must coexist independently.
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(None);

        let default_ids = sup.deploy_app("api", "default", &spec, now).await.unwrap();
        let payments_ids = sup.deploy_app("api", "payments", &spec, now).await.unwrap();

        assert_eq!(default_ids.len(), 1);
        assert_eq!(payments_ids.len(), 1);
        assert_ne!(
            default_ids[0], payments_ids[0],
            "the two namespaces must produce distinct instance ids"
        );
        assert_eq!(sup.list_instances().len(), 2, "both instances must survive");

        let a = sup
            .get_instance(&default_ids[0])
            .expect("default api alive");
        assert_eq!(a.namespace, "default");
        let b = sup
            .get_instance(&payments_ids[0])
            .expect("payments api alive");
        assert_eq!(b.namespace, "payments");
    }

    #[tokio::test]
    async fn deploy_creates_pending_instances() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        assert_eq!(ids.len(), 1);

        let instance = sup.get_instance(&ids[0]).unwrap();
        assert_eq!(instance.state, ContainerState::Pending);
        assert_eq!(instance.app_name, "web");
        assert_eq!(instance.namespace, "default");
    }

    #[tokio::test]
    async fn deploy_creates_correct_replica_count() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_replicas(3, Some(8080));

        let ids = sup.deploy_app("api", "prod", &spec, now).await.unwrap();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], InstanceId("prod__api-0".to_string()));
        assert_eq!(ids[1], InstanceId("prod__api-1".to_string()));
        assert_eq!(ids[2], InstanceId("prod__api-2".to_string()));
    }

    #[tokio::test]
    async fn deploy_allocates_ports_when_declared() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        let instance = sup.get_instance(&ids[0]).unwrap();
        assert!(instance.host_port.is_some());
        let port = instance.host_port.unwrap();
        assert!((30000..31000).contains(&port));
    }

    #[tokio::test]
    async fn deploy_no_port_when_none_declared() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(None);

        let ids = sup
            .deploy_app("worker", "default", &spec, now)
            .await
            .unwrap();
        let instance = sup.get_instance(&ids[0]).unwrap();
        assert!(instance.host_port.is_none());
    }

    #[tokio::test]
    async fn deploy_registers_health_check() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);

        sup.deploy_app("web", "default", &spec, now).await.unwrap();
        assert_eq!(sup.health_checker().registered_count(), 1);
    }

    #[tokio::test]
    async fn deploy_health_check_without_port_errors() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let mut spec = basic_app_spec(None);
        spec.health = Some(HealthSpec {
            path: Some("/healthz".to_string()),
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
        });

        let err = sup
            .deploy_app("web", "default", &spec, now)
            .await
            .unwrap_err();
        assert!(matches!(err, BunError::NoPortForHealthCheck { .. }));
    }

    // -- get/list instances ---------------------------------------------------

    #[tokio::test]
    async fn get_instance_returns_none_for_unknown() {
        let sup = test_supervisor();
        assert!(
            sup.get_instance(&InstanceId("nope-0".to_string()))
                .is_none()
        );
    }

    #[tokio::test]
    async fn list_instances_returns_all() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_replicas(2, Some(8080));

        sup.deploy_app("web", "default", &spec, now).await.unwrap();
        assert_eq!(sup.list_instances().len(), 2);
    }

    // -- stop_app -------------------------------------------------------------

    #[tokio::test]
    async fn stop_transitions_running_to_stopping() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        // Manually advance instance to Running (simulating lifecycle)
        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Running;

        sup.stop_app("web", "default").await.unwrap();

        let instance = sup.get_instance(&ids[0]).unwrap();
        assert_eq!(instance.state, ContainerState::Stopping);
    }

    #[tokio::test]
    async fn stop_unknown_app_errors() {
        let mut sup = test_supervisor();
        let err = sup.stop_app("nope", "default").await.unwrap_err();
        assert!(matches!(err, BunError::AppNotFound { .. }));
    }

    // -- process_health_result ------------------------------------------------

    #[tokio::test]
    async fn health_result_transitions_health_wait_to_running() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        // Advance to HealthWait
        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::HealthWait;

        let result = sup
            .process_health_result(&ids[0], HealthStatus::Healthy, now)
            .unwrap();
        assert_eq!(result, Some(ContainerState::Running));
    }

    #[tokio::test]
    async fn health_result_transitions_running_to_unhealthy() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        // Advance to Running
        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Running;

        // Need 3 consecutive failures (threshold_unhealthy = 3)
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        let result = sup
            .process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        assert_eq!(result, Some(ContainerState::Unhealthy));
    }

    #[tokio::test]
    async fn health_result_recovers_unhealthy_to_running() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        // Advance to Unhealthy
        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Unhealthy;

        let result = sup
            .process_health_result(&ids[0], HealthStatus::Healthy, now)
            .unwrap();
        assert_eq!(result, Some(ContainerState::Running));
    }

    #[tokio::test]
    async fn health_result_below_threshold_no_transition() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        // Advance to Running
        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Running;

        // Only 1 failure, threshold is 3
        let result = sup
            .process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        assert_eq!(result, None);
    }

    /// A startup that never passes a probe is stopped, with cleanup owed,
    /// and once stopped it is marked Failed rather than restarted. Its
    /// process may still be running, so marking it Failed at once left a
    /// live process the node counted as stopped.
    #[tokio::test]
    async fn a_never_healthy_startup_is_stopped_then_failed_not_restarted() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::HealthWait;

        sup.start_health_wait(&ids[0], now);

        // Failures inside the startup window change nothing.
        let inside = now + Duration::from_secs(299);
        for _ in 0..100 {
            let result = sup
                .process_health_result(&ids[0], HealthStatus::ConnectionRefused, inside)
                .unwrap();
            assert_eq!(result, None);
        }
        let last = sup
            .process_health_result(
                &ids[0],
                HealthStatus::ConnectionRefused,
                now + Duration::from_secs(300),
            )
            .unwrap();
        assert_eq!(last, Some(ContainerState::Stopping));
        let instance = sup.get_instance(&ids[0]).unwrap();
        assert!(instance.retry_pending, "the stop must be owed cleanup");
        assert_eq!(
            instance.restart_cause,
            Some(crate::bun::restart::RestartCause::NeverHealthy)
        );

        // The agent's cleanup confirmed the process is gone.
        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Stopped;
        assert!(!sup.maybe_restart(&ids[0], Instant::now()).await.unwrap());
        let instance = sup.get_instance(&ids[0]).unwrap();
        assert_eq!(instance.state, ContainerState::Failed);
        assert!(!instance.retry_pending);
        assert_eq!(instance.restart_count, 0);
    }

    /// A ready instance that fails its check is withdrawn (not ready) at
    /// once, but its restart waits for `restart_after` of failure (#634).
    #[tokio::test]
    async fn a_not_ready_instance_is_restarted_only_after_restart_after() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::Running;

        for _ in 0..2 {
            sup.process_health_result(&ids[0], HealthStatus::Unhealthy, now)
                .unwrap();
        }
        let withdrawn = sup
            .process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        assert_eq!(withdrawn, Some(ContainerState::Unhealthy));
        assert!(!sup.health_restart_due(&ids[0], now));

        let later = now + Duration::from_secs(59);
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, later)
            .unwrap();
        assert!(!sup.health_restart_due(&ids[0], later));
        let due = now + Duration::from_secs(60);
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, due)
            .unwrap();
        assert!(sup.health_restart_due(&ids[0], due));
    }

    /// A pass that doesn't make a not-ready instance ready leaves its
    /// restart clock alone, so a hung app that answers now and then is still
    /// restarted (maintainer, 13 Dec 2026).
    #[tokio::test]
    async fn a_pass_short_of_ready_keeps_the_restart_clock() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let mut spec = app_spec_with_health(8080);
        spec.health.as_mut().unwrap().threshold_healthy = Some(2);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::Unhealthy;

        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        let pass = now + Duration::from_secs(30);
        assert_eq!(
            sup.process_health_result(&ids[0], HealthStatus::Healthy, pass)
                .unwrap(),
            None,
            "one pass is below threshold_healthy"
        );
        let after = now + Duration::from_secs(40);
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, after)
            .unwrap();
        assert!(!sup.health_restart_due(&ids[0], now + Duration::from_secs(59)));
        assert!(sup.health_restart_due(&ids[0], now + Duration::from_secs(60)));
    }

    /// A not-ready instance that passes again goes back to ready with no
    /// restart, and its restart clock stops.
    #[tokio::test]
    async fn a_not_ready_instance_recovers_without_a_restart() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::Unhealthy;
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        let back = now + Duration::from_secs(50);
        assert_eq!(
            sup.process_health_result(&ids[0], HealthStatus::Healthy, back)
                .unwrap(),
            Some(ContainerState::Running)
        );
        assert!(!sup.health_restart_due(&ids[0], now + Duration::from_secs(600)));
        assert_eq!(sup.get_instance(&ids[0]).unwrap().restart_count, 0);
    }

    #[tokio::test]
    async fn restart_false_never_makes_a_restart_due() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let mut spec = app_spec_with_health(8080);
        spec.health.as_mut().unwrap().restart = Some(false);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::Unhealthy;
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        assert!(!sup.health_restart_due(&ids[0], now + Duration::from_secs(86_400)));
    }

    /// A probe that can't run (a local error, never the app's fault)
    /// doesn't count as a failure, but it can't hold the startup window
    /// open either: a spec no probe can run must not leave the instance
    /// starting for ever (review of #2944).
    #[tokio::test]
    async fn a_probe_that_cannot_run_still_ends_the_startup_window() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::HealthWait;
        sup.start_health_wait(&ids[0], now);

        let inside = sup
            .process_probe_error(
                &ids[0],
                "exec health checks aren't supported",
                now + Duration::from_secs(299),
            )
            .unwrap();
        assert_eq!(inside, None);
        let instance = sup.get_instance(&ids[0]).unwrap();
        assert_eq!(
            instance.health_counters.consecutive_unhealthy, 0,
            "a local error isn't a failure"
        );
        assert_eq!(
            instance.health_counters.last_probe_error.as_deref(),
            Some("exec health checks aren't supported")
        );

        let out = sup
            .process_probe_error(&ids[0], "still unsupported", now + Duration::from_secs(300))
            .unwrap();
        assert_eq!(out, Some(ContainerState::Stopping));
        let instance = sup.get_instance(&ids[0]).unwrap();
        assert_eq!(
            instance.restart_cause,
            Some(crate::bun::restart::RestartCause::NeverHealthy)
        );
        assert!(instance.retry_pending);
    }

    /// While not ready, a probe that can't run keeps the restart clock
    /// running rather than holding it open or resetting it.
    #[tokio::test]
    async fn a_probe_that_cannot_run_keeps_the_restart_clock_running() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::Unhealthy;
        sup.process_health_result(&ids[0], HealthStatus::Unhealthy, now)
            .unwrap();
        let later = now + Duration::from_secs(60);
        assert_eq!(
            sup.process_probe_error(&ids[0], "owner gone", later)
                .unwrap(),
            None
        );
        assert!(sup.health_restart_due(&ids[0], later));
    }

    /// A ready instance isn't withdrawn over a probe the node couldn't run,
    /// and a probe that runs again clears the error.
    #[tokio::test]
    async fn a_probe_that_cannot_run_leaves_a_ready_instance_ready() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = app_spec_with_health(8080);
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::Running;
        for _ in 0..10 {
            assert_eq!(sup.process_probe_error(&ids[0], "x", now).unwrap(), None);
        }
        assert_eq!(
            sup.get_instance(&ids[0]).unwrap().state,
            ContainerState::Running
        );
        sup.process_health_result(&ids[0], HealthStatus::Healthy, now)
            .unwrap();
        assert_eq!(
            sup.get_instance(&ids[0])
                .unwrap()
                .health_counters
                .last_probe_error,
            None
        );
    }

    #[tokio::test]
    async fn health_result_unknown_instance_errors() {
        let mut sup = test_supervisor();
        let err = sup
            .process_health_result(
                &InstanceId("nope-0".to_string()),
                HealthStatus::Healthy,
                Instant::now(),
            )
            .unwrap_err();
        assert!(matches!(err, BunError::InstanceNotFound { .. }));
    }

    // -- maybe_restart --------------------------------------------------------

    #[tokio::test]
    async fn maybe_restart_from_stopped() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        // Advance to Stopped
        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Stopped;

        let restarted = sup.maybe_restart(&ids[0], now).await.unwrap();
        assert!(restarted);

        let instance = sup.get_instance(&ids[0]).unwrap();
        assert_eq!(instance.state, ContainerState::Pending);
        assert_eq!(instance.restart_count, 1);
    }

    #[tokio::test]
    async fn maybe_restart_limit_exceeded() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Stopped;
        instance.restart_policy = RestartPolicy::for_job(2);
        instance.restart_count = 2;

        let err = sup.maybe_restart(&ids[0], now).await.unwrap_err();
        assert!(matches!(err, BunError::RestartLimitExceeded { .. }));
    }

    #[tokio::test]
    async fn maybe_restart_not_restartable_state() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        // Pending: not a restartable state
        let restarted = sup.maybe_restart(&ids[0], now).await.unwrap();
        assert!(!restarted);
    }

    #[tokio::test]
    async fn maybe_restart_respects_backoff_timing() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));

        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.state = ContainerState::Stopped;
        instance.restart_count = 1;
        instance.backoff_step = 1;
        instance.last_restart = Some(now);

        // Too soon: backoff for restart_count=1 is 2s
        let half_second_later = now + Duration::from_millis(500);
        let restarted = sup.maybe_restart(&ids[0], half_second_later).await.unwrap();
        assert!(!restarted);

        // After backoff: should succeed
        let three_seconds_later = now + Duration::from_secs(3);
        let restarted = sup
            .maybe_restart(&ids[0], three_seconds_later)
            .await
            .unwrap();
        assert!(restarted);
    }

    #[tokio::test]
    async fn a_long_healthy_run_forgives_earlier_restarts() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let spec = basic_app_spec(Some(8080));
        let ids = sup.deploy_app("web", "default", &spec, now).await.unwrap();

        let instance = sup.get_instance_mut(&ids[0]).unwrap();
        instance.restart_count = 9;
        instance.backoff_step = 9;
        instance.last_restart = Some(now);
        instance.state = ContainerState::Stopped;

        // An hour of running since the last restart forgives the earlier
        // ones, so the next crash backs off as a fresh instance's would.
        let later = now + Duration::from_secs(3600);
        assert!(sup.maybe_restart(&ids[0], later).await.unwrap());
        sup.get_instance_mut(&ids[0]).unwrap().state = ContainerState::Stopped;
        assert!(
            sup.maybe_restart(&ids[0], later + Duration::from_secs(3))
                .await
                .unwrap()
        );

        // RESTARTS stays a lifetime count.
        assert_eq!(sup.get_instance(&ids[0]).unwrap().restart_count, 11);
    }

    #[tokio::test]
    async fn daemonset_creates_one_instance() {
        let mut sup = test_supervisor();
        let now = Instant::now();
        let mut spec = basic_app_spec(None);
        spec.replicas = Replicas::DaemonSet;

        let ids = sup
            .deploy_app("monitor", "system", &spec, now)
            .await
            .unwrap();
        assert_eq!(ids.len(), 1);
    }

    // -- process-workload admission (D17/H8) ---------------------------------

    fn exec_app_spec(binary: &str) -> AppSpec {
        let mut spec = basic_app_spec(None);
        spec.image = None;
        spec.exec = Some(std::path::PathBuf::from(binary));
        spec
    }

    #[tokio::test]
    async fn host_exec_not_allowlisted_is_refused() {
        // Deny-by-default: with no allowlist configured, a host binary deploy
        // is refused rather than run.
        let mut sup = test_supervisor();
        let spec = exec_app_spec("/usr/bin/python3");
        let err = sup
            .deploy_app("script-job", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(matches!(err, BunError::DeployFailed { .. }));
        assert_eq!(sup.list_instances().len(), 0, "nothing must be created");
    }

    #[tokio::test]
    async fn allowlisted_host_exec_runs() {
        // Policy from config, not a default: the same binary the previous
        // test refused now deploys because it is allowlisted.
        let mut sup = supervisor_with_allowlist(vec![std::path::PathBuf::from("/usr/bin/python3")]);
        let spec = exec_app_spec("/usr/bin/python3");
        let ids = sup
            .deploy_app("runner", "default", &spec, Instant::now())
            .await
            .expect("allowlisted exec should deploy");
        assert_eq!(ids.len(), 1);
    }

    #[tokio::test]
    async fn host_workload_requesting_mount_isolation_is_refused() {
        // Even with the binary allowlisted, a host workload that requests mount
        // isolation (the Linux default) is refused: mount-namespace isolation
        // is not implemented, so admitting it would run an unprotected host
        // process while signalling it is contained. Only an explicit
        // `mount_isolation = false` opt-out (see `allowlisted_host_exec_runs`)
        // admits an unisolated host workload.
        let grill = MockGrill::new();
        let port_allocator = PortAllocator::new(30000, 31000);
        let mut sup = WorkloadSupervisor::with_process_config(
            grill,
            port_allocator,
            crate::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec![std::path::PathBuf::from("/usr/bin/python3")],
                mount_isolation: true,
            },
        );
        let spec = exec_app_spec("/usr/bin/python3");
        let err = sup
            .deploy_app("runner", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        match err {
            BunError::DeployFailed { reason, .. } => {
                assert!(reason.contains("mount_isolation"), "reason: {reason}");
            }
            other => panic!("expected DeployFailed, got {other:?}"),
        }
        assert_eq!(sup.list_instances().len(), 0, "nothing must be created");
    }

    #[tokio::test]
    async fn host_script_refused_without_interpreter_allowlisted() {
        // A `script` workload is host execution of /bin/sh, so deny-by-default
        // applies to it too — this used to slip past the exec-only check.
        let mut sup = test_supervisor();
        let mut spec = basic_app_spec(None);
        spec.image = None;
        spec.script = Some("echo hello".to_string());
        let err = sup
            .deploy_app("scripty", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(matches!(err, BunError::DeployFailed { .. }));
    }

    #[tokio::test]
    async fn host_script_runs_when_interpreter_allowlisted() {
        let mut sup = supervisor_with_allowlist(vec![std::path::PathBuf::from(
            crate::grill::process_workload::SCRIPT_INTERPRETER,
        )]);
        let mut spec = basic_app_spec(None);
        spec.image = None;
        spec.script = Some("echo hello".to_string());
        let ids = sup
            .deploy_app("scripty", "default", &spec, Instant::now())
            .await
            .expect("allowlisted interpreter should let a script deploy");
        assert_eq!(ids.len(), 1);
    }

    /// #2601: a host app listens on its own `port` on the node, with no port
    /// mapping in front of it, so that's the port its instance is published
    /// on, not one from the allocator's range. It's reserved, so the
    /// allocator can't hand it to an image app.
    #[tokio::test]
    async fn host_app_is_published_on_its_own_port() {
        let mut sup = supervisor_with_allowlist(vec![std::path::PathBuf::from(
            crate::grill::process_workload::SCRIPT_INTERPRETER,
        )]);
        let mut spec = basic_app_spec(Some(8080));
        spec.image = None;
        spec.script = Some("exec my-server --port 8080".to_string());
        let ids = sup
            .deploy_app("web", "default", &spec, Instant::now())
            .await
            .unwrap();
        assert_eq!(sup.get_instance(&ids[0]).unwrap().host_port, Some(8080));
        assert!(sup.port_allocator.is_allocated(8080).await);

        sup.retire_instance(&ids[0]).await;
        assert!(!sup.port_allocator.is_allocated(8080).await);
    }

    /// Every instance of a host app on this node is published on the one
    /// port, and the port stays held until the last of them retires.
    #[tokio::test]
    async fn host_app_replicas_share_their_port_until_the_last_retires() {
        let mut sup = supervisor_with_allowlist(vec![std::path::PathBuf::from(
            crate::grill::process_workload::SCRIPT_INTERPRETER,
        )]);
        let mut spec = basic_app_spec(Some(8080));
        spec.image = None;
        spec.script = Some("exec my-server --port 8080".to_string());
        spec.replicas = Replicas::Fixed(2);
        let ids = sup
            .deploy_app("web", "default", &spec, Instant::now())
            .await
            .unwrap();
        for id in &ids {
            assert_eq!(sup.get_instance(id).unwrap().host_port, Some(8080));
        }
        sup.retire_instance(&ids[0]).await;
        assert!(sup.port_allocator.is_allocated(8080).await);
        sup.retire_instance(&ids[1]).await;
        assert!(!sup.port_allocator.is_allocated(8080).await);
    }

    /// Two different host apps on one port would route each other's
    /// traffic and answer each other's health checks. The second deploy is
    /// refused, naming the app already there, and leaves nothing behind.
    #[tokio::test]
    async fn a_second_host_app_on_the_same_port_is_refused() {
        let mut sup = supervisor_with_allowlist(vec![std::path::PathBuf::from(
            crate::grill::process_workload::SCRIPT_INTERPRETER,
        )]);
        let mut spec = basic_app_spec(Some(8080));
        spec.image = None;
        spec.script = Some("exec my-server --port 8080".to_string());
        sup.deploy_app("web", "default", &spec, Instant::now())
            .await
            .unwrap();
        let err = sup
            .deploy_app("api", "shop", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("host app default/web already listens on port 8080"),
            "{err}"
        );
        assert_eq!(sup.list_instances().len(), 1);
    }

    /// A surviving host app instance found at restart shares its port under
    /// its app, as a fresh one does; a container's port is held alone.
    #[tokio::test]
    async fn a_surviving_instance_holds_its_port_by_kind() {
        let sup = test_supervisor();
        let web = crate::meat::AppId::new("web", "default");
        sup.hold_surviving_port(8080, Some(&web)).await.unwrap();
        sup.hold_surviving_port(8080, Some(&web)).await.unwrap();
        assert!(matches!(
            sup.hold_surviving_port(8080, Some(&crate::meat::AppId::new("api", "default")))
                .await,
            Err(crate::grill::port::PortError::HostAppPort { port: 8080, .. })
        ));
        sup.hold_surviving_port(30123, None).await.unwrap();
        assert!(matches!(
            sup.hold_surviving_port(30123, Some(&web)).await,
            Err(crate::grill::port::PortError::ContainerPort { port: 30123 })
        ));
    }

    #[tokio::test]
    async fn container_workload_ignores_exec_allowlist() {
        // A normal container app (image, no exec/script) is unaffected by the
        // host-exec allowlist even when it's empty.
        let mut sup = test_supervisor();
        let spec = basic_app_spec(None); // has an image, no exec/script
        let ids = sup
            .deploy_app("web", "default", &spec, Instant::now())
            .await
            .expect("container workloads must not be gated by the host allowlist");
        assert_eq!(ids.len(), 1);
    }

    // -- egress admission -----------------------------------------------------

    #[tokio::test]
    async fn egress_allowlist_refused_without_kernel_enforcement() {
        let mut sup = test_supervisor();
        let mut spec = basic_app_spec(None);
        spec.egress = Some(crate::config::app::EgressSpec {
            allow: vec!["192.0.2.10:443".to_string()],
            allow_franchise: Vec::new(),
        });

        let err = sup
            .deploy_app("payer", "default", &spec, Instant::now())
            .await
            .expect_err("a default node has no live egress hooks");

        assert!(matches!(err, BunError::DeployFailed { .. }));
        assert!(sup.list_instances().is_empty());
    }

    #[tokio::test]
    async fn egress_allowlist_admitted_with_complete_live_capability() {
        let mut sup = test_supervisor();
        sup.set_egress_capability(crate::sesame::egress::EgressEnforcementCapability {
            connect_ipv4: true,
            connect_ipv6: true,
            udp_ipv4: true,
            udp_ipv6: true,
            pre_start: true,
        });
        let mut spec = basic_app_spec(None);
        spec.egress = Some(crate::config::app::EgressSpec {
            allow: vec!["192.0.2.10:443".to_string()],
            allow_franchise: Vec::new(),
        });

        let ids = sup
            .deploy_app("payer", "default", &spec, Instant::now())
            .await
            .expect("all required hooks are live");

        assert_eq!(ids.len(), 1);
    }

    #[tokio::test]
    async fn allow_from_refused_when_isolation_cannot_be_enforced() {
        let firewall = crate::config::app::FirewallSpec {
            allow_from: vec!["frontend/web".to_string()],
        };
        let mut sup = test_supervisor();
        let mut app = basic_app_spec(None);
        app.firewall = Some(firewall.clone());
        let err = sup
            .deploy_app("api", "default", &app, Instant::now())
            .await
            .expect_err("a node without the eBPF hooks can't open a cross-namespace path");
        assert!(
            matches!(&err, BunError::DeployFailed { reason, .. } if reason.contains("allow_from")),
            "{err}"
        );
        assert!(sup.list_instances().is_empty());

        // An empty allow_from asks for nothing beyond default isolation.
        app.firewall = Some(crate::config::app::FirewallSpec {
            allow_from: Vec::new(),
        });
        sup.deploy_app("api", "default", &app, Instant::now())
            .await
            .unwrap();

        sup.set_egress_capability(crate::sesame::egress::EgressEnforcementCapability {
            connect_ipv4: true,
            connect_ipv6: true,
            udp_ipv4: true,
            udp_ipv6: true,
            pre_start: true,
        });
        app.firewall = Some(firewall.clone());
        sup.deploy_app("db", "default", &app, Instant::now())
            .await
            .expect("an enforcing node admits allow_from");
    }

    #[tokio::test]
    async fn unimplemented_franchise_egress_is_refused_not_run_unrestricted() {
        let mut sup = test_supervisor();
        sup.set_egress_capability(crate::sesame::egress::EgressEnforcementCapability {
            connect_ipv4: true,
            connect_ipv6: true,
            udp_ipv4: true,
            udp_ipv6: true,
            pre_start: true,
        });
        let mut spec = basic_app_spec(None);
        spec.egress = Some(crate::config::app::EgressSpec {
            allow: Vec::new(),
            allow_franchise: vec!["redis.prod-west".to_string()],
        });

        let err = sup
            .deploy_app("payer", "default", &spec, Instant::now())
            .await
            .expect_err("franchise egress has no implementation yet");

        assert!(matches!(err, BunError::DeployFailed { .. }));
        assert!(sup.list_instances().is_empty());
    }

    // -- GPU admission (D15) --------------------------------------------------

    #[tokio::test]
    async fn gpu_workload_refused_on_node_without_gpu() {
        let mut sup = test_supervisor();
        sup.set_capabilities(PlatformCapabilities {
            gpu_count: 0,
            gpu_enabled: true,
            rootless: false,
            egress: Default::default(),
            dns: Default::default(),
        });
        let mut spec = basic_app_spec(None);
        spec.gpu = Some(1);
        let err = sup
            .deploy_app("trainer", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(matches!(err, BunError::DeployFailed { .. }));
    }

    #[tokio::test]
    async fn gpu_workload_refused_when_gpu_disabled() {
        let mut sup = test_supervisor();
        sup.set_capabilities(PlatformCapabilities {
            gpu_count: 4, // hardware present but disabled by config
            gpu_enabled: false,
            rootless: false,
            egress: Default::default(),
            dns: Default::default(),
        });
        let mut spec = basic_app_spec(None);
        spec.gpu = Some(1);
        let err = sup
            .deploy_app("trainer", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(matches!(err, BunError::DeployFailed { .. }));
    }

    #[tokio::test]
    async fn gpu_workload_refused_even_where_a_gpu_is_detected() {
        // D41: without device passthrough a `gpu = 1` workload would start
        // with no device, and two of them would share one card on paper.
        // Validation refuses it first; this is the agent's second line.
        let mut sup = test_supervisor();
        sup.set_capabilities(PlatformCapabilities {
            gpu_count: 2,
            gpu_enabled: true,
            rootless: false,
            egress: Default::default(),
            dns: Default::default(),
        });
        let mut spec = basic_app_spec(None);
        spec.gpu = Some(1);
        let err = sup
            .deploy_app("trainer", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("aren't supported yet"), "{err}");
    }

    #[tokio::test]
    async fn non_gpu_workload_unaffected_by_gpu_capability() {
        let mut sup = test_supervisor();
        sup.set_capabilities(PlatformCapabilities {
            gpu_count: 0,
            gpu_enabled: false,
            rootless: false,
            egress: Default::default(),
            dns: Default::default(),
        });
        let spec = basic_app_spec(None); // no gpu request
        let ids = sup
            .deploy_app("web", "default", &spec, Instant::now())
            .await
            .expect("a workload requesting no GPU must not be refused");
        assert_eq!(ids.len(), 1);
    }

    // -- rootless resource limits (M22) --------------------------------------

    #[tokio::test]
    async fn rootless_node_refuses_limit_requiring_workload() {
        let mut sup = test_supervisor();
        sup.set_capabilities(PlatformCapabilities {
            gpu_count: 0,
            gpu_enabled: false,
            rootless: true,
            egress: Default::default(),
            dns: Default::default(),
        });
        let mut spec = basic_app_spec(None);
        spec.memory = Some(
            crate::config::types::ResourceRange::parse_memory("128Mi-512Mi").expect("valid range"),
        );
        let err = sup
            .deploy_app("limited", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(
            matches!(err, BunError::DeployFailed { .. }),
            "rootless nodes must refuse cgroup-limit workloads, not silently drop the limit"
        );
    }

    #[tokio::test]
    async fn process_grill_node_refuses_limit_requiring_workload() {
        // M22: the process runtime never enforces cgroup limits. A rootful
        // node without runc falls back to it, so a limit-bearing workload must
        // be refused rather than run unbounded. MockGrill defaults to the
        // process runtime kind.
        let mut sup = test_supervisor();
        let mut spec = basic_app_spec(None);
        spec.memory =
            Some(crate::config::types::ResourceRange::parse_memory("128Mi-512Mi").unwrap());
        let err = sup
            .deploy_app("limited", "default", &spec, Instant::now())
            .await
            .unwrap_err();
        assert!(matches!(err, BunError::DeployFailed { .. }));
        assert_eq!(sup.list_instances().len(), 0, "nothing must be created");
    }

    #[tokio::test]
    async fn runc_node_admits_limit_requiring_workload() {
        // A runc node enforces cgroup limits, so the same workload deploys.
        let grill = MockGrill::new();
        grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let port_allocator = PortAllocator::new(30000, 31000);
        let mut sup = WorkloadSupervisor::new(grill, port_allocator);
        let mut spec = basic_app_spec(None);
        spec.memory =
            Some(crate::config::types::ResourceRange::parse_memory("128Mi-512Mi").unwrap());
        let ids = sup
            .deploy_app("limited", "default", &spec, Instant::now())
            .await
            .expect("a runc node enforces cgroup limits, so this must deploy");
        assert_eq!(ids.len(), 1);
    }

    #[tokio::test]
    async fn rootless_node_runs_unlimited_workload() {
        let mut sup = test_supervisor();
        sup.set_capabilities(PlatformCapabilities {
            gpu_count: 0,
            gpu_enabled: false,
            rootless: true,
            egress: Default::default(),
            dns: Default::default(),
        });
        let spec = basic_app_spec(None); // no cpu/memory limits
        let ids = sup
            .deploy_app("free", "default", &spec, Instant::now())
            .await
            .expect("a workload with no limits is fine on a rootless node");
        assert_eq!(ids.len(), 1);
    }

    #[tokio::test]
    async fn dns_enabled_but_unready_node_refuses_before_workload_creation() {
        let mut sup = test_supervisor();
        sup.set_capabilities(PlatformCapabilities {
            dns: crate::onion::dns::DnsCapability {
                enabled: true,
                ready: false,
                ipv4: true,
                ipv6: false,
                workload_reachable: true,
            },
            ..Default::default()
        });

        let err = sup
            .deploy_app("client", "default", &basic_app_spec(None), Instant::now())
            .await
            .expect_err("an unready resolver must fail admission");

        assert!(matches!(err, BunError::DeployFailed { .. }));
        assert!(sup.list_instances().is_empty());
    }
    #[test]
    fn mixed_admission_keeps_the_host_allowlist_and_limit_refusals() {
        let root = tempfile::tempdir().unwrap();
        let image = MockGrill::new();
        image.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let runtime = crate::grill::mixed::MixedGrill::new(
            image,
            MockGrill::new(),
            root.path().join("routes"),
        );
        let mut sup = WorkloadSupervisor::new(runtime, PortAllocator::new(30000, 31000));
        let mut host = basic_app_spec(None);
        host.image = None;
        host.exec = Some("/bin/sh".into());
        assert!(sup.admit_app("host", &host).is_err());
        sup.set_process_config(crate::config::process_workloads::ProcessWorkloadsConfig {
            allowed_binaries: vec!["/bin/sh".into()],
            mount_isolation: false,
        });
        sup.admit_app("host", &host).unwrap();
        host.memory = Some(crate::config::types::ResourceRange::parse_memory("64Mi").unwrap());
        assert!(
            sup.admit_app("host", &host)
                .unwrap_err()
                .to_string()
                .contains("cannot enforce")
        );
        let mut image = basic_app_spec(None);
        image.memory = host.memory;
        sup.admit_app("image", &image).unwrap();
    }

    /// #1120: a node whose runtime can't share a network namespace (Apple
    /// Container, rootless runc, the process runtime) refuses an app with
    /// sidecars at admission, saying why, and still admits one without.
    #[test]
    fn an_app_with_sidecars_is_refused_where_the_runtime_cant_share_a_network() {
        let grill = MockGrill::new();
        grill.set_runtime_kind(crate::grill::records::RuntimeKind::Apple);
        grill.set_shares_network(false);
        let sup = WorkloadSupervisor::new(grill.clone(), PortAllocator::new(30000, 31000));
        let app: AppSpec =
            toml::from_str("image = \"web:1\"\n[[sidecar]]\nname = \"proxy\"\n").unwrap();

        let error = sup.admit_app("web", &app).unwrap_err().to_string();
        assert!(
            error.contains("sidecars") && error.contains("apple"),
            "{error}"
        );
        sup.admit_app("web", &basic_app_spec(None)).unwrap();

        grill.set_shares_network(true);
        sup.admit_app("web", &app).unwrap();
    }

    /// #3284: a node whose runtime can't stop an app when its workload
    /// owner dies (rootless runc) refuses an app with a standby at
    /// admission, naming its runtime and saying why; one that can admits
    /// it, and an app with no standby is never asked.
    #[test]
    fn an_app_with_a_standby_is_refused_where_the_runtime_cant_enforce_its_lease() {
        let grill = MockGrill::new();
        grill.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        grill.set_enforces_writer_lease(false);
        let sup = WorkloadSupervisor::new(grill.clone(), PortAllocator::new(30000, 31000));

        let error = sup.admit_writer_lease("db", true).unwrap_err().to_string();
        assert!(
            error.contains("standby") && error.contains("runc") && error.contains("owner"),
            "{error}"
        );
        sup.admit_writer_lease("db", false).unwrap();

        grill.set_enforces_writer_lease(true);
        sup.admit_writer_lease("db", true).unwrap();
        assert!(sup.enforces_writer_lease());
    }

    /// #935: a host app's init container that names no image runs its
    /// command on the host, so its binary needs the allowlist as the app's
    /// does. One with its own image is a container and needs no entry.
    #[test]
    fn a_host_apps_init_container_is_refused_when_its_binary_isnt_allowlisted() {
        let root = tempfile::tempdir().unwrap();
        let image = MockGrill::new();
        image.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let runtime = crate::grill::mixed::MixedGrill::new(
            image,
            MockGrill::new(),
            root.path().join("routes"),
        );
        let sup = WorkloadSupervisor::with_process_config(
            runtime,
            PortAllocator::new(30000, 31000),
            crate::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec!["/bin/sh".into()],
                mount_isolation: false,
            },
        );
        let host = |init: &str| {
            crate::config::Config::parse(&format!(
                "[app.host]\nexec='/bin/sh'\n[[app.host.init]]\n{init}"
            ))
            .unwrap()
            .app
            .remove("host")
            .unwrap()
        };

        let error = sup
            .admit_app("host", &host("command = ['/usr/bin/migrate']"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("/usr/bin/migrate") && error.contains("allowlist"),
            "{error}"
        );
        sup.admit_app("host", &host("command = ['/bin/sh', '-c', 'true']"))
            .unwrap();
        sup.admit_app(
            "host",
            &host("image = 'migrate:v2'\ncommand = ['/usr/bin/migrate']"),
        )
        .unwrap();
    }

    /// #634, decision 8: a host app's exec health check runs on the host,
    /// so its binary needs the allowlist as the app's does. A container's
    /// runs in its image and needs no entry.
    #[test]
    fn a_host_apps_exec_health_check_is_refused_when_its_binary_isnt_allowlisted() {
        let root = tempfile::tempdir().unwrap();
        let image = MockGrill::new();
        image.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let runtime = crate::grill::mixed::MixedGrill::new(
            image,
            MockGrill::new(),
            root.path().join("routes"),
        );
        let sup = WorkloadSupervisor::with_process_config(
            runtime,
            PortAllocator::new(30000, 31000),
            crate::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec!["/bin/sh".into()],
                mount_isolation: false,
            },
        );
        let app = |source: &str, command: &str| {
            crate::config::Config::parse(&format!(
                "[app.db]\n{source}\n[app.db.health]\nprotocol = 'exec'\ncommand = {command}"
            ))
            .unwrap()
            .app
            .remove("db")
            .unwrap()
        };

        let error = sup
            .admit_app("db", &app("exec='/bin/sh'", "['/usr/bin/pg_isready']"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("exec health check") && error.contains("/usr/bin/pg_isready"),
            "{error}"
        );
        sup.admit_app("db", &app("exec='/bin/sh'", "['/bin/sh', '-c', 'true']"))
            .unwrap();
        sup.admit_app("db", &app("image='postgres:17'", "['/usr/bin/pg_isready']"))
            .unwrap();
    }

    #[test]
    fn mixed_admission_does_not_promise_container_egress_enforcement_for_host_commands() {
        let root = tempfile::tempdir().unwrap();
        let image = MockGrill::new();
        image.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let runtime = crate::grill::mixed::MixedGrill::new(
            image,
            MockGrill::new(),
            root.path().join("routes"),
        );
        let mut sup = WorkloadSupervisor::with_process_config(
            runtime,
            PortAllocator::new(30000, 31000),
            crate::config::process_workloads::ProcessWorkloadsConfig {
                allowed_binaries: vec!["/bin/sh".into()],
                mount_isolation: false,
            },
        );
        sup.set_capabilities(PlatformCapabilities {
            egress: crate::sesame::egress::EgressEnforcementCapability {
                connect_ipv4: true,
                connect_ipv6: true,
                udp_ipv4: true,
                udp_ipv6: true,
                pre_start: true,
            },
            ..Default::default()
        });
        let mut host = crate::config::Config::parse(
            "[app.host]\nexec='/bin/sh'\n[app.host.egress]\nallow=['example.com:443']",
        )
        .unwrap()
        .app
        .remove("host")
        .unwrap();
        assert!(sup.admit_app("host", &host).is_err());
        host.exec = None;
        host.image = Some("fixture:v1".into());
        sup.admit_app("image", &host).unwrap();
    }

    /// #914: the leader places image apps only on nodes that say they run
    /// containers. A process runtime doesn't; runc, Apple Container and the
    /// mixed runtime do.
    #[test]
    fn a_node_runs_containers_only_when_its_runtime_does() {
        let root = tempfile::tempdir().unwrap();
        let process = WorkloadSupervisor::new(MockGrill::new(), PortAllocator::new(30000, 31000));
        assert!(!process.runs_containers());

        let runc = MockGrill::new();
        runc.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let runc = WorkloadSupervisor::new(runc, PortAllocator::new(30000, 31000));
        assert!(runc.runs_containers());

        let image = MockGrill::new();
        image.set_runtime_kind(crate::grill::records::RuntimeKind::Runc);
        let mixed = crate::grill::mixed::MixedGrill::new(
            image,
            MockGrill::new(),
            root.path().join("routes"),
        );
        let mixed = WorkloadSupervisor::new(mixed, PortAllocator::new(30000, 31000));
        assert!(mixed.runs_containers());
    }
}
