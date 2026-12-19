/// Per-container network namespace management (Linux only).
///
/// Creates an isolated network namespace for each container with a veth
/// pair connecting it to the host. This gives every container its own
/// IP address and network stack, which is the foundation for service
/// discovery (Onion) and ingress (Wrapper).
///
/// IP scheme: each node gets a `/23` subnet from the `10.0.0.0/8`
/// private range. A /23 gives 510 usable host addresses (enough for
/// 500 containers per node), and 10.0.0.0/8 has room for 32,768
/// /23 blocks (enough for 10k+ nodes).
///
/// Node N's subnet: `10.{(N*2) >> 8}.{(N*2) & 0xFF}.0/23`
/// Gateway: first usable IP in the /23 block
/// Containers: start at gateway + 1
///
/// Two port mapping strategies:
/// - **Root mode**: nftables DNAT rules (kernel-level, zero overhead).
/// - **Rootless mode**: Rust TCP proxy via tokio (userspace forwarding).
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use super::InstanceId;
use super::command::{DirectCommandExecutor, RuntimeCommandExecutor};
use super::portmap::{self, NftCommandExecutor, NftExecutor};

/// Errors from network namespace operations.
#[derive(Debug, thiserror::Error)]
pub enum NetnsError {
    #[error("failed to create network namespace for {instance}: {reason}")]
    SetupFailed { instance: String, reason: String },

    #[error("failed to add port mapping {host_port}->{container_port} for {instance}: {reason}")]
    PortMappingFailed {
        instance: String,
        host_port: u16,
        container_port: u16,
        reason: String,
    },

    #[error("failed to tear down network for {instance}: {reason}")]
    TeardownFailed { instance: String, reason: String },
}

/// Tracks the network resources allocated to a single container.
///
/// Created by `setup_container_network`, cleaned up by
/// `teardown_container_network`. Holds everything needed to route
/// traffic to/from the container's isolated network namespace.
pub struct ContainerNetwork {
    /// Path to the network namespace file, e.g. `/var/run/netns/{instance_id}`.
    pub namespace_path: PathBuf,
    /// The container's IP address inside its namespace.
    pub container_ip: Ipv4Addr,
    /// The gateway IP (host-side veth endpoint).
    pub gateway_ip: Ipv4Addr,
    /// Name of the host-side veth interface.
    pub host_veth: String,
    /// Name of the container-side veth interface (always `eth0`).
    pub container_veth: String,
    /// Whether this network uses rootless mode (Rust proxy vs nftables).
    pub rootless: bool,
}

/// Handle to an active port mapping. Call `shutdown()` to remove the mapping.
/// Dropping a rootful handle alone leaves kernel state for runtime recovery.
pub struct PortMapHandle {
    /// Cancellation token that stops the TCP proxy (rootless) or
    /// signals that the map element should be removed (root).
    shutdown: CancellationToken,
    /// The map element's key, if root mode. Used for cleanup — the
    /// element is deleted by host port, no rule listing required.
    nft_element: Option<u16>,
    /// Host port being mapped.
    pub host_port: u16,
    /// Container port being mapped.
    pub container_port: u16,
}

impl PortMapHandle {
    /// Shut down this port mapping. For rootless mode, cancels the TCP
    /// proxy task. For root mode, deletes the map element — O(1),
    /// keyed by host port.
    pub async fn shutdown(self) -> Result<(), NetnsError> {
        self.shutdown.cancel();

        if let Some(host_port) = self.nft_element {
            NftCommandExecutor
                .run(&portmap::element_delete(host_port))
                .await
                .map_err(|reason| NetnsError::TeardownFailed {
                    instance: "nft-map".to_string(),
                    reason,
                })?;
        }

        Ok(())
    }

    /// Re-track a root-mode mapping installed by a previous bun
    /// process. Map elements live in the kernel and survive agent
    /// restarts, so adoption only needs a handle whose shutdown will
    /// delete the element — nothing is added here. Rootless runc uses
    /// slirp4netns and restores that owner through its own adoption record.
    pub fn for_adopted(host_port: u16, container_port: u16) -> Self {
        Self {
            shutdown: CancellationToken::new(),
            nft_element: Some(host_port),
            host_port,
            container_port,
        }
    }
}

// ---------------------------------------------------------------------------
// IP address calculation
// ---------------------------------------------------------------------------

/// Maximum containers per node. A /23 subnet has 510 usable addresses;
/// one is the gateway, leaving 509 for containers.
pub const MAX_CONTAINERS_PER_NODE: u16 = 509;

/// Maximum node index. 10.0.0.0/8 has 2^24 addresses, each /23 uses
/// 512, so we get 2^24 / 2^9 = 32,768 possible /23 blocks. Index 0
/// is reserved, giving us 1..32,767.
pub const MAX_NODE_INDEX: u16 = 32_767;

/// Compute the base address for a node's /23 subnet.
///
/// Node N's block starts at `10.{(N*2) >> 8}.{(N*2) & 0xFF}.0`.
/// Each node consumes two consecutive /24 blocks (a /23).
fn subnet_base(node_index: u16) -> (u8, u8) {
    let offset = (node_index as u32) * 2;
    let second_octet = (offset >> 8) as u8;
    let third_octet = (offset & 0xFF) as u8;
    (second_octet, third_octet)
}

/// Compute the container's IP address from the node index and
/// container index within that node.
///
/// Container index 0 maps to the second usable address in the /23
/// block (the first is the gateway).
pub fn container_ip(node_index: u16, container_index: u16) -> Ipv4Addr {
    let (oct2, oct3) = subnet_base(node_index);
    // Gateway is at base + 1 (i.e. .0.1), containers start at base + 2.
    // A /23 spans two /24 blocks, so the fourth octet wraps from the
    // lower block (.0.x) into the upper block (.1.x).
    let host_offset = (container_index as u32) + 2;
    let third = oct3.wrapping_add((host_offset >> 8) as u8);
    let fourth = (host_offset & 0xFF) as u8;
    Ipv4Addr::new(10, oct2, third, fourth)
}

/// Compute the gateway IP for a node's /23 subnet.
///
/// The gateway is the first usable address: `10.{oct2}.{oct3}.1`.
pub fn gateway_ip(node_index: u16) -> Ipv4Addr {
    let (oct2, oct3) = subnet_base(node_index);
    Ipv4Addr::new(10, oct2, oct3, 1)
}

/// Compute the CIDR string for a node's /23 subnet.
pub fn subnet_cidr(node_index: u16) -> String {
    let (oct2, oct3) = subnet_base(node_index);
    format!("10.{oct2}.{oct3}.0/23")
}

/// Derive a node index from a node ID string. Uses djb2 hash to map
/// the node ID into the 1..32,767 range.
pub fn node_index_from_id(node_id: &str) -> u16 {
    let hash: u32 = node_id.bytes().fold(5381u32, |acc, b| {
        acc.wrapping_mul(33).wrapping_add(b as u32)
    });
    ((hash % (MAX_NODE_INDEX as u32)) + 1) as u16
}

/// Generate the namespace path for an instance. The portable spec builder
/// names the same path when a sidecar joins it (#1120).
pub fn namespace_path(instance_id: &InstanceId) -> PathBuf {
    PathBuf::from(super::oci::network_namespace_path(instance_id))
}

/// Generate the host-side veth name for an instance.
///
/// Short readable IDs stay readable. Longer IDs use a stable hash suffix
/// rather than truncation: replicas normally differ near the end of their
/// names, so prefix truncation made `...-0` and `...-1` collide.
pub fn host_veth_name(instance_id: &InstanceId) -> String {
    let raw = format!("veth-{}-h", instance_id.0);
    if raw.len() <= 15 {
        return raw;
    }
    let hash = instance_id
        .0
        .bytes()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        });
    format!("veth-{:010x}", hash & 0xff_ffff_ffff)
}

// ---------------------------------------------------------------------------
// Namespace lifecycle
// ---------------------------------------------------------------------------

