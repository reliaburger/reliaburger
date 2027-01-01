//! What this node actually has wired up.
//!
//! Diagnostics and the built-in test runner need to tell three cases apart:
//! a subsystem that is working, one that is switched off, and one that is
//! broken. Guessing from error responses conflates all three — a 404 from
//! `/v1/metrics` looks the same whether Mayo is disabled or crashed.
//!
//! So a node reports its own wiring. `relish test` skips a case whose
//! capability is absent (and says so, rather than passing a hollow test),
//! `relish wtf` reports an absent source as a warning rather than a crash,
//! and `relish bench` marks a suite skipped instead of measuring nothing.
//!
//! Every field is *derived*. Nothing here is hardcoded `true`, because a
//! capability report that lies is worse than no capability report: it turns
//! "this cluster can't do that" into "this test mysteriously fails".
//!
//! Naming note: `ClusterCapabilities`, not `Capabilities`. The codebase
//! already has [`crate::meat::cluster_state::NodeCapabilities`] (a
//! scheduler's view of a node's resources) and
//! [`crate::bun::supervisor::PlatformCapabilities`] (what the host OS
//! supports). Three different questions, three distinct names.

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

/// The wire schema this binary writes at `GET /v1/capabilities`.
///
/// Version three adds explicit Available/Unavailable/Unknown evidence,
/// reproducibility fingerprints and server policy without removing the
/// version-two summary fields.
///
/// It says which shape the writer produced. A reader never asks for this
/// exact number: two releases sit side by side for the whole of a rolling
/// upgrade, and a release that adds a field raises it (#3404). A reader
/// takes any report it can decode, from
/// [`OLDEST_READABLE_CAPABILITY_SCHEMA`] up.
pub const CAPABILITY_SCHEMA_VERSION: u32 = 3;
/// The oldest report a collector can use.
///
/// Schemas one and two had no evidence list, fingerprints or policy, and
/// the evidence list is all [`ClusterCapabilities::state`] reads. Such a
/// report fails to decode anyway (those fields are required); the floor is
/// here so the refusal names the schema, not a missing field.
pub const OLDEST_READABLE_CAPABILITY_SCHEMA: u32 = 3;
/// Maximum age a Phase 15 caller may trust one live snapshot.
pub const CAPABILITY_TTL_MILLIS: u64 = 15_000;
/// Shared ceiling for an authenticated cluster-wide collection.
pub const CLUSTER_COLLECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_CAPABILITY_RESPONSE_BYTES: usize = 1024 * 1024;

/// Capability facts only the node's startup path knows.
///
/// These come from config and from what `bun` actually managed to wire up,
/// so they can't be recovered from `ApiState` later. Built once in
/// `src/bin/bun.rs` and handed to the router.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaticCapabilities {
    /// Bound service listeners, including dynamically allocated ports.
    pub service_endpoints: ServiceEndpoints,
    /// Stable gossip/node identity.
    pub node_id: String,
    /// Stable display name and SPIFFE trust domain.
    pub cluster_name: String,
    /// Whether Bun started its cluster runtime.
    pub cluster_mode: bool,
    /// Descriptive `[cluster] environment` metadata. Safety decisions use
    /// `test_policy`, never this free-form string.
    pub environment: Option<String>,
    /// `"process"`, `"runc"`, `"runc+process"` or `"apple"`.
    pub container_runtime: String,
    /// Runtime version reported by the selected implementation.
    pub runtime_version: Option<String>,
    /// Whether the selected runtime operates without host root.
    pub rootless: bool,
    /// Kernel or host OS release.
    pub kernel: String,
    /// Host architecture.
    pub architecture: String,
    /// The Onion eBPF programs loaded and attached.
    pub ebpf: bool,
    /// The Wrapper ingress listener is bound.
    pub ingress: bool,
    /// Wrapper has a usable cluster Ingress CA resolver.
    pub ingress_cluster_tls: bool,
    /// Wrapper loaded an operator certificate/key pair.
    pub ingress_explicit_tls: bool,
    /// The nftables perimeter firewall is enabled.
    pub firewall: bool,
    /// Workload identity can actually issue certificates (the wrapping IKM
    /// is present, so CA key operations don't dead-end).
    pub identity: bool,
    /// Process workloads (`exec`/`script`) are permitted on this node.
    pub process_workloads: bool,
    /// cgroup-based faults (CPU, memory, disk I/O) can take effect — Linux
    /// with cgroup v2. Off elsewhere, which is why those faults refuse
    /// rather than pretend on macOS.
    pub cgroup_faults: bool,
    /// A dedicated, bounded node-pressure helper could run on this node at
    /// startup. A fresh [`CapabilityObservations::node_pressure`] overrides
    /// it, because the host can enable the controllers later (#2242).
    pub node_pressure: bool,
    /// Registry image policy requires trusted signatures.
    pub registry_signatures_required: bool,
    /// Configured `[images] mirrors` for digest-pinned images.
    pub image_mirrors: crate::grill::ImageMirrors,
    /// Authenticated diagnostics facts and server-side storage paths. Paths
    /// are never copied into the public capability or diagnostic response.
    pub diagnostics: crate::bun::diagnostics::DiagnosticStaticEvidence,
    /// Server-owned diagnostic policy. A client can inspect but not expand it.
    pub test_policy: crate::testkit::safety::ClusterTestPolicy,
    /// `[security.tokens]`: the lifetime this node gives a new API token
    /// that names none. Not reported as a capability; it rides here because,
    /// like `test_policy`, only the startup path knows it.
    pub token_lifetime: crate::sesame::token::TokenLifetimePolicy,
    /// `[resources] profile`: what this node is sized for (#2561). Reported
    /// in its share of the cluster summary.
    pub profile: crate::config::node::NodeProfile,
    /// `[security] spec_redaction`: what the spec read and the deploy
    /// history leave out of an app's env (#2857).
    pub spec_redaction: crate::config::node::SpecRedaction,
    /// `[metrics] app_scrape_interval_secs`: how often this node scrapes
    /// its apps. Not reported as a capability; `relish top` widens its
    /// window to hold three scrapes (#2849). Zero means unknown.
    pub app_scrape_interval_secs: u64,
}

/// The subsystems whose presence shows up as `Some(..)` on `ApiState`.
///
/// Built in the handler with one `is_some()` per field, so the derivation
/// below stays a pure function and unit-tests without constructing an
/// `ApiState` (which needs a live agent, a channel and a runtime).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WiredSubsystems {
    pub metrics: bool,
    pub logs: bool,
    pub rollups: bool,
    pub council: bool,
    pub registry: bool,
    pub events: bool,
    pub upgrade: bool,
    /// Members this node knows about. `None` when the node runs standalone
    /// (no membership table at all), which is different from a cluster of
    /// one.
    pub member_count: Option<u32>,
}

/// Fresh facts which aren't static wiring and don't reduce to `Some(..)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityObservations {
    /// Critical long-lived task evidence.
    pub readiness: Option<crate::bun::readiness::NodeReadinessEvidence>,
    /// Placement data-path evidence.
    pub placement: Option<crate::bun::readiness::NodeCapabilityEvidence>,
    /// Root-CA-derived cluster identity, when it can be established.
    pub cluster_id: Option<String>,
    /// Fresh council quorum decision. `None` means no conclusive observation.
    pub council_quorum: Option<bool>,
    /// A fresh node-pressure probe: `Ok` when a helper can run now, or why
    /// not. `None` falls back to the startup result.
    pub node_pressure: Option<Result<(), String>>,
}

/// Whether fresh evidence proves a capability usable or unusable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Available,
    Unavailable,
    Unknown,
}

/// One time-bounded capability statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityEvidence {
    pub capability: Capability,
    pub state: CapabilityState,
    pub observed_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub details: Vec<String>,
}

/// Binary identity needed to reproduce or compare a result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildFingerprint {
    pub version: String,
    pub git_sha: Option<String>,
    pub target: String,
    pub profile: String,
}

/// Runtime and host identity for the node producing evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeFingerprint {
    pub node_id: String,
    pub name: String,
    pub version: Option<String>,
    pub rootless: bool,
    pub kernel: String,
    pub architecture: String,
}

/// Server policy for one Phase 15 operation class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationPolicyEvidence {
    pub operation: crate::testkit::safety::OperationPermission,
    pub server_allowed: bool,
    pub protected_cluster_allowed: bool,
    pub minimum_role: String,
    pub acknowledgement_required: bool,
}

/// Declared service origins, separate from capability and readiness evidence.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServiceEndpoints {
    /// Pickle's HTTP or HTTPS origin. Absent means no declared reachable listener.
    pub registry: Option<String>,
    /// Wrapper's HTTP origin.
    pub ingress_http: Option<String>,
    /// Wrapper's HTTPS origin; requests must retain the workload's SNI name.
    pub ingress_https: Option<String>,
}

