/// Node configuration (node.toml).
///
/// Each Reliaburger node is configured via a single TOML file.
/// A minimal node can join a cluster with just `[cluster] join = [...]`.
/// All other sections have sensible defaults.
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Top-level node configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    pub node: NodeSection,
    pub cluster: ClusterSection,
    pub storage: StorageSection,
    pub resources: ResourcesSection,
    pub network: NetworkSection,
    pub reporting_tree: ReportingTreeSection,
    pub reconstruction: ReconstructionSection,
    pub images: ImagesSection,
    pub metrics: MetricsSection,
    pub logs: LogsSection,
    pub alerts: AlertsSection,
    pub process_workloads: super::process_workloads::ProcessWorkloadsConfig,
    /// `[secret_providers.<name>]`: the exec secret providers this node runs
    /// for `PROVIDER[name:path]` env values, and the allowlist of their
    /// binaries (#1123). Empty by default: a node runs no provider.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub secret_providers: BTreeMap<
        crate::sesame::secret_provider::ProviderName,
        crate::sesame::secret_provider::SecretProviderConfig,
    >,
    pub security: SecuritySection,
    /// GitOps configuration (optional — only needed if GitOps is enabled).
    #[serde(default)]
    pub gitops: Option<crate::lettuce::types::GitOpsConfig>,
    pub ingress: IngressSection,
    pub dns: DnsSection,
    pub ebpf: EbpfSection,
    pub upgrades: UpgradeSection,
    pub smoker: SmokerSection,
    pub runtime: RuntimeSection,
    /// Server-owned permissions and limits for Phase 15 diagnostics.
    pub testing: crate::testkit::safety::ClusterTestPolicy,
}

impl NodeConfig {
    /// Refuse log or metric storage caps larger than the filesystem they
    /// live on (`filesystem_bytes`): such a cap would never prune before the
    /// disk filled. `0` (unlimited) is an explicit opt-out and passes.
    pub fn validate_storage_caps(
        &self,
        filesystem_bytes: u64,
    ) -> Result<(), super::error::ConfigError> {
        for (context, cap_mb) in [
            ("logs", self.logs.max_storage_mb),
            ("metrics", self.metrics.max_storage_mb),
        ] {
            if cap_mb.saturating_mul(1024 * 1024) > filesystem_bytes {
                return Err(super::error::ConfigError::Validation {
                    field: "max_storage_mb".to_string(),
                    context: context.to_string(),
                    reason: format!(
                        "{cap_mb} MB is larger than the {} MB filesystem holding the data directory; \
                         lower it, or set 0 to opt out of the cap",
                        filesystem_bytes / (1024 * 1024)
                    ),
                });
            }
        }
        Ok(())
    }

    /// Parse node configuration from a TOML string.
    pub fn parse(toml: &str) -> Result<Self, super::error::ConfigError> {
        Ok(toml::from_str(toml)?)
    }

    /// Parse node configuration from a file.
    pub fn from_file(path: &std::path::Path) -> Result<Self, super::error::ConfigError> {
        let content = std::fs::read_to_string(path).map_err(|source| {
            super::error::ConfigError::ReadFile {
                path: path.to_path_buf(),
                cause: source,
            }
        })?;
        Self::parse(&content)
    }
}

/// Smoker fault-injection limits (`[smoker]`).
///
/// A chaos fault is a bounded experiment. `default_duration_secs` is applied
/// when a fault names no duration; `max_duration_secs` rejects one asking to
/// live longer. Both are enforced server-side, beneath which the 24h hard
/// ceiling in `FaultRule::new` still applies as a backstop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SmokerSection {
    /// Duration applied when a fault is injected without one. Default 600s.
    pub default_duration_secs: u64,
    /// Ceiling on a fault's requested duration. Default 3600s.
    pub max_duration_secs: u64,
}

impl Default for SmokerSection {
    fn default() -> Self {
        Self {
            default_duration_secs: 600,
            max_duration_secs: 3600,
        }
    }
}

impl SmokerSection {
    /// Convert into the runtime [`SmokerConfig`](crate::smoker::config::SmokerConfig).
    pub fn to_smoker_config(&self) -> crate::smoker::config::SmokerConfig {
        crate::smoker::config::SmokerConfig {
            default_duration: std::time::Duration::from_secs(self.default_duration_secs),
            max_duration: std::time::Duration::from_secs(self.max_duration_secs),
        }
    }
}

/// Container runtime command limits (`[runtime]`).
///
/// Bun never reports a workload stopped until the runtime confirms its exit.
/// `stop_confirmation_timeout_secs` bounds each step of that proof: the
/// runtime accepting a graceful stop request, accepting a force-kill request,
/// and reporting the exit after a kill. It is separate from an app's drain
/// grace, which is how long the workload itself gets to finish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSection {
    /// Seconds each stop or kill confirmation step may take. Default 10.
    pub stop_confirmation_timeout_secs: u64,
    /// Capabilities an app's `[app.x.runtime] capabilities` may add on
    /// this node (#1122). Empty by default: none. Each is named; there is
    /// no wildcard.
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub allowed_capabilities: std::collections::BTreeSet<crate::grill::knobs::Capability>,
    /// Namespaced sysctls an app may set on this node: exact names, or a
    /// `net.` or `fs.mqueue.` prefix ending in `.*`. Empty by default.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_sysctls: Vec<crate::grill::knobs::SysctlPattern>,
    /// Host devices an app may pass in on this node, by path under `/dev`.
    /// Empty by default.
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub allowed_devices: std::collections::BTreeSet<crate::grill::knobs::DevicePath>,
}

impl Default for RuntimeSection {
    fn default() -> Self {
        Self {
            stop_confirmation_timeout_secs: 10,
            allowed_capabilities: Default::default(),
            allowed_sysctls: Vec::new(),
            allowed_devices: Default::default(),
        }
    }
}

impl RuntimeSection {
    /// The runtime knobs this node's `[runtime]` section allows (#1122).
    pub fn knob_allowlist(&self) -> crate::grill::knobs::RuntimeAllowlist {
        crate::grill::knobs::RuntimeAllowlist {
            capabilities: self.allowed_capabilities.clone(),
            sysctls: self.allowed_sysctls.clone(),
            devices: self.allowed_devices.clone(),
        }
    }

    /// The per-step deadline for confirming a stop or force-kill.
    pub fn stop_confirmation_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.stop_confirmation_timeout_secs)
    }
}

/// DNS responder configuration.
///
/// Disabled by default: the standard runc listen address is `0.0.0.0:53`
/// and binding port 53 needs root, so it must be an explicit choice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DnsSection {
    /// Start the `.internal` DNS responder on this node.
    pub enabled: bool,
    /// Listen address, e.g. "0.0.0.0:53" for rootful runc.
    pub listen: String,
    /// Upstream resolver for non-`.internal` names, as `address:port`.
    ///
    /// `None` (the default) uses the host's own resolvers: the `nameserver`
    /// lines of `/etc/resolv.conf`, tried in order.
    pub upstream: Option<String>,
    /// Restrict the `.internal` zone to container-reachable (loopback /
    /// private-range) sources. On by default so the internal topology
    /// isn't exposed to public clients; disable only for debugging.
    pub restrict_sources: bool,
}

impl Default for DnsSection {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "0.0.0.0:53".to_string(),
            upstream: None,
            restrict_sources: true,
        }
    }
}

/// The host's resolver configuration, read when `[dns] upstream` is unset.
pub const HOST_RESOLV_CONF: &str = "/etc/resolv.conf";

/// The port every `nameserver` in a resolver file answers on: the format
/// can't name another one.
pub const NAMESERVER_PORT: u16 = 53;

impl DnsSection {
    /// Convert into the Onion DNS responder's config type, reading the
    /// host's resolvers from [`HOST_RESOLV_CONF`] when `upstream` is unset.
    ///
    /// Fails when the listen or upstream addresses don't parse, or when no
    /// upstream is usable.
    pub fn to_dns_config(&self) -> Result<crate::onion::dns::DnsConfig, super::error::ConfigError> {
        self.to_dns_config_from(std::path::Path::new(HOST_RESOLV_CONF), NAMESERVER_PORT)
    }

    /// [`Self::to_dns_config`] with the resolver file at `resolv_conf`, whose
    /// nameservers answer on `nameserver_port` ([`NAMESERVER_PORT`] outside
    /// tests).
    pub fn to_dns_config_from(
        &self,
        resolv_conf: &std::path::Path,
        nameserver_port: u16,
    ) -> Result<crate::onion::dns::DnsConfig, super::error::ConfigError> {
        let listen_addr: std::net::SocketAddr =
            self.listen
                .parse()
                .map_err(|_| super::error::ConfigError::InvalidValue {
                    field: "dns.listen".to_string(),
                    value: self.listen.clone(),
                })?;
        let upstreams = match &self.upstream {
            Some(upstream) => {
                vec![
                    upstream
                        .parse()
                        .map_err(|_| super::error::ConfigError::InvalidValue {
                            field: "dns.upstream".to_string(),
                            value: upstream.clone(),
                        })?,
                ]
            }
            None => {
                // A missing file is the same as one with no nameservers.
                let contents = std::fs::read_to_string(resolv_conf).unwrap_or_default();
                resolv_conf_nameservers(&contents, nameserver_port, listen_addr)
            }
        };
        if upstreams.is_empty() {
            return Err(super::error::ConfigError::Validation {
                field: "dns.upstream".to_string(),
                context: "node config".to_string(),
                reason: format!(
                    "{} names no usable nameserver; set [dns] upstream",
                    resolv_conf.display()
                ),
            });
        }
        Ok(crate::onion::dns::DnsConfig {
            listen_addr,
            upstreams,
            upstream_timeout: std::time::Duration::from_secs(2),
            source_namespaces: tokio::sync::watch::channel(
                crate::onion::dns::DnsSourceNamespaces::default(),
            )
            .1,
            source_acl: crate::onion::dns::SourceAcl {
                restrict_to_private: self.restrict_sources,
            },
        })
    }
}

/// The `nameserver` addresses in a resolver file, in order, each on `port`.
///
/// Skips any equal to `own_listen`, Bun's own DNS address, so the responder
/// never forwards to itself. Lines that aren't an IP address (comments, a
/// link-local address with a `%zone`) are skipped too.
pub fn resolv_conf_nameservers(
    contents: &str,
    port: u16,
    own_listen: std::net::SocketAddr,
) -> Vec<std::net::SocketAddr> {
    contents
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            match (words.next(), words.next()) {
                (Some("nameserver"), Some(address)) => address.parse().ok(),
                _ => None,
            }
        })
        .map(|ip: std::net::IpAddr| std::net::SocketAddr::new(ip, port))
        .filter(|address| *address != own_listen)
        .collect()
}

/// eBPF data-path configuration (Onion service resolution, Smoker
/// network faults, Sesame egress allowlists).
///
/// Disabled by default: loading eBPF programs needs root, a 5.8+ kernel
/// and cgroup v2, and it is Linux-only. Builds with the `ebpf` feature embed
/// the matching object, so packaged binaries need no build directory.
/// `program_dir` explicitly overrides the embedded object for development.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EbpfSection {
    /// Load and attach the eBPF programs on this node at startup.
    pub enabled: bool,
    /// Optional directory overriding the version-matched embedded `.bpf.o` object.
    pub program_dir: Option<PathBuf>,
    /// Root cgroup v2 path to attach the connect hook to.
    pub cgroup_path: PathBuf,
    /// How often (seconds) to reconcile the kernel egress/firewall maps
    /// against live instances — deleting entries whose cgroup no longer
    /// maps to a running workload and reinstalling entries a live
    /// instance lost (e.g. across a Bun restart). `0` disables the sweep.
    pub sweep_interval_secs: u64,
}

impl Default for EbpfSection {
    fn default() -> Self {
        Self {
            enabled: false,
            program_dir: None,
            cgroup_path: PathBuf::from("/sys/fs/cgroup"),
            sweep_interval_secs: 60,
        }
    }
}

impl EbpfSection {
    /// Return the explicit object directory override. `None` selects the
    /// version-matched object embedded in an eBPF-enabled Linux binary.
    pub fn resolve_program_dir(&self) -> Option<PathBuf> {
        self.program_dir.clone()
    }
}

/// Wrapper ingress proxy configuration.
///
/// Disabled by default: enabling binds real listeners on the node, so
/// it must be an explicit choice. Ports default to the standard 80/443
/// (bun typically runs as root in cluster VMs); tests override with
/// port 0 to get ephemeral assignments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IngressSection {
    /// Bind the ingress listeners on this node.
    pub enabled: bool,
    /// HTTP listen port.
    pub http_port: u16,
    /// HTTPS listen port.
    pub https_port: u16,
    /// TLS certificate PEM path. Self-signed at startup if unset.
    pub tls_cert: Option<PathBuf>,
    /// TLS private key PEM path.
    pub tls_key: Option<PathBuf>,
    /// Maximum requests in flight at once; a request past it gets 503.
    /// This counts requests, not open connections.
    pub max_connections: usize,
    /// Largest request body the ingress forwards; a larger one gets 413.
    pub max_request_body_bytes: usize,
    /// Bytes every request body being buffered may hold between them; a
    /// request whose body won't fit in what is left gets 503.
    pub request_body_budget_bytes: usize,
    /// Connections the HTTP and HTTPS listeners hold open between them; a
    /// connection past it is closed at once.
    pub max_open_connections: usize,
    /// TLS handshakes one client address may have in progress at once.
    pub max_tls_handshakes_per_source: usize,
    /// The ACME directory `tls = "acme"` routes get certificates from
    /// (#1667). Let's Encrypt production when unset. Seeds the cluster's
    /// setting, with `acme_contact`; see [`IngressSection::acme_settings`].
    pub acme_directory: Option<String>,
    /// The email address the ACME CA may write to about the cluster's
    /// account. Without one, the cluster has no account and refuses
    /// `tls = "acme"` routes.
    pub acme_contact: Option<String>,
    /// A PEM file of extra roots to trust for the TLS connection to the
    /// ACME directory, such as Pebble's. Public CAs need none.
    pub acme_ca_root: Option<PathBuf>,
    /// The interface a failover address goes on (#2109). Unset, the node
    /// uses the interface with an address of its own on the failover
    /// address's segment; set it only when that can't be found.
    pub address_interface: Option<String>,
}