/// Describe resources before mutation, so failed or cancelled setup can be
/// retired using the persisted address reservation.
pub fn planned_container_network(
    instance: &InstanceId,
    node_index: u16,
    index: u16,
) -> Result<ContainerNetwork, NetnsError> {
    if node_index == 0 || node_index > MAX_NODE_INDEX || index >= MAX_CONTAINERS_PER_NODE {
        return Err(NetnsError::SetupFailed {
            instance: instance.0.clone(),
            reason: "address is outside the node container subnet".into(),
        });
    }
    Ok(ContainerNetwork {
        namespace_path: namespace_path(instance),
        container_ip: container_ip(node_index, index),
        gateway_ip: gateway_ip(node_index),
        host_veth: host_veth_name(instance),
        container_veth: "eth0".into(),
        rootless: false,
    })
}

/// Create a network namespace, veth pair, assign IPs, and set the
/// default route inside the namespace.
///
/// This is the main entry point for setting up container networking.
/// After this returns, the container can be started with its network
/// namespace path in the OCI spec, and it will have connectivity to
/// the host via the veth pair.
pub async fn setup_container_network(
    instance_id: &InstanceId,
    node_index: u16,
    container_index: u16,
    rootless: bool,
) -> Result<ContainerNetwork, NetnsError> {
    let batch_directory =
        private_temporary_directory().map_err(|error| NetnsError::SetupFailed {
            instance: instance_id.0.clone(),
            reason: format!("cannot make a directory for ip batch files: {error}"),
        })?;
    setup_container_network_with_commands(
        &DirectCommandExecutor,
        batch_directory.path(),
        instance_id,
        node_index,
        container_index,
        rootless,
    )
    .await
}

/// Prepare networking through the caller's exclusively owned command executor.
pub async fn setup_container_network_with_commands(
    executor: &impl RuntimeCommandExecutor,
    batch_directory: &Path,
    instance_id: &InstanceId,
    node_index: u16,
    container_index: u16,
    rootless: bool,
) -> Result<ContainerNetwork, NetnsError> {
    planned_container_network(instance_id, node_index, container_index)?;
    let ns_path = namespace_path(instance_id);
    let c_ip = container_ip(node_index, container_index);
    let gw_ip = gateway_ip(node_index);
    let h_veth = host_veth_name(instance_id);
    let c_veth = "eth0".to_string();
    let ns_name = format!("rb-{}", instance_id.0);
    let failed = |reason: String| NetnsError::SetupFailed {
        instance: instance_id.0.clone(),
        reason,
    };

    // Each command here runs under its own durable owner, which costs a
    // fresh exec and a dozen fsyncs, so the steps go in as few commands as
    // keep them correct (#2621). `ip -batch` runs its lines in order and
    // stops at the first that fails, so a batch cut short leaves a prefix
    // of its lines applied: the same resources, by the same names, that a
    // prefix of one command per line left. Teardown deletes the veth and
    // the namespace by name whatever ran, and the rest goes with them.
    //
    // The host side: the namespace, the veth pair with its container end
    // made inside the namespace as `eth0`, and the host end's address,
    // link and route. Each veth owns one address. A shared /23 connected
    // route would send traffic for every container through whichever veth
    // the host picks first.
    let gw_cidr = format!("{gw_ip}/32");
    let c_cidr = format!("{c_ip}/32");
    let gw_str = gw_ip.to_string();
    run_ip_batch(
        executor,
        batch_directory,
        &[],
        &[
            vec!["netns", "add", &ns_name],
            vec![
                "link", "add", &h_veth, "type", "veth", "peer", "name", &c_veth, "netns", &ns_name,
            ],
            vec!["address", "add", &gw_cidr, "dev", &h_veth],
            vec!["link", "set", &h_veth, "up"],
            vec!["route", "add", &c_cidr, "dev", &h_veth, "src", &gw_str],
        ],
        "create the network namespace and its veth pair",
    )
    .await
    .map_err(failed)?;

    // The container side, run inside the namespace: its address, its links
    // and its routes. Peers are behind other veth pairs, not on this link,
    // so the gateway is reached directly and every other destination goes
    // through the host.
    run_ip_batch(
        executor,
        batch_directory,
        &["-n", &ns_name],
        &[
            vec!["address", "add", &c_cidr, "dev", &c_veth],
            vec!["link", "set", &c_veth, "up"],
            vec!["link", "set", "lo", "up"],
            vec!["route", "add", &gw_cidr, "dev", &c_veth],
            vec!["route", "add", "default", "via", &gw_str],
        ],
        "address and route the container's veth",
    )
    .await
    .map_err(failed)?;

    // The namespace belongs to the node's user namespace, not the
    // container's, so container root has no CAP_NET_BIND_SERVICE here.
    // Let any container user bind any port and open ICMP echo sockets, as
    // Docker does: the namespace holds only this container, so there's no
    // one to impersonate on port 80. Both values go in one `sysctl -w`:
    // a failure fails the setup either way, and the values live and die
    // with the namespace.
    run_cmd(
        executor,
        "ip",
        &[
            "netns",
            "exec",
            &ns_name,
            "sysctl",
            "-w",
            "net.ipv4.ip_unprivileged_port_start=0",
            "net.ipv4.ping_group_range=0 2147483647",
        ],
        instance_id,
        "open low ports to the container user",
    )
    .await?;

    // 10. Masquerade the container's outbound traffic behind the node's
    // address. Every rootful container needs it, not only one that publishes
    // a port: without it a call to another node leaves with the 10.x source,
    // which that node drops and couldn't route a reply to anyway (#2219).
    // Idempotent, node-wide, and never removed, so a later teardown can't
    // take it from containers that still run.
    if !rootless {
        ensure_nft_table(executor)
            .await
            .map_err(|reason| NetnsError::SetupFailed {
                instance: instance_id.0.clone(),
                reason,
            })?;
    }

    // 11. Enable IP forwarding on the host (idempotent)
    run_cmd(
        executor,
        "sysctl",
        &["-w", "net.ipv4.ip_forward=1"],
        instance_id,
        "enable IP forwarding",
    )
    .await?;

    // 12. Let that forwarded traffic past a host firewall's FORWARD policy
    allow_container_forwarding()
        .await
        .map_err(|reason| NetnsError::SetupFailed {
            instance: instance_id.0.clone(),
            reason,
        })?;

    Ok(ContainerNetwork {
        namespace_path: ns_path,
        container_ip: c_ip,
        gateway_ip: gw_ip,
        host_veth: h_veth,
        container_veth: c_veth,
        rootless,
    })
}

/// Write an app's network sysctls (#1122) into the namespace
/// [`setup_container_network_with_commands`] made for `instance_id`.
///
/// The namespace belongs to the node's user namespace, not the container's,
/// so container root can't write them and runc writing them from inside
/// would fail. The node can, as it does for the low-ports sysctls above.
pub async fn write_sysctls_with_commands(
    executor: &impl RuntimeCommandExecutor,
    instance_id: &InstanceId,
    sysctls: &std::collections::BTreeMap<String, String>,
) -> Result<(), NetnsError> {
    let ns_name = format!("rb-{}", instance_id.0);
    for (name, value) in sysctls {
        let setting = format!("{name}={value}");
        run_cmd(
            executor,
            "ip",
            &["netns", "exec", &ns_name, "sysctl", "-w", &setting],
            instance_id,
            "write the app's network sysctl",
        )
        .await?;
    }
    Ok(())
}

