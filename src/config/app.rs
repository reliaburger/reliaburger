/// App specification — a long-running containerised workload.
///
/// An App replaces seven Kubernetes resource types (Deployment, Service,
/// Ingress, HPA, ConfigMap, Secret, PersistentVolumeClaim) with a single
/// flat definition.
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::meat::types::PlacementStrategy;

use super::types::{
    ConfigFileSpec, EnvValue, MAX_REPLICAS, PidsLimit, Replicas, ResourceRange, VolumeSpec,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSpec {
    /// OCI image reference. Required for container workloads.
    /// Ignored by ProcessGrill (which runs `command` as an OS process).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Command and arguments to run inside the container.
    /// For ProcessGrill, this is the process that gets spawned.
    /// For runc/Apple Container, this overrides the image entrypoint
    /// (and, like Kubernetes, drops the image's `Cmd`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Arguments that replace the image's `Cmd`, keeping its `Entrypoint`
    /// unless `command` is also set (Kubernetes `args`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Working directory inside the container. Defaults to the image's
    /// `WorkingDir`, or `/`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<PathBuf>,
    /// User id to run as inside the container, replacing the image's
    /// `User` (Kubernetes `runAsUser`). Container ids live in a user
    /// namespace, so 0 is never root on the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<u32>,
    /// Group id to run as inside the container (Kubernetes `runAsGroup`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_as_group: Option<u32>,
    /// Host binary path (Phase 8: process workloads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec: Option<PathBuf>,
    /// Inline script content (Phase 8: process workloads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// Replica count or daemon mode.
    #[serde(default)]
    pub replicas: Replicas,
    /// The cluster-wide ordinals of the replicas one node runs, which the
    /// leader assigned in its placements (#398). Only the placement
    /// reconciler sets it, on the share of the app it hands its own agent;
    /// a config file can't, and a standalone node leaves it unset and
    /// numbers its replicas from 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinals: Option<Vec<u32>>,
    /// Container-internal port.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Health check configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthSpec>,
    /// Memory request-limit range, e.g. "128Mi-512Mi".
    #[serde(
        default,
        with = "super::types::memory_range",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory: Option<ResourceRange>,
    /// CPU request-limit range, e.g. "100m-500m" or "0.5-2" (bare numbers are cores).
    #[serde(
        default,
        with = "super::types::cpu_range",
        skip_serializing_if = "Option::is_none"
    )]
    pub cpu: Option<ResourceRange>,
    /// Most processes and threads the container may hold at once, its
    /// cgroup's `pids.max` (#2386). An image app gets
    /// [`crate::grill::oci::DEFAULT_CONTAINER_PIDS`] when unset; a host
    /// (`exec` or `script`) app can't set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<PidsLimit>,
    /// Number of GPUs required.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<u32>,
    /// Environment variables (plain or encrypted).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
    /// Configuration files injected into the container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_file: Vec<ConfigFileSpec>,
    /// Persistent volumes mounted into the container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeSpec>,
    /// Init containers run before the main container starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub init: Vec<InitContainerSpec>,
    /// Sidecars: containers that run beside each instance for its whole
    /// life, in its network namespace (#1120). They start after the init
    /// containers and before the app, and stop after it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sidecar: Vec<SidecarSpec>,
    /// Ingress configuration for external traffic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingress: Option<IngressSpec>,
    /// Placement constraints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<PlacementSpec>,
    /// Deploy strategy configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy: Option<DeploySpec>,
    /// The signal that asks an instance to stop, such as `"SIGINT"`.
    /// SIGTERM when unset (#1121).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<crate::grill::stop::StopSignal>,
    /// How long an instance gets to exit after its stop signal before it's
    /// killed, such as `"45s"`. Unset keeps the deploy's `drain_timeout` for
    /// a deploy and the node's stop grace otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace: Option<crate::grill::stop::StopDuration>,
    /// A command run inside each instance before its stop signal, as
    /// `relish exec` runs one. Its failure never prevents the stop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_stop: Vec<String>,
    /// How long `pre_stop` may run. 30 s when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_stop_timeout: Option<crate::grill::stop::StopDuration>,
    /// `[app.x.runtime]`: added capabilities, namespaced sysctls and host
    /// devices (#1122). Each use needs the node's `[runtime]` allowlist,
    /// which is empty by default, and, from a token with a `[permission]`
    /// block, a `host-exec` grant. Permissions are opt-in, so a token with
    /// no block passes the token gate on its role and scope alone, as it
    /// does for `exec`, `script` and host-path sources
    /// (`sesame::auth::authorize_permission`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<crate::grill::knobs::RuntimeKnobs>,
    /// Ingress firewall rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub firewall: Option<FirewallSpec>,
    /// Egress allowlist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub egress: Option<EgressSpec>,
    /// Autoscaling configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autoscale: Option<AutoscaleSpec>,
    /// Prometheus metrics the node should scrape from each instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<MetricsSpec>,
    /// Namespace this app belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The template and `[use.*]` that made this app, when one did
    /// (#1124). The compiler writes it; it changes nothing about how the
    /// app runs. It isn't a trust signal (#1430): a manifest can declare a
    /// template of any name, or set this field by hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<super::template::Provenance>,
    /// The API token that manages this app, when a controller does (#1125).
    /// `relish apply` and GitOps leave an owned app alone; only that token
    /// or an admin changes it (`council::owner` has the rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// When an approved `restart` proposal last asked for every instance
    /// to be replaced, in Unix milliseconds on the leader's clock (#1682),
    /// as `kubectl rollout restart` stamps an annotation. It's part of the
    /// rollout fingerprint, so a new stamp rolls every instance node by
    /// node through the app's health checks. A write without one keeps the
    /// stored stamp, so applying the same file after a restart doesn't
    /// restart the app again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarted_at: Option<u64>,
    /// Fill this app's managed volumes from archives before it first
    /// starts (#632). Only a recovery rehearsal's scratch copy carries it,
    /// in a test lease's `rbtest-*` namespace: the council refuses it on
    /// any other app, so it can never write over a live volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_from: Option<RestoreFrom>,
    /// `[app.x.standby]` (#2114): a second node keeps a recent copy of the
    /// app's managed volumes, no older than the window it states. The
    /// leader picks the node and the home node sends the copies. A node's
    /// share of the app and its rollout version keep only that it has one
    /// ([`crate::standby::StandbySpec::protection_marker`]): declaring or
    /// removing it rolls each replica once, changing its window doesn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby: Option<crate::standby::StandbySpec>,
}