impl Default for IngressSection {
    fn default() -> Self {
        Self {
            enabled: false,
            http_port: 80,
            https_port: 443,
            tls_cert: None,
            tls_key: None,
            max_connections: 10_000,
            max_request_body_bytes: 10 * 1024 * 1024,
            request_body_budget_bytes: 256 * 1024 * 1024,
            max_open_connections: 32_768,
            max_tls_handshakes_per_source: 16,
            acme_directory: None,
            acme_contact: None,
            acme_ca_root: None,
            address_interface: None,
        }
    }
}

/// Whether `name` can be a Linux interface name, as `address_interface`
/// must: it goes into a `/sys/class/net/` path and onto `ip`'s command line.
fn is_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 15
        && !name.starts_with('-')
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

impl IngressSection {
    /// Validate the operator-supplied TLS material as one atomic setting.
    ///
    /// Supplying only one half would otherwise make Wrapper silently ignore
    /// it and generate its development certificate.
    pub fn validate(&self) -> Result<(), super::error::ConfigError> {
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            return Err(super::error::ConfigError::Validation {
                field: "tls_cert/tls_key".to_string(),
                context: "ingress".to_string(),
                reason: "must either both be set or both be omitted".to_string(),
            });
        }
        if let Some(interface) = &self.address_interface
            && !is_interface_name(interface)
        {
            return Err(super::error::ConfigError::Validation {
                field: "address_interface".to_string(),
                context: "ingress".to_string(),
                reason: format!(
                    "{interface:?} isn't an interface name: 1 to 15 letters, digits, '.', '_' or '-'"
                ),
            });
        }
        if self.acme_contact.is_none()
            && (self.acme_directory.is_some() || self.acme_ca_root.is_some())
        {
            return Err(super::error::ConfigError::Validation {
                field: "acme_contact".to_string(),
                context: "ingress".to_string(),
                reason: "acme_directory and acme_ca_root need acme_contact, the email \
                         address the ACME CA writes to"
                    .to_string(),
            });
        }
        // The root file is read when the settings are seeded; its contents
        // are checked there, with the directory and the contact.
        let settings = crate::wrapper::acme::AcmeSettings {
            directory: self.acme_directory_or_default().to_string(),
            contact: self.acme_contact.clone().unwrap_or_default(),
            directory_roots_pem: None,
        };
        match &self.acme_contact {
            Some(_) => {
                settings
                    .validate()
                    .map_err(|reason| super::error::ConfigError::Validation {
                        field: "acme_directory/acme_contact".to_string(),
                        context: "ingress".to_string(),
                        reason,
                    })
            }
            None => Ok(()),
        }
    }

    fn acme_directory_or_default(&self) -> &str {
        self.acme_directory
            .as_deref()
            .unwrap_or(crate::wrapper::acme::state::LETS_ENCRYPT_DIRECTORY)
    }

    /// The cluster ACME settings this section seeds, or `None` when it names
    /// no `acme_contact`. Reads `acme_ca_root` from disk.
    pub fn acme_settings(
        &self,
    ) -> Result<Option<crate::wrapper::acme::AcmeSettings>, super::error::ConfigError> {
        let Some(contact) = &self.acme_contact else {
            return Ok(None);
        };
        let refuse = |field: &str, reason: String| super::error::ConfigError::Validation {
            field: field.to_string(),
            context: "ingress".to_string(),
            reason,
        };
        let directory_roots_pem = match &self.acme_ca_root {
            Some(path) => Some(std::fs::read_to_string(path).map_err(|error| {
                refuse(
                    "acme_ca_root",
                    format!("can't read {}: {error}", path.display()),
                )
            })?),
            None => None,
        };
        let settings = crate::wrapper::acme::AcmeSettings {
            directory: self.acme_directory_or_default().to_string(),
            contact: contact.clone(),
            directory_roots_pem,
        };
        settings
            .validate()
            .map_err(|reason| refuse("acme_directory/acme_contact/acme_ca_root", reason))?;
        Ok(Some(settings))
    }

    /// Convert into the Wrapper subsystem's config type.
    pub fn to_wrapper_config(&self) -> crate::wrapper::types::WrapperConfig {
        crate::wrapper::types::WrapperConfig {
            http_port: self.http_port,
            https_port: self.https_port,
            max_connections: self.max_connections,
            max_request_body_bytes: self.max_request_body_bytes,
            request_body_budget_bytes: self.request_body_budget_bytes,
            max_open_connections: self.max_open_connections,
            max_tls_handshakes_per_source: self.max_tls_handshakes_per_source,
            tls_cert_path: self.tls_cert.clone(),
            tls_key_path: self.tls_key.clone(),
            ..crate::wrapper::types::WrapperConfig::default()
        }
    }
}

/// Security material paths.
///
/// Points a clustered node at the secrets `relish init` produces. Both are
/// optional so single-node and pre-security configs keep parsing. Every
/// clustered node needs `master_key_path` (to build its wrapping IKM); only the
/// bootstrap node needs `bootstrap_path` (it seeds the initial `SecurityState`
/// into Raft, which then replicates to everyone else).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecuritySection {
    /// Path to the hex-encoded 32-byte cluster master key (`{cluster}-master.key`).
    pub master_key_path: Option<PathBuf>,
    /// Path to the initial security bootstrap (`{cluster}-security-bootstrap.json`).
    pub bootstrap_path: Option<PathBuf>,
    /// Directory holding this node's identity (certificate, private key and
    /// CA chain). Defaults to `{storage.data}/identity`. Written by
    /// `relish init` on the bootstrap node and by `relish join` on joiners.
    pub identity_dir: Option<PathBuf>,
    /// Require mTLS on the internal listeners (Raft RPC, agent API,
    /// reporting). With this set a node refuses to bootstrap without an
    /// identity on disk, and a joiner starts in enrollment mode until
    /// `relish join` installs one. Defaults to `true`, so a config that
    /// omits it fails closed; `false` is the explicit plaintext opt-in.
    /// Single-node `bun` (no `--cluster`) doesn't read it.
    pub require_mtls: bool,
    /// Joining peers allowed through the perimeter to management and cluster
    /// ports before membership exists: bare addresses, or IPv4/IPv6 CIDRs for
    /// a network new nodes may join from (a fleet that grows later). Container
    /// host ports stay closed to them. `/0` and CIDRs with host bits set are
    /// rejected at load. Does not change protocol authentication.
    pub bootstrap_peers: Vec<String>,
    /// Operator networks allowed through the perimeter firewall to this node's
    /// API port (`--listen`, default 9117) and to no other port. IPv4 or IPv6
    /// CIDRs, or bare addresses for a single host. `/0` and CIDRs with host
    /// bits set are rejected at load. Empty by default: only cluster members,
    /// bootstrap peers and loopback reach the API. API authentication is
    /// unchanged; this only affects the packet filter.
    pub operator_cidrs: Vec<String>,

    /// Acknowledge running cluster transports (gossip, Raft, reporting) in
    /// the clear on a routable address. Without `require_mtls`, a clustered
    /// node refuses to bind these unauthenticated transports on a non-loopback
    /// address unless this is explicitly set — otherwise any host that can
    /// reach the ports could inject Raft RPCs, forge reports or gossip a
    /// poison leader hint. Loopback-only plaintext clusters (single-host dev)
    /// don't need it; `relish init --development-plaintext` sets it for its
    /// deliberately-insecure local cluster.
    pub allow_insecure_cluster: bool,

    /// Development only: move a replica's volumes (#657) on a cluster with
    /// no node certificates. A volume is pulled over the source's API, and
    /// without certificates the source can't tell which node asks, so a
    /// volume move is refused unless this is set: on the leader for the
    /// move to be admitted, and on the source for it to serve the volume.
    /// Set it on every node of a development cluster, never in production.
    pub allow_insecure_volume_transfer: bool,

    /// Development-only: shorten the node leaf and cluster-issued ingress leaf
    /// lifetimes to this many seconds, so a soak run sees many renewals a day
    /// instead of one every six months. Accepted only with
    /// `[testing] safety_class = "development"`, and only between 600 seconds
    /// and the 90-day ingress default. It applies where the leaf is signed:
    /// the council leader for node renewals, the signing member for joins,
    /// each node for its own ingress leaves.
    pub leaf_lifetime_override_secs: Option<u64>,

    /// API token defaults (`[security.tokens]`).
    pub tokens: TokensSection,

    /// What an app's spec read (`GET /v1/apps/{app}/{namespace}/spec`,
    /// `relish agent spec`, `relish apps NAME --spec`) and its deploy
    /// history leave out (#2857): `"secrets"` (the default) hides only what
    /// looks secret, `"all"` hides every env value. The strictest setting
    /// among the nodes an answer passes through wins (the leader and the
    /// node asked, for the spec read; every node that answered, for the
    /// history), so setting it on every node makes it hold cluster-wide.
    pub spec_redaction: SpecRedaction,
}

/// How much of an app's env the spec read hides (`[security]
/// spec_redaction`).
///
/// Ordered loosest first, so `max` picks the stricter of two.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecRedaction {
    /// Hide encrypted values, values under a name that names a secret
    /// (`DB_PASSWORD`, `API_TOKEN`) and values that look like a credential;
    /// show plain config such as `WORKERS = "4"`.
    #[default]
    Secrets,
    /// Hide every env value except a `PROVIDER[...]` reference.
    All,
}

// Written by hand rather than derived: a derived `Default` would give
// `require_mtls` the `bool` default of `false`, and `#[serde(default)]` fills
// a missing key from this value, so an omitted setting would mean plaintext.
impl Default for SecuritySection {
    fn default() -> Self {
        Self {
            master_key_path: None,
            bootstrap_path: None,
            identity_dir: None,
            require_mtls: true,
            bootstrap_peers: Vec::new(),
            operator_cidrs: Vec::new(),
            allow_insecure_cluster: false,
            allow_insecure_volume_transfer: false,
            leaf_lifetime_override_secs: None,
            tokens: TokensSection::default(),
            spec_redaction: SpecRedaction::default(),
        }
    }
}

/// API token defaults (`[security.tokens]`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TokensSection {
    /// The lifetime of a Deployer or ReadOnly token created without
    /// `--ttl-days` or `--no-expiry`: `"90d"`, `"12h"`, or `"none"` for no
    /// default. Admin tokens never get one. Default `"90d"`.
    pub default_ttl: TokenTtl,
}

/// A default token lifetime as `[security.tokens] default_ttl` spells it.
///
/// `#[serde(try_from = "String")]` makes serde read the TOML value as a
/// `String` and then call our `TryFrom` impl, so a bad value fails the
/// config load with its field named, instead of surfacing at the first
/// `relish token create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TokenTtl(pub Option<std::time::Duration>);

impl Default for TokenTtl {
    fn default() -> Self {
        Self(Some(crate::sesame::token::DEFAULT_TOKEN_TTL))
    }
}

impl TryFrom<String> for TokenTtl {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value == "none" {
            return Ok(Self(None));
        }
        let invalid = || {
            format!(
                "default_ttl {value:?} is not a positive number of days (\"90d\") \
                 or hours (\"12h\"), or \"none\""
            )
        };
        let (count, unit_seconds) = if let Some(days) = value.strip_suffix('d') {
            (days, 86_400)
        } else if let Some(hours) = value.strip_suffix('h') {
            (hours, 3_600)
        } else {
            return Err(invalid());
        };
        let seconds = count
            .parse::<u64>()
            .ok()
            .filter(|count| *count > 0)
            .and_then(|count| count.checked_mul(unit_seconds))
            // A lifetime past the year 2^64 seconds can't be added to now.
            .filter(|seconds| {
                std::time::SystemTime::now()
                    .checked_add(std::time::Duration::from_secs(*seconds))
                    .is_some()
            })
            .ok_or_else(invalid)?;
        Ok(Self(Some(std::time::Duration::from_secs(seconds))))
    }
}

impl From<TokenTtl> for String {
    fn from(ttl: TokenTtl) -> Self {
        match ttl.0 {
            None => "none".to_string(),
            Some(lifetime) if lifetime.as_secs().is_multiple_of(86_400) => {
                format!("{}d", lifetime.as_secs() / 86_400)
            }
            Some(lifetime) => format!("{}h", lifetime.as_secs().div_ceil(3_600)),
        }
    }
}

impl SecuritySection {
    /// The lifetime this node gives a new token that names none.
    pub fn token_lifetime(&self) -> crate::sesame::token::TokenLifetimePolicy {
        crate::sesame::token::TokenLifetimePolicy {
            default_ttl: self.tokens.default_ttl.0,
        }
    }

    /// Lifetime of node leaves this member signs (joins and renewals).
    pub fn node_leaf_lifetime(&self) -> std::time::Duration {
        self.shortened(crate::sesame::ca::NODE_LEAF_LIFETIME)
    }

    /// Lifetime of the cluster-issued ingress leaves this node mints.
    pub fn ingress_leaf_lifetime(&self) -> std::time::Duration {
        self.shortened(crate::sesame::ca::INGRESS_LEAF_LIFETIME)
    }

    /// The override never lengthens a compiled default, even if validation
    /// was skipped.
    fn shortened(&self, default: std::time::Duration) -> std::time::Duration {
        self.leaf_lifetime_override_secs.map_or(default, |secs| {
            default.min(std::time::Duration::from_secs(secs))
        })
    }
}