/// What a node reports about itself at `GET /v1/capabilities`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClusterCapabilities {
    /// Actual listeners; a managed client substitutes its explicit host forwards.
    #[serde(default)]
    pub service_endpoints: ServiceEndpoints,
    /// Registries this node tries first for digest-pinned images, so a test
    /// harness can stage fixtures from the same place the node pulls them.
    #[serde(default)]
    pub image_mirrors: crate::grill::ImageMirrors,
    /// Wire schema version.
    pub schema_version: u32,
    /// Stable identity of the node which assembled this report.
    pub node_id: String,
    /// Stable cluster display/trust-domain name.
    pub cluster_name: String,
    /// Root-CA-derived cluster identity, when available.
    pub cluster_id: Option<String>,
    /// Time the live evidence was assembled.
    pub observed_at_unix_ms: u64,
    /// Time after which a caller must treat the evidence as unknown.
    pub expires_at_unix_ms: u64,
    /// Critical long-lived task evidence, when collected by a live node.
    pub readiness: Option<crate::bun::readiness::NodeReadinessEvidence>,
    /// Live placement data-path evidence, when collected by a live node.
    pub placement: Option<crate::bun::readiness::NodeCapabilityEvidence>,
    pub build: BuildFingerprint,
    pub runtime: RuntimeFingerprint,
    pub operations: Vec<OperationPolicyEvidence>,
    /// Stable, explicit evidence used by strict Phase 15 consumers.
    pub capabilities: Vec<CapabilityEvidence>,
    pub version: String,
    pub environment: Option<String>,
    pub container_runtime: String,
    pub cluster: bool,
    pub node_count: u32,
    pub metrics: bool,
    pub logs: bool,
    pub rollups: bool,
    pub council: bool,
    pub registry: bool,
    pub events: bool,
    pub upgrade: bool,
    /// At least one kind of fault can take real effect here.
    pub fault_injection: bool,
    /// cgroup faults (CPU, memory, disk I/O) specifically.
    pub cgroup_faults: bool,
    pub ebpf: bool,
    pub ingress: bool,
    pub firewall: bool,
    pub identity: bool,
    pub process_workloads: bool,
    /// Permissions and limits the server will enforce for diagnostics.
    pub test_policy: crate::testkit::safety::ClusterTestPolicy,
}

/// One explicit result in a bounded cross-node collection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum CollectedNodeCapability {
    Evidence {
        node_id: String,
        address: String,
        report: Box<ClusterCapabilities>,
        /// What the peer's report said that this binary can't name, and so
        /// left out of `report`: `capability <name>`, `operation <name>`,
        /// `service_endpoints.<field>`, `test_policy.<field>`. A peer on a
        /// later release has these, so `report` is that peer's evidence as
        /// far as this binary reads it, and its policy may hold a rule not
        /// shown. Absent when nothing was left out.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unread: Vec<String>,
    },
    Unknown {
        node_id: String,
        address: String,
        reason: String,
    },
}

/// Authenticated cross-node capability collection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterCapabilityReport {
    pub schema_version: u32,
    pub collected_by: String,
    pub observed_at_unix_ms: u64,
    pub deadline_at_unix_ms: u64,
    pub nodes: Vec<CollectedNodeCapability>,
}

/// Fetch one peer's local report before the shared collection deadline.
///
/// The collector always presents the cluster service token and refuses an
/// unauthenticated fallback.
pub async fn collect_peer_capability(
    cluster_http: &crate::cluster::ClusterHttp,
    service_token: Option<&str>,
    node_id: &str,
    address: std::net::SocketAddr,
    deadline: tokio::time::Instant,
) -> CollectedNodeCapability {
    let unknown = |reason: String| CollectedNodeCapability::Unknown {
        node_id: node_id.to_string(),
        address: address.to_string(),
        reason,
    };
    let Some(service_token) = service_token else {
        return unknown(
            "cluster service token unavailable; unauthenticated fallback refused".to_string(),
        );
    };
    let request = cluster_http
        .client()
        .get(cluster_http.url(&address.to_string(), "/v1/capabilities"))
        .bearer_auth(service_token)
        .send();
    let response = match tokio::time::timeout_at(deadline, request).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return unknown(format!("peer request failed: {error}")),
        Err(_) => return unknown("shared collection deadline expired".to_string()),
    };
    if !response.status().is_success() {
        return unknown(format!("peer returned HTTP {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_CAPABILITY_RESPONSE_BYTES as u64)
    {
        return unknown("peer response exceeded the 1 MiB limit".to_string());
    }

    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let next = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(next) => next,
            Err(_) => return unknown("shared collection deadline expired".to_string()),
        };
        let Some(chunk) = next else { break };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => return unknown(format!("peer response failed: {error}")),
        };
        if bytes.len().saturating_add(chunk.len()) > MAX_CAPABILITY_RESPONSE_BYTES {
            return unknown("peer response exceeded the 1 MiB limit".to_string());
        }
        bytes.extend_from_slice(&chunk);
    }

    match read_peer_report(&bytes, node_id, unix_millis(std::time::SystemTime::now())) {
        Ok(ReadReport { report, unread }) => CollectedNodeCapability::Evidence {
            node_id: node_id.to_string(),
            address: address.to_string(),
            report: Box::new(report),
            unread: unread.iter().map(UnreadName::to_string).collect(),
        },
        Err(reason) => unknown(reason),
    }
}

/// Only the number, read before the whole report, so a refusal can name it
/// even when the rest doesn't decode.
#[derive(Deserialize)]
struct StatedSchema {
    schema_version: u32,
}

/// A capability report as far as this binary reads it, and what it said
/// that this binary can't name. The report is another node's: a peer's, or
/// for `relish` the node it talks to, and either may run a later release.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadReport {
    /// Everything this binary has a name for.
    pub report: ClusterCapabilities,
    /// What was set aside.
    pub unread: Vec<UnreadName>,
}

impl ReadReport {
    /// The `test_policy` fields that were set aside, as `test_policy.<key>`.
    ///
    /// These are the one kind of unread name that can hide a restriction:
    /// a rule the node enforces and this binary can't see. A caller about
    /// to change the cluster on the strength of this policy must stop when
    /// the list isn't empty. An unread capability, operation or endpoint
    /// only ever leaves the caller thinking it may do less.
    pub fn unread_policy_fields(&self) -> Vec<String> {
        self.unread
            .iter()
            .filter(|name| matches!(name, UnreadName::PolicyField(_)))
            .map(UnreadName::to_string)
            .collect()
    }
}

/// One thing a report named that this binary doesn't know.
///
/// `Display` writes the form served in the cluster view's `unread` list:
/// `capability <name>`, `operation <name>`,
/// `test_policy.allowed_operations <name>`, `service_endpoints.<key>`,
/// `test_policy.<key>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnreadName {
    /// An evidence entry for a capability this binary can't name.
    Capability(String),
    /// An `operations` entry for an operation this binary can't name.
    Operation(String),
    /// A member of `test_policy.allowed_operations` this binary can't name.
    AllowedOperation(String),
    /// A key of `service_endpoints` that isn't a field here.
    EndpointField(String),
    /// A key of `test_policy` that isn't a field here.
    PolicyField(String),
}

impl std::fmt::Display for UnreadName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnreadName::Capability(name) => write!(f, "capability {name}"),
            UnreadName::Operation(name) => write!(f, "operation {name}"),
            UnreadName::AllowedOperation(name) => {
                write!(f, "test_policy.allowed_operations {name}")
            }
            UnreadName::EndpointField(key) => write!(f, "service_endpoints.{key}"),
            UnreadName::PolicyField(key) => write!(f, "test_policy.{key}"),
        }
    }
}

/// Read a report another node wrote at `GET /v1/capabilities`: set aside
/// what this binary can't name, then decode the rest strictly.
///
/// This is the whole of the leniency, for the collector and for `relish`
/// alike. It checks nothing about whose report it is or how old.
pub fn read_report(mut document: serde_json::Value) -> Result<ReadReport, serde_json::Error> {
    let unread = set_aside_what_this_binary_cannot_name(&mut document);
    let report = serde_json::from_value(document)?;
    Ok(ReadReport { report, unread })
}

/// Read the answer of `GET /v1/capabilities/cluster` from a node that may
/// run a later release.
///
/// The node asked puts its own report into the view as it wrote it, and a
/// peer's as far as *it* could read it. So each entry's report gets the
/// same set-aside as [`read_report`], and what this binary leaves out is
/// added to that entry's `unread`, after whatever the collecting node had
/// already left out.
pub fn read_cluster_report(
    mut document: serde_json::Value,
) -> Result<ClusterCapabilityReport, serde_json::Error> {
    let entries = document
        .get_mut("nodes")
        .and_then(serde_json::Value::as_array_mut);
    for entry in entries.into_iter().flatten() {
        let Some(report) = entry.get_mut("report") else {
            continue;
        };
        let names = set_aside_what_this_binary_cannot_name(report);
        if names.is_empty() {
            continue;
        }
        let Some(unread) = entry
            .as_object_mut()
            .map(|entry| {
                entry
                    .entry("unread")
                    .or_insert_with(|| Vec::<String>::new().into())
            })
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        for name in names {
            let name = serde_json::Value::from(name.to_string());
            if !unread.contains(&name) {
                unread.push(name);
            }
        }
    }
    serde_json::from_value(document)
}