/// Where a rehearsal's scratch copy takes its volumes from (#632): the
/// object store, the app the archives were taken of, and one archive per
/// managed volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreFrom {
    /// The store's URL (`file://`, `s3://` or `gs://`).
    pub from: String,
    /// The namespace of the app the archives were taken of.
    pub namespace: String,
    /// That app's name.
    pub app: String,
    /// One archive per managed volume.
    pub archives: Vec<RestoreFromArchive>,
}

/// One volume's archive in a [`RestoreFrom`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreFromArchive {
    /// The volume's mount path, as the app declares it.
    pub volume: String,
    /// The archive's manifest key in the store.
    pub manifest: String,
}

impl AppSpec {
    /// Whether this is a host app: an `exec` or `script` that runs on the
    /// node itself, in the node's own network, rather than in a container.
    /// It listens on its `port` there, with nothing mapped in front of it.
    pub fn runs_on_host(&self) -> bool {
        self.exec.is_some() || self.script.is_some()
    }

    /// Whether this app needs a node that enforces network policy in the
    /// kernel: an egress allowlist, or `allow_from` grants across namespaces.
    /// Placement keeps such an app off nodes that would refuse it.
    pub fn requires_network_policy(&self) -> bool {
        self.egress
            .as_ref()
            .is_some_and(|egress| !egress.allow.is_empty())
            || self
                .firewall
                .as_ref()
                .is_some_and(|firewall| !firewall.allow_from.is_empty())
    }

    /// The ordinals this node's replicas take: the ones the leader assigned,
    /// or `0..replicas` on a standalone node. A daemon set runs one replica
    /// per node, so without an assignment it is ordinal 0.
    pub fn replica_ordinals(&self) -> Vec<u32> {
        if let Some(ordinals) = &self.ordinals {
            return ordinals.clone();
        }
        match self.replicas {
            Replicas::Fixed(count) => (0..count).collect(),
            Replicas::DaemonSet => vec![0],
        }
    }

    /// Why this app's replica count can't be set to `replicas` by hand, or
    /// `None` when it can. `relish scale` and an agent's scale proposal
    /// share this rule, so they refuse the same things.
    pub fn scale_refusal(&self, replicas: u32) -> Option<ScaleRefusal> {
        if replicas == 0 {
            Some(ScaleRefusal::ToZero)
        } else if self.autoscale.is_some() {
            Some(ScaleRefusal::Autoscaled)
        } else if self.replicas == Replicas::DaemonSet {
            Some(ScaleRefusal::DaemonSet)
        } else if replicas > MAX_REPLICAS {
            Some(ScaleRefusal::TooMany)
        } else {
            None
        }
    }

    /// Every explicitly declared main, init or sidecar image; omitted init
    /// and sidecar images inherit the main image.
    pub fn image_references(&self) -> impl Iterator<Item = &str> {
        self.image
            .iter()
            .map(String::as_str)
            .chain(self.init.iter().filter_map(|init| init.image.as_deref()))
            .chain(
                self.sidecar
                    .iter()
                    .filter_map(|sidecar| sidecar.image.as_deref()),
            )
    }

    /// Every host path this app bind-mounts from the node: each volume and
    /// config-file `source`. Managed volumes and inline config files have none.
    pub fn host_path_sources(&self) -> impl Iterator<Item = &std::path::Path> {
        self.volumes
            .iter()
            .filter_map(|volume| volume.source.as_deref())
            .chain(
                self.config_file
                    .iter()
                    .filter_map(|file| file.source.as_deref().map(std::path::Path::new)),
            )
    }

    /// Whether deploying this app touches the host directly, so it needs the
    /// `host-exec` permission as well as `deploy`: a host binary, an inline
    /// script, a host-path `source`, or a runtime knob.
    pub fn needs_host_access(&self) -> bool {
        self.exec.is_some()
            || self.script.is_some()
            || self.host_path_sources().next().is_some()
            || self.runtime_knob_uses().next().is_some()
    }

    /// Every runtime knob this app asks for in `[app.x.runtime]` (#1122).
    pub fn runtime_knob_uses(&self) -> impl Iterator<Item = crate::grill::knobs::KnobUse> + '_ {
        self.runtime.iter().flat_map(|knobs| knobs.uses())
    }

    /// Where to scrape this app's Prometheus metrics inside each instance:
    /// `(port, path)`. `None` when the app declares no `metrics` block, or
    /// declares one with no port of its own and no app port to fall back on
    /// (validation rejects that case).
    pub fn metrics_endpoint(&self) -> Option<(u16, &str)> {
        let metrics = self.metrics.as_ref()?;
        let port = metrics.port.or(self.port)?;
        Some((port, metrics.path.as_str()))
    }
}

// ---------------------------------------------------------------------------
// Sub-specs
// ---------------------------------------------------------------------------

/// A Prometheus `/metrics` endpoint every instance serves.
///
/// `metrics = {}` scrapes `/metrics` on the app's own port; both fields
/// can be overridden, e.g. `metrics = { port = 9797 }` for an app with a
/// separate metrics listener. The node running each instance scrapes it
/// directly, so the port needn't be published or routed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsSpec {
    /// Port the metrics endpoint listens on. Defaults to the app's `port`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// HTTP path of the endpoint. Defaults to `/metrics`.
    #[serde(default = "default_metrics_path")]
    pub path: String,
}

