/// Perimeter firewall rules via nftables.
///
/// Protects Reliaburger's ports from external access: the cluster ports,
/// the management port and the whole container host-port range (`[network]
/// port_range`). The range is closed to non-members as a block, including
/// any port in it that Bun never allocated, so another service listening
/// there stops answering outsiders once Bun starts (#2479). Bun warns about
/// such a listener at start-up; the remedy is to move the range or the
/// service. Everything outside these ports (SSH, operator services) is
/// untouched.
///
/// The chain policy is `accept`. We add explicit `drop` rules for
/// our ports from non-cluster, non-operator sources. This way we never
/// lock operators out of their own machines.
///
/// Rules are rendered for both the `ip` and `ip6` families (NET8): an
/// IPv4-only perimeter left every drop rule void over IPv6. All
/// operator-supplied CIDRs are parsed and re-serialised before
/// they reach the ruleset — raw config strings are never interpolated
/// into `nft -f` input.
use std::collections::BTreeSet;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

/// Configuration for the perimeter firewall.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerimeterConfig {
    /// Whether the firewall is enabled. Defaults to `true` on Linux
    /// with root, `false` in rootless mode (nftables needs CAP_NET_ADMIN).
    pub enabled: bool,
    /// Container host port range. In production this is set from the node's
    /// configured `[network] port_range` (the same range the port allocator
    /// draws from), so the ports dropped for outsiders exactly match the host
    /// ports Bun hands out. The default mirrors that config default. External
    /// access to these ports is blocked on the input hook. Ports published to
    /// containers are held to the same policy on the forward hook, after the
    /// port map's rewrite. Traffic reaches containers via Wrapper on the
    /// ingress ports instead.
    pub host_port_range: (u16, u16),
    /// Cluster communication ports (gossip, Raft, reporting).
    /// Only accessible from cluster node IPs.
    pub cluster_ports: Vec<u16>,
    /// Operator CIDRs (`[security] operator_cidrs`) allowed to reach the
    /// management port — and only that port. IPv4 and IPv6 accepted; a bare
    /// address means a single host.
    pub operator_cidrs: Vec<String>,
    /// Management port (Bun API, default: 9117).
    /// Accessible from cluster nodes and operator CIDRs.
    pub management_port: u16,
    /// Explicit peers permitted to reach authenticated enrolment and cluster ports
    /// before gossip discovers them. Does not open container host ports.
    #[serde(default)]
    pub bootstrap_peers: Vec<String>,
    /// Ports Bun itself serves on (`NodeConfig::service_ports` and the API
    /// port). One inside `host_port_range` keeps the policy it would have
    /// outside it: ingress, the registry and DNS answer everyone, while the
    /// API and cluster ports keep their own operator and member rules.
    #[serde(default)]
    pub service_ports: Vec<u16>,
    /// The ingress ports, the only ports a failover address answers on.
    #[serde(default)]
    pub ingress_ports: Vec<u16>,
    /// The cluster's failover addresses (#2109). Whatever node holds one,
    /// the address answers on the ingress ports and nothing else: the
    /// address put in DNS is the front door, not the API or DNS.
    #[serde(default)]
    pub failover_addresses: Vec<IpAddr>,
}

impl Default for PerimeterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            host_port_range: (10000, 32767),
            cluster_ports: vec![9443, 9444, 9445],
            operator_cidrs: Vec::new(),
            management_port: 9117,
            bootstrap_peers: Vec::new(),
            service_ports: Vec::new(),
            ingress_ports: Vec::new(),
            failover_addresses: Vec::new(),
        }
    }
}

impl PerimeterConfig {
    /// Config for rootless mode: firewall disabled since nftables
    /// requires CAP_NET_ADMIN which non-root users don't have.
    pub fn for_rootless() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }
}

/// Errors from firewall operations.
#[derive(Debug, thiserror::Error)]
pub enum FirewallError {
    #[error("failed to apply firewall rules: {reason}")]
    ApplyFailed { reason: String },

    #[error("invalid CIDR {value:?}: {reason}")]
    InvalidCidr { value: String, reason: String },
}

/// The set of cluster node IPs (maintained from gossip membership).
pub type ClusterNodes = BTreeSet<IpAddr>;

/// What a ruleset is generated from besides the static config. The agent
/// re-applies the firewall whenever these change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PerimeterInputs {
    pub nodes: ClusterNodes,
    /// Addresses in an open join window, let in as bootstrap peers are.
    pub admitted: BTreeSet<IpAddr>,
    /// The cluster's declared failover addresses (#2109).
    pub failover: BTreeSet<IpAddr>,
}

impl PerimeterInputs {
    /// The config with the admitted addresses added to its bootstrap peers.
    pub fn config(&self, config: &PerimeterConfig) -> PerimeterConfig {
        let mut config = config.clone();
        config
            .bootstrap_peers
            .extend(self.admitted.iter().map(IpAddr::to_string));
        config.failover_addresses = self.failover.iter().copied().collect();
        config
    }
}

/// Join windows (G2): addresses let through the perimeter for a few
/// minutes, so a machine being claimed can enrol before the cluster knows
/// it. The operator opens one with `POST /v1/perimeter/admit`; it closes by
/// itself, and once the machine has joined, gossip lets it in for good.
#[derive(Debug, Clone, Default)]
pub struct JoinWindows(std::collections::BTreeMap<IpAddr, std::time::Instant>);

impl JoinWindows {
    /// The longest a window stays open.
    pub const MAX: std::time::Duration = std::time::Duration::from_secs(60 * 60);

    /// Admit `address` until `until`, or longer if it's already admitted
    /// for longer.
    pub fn open(&mut self, address: IpAddr, until: std::time::Instant) {
        let entry = self.0.entry(address).or_insert(until);
        *entry = (*entry).max(until);
    }