/// Decide whether `bytes` is a report from `node_id` this binary can use,
/// or say why not.
///
/// The peer may run another release, so its `schema_version` is never
/// compared with ours for equality, and what it names that this binary
/// can't is set aside first ([`set_aside_what_this_binary_cannot_name`]).
/// What's refused is a schema older than
/// [`OLDEST_READABLE_CAPABILITY_SCHEMA`], a shape that doesn't decode (a
/// part this binary *can* name, malformed, is one), a report from another
/// node, and stale evidence.
fn read_peer_report(bytes: &[u8], node_id: &str, now_unix_ms: u64) -> Result<ReadReport, String> {
    let stated = serde_json::from_slice::<StatedSchema>(bytes)
        .ok()
        .map(|stated| stated.schema_version);
    if let Some(stated) = stated
        && stated < OLDEST_READABLE_CAPABILITY_SCHEMA
    {
        return Err(format!(
            "peer capability report has schema {stated}, older than \
             {OLDEST_READABLE_CAPABILITY_SCHEMA}, the oldest this binary reads: upgrade that node"
        ));
    }
    let cannot_read = |error: serde_json::Error| match stated {
        Some(stated) => format!(
            "peer capability report (schema {stated}; this binary writes \
             {CAPABILITY_SCHEMA_VERSION}) can't be read: {error}"
        ),
        None => format!("peer capability report can't be read: {error}"),
    };
    let document: serde_json::Value = serde_json::from_slice(bytes).map_err(cannot_read)?;
    let ReadReport { report, unread } = read_report(document).map_err(cannot_read)?;
    if report.node_id != node_id {
        return Err(format!(
            "peer identity mismatch: expected {node_id}, received {}",
            report.node_id
        ));
    }
    if report.expires_at_unix_ms <= now_unix_ms {
        return Err("peer capability evidence is stale".to_string());
    }
    Ok(ReadReport { report, unread })
}

/// Remove from a peer's report the parts a later release may add and this
/// binary has no name for, and return what was removed.
///
/// Four things, all of them *names*:
///
/// - an evidence entry whose `capability` isn't a [`Capability`];
/// - an `operations` entry, or a `test_policy.allowed_operations` member,
///   that isn't an
///   [`OperationPermission`](crate::testkit::safety::OperationPermission);
/// - a key of `service_endpoints` that isn't a [`ServiceEndpoints`] field;
/// - a key of `test_policy` that isn't a
///   [`ClusterTestPolicy`](crate::testkit::safety::ClusterTestPolicy) field.
///
/// Leaving them out is safe because of how a peer's report is used: it's
/// shown (`relish wtf`, the bench fingerprint, the quickstart's wait for
/// Pickle), and nothing decides what a caller may do from a peer's policy.
/// Each node enforces its own, from its own config, on every request. So an
/// unread rule can't make this node more permissive. It can make the view
/// look complete when it isn't, which is why the names are returned and
/// served beside the report.
///
/// `relish` reads the node it talks to through here as well
/// ([`read_report`], [`read_cluster_report`]), and there one caller does
/// decide from the policy: a command about to test, break or load the
/// cluster. For it an unread policy *field* may be a restriction it would
/// walk past, so it refuses ([`ReadReport::unread_policy_fields`]). The
/// other kinds are safe there too: an unread capability reads as unknown
/// and an unread operation as not granted, so leaving one out only ever
/// permits less.
///
/// Everything else stays in, so the strict decode that follows still
/// refuses a part this binary can name and can't read. Both types keep
/// `deny_unknown_fields`: the same `ClusterTestPolicy` reads `[testing]`
/// from a node's config, where an unknown key is a typing mistake.
fn set_aside_what_this_binary_cannot_name(document: &mut serde_json::Value) -> Vec<UnreadName> {
    use crate::testkit::safety::{ClusterTestPolicy, OperationPermission};

    let mut unread = Vec::new();
    if let Some(entries) = document.get_mut("capabilities") {
        retain_named::<Capability>(
            entries,
            Some("capability"),
            UnreadName::Capability,
            &mut unread,
        );
    }
    if let Some(entries) = document.get_mut("operations") {
        retain_named::<OperationPermission>(
            entries,
            Some("operation"),
            UnreadName::Operation,
            &mut unread,
        );
    }
    if let Some(endpoints) = document.get_mut("service_endpoints") {
        retain_fields_of(
            endpoints,
            &ServiceEndpoints::default(),
            UnreadName::EndpointField,
            &mut unread,
        );
    }
    if let Some(policy) = document.get_mut("test_policy") {
        if let Some(allowed) = policy.get_mut("allowed_operations") {
            retain_named::<OperationPermission>(
                allowed,
                None,
                UnreadName::AllowedOperation,
                &mut unread,
            );
        }
        retain_fields_of(
            policy,
            &ClusterTestPolicy::default(),
            UnreadName::PolicyField,
            &mut unread,
        );
    }
    unread
}

/// Drop each member of a JSON list whose name is a string `Name` doesn't
/// have. The name is the member itself, or its `name_field`. A member with
/// no string there is left for the decode to refuse.
fn retain_named<Name: serde::de::DeserializeOwned>(
    list: &mut serde_json::Value,
    name_field: Option<&str>,
    unread_name: fn(String) -> UnreadName,
    unread: &mut Vec<UnreadName>,
) {
    let Some(members) = list.as_array_mut() else {
        return;
    };
    members.retain(|member| {
        let name = match name_field {
            Some(field) => member.get(field),
            None => Some(member),
        };
        let Some(name) = name.and_then(serde_json::Value::as_str) else {
            return true;
        };
        let known = Name::deserialize(serde_json::Value::from(name)).is_ok();
        if !known {
            unread.push(unread_name(name.to_string()));
        }
        known
    });
}

/// Drop each key of a JSON object that `shape` doesn't write. `shape` is
/// the type's own default value, so the list of fields can't drift from
/// the struct.
///
/// That holds only while the default value writes every field. One given
/// `skip_serializing_if` would stop being known here and be dropped as
/// unread; `every_field_this_binary_knows_survives_the_set_aside` fails if
/// that happens.
fn retain_fields_of<Shape: Serialize>(
    object: &mut serde_json::Value,
    shape: &Shape,
    unread_name: fn(String) -> UnreadName,
    unread: &mut Vec<UnreadName>,
) {
    let (Some(fields), Ok(serde_json::Value::Object(known))) =
        (object.as_object_mut(), serde_json::to_value(shape))
    else {
        return;
    };
    fields.retain(|key, _| {
        let keep = known.contains_key(key);
        if !keep {
            unread.push(unread_name(key.clone()));
        }
        keep
    });
}

impl ClusterCapabilities {
    /// Derive the report. Pure: same inputs, same output, no I/O.
    pub fn derive(statics: &StaticCapabilities, wired: &WiredSubsystems) -> Self {
        Self::derive_with_observations(statics, wired, CapabilityObservations::default())
    }