impl Default for MetricsSpec {
    fn default() -> Self {
        Self {
            port: None,
            path: default_metrics_path(),
        }
    }
}

/// The conventional Prometheus exposition path.
pub fn default_metrics_path() -> String {
    "/metrics".to_string()
}

/// Health check configuration.
///
/// One check decides three things (#634): when a new instance has finished
/// starting, when an instance may receive traffic, and when a failing
/// instance is restarted. `protocol` says how it probes; `path` is required
/// for `http` and `https` and refused for the others, `command` is required
/// for `exec` and refused for the others. Everything else has a default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthSpec {
    /// HTTP path to probe, e.g. "/healthz". `http` and `https` only.
    pub path: Option<String>,
    /// Port to probe. Defaults to the app's declared port.
    pub port: Option<u16>,
    /// How the check probes: `http` (the default), `https`, `tcp` or `exec`.
    #[serde(default)]
    pub protocol: HealthProtocol,
    /// The command an `exec` check runs inside the instance; exit status 0
    /// passes. `exec` only.
    pub command: Option<Vec<String>>,
    /// Probe interval in seconds. Default: 10.
    pub interval: Option<u64>,
    /// Probe timeout in seconds, at most `interval`. Default: 5, or the
    /// interval when that's shorter.
    pub timeout: Option<u64>,
    /// Consecutive failures before a ready instance stops receiving
    /// traffic. Default: 3.
    pub threshold_unhealthy: Option<u32>,
    /// Consecutive passes before an instance receives traffic, at the end
    /// of its startup or again after it was not ready. Default: 1.
    pub threshold_healthy: Option<u32>,
    /// Seconds to wait before first probe. Default: 0.
    pub initial_delay: Option<u64>,
    /// Seconds a new instance has to pass its first check. Failures before
    /// then neither withdraw nor restart it; if it hasn't passed by then
    /// it's given up and marked failed. Default: 300.
    pub startup_timeout: Option<u64>,
    /// Seconds an instance may stay not ready before it's restarted; only
    /// a return to ready (`threshold_healthy` passes) resets the clock.
    /// Default: 60, or the interval when that's longer.
    pub restart_after: Option<u64>,
    /// Whether a failing check ever restarts the instance. `false`
    /// withdraws it from traffic and leaves it running. Default: true.
    pub restart: Option<bool>,
}

/// How a health check probes an instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HealthProtocol {
    /// `GET` on `path`; a 2xx answer passes.
    #[default]
    Http,
    /// `GET` on `path` over TLS, certificate unchecked; a 2xx answer passes.
    Https,
    /// A TCP connect to the port; an accepted connection passes.
    Tcp,
    /// A command run inside the instance; exit status 0 passes.
    Exec,
}

impl fmt::Display for HealthProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HealthProtocol::Http => write!(f, "http"),
            HealthProtocol::Https => write!(f, "https"),
            HealthProtocol::Tcp => write!(f, "tcp"),
            HealthProtocol::Exec => write!(f, "exec"),
        }
    }
}

impl Serialize for HealthProtocol {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for HealthProtocol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "http" => Ok(HealthProtocol::Http),
            "https" => Ok(HealthProtocol::Https),
            "tcp" => Ok(HealthProtocol::Tcp),
            "exec" => Ok(HealthProtocol::Exec),
            other => Err(serde::de::Error::custom(format!(
                "invalid health protocol {other:?}: expected \"http\", \"https\", \"tcp\" or \"exec\""
            ))),
        }
    }
}

/// Init container that runs before the main container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitContainerSpec {
    /// Image to use. If omitted, inherits the parent app's image.
    pub image: Option<String>,
    /// Command and arguments.
    #[serde(default)]
    pub command: Vec<String>,
    /// Variables set on top of the app's environment, which the init
    /// container inherits: plain values and `PROVIDER[...]` references
    /// (#1498). An encrypted value belongs in the app's `env`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
}

/// A sidecar: a container that runs beside each instance of its app (#1120).
///
/// It joins the instance's network namespace, so the two reach each other
/// on `localhost`. It mounts the app's volumes and config files and gets
/// the app's environment, with its own `env` on top. It starts after the
/// app's init containers and before the app, stops after the app, and is
/// restarted on its own when it exits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SidecarSpec {
    /// Names the sidecar within its app, such as `"proxy"`. A DNS label.
    pub name: String,
    /// Image to run. If omitted, runs the app's own image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Replaces the image's `Entrypoint`, as an app's `command` does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Replaces the image's `Cmd`, as an app's `args` does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Variables set on top of the app's environment: plain values and
    /// `PROVIDER[...]` references. An encrypted value belongs in the app's
    /// `env`, which the sidecar inherits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
    /// Memory request-limit range. The request adds to the app's when it's
    /// placed.
    #[serde(
        default,
        with = "super::types::memory_range",
        skip_serializing_if = "Option::is_none"
    )]
    pub memory: Option<ResourceRange>,
    /// CPU request-limit range. The request adds to the app's when it's
    /// placed.
    #[serde(
        default,
        with = "super::types::cpu_range",
        skip_serializing_if = "Option::is_none"
    )]
    pub cpu: Option<ResourceRange>,
    /// Most processes and threads the sidecar may hold, in its own cgroup.
    /// [`crate::grill::oci::DEFAULT_CONTAINER_PIDS`] when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<PidsLimit>,
    /// The signal that asks the sidecar to stop, such as `"SIGQUIT"`
    /// (#1315). Its image's `STOPSIGNAL`, then SIGTERM, when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<crate::grill::stop::StopSignal>,
    /// How long the sidecar gets to exit after its stop signal before it's
    /// killed, such as `"30s"`. Unset, it gets the grace its app's caller
    /// gives: the deploy's `drain_timeout` or the node's stop grace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace: Option<crate::grill::stop::StopDuration>,
    /// A command run inside the sidecar before its stop signal, once its
    /// app has exited. Its failure never prevents the stop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_stop: Vec<String>,
    /// How long `pre_stop` may run. 30 s when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_stop_timeout: Option<crate::grill::stop::StopDuration>,
    /// A health check of its own (#1315), written as an app's `[health]`.
    /// Its app starts only once it has passed, and it's restarted on its
    /// own once it has failed for `restart_after`. A network check names
    /// its `port`: a sidecar has none of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthSpec>,
}