/// Recover an existing rootful network only when the live container owns it.
/// The address comes from the kernel, not a guessed allocation or stale record.
pub async fn adopt_container_network(
    instance_id: &InstanceId,
    container_pid: u32,
) -> Result<Option<ContainerNetwork>, NetnsError> {
    use std::os::unix::fs::MetadataExt;
    let failure = |reason: String| NetnsError::SetupFailed {
        instance: instance_id.0.clone(),
        reason,
    };
    let path = namespace_path(instance_id);
    let expected = match tokio::fs::metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failure(format!("inspect adopted network: {error}"))),
    };
    let live = tokio::fs::metadata(format!("/proc/{container_pid}/ns/net"))
        .await
        .map_err(|error| failure(format!("inspect container network namespace: {error}")))?;
    if (expected.dev(), expected.ino()) != (live.dev(), live.ino()) {
        return Err(failure(
            "container no longer owns its recorded network namespace".into(),
        ));
    }
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::process::Command::new("ip")
            .args([
                "-j",
                "-n",
                &format!("rb-{}", instance_id.0),
                "address",
                "show",
                "dev",
                "eth0",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| failure("adopted network inspection exceeded 2s".into()))?
    .map_err(|error| failure(format!("inspect adopted network address: {error}")))?;
    if !output.status.success() {
        return Err(failure(
            "ip could not inspect the adopted network address".into(),
        ));
    }
    let interfaces: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| failure(format!("invalid adopted network address response: {error}")))?;
    let addresses: Vec<_> = interfaces
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|interface| interface.get("addr_info")?.as_array())
        .flatten()
        .filter(|address| address["family"] == "inet" && address["prefixlen"] == 32)
        .filter_map(|address| address["local"].as_str()?.parse::<Ipv4Addr>().ok())
        .collect();
    let [container_ip] = addresses.as_slice() else {
        return Err(failure(
            "adopted network must have exactly one IPv4 /32 address".into(),
        ));
    };
    let [first, second, third, fourth] = container_ip.octets();
    let host = u16::from(third & 1) * 256 + u16::from(fourth);
    if first != 10 || !(2..=510).contains(&host) {
        return Err(failure(
            "adopted network address is outside the container range".into(),
        ));
    }
    Ok(Some(ContainerNetwork {
        namespace_path: path,
        container_ip: *container_ip,
        gateway_ip: Ipv4Addr::new(10, second, third & !1, 1),
        host_veth: host_veth_name(instance_id),
        container_veth: "eth0".into(),
        rootless: false,
    }))
}

/// Publish a host port to a container port through the caller's
/// generation-bound command executor.
///
/// In root mode, adds an nftables DNAT map element. In rootless mode, spawns
/// a tokio TCP proxy task.
pub async fn add_port_mapping_with_commands(
    executor: &impl RuntimeCommandExecutor,
    network: &ContainerNetwork,
    host_port: u16,
    container_port: u16,
) -> Result<PortMapHandle, NetnsError> {
    let shutdown = CancellationToken::new();

    if network.rootless {
        // Rootless: a userspace TCP proxy. Bind the listener *here* (M2), before
        // returning Ok, so a taken host port surfaces as an error instead of a
        // "successfully started" container whose published port never listens.
        // The old code spawned the proxy and returned Ok immediately; the bind
        // happened later in the task and its failure was only eprintln'd.
        let container_ip = network.container_ip;
        let token = shutdown.clone();

        let listener = tokio::net::TcpListener::bind(("0.0.0.0", host_port))
            .await
            .map_err(|e| NetnsError::PortMappingFailed {
                instance: "tcp-proxy".to_string(),
                host_port,
                container_port,
                reason: e.to_string(),
            })?;

        tokio::spawn(async move {
            if let Err(e) = run_tcp_proxy(listener, container_ip, container_port, token).await {
                crate::diag!("tcp proxy error for port {host_port}: {e}");
            }
        });

        Ok(PortMapHandle {
            shutdown,
            nft_element: None,
            host_port,
            container_port,
        })
    } else {
        // Root: one element in the DNAT map, O(1) at any scale.
        let entry = portmap::PortMapEntry {
            host_port,
            container_ip: network.container_ip,
            container_port,
        };

        // A completed deletion may report an already absent element. An
        // unknown deletion must not run late and remove the new publication.
        let deletion = portmap::element_delete(host_port);
        let arguments: Vec<&str> = deletion.iter().map(String::as_str).collect();
        executor.output("nft", &arguments).await.map_err(|error| {
            NetnsError::PortMappingFailed {
                instance: "nft-map".into(),
                host_port,
                container_port,
                reason: format!("cannot confirm previous deletion retired: {error}"),
            }
        })?;
        // Network setup already made the table; making it current again in
        // the same transaction as the element costs no extra command and
        // covers a host firewall reload that flushed the ruleset since.
        let mut publication = nft_table_transaction();
        publication.push(";".into());
        publication.push(portmap::element_add(&entry).join(" "));
        run_nft(executor, &publication)
            .await
            .map_err(|reason| NetnsError::PortMappingFailed {
                instance: "nft-map".to_string(),
                host_port,
                container_port,
                reason,
            })?;

        Ok(PortMapHandle {
            shutdown,
            nft_element: Some(host_port),
            host_port,
            container_port,
        })
    }
}