    /// Derive a timestamped report without guessing unavailable telemetry.
    pub fn derive_with_observations(
        statics: &StaticCapabilities,
        wired: &WiredSubsystems,
        observations: CapabilityObservations,
    ) -> Self {
        let observed_at_unix_ms = unix_millis(std::time::SystemTime::now());
        // A node is "in a cluster" if it has either half of the cluster
        // plane — a council seat or a membership table. A worker has the
        // second without the first, and it is emphatically clustered.
        let cluster = statics.cluster_mode || wired.council;
        let fault_injection = statics.cgroup_faults || statics.ebpf || cluster;
        let build = BuildFingerprint {
            version: crate::upgrade::version::compiled_version().to_string(),
            git_sha: option_env!("RELIABURGER_GIT_SHA").map(str::to_string),
            target: option_env!("RELIABURGER_TARGET")
                .unwrap_or(std::env::consts::ARCH)
                .to_string(),
            profile: if cfg!(debug_assertions) {
                "debug".to_string()
            } else {
                "release".to_string()
            },
        };
        let runtime = RuntimeFingerprint {
            node_id: statics.node_id.clone(),
            name: statics.container_runtime.clone(),
            version: statics.runtime_version.clone(),
            rootless: statics.rootless,
            kernel: statics.kernel.clone(),
            architecture: statics.architecture.clone(),
        };
        let operations = operation_policy(&statics.test_policy);
        let mut report = Self {
            service_endpoints: statics.service_endpoints.clone(),
            image_mirrors: statics.image_mirrors.clone(),
            schema_version: CAPABILITY_SCHEMA_VERSION,
            node_id: statics.node_id.clone(),
            cluster_name: statics.cluster_name.clone(),
            cluster_id: observations.cluster_id,
            observed_at_unix_ms,
            expires_at_unix_ms: observed_at_unix_ms.saturating_add(CAPABILITY_TTL_MILLIS),
            readiness: observations.readiness,
            placement: observations.placement,
            build,
            runtime,
            operations,
            capabilities: Vec::new(),
            version: crate::upgrade::version::compiled_version().to_string(),
            environment: statics.environment.clone(),
            container_runtime: statics.container_runtime.clone(),
            cluster,
            // Standalone is a cluster of one, not of zero: something is
            // running here.
            node_count: wired.member_count.unwrap_or(1).max(1),
            metrics: wired.metrics,
            logs: wired.logs,
            rollups: wired.rollups,
            council: wired.council,
            registry: wired.registry,
            events: wired.events,
            upgrade: wired.upgrade,
            // Derived, not asserted: the Smoker API is always mounted, so a
            // bare `true` here would tell a caller nothing. What they need
            // to know is whether any fault can actually *do* something —
            // cgroup faults need Linux, network faults need eBPF, and
            // node-level faults need a cluster plane to quiesce.
            fault_injection,
            cgroup_faults: statics.cgroup_faults,
            ebpf: statics.ebpf,
            ingress: statics.ingress,
            firewall: statics.firewall,
            identity: statics.identity,
            process_workloads: statics.process_workloads,
            test_policy: statics.test_policy.clone(),
        };
        let node_pressure = observations
            .node_pressure
            .unwrap_or(if statics.node_pressure {
                Ok(())
            } else {
                Err("the startup probe failed".to_string())
            });
        report.capabilities = report.build_capability_evidence(
            statics,
            wired,
            observations.council_quorum,
            node_pressure,
        );
        report
    }

    fn build_capability_evidence(
        &self,
        statics: &StaticCapabilities,
        wired: &WiredSubsystems,
        council_quorum: Option<bool>,
        node_pressure: Result<(), String>,
    ) -> Vec<CapabilityEvidence> {
        let mut evidence = Vec::new();
        let mut add = |capability: Capability, state: CapabilityState, detail: String| {
            evidence.push(CapabilityEvidence {
                capability,
                state,
                observed_at_unix_ms: self.observed_at_unix_ms,
                expires_at_unix_ms: self.expires_at_unix_ms,
                details: vec![detail],
            });
        };

        add(
            Capability::Cluster,
            known(self.cluster),
            if self.cluster {
                "cluster runtime is active".to_string()
            } else {
                "standalone mode".to_string()
            },
        );
        let multi_node = match (self.cluster, wired.member_count) {
            (false, None) => CapabilityState::Unavailable,
            (_, Some(count)) => known(count >= 3),
            (true, None) => CapabilityState::Unknown,
        };
        add(
            Capability::MultiNode,
            multi_node,
            match wired.member_count {
                Some(count) => format!("fresh membership contains {count} node(s)"),
                None => "fresh membership evidence is unavailable".to_string(),
            },
        );

        for (capability, runtime) in [
            (Capability::RuntimeRunc, "runc"),
            (Capability::RuntimeApple, "apple"),
            (Capability::RuntimeProcessGrill, "process"),
        ] {
            let selected = self.container_runtime == runtime
                || self.container_runtime == "runc+process"
                    && matches!(runtime, "runc" | "process");
            let usable = if runtime == "process" {
                selected && statics.process_workloads
            } else {
                selected
            };
            add(
                capability,
                known(usable),
                format!("selected runtime is {}", self.container_runtime),
            );
        }
        add(
            Capability::ProcessRuntime,
            known(self.container_runtime == "process" && statics.process_workloads),
            "legacy process catalogue needs dedicated ProcessGrill with an executable allowlist and mount_isolation off"
                .to_string(),
        );
        add(
            Capability::ContainerRuntime,
            known(matches!(
                self.container_runtime.as_str(),
                "runc" | "runc+process" | "apple"
            )),
            format!("selected runtime is {}", self.container_runtime),
        );
        add(
            Capability::Rootful,
            known(!statics.rootless),
            if statics.rootless {
                "runtime is rootless".to_string()
            } else {
                "runtime is rootful".to_string()
            },
        );

        let placement = self.placement.as_ref();
        let egress = placement.map(|snapshot| snapshot.egress);
        add(
            Capability::EgressIpv4,
            egress
                .map(|value| known(value.connect_ipv4 && value.udp_ipv4 && value.pre_start))
                .unwrap_or(CapabilityState::Unknown),
            "connect4/sendmsg4 hooks plus pre-start placement".to_string(),
        );
        add(
            Capability::EgressIpv6,
            egress
                .map(|value| known(value.connect_ipv6 && value.udp_ipv6 && value.pre_start))
                .unwrap_or(CapabilityState::Unknown),
            "connect6/sendmsg6 hooks plus pre-start placement".to_string(),
        );
        let dns = placement.map(|snapshot| snapshot.dns);
        let dns_state = dns
            .map(|value| known(value.can_resolve_internal()))
            .unwrap_or(CapabilityState::Unknown);
        add(
            Capability::DnsUdp,
            dns_state,
            "userspace DNS UDP and workload reachability".to_string(),
        );
        add(
            Capability::DnsTcp,
            dns_state,
            "userspace DNS TCP and workload reachability".to_string(),
        );

        add(
            Capability::Metrics,
            known(wired.metrics),
            "metrics store wiring".to_string(),
        );
        add(
            Capability::MetricsFresh,
            if wired.metrics {
                CapabilityState::Unknown
            } else {
                CapabilityState::Unavailable
            },
            "sample freshness is not published yet".to_string(),
        );
        add(
            Capability::Logs,
            known(wired.logs),
            "log store wiring".to_string(),
        );
        add(
            Capability::LogsFresh,
            if wired.logs {
                CapabilityState::Unknown
            } else {
                CapabilityState::Unavailable
            },
            "log-entry freshness is not published yet".to_string(),
        );
        add(
            Capability::Events,
            known(wired.events),
            "event store wiring".to_string(),
        );
        add(
            Capability::EventsFresh,
            if wired.events {
                CapabilityState::Unknown
            } else {
                CapabilityState::Unavailable
            },
            "cluster event freshness is not published yet".to_string(),
        );
        add(
            Capability::Council,
            known(wired.council),
            "council handle wiring".to_string(),
        );
        add(
            Capability::CouncilQuorum,
            if wired.council {
                optional_state(council_quorum)
            } else {
                CapabilityState::Unavailable
            },
            "fresh Raft membership and leader evidence".to_string(),
        );

        let registry = placement.map(|snapshot| &snapshot.registry);
        let registry_available = registry.map(|value| value.ready && value.peer_reachable);
        add(
            Capability::Registry,
            registry_available.map(known).unwrap_or(if wired.registry {
                CapabilityState::Unknown
            } else {
                CapabilityState::Unavailable
            }),
            "registry listener readiness and peer reachability".to_string(),
        );
        add(
            Capability::RegistryRedundant,
            registry
                .map(|value| {
                    known(
                        value.ready
                            && value.peer_reachable
                            && value.redundancy_possible
                            && value.under_replicated_layers == 0
                            && value.lost_image_count == 0,
                    )
                })
                .unwrap_or(CapabilityState::Unknown),
            match registry {
                Some(value) => format!(
                    "target {}, known nodes {}, under-replicated layers {}, lost images {}",
                    value.redundancy_target,
                    value.known_nodes,
                    value.under_replicated_layers,
                    value.lost_image_count
                ),
                None => "registry redundancy evidence is unavailable".to_string(),
            },
        );
        add(
            Capability::RegistrySigned,
            registry_available
                .map(|available| known(available && statics.registry_signatures_required))
                .unwrap_or(CapabilityState::Unknown),
            "registry reachability plus required signature policy".to_string(),
        );

        add(
            Capability::Ebpf,
            known(statics.ebpf),
            "Onion eBPF programs loaded and attached".to_string(),
        );
        add(
            Capability::Ingress,
            known(statics.ingress),
            "Wrapper listener is bound".to_string(),
        );
        add(
            Capability::IngressClusterTls,
            known(statics.ingress && statics.ingress_cluster_tls),
            "Wrapper has a cluster Ingress CA resolver".to_string(),
        );
        add(
            Capability::IngressExplicitTls,
            known(statics.ingress && statics.ingress_explicit_tls),
            "Wrapper loaded an operator certificate/key pair".to_string(),
        );
        add(
            Capability::Firewall,
            known(statics.firewall),
            "nftables perimeter enforcement".to_string(),
        );
        add(
            Capability::Identity,
            known(statics.identity),
            "workload identity signing material".to_string(),
        );
        add(
            Capability::ProcessWorkloads,
            known(statics.process_workloads),
            "host executable allowlist is non-empty and mount_isolation is off".to_string(),
        );
        add(
            Capability::CgroupFaults,
            known(statics.cgroup_faults),
            "Linux cgroup-v2 fault primitives".to_string(),
        );
        add(
            Capability::FaultInjection,
            known(self.fault_injection),
            "at least one fault primitive can affect live state".to_string(),
        );
        add(
            Capability::WorkloadFaults,
            if self.fault_injection {
                CapabilityState::Unknown
            } else {
                CapabilityState::Unavailable
            },
            "per-primitive Smoker evidence is not published yet".to_string(),
        );

        for (capability, detail) in [
            (
                Capability::Secrets,
                "secret delivery freshness is not published yet",
            ),
            (
                Capability::VolumePersistent,
                "persistent volume semantics are not published yet",
            ),
            (
                Capability::VolumeQuota,
                "volume quota enforcement is not published yet",
            ),
        ] {
            add(capability, CapabilityState::Unknown, detail.to_string());
        }
        add(
            Capability::NodeDrain,
            known(self.cluster),
            "cluster scheduler withdrawal with automatic reversal".to_string(),
        );
        add(
            Capability::NodeKill,
            known(self.cluster),
            "reversible gossip, Raft and reporting transport quiesce".to_string(),
        );
        add(
            Capability::NodePressure,
            known(node_pressure.is_ok()),
            match node_pressure {
                Ok(()) => format!(
                    "dedicated cgroup helper; CPU ceiling {}%, memory target ceiling {}%",
                    statics.test_policy.max_node_pressure_cpu_percent,
                    statics.test_policy.max_node_pressure_memory_percent
                ),
                Err(reason) => format!(
                    "requires rootful Linux cgroup v2 and non-zero server pressure ceilings: \
                     {reason}"
                ),
            },
        );

        evidence
    }