/// Ingress configuration for external traffic routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngressSpec {
    /// Hostname for routing, e.g. "myapp.com".
    pub host: String,
    /// URL path prefix. Default: "/".
    pub path: Option<String>,
    /// TLS mode: `"cluster"`, `"explicit"`, `"acme"` or `"none"`.
    ///
    /// `"acme"` needs the cluster to have an ACME contact (`[ingress]
    /// acme_contact` on a node); `relish apply` refuses it otherwise.
    pub tls: Option<String>,
    /// Enable WebSocket upgrade support.
    pub websocket: Option<bool>,
    /// Rate limit: requests per second.
    pub rate_limit_rps: Option<u32>,
    /// Rate limit: burst size.
    pub rate_limit_burst: Option<u32>,
    /// How long the backend may send nothing, before its first byte or
    /// between two chunks, before Wrapper gives up on it, e.g. `"10m"`.
    /// [`crate::wrapper::routing::DEFAULT_IDLE_TIMEOUT`] when unset, at most
    /// [`crate::wrapper::routing::MAX_IDLE_TIMEOUT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<String>,
    /// Largest request body this route accepts, e.g. `"512Mi"`; a larger one
    /// gets 413. The node's `[ingress] max_request_body_bytes` when unset,
    /// and never more than it: a node serves a larger value with its own
    /// cap and records a warning event. A body past the first MiB streams
    /// to the backend instead of being held whole, so the limit costs no
    /// memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_body: Option<String>,
}

/// Placement constraints for scheduling, and the app's resilience goals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementSpec {
    /// Hard constraints — app only schedules on nodes matching all labels.
    /// Format: "key=value" strings.
    #[serde(default)]
    pub required: Vec<String>,
    /// Soft constraints — scheduler prefers matching nodes.
    #[serde(default)]
    pub preferred: Vec<String>,
    /// Emptiest node first (`"spread"`, the default) or fullest first
    /// (`"pack"`), among nodes running as few of the app's replicas (#2859).
    #[serde(default, skip_serializing_if = "PlacementStrategy::is_spread")]
    pub strategy: PlacementStrategy,
    /// A resilience goal (#631): when any one node dies, the app keeps
    /// serving and the surviving nodes can take replacements for what ran
    /// there. `relish inspect` and `relish wtf` say whether it holds today.
    /// It's a goal the assessment checks, never a constraint the scheduler
    /// places by.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub survive_node_loss: bool,
    /// A resilience goal (#631): the app's replicas span at least two values
    /// of this node label key, such as `zone`, and it keeps serving and is
    /// restored when every node with any one value dies. A node without the
    /// label makes the goal unknown, never a zone of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread_across: Option<String>,
}

impl AppSpec {
    /// Take out the resilience goals (#631), and a `[placement]` table they
    /// leave empty. A goal is checked by the assessment, never run with, so
    /// a rollout's version and a node's share of the app leave it out:
    /// declaring one restarts nothing.
    pub fn clear_resilience_goals(&mut self) {
        if let Some(placement) = &mut self.placement {
            placement.survive_node_loss = false;
            placement.spread_across = None;
        }
        if self.placement.as_ref() == Some(&PlacementSpec::default()) {
            self.placement = None;
        }
    }
}

/// Deploy strategy configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploySpec {
    /// Strategy: `"rolling"` or `"blue-green"`. Anything else is refused
    /// when the config is parsed, rather than quietly rolling.
    pub strategy: Option<crate::meat::deploy_types::DeployStrategy>,
    /// Max instances above target during rollout.
    pub max_surge: Option<u32>,
    /// Max instances below target during rollout.
    pub max_unavailable: Option<u32>,
    /// Connection drain timeout, e.g. "30s".
    pub drain_timeout: Option<String>,
    /// Time to wait for health checks after start, e.g. "60s".
    pub health_timeout: Option<String>,
    /// Revert on health check failure.
    pub auto_rollback: Option<bool>,
    /// Give up on a new instance after this many failed probes in a row,
    /// instead of waiting out `health_timeout`. Off unless it's set: a slow
    /// starter's first probes fail too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_failed_probes: Option<u32>,
}

/// Ingress firewall rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FirewallSpec {
    /// App names allowed to connect to this app.
    #[serde(default)]
    pub allow_from: Vec<String>,
}

/// Egress allowlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressSpec {
    /// External destinations allowed, e.g. "api.stripe.com:443".
    #[serde(default)]
    pub allow: Vec<String>,
    /// Cross-cluster destinations, e.g. "redis.prod-west".
    #[serde(default)]
    pub allow_franchise: Vec<String>,
}

/// Autoscaling configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoscaleSpec {
    /// Metric to scale on, e.g. "cpu" or "memory".
    pub metric: String,
    /// Target utilisation, e.g. "70%".
    pub target: String,
    /// Minimum replica count.
    pub min: u32,
    /// Maximum replica count.
    pub max: u32,
    /// Window over which to average the metric (default "5m").
    #[serde(default)]
    pub evaluation_window: Option<String>,
    /// Minimum time between scale events (default "3m").
    #[serde(default)]
    pub cooldown: Option<String>,
    /// Scale-down hysteresis factor (default 0.8).
    /// Only scale down when metric < target * this value.
    #[serde(default)]
    pub scale_down_threshold: Option<f64>,
}

