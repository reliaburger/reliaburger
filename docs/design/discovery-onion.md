# Onion: eBPF Service Discovery

**Component:** Onion
**Subsystem:** Service discovery, namespace firewall enforcement
**Whitepaper reference:** Section 10 (Service Discovery), Section 11.3 (Network Security)
**Status:** Partly shipped. **DNS is served in userspace, not in the kernel** (see the note below and book chapter 3). The connect-rewrite half is in-kernel eBPF as described; the in-kernel DNS listings in §§3–4 are the *original* design we abandoned, kept for teaching and clearly marked.
**Reconciled against:** not reconciled
**Sketches:** the in-kernel DNS listings in §3 and §4, §13

---

## 1. Overview

Onion is Reliaburger's service discovery layer. It replaces DNS servers (CoreDNS, Consul DNS) and proxy processes (Envoy, kube-proxy, linkerd-proxy). Name resolution runs in a small userspace responder that Bun hosts; connection steering runs in an eBPF program loaded into the kernel by the Bun agent on each node.

Service discovery happens in two steps. When an application calls `getaddrinfo("redis.internal")`, Bun's userspace UDP/TCP responder answers from the service map with a virtual IP; rootful runc bind-mounts a per-instance `/etc/resolv.conf` naming the node-side veth gateway, so `.internal` names never leak to a public resolver. When the application subsequently calls `connect()` with that virtual IP, an eBPF program intercepts the syscall, selects a healthy backend from the service map, and rewrites the destination to the real `host:port` of a running instance. The application's `connect()` completes with a direct TCP connection to the backend. No proxy sits in the data path.

Why answer DNS in userspace when the rest of Onion lives in the kernel? The current cgroup `sendmsg4`/`recvmsg4` eBPF hooks can rewrite a socket's destination address, but they can't read or synthesise the DNS *packet payload*, so they can't tell which name was queried or build a reply. Packet hooks can: the proof in `poc/dns-tc/` synthesises a bounded IPv4/UDP A answer at TC ingress. It also needs a second DNS parser, map, veth attachment lifecycle, checksums and fallbacks for TCP, IPv6, fragments and unsupported EDNS cases. Userspace remains the simpler production design. The trade-off is a small node-local resolver hop; the latency-critical `connect()` rewrite stays in the kernel.

This still eliminates an entire category of infrastructure: no separate DNS server to operate, no proxy process in the data path, no iptables/IPVS rules to manage. The connect-rewrite eBPF program persists in the kernel even if the Bun agent crashes, so existing connections keep flowing; only service map updates and new `.internal` resolutions pause until Bun restarts.

Onion also enforces namespace isolation and per-app firewall rules at the `connect()` interception point. Because the eBPF program already intercepts every outbound connection, checking whether the caller is authorised to reach the destination is a natural extension, not a separate mechanism. This is described in the Security Considerations section below.

---

## 2. Dependencies

### Kernel

- **Linux kernel 5.8+** (mandatory). The shipped connect-rewrite program uses the `BPF_CGROUP_INET4_CONNECT` hook, available since kernel 5.7, and its view-lease check reads `bpf_ktime_get_boot_ns()`, available since 5.8 (§7.6). The loader (`src/onion/ebpf/loader.rs`) also attaches three more programs — `connect6`, `sendmsg4`, and `sendmsg6` — as **policy enforcement** for IPv6 and unconnected UDP: egress allowlists, and namespace isolation for v4-mapped addresses and UDP. These are best-effort at load: `connect4` is mandatory (its failure aborts the load), while the other three log and continue on attach failure and expose their state via `connect6_attached()` / `sendmsg4_attached()` / `sendmsg6_attached()`. A node missing any of them can't enforce an allowlist or isolation, so it refuses egress allowlists and `allow_from`. VIP rewrite (the service-discovery half) is TCP-`connect()` only, to IPv4 VIPs: `connect4` rewrites them, and `connect6` rewrites the same VIP when a dual-stack (`AF_INET6`) socket connects to it v4-mapped (`::ffff:127.128.x.y`), which is the JVM's and .NET's default (#2460). Both call one inlined helper, so the view lease, Smoker faults and isolation apply alike. A node whose `connect6` failed to attach can't route those sockets. The sendmsg hooks enforce policy only; there's no UDP rewrite. (The `RECVMSG` response-injection hook belonged to the abandoned in-kernel DNS program, §3; DNS now runs in userspace and needs no BPF hook.) With `[ebpf]` enabled on rootful runc (what `relish init` writes there), Bun refuses to start when the program fails to load, which includes an older kernel; elsewhere eBPF stays off and the node enforces no namespace policy.
- **BPF Type Format (BTF)** enabled in the kernel (`CONFIG_DEBUG_INFO_BTF=y`). Required for CO-RE (Compile Once, Run Everywhere) portability of eBPF programs across kernel versions. Most distribution kernels since Ubuntu 20.10, Fedora 33, and Debian 12 ship with BTF enabled.
- **cgroup v2** mounted at `/sys/fs/cgroup`. Required for cgroup-scoped eBPF program attachment and for identifying the source application by cgroup ID in the firewall path.
- **Rootful runc for transparent DNS.** Rootless runc, ProcessGrill and Apple Container don't yet install a supervised workload resolver. Bun refuses `[dns] enabled = true` with those runtimes before adoption or workload creation.
- **Port 53 on the derived runc gateway.** `/etc/resolv.conf` can't encode another port. Bun uses Linux `IP_FREEBIND` to bind the precise gateway address before the first veth creates it, avoiding a wildcard conflict with the host resolver.

### Bun Agent

Bun is the sole writer to all BPF maps. It:

1. Loads the compiled eBPF programs into the kernel at startup.
2. Attaches them to the appropriate cgroup hooks.
3. Writes initial service map entries by querying the reporting tree for the current cluster state.
4. Continuously updates map entries as state changes arrive via the hierarchical reporting tree (new deployments, health check transitions, rescheduling events, instance terminations).
5. Writes firewall map entries based on app configuration (`firewall.allow_from`, namespace membership).

### Reporting Tree

The hierarchical reporting tree is the source of truth for service map updates. Each node reports to its assigned council member, and council members aggregate for the leader. State changes flow in the reverse direction: when the leader accepts a new deployment or the scheduler moves an instance, the change propagates down the reporting tree to every node's Bun agent, which writes the corresponding BPF map update. The latency from scheduling decision to map update on every node is bounded by the reporting tree propagation time (typically sub-second for a 1000-node cluster).

---

## 3. Architecture

Onion consists of one eBPF object (`onion_connect.bpf.o`) with four programs, the BPF maps that feed them, and a userspace DNS responder, all managed by the Bun agent process. The loader attaches all four at the root cgroup v2:

- `onion_connect` on `cgroup/connect4`: rewrites a TCP `connect()` to a VIP and applies namespace isolation and the egress allowlist to other IPv4 destinations (Program 2 below).
- `onion_connect6` on `cgroup/connect6`: rewrites a v4-mapped VIP (`::ffff:127.128.x.y`) from a dual-stack socket the same way, and applies the same policy to IPv6 and v4-mapped destinations, so IPv6 isn't a way around it.
- `onion_sendmsg4` and `onion_sendmsg6` on `cgroup/sendmsg4` and `cgroup/sendmsg6`: apply namespace isolation and the egress allowlist to unconnected UDP (`sendto()`), which never runs a connect hook. They rewrite nothing: a VIP is TCP only.

`connect4` is mandatory; the other three are best-effort at load, and a node missing any of them refuses egress allowlists and `allow_from` (§2).

> **Decision log — the `onion_dns` eBPF program below was never shipped.** The `onion_dns` program, its `BPF_CGROUP_UDP4_SENDMSG`/`RECVMSG` hooks, and the `dns_map` it reads are the *original* in-kernel DNS design. We built and abandoned it because those hooks can't read the DNS payload (see §1). The live implementation is a supervised userspace UDP/TCP responder (`src/onion/dns.rs`), with a per-instance resolver file mounted into rootful runc workloads. The kernel listings are preserved for teaching, not as a description of the running binary. 0.2.1 deleted the leftovers (#700): `ebpf/onion_dns.bpf.c` is no longer compiled, and the `dns_map` key and value types are gone from `ebpf/onion_common.h` and `src/onion/types.rs`. The later TC proof demonstrates that packet-hook synthesis is feasible, but it remains review evidence rather than production code.

### eBPF Programs

**Program 1: `onion_dns` (DNS interception) — superseded, not shipped (see the decision-log note above)**

- Hook type: `BPF_CGROUP_UDP4_SENDMSG` (for UDP DNS) and `BPF_CGROUP_UDP4_RECVMSG` (for response injection)
- Attachment point: root cgroup v2 (`/sys/fs/cgroup`)
- Trigger: Any UDP `sendmsg()` call targeting destination port 53
- Behaviour: Inspects the DNS query payload. If the queried name ends with `.internal`, looks up the name in `dns_map` and synthesizes a DNS response containing the mapped virtual IP. If the name is not `.internal`, the call passes through untouched to the host's configured upstream DNS resolver.

**Program 2: `onion_connect` (connect rewrite), with `onion_connect6` for v4-mapped VIPs**

- Hook type: `BPF_CGROUP_INET4_CONNECT` (and `BPF_CGROUP_INET6_CONNECT` for `onion_connect6`)
- Attachment point: root cgroup v2 (`/sys/fs/cgroup`)
- Trigger: Any `connect()` syscall
- Behaviour: Checks whether the destination IP falls within the virtual IP range (127.128.0.0/16). If yes, looks up `(vip, port)` in `backend_map`, selects a healthy backend via round-robin, checks namespace isolation and `firewall_map`, then rewrites the destination address and port to the selected backend's real `host_ip:host_port`. If the service has no healthy backend, there is nothing to route to yet, and the hook refuses a TCP connection: it rewrites the destination to `127.0.0.1` port 0, where nothing can listen, so `connect()` fails with `ECONNREFUSED`. A UDP `connect()` is denied instead (`EPERM`), since one to port 0 would succeed and lose every datagram silently. A VIP and port no service holds has no owner to check isolation against, so a caller bound to a namespace is denied and only a caller outside every namespace is refused; otherwise another namespace's caller could tell the declared port from the others. A policy refusal (a lapsed view lease that rules out every healthy backend, a Smoker partition or drop, namespace isolation) denies it by returning 0, which the kernel surfaces to `connect()` as `EPERM`. Isolation is checked before the backend count, so another namespace's caller is denied whether or not the service has backends (#2570). A destination outside the VIP range is never rewritten, but when `destination_map` says a workload owns it (a backend's container address, a published host port, any port of a container address), the same namespace check applies before the caller's egress allowlist does.