    /// The addresses still admitted at `now`, forgetting the rest.
    pub fn active(&mut self, now: std::time::Instant) -> BTreeSet<IpAddr> {
        self.0.retain(|_, until| *until > now);
        self.0.keys().copied().collect()
    }
}

/// How long a single `nft` invocation may take before we give up.
#[cfg(target_os = "linux")]
const NFT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Parse an operator-supplied CIDR (or bare address) into a
/// validated `(address, prefix length)` pair. Rendering only ever
/// re-serialises this — a config value like `10.0.0.0/8; drop` is a
/// parse error, not an injected rule.
pub fn parse_cidr(value: &str) -> Result<(IpAddr, u8), FirewallError> {
    let trimmed = value.trim();

    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        let host_len = if ip.is_ipv4() { 32 } else { 128 };
        return Ok((ip, host_len));
    }

    let (address_str, prefix_str) =
        trimmed
            .split_once('/')
            .ok_or_else(|| FirewallError::InvalidCidr {
                value: value.to_string(),
                reason: "expected address or address/prefix".to_string(),
            })?;

    let address: IpAddr = address_str
        .parse()
        .map_err(|_| FirewallError::InvalidCidr {
            value: value.to_string(),
            reason: format!("invalid address: {address_str}"),
        })?;
    let prefix_len: u8 = prefix_str.parse().map_err(|_| FirewallError::InvalidCidr {
        value: value.to_string(),
        reason: format!("invalid prefix length: {prefix_str}"),
    })?;
    let max = if address.is_ipv4() { 32 } else { 128 };
    if prefix_len > max {
        return Err(FirewallError::InvalidCidr {
            value: value.to_string(),
            reason: format!("prefix length {prefix_len} out of range (1-{max})"),
        });
    }
    // A /0 admits the whole internet, which is never what "let my laptop
    // in" means. There is no override: list the networks you actually use.
    if prefix_len == 0 {
        return Err(FirewallError::InvalidCidr {
            value: value.to_string(),
            reason: "a /0 prefix admits every address; list specific networks instead".to_string(),
        });
    }
    let network = mask_to_prefix(address, prefix_len);
    if network != address {
        return Err(FirewallError::InvalidCidr {
            value: value.to_string(),
            reason: format!("host bits set; did you mean {network}/{prefix_len}?"),
        });
    }
    Ok((address, prefix_len))
}

/// Clear every bit of `address` beyond the first `prefix_len` bits.
fn mask_to_prefix(address: IpAddr, prefix_len: u8) -> IpAddr {
    match address {
        IpAddr::V4(v4) => {
            let mask = u32::MAX
                .checked_shl(32 - u32::from(prefix_len))
                .unwrap_or(0);
            IpAddr::V4((u32::from(v4) & mask).into())
        }
        IpAddr::V6(v6) => {
            let mask = u128::MAX
                .checked_shl(128 - u32::from(prefix_len))
                .unwrap_or(0);
            IpAddr::V6((u128::from(v6) & mask).into())
        }
    }
}

/// Serialise a validated CIDR back to nftables syntax.
fn render_cidr(address: IpAddr, prefix_len: u8) -> String {
    format!("{address}/{prefix_len}")
}