/// Self-upgrade configuration (Phase 14).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpgradeSection {
    /// External Ed25519 signing key (`ed25519:` + base64 of 32 bytes).
    /// Required for network upgrades; air-gapped (`--binary`) upgrades
    /// work without it.
    pub external_signing_key: Option<String>,
    /// Number of previous binary versions to retain on disk for rollback.
    pub retain_versions: u32,
    /// Directory holding the versioned binaries and the entry symlink.
    /// Defaults to the directory of the resolved current executable.
    pub binary_dir: Option<PathBuf>,
    /// Seconds the new binary must survive after an upgrade before the
    /// swap counts as verified, counted from when it can answer
    /// `/v1/version` (its own binary hash is ready).
    pub boot_grace_secs: u64,
    /// Seconds the new binary has to rejoin gossip (cluster mode only),
    /// counted from the same moment as `boot_grace_secs`.
    /// Requires a direct peer acknowledgement from the replacement process;
    /// isolated cluster nodes revert even when their local API is healthy.
    pub gossip_rejoin_secs: u64,
    /// Boot attempts on the new version before automatic revert.
    pub max_boot_attempts: u32,
    /// Debug builds only: replaces the compiled-in release key set so
    /// integration tests can sign with throwaway keys. Ignored (with a
    /// warning) in release builds.
    pub release_keys_override: Option<Vec<String>>,
}

impl Default for UpgradeSection {
    fn default() -> Self {
        Self {
            external_signing_key: None,
            retain_versions: 3,
            binary_dir: None,
            boot_grace_secs: 30,
            gossip_rejoin_secs: 60,
            max_boot_attempts: 2,
            release_keys_override: None,
        }
    }
}

/// Node identity and labels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeSection {
    /// Node name. Defaults to `node-<gossip_port>` if omitted.
    pub name: Option<String>,
    /// Arbitrary key-value labels for placement constraints.
    pub labels: BTreeMap<String, String>,
    /// How long, in milliseconds, one turn of Bun's agent loop may run
    /// before a watchdog thread writes a snapshot of every Bun thread to the
    /// journal (#1707). Default 750; 0 turns the watchdog off. A written
    /// node.toml leaves the default out.
    #[serde(skip_serializing_if = "is_default_loop_stall_snapshot_ms")]
    pub loop_stall_snapshot_ms: u64,
    /// Whether Bun locks its own code pages in memory at startup, so the
    /// kernel can't page them out under memory pressure and stall the agent
    /// loop (#2726). Default true. It pins all of Bun's code and its
    /// libraries' code, about 120 MiB, which the kernel can't reclaim; a
    /// small node may turn it off and accept slow turns under pressure
    /// instead (#2757).
    /// A written node.toml leaves the default out.
    #[serde(skip_serializing_if = "is_true")]
    pub lock_code_in_memory: bool,
}

fn is_true(value: &bool) -> bool {
    *value
}

const DEFAULT_LOOP_STALL_SNAPSHOT_MS: u64 = 750;

fn is_default_loop_stall_snapshot_ms(value: &u64) -> bool {
    *value == DEFAULT_LOOP_STALL_SNAPSHOT_MS
}

impl Default for NodeSection {
    fn default() -> Self {
        Self {
            name: None,
            labels: BTreeMap::new(),
            loop_stall_snapshot_ms: DEFAULT_LOOP_STALL_SNAPSHOT_MS,
            lock_code_in_memory: true,
        }
    }
}

/// Cluster membership configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClusterSection {
    /// Stable cluster name and SPIFFE trust domain.
    pub name: String,
    /// Addresses of existing cluster members to join. Empty for the first node.
    pub join: Vec<String>,
    /// Port for Mustard SWIM gossip protocol.
    pub gossip_port: u16,
    /// Port for Raft council consensus RPCs.
    pub raft_port: u16,
    /// Port for reporting tree state reports.
    pub reporting_port: u16,
    /// Free-form environment tag, e.g. `"production"`, `"staging"`.
    ///
    /// This remains descriptive metadata for compatibility. Phase 15
    /// authorisation uses the typed `[testing].safety_class` instead: an
    /// absent or misspelt free-form tag must never weaken a safety gate.
    pub environment: Option<String>,
    /// Encrypted external council backup (`[cluster.backup]`, 12b.2
    /// D21/CP12). Off by default; set `url` to enable.
    pub backup: crate::council::backup::BackupConfig,
    /// How many voters the council grows to: an odd number from 1 to 7.
    /// Read only by the node that bootstraps the cluster, which commits it
    /// to the council; unset keeps the default cap of seven.
    pub council_size: Option<crate::council::CouncilSize>,
    /// How long, in seconds, a restarted voter keeps listening for its
    /// peers' recovery epochs after gossip has synced before it serves Raft
    /// without having heard from every peer (#694). Unset means two gossip
    /// anti-entropy intervals (20 s). Raise it on a network where gossip
    /// converges slowly; lowering it shortens restarts but weakens the fence.
    pub recovery_probe_window_secs: Option<u64>,
}

impl Default for ClusterSection {
    fn default() -> Self {
        Self {
            name: "default".to_string(),
            join: Vec::new(),
            gossip_port: 9443,
            raft_port: 9444,
            reporting_port: 9445,
            environment: None,
            backup: crate::council::backup::BackupConfig::default(),
            council_size: None,
            recovery_probe_window_secs: None,
        }
    }
}

/// Longest node name: one DNS label. Gossip's sync datagrams, SPIFFE ids
/// and file paths all carry the name, and the UDP budget assumes this much.
pub const MAX_NODE_NAME_BYTES: usize = 63;

/// Whether `name` is a valid node name: one DNS label of 1 to 63 bytes,
/// lowercase ASCII letters, digits and `-`, not starting or ending with
/// `-` (#2394).
pub fn is_valid_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NODE_NAME_BYTES
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

impl NodeSection {
    /// Refuse a `name` that isn't one DNS label, and labels that gossip
    /// can't carry. An unset name is fine: Bun uses `node-<gossip_port>`.
    pub fn validate(&self) -> Result<(), super::error::ConfigError> {
        if let Some(name) = &self.name
            && !is_valid_node_name(name)
        {
            return Err(super::error::ConfigError::InvalidValue {
                field: "node.name".to_string(),
                value: name.clone(),
            });
        }
        match self.label_problem() {
            Some(reason) => Err(super::error::ConfigError::Validation {
                field: "node.labels".to_string(),
                context: "node config".to_string(),
                reason,
            }),
            None => Ok(()),
        }
    }

    /// Why the other nodes would never hear all of this node's labels.
    /// Gossip leaves out what doesn't fit its datagrams, and an app that
    /// requires a label nobody heard never runs here, or waits for its
    /// volume's home for ever (#3454).
    fn label_problem(&self) -> Option<String> {
        use crate::mustard::message::{
            MAX_DIRECTORY_LABEL_BYTES, MAX_DIRECTORY_LABEL_LEN, MAX_DIRECTORY_LABELS,
            largest_probe_overrun,
        };
        let count = self.labels.len();
        if count > MAX_DIRECTORY_LABELS {
            return Some(format!(
                "the node has {count} labels, and may have at most {MAX_DIRECTORY_LABELS}"
            ));
        }
        for (key, value) in &self.labels {
            for (part, length) in [("name", key.len()), ("value", value.len())] {
                if length > MAX_DIRECTORY_LABEL_LEN {
                    return Some(format!(
                        "the {part} of label {key:?} is {length} bytes long, and may be at most \
                         {MAX_DIRECTORY_LABEL_LEN}"
                    ));
                }
            }
        }
        let total: usize = self
            .labels
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum();
        if total > MAX_DIRECTORY_LABEL_BYTES {
            return Some(format!(
                "the names and values of the node's {count} labels are {total} bytes together, \
                 and may be at most {MAX_DIRECTORY_LABEL_BYTES}"
            ));
        }
        // An unset name is at most this long: `node-<gossip_port>`.
        let name = self.name.as_deref().unwrap_or("node-65535");
        largest_probe_overrun(&crate::meat::NodeId::new(name), &self.labels).map(|overrun| {
            format!("with the node's name, its labels are {overrun} bytes more than gossip carries")
        })
    }
}

impl ClusterSection {
    /// Validate the cluster name used as the SPIFFE trust domain.
    pub fn validate(&self) -> Result<(), super::error::ConfigError> {
        let valid = !self.name.is_empty()
            && self.name.len() <= 255
            && self.name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    })
            });
        if valid {
            Ok(())
        } else {
            Err(super::error::ConfigError::InvalidValue {
                field: "cluster.name".to_string(),
                value: self.name.clone(),
            })
        }
    }
}

/// Storage paths for data, images, logs, metrics, and volumes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageSection {
    pub data: PathBuf,
    pub images: PathBuf,
    pub logs: PathBuf,
    pub metrics: PathBuf,
    pub volumes: PathBuf,
    /// The bound, in bytes, on this node's durable audit log under
    /// `{data}/audit`. When the log reaches it the oldest records go first.
    /// Defaults to 64 MiB; at least 64 KiB.
    pub audit_max_bytes: u64,
    /// Absolute path prefixes a workload may bind-mount from this node with a
    /// volume or config-file `source`. Empty (the default) refuses every host
    /// path. Matching is by whole path component after resolving symlinks,
    /// and the storage and security directories above are always refused,
    /// even under a listed prefix.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_host_paths: Vec<PathBuf>,
    /// Scheduled volume snapshots (`[storage.snapshots]`).
    pub snapshots: SnapshotsSection,
}

impl Default for StorageSection {
    fn default() -> Self {
        Self {
            data: PathBuf::from("/var/lib/reliaburger/data"),
            images: PathBuf::from("/var/lib/reliaburger/images"),
            logs: PathBuf::from("/var/lib/reliaburger/logs"),
            metrics: PathBuf::from("/var/lib/reliaburger/metrics"),
            volumes: PathBuf::from("/var/lib/reliaburger/volumes"),
            audit_max_bytes: crate::bun::audit::DEFAULT_AUDIT_MAX_BYTES,
            allowed_host_paths: Vec::new(),
            snapshots: SnapshotsSection::default(),
        }
    }
}

/// Scheduled volume snapshots and their object-store upload.
///
/// Interval-based rather than cron expressions — a scheduled loop
/// satisfies "snapshots run on a schedule" without dragging in a cron
/// parser and chrono for a feature nobody asked for by name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SnapshotsSection {
    /// Seconds between snapshot sweeps. `0` disables the loop.
    pub interval_secs: u64,
    /// Snapshots retained per volume; older ones are pruned. Must be at
    /// least 1 when `interval_secs` is set.
    pub retain: usize,
    /// Optional object-store destination for snapshot archives
    /// (`file://`, `s3://`, `gs://`). Credentials come from the
    /// standard environment variables of each backend.
    pub upload_url: Option<String>,
    /// Deadline, in seconds, for each stage of one snapshot's export:
    /// writing its archive to the local spool, then uploading it. A stage
    /// that overruns is abandoned and retried on the next sweep.
    pub upload_timeout_secs: u64,
}

impl Default for SnapshotsSection {
    fn default() -> Self {
        Self {
            interval_secs: 0,
            retain: 7,
            upload_url: None,
            upload_timeout_secs: 3600,
        }
    }
}

/// Reserved resources and GPU detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResourcesSection {
    /// CPU reserved for system and Bun, e.g. "500m".
    pub reserved_cpu: String,
    /// Memory reserved for system and Bun, e.g. "512Mi".
    pub reserved_memory: String,
    /// Enable GPU auto-detection via NVML.
    pub gpu_enabled: bool,
    /// How much this node is sized for: `standard`, or `lite` for a node
    /// with 1 GiB of memory (#2561). Left out of a rendered config when it's
    /// the default.
    #[serde(skip_serializing_if = "NodeProfile::is_standard")]
    pub profile: NodeProfile,
}

impl Default for ResourcesSection {
    fn default() -> Self {
        Self {
            reserved_cpu: "500m".to_string(),
            reserved_memory: "512Mi".to_string(),
            gpu_enabled: true,
            profile: NodeProfile::Standard,
        }
    }
}

/// What a node is sized for (`[resources] profile`).
///
/// One switch on the same binary and cluster formats: `relish setup
/// --profile lite` writes it, and Bun reads it for the few things that have
/// no key of their own. It's per node, so a cluster can mix them.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum NodeProfile {
    /// A node with 2 GiB of memory or more.
    #[default]
    Standard,
    /// A node with 1 GiB of memory: coarse metrics, a smaller metrics
    /// buffer and a cap on the API's open connections.
    Lite,
}

impl NodeProfile {
    /// Whether this is the default profile.
    pub fn is_standard(&self) -> bool {
        *self == NodeProfile::Standard
    }

    /// The name used in config files and on the command line.
    pub fn name(self) -> &'static str {
        match self {
            NodeProfile::Standard => "standard",
            NodeProfile::Lite => "lite",
        }
    }

    /// What this profile changes from a standard node, one short phrase
    /// each, for `relish status` and the agent context. Empty for standard.
    pub fn changes(self) -> &'static [&'static str] {
        match self {
            NodeProfile::Standard => &[],
            NodeProfile::Lite => &[LITE_METRICS_BUFFER_CHANGE, LITE_API_CONNECTIONS_CHANGE],
        }
    }

    /// The most connections Bun's API listener holds open at once, or
    /// `None` for no cap. A connection over the cap is closed as soon as it
    /// is accepted.
    pub fn api_max_connections(self) -> Option<usize> {
        match self {
            NodeProfile::Standard => None,
            NodeProfile::Lite => Some(LITE_API_MAX_CONNECTIONS),
        }
    }

    /// The most unflushed metric rows kept before the oldest are shed.
    pub fn metrics_max_pending_rows(self) -> usize {
        match self {
            NodeProfile::Standard => crate::mayo::store::MAX_PENDING_METRIC_ROWS,
            NodeProfile::Lite => LITE_METRICS_MAX_PENDING_ROWS,
        }
    }
}

impl std::fmt::Display for NodeProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// A lite node keeps at most 100,000 unflushed metric rows (about 20 MB)
/// rather than 1,000,000, so a disk that refuses writes can't grow Bun by
/// 200 MB.
pub const LITE_METRICS_MAX_PENDING_ROWS: usize = 100_000;

const LITE_METRICS_BUFFER_CHANGE: &str = "metrics buffer capped at 100,000 rows";

/// A lite node's API holds at most 256 connections open at once (#2561).
/// An idle connection costs Bun about 32 KB and a busy one more, so an
/// unbounded flood of clients could take a 1 GiB node's memory; 256 is
/// several times what a small cluster's peers, `relish` and the dashboard
/// hold between them.
pub const LITE_API_MAX_CONNECTIONS: usize = 256;