### BPF Maps

```
+-------------------+     +--------------------+     +--------------------+
|     dns_map       |     |    backend_map     |     |   firewall_map     |
|                   |     |                    |     |                    |
| name -> vip       |     | (vip,port) ->      |     | (src_cgroup,       |
|                   |     |   backend_list     |     |  dst_app_id) ->    |
| "redis.internal"  |     |                    |     |    allow/deny      |
|  -> 127.128.0.3   |     | 127.128.0.3:6379   |     |                    |
|                   |     |  -> [10.0.1.5:30891 |     +--------------------+
+-------------------+     |     10.0.1.7:31022] |
                          +--------------------+
```

### Data Path (No Bun Involvement)

Once the maps are populated, the data path is entirely in-kernel. Bun is not consulted for any connection. The eBPF programs read from BPF maps in kernel memory. This means:

- Bun crashing does not break running connections or new connections to unchanged backends, for as long as the node's view lease runs (§7.6).
- DNS resolution takes sub-microsecond (hash map lookup, no network round trip).
- `connect()` rewrite adds zero measurable latency to connection establishment.
- There is no userspace proxy in the data path at any point.

### Virtual IP Range

Virtual IPs are allocated from `127.128.0.0/16`, a range within the loopback block (`127.0.0.0/8`) that is guaranteed to never conflict with real network addresses. The /16 provides 65,534 usable addresses. If a cluster approaches this limit, the range can be expanded to `127.128.0.0/10` (~4 million VIPs) via a cluster configuration change and rolling restart.

---

## 4. Data Structures

### BPF Map: `dns_map`

Maps `.internal` DNS names to virtual IP addresses.

```
Type:        BPF_MAP_TYPE_HASH
Max entries: 65534 (matches VIP range capacity)
Key size:    256 bytes (max DNS name length)
Value size:  4 bytes (IPv4 address)
Flags:       BPF_F_NO_PREALLOC
```

**Key structure:**

```c
struct dns_key {
    char name[256];   // null-terminated, lowercase-normalised
                      // e.g., "redis.internal\0"
};
```

**Value structure:**

```c
struct dns_value {
    __u32 vip;        // virtual IP in network byte order
                      // e.g., 127.128.0.3 -> 0x7F800003
};
```

**Rust-side struct (Bun writes this):**

```rust
/// Key for the dns_map BPF hash map.
/// Name is null-terminated, lowercase-normalised, max 255 chars + null.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct DnsMapKey {
    pub name: [u8; 256],
}

/// Value for the dns_map BPF hash map.
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct DnsMapValue {
    pub vip: u32, // network byte order
}
```

### BPF Map: `backend_map`

Maps `(virtual_ip, port)` pairs to a list of healthy backend endpoints.

```
Type:        BPF_MAP_TYPE_HASH
Max entries: 65534
Key size:    8 bytes (VIP + port + padding)
Value size:  648 bytes (backend array + metadata)
Flags:       BPF_F_NO_PREALLOC
```

**Key structure:**

```c
struct backend_key {
    __u32 vip;        // virtual IP, network byte order
    __u16 port;       // service port (the port the app declares, e.g. 6379)
    __u16 _pad;       // alignment padding
};
```

**Value structure:**

```c
#define MAX_BACKENDS 32

struct backend_endpoint {
    __u32 host_ip;    // real node IP, network byte order
    __u16 host_port;  // dynamically allocated host port, network byte order
    __u8  healthy;    // 1 = healthy, 0 = unhealthy (excluded from selection)
    __u8  local;      // 1 = runs on this node; still routable once the view lease lapses (§7.6)
};

struct backend_value {
    __u32 count;                              // total number of backends (healthy + unhealthy)
    __u32 rr_index;                           // round-robin counter (atomically incremented)
    struct identity app;                      // the service, as grants name it
    struct identity namespace;                // the namespace that owns it
    struct backend_endpoint backends[MAX_BACKENDS];  // backend array
};
```

**Rust-side structs:**

```rust
pub const MAX_BACKENDS: usize = 32;

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BackendKey {
    pub vip: u32,     // network byte order
    pub port: u16,    // network byte order
    pub _pad: u16,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct BackendEndpoint {
    pub host_ip: u32,    // network byte order
    pub host_port: u16,  // network byte order
    pub healthy: u8,     // 1 or 0
    pub local: u8,       // 1 = runs on this node
}

#[repr(C)]
#[derive(Clone, Debug)]
pub struct BackendValue {
    pub count: u32,
    pub rr_index: u32,
    pub app: KernelIdentity,
    pub namespace: KernelIdentity,
    pub backends: [BackendEndpoint; MAX_BACKENDS],
}
```

### Identities

The kernel can't compare names of any length, so its maps hold a `KernelIdentity` instead (`src/onion/identity.rs`, `struct identity` in C): the SHA-256 of a byte for the kind and then each part of the name, with its length in front.

| Kind | Byte | Made from |
|---|---|---|
| Namespace | 1 | its name |
| Source of a grant | 2 | namespace and name, as `allow_from` has them |
| Destination without a service, such as a job | 3 | namespace and name |
| Service | 4 | its virtual address |

The kinds and lengths mean that two different names never give the same bytes to hash. The width means that nobody can find a second name with the same identity, or two names that share one. Until 0.4.3 these were 32-bit numbers, and a job could be given a name that matched another namespace's grant. No identity is reserved: where a map needs "contested" or "no name", that's a field of its own.

Nodes store identities, in pinned maps and in `egress-owners.checkpoint`, so the hash, its width and its encoding are part of the node's format. Bun refuses maps that another format left behind, by version and by layout. The old hooks keep enforcing until the machine reboots.

### BPF Map: `firewall_map`

Maps a source and a destination to an allow/deny decision. The source is one
cgroup, or every task of one job (see `cgroup_source_map`). A service is
identified by its allocated VIP, so same-named destinations in different
namespaces never share a grant. Used for both namespace isolation (default) and per-app `firewall.allow_from` rules.

```
Type:        BPF_MAP_TYPE_HASH
Max entries: 262144 (supports up to ~500 apps/node * 512 destination apps)
Key size:    72 bytes
Value size:  4 bytes
Flags:       BPF_F_NO_PREALLOC
```

**Key structure:**

```c
struct firewall_key {
    __u64 src_cgroup_id;   // cgroup ID of the calling process, or 0 when src names it
    struct identity src;   // all zeroes when the source is one cgroup
    struct identity dst;   // the destination
};
```

**Value structure:**

```c
struct firewall_value {
    __u32 action;   // 0 = deny, 1 = allow
};
```

**Rust-side structs:**

```rust
#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct FirewallKey {
    pub src_cgroup_id: u64,
    pub src: [u64; 4],
    pub dst: KernelIdentity,
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct FirewallValue {
    pub action: u32,  // FIREWALL_DENY = 0, FIREWALL_ALLOW = 1
}
```

### Supplementary BPF Map: `view_lease_map`

One entry (key 0), pinned with the other maps. Bun writes it; the connect hook reads it before any backend lookup.

```c
struct view_lease_value {
    __u64 expires_ns;  /* CLOCK_BOOTTIME, as bpf_ktime_get_boot_ns() */
    __u32 enforced;    /* 1 = refuse virtual addresses once expired */
    __u32 _pad;
};
```

A clustered consumer sets `enforced` when it recovers its consumer ownership (expired until the first leader answer) and moves `expires_ns` forward each time it publishes an answer. When `enforced == 1` and the boot clock has passed `expires_ns`, the hook selects only among backends whose `local` flag is set; a virtual address whose healthy backends are all remote fails with `EPERM`, and one with no healthy backend at all with `ECONNREFUSED`. No entry means a standalone node. Rust mirror: `onion::types::ViewLeaseValue`. See §7.6 for why it exists.

### Supplementary BPF Map: `cgroup_namespace_map`

Maps a cgroup ID to its namespace's identity, used by the eBPF program to enforce default namespace isolation without requiring an explicit firewall_map entry for every possible pair.

