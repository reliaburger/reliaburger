/// Shared data types for Onion service discovery.
///
/// The `#[repr(C)]` structs match the BPF map key/value layouts
/// defined in `ebpf/onion_common.h`. They must stay in sync.
/// The Rust-side structs (`ServiceEntry`, `BackendInstance`) are
/// higher-level aggregates that Bun works with in userspace.
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

use super::identity::{IDENTITY_BYTES, KernelIdentity};
use super::vip::VirtualIP;

/// Maximum number of backends per service in the BPF map.
///
/// Limited by the BPF value size. 32 backends × 8 bytes each = 256
/// bytes of backend data, plus 16 bytes of header = 272 bytes total.
pub const MAX_BACKENDS: usize = 32;

/// Firewall action: allow the connection.
pub const FIREWALL_ALLOW: u32 = 1;

/// Firewall action: deny the connection (returns ECONNREFUSED).
pub const FIREWALL_DENY: u32 = 0;

// ---------------------------------------------------------------------------
// BPF map key/value structs (#[repr(C)] — must match ebpf/onion_common.h)
// ---------------------------------------------------------------------------

/// Key for the `backend_map` BPF hash map.
///
/// # Safety
/// This type is `#[repr(C)]` with no padding holes, making it safe
/// to interpret as raw bytes for BPF map operations.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BackendKey {
    /// Virtual IP in network byte order.
    pub vip: u32,
    /// Service port in network byte order.
    pub port: u16,
    /// Alignment padding.
    pub _pad: u16,
}

/// A single backend endpoint in the `backend_map` value.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BackendEndpoint {
    /// Real node IP in network byte order.
    pub host_ip: u32,
    /// Dynamically allocated host port in network byte order.
    pub host_port: u16,
    /// 1 = healthy, 0 = unhealthy (excluded from selection).
    pub healthy: u8,
    /// 1 = runs on this node. Once the view lease lapses, the connect hook
    /// still routes to these and refuses the rest.
    pub local: u8,
}

/// Value for the `backend_map` BPF hash map.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BackendValue {
    /// Total number of backends (healthy + unhealthy).
    pub count: u32,
    /// Round-robin counter (atomically incremented by the eBPF program).
    pub rr_index: u32,
    /// The service, as grants name it.
    pub app: KernelIdentity,
    /// The namespace that owns it.
    pub namespace: KernelIdentity,
    /// Backend array. Only the first `count` entries are valid.
    pub backends: [BackendEndpoint; MAX_BACKENDS],
}

/// Key for the `firewall_map` BPF hash map: a source and where it may go.
///
/// The source is one cgroup, or everything bound to one name in
/// `cgroup_source_map`. Cgroup ids start at 1, so a key with cgroup 0 is
/// always of the second sort.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FirewallKey {
    /// cgroup ID of the calling process, or 0 when `src` names the source.
    pub src_cgroup_id: u64,
    /// The source's name; all zeroes, and never looked at, when it's one cgroup.
    pub src: [u64; IDENTITY_BYTES / 8],
    /// The destination.
    pub dst: KernelIdentity,
}

impl FirewallKey {
    /// Everything that runs in one cgroup, on its way to `dst`.
    pub fn from_cgroup(src_cgroup_id: u64, dst: KernelIdentity) -> Self {
        Self {
            src_cgroup_id,
            src: [0; IDENTITY_BYTES / 8],
            dst,
        }
    }

    /// Every cgroup bound to the name `src`, on its way to `dst`.
    pub fn from_source(src: KernelIdentity, dst: KernelIdentity) -> Self {
        Self {
            src_cgroup_id: 0,
            src: src.words(),
            dst,
        }
    }
}

/// Value for the `firewall_map` BPF hash map.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FirewallValue {
    /// `FIREWALL_DENY` (0) or `FIREWALL_ALLOW` (1).
    pub action: u32,
}

/// The `destination_map` port meaning "every port of this address".
pub const DESTINATION_ANY_PORT: u16 = 0;

/// Key for the `destination_map` BPF hash map: a real IPv4 destination.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DestinationKey {
    /// Destination address in network byte order.
    pub ip: u32,
    /// Destination port in network byte order, or [`DESTINATION_ANY_PORT`].
    pub port: u16,
    /// Alignment padding.
    pub _pad: u16,
}

impl DestinationKey {
    /// The key for `address:port` (host byte order in, network order stored).
    pub fn new(address: Ipv4Addr, port: u16) -> Self {
        Self {
            ip: u32::from(address).to_be(),
            port: port.to_be(),
            _pad: 0,
        }
    }

    /// The key covering every port of `address`.
    pub fn any_port(address: Ipv4Addr) -> Self {
        Self::new(address, DESTINATION_ANY_PORT)
    }
}