/// Render the input chain for one family (`ip` or `ip6`).
fn render_family_table(
    family: &str,
    saddr_keyword: &str,
    config: &PerimeterConfig,
    node_ips: &[IpAddr],
    operator_cidrs: &[(IpAddr, u8)],
    bootstrap_peers: &[(IpAddr, u8)],
) -> String {
    let mut rules = String::new();

    // Make re-application idempotent. `nft -f` *appends* to an existing table,
    // so reconciling on every membership change would stack fresh rules behind
    // stale ones — and the earliest copy (generated before gossip discovered
    // the peers, when only this node's own IP was known) would drop peer
    // traffic on the cluster ports before it ever reached the current
    // allow-members rule. Ensure the table exists, then delete it, so each
    // apply recreates the whole ruleset from a clean slate in one atomic
    // transaction.
    //
    // This is a table of its own (`reliaburger_fw`), separate from the
    // `reliaburger` table that `grill::netns` uses for container port-mapping
    // DNAT and masquerade. Flushing our own table on every reconcile must not
    // wipe the NAT chains that keep running containers reachable.
    rules.push_str(&format!("table {family} reliaburger_fw {{}}\n"));
    rules.push_str(&format!("delete table {family} reliaburger_fw\n"));

    rules.push_str(&format!("table {family} reliaburger_fw {{\n"));
    rules.push_str("  chain input {\n");
    rules.push_str("    type filter hook input priority 0; policy accept;\n");
    rules.push('\n');

    // Always allow loopback. Without this, the `tcp dport … drop` rules below
    // also drop traffic to 127.0.0.1 / ::1 — so `relish` on the node (which
    // talks to the local agent on loopback) and any local health check would
    // hang.
    rules.push_str("    # Always allow loopback (local relish, health checks)\n");
    rules.push_str("    iif \"lo\" accept\n");
    rules.push('\n');

    // Ephemeral outbound sockets overlap the container host-port range.
    // Permit their replies without preserving access for revoked inbound peers.
    rules.push_str("    ct direction reply ct state established,related accept\n");
    rules.push('\n');

    // A failover address is the front door and nothing else (#2109): it
    // answers on the ingress ports, whoever asks, cluster members too.
    // ICMP still passes, so neighbour discovery and ping work.
    let failover: Vec<String> = config
        .failover_addresses
        .iter()
        .filter(|address| address.is_ipv4() == (family == "ip"))
        .map(IpAddr::to_string)
        .collect();
    if !failover.is_empty() {
        let addresses = failover.join(", ");
        rules.push_str("    # Failover addresses answer on the ingress ports only\n");
        if config.ingress_ports.is_empty() {
            rules.push_str(&format!(
                "    {saddr_keyword} daddr {{ {addresses} }} meta l4proto {{ tcp, udp }} drop\n"
            ));
        } else {
            let ports = config
                .ingress_ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            rules.push_str(&format!(
                "    {saddr_keyword} daddr {{ {addresses} }} tcp dport != {{ {ports} }} drop\n"
            ));
            rules.push_str(&format!(
                "    {saddr_keyword} daddr {{ {addresses} }} meta l4proto udp drop\n"
            ));
        }
        rules.push('\n');
    }

    // Allow cluster node IPs to reach everything (inter-node traffic)
    if !node_ips.is_empty() {
        let ips: Vec<String> = node_ips.iter().map(|ip| ip.to_string()).collect();
        let ip_set = ips.join(", ");
        rules.push_str("    # Allow all traffic from cluster nodes\n");
        rules.push_str(&format!(
            "    {saddr_keyword} saddr {{ {ip_set} }} accept\n"
        ));
        rules.push('\n');
    }

    let mut bootstrap_tcp: BTreeSet<_> = config.cluster_ports.iter().copied().collect();
    bootstrap_tcp.insert(config.management_port);
    let tcp_ports = bootstrap_tcp
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let udp_ports = config
        .cluster_ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    for &(address, prefix_len) in bootstrap_peers {
        // A single host renders bare, as it always has; a network as a CIDR.
        let host_len = if address.is_ipv4() { 32 } else { 128 };
        let peer = if prefix_len == host_len {
            address.to_string()
        } else {
            render_cidr(address, prefix_len)
        };
        rules.push_str(&format!(
            "    {saddr_keyword} saddr {peer} tcp dport {{ {tcp_ports} }} accept\n"
        ));
        if !udp_ports.is_empty() {
            rules.push_str(&format!(
                "    {saddr_keyword} saddr {peer} udp dport {{ {udp_ports} }} accept\n"
            ));
        }
    }

    // Allow operator CIDRs to reach management port
    if !operator_cidrs.is_empty() {
        let cidrs: Vec<String> = operator_cidrs
            .iter()
            .map(|(address, len)| render_cidr(*address, *len))
            .collect();
        let cidr_set = cidrs.join(", ");
        rules.push_str("    # Allow management from operator CIDRs\n");
        rules.push_str(&format!(
            "    {saddr_keyword} saddr {{ {cidr_set} }} tcp dport {} accept\n",
            config.management_port
        ));
        rules.push('\n');
    }

    // Bun's own public listeners (ingress, registry, DNS) inside the range
    // answer as they would outside it. The API and cluster ports are left
    // out: their own drops below keep them to operators and members.
    let open_service_ports: BTreeSet<u16> = config
        .service_ports
        .iter()
        .copied()
        .filter(|port| *port != config.management_port && !config.cluster_ports.contains(port))
        .collect();
    if !open_service_ports.is_empty() {
        let ports = open_service_ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        rules.push_str("    # Bun's own listeners keep their usual policy inside the range\n");
        rules.push_str(&format!("    tcp dport {{ {ports} }} accept\n"));
        rules.push('\n');
    }

    // Block external access to container host port range
    let (port_start, port_end) = config.host_port_range;
    rules.push_str("    # Block external access to container host ports\n");
    rules.push_str(&format!("    tcp dport {port_start}-{port_end} drop\n"));
    rules.push('\n');

    // Block external access to cluster ports on both protocols. Gossip is
    // UDP (M18: a tcp-only drop left the gossip port externally reachable);
    // Raft/reporting are TCP. Cluster members bypass these via the
    // `saddr … accept` rule above, so dropping both is safe.
    for port in &config.cluster_ports {
        rules.push_str(&format!("    tcp dport {port} drop\n"));
        rules.push_str(&format!("    udp dport {port} drop\n"));
    }
    rules.push('\n');

    // Block external access to management port
    rules.push_str(&format!("    tcp dport {} drop\n", config.management_port));
    rules.push('\n');

    // Everything else passes through (policy accept)
    rules.push_str("    # Everything else: accept (SSH, operator services, etc.)\n");
    rules.push_str("  }\n");
    rules.push_str(&render_forward_chain(saddr_keyword, node_ips));
    rules.push_str("}\n");

    rules
}