const LITE_API_CONNECTIONS_CHANGE: &str = "API connections capped at 256";

/// Network configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkSection {
    /// IP address advertised to the cluster. Falls back to `127.0.0.1` if
    /// omitted or unparseable (single-node / loopback default).
    pub advertise_address: Option<String>,
    /// Ephemeral port range for container port mapping.
    pub port_range: PortRange,
}

/// Port range for container port mapping.
///
/// The default, 10000 up to (not including) 32767, stays below Linux's
/// ephemeral range (32768–60999), so a published port never collides with
/// the source port of an outgoing connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortRange {
    /// First allocatable port.
    pub start: u16,
    /// One past the last allocatable port.
    pub end: u16,
}

impl Default for PortRange {
    fn default() -> Self {
        Self {
            start: 10000,
            end: 32767,
        }
    }
}

/// The longest `[reporting_tree] stale_report_timeout_secs` validation
/// accepts: one day. The report interval must be shorter still.
pub const MAX_STALE_REPORT_TIMEOUT_SECS: u64 = 86_400;

/// Reporting tree configuration.
///
/// Controls how often nodes send state reports to the leader, and when
/// reports are considered stale.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReportingTreeSection {
    /// How often worker nodes send StateReports (seconds).
    pub report_interval_secs: u64,
    /// Fixed admission limit of 100 events per report. Other values refuse
    /// configuration validation; oversized reports refuse without truncation.
    /// The current agent does not populate the event log (future F06).
    pub max_events_per_report: usize,
    /// Time after which a report is considered stale (seconds).
    pub stale_report_timeout_secs: u64,
    /// How long the leader holds the placements of a node that gossip
    /// still lists as alive but whose reports went stale, before it moves
    /// them to other nodes (seconds). The node may only have a wedged
    /// report worker, with its replicas still serving.
    pub stale_node_grace_secs: u64,
}

impl Default for ReportingTreeSection {
    fn default() -> Self {
        Self {
            report_interval_secs: 5,
            max_events_per_report: 100,
            stale_report_timeout_secs: 30,
            stale_node_grace_secs: 300,
        }
    }
}

/// State reconstruction configuration.
///
/// Controls the learning period after a new Raft leader is elected.
/// The leader collects StateReports before reconciling desired vs actual state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReconstructionSection {
    /// Percentage of alive nodes that must report before the learning period ends.
    pub report_threshold_percent: u8,
    /// Maximum duration of the learning period (seconds).
    pub learning_period_timeout_secs: u64,
    /// Extended timeout for large clusters (seconds).
    pub large_cluster_timeout_secs: u64,
    /// Node count threshold for switching to the large cluster timeout.
    pub large_cluster_node_count: usize,
}

impl Default for ReconstructionSection {
    fn default() -> Self {
        Self {
            report_threshold_percent: 95,
            learning_period_timeout_secs: 15,
            large_cluster_timeout_secs: 30,
            large_cluster_node_count: 5000,
        }
    }
}

impl ReconstructionSection {
    /// Validate the reconstruction thresholds.
    ///
    /// The recovery path (12b.2 D21/CP12) and the ordinary leadership edge
    /// both gate on these, so a nonsensical value would silently break the
    /// learning period. Coverage must sit in `1..=100` (0% would end the
    /// period before any report, 100% needs everyone) and every timeout must
    /// be positive (a zero timeout would fire the moment learning starts).
    pub fn validate(&self) -> Result<(), super::error::ConfigError> {
        let bad = |field: &str, reason: &str| super::error::ConfigError::Validation {
            field: field.to_string(),
            context: "reconstruction".to_string(),
            reason: reason.to_string(),
        };
        if self.report_threshold_percent == 0 || self.report_threshold_percent > 100 {
            return Err(bad(
                "report_threshold_percent",
                "must be between 1 and 100 inclusive",
            ));
        }
        if self.learning_period_timeout_secs == 0 {
            return Err(bad(
                "learning_period_timeout_secs",
                "must be greater than zero",
            ));
        }
        if self.large_cluster_timeout_secs == 0 {
            return Err(bad(
                "large_cluster_timeout_secs",
                "must be greater than zero",
            ));
        }
        Ok(())
    }
}

/// Pickle image registry configuration.
///
/// Controls replication, garbage collection, and storage limits
/// for the built-in OCI image registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImagesSection {
    /// Maximum storage for image blobs (e.g. "50Gi"). 0 means unlimited.
    pub max_storage: String,
    /// Maximum number of files the image store holds: blobs, their upload
    /// receipts (two files per pushed blob) and uploads in progress. It
    /// applies with or without `max_storage`, because a byte ceiling can't
    /// bound empty uploads or tiny receipts.
    pub max_files: usize,
    /// Number of replicas for each layer (including the original pusher).
    pub redundancy: u32,
    /// Days an untagged image is kept before it expires: a manifest whose
    /// last tag moved or was deleted this long ago leaves the registry,
    /// unless an app or job pins it. GC then reclaims its layers.
    pub gc_retain_days: u32,
    /// Tags each repository keeps: on every GC sweep the newest this many
    /// stay, and older ones are untagged (then expire after
    /// `gc_retain_days`), unless an app, job or upgrade pins them. `0`
    /// keeps every tag.
    pub keep_tags: u32,
    /// Hours between GC sweeps (and expiry checks).
    pub gc_interval_hours: u32,
    /// Port for the OCI Distribution API (Pickle registry).
    pub registry_port: u16,
    /// Interface the registry binds to. Standalone Bun keeps the `127.0.0.1`
    /// default. Clustered Bun derives its advertised gossip address from that
    /// default; an explicit bind must cover the advertised address.
    pub registry_bind: String,
    /// Parallel layer fetches per P2P image pull.
    pub p2p_concurrency: usize,
    /// Serve external images through the Pickle pull-through cache:
    /// first pull fetches from upstream and commits under
    /// `cache/<host>/<repo>`; later pulls anywhere in the cluster are
    /// served peer-to-peer.
    pub pull_through: bool,
    /// Seconds a cached upstream image is served without rechecking
    /// whether its (mutable) tag moved upstream.
    pub cache_recheck_secs: u64,
    /// Credentials for upstream registries the pull-through cache may
    /// authenticate to. Hosts not listed are accessed anonymously.
    pub external_registries: Vec<ExternalRegistrySection>,
    /// Ceiling (seconds) per buildah stage of an image build.
    pub build_timeout_secs: u64,
    /// Ceiling (bytes) on an extracted build context. The build runner
    /// streams the context download to disk and aborts past this cap,
    /// so a giant or sparse-bomb context cannot fill the build node.
    pub max_context_bytes: u64,
    /// Ceiling (bytes) on the Buildah image cache a build node keeps between
    /// builds. After every build the runner removes that build's own images
    /// and containers; base images stay cached for the next build unless the
    /// storage is still over this cap, in which case every cached image goes.
    /// 0 keeps nothing.
    pub build_cache_max_bytes: u64,
    /// Image trust policy (signature requirements).
    pub trust_policy: TrustPolicySection,
    /// Registries that serve digest-pinned images on behalf of an upstream
    /// host, e.g. `{ "public.ecr.aws" = "mirror.internal:5000" }`. Bun and
    /// the pull-through cache try the mirror first and fall back to the
    /// upstream if it fails. Every pull verifies the digest chain, so a
    /// mirror can't substitute content; tag references never use it.
    /// Loopback mirrors (`127.0.0.1:…`, `localhost:…`) speak plain HTTP.
    pub mirrors: crate::grill::image::ImageMirrors,
}

/// Credentials for one upstream registry host.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExternalRegistrySection {
    /// Registry host, e.g. `ghcr.io`.
    pub host: String,
    /// Username for basic auth; anonymous when omitted.
    pub username: Option<String>,
    /// Name of the environment variable holding the password/token,
    /// resolved once at startup. An unset variable falls back to
    /// anonymous access. (Env, not a cluster secret: registry
    /// credentials are needed before the secret machinery is up, and
    /// env-injected credentials are the registry-auth convention.)
    pub password_secret: Option<String>,
}

/// Image trust policy controlling signature requirements.
///
/// When `require_signatures` is `true`, Bun refuses to deploy
/// Pickle-hosted images that have no valid signature, and a node that
/// can't reach the cluster trust state to verify one refuses the deploy
/// rather than skipping the check (fail-closed, IMG2). Images from external
/// registries answer to the `upstream` rules instead (F03 U2).
///
/// There is deliberately no `build_signer` key path to configure: the
/// build signer is a persistent code-signing identity the council mints
/// from the cluster's own Workload CA (one per namespace,
/// `spiffe://…/job/build-signer`). Tying it to the cluster CA means the
/// trust policy accepts it by construction, and there's no key material for
/// an operator to provision or distribute.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrustPolicySection {
    /// Require all Pickle-hosted images to be signed before scheduling.
    pub require_signatures: bool,
    /// Base64-encoded ECDSA P-256 public keys trusted for external signing.
    pub keys: Vec<String>,
    /// Rules for images from outside Pickle (`[[images.trust_policy.upstream]]`).
    /// The most specific rule matching an image's repository applies.
    pub upstream: Vec<UpstreamTrustRule>,
    /// What happens to an upstream image no rule matches.
    pub upstream_default: UpstreamDefault,
}

/// One `[[images.trust_policy.upstream]]` rule (F03 U2, #361).
///
/// An image matching a rule is allowed, bound to a digest at apply, and
/// (once cosign verification lands, U3) checked for a signature when the
/// rule asks for one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamTrustRule {
    /// A repository, `docker.io/library/nginx`, or a prefix ending in `*`,
    /// `ghcr.io/acme/*`. Docker Hub shorthand is spelled out: `nginx` is
    /// `docker.io/library/nginx`.
    #[serde(rename = "match")]
    pub pattern: String,
    /// Require a key-based cosign signature over the bound digest, in the
    /// classic `.sig` layout, from one of `cosign_keys` (F03 U3).
    #[serde(default)]
    pub require_signatures: bool,
    /// PEM ECDSA P-256 public keys (`cosign.pub`) trusted for this rule.
    #[serde(default)]
    pub cosign_keys: Vec<String>,
}

/// `[images.trust_policy.upstream_default]`: upstream images no rule matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpstreamDefault {
    /// Allow them (the default). `false` turns the rules into an allow-list.
    pub allow: bool,
}

impl Default for UpstreamDefault {
    fn default() -> Self {
        Self { allow: true }
    }
}

impl TrustPolicySection {
    /// Reject upstream rules that could never match, or that ask for checks
    /// this release can't make, before the node starts on them.
    pub fn validate(&self) -> Result<(), super::error::ConfigError> {
        let mut seen = std::collections::HashSet::new();
        for rule in &self.upstream {
            let bad = |reason: &str| super::error::ConfigError::Validation {
                field: format!("match = {:?}", rule.pattern),
                context: "images.trust_policy.upstream".to_string(),
                reason: reason.to_string(),
            };
            let literal = rule.pattern.strip_suffix('*').unwrap_or(&rule.pattern);
            if literal.is_empty() {
                return Err(bad("must name a registry and repository"));
            }
            if literal.contains('*') {
                return Err(bad("may hold `*` only at its end"));
            }
            let Some((host, path)) = literal.split_once('/') else {
                return Err(bad(
                    "must start with a registry host, as in docker.io/library/nginx",
                ));
            };
            if !(host.contains('.') || host.contains(':') || host == "localhost") {
                return Err(bad(
                    "must start with a registry host, as in docker.io/library/nginx",
                ));
            }
            // A registry port is in the host; a `:` or `@` in the path is a
            // tag or a digest, and rules match repositories.
            if path.contains(':') || path.contains('@') {
                return Err(bad("matches repositories, so it takes no tag or digest"));
            }
            match (rule.require_signatures, rule.cosign_keys.is_empty()) {
                (true, true) => {
                    return Err(bad(
                        "requires signatures, so it needs at least one cosign_keys entry",
                    ));
                }
                // Keys without the requirement would look like a check
                // that never runs.
                (false, false) => {
                    return Err(bad("lists cosign_keys without require_signatures = true"));
                }
                _ => {}
            }
            if let Err(error) = crate::pickle::cosign::CosignKey::parse_all(&rule.cosign_keys) {
                return Err(bad(&error.to_string()));
            }
            if !seen.insert(rule.pattern.as_str()) {
                return Err(bad("appears twice"));
            }
        }
        Ok(())
    }
}

impl ImagesSection {
    /// How many tags per repository retention keeps, or `None` when
    /// `keep_tags = 0` turns it off.
    pub fn tag_retention(&self) -> Option<std::num::NonZeroU32> {
        std::num::NonZeroU32::new(self.keep_tags)
    }
}

impl Default for ImagesSection {
    fn default() -> Self {
        Self {
            max_storage: "0".to_string(),
            max_files: 65_536,
            redundancy: 2,
            gc_retain_days: 7,
            keep_tags: 50,
            gc_interval_hours: 1,
            registry_port: 5050,
            registry_bind: "127.0.0.1".to_string(),
            p2p_concurrency: 4,
            pull_through: true,
            cache_recheck_secs: 3600,
            external_registries: Vec::new(),
            build_timeout_secs: 900,
            max_context_bytes: 256 * 1024 * 1024,
            build_cache_max_bytes: 100 * 1024 * 1024 * 1024,
            trust_policy: TrustPolicySection::default(),
            mirrors: crate::grill::image::ImageMirrors::default(),
        }
    }
}