/// Why an app's replica count can't be set by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleRefusal {
    /// Zero replicas is `relish stop`, which keeps the count to start with
    /// again; a spec's `replicas` is at least 1.
    ToZero,
    /// The autoscaler owns the count, between its `[autoscale]` bounds.
    Autoscaled,
    /// It runs one replica on every node, so there's no count to set.
    DaemonSet,
    /// The count is above [`MAX_REPLICAS`].
    TooMany,
}

impl ScaleRefusal {
    /// The refusal's name, as a proposal's guardrail `rule` spells it.
    pub fn rule(self) -> &'static str {
        match self {
            ScaleRefusal::ToZero => "scale_to_zero",
            ScaleRefusal::Autoscaled => "autoscaled",
            ScaleRefusal::DaemonSet => "daemon",
            ScaleRefusal::TooMany => "too_many_replicas",
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_app(toml_str: &str) -> AppSpec {
        // Wrap in [app.test] table for top-level parsing,
        // or parse directly as an AppSpec
        toml::from_str(toml_str).unwrap()
    }

    #[test]
    fn an_app_and_a_sidecar_take_a_pids_limit_from_one_to_the_maximum() {
        use crate::config::types::PidsLimit;
        let app =
            parse_app("image = \"web:v1\"\npids = 512\n[[sidecar]]\nname = \"proxy\"\npids = 64");
        assert_eq!(app.pids.map(PidsLimit::get), Some(512));
        assert_eq!(app.sidecar[0].pids.map(PidsLimit::get), Some(64));
        assert_eq!(parse_app("image = \"web:v1\"").pids, None);
        for refused in ["0", "32769", "-1", "\"many\""] {
            assert!(
                toml::from_str::<AppSpec>(&format!("image = \"web:v1\"\npids = {refused}"))
                    .is_err(),
                "pids = {refused} was accepted"
            );
        }
        // Absent stays absent on the wire.
        let json = serde_json::to_string(&parse_app("image = \"web:v1\"")).unwrap();
        assert!(!json.contains("pids"), "{json}");
    }

    #[test]
    fn a_fixed_count_scales_to_any_positive_number() {
        let app = parse_app("image = \"web:v1\"\nreplicas = 2");
        assert_eq!(app.scale_refusal(1), None);
        assert_eq!(app.scale_refusal(40), None);
        assert_eq!(app.scale_refusal(MAX_REPLICAS), None);
    }

    #[test]
    fn a_count_above_the_limit_is_refused() {
        // One typo in `relish scale` must not make every leader in turn
        // plan billions of replicas (#2368).
        let app = parse_app("image = \"web:v1\"\nreplicas = 2");
        assert_eq!(app.scale_refusal(u32::MAX), Some(ScaleRefusal::TooMany));
        assert_eq!(
            app.scale_refusal(MAX_REPLICAS + 1),
            Some(ScaleRefusal::TooMany)
        );
    }

    #[test]
    fn scaling_to_zero_is_refused_because_zero_is_stop() {
        let app = parse_app("image = \"web:v1\"");
        assert_eq!(app.scale_refusal(0), Some(ScaleRefusal::ToZero));
    }

    #[test]
    fn an_autoscaled_app_and_a_daemon_set_refuse_a_count() {
        let autoscaled = parse_app(
            "image = \"web:v1\"\n[autoscale]\nmetric = \"cpu\"\ntarget = \"70%\"\nmin = 2\nmax = 8",
        );
        assert_eq!(autoscaled.scale_refusal(3), Some(ScaleRefusal::Autoscaled));
        let daemon = parse_app("image = \"agent:v1\"\nreplicas = \"*\"");
        assert_eq!(daemon.scale_refusal(3), Some(ScaleRefusal::DaemonSet));
    }

    #[test]
    fn empty_metrics_block_scrapes_the_app_port_at_slash_metrics() {
        let app = parse_app(
            r#"
            image = "myapp:v1"
            port = 8080
            metrics = {}
            "#,
        );
        assert_eq!(app.metrics, Some(MetricsSpec::default()));
        assert_eq!(app.metrics_endpoint(), Some((8080, "/metrics")));
    }

    #[test]
    fn metrics_port_and_path_override_the_defaults() {
        let app = parse_app(
            r#"
            image = "myapp:v1"
            port = 9898
            metrics = { port = 9797, path = "/prom" }
            "#,
        );
        assert_eq!(app.metrics_endpoint(), Some((9797, "/prom")));
    }

    #[test]
    fn an_app_without_a_metrics_block_is_not_scraped() {
        let app = parse_app(
            r#"
            image = "myapp:v1"
            port = 8080
            "#,
        );
        assert_eq!(app.metrics_endpoint(), None);
    }

    #[test]
    fn metrics_block_rejects_unknown_fields() {
        let result: Result<AppSpec, _> = toml::from_str(
            r#"
            image = "myapp:v1"
            metrics = { port = 9797, interval = 5 }
            "#,
        );
        assert!(result.is_err());
    }

    #[test]
    fn parse_minimal_app() {
        let app = parse_app(r#"image = "myapp:v1""#);
        assert_eq!(app.image.as_deref(), Some("myapp:v1"));
        assert_eq!(app.replicas, Replicas::default());
        assert!(app.port.is_none());
        assert!(app.health.is_none());
        assert!(app.memory.is_none());
        assert!(app.cpu.is_none());
        assert!(app.env.is_empty());
        assert!(app.config_file.is_empty());
        assert!(app.init.is_empty());
    }

    #[test]
    fn parse_app_with_all_fields() {
        let toml_str = r#"
            image = "myapp:v1.4.2"
            replicas = 3
            port = 8080
            memory = "128Mi-512Mi"
            cpu = "100m-500m"
            gpu = 1
            namespace = "backend"

            [health]
            path = "/healthz"
            port = 8081
            protocol = "https"
            interval = 15
            timeout = 3
            threshold_unhealthy = 5
            threshold_healthy = 2
            initial_delay = 10

            [env]
            NODE_ENV = "production"
            SECRET = "ENC[AGE:abc123]"

            [[config_file]]
            path = "/etc/app/config.yaml"
            content = "key: value"

            [[volumes]]
            path = "/data"
            size = "10Gi"

            [[init]]
            image = "migration:v1"
            command = ["npm", "run", "migrate"]

            [ingress]
            host = "myapp.com"
            tls = "auto"

            [placement]
            required = ["region=us-east"]
            preferred = ["ssd=true"]

            [deploy]
            strategy = "rolling"
            max_surge = 1
            max_unavailable = 1
            auto_rollback = true

            [firewall]
            allow_from = ["api", "worker"]

            [egress]
            allow = ["api.stripe.com:443"]

            [autoscale]
            metric = "cpu"
            target = "70%"
            min = 2
            max = 10
        "#;
        let app = parse_app(toml_str);
        assert_eq!(app.image.as_deref(), Some("myapp:v1.4.2"));
        assert_eq!(app.replicas, Replicas::Fixed(3));
        assert_eq!(app.port, Some(8080));
        assert_eq!(app.gpu, Some(1));
        assert_eq!(app.namespace.as_deref(), Some("backend"));

        // Health
        let h = app.health.as_ref().unwrap();
        assert_eq!(h.path.as_deref(), Some("/healthz"));
        assert_eq!(h.port, Some(8081));
        assert_eq!(h.protocol, HealthProtocol::Https);
        assert_eq!(h.interval, Some(15));
        assert_eq!(h.timeout, Some(3));
        assert_eq!(h.threshold_unhealthy, Some(5));
        assert_eq!(h.threshold_healthy, Some(2));
        assert_eq!(h.initial_delay, Some(10));

        // Env
        assert_eq!(app.env.len(), 2);
        assert_eq!(
            app.env.get("NODE_ENV"),
            Some(&EnvValue::Plain("production".to_string()))
        );
        assert!(app.env.get("SECRET").unwrap().is_encrypted());

        // Config file
        assert_eq!(app.config_file.len(), 1);
        assert_eq!(app.config_file[0].content.as_deref(), Some("key: value"));

        // Volumes
        assert_eq!(app.volumes.len(), 1);
        assert_eq!(app.volumes[0].size.as_deref(), Some("10Gi"));

        // Init containers
        assert_eq!(app.init.len(), 1);
        assert_eq!(app.init[0].image.as_deref(), Some("migration:v1"));

        // Ingress
        assert_eq!(app.ingress.as_ref().unwrap().host, "myapp.com");

        // Placement
        assert_eq!(
            app.placement.as_ref().unwrap().required,
            vec!["region=us-east"]
        );

        // Deploy
        assert_eq!(app.deploy.as_ref().unwrap().auto_rollback, Some(true));

        // Firewall
        assert_eq!(
            app.firewall.as_ref().unwrap().allow_from,
            vec!["api", "worker"]
        );

        // Egress
        assert_eq!(
            app.egress.as_ref().unwrap().allow,
            vec!["api.stripe.com:443"]
        );

        // Autoscale
        let auto = app.autoscale.as_ref().unwrap();
        assert_eq!(auto.metric, "cpu");
        assert_eq!(auto.min, 2);
        assert_eq!(auto.max, 10);
    }

    #[test]
    fn parse_app_with_daemon_replicas() {
        let app = parse_app(
            r#"
            image = "monitoring:v1"
            replicas = "*"
        "#,
        );
        assert_eq!(app.replicas, Replicas::DaemonSet);
    }

    #[test]
    fn parse_app_with_resource_ranges() {
        let app = parse_app(
            r#"
            image = "myapp:v1"
            cpu = "100m-500m"
            memory = "128Mi-512Mi"
        "#,
        );
        let cpu = app.cpu.unwrap();
        assert_eq!(cpu.request, 100);
        assert_eq!(cpu.limit, 500);
        let mem = app.memory.unwrap();
        assert_eq!(mem.request, 128 * 1024 * 1024);
        assert_eq!(mem.limit, 512 * 1024 * 1024);
    }

    #[test]
    fn parse_app_with_env_mixed() {
        let app = parse_app(
            r#"
            image = "myapp:v1"

            [env]
            PLAIN = "hello"
            ENCRYPTED = "ENC[AGE:secret]"
        "#,
        );
        assert_eq!(
            app.env.get("PLAIN"),
            Some(&EnvValue::Plain("hello".to_string()))
        );
        assert!(app.env.get("ENCRYPTED").unwrap().is_encrypted());
    }

    #[test]
    fn parse_app_with_config_file_inline() {
        let app = parse_app(
            r#"
            image = "nginx:latest"

            [[config_file]]
            path = "/etc/nginx/nginx.conf"
            content = "worker_processes auto;"
        "#,
        );
        assert_eq!(app.config_file.len(), 1);
        assert_eq!(
            app.config_file[0].content.as_deref(),
            Some("worker_processes auto;")
        );
        assert!(app.config_file[0].source.is_none());
    }

    #[test]
    fn parse_app_with_config_file_source() {
        let app = parse_app(
            r#"
            image = "myapp:v1"

            [[config_file]]
            path = "/etc/app/config.yaml"
            source = "configs/production.yaml"
        "#,
        );
        assert_eq!(app.config_file.len(), 1);
        assert!(app.config_file[0].content.is_none());
        assert_eq!(
            app.config_file[0].source.as_deref(),
            Some("configs/production.yaml")
        );
    }

    #[test]
    fn parse_app_with_init_containers() {
        let app = parse_app(
            r#"
            image = "myapp:v1"

            [[init]]
            image = "migration:v1"
            command = ["npm", "run", "migrate"]

            [[init]]
            command = ["echo", "ready"]
        "#,
        );
        assert_eq!(app.init.len(), 2);
        assert_eq!(app.init[0].image.as_deref(), Some("migration:v1"));
        assert!(app.init[1].image.is_none());
    }

    /// #1498: an init container takes an `env` of its own, as a sidecar
    /// does: plain values and `PROVIDER[...]` references, on top of the
    /// app's. Without one it has none, and serialises without the key.
    #[test]
    fn parse_init_container_env() {
        let app = parse_app(
            r#"
            image = "loadgen:v1"

            [[init]]
            command = ["/bin/sh", "-c", "wait-for $FRONTEND_ADDR"]
            env = { FRONTEND_ADDR = "frontend:80", TOKEN = "PROVIDER[vault:loadgen/token]" }

            [[init]]
            command = ["true"]
        "#,
        );
        assert_eq!(
            app.init[0].env.get("FRONTEND_ADDR"),
            Some(&EnvValue::Plain("frontend:80".to_string()))
        );
        assert!(app.init[0].env.get("TOKEN").unwrap().is_provider());
        assert!(app.init[1].env.is_empty());

        let written = toml::to_string(&app.init[1]).unwrap();
        assert!(!written.contains("env"), "{written}");
        let round_trip: InitContainerSpec =
            toml::from_str(&toml::to_string(&app.init[0]).unwrap()).unwrap();
        assert_eq!(round_trip, app.init[0]);
    }

    #[test]
    fn parse_app_with_sidecars() {
        let app = parse_app(
            r#"
            image = "myapp:v1"

            [[sidecar]]
            name = "proxy"
            image = "envoyproxy/envoy:v1.31"
            args = ["-c", "/etc/envoy.yaml"]
            memory = "64Mi-128Mi"
            cpu = "50m-200m"
            env = { LOG_LEVEL = "info" }

            [[sidecar]]
            name = "logs"
            command = ["/bin/ship-logs"]
        "#,
        );
        assert_eq!(app.sidecar.len(), 2);
        assert_eq!(app.sidecar[0].name, "proxy");
        assert_eq!(app.sidecar[0].memory.unwrap().request, 64 * 1024 * 1024);
        assert_eq!(app.sidecar[0].cpu.unwrap().request, 50);
        assert!(
            app.sidecar[1].image.is_none(),
            "an omitted image is the app's"
        );
        assert_eq!(
            app.image_references().collect::<Vec<_>>(),
            ["myapp:v1", "envoyproxy/envoy:v1.31"]
        );
    }

    #[test]
    fn a_sidecar_with_an_unknown_field_is_refused() {
        let error = toml::from_str::<AppSpec>(
            "image = \"a:1\"\n[[sidecar]]\nname = \"p\"\nrestart = \"always\"\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("restart"), "{error}");
    }

    #[test]
    fn parse_app_with_health_check() {
        let app = parse_app(
            r#"
            image = "myapp:v1"
            port = 8080

            [health]
            path = "/healthz"
            port = 8081
            protocol = "https"
            interval = 15
            timeout = 3
            threshold_unhealthy = 5
            threshold_healthy = 2
            initial_delay = 10
        "#,
        );
        let h = app.health.unwrap();
        assert_eq!(h.path.as_deref(), Some("/healthz"));
        assert_eq!(h.port, Some(8081));
        assert_eq!(h.protocol, HealthProtocol::Https);
        assert_eq!(h.interval, Some(15));
        assert_eq!(h.timeout, Some(3));
        assert_eq!(h.threshold_unhealthy, Some(5));
        assert_eq!(h.threshold_healthy, Some(2));
        assert_eq!(h.initial_delay, Some(10));
    }

    #[test]
    fn parse_app_with_health_check_minimal() {
        let app = parse_app(
            r#"
            image = "myapp:v1"
            port = 8080

            [health]
            path = "/healthz"
        "#,
        );
        let h = app.health.unwrap();
        assert_eq!(h.path.as_deref(), Some("/healthz"));
        assert_eq!(h.port, None);
        assert_eq!(h.protocol, HealthProtocol::Http);
        assert_eq!(h.interval, None);
        assert_eq!(h.timeout, None);
        assert_eq!(h.threshold_unhealthy, None);
        assert_eq!(h.threshold_healthy, None);
        assert_eq!(h.initial_delay, None);
        assert_eq!(h.startup_timeout, None);
        assert_eq!(h.restart_after, None);
        assert_eq!(h.restart, None);
        assert_eq!(h.command, None);
    }

    #[test]
    fn a_tcp_health_check_parses_without_a_path() {
        let app = parse_app(
            r#"
            image = "redis:7"
            port = 6379

            [health]
            protocol = "tcp"
        "#,
        );
        let h = app.health.unwrap();
        assert_eq!(h.protocol, HealthProtocol::Tcp);
        assert_eq!(h.path, None);
    }

    #[test]
    fn an_exec_health_check_parses_with_its_command_and_lifecycle_fields() {
        let app = parse_app(
            r#"
            image = "postgres:17"
            port = 5432

            [health]
            protocol = "exec"
            command = ["pg_isready", "-q"]
            startup_timeout = 600
            restart_after = 120
            restart = false
        "#,
        );
        let h = app.health.unwrap();
        assert_eq!(h.protocol, HealthProtocol::Exec);
        assert_eq!(
            h.command,
            Some(vec!["pg_isready".to_string(), "-q".to_string()])
        );
        assert_eq!(h.startup_timeout, Some(600));
        assert_eq!(h.restart_after, Some(120));
        assert_eq!(h.restart, Some(false));
    }

    #[test]
    fn an_unknown_health_protocol_names_every_kind() {
        let error = toml::from_str::<AppSpec>(
            "image = \"a:1\"\nport = 80\n[health]\nprotocol = \"grpc\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(r#"expected "http", "https", "tcp" or "exec""#),
            "{error}"
        );
    }

    #[test]
    fn parse_app_with_ingress() {
        let app = parse_app(
            r#"
            image = "myapp:v1"
            port = 8080

            [ingress]
            host = "myapp.com"
            tls = "acme"
            websocket = true
        "#,
        );
        let ing = app.ingress.unwrap();
        assert_eq!(ing.host, "myapp.com");
        assert_eq!(ing.tls.as_deref(), Some("acme"));
        assert_eq!(ing.websocket, Some(true));
    }

    #[test]
    fn parse_app_with_placement() {
        let app = parse_app(
            r#"
            image = "myapp:v1"

            [placement]
            required = ["region=us-east", "zone=a"]
            preferred = ["ssd=true"]
        "#,
        );
        let p = app.placement.unwrap();
        assert_eq!(p.required, vec!["region=us-east", "zone=a"]);
        assert_eq!(p.preferred, vec!["ssd=true"]);
        assert_eq!(p.strategy, PlacementStrategy::Spread);
    }

    /// #2859: spread is the default; `strategy = "pack"` opts an app into
    /// bin-packing, and anything else is refused.
    #[test]
    fn placement_strategy_defaults_to_spread_and_takes_pack() {
        let pack = parse_app("image = \"a:1\"\n[placement]\nstrategy = \"pack\"\n");
        assert_eq!(pack.placement.unwrap().strategy, PlacementStrategy::Pack);

        let refused: Result<AppSpec, _> =
            toml::from_str("image = \"a:1\"\n[placement]\nstrategy = \"fill\"\n");
        assert!(refused.is_err());

        // The default isn't written, so a spec that never set it encodes
        // as it did before.
        let spread = parse_app("image = \"a:1\"\n[placement]\nstrategy = \"spread\"\n");
        let json = serde_json::to_string(&spread.placement).unwrap();
        assert!(!json.contains("strategy"), "{json}");
    }

    /// #631: the two resilience goals are one line each under
    /// `[placement]`, and a spec that declares neither encodes as before.
    #[test]
    fn placement_takes_the_two_resilience_goals() {
        let app = parse_app(
            "image = \"a:1\"\n[placement]\nsurvive_node_loss = true\nspread_across = \"zone\"\n",
        );
        let placement = app.placement.unwrap();
        assert!(placement.survive_node_loss);
        assert_eq!(placement.spread_across.as_deref(), Some("zone"));

        let plain = parse_app("image = \"a:1\"\n[placement]\nrequired = [\"zone=a\"]\n");
        let placement = plain.placement.unwrap();
        assert!(!placement.survive_node_loss && placement.spread_across.is_none());
        let json = serde_json::to_string(&placement).unwrap();
        assert!(!json.contains("survive_node_loss"), "{json}");
        assert!(!json.contains("spread_across"), "{json}");
    }

    #[test]
    fn parse_app_with_deploy() {
        let app = parse_app(
            r#"
            image = "myapp:v1"

            [deploy]
            strategy = "rolling"
            max_surge = 1
            max_unavailable = 1
            drain_timeout = "30s"
            health_timeout = "60s"
            auto_rollback = true
        "#,
        );
        let d = app.deploy.unwrap();
        assert_eq!(
            d.strategy,
            Some(crate::meat::deploy_types::DeployStrategy::Rolling)
        );
        assert_eq!(d.max_surge, Some(1));
        assert_eq!(d.auto_rollback, Some(true));
    }

    #[test]
    fn parse_app_with_volume_hostpath() {
        let app = parse_app(
            r#"
            image = "redis:7-alpine"
            port = 6379

            [[volumes]]
            source = "/host/data"
            path = "/data"
        "#,
        );
        assert_eq!(app.volumes.len(), 1);
        assert_eq!(app.volumes[0].path, PathBuf::from("/data"));
        assert_eq!(app.volumes[0].source, Some(PathBuf::from("/host/data")));
        assert!(app.volumes[0].size.is_none());
    }

    #[test]
    fn host_path_sources_name_volume_and_config_file_sources_only() {
        let app = parse_app(
            r#"
            image = "redis:7-alpine"

            [[volumes]]
            source = "/srv/import"
            path = "/import"

            [[volumes]]
            path = "/data"

            [[config_file]]
            path = "/etc/app.yaml"
            source = "/srv/config/app.yaml"

            [[config_file]]
            path = "/etc/inline.yaml"
            content = "a: 1"
        "#,
        );
        let sources: Vec<_> = app.host_path_sources().collect();
        assert_eq!(
            sources,
            [
                std::path::Path::new("/srv/import"),
                std::path::Path::new("/srv/config/app.yaml")
            ]
        );
        assert!(app.needs_host_access());
        let managed = parse_app(
            r#"
            image = "redis:7-alpine"
            [[volumes]]
            path = "/data"
        "#,
        );
        assert!(!managed.needs_host_access());
    }

    #[test]
    fn parse_app_with_volume_managed() {
        let app = parse_app(
            r#"
            image = "redis:7-alpine"
            port = 6379

            [[volumes]]
            path = "/data"
            size = "10Gi"
        "#,
        );
        assert_eq!(app.volumes.len(), 1);
        assert_eq!(app.volumes[0].path, PathBuf::from("/data"));
        assert!(app.volumes[0].source.is_none());
        assert_eq!(app.volumes[0].size.as_deref(), Some("10Gi"));
    }

    #[test]
    fn parse_app_with_multiple_volumes() {
        let app = parse_app(
            r#"
            image = "myapp:v1"

            [[volumes]]
            source = "/host/logs"
            path = "/var/log/app"

            [[volumes]]
            path = "/data"
            size = "5Gi"
        "#,
        );
        assert_eq!(app.volumes.len(), 2);
        assert_eq!(app.volumes[0].source, Some(PathBuf::from("/host/logs")));
        assert_eq!(app.volumes[1].path, PathBuf::from("/data"));
    }
}