/// Render the chain that holds published host ports to the input chain's
/// source policy.
///
/// The `reliaburger` table's nat prerouting rule rewrites a published port's
/// destination to the container's address, so that traffic takes the forward
/// path and never meets the input chain. This filter chain on the forward
/// hook drops what the input chain would: a connection the port map rewrote
/// (`ct status dnat`) towards one of this node's containers (`veth-…`) from
/// anything but this node's own containers or a cluster member. Replies pass.
///
/// It matches the rewrite, not a port number. Only ports in `@portmap` are
/// rewritten, so a port Bun itself serves on (the API, ingress, the
/// registry) is never touched here, even inside the host-port range.
fn render_forward_chain(saddr_keyword: &str, node_ips: &[IpAddr]) -> String {
    let mut chain = String::new();
    chain.push_str("  chain forward {\n");
    chain.push_str("    type filter hook forward priority -10; policy accept;\n");
    chain.push_str("    # Published host ports, after the port map rewrote them\n");
    chain.push_str("    ct direction reply ct state established,related accept\n");
    chain.push_str("    iifname \"veth-*\" accept\n");
    if !node_ips.is_empty() {
        let ip_set = node_ips
            .iter()
            .map(IpAddr::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        chain.push_str(&format!(
            "    {saddr_keyword} saddr {{ {ip_set} }} accept\n"
        ));
    }
    chain.push_str("    ct status dnat oifname \"veth-*\" drop\n");
    chain.push_str("  }\n");
    chain
}

/// Generate the nftables ruleset for the perimeter firewall — one
/// `reliaburger_fw` table per family (`ip` and `ip6`), with family-
/// appropriate source addresses and identical port policy.
///
/// Policy is `accept` — we only drop traffic to Reliaburger's own
/// ports from non-authorised sources. SSH and everything else the
/// operator runs is untouched.
///
/// Errors when an operator CIDR or bootstrap peer does not parse; nothing unvalidated is
/// ever rendered.
pub fn generate_ruleset(
    config: &PerimeterConfig,
    cluster_nodes: &ClusterNodes,
) -> Result<String, FirewallError> {
    let (operator_v4, operator_v6) = parse_cidrs_by_family(&config.operator_cidrs)?;
    let (bootstrap_v4, bootstrap_v6) = parse_cidrs_by_family(&config.bootstrap_peers)?;

    let nodes_v4: Vec<IpAddr> = cluster_nodes
        .iter()
        .copied()
        .filter(IpAddr::is_ipv4)
        .collect();
    let nodes_v6: Vec<IpAddr> = cluster_nodes
        .iter()
        .copied()
        .filter(IpAddr::is_ipv6)
        .collect();

    let mut rules = render_family_table("ip", "ip", config, &nodes_v4, &operator_v4, &bootstrap_v4);
    rules.push_str(&render_family_table(
        "ip6",
        "ip6",
        config,
        &nodes_v6,
        &operator_v6,
        &bootstrap_v6,
    ));
    Ok(rules)
}

/// The ruleset that removes the perimeter: both families' `reliaburger_fw`
/// tables, each created empty first so the delete succeeds when it's
/// already gone. Only the perimeter goes; the `reliaburger` table's port map
/// and masquerade, and `reliaburger_isolation`, stay for the containers
/// that use them (#2479).
pub fn removal_ruleset() -> String {
    ["ip", "ip6"]
        .iter()
        .map(|family| {
            format!("table {family} reliaburger_fw {{}}\ndelete table {family} reliaburger_fw\n")
        })
        .collect()
}

/// TCP ports in `range` that something listens on, per the kernel's socket
/// tables (`/proc/net/tcp` and `tcp6`, concatenated in `tables`), apart from
/// the ones in `own`. The perimeter closes the whole range to outsiders, so
/// each of these is a service that stops answering them (#2479).
pub fn foreign_listeners(tables: &str, range: (u16, u16), own: &BTreeSet<u16>) -> BTreeSet<u16> {
    // Each socket line reads `sl local_address rem_address st ...`, with
    // the local address as `HEXADDRESS:HEXPORT` and state `0A` for LISTEN.
    tables
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let local = fields.nth(1)?;
            let state = fields.nth(1)?;
            if state != "0A" {
                return None;
            }
            let (_, port) = local.rsplit_once(':')?;
            u16::from_str_radix(port, 16).ok()
        })
        .filter(|port| (range.0..=range.1).contains(port) && !own.contains(port))
        .collect()
}

/// Read the node's TCP socket tables and name every foreign listener in
/// the host-port range, for a start-up warning. Empty where there's no
/// procfs.
pub fn foreign_listeners_on_this_node(range: (u16, u16), own: &BTreeSet<u16>) -> BTreeSet<u16> {
    let tables: String = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        // BLOCKING-OK: procfs, generated from kernel memory with no disk behind it
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    foreign_listeners(&tables, range, own)
}

/// Parse CIDRs (or bare addresses), split into IPv4 and IPv6.
type CidrsByFamily = (Vec<(IpAddr, u8)>, Vec<(IpAddr, u8)>);
fn parse_cidrs_by_family(values: &[String]) -> Result<CidrsByFamily, FirewallError> {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for value in values {
        let (address, prefix_len) = parse_cidr(value)?;
        match address {
            IpAddr::V4(_) => v4.push((address, prefix_len)),
            IpAddr::V6(_) => v6.push((address, prefix_len)),
        }
    }
    Ok((v4, v6))
}

/// Apply the firewall ruleset to the kernel via nftables. The `nft`
/// invocation is bounded by a timeout — a wedged nft must not hang the
/// agent event loop forever.
#[cfg(target_os = "linux")]
pub async fn apply_ruleset(ruleset: &str) -> Result<(), FirewallError> {
    use tokio::io::AsyncWriteExt;

    let apply = async {
        let mut child = tokio::process::Command::new("nft")
            .arg("-f")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| FirewallError::ApplyFailed {
                reason: format!("failed to spawn nft: {e}"),
            })?;

        if let Some(ref mut stdin) = child.stdin {
            stdin
                .write_all(ruleset.as_bytes())
                .await
                .map_err(|e| FirewallError::ApplyFailed {
                    reason: format!("failed to write ruleset to nft stdin: {e}"),
                })?;
        }
        // Drop stdin to signal EOF
        child.stdin.take();

        let result = child
            .wait_with_output()
            .await
            .map_err(|e| FirewallError::ApplyFailed {
                reason: format!("nft failed: {e}"),
            })?;

        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            return Err(FirewallError::ApplyFailed {
                reason: format!("nft returned error: {stderr}"),
            });
        }

        Ok(())
    };

    tokio::time::timeout(NFT_TIMEOUT, apply)
        .await
        .map_err(|_| FirewallError::ApplyFailed {
            reason: format!("nft -f - timed out after {}s", NFT_TIMEOUT.as_secs()),
        })?
}