Bun binds every running instance's cgroup here, and each running sidecar's cgroup (`<instance cgroup>-sidecar-<name>`, a sibling of its app's) under its app's identity, so a sidecar gets its app's namespace and the same `firewall_map` grants (#1426). A cgroup with no entry falls back to its `/reliaburger/<namespace>` ancestor, which is bound only while a delegated job of that namespace runs on the node; a caller with neither is treated as a host process and isn't held to namespace policy, which is why every workload cgroup must be bound. A sidecar whose cgroup the runtime can't name yet (still being created, or just restarted) leaves the sync stale, so the next tick retries it.

```
Type:        BPF_MAP_TYPE_HASH
Max entries: 65536
Key size:    8 bytes
Value size:  32 bytes
Flags:       BPF_F_NO_PREALLOC
```

```c
struct cgroup_ns_key {
    __u64 cgroup_id;
};

struct cgroup_ns_value {
    struct identity namespace;
};
```

### Supplementary BPF Map: `cgroup_source_map`

Maps a delegated task's cgroup ID to its run identity, which covers its namespace and job (#737). A task inherits its namespace from the `/reliaburger/<namespace>` ancestor binding, so it has no `firewall_map` grant of its own cgroup. When the exact `(source cgroup, destination)` grant misses, the hook looks the source cgroup up here and tries again with that identity as the source and cgroup 0 (real cgroup ids start at 1). Bun writes one such grant for every cross-namespace `namespace/name` an `allow_from` names, whether or not a job of that name is running, so the grant is in place before the first task starts. Only the delegated task runtime binds a cgroup here, before the task runs: owned runc makes a container's cgroup only when `start` runs it, so the runtime creates the task's cgroup directory first and binds that (#1021); it unbinds it when the task retires, and startup clears whatever the previous Bun left. An app's cgroup is never bound here; apps keep their per-cgroup grants, so the run-identity grant widens nothing an app could already reach.

```
Type:        BPF_MAP_TYPE_HASH
Max entries: 65536
Key size:    8 bytes (cgroup ID)
Value size:  32 bytes (run identity)
Flags:       BPF_F_NO_PREALLOC
```

### Supplementary BPF Map: `destination_map`

Maps a real IPv4 destination to the namespace and destination identity that own it, so isolation holds at the address `relish resolve` prints as well as at the VIP (#677, decision D3-B).

```
Type:        BPF_MAP_TYPE_HASH
Max entries: 131072
Key size:    8 bytes
Value size:  72 bytes
Flags:       BPF_F_NO_PREALLOC
```

```c
struct destination_key {
    __u32 ip;     /* network byte order */
    __u16 port;   /* network byte order; 0 = every port */
    __u16 _pad;
};

struct destination_value {
    struct identity app;        /* the firewall_map destination */
    struct identity namespace;  /* owning namespace */
    __u32 contested;            /* 1 = two owners claim it: deny all */
    __u32 _pad;
};
```

Bun rebuilds it from scratch with the namespace and firewall maps (`sync_firewall_ebpf`):

- every backend in the merged service view: a local container address and port, or a remote node address and published host port;
- every backend in the replicated catalogue on any node, this one included, at its node address and published host port, which is the DNAT target another node's workload dials;
- port 0 (every port) of each local workload's container address, including jobs and delegated task containers.

An address two owners claim at once (a stale catalogue meeting a reused host port) becomes contested, and every namespaced caller is refused until the owners agree. The hooks look up the exact `(ip, port)` first, then `(ip, 0)`. A service's real addresses carry the service's identity, so one `allow_from` grant covers its VIP and its real addresses. A job's identity is of another kind, so it never equals a service's.

Traffic that never meets a socket hook (raw sockets, or a container dialling this node's address at a published host port, which the portmap DNAT forwards; the DNAT rule matches only destinations local to the node, so the same port on another node or an outside service is left alone) is checked again on the forward path by the `reliaburger_isolation` nftables table (`src/firewall/isolation.rs`). It holds each local workload address in a per-namespace set and drops a packet from one host veth to another workload's address unless the namespaces match, `allow_from` granted the pair, or the packet answers an allowed connection.

### Virtual IP Allocation: `VirtualIP`

```rust
use std::hash::{Hash, Hasher};
use siphasher::sip::SipHasher24;

/// A virtual IP deterministically derived from an app name.
/// The same app name always maps to the same VIP cluster-wide.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VirtualIP(pub std::net::Ipv4Addr);

impl VirtualIP {
    /// Derive a VIP from an app name. Deterministic: same name -> same VIP.
    /// Uses SipHash-2-4 with a fixed seed to distribute names across the
    /// 127.128.0.0/16 range (addresses 127.128.0.1 through 127.128.255.254).
    pub fn from_app_name(name: &str) -> Self {
        let mut hasher = SipHasher24::new_with_keys(0xDEAD_BEEF_CAFE_F00D, 0xBAAD_F00D_DEAD_BEEF);
        name.hash(&mut hasher);
        let hash = hasher.finish();

        // Map to range 1..=65534 (skip .0 network and .255.255 broadcast)
        let offset = (hash % 65534) as u32 + 1;
        let ip = 0x7F80_0000u32 | (offset & 0xFFFF); // 127.128.x.y
        VirtualIP(std::net::Ipv4Addr::from(ip))
    }
}
```

### Service Entry (Bun-Side Aggregate)

```rust
/// Full service state maintained by Bun in userspace.
/// Bun compiles this into the BPF map entries.
pub struct ServiceEntry {
    pub app_name: String,
    pub namespace: String,
    pub namespace_id: u32,
    pub app_id: u32,
    pub vip: VirtualIP,
    pub port: u16,                         // declared container port
    pub backends: Vec<BackendInstance>,
    pub firewall_allow_from: Option<Vec<String>>,  // None = namespace default
}

pub struct BackendInstance {
    pub instance_id: String,
    pub node_ip: std::net::Ipv4Addr,
    pub host_port: u16,
    pub healthy: bool,
    pub node_name: String,
    pub uptime: std::time::Duration,
}
```

---

## 5. Operations

### 5.1 DNS Interception Flow

The live rootful-runc path is:

1. Bun derives the node-side veth gateway, binds UDP and TCP port 53 there with `IP_FREEBIND`, and only then reports DNS ready.
2. Runc creates a per-instance `resolv.conf` naming that gateway and bind-mounts it read-only at `/etc/resolv.conf`. It never edits the shared image rootfs. The file carries `search <namespace>.internal internal` and `options ndots:2`, so Kubernetes-style `redis` (the caller's namespace) and `redis.default` resolve. Names under `.internal` with more labels than `<app>.<namespace>` get NXDOMAIN, not REFUSED, so resolvers keep walking the search list.
3. The C library sends its query to the gateway. Bun answers `.internal` from the latest service-map snapshot and forwards other private-source queries to the configured upstream resolver.
4. Unknown internal names stay local as NXDOMAIN. Public sources receive REFUSED for every name, so the responder can't become an open recursive resolver.
5. If either startup bind fails, Bun doesn't start the agent. If the serving task later exits, its supervisor cancels Bun and the reporting lease withdraws readiness.

DNS readiness, IPv4/IPv6 transport support and workload reachability are reported as placement capabilities. Once any node enables cluster DNS, a scheduling pass accepts only nodes that can prove the complete resolver path. Rootless runc, ProcessGrill and Apple Container are explicit unsupported combinations today.

The pseudocode below records the superseded cgroup-hook design. It is not the live flow.

**eBPF pseudocode for `onion_dns` (sendmsg hook):**

```c
SEC("cgroup/sendmsg4")
int onion_dns_sendmsg(struct bpf_sock_addr *ctx) {
    // Only intercept traffic to port 53 (DNS)
    if (ctx->user_port != bpf_htons(53))
        return 1;  // pass through

    // Read the DNS query from the socket buffer
    struct dns_header hdr;
    if (bpf_skb_load_bytes(ctx, 0, &hdr, sizeof(hdr)) < 0)
        return 1;  // can't parse, pass through

    // Extract the queried name from the DNS question section
    char qname[256] = {};
    int qname_len = parse_dns_qname(ctx, sizeof(struct dns_header), qname, sizeof(qname));
    if (qname_len <= 0)
        return 1;  // can't parse, pass through

    // Check for .internal suffix
    if (!ends_with_internal(qname, qname_len))
        return 1;  // not a .internal name, pass through to upstream DNS

    // Look up in dns_map
    struct dns_key key = {};
    __builtin_memcpy(key.name, qname, qname_len);
    normalize_to_lowercase(key.name);

    struct dns_value *val = bpf_map_lookup_elem(&dns_map, &key);
    if (!val)
        return 1;  // name not in service map, pass through

    // Store the response VIP in a per-CPU scratch map for the recvmsg hook
    __u64 cookie = bpf_get_socket_cookie(ctx);
    struct pending_dns_response resp = {
        .vip = val->vip,
        .query_id = hdr.id,
    };
    __builtin_memcpy(resp.qname, qname, qname_len);
    resp.qname_len = qname_len;

    bpf_map_update_elem(&dns_pending_map, &cookie, &resp, BPF_ANY);

    // Redirect the sendmsg to localhost so the query doesn't leave the node.
    // The recvmsg hook will synthesize the response.
    ctx->user_ip4 = bpf_htonl(0x7F000001);  // 127.0.0.1
    return 1;
}
```

**eBPF pseudocode for DNS response synthesis (recvmsg hook):**

```c
SEC("cgroup/recvmsg4")
int onion_dns_recvmsg(struct bpf_sock_addr *ctx) {
    __u64 cookie = bpf_get_socket_cookie(ctx);
    struct pending_dns_response *resp = bpf_map_lookup_elem(&dns_pending_map, &cookie);
    if (!resp)
        return 1;  // no pending interception, pass through

    // Synthesize a minimal DNS response:
    //   - Copy query ID from the original request
    //   - Set QR=1 (response), AA=1 (authoritative), RCODE=0 (no error)
    //   - One answer: A record with the virtual IP, TTL=0
    // Write the synthesized response into the receive buffer.

    struct dns_response_buf buf = {};
    int len = build_dns_a_response(
        resp->query_id,
        resp->qname, resp->qname_len,
        resp->vip,
        0,            // TTL = 0 (always re-resolve; map is always current)
        &buf
    );

    // Inject the response
    bpf_msg_push_data(ctx, 0, len, 0);
    bpf_msg_apply_bytes(ctx, len);
    write_response_bytes(ctx, &buf, len);

    // Clean up pending entry
    bpf_map_delete_elem(&dns_pending_map, &cookie);

    // Restore the apparent source to the original DNS server address
    // so the application sees a response "from" its configured nameserver
    ctx->user_ip4 = bpf_htonl(/* original nameserver IP */);

    return 1;
}
```

**Full flow from the application's perspective:**

```
1. App: getaddrinfo("redis.internal")
2. C library: constructs DNS A query, sendmsg() to 10.0.0.2:53 (nameserver)
3. Kernel: onion_dns_sendmsg fires
     - Detects port 53
     - Parses query: "redis.internal"
     - Matches .internal suffix
     - Looks up dns_map["redis.internal"] -> 127.128.0.3
     - Stores pending response, redirects to loopback
4. Kernel: onion_dns_recvmsg fires
     - Finds pending response for this socket
     - Synthesizes DNS A response: redis.internal -> 127.128.0.3, TTL=0
     - Injects into receive buffer
5. C library: receives DNS response, returns 127.128.0.3 to application
6. App: receives struct addrinfo with address 127.128.0.3

Total time: <1 microsecond (hash map lookup, no network I/O)
```

### 5.2 Connect Rewrite Flow

When the application calls `connect(127.128.0.3, 6379)`, the eBPF program intercepts the syscall before the kernel initiates the TCP handshake.

**eBPF pseudocode for `onion_connect`:**

```c
// Nothing to route to: send the connect to 127.0.0.1 port 0, where nothing
// can listen, so it fails with ECONNREFUSED (§5.5). Only a TCP socket: a UDP
// connect there would succeed and its datagrams vanish, so UDP is denied.
static int refuse(struct bpf_sock_addr *ctx) {
    if (ctx->type != SOCK_STREAM)
        return 0;                   // -EPERM at connect()
    ctx->user_ip4 = bpf_htonl(0x7F000001);
    ctx->user_port = 0;
    return 1;
}

SEC("cgroup/connect4")
int onion_connect(struct bpf_sock_addr *ctx) {
    __u32 dst_ip = bpf_ntohl(ctx->user_ip4);
    __u16 dst_port = bpf_ntohs(ctx->user_port);

    // Only intercept VIPs in the 127.128.0.0/16 range
    if ((dst_ip & 0xFFFF0000) != 0x7F800000)
        return 1;  // not a VIP, pass through

    // A lapsed view lease routes only to this node's own backends (§7.6)
    struct view_lease_value *lease = bpf_map_lookup_elem(&view_lease_map, &lease_key);
    int local_only = lease && lease->enforced == 1 &&
                     bpf_ktime_get_boot_ns() >= lease->expires_ns;

    // Look up the backend list for this (VIP, port)
    struct backend_key key = {
        .vip = ctx->user_ip4,       // keep network byte order
        .port = ctx->user_port,
        ._pad = 0,
    };

    struct backend_value *val = bpf_map_lookup_elem(&backend_map, &key);
    if (!val)  // no service holds this VIP and port, so no owner to check
        return source_namespace(bpf_get_current_cgroup_id())
                   ? 0            // -EPERM for any namespaced caller
                   : refuse(ctx); // ECONNREFUSED outside every namespace

    // --- Firewall check (before the backend count, so another namespace
    // can't tell an empty service from a full one) ---
    __u64 src_cgroup = bpf_get_current_cgroup_id();

    // Check namespace isolation (default policy: same namespace only)
    struct cgroup_ns_value *src_ns = bpf_map_lookup_elem(&cgroup_namespace_map, &src_cgroup);
    if (src_ns && src_ns->namespace_id != val->namespace_id) {
        // Cross-namespace connection. Check firewall_map for explicit allow.
        struct firewall_key fw_key = {
            .src_cgroup_id = src_cgroup,
            .dst_app_id = val->app_id,
            ._pad = 0,
        };
        struct firewall_value *fw = bpf_map_lookup_elem(&firewall_map, &fw_key);
        if (!fw || fw->action == 0)
            return 0;  // -EPERM: cross-namespace denied
    }

    // Check per-app firewall rules (allow_from)
    // If the destination app has allow_from rules, check if this source is allowed.
    // Convention: if dst_app_id has entries in firewall_map, then only explicitly
    // allowed sources can connect. We check for an allow entry.
    struct firewall_key fw_key = {
        .src_cgroup_id = src_cgroup,
        .dst_app_id = val->app_id,
        ._pad = 0,
    };
    struct firewall_value *fw = bpf_map_lookup_elem(&firewall_map, &fw_key);
    // If there's an explicit deny, refuse
    if (fw && fw->action == 0)
        return 0;  // -EPERM

    // --- Backend selection: round-robin among healthy backends ---
    __u32 selected_idx = 0;
    __u32 attempts = 0;
    int found = 0;
    int any_healthy = 0;

    #pragma unroll
    for (int i = 0; i < MAX_BACKENDS; i++) {
        if (attempts >= val->count)
            break;

        __u32 idx = __sync_fetch_and_add(&val->rr_index, 1) % val->count;

        if (idx < MAX_BACKENDS && val->backends[idx].healthy == 1)
            any_healthy = 1;
        if (idx < MAX_BACKENDS && val->backends[idx].healthy == 1 &&
            (!local_only || val->backends[idx].local == 1)) {
            selected_idx = idx;
            found = 1;
            break;
        }
        attempts++;
    }

    // val->count == 0 lands here too: no backend registered yet.
    if (!found)
        return any_healthy ? 0           // -EPERM: the lapsed lease rules them out
                           : refuse(ctx); // ECONNREFUSED: nothing to route to yet

    // Rewrite destination to the selected backend
    struct backend_endpoint *be = &val->backends[selected_idx];
    ctx->user_ip4 = be->host_ip;      // real node IP
    ctx->user_port = be->host_port;    // real host port

    return 1;  // proceed with connect() to the rewritten address
}
```

**Full flow from the application's perspective:**

```
1. App: connect(127.128.0.3, 6379)
2. Kernel: onion_connect fires
     - Detects VIP range (127.128.x.x)
     - Looks up backend_map[(127.128.0.3, 6379)]
     - Finds 2 backends: [{10.0.1.5:30891, healthy}, {10.0.1.7:31022, healthy}]
     - Checks firewall: source cgroup -> destination app_id (allowed)
     - Round-robin selects 10.0.1.5:30891
     - Rewrites ctx->user_ip4 = 10.0.1.5, ctx->user_port = 30891
3. Kernel: TCP SYN sent to 10.0.1.5:30891
4. App: connect() returns success, direct TCP connection established
5. App: sends and receives data at native TCP performance

Total added latency: 0 (rewrite happens before SYN; no extra hop)
```

### 5.3 Service Map Updates

Bun receives state changes from the reporting tree and translates them into BPF map operations. All map updates use `bpf_map_update_elem()` which is atomic at the entry level.

**New app deployed:**

```
1. Leader schedules app "redis" (port 6379) to node 10.0.1.5
2. Bun on 10.0.1.5 starts the container, allocates host port 30891
3. Bun on 10.0.1.5 reports: "redis instance running at 10.0.1.5:30891"
4. Reporting tree propagates to all nodes
5. Every Bun agent:
   a. Computes VIP: VirtualIP::from_app_name("redis") -> 127.128.0.3
   b. Writes dns_map: "redis.internal" -> 127.128.0.3
   c. Writes backend_map: (127.128.0.3, 6379) -> [{10.0.1.5:30891, healthy}]
   d. Writes cgroup_namespace_map entries for local containers
   e. Writes firewall_map entries if allow_from rules are configured
```

**Instance becomes unhealthy:**

```
1. Bun on 10.0.1.5 detects health check failure for redis-1
2. Bun on 10.0.1.5 reports: "redis-1 unhealthy"
3. Reporting tree propagates to all nodes
4. Every Bun agent:
   a. Reads current backend_map entry for (127.128.0.3, 6379)
   b. Sets backends[idx].healthy = 0 for the 10.0.1.5:30891 entry
   c. Writes updated entry atomically
5. Subsequent connect() calls skip the unhealthy backend
```

**Instance rescheduled to a different node:**

```
1. Old instance on 10.0.1.5 terminated
2. New instance on 10.0.1.9 started, allocated host port 29100
3. Reporting tree propagates both events
4. Every Bun agent:
   a. Removes 10.0.1.5:30891 from backend list
   b. Adds 10.0.1.9:29100 with healthy=1
   c. Writes updated entry atomically
```

**App deleted:**

```
1. Leader removes app "redis" from desired state
2. All instances are terminated
3. Every Bun agent:
   a. Deletes dns_map entry for "redis.internal"
   b. Deletes backend_map entry for (127.128.0.3, 6379)
   c. Cleans up related firewall_map entries
```

**Ready before routable:** a replica is `running` on its own node as soon as its health check passes, and that node routes to it at once. Every other node routes to it only after its report reaches the leader (sent early, since a replica that starts serving is news, #3374), the leader's next scheduler tick commits a catalogue with it, and the node's next placement poll installs that catalogue: up to about four seconds on the default timers, and five more when the early report is lost. `relish apply --wait` therefore counts a service ready only when every node that answers lists every running replica as a healthy backend in `GET /v1/resolve`, read through the entry node's relay. In consumer mode a node installs a view in the kernel before it swaps the userspace view `/v1/resolve` reads, so a backend listed healthy there is one its connect hook routes to. A node names its own backends by instance id and another node's by the catalogue's `node:address:port[:generation]` id; `onion::service_map::backend_is_instance` matches either to the instance a node reports (#2570). An entry node that predates relaying `v1/resolve` answers 404, and `--wait` then goes by the replicas alone and says so.

**How the catalogue is replicated:** In a cluster the leader rebuilds the endpoint catalogue from the reports on every scheduler tick and, when it differs from the committed one, commits a `PublishEndpoints` Raft entry carrying only the difference (#2438): each added or changed service in full (VIP, port, `allow_from` and every backend with its health flag and execution identity) and the qualified ids of the removed services. The entry is guarded by the publication generation the leader read. Apply builds the next catalogue from the committed one plus the changes, checks the whole result against retired nodes and retired executions, plans the withdrawals against the previous catalogue, and stores it. A change set that changes and removes the same service, or removes one the catalogue doesn't hold, is refused. One backend's health flipping therefore writes one service into the log, not the cluster's whole catalogue. Nodes never read the log for this; they read the committed catalogue, so the entry format doesn't change what they install.

**Publication failure handling:** A node refuses a whole catalogue generation only when the catalogue itself can't be trusted: a stale or rewritten generation, a VIP allocation that fails validation, or a collision with this node's local services. One app's ingress route is not the catalogue. A route whose TLS mode doesn't parse, or whose rate limit is zero or can't derive a burst, is left out of the routing table, logged with its namespace and app, and the rest of the generation installs as normal: every service's VIP, backends, DNS answer and every other route. Before 0.2.1 both cluster paths (the plain catalogue publication and the discovery-owning consumer view) turned that one bad route into a refusal of the generation, which froze discovery and ingress for every app in the cluster at the last good catalogue (#700). Config validation now refuses such an ingress at `relish apply` and `relish lint`, so skipping is the fallback for a spec that predates the check.

### 5.4 Virtual IP Allocation Algorithm

VIPs are deterministic: the same app name always produces the same VIP across every node in the cluster. This means there is no coordination required for VIP allocation -- every node independently computes the same mapping.

The algorithm:

1. Normalise the app name to lowercase.
2. Compute `SipHash-2-4(name)` with fixed seed keys.
3. Map `hash % 65534 + 1` to get an offset in the range `[1, 65534]`.
4. Construct the VIP as `127.128.{offset >> 8}.{offset & 0xFF}`.

**Collision handling:** SipHash collisions are possible but extremely unlikely for the expected number of apps (well under 65,534 in practice). If a collision occurs (two different app names hash to the same VIP), Bun detects it when writing the dns_map (the existing entry's name does not match the new name) and falls back to linear probing: it tries offset+1, offset+2, etc. until an unused VIP is found. The collision resolution is performed by the leader and the resolved VIP is distributed via the reporting tree, so all nodes converge on the same assignment.

### 5.5 Health-Aware Backend Selection

The `onion_connect` eBPF program selects backends using round-robin with health filtering:

1. Atomically increment `val->rr_index`.
2. Compute `candidate = rr_index % val->count`.
3. If `backends[candidate].healthy == 1`, select it.
4. Otherwise, try the next index. Repeat up to `val->count` times.
5. If no healthy backend is found after a full scan, the hook refuses the connection with `ECONNREFUSED` by rewriting it to `127.0.0.1` port 0. If healthy backends exist but a lapsed view lease rules them all out, it returns 0, which the kernel surfaces to `connect()` as `-EPERM`.

The refusal is a rewrite, not an errno, because returning 0 from a `cgroup/connect4` program always means `EPERM`, and `bpf_set_retval()`, which can choose another errno, needs Linux 5.18 where Onion supports 5.8 (§2). Nothing can listen on port 0, since binding it picks an ephemeral port, so the kernel answers the SYN with a reset. Before 0.3.5 the hook answered `EPERM` for an empty service, and clients started alongside a new one logged "Operation not permitted" until it had a routable backend (#2570).

Bun rewrites a service's whole `backend_map` entry on every update and full sync, and keeps the entry's `rr_index` when it does (`carry_round_robin` in `src/onion/ebpf/maps.rs`). Before #2454 each write reset it to 0, so a service whose entry was rewritten between connections sent nearly all of them to its first backend.

The health status of each backend is maintained by Bun based on the health check results reported through the reporting tree. Bun writes the `healthy` field directly into the BPF map entry. The eBPF program never performs health checks itself -- it only reads the pre-computed health status.

### 5.6 External Service Passthrough

The eBPF programs are designed to be invisible for non-cluster traffic:

- **DNS:** Only queries for names ending in `.internal` are answered locally. Bun's responder forwards all other DNS queries (`api.stripe.com`, `s3.amazonaws.com`, etc.) to the host's resolvers: the `nameserver` lines of `/etc/resolv.conf`, read at start, tried in order, skipping the responder's own address. `[dns] upstream` overrides them, and with no usable resolver Bun refuses to start. An upstream that timed out goes after the others for 10 s, so a dead first resolver costs one slow lookup, not every one. Forwards share 64 UDP slots and 64 TCP connections per node, and one source address holds at most 16 of either (SERVFAIL past that). A positive answer (NOERROR with records, not truncated, at most 1,232 bytes) is cached for its smallest TTL, capped at 30 s, up to 1,024 entries, keyed by name, type and the client's EDNS; negative answers aren't cached (#2384).
- **Connect:** Only connections to IPs in the `127.128.0.0/16` range are rewritten. Other `connect()` calls (to real IPs, to `127.0.0.1`, to external addresses) are never rewritten; a namespaced caller is refused one only when `destination_map` names another namespace's workload there, or its egress allowlist doesn't list it.

Because Reliaburger does not use an overlay network, containers have direct outbound access to external services via the host network stack, subject to the same hooks' egress allowlists. An allowlist always permits the node's DNS responder on port 53.

---

## 6. Configuration

Onion's configuration is part of the node-level and cluster-level TOML configuration.

### Cluster-level

There is **no `[service_discovery]` config section**. Onion's core sizing is fixed at compile time, not exposed as TOML. The values below are the constants as built today:

| Constant | Value | Where |
|----------|-------|-------|
| VIP range | `127.128.0.0/16` (`VIP_PREFIX 0x7F800000` / `VIP_MASK 0xFFFF0000`) | `ebpf/onion_common.h`, `src/onion/vip.rs` |
| Kernel backend pool per service and consumer | `MAX_BACKENDS = 32` | BPF `backend_value` struct |
| Services (map max entries) | `65534` (matches the /16) | BPF map definition |
| Firewall map max entries | `262144` | BPF map definition |

Expanding the VIP range or the kernel backend pool means changing the constant and recompiling (and, for the range, a rolling restart) — it is **not** a live cluster-config change today. A `[service_discovery]` section that would make these runtime-tunable is a possible future addition, not current behaviour.

### Node-level (`node.toml`)

```toml
[ebpf]
# Load and attach the eBPF programs at startup. Default: false.
enabled = true

# Load the object from this directory instead of the one embedded in the
# binary (development only). Default: unset, which uses the embedded object.
# program_dir = "target/ebpf"

# Cgroup v2 mount point the hooks attach to. Default: "/sys/fs/cgroup".
cgroup_path = "/sys/fs/cgroup"

# Seconds between sweeps that reconcile the kernel maps with live instances.
# 0 disables the sweep. Default: 60.
sweep_interval_secs = 60
```

The host port range Onion references for backend map entries is not an
`[ebpf]` key — it comes from the port allocator, configured under
`[network]`:

```toml
[network]
# Dynamic host port allocation range (default: start = 10000, end = 32767,
# end exclusive), below Linux's ephemeral range. Host-bound ports are skipped.
port_range = { start = 10000, end = 32767 }
```

### eBPF Program Files

Onion ships as pre-compiled eBPF object files (CO-RE, using BTF for portability):

```
onion_connect.bpf.o          # connect() rewrite and policy hooks
onion_connect_owned.bpf.o    # the same program, built for pinned maps owned by Bun
```

`build.rs` compiles both from `ebpf/onion_connect.bpf.c` and the binary embeds them; Bun loads one via the BPF syscall at startup. There is no DNS program: the abandoned `onion_dns.bpf.o` is no longer built.

---

## 7. Failure Modes

### 7.1 Stale Service Map When Bun Is Down

**Scenario:** Bun crashes or is restarted. The eBPF programs remain loaded in the kernel (they are pinned to the BPF filesystem at `/sys/fs/bpf/onion/`). The BPF maps retain their last-written state.

**Impact:** Running applications continue to resolve `.internal` names and connect to backends using the existing service map. No disruption for services whose backends have not changed.

**Risk:** If backends are rescheduled to different nodes/ports while Bun is down (e.g., the leader reschedules a failed app to another node), the stale map still points to old `host:port` addresses. New connections to recently-rescheduled backends will fail with `ECONNREFUSED` until Bun restarts and refreshes the map.

**Mitigation:** Bun prioritizes a full service map refresh on startup. It queries the reporting tree for current cluster state and writes all map entries before accepting any other work. The refresh window is typically <1 second for clusters with fewer than 5,000 services.

**Bound (cluster nodes):** the stale map's remote backends are honoured only while the node's view lease runs. Once it lapses, the connect hook refuses every backend on another node even though Bun isn't there to withdraw anything, and keeps routing to backends on this node, whose addresses nothing can reuse while Bun is down (§7.6). A Bun that restarts within the lease loses nothing; one that stays down longer cuts its node off from the rest of the cluster rather than risk routing to a reused address.

### 7.2 Kernel Version Incompatibility

**Scenario:** Bun starts on a node running kernel < 5.8, or a kernel without BTF or cgroup v2.

**Impact:** Bun cannot load the eBPF programs. Service discovery is not functional on this node.

**Behaviour:** Bun checks all three prerequisites (kernel version, BTF, cgroup v2) at startup. If any check fails, Bun exits with exit code 1 and a clear error message specifying which requirement is missing and how to resolve it. The node does not join the cluster -- a node without Onion cannot run workloads.

### 7.3 BPF Map Capacity Limits

**Scenario:** The number of distinct services exceeds the BPF map capacity (65,534), or a service has more backends than one consumer's kernel pool can hold (`MAX_BACKENDS = 32`).

**Impact for service limit:** `bpf_map_update_elem()` returns `-E2BIG`. Bun logs an error, fires an alert, and the new service is not discoverable via Onion.

**Behaviour for an oversized service:** The userspace catalogue retains every backend and publishes the complete view to DNS and ingress. Each node chooses a deterministic kernel pool of at most 32 backends, preferring healthy local endpoints and then healthy remote ones. Stable consumer node identity distributes remote choices across nodes; catalogue order does not choose the pool. A client using one node's kernel map reaches that selected pool, not every replica at once. An oversized service cannot make an unrelated service fail catalogue validation.

**Sizing:** The kernel array remains fixed at 32 entries; there is no runtime `max_backends_per_service` setting. Scaling beyond 32 retains the full catalogue without expanding that array. Changing the kernel pool or service map capacity requires updating the compile-time constants and rebuilding. It is not a live cluster-config change.

### 7.4 Backend Rescheduled While Bun Offline

This is the most significant failure mode. It combines 7.1 (stale map) with a real state change.

**Scenario:**

1. Bun on node X crashes.
2. While Bun is down, the leader reschedules app "api" from node Y (port 31000) to node Z (port 32000).
3. Other nodes' Bun agents update their maps. Node X's map still shows Y:31000.
4. An application on node X calls `connect()` to the api service.
5. The eBPF program rewrites to Y:31000, which no longer exists.
6. `connect()` fails with `ECONNREFUSED`.

**Mitigation:**

- Applications with retries and circuit breakers will survive the brief window.
- Bun performs a full map refresh on startup, prioritising this before other initialisation.
- The window is bounded by Bun's restart time (typically <5 seconds with systemd auto-restart).
- For critical services, run multiple replicas. If only one backend was rescheduled, the others remain valid.

### 7.5 eBPF Program Detach

**Scenario:** An operator or automated tool inadvertently detaches the eBPF programs (e.g., removing the pinned programs from `/sys/fs/bpf/onion/`).

**Impact:** DNS interception and connect rewriting stop. Applications see DNS resolution failures for `.internal` names and `ECONNREFUSED` for connections to VIPs.

**Mitigation:** Bun monitors the eBPF program attachment state via a periodic health check (every 5 seconds). If the programs are no longer attached, Bun reloads and reattaches them, then logs a warning. Recovery is automatic and takes <1 second.

### 7.6 A Node That Is Gone (View Leases)

**Scenario:** A node stops, loses power or is cut off by a partition. It was a registered *consumer* of the endpoint catalogue, so every withdrawal published after it went quiet names it as a node that must confirm, and every producer release waits for that confirmation. It never comes.

**Impact before view leases:** one stopped node froze every address release in the cluster. On a three-node laptop cluster, stopping node-3 left node-1's rolling deploy unable to retire its old instance for as long as node-3 stayed down (Z6.7).

**Why not simply stop waiting?** Because "silent" doesn't mean "not routing". A partitioned node, or one whose Bun has died but whose pinned eBPF programs are still attached, may keep sending connections to an address the cluster believes is free. Discharging it on silence alone trades a visible stall for invisible misrouting.

**Behaviour:** the node gives up its right to route before the leader gives up waiting for it. Two halves, deliberately independent (`src/onion/lease.rs`):

1. **The consumer's lease.** Just before each placement poll, the reconciler reads `CLOCK_BOOTTIME`. When the leader's answer has been *published* (kernel map, DNS, Wrapper), Bun extends its view lease to that reading plus `CONSUMER_VIEW_LEASE` (60 s). The lease lives in three places, and all three drop *remote* backends once it lapses while keeping *local* ones (backends of instances this node's own agent runs, marked by `BackendInstance::local` and the kernel's `backend_endpoint.local`): an atomic that Wrapper checks on every request (a lapsed lease serves only local backends, and answers 503 for a route with none), the agent loop, which installs the local part of its last publication in place of the whole (`fence_lapsed_view`; the durable publications stay as they are, because they record what the node may still expose) and restores the rest only from a fresh leader answer, and a one-entry `view_lease_map` that the connect hook checks before selecting a backend. The kernel copy is what makes the bound hold when Bun is dead: `bpf_ktime_get_boot_ns()` keeps advancing without anyone renewing it. A node without an entry (standalone, or a plaintext development cluster, which never registers as a consumer) is never fenced.
2. **The leader's patience.** The placement handler records, per consumer, when this leader last served it (`ConsumerContacts`, volatile, reset on every term change so a new leader counts silence from its own takeover). Each scheduling tick, `discharge_lapsed_consumers` proposes `DischargeEndpointConsumer` for a registered consumer only when both hold: this leader hasn't served it for `CONSUMER_DISCHARGE_AFTER` (lease + 20 s margin), and gossip doesn't list it as alive. Applying the entry removes the node from `endpoint_consumers` and from every pending withdrawal's consumer set; withdrawals whose set empties complete, and blocked producer releases confirm.

**What the lease guards against.** The hazard is routing to an address that another node released and reused after the leader discharged this one. Every address a backend entry names belongs to exactly one node's agent. A remote backend's `node_ip:host_port` is released by the node that owns it, once the leader confirms (and after a discharge the leader no longer waits for this node's receipt). A local backend names either a container address from this node's own `/23`, reserved in Bun's `network_leases` journal and reached through a `/32` host route to the instance's own veth, or `127.0.0.1:host_port` from this node's port allocator (process and rootless workloads). Nothing but this node's agent reserves or releases either. Another node whose name hashes to the same `/23` owns identical-looking addresses, but they sit behind *its* veths; container addresses are never routed between nodes, and cross-node traffic always goes to `node_ip:host_port`. So nothing on another node can make a local entry point somewhere new.

That leaves this node's own agent. Normally its receipt proves it stopped routing to a local backend before the leader confirms the release, but a discharged node's receipt is no longer awaited. So `confirm_producer_release` refuses on its own: while any retained publication this node made (every phase but `Withdrawn`) still names the instance as a local backend, the release is `ProducerReleasePending`. When the node isn't discharged, that condition is implied by its own receipt, so it never delays a release that would otherwise have gone through. A frozen Bun (SIGSTOP, a wedged loop) allocates and releases nothing, so the kernel's local entries stay correct for as long as it's frozen. If one of those containers dies meanwhile, its named network namespace, and with it the veth and the address, stays put until Bun tears it down, so connections are refused on this node rather than handed to anything else.

Two things the argument doesn't cover, neither of them new. A process that isn't Reliaburger's can bind a freed `127.0.0.1` host port; that was equally true inside the lease, and on a standalone node. And the Apple runtime's container addresses come from Apple's own allocator, not Bun's, so on macOS a local backend is safe only in the sense it always was: Bun withdraws it before it deletes the container. There's no kernel data path there, and Wrapper freezes with Bun. A Bun that restarts withdraws the whole recovered view before it launches or adopts anything.

**Safety argument.** Let `t_s` be the boot-clock time a consumer sent its last answered poll and `t_h` the leader's clock when it served that poll, recorded before it read the desired state. Causality gives `t_s ≤ t_h` in real time. The consumer stops routing to other nodes at `t_s + 60 s` (Wrapper and kernel check the clock directly; the agent shrinks the view within a tick). The leader discharges no earlier than `t_h + 80 s`. Clocks only need to agree on *rates*, not values: the 20 s margin absorbs rate drift over 80 s many times over, plus a late agent tick. The remaining cases:

- *A poll racing a discharge.* Serving a consumer and deciding to discharge it take the same lock. The handler records its contact before reading the registration; a discharge in flight makes the handler answer 503 for that node until the outcome is known. A discharge write that times out keeps its node refused until a no-op barrier write proves the log applied, so an entry that commits late can't strand a freshly renewed lease.
- *A leader change.* A new leader starts counting at its takeover, never earlier, so it waits at least as long as the old one would have. A deposed leader's discharge that commits in the new term is ordered before the new leader's first read (`ensure_linearizable` precedes serving), so the new leader sees the node unregistered and registers it again before serving it.
- *Suspend.* `CLOCK_BOOTTIME` counts suspended time, so a consumer VM that sleeps wakes with its lease expired. A leader that sleeps only waits longer.
- *The node comes back.* Its first poll registers it again. A restarted Bun withdraws the recovered view at startup (§ "Recovering after Bun dies" in the book) and publishes the answer from scratch. A Bun that lived through the partition holds only its local view, and the answer replaces that in place, even when it's the same catalogue generation it last published: that catalogue is current, so every remote address in it is live. Receipts it still holds for discharged generations are acknowledged as no-ops.
- *Wedged but gossiping.* A node whose agent can't poll but whose gossip still answers is never discharged: it may be alive enough to route. Releases wait, as before, until an operator decommissions it.

**Cost:** a node that can't hear from any leader for 60 s stops routing to other nodes until one answers. Calls that a local replica can serve keep working, so a service with a replica on every node (a daemon set, or enough replicas) rides out a council outage; a call whose only backends are elsewhere fails with `EPERM` from `connect()` or 503 from Wrapper. A Bun that restarts during the outage withdraws everything, local backends included, and routes nothing until a leader answers, because it can't prove what it published before it died. Local instances that crash can't restart either, since releasing their old addresses needs the leader. Routing to a reused address would be worse than all of these.

**Rollouts:** a rolling deploy no longer fails when the old instance's release is still waiting. After a short patience the worker hands the stopped, withdrawn instance to the agent loop (`deferred_retirements`), which keeps asking the leader each tick, and the rollout finishes. The retained instance no longer counts as one of the app's existing instances, so a later rollout can't retire it twice or mistake the replacements for surplus.

### 7.7 Delete, Then Apply Straight Back (Two Incarnations of One Service)

**Scenario:** `relish delete` withdraws a service, and its VIP stays reserved in the withdrawal ledger until every consumer confirms. `relish apply` before then gets the same service a *different* VIP (`reconcile_reserving`, § 5.4). A node whose old replica is stopped but still waiting for its producer release now holds a local reservation and a journal entry for the old VIP, and receives a deploy for the same service under the new one.

**Property:** an address is released, and an allocation retired, only on proof about that exact allocation: the live entry keeps the original VIP and port and no longer names the backend (`authorise_local_discovery_release`), and for the allocation itself names no backend at all (`retire_discovery_service`). An entry under another VIP proves nothing about the original, which may still route to the address. The journal enforces the matching rule: one allocation per service, and it can't change VIP or port until the original has reached `Withdrawn` and been removed (`validate_transition`). That's what keeps the journal a superset of everything that might be exposed after a crash.

**Failure before 0.2.5 (#1500):** the deploy ran as a rollout over the stopped replicas, and the rollout's final registration under the new VIP broke that rule. On 0.2.0 the agent's `service_map` had already moved to the new VIP when the journal refused, so every retirement failed with "original service withdrawal is unproven" until Bun restarted. From 0.2.4 (#1336) the map stays put, and the rollout fails with "original service allocation has not retired" on every retry instead.

**Resolution:** the two incarnations never overlap on a node. `begin_deploy` calls `superseded_target`, which compares the node's reservation with the latest committed catalogue. If the VIP or port differs and instances of the app remain, the deploy is refused and a `StopPurpose::Retire` stop starts. The reconciler retries the deploy under its backoff, each attempt restarting a retirement that's still waiting, and once it has finished the deploy is a fresh one under the new allocation. Neither check changed, nor did the journal's format.

**Cost:** the new incarnation starts here only after the old one's release is confirmed, normally a few seconds, or a lapsed consumer's lease plus margin (§ 7.6) if a node is gone. Replicas on other nodes aren't held up. A changed `port` takes the same path, so it restarts the app's replicas on an enrolled cluster, where the journal would otherwise refuse the rollout outright.

**Diagnosis:** from 0.2.6 each refusal names which part of the proof failed: the service map no longer holds the service, holds it under another VIP or port, still lists this instance as a backend, or (for the allocation) still lists backends. The evaluation's output couldn't tell those apart. On three real runc nodes running 0.2.5, 30 delete-and-reapply cycles all converged ([#1500](https://github.com/reliaburger/reliaburger/issues/1500#issuecomment-6607021587)).

**Not covered:** a node that never sees the delete, because its assignment comes back unchanged between two polls, gets no deploy. Its replica keeps running under the old reservation until the next change to the app, which then goes through this path. This is the intended behaviour ([#1549](https://github.com/reliaburger/reliaburger/issues/1549)): the bound image digest is part of the spec, so the kept replica runs the bytes the apply asked for, and the manual tells operators to wait for the instances to go when they need fresh processes. Standalone nodes and clusters without durable discovery have no catalogue to compare with, and no journal to refuse.

---

## 8. Security Considerations

### 8.1 eBPF Program Verification

All eBPF programs are verified by the kernel's in-kernel BPF verifier before loading. The verifier guarantees:

- No out-of-bounds memory access.
- No unbounded loops (all loops must have a provable upper bound).
- No use of uninitialized data.
- No access to kernel memory outside of explicitly permitted map data.
- The program terminates within a bounded number of instructions.

Onion's eBPF programs are compiled with `clang -O2 -target bpf` and designed to pass the verifier on kernel 5.8+. The programs are statically compiled and shipped as part of the `reliaburger` binary -- they are not dynamically generated, which eliminates injection risk.

### 8.2 Namespace Isolation Enforcement

Namespace isolation is the default security posture: apps in different namespaces cannot communicate unless an explicit `allow_from` rule grants access.

**Enforcement mechanism:**

1. When Bun starts a container, it records the container's cgroup ID and namespace ID in `cgroup_namespace_map`.
2. When `onion_connect` intercepts a `connect()` to a VIP, it:
   a. Looks up the source cgroup ID in `cgroup_namespace_map` to find the source namespace.
   b. Compares the source namespace ID with the destination's `namespace_id` (stored in `backend_value`).
   c. If they differ, looks up `(src_cgroup_id, dst_app_id)` in `firewall_map`.
   d. If no explicit allow entry exists, the hook returns 0, surfaced to `connect()` as `-EPERM`.

3. The enforcement happens at the source, before any packet is created. Cross-namespace connections are blocked even for same-node traffic.

This source-side enforcement model has a critical advantage over network-level policies: there is no window between container start and rule installation. The eBPF program identifies callers by cgroup ID (assigned at container creation), not by ephemeral source ports.

### 8.3 Cross-Namespace Blocking

By default, all cross-namespace connections are denied. To allow specific cross-namespace communication:

```toml
[app.payment-service]
namespace = "billing"

[app.payment-service.firewall]
allow_from = ["production/api"]   # allow the api app from the production namespace
```

When Bun processes this configuration, it writes a `firewall_map` entry:

```
key:   { src_cgroup_id: <cgroup of production/api>, dst_app_id: <payment-service id> }
value: { action: 1 }   // ALLOW
```

For apps with `allow_from` rules, Bun also writes entries for same-namespace callers that are explicitly listed. Apps without a `firewall` block accept connections from any app in the same namespace (the default namespace isolation rule handles this implicitly in the eBPF program via the namespace ID comparison).

### 8.4 BPF Filesystem Pinning

eBPF programs and maps are pinned to the BPF filesystem at `/sys/fs/bpf/onion/`:

```
/sys/fs/bpf/onion/
    dns_sendmsg        # pinned DNS interception program
    dns_recvmsg        # pinned DNS response program
    connect            # pinned connect rewrite program
    dns_map            # pinned DNS map
    backend_map        # pinned backend map
    firewall_map       # pinned firewall map
    cgroup_ns_map      # pinned cgroup-to-namespace map
    dns_pending_map    # pinned DNS pending response map
```

Pinning ensures the programs and maps persist across Bun restarts. Bun checks for existing pinned programs at startup and reuses them (updating maps only) rather than reloading from scratch. This means a Bun restart causes zero disruption to in-flight service discovery.

### 8.5 Privilege Requirements

Loading eBPF programs requires `CAP_BPF` and `CAP_NET_ADMIN` capabilities. Bun runs as root on each node (consistent with its role as the node agent managing containers, cgroups, namespaces, and network configuration). The eBPF programs themselves run in the kernel with the permissions of the BPF subsystem -- they cannot escalate beyond what the verifier allows.

---

## 9. Performance

### 9.1 DNS Resolution Latency

Traditional DNS resolution requires a network round trip to a DNS server process (CoreDNS, Consul DNS), typically adding 0.5-5ms depending on load and whether the resolver is local or remote.

Onion DNS resolution is a BPF hash map lookup in kernel memory. Measured latency: **<1 microsecond** (sub-us). There is no network I/O, no context switch to a DNS server process, no UDP packet construction, and no resolver cache to warm. The first query is as fast as the millionth.

### 9.2 Connect Rewrite Latency

Traditional proxy-based service discovery (kube-proxy/iptables, Envoy sidecar, linkerd-proxy) adds 0.1-1ms per connection in the data path due to userspace proxy overhead, connection splicing, or iptables rule traversal.

Onion connect rewrite is a BPF hash map lookup and a field rewrite on the `struct bpf_sock_addr` context. The rewrite happens before the kernel initiates the TCP handshake. **Zero additional data-path latency.** After the rewrite, the TCP connection is direct between the application and the backend -- there is no proxy process forwarding bytes.

### 9.3 Memory Usage

| Component | Memory |
|-----------|--------|
| `dns_map` (5,000 services) | ~1.3 MB (256+4 bytes/entry) |
| `backend_map` (5,000 services, avg 4 backends) | ~3.2 MB (8+648 bytes/entry) |
| `firewall_map` (50,000 rules) | ~1.0 MB (16+4 bytes/entry) |
| `cgroup_namespace_map` (500 local containers) | ~6 KB |
| `cgroup_source_map` (500 local tasks) | ~6 KB |
| eBPF program instructions | ~20 KB |
| **Total** | **<6 MB for 5,000 services** |

For comparison, a single Envoy sidecar proxy process typically consumes 50-200 MB of RSS memory. A per-node kube-proxy instance with 5,000 services in iptables mode generates tens of thousands of iptables rules consuming 100+ MB of kernel memory and adding O(n) rule traversal time.

### 9.4 Comparison vs. Proxy Approach

| Metric | kube-proxy (iptables) | Envoy sidecar | Onion eBPF |
|--------|----------------------|---------------|------------|
| DNS resolution | 0.5-5ms (CoreDNS) | 0.5-5ms (CoreDNS) | <1us (BPF map) |
| Per-connection latency | 0.1-0.5ms (iptables traversal) | 0.2-1ms (userspace proxy) | 0 (kernel rewrite) |
| Memory per node | 100+ MB (iptables rules) | 50-200MB per sidecar | <6 MB (BPF maps) |
| Failure mode | kube-proxy crash = stale rules | Envoy crash = broken connections | Bun crash = stale map, connections continue until the view lease lapses (§7.6) |
| Listening ports | 1+ per service | 1 per sidecar | 0 |
| Configuration | kube-proxy + CoreDNS config | Envoy xDS + CoreDNS | None (Bun manages automatically) |
| Rule update time | O(n) iptables reprogramming | Seconds (xDS push) | Microseconds (BPF map update) |

### 9.5 Scalability

- **Per-service overhead:** One `dns_map` entry (260 bytes) + one `backend_map` entry (656 bytes) = ~916 bytes per service. At 65,534 services (max /16 range), total map memory is ~60 MB.
- **Map update rate:** BPF map updates take ~1 microsecond each. Bun can apply 1,000,000 map updates per second, far exceeding the rate of state changes in the reporting tree.
- **eBPF program complexity:** Both programs are O(1) per invocation (hash map lookups). There is no O(n) rule traversal, unlike iptables.

---

## 10. Testing Strategy

### 10.1 eBPF Program Unit Testing

The eBPF programs are tested using the BPF test infrastructure (`BPF_PROG_TEST_RUN`), which allows running eBPF programs against synthetic input contexts without requiring real network traffic.

**DNS interception tests:**

- Query for a `.internal` name present in `dns_map` returns the correct VIP.
- Query for a `.internal` name not present passes through.
- Query for a non-`.internal` name passes through regardless of map contents.
- Malformed DNS queries (truncated, invalid label lengths) pass through without crash.
- DNS query for name at exactly 255 characters (max length).
- Case-insensitive matching: `Redis.Internal` matches `redis.internal`.

**Connect rewrite tests:**

- `connect()` to a VIP with healthy backends rewrites to a valid backend.
- `connect()` to a VIP with no backends, or only unhealthy ones, returns `-ECONNREFUSED`, over IPv4 and v4-mapped IPv6.
- `connect()` to a VIP not in `backend_map` returns `-ECONNREFUSED` outside every namespace, and `-EPERM` from a namespaced caller, on any port of another namespace's VIP included.
- A UDP `connect()` to a VIP with nothing to route to returns `-EPERM`.
- `connect()` from another namespace to a service with no backends returns `-EPERM`.
- `connect()` to a non-VIP address passes through untouched.
- Round-robin distributes across healthy backends evenly.
- Backends marked `healthy=0` are never selected.
- Firewall deny prevents cross-namespace connection.
- Firewall allow permits explicit cross-namespace connection.

### 10.2 Service Map Consistency Testing

Integration tests that verify Bun correctly maintains the BPF maps:

- Deploy an app, verify `dns_map` and `backend_map` entries appear on all nodes.
- Scale an app up, verify new backends are added to `backend_map`.
- Scale an app down, verify removed backends are deleted.
- Fail a health check, verify `healthy` is set to 0.
- Recover a health check, verify `healthy` is set back to 1.
- Delete an app, verify all map entries are cleaned up.
- Deploy two apps with colliding VIPs (forced via test harness), verify collision resolution.

### 10.3 Failover Testing

- Kill Bun on a node. Verify existing connections continue working. Verify new connections to unchanged backends succeed. Verify connections to recently-rescheduled backends fail until Bun restarts.
- Kill Bun, reschedule a backend, restart Bun. Measure the time from Bun start to map refresh completion.
- Detach eBPF programs manually. Verify Bun detects and reattaches within 5 seconds.
- Fill BPF maps to capacity. Verify Bun logs errors and fires alerts. Verify existing services continue working.

### 10.4 End-to-End Testing

- From inside a container, `dig redis.internal` returns the correct VIP.
- From inside a container, `curl http://web.internal:8080/` reaches a healthy web backend.
- From inside a container in namespace A, connecting to a service in namespace B is refused.
- From inside a container in namespace A with explicit `allow_from`, connecting to a service in namespace B succeeds.
- `relish resolve redis` shows the correct VIP, backends, and health status.
- `relish resolve --all` lists all services.

---

## 11. Prior Art

### Kubernetes: kube-proxy + CoreDNS

Kubernetes uses a two-component approach: CoreDNS resolves service names to ClusterIPs (virtual IPs), and kube-proxy programs iptables/IPVS rules to forward traffic from ClusterIPs to backend pods.

- **CoreDNS** ([architecture](https://coredns.io/manual/toc/)): A standalone DNS server process running as a Deployment in the cluster. It watches the Kubernetes API for Service objects and serves DNS records. Every DNS resolution requires a UDP round trip to the CoreDNS pods, adding 0.5-5ms latency and creating a single point of failure (mitigated by running multiple replicas and node-local DNS caching via NodeLocal DNSCache).
- **kube-proxy** ([design doc](https://github.com/kubernetes/design-proposals-archive/blob/main/network/services-networking.md)): Runs on every node. In iptables mode, it programs thousands of iptables rules to DNAT ClusterIP traffic to backend pod IPs. In IPVS mode, it uses the IPVS kernel module for more efficient load balancing. Rule update time is O(n) for iptables mode and degrades significantly at scale (>5,000 services).

**What Onion borrows:** The concept of virtual IPs (ClusterIPs in Kubernetes) for service-level addressing. The concept of per-node backends lists for load balancing.

**What Onion does differently:** Integrates a per-node DNS responder into Bun instead of operating a separate clustered DNS deployment. It eliminates iptables/IPVS for service connections (eBPF connect rewrite vs. packet-level DNAT) and eliminates the proxy process from the data path. Service map updates are BPF map writes rather than whole-rule-set reprogramming.

### Cilium (eBPF)

Cilium ([eBPF documentation](https://docs.cilium.io/en/stable/bpf/)) is the closest prior art. It uses eBPF extensively for networking, security, and observability in Kubernetes clusters.

- **Cilium's eBPF service load balancing** replaces kube-proxy with eBPF programs that intercept packets at the TC (traffic control) or XDP (eXpress Data Path) layer. This is packet-level interception, not socket-level.
- **Cilium's socket-level LB** (more recent) provides `connect()`-level interception similar to Onion, but sits within the broader Cilium architecture that also includes an overlay network (VXLAN/Geneve), a full CNI plugin, and integration with Kubernetes NetworkPolicy, Hubble observability, and Envoy for L7 policy.

**What Onion borrows from Cilium:** The fundamental insight that eBPF can replace proxy processes for service discovery. The use of `BPF_CGROUP_INET4_CONNECT` for socket-level load balancing. The use of BPF hash maps for O(1) service lookups. The use of cgroup IDs for workload identification.

**What Onion does differently:**

- **Socket-level production data plane.** Onion's shipped connection steering uses cgroup socket hooks, not TC or XDP, so it avoids per-packet NAT state. The TC DNS implementation under `poc/dns-tc/` is feasibility evidence and a possible measured fast path, not a loaded production programme.
- **No overlay network.** Cilium typically manages a full CNI with VXLAN/Geneve tunneling or native routing. Onion operates on top of Reliaburger's overlay-free architecture (direct host port mapping). This eliminates tunnel encapsulation overhead and MTU issues.
- **No proxy at all.** Cilium integrates Envoy for L7 policy enforcement. Onion has no proxy component -- all policy enforcement happens in the eBPF connect hook.
- **Integrated userspace DNS, not a policy proxy.** Bun parses and answers the small authoritative `.internal` zone, and forwards other names. It doesn't use DNS responses to maintain FQDN firewall policy.
- **Single-purpose, minimal scope.** Cilium is a full networking stack (CNI, network policy, observability, service mesh, gateway API). Onion is only service discovery and namespace-level firewall enforcement. This dramatically reduces complexity and attack surface.

### Consul Connect

HashiCorp Consul Connect provides service discovery via DNS or HTTP API, with optional mTLS via sidecar proxies (Envoy). Consul's DNS interface requires a Consul agent running on each node, adding process overhead. The sidecar proxy model adds per-connection latency. Consul Connect's architecture is fundamentally proxy-based.

**What Onion borrows:** The principle that service discovery should be transparent to applications (no SDK required).

**What Onion does differently:** The existing Bun node agent owns DNS rather than adding another agent or clustered service. There is no sidecar proxy (connect rewrite vs. Envoy proxy), and the reporting tree plus BPF maps replace Consul's Serf catalogue.

### Envoy / Istio

Istio uses Envoy sidecar proxies injected into every pod. All inbound and outbound traffic is redirected through the proxy via iptables rules. Envoy performs service discovery (via xDS API from the Istio control plane), load balancing, mTLS, retries, and observability.

**What Onion borrows:** Nothing directly. Istio's sidecar model is the architectural opposite of Onion's approach.

**What Onion does differently:** Eliminates the entire sidecar proxy. Eliminates iptables traffic redirection. Eliminates per-connection userspace proxy overhead (0.2-1ms per connection). Eliminates per-pod memory overhead (50-200MB per Envoy instance). Trades L7 feature richness (retries, circuit breaking, header manipulation) for zero-overhead L4 service discovery. L7 features, if needed, are the application's responsibility or are provided by the Wrapper ingress layer for external traffic.

---

## 12. Libraries & Dependencies

### eBPF Rust Ecosystem

The eBPF programs are written in C (required for the BPF compiler toolchain) and compiled to BPF bytecode with `clang`. The Rust side (Bun) needs a library to load programs, attach them to hooks, and read/write BPF maps.

### aya vs. libbpf-rs

| Criterion | [aya](https://github.com/aya-rs/aya) | [libbpf-rs](https://github.com/libbpf/libbpf-rs) |
|-----------|-----|-----------|
| **Approach** | Pure Rust, no C dependencies | Rust bindings to libbpf (C library) |
| **Build dependencies** | None (no libelf, no zlib) | Requires libelf, zlib; links libbpf statically |
| **CO-RE support** | Yes (via BTF) | Yes (via libbpf's CO-RE) |
| **Map operations** | Type-safe Rust API | C-style API with Rust wrappers |
| **Program types** | Comprehensive (cgroup/connect4, cgroup/sendmsg4, etc.) | Comprehensive (inherits from libbpf) |
| **Maturity** | Active development, production use at Cloudflare and others | Stable, backed by libbpf's broad adoption |
| **Single binary** | Easier (no C library to link) | Requires static linking of libbpf |
| **aya-bpf** | Write eBPF programs in Rust (experimental) | N/A (C programs only) |
| **Error messages** | Rust-native, clear | Maps to libbpf C errors, sometimes opaque |

**Recommendation: aya.**

Reliaburger ships as a single static binary. aya's pure-Rust approach eliminates the libelf/zlib build dependencies and simplifies cross-compilation. aya's type-safe map API reduces the risk of key/value size mismatches. aya supports all the BPF program types and map types Onion needs (`CgroupSockAddr` for connect4 and sendmsg4, `HashMap` for all maps).

The eBPF programs themselves are written in C (not aya-bpf/Rust) because the C BPF toolchain is more mature and the verifier behaviour with C-compiled programs is better understood. aya loads the pre-compiled `.bpf.o` object files.

### Additional Crates

| Crate | Purpose |
|-------|---------|
| `aya` | eBPF program loading, map operations, program attachment |
| `libc` | BPF syscall wrappers (`SYS_bpf`) for any operations not covered by aya |
| `siphasher` | SipHash-2-4 for deterministic VIP allocation |
| `nix` | Cgroup operations, namespace manipulation |

---

## 13. Open Questions

### 13.1 UDP Service Discovery

The current design focuses on TCP (`connect()` interception). For UDP services:

- **Connected UDP sockets** (`connect()` + `send()`) are handled by the same `onion_connect` hook.
- **Unconnected UDP sockets** (`sendto()` / `sendmsg()` with a destination address) require the `BPF_CGROUP_UDP4_SENDMSG` hook (already used for DNS interception). The same program must also handle service discovery for non-DNS UDP traffic to VIPs.
- **Question:** Should Onion intercept `sendmsg()` calls to VIP addresses on non-53 ports and rewrite the destination to a real backend? This would cover unconnected UDP sockets (e.g., statsd, syslog, game servers). The eBPF sendmsg hook supports this, but the recvmsg path (receiving responses from the rewritten backend) requires additional tracking to map response packets back to the original VIP.
- **Current position:** the `sendmsg4`/`sendmsg6` hooks **are** loaded and attached today, but only for **egress-firewall enforcement** — they do not rewrite unconnected UDP to a backend VIP. TCP `connect()` remains the priority for service discovery; connected UDP sockets work automatically via the `connect()` rewrite. Unconnected-UDP-to-VIP *load-balancing* is the deferred piece, not the hook itself.

### 13.2 IPv6 Support

IPv6 is split: the **firewall/egress** hooks (`connect6`, `sendmsg6`) ship and are attached by the loader today, but **VIP service discovery** (the `127.128.0.0/16` rewrite) has IPv4 VIPs only. `connect6` rewrites a v4-mapped VIP (`::ffff:127.128.x.y`), so dual-stack sockets reach services (#2460); there are no IPv6 VIPs.

- **Question:** When is IPv6 *service discovery* needed? An IPv6 VIP data plane would require rewrite logic in the already-attached `connect6` program and a VIP range within the IPv6 loopback/ULA space (`::1/128` is a single address; an alternative like `fd00::/8` could be used).
- **Current position:** IPv6 egress-policy enforcement is shipped; IPv6 VIP load-balancing is deferred. IPv4 service discovery covers the vast majority of use cases, and host-to-host communication can use IPv6 independently.

### 13.3 BPF Map Size Limits

- **Question:** Is 65,534 services (matching the /16 VIP range) sufficient? How many clusters will approach this limit?
- **Analysis:** 65,534 unique app names is a very large number. Most clusters run hundreds to low thousands of distinct services. The limit can be raised to ~4 million by expanding the VIP range to /10, but this requires a rolling restart.
- **Question:** Is a 32-backend kernel pool per service and consumer sufficient? The catalogue can hold larger services, but a client on one node reaches only its selected pool.
- **Option A:** Increase `MAX_BACKENDS` to 64 or 128. Cost: larger `backend_value` struct (each additional slot costs 8 bytes in the map).
- **Option B:** Use a BPF array-of-maps or hash-of-maps to support variable-length backend lists. Cost: additional BPF map indirection, more complex eBPF program logic.
- **Current position:** Keep the complete catalogue and bounded deterministic pools of 32 per consumer, without changing the BPF ABI. Healthy/local preference and stable consumer identity choose those pools. Expanding the array or introducing another map structure remains a future kernel dataplane change, rather than a limit on the catalogue or replica count.

### 13.4 Multi-Port Services

- **Question:** How are services that expose multiple ports handled? For example, a service with both an HTTP port (8080) and a gRPC port (9090).
- **Current design:** Each `(VIP, port)` pair is a separate `backend_map` entry. A multi-port service has the same VIP but multiple entries in `backend_map`, one per declared port. The DNS name resolves to the same VIP; the port in the `connect()` call determines which backend list is consulted.
- **This is consistent with the whitepaper:** apps declare a single `port` in the TOML config. Multi-port apps would need multiple app declarations or an extension to the app spec.

### 13.5 Graceful Backend Removal

- **Question:** When a backend is removed from the map (app termination, rolling deploy), in-flight connections to that backend are not affected (they are established TCP connections). But what about connections that are in the DNS-resolved-but-not-yet-connected state? An application might resolve `redis.internal` to a VIP, then call `connect()` 100ms later. If the backend list changed in between, the application gets a different backend -- which is correct behaviour. But should we support connection draining (keeping the old backend in the map with a "draining" flag so new connections are not routed to it, but existing connections are not broken)?
- **Current position:** No draining state in the eBPF layer. Backend removal is immediate. The brief window between map update and application retry is acceptable for most workloads. Connection draining is handled at the application level or by the Wrapper ingress layer for external traffic.