    /// Fresh availability of one capability.
    pub fn state(&self, capability: Capability) -> CapabilityState {
        if self.expires_at_unix_ms <= unix_millis(std::time::SystemTime::now()) {
            return CapabilityState::Unknown;
        }
        self.capabilities
            .iter()
            .find(|item| item.capability == capability)
            .map(|item| item.state)
            .unwrap_or(CapabilityState::Unknown)
    }

    /// Whether fresh evidence proves a capability usable.
    pub fn has(&self, capability: Capability) -> bool {
        self.state(capability) == CapabilityState::Available
    }

    /// Which of `wanted` this node lacks. Empty means "run the test".
    pub fn missing(&self, wanted: &[Capability]) -> Vec<Capability> {
        wanted
            .iter()
            .copied()
            .filter(|capability| !self.has(*capability))
            .collect()
    }

    /// Whether the descriptive environment tag says production.
    ///
    /// Retained for compatibility and display. It is not an authorisation
    /// decision; [`ClusterTestPolicy`](crate::testkit::safety::ClusterTestPolicy)
    /// owns that boundary.
    pub fn is_production(&self) -> bool {
        self.environment
            .as_deref()
            .is_some_and(|environment| environment.eq_ignore_ascii_case("production"))
    }
}

fn known(available: bool) -> CapabilityState {
    if available {
        CapabilityState::Available
    } else {
        CapabilityState::Unavailable
    }
}

fn optional_state(available: Option<bool>) -> CapabilityState {
    available.map(known).unwrap_or(CapabilityState::Unknown)
}

fn operation_policy(
    policy: &crate::testkit::safety::ClusterTestPolicy,
) -> Vec<OperationPolicyEvidence> {
    use crate::testkit::safety::OperationPermission;

    [
        OperationPermission::ReadDiagnostics,
        OperationPermission::ProvisionIsolatedWorkloads,
        OperationPermission::InjectWorkloadFaults,
        OperationPermission::InjectAgentWorkloadFaults,
        OperationPermission::AlterNodeState,
        OperationPermission::SaturateCapacity,
        OperationPermission::ProbeExternalDestination,
    ]
    .into_iter()
    .map(|operation| {
        let mutates_or_probes = operation != OperationPermission::ReadDiagnostics;
        OperationPolicyEvidence {
            operation,
            server_allowed: !mutates_or_probes || policy.allowed_operations.contains(&operation),
            protected_cluster_allowed: !mutates_or_probes
                || !policy.safety_class.is_protected()
                || policy.allow_protected_mutation,
            minimum_role: operation.minimum_role().to_string(),
            acknowledgement_required: matches!(
                operation,
                OperationPermission::InjectWorkloadFaults
                    | OperationPermission::InjectAgentWorkloadFaults
                    | OperationPermission::AlterNodeState
                    | OperationPermission::SaturateCapacity
            ),
        }
    })
    .collect()
}