/// No-op on non-Linux platforms.
#[cfg(not(target_os = "linux"))]
pub async fn apply_ruleset(_ruleset: &str) -> Result<(), FirewallError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The forward chain of each family's table, from its header to the end
    /// of the chain.
    fn forward_chains(rules: &str) -> Vec<&str> {
        rules
            .split("  chain forward {\n")
            .skip(1)
            .map(|rest| &rest[..rest.find("\n  }\n").unwrap()])
            .collect()
    }

    /// A published port is rewritten to a container address before the input
    /// hook, so its traffic never meets the input chain's drop. The same
    /// source policy holds on the forward path, for exactly the connections
    /// the port map rewrote: by matching the rewrite rather than a port
    /// range, a port Bun itself serves inside the range is never touched.
    #[test]
    fn published_ports_obey_the_source_policy_after_the_port_map_rewrite() {
        let config = PerimeterConfig {
            operator_cidrs: vec!["192.168.0.0/24".to_string()],
            bootstrap_peers: vec!["192.168.9.9".to_string()],
            ..PerimeterConfig::default()
        };
        let rules =
            generate_ruleset(&config, &cluster_with_nodes(&["10.0.1.1", "fd00::1"])).unwrap();
        assert!(!rules.contains("chain prerouting"), "{rules}");
        let chains = forward_chains(&rules);
        assert_eq!(chains.len(), 2, "one per family:\n{rules}");
        for (chain, members) in chains
            .iter()
            .zip(["ip saddr { 10.0.1.1 }", "ip6 saddr { fd00::1 }"])
        {
            assert!(chain.contains("type filter hook forward priority -10; policy accept;"));
            let drop = chain
                .find("ct status dnat oifname \"veth-*\" drop")
                .unwrap_or_else(|| panic!("no drop in:\n{chain}"));
            for allowed in [
                "ct direction reply ct state established,related accept",
                "iifname \"veth-*\" accept",
                &format!("{members} accept"),
            ] {
                let at = chain
                    .find(allowed)
                    .unwrap_or_else(|| panic!("no {allowed} in:\n{chain}"));
                assert!(at < drop, "{allowed} must come before the drop");
            }
            // Operators and bootstrap peers never reach container host ports.
            assert!(!chain.contains("192.168."), "{chain}");
            // Only rewritten connections: no port, so no service port.
            assert!(!chain.contains("dport"), "{chain}");
            assert_eq!(chain.matches("drop").count(), 1, "{chain}");
        }
    }

    /// Ingress or the registry on a port inside the host-port range answers
    /// as it would outside it. The API and cluster ports keep their own
    /// operator and member rules even when listed.
    #[test]
    fn service_ports_inside_the_range_keep_their_usual_policy() {
        let config = PerimeterConfig {
            service_ports: vec![28080, 25050, 9117, 9443, 28080],
            ..PerimeterConfig::default()
        };
        let rules = generate_ruleset(&config, &ClusterNodes::new()).unwrap();
        for table in rules.split("chain input").skip(1) {
            let accept = table
                .find("    tcp dport { 25050, 28080 } accept\n")
                .unwrap_or_else(|| panic!("no service-port accept in:\n{table}"));
            let drop = table.find("tcp dport 10000-32767 drop").unwrap();
            assert!(accept < drop, "the accept must precede the range drop");
            // The API and cluster ports still answer only operators and
            // members.
            assert!(table.contains("tcp dport 9117 drop"));
            assert!(table.contains("tcp dport 9443 drop"));
        }
        // No service ports, no accept line.
        let rules = generate_ruleset(&PerimeterConfig::default(), &ClusterNodes::new()).unwrap();
        let input = rules.split("chain input").nth(1).unwrap();
        let input = &input[..input.find("chain forward").unwrap()];
        assert!(!input.contains("tcp dport {"), "{input}");
    }

    #[test]
    fn outbound_replies_are_allowed_before_container_port_drops() {
        let rules = generate_ruleset(&PerimeterConfig::default(), &ClusterNodes::new()).unwrap();
        for table in rules.split("chain input").skip(1) {
            let replies = table
                .find("ct direction reply ct state established,related accept")
                .unwrap();
            assert!(
                replies
                    < table
                        .find("# Block external access to container host ports")
                        .unwrap()
            );
            assert!(
                !table.contains("    ct state established,related accept"),
                "an established inbound connection must still obey current peer policy"
            );
        }
    }

    #[test]
    fn a_join_window_admits_its_address_until_it_closes() {
        let now = std::time::Instant::now();
        let minute = std::time::Duration::from_secs(60);
        let address: IpAddr = "192.168.1.60".parse().unwrap();
        let mut windows = JoinWindows::default();
        windows.open(address, now + 10 * minute);
        windows.open(address, now + minute);
        assert_eq!(
            windows.active(now + 5 * minute),
            BTreeSet::from([address]),
            "the longer window wins"
        );
        assert!(windows.active(now + 10 * minute).is_empty());

        let inputs = PerimeterInputs {
            nodes: ClusterNodes::new(),
            admitted: BTreeSet::from([address]),
            failover: BTreeSet::new(),
        };
        let config = inputs.config(&PerimeterConfig::default());
        assert_eq!(config.bootstrap_peers, ["192.168.1.60"]);
        assert!(
            generate_ruleset(&config, &inputs.nodes)
                .unwrap()
                .contains("192.168.1.60")
        );
    }

    #[test]
    fn bootstrap_peers_can_enrol_without_opening_container_ports_to_outsiders() {
        let config = PerimeterConfig {
            bootstrap_peers: vec!["192.168.104.5".to_string(), "fd00::5".to_string()],
            ..Default::default()
        };
        let rules = generate_ruleset(&config, &ClusterNodes::new()).unwrap();
        assert!(
            rules.contains("ip saddr 192.168.104.5 tcp dport { 9117, 9443, 9444, 9445 } accept")
        );
        assert!(rules.contains("ip6 saddr fd00::5 tcp dport { 9117, 9443, 9444, 9445 } accept"));
        assert!(!rules.contains("ip saddr 192.168.104.5 accept"));
        assert!(rules.contains("tcp dport 10000-32767 drop"));
        assert!(rules.contains("tcp dport 9117 drop"));
        assert!(
            rules.find("ip saddr 192.168.104.5").unwrap()
                < rules.find("tcp dport 9117 drop").unwrap()
        );
    }

    #[test]
    fn a_bootstrap_network_admits_joiners_to_cluster_ports_only() {
        let config = PerimeterConfig {
            bootstrap_peers: vec!["192.168.104.0/24".to_string(), "fd00::/64".to_string()],
            ..Default::default()
        };
        let rules = generate_ruleset(&config, &ClusterNodes::new()).unwrap();
        assert!(
            rules.contains("ip saddr 192.168.104.0/24 tcp dport { 9117, 9443, 9444, 9445 } accept")
        );
        assert!(rules.contains("ip6 saddr fd00::/64 tcp dport { 9117, 9443, 9444, 9445 } accept"));
        assert!(!rules.contains("ip saddr 192.168.104.0/24 accept"));
        assert!(rules.contains("tcp dport 10000-32767 drop"));
    }

    #[test]
    fn a_bootstrap_peer_that_does_not_parse_renders_nothing() {
        for bad in ["0.0.0.0/0", "192.168.104.1/24", "10.0.0.0/8; drop", "nope"] {
            let config = PerimeterConfig {
                bootstrap_peers: vec![bad.to_string()],
                ..Default::default()
            };
            assert!(
                generate_ruleset(&config, &ClusterNodes::new()).is_err(),
                "{bad}"
            );
        }
    }

    use super::*;

    fn default_config() -> PerimeterConfig {
        PerimeterConfig::default()
    }

    fn cluster_with_nodes(ips: &[&str]) -> ClusterNodes {
        ips.iter().map(|s| s.parse::<IpAddr>().unwrap()).collect()
    }

    fn generate(config: &PerimeterConfig, nodes: &ClusterNodes) -> String {
        generate_ruleset(config, nodes).unwrap()
    }

    /// #2109: a failover address answers on the ingress ports only, before
    /// any accept could let a member reach the API through it.
    #[test]
    fn a_failover_address_answers_on_the_ingress_ports_only() {
        let inputs = PerimeterInputs {
            nodes: cluster_with_nodes(&["192.168.1.11", "2001:db8::11"]),
            admitted: BTreeSet::new(),
            failover: ["192.168.1.50", "2001:db8::50"]
                .iter()
                .map(|address| address.parse().unwrap())
                .collect(),
        };
        let config = PerimeterConfig {
            ingress_ports: vec![80, 443],
            ..default_config()
        };
        let rules = generate(&inputs.config(&config), &inputs.nodes);
        let v4 = "ip daddr { 192.168.1.50 } tcp dport != { 80, 443 } drop";
        let v6 = "ip6 daddr { 2001:db8::50 } tcp dport != { 80, 443 } drop";
        assert!(rules.contains(v4), "{rules}");
        assert!(rules.contains(v6), "{rules}");
        assert!(rules.contains("ip daddr { 192.168.1.50 } meta l4proto udp drop"));
        // Before the members' accept, so a member can't reach 9117 through it.
        assert!(rules.find(v4).unwrap() < rules.find("ip saddr { 192.168.1.11 } accept").unwrap());
        // No address, no rule.
        let plain = generate(&config, &cluster_with_nodes(&["192.168.1.11"]));
        assert!(!plain.contains("daddr"), "{plain}");
    }

    #[test]
    fn loopback_accepted_before_port_drops() {
        let config = default_config();
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        // Loopback must be accepted, and before the management-port drop, or
        // `relish` on the node (talking to 127.0.0.1:9117) would be dropped.
        assert!(rules.contains("iif \"lo\" accept"));
        let lo_pos = rules.find("iif \"lo\" accept").unwrap();
        let drop_pos = rules.find("tcp dport 9117 drop").unwrap();
        assert!(lo_pos < drop_pos);
    }

    #[test]
    fn ruleset_flushes_table_before_redefining() {
        let config = default_config();
        let nodes = cluster_with_nodes(&["10.0.1.1"]);
        let rules = generate(&config, &nodes);

        // The ruleset must delete the table before recreating it, so that
        // re-applying on a membership change (nft -f appends) doesn't stack
        // stale rules ahead of the fresh ones. The delete must come before
        // the real chain definition.
        assert!(rules.contains("delete table ip reliaburger_fw"));
        let delete_pos = rules.find("delete table ip reliaburger_fw").unwrap();
        let chain_pos = rules.find("chain input").unwrap();
        assert!(delete_pos < chain_pos);
    }

    #[test]
    fn ruleset_uses_isolated_table_name() {
        let config = default_config();
        let nodes = cluster_with_nodes(&["10.0.1.1"]);
        let rules = generate(&config, &nodes);

        // The perimeter firewall must live in its own table so that flushing it
        // never touches the `reliaburger` table `grill::netns` uses for
        // container DNAT/masquerade. Guard against a regression that would
        // delete (and so wipe) that shared table.
        assert!(rules.contains("table ip reliaburger_fw"));
        assert!(!rules.contains("delete table ip reliaburger\n"));
        assert!(!rules.contains("table ip reliaburger {")); // no bare container table
    }

    #[test]
    fn policy_is_accept_not_drop() {
        let config = default_config();
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        assert!(rules.contains("policy accept"));
        assert!(!rules.contains("policy drop"));
    }

    /// #2479: with the perimeter off, Bun removes its tables rather than
    /// leaving the drops loaded until a reboot. Each delete is preceded by
    /// the empty `table` line that makes it succeed when the table is gone.
    #[test]
    fn a_disabled_perimeter_renders_the_removal_of_its_tables() {
        let removal = removal_ruleset();
        for family in ["ip", "ip6"] {
            let create = format!("table {family} reliaburger_fw {{}}\n");
            let delete = format!("delete table {family} reliaburger_fw\n");
            let created = removal.find(&create).expect("no table line");
            let deleted = removal.find(&delete).expect("no delete line");
            assert!(created < deleted, "{removal}");
        }
        // Only the perimeter goes: the port map and isolation stay for the
        // containers still running.
        assert!(!removal.contains("table ip reliaburger "), "{removal}");
        assert!(!removal.contains("reliaburger_isolation"), "{removal}");
        assert!(!removal.contains("drop"), "{removal}");
    }

    #[test]
    fn an_enabled_perimeter_still_renders_its_drops() {
        let rules = generate(&default_config(), &ClusterNodes::new());
        assert!(rules.contains("tcp dport 10000-32767 drop"), "{rules}");
        assert!(rules.contains("tcp dport 9117 drop"), "{rules}");
    }

    /// The perimeter closes the whole range, so a listener there that
    /// isn't Bun's is named at start-up.
    #[test]
    fn a_listener_in_the_range_that_is_not_buns_is_named() {
        // Zabbix on 10050 (0x2742) and memcached on 11211 (0x2BCB) over
        // IPv4, an established connection on 12000 (0x2EE0), SSH on 22,
        // Bun's ingress on 10080 (0x2760), and memcached again over IPv6.
        let tables = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:2742 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1 1 0 100 0 0 10 0
   1: 00000000:2BCB 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 2 1 0 100 0 0 10 0
   2: 0100007F:2EE0 0100007F:9C40 01 00000000:00000000 00:00000000 00000000     0        0 3 1 0 100 0 0 10 0
   3: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 4 1 0 100 0 0 10 0
   4: 00000000:2760 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 5 1 0 100 0 0 10 0
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:2BCB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 6 1 0 100 0 0 10 0
";
        let own = BTreeSet::from([10080]);
        assert_eq!(
            foreign_listeners(tables, (10000, 32767), &own),
            BTreeSet::from([10050, 11211])
        );
    }

    #[test]
    fn host_port_range_blocked() {
        let config = default_config();
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        assert!(rules.contains("tcp dport 10000-32767 drop"));
    }

    #[test]
    fn cluster_ports_blocked_from_external() {
        let config = default_config();
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        assert!(rules.contains("tcp dport 9443 drop"));
        assert!(rules.contains("tcp dport 9444 drop"));
        assert!(rules.contains("tcp dport 9445 drop"));
    }

    /// M18: cluster ports must be dropped on UDP too — gossip is UDP, and a
    /// tcp-only rule left the gossip port externally reachable.
    #[test]
    fn cluster_ports_blocked_on_udp_too() {
        let config = default_config();
        let rules = generate(&config, &ClusterNodes::new());
        for port in &config.cluster_ports {
            assert!(
                rules.contains(&format!("udp dport {port} drop")),
                "cluster port {port} not dropped on UDP"
            );
        }
    }

    #[test]
    fn management_port_blocked_from_external() {
        let config = default_config();
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        assert!(rules.contains("tcp dport 9117 drop"));
    }

    #[test]
    fn cluster_nodes_bypass_all_blocks() {
        let config = default_config();
        let nodes = cluster_with_nodes(&["10.0.1.1", "10.0.1.2"]);
        let rules = generate(&config, &nodes);

        // Cluster nodes get a blanket accept before any drop rules
        assert!(rules.contains("ip saddr { 10.0.1.1, 10.0.1.2 } accept"));

        // The accept rule must come before the drop rules
        let accept_pos = rules.find("10.0.1.1, 10.0.1.2 } accept").unwrap();
        let drop_pos = rules.find("10000-32767 drop").unwrap();
        assert!(accept_pos < drop_pos);
    }

    #[test]
    fn operator_cidrs_reach_management_port() {
        let mut config = default_config();
        config.operator_cidrs = vec!["192.168.1.0/24".to_string()];
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        assert!(rules.contains("192.168.1.0/24"));
        assert!(rules.contains("tcp dport 9117 accept"));

        // Admin accept must come before the management port drop
        let accept_pos = rules.find("192.168.1.0/24").unwrap();
        let drop_pos = rules.find("tcp dport 9117 drop").unwrap();
        assert!(accept_pos < drop_pos);
    }

    #[test]
    fn ssh_not_mentioned() {
        let config = default_config();
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        // SSH (port 22) should not appear in any rule
        assert!(!rules.contains("dport 22"));
    }

    #[test]
    fn custom_host_port_range() {
        let mut config = default_config();
        config.host_port_range = (40000, 41000);
        let nodes = ClusterNodes::new();
        let rules = generate(&config, &nodes);

        assert!(rules.contains("tcp dport 40000-41000 drop"));
        assert!(!rules.contains("10000-32767"));
    }

    #[test]
    fn default_config_values() {
        let config = default_config();
        assert_eq!(config.host_port_range, (10000, 32767));
        assert_eq!(config.cluster_ports, vec![9443, 9444, 9445]);
        assert_eq!(config.management_port, 9117);
    }

    #[test]
    fn ruleset_is_valid_nft_structure() {
        let config = default_config();
        let nodes = cluster_with_nodes(&["10.0.1.1"]);
        let rules = generate(&config, &nodes);

        let open = rules.matches('{').count();
        let close = rules.matches('}').count();
        assert_eq!(open, close, "unbalanced braces in ruleset");

        assert!(rules.starts_with("table ip reliaburger"));
        assert!(rules.trim().ends_with('}'));
    }

    // -- NET8: safe input, dual-stack -----------------------------------------

    /// A config value carrying nft syntax must be a parse error, never an
    /// injected rule.
    #[test]
    fn malformed_operator_cidr_is_rejected_not_interpolated() {
        let mut config = default_config();
        config.operator_cidrs = vec!["10.0.0.0/8; drop".to_string()];
        let err = generate_ruleset(&config, &ClusterNodes::new()).unwrap_err();
        assert!(
            matches!(err, FirewallError::InvalidCidr { .. }),
            "got {err}"
        );
    }

    #[test]
    fn operator_cidr_prefix_out_of_range_rejected() {
        let mut config = default_config();
        config.operator_cidrs = vec!["10.0.0.0/33".to_string()];
        assert!(generate_ruleset(&config, &ClusterNodes::new()).is_err());
    }

    #[test]
    fn operator_cidr_garbage_rejected() {
        let mut config = default_config();
        config.operator_cidrs = vec!["not-a-cidr".to_string()];
        assert!(generate_ruleset(&config, &ClusterNodes::new()).is_err());
    }

    #[test]
    fn bare_operator_address_becomes_host_prefix() {
        let mut config = default_config();
        config.operator_cidrs = vec!["192.168.1.9".to_string()];
        let rules = generate(&config, &ClusterNodes::new());
        assert!(rules.contains("192.168.1.9/32"));
    }

    #[test]
    fn ruleset_renders_both_families() {
        let config = default_config();
        let rules = generate(&config, &ClusterNodes::new());
        assert!(rules.contains("table ip reliaburger_fw {\n"));
        assert!(rules.contains("table ip6 reliaburger_fw {\n"));
        // The port policy applies over IPv6 too — an ip-only perimeter
        // leaves every drop rule void for v6 traffic.
        let ip6_start = rules.find("table ip6 reliaburger_fw {\n").unwrap();
        let ip6_rules = &rules[ip6_start..];
        assert!(ip6_rules.contains("tcp dport 10000-32767 drop"));
        assert!(ip6_rules.contains("tcp dport 9117 drop"));
        assert!(ip6_rules.contains("udp dport 9443 drop"));
    }

    #[test]
    fn v6_operator_cidr_lands_only_in_ip6_table() {
        let mut config = default_config();
        config.operator_cidrs = vec!["2001:db8::/32".to_string()];
        let rules = generate(&config, &ClusterNodes::new());

        let ip6_start = rules.find("table ip6 reliaburger_fw {\n").unwrap();
        let (v4_half, v6_half) = rules.split_at(ip6_start);
        assert!(!v4_half.contains("2001:db8::/32"));
        assert!(v6_half.contains("ip6 saddr { 2001:db8::/32 } tcp dport 9117 accept"));
    }

    #[test]
    fn v6_cluster_node_lands_only_in_ip6_table() {
        let config = default_config();
        let nodes = cluster_with_nodes(&["10.0.1.1", "fd00::1"]);
        let rules = generate(&config, &nodes);

        let ip6_start = rules.find("table ip6 reliaburger_fw {\n").unwrap();
        let (v4_half, v6_half) = rules.split_at(ip6_start);
        assert!(v4_half.contains("ip saddr { 10.0.1.1 } accept"));
        assert!(!v4_half.contains("fd00::1"));
        assert!(v6_half.contains("ip6 saddr { fd00::1 } accept"));
    }

    #[test]
    fn operator_cidrs_admit_the_api_port_and_nothing_else() {
        let mut config = default_config();
        config.operator_cidrs = vec![
            "192.168.0.0/24".to_string(),
            "10.1.2.3/32".to_string(),
            "2001:db8:1::/48".to_string(),
        ];
        let rules = generate(&config, &cluster_with_nodes(&["10.0.1.1"]));

        let operator_lines: Vec<&str> = rules
            .lines()
            .filter(|line| {
                line.contains("192.168.0.0/24")
                    || line.contains("10.1.2.3/32")
                    || line.contains("2001:db8:1::/48")
            })
            .collect();
        assert_eq!(
            operator_lines,
            vec![
                "    ip saddr { 192.168.0.0/24, 10.1.2.3/32 } tcp dport 9117 accept",
                "    ip6 saddr { 2001:db8:1::/48 } tcp dport 9117 accept",
            ]
        );
        // Operators never get a blanket accept, UDP, or the cluster ports.
        for port in ["9443", "9444", "9445", "10000-32767"] {
            assert!(
                operator_lines.iter().all(|line| !line.contains(port)),
                "operator rule mentions {port}"
            );
        }
        // Every drop still applies to everyone else.
        assert!(rules.contains("tcp dport 9443 drop"));
        assert!(rules.contains("tcp dport 9117 drop"));
    }

    #[test]
    fn no_operator_cidrs_leaves_the_api_port_closed_to_outsiders() {
        let rules = generate(&default_config(), &ClusterNodes::new());
        assert!(!rules.contains("tcp dport 9117 accept"));
        assert!(rules.contains("tcp dport 9117 drop"));
    }

    #[test]
    fn operator_cidr_follows_a_custom_management_port() {
        let mut config = default_config();
        config.management_port = 19117;
        config.operator_cidrs = vec!["10.9.0.0/16".to_string()];
        let rules = generate(&config, &ClusterNodes::new());
        assert!(rules.contains("ip saddr { 10.9.0.0/16 } tcp dport 19117 accept"));
        assert!(!rules.contains("dport 9117"));
    }

    #[test]
    fn zero_prefix_is_rejected_for_both_families() {
        for value in ["0.0.0.0/0", "::/0"] {
            let err = parse_cidr(value).unwrap_err();
            assert!(err.to_string().contains("/0 prefix"), "{value}: {err}");
        }
    }

    #[test]
    fn host_bits_are_rejected_with_the_intended_network() {
        let err = parse_cidr("192.168.0.17/24").unwrap_err();
        assert!(
            err.to_string().contains("did you mean 192.168.0.0/24"),
            "{err}"
        );
        let err = parse_cidr("2001:db8::1/64").unwrap_err();
        assert!(
            err.to_string().contains("did you mean 2001:db8::/64"),
            "{err}"
        );
        assert!(parse_cidr("10.1.2.3/32").is_ok());
        assert!(parse_cidr("2001:db8::1/128").is_ok());
    }

    #[test]
    fn parse_cidr_accepts_v4_v6_and_bare_addresses() {
        assert_eq!(
            parse_cidr("10.0.0.0/8").unwrap(),
            ("10.0.0.0".parse().unwrap(), 8)
        );
        assert_eq!(
            parse_cidr(" 2001:db8::/32 ").unwrap(),
            ("2001:db8::".parse().unwrap(), 32)
        );
        assert_eq!(
            parse_cidr("fd00::1").unwrap(),
            ("fd00::1".parse().unwrap(), 128)
        );
    }
}