/// Value for the `destination_map` BPF hash map: who owns the destination.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DestinationValue {
    /// The destination `firewall_map` grants name: a service's, or a job's.
    pub app: KernelIdentity,
    /// Owning namespace.
    pub namespace: KernelIdentity,
    /// 1 when two owners claim the address at once. The connect hooks then
    /// refuse every namespaced caller, rather than guess which is current.
    pub contested: u32,
    /// Alignment padding.
    pub _pad: u32,
}

impl DestinationValue {
    /// An address with one owner.
    pub fn owned(app: KernelIdentity, namespace: KernelIdentity) -> Self {
        Self {
            app,
            namespace,
            contested: 0,
            _pad: 0,
        }
    }

    /// The same address, once somebody else claims it too.
    pub fn contested(self) -> Self {
        Self {
            contested: 1,
            ..self
        }
    }
}

/// Key of the single `view_lease_map` entry.
pub const VIEW_LEASE_KEY: u32 = 0;

/// Value for the `view_lease_map` BPF hash map: the kernel's copy of this
/// node's [`crate::onion::lease::ViewLease`]. Once `enforced` is 1 and the
/// boot clock passes `expires_ns`, the connect hook routes only to backends
/// marked local, even if Bun has died.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ViewLeaseValue {
    /// Expiry on `CLOCK_BOOTTIME`, in nanoseconds.
    pub expires_ns: u64,
    /// 1 when the lease is enforced, 0 when it never lapses.
    pub enforced: u32,
    /// Alignment padding.
    pub _pad: u32,
}