fn unix_millis(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// A capability a test, bench suite or diagnostic requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Cluster,
    /// Three or more nodes — enough for a council and for chaos to have
    /// somewhere to fail over to.
    MultiNode,
    RuntimeRunc,
    RuntimeApple,
    RuntimeProcessGrill,
    Rootful,
    /// The node runs the `process` runtime (ProcessGrill), so the `testapp`
    /// workload can be launched directly from the installed `bun` binary
    /// without a container image. Cases built on `testapp_spec` need this;
    /// they skip on runc/apple and mixed nodes: the placeholder image does not
    /// select a host backend. Explicit host exec/script support is reported by
    /// `ProcessWorkloads` and `RuntimeProcessGrill`.
    ProcessRuntime,
    /// The node runs a *container* runtime (runc/apple), so cases that need a
    /// real container — mount namespaces for volumes, eBPF for firewall
    /// enforcement, an ingress listener behind a proxy — can run. They deploy
    /// a stock public image (`busybox`) and skip on a process cluster.
    ContainerRuntime,
    EgressIpv4,
    EgressIpv6,
    DnsUdp,
    DnsTcp,
    Metrics,
    MetricsFresh,
    Logs,
    LogsFresh,
    Council,
    CouncilQuorum,
    Registry,
    RegistryRedundant,
    RegistrySigned,
    Events,
    EventsFresh,
    FaultInjection,
    WorkloadFaults,
    CgroupFaults,
    Ebpf,
    Ingress,
    IngressClusterTls,
    IngressExplicitTls,
    Firewall,
    Identity,
    Secrets,
    VolumePersistent,
    VolumeQuota,
    ProcessWorkloads,
    NodeDrain,
    NodeKill,
    NodePressure,
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // serde's snake_case is the wire form; reuse it so a skip reason
        // and a JSON report never disagree about what a capability is
        // called.
        let name = serde_json::to_string(self).unwrap_or_default();
        write!(f, "{}", name.trim_matches('"'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::{Json, Router};

    fn statics() -> StaticCapabilities {
        StaticCapabilities {
            container_runtime: "process".to_string(),
            ..StaticCapabilities::default()
        }
    }

    #[test]
    fn mixed_nodes_report_container_and_allowlisted_host_backends() {
        for allowed in [false, true] {
            let report = ClusterCapabilities::derive(
                &StaticCapabilities {
                    container_runtime: "runc+process".into(),
                    process_workloads: allowed,
                    ..StaticCapabilities::default()
                },
                &WiredSubsystems::default(),
            );
            for capability in [Capability::ContainerRuntime, Capability::RuntimeRunc] {
                assert_eq!(report.state(capability), CapabilityState::Available);
            }
            assert_eq!(
                report.state(Capability::RuntimeApple),
                CapabilityState::Unavailable
            );
            let host = if allowed {
                CapabilityState::Available
            } else {
                CapabilityState::Unavailable
            };
            assert_eq!(report.state(Capability::RuntimeProcessGrill), host);
            assert_eq!(report.state(Capability::ProcessWorkloads), host);
            // Legacy testapp image placeholders are process-only; mixed nodes
            // require explicit exec/script rather than an image fallback.
            assert_eq!(
                report.state(Capability::ProcessRuntime),
                CapabilityState::Unavailable
            );
        }
    }

    #[test]
    fn wired_subsystems_are_reported_individually() {
        let wired = WiredSubsystems {
            metrics: true,
            logs: true,
            council: false,
            ..WiredSubsystems::default()
        };
        let capabilities = ClusterCapabilities::derive(&statics(), &wired);
        assert!(capabilities.metrics);
        assert!(capabilities.logs);
        assert!(!capabilities.council);
        assert!(!capabilities.registry);
    }

    #[test]
    fn capability_report_identifies_its_node_and_expires() {
        let statics = StaticCapabilities {
            node_id: "node-a".to_string(),
            ..statics()
        };
        let report = ClusterCapabilities::derive(&statics, &WiredSubsystems::default());
        assert_eq!(report.schema_version, CAPABILITY_SCHEMA_VERSION);
        assert_eq!(report.node_id, "node-a");
        assert_eq!(
            report.expires_at_unix_ms - report.observed_at_unix_ms,
            CAPABILITY_TTL_MILLIS
        );
    }

    #[test]
    fn the_environment_tag_is_carried_through() {
        let statics = StaticCapabilities {
            environment: Some("production".to_string()),
            ..statics()
        };
        let capabilities = ClusterCapabilities::derive(&statics, &WiredSubsystems::default());
        assert_eq!(capabilities.environment.as_deref(), Some("production"));
        assert!(capabilities.is_production());
    }

    #[test]
    fn no_environment_tag_is_not_production() {
        let capabilities = ClusterCapabilities::derive(&statics(), &WiredSubsystems::default());
        assert_eq!(capabilities.environment, None);
        assert!(!capabilities.is_production());
    }

    /// A guard that only matches one spelling is a guard that failed.
    #[test]
    fn production_is_matched_case_insensitively() {
        for spelling in ["production", "Production", "PRODUCTION"] {
            let statics = StaticCapabilities {
                environment: Some(spelling.to_string()),
                ..statics()
            };
            let capabilities = ClusterCapabilities::derive(&statics, &WiredSubsystems::default());
            assert!(capabilities.is_production(), "{spelling} must count");
        }
        let statics = StaticCapabilities {
            environment: Some("staging".to_string()),
            ..statics()
        };
        let capabilities = ClusterCapabilities::derive(&statics, &WiredSubsystems::default());
        assert!(!capabilities.is_production());
    }

    /// A worker has a membership table and no council seat, and is very much
    /// part of a cluster.
    #[test]
    fn a_worker_without_a_council_seat_is_still_clustered() {
        let wired = WiredSubsystems {
            council: false,
            member_count: Some(5),
            ..WiredSubsystems::default()
        };
        let capabilities = ClusterCapabilities::derive(
            &StaticCapabilities {
                cluster_mode: true,
                ..statics()
            },
            &wired,
        );
        assert!(capabilities.cluster);
        assert_eq!(capabilities.node_count, 5);
        assert!(capabilities.has(Capability::MultiNode));
    }

    #[test]
    fn a_standalone_node_is_a_cluster_of_one_not_zero() {
        let capabilities = ClusterCapabilities::derive(&statics(), &WiredSubsystems::default());
        assert!(!capabilities.cluster);
        assert_eq!(capabilities.node_count, 1);
        assert!(!capabilities.has(Capability::MultiNode));
    }

    #[test]
    fn multi_node_needs_three() {
        for (members, expected) in [(1, false), (2, false), (3, true), (9, true)] {
            let wired = WiredSubsystems {
                member_count: Some(members),
                ..WiredSubsystems::default()
            };
            let capabilities = ClusterCapabilities::derive(&statics(), &wired);
            assert_eq!(
                capabilities.has(Capability::MultiNode),
                expected,
                "{members} members"
            );
        }
    }

    /// `fault_injection` is derived rather than asserted: the Smoker API is
    /// always mounted, so a bare `true` would tell a caller nothing about
    /// whether a fault can actually do anything.
    #[test]
    fn fault_injection_reflects_what_can_actually_take_effect() {
        let bare = ClusterCapabilities::derive(&statics(), &WiredSubsystems::default());
        assert!(
            !bare.fault_injection,
            "a standalone non-Linux node without eBPF can apply no fault with a real effect"
        );

        let with_cgroups = ClusterCapabilities::derive(
            &StaticCapabilities {
                cgroup_faults: true,
                ..statics()
            },
            &WiredSubsystems::default(),
        );
        assert!(with_cgroups.fault_injection);

        let clustered = ClusterCapabilities::derive(
            &statics(),
            &WiredSubsystems {
                council: true,
                ..WiredSubsystems::default()
            },
        );
        assert!(
            clustered.fault_injection,
            "node-level faults quiesce the cluster plane, so a cluster is enough"
        );
    }

    #[test]
    fn missing_lists_only_absent_capabilities() {
        let wired = WiredSubsystems {
            metrics: true,
            member_count: Some(3),
            ..WiredSubsystems::default()
        };
        let capabilities = ClusterCapabilities::derive(&statics(), &wired);
        let missing = capabilities.missing(&[
            Capability::Metrics,
            Capability::MultiNode,
            Capability::Ebpf,
            Capability::Ingress,
        ]);
        assert_eq!(missing, vec![Capability::Ebpf, Capability::Ingress]);
        assert!(capabilities.missing(&[Capability::Metrics]).is_empty());
    }

    /// Skip reasons and JSON reports must call a capability the same thing.
    #[test]
    fn capability_display_matches_its_wire_form() {
        assert_eq!(
            Capability::ProcessWorkloads.to_string(),
            "process_workloads"
        );
        assert_eq!(Capability::MultiNode.to_string(), "multi_node");
        assert_eq!(Capability::Ebpf.to_string(), "ebpf");
    }

    #[test]
    fn capabilities_round_trip_through_json() {
        let capabilities = ClusterCapabilities::derive(
            &StaticCapabilities {
                environment: Some("staging".to_string()),
                container_runtime: "runc".to_string(),
                ebpf: true,
                cgroup_faults: true,
                ..StaticCapabilities::default()
            },
            &WiredSubsystems {
                metrics: true,
                council: true,
                member_count: Some(3),
                ..WiredSubsystems::default()
            },
        );
        let json = serde_json::to_string(&capabilities).unwrap();
        let decoded: ClusterCapabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, capabilities);
    }

    #[test]
    fn capability_evidence_distinguishes_absent_from_unknown() {
        let capabilities = ClusterCapabilities::derive_with_observations(
            &StaticCapabilities {
                cluster_mode: true,
                container_runtime: "runc".to_string(),
                ingress: true,
                ingress_cluster_tls: true,
                ..StaticCapabilities::default()
            },
            &WiredSubsystems {
                metrics: true,
                registry: true,
                member_count: None,
                ..WiredSubsystems::default()
            },
            CapabilityObservations::default(),
        );

        assert_eq!(
            capabilities.state(Capability::RuntimeRunc),
            CapabilityState::Available
        );
        assert_eq!(
            capabilities.state(Capability::RuntimeApple),
            CapabilityState::Unavailable
        );
        assert_eq!(
            capabilities.state(Capability::MetricsFresh),
            CapabilityState::Unknown
        );
        assert_eq!(
            capabilities.state(Capability::MultiNode),
            CapabilityState::Unknown
        );
        assert_eq!(
            capabilities.state(Capability::NodeKill),
            CapabilityState::Available
        );
        assert_eq!(
            capabilities.state(Capability::NodeDrain),
            CapabilityState::Available
        );
        assert_eq!(
            capabilities.state(Capability::NodePressure),
            CapabilityState::Unavailable
        );
    }

    /// #2242: the startup probe failed, but the controllers came on later.
    /// A fresh probe wins, and a failing one says what's missing.
    #[test]
    fn fresh_node_pressure_probe_overrides_the_startup_result() {
        let mut statics = statics();
        statics.node_pressure = false;
        let observed = |probe: Result<(), String>| {
            ClusterCapabilities::derive_with_observations(
                &statics,
                &WiredSubsystems::default(),
                CapabilityObservations {
                    node_pressure: Some(probe),
                    ..CapabilityObservations::default()
                },
            )
        };

        assert_eq!(
            observed(Ok(())).state(Capability::NodePressure),
            CapabilityState::Available
        );
        let refused = observed(Err("cgroup v2 cpu controller is unavailable".to_string()));
        assert_eq!(
            refused.state(Capability::NodePressure),
            CapabilityState::Unavailable
        );
        let evidence = refused
            .capabilities
            .iter()
            .find(|evidence| evidence.capability == Capability::NodePressure)
            .unwrap();
        assert!(
            evidence
                .details
                .iter()
                .any(|detail| detail.contains("cpu controller is unavailable")),
            "{:?}",
            evidence.details
        );
    }

    #[test]
    fn node_pressure_needs_a_successful_startup_probe() {
        let mut statics = statics();
        statics.node_pressure = true;
        statics.test_policy.max_node_pressure_cpu_percent = 80;
        statics.test_policy.max_node_pressure_memory_percent = 90;
        let capabilities = ClusterCapabilities::derive(&statics, &WiredSubsystems::default());
        assert_eq!(
            capabilities.state(Capability::NodePressure),
            CapabilityState::Available
        );
        let evidence = capabilities
            .capabilities
            .iter()
            .find(|evidence| evidence.capability == Capability::NodePressure)
            .unwrap();
        assert!(
            evidence
                .details
                .iter()
                .any(|detail| detail.contains("CPU ceiling 80%"))
        );
        assert!(
            evidence
                .details
                .iter()
                .any(|detail| detail.contains("memory target ceiling 90%"))
        );
    }

    #[test]
    fn stale_capability_evidence_is_unknown() {
        let mut capabilities = ClusterCapabilities::derive(&statics(), &WiredSubsystems::default());
        capabilities.expires_at_unix_ms = 0;

        assert_eq!(
            capabilities.state(Capability::ProcessRuntime),
            CapabilityState::Unknown
        );
    }

    #[test]
    fn capability_report_contains_reproduction_and_policy_fingerprints() {
        let capabilities = ClusterCapabilities::derive(
            &StaticCapabilities {
                node_id: "node-a".to_string(),
                cluster_name: "payments.prod".to_string(),
                runtime_version: Some("runc 1.4.0".to_string()),
                kernel: "Linux 6.8.0".to_string(),
                architecture: "aarch64".to_string(),
                rootless: false,
                ..statics()
            },
            &WiredSubsystems::default(),
        );

        assert_eq!(capabilities.cluster_name, "payments.prod");
        assert_eq!(capabilities.runtime.node_id, "node-a");
        assert_eq!(capabilities.runtime.name, "process");
        assert_eq!(capabilities.runtime.version.as_deref(), Some("runc 1.4.0"));
        assert_eq!(capabilities.runtime.kernel, "Linux 6.8.0");
        assert_eq!(capabilities.runtime.architecture, "aarch64");
        assert!(!capabilities.build.target.is_empty());
        assert!(!capabilities.operations.is_empty());
    }

    async fn authenticated_report(
        State(report): State<ClusterCapabilities>,
        headers: HeaderMap,
    ) -> Response {
        if headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some("Bearer cluster-secret")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        Json(report).into_response()
    }

    #[tokio::test]
    async fn peer_collection_uses_service_auth_and_validates_identity() {
        let report = ClusterCapabilities::derive(
            &StaticCapabilities {
                node_id: "node-1".to_string(),
                ..statics()
            },
            &WiredSubsystems::default(),
        );
        let app = Router::new()
            .route("/v1/capabilities", get(authenticated_report))
            .with_state(report);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let collected = collect_peer_capability(
            &crate::cluster::ClusterHttp::plaintext(),
            Some("cluster-secret"),
            "node-1",
            address,
            // A loopback fetch takes milliseconds; a busy host that missed
            // a 2 s deadline turned the evidence into Unknown (#2955).
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await;
        assert!(matches!(
            collected,
            CollectedNodeCapability::Evidence { ref node_id, .. } if node_id == "node-1"
        ));
        server.abort();
    }

    async fn authenticated_document(
        State(document): State<serde_json::Value>,
        headers: HeaderMap,
    ) -> Response {
        if headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            != Some("Bearer cluster-secret")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        Json(document).into_response()
    }

    /// What `node-1` answers, as JSON a test can bend into another
    /// release's shape.
    fn peer_document() -> serde_json::Value {
        let report = ClusterCapabilities::derive(
            &StaticCapabilities {
                node_id: "node-1".to_string(),
                ..statics()
            },
            &WiredSubsystems {
                metrics: true,
                ..WiredSubsystems::default()
            },
        );
        serde_json::to_value(report).unwrap()
    }

    /// Collect `node-1`'s report from a peer that answers `document`.
    async fn collect_document(document: serde_json::Value) -> CollectedNodeCapability {
        let app = Router::new()
            .route("/v1/capabilities", get(authenticated_document))
            .with_state(document);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let collected = collect_peer_capability(
            &crate::cluster::ClusterHttp::plaintext(),
            Some("cluster-secret"),
            "node-1",
            address,
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await;
        server.abort();
        collected
    }

    fn refusal(collected: CollectedNodeCapability) -> String {
        match collected {
            CollectedNodeCapability::Unknown { reason, .. } => reason,
            CollectedNodeCapability::Evidence { .. } => panic!("the report was accepted"),
        }
    }

    /// A rolling upgrade: the peer runs the next release, which added a
    /// field and raised the number. Its report still says everything this
    /// binary asks of one (#3404).
    #[tokio::test]
    async fn a_report_from_a_later_schema_with_a_field_this_binary_doesnt_know_is_used() {
        let mut document = peer_document();
        document["schema_version"] = (CAPABILITY_SCHEMA_VERSION + 1).into();
        document["added_by_a_later_release"] = serde_json::json!({ "anything": [1, 2, 3] });

        match collect_document(document).await {
            CollectedNodeCapability::Evidence {
                node_id, report, ..
            } => {
                assert_eq!(node_id, "node-1");
                assert_eq!(report.schema_version, CAPABILITY_SCHEMA_VERSION + 1);
                assert!(report.metrics);
                assert_eq!(
                    report.state(Capability::Metrics),
                    CapabilityState::Available
                );
                assert!(!report.build.version.is_empty());
            }
            CollectedNodeCapability::Unknown { reason, .. } => {
                panic!("a later release's report was dropped: {reason}")
            }
        }
    }

    #[tokio::test]
    async fn a_report_far_ahead_of_this_binary_is_used_too() {
        let mut document = peer_document();
        document["schema_version"] = u32::MAX.into();
        assert!(matches!(
            collect_document(document).await,
            CollectedNodeCapability::Evidence { .. }
        ));
    }

    /// Schemas 1 and 2 had no evidence list, fingerprints or policy, which
    /// is everything `state()` reads. The refusal says so, before a decode
    /// error can say "missing field" instead.
    #[tokio::test]
    async fn a_report_older_than_the_oldest_readable_schema_is_refused_by_name() {
        let mut document = peer_document();
        document["schema_version"] = (OLDEST_READABLE_CAPABILITY_SCHEMA - 1).into();
        document.as_object_mut().unwrap().remove("capabilities");
        assert_eq!(
            refusal(collect_document(document).await),
            format!(
                "peer capability report has schema {}, older than {}, the oldest this binary \
                 reads: upgrade that node",
                OLDEST_READABLE_CAPABILITY_SCHEMA - 1,
                OLDEST_READABLE_CAPABILITY_SCHEMA
            )
        );
    }

    /// A readable number doesn't excuse a shape this binary can't decode.
    /// The reason names the peer's number beside ours, so a reader can tell
    /// a newer release from a broken one.
    #[tokio::test]
    async fn a_report_that_doesnt_decode_is_refused_naming_both_schemas() {
        let mut document = peer_document();
        document["schema_version"] = (CAPABILITY_SCHEMA_VERSION + 1).into();
        document.as_object_mut().unwrap().remove("node_id");
        let reason = refusal(collect_document(document).await);
        assert!(
            reason.starts_with(&format!(
                "peer capability report (schema {}; this binary writes {}) can't be read: ",
                CAPABILITY_SCHEMA_VERSION + 1,
                CAPABILITY_SCHEMA_VERSION
            )),
            "{reason}"
        );
        assert!(reason.contains("missing field `node_id`"), "{reason}");

        let reason = refusal(collect_document(serde_json::json!(["not", "a", "report"])).await);
        assert!(
            reason.starts_with("peer capability report can't be read: "),
            "{reason}"
        );
    }

    fn accepted(collected: CollectedNodeCapability) -> (ClusterCapabilities, Vec<String>) {
        match collected {
            CollectedNodeCapability::Evidence { report, unread, .. } => (*report, unread),
            CollectedNodeCapability::Unknown { reason, .. } => {
                panic!("the report was dropped: {reason}")
            }
        }
    }

    /// The peer runs a release that added a capability. The entry this
    /// binary can't name is left out and named beside the report; every
    /// entry it can name is used as before (#3404).
    #[tokio::test]
    async fn an_evidence_entry_this_binary_cannot_name_is_skipped_and_the_rest_is_used() {
        let mut document = peer_document();
        document["schema_version"] = (CAPABILITY_SCHEMA_VERSION + 1).into();
        let entries = document["capabilities"].as_array().unwrap().len();
        let mut added = document["capabilities"][0].clone();
        added["capability"] = "teleportation".into();
        added["added_by_a_later_release"] = true.into();
        document["capabilities"]
            .as_array_mut()
            .unwrap()
            .insert(0, added);

        let (report, unread) = accepted(collect_document(document).await);
        assert_eq!(unread, ["capability teleportation"]);
        assert_eq!(report.capabilities.len(), entries);
        assert_eq!(
            report.state(Capability::Metrics),
            CapabilityState::Available
        );
        assert_eq!(report.state(Capability::Logs), CapabilityState::Unavailable);
    }

    /// Skipping is for names only. An entry this binary can name, in a
    /// shape it can't read, says something this binary would act on, so
    /// the whole report is refused.
    #[tokio::test]
    async fn an_entry_with_a_known_name_that_is_malformed_is_still_refused() {
        let mut document = peer_document();
        document["capabilities"][0]["state"] = "sideways".into();
        let reason = refusal(collect_document(document).await);
        assert!(reason.contains("can't be read"), "{reason}");
        assert!(reason.contains("sideways"), "{reason}");

        let mut document = peer_document();
        document["capabilities"][0]
            .as_object_mut()
            .unwrap()
            .remove("expires_at_unix_ms");
        let reason = refusal(collect_document(document).await);
        assert!(
            reason.contains("missing field `expires_at_unix_ms`"),
            "{reason}"
        );

        // A name that isn't a string is no name at all.
        let mut document = peer_document();
        document["capabilities"][0]["capability"] = 7.into();
        let reason = refusal(collect_document(document).await);
        assert!(reason.contains("can't be read"), "{reason}");

        let mut document = peer_document();
        document["test_policy"]["safety_class"] = "lunar".into();
        let reason = refusal(collect_document(document).await);
        assert!(reason.contains("can't be read"), "{reason}");
        assert!(reason.contains("lunar"), "{reason}");

        let mut document = peer_document();
        document["service_endpoints"]["registry"] = 5.into();
        let reason = refusal(collect_document(document).await);
        assert!(reason.contains("can't be read"), "{reason}");
    }

    /// A later release may declare a listener this binary has no use for.
    #[tokio::test]
    async fn an_endpoint_this_binary_doesnt_know_is_left_out_and_named() {
        let mut document = peer_document();
        document["service_endpoints"]["registry"] = "http://10.0.0.1:5050".into();
        document["service_endpoints"]["dashboard"] = "http://10.0.0.1:7070".into();

        let (report, unread) = accepted(collect_document(document).await);
        assert_eq!(unread, ["service_endpoints.dashboard"]);
        assert_eq!(
            report.service_endpoints.registry.as_deref(),
            Some("http://10.0.0.1:5050")
        );
    }

    /// A peer's policy is what that peer enforces on requests sent to it.
    /// Nothing here decides anything from it, so a rule this binary can't
    /// read is left out, and named, so the view never passes for complete.
    #[tokio::test]
    async fn policy_this_binary_cannot_name_is_left_out_and_named() {
        let mut document = peer_document();
        document["test_policy"]["max_lease_seconds"] = 120.into();
        document["test_policy"]["forbidden_hours"] = serde_json::json!(["09:00-17:00"]);
        document["test_policy"]["allowed_operations"] =
            serde_json::json!(["inject_workload_faults", "bend_time"]);
        let operations = document["operations"].as_array().unwrap().len();
        let mut added = document["operations"][0].clone();
        added["operation"] = "bend_time".into();
        document["operations"].as_array_mut().unwrap().push(added);

        let (report, unread) = accepted(collect_document(document).await);
        assert_eq!(
            unread,
            [
                "operation bend_time",
                "test_policy.allowed_operations bend_time",
                "test_policy.forbidden_hours",
            ]
        );
        assert_eq!(report.operations.len(), operations);
        assert_eq!(report.test_policy.max_lease_seconds, 120);
        assert_eq!(
            report.test_policy.allowed_operations,
            [crate::testkit::safety::OperationPermission::InjectWorkloadFaults].into()
        );
    }

    /// Only the read of a peer's report is lenient. The same types still
    /// refuse a field they don't know anywhere else, which is what catches
    /// a misspelt key in `[testing]`. And a report with nothing left out
    /// is written exactly as before.
    #[tokio::test]
    async fn the_types_stay_strict_and_a_fully_read_report_has_no_unread_list() {
        let error = serde_json::from_value::<crate::testkit::safety::ClusterTestPolicy>(
            serde_json::json!({ "max_lease_second": 5 }),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown field"), "{error}");
        let error =
            serde_json::from_value::<ServiceEndpoints>(serde_json::json!({ "dashboard": "x" }))
                .unwrap_err();
        assert!(error.to_string().contains("unknown field"), "{error}");
        assert!(serde_json::from_value::<Capability>("teleportation".into()).is_err());

        let collected = collect_document(peer_document()).await;
        let written = serde_json::to_value(&collected).unwrap();
        assert!(written.get("unread").is_none(), "{written}");
        let (_, unread) = accepted(collected);
        assert!(unread.is_empty());
    }

    /// `retain_fields_of` learns a struct's fields from what its default
    /// value serialises to. A field that serialisation leaves out (one
    /// given `skip_serializing_if`, say) would stop being known: a peer's
    /// value for it would be set aside as "unread" and vanish from the
    /// report. So both structs are written here with every field named and
    /// no `..Default::default()`: a new field doesn't compile until it's
    /// added, and then it has to come through the set-aside untouched.
    #[test]
    fn every_field_this_binary_knows_survives_the_set_aside() {
        use crate::testkit::safety::{ClusterSafetyClass, ClusterTestPolicy, OperationPermission};

        let endpoints = ServiceEndpoints {
            registry: Some("https://10.0.0.1:5050".to_string()),
            ingress_http: Some("http://10.0.0.1:80".to_string()),
            ingress_https: Some("https://10.0.0.1:443".to_string()),
        };
        let policy = ClusterTestPolicy {
            safety_class: ClusterSafetyClass::Development,
            allowed_operations: [OperationPermission::InjectWorkloadFaults].into(),
            allow_protected_mutation: true,
            max_lease_seconds: 120,
            max_node_pressure_cpu_percent: 40,
            max_node_pressure_memory_percent: 50,
            external_probe_allowlist: vec!["example.com:443".to_string()],
        };
        let mut document = serde_json::json!({
            "service_endpoints": endpoints,
            "test_policy": policy,
        });
        let before = document.clone();

        let unread = set_aside_what_this_binary_cannot_name(&mut document);

        assert_eq!(unread, Vec::<UnreadName>::new());
        assert_eq!(document, before);
        let read: ServiceEndpoints =
            serde_json::from_value(document["service_endpoints"].clone()).unwrap();
        assert_eq!(read, endpoints);
        let read: ClusterTestPolicy =
            serde_json::from_value(document["test_policy"].clone()).unwrap();
        assert_eq!(read, policy);
    }

    /// `relish` reads a cluster view that a later release collected. Each
    /// entry's report gets the set-aside, and the names join the entry's
    /// own `unread` once each; an entry with nothing left out gains no
    /// list, and one with no report is left alone.
    #[test]
    fn a_cluster_view_is_read_entry_by_entry_and_each_unread_name_is_listed_once() {
        let mut newer = peer_document();
        newer["capabilities"][0]["capability"] = "teleportation".into();
        newer["test_policy"]["forbidden_hours"] = serde_json::json!([]);
        let view = serde_json::json!({
            "schema_version": CAPABILITY_SCHEMA_VERSION + 1,
            "collected_by": "node-1",
            "observed_at_unix_ms": 1,
            "deadline_at_unix_ms": 2,
            "nodes": [
                { "status": "evidence", "node_id": "node-1", "address": "local",
                  "report": newer,
                  "unread": ["capability warp_drive", "capability teleportation"] },
                { "status": "evidence", "node_id": "node-1", "address": "10.0.0.2:9117",
                  "report": peer_document() },
                { "status": "unknown", "node_id": "node-3", "address": "10.0.0.3:9117",
                  "reason": "timed out" },
            ],
        });

        let read = read_cluster_report(view).unwrap();
        let unread: Vec<Option<&[String]>> = read
            .nodes
            .iter()
            .map(|entry| match entry {
                CollectedNodeCapability::Evidence { unread, .. } => Some(unread.as_slice()),
                CollectedNodeCapability::Unknown { .. } => None,
            })
            .collect();
        let first = [
            "capability warp_drive".to_string(),
            "capability teleportation".to_string(),
            "test_policy.forbidden_hours".to_string(),
        ];
        assert_eq!(unread, [Some(first.as_slice()), Some(&[][..]), None]);
        let written = serde_json::to_value(&read.nodes[1]).unwrap();
        assert!(written.get("unread").is_none(), "{written}");

        // A view this binary can name and can't read is still refused.
        let mut broken = peer_document();
        broken["test_policy"]["safety_class"] = "lunar".into();
        let error = read_cluster_report(serde_json::json!({
            "schema_version": CAPABILITY_SCHEMA_VERSION,
            "collected_by": "node-1",
            "observed_at_unix_ms": 1,
            "deadline_at_unix_ms": 2,
            "nodes": [{ "status": "evidence", "node_id": "node-1", "address": "local",
                        "report": broken }],
        }))
        .unwrap_err();
        assert!(error.to_string().contains("lunar"), "{error}");
    }

    #[tokio::test]
    async fn a_report_from_another_node_or_a_stale_one_is_refused() {
        let mut document = peer_document();
        document["node_id"] = "node-9".into();
        assert_eq!(
            refusal(collect_document(document).await),
            "peer identity mismatch: expected node-1, received node-9"
        );

        let mut document = peer_document();
        document["expires_at_unix_ms"] = 1.into();
        assert_eq!(
            refusal(collect_document(document).await),
            "peer capability evidence is stale"
        );
    }

    #[tokio::test]
    async fn peer_collection_never_falls_back_without_service_auth() {
        let collected = collect_peer_capability(
            &crate::cluster::ClusterHttp::plaintext(),
            None,
            "node-2",
            "127.0.0.1:9".parse().unwrap(),
            tokio::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .await;
        assert!(matches!(
            collected,
            CollectedNodeCapability::Unknown { reason, .. }
                if reason.contains("unauthenticated fallback refused")
        ));
    }
}