/// Metrics collection and storage configuration (Mayo).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsSection {
    /// How often to collect system and process metrics (seconds).
    pub collection_interval_secs: u64,
    /// Days to retain metric data before pruning.
    pub retention_days: u32,
    /// How often to scrape the static `scrape_targets` (seconds).
    pub scrape_interval_secs: u64,
    /// Fixed Prometheus `/metrics` endpoints to scrape on
    /// `scrape_interval_secs`, for anything that isn't an app on this
    /// cluster. Apps opt in with `metrics = {...}` on the app spec instead.
    ///
    /// Empty (the default) spawns no loop for them. Each target's `job`
    /// becomes the `app` label on its samples, so per-app dashboards and
    /// `/v1/metrics/app/...` queries can filter on it.
    pub scrape_targets: Vec<ScrapeTarget>,
    /// How often this node scrapes its own instances of apps that declare
    /// `metrics` (seconds).
    ///
    /// Ten seconds matches `collection_interval_secs`, so an app's own
    /// metrics and its CPU and memory share a resolution: fifteen minutes is
    /// ninety points, enough for a sparkline and a steady per-second rate,
    /// for one small HTTP request per instance per tick.
    pub app_scrape_interval_secs: u64,
    /// Enable built-in alert evaluation.
    pub alerts_enabled: bool,
    /// Object store URL for metric persistence. Empty = local filesystem.
    /// Set to `s3://bucket/prefix` for S3-backed storage.
    pub object_store_url: String,
    /// How often to push rollup aggregates to the council (seconds).
    pub rollup_interval_secs: u64,
    /// How long to retain rollup data on council members (hours).
    pub rollup_retention_hours: u32,
    /// Maximum local Parquet storage for metrics (MB). Defaults to
    /// [`DEFAULT_METRICS_STORAGE_MB`]; `0` explicitly means unlimited, so
    /// only `retention_days` prunes. When exceeded, files are pruned
    /// oldest-first (only once exported, when `export_path` is set).
    pub max_storage_mb: u64,
    /// Optional export destination for metrics Parquet files.
    pub export_path: Option<String>,
}

impl Default for MetricsSection {
    fn default() -> Self {
        Self {
            collection_interval_secs: 10,
            retention_days: 7,
            scrape_interval_secs: 30,
            scrape_targets: Vec::new(),
            app_scrape_interval_secs: 10,
            alerts_enabled: true,
            object_store_url: String::new(),
            rollup_interval_secs: 60,
            rollup_retention_hours: 24,
            max_storage_mb: DEFAULT_METRICS_STORAGE_MB,
            export_path: None,
        }
    }
}

/// A single Prometheus `/metrics` endpoint to scrape (`[[metrics.scrape_targets]]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrapeTarget {
    /// Label recorded as the `app` on every sample from this target, so the
    /// per-app dashboards and queries can filter on it (e.g. `default/web`).
    pub job: String,
    /// Full URL of the endpoint, e.g. `http://127.0.0.1:9100/metrics`.
    pub url: String,
}

/// Default cap on local log storage, in MB. A node streaming job output at a
/// million-jobs rate would otherwise fill its disk inside the retention window.
pub const DEFAULT_LOG_STORAGE_MB: u64 = 2048;

/// Default cap on local metric storage, in MB.
pub const DEFAULT_METRICS_STORAGE_MB: u64 = 1024;

/// Log collection configuration (Ketchup).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogsSection {
    /// Days to retain log files before deletion.
    pub retention_days: u32,
    /// Optional destination for Parquet log export. When set, un-exported
    /// log files are periodically shipped here via `object_store`. Can be a
    /// local path (`/mnt/backup/logs/`), a `file://…` URL, or an object
    /// store URL (`s3://bucket/logs/`, `gs://bucket/logs/`).
    pub export_path: Option<String>,
    /// How often to export logs (seconds). Default: 3600 (1 hour).
    pub export_interval_secs: u64,
    /// Maximum local Parquet storage for logs (MB). Defaults to
    /// [`DEFAULT_LOG_STORAGE_MB`]; `0` explicitly means unlimited, so only
    /// `retention_days` prunes. When exceeded, files are pruned oldest-first
    /// (only once exported, when `export_path` is set).
    pub max_storage_mb: u64,
}

impl Default for LogsSection {
    fn default() -> Self {
        Self {
            retention_days: 7,
            export_path: None,
            export_interval_secs: 3600,
            max_storage_mb: DEFAULT_LOG_STORAGE_MB,
        }
    }
}

// ---------------------------------------------------------------------------
// Alert notification configuration
// ---------------------------------------------------------------------------

/// Alert evaluation and notification configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlertsSection {
    /// How often to evaluate alert rules (seconds).
    pub evaluation_interval_secs: u64,
    /// Webhook destinations for alert notifications.
    pub destinations: Vec<AlertDestination>,
    /// `[alerts.thresholds]`: the percentages at which the built-in rules
    /// fire (#2757). A written node.toml leaves the defaults out.
    #[serde(skip_serializing_if = "AlertThresholds::is_default")]
    pub thresholds: AlertThresholds,
}

impl Default for AlertsSection {
    fn default() -> Self {
        Self {
            evaluation_interval_secs: 30,
            destinations: vec![],
            thresholds: AlertThresholds::default(),
        }
    }
}

/// The thresholds of the four pressure alert rules, each a percentage of
/// the node's capacity (`[alerts.thresholds]`, #2757).
///
/// The defaults suit a node with a few gigabytes to spare. A fleet of small
/// nodes, where Bun's locked code alone is a few percent of memory, can
/// raise `memory_high`, and `oom_risk` with it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlertThresholds {
    /// `cpu_throttle` (critical): node CPU usage above this for 5 minutes.
    /// Default 90.
    pub cpu_throttle: f64,
    /// `oom_risk` (critical): node memory usage above this for 2 minutes.
    /// Default 95.
    pub oom_risk: f64,
    /// `memory_high` (warning): node memory usage above this for 10
    /// minutes. Default 85; at most `oom_risk`.
    pub memory_high: f64,
    /// `disk_high` (warning): node disk usage above this for 5 minutes.
    /// Default 80.
    pub disk_high: f64,
}

impl Default for AlertThresholds {
    fn default() -> Self {
        Self {
            cpu_throttle: 90.0,
            oom_risk: 95.0,
            memory_high: 85.0,
            disk_high: 80.0,
        }
    }
}

impl AlertThresholds {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Refuse a threshold that isn't a percentage in (0, 100], and a
    /// `memory_high` warning above the `oom_risk` critical on the same
    /// metric: the warning would fire after the critical it warns of.
    pub fn validate(&self) -> Result<(), super::error::ConfigError> {
        let refuse = |field: &str, reason: String| super::error::ConfigError::Validation {
            field: format!("thresholds.{field}"),
            context: "alerts".to_string(),
            reason,
        };
        for (field, value) in [
            ("cpu_throttle", self.cpu_throttle),
            ("oom_risk", self.oom_risk),
            ("memory_high", self.memory_high),
            ("disk_high", self.disk_high),
        ] {
            // Written this way round, NaN fails too.
            if !(value > 0.0 && value <= 100.0) {
                return Err(refuse(
                    field,
                    format!("must be a percentage above 0 and at most 100, got {value}"),
                ));
            }
        }
        if self.memory_high > self.oom_risk {
            return Err(refuse(
                "memory_high",
                format!(
                    "{} is above oom_risk ({}); the warning would fire after the critical \
                     alert on the same metric, so raise oom_risk with it",
                    self.memory_high, self.oom_risk
                ),
            ));
        }
        Ok(())
    }
}

impl AlertsSection {
    /// Reject a nonsensical config before anything is built on it (OBS4).
    ///
    /// A zero evaluation interval would make `tokio::time::interval` panic at
    /// startup, so we fail loudly here with a clear message instead.
    pub fn validate(&self) -> Result<(), super::error::ConfigError> {
        if self.evaluation_interval_secs == 0 {
            return Err(super::error::ConfigError::Validation {
                field: "evaluation_interval_secs".to_string(),
                context: "alerts".to_string(),
                reason: "must be greater than zero".to_string(),
            });
        }
        self.thresholds.validate()
    }
}