impl ViewLeaseValue {
    /// The kernel value for a lease's current state.
    pub fn from_lease(lease: &crate::onion::lease::ViewLease) -> Self {
        match lease.expires_ns() {
            Some(expires_ns) => Self {
                expires_ns,
                enforced: 1,
                _pad: 0,
            },
            None => Self {
                expires_ns: 0,
                enforced: 0,
                _pad: 0,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// aya Pod implementations (Linux + ebpf feature only)
// ---------------------------------------------------------------------------

// SAFETY: All BPF map structs are #[repr(C)], Copy, 'static, and have
// no padding holes (all padding is explicit via _pad fields). This makes
// them safe to interpret as raw bytes for BPF map operations.
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for BackendKey {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for BackendEndpoint {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for BackendValue {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for FirewallKey {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for FirewallValue {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for ViewLeaseValue {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for DestinationKey {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for DestinationValue {}
#[cfg(all(feature = "ebpf", target_os = "linux"))]
unsafe impl aya::Pod for KernelIdentity {}

// ---------------------------------------------------------------------------
// Rust-side service state (userspace, not sent to BPF directly)
// ---------------------------------------------------------------------------

/// Errors from Onion operations.
#[derive(Debug, thiserror::Error)]
pub enum OnionError {
    /// Saved service ownership cannot be restored as a complete consistent map.
    #[error("invalid service snapshot for {service:?}: {reason}")]
    InvalidSnapshot {
        /// Qualified service whose original ownership is invalid or conflicting.
        service: String,
        /// Validation failure; recovery must not publish a partial inventory.
        reason: &'static str,
    },

    #[error("service {name:?} not found")]
    ServiceNotFound { name: String },

    #[error("backend {instance_id:?} not found for service {app_name:?}")]
    BackendNotFound {
        app_name: String,
        instance_id: String,
    },

    #[error("service {name:?} already registered")]
    AlreadyRegistered { name: String },

    #[error("too many backends for {app_name:?}: limit is {MAX_BACKENDS}")]
    TooManyBackends { app_name: String },

    #[error("virtual IP space exhausted allocating a VIP for {name:?}")]
    VipSpaceExhausted { name: String },

    #[error("eBPF load failed: {reason}")]
    EbpfLoadFailed { reason: String },
}

/// Full service state maintained by Bun in userspace.
///
/// Bun compiles this into the BPF map entries. This is the
/// source-of-truth that the `ServiceMap` stores and that
/// `relish resolve` displays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceEntry {
    /// App name (e.g. "redis").
    pub app_name: String,
    /// Namespace (e.g. "default").
    pub namespace: String,
    /// Virtual IP for this service.
    pub vip: VirtualIP,
    /// Declared container port (e.g. 6379).
    pub port: u16,
    /// Current backends.
    pub backends: Vec<BackendInstance>,
    /// Firewall allow_from rules. `None` means namespace-default
    /// isolation (same namespace only).
    pub firewall_allow_from: Option<Vec<String>>,
}

impl ServiceEntry {
    /// The service, as the kernel's maps name it.
    pub fn app_identity(&self) -> KernelIdentity {
        KernelIdentity::of_service(self.vip)
    }

    /// Its namespace, as the kernel's maps name it.
    pub fn namespace_identity(&self) -> KernelIdentity {
        KernelIdentity::of_namespace(&self.namespace)
    }
}

/// A single backend instance of a service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendInstance {
    /// Instance ID (e.g. "redis-0").
    pub instance_id: String,
    /// Reachable backend IP: a local container or a remote node.
    pub node_ip: Ipv4Addr,
    /// Port at that address: the local container port or remote published port.
    pub host_port: u16,
    /// Whether this backend is currently healthy.
    pub healthy: bool,
    /// Whether this node's own agent runs the backend. Only this node can
    /// hand a local backend's address to anything else, so local backends
    /// stay routable after the view lease lapses. Absent means remote, which
    /// fails closed.
    #[serde(default)]
    pub local: bool,
}

/// Response type for `relish resolve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveResponse {
    /// App name.
    pub app_name: String,
    /// Namespace.
    pub namespace: String,
    /// Virtual IP address.
    pub vip: String,
    /// Declared service port.
    pub port: u16,
    /// Number of healthy backends.
    pub healthy_backends: usize,
    /// Total number of backends.
    pub total_backends: usize,
    /// Backend details.
    pub backends: Vec<ResolveBackend>,
}

/// A backend in the resolve response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveBackend {
    /// Instance ID.
    pub instance_id: String,
    /// Node IP address.
    pub node_ip: String,
    /// Host port.
    pub host_port: u16,
    /// Whether the backend is healthy.
    pub healthy: bool,
}

impl ServiceEntry {
    /// Convert to a resolve response for the API/CLI.
    pub fn to_resolve_response(&self) -> ResolveResponse {
        let healthy_count = self.backends.iter().filter(|b| b.healthy).count();
        ResolveResponse {
            app_name: self.app_name.clone(),
            namespace: self.namespace.clone(),
            vip: self.vip.0.to_string(),
            port: self.port,
            healthy_backends: healthy_count,
            total_backends: self.backends.len(),
            backends: self
                .backends
                .iter()
                .map(|b| ResolveBackend {
                    instance_id: b.instance_id.clone(),
                    node_ip: b.node_ip.to_string(),
                    host_port: b.host_port,
                    healthy: b.healthy,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_key_size() {
        assert_eq!(std::mem::size_of::<BackendKey>(), 8);
    }

    #[test]
    fn backend_endpoint_size() {
        assert_eq!(std::mem::size_of::<BackendEndpoint>(), 8);
    }

    #[test]
    fn backend_value_size() {
        // 4 (count) + 4 (rr_index) + 32 (app) + 32 (namespace)
        // + 32 * 8 (backends) = 328
        assert_eq!(std::mem::size_of::<BackendValue>(), 328);
    }

    #[test]
    fn firewall_key_size() {
        assert_eq!(std::mem::size_of::<FirewallKey>(), 72);
    }

    #[test]
    fn firewall_value_size() {
        assert_eq!(std::mem::size_of::<FirewallValue>(), 4);
    }

    #[test]
    fn destination_key_and_value_match_the_kernel_layout() {
        assert_eq!(std::mem::size_of::<DestinationKey>(), 8);
        assert_eq!(std::mem::size_of::<DestinationValue>(), 72);
        let key = DestinationKey::new(Ipv4Addr::new(10, 0, 2, 2), 8080);
        assert_eq!(key.ip, u32::from(Ipv4Addr::new(10, 0, 2, 2)).to_be());
        assert_eq!(key.port, 8080u16.to_be());
        assert_eq!(DestinationKey::any_port(Ipv4Addr::LOCALHOST).port, 0);
    }

    #[test]
    fn service_entry_to_resolve_response() {
        let entry = ServiceEntry {
            app_name: "redis".to_string(),
            namespace: "default".to_string(),
            vip: VirtualIP(Ipv4Addr::new(127, 128, 0, 3)),
            port: 6379,
            backends: vec![
                BackendInstance {
                    instance_id: "redis-0".to_string(),
                    node_ip: Ipv4Addr::new(10, 0, 2, 2),
                    host_port: 30891,
                    healthy: true,
                    local: false,
                },
                BackendInstance {
                    instance_id: "redis-1".to_string(),
                    node_ip: Ipv4Addr::new(10, 0, 4, 2),
                    host_port: 31022,
                    healthy: false,
                    local: false,
                },
            ],
            firewall_allow_from: None,
        };

        let resp = entry.to_resolve_response();
        assert_eq!(resp.app_name, "redis");
        assert_eq!(resp.vip, "127.128.0.3");
        assert_eq!(resp.port, 6379);
        assert_eq!(resp.healthy_backends, 1);
        assert_eq!(resp.total_backends, 2);
    }
}