/// Retire an owned address's forwarding after the executor has fenced prior mutators.
pub async fn retire_address_forwarding_with_commands(
    executor: &impl RuntimeCommandExecutor,
    address: Ipv4Addr,
) -> Result<(), String> {
    async fn remaining(
        executor: &impl RuntimeCommandExecutor,
        address: Ipv4Addr,
    ) -> Result<Vec<u16>, String> {
        let output = executor
            .query("nft", &["-j", "list", "ruleset"])
            .await
            .map_err(|error| format!("cannot inspect address forwarding: {error}"))?;
        if output.exit_code != Some(0) {
            return Err(format!(
                "cannot inspect address forwarding: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        portmap::ports_for_address(&output.stdout, address)
    }
    for port in remaining(executor, address).await? {
        run_nft(executor, &portmap::element_delete(port)).await?;
    }
    if !remaining(executor, address).await?.is_empty() {
        return Err("container address still has an owned forwarding entry".into());
    }
    Ok(())
}

/// Remove a network namespace, veth pair, and clean up.
pub async fn teardown_container_network(network: &ContainerNetwork) -> Result<(), NetnsError> {
    let batch_directory =
        private_temporary_directory().map_err(|error| NetnsError::TeardownFailed {
            instance: network.host_veth.clone(),
            reason: format!("cannot make a directory for ip batch files: {error}"),
        })?;
    teardown_container_network_with_commands(
        &DirectCommandExecutor,
        batch_directory.path(),
        network,
    )
    .await
}

/// Remove networking through a sealed executor and verify kernel resource absence.
pub async fn teardown_container_network_with_commands(
    executor: &impl RuntimeCommandExecutor,
    batch_directory: &Path,
    network: &ContainerNetwork,
) -> Result<(), NetnsError> {
    let ns_name = network
        .namespace_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    // Setup's mirror, in one command (#2621): the veth (its peer, address
    // and routes go with it) and then the namespace (with everything in it).
    // `-force` runs the second line when the first fails, and a completed
    // non-zero deletion can mean the resource was already absent, so only
    // the checks below decide. An execution error can still leave a delayed
    // deletion able to hit reuse.
    run_ip_batch_output(
        executor,
        batch_directory,
        &["-force"],
        &[
            vec!["link", "del", network.host_veth.as_str()],
            vec!["netns", "del", ns_name],
        ],
    )
    .await
    .map_err(|error| NetnsError::TeardownFailed {
        instance: ns_name.into(),
        reason: format!("cannot confirm deletion command retirement: {error}"),
    })?;
    let path = &network.namespace_path;
    match tokio::fs::try_exists(path).await {
        Ok(false) => {}
        result => {
            return Err(NetnsError::TeardownFailed {
                instance: ns_name.into(),
                reason: format!(
                    "cannot confirm resource removal at {}: {result:?}",
                    path.display()
                ),
            });
        }
    }
    confirm_link_absent(executor, &network.host_veth)
        .await
        .map_err(|reason| NetnsError::TeardownFailed {
            instance: ns_name.into(),
            reason,
        })
}

/// Confirm that no link named `name` exists in the caller's network
/// namespace, by asking `ip` ([`link_presence`]).
async fn confirm_link_absent(
    executor: &impl RuntimeCommandExecutor,
    name: &str,
) -> Result<(), String> {
    match link_presence(executor, name).await {
        LinkPresence::Absent => Ok(()),
        LinkPresence::Present => Err(format!("{name} is still present after its deletion")),
        LinkPresence::Unknown(reason) => {
            Err(format!("cannot confirm that {name} is gone: {reason}"))
        }
    }
}

/// What `ip` says about a link in the caller's network namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkPresence {
    /// `ip link show` showed it.
    Present,
    /// `ip link show` said it does not exist.
    Absent,
    /// Any other answer, or none, which proves nothing either way. Carries
    /// why, for the caller's error.
    Unknown(String),
}

/// Ask `ip link show dev <name>`, a read, through `executor`'s
/// [`query`](RuntimeCommandExecutor::query), whether link `name` exists.
///
/// Not `/sys/class/net`: sysfs lists the links of the namespace that
/// mounted it, not the caller's, so under `unshare --net` (as the OCI
/// interruption gate runs Bun) a link that survived looked gone, and one
/// the caller's namespace made looked missing. `ip` answers for the
/// caller's namespace. Only its "does not exist" proves the link absent;
/// any other failure is [`LinkPresence::Unknown`], and the caller must
/// treat that as neither.
pub(crate) async fn link_presence(
    executor: &impl RuntimeCommandExecutor,
    name: &str,
) -> LinkPresence {
    let output = match executor.query("ip", &["link", "show", "dev", name]).await {
        Ok(output) => output,
        Err(error) => return LinkPresence::Unknown(format!("ip link show failed: {error}")),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.exit_code {
        Some(0) => LinkPresence::Present,
        Some(_) if stderr.contains("does not exist") => LinkPresence::Absent,
        _ => LinkPresence::Unknown(format!(
            "ip link show exited {:?}: {}",
            output.exit_code,
            stderr.trim()
        )),
    }
}

// ---------------------------------------------------------------------------
// Host firewall
// ---------------------------------------------------------------------------

/// The iptables FORWARD rules that let container traffic through a host
/// whose FORWARD policy is DROP. Every host veth is named `veth-…`, and
/// `veth-+` is iptables' prefix match for them.
///
/// Anything a container sends is accepted: to another container on this
/// node, or out through the masquerade. Traffic towards a container is
/// accepted only as a reply, or when a published port's DNAT sent it there,
/// so the rest of the network can't route into container addresses. Who may
/// reach a published port at all is the perimeter's call, made in its
/// forward chain after the DNAT (`firewall::rules`).
const FORWARD_ACCEPT_RULES: [&[&str]; 2] = [
    &["-i", "veth-+", "-j", "ACCEPT"],
    &[
        "-o",
        "veth-+",
        "-m",
        "conntrack",
        "--ctstate",
        "RELATED,ESTABLISHED,DNAT",
        "-j",
        "ACCEPT",
    ],
];

/// Make sure the host's iptables FORWARD chain accepts container traffic.
///
/// Docker and ufw both set the FORWARD policy to DROP. Our nftables tables
/// can't overrule that: an accept in one table only passes the packet on to
/// the next table at the same hook, while a drop anywhere is final. So the
/// accept has to sit in the chain that drops, ahead of its policy. Hosts
/// without iptables have no such chain, and nothing to do.
///
/// The rules are node-wide, idempotent and harmless with no containers
/// running, so they're checked on every setup (a firewall reload may have
/// removed them) and never retired. That's also why they run outside the
/// instance's own command journal.
async fn allow_container_forwarding() -> Result<(), String> {
    for rule in FORWARD_ACCEPT_RULES {
        let mut check = vec!["-w", "-C", "FORWARD"];
        check.extend_from_slice(rule);
        let present = match DirectCommandExecutor.output("iptables", &check).await {
            Ok(output) => output.exit_code == Some(0),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("check iptables FORWARD rules: {error}")),
        };
        if present {
            continue;
        }
        let mut insert = vec!["-w", "-I", "FORWARD", "1"];
        insert.extend_from_slice(rule);
        run_cmd_raw_with(
            &DirectCommandExecutor,
            "iptables",
            &insert,
            "accept container traffic in the iptables FORWARD chain",
        )
        .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// nftables helpers
// ---------------------------------------------------------------------------

/// The nft argv that makes the `reliaburger` table current: the table, its
/// two NAT chains, the port map, the masquerade and the map rule, as one
/// transaction.
///
/// Each chain is flushed and rewritten, so the transaction is idempotent
/// without reading the chains first, and a chain holding an older version
/// of a rule (the kernel keeps it across a Bun upgrade) or a duplicate
/// ends with exactly one current rule. Both chains hold nothing else, and
/// the published ports live in the map's elements, which a flush leaves
/// alone. nft joins its argv with spaces and reads `;` as the end of a
/// command, so each command can be one argv element.
fn nft_table_transaction() -> Vec<String> {
    let commands = [
        "add table ip reliaburger".to_string(),
        "add chain ip reliaburger prerouting { type nat hook prerouting priority -100 ; }".into(),
        "add chain ip reliaburger postrouting { type nat hook postrouting priority 100 ; }".into(),
        // Masquerade outgoing traffic from container subnets.
        "flush chain ip reliaburger postrouting".into(),
        "add rule ip reliaburger postrouting ip saddr 10.0.0.0/8 masquerade".into(),
        portmap::portmap_definition().join(" "),
        portmap::replace_map_rule().join(" "),
    ];
    one_transaction(commands)
}

/// Join nft commands into one argv, so nft applies them as one transaction.
fn one_transaction(commands: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut argv = Vec::new();
    for command in commands {
        if !argv.is_empty() {
            argv.push(";".to_string());
        }
        argv.push(command);
    }
    argv
}

/// Ensure the reliaburger nftables table, its chains, the port map and its
/// two rules exist, in one nft transaction (#2621).
///
/// nft applies all the commands of one invocation or none of them, so a
/// crash or a failure leaves the table as it was before, never half made.
/// It changes no state any instance owns: the table is node-wide and never
/// removed, so there's nothing for a teardown to undo.
async fn ensure_nft_table(executor: &impl RuntimeCommandExecutor) -> Result<(), String> {
    run_nft(executor, &nft_table_transaction()).await
}

/// List a chain with rule handles (`nft -a list chain`).
#[cfg(test)]
async fn list_chain(executor: &impl RuntimeCommandExecutor, chain: &str) -> Result<String, String> {
    let output = executor
        .query("nft", &["-a", "list", "chain", "ip", "reliaburger", chain])
        .await
        .map_err(|e| format!("failed to list chain {chain}: {e}"))?;

    if output.exit_code != Some(0) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("nft list chain {chain} failed: {stderr}"));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

// ---------------------------------------------------------------------------
// TCP proxy (rootless mode)
// ---------------------------------------------------------------------------

/// Run a TCP proxy that forwards connections from `host_port` to
/// `container_ip:container_port`. Runs until the cancellation token
/// is triggered.
async fn run_tcp_proxy(
    listener: tokio::net::TcpListener,
    container_ip: Ipv4Addr,
    container_port: u16,
    shutdown: CancellationToken,
) -> Result<(), std::io::Error> {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            accept = listener.accept() => {
                // A transient accept error (e.g. EMFILE) must not tear the
                // whole proxy down and silently stop publishing the port (M2).
                let (client, _addr) = match accept {
                    Ok(pair) => pair,
                    Err(e) => {
                        crate::diag!("tcp proxy accept error: {e}");
                        continue;
                    }
                };
                let target_addr = std::net::SocketAddr::new(
                    std::net::IpAddr::V4(container_ip),
                    container_port,
                );
                let token = shutdown.clone();

                tokio::spawn(async move {
                    let upstream = match tokio::net::TcpStream::connect(target_addr).await {
                        Ok(s) => s,
                        Err(_) => return,
                    };

                    let (mut client_read, mut client_write) = tokio::io::split(client);
                    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);

                    tokio::select! {
                        _ = token.cancelled() => {},
                        _ = async {
                            let c2u = tokio::io::copy(&mut client_read, &mut upstream_write);
                            let u2c = tokio::io::copy(&mut upstream_read, &mut client_write);
                            let _ = tokio::try_join!(c2u, u2c);
                        } => {},
                    }
                });
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Command helpers
// ---------------------------------------------------------------------------

/// Run a command, returning a `NetnsError` on failure.
async fn run_cmd(
    executor: &impl RuntimeCommandExecutor,
    program: &str,
    args: &[&str],
    instance_id: &InstanceId,
    description: &str,
) -> Result<(), NetnsError> {
    run_cmd_raw_with(executor, program, args, description)
        .await
        .map_err(|reason| NetnsError::SetupFailed {
            instance: instance_id.0.clone(),
            reason,
        })
}

/// Run a command, returning a descriptive error string on failure.
async fn run_cmd_raw_with(
    executor: &impl RuntimeCommandExecutor,
    program: &str,
    args: &[&str],
    description: &str,
) -> Result<(), String> {
    let output = executor
        .output(program, args)
        .await
        .map_err(|error| format!("{description}: failed to execute {program}: {error}"))?;
    if output.exit_code != Some(0) {
        return Err(format!(
            "{description}: {program} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

async fn run_nft(executor: &impl RuntimeCommandExecutor, args: &[String]) -> Result<(), String> {
    let arguments: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cmd_raw_with(executor, "nft", &arguments, "nft operation").await
}

/// Run `ip [options] -batch FILE` with `lines` as the file, through one
/// command of `executor`, and fail unless every line succeeded.
///
/// A batch runs its lines in order and stops at the first that fails, so a
/// failure or a crash leaves a prefix of the lines applied.
async fn run_ip_batch(
    executor: &impl RuntimeCommandExecutor,
    batch_directory: &Path,
    options: &[&str],
    lines: &[Vec<&str>],
    description: &str,
) -> Result<(), String> {
    let output = run_ip_batch_output(executor, batch_directory, options, lines)
        .await
        .map_err(|error| format!("{description}: failed to execute ip: {error}"))?;
    if output.exit_code != Some(0) {
        return Err(format!(
            "{description}: ip failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(())
}

/// Run `ip [options] -batch FILE` and return what it did, whatever its exit.
///
/// The file is private to this call: a fresh temporary file in
/// `batch_directory`, made with `O_EXCL` and mode 0600, so no other user can
/// swap what root runs. The directory is the node's own, made 0700 here
/// when missing and refused when other users can open it. The file lives
/// until the command has retired and is never fsynced, so it costs no
/// durable write. A command never runs again after a crash (recovery
/// retires or cancels it), so the file needn't outlive this call either.
/// A killed Bun can't unlink it, so Bun clears the directory at startup
/// ([`remove_ip_batch_leftovers`]).
async fn run_ip_batch_output(
    executor: &impl RuntimeCommandExecutor,
    batch_directory: &Path,
    options: &[&str],
    lines: &[Vec<&str>],
) -> std::io::Result<super::command::CommandOutput> {
    let text = ip_batch_text(lines)?;
    let directory = batch_directory.to_path_buf();
    let file = tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::TempPath> {
        use std::io::Write;
        private_batch_directory(&directory)?;
        let mut file = tempfile::Builder::new()
            .prefix("rb-ip-batch-")
            .tempfile_in(&directory)?;
        file.write_all(text.as_bytes())?;
        Ok(file.into_temp_path())
    })
    .await
    .map_err(std::io::Error::other)??;
    let path = file
        .to_str()
        .ok_or_else(|| std::io::Error::other("the ip batch file's path is not UTF-8"))?
        .to_string();
    let mut arguments = options.to_vec();
    arguments.extend(["-batch", path.as_str()]);
    let output = executor.output("ip", &arguments).await;
    // Unlinking is a blocking call; a cancelled caller drops the file instead.
    tokio::task::spawn_blocking(move || file.close())
        .await
        .map_err(std::io::Error::other)??;
    output
}

/// A fresh temporary directory only its owner can open, for callers
/// without a node directory. `tempfile` makes one with the process's umask
/// otherwise, often 0775.
fn private_temporary_directory() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// Make `directory` if it's missing, readable by its owner only, and
/// refuse one that isn't a directory this process's user owns alone.
fn private_batch_directory(directory: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = std::fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != nix::unistd::geteuid().as_raw()
    {
        return Err(std::io::Error::other(format!(
            "{} is not private to this node's user; refusing to write an ip batch there",
            directory.display()
        )));
    }
    Ok(())
}

/// Delete `directory`, the node's `ip -batch` files, with whatever a killed
/// Bun left in it (#2621). A missing directory is fine.
///
/// Only for Bun's startup, before recovery and any network setup: a live
/// command's file must outlive its command.
pub fn remove_ip_batch_leftovers(directory: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// The text of an `ip -batch` file, one command per line.
///
/// `ip` splits a line at whitespace, reads quotes and backslashes, and
/// treats `#` as a comment, so a word holding any of them would change the
/// command. Instance names and addresses never do; one that did is refused
/// rather than run as something else.
fn ip_batch_text(lines: &[Vec<&str>]) -> std::io::Result<String> {
    let mut text = String::new();
    for line in lines {
        for (position, word) in line.iter().enumerate() {
            if word.is_empty()
                || word
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '#'))
            {
                return Err(std::io::Error::other(format!(
                    "{word:?} can't be a word of an ip batch line"
                )));
            }
            if position > 0 {
                text.push(' ');
            }
            text.push_str(word);
        }
        text.push('\n');
    }
    Ok(text)
}

#[cfg(test)]
async fn run_cmd_raw(program: &str, args: &[&str], description: &str) -> Result<(), String> {
    run_cmd_raw_with(&DirectCommandExecutor, program, args, description).await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn teardown_reports_a_namespace_that_remains_present() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp
            .path()
            .join(format!("rb-owned-test-{}", std::process::id()));
        std::fs::write(&path, b"still present").unwrap();
        let network = ContainerNetwork {
            namespace_path: path.clone(),
            container_ip: Ipv4Addr::LOCALHOST,
            gateway_ip: Ipv4Addr::LOCALHOST,
            host_veth: format!("rbtest{}", std::process::id()),
            container_veth: "eth0".into(),
            rootless: false,
        };
        assert!(teardown_container_network(&network).await.is_err());
        std::fs::remove_file(&path).unwrap();
        teardown_container_network(&network).await.unwrap();
    }

    #[tokio::test]
    async fn invalid_address_indices_refuse_before_any_network_setup() {
        let instance = InstanceId("invalid-subnet-test".into());
        for (node, index) in [(1, 509), (1, u16::MAX), (0, 0), (u16::MAX, 0)] {
            let error = setup_container_network(&instance, node, index, false)
                .await
                .err()
                .unwrap();
            assert!(
                error
                    .to_string()
                    .contains("outside the node container subnet")
            );
        }
    }

    // -- IP address calculation -----------------------------------------------

    #[test]
    fn container_ip_first_container_node_1() {
        // Node 1: subnet base = 10.0.2.0/23, gateway = .2.1, first container = .2.2
        let ip = container_ip(1, 0);
        assert_eq!(ip, Ipv4Addr::new(10, 0, 2, 2));
    }

    #[test]
    fn container_ip_tenth_container() {
        let ip = container_ip(1, 9);
        assert_eq!(ip, Ipv4Addr::new(10, 0, 2, 11));
    }

    #[test]
    fn container_ip_wraps_into_upper_block() {
        // Container index 253 → offset 255. That's .2.255 (still in lower /24 of the /23).
        // Container index 254 → offset 256 → wraps to .3.0
        let ip = container_ip(1, 254);
        assert_eq!(ip, Ipv4Addr::new(10, 0, 3, 0));
    }

    #[test]
    fn container_ip_max_per_node() {
        // Container index 508 (the 509th container, our MAX_CONTAINERS_PER_NODE)
        // offset = 510 = 0x1FE → .3.254
        let ip = container_ip(1, 508);
        assert_eq!(ip, Ipv4Addr::new(10, 0, 3, 254));
    }

    #[test]
    fn gateway_ip_node_0() {
        // Node 0: subnet base = 10.0.0.0/23, gateway = .0.1
        assert_eq!(gateway_ip(0), Ipv4Addr::new(10, 0, 0, 1));
    }

    #[test]
    fn gateway_ip_node_1() {
        // Node 1: subnet base = 10.0.2.0/23, gateway = .2.1
        assert_eq!(gateway_ip(1), Ipv4Addr::new(10, 0, 2, 1));
    }

    #[test]
    fn gateway_ip_node_128() {
        // Node 128: offset = 256 → 10.1.0.0/23, gateway = 10.1.0.1
        assert_eq!(gateway_ip(128), Ipv4Addr::new(10, 1, 0, 1));
    }

    #[test]
    fn gateway_ip_node_5000() {
        // Node 5000: offset = 10000 → 10.39.16.0/23, gateway = 10.39.16.1
        assert_eq!(gateway_ip(5000), Ipv4Addr::new(10, 39, 16, 1));
    }

    #[test]
    fn subnet_cidr_format() {
        assert_eq!(subnet_cidr(0), "10.0.0.0/23");
        assert_eq!(subnet_cidr(1), "10.0.2.0/23");
        assert_eq!(subnet_cidr(128), "10.1.0.0/23");
    }

    #[test]
    fn ten_thousand_nodes_fit() {
        // Verify that node 10,000 produces a valid 10.x.x.x address
        let gw = gateway_ip(10_000);
        assert_eq!(gw.octets()[0], 10);
        // 10,000 * 2 = 20,000 → 10.78.32.1
        assert_eq!(gw, Ipv4Addr::new(10, 78, 32, 1));
    }

    #[test]
    fn five_hundred_containers_fit() {
        // Verify container index 499 (the 500th container) works
        let ip = container_ip(1, 499);
        // offset = 501 = 0x1F5 → third_octet = 2 + 1 = 3, fourth = 0xF5 = 245
        assert_eq!(ip, Ipv4Addr::new(10, 0, 3, 245));
    }

    // -- Node index from ID ---------------------------------------------------

    #[test]
    fn node_index_in_valid_range() {
        for id in &["node-1", "node-2", "worker-alpha", "srv-prod-03"] {
            let idx = node_index_from_id(id);
            assert!(
                (1..=MAX_NODE_INDEX).contains(&idx),
                "index {idx} out of range for {id}"
            );
        }
    }

    #[test]
    fn node_index_deterministic() {
        let a = node_index_from_id("node-1");
        let b = node_index_from_id("node-1");
        assert_eq!(a, b);
    }

    #[test]
    fn node_index_different_ids_likely_different() {
        let a = node_index_from_id("node-1");
        let b = node_index_from_id("node-2");
        assert_ne!(a, b);
    }

    // -- Namespace path generation --------------------------------------------

    #[test]
    fn namespace_path_format() {
        let id = InstanceId("web-0".to_string());
        assert_eq!(
            namespace_path(&id),
            PathBuf::from("/var/run/netns/rb-web-0")
        );
    }

    // -- Host veth name -------------------------------------------------------

    #[test]
    fn host_veth_name_short_instance() {
        let id = InstanceId("web-0".to_string());
        assert_eq!(host_veth_name(&id), "veth-web-0-h");
    }

    #[test]
    fn host_veth_name_truncated_to_15_chars() {
        let id = InstanceId("very-long-instance-name-42".to_string());
        let name = host_veth_name(&id);
        assert!(name.len() <= 15, "veth name too long: {name}");
    }

    #[test]
    fn host_veth_name_distinguishes_long_replica_ids() {
        let first = InstanceId("default__very-long-application-0".to_string());
        let second = InstanceId("default__very-long-application-1".to_string());
        assert_ne!(host_veth_name(&first), host_veth_name(&second));
    }

    /// Answers every command with success, except that it refuses to enable
    /// IP forwarding and answers `ip link show` with `link_show` (by default
    /// "does not exist"). It records each durable command as `program argv…`
    /// (an `ip -batch` file's lines after its argv, joined by ` | `), each
    /// read apart, and each batch file's path with its mode and its
    /// directory's mode while its command ran.
    #[derive(Default)]
    struct RecordingCommands {
        calls: std::sync::Mutex<Vec<String>>,
        queries: std::sync::Mutex<Vec<String>>,
        batch_files: std::sync::Mutex<Vec<(PathBuf, u32, u32)>>,
        link_show: Option<(i32, &'static str)>,
    }

    impl RecordingCommands {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RuntimeCommandExecutor for RecordingCommands {
        async fn output(
            &self,
            program: &str,
            arguments: &[&str],
        ) -> std::io::Result<crate::grill::command::CommandOutput> {
            let call = match arguments.iter().position(|a| *a == "-batch") {
                Some(position) => {
                    // The file exists while its command runs, and goes after.
                    let path = PathBuf::from(arguments[position + 1]);
                    let lines = std::fs::read_to_string(&path).unwrap();
                    let mode = |path: &std::path::Path| {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
                    };
                    let modes = (mode(&path), mode(path.parent().unwrap()));
                    self.batch_files
                        .lock()
                        .unwrap()
                        .push((path, modes.0, modes.1));
                    let argv: Vec<&str> = std::iter::once(program)
                        .chain(arguments[..position].iter().copied())
                        .collect();
                    format!(
                        "{} -batch FILE: {}",
                        argv.join(" "),
                        lines.lines().collect::<Vec<_>>().join(" | ")
                    )
                }
                None => format!("{program} {}", arguments.join(" ")),
            };
            // A short, non-async critical section: the lock is never held
            // across an await.
            self.calls.lock().unwrap().push(call);
            let refused = program == "sysctl" && arguments.contains(&"net.ipv4.ip_forward=1");
            Ok(crate::grill::command::CommandOutput {
                exit_code: Some(if refused { 1 } else { 0 }),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }

        async fn query(
            &self,
            program: &str,
            arguments: &[&str],
        ) -> std::io::Result<crate::grill::command::CommandOutput> {
            self.queries
                .lock()
                .unwrap()
                .push(format!("{program} {}", arguments.join(" ")));
            if program == "ip" && arguments.starts_with(&["link", "show"]) {
                let (code, stderr) = self
                    .link_show
                    .unwrap_or((1, "Device \"veth\" does not exist.\n"));
                return Ok(crate::grill::command::CommandOutput {
                    exit_code: Some(code),
                    stdout: Vec::new(),
                    stderr: stderr.as_bytes().to_vec(),
                });
            }
            self.output(program, arguments).await
        }
    }

    /// The nft transaction [`nft_table_transaction`] sends, as the
    /// recording executor shows it.
    fn table_transaction() -> String {
        [
            "nft add table ip reliaburger",
            "add chain ip reliaburger prerouting { type nat hook prerouting priority -100 ; }",
            "add chain ip reliaburger postrouting { type nat hook postrouting priority 100 ; }",
            "flush chain ip reliaburger postrouting",
            "add rule ip reliaburger postrouting ip saddr 10.0.0.0/8 masquerade",
            "add map ip reliaburger portmap { type inet_service : ipv4_addr . inet_service ; }",
            "flush chain ip reliaburger prerouting",
            "add rule ip reliaburger prerouting fib daddr type local dnat ip addr . port to tcp dport map @portmap",
        ]
        .join(" ; ")
    }

    /// #2621: each durable command costs an owner's exec and a dozen
    /// fsyncs. Setup used to run 19 of them (14 `ip`, 4 `nft`, one
    /// `sysctl`) and two `nft list` reads; it now runs five and no read.
    /// A portless container still gets the masquerade (#2219), or its
    /// traffic leaves with a 10.x source that the target node drops.
    #[tokio::test]
    async fn network_setup_runs_five_durable_commands_and_no_reads() {
        let commands = RecordingCommands::default();
        let tmp = tempfile::tempdir().unwrap();
        let instance = InstanceId("default__worker-0".into());
        // Refusing IP forwarding stops setup before the iptables FORWARD
        // step, which runs outside the executor against the real host.
        let error = setup_container_network_with_commands(
            &commands,
            &tmp.path().join(".ip-batch"),
            &instance,
            1,
            0,
            false,
        )
        .await
        .err()
        .unwrap();
        assert!(
            error.to_string().contains("enable IP forwarding"),
            "{error}"
        );
        let veth = host_veth_name(&instance);
        assert_eq!(
            commands.calls(),
            vec![
                format!(
                    "ip -batch FILE: netns add rb-default__worker-0 \
                     | link add {veth} type veth peer name eth0 netns rb-default__worker-0 \
                     | address add 10.0.2.1/32 dev {veth} | link set {veth} up \
                     | route add 10.0.2.2/32 dev {veth} src 10.0.2.1"
                ),
                "ip -n rb-default__worker-0 -batch FILE: address add 10.0.2.2/32 dev eth0 \
                 | link set eth0 up | link set lo up | route add 10.0.2.1/32 dev eth0 \
                 | route add default via 10.0.2.1"
                    .into(),
                "ip netns exec rb-default__worker-0 sysctl -w \
                 net.ipv4.ip_unprivileged_port_start=0 net.ipv4.ping_group_range=0 2147483647"
                    .into(),
                table_transaction(),
                "sysctl -w net.ipv4.ip_forward=1".into(),
            ]
        );
        assert!(commands.queries.lock().unwrap().is_empty());
    }

    /// A network that teardown can be asked to delete, with its namespace
    /// file under `directory` and a veth name no real link has.
    fn torn_down_network(directory: &std::path::Path) -> ContainerNetwork {
        ContainerNetwork {
            namespace_path: directory.join("rb-default__worker-0"),
            container_ip: Ipv4Addr::new(10, 0, 2, 2),
            gateway_ip: Ipv4Addr::new(10, 0, 2, 1),
            host_veth: format!("rbtest{}", std::process::id()),
            container_veth: "eth0".into(),
            rootless: false,
        }
    }

    /// Teardown mirrors setup: one `ip -force -batch` deletes the veth and
    /// the namespace, and `-force` still deletes the namespace when the
    /// veth was already gone. It then asks `ip`, which answers for the
    /// caller's network namespace, whether the veth is gone: a read, so no
    /// durable command.
    #[tokio::test]
    async fn network_teardown_runs_one_durable_command() {
        let commands = RecordingCommands::default();
        let tmp = tempfile::tempdir().unwrap();
        let network = torn_down_network(tmp.path());
        teardown_container_network_with_commands(
            &commands,
            &tmp.path().join(".ip-batch"),
            &network,
        )
        .await
        .unwrap();
        assert_eq!(
            commands.calls(),
            vec![format!(
                "ip -force -batch FILE: link del {} | netns del rb-default__worker-0",
                network.host_veth
            )]
        );
        assert_eq!(
            *commands.queries.lock().unwrap(),
            vec![format!("ip link show dev {}", network.host_veth)]
        );
    }

    /// `/sys/class/net` lists the links of the network namespace that
    /// mounted sysfs. Under `unshare --net`, as the OCI interruption gate
    /// runs Bun, that isn't the namespace `ip` deleted the veth from, so a
    /// veth that survived looked gone. Only `ip` saying the device doesn't
    /// exist proves it gone; a link it shows, or an answer it can't give,
    /// fails the teardown.
    #[tokio::test]
    async fn teardown_fails_unless_ip_says_the_veth_does_not_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let network = torn_down_network(tmp.path());
        for (answer, expected) in [
            ((0, ""), "still present"),
            (
                (255, "Cannot open netlink socket: Permission denied\n"),
                "cannot confirm",
            ),
        ] {
            let commands = RecordingCommands {
                link_show: Some(answer),
                ..Default::default()
            };
            let error = teardown_container_network_with_commands(
                &commands,
                &tmp.path().join(".ip-batch"),
                &network,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains(&network.host_veth), "{error}");
            assert!(error.contains(expected), "{error}");
        }
    }

    /// [`link_presence`] has three answers, not two: `ip` showing the link,
    /// `ip` saying it doesn't exist, and everything else, which proves
    /// nothing either way. A caller can then refuse on the third rather
    /// than read it as "gone".
    #[tokio::test]
    async fn link_presence_counts_only_does_not_exist_as_absent() {
        for (answer, expected) in [
            ((0, ""), LinkPresence::Present),
            (
                (1, "Device \"veth\" does not exist.\n"),
                LinkPresence::Absent,
            ),
        ] {
            let commands = RecordingCommands {
                link_show: Some(answer),
                ..Default::default()
            };
            assert_eq!(link_presence(&commands, "veth").await, expected);
        }
        let commands = RecordingCommands {
            link_show: Some((255, "Cannot open netlink socket: Permission denied\n")),
            ..Default::default()
        };
        let LinkPresence::Unknown(reason) = link_presence(&commands, "veth").await else {
            panic!("a refused netlink socket proved something");
        };
        assert!(reason.contains("Permission denied"), "{reason}");
        assert_eq!(
            *commands.queries.lock().unwrap(),
            vec!["ip link show dev veth".to_string()]
        );
    }

    /// An `ip -batch` file lives in the node's own directory, which only its
    /// owner can open (#2621): Bun clears that directory at startup, so a
    /// file whose writer was killed mid-command doesn't stay forever, as it
    /// did in the shared temporary directory. The file itself is still made
    /// with `O_EXCL` and mode 0600, and goes once its command has retired.
    #[tokio::test]
    async fn an_ip_batch_file_is_private_to_the_node_and_goes_after_its_command() {
        let commands = RecordingCommands::default();
        let tmp = tempfile::tempdir().unwrap();
        let directory = tmp.path().join(".ip-batch");
        teardown_container_network_with_commands(
            &commands,
            &directory,
            &torn_down_network(tmp.path()),
        )
        .await
        .unwrap();
        let files = commands.batch_files.lock().unwrap().clone();
        assert_eq!(files.len(), 1);
        let (path, file_mode, directory_mode) = &files[0];
        assert_eq!(path.parent(), Some(directory.as_path()));
        assert_eq!((*file_mode, *directory_mode), (0o600, 0o700));
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
    }

    /// A batch directory that other users can open isn't private, and a
    /// batch file in it could be swapped before root runs it.
    #[tokio::test]
    async fn an_ip_batch_refuses_a_directory_other_users_can_open() {
        use std::os::unix::fs::PermissionsExt;
        let commands = RecordingCommands::default();
        let tmp = tempfile::tempdir().unwrap();
        let directory = tmp.path().join(".ip-batch");
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = teardown_container_network_with_commands(
            &commands,
            &directory,
            &torn_down_network(tmp.path()),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("not private"), "{error}");
        assert!(commands.calls().is_empty());
    }

    /// What Bun clears at startup: every batch file a killed Bun left, and
    /// nothing at all when no directory was ever made.
    #[test]
    fn the_startup_sweep_removes_the_batch_files_a_crash_left() {
        let tmp = tempfile::tempdir().unwrap();
        let directory = tmp.path().join(".ip-batch");
        remove_ip_batch_leftovers(&directory).unwrap();
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("rb-ip-batch-left"), "netns add rb-a\n").unwrap();
        remove_ip_batch_leftovers(&directory).unwrap();
        assert!(!directory.exists());
    }

    /// One nft invocation is one transaction: the chains are never seen
    /// empty between a flush and its rule, a failure leaves them as they
    /// were, and nothing has to read them first. Whatever a chain held,
    /// an older map rule (#1890) or a duplicate masquerade, it ends with
    /// exactly the current one.
    #[tokio::test]
    async fn the_nft_table_is_made_current_in_one_transaction_without_reads() {
        let commands = RecordingCommands::default();
        ensure_nft_table(&commands).await.unwrap();
        assert_eq!(commands.calls(), vec![table_transaction()]);
        assert!(commands.queries.lock().unwrap().is_empty());
    }

    /// Publishing a port is the earlier deletion, which must retire first,
    /// and then the table and the element in one transaction.
    #[tokio::test]
    async fn a_port_publication_runs_two_durable_commands() {
        let commands = RecordingCommands::default();
        let network =
            planned_container_network(&InstanceId("default__web-0".into()), 1, 0).unwrap();
        add_port_mapping_with_commands(&commands, &network, 18080, 80)
            .await
            .unwrap();
        assert_eq!(
            commands.calls(),
            vec![
                "nft delete element ip reliaburger portmap { 18080 }".to_string(),
                format!(
                    "{} ; add element ip reliaburger portmap {{ 18080 : 10.0.2.2 . 80 }}",
                    table_transaction()
                ),
            ]
        );
    }

    /// `ip -batch` splits a line at whitespace and reads quotes, backslashes
    /// and `#` itself, so a word holding one would run another command.
    #[test]
    fn an_ip_batch_refuses_a_word_it_would_split_or_quote() {
        assert_eq!(
            ip_batch_text(&[
                vec!["link", "set", "lo", "up"],
                vec!["netns", "add", "rb-a"]
            ])
            .unwrap(),
            "link set lo up\nnetns add rb-a\n"
        );
        for word in ["", "a b", "a\nb", "a#b", "a\"b", "a'b", "a\\b"] {
            assert!(
                ip_batch_text(&[vec!["netns", "add", word]]).is_err(),
                "{word:?} was accepted"
            );
        }
    }

    // Argv generation for map elements is unit-tested in
    // `grill::portmap` (cross-platform); only the live nftables
    // behaviour is tested here, behind the netns gate.

    // -- Integration tests (Linux only, root required) ------------------------

    fn netns_tests_enabled() -> bool {
        std::env::var("RELIABURGER_NETNS_TESTS").is_ok()
    }

    #[tokio::test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    async fn setup_and_teardown_container_network() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );

        let id = InstanceId("netns-test-0".to_string());
        // Clean up any leftovers from a previous failed run
        let _ = run_cmd_raw(
            "ip",
            &["link", "del", &host_veth_name(&id)],
            "pre-cleanup veth",
        )
        .await;
        let _ = run_cmd_raw(
            "ip",
            &["netns", "del", "rb-netns-test-0"],
            "pre-cleanup netns",
        )
        .await;

        // Use node_index 99: subnet base = 10.0.198.0/23
        let network = setup_container_network(&id, 99, 0, false)
            .await
            .expect("failed to set up container network");

        let expected_gw = gateway_ip(99);
        let expected_ip = container_ip(99, 0);
        assert_eq!(network.container_ip, expected_ip);
        assert_eq!(network.gateway_ip, expected_gw);
        assert!(network.namespace_path.exists());

        // Verify the container can ping the gateway
        let gw_str = expected_gw.to_string();
        let ping = tokio::process::Command::new("ip")
            .args([
                "netns",
                "exec",
                "rb-netns-test-0",
                "ping",
                "-c",
                "1",
                "-W",
                "2",
                &gw_str,
            ])
            .output()
            .await
            .expect("ping command failed");
        assert!(ping.status.success(), "container cannot ping gateway");

        // Clean up
        teardown_container_network(&network)
            .await
            .expect("failed to tear down");
    }

    /// Docker and ufw set the iptables FORWARD policy to DROP. Container to
    /// container traffic crosses that hook, so the node must accept its own
    /// veths' traffic there, or every call between apps times out.
    #[tokio::test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    async fn container_network_accepts_its_forwarded_traffic_in_iptables() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );

        let id = InstanceId("netns-forward-0".to_string());
        let _ = run_cmd_raw(
            "ip",
            &["link", "del", &host_veth_name(&id)],
            "pre-cleanup veth",
        )
        .await;
        let _ = run_cmd_raw(
            "ip",
            &["netns", "del", "rb-netns-forward-0"],
            "pre-cleanup netns",
        )
        .await;

        let network = setup_container_network(&id, 97, 0, false)
            .await
            .expect("failed to set up container network");

        for rule in FORWARD_ACCEPT_RULES {
            let mut check = vec!["-w", "-C", "FORWARD"];
            check.extend_from_slice(rule);
            let present = tokio::process::Command::new("iptables")
                .args(&check)
                .output()
                .await
                .expect("iptables runs");
            assert!(
                present.status.success(),
                "missing FORWARD rule {rule:?}: {}",
                String::from_utf8_lossy(&present.stderr)
            );
        }

        teardown_container_network(&network)
            .await
            .expect("failed to tear down");
    }

    #[tokio::test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    async fn port_mapping_nftables() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );

        let id = InstanceId("netns-portmap-0".to_string());
        // Clean up any leftovers from a previous failed run
        let _ = run_cmd_raw(
            "ip",
            &["link", "del", &host_veth_name(&id)],
            "pre-cleanup veth",
        )
        .await;
        let _ = run_cmd_raw(
            "ip",
            &["netns", "del", "rb-netns-portmap-0"],
            "pre-cleanup netns",
        )
        .await;

        let network = setup_container_network(&id, 98, 0, false)
            .await
            .expect("failed to set up container network");

        let handle = add_port_mapping_with_commands(&DirectCommandExecutor, &network, 18080, 80)
            .await
            .expect("failed to add port mapping");

        assert_eq!(handle.host_port, 18080);
        assert_eq!(handle.container_port, 80);

        // The mapping is a map element, not a per-port rule.
        let listing = list_map_elements().await;
        assert!(
            listing.contains("18080"),
            "map should contain the element: {listing}"
        );

        // Clean up
        handle
            .shutdown()
            .await
            .expect("failed to remove port mapping");

        let listing = list_map_elements().await;
        assert!(
            !listing.contains("18080"),
            "shutdown should delete the element: {listing}"
        );
        // Simulate cancellation before the mapping handle reaches its owner.
        drop(
            add_port_mapping_with_commands(&DirectCommandExecutor, &network, 18081, 80)
                .await
                .unwrap(),
        );
        let other = portmap::PortMapEntry {
            host_port: 18082,
            container_ip: container_ip(98, 1),
            container_port: 80,
        };
        NftCommandExecutor
            .run(&portmap::element_add(&other))
            .await
            .unwrap();
        retire_address_forwarding_with_commands(&DirectCommandExecutor, network.container_ip)
            .await
            .unwrap();
        let listing = list_map_elements().await;
        assert!(
            !listing.contains("18081"),
            "orphaned forwarding survived retirement"
        );
        assert!(
            listing.contains("18082"),
            "retirement removed another owner's forwarding"
        );
        NftCommandExecutor
            .run(&portmap::element_delete(18082))
            .await
            .unwrap();

        teardown_container_network(&network)
            .await
            .expect("failed to tear down");
    }

    async fn list_map_elements() -> String {
        let output = tokio::process::Command::new("nft")
            .args(["list", "map", "ip", "reliaburger", "portmap"])
            .output()
            .await
            .expect("nft list map failed to run");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[tokio::test]
    #[ignore = "requires Linux root and RELIABURGER_NETNS_TESTS=1; run with make test-linux"]
    async fn portmap_map_handles_1000_ports() {
        assert!(
            netns_tests_enabled(),
            "set RELIABURGER_NETNS_TESTS=1 after provisioning Linux network tools and root access"
        );

        ensure_nft_table(&DirectCommandExecutor)
            .await
            .expect("failed to ensure table");
        // The kernel's own listing of the rule we wrote must read as
        // current, or every setup would flush and rewrite the chain.
        let listing = list_chain(&DirectCommandExecutor, "prerouting")
            .await
            .unwrap();
        assert!(portmap::prerouting_is_current(&listing), "{listing}");
        let executor = NftCommandExecutor;
        let container_ip = Ipv4Addr::new(10, 0, 2, 2);

        for host_port in 40000..41000u16 {
            let entry = portmap::PortMapEntry {
                host_port,
                container_ip,
                container_port: 8080,
            };
            // Best-effort pre-clean in case a previous run died midway.
            let _ = executor.run(&portmap::element_delete(host_port)).await;
            executor
                .run(&portmap::element_add(&entry))
                .await
                .expect("failed to add element");
        }

        let listing = list_map_elements().await;
        let count = listing.matches(": 10.0.2.2 . 8080").count();
        assert!(count >= 1000, "expected 1000 elements, found {count}");

        for host_port in 40000..41000u16 {
            executor
                .run(&portmap::element_delete(host_port))
                .await
                .expect("failed to delete element");
        }

        let listing = list_map_elements().await;
        assert!(
            !listing.contains("40500"),
            "elements should be gone after deletion: {listing}"
        );
    }
}