/// A single webhook destination for alert notifications.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertDestination {
    /// Destination type (currently only `"webhook"`).
    #[serde(rename = "type")]
    pub dest_type: String,
    /// Webhook URL.
    pub url: String,
    /// Which severities to send. Empty means all severities.
    #[serde(default)]
    pub severity: Vec<String>,
    /// Optional HMAC-SHA256 shared secret for payload signing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loop_stall_snapshot_threshold_defaults_to_the_watchdogs_and_parses() {
        let config = NodeConfig::parse("").unwrap();
        assert_eq!(
            u128::from(config.node.loop_stall_snapshot_ms),
            crate::bun::loop_watchdog::DEFAULT_STALL_THRESHOLD.as_millis()
        );
        let set = NodeConfig::parse("[node]\nloop_stall_snapshot_ms = 400\n").unwrap();
        assert_eq!(set.node.loop_stall_snapshot_ms, 400);
        let off = NodeConfig::parse("[node]\nloop_stall_snapshot_ms = 0\n").unwrap();
        assert_eq!(off.node.loop_stall_snapshot_ms, 0);
    }

    #[test]
    fn allowed_host_paths_defaults_to_empty() {
        let config = NodeConfig::parse("").unwrap();
        assert!(config.storage.allowed_host_paths.is_empty());
        // An empty list stays out of a written node.toml.
        let written = toml::to_string(&config.storage).unwrap();
        assert!(!written.contains("allowed_host_paths"), "{written}");
        let listed =
            NodeConfig::parse("[storage]\nallowed_host_paths = [\"/srv/import\"]\n").unwrap();
        assert_eq!(
            listed.storage.allowed_host_paths,
            vec![PathBuf::from("/srv/import")]
        );
    }

    #[test]
    fn secret_providers_default_to_none_and_parse_from_their_tables() {
        let config = NodeConfig::parse("").unwrap();
        assert!(config.secret_providers.is_empty());
        assert!(
            !toml::to_string(&config)
                .unwrap()
                .contains("secret_providers")
        );

        let config = NodeConfig::parse(
            "[secret_providers.vault]\nbinary = \"/usr/local/bin/vault-provider\"\ntimeout_secs = 3\n",
        )
        .unwrap();
        config.validate().unwrap();
        let names: Vec<&str> = config
            .secret_providers
            .keys()
            .map(|name| name.as_str())
            .collect();
        assert_eq!(names, ["vault"]);
        assert_eq!(
            config
                .secret_providers
                .values()
                .next()
                .unwrap()
                .timeout_secs,
            3
        );
    }

    #[test]
    fn a_secret_provider_with_a_relative_binary_fails_node_validation() {
        let config =
            NodeConfig::parse("[secret_providers.vault]\nbinary = \"vault-provider\"\n").unwrap();
        let error = config.validate().unwrap_err().to_string();
        assert!(error.contains("secret_providers.vault"), "{error}");
        assert!(error.contains("absolute"), "{error}");
    }

    #[test]
    fn allowed_host_paths_must_be_absolute() {
        let config =
            NodeConfig::parse("[storage]\nallowed_host_paths = [\"srv/import\"]\n").unwrap();
        let error = config.validate().unwrap_err();
        assert!(
            matches!(
                error,
                super::super::error::ConfigError::NonAbsolutePath { ref field, .. }
                    if field == "storage.allowed_host_paths"
            ),
            "{error:?}"
        );
    }

    #[test]
    fn images_max_files_defaults_to_65536_and_can_be_raised() {
        assert_eq!(NodeConfig::parse("").unwrap().images.max_files, 65_536);
        let raised = NodeConfig::parse("[images]\nmax_files = 1000000\n").unwrap();
        assert_eq!(raised.images.max_files, 1_000_000);
    }

    /// #2539: a repository keeps its newest 50 tags unless the node says
    /// otherwise, and `keep_tags = 0` turns retention off.
    #[test]
    fn images_keep_tags_defaults_to_50_and_zero_keeps_every_tag() {
        let defaults = NodeConfig::parse("").unwrap().images;
        assert_eq!(defaults.keep_tags, 50);
        assert_eq!(defaults.tag_retention(), std::num::NonZeroU32::new(50));
        let off = NodeConfig::parse("[images]\nkeep_tags = 0\n").unwrap();
        assert_eq!(off.images.tag_retention(), None);
    }

    #[test]
    fn logs_and_metrics_have_a_default_storage_cap() {
        let config = NodeConfig::parse("").unwrap();
        assert_eq!(config.logs.max_storage_mb, DEFAULT_LOG_STORAGE_MB);
        assert_eq!(config.metrics.max_storage_mb, DEFAULT_METRICS_STORAGE_MB);
        const { assert!(DEFAULT_LOG_STORAGE_MB > 0 && DEFAULT_METRICS_STORAGE_MB > 0) };
        config.validate_storage_caps(64 << 30).unwrap();

        // A cap the filesystem can't hold would never prune in time.
        let error = config
            .validate_storage_caps(1 << 30)
            .unwrap_err()
            .to_string();
        assert!(error.contains("logs"), "{error}");
        assert!(error.contains("set 0"), "{error}");
    }

    #[test]
    fn zero_storage_cap_means_explicitly_unlimited() {
        let config =
            NodeConfig::parse("[logs]\nmax_storage_mb = 0\n[metrics]\nmax_storage_mb = 0\n")
                .unwrap();
        assert_eq!(config.logs.max_storage_mb, 0);
        assert_eq!(config.metrics.max_storage_mb, 0);
        config.validate_storage_caps(1 << 20).unwrap();
    }

    #[test]
    fn image_mirrors_parse_and_refuse_urls() {
        let config =
            NodeConfig::parse("[images]\nmirrors = { 'public.ecr.aws' = '127.0.0.1:5099' }\n")
                .unwrap();
        assert_eq!(
            config.images.mirrors.as_map().get("public.ecr.aws"),
            Some(&"127.0.0.1:5099".to_string())
        );
        assert!(
            NodeConfig::parse("")
                .unwrap()
                .images
                .mirrors
                .as_map()
                .is_empty()
        );
        let error = NodeConfig::parse(
            "[images]\nmirrors = { 'public.ecr.aws' = 'https://mirror.internal' }\n",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("without a scheme or path"),
            "{error}"
        );
    }

    #[test]
    fn token_default_ttl_is_ninety_days_unless_configured() {
        let day = std::time::Duration::from_secs(86_400);
        assert_eq!(
            NodeConfig::parse("").unwrap().security.token_lifetime(),
            crate::sesame::token::TokenLifetimePolicy {
                default_ttl: Some(90 * day)
            }
        );
        let config = NodeConfig::parse("[security.tokens]\ndefault_ttl = \"30d\"\n").unwrap();
        assert_eq!(config.security.token_lifetime().default_ttl, Some(30 * day));
        let config = NodeConfig::parse("[security.tokens]\ndefault_ttl = \"12h\"\n").unwrap();
        assert_eq!(
            config.security.token_lifetime().default_ttl,
            Some(std::time::Duration::from_secs(12 * 3_600))
        );
        let config = NodeConfig::parse("[security.tokens]\ndefault_ttl = \"none\"\n").unwrap();
        assert_eq!(config.security.token_lifetime().default_ttl, None);
    }

    #[test]
    fn token_default_ttl_refuses_zero_unitless_and_overflowing_values() {
        for value in ["0d", "90", "ninety", "-1d", "99999999999999999d", ""] {
            let toml = format!("[security.tokens]\ndefault_ttl = \"{value}\"\n");
            let error = NodeConfig::parse(&toml).unwrap_err();
            assert!(
                error.to_string().contains("default_ttl"),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn node_config_rejects_ignored_release_endpoint() {
        let error = NodeConfig::parse(
            "[upgrades]\nrelease_url = 'https://example.invalid/metadata.json'\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("release_url"));
    }

    #[test]
    fn runtime_stop_confirmation_defaults_to_ten_seconds() {
        let config = NodeConfig::parse("").unwrap();
        assert_eq!(
            config.runtime.stop_confirmation_timeout(),
            std::time::Duration::from_secs(10)
        );
    }

    #[test]
    fn runtime_stop_confirmation_parses_from_toml() {
        let config = NodeConfig::parse("[runtime]\nstop_confirmation_timeout_secs = 30\n").unwrap();
        assert_eq!(
            config.runtime.stop_confirmation_timeout(),
            std::time::Duration::from_secs(30)
        );
    }

    /// Write `contents` as a resolver file in a fresh temp directory.
    fn resolv_conf(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolv.conf");
        std::fs::write(&path, contents).unwrap();
        (dir, path)
    }

    #[test]
    fn dns_upstream_defaults_to_host_resolvers() {
        // #700: the default was 8.8.8.8, which fails on networks that block
        // outbound port 53 and leaks every lookup to Google.
        let nc = NodeConfig::parse("[dns]\nenabled = true\n").unwrap();
        assert_eq!(nc.dns.upstream, None);
        let (_dir, path) = resolv_conf(
            "# managed by the host\nsearch corp.example\nnameserver 10.0.0.2\n\
             nameserver 10.0.0.3 # backup\noptions edns0\nnameserver fd00::53\n",
        );
        let config = nc.dns.to_dns_config_from(&path, 53).unwrap();
        assert_eq!(
            config.upstreams,
            vec![
                "10.0.0.2:53".parse::<std::net::SocketAddr>().unwrap(),
                "10.0.0.3:53".parse().unwrap(),
                "[fd00::53]:53".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn explicit_dns_upstream_overrides_host_resolvers() {
        let nc =
            NodeConfig::parse("[dns]\nenabled = true\nupstream = \"192.0.2.53:5353\"\n").unwrap();
        let (_dir, path) = resolv_conf("nameserver 10.0.0.2\n");
        let config = nc.dns.to_dns_config_from(&path, 53).unwrap();
        assert_eq!(config.upstreams, vec!["192.0.2.53:5353".parse().unwrap()]);
    }

    #[test]
    fn resolv_conf_parser_skips_own_listen_address() {
        let own: std::net::SocketAddr = "10.0.0.1:53".parse().unwrap();
        let found = resolv_conf_nameservers(
            "nameserver 10.0.0.1\nnameserver not-an-address\nnameserver fe80::1%eth0\n\
             ;nameserver 10.0.0.9\nnameserver 10.0.0.2\n",
            53,
            own,
        );
        assert_eq!(found, vec!["10.0.0.2:53".parse().unwrap()]);
    }

    #[test]
    fn dns_without_usable_upstream_refuses_to_start() {
        let nc = NodeConfig::parse("[dns]\nenabled = true\nlisten = \"10.0.0.1:53\"\n").unwrap();
        for contents in [
            None,
            Some(""),
            Some("search example\n"),
            Some("nameserver 10.0.0.1\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("resolv.conf");
            if let Some(contents) = contents {
                std::fs::write(&path, contents).unwrap();
            }
            let error = nc.dns.to_dns_config_from(&path, 53).unwrap_err();
            assert!(
                error.to_string().contains("[dns] upstream"),
                "{contents:?}: {error}"
            );
        }
    }

    #[test]
    fn dns_rejects_node_default_namespace_override() {
        let error = NodeConfig::parse("[dns]\ndefault_namespace = \"payments\"\n").unwrap_err();
        assert!(error.to_string().contains("default_namespace"));
    }

    #[test]
    fn parse_node_config_all_defaults() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(nc, NodeConfig::default());
        assert_eq!(nc.storage.data, PathBuf::from("/var/lib/reliaburger/data"));
        assert_eq!(nc.resources.reserved_cpu, "500m");
        assert_eq!(
            nc.network.port_range,
            PortRange {
                start: 10000,
                end: 32767
            }
        );
        assert!(nc.cluster.join.is_empty());
    }

    #[test]
    fn smoker_section_defaults_and_parses() {
        let defaults = NodeConfig::parse("").unwrap();
        assert_eq!(defaults.smoker.default_duration_secs, 600);
        assert_eq!(defaults.smoker.max_duration_secs, 3600);

        let nc =
            NodeConfig::parse("[smoker]\ndefault_duration_secs = 120\nmax_duration_secs = 1800\n")
                .unwrap();
        let config = nc.smoker.to_smoker_config();
        assert_eq!(config.default_duration, std::time::Duration::from_secs(120));
        assert_eq!(config.max_duration, std::time::Duration::from_secs(1800));
    }

    /// L7: enabling ingress binds real listeners, so it must be opt-in.
    #[test]
    fn ingress_disabled_by_default() {
        let nc = NodeConfig::parse("").unwrap();
        assert!(!nc.ingress.enabled);
        assert_eq!(nc.ingress.http_port, 80);
        assert_eq!(nc.ingress.https_port, 443);
    }

    #[test]
    fn ingress_section_parses_and_converts() {
        let nc = NodeConfig::parse(
            r#"
            [ingress]
            enabled = true
            http_port = 8080
            https_port = 8443
            max_connections = 500
        "#,
        )
        .unwrap();
        assert!(nc.ingress.enabled);
        let wc = nc.ingress.to_wrapper_config();
        assert_eq!(wc.http_port, 8080);
        assert_eq!(wc.https_port, 8443);
        assert_eq!(wc.max_connections, 500);
        assert!(wc.tls_cert_path.is_none());
    }

    /// #2381: an operator can lower the body cap and the shared body budget.
    #[test]
    fn ingress_section_sets_the_request_body_limits() {
        let nc = NodeConfig::parse(
            r#"
            [ingress]
            max_request_body_bytes = 65536
            request_body_budget_bytes = 1048576
        "#,
        )
        .unwrap();
        let wc = nc.ingress.to_wrapper_config();
        assert_eq!(wc.max_request_body_bytes, 65_536);
        assert_eq!(wc.request_body_budget_bytes, 1_048_576);
    }

    /// #2383: the connection cap and the per-source handshake share are
    /// node settings.
    #[test]
    fn ingress_section_sets_the_connection_limits() {
        let nc = NodeConfig::parse(
            r#"
            [ingress]
            max_open_connections = 2048
            max_tls_handshakes_per_source = 4
        "#,
        )
        .unwrap();
        let wc = nc.ingress.to_wrapper_config();
        assert_eq!(wc.max_open_connections, 2048);
        assert_eq!(wc.max_tls_handshakes_per_source, 4);
    }

    /// #2109: `address_interface` is optional and names the interface a
    /// failover address goes on.
    #[test]
    fn ingress_address_interface_is_optional() {
        let none = NodeConfig::parse("[ingress]\nenabled = true").unwrap();
        assert_eq!(none.ingress.address_interface, None);
        let named =
            NodeConfig::parse("[ingress]\nenabled = true\naddress_interface = \"enp1s0\"").unwrap();
        assert_eq!(named.ingress.address_interface.as_deref(), Some("enp1s0"));
        named.ingress.validate().unwrap();
        for bad in [
            "",
            "..",
            "eth0/../x",
            "eth 0",
            "a-name-longer-than-15",
            "-o",
        ] {
            let mut config = named.clone();
            config.ingress.address_interface = Some(bad.to_string());
            // A leading '-' would read as a flag to `ip`.
            assert!(config.ingress.validate().is_err(), "{bad}");
        }
    }

    /// #1667: the ACME keys default to Let's Encrypt and need a contact.
    #[test]
    fn ingress_acme_settings_default_to_lets_encrypt_and_need_a_contact() {
        let none = NodeConfig::parse("[ingress]\nenabled = true").unwrap();
        none.ingress.validate().unwrap();
        assert_eq!(none.ingress.acme_settings().unwrap(), None);

        let contact_only =
            NodeConfig::parse("[ingress]\nacme_contact = \"ops@example.com\"").unwrap();
        contact_only.ingress.validate().unwrap();
        let settings = contact_only.ingress.acme_settings().unwrap().unwrap();
        assert_eq!(
            settings.directory,
            crate::wrapper::acme::state::LETS_ENCRYPT_DIRECTORY
        );
        assert_eq!(settings.contact, "ops@example.com");
        assert_eq!(settings.directory_roots_pem, None);

        for toml in [
            "[ingress]\nacme_directory = \"https://127.0.0.1:14000/dir\"",
            "[ingress]\nacme_ca_root = \"/pebble.pem\"",
        ] {
            let error = NodeConfig::parse(toml)
                .unwrap()
                .ingress
                .validate()
                .unwrap_err()
                .to_string();
            assert!(error.contains("acme_contact"), "{error}");
        }
        for toml in [
            "[ingress]\nacme_contact = \"not-an-email\"",
            "[ingress]\nacme_contact = \"ops@example.com\"\nacme_directory = \"http://plain/dir\"",
        ] {
            assert!(
                NodeConfig::parse(toml).unwrap().ingress.validate().is_err(),
                "{toml}"
            );
        }
    }

    /// #1667: a test CA's root comes from a file, so a node can talk to
    /// Pebble; a file that isn't PEM is refused when the settings are read.
    #[test]
    fn ingress_acme_ca_root_is_read_from_disk() {
        let directory = tempfile::tempdir().unwrap();
        let root = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let path = directory.path().join("pebble.minica.pem");
        std::fs::write(&path, root.cert.pem()).unwrap();
        let toml = format!(
            "[ingress]\nacme_contact = \"ops@example.com\"\nacme_directory = \"https://localhost:14000/dir\"\nacme_ca_root = {:?}",
            path.display().to_string()
        );
        let settings = NodeConfig::parse(&toml)
            .unwrap()
            .ingress
            .acme_settings()
            .unwrap()
            .unwrap();
        assert_eq!(settings.directory, "https://localhost:14000/dir");
        assert_eq!(settings.directory_roots_pem, Some(root.cert.pem()));

        std::fs::write(&path, "not pem").unwrap();
        assert!(
            NodeConfig::parse(&toml)
                .unwrap()
                .ingress
                .acme_settings()
                .is_err()
        );
        let missing = toml.replace("pebble.minica.pem", "missing.pem");
        assert!(
            NodeConfig::parse(&missing)
                .unwrap()
                .ingress
                .acme_settings()
                .is_err()
        );
    }

    #[test]
    fn ingress_rejects_incomplete_explicit_certificate_pair() {
        for toml in [
            "[ingress]\ntls_cert = \"/cert.pem\"",
            "[ingress]\ntls_key = \"/key.pem\"",
        ] {
            let config = NodeConfig::parse(toml).unwrap();
            let error = config.ingress.validate().unwrap_err().to_string();
            assert!(error.contains("tls_cert"), "unexpected error: {error}");
            assert!(error.contains("tls_key"), "unexpected error: {error}");
        }

        let complete =
            NodeConfig::parse("[ingress]\ntls_cert = \"/cert.pem\"\ntls_key = \"/key.pem\"")
                .unwrap();
        complete.ingress.validate().unwrap();
    }

    #[test]
    fn phase15_policy_defaults_protected_and_parses_explicit_operations() {
        let defaults = NodeConfig::parse("").unwrap();
        assert!(defaults.testing.safety_class.is_protected());
        assert!(defaults.testing.allowed_operations.is_empty());

        let configured = NodeConfig::parse(
            r#"
            [testing]
            safety_class = "staging"
            allowed_operations = ["provision_isolated_workloads", "inject_workload_faults"]
            max_lease_seconds = 900
            max_node_pressure_cpu_percent = 80
            max_node_pressure_memory_percent = 90
        "#,
        )
        .unwrap();
        assert_eq!(configured.testing.max_lease_seconds, 900);
        assert_eq!(configured.testing.max_node_pressure_cpu_percent, 80);
        assert_eq!(configured.testing.max_node_pressure_memory_percent, 90);
        assert!(
            configured
                .testing
                .allowed_operations
                .contains(&crate::testkit::safety::OperationPermission::InjectWorkloadFaults)
        );

        let mut invalid = defaults;
        invalid.testing.max_lease_seconds = 0;
        assert!(invalid.validate().is_err());
        invalid.testing.max_lease_seconds = crate::testkit::safety::MAX_TEST_LEASE_SECONDS + 1;
        assert!(invalid.validate().is_err());
    }

    /// L8: loading eBPF needs root + a recent kernel, so it is opt-in.
    #[test]
    fn ebpf_disabled_by_default() {
        let nc = NodeConfig::parse("").unwrap();
        assert!(!nc.ebpf.enabled);
        assert_eq!(nc.ebpf.cgroup_path, PathBuf::from("/sys/fs/cgroup"));
        assert!(nc.ebpf.program_dir.is_none());
        // The kernel-truth sweep defaults on with a sane interval.
        assert_eq!(nc.ebpf.sweep_interval_secs, 60);
    }

    #[test]
    fn ebpf_sweep_interval_parses_and_zero_disables() {
        let nc = NodeConfig::parse(
            r#"
            [ebpf]
            sweep_interval_secs = 0
        "#,
        )
        .unwrap();
        assert_eq!(nc.ebpf.sweep_interval_secs, 0);
    }

    #[test]
    fn ebpf_section_parses_explicit_program_dir() {
        let nc = NodeConfig::parse(
            r#"
            [ebpf]
            enabled = true
            program_dir = "/opt/reliaburger/bpf"
            cgroup_path = "/sys/fs/cgroup"
        "#,
        )
        .unwrap();
        assert!(nc.ebpf.enabled);
        // An explicit program_dir overrides the embedded object.
        assert_eq!(
            nc.ebpf.resolve_program_dir(),
            Some(PathBuf::from("/opt/reliaburger/bpf"))
        );
    }

    #[test]
    fn parse_node_config_all_fields() {
        let toml_str = r#"
            [node]
            name = "node-1"
            labels = { region = "us-east", ssd = "true" }

            [cluster]
            name = "payments.prod"
            join = ["10.0.1.5:9443", "10.0.1.6:9443"]

            [storage]
            data = "/mnt/fast/data"
            images = "/mnt/fast/images"
            logs = "/mnt/slow/logs"
            metrics = "/mnt/slow/metrics"
            volumes = "/mnt/fast/volumes"

            [resources]
            reserved_cpu = "1000m"
            reserved_memory = "1Gi"
            gpu_enabled = false

            [network]
            advertise_address = "10.0.1.5"
            port_range = { start = 20000, end = 50000 }
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.node.name.as_deref(), Some("node-1"));
        assert_eq!(nc.node.labels.get("region").unwrap(), "us-east");
        assert_eq!(nc.cluster.name, "payments.prod");
        assert_eq!(nc.cluster.join.len(), 2);
        assert_eq!(nc.storage.data, PathBuf::from("/mnt/fast/data"));
        assert_eq!(nc.resources.reserved_cpu, "1000m");
        assert!(!nc.resources.gpu_enabled);
        assert_eq!(nc.network.advertise_address.as_deref(), Some("10.0.1.5"));
        assert_eq!(nc.network.port_range.start, 20000);
    }

    #[test]
    fn profile_defaults_to_standard_and_parses_lite() {
        assert_eq!(
            NodeConfig::parse("").unwrap().resources.profile,
            NodeProfile::Standard
        );
        let lite = NodeConfig::parse("[resources]\nprofile = \"lite\"\n").unwrap();
        assert_eq!(lite.resources.profile, NodeProfile::Lite);
        assert!(NodeConfig::parse("[resources]\nprofile = \"tiny\"\n").is_err());
    }

    /// #2561: a lite node caps the connections its API holds open, so a
    /// flood of clients can't grow Bun past a 1 GiB node; a standard node
    /// sets no cap, as before. `relish status` lists the cap.
    #[test]
    fn a_lite_node_caps_its_api_connections_and_says_so() {
        assert_eq!(NodeProfile::Standard.api_max_connections(), None);
        assert_eq!(
            NodeProfile::Lite.api_max_connections(),
            Some(LITE_API_MAX_CONNECTIONS)
        );
        assert!(
            NodeProfile::Lite
                .changes()
                .iter()
                .any(|change| change.contains("API") && change.contains("256")),
            "{:?}",
            NodeProfile::Lite.changes()
        );
        assert!(NodeProfile::Standard.changes().is_empty());
    }

    #[test]
    fn a_standard_profile_is_left_out_of_a_rendered_config() {
        let rendered = toml::to_string(&NodeConfig::default()).unwrap();
        assert!(!rendered.contains("profile"), "{rendered}");
        let mut config = NodeConfig::default();
        config.resources.profile = NodeProfile::Lite;
        let rendered = toml::to_string(&config).unwrap();
        assert!(rendered.contains("profile = \"lite\""), "{rendered}");
        assert_eq!(NodeConfig::parse(&rendered).unwrap(), config);
    }

    #[test]
    fn parse_node_config_minimal_join() {
        let toml_str = r#"
            [cluster]
            join = ["10.0.1.5:9443"]
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.cluster.join, vec!["10.0.1.5:9443"]);
        assert_eq!(nc.cluster.name, "default");
        // All other sections have defaults
        assert_eq!(nc.storage, StorageSection::default());
    }

    #[test]
    fn cluster_council_size_is_unset_unless_given_and_must_be_odd() {
        assert_eq!(NodeConfig::default().cluster.council_size, None);
        let five = NodeConfig::parse("[cluster]\ncouncil_size = 5").unwrap();
        assert_eq!(
            five.cluster.council_size,
            Some(crate::council::CouncilSize::APPLIANCE)
        );
        let error = NodeConfig::parse("[cluster]\ncouncil_size = 4")
            .unwrap_err()
            .to_string();
        assert!(error.contains("pick an odd size from 1 to 7"), "{error}");
    }

    #[test]
    fn cluster_name_must_be_a_valid_spiffe_trust_domain() {
        let valid = NodeConfig::parse("[cluster]\nname = \"payments.prod\"").unwrap();
        valid.cluster.validate().unwrap();

        for name in ["", "UPPER", "has/slash", "-leading", "trailing-"] {
            let mut invalid = NodeConfig::default();
            invalid.cluster.name = name.to_string();
            assert!(invalid.cluster.validate().is_err(), "accepted {name:?}");
        }
    }

    fn node_name_error(name: &str) -> Option<super::super::error::ConfigError> {
        let quoted = toml::Value::String(name.to_string()).to_string();
        let config = NodeConfig::parse(&format!("[node]\nname = {quoted}")).unwrap();
        config.validate().err()
    }

    #[test]
    fn a_node_name_longer_than_a_dns_label_is_refused() {
        // Gossip sync datagrams and SPIFFE ids assume a name of at most 63
        // bytes (#2394).
        let error = node_name_error(&"a".repeat(64)).expect("64 bytes accepted");
        assert!(
            matches!(&error, super::super::error::ConfigError::InvalidValue { field, .. }
                if field == "node.name"),
            "{error:?}"
        );
        assert!(node_name_error(&"a".repeat(63)).is_none());
    }

    #[test]
    fn a_node_name_with_a_control_character_is_refused() {
        for name in [
            "node\n1",
            "node\u{7f}",
            "",
            "Node-1",
            "node_1",
            "-node",
            "node-",
            "node.example",
            "node 1",
        ] {
            let error = node_name_error(name).unwrap_or_else(|| panic!("accepted {name:?}"));
            assert!(error.to_string().contains("node.name"), "{name:?}: {error}");
        }
        for name in ["node-1", "home-2", "w1", "0"] {
            assert!(node_name_error(name).is_none(), "refused {name:?}");
        }
    }

    #[test]
    fn parse_node_config_with_labels() {
        let toml_str = r#"
            [node]
            labels = { gpu_model = "a100", rack = "r42" }
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.node.labels.get("gpu_model").unwrap(), "a100");
        assert_eq!(nc.node.labels.get("rack").unwrap(), "r42");
        assert_eq!(nc.node.labels.len(), 2);
    }

    #[test]
    fn parse_node_config_custom_storage_paths() {
        let toml_str = r#"
            [storage]
            data = "/opt/reliaburger/data"
            images = "/opt/reliaburger/images"
            logs = "/opt/reliaburger/logs"
            metrics = "/opt/reliaburger/metrics"
            volumes = "/opt/reliaburger/volumes"
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.storage.data, PathBuf::from("/opt/reliaburger/data"));
        assert_eq!(nc.storage.images, PathBuf::from("/opt/reliaburger/images"));
    }

    #[test]
    fn parse_metrics_section_defaults() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(nc.metrics.collection_interval_secs, 10);
        assert_eq!(nc.metrics.retention_days, 7);
        assert_eq!(nc.metrics.scrape_interval_secs, 30);
        assert_eq!(nc.metrics.app_scrape_interval_secs, 10);
        assert!(nc.metrics.alerts_enabled);
        assert!(nc.metrics.object_store_url.is_empty());
    }

    #[test]
    fn parse_metrics_section_custom() {
        let toml_str = r#"
            [metrics]
            collection_interval_secs = 5
            retention_days = 30
            scrape_interval_secs = 15
            alerts_enabled = false
            object_store_url = "s3://my-bucket/metrics"
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.metrics.collection_interval_secs, 5);
        assert_eq!(nc.metrics.retention_days, 30);
        assert_eq!(nc.metrics.object_store_url, "s3://my-bucket/metrics");
        assert!(!nc.metrics.alerts_enabled);
    }

    #[test]
    fn scrape_targets_default_empty() {
        let nc = NodeConfig::parse("").unwrap();
        assert!(nc.metrics.scrape_targets.is_empty());
    }

    #[test]
    fn scrape_targets_parse() {
        let toml_str = r#"
            [metrics]
            scrape_interval_secs = 15

            [[metrics.scrape_targets]]
            job = "default/web"
            url = "http://127.0.0.1:9100/metrics"

            [[metrics.scrape_targets]]
            job = "default/api"
            url = "http://127.0.0.1:9200/metrics"
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.metrics.scrape_interval_secs, 15);
        assert_eq!(nc.metrics.scrape_targets.len(), 2);
        assert_eq!(nc.metrics.scrape_targets[0].job, "default/web");
        assert_eq!(
            nc.metrics.scrape_targets[0].url,
            "http://127.0.0.1:9100/metrics"
        );
    }

    #[test]
    fn the_code_lock_defaults_on_and_node_toml_can_turn_it_off() {
        let config = NodeConfig::parse("").unwrap();
        assert!(config.node.lock_code_in_memory);
        // The default stays out of a written node.toml.
        let written = toml::to_string(&config).unwrap();
        assert!(!written.contains("lock_code_in_memory"), "{written}");

        let off = NodeConfig::parse("[node]\nlock_code_in_memory = false\n").unwrap();
        assert!(!off.node.lock_code_in_memory);
        let written = toml::to_string(&off).unwrap();
        assert!(written.contains("lock_code_in_memory = false"), "{written}");
        assert_eq!(NodeConfig::parse(&written).unwrap(), off);
    }

    #[test]
    fn alert_thresholds_default_to_the_builtin_rules_and_stay_out_of_a_written_config() {
        let config = NodeConfig::parse("").unwrap();
        assert_eq!(
            config.alerts.thresholds,
            AlertThresholds {
                cpu_throttle: 90.0,
                oom_risk: 95.0,
                memory_high: 85.0,
                disk_high: 80.0,
            }
        );
        config.alerts.validate().unwrap();
        let written = toml::to_string(&config).unwrap();
        assert!(!written.contains("thresholds"), "{written}");
    }

    #[test]
    fn alert_thresholds_parse_from_integers_and_decimals() {
        let config =
            NodeConfig::parse("[alerts.thresholds]\nmemory_high = 90\noom_risk = 97.5\n").unwrap();
        assert_eq!(
            config.alerts.thresholds,
            AlertThresholds {
                memory_high: 90.0,
                oom_risk: 97.5,
                ..AlertThresholds::default()
            }
        );
        config.alerts.validate().unwrap();
        config.validate().unwrap();
        // A changed threshold is written back and reads the same.
        let written = toml::to_string(&config).unwrap();
        assert_eq!(NodeConfig::parse(&written).unwrap(), config);
    }

    #[test]
    fn an_unknown_alert_threshold_is_refused() {
        let error = NodeConfig::parse("[alerts.thresholds]\nmemory_hi = 90\n").unwrap_err();
        assert!(error.to_string().contains("memory_hi"), "{error}");
    }

    #[test]
    fn an_alert_threshold_outside_0_to_100_is_refused() {
        for field in ["cpu_throttle", "oom_risk", "memory_high", "disk_high"] {
            for value in ["0", "-5", "100.5", "nan", "inf"] {
                let config =
                    NodeConfig::parse(&format!("[alerts.thresholds]\n{field} = {value}\n"))
                        .unwrap();
                let error = config.alerts.validate().unwrap_err().to_string();
                assert!(
                    error.contains(&format!("thresholds.{field}")) && error.contains("at most 100"),
                    "{field} = {value}: {error}"
                );
                // The whole-config check refuses it too.
                assert!(config.validate().is_err(), "{field} = {value}");
            }
        }
        // 100 itself is allowed: the rule then never fires.
        let config = NodeConfig::parse("[alerts.thresholds]\ndisk_high = 100\n").unwrap();
        config.alerts.validate().unwrap();
    }

    #[test]
    fn a_memory_warning_above_the_memory_critical_is_refused() {
        let config = NodeConfig::parse("[alerts.thresholds]\nmemory_high = 96\n").unwrap();
        let error = config.alerts.validate().unwrap_err().to_string();
        assert!(
            error.contains("thresholds.memory_high") && error.contains("oom_risk (95)"),
            "{error}"
        );
        // Equal is allowed, and raising oom_risk with it fixes it.
        NodeConfig::parse("[alerts.thresholds]\nmemory_high = 95\n")
            .unwrap()
            .alerts
            .validate()
            .unwrap();
        NodeConfig::parse("[alerts.thresholds]\nmemory_high = 96\noom_risk = 98\n")
            .unwrap()
            .alerts
            .validate()
            .unwrap();
    }

    #[test]
    fn alerts_default_interval_validates() {
        assert!(AlertsSection::default().validate().is_ok());
    }

    #[test]
    fn alerts_zero_interval_is_rejected() {
        // OBS4: a zero interval would panic tokio's interval timer at startup.
        let section = AlertsSection {
            evaluation_interval_secs: 0,
            ..AlertsSection::default()
        };
        assert!(section.validate().is_err());
    }

    #[test]
    fn parse_logs_section_defaults() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(nc.logs.retention_days, 7);
        assert_eq!(nc.logs.export_interval_secs, 3600);
        assert!(nc.logs.export_path.is_none());
    }

    #[test]
    fn parse_logs_section_custom() {
        let toml_str = r#"
            [logs]
            retention_days = 14
            export_path = "s3://bucket/logs"
            export_interval_secs = 600
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.logs.retention_days, 14);
        assert_eq!(nc.logs.export_path.as_deref(), Some("s3://bucket/logs"));
        assert_eq!(nc.logs.export_interval_secs, 600);
    }

    /// Phase 16: unknown keys are rejected, not silently ignored. The removed
    /// `logs.max_file_size_mb` field did nothing, so a config still setting it
    /// now gets a clear error naming the field rather than a silent no-op.
    #[test]
    fn parse_logs_section_rejects_removed_max_file_size() {
        let error = NodeConfig::parse("[logs]\nmax_file_size_mb = 500\n").unwrap_err();
        assert!(
            error.to_string().contains("max_file_size_mb"),
            "error should name the unknown field, got: {error}"
        );
    }

    #[test]
    fn parse_trust_policy_defaults() {
        let nc = NodeConfig::parse("").unwrap();
        assert!(!nc.images.trust_policy.require_signatures);
        assert!(nc.images.trust_policy.keys.is_empty());
        assert!(nc.images.trust_policy.upstream.is_empty());
        assert!(nc.images.trust_policy.upstream_default.allow);
    }

    #[test]
    fn parse_upstream_trust_rules() {
        let nc = NodeConfig::parse(
            r#"
            [[images.trust_policy.upstream]]
            match = "docker.io/library/*"
            require_signatures = false

            [[images.trust_policy.upstream]]
            match = "ghcr.io/acme/web"

            [images.trust_policy.upstream_default]
            allow = false
            "#,
        )
        .unwrap();
        let policy = &nc.images.trust_policy;
        assert_eq!(policy.upstream.len(), 2);
        assert_eq!(policy.upstream[0].pattern, "docker.io/library/*");
        assert!(!policy.upstream_default.allow);
        policy.validate().unwrap();
    }

    fn upstream_rule_error(pattern: &str, require_signatures: bool) -> String {
        signature_rule_error(pattern, require_signatures, vec![])
    }

    fn signature_rule_error(
        pattern: &str,
        require_signatures: bool,
        cosign_keys: Vec<String>,
    ) -> String {
        let policy = TrustPolicySection {
            upstream: vec![UpstreamTrustRule {
                pattern: pattern.to_string(),
                require_signatures,
                cosign_keys,
            }],
            ..Default::default()
        };
        policy.validate().unwrap_err().to_string()
    }

    #[test]
    fn an_upstream_rule_that_could_never_match_is_refused() {
        for (pattern, reason) in [
            ("", "registry and repository"),
            ("*", "registry and repository"),
            ("docker.io/*/nginx", "only at its end"),
            ("nginx", "registry host"),
            ("library/nginx", "registry host"),
            ("docker.io/library/nginx:1.27", "no tag or digest"),
            ("docker.io/library/nginx@sha256:abc", "no tag or digest"),
        ] {
            let error = upstream_rule_error(pattern, false);
            assert!(error.contains(reason), "{pattern:?}: {error}");
        }
        for pattern in ["localhost:5000/*", "registry.internal:443/team/app"] {
            let policy = TrustPolicySection {
                upstream: vec![UpstreamTrustRule {
                    pattern: pattern.to_string(),
                    require_signatures: false,
                    cosign_keys: vec![],
                }],
                ..Default::default()
            };
            policy.validate().unwrap();
        }
    }

    /// A signature rule needs keys that parse, and keys need the rule to
    /// require signatures: either half alone would be a check that never runs.
    #[test]
    fn a_signature_rule_needs_cosign_keys_that_parse() {
        let key = crate::pickle::cosign::fixture::PUBLIC_KEY.to_string();
        let error = signature_rule_error("ghcr.io/acme/*", true, vec![]);
        assert!(error.contains("cosign_keys"), "{error}");
        let error = signature_rule_error("ghcr.io/acme/*", false, vec![key.clone()]);
        assert!(error.contains("without require_signatures"), "{error}");
        let error = signature_rule_error("ghcr.io/acme/*", true, vec!["not pem".into()]);
        assert!(error.contains("cosign public key"), "{error}");
        let policy = TrustPolicySection {
            upstream: vec![UpstreamTrustRule {
                pattern: "ghcr.io/acme/*".to_string(),
                require_signatures: true,
                cosign_keys: vec![key],
            }],
            ..Default::default()
        };
        policy.validate().unwrap();
    }

    #[test]
    fn a_duplicate_upstream_rule_is_refused() {
        let rule = UpstreamTrustRule {
            pattern: "ghcr.io/acme/*".to_string(),
            require_signatures: false,
            cosign_keys: vec![],
        };
        let policy = TrustPolicySection {
            upstream: vec![rule.clone(), rule],
            ..Default::default()
        };
        assert!(policy.validate().unwrap_err().to_string().contains("twice"));
    }

    #[test]
    fn registry_binds_to_loopback_by_default() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(nc.images.registry_bind, "127.0.0.1");
        assert_eq!(nc.images.registry_port, 5050);
    }

    #[test]
    fn max_context_bytes_defaults_to_256_mib() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(nc.images.max_context_bytes, 256 * 1024 * 1024);
    }

    #[test]
    fn max_context_bytes_is_configurable() {
        let nc = NodeConfig::parse("[images]\nmax_context_bytes = 1048576\n").unwrap();
        assert_eq!(nc.images.max_context_bytes, 1024 * 1024);
    }

    #[test]
    fn build_cache_cap_defaults_to_100_gib_and_is_configurable() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(nc.images.build_cache_max_bytes, 100 * 1024 * 1024 * 1024);
        let nc = NodeConfig::parse("[images]\nbuild_cache_max_bytes = 0\n").unwrap();
        assert_eq!(nc.images.build_cache_max_bytes, 0);
    }

    #[test]
    fn registry_bind_is_configurable() {
        let toml_str = r#"
            [images]
            registry_bind = "0.0.0.0"
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.images.registry_bind, "0.0.0.0");
    }

    #[test]
    fn parse_trust_policy_enabled_with_keys() {
        let toml_str = r#"
            [images.trust_policy]
            require_signatures = true
            keys = ["MFkwEwYHKoZIzj0CAQ...", "MFkwEwYHKoZIzj0CAR..."]
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert!(nc.images.trust_policy.require_signatures);
        assert_eq!(nc.images.trust_policy.keys.len(), 2);
    }

    #[test]
    fn parse_alerts_section_defaults() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(nc.alerts.evaluation_interval_secs, 30);
        assert!(nc.alerts.destinations.is_empty());
    }

    #[test]
    fn parse_alerts_section_with_destinations() {
        let toml_str = r#"
            [[alerts.destinations]]
            type = "webhook"
            url = "https://hooks.slack.com/services/T/B/xxx"
            severity = ["critical", "warning"]

            [[alerts.destinations]]
            type = "webhook"
            url = "https://events.pagerduty.com/v2/enqueue"
            severity = ["critical"]
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.alerts.destinations.len(), 2);
        assert_eq!(nc.alerts.destinations[0].dest_type, "webhook");
        assert_eq!(
            nc.alerts.destinations[0].url,
            "https://hooks.slack.com/services/T/B/xxx"
        );
        assert_eq!(
            nc.alerts.destinations[0].severity,
            vec!["critical", "warning"]
        );
        assert!(nc.alerts.destinations[0].secret.is_none());
        assert_eq!(nc.alerts.destinations[1].severity, vec!["critical"]);
    }

    #[test]
    fn security_section_defaults_to_no_paths_and_mtls_required() {
        let nc = NodeConfig::parse("").unwrap();
        assert!(nc.security.master_key_path.is_none());
        assert!(nc.security.bootstrap_path.is_none());
        assert!(nc.security.identity_dir.is_none());
        assert!(nc.security.require_mtls, "clusters fail closed by default");
        assert!(!nc.security.allow_insecure_cluster);
        assert!(!nc.security.allow_insecure_volume_transfer);
    }

    #[test]
    fn moving_volumes_without_node_certificates_is_an_explicit_opt_in() {
        let nc = NodeConfig::parse("[security]\nallow_insecure_volume_transfer = true\n").unwrap();
        assert!(nc.security.allow_insecure_volume_transfer);
    }

    #[test]
    fn a_security_section_that_omits_require_mtls_still_requires_it() {
        let nc = NodeConfig::parse(
            r#"
            [security]
            master_key_path = "/etc/reliaburger/master.key"
        "#,
        )
        .unwrap();
        assert!(nc.security.require_mtls);
        assert!(NodeConfig::default().security.require_mtls);
    }

    #[test]
    fn plaintext_cluster_transports_are_an_explicit_opt_in() {
        let nc = NodeConfig::parse(
            r#"
            [security]
            require_mtls = false
        "#,
        )
        .unwrap();
        assert!(!nc.security.require_mtls);
    }

    #[test]
    fn testing_policy_defaults_to_protected_and_denied() {
        let nc = NodeConfig::parse("").unwrap();
        assert_eq!(
            nc.testing.safety_class,
            crate::testkit::safety::ClusterSafetyClass::Unknown
        );
        assert!(nc.testing.allowed_operations.is_empty());
        assert!(!nc.testing.allow_protected_mutation);
    }

    #[test]
    fn testing_policy_parses_typed_permissions() {
        let nc = NodeConfig::parse(
            r#"
            [testing]
            safety_class = "development"
            allowed_operations = [
                "read_diagnostics",
                "provision_isolated_workloads",
            ]
            max_lease_seconds = 900
        "#,
        )
        .unwrap();
        assert_eq!(
            nc.testing.safety_class,
            crate::testkit::safety::ClusterSafetyClass::Development
        );
        assert!(
            nc.testing
                .allowed_operations
                .contains(&crate::testkit::safety::OperationPermission::ProvisionIsolatedWorkloads)
        );
        assert_eq!(nc.testing.max_lease_seconds, 900);
    }

    #[test]
    fn parse_security_section_paths() {
        let toml_str = r#"
            [security]
            master_key_path = "/etc/reliaburger/master.key"
            bootstrap_path = "/etc/reliaburger/security-bootstrap.json"
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(
            nc.security.master_key_path,
            Some(PathBuf::from("/etc/reliaburger/master.key"))
        );
        assert_eq!(
            nc.security.bootstrap_path,
            Some(PathBuf::from("/etc/reliaburger/security-bootstrap.json"))
        );
    }

    #[test]
    fn parse_security_section_identity_and_mtls() {
        let toml_str = r#"
            [security]
            identity_dir = "/var/lib/reliaburger/data/identity"
            require_mtls = true
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(
            nc.security.identity_dir,
            Some(PathBuf::from("/var/lib/reliaburger/data/identity"))
        );
        assert!(nc.security.require_mtls);
    }

    #[test]
    fn parse_alerts_section_with_secret() {
        let toml_str = r#"
            [alerts]
            evaluation_interval_secs = 15

            [[alerts.destinations]]
            type = "webhook"
            url = "https://example.com/hook"
            secret = "my-shared-secret"
        "#;
        let nc = NodeConfig::parse(toml_str).unwrap();
        assert_eq!(nc.alerts.evaluation_interval_secs, 15);
        assert_eq!(nc.alerts.destinations.len(), 1);
        assert_eq!(
            nc.alerts.destinations[0].secret.as_deref(),
            Some("my-shared-secret")
        );
    }

    // -- reconstruction thresholds (12b.2 D21/CP12) -----------------------

    #[test]
    fn reconstruction_defaults_validate() {
        assert!(ReconstructionSection::default().validate().is_ok());
    }

    #[test]
    fn reconstruction_rejects_zero_coverage() {
        let section = ReconstructionSection {
            report_threshold_percent: 0,
            ..ReconstructionSection::default()
        };
        assert!(section.validate().is_err());
    }

    #[test]
    fn reconstruction_rejects_coverage_above_100() {
        let section = ReconstructionSection {
            report_threshold_percent: 101,
            ..ReconstructionSection::default()
        };
        assert!(section.validate().is_err());
    }

    #[test]
    fn reconstruction_accepts_full_coverage() {
        let section = ReconstructionSection {
            report_threshold_percent: 100,
            ..ReconstructionSection::default()
        };
        assert!(section.validate().is_ok());
    }

    #[test]
    fn reconstruction_rejects_zero_timeout() {
        let section = ReconstructionSection {
            learning_period_timeout_secs: 0,
            ..ReconstructionSection::default()
        };
        assert!(section.validate().is_err());
    }

    #[test]
    fn reconstruction_section_parses_overrides() {
        let nc = NodeConfig::parse(
            r#"
            [reconstruction]
            report_threshold_percent = 80
            learning_period_timeout_secs = 20
        "#,
        )
        .unwrap();
        assert_eq!(nc.reconstruction.report_threshold_percent, 80);
        assert_eq!(nc.reconstruction.learning_period_timeout_secs, 20);
        assert!(nc.reconstruction.validate().is_ok());
    }

    // -- cluster backup (12b.2 D21/CP12) ----------------------------------

    #[test]
    fn cluster_backup_disabled_by_default() {
        let nc = NodeConfig::parse("").unwrap();
        assert!(nc.cluster.backup.url.is_none());
        assert!(!nc.cluster.backup.enabled());
        assert!(nc.cluster.backup.validate().is_ok());
    }

    #[test]
    fn cluster_backup_section_parses() {
        let nc = NodeConfig::parse(
            r#"
            [cluster.backup]
            url = "file:///var/backups/council"
            interval_secs = 60
            retain = 10
        "#,
        )
        .unwrap();
        assert!(nc.cluster.backup.enabled());
        assert_eq!(nc.cluster.backup.interval_secs, 60);
        assert_eq!(nc.cluster.backup.retain, 10);
        assert!(nc.cluster.backup.validate().is_ok());
    }

    #[test]
    fn cluster_backup_rejects_zero_retain_when_enabled() {
        let nc = NodeConfig::parse(
            r#"
            [cluster.backup]
            url = "file:///var/backups/council"
            retain = 0
        "#,
        )
        .unwrap();
        assert!(nc.cluster.backup.validate().is_err());
    }
}
