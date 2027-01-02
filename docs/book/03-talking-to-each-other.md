# Talking to Each Other

In Chapter 2, our containers found friends — nodes gossip, elect a council, and the scheduler places workloads across the cluster. But every container still shares the host's network stack. That's like putting everyone in the same room and hoping they don't shout over each other.

Phase 3 gives each container its own private network, its own IP address, and a way for other containers to find it. By the end of this chapter, our containers will talk to each other across the cluster without knowing (or caring) where anyone physically lives.

We'll do this in three steps. First, per-container network namespaces — giving every container its own network stack. Then Onion, our eBPF-based service discovery that lets containers find each other by name. And finally Wrapper, the ingress proxy that routes external traffic into the cluster.

Let's start with the plumbing.

## Per-Container Network Namespaces

### Why containers need their own network

Up to now, ProcessGrill runs everything on the host's network and RuncGrill creates a new network namespace but does nothing to configure it. That means containers either share the host (convenient but chaotic) or get an empty namespace with no connectivity (useless).

What we want is simple: every container gets its own IP address. The host can reach the container, and the container can reach the outside world. We use Linux network namespaces and virtual Ethernet (veth) pairs to make this happen.

### The architecture

```
Host namespace                    Container namespace (per container)
┌─────────────────┐              ┌─────────────────┐
│                 │   veth pair  │                 │
│  veth-{id}-h ←──────────────────→ eth0          │
│  10.x.y.1/23    │              │  10.x.y.C/23    │
│                 │              │                 │
│  nftables DNAT  │              │  default route  │
│  host:P → C:P   │              │  → 10.x.y.1     │
└─────────────────┘              └─────────────────┘
```

Each node gets a `/23` subnet from the `10.0.0.0/8` private range. A /23 gives 510 usable host addresses (enough for 500 containers per node), and we have room for 32,768 /23 blocks in the /8 space (enough for 10k+ nodes). Node N's block starts at `10.{(N*2) >> 8}.{(N*2) & 0xFF}.0/23`. So node 0 gets `10.0.0.0/23`, node 1 gets `10.0.2.0/23`, and node 5000 gets `10.39.16.0/23`.

Why /23 and not /24? A /24 only has 254 usable addresses. In a busy cluster, 500 pods on a single node isn't unusual. A /23 doubles that to 510, which covers the target with a bit of headroom.

The gateway sits at the first usable address in the block, and containers start at gateway + 1. A veth pair — think of it as a virtual cable with a plug on each end — connects the container to the host. One end (`eth0`) lives inside the container's namespace, the other (`veth-{id}-h`) lives on the host. Linux limits interface names to 15 bytes. Short IDs keep that readable form; long IDs use `veth-` plus a stable hash of the *whole* instance ID. Simply cutting off byte 16 looks harmless until `very-long-app-0` and `very-long-app-1` both become the same interface. The two-workload DNS acceptance test found that one.

### Three strategies for three runtimes

Not every runtime needs the same approach:

**RuncGrill (root mode):** Full namespace isolation. We create the namespace, set up the veth pair, assign IPs, configure the default route, and use nftables for port mapping. This is the real deal.

**RuncGrill (rootless mode):** Uses `slirp4netns`, the same tool Podman relies on. It creates a TAP device inside the user namespace with a userspace TCP/IP stack. No root needed. Port forwarding goes through its API socket.

**AppleContainerGrill (macOS):** Apple Container already runs each container in a lightweight VM with its own vmnet interface, so the network isolation would be free. We say "would" because Bun refuses `--runtime apple` and has since 0.1.0 (#367): on a Mac you run the managed Linux VM that `relish setup --quickstart` builds, and runc inside it. The code below is still in the tree, but no running node takes this path.

**ProcessGrill:** No network isolation. Processes share the host network. This is the cross-platform dev/test fallback.

### Network namespaces in Rust

Here's the core struct that tracks a container's network resources:

```rust
pub struct ContainerNetwork {
    pub namespace_path: PathBuf,   // /var/run/netns/{instance_id}
    pub container_ip: Ipv4Addr,    // 10.0.N.C
    pub gateway_ip: Ipv4Addr,      // 10.0.N.1
    pub host_veth: String,         // veth-{id}-h
    pub container_veth: String,    // eth0
    pub rootless: bool,            // true = Rust proxy, false = nftables
}
```

Setting up the network is a sequence of `ip` commands. We could use the `netlink` interface directly (that's what `ip` does under the hood), but these are one-time setup operations, not hot path. Shelling out to `ip` means we can debug with `ip netns list` and `ip link show` — much easier than inspecting raw netlink messages.

The sequence:

1. Create the namespace: `ip netns add rb-{instance_id}`
2. Create the veth pair, with the container's end made straight inside the namespace: `ip link add veth-{id}-h type veth peer name eth0 netns rb-{instance_id}`
3. Assign IPs to both ends
4. Bring everything up
5. Set the default route inside the namespace to point at the gateway
6. Make sure the node's `reliaburger` nftables table exists, with its masquerade rule (more on that below)
7. Enable IP forwarding on the host
8. Accept the containers' traffic in the host's iptables FORWARD chain, because Docker and ufw set its policy to DROP (chapter 9 has the story)

Those steps used to be fourteen separate `ip` commands. Since 0.4.1 the host's half of the first five is one `ip -batch` file, and the namespace's half is another, run with `ip -n rb-{instance_id} -batch`. Chapter 1 explains why the number of commands matters and why a batch that stops half way is still safe ([#2621](https://github.com/reliaburger/reliaburger/issues/2621)).

The `rb-` prefix on namespace names avoids collisions with other tools that might create network namespaces.

### IP address calculation

The maths behind the /23 addressing is a bit more involved than a simple byte-per-field scheme. Each node's block starts at an offset of `node_index * 2` /24-blocks into the 10.0.0.0/8 space (because a /23 is two /24 blocks):

```rust
fn subnet_base(node_index: u16) -> (u8, u8) {
    let offset = (node_index as u32) * 2;
    let second_octet = (offset >> 8) as u8;
    let third_octet = (offset & 0xFF) as u8;
    (second_octet, third_octet)
}
```

Containers within a node are numbered starting from 0. The gateway takes the first address in the block, and containers start at gateway + 1:

```rust
pub fn container_ip(node_index: u16, container_index: u16) -> Ipv4Addr {
    let (oct2, oct3) = subnet_base(node_index);
    let host_offset = (container_index as u32) + 2;
    let third = oct3.wrapping_add((host_offset >> 8) as u8);
    let fourth = (host_offset & 0xFF) as u8;
    Ipv4Addr::new(10, oct2, third, fourth)
}
```

The `wrapping_add` is intentional. In Rust, default integer arithmetic panics on overflow in debug mode, a common surprise for programmers coming from C or Go where overflow wraps silently. When we want wrapping behaviour (and here we do, because the /23 spans two /24 blocks, so the fourth octet legitimately wraps from one block into the next), we have to say so explicitly.

To assign each node its index, we hash the node's hostname with djb2:

```rust
pub fn node_index_from_id(node_id: &str) -> u16 {
    let hash: u32 = node_id
        .bytes()
        .fold(5381u32, |acc, b| acc.wrapping_mul(33).wrapping_add(b as u32));
    ((hash % 32_767) + 1) as u16
}
```

The `|acc, b|` syntax is a closure (Rust's lambdas). The pipes delimit the parameter list, like parentheses in `def f(acc, b):` in Python or `func(acc, b int)` in Go. The body follows directly. Short closures can be a single expression with no braces; longer ones get `{ }` just like a function. Rust infers the parameter types from context, so we don't need to annotate them.

The `fold` method is Rust's version of a reduce. We start with an accumulator (5381, the traditional djb2 seed) and combine each byte of the node ID into the running hash. djb2 isn't cryptographic, but we don't need it to be. We just need reasonable distribution across 32k buckets so that different nodes don't collide. They do collide sometimes: by the birthday bound, two of 200 nodes share a /23 with a chance of about 46%. That's harmless while container addresses never leave their node, and it's one reason they don't.

For a long time this comment sat above the call: "Will be overridden when the node joins a cluster and gets a proper node ID." Nothing ever overrode it, and the hash ran on every start. The November 2026 audit followed what that meant ([#2420](https://github.com/reliaburger/reliaburger/issues/2420)). Each running container's intent record, and the network lease journal, store the index they were set up with, and Bun refuses an intent whose runtime configuration has changed. Run `hostnamectl set-hostname`, or let cloud-init rewrite `/etc/hostname`, and the next Bun start computed a different index. It then refused every live container's intent, so it could neither adopt, stop nor replace them, and refused the lease journal, so it couldn't start new ones either. A reboot didn't help, because the records still carried the old index.

Now the index is chosen once. `persisted_node_index` in `src/grill/network_leases.rs` returns the index the lease journal already holds. Only on first use does it hash the hostname, and it writes the result to the journal before returning it, so the hostname only *seeds* the subnet. `the_node_index_survives_a_hostname_change` asks for an index with `host-a` and then `host-b` over the same directory and gets the same answer, and `runc_a_hostname_change_leaves_live_containers_under_control` (`make test-linux`) starts a container under one hostname and stops it from a runtime built under another. No format changed: the journal always had a `node_index` field, and now something reads it.

First use also checks the host's own networks. Each container gets a `/32` route on its node, so a subnet that happened to land inside the office LAN (say the node sits on `10.20.0.0/16` and hashes to `10.20.30.0/23`) would make real LAN hosts unreachable from this node only, which is miserable to diagnose. `host_networks` reads `/proc/net/route`, and an index whose /23 overlaps any network listed there is passed over for the next one, with a line on stderr naming both. The kernel prints each address in that file as the raw 32-bit integer in memory, so `u32::from_str_radix(hex, 16)` followed by `to_ne_bytes()` (native-endian bytes) gives the address's bytes in order on any machine.

### Handing out addresses you can take back

Where does `container_index` come from? The first version incremented a `u16`. A /23 has 510 usable addresses and the gateway takes one, so a node has 509 container slots, and a counter knows nothing about that. Keep deploying and it walks onto the broadcast address, then into the next node's subnet. Restart Bun and it starts from zero, straight onto addresses live containers are still using.

So indices come from a small journal, `.network-leases.json`, next to the runtime state. Bun records an instance's index *before* running any network command, writes the file the careful way (temporary file, `fsync`, atomic rename, `fsync` of the directory) and reloads it under a file lock on every change. A full pool refuses the deploy before it creates anything. A lease goes back only after cleanup has checked the kernel and found the namespace, the host veth and any port forwards gone; if teardown can't prove that, the address stays reserved.

The other half of "whose address is this" is routing. Our first cut gave every host-side veth the node's whole /23 as a connected network. With one container that works. Add a second and Linux has two interfaces claiming the same subnet, so the host's packets for container two go out through container one's veth. Now each endpoint gets a `/32` address, the host installs an explicit route to each container through its own veth, and each container gets a route to its gateway plus a default route through it. The /23 is still the *allocation* pool; it just isn't a network anybody claims to be directly attached to.

These `ip` commands run through the same owned command executor as the runtime itself (Chapter 1), for a reason we found by killing Bun at the worst moment: with an `ip link add` still waiting to run, a new Bun looked for the veth, didn't find it, and treated the slot as clean. Then the old command woke up and created it. Recovery now retires the old generation's commands before it inspects the kernel, and only then does absence mean anything.

### Port mapping: two strategies

Containers have their own IPs, but external clients don't know about `10.0.N.C`. We need port mapping to forward traffic from a host port to the container.

**Root mode uses nftables**, Linux's modern packet filtering framework. We create a `reliaburger` table with a prerouting chain for DNAT (Destination Network Address Translation):

```
nft add table ip reliaburger
nft add chain ip reliaburger prerouting { type nat hook prerouting priority -100 ; }
nft add rule ip reliaburger prerouting tcp dport {host_port} dnat to {container_ip}:{service_port}
```

This is kernel-level forwarding. Zero copies, zero userspace overhead. The perimeter firewall, later in this chapter, gets a table of its own, `reliaburger_fw`, so that rebuilding it never touches these NAT chains.

The same table carries the other half of NAT. A `postrouting` chain rewrites the source of anything leaving from `10.0.0.0/8` to the node's own address (`ip saddr 10.0.0.0/8 masquerade`). Without it, a container calling a service on another node sends packets from `10.0.N.C`, an address the other node couldn't route a reply to. In practice the packet never gets that far: the other node's perimeter drops it before it reaches the backend.

For a long time that rule came into being as a side effect: `ensure_nft_table` ran only when a container published a port. Most nodes ran something with a port, so nobody noticed. A node running only workers, jobs or test callers never got the table, and every call those containers made to another node timed out ([#2219](https://github.com/reliaburger/reliaburger/issues/2219)). Now network setup ensures the table for every rootful container, port or not. It's idempotent: `add table` and `add chain` don't fail on what exists, and since 0.4.1 both chains are flushed and their one rule written again, all in a single nft transaction, so the thousandth container costs one `nft` call and changes nothing. The table is node-wide and nothing tears it down: a container's teardown removes its own namespace, veth and port map element, never the rule its neighbours still need. Port mapping still ensures the table too, which also repairs it after a host firewall reload has flushed the ruleset. The unit test runs the whole setup against a recording command executor and checks that a container with no port gets the masquerade rule.

**Rootless mode uses a Rust TCP proxy.** We can't touch nftables without root, so we spawn a tokio task that binds the host port and forwards connections to the container:

```rust
async fn run_tcp_proxy(
    host_port: u16,
    container_ip: Ipv4Addr,
    container_port: u16,
    shutdown: CancellationToken,
) -> Result<(), std::io::Error> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", host_port)).await?;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            accept = listener.accept() => {
                let (client, _) = accept?;
                // ... forward to container_ip:container_port
            }
        }
    }
    Ok(())
}
```

Each connection gets its own spawned task with bidirectional `tokio::io::copy`. The `CancellationToken` from `tokio_util` lets us shut down the proxy cleanly when the container is torn down — cancel the token, and the `select!` loop exits.

Which host port, though? The `PortAllocator` in `src/grill/port.rs` picks one at random from `[network] port_range`, and for a long time that range was 10000 to 60000. It looked roomy. It also overlapped Linux's ephemeral range (32768 to 60999 by default), the pool the kernel draws source ports from for every outgoing connection, and it knew nothing about ports a host daemon was already listening on. The allocator's only evidence was its own bookkeeping. With DNAT in front, a published port that happened to match a host service quietly shadowed that service for external clients.

The 0.2.1 fix is two small changes. The default range now stops below the ephemeral range (`start = 10000, end = 32767`, end exclusive), and the allocator asks the host before it hands a port out:

```rust
fn host_port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).is_ok()
}
```

That's a synchronous bind, which looks out of place in async code. It's one non-blocking syscall, though, and the listener is dropped (closing the socket) the moment `is_ok()` returns, so it doesn't stall the runtime. Binding the IPv4 wildcard fails on Linux when anything listens on that port on any IPv4 address, which is exactly the question we're asking. Adopted workloads still `reserve()` their existing ports without a probe: they're the ones holding them.

### Why nftables, not iptables

You might wonder why we chose nftables over the more familiar iptables. The answer is scaling.

iptables evaluates rules linearly. Every packet walks the chain from top to bottom until something matches. Ten rules? Fine. Ten thousand rules, one per container port mapping in a busy cluster? That's up to ten thousand comparisons per packet. Kubernetes clusters with large iptables rule sets have measurably higher latency and CPU usage on every node.

nftables takes a different approach. It compiles rules into a bytecode VM running in the kernel, and for certain match types it can use **sets** and **maps** — essentially hash tables or interval trees. Matching a port against a set of 10,000 ports is O(1), not O(n).

Our current code adds individual rules, one per port mapping:

```
nft add rule ip reliaburger prerouting tcp dport 30001 dnat to 10.0.2.2:8080
nft add rule ip reliaburger prerouting tcp dport 30002 dnat to 10.0.2.3:8080
# ... one per container
```

That's fine for Phase 3 where we're proving the plumbing works. But at scale, we should switch to an nftables **map** — a single rule that does an O(1) lookup:

```
nft add map ip reliaburger portmap { type inet_service : ipv4_addr . inet_service \; }
nft add element ip reliaburger portmap { 30001 : 10.0.2.2 . 8080 }
nft add element ip reliaburger portmap { 30002 : 10.0.2.3 . 8080 }
nft add rule ip reliaburger prerouting dnat to tcp dport map @portmap
```

One rule, one hash lookup per packet, regardless of how many port mappings exist.

There's another advantage that matters more in practice: nftables rule updates are **atomic**. You can replace an entire table in a single transaction. iptables serialises on a global chain lock — so if two containers start simultaneously, the second one blocks until the first finishes modifying the rules. In a cluster that's scaling up dozens of containers at once, that lock becomes a bottleneck.

That said, at real production scale, nftables only handles host-to-container port forwarding. The bulk of inter-container traffic goes through Onion's eBPF maps (which we'll build in the next section), and those are always O(1) hash lookups in the kernel. nftables handles the edge case; eBPF handles the common case.

### Wiring it into the OCI spec

The key integration point is the OCI spec. Our `standard_namespaces()` function now takes an optional namespace path:

```rust
pub fn standard_namespaces(netns_path: Option<&str>) -> Vec<OciNamespace> {
    vec![
        // ... pid, ipc, uts, mount ...
        OciNamespace {
            ns_type: "network".into(),
            path: netns_path.map(String::from),
        },
    ]
}
```

When `path` is `Some`, runc joins the pre-created namespace (where our veth is already configured) rather than creating a new empty one. When `None`, runc creates a fresh namespace — the Phase 1 behaviour.

### Rootless networking with slirp4netns

For rootless containers, we use `slirp4netns`, the same tool Podman uses. It implements a userspace TCP/IP stack via a TAP device inside the user namespace:

1. Runc creates a new network namespace (we no longer strip it from the spec)
2. A `createRuntime` OCI hook (Bun's own binary, in a hidden mode) receives the container's init PID and holds creation until the network is ready, so the payload never starts without one
3. Bun starts `slirp4netns --configure --mtu=65520 --disable-host-loopback --api-socket {socket} ... tap0` against that namespace
4. The container gets IP `10.0.2.100` with gateway `10.0.2.2`
5. Port forwarding uses slirp4netns's API socket — we send JSON commands to map ports

The `--disable-host-loopback` flag is important: it prevents the container from reaching services on the host's loopback. Without it, a compromised container could probe the host's `localhost`-only services.

The helper is a process, not kernel state, so it needs an owner that outlives any one Bun. It runs as another role of the same durable runtime record as the container's launcher (Chapter 1 builds that owned lifecycle). Before it execs `slirp4netns`, the helper opens the container's user and network namespaces through `/proc/<pid>` and hands slirp those file descriptors rather than a PID. A PID can be recycled between the check and the use; an open namespace descriptor can't change what it points at. When a replacement Bun adopts the container, it asks the surviving helper for its forwarding table and refuses anything that differs from the original port mapping instead of "fixing" it.

What happens when the helper dies? Every `state()` call supervises it: if the helper's owner reports it gone, Grill starts a new one and reinstalls the forward. The awkward case is the gap in between. The owner polls its child every 10 ms, so for a moment it still says "running" about a helper whose API socket already refuses connections. Our first version treated that moment as fatal. It waited for the API, saw the owner finally report the exit, and returned "helper exited before readiness", quoting the *old* helper's log. A CI flake caught it three times, always under load. The fix is to stop asking "did it die?" and ask "did it die before we could use it?" A helper that dies after we saw it running is simply replaced. A helper this call started gets three attempts, with a short backoff between them. Only if all three die before serving their API does `state()` report an error, now quoting the latest attempt's own stderr. Refusals such as a conflicting forward still fail straight away, because retrying can't fix them.

### Apple Container: the easy case we switched off

Apple Container runs each container in a lightweight VM with its own vmnet interface. The network isolation comes for free. We just need to discover the IP:

```rust
async fn discover_container_ip(instance: &InstanceId) -> Result<Ipv4Addr, GrillError> {
    let output = Self::container_command(&["inspect", &instance.0], instance).await?;
    let inspect: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let ip_str = inspect["NetworkSettings"]["IPAddress"].as_str()
        .ok_or_else(|| /* ... */)?;
    ip_str.parse::<Ipv4Addr>().map_err(|e| /* ... */)
}
```

After `container start`, we call `container inspect` and fish out the IP from the JSON output. The IP is stored on the `AppleEntry` and exposed via `container_ip()`.

That was the easy part. The hard parts were everything around it: Apple Container has no hook for our DNS resolver injection, no managed-volume retirement to match runc's, and no eBPF connect hook, so an app that worked on a Mac could behave differently on Linux. Rather than ship a runtime with a different contract, we disabled it for 0.1.0. `bun --runtime apple` fails with a message that points at the managed VM, and #367 tracks bringing it back with parity.

### Testing without root

Most of the netns code needs root (or at least `CAP_NET_ADMIN`). But the pure logic — IP calculation, namespace path generation, nftables rule formatting — is testable without any privileges. The integration tests that actually create namespaces are gated behind `RELIABURGER_NETNS_TESTS=1`.

```rust
#[test]
fn container_ip_first_container_node_1() {
    // Node 1: subnet base = 10.0.2.0/23, gateway = .2.1, first container = .2.2
    let ip = container_ip(1, 0);
    assert_eq!(ip, Ipv4Addr::new(10, 0, 2, 2));
}

#[test]
fn ten_thousand_nodes_fit() {
    let gw = gateway_ip(10_000);
    assert_eq!(gw, Ipv4Addr::new(10, 78, 32, 1));
}

#[test]
fn five_hundred_containers_fit() {
    let ip = container_ip(1, 499);
    assert_eq!(ip, Ipv4Addr::new(10, 0, 3, 245));
}
```

This pattern — test the logic, gate the I/O — means `cargo test` stays fast on any developer's machine, while the full suite runs in a privileged CI environment.

## Onion: Service Discovery Without Servers

### The problem

Every container has its own IP now. But when your web frontend needs to reach Redis, it can't hardcode `10.0.2.5:30891`. That IP changes every time Redis restarts, every time the scheduler moves it to a different node. You need a name: `redis.internal`. Something that always resolves to wherever Redis is currently running.

Kubernetes solves this with CoreDNS (a real DNS server) and kube-proxy (iptables rules or IPVS for load balancing). That's three moving parts: a DNS server to operate, a proxy to configure, and a pile of iptables rules that grow linearly with the number of services. CoreDNS alone consumes 170MB of RAM in a default cluster. And if kube-proxy falls behind on rule updates, you get stale routing.

We're going to do something different. DNS resolution goes through a tiny UDP responder built into Bun — no separate CoreDNS to operate. And connections to backends are rewritten at the socket level by an eBPF program, before any packets are created. No proxy in the data path. No iptables rules. The eBPF connect hook lives in the kernel, so running connections survive even if Bun crashes.

### How it works: the 30-second version

Two steps, one in userspace, one in the kernel:

1. Your app calls `getaddrinfo("redis.internal")`. The C library sends a DNS query to the node-side address of its runc veth (for example `10.0.2.1:53`), where a tiny UDP/TCP server built into Bun is listening. Bun looks up "redis" in the service map and responds with a virtual IP: `127.128.0.3`. The query never leaves the node. Takes about 50 microseconds.

2. Your app calls `connect(127.128.0.3, 6379)`. An eBPF program intercepts the `connect()` syscall *before the kernel sends any packets*, looks up the VIP in a hash map, picks a healthy backend via round-robin, and rewrites the destination to `10.0.2.5:30891`. Your app's TCP connection goes directly to the backend. No proxy.

The DNS lookup adds ~50 microseconds (one node-local UDP round trip). The connect rewrite adds zero — it happens before the TCP handshake. Compare that to CoreDNS over the pod network (~500 microseconds) plus kube-proxy iptables traversal. Your app sees a normal TCP connection that just happens to land on the right backend.

### Virtual IPs

Each service gets a virtual IP from the `127.128.0.0/16` range. This lives within the loopback block (`127.0.0.0/8`), so it never conflicts with real network addresses. No packets with these addresses ever leave the node — the `connect()` hook rewrites them before the kernel acts on them.

Now, what's a "service"? Our first cut said: the app name. `redis` gets a VIP, `web` gets a VIP. That turned out to be a bug. Reliaburger has namespaces, and two teams can each run an app called `api` — one in `default`, one in `payments`. If the VIP is a hash of the bare name, both `api`s hash to the *same* VIP, and whichever registered last wins. One team's traffic silently lands on the other team's backends. Not great.

So a service isn't a name, it's a `(namespace, name)` pair. We wrap that in a newtype:

```rust
pub struct ServiceId {
    pub namespace: String,
    pub name: String,
}

impl ServiceId {
    pub fn qualified(&self) -> String {
        format!("{}__{}", self.namespace, self.name)
    }
}
```

A newtype is Rust's way of giving a plain pair of strings a name and a set of methods. `ServiceId` is a `struct`, not a type alias, so the compiler treats it as distinct from any other two-string pair — you can't accidentally pass a `(host, path)` where a `ServiceId` is expected. The canonical form joins the two with `__` (two underscores). Both a namespace and an app name are DNS-1123 labels, which only allow `[a-z0-9-]`, so an underscore can never appear inside either half. That makes `payments__api` unambiguous to split back apart, even when the app name itself contains a hyphen. It's the same separator our instance IDs use (Chapter 1's `InstanceIdentity`), so the two id schemes read the same way.

The VIP is then derived deterministically from that qualified string using SipHash:

```rust
impl VirtualIP {
    pub fn from_service_id(id: &ServiceId) -> Self {
        Self::from_qualified(&id.qualified())
    }

    pub fn from_qualified(qualified: &str) -> Self {
        let mut hasher = SipHasher24::new_with_keys(
            0xDEAD_BEEF_CAFE_F00D,
            0xBAAD_F00D_DEAD_BEEF,
        );
        qualified.hash(&mut hasher);
        let hash = hasher.finish();

        let offset = (hash % 65534) as u32 + 1;
        let ip = 0x7F80_0000u32 | (offset & 0xFFFF);
        VirtualIP(Ipv4Addr::from(ip))
    }
}
```

`default__api` and `payments__api` hash to different bytes, so they get different VIPs. Same service, same VIP, every time, on every node. No coordination needed. SipHash is a keyed hash function (the `new_with_keys` call) originally designed for hash table collision resistance. We use it here because it distributes names evenly across the 65,534 available addresses with very low collision probability. It's not cryptographic, but it doesn't need to be — we just need a good spread.

The `0xDEAD_BEEF_CAFE_F00D` and `0xBAAD_F00D_DEAD_BEEF` keys are fixed seeds. They're arbitrary constants, but using the same ones on every node is what makes the VIP deterministic cluster-wide.

A good spread isn't a guarantee, though. With 65,534 slots, two *different* services will eventually hash to the same VIP (the birthday problem bites long before the space is full). So the service map keeps a set of allocated VIPs and, on the rare collision, probes deterministic successors — `payments__api#1`, `#2`, and so on — until it finds a free address. The collision is *resolved*, not silently shared. And when a service stops, we release its VIP back to the pool. Previously VIPs lingered forever, which is fine until you churn through enough deploys to notice the leak.

### The service map

Before we get to the eBPF programs, we need the data model they operate on. The `ServiceMap` is Bun's userspace record of which services exist, what their VIPs are, and where their backends live:

```rust
pub struct ServiceMap {
    // Keyed by ServiceId::qualified(), e.g. "payments__api".
    entries: HashMap<String, ServiceEntry>,
    allocated_vips: HashSet<VirtualIP>,
}

pub struct ServiceEntry {
    pub app_name: String,
    pub namespace: String,
    pub vip: VirtualIP,
    pub port: u16,
    pub backends: Vec<BackendInstance>,
    pub firewall_allow_from: Option<Vec<String>>,
}

pub struct BackendInstance {
    pub instance_id: String,
    pub node_ip: Ipv4Addr,
    pub host_port: u16,
    pub healthy: bool,
}
```

When Bun deploys an app with a port, it calls `service_map.register(&ServiceId::new("default", "redis"), 6379, None)`. That computes the namespaced VIP and creates an entry with an empty backend list. Every method that mutates or reads a service takes a `&ServiceId`, so the namespace is threaded through the whole path — the compiler won't let a call site forget it. As instances start and reach the Running state, Bun calls `add_backend()` with the real node IP and host port. When health checks fail, `set_backend_health()` flips the flag. When an app is stopped, `unregister()` removes everything and releases the VIP.

There's one deliberate escape hatch. Smoker's fault-injection targeting still takes a bare name, and so did `relish resolve <name>` until 0.2.2 — a human typing `relish resolve redis` doesn't want to spell out the namespace. Those go through `resolve_by_name()`, which returns the first match in any namespace (the `relish resolve` section below says why the CLI stopped). Everything on the deploy and routing path uses the namespaced `resolve()`; the bare-name lookup is only for the human-facing edges.

On Linux, every mutation to the `ServiceMap` gets synced to the BPF hash maps in the kernel. On macOS and for ProcessGrill, the map still works — it powers `relish resolve` — but there are no eBPF programs reading it.

### The BPF maps

The eBPF programs don't call back to Bun. They read from kernel-resident hash maps that Bun populates. Three maps, plus two supplementary ones for namespace isolation:

**`dns_map`**: Maps service names to VIPs. Key is a 256-byte null-terminated string, value is a 4-byte IPv4 address in network byte order. It's a leftover from the abandoned in-kernel DNS design (see "Why userspace DNS" below) — the userspace responder resolves names straight from the `ServiceMap` instead, so this map isn't on the resolution path today.

**`backend_map`**: Maps `(VIP, port)` pairs to backend arrays. Each entry holds up to 32 backends with their real IPs, ports, and health flags, plus a round-robin counter. When the connect hook intercepts a VIP connection, it looks up this map and picks a healthy backend. The userspace catalogue keeps every replica, including a thirty-third backend; DNS, ingress and unrelated services can still install the complete snapshot. For a service above the kernel array's capacity, each consumer chooses a deterministic pool of at most 32. Healthy local backends come first, then healthy remote backends, with a stable score from the consumer's node ID distributing remote choices across nodes. A client on one node reaches that node's selected pool; it is not promised access to all replicas through that one kernel array. Reordering the catalogue cannot change the selected pool.

**`firewall_map`**: Maps `(source, destination)` to allow/deny. This is how we enforce namespace isolation and per-app firewall rules at the connection level.

**`cgroup_namespace_map`**: The supplementary map — `cgroup_id → namespace`. It's the quiet load-bearing one. The connect hook only runs the isolation check when it can find the *source's* namespace here; if the lookup misses, it lets the connection through. So an empty `cgroup_namespace_map` doesn't fail safe, it fails *open* — every cross-namespace connection is allowed. Populating it is what turns isolation on, and `firewall_map` then carries the explicit exceptions. We learned this the hard way: for a while the resolver that computed these entries had no production caller at all (the same "parsed but never wired" trap we hit with port mappings in Chapter 1). Both maps were empty in every running cluster, so namespace isolation was advertised but inert. The fix is a reconcile in Bun that, on every deploy, redeploy and stop, rebuilds both maps from the live service map and the running instances' cgroup ids — writing what should exist and deleting what shouldn't, so a departed workload's isolation identity can't linger on a cgroup id the kernel later reuses.

**`destination_map`**: The second supplementary map, `(ip, port) → (app, namespace)`. It names who owns a *real* destination, so the isolation check runs on the addresses behind a VIP too. "Isolation on real addresses" below explains why it had to exist.

All five are `BPF_MAP_TYPE_HASH` — kernel hash tables with O(1) lookup. The structs use `#[repr(C)]` so their memory layout matches exactly between the Rust code that writes the maps and the C eBPF code that reads them:

```rust
#[repr(C)]
pub struct BackendKey {
    pub vip: u32,     // network byte order
    pub port: u16,    // network byte order
    pub _pad: u16,
}

#[repr(C)]
pub struct BackendEndpoint {
    pub host_ip: u32,    // network byte order
    pub host_port: u16,  // network byte order
    pub healthy: u8,     // 1 or 0
    pub _pad: u8,
}
```

The `#[repr(C)]` attribute tells Rust to lay out the struct's fields in declaration order with C-compatible alignment and padding. Without it, Rust is free to reorder fields for efficiency, which would break the BPF program's assumptions about where each field lives in memory. The `_pad` fields make the alignment explicit rather than leaving it to the compiler.

### `relish resolve`: debugging service discovery

You can query the service map from the CLI:

```
$ relish resolve redis
Service:   redis
Namespace: default
VIP:       127.128.0.3
Port:      6379
Backends:  2/2 healthy

  INSTANCE             NODE               PORT     HEALTH
  redis-0              10.0.2.2           30891    healthy
  redis-1              10.0.4.2           31022    healthy
```

This calls the Bun agent's `/v1/resolve` endpoint, which lists the services in the userspace `ServiceMap` that the caller's token may see. It works on all platforms, even without eBPF — useful for verifying that the service map is correct before debugging the kernel-side programs.

The bare-name escape hatch above had a catch: with `redis` in both `prod` and `staging`, "the first match in any namespace" meant whichever the map's hash order happened to put first, and the output didn't say which. The 0.2.2 CLI review fixed it in the CLI rather than the agent. Relish fetches the whole list and `select_service` filters it: `--namespace` picks one, a unique name needs nothing, and an ambiguous name is refused with every namespace it exists in, so the human chooses instead of the hash function. The output now names the namespace too.

### Wiring the service map into the agent

The service map needs to stay in sync with reality. Four events matter:

**Deploy.** When `deploy()` processes an app with a port, it registers the service immediately — before any instances start. This creates the `ServiceEntry` with the VIP and an empty backend list. The VIP is available for DNS resolution straight away, even though there are no backends yet. A `connect()` at this point gets `ECONNREFUSED`, the same answer a port with nothing listening gives: the service exists, but nothing serves it yet. (Before 0.3.5 it got `EPERM`. "Refused, not forbidden" below says why that changed.)

**Instance startup.** When `drive_instance_startup()` transitions an instance to Running (or HealthWait with no health checks), it calls `add_backend()` with the instance's real IP and host port. This is when the service actually becomes reachable. If the container has network isolation, we use its `container_ip`. For ProcessGrill on macOS, we fall back to `127.0.0.1`.

**Health transition.** The health check loop already calls `process_health_result()` and handles Running→Unhealthy and Unhealthy→Running transitions. We hook into the same spot: when the transition fires, we call `set_backend_health()` on the service map. The eBPF connect hook reads the `healthy` flag and skips unhealthy backends during round-robin selection. So a failing health check removes a backend from rotation without touching any iptables rules or proxy configuration. One byte flip in a BPF hash map, and the backend is out.

Since 0.4.0 that flag means exactly one thing: the instance is *ready* (#634). A starting instance has it off until its first passing probe, and a not-ready one has it off until it passes again, but neither is restarted for it straight away: a not-ready instance stays up, its open connections untouched, and is restarted only if it goes on failing for its `restart_after`. Onion, the leader's endpoint catalogue and Wrapper all follow the one flag, so a withdrawal reaches every node within one report without any of them knowing why the instance left. The `healthy` name stays in the map's struct and in eBPF; the kernel doesn't care what we call it.

**Stop.** When `stop_app()` shuts down an app, we remove each instance from the backend list and then unregister the service entirely. After this, DNS queries for the name return nothing (pass through to upstream), and `connect()` calls to the now-stale VIP get `ECONNREFUSED`.

The ordering matters. We register the service *before* starting instances so that the DNS name resolves as early as possible. We unregister *after* stopping so that in-flight connections can drain. And we update health synchronously in the event loop so there's no window where the map disagrees with reality.

### Loading the programs at boot

All of the above assumes the eBPF programs are actually in the kernel. For a long time they weren't. The loader existed, the maps were defined, the `.bpf.c` sources compiled — but nothing ever called `OnionEbpf::load()`, so the field on the agent that would hold the handle was permanently `None`. Everything the connect hook was meant to do fell back to userspace-only behaviour: the service map worked for `relish resolve`, but no `connect()` was ever rewritten in the kernel.

Wiring it in production comes down to three questions, and each has a slightly awkward answer.

**When?** At `bun` startup, gated on an `[ebpf]` config section that defaults to *off*. Loading eBPF needs root, a 5.7+ kernel, and cgroup v2 — none of which hold on a laptop or in the default `cargo test` run. So it's opt-in, like the ingress listener and the DNS responder before it. A node that enables it but is built without the `ebpf` Cargo feature prints a clear warning that enforcement is off, rather than pretending.

**Where are the objects?** `build.rs` compiles the `.bpf.o` files into Cargo's `OUT_DIR`, a hash-suffixed path nobody wants to type. Our first answer was to bake that path into the binary with `cargo:rustc-env=RELIABURGER_BPF_DIR=…` and have the config read it back with `option_env!`, which is like `env!` but returns an `Option` instead of failing to compile when the variable is absent. That found the objects on a dev or Lima build, and left a packaged install pointing at a build directory that didn't exist on the machine. So the binary now embeds the object itself (see "Release packaging: the eBPF object travels with Bun" at the end of this chapter), and `[ebpf] program_dir` is unset by default. Set it only to load a custom object while developing. `build.rs` still emits `RELIABURGER_BPF_DIR` for development tooling, but nothing at runtime reads it.

**What if it fails?** A node that can't load eBPF logs the error and keeps running without kernel enforcement. Refusing to start would be worse: the data plane (containers, health checks, the userspace service map) is entirely independent of the connect hook. Losing the hook degrades service resolution to "no VIP rewriting"; it doesn't take the node down.

The verification for all of this lives in `tests/ebpf.rs`, gated twice — behind the `ebpf` feature *and* `RELIABURGER_EBPF_TESTS=1` — and run inside the Lima VM, never in `make ci`. Its tests load the real program into a real kernel and check the whole chain: attach to the cgroup, write and read the backend map, rewrite a `connect()` to a VIP, refuse a VIP with no backends (`ECONNREFUSED`, from a hook that says yes), pass a non-VIP through untouched, and resolve `.internal` names through the DNS responder. Green there is the only proof that counts — the loader is Linux-kernel code, and no amount of macOS unit testing substitutes for the kernel actually accepting the program.

### Making the service map cluster-wide: the endpoint catalogue

Everything above describes what happens on a single node. But a 10-node cluster has 10 service maps, and each one only knows about the backends running *on its own node*. When the scheduler places `redis-0` on node A, a container on node B asking for `redis.internal` gets nothing — node B's service map has never heard of redis.

For a long time that was the actual behaviour, and the honest answer was "cross-node service discovery doesn't work yet." Fixing it is what the **endpoint catalogue** does. The idea is small: the leader already knows what's running where, so let it build one cluster-wide map of every service's backends and replicate it to every node.

Where does the leader's knowledge come from? The reporting tree from Chapter 2. Every node reports its running instances — namespace, app name, host port, health — straight to the leader every reporting interval (a flat star today; Chapter 2's two-level tree is planned, [#364](https://github.com/reliaburger/reliaburger/issues/364)), and the leader's aggregator collects them. The leader's scheduling loop already reads that aggregate. So building the catalogue is a walk over those reports:

```rust
for (node_id, report) in &reports.reports {
    let node_ip = node_ips[node_id];          // from gossip membership
    for app in &report.running_apps {
        let service_id = ServiceId::new(&app.namespace, &app.app_name);
        // group this instance as a backend of its service…
    }
}
desired.endpoint_catalog.reconcile(grouped)?  // preserve VIPs, allocate newcomers
```

`EndpointCatalog::reconcile` preserves allocations from the committed catalogue before allocating newcomers. It uses the same namespaced hash and collision probing as the local map, but does this once on the leader so every node receives the same allocation. The catalogue is a `BTreeMap` keyed by the qualified service id — deterministic JSON, so it snapshots and diffs cleanly.

Now, how does it reach every node? Through Raft. The leader writes a `PublishEndpoints` entry with the services that changed since the committed catalogue:

```rust
RaftRequest::PublishEndpoints {
    expected_generation: desired.endpoint_withdrawals.generation,
    changes: Box::new(desired.endpoint_catalog.changes_to(&next)),
}
```

`expected_generation` is a compare-and-swap: the state machine refuses the write unless the catalogue's publication counter still matches the value the scheduler read, so a scheduler working from a stale view can't overwrite a newer decision. Applying it builds the next catalogue from the committed one plus the changes, records which endpoints disappeared and swaps the result into `DesiredState.endpoint_catalog`, so the leader is the single source of truth and a follower never merges half a view.

The first version put the *whole* catalogue in every entry, and that was a cost waiting for a big cluster ([#2438](https://github.com/reliaburger/reliaburger/issues/2438)). A backend's `healthy` flag is part of the catalogue, so one instance flapping anywhere wrote every service and every backend into the Raft log, fsynced on every voter and learner and kept until the next snapshot, up to 11,000 entries later. With 10,000 backends that's a megabyte or two per entry, on most ticks of a rolling deploy. `EndpointChanges` carries each changed service whole plus the names of the removed ones, so an entry's size follows the change. `one_backends_health_flip_is_published_as_a_small_entry` builds 200 services of 10 backends, flips one flag and checks the entry is under 4 KB; it was 197 KB. The state machine still checks the whole *next* catalogue, retired nodes and retired executions included, so a backend committed earlier on a node retired since still refuses the publication, exactly as it did when the entry carried everything. A leader whose committed catalogue is empty or was replaced publishes a change set that names every service, which is the whole catalogue again, once. Debouncing health flaps would cut the *number* of entries as well; we left that until a measurement asks for it. Because it lives in `DesiredState`, it rides the same replication and snapshot machinery as every other cluster fact, and it survives a leader change for free: the new leader inherits the last catalogue and republishes from its own reports on the next tick. The leader only writes when the catalogue actually changed, so a steady cluster isn't churning the log every couple of seconds.

That last sentence was true of the code and false of the cluster for a long time ([#2636](https://github.com/reliaburger/reliaburger/issues/2636)). An overnight measurement of an idle node with one app found it writing 21 to 24 GB a day to its disk. The leader was republishing the catalogue about 16 times a minute, and every node rewrote and fsynced its `discovery.json` for each one. Nothing had changed. The catalogue's services sat in a `BTreeMap`, but each service's backends were a `Vec`, filled by walking `reports.reports`, a `HashMap<NodeId, StateReport>`. Rust's `HashMap` seeds its hasher randomly per map (Go randomises map iteration on purpose too), and each tick's aggregate is a fresh map, so the nodes came out in a new order on most ticks. `Vec` equality is order-sensitive, `[a, b] != [b, a]`, so the "has it changed?" comparison said yes. On an appliance's eMMC, that's flash wearing out for nothing.

The fix is to give the backends one order. `EndpointCatalog::reconcile_reserving`, which every catalogue the leader builds passes through, sorts each service's backends by node, then host port:

```rust
for (qualified, (id, port, mut backends)) in inputs {
    backends.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    // …allocate or keep the VIP, insert the service
}
```

`mut backends` in the pattern makes that one binding mutable without touching the rest of the tuple. `sort_by` takes a closure, `|a, b| ...`, that compares two elements and returns an `Ordering`. `sort_key` returns a tuple of borrowed fields, and Rust compares tuples field by field, left to right, as Python does. Why not the shorter `sort_by_key(CatalogBackend::sort_key)`? Its key can't borrow from the element it came from, and ours borrows `node_id`; `sort_by` builds both keys inside one call, so the borrows are fine. We didn't make `backends` a `BTreeSet` either: a set needs `Ord` on the whole `CatalogBackend`, execution identity included, and the sort already says everything the set would. `an_unchanged_catalogue_is_not_republished_whatever_order_the_reports_arrive_in` builds a 16-node catalogue twenty times from fresh maps, half with each node's instances reversed, and checks none of them publishes. `the_same_backends_in_any_order_build_an_equal_catalogue` pins the order itself.

The node side got a second guard. `DiscoveryJournal::save` serialises the next inventory anyway, so it now compares those bytes with the current inventory's and skips the write when they match: a save that would leave the file byte for byte as it was costs no fsync. `saving_an_unchanged_inventory_leaves_the_checkpoint_alone` checks the checkpoint's inode, because an atomic write renames a new file over the old one and so always changes it.

The churn also made an older bug worse. Round-robin used to restart at the first backend on every routing rebuild ([#2454](https://github.com/reliaburger/reliaburger/issues/2454)), and a republished catalogue is one of the things that triggers a rebuild, so an idle cluster was rebuilding several times a minute. The fix for #2454 kept the counter across rebuilds. But a counter that survives a rebuild still indexes a list, and while the list was being shuffled underneath it, the rotation was really a random pick. With the backends in one order, it rotates again.

The last hop is getting the catalogue *into* each node's resolution path. Every node's reconciler polls the leader's `/v1/placements/{node}` endpoint every couple of seconds to learn its assignments. We piggyback the catalogue on that response (after recording the poller in Raft as a consumer of it, for reasons we'll get to at the end of the chapter). Council voters also hold the replicated `DesiredState`, but they install routing through the same reconciler so there's one path to test. The reconciler hands the catalogue to its Bun agent, which overlays it onto the local service map:

```rust
let merged = self.service_map.with_cluster_catalog(&self.cluster_catalog);
```

`with_cluster_catalog` doesn't mutate the local map — that stays the source of truth for what this node runs and syncs to the eBPF backend map. It returns a *merged* view: local services keep their entry and gain any remote backends; a service running only elsewhere is added wholesale with the catalogue's cluster-agreed VIP. That merged view is what gets published to DNS and the ingress routing table. So the moment a service on node B lands in the catalogue, a container on node A resolves `redis.default.internal` to its VIP and the eBPF connect hook rewrites to node B's real address — with no change to the DNS or routing code, because both already read the service map snapshot.

Gossip still plays its part. Mustard doesn't carry catalogue data — that would be too much traffic for O(log N) convergence. It handles *failure detection*: when a node crashes, Mustard marks it Dead within a few probe cycles, and the leader's next catalogue update omits its backends while retaining declared services' VIPs (the reports for a dead node age out). So the data flow is:

1. **What's running where** flows through the reporting tree into the leader's catalogue, then out via Raft (voters) and the placements poll (workers). This is how cross-node backends get *added*.
2. **Failure detection** flows through gossip; a dead node's backends drop out of the next rebuild.
3. **Health check results** are local to each node's Bun agent and flip the `healthy` flag for its own backends before it reports them.

Can you see why we need all three? The reporting tree is accurate but bounded by the reporting interval. Gossip is fast but coarse — it knows a node is dead, not which instance failed. Health checks are precise but local. Together they cover planned shutdowns, node crashes, and application bugs.

There's a subtlety worth noting. During a network partition, a node might be marked Dead by gossip even though it's still running containers. If those containers serve same-node clients (loopback connections never touch the network), they keep working — the partitioned node's *local* service map still has them, and the local map always wins in the merge. Only cross-node connections are affected, which is exactly what you'd expect from a partition. When it heals, Mustard's incarnation counter (remember that from Chapter 2?) rejoins the node cleanly and its backends reappear in the next catalogue.

#### Silence isn't absence

"The new leader inherits the last catalogue and republishes from its own reports" hides a trap, and the V02 soak walked straight into it. A new leader's report aggregator starts empty on purpose: reports received under the old term don't count as current truth, so a stale report can't convince the scheduler that something still runs. For the first few seconds of a term the leader has heard from almost nobody. Its first catalogue rebuild therefore said that nearly every service had no backends, it committed that, and every node dutifully installed it. The connect hook, faithful as ever, answered `EPERM` for every VIP whose backends had "vanished". In the soak a Redis client on the same node as Redis got `Operation not permitted` for two seconds after the leader was killed, and a client elsewhere lost Redis for much longer when the Redis node's Bun was SIGKILLed mid-deploy and took its time to report again. The containers never stopped. Only the leader's knowledge of them did.

The fix is a rule that the scheduler already follows for placement (an unheard node keeps what it runs): *a node that hasn't reported under this leader keeps the backends the committed catalogue gave it*, as long as gossip still counts it as a member at the same address:

```rust
for backend in &service.backends {
    let node_id = NodeId::new(&backend.node_id);
    let still_there = members.iter().any(|member| {
        member.node_id == node_id
            && matches!(member.state, NodeState::Alive | NodeState::Suspect)
            && member.address.ip() == std::net::IpAddr::V4(backend.node_ip)
    });
    if still_there
        && !reports.stale_nodes.contains(&node_id)
        && !reports.reports.contains_key(&node_id)
        && !desired.producer_retirements.blocks(&backend.node_id, backend.execution.as_ref())
    {
        backends.push(backend.clone());
    }
}
```

`matches!` is the boolean form of `match`: it's true when the value fits the pattern, and `Alive | Suspect` is one pattern with two alternatives. It saves a four-line `match` that returns `true` or `false`.

Everything that should still remove a backend still does. The node's own report is authoritative the moment it arrives, even when it names nothing. A Dead or Left member, or one that came back at a different address, can't be serving there. A producer retirement (the node asking to release an address) still withdraws the backend, so carrying it forward never blocks an address release for longer than the retirement protocol already does. What we gave up is a small window in which a node that silently lost an instance *and* hasn't reported yet keeps advertising it. A connection there gets `ECONNREFUSED` from a closed port, which is what a crashed backend looks like anyway, rather than `EPERM` from a hook refusing a service that's alive.

That rule had a hole of its own, and an audit found it (#431). "Hasn't reported under this leader" covered two very different nodes: one the leader hasn't heard from *yet*, and one it stopped hearing from long ago. A node whose reports went stale kept publishing its last backends as healthy, because the catalogue build never looked at `stale_nodes`. Worse, once the aggregator evicted the stale payload three windows later, the node looked exactly like one that simply hadn't reported, so the carry-forward rule kept its backends forever. Expired evidence was being renewed into healthy routing indefinitely.

The fix gives silence a deadline. The aggregator now keeps a receive deadline per node that outlives the report payload, and a stale node publishes nothing, either from its old report or from the carried-forward catalogue. That's the `!reports.stale_nodes.contains(&node_id)` line above. A new leader still needs grace, though, or every leader change would withdraw every backend the moment the aggregator compared "never heard from" against the clock. So when the term changes, the aggregator starts a fresh deadline for every member gossip knows about. Each one gets one stale window (30 seconds by default, six report intervals) to reach the new leader. Reports arrive every five seconds, so a healthy node lands well inside it, and only a node that stays silent for a whole window loses its backends.

The 0.2.8 gate found the opposite mistake: a node that did report, but left something out (#1855). Each backend in a report names its *execution*, the generation the runtime launched, read from the runtime's launch inventory. A producer retirement fences a generation, and `blocks` drops a backend whose generation is fenced. It also drops one that names no execution at all, on any node with retirement history, because missing evidence mustn't bring back a retired producer. That's right for a stale report. It's wrong for a report whose inventory read simply ran out of time. Node 3, the leader, was being CPU-throttled, and its inventory read took 501 ms, a millisecond past its turn's deadline. So its report named no execution for any instance, and the leader dropped all three podinfo backends. For one report interval every consumer saw the service empty, and ingress answered 502 while the containers kept serving.

The fix is in the agent. It keeps the execution each instance's report last named, from a complete inventory read or from whatever launched the instance, and a read that misses its deadline reuses it. A complete read is still the truth. The kept execution is only good while the instance runs that launch, though, so the agent forgets it the moment that stops being true: when a restart begins, when a stop or retirement takes the instance back from a restart, and whenever the instance isn't starting, running or unhealthy. Until the replacement's own execution is recorded, a slow read names none, exactly as before:

```rust
self.reported_executions.retain(|id, _| {
    instances.get(id).is_some_and(|instance| {
        matches!(
            instance.state,
            ContainerState::Starting
                | ContainerState::HealthWait
                | ContainerState::Running
                | ContainerState::Unhealthy
        )
    })
});
```

`retain` keeps the map entries the closure says yes to and drops the rest in place. `is_some_and` turns "the instance exists and is in one of these states" into one `bool`, with no `match` on the `Option`.

Our first version also had the leader lend a report with no execution the committed backend's, matched by node, address, port and replica. Review found the hole: a restart keeps all four, so the leader could label a restarted backend with its predecessor's generation. A retirement fences the generation that's actually running, and the leader withdraws a backend, and waits for consumers to drop it, only when it names that generation or none. A backend named for the predecessor stayed in the catalogue, and the release was confirmed while other nodes still routed to the port. An unknown execution is safe because the fence treats it as suspect. A wrong one isn't. So the leader takes every report at its word. `a_fence_of_the_running_generation_withdraws_a_backend_reported_without_one` checks the leader, `a_restart_forgets_the_execution_its_predecessor_reported` and `a_restart_taken_back_reports_no_execution` the agent, and `a_slow_inventory_read_reports_the_last_known_execution` holds the agent's inventory past the deadline.

The one thing we couldn't check was the empty catalogue itself. Wrapper answered 502 for an empty pool without a word in its own journal, and the diagnosis had to work back from node 3's turn timings. Now the first 502 for a route logs a line, and later ones log at most once every ten seconds with a count of the ones in between.

### Ready isn't routable (0.3.5 fix)

The `EPERM` above was only half of #2570. The other half was that the workers shouldn't have been connecting to nothing in the first place, because `relish apply --wait` had already said the queue was ready. Four seconds after that report, workers on the other two nodes were still being turned away.

`--wait` (#2240) counts an app ready when its replicas report `running` and its spec has rolled out. Each node reports its own instances, and a replica reports `running` as soon as its health check passes. That's true, and it's also the earliest moment anything knows. The node the replica runs on publishes it in its own view at once. Every other node learns about it the long way round: the next report reaches the leader, the leader's next scheduler tick rebuilds the endpoint catalogue and commits it, and each node's next placement poll reads the committed catalogue and installs it into its kernel map. Each of those steps runs on a timer of a couple of seconds, so a replica that's "ready" can be unreachable from most of the cluster for several seconds more.

We had three ways to close the gap. The connect hook could hold a `connect()` until a backend appears, but a cgroup `sock_addr` program can't sleep, and holding the connect in Bun would put a userspace hop back in the data path we built eBPF to avoid. Each node could acknowledge the catalogue generation it installed, and `--wait` could wait for every acknowledgement, but that's a new field in what nodes send each other, and 0.3.5 doesn't change any wire format, so 0.3.4 clusters can roll onto it. The third way needed nothing new: every node already answers `GET /v1/resolve` with its view of every service, and that view is exactly what it gave its kernel. In consumer mode Bun writes the kernel map first and only then swaps the userspace view, so a backend `/v1/resolve` lists as healthy is one that node's connect hook already routes to.

So `--wait` now reads every node's view as well, through the entry node's relay (`v1/resolve` joined the relay's short list of per-node reads), and an app that serves a port is ready only when every node that answered lists every running replica as a healthy backend:

```rust
fn unrouted_nodes(
    target: &WaitTarget,
    replicas: &[&ClusterInstanceStatus],
    routing: &Routing,
) -> Vec<String> {
    routing
        .views
        .iter()
        .filter(|(_, view)| {
            let service = view
                .iter()
                .find(|entry| entry.app_name == target.app && entry.namespace == target.namespace);
            !replicas.iter().all(|row| {
                service.is_some_and(|service| {
                    service.backends.iter().any(|backend| {
                        backend.healthy
                            && crate::onion::service_map::backend_is_instance(
                                &backend.instance_id,
                                backend.host_port,
                                &row.node,
                                &row.instance.id,
                                row.instance.host_port,
                            )
                    })
                })
            })
        })
        .map(|(node, _)| node.clone())
        .collect()
}
```

`filter(|(_, view)| ...)` destructures each `(String, Vec<ResolveResponse>)` pair right in the closure's parameter list; `_` ignores the node name, which the `map` after it picks up again. `all` and `any` short-circuit like Python's, and `is_some_and` turns "the node lists the service, and it has this backend" into one `bool` without a `match` on the `Option`.

Matching a backend to an instance took a helper, because the two sides don't name it the same way. A node lists its own instances under their ids, `default__queue-0`. It lists another node's under the id the catalogue gives them, `node-2:10.0.1.7:31022`, with the execution generation after that when it's known, because the catalogue keys a backend by where it listens. `backend_is_instance` in `src/onion/service_map.rs` accepts either: the same id, or an id that starts with the instance's node name and a colon and has the instance's host port. It sits right next to `catalog_instance_id`, the function that builds the second form, and `a_views_backends_are_recognised_as_the_instances_nodes_report` runs a real merged view through it, so the two can't drift apart quietly.

The ready check itself grew one clause, and one more Rust idiom:

```rust
let ready = evidence.desired_replicas == 0
    || (running >= wanted
        && rolled_out != Some(false)
        && evidence.rollout_failed.is_none()
        && unrouted.as_ref().is_none_or(Vec::is_empty));
```

`unrouted` is an `Option<Vec<String>>`: `None` when the app serves no port, or when the routing couldn't be read. `as_ref()` borrows the vector inside instead of moving it out, and `is_none_or(Vec::is_empty)` reads "not checked, or nobody left", passing the method itself where Python would want a `lambda`.

What counts as "couldn't be read" took a little care. An entry node running 0.3.4 doesn't relay `v1/resolve`, so it answers 404 for every node. Then the wait goes by the instances alone, as it did before, and prints once that it can't check routing. Any other failure (a timeout, a leader election mid-read) fails that whole look, and the wait asks again a second later. Treating a transient error as "no routing to check" would have said ready too early, which is the bug we were fixing.

A cold review of the change found the same mistake one level down. Each node's `/v1/resolve` goes through that node's agent loop, which is at its busiest straight after a deploy, so on a loaded cluster every relayed read can miss its five-second timeout. Then `views` is empty, `unrouted_nodes` has nothing to iterate and returns an empty list, and an empty list read as "every node routes". The app came out ready with `routable: true`, having checked nothing. Now a node that answered for its instances but not for its routing is *unseen*, and an unseen node holds the wait as an unrouted one does. The two lists travel together:

```rust
struct Routes {
    unrouted: Vec<String>,
    unseen: Vec<String>,
}

impl Routes {
    fn routable(&self) -> Option<bool> {
        if !self.unrouted.is_empty() {
            Some(false)
        } else if !self.unseen.is_empty() {
            None
        } else {
            Some(true)
        }
    }
}
```

`routable` is the JSON field, so the three answers matter: `false` when some node is seen not to route, `null` while one hasn't said, and `true` only when every node that answered does. An `Option<bool>` is the natural Rust type for "yes, no or unknown", and `serde` writes `None` as `null` with no extra code. A node that didn't answer at all, for its instances or its routing, still doesn't hold the wait: its instances aren't counted either, and a node that's down shouldn't stop an apply.

The same review asked what happens to the old version during an update. The wait asks for a route to every running replica, and a replica on a node the app moved off can still report `running` while it drains, after every node has withdrawn its route. Could the rollout already count as finished by then? It can. The leader releases a rollout once every node the app is *placed on* runs the new spec, with exactly as many instances as placed (a draining one still counts, so an old instance on a placed node holds the release back). A node the app was moved off isn't in that check at all. So `--wait` now asks for routes only to replicas on nodes in the app's placements; on a standalone node there are no placements, and every replica counts. `a_leaving_replica_on_a_node_the_app_moved_off_isnt_waited_on` holds that line, and `a_node_that_shows_its_instances_but_not_its_routing_holds_the_wait` the first.

`apply_wait_returns_only_once_every_node_routes_to_the_service` in `tests/placement.rs` applies a two-replica `queue` and a three-replica worker three times on a real three-node cluster, and reads every node's view the moment the wait returns, without polling. Before the fix it failed on the third round: one node routed to one of the queue's two replicas. That's the evidence that the gap was propagation, not the eBPF program.

### Why userspace DNS, not eBPF?

The original design called for fully in-kernel DNS interception using `cgroup/sendmsg4` and `cgroup/recvmsg4` eBPF hooks. We tried it. It doesn't work *at those hooks*.

The problem is that these hooks let you modify the *destination address* of a UDP sendmsg, but they can't read the *packet payload*. You can redirect where a DNS query goes, but you can't parse the query name or synthesise a response. The BPF helper you'd need (`bpf_msg_pull_data`) only works with `SK_MSG` programs (stream parsers for TCP), not cgroup socket address hooks.

That isn't the same as saying eBPF can never answer DNS. TC and XDP packet hooks can read and rewrite packet bytes. The review proof in `poc/dns-tc/` did exactly that: a bounded TC-ingress parser answered mapped `.internal` A queries, repaired checksums and redirected replies into a container namespace without sending matched queries upstream. It also showed the bill. IPv6, TCP fallback, fragments, EDNS, lifecycle, map ownership and observability all become a second DNS implementation we would still need to back with userspace for other runtimes. So TC is feasible, but it isn't the simpler production design today.

So we run a userspace DNS responder instead. It lives in `src/onion/dns.rs`: a `tokio::select!` loop reading from a UDP socket, plus a TCP listener for large answers. Bun configures containers' `/etc/resolv.conf` to point at the responder, and it handles the rest. For `.internal` names, it looks up the service map and responds. For everything else, it forwards to the upstream resolver.

Names are namespace-qualified: `<app>.<namespace>.internal`. A query for
`api.payments.internal` resolves the `api` service in `payments`, and
`api.default.internal` resolves the other `api`, each to its own VIP.

What about a bare `redis.internal`? Our first answer was "the node's default namespace", which is convenient right up until two tenants on one node both run Redis. A short name only means something if we know who asked. So the responder looks up the packet's source address in a table that Runc maintains: it binds each container address to its namespace when it creates the network, before the workload starts, and withdraws the binding before teardown. The table travels to the DNS task over a `watch` channel, the same trick we'll use for the service map below. An unknown or ambiguous source gets `REFUSED` for a short name; qualified names work for everyone, and no `.internal` query is ever forwarded upstream. The old `dns.default_namespace` setting is now a config error, because an operator's preference can't tell us which workload sent a packet.

The cost is ~50 microseconds per DNS lookup (localhost UDP round trip). That's 10x faster than CoreDNS over the pod network, but it's not zero. Most applications cache DNS results anyway, so this hit happens once per connection lifetime, not per request.

The connect rewrite — the part that actually matters for latency — is still fully in-kernel eBPF. Once your app has the VIP from DNS, every `connect()` call is rewritten at zero cost.

### TCP, and who's allowed to ask

The responder answers `.internal` over both UDP and TCP. A resolver retries over TCP when a UDP reply comes back truncated (the TC bit set), so a UDP-only responder would leave that retry hanging with nobody home. Our answers are small — a single A record with a 4-byte VIP — so truncation is rare, but "rare" isn't "never," and a half-bound responder is a subtle way to lose DNS for one query in a thousand. TCP frames each message with a 2-byte length prefix; the listener reads the length, reads that many bytes, answers, and closes.

The forwarding side had a hardcoded assumption that took a while to surface, because it only bites on networks we don't run on:

```rust
let socket = UdpSocket::bind("0.0.0.0:0").await.ok()?;
socket.connect(upstream).await.ok()?;
```

`0.0.0.0` is the IPv4 wildcard. Point `upstream` at an IPv6 resolver and `connect` fails, `ok()?` turns that into `None`, and the caller sends SERVFAIL — so on a v6-only network *every* non-`.internal` query fails. And it fails in the least helpful way possible: "DNS is broken" rather than "your upstream is v6 and I only speak v4". The socket now binds the family the upstream actually uses.

There's a general shape here. `0.0.0.0` and `127.0.0.1` are so familiar they stop reading as *choices* — they look like "the network" and "here" rather than "IPv4, specifically". Whenever a literal address is baked into code, it's worth asking what happens when someone's world is v6, because the answer is usually "nothing works and the error blames the wrong component".

Not everyone gets to ask, though. The `.internal` zone is a map of the cluster's internal topology, and the responder also forwards ordinary public names. Neither service should be exposed as an open resolver. Every query is gated by a source ACL: loopback and the private ranges containers live in (RFC 1918, plus the `100.64.0.0/10` CGNAT block Lima and runc bridges hand out) are served; a query from a public address gets REFUSED — not answered, not forwarded, refused. The check is a small method on the config:

```rust
pub fn allows(&self, src: IpAddr) -> bool {
    match src {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || /* CGNAT, VIP range */
        }
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}
```

### Whose resolver?

Forwarding needs somewhere to forward *to*. For a long time `[dns] upstream` defaulted to `8.8.8.8:53`, and nothing ever read the host's own `/etc/resolv.conf`. That works on a laptop on home broadband. Now picture the 0.3.0 target: a rack in an office whose firewall blocks outbound port 53, and whose internal names (`git.corp.example`) only resolve on the office resolver. Every container's external lookup fails, and the ones that get out tell Google about your internal hostnames. The whitepaper had promised the host's resolvers all along.

So `upstream` is now an `Option<String>`, and `None` means "ask the host". Bun reads the `nameserver` lines once at start:

```rust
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
```

If you're coming from Python, this is a generator pipeline; from Go, it's the loop you'd write by hand. `lines()` and `split_whitespace()` hand out borrowed `&str` slices of `contents`, so nothing is copied until `collect()` builds the `Vec`. `filter_map` keeps only the closures that return `Some`, which lets one step both pick `nameserver` lines and drop addresses that don't parse (a comment, or a link-local `fe80::1%eth0`, whose zone suffix `IpAddr` can't hold). Matching on a tuple of two `Option`s is a neat way to say "the first word is `nameserver` and there is a second one" without indexing into a `Vec` that might be short. The type annotation on the `map` closure, `|ip: std::net::IpAddr|`, is what tells `parse()` two lines up which type to produce: Rust infers a generic call's type from how its result is used later.

Two things can't come from the file. resolv.conf has no syntax for a port, so every nameserver answers on 53. And a host resolver that is Bun itself would turn each external query into an endless loop, so we drop any address equal to the responder's own. The configured listen address is only half the story, since `0.0.0.0:53` becomes the runc gateway at start-up, so Bun filters again once the real address is known. If nothing usable is left, DNS is on and there's nowhere to send external names: Bun refuses to start and tells the operator to set `[dns] upstream`. That's the same fail-closed reasoning as the next section.

The responder now holds `upstreams: Vec<SocketAddr>` and tries them in order, giving each the per-query timeout before moving on, which is what glibc does with several `nameserver` lines. A dead first resolver costs a slow lookup, not a failed one. Only one slow lookup, though: the next section explains how the responder remembers it.

We considered re-reading resolv.conf when it changes, as systemd-resolved and DHCP clients rewrite it. We didn't, yet: on a server the file is stable, a restart picks up a change, and an inotify watcher is one more task that has to be correct.

### Fail closed, not open

One more change worth calling out. The original responder was spawned as a detached best-effort task: if it couldn't bind its socket, the error was logged and the node carried on. That's the wrong default. A node that's advertising service discovery but has no resolver is worse than one that refuses to start — the apps deploy, look healthy, and then can't find each other. Bun now binds both UDP and TCP *before* it starts the agent or publishes readiness. Either bind failing aborts startup. If the serving task later exits, its supervisor cancels Bun so the reporting lease expires and the scheduler withdraws the capability. Config validation catches the related trap earlier still: a VIP the responder hands out only routes because the eBPF connect hook rewrites it, so enabling `[dns]` with `[ebpf]` turned off is rejected outright rather than deploying an app whose VIP silently goes nowhere.

There's an ordering snag. The runc gateway address doesn't exist until we create the first workload veth, but we refuse to create that workload until DNS is bound. Binding `0.0.0.0:53` would dodge the race, then collide with `systemd-resolved` and expose port 53 on unrelated interfaces. Linux gives us a narrower tool: `IP_FREEBIND` lets a socket bind one address before an interface owns it. Bun treats the default `0.0.0.0:53` setting as "derive my runc gateway", then binds that derived address with `IP_FREEBIND`.

Rust's standard networking API doesn't expose `IP_FREEBIND`, so this tiny boundary calls `setsockopt`, `bind` and `listen` through `libc`. That's `unsafe`: we're telling Rust that the raw file descriptor and pointers satisfy contracts the compiler can't prove. Each block has a `// SAFETY:` explanation, and the descriptor moves straight into `OwnedFd` so early returns still close it exactly once. The unsafe part is small. The policy around it remains ordinary safe Rust.

### A DNS server that doesn't fall over

The first version of the responder worked in the demo and would have been a disaster in production. It's worth listing what was wrong, because every one of these is a classic UDP server mistake:

1. **One bad packet killed it.** The receive error propagated with `?` straight out of the serve loop. On UDP, `recv_from` can fail for reasons that have nothing to do with your socket — an ICMP port-unreachable from a previous send, for instance. One of those and every container on the node lost DNS until the next restart.
2. **Forwarding was serial.** Upstream queries were awaited inline in the serve loop, on one shared socket. One slow upstream exchange meant every other query — including instant `.internal` lookups — queued behind it.
3. **Replies weren't checked.** The shared upstream socket accepted a datagram from anyone, and whatever arrived first got relayed to the client. Classic cache-poisoning surface.
4. **Unknown `.internal` names leaked upstream.** Ask for `secret-project.internal`, get no local match, and the query — internal service name and all — went to 8.8.8.8.
5. **Every query type got an A record.** AAAA, MX, whatever: here's an IPv4 address. Resolvers get very confused by that.

The hardened version fixes each in turn. Receive errors log and `continue` — the loop is never allowed to die. Public-name forwards spawn a task each (bounded by a `Semaphore` with 64 permits, so a query flood can't spawn unbounded tasks; see below for how those permits are shared), and each forward uses a *fresh connected socket*: `connect` makes the kernel drop datagrams from any other source, and we additionally check the reply's transaction ID against the query's. A wrong-ID reply — a spoof or a stale packet — is ignored and the client eventually gets SERVFAIL, never the attacker's bytes.

External answers need TCP too. A resolver that receives a UDP answer with the truncated flag retries the same question over TCP against its configured nameserver, which is our node. The TCP listener relays external questions to the configured upstream over TCP, reads the two-byte length prefix, and allows the full 65,535-byte DNS frame. The 4 KiB UDP buffer would defeat the point of that retry. A timeout covers connecting, writing and reading, and we check the response's transaction ID, operation and complete question before passing it on. Internal names still stay local, and the source ACL applies before either path. The regression test serves a valid answer larger than the UDP buffer and exercises both a UDP retry and a direct TCP request, with wrong-ID and wrong-question frames arriving first.

The responder is now properly authoritative for `.internal`: unknown names get NXDOMAIN locally and are never forwarded, AAAA on a known name gets an empty NOERROR ("the name exists, it just has no IPv6"), and unsupported types get NOTIMP. Not one internal byte reaches the upstream.

That still left the node's 64 forwarding slots as one pool for every container on it, and the November 2026 audit found two ways to drain it (#2384). Picture `/etc/resolv.conf` listing `10.0.0.2` then `10.0.0.3`, and `10.0.0.2` dies. Every external lookup now waits the full 2 s on it before asking `10.0.0.3`, so each one holds a slot for 2 s, and the node manages 64 / 2 = 32 external lookups a second. Everything past that gets SERVFAIL. Or picture one container looping over a name whose servers never answer, forty times a second. It holds all 64 slots on its own, and every other tenant on the node loses external DNS.

Three changes fix it, all in a `Forwarder` that the UDP and TCP loops share through an `Arc`:

1. **A dead upstream goes to the back of the queue.** Each upstream has an `AtomicU64` holding when it last failed to answer (milliseconds since the responder started, plus one, so that zero can mean "fine"). `upstream_order` uses `Iterator::partition` to split the indices into healthy and recently failed, and tries the failed ones last for 10 s. They're still tried, since a failed upstream may be the only one left. An answer clears the mark. Atomics rather than a lock, because every forward reads them and none needs more than one number.
2. **Each source gets a quarter of the slots.** `SourceShares` counts in-flight forwards per source address, and a source holding 16 gets SERVFAIL at once while the other 48 stay free. The count drops in `SourceShare`'s `Drop`, so a forward that times out, fails or panics gives its slot back the same way. `drop` can't `.await`, so this is one of the few places we use `std::sync::Mutex`: the lock covers one counter update and never crosses an `.await`. If a thread panicked holding it, `lock()` returns a `PoisonError`; `unwrap_or_else(PoisonError::into_inner)` takes the map anyway, because a counter is still a counter. The TCP listener takes the same share of its 64 connections.
3. **A small positive cache.** A complete NOERROR answer with records is kept for its smallest TTL, capped at 30 s, up to 1,024 answers. It's keyed on the lowercased name, the type and whether the client sent EDNS, so a client that can only take 512 bytes never gets an answer sized for one that can take more. A hit gets the new query's transaction ID and the client's own question (some resolvers randomise the case of the name and check the echo), with each TTL reduced by the time it spent in the cache. NXDOMAIN, empty answers and failures aren't cached. A negative cache would save more lookups, but it would also keep a name dead for 30 s after someone creates it, and we'd rather pay the lookups.

`tests/suite/dns.rs` has a test for each: the second lookup past a dead first upstream answers in under 200 ms (it took 400 ms, the test's timeout, before), a source's seventeenth simultaneous query gets SERVFAIL, a second source still gets forwarded while the first holds its share (Linux only, since macOS has no `127.0.0.2`), and a repeated name reaches the fake upstream once.

A later audit sent a question with the last byte of its class field missing. We answered it anyway. The hand-rolled decoder read the name and type, trusted the header's counts, and assumed the rest was fine. Rather than patch our own parser one hole at a time, we swapped it for Hickory's protocol codec (just the wire format, with no resolver or DNSSEC engine attached) and kept only the policy on our side:

```rust
let mut decoder = BinDecoder::new(packet);
let message = Message::read(&mut decoder).ok()?;
if !decoder.is_empty()
    || message.metadata.op_code != OpCode::Query
    || message.queries.len() != 1
    // ... more admission checks ...
```

`&mut decoder` lends the decoder exclusively to `Message::read`, which advances its cursor as it parses. `.ok()` turns the `Result` into an `Option`, dropping the error, and `?` on an `Option` returns `None` from `decode_query` early. Here `None` means "drop this packet", never "answer with nothing". After parsing we insist the decoder consumed every byte (`is_empty()`), so trailing junk is an error rather than something we politely ignore. The test corpus includes every truncation of a valid query, a compression loop, overlong names and a literal dot inside a label, and each case must be followed by a valid query that still succeeds.

The Rust-flavoured part is how the responder reads the service map. The agent *owns* its `ServiceMap` — it mutates it freely inside its event loop, no locks. Sharing it with the DNS task via `Arc<RwLock<…>>` would have meant threading lock acquisitions through dozens of agent call sites. Instead the agent publishes a *snapshot* on a `tokio::sync::watch` channel every time the map changes (the same moment it rebuilds the routing table). A watch channel holds exactly one value — the latest — and the responder reads it with `borrow()`, no await, no contention. The cost is a clone of the map per change; deploys are rare and maps are small, so that's a bargain for keeping the agent lock-free. Go programmers will recognise the shape: don't share memory, communicate — except here the borrow checker enforces it.

A `borrow()` isn't free in one way, though: the `watch::Ref` it returns holds the channel's read lock until it's dropped, and a reader queues behind a waiting writer. Two tasks that each hold one channel's borrow while taking another's, in opposite orders, can deadlock their worker threads, which is why the project's rule is never to hold two at once (#1273, #1433). The responder broke it quietly until the 0.3.0 review ([#2045](https://github.com/reliaburger/reliaburger/issues/2045)): it kept the source-namespace borrow alive to the end of `answer_internal` while it took the fault and service-map borrows. No writer held them the other way round, so it never hung, but nothing stopped one from starting to. Now it copies the namespace out in one statement, `.borrow().namespace(src).map(str::to_owned)`, and the temporary `Ref` is dropped at the semicolon, before the next borrow. The borrow checker can't catch this one, because each borrow is fine on its own; only the order across tasks is wrong.

Containers find the responder through an old-fashioned mechanism: `/etc/resolv.conf`. Runc writes a per-instance file in the OCI bundle and bind-mounts it read-only at `/etc/resolv.conf`; it never edits the shared unpacked image rootfs. The file names the node-side veth gateway, not host loopback. `resolv.conf` has no port syntax, so only port 53 is valid.

Kubernetes manifests don't say `redis.internal`, though. They say `redis:6379`, or `redis.default` to cross a namespace, because a pod's `resolv.conf` carries a search list. Ours does too now, for a container in `payments`:

```text
nameserver 10.0.2.1
search payments.internal internal
options ndots:2
```

A resolver appends each search suffix in turn to any name with fewer than `ndots` dots, before trying it as written. So `redis` becomes `redis.payments.internal` (the caller's own namespace), and `redis.default` becomes `redis.default.payments.internal` and then `redis.default.internal`. That first attempt can't exist, and the responder has to say so with NXDOMAIN. It used to answer REFUSED, and glibc and musl both treat REFUSED as "stop searching", so `redis.default` quietly failed. Why `ndots:2` rather than Kubernetes' 5? With 1, `redis.default` would go upstream as written before the search list, leaking an internal name to the public resolver. With 5, `api.stripe.com` would pay three local misses before its real lookup. Two covers both short forms and costs a two-label external name like `example.com` two node-local NXDOMAINs.

Rootful runc is the supported transparent DNS path today. Rootless runc now has supervised slirp networking and published ports, but it still has no route to the node's port-53 responder or resolver injection. ProcessGrill doesn't install a resolver into the host, and Apple Container has no DNS injection in its adapter. Enabling `[dns]` with any of those runtimes fails before adoption or workload creation. The live node capability records readiness, IPv4/IPv6 support and workload reachability; a DNS-enabled scheduling pass excludes nodes that can't prove all three.

### Testing service discovery

How do you test code that runs in the kernel? Two approaches, at different levels of fidelity.

**Unit tests on the data model.** The `ServiceMap`, `VirtualIP`, and `#[repr(C)]` types are pure Rust. We test them normally — register a service, add backends, verify resolve returns the right data. These run on any platform, no kernel required:

```rust
#[test]
fn register_and_resolve() {
    let mut map = ServiceMap::new();
    let id = ServiceId::new("default", "redis");
    let vip = map.register(&id, 6379, None).unwrap();
    let entry = map.resolve(&id).unwrap();
    assert_eq!(entry.vip, vip);
    assert!(entry.backends.is_empty());
}
```

And the collision the whole refactor exists to kill gets its own test — the same name in two namespaces must produce two VIPs:

```rust
#[test]
fn same_name_two_namespaces_get_distinct_vips() {
    let mut map = ServiceMap::new();
    let a = map.register(&ServiceId::new("default", "api"), 3000, None).unwrap();
    let b = map.register(&ServiceId::new("payments", "api"), 3000, None).unwrap();
    assert_ne!(a, b);
}
```

**Integration tests through the agent.** We spin up a real `BunAgent` with `ProcessGrill`, deploy an app via the HTTP API, and then call `/v1/resolve/{name}` to verify the service map was populated correctly. These tests exercise the full deploy → register → add_backend → resolve flow without touching eBPF:

```rust
#[tokio::test]
async fn deploy_app_with_port_registers_in_service_map() {
    let harness = TestHarness::start().await;
    harness.client.apply(&app_with_port_config()).await.unwrap();

    let info = harness.client.resolve("redis").await.unwrap();
    assert_eq!(info.app_name, "redis");
    assert_eq!(info.port, 6379);
}
```

The `stop_app_removes_from_service_map` test verifies the other end: deploy, resolve succeeds, stop, resolve returns 404. And `vip_is_deterministic_across_agents` deploys the same app on two independent agents and verifies they assign identical VIPs — proving the deterministic hash works without any coordination.

**eBPF program tests** load real eBPF programs into a real kernel and verify the connect rewrite actually happens. This is the test that matters most. They're gated two ways at once: the BPF loader code only compiles under the `ebpf` Cargo feature (it pulls in the `aya` crate), and the tests only run when `RELIABURGER_EBPF_TESTS=1` is set. So the full incantation on a Linux box with cgroup v2 is:

```sh
RELIABURGER_EBPF_TESTS=1 cargo test --features ebpf --test ebpf
```

Forget the feature flag and the tests don't even compile in; forget the env var and they compile but skip. Both switches, on purpose — eBPF needs root and a recent kernel, so it must never be part of the default `cargo test`.

```rust
#[tokio::test]
async fn ebpf_connect_to_vip_rewrites_destination() {
    let mut ebpf = OnionEbpf::load(&obj_dir, "/sys/fs/cgroup".as_ref()).unwrap();

    // Start a TCP listener — this is our "backend"
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_port = listener.local_addr().unwrap().port();

    // Tell the BPF map: VIP 127.128.x.y:9999 → 127.0.0.1:{backend_port}
    let vip = VirtualIP::from_app_name("test-service");
    // ... populate service map and sync to BPF ...

    // Connect to the VIP. If this succeeds, the kernel rewrote the address.
    let vip_addr = SocketAddr::new(vip.0.into(), 9999);
    let stream = TcpStream::connect_timeout(&vip_addr, Duration::from_secs(2));
    assert!(stream.is_ok());  // The eBPF program did its job
}
```

The application connects to `127.128.x.y:9999`, an address that doesn't exist anywhere. But the eBPF `connect4` hook intercepts the syscall, looks up the VIP in the `backend_map`, finds our listener at `127.0.0.1:{backend_port}`, and rewrites the destination before the TCP handshake starts. The connection succeeds. If the eBPF program weren't attached, you'd get `ECONNREFUSED` (nobody's listening on that VIP).

We also test the failure cases: connecting to a VIP with no backends is refused with `ECONNREFUSED`, a policy refusal (another namespace, a Smoker fault) gets `EPERM`, and connecting to a non-VIP address passes through untouched.

### Refused, not forbidden

One surprise: returning 0 from a `cgroup/connect4` hook gives `EPERM`, not `ECONNREFUSED`. The kernel reads "BPF program returned 0" as "permission denied". For a long time we thought that was a subtle distinction that only mattered to applications that told the two apart, and that most don't.

People do, though. In the 0.3.3 examples gallery a worker connected to a Redis `queue` that had just been applied, and for seven seconds every worker logged `Could not connect to Redis at queue:6379: Operation not permitted` (#2570). Anyone reading that goes looking for a firewall rule or a missing capability. Nothing was forbidden. The service simply had no backend on that node yet. A missing backend is the same situation as a port with nothing listening, so it should look the same: `ECONNREFUSED`, which every client library already knows to retry.

So `route_vip` now returns one of three verdicts instead of a pointer or `NULL`:

```c
enum route_verdict {
    ROUTE_BACKEND,  /* rewrite to the backend route_vip chose */
    ROUTE_DENY,     /* lease, fault or isolation: return 0, EPERM */
    ROUTE_REFUSE,   /* no backend, or none healthy: ECONNREFUSED */
};
```

A deny still returns 0. A refusal can't, since 0 always means `EPERM`. Linux 5.18 added `bpf_set_retval()`, which lets a cgroup hook choose the errno, but Onion supports kernels back to 5.8, and an object that calls a helper the kernel doesn't have fails the verifier and doesn't load at all. Instead the hook says yes and rewrites the destination to `127.0.0.1` port 0. Nothing can listen on port 0 (binding it hands you an ephemeral port instead), so the kernel answers the SYN with a reset and `connect()` fails with `ECONNREFUSED`, synchronously for a blocking socket, and through `SO_ERROR` for a non-blocking one. The v4-mapped path in connect6 does the same with `::ffff:127.0.0.1`.

The order of the checks matters more than it did. Isolation now runs before the backend count, so a caller from another namespace gets `EPERM` whether the service has backends or not. Otherwise the difference between "refused" and "denied" would tell it whether a service it can't reach has any replicas.

Our first version still leaked one thing, and a cold review caught it. The map is keyed by VIP *and* port, and when the lookup found nothing, `route_vip` refused at once, before isolation could run. So a caller in namespace A connecting to B's VIP got `EPERM` on the port B's service declares and `ECONNREFUSED` on every other port, and could find the declared port by trying them. (That the service exists was never secret: Onion DNS answers `<app>.<namespace>` across namespaces.) The fix can't run the isolation check there, because with no entry there's no owner to check against. So it asks the only question it can answer, whether the caller belongs to a namespace at all:

```c
if (!val)
    return source_namespace(bpf_get_current_cgroup_id()) ? ROUTE_DENY : ROUTE_REFUSE;
```

A caller bound to a namespace is denied a VIP and port no service holds, as isolation would deny it another namespace's service. Only a caller outside every namespace, which isolation never limits (a host process, or the test runner), is refused. The cost is that a workload dialling the wrong port of its *own* service gets `EPERM` again, as everyone did before 0.3.5. The precise answer would need a second map from VIP alone to its owner, which is more state to keep in step for a case where the client is wrong anyway. `another_namespaces_vip_is_denied_on_every_port` tries both ports from both namespaces.

The refusal had a second blind spot: `cgroup/connect4` runs for UDP `connect()` too. For TCP, port 0 on loopback means a reset and `ECONNREFUSED`. A UDP socket has no handshake, so the connect *succeeds*, every `send` succeeds, and the kernel's "port unreachable" only shows up as an error on a later `recv`, which a fire-and-forget client (statsd to a service VIP, say) never calls. Its datagrams would vanish without a word. So the refusal is for stream sockets only; anything else is still denied with `EPERM`, which fails at `connect()` where the client can see it:

```c
case ROUTE_REFUSE:
    if (ctx->type != SOCK_STREAM)
        return 0;  /* UDP: EPERM at connect(), not datagrams sent nowhere */
```

`ctx->type` is the socket's type, one of the fields a `bpf_sock_addr` program may read. `a_udp_connect_to_a_vip_with_no_backend_fails_at_connect` connects a UDP socket over IPv4 and over a v4-mapped IPv6 address, and checks TCP to the same VIP is still refused. And a lapsed view lease (§ "When a node goes quiet") stays a denial: when healthy backends exist but the lease rules them all out, that's this node refusing to route, not an empty service. `an_empty_service_in_another_namespace_is_still_denied` and `a_vip_whose_backends_are_all_unhealthy_refuses_the_connection` in `tests/ebpf.rs` hold both lines.

### connect4 has a sibling

The name `cgroup/connect4` gives it away: this hook only sees IPv4 `connect()` calls. IPv6 connects go through a separate hook, `cgroup/connect6`, and for a long time we simply didn't attach one. For the VIP rewrite we thought that was fine, since VIPs live in `127.128.0.0/16` and are v4 by construction (it wasn't, as we'll see in a moment). For the egress policy that later grew inside this same program (Chapter 10), it was a hole you could drive a truck through: any dual-stack workload could bypass its entire allowlist by connecting over IPv6. Phase 12b added `onion_connect6` to the same object file and attaches it right next to connect4. It does no rewriting (there are no v6 VIPs to rewrite), it's pure policy.

Every health tick checks that both hooks are still attached and the enforcement map is intact. One observation drives two decisions: stopping workloads that need enforcement the kernel no longer provides, and the readiness the node advertises for that tick. Using a single reading for both means the scheduler never hears "enforcing" from a node that has just stopped its workloads for not enforcing.

One wrinkle worth knowing about: a dual-stack socket reaching an IPv4 server goes through *connect6* with a "v4-mapped" address, `::ffff:a.b.c.d`. The connect6 hook has to spot that pattern and judge the connection against the IPv4 policy, or the mapped form becomes yet another bypass. The kernel also insists that `user_ip6` is read in 32-bit chunks — the verifier rejects byte-wise loads from that context field.

We got the policy half of that right and missed the other half for a year. "It does no rewriting" was true, and that was the bug (#2460). The JVM and .NET open `AF_INET6` sockets by default whenever the kernel has IPv6, and a container's network namespace does (its loopback carries `::1`). So a Spring Boot app connecting to `redis.internal` called `connect()` with `::ffff:127.128.12.34`, connect6 waved it through untouched, and the kernel looked for a listener on the VIP itself. There isn't one. Every internal service refused the JVM, while Go, Python and Node apps on the same node, which use `AF_INET`, worked fine. The test that settled it, `a_v4_mapped_connect_to_a_vip_reaches_a_backend`, copies the IPv4 rewrite test and changes one line: it connects to `vip.to_ipv6_mapped()`. Rust opens an `AF_INET6` socket for a `SocketAddr::V6`, so that's the JVM's path. Before the fix it got `ECONNREFUSED`.

The fix moves everything connect4 did for a VIP (the view lease, the Smoker fault lookup, the backend lookup, namespace isolation and the round-robin pick) into one `static __always_inline` function, `route_vip`, that takes the VIP and port and returns the chosen `struct backend_endpoint *`, or `NULL` to deny. connect4 writes the result into `user_ip4`; connect6 writes it into `user_ip6[3]`, the last 32-bit word, and leaves the `::ffff:` prefix in the first three. `__always_inline` matters here: it makes the compiler paste the body into both programs, so the verifier checks each copy on its own and never has to follow a pointer into a map value back out of a function call. A second test, `a_lapsed_view_lease_refuses_a_v4_mapped_remote_vip`, shows the fence comes along with the rewrite. A lapsed lease refuses a remote backend over IPv6 just as it does over IPv4, and a Smoker drop or partition fault, which sits in the same helper, applies too.

The verifier's rules can also tighten under you. The connect hook picks a backend with `idx = (rr + i) % val->count`, then checks `idx < MAX_BACKENDS` before reading `val->backends[idx]`. That satisfied every kernel we'd run, until GitHub's runners moved to Ubuntu 26.04 and Linux 7.0, which refused to load the program: "math between map_value pointer and register with unbounded min value is not allowed". The newer clang there computes the modulo in a 32-bit register, and the 7.0 verifier treats that result's upper half as unknown, so the 32-bit comparison no longer bounds the 64-bit register that does the indexing. Bun couldn't start at all, because a node with Onion enabled won't run without its hook (#1557). The fix masks the index in 64 bits, `slot &= MAX_BACKENDS - 1`, kept honest by a `_Static_assert` that `MAX_BACKENDS` is a power of two. Our first try masked the 32-bit `idx`, and CI on 26.04 refused it again: clang knew `idx` was already below 32 and dropped the mask as redundant. An empty `asm volatile("" : "+r"(slot))` hides the value from the compiler, so the mask stays in the object code. The lessons for eBPF code: a bound the verifier has to infer through a comparison is a bound a newer kernel or compiler may stop inferring, and a bound you add for the verifier's sake is one the optimiser may delete, so check the disassembly. CI then pinned its Linux runners to `ubuntu-24.04` until the rest of 26.04 worked, and the rest was `sudo` itself: 26.04's default is sudo-rs, which ignores `-E`, so every privileged step ran as root without the runner's `CARGO_HOME` or the job's variables. `scripts/ci/as-root` now hands root the environment as arguments to `env`, which both sudos honour, and a `privileged Linux (Ubuntu 26.04)` job runs `make test-linux` on Linux 7.0 beside the 24.04 one, so the next verifier change shows up on a pull request rather than on the day GitHub moves `ubuntu-latest` (#1559).

While we were in there, we fixed how a defective object file fails. The map handles used to be fetched lazily, deep inside the agent, with `.unwrap()` — a `.bpf.o` missing a map would panic Bun at the first write, minutes or hours after startup. Now the loader validates every required map and program against a single list the moment the object loads, and refuses with the full roster of what's missing. One clear error at load time beats nine scattered panics at use time.

### Isolation on real addresses

Here's a question an audit asked us, and it's worth asking of any isolation story: what does `relish resolve db` print? A VIP, and then the backends: `10.88.0.5:5432` on this node, `192.168.0.2:31001` on another. So what stops a workload in the `shop` namespace from skipping the VIP and dialling `192.168.0.2:31001` directly?

For a long time, nothing. The namespace check lived inside the VIP branch of the connect hook. A connect to anything outside `127.128.0.0/16` went straight to the egress check and, for an app without an allowlist, through. "Cross-namespace traffic is blocked by default" was true for anyone polite enough to use the VIP.

The fix (decision D3-B in the 0.2.0 audit) is a map from real destination to owner. `destination_map` holds three kinds of entry, all rebuilt by the same reconcile that writes `cgroup_namespace_map` and `firewall_map`:

- each backend in the merged service view, at the address the VIP rewrites to: a local container's address and port, or a remote node's address and published host port;
- each backend the replicated catalogue lists on *any* node, this one included, at its node address and host port. That's the DNAT target another node's workload would dial;
- port 0, meaning every port, of each local container address, jobs and delegated task containers included.

The hook now looks up a non-VIP destination, exact port first, then port 0, and runs the same namespace check the VIP path runs. We pulled that check out into two small `static __always_inline` helpers, `source_namespace` and `isolation_denies`, so the VIP path and the real-address path can't drift apart. The same helper runs in `sendmsg4`, and in `connect6` and `sendmsg6` for v4-mapped addresses, because otherwise UDP and dual-stack sockets would each be a new door. (We've learned to count the doors.)

A service's real addresses carry the service's own identity, the same one its VIP carries. That keeps `allow_from` simple: one grant covers both paths. A job publishes no service, so it gets an identity of its own, made from its namespace and name.

What if two owners claim one address? It can happen for a moment: a catalogue entry naming a host port on another node that the node has since reused. Guessing would be a security decision made by accident. Instead, the reconcile marks the address *contested*, and every namespaced caller is refused until the owners agree. In Rust that's one call to the entry API:

```rust
entries
    .entry(key)
    .and_modify(|current: &mut DestinationValue| {
        if *current != value {
            *current = current.contested();
        }
    })
    .or_insert(value);
```

`BTreeMap::entry` hands back a view of the slot for `key`, present or not. `and_modify` runs only when something's there; `or_insert` only when nothing is. One lookup, no `if let Some(...) = map.get_mut(...)` dance, and the borrow checker is happy because the closure borrows the slot, not the map.

Socket hooks only see sockets, though. A raw socket hand-crafts packets that no hook sees. A container holds `CAP_NET_RAW` (it's in Docker's default set), but Bun creates its network namespace before the container exists, so the kernel checks that capability against the node's user namespace and refuses the socket (#1427). That barrier rests on how the namespace was made, so we don't lean on it alone. And a container dialling *any* address at a published host port gets forwarded by the portmap DNAT to whichever container owns that port, after the connect hook has already looked at the pre-DNAT address. So there's a second layer on the forward path: an nftables table, `reliaburger_isolation`, that keeps each local workload address in a per-namespace set and drops a packet from one host veth to another workload's address unless the namespaces match, `allow_from` granted the pair, or it answers an allowed connection. Bun rebuilds the whole table in one `nft -f` transaction whenever the reconcile's answer changes, off the agent loop.

Host `exec` and `script` workloads needed one more piece. They never ran in a cgroup of their own, so the hook couldn't tell which namespace they belonged to, and they bypassed isolation entirely. Now the owned process runtime's execution gate writes `0` to `cgroup.procs` of the workload's cgroup just before it `exec`s the command (writing `0` moves the writer), and the agent binds that cgroup before start, exactly as it does for a container. Be clear about what this buys: a host command running as root can write itself into another cgroup. Isolation keeps honest host commands in bounds; it doesn't contain hostile root code. Processes outside Reliaburger's cgroups (sshd, cron, Bun itself) were never inside the policy and still aren't.

The Lima tests prove each path with a listener on a loopback address of its own, so a test's map entries can't touch another test's traffic: `cross_namespace_connect_to_container_ip_is_denied`, `cross_namespace_connect_to_node_host_port_is_denied`, `allow_from_opens_the_real_address_path_too` and `exec_workload_is_held_to_its_namespace`. One kernel can't host two Buns (only one may own the root cgroup's hooks), so the cross-node case is a catalogue entry naming a "remote" node at its own loopback address.

### Thirty-two bits aren't a name

What goes into those maps to say "namespace `shop`"? A map key has a fixed size and a name doesn't, so we hash the name. For a long time the hash was 32 bits wide, and it had been there since the first release. Is that enough?

It depends on what you're afraid of. With 100 namespaces, the chance that two of them share a number by accident is about one in a million. We could live with that. But nobody has to wait for an accident. The hash is public, and so is everything that goes into it. Somebody who wants the number of `reports/nightly` can try names until one fits. It took one core of a Mac under three minutes to find `guest/ja05bd40a`.

And a job's number was all that a grant held. If the secrets service says `allow_from = ["reports/nightly"]`, then a job called `ja05bd40a` in the `guest` namespace got in too. Your token only lets you deploy to `guest`? That's plenty. You pick the name.

We first thought of refusing a name whose number is taken. Then we did the sums. With 100,000 job names, an honest cluster has two that clash about two times out of three. That rule would annoy people who did nothing wrong, so we widened the hash instead:

```rust
fn of(kind: Kind, parts: &[&str]) -> Self {
    let mut hash = Sha256::new();
    hash.update([kind as u8]);
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    Self(hash.finalize().into())
}
```

`&[&str]` is a slice of string slices: the function borrows a list of names and owns none of them. `kind as u8` turns a fieldless enum into its number. `into()` turns the hasher's output into the plain `[u8; 32]` that `Self` holds; the compiler works out which conversion we mean from the field's type.

We keep all 256 bits. Half would stop somebody who wants to match *your* name. But finding any two names that match each other takes only the square root of the tries, about 2^64, and you can rent that many. Then you'd only have to talk somebody into using one of the two. The full hash closes that as well. What does it cost? We repeated a UDP `connect` a few million times before and after. Inside a namespace there's no difference. A connection that needs a grant takes 18 nanoseconds longer, on top of about 300, because the kernel hashes and compares a bigger key. We'll pay that.

Wider keys mean maps of another shape, and the old ones outlive Bun on purpose: they keep the workloads isolated while it restarts. A new Bun can't take them over, so it has to refuse. When should it say so? We first did it where the maps are claimed, and that had a trap. Claiming creates a directory for the ownership record, and a refused start left it behind, empty. After the reboot we'd just asked for, the next start found a directory without a record, and refused for good. Now `refuse_foreign_rules` asks first, and only reads. Its test refuses, clears the pins as a reboot would, and starts again.

Why the length in front of each part? Because `a/b` + `c` and `a` + `b/c` are the same text once you join them with a slash, and then no hash in the world can tell them apart. The kind in front does the same job for a namespace and a job with the same name.

The result is a type, `KernelIdentity`, not a number. That helped more than we expected. The old code had three sorts of `u32` (a namespace, an app and a job), and one of them was also "contested" if it was `0xFFFFFFFF`. Two more cases were told apart by setting the top bit. A `u32` lets you do that. The new type has no spare values to borrow, so "contested" had to become a field, and the code got easier to read.

`a_job_cant_use_a_grant_that_names_another_job_with_the_same_32_bit_number` runs the attack against the real kernel hook, with exactly those two names. We wrote it while the hole was still there, and it passed by getting in. Now it passes by being refused.

### Running Linux tests from a MacBook

Here's a problem we hit early: most of the interesting tests need Linux. Network namespaces, veth pairs, runc containers, eBPF programs — none of these exist on macOS. You could push to CI and wait, but that's a slow feedback loop when you're debugging a failing test.

Our solution: `relish dev test`. One command that runs all the Linux-gated tests inside a Lima VM on your Mac. If you've been following along, you already have the `relish` binary — it's `cargo run --bin relish` or just `relish` if you've added `target/debug` to your PATH.

```
$ relish dev test              # run everything
$ relish dev test netns        # just the netns tests
$ relish dev test onion        # just the onion tests
```

The first run takes a couple of minutes — it downloads an Ubuntu VM image, installs Rust, runc, slirp4netns, and clang. After that, the VM persists on disk. Subsequent runs go straight to `cargo test`.

The trick is that Lima mounts your home directory into the VM with read-write access. The repo isn't copied — it's the same files. When you edit code on your Mac and run `relish dev test`, the VM compiles your latest changes. The cargo cache and target directory also persist inside the VM, so incremental builds are fast.

Under the hood, `relish dev test` does three things:

1. Creates a Lima VM named `reliaburger-test` if it doesn't exist (4 CPUs, 4GB RAM, Ubuntu Noble).
2. Starts the VM if it's stopped.
3. Runs `limactl shell reliaburger-test bash -c "cd /path/to/repo && cargo test"` with the Linux test env vars set (`RELIABURGER_RUNC_TESTS=1`, `RELIABURGER_NETNS_TESTS=1`).

The VM provisioning script installs everything the tests need:

```yaml
provision:
  - mode: system
    script: |
      apt-get install -y runc uidmap slirp4netns curl build-essential pkg-config libssl-dev clang llvm
  - mode: user
    script: |
      curl https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
```

This is the same idea as `relish dev create` for dev clusters, but focused on testing rather than running a cluster. You don't need three VMs to run `cargo test` — one is enough.

Why not Docker? Two reasons. First, building Rust inside a Docker container on macOS means either bind-mounting the target directory (slow due to virtiofs overhead for the thousands of small files in a Rust build) or keeping it inside the container (losing it on every rebuild). Lima's VM mount is faster because the VM runs a real Linux kernel with a real filesystem. Second, we need to test network namespaces and cgroup operations, which require privileges that Docker-in-Docker handles poorly.

### What we built

Let's step back and see what Onion gives us.

A container calls `getaddrinfo("redis.internal")`. Bun's built-in DNS responder looks up the service map and responds with a virtual IP — one node-local UDP round trip, about 50 microseconds. The container calls `connect()` with that VIP. An eBPF program intercepts the syscall, picks a healthy backend via round-robin from a kernel hash map, and rewrites the destination. The TCP handshake goes directly to the backend. No proxy in the data path, no iptables rules.

Kubernetes needs CoreDNS (a separate Go binary consuming 170MB of RAM), kube-proxy (thousands of iptables rules, O(n) per packet), and often a service mesh sidecar (Envoy, consuming 50-100MB per pod). We need a single binary with a built-in DNS responder, one eBPF program, and a hash map. The eBPF connect hook persists in the kernel — if Bun crashes, running connections keep working. DNS resolution pauses (since Bun runs the responder), but that only affects new connections. Existing TCP sessions are fine. The systemd units we ship make the commonest crash, the OOM killer, less likely: `OOMScoreAdjust=-900` tells the kernel to kill workloads before Bun when memory runs out, and `RestartSec=2` brings Bun back two seconds after any exit. The -900 alone wasn't enough: a child inherits its parent's score, so every container and job Bun started ran at -900 too, and in the 0.2.0 jobs soak the kernel took Bun over a leaking Lima guest agent at -500 ([#984](https://github.com/reliaburger/reliaburger/issues/984)). Bun now starts every workload at +500; Chapter 17 shows how.

We originally planned to do DNS entirely in-kernel too. It turned out the cgroup socket-address hooks we chose can't read DNS packet payloads. A TC proof shows packet hooks can do it, but only by adding a second, deliberately narrower parser and lifecycle. So we went with the pragmatic approach: userspace DNS at 50 microseconds, in-kernel connect rewrite at zero. Pragmatism over purity. We'll revisit TC only if measurements show a material reason.

## Wrapper: The Front Door

Onion handles traffic inside the cluster. But when a browser hits `myapp.com`, that traffic comes from the internet. It can't use VIPs or eBPF hooks — it needs a real port to connect to. Wrapper is the reverse proxy that receives external traffic on ports 80 and 443 and routes it to the right backend.

### Why not just expose the containers directly?

Each container gets a dynamically allocated host port (from `[network] port_range`, 10000-32767 by default). You could map DNS to `node-ip:30891` and call it a day. Three problems:

1. The port changes every time the container restarts or moves to a different node.
2. You'd need one DNS record per container per app. With 10 replicas across 5 nodes, that's 50 records to manage.
3. No TLS termination, no load balancing, no health-aware routing.

A reverse proxy solves all three. External clients talk to `myapp.com:443`, and Wrapper figures out where the traffic should go.

### Architecture

Wrapper runs inside Bun as a set of async tasks — not a separate process, and not a separate runtime either. We originally planned to give it its own tokio runtime with its own thread pool, so a flood on port 80 couldn't starve gossip, Raft or the health checker. The config even had a `worker_threads` knob for it. Nothing ever read the knob, and a setting that pretends to bound resources is worse than no setting, so it's gone. Wrapper shares Bun's one runtime (the project rule: never create a second one), and its protection comes from bounding the work instead.

A limit on requests in flight (default 10,000) answers new ones with 503 once the cap is hit, and a separate cap on open connections (32,768) closes any past it. So a DDoS attacker faces per-IP rate limiting, a global connection ceiling and bounded TLS handshakes, which together cap how much of the runtime a flood can occupy.

A backend's refusal of a WebSocket upgrade belongs to the client too. Until 0.3.4 any answer but `101` became `502 Bad Gateway`, so a backend that said `401 Unauthorized` to an expired session looked like a broken gateway, and the client library reconnected in a loop instead of sending its user to log in ([#2470](https://github.com/reliaburger/reliaburger/issues/2470)). `parse_handshake` now keeps the status code rather than a "was it 101?" flag, and `relay_refusal` hands the client the backend's status, its end-to-end headers and up to 64 KiB of its body, read within what's left of the 30-second handshake deadline, because this path still holds a request permit and a drain count. A connect failure, a timeout or a head that doesn't parse is still 502.

A backend redirect belongs to the external client. Suppose your login handler returns `302`, a `Location` and a session cookie. Reqwest follows redirects by default, so using it unchanged inside a reverse proxy quietly replaces that response with the destination page and drops the login cookie. Both our pooled upstream client and the fresh-connection retry client use `redirect(Policy::none())`. Wrapper forwards the original status, location, cookies and body; the client chooses whether to follow. Tests cover relative and absolute destinations and all five common redirect statuses with POST requests. Neither upstream client contacts the destination on its own.

Streaming responses can stay open longer than thirty seconds. Both upstream clients bound connection setup to thirty seconds, and each route bounds how long the backend may go quiet, thirty seconds unless it says otherwise ("Waiting for a model to think", below). There's no total response lifetime deadline: a server-sent event arriving every second keeps its response alive, while a backend that stops producing bytes still times out. The real listener tests stream for thirty-four seconds through both clients, and separately stall headers and a body after its first chunk. Shutdown still uses Wrapper's bounded drain and cancellation path.

### The routing table

The routing table maps `(host, path)` pairs to backend pools:

```rust
pub struct RoutingTable {
    routes: HashMap<String, Vec<PathRoute>>,
    awaiting_cluster_view: bool,
    // ... plus the certificate modes and the body-limit warnings, later
}
```

Each host maps to a list of path routes, sorted by path length descending. When a request arrives, we extract the `Host` header, find the matching host (case-insensitive), then walk the path routes looking for the first prefix match. Longest prefix wins — `/api/v1` matches before `/api`, which matches before `/`.

The table is rebuilt from the `ServiceMap` whenever apps with ingress config are deployed, stopped, or have health changes. Rebuilding is cheap (microseconds for typical clusters) and writes are behind a `RwLock`. In-flight requests hold a read lock and are never blocked by a rebuild.

An unrelated catalogue update mustn't make a failed backend healthy again. We preserve the active probe verdict when the instance ID and socket address stay the same, including when the agent installs a newly constructed table. The probe loop also reapplies its current verdict on every sweep rather than reporting transitions alone. It resets counters when an instance changes address and checks that address again before updating the table: a probe that finishes after replacement belongs to the old endpoint. Regression tests rebuild an unhealthy route, replace the whole table while failures continue, and allow recovery only after the configured successful probes.

The ingress specs the agent feeds into the rebuild are keyed by `(namespace, app_name)`, not the bare name — the same collision fix as the VIPs. Two teams both running an `api` app, each with its own ingress on its own host, need two independent routes. Keyed by name alone, the second would clobber the first; keyed by the pair, they coexist, and each rebuild looks its backends up through the namespaced `ServiceId`.

The prefix match has a sharp edge that's easy to get wrong. If `/api` is a route, does `/apievil` match it? `path.starts_with("/api")` says yes — and that's a routing bug that hands one app's traffic to another. A prefix should match on a path *segment* boundary: `/api` matches `/api` and `/api/v1`, but not `/apievil`. So the real check is `path == prefix || path.starts_with(&format!("{prefix}/"))`. Small helper, and one of those cases where the naive one-liner is subtly wrong in a way tests catch and eyeballs don't.

One more subtlety in the lookup: stripping the port off the `Host` header. `myapp.com:8080` should look up `myapp.com`. The obvious `host.split(':').next()` works — right up until someone sends an IPv6 literal like `[::1]:8080`, where splitting on the first colon gives you `[`. You have to notice the bracket and keep everything up to the closing `]`. IPv6 punishes every parser that assumes a colon means "port".

And where does the host come from in the first place? Over HTTP/1.1 it's the `Host` header. HTTP/2 moved it into a pseudo-header, `:authority`, and Hyper hands that to us as part of the request URI, not as a header. Most HTTP/2 clients send no `Host` header at all. Wrapper advertises `h2` in the TLS handshake, so every browser and every `curl https://...` speaks HTTP/2 to it. For a while our proxy read only the `Host` header, found an empty string and answered every one of those requests with a 404. No test caught it, because every test client was built HTTP/1-only. So `request_host` asks which protocol it's looking at. Over HTTP/2 the authority is the target, as RFC 9113 §8.3.1 says. A client may still send a `Host` header, but if it names a different host, the request is malformed: we answer 400 instead of picking one. (Picking `Host` would route by a name the TLS session never mentioned.) "Different" needs care, though. `a.test` and `a.test:443` are the same place over HTTPS, so hosts compare case-insensitively and a missing port counts as the scheme's default.

There's one deliberate exception. Before DNS points at a new ingress, people test it with `curl -k https://203.0.113.7/ -H 'Host: app.example'`, and curl speaks HTTP/2 to do it. The authority is then an IP address, which names no host at all, so the strict reading would turn the most common smoke test into a 400. When the authority is an IP literal, `Host` decides. Over HTTP/1.1, `Host` always decides, and the URI's authority is only the fallback. `ingress_routes_http2_requests_by_authority` in `tests/suite/ingress.rs` sends a real HTTP/2 request with the host only in the URL, and further tests cover a disagreeing `Host` over each protocol and an IP authority with a `Host` over HTTP/2.

Notice the return type: `Result<String, StatusCode>`. The `Err` side isn't an error in the `thiserror` sense. It's the response the caller should send, and the `?`-free `match` at the call site turns it straight into one.

### What happens when things go wrong

Three error codes tell the client exactly what happened:

- **404 Not Found**: No route matches the `Host` header. The request is for a domain we don't know about.
- **502 Bad Gateway**: A route matches, but all backends are unhealthy. The app is deployed but broken.
- **503 Service Unavailable**: The connection limit was reached. We're overloaded.
- **413 Payload Too Large**: The request body exceeded the configured cap (more on that below).

A 502 often comes from Wrapper's own probe loop rather than from the service map. Every 5 s each ingress node probes every backend it routes to, and three failed probes in a row take a backend out of rotation on that node. The first version sent the probes one at a time, each with a 2 s timeout, and took the routing table's write lock after every one. When a node lost power, its backends didn't refuse connections, they just never answered, so a sweep over 40 of them took 80 s, and the three sweeps needed to drop them took over four minutes (#2448). The loop now probes concurrently:

```rust
futures_util::stream::iter(targets)
    .map(|(instance_id, addr)| async move {
        let ok = probe_backend_once(client, addr, &config.path, config.timeout).await;
        (instance_id, addr, ok)
    })
    .buffer_unordered(PROBE_CONCURRENCY)
    .collect()
    .await
```

A *stream* is the async cousin of an iterator, and `buffer_unordered(32)` keeps up to 32 of the probe futures running at once, yielding each result as it lands; in Go you'd write a worker pool with a semaphore. Chapter 6 uses the same shape for metric scrapes and explains it in more detail. A sweep over silent backends now costs one timeout per 32 of them. The verdicts are applied together: the loop asks under the read lock whether any of them changes a backend (`health_differs`), and only then takes the write lock, once, for the whole batch. A quiet sweep never makes a request wait. The test gives the loop eight listeners that accept and never answer, a 200 ms timeout, and 800 ms to mark all eight down; one at a time it needed 1.6 s.

The probe also had the wrong idea of failure. It counted a 5xx as "unreachable", so an API whose framework answers `GET /` with 501, because it has no handler there, deployed green, passed its own health check on `/healthz`, and then got 502 on every path through every ingress node, with nothing in the logs naming the probe (#2464). But the probe exists to answer one question the service map can't: can *this node* reach that instance? A 501 answers it. The app's own health check covers "is the app well", and its verdict already arrives as `Backend::healthy`. So any HTTP response now passes, and only a refused connection, a connection closed without an answer, or a timeout fails:

```rust
match tokio::time::timeout(timeout, client.get(&url).send()).await {
    Ok(Ok(_)) => Ok(()),
    Ok(Err(error)) => Err(ProbeFailure::Request(error.to_string())),
    Err(_) => Err(ProbeFailure::Timeout),
}
```

The nested `Ok(Ok(_))` reads from the outside in: the timeout didn't fire, and the request got a response. `ProbeFailure` carries the reason so the loop can log a backend's flip out of rotation, and its recovery, with the cause. We considered probing the app's declared health path instead. Every ingress node would need that path, plus the health port and protocol, which can differ from the app's port, so the endpoint catalogue would grow a field on the wire and on disk, all to ask a question the app's own health check already answers. The tests that used a backend answering 500 as their "dead" backend now use a listener that closes each connection unanswered, which is what a dead backend looks like from the network.

### A 404 that wasn't (0.4.2 fix)

That list says 404 means "a domain we don't know about". On a cluster node, *we* is doing a lot of work in that sentence. During the 0.4.1 Wyse lab run, wyse-2 came back from its OS update reboot, and one request for `xt-web` through its ingress got a 404 (#3213). The app was fine and running on two other nodes. wyse-2 simply hadn't heard about it yet.

Here's the order things happen in when Bun starts. The Wrapper binds its ports early, sharing the agent's routing table. The agent then has to join gossip, find the leader and get the cluster's endpoint catalogue back from a placement poll before that table holds any other node's routes. That takes a while: the cluster test we wrote for this saw about ninety 404s in a row, 20 ms apart, from a node that had just joined. A client that gets a 404 believes it: it reports "no such app", and a load balancer doesn't retry it on another node, because a 404 says the next node would answer the same.

The fix is a question the table can answer about itself: is a miss real? A standalone node's table holds every route it will ever get, so a miss is a 404. A cluster node's table starts out waiting for the cluster's first view, and a miss there gets 503 with `Retry-After: 1`. The first view replaces the table, and from then on a miss is a 404 again. We made the answer an enum, not a `bool`:

```rust
pub enum RouteMiss {
    /// The table holds every route: no app serves this host and path (404).
    NoRoute,
    /// This node hasn't had the cluster's routes yet, so the app may exist
    /// (503 with `Retry-After`, #3213).
    AwaitingClusterView,
}
```

The proxy turns it into a response in one `match`, at both places that look a route up (before the request body arrives, and again after it). `match` is exhaustive, so a third kind of miss added later won't compile until someone decides what the client hears.

Where the flag lives took a moment's thought. The agent replaces the whole table when a cluster view lands, through `RoutingTable::replace`, and rebuilds it in place for a local deploy. So the flag is a field of the table, `replace` copies it from the incoming table, and `rebuild` leaves it alone. A view built with `RoutingTable::new()` ends the wait just by being installed. `BunAgent::with_cluster` starts from `RoutingTable::awaiting_cluster_view()`, and a node that withdraws its view (a Bun that restarted while the council had no leader) goes back to it. A local deploy before the first view adds that app's route and keeps waiting, so the node serves its own apps at once and answers 503 for the rest. A miss and the routes it was checked against come from one read lock, so they can't disagree. A separate `AtomicBool` beside the table could: the proxy might read "loaded" from the flag and the old empty routes from the table. One corner needed care. An empty cluster's first catalogue changes nothing, so the agent skips the table swap, and a table waiting for a swap that never comes would answer 503 forever. `publish_cluster_catalogue` marks the view loaded when it sees its first catalogue, swap or no swap.

We considered three other places for the gate. Not accepting on the listener until the routes arrive would also refuse the ACME challenges and the apps the node runs itself, and a refused connection tells a client less than a 503 does. Keeping the node's failover address away until it's ready was already done: on a cluster with node certificates, the view lease starts out lapsed, so the address holder reports the node unready until the leader's first answer. But clients that reach a node by its own address, as the lab's did, never go near a failover address. And answering 503 is what the ingress already does when it can't vouch for its view: a lapsed lease answers 503 for a route with no local backend. A node that hasn't had its first view has nothing to vouch for, so it says the same thing.

Two tests hold the rule. `an_unknown_host_answers_503_until_the_first_cluster_view_lands` in `src/wrapper/proxy.rs` binds a real proxy on a waiting table and checks the 503, its `Retry-After`, and the 404 after a view replaces it. `a_joining_node_answers_503_not_404_until_its_routes_arrive` in `tests/placement.rs` (`make test-cluster`) routes an app on two nodes, starts a third with its ingress bound at once, and asks it for the app's host every 20 ms. Every answer before the route arrives must be a 503 with `Retry-After: 1`, none may be a 404, and if the route had arrived before the first answer the test fails, because then it tested nothing.

### Connection draining

When an app is being redeployed (rolling update), the old instances need to finish serving in-flight requests before they're stopped. This is the drain protocol:

1. Bun withdraws the backend from the routing table, waiting for existing route captures to finish
2. Bun starts draining instance web-0 with a 30-second deadline; existing request guards remain counted
3. In-flight requests complete normally
4. The deadline cancels remaining work. Only after its request guards release does Wrapper tell Bun: "drain complete"
5. Bun stops the old container

The app never drops below its replica count during a deploy. If you have 3 replicas and `max_surge = 1`, the sequence is: start replica 4, drain replica 1, start replica 4', drain replica 2, and so on.

"All connections are done" is trickier than it sounds once WebSockets are in play. A plain HTTP request is short: it arrives, gets a response, and it's gone. A WebSocket is a *long-lived splice* — the client and backend exchange frames for minutes or hours after the initial `101 Switching Protocols`. If the drain only counts HTTP requests, it declares "done" the instant the last request returns, then kills a container that still has a chat session or a live log tail flowing through it. So the tracker keeps two counts, and a backend isn't drained until *both* the HTTP count and the WebSocket count reach zero. The deadline asks the splice to stop; it does not substitute for those zero counts. We'll come back to exactly how the proxy keeps that WebSocket count honest.

Which backends does a request count against? Only the ones it's actually using, and that took two tries to get right. Each request picks a primary and up to two failover candidates, and it used to capture the drain count of all three before sending anything. A response that had started streaming dropped the two it didn't use, but before the response head arrived the request still held all three. So a rollout that retired an instance this request never touched couldn't finish its drain, and if that drain's deadline came first, the request was answered 503 even though its own backend was healthy and already working on it ([#2469](https://github.com/reliaburger/reliaburger/issues/2469)). Now the request captures its primary under the routing read lock, and captures a failover candidate only when it moves on to it, with `capture_failover`, which also drops the guard on the one before. That capture happens outside the lock, so the candidate might have been withdrawn in the meantime. That's fine: a stopped container refuses the connection and the request moves on, and a count on an instance with no drain is forgotten again when the guard drops. Capturing one backend instead of three also takes two thirds of the work out of the drain tracker's mutex, which every proxied request locks whether or not anything is draining. Was that lock a bottleneck? The audit suspected so ([#2455](https://github.com/reliaburger/reliaburger/issues/2455)) but hadn't measured, so before swapping it for atomics we wrote `benches/wrapper_drains.rs`: eight tasks on an eight-worker runtime capturing and releasing non-draining backends. On the Mac Studio it managed about 4.4 million capture-and-release pairs a second, and 1.5 million with the release on a spawned task as `DrainGuard::drop` does it, against 33 million for bare atomics. Slower than atomics, sure, but a proxied request also makes an upstream HTTP round trip, and 1.5 million a second on one mutex is far beyond what one node's ingress serves. So the mutex stays, and the bench stays to tell us if that changes.

When the deadline does stop a WebSocket, the client should learn why. WebSocket has a word for it: a Close frame with status 1001, Going Away, which a client library treats as "reconnect", not "something broke". For a long time the proxy had the frame (`build_close_frame(1001)`, unit-tested) and never sent it, so clients saw a dropped connection instead (F08, [#369](https://github.com/reliaburger/reliaburger/issues/369)). Sending it raised a small Rust question. `copy_bidirectional` borrows both streams mutably for as long as it runs, so the termination branch of the `select!` can't write to the client stream while the copy future still exists. The fix is to decide first and act after:

```rust
let terminated = tokio::select! {
    biased;
    _ = super::draining::wait_for_termination(&terminate) => true,
    _ = tokio::io::copy_bidirectional(&mut client_io, &mut backend_stream) => false,
};
if terminated {
    // write the Close frame, bounded by a second
}
```

When `select!` returns, it has dropped the losing future, and with it the borrow, so the writes after it compile. One limit remains, and the code says so: the splice copies bytes, not frames, so a deadline that lands in the middle of a backend frame leaves the client half a frame and then a Close. It sees a protocol error, which is what it saw before.

That covered every WebSocket whose backend ran on the ingress's own node. The soak found the other half ([#2712](https://github.com/reliaburger/reliaburger/issues/2712)). Its probe holds one WebSocket open through node 1's ingress to a podinfo app with `drain_timeout = "5s"`, and rolls the app every cycle. Every close from an instance on node 1 was a Close 1001. Every close from an instance on node 2 was a bare EOF. Node 2's own log said why: `stopping default__soak-ws-1 before every node confirmed it is withdrawn`, three seconds before the probe saw its EOF.

Two clocks were running. Node 2, which runs the backend, retires it by waiting for two things at once: its own drain, which lasts the app's `drain_timeout`, and every other node's receipt that it has dropped the backend, which it waits five seconds for at most. Node 1 drops the backend from its routing table as soon as the leader's new catalogue reaches it, and drains it for `CONSUMER_DRAIN_TIMEOUT`, 30 seconds. Node 1's receipt only goes out once that drain has finished, and an open WebSocket keeps the drain going. So node 2 gave up waiting after five seconds, stopped the container, and the WebSocket died 25 seconds before node 1 would have sent its 1001.

There were two ways out. Node 2 could keep the instance until every remote drain had finished. But node 1 doesn't know node 2's `drain_timeout`: it isn't in the catalogue, and putting it there means a new field on the wire, on disk and on every node, just so node 1 can guess at node 2's deadline. Or node 1 could stop holding WebSockets to a backend another node is about to stop. We picked the second. When the consumer drops a backend that another node runs, it closes that backend's WebSockets at once, with 1001, and leaves its ordinary HTTP requests to the 30-second drain:

```rust
let remote: Vec<String> = remote.difference(&local).cloned().collect();
self.drains.close_websockets(&remote).await;
```

`difference` is `BTreeSet`'s set difference. It borrows both sets, so it yields `&String`s, and `.cloned()` turns them into owned `String`s for the `Vec`. The `local` set is there for safety: if any view marks an instance as one this node runs, it's left out. That instance belongs to this node's own deploy, which drains it for the app's `drain_timeout` and sends 1001 at that deadline, as it always has.

Is that the same treatment the local backend gets? Not quite, and it can't be: the local WebSocket gets the full `drain_timeout` before its 1001, the remote one gets none. But both now end with a Close frame sent before the backend goes, and that's the promise a client cares about. The order isn't left to timing either. Node 2 waits for node 1's receipt, and node 1 can only send it once the WebSocket has closed, so unless node 2's patience runs out first, the 1001 is out before the stop. Closing early also gets the receipt to node 2 sooner, so a roll of a WebSocket app stops tripping that patience at all.

How do you close the WebSockets and leave HTTP alone, when both watch the same drain? The drain tracker's entry now holds two cancellation tokens. `terminate` is the one the deadline fires, and HTTP requests watch it. `websockets` is made with `terminate.child_token()`, and the WebSocket splice watches that one instead:

```rust
fn active() -> Self {
    let terminate = CancellationToken::new();
    Self {
        // ...
        websockets: terminate.child_token(),
        terminate,
    }
}
```

A child token is cancelled when its parent is, so the deadline still ends a WebSocket. It can also be cancelled on its own, which leaves the parent alone. Notice the field order: `websockets` comes before `terminate` in the struct literal, because `terminate` *moves* into the struct, and after that line we can't call `child_token()` on it any more. Swap the two lines and the compiler refuses with "borrow of moved value". In Go you'd copy the pointer and never notice; in Rust the move is explicit, so the order of the fields matters.

The test that pinned it was a small change to an existing one. `durable_consumer_waits_for_http_and_websocket_release_then_recovers_receipt_retry` used to assert that withdrawing a remote backend cancelled nothing; now it asserts that the WebSocket's token is cancelled and the HTTP request's isn't, and it failed until the fix went in. `withdrawing_a_local_backend_leaves_its_websockets_to_the_local_drain` checks the other side. `closing_a_draining_backends_websockets_sends_close_1001_at_once` drives a real WebSocket through the proxy: a 30-second drain, then `close_websockets`, and the client must read exactly the 1001 frame within two seconds.

That argument leans on one sentence: "node 2 waits for node 1's receipt". It was true of a rolling deploy, and only of a rolling deploy. The 0.4.1 rehearsal soaks found the other ways an instance leaves a node ([#3221](https://github.com/reliaburger/reliaburger/issues/3221)). The soak's drain lane drains one node a cycle, and a drain moves the WebSocket app's replica too. Drain node 2 while the probe's WebSocket runs through node 1 to node 2's replica, and the probe saw a bare EOF 23 seconds into the drain, then a 502 from its first reconnect: node 1 was still routing to a replica that was gone.

The drain doesn't stop anything itself. The leader takes the replica out of node 2's assignments, and node 2's reconcile loop retires what it no longer owns. That retirement went through the same code as `relish stop`: take the instance out of this node's own view, drain this node's own connections, stop it. Nobody asked the leader first. So node 1 learnt the backend was gone only from node 2's next report, after the process had already exited.

The fix reuses the question the rolling retirement asks. The exit wait for a stop now joins two waits before it signals the instance, as `retire_old_instance` does: the local drain, and `await_remote_withdrawal`, which asks the leader every half second, for at most five, whether every node has dropped the backend.

```rust
async move {
    let remote = async {
        if let Some(ops) = ops {
            ops.await_remote_withdrawal(id).await;
        }
    };
    tokio::join!(remote, drain_instance(drains, id, grace));
    stop_runtime_instance(grill, id, instance_stop, confirmation_timeout).await
}
```

The exit wait runs on a spawned task, away from the agent loop, so it can't call the loop's `&mut self` method that asks the leader. It sends a `DeployOp` instead, through the same channel a deploy worker uses, and the loop answers it between its other turns. `ops` is an `Option`: an operator's stop or a retirement asks, but the egress fence's stop doesn't. That one stops an app that has lost its network enforcement, and five seconds is too long to leave it running for a courtesy to other nodes. Neither does a node with no leader to ask, which would only answer "nothing to wait for" anyway.

The test that pinned it is a copy of the rolling one, with `request_app_stop` in place of a deploy: a scripted leader answers "pending" once, then "confirmed", and notes at each request whether the instance had been told to stop yet. Before the fix the first request came after the stop. A second test lets the leader answer "pending" for ever and checks the stop still goes ahead once the five seconds are up, and a third that the egress fence's stop doesn't ask at all.

A cluster test should have pinned it too: drain a node of three, and the moment the drained replica's process is gone, check that no other node still names it as a backend. It went red on the old code, `wd1 stopped default__web-0 while wd2 still routed to it`, and stayed red with the fix. The in-process cluster harness wired its nodes the way `bun` wires a node on the process runtime, with no durable discovery ownership and no client for the leader's `/v1/discovery/retire`, so `releases_through_leader()` was false and the wait never ran ([#3275](https://github.com/reliaburger/reliaburger/issues/3275)). Nothing in the cluster suites had ever gone through the producer release. A wired node now takes `producer_release: true` to be wired as a runc node with eBPF is: a node certificate, the service token, a process runtime with a `bun` owner process (whose launch inventory is complete, which ownership recovery reads), and `recover_consumer_ownership` before the agent's first turn. With it the test fails on the old code and passes on the fix. It stays off by default: it changes how a node retires every instance, and the other cluster tests are written against the plain wiring.

The soak's checker had its own share of the story. Two of the three "unexplained" drops were Close 1001s, both from drains of the node that ran the replica, 18 and 25 seconds into the drain. The checker knew about rolls and fault windows, not drains. Now it reads the drain lane's record too, and a Close 1001 during a drain counts as the drain's. A bare EOF during one still fails.

### Rate limiting

Each client gets a token bucket. Tokens refill at a configured rate (requests per second). When the bucket is empty, the request gets a 429 Too Many Requests response with a `Retry-After` header telling the client exactly when to retry.

There's a question hiding in "each client": keyed by what? Key by IP alone and one client's `/api` traffic spends the same budget as its `/` traffic — two routes with different limits share a bucket, which is wrong. So the bucket key is the pair `(route, client IP)`, where the route is `(host, path prefix)`. A client hammering `/api` can still load `/` at full rate. Same fix shape as the namespaced VIPs and routes: when two things should be independent, put both of them in the key.

The config for a bucket also needs validating before it's ever used. A rate of zero requests per second isn't "unlimited", it's a divide-by-zero waiting to happen when we compute the retry-after. So we reject `rps == 0` (and a `burst` that would overflow when we derive its default). `relish apply` and `relish lint` refuse it first; a routing rebuild that meets one anyway never installs that route and logs which app it skipped. Bad input caught at the door beats a panic in the hot path.

Rate limiting is per-node, not cluster-wide: the limit is per node, per client IP. A client that an L4 balancer spreads over N nodes, or an attacker hitting all of them, gets N times the rate limit. For serious DDoS protection, you'd put something like Cloudflare or AWS Shield in front. Our rate limiter is there for reasonable load shedding, not nation-state defence.

Stale token buckets (no requests for 5 minutes) are garbage collected every 60 seconds to bound memory growth.

### TLS, per route

Phase 3 shipped a TLS stub: listen on 443 with a self-signed certificate, good enough for tests. The gap the July 2026 review found was that the routing table didn't know which routes actually *wanted* TLS. HTTP and HTTPS shared one router, so a route configured with `tls = "cluster"` was served in plaintext on port 80 just as happily as on 443. Configuring TLS and getting plaintext is worse than no TLS — you *think* you're protected.

The fix carries a `TlsMode` into each `PathRoute`:

```rust
pub enum TlsMode {
    Disabled,
    Cluster,
    Explicit,
}
```

`Disabled` is plain HTTP. `Cluster` issues the ingress certificate from the cluster's Sesame Ingress CA — the air-gapped case, where every client already trusts the cluster root. `Explicit` uses an operator-supplied certificate and key file. A route that asks for anything else — `auto`, a typo, and until 0.4.0 `acme` — is a **config error**, refused at `relish apply` and skipped at rebuild, never silently downgraded to plaintext. That's the whole point: an unsupported mode must fail loudly, never fall back to the clear.

Once a route knows it needs TLS, the plain-HTTP listener stops serving it. A request for a TLS route on port 80 gets a `308 Permanent Redirect` to the `https://` URL (308, not 301, because it preserves the method and body — a redirected POST stays a POST). That included `/.well-known/acme-challenge/`: v1 had no ACME responder, so leaving that path open would have created a plaintext exception with nobody legitimate to answer it. When ACME arrived, the exception it needed turned out to be much narrower than "that path" (see [Certificates from a public CA](#certificates-from-a-public-ca)).

The redirect's `Location` used to repeat the `Host` header, port and all ([#2471](https://github.com/reliaburger/reliaburger/issues/2471)). With the ingress on 8080 and 8443, a request for `http://app.example:8080/login` went to `https://app.example:8080/login`, which is the plain listener again, and the client's TLS handshake failed. Now `redirect_to_https_port` splits the port off with `split_port` (the same digits-only rule the routing lookup uses, brackets kept for IPv6) and puts the HTTPS listener's real port in its place, left out when it's 443. A `Host` with no port gets no port. That's on purpose: behind a port mapping (80 and 443 outside, 8080 and 8443 inside) the internal port is the wrong one to hand a client.

For the cluster-CA path we reuse Sesame's Ingress CA rather than inventing a parallel certificate scheme. Sesame already builds a Root CA and three intermediates — Node, Workload, and Ingress — when a cluster is initialised. `issue_ingress_cert` asks the Ingress CA for an end-entity certificate carrying the ingress hostnames as SANs and the TLS server extended-key-usage, then hands the DER straight to rustls. One CA hierarchy, one trust root, ingress certs included. We deliberately did *not* build full ACME here — that's a lot of protocol for a speculative feature, and the explicit and cluster paths covered the cases we had then. By 0.4.0 they didn't: a small team on three bare-metal boxes has no load balancer to hold a certificate and no wish to copy PEM files around, so ACME became the headline of "The front door". TLS 1.0 and 1.1 are still rejected; only 1.2 and 1.3 are accepted.

### One bad route, one skipped route

"Skipped at rebuild" sounds safe. It was safe on the local path. On the cluster path it was a cluster-wide outage waiting for a typo.

`RoutingTable::rebuild` installs every valid route and then, if any were invalid, returns `Err(RoutingError)` listing them. That `Err` is really a warning: the table is already built and usable. The local rebuild treated it that way and logged it. The two cluster paths, though, the plain catalogue publication and the discovery-owning consumer view, did what Rust makes very easy:

```rust
candidate
    .rebuild(&merged, &ingress)
    .map_err(|error| BunError::ClusterPublication(error.to_string()))?;
```

The `?` operator returns early from the function with the error. So one app with `tls = "acme"` made every node refuse every new catalogue generation, and from then on service discovery, DNS answers and ingress for *every* app were frozen at the last good catalogue. Nothing at apply time looked at `ingress` at all, and the manual told people that `acme` "fails route validation", so they'd try it.

The fix has two halves. First, both cluster paths now do what the local path did: log the rejected routes (the error already names each one's namespace and app) and publish everything else.

```rust
if let Err(error) = candidate.rebuild(&merged, &ingress) {
    eprintln!("wrapper: cluster catalogue {generation} skipped invalid routes: {error}");
}
```

Second, the bad spec shouldn't get that far. `validate_app` now calls `wrapper::routing::validate_ingress`, which runs the very checks the rebuild runs (`TlsMode::parse` and the rate-limit builder), so `relish apply` and `relish lint` refuse it. One function, two callers: the validator can't drift from what the data plane accepts.

What we didn't do is change `rebuild`'s signature to return the rejected list as plain data instead of an `Err`. That would make the misuse impossible to write, which is tempting. It would also churn every test and caller for a type that already says what happened, and the rule "a node only refuses a catalogue it can't trust, and one route isn't the catalogue" now lives in a comment next to each caller. The regression tests (`one_invalid_cluster_route_does_not_block_the_catalogue`, its consumer-path twin, and the three-node `invalid_ingress_on_one_app_leaves_discovery_working_cluster_wide`, which writes the bad spec straight to the council to stand in for one admitted before validation existed) pin that rule down instead.

The lesson is about `?`. It's the best thing in Rust's error handling, and it's also a decision you make on every line: "this failure ends my function". When a `Result` carries partial success, read the `Err` before you propagate it.

### Switching the proxy on

Confession time. Everything you've just read about the Wrapper — the routing table, rate limiting, draining, TLS — was true of the *library* for a long time before it was true of the *binary*. The July 2026 review found that `run_proxy` had zero production callers. No listener was ever bound. The agent dutifully rebuilt the routing table on every deploy, and nothing ever read it. A complete front door, tested and documented, leaning against the wall next to the doorframe.

The wiring is a good case study in how subsystems connect in Reliaburger, because the proxy lives *outside* the agent's event loop. The agent owns the routing table and rebuilds it on deploys; the proxy reads it on every request. They share it the standard Rust way: `Arc<tokio::sync::RwLock<RoutingTable>>`. The agent hands out a clone of the `Arc` before it moves into its spawned task, and from then on the two tasks communicate through the lock — writers rare (deploys), readers hot (every request). No channel needed, because the proxy never tells the agent anything.

Three details from the wiring are worth keeping:

*Binding is separate from serving.* `bind_proxy` opens the listeners and returns a `BoundProxy` whose addresses you can inspect; `.serve()` starts the traffic. Why split them? Tests. A test binds port 0, the OS assigns a free port, and the test reads the real address before sending requests. If binding and serving were one call, a test would have to guess ports — and port-guessing tests are flaky tests.

*The TLS accept loop spawns the handshake.* A TLS handshake involves round trips, and a client can stretch those out for as long as you let it. Do the handshake inline in the accept loop and one slow client stops every new connection behind it. So the loop accepts the TCP connection, spawns a task, and *that task* does the handshake. An ingress that can be stalled by one malicious dial-up modem isn't much of a front door.

*Rate limiting needs to know who's asking.* The token buckets are per-client-IP, which means the handler needs the peer address. Axum provides this via `ConnectInfo<SocketAddr>` — but only if you serve the router with `into_make_service_with_connect_info`. Forget that (we did, briefly) and the extractor fails at runtime, not compile time. It's one of the few places axum can't type-check your wiring end to end.

The config side is a new `[ingress]` section in node.toml, disabled by default — binding listeners on 80/443 is not something a node should do just because the code can. `relish` and the dashboard don't change at all: `/v1/routes` was already serving the routing table; now the table finally has traffic flowing through it.

### One address, one owner

Take three thin clients on a home router, `192.168.1.11` to `.13`, each running the Wrapper on ports 80 and 443. The router forwards ports 80 and 443 from the internet to one LAN address. One. So it names one node, and when you switch that node off the site is down, although two healthy nodes are serving the same routes a metre away.

Kubernetes has the same hole on bare metal and fills it with an add-on, [MetalLB](https://metallb.universe.tf/concepts/layer2/) or [kube-vip](https://kube-vip.io/docs/). The classic answer outside Kubernetes is keepalived, which runs [VRRP](https://datatracker.ietf.org/doc/html/rfc5798): the nodes multicast advertisements, and when the master goes quiet for about three seconds a backup takes the address. It works. It's also a second daemon on an appliance whose only service is Bun, and it elects its own master knowing nothing about our council. Cut the network in two and both halves have a master, which VRRP accepts by design.

We already have something that decides things for the cluster: the council. So a failover address is a record in council state, one per address, with the node that holds it and a *generation* that goes up on every grant and every release:

```rust
pub struct FailoverAddress {
    pub network: AddressNetwork,      // 192.168.1.50/24
    pub purpose: AddressPurpose,      // only Ingress, for now
    pub holder: Option<NodeId>,
    pub generation: u64,
    // ...the last move, any conflict, a move or removal in progress
}
```

A grant and a release are Raft entries that name the generation they were decided at, and the state machine refuses one whose generation has moved on. That's the trick `PolicyFenced` uses: a decision made against an old picture of the world bounces instead of quietly overwriting a newer one.

#### Renewals aren't Raft writes

The holder has to keep proving it's alive, and the obvious way is to renew through Raft every second. Don't. A write per address per second is a council write every second forever, on a cluster whose council is three Wyses. Instead the holder sends the leader a renewal every second, and the leader writes down, in memory, when it last answered. Only a *change* of holder goes through Raft. The view lease (`src/onion/lease.rs`) already works this way, and so does the failover address: `AddressContacts` is the leader's notebook, and a new leader starts with an empty one.

#### Three fences

Here's the part that matters. Two nodes answering ARP for one address at the same time is the split brain we're trying to avoid, so we fence it three ways:

1. **The holder fences itself.** Its lease runs for five seconds from the moment it *sent* the last renewal the leader answered. Not from when the answer arrived: an answer can sit in a queue, and a lease that starts late ends late. When the lease runs out, Bun takes the address off the interface before it does anything else.
2. **The kernel fences a dead Bun.** Bun adds the address with a valid lifetime equal to what's left of the lease (`ip address replace 192.168.1.50/32 dev enp1s0 valid_lft 4 preferred_lft 0`) and refreshes it on every renewal. If Bun crashes or hangs, nothing refreshes it, and the kernel removes the address by itself. `preferred_lft 0` is a small bonus: the address is *deprecated*, so it still receives but the kernel never picks it as the source of a connection Bun opens.
3. **The leader waits it out.** The leader takes an address from a silent holder only after seven seconds without answering it, measured from when it last answered (which is after the holder sent). A new leader doesn't know when its predecessor last answered, so it treats every holder as answered the moment it took over and waits the full seven seconds before moving anything.

There's a gap between deciding and doing, too. The holder decides to refresh the lifetime, then `ip` runs on a blocking thread a moment later, and a process stopped in between (a `SIGSTOP`, a frozen cgroup, a paused VM) would hand the kernel a lifetime worked out before the stop, longer than what's left of the lease. So the state machine never says "four seconds": it says "until this `Instant`", and `add_until` works the seconds out inside the blocking call, just before `ip` runs, and takes the address straight off again if the lease ended while `ip` ran. A suspended machine is the one case no clock on the node sees: the lease's clock and the kernel's lifetime both stop while it sleeps. The leader's doesn't, so it has moved the address on by the time the node wakes, and the node's first renewal says so.

Giving the address up has the same care. The holder tells the council it let go only once the address is off, confirmed by `ip`, or once the kernel's lifetime has certainly run out. Committing a release whose removal failed would let the next holder's probe hear this node still answering, and back off for 30 seconds, or worse, two nodes would answer.

Five against seven: the two-second margin covers clocks that tick at slightly different rates, a loop that notices a tick late, and a kernel whose lifetime check runs a little behind. Neither side ever compares wall clocks.

One more hole. A leader cut off in a minority still *believes* it leads for a while, and if it kept answering renewals it would keep a holder on its side of the cut alive while the majority's new leader hands the address to someone else. So a leader answers a renewal only after a leadership proof, one round of heartbeats that a quorum answers, which starts *after* the renewal arrived. `SharedProof` (chapter 2) makes that one round per second however many nodes renew, not one per renewal.

How do we know the fences hold? A property test. `src/address/model_tests.rs` simulates three to five nodes with delayed and lost messages, partitions, leaders that crash or step down, Buns that crash, clocks up to 1% apart and a kernel up to a second late, and runs the real holder state machine, the real assigner and the real record against it. The invariant is one line: at no instant do two nodes have the address on their interface. We checked the test can fail, too. Shorten the leader's wait, drop the new-leader wait, or let a leader answer without a proof, and proptest finds the overlap within a fraction of a second.

#### A state machine that won't compile without a way out

On the node, each address is a small state machine:

```rust
pub enum HolderState {
    Idle,
    Probing { generation: u64, lease_until: Instant },
    Holding { generation: u64, lease_until: Instant },
    Releasing { generation: u64, reason: ReleaseReason },
}
```

and the transition function matches on the pair of state and event:

```rust
let (next, actions) = match (state, event) {
    (S::Holding { generation, lease_until }, On::Tick) => {
        if now < lease_until {
            (S::Holding { generation, lease_until }, vec![])
        } else {
            (S::Idle, vec![Do::Remove])
        }
    }
    // ...one arm for every pair
};
```

If you come from C or Go, this is a `switch` with a promise. Rust's `match` is *exhaustive*: leave out a pair and the program doesn't compile. Add a state and every place that matches on it lights up red until you've said what happens there. A holder that forgot what to do with a lease that ran out while releasing isn't a bug we find in a soak; it's a compile error. The function is pure, too: it takes an event and the time, and returns a list of actions (`Probe`, `Add`, `Announce`, `Remove`, `CommitRelease`) for the caller to carry out, so every transition has a unit test with no network in sight.

`std::mem::replace(&mut self.state, S::Idle)` at the top of that function deserves a word. The match wants to *own* the old state, so it can move its fields into the new one, but `self.state` is behind a `&mut self` and you can't move out of a borrow. `mem::replace` swaps a placeholder in and hands you the old value by value. It's the standard way to take ownership of a field you're about to overwrite anyway.

#### Our first raw frames

Taking an address means telling the LAN about it. For IPv4 that's a *gratuitous ARP*: an ARP request whose sender and target are both the address, broadcast, so every switch and router that has the address in its cache updates it to our MAC ([RFC 5227 §2.3](https://datatracker.ietf.org/doc/html/rfc5227#section-2.3)). For IPv6 it's an unsolicited neighbour advertisement with the override flag ([RFC 4861 §7.2.6](https://datatracker.ietf.org/doc/html/rfc4861#section-7.2.6)). Before either, the node *probes*: an ARP request from `0.0.0.0` asking who has the address, or a neighbour solicitation from `::`. An answer from another MAC means the address is taken, usually by the router's DHCP pool, and the node gives the grant back instead of fighting.

An ARP frame is 42 bytes with a fixed layout, and Rust lets us build it exactly that way:

```rust
fn arp_request(mac: Mac, sender: Ipv4Addr, target: Ipv4Addr) -> [u8; 42] {
    let mut frame = [0u8; 42];
    frame[0..6].copy_from_slice(&[0xff; 6]);             // broadcast
    frame[6..12].copy_from_slice(&mac);
    frame[12..14].copy_from_slice(&0x0806u16.to_be_bytes()); // EtherType: ARP
    let arp = &mut frame[14..];
    arp[6..8].copy_from_slice(&1u16.to_be_bytes());      // a request
    arp[8..14].copy_from_slice(&mac);
    arp[14..18].copy_from_slice(&sender.octets());
    arp[24..28].copy_from_slice(&target.octets());
    // ...hardware and protocol types and lengths
    frame
}
```

`[u8; 42]` is an array whose length is part of its type, so it lives on the stack and a function returning one can't return 41 bytes by mistake. `to_be_bytes()` turns a number into its big-endian bytes, network order, without the `htons` you'd reach for in C. The tests compare whole frames, byte for byte, against hex strings laid out like the RFC's diagrams, with the ICMPv6 checksums worked out separately.

Sending them needs an `AF_PACKET` socket, which hands whole Ethernet frames to one interface. The standard library has no such thing, so we call `libc::socket`, `bind` and `sendto` directly, and each call is `unsafe`: the compiler can't check that the `sockaddr_ll` we pass is the size we claim or that the buffer is as long as we say. Each `unsafe` block carries a `// SAFETY:` comment that says why it holds, and the raw descriptor goes straight into an `OwnedFd`, so it's closed when the socket is dropped like any other Rust value. The MAC that goes into those frames has a trap of its own. The first version read it from `/sys/class/net/<if>/address`, and the bridge test (three nodes in network namespaces of their own on a Linux bridge, in a throwaway VM) found that the first holder worked and the second never answered: sysfs shows the namespace it was mounted in, not the reading thread's, so a Bun in a namespace announced the address at the VM's own `eth0` MAC, and every client's ARP cache dutifully learned a MAC nobody on the bridge had. It now asks `ip -j link show`, which answers in the caller's namespace. All of that sits behind a small trait, `AddressLayer`, with the real Linux implementation and a recording fake that the tests drive, the first trait this feature earns.

#### Giving it up gracefully

Waiting out a lease is for nodes that die. A node that *knows* it's going (a graceful stop, an upgrade, an OS rollout reboot, an ingress that stopped serving) hands over instead: it waits up to five seconds for requests in flight, takes the address off its interface, and commits a release. The release proves the old holder let go, so the leader grants the address to the next node on its next pass, without waiting out a lease. A planned move costs the client a couple of seconds: up to a second for the leader's next pass, up to a second for the new holder's next renewal to bring it the grant, and its probe. (The plan had the leader tell the new holder directly, which would take most of that away. The maintainer accepted the 2 to 3 s for 0.4.0 instead: a handover is planned, and an extra round trip isn't worth a second channel from the leader to every node.) In the in-process cluster test a handover took about 2 s, a crashed holder about 9 s, and a holder that was also the leader about 12 s. Bun's signal handler asks for the handover before it cancels anything else, while the Wrapper and the council are still running to carry it, and since an OS rollout reboots through systemd, which sends that signal, a reboot hands over the same way. A Bun upgrade doesn't stop: it `exec`s the new binary, which closes every connection the Wrapper holds. So the upgrade route hands over first, and if the upgrade then fails before the `exec`, it tells the holder loop it may hold addresses again.

"An ingress that stopped serving" means a lapsed view lease: the node can only route to its own backends. An agent loop that's stuck is a different case, and we got it wrong the first time. The holder loop is a task of its own, so it keeps renewing while the agent loop is wedged in one turn, and the node keeps the address while it stops following deploys. The stall watchdog from chapter 15 already stamps a `LoopHeartbeat` (a few atomics) as each turn begins and ends, so the holder reads the same stamp, and a turn that has run for more than `STALLED_LOOP_UNREADY`, ten seconds, counts as a stall. Ten seconds is ten times the loop's turn budget: a busy node has turns of a second or two, and moving an address for one would break connections for nothing. Our first version treated the stall as unreadiness, so the holder gave the address up by itself. Review pointed out where that leads: a one-node cluster, or one where every node stalls at once (a big apply, slow shared storage), drops its front door while every Wrapper is still serving. So a stall is now only reported, in `HolderReport::stalled`, and the leader decides. It asks the holder to hand over (`RequestMove`, the same graceful path `relish addresses move` takes) only when `choose` finds another node to take it, and a node that stalled isn't offered an address for `STALL_COOLDOWN`, five minutes, so two nodes that keep stalling don't toss it back and forth.

The Wyse lab found the next hole on its first try. `relish addresses move front` with no `--to` handed the address over, and a second later the leader gave it straight back to the same node. Nothing in `choose` knew a move had happened: a `Moved` release, unlike a stop or an upgrade, doesn't mark the node unready, and the old holder was still the best candidate by every rule, a non-leader holding nothing. The release already records where the address came from in `last_move`, so `choose` now ranks the node a move by hand just left after every other eligible node. It's a ranking, not a ban: when the old holder is the only node that can take the address, it gets it back, since a held address beats an unheld one. `a_move_naming_no_node_goes_to_another_node` and `a_move_with_nowhere_else_to_go_comes_back` pin both halves. The QEMU trio would have caught it, but its step needs a bun built from the commit, and the run that built the lab image took bun from a staged release, so the step skipped quietly.

Waiting for requests in flight isn't the whole drain. A browser or an HTTP client keeps its connection open between requests (keep-alive), and a client holding one to the old holder sends its next request down it. Once the address has moved, that request reaches the new holder's MAC on a connection the new holder never saw, and gets a reset. Most clients retry a `GET`; a `POST` they can't. So while a handover drains, the Wrapper ends its kept-alive connections and makes clients open new ones. HTTP/1 has a header for that, `Connection: close`: an idle connection closes at once, a busy one finishes its answer with the header and closes after it. HTTP/2 has no `Connection` header. It has a `GOAWAY` frame, which tells the client to finish what it started and open a new connection for anything else. Hyper does both from one call, `graceful_shutdown()`, on the connection future each accepted socket already runs.

The first version of the switch was a `tokio::sync::watch` channel of one `bool`: on for the drain, off after. A review found it did nothing in the case it was built for. The drain waits for requests in flight, and with only idle keep-alives open there are none, so the holder turned the switch on and straight off again with no `.await` in between. A `watch` channel keeps only its latest value, and a connection task that woke up afterwards saw `false`, as if no drain had happened. The tests had missed it because each held a request in flight, or never turned the switch off.

So the switch now counts. `ConnectionDrain` holds, per address, how many drains have started, beside the set of addresses draining at the moment. A connection notes the count for its own local address when it starts, and finishes once the count passes it, however briefly the drain was on:

```rust
async fn started_after(mut self, seen: u64) {
    let local = self.local;
    let started = self
        .receiver
        .wait_for(|state| state.started.get(&local).copied().unwrap_or(0) > seen)
        .await
        .is_ok();
    if !started {
        std::future::pending::<()>().await;
    }
}
```

`wait_for` resolves once the value passes the test, and `std::future::pending()` is a future that never resolves, so a connection whose switch has gone simply never takes that branch of its `select!`. The method takes `mut self`, by value: `wait_for` needs the receiver mutably, and the connection task has no further use for its copy, so it hands it over rather than borrowing it. Counting per address also scopes the drain. A node holding two addresses, or serving on its own address too, closes only the connections to the address it's giving up; each connection learns its address from its socket's `local_addr()` when it's accepted.

A connection opened *during* the drain is the odd one out: telling it to shut down before its first request arrives would refuse a client that only wanted an answer. So a connection born draining is served, and finishes after its first answer: a small `axum::middleware::from_fn` layer adds `Connection: close` to an HTTP/1 answer written while its address drains, and cancels a token the connection is also waiting on. The closure it's given owns a clone of the connection's `DrainWatch` and of the token, because axum may run it for many requests at once and each run needs its own copy (`move` plus `clone()` is the usual Rust answer to "share this with every call"). A `101 Switching Protocols` is left alone, so a WebSocket handshake during a drain still upgrades. A request still going when its connection was asked to finish gets 30 seconds, the same grace a retiring TLS connection gets; by then the address has moved and its client is talking to the next holder. The QEMU lane's prober now keeps one connection alive, as a browser does, so the lane sees what a handover does to such a client; the first prober opened a new connection for every request and couldn't have noticed.

#### Watching from the other nodes

The holder's probe runs once, when it takes the address. A phone that the router's DHCP pool hands the same address an hour later answers ARP too, and half the LAN's caches end up pointing at the phone. Nobody in the cluster would know. And the lease follows the council's network, not the clients': a holder that can reach the leader but whose address never arrives (a VPS network that ignores gratuitous ARP, a node whose cluster traffic takes another link) renews happily while the front door is shut.

So every other ingress node watches. Every 30 seconds it runs the same probe, but listens for the whole second and collects every MAC that answers instead of stopping at the first, and it sends the address a plain HTTP request, where any answer, a 404 included, proves the holder's Wrapper is reachable. It can't judge the answers itself: it doesn't know the holder's MACs. The leader does, because every renewal now carries the node's own interface MACs, and every non-holder's renewal carries what it last saw. So the leader compares: a MAC that isn't one of the holder's is listed as an intruder, each node's HTTP result as reachability, and `relish wtf` turns them into `address-intruder` and `address-unreachable`. None of it is a Raft write. It's the same in-memory contact table the leases use, gone on the next term and rebuilt within 30 seconds.

Review found three ways this cried wolf or could be abused. An observation was stamped after its probe and its three-second HTTP check, on the observer's clock, and then compared with when the leader granted the address: an observation that ran *before* a move could look like one from after it, with the old holder's MAC as an "intruder". Now it's stamped before the probe, and for one observation window after a move a MAC that belongs to any node of the cluster is the move settling, not an intruder. A device outside the cluster is reported at once. Second, with two ingress nodes there's one observer, and one node failing to reach the address may be that node's own problem, so `address-unreachable` is critical only when at least two observers all fail. Third, the probe collected every MAC that answered, and anyone on the LAN can forge replies; the list is now a `BTreeSet` capped at 16 (`note_answer`), so a renewal can't be made to grow. A `BTreeSet` is a sorted set: inserting is O(log n) and it never holds a value twice, which the earlier `Vec` with a `contains` check before each push did in O(n²).

The observation runs on a task of its own, `tokio::spawn`ed from the holder loop, because a probe listens for a second and an HTTP request to a dead address can take three, and the holder loop must renew every second. The task writes its result into a `watch::Sender`, and each renewal reads the latest value. The `Sender` sits in an `Arc` because the task needs to own a handle to it after the loop's function has returned: an `Arc` is a reference-counted pointer, so the loop and the task each hold one, and the channel lives until the last is dropped. The holder loop keeps the task's `JoinHandle` too, and won't start another while `is_finished()` is false, so a slow network never stacks observations.

The address is the front door and nothing else, too. The perimeter's nftables rules drop anything sent to a failover address except the ingress ports, so the address you publish in DNS doesn't also answer on the management API. And the Wrapper now listens on `[::]` beside `0.0.0.0`, with `IPV6_V6ONLY` set so IPv4 clients keep plain IPv4 addresses in `X-Forwarded-For`, because a failover address may be IPv6.

#### An address nobody can hold

Type `192.186.1.50` when you meant `192.168.1.50` and the cluster takes you at your word. No node has an address of its own on `192.186.1.0/24`, so no node is eligible, the address sits unheld, and you find out when `relish wtf` says `address-unheld` or the router's port forward goes nowhere. Should `relish apply` refuse it? It can't know enough to. A Wyse on that segment might be plugged in tomorrow, and refusing a manifest because of the nodes you have today would make you apply it twice. So apply writes the address and warns:

```text
warning: address.front: 192.186.1.50/24 is outside every ingress node's network segment, so no node can hold it until a node with an address in 192.186.1.50/24 joins or one sets [ingress] address_interface
```

Who knows the segments? Not the gossip directory, which carries one address per node, and not `node.toml`, which only the node reads. The leader does: every ingress node's renewal already lists its interfaces, with their prefixes, so the assigner can tell who's eligible. A manifest with an address is forwarded to the leader like any other apply, and the check reads the same notebook:

```rust
pub fn off_segment_warnings<'a>(
    specs: impl IntoIterator<Item = (&'a String, &'a AddressSpec)>,
    reports: &[&HolderReport],
) -> Vec<String> {
    let reports: Vec<&HolderReport> = reports
        .iter()
        .copied()
        .filter(|report| report.interface_named || !report.interfaces.is_empty())
        .collect();
    if reports.is_empty() {
        return Vec::new();
    }
    specs
        .into_iter()
        .filter(|(_, spec)| {
            !reports
                .iter()
                .any(|report| report.interface_named || report.on_segment(&spec.network))
        })
        .map(|(name, spec)| format!("address.{name}: ... "))
        .collect()
}
```

`impl IntoIterator<Item = ...>` in argument position means "any type that can be turned into an iterator of these pairs", so the caller passes `&config.address`, a `&BTreeMap<String, AddressSpec>`, and a test passes a map of its own; iterating a borrowed map yields borrowed keys and values, which is why the items are references with the lifetime `'a`. `reports` is a slice of references because the reports live inside the leader's `AddressContacts`, behind a lock: the handler borrows them for as long as it holds the lock and copies nothing. `.copied()` turns the iterator's `&&HolderReport` items (a reference to each slice element, which is itself a reference) into `&HolderReport`, which is cheap because a shared reference is `Copy`. The empty case is deliberate. A leader elected a second ago has heard from nobody yet, and "outside every node's segment" from a leader that knows no nodes would be a false alarm, so it says nothing. So does a report with no interfaces, which says nothing about where its node is.

Review found that, as first written, the warning never fired for the one address it was for: the first. With nothing declared, the leader answers a renewal at once, without a leadership proof, because there's nothing to fence, and it returned before writing anything down. The nodes, for their part, skipped listing their interfaces while idle, so as not to run `ip` twice a second forever. The notebook was empty exactly when someone typed their first `[address.front]`, and the API test hadn't noticed because it filled the notebook by hand. Now an idle node lists its interfaces every 30 seconds (`IDLE_INTERFACES_EVERY`) and sends the cached list in between, and the leader keeps the latest report from an idle renewal too (`note_report`), apart from the answered renewals: an idle report says where a node is, not that its lease was renewed, so it doesn't count as hearing from it. The new test goes through `/v1/addresses/renew` and `/v1/apply` on a fresh cluster, the way the first address arrives.

What did we not build? BGP and anycast, which no home router speaks. Cloud floating IPs, which move only through a provider's API (most VPS networks ignore gratuitous ARP). And keeping established connections across a failover: a connection to the node that died dies with it, and the client reconnects to the new holder.

## The Perimeter: nftables Firewall

### What we're protecting

A Reliaburger node exposes a lot of ports: the host ports it publishes for workloads (drawn from 10000-32767 by default), gossip (9443), Raft (9444), reporting (9445), the management API (9117), plus whatever the operator runs (SSH, monitoring, etc.). Not all of these should be reachable from the outside.

The obvious approach would be a default-deny firewall: block everything, then poke holes for what's needed. We tried that. Turns out, blocking *everything* also blocks SSH, and the first time you apply a default-deny ruleset on a remote server without an out-of-band console, you learn that lesson the hard way.

So we took a different approach. We only block *our* ports. SSH, the operator's monitoring agent, whatever else they're running — we don't touch it. We're a container orchestrator, not a host firewall.

### What gets blocked

The nftables input chain in the `reliaburger_fw` table has `policy accept` (everything passes by default) and explicit `drop` rules for three groups of ports:

1. **Published host ports**: the ports the port allocator has handed out from `[network] port_range` (10000-32767 by default), held in an nftables set called `published`. External clients should reach workloads through Wrapper (ports 80/443), not by hitting these ports directly.

2. **Cluster ports (9443, 9444, 9445)**: Gossip, Raft consensus, and reporting tree communication. Only cluster node IPs should reach these.

3. **Management port (9117)**: The Bun agent API. Only cluster nodes and operator CIDRs.

Cluster nodes get a blanket `accept` rule that comes *before* all the `drop` rules. So inter-node traffic is never blocked — gossip, scheduling, state replication all work normally. Operator CIDRs (`[security] operator_cidrs`, wired up in Chapter 4) get access to the management port specifically.

The order matters in nftables: first match wins. Cluster node accept → operator CIDR accept → drop rules → everything else passes.

"We only block *our* ports" was a little generous to ourselves, for a while. The first version dropped the whole range, `tcp dport 10000-32767 drop`, not the ports Bun had allocated in it. A Zabbix agent on 10050 or a memcached on 11211 that was there before Bun stopped answering everything outside the cluster the moment Bun started. The November 2026 audit caught it ([#2479](https://github.com/reliaburger/reliaburger/issues/2479)), and 0.3.4 owned up to it with a start-up warning naming each such listener. 0.4.1 fixes it ([#2537](https://github.com/reliaburger/reliaburger/issues/2537)).

### A set that follows the allocator

The drop now names a set instead of a range:

```
table ip reliaburger_fw {
  set published {
    type inet_service
    elements = { 21007, 24113 }
  }
  chain input {
    ...
    tcp dport @published drop
    ...
  }
}
```

An nftables set is a kernel-side hash of values (`inet_service` is nftables' name for a port number), and `@published` matches any of them in one lookup. Ports outside the set aren't mentioned, so the Zabbix agent answers again, and the warning went away with the problem.

Changing *what* is dropped was the easy part. The hard part is *when*. A set that lags behind the allocator by even a moment opens a published port to the world: the workload starts listening, and only then does its port join the set. So we need a rule, and the rule is that a port joins the set before its workload is created, and leaves it only after the port is released.

Two writes keep that rule, and both live in `PublishedPorts` (`src/firewall/published.rs`):

- `cover(port)` adds one port with `add element ip reliaburger_fw published { 21007 }` (and the same for `ip6`, in the same transaction). `create_with_secrets`, the one function every app launch goes through on its way to `grill.create`, calls it first. If the cover fails, the launch fails with it, and the restart backoff tries again later.
- `rebuild(render)` re-applies the whole table, with the set's elements rendered in. The agent's tick asks for one whenever membership changes or the allocator's ports do. That's how a released port leaves the set: at the next tick, never before the workload that held it has gone.

Now picture the race. A rebuild reads the allocator, which holds `{21007}`. Before its `nft` finishes, a deploy allocates 24113, covers it, and starts its workload. Then the rebuild lands, carrying the set it rendered a moment ago, and 24113 is gone. The fix is one lock, a `tokio::sync::Mutex`, held across each write, *including* the read of the allocator. A rebuild can't read the allocator, then sit in `nft` while a cover slips past it. The cover waits, then adds its port to a set the rebuild has finished with:

```rust
pub async fn rebuild<F>(&self, render: F) -> Result<BTreeSet<u16>, FirewallError>
where
    F: FnOnce(&BTreeSet<u16>) -> Result<String, FirewallError>,
{
    let mut kernel = self.shared.kernel.lock().await;
    let ports = self.wanted().await;
    let ruleset = render(&ports)?;
    self.shared.applier.apply(&ruleset).await?;
    *kernel = ports.clone();
    self.shared.rebuilt.send_replace(true);
    Ok(ports)
}
```

The other order is safe for a different reason. If the cover lands first, the port is already allocated by the time the rebuild reads the allocator, so the rebuild renders it too. A port is allocated before it's covered, and released only after its workload has gone, so no rebuild ever renders a set without a port that's still published. `a_rebuild_in_flight_holds_a_cover_back_until_it_lands` holds a rebuild open in its `nft` call, then shows a cover waiting behind it and adding its port afterwards.

`render` is a closure (`FnOnce`: called at most once, so it may move what it captured), and the lock guard is the `kernel` value. A tokio `Mutex` guard, unlike a `std::sync::Mutex` one, may be held across `.await`, which is the whole point here. The set it guards is this process's view of what the kernel holds, so a restart of an already-covered workload checks it and writes nothing.

`PublishedPorts` is generic over the thing that runs `nft`: `pub struct PublishedPorts<A = Nft>`. The `= Nft` is a default type parameter, so the agent writes plain `PublishedPorts` and gets the real binary, while the unit tests write `PublishedPorts<Recording>` and get an applier that records every ruleset and can hold one open. `RulesetApplier` is the trait both implement, and it's the second implementation that earns the trait its place.

`wanted` is the allocator's ports, cut to `[network] port_range`. Since 0.3.5 the allocator holds two kinds of port: the ones it hands to containers, and the ones host apps listen on, which a host app *shares* among its instances (Chapter 7, "Where the service points"). A host app's `port` is whatever its config says, 8080 or 5432, often outside the range. The old range drop never closed those, so a set that followed the allocator blindly would have closed a port that answered everyone the day before. That's a different change, with its own users to ask, so the set narrows the perimeter and never widens it: every port it closes was closed by the range drop too. `cover` writes nothing for a port outside the range, and `wanted` leaves such ports out of the rebuild. `a_rebuild_renders_only_the_ports_inside_the_range` holds a container's port, a host app's port inside the range, a host app's 8080 and an adopted workload's port from an older range, and expects only the first two in the set.

The order for a port *leaving* the set rests on one fact about the supervisor: it releases a port in `retire_instance`, which runs only after the runtime has confirmed the workload exited. A shared port goes back only when its last instance has. So there's no moment where the port is out of the set and something of ours still listens on it. `a_port_leaves_the_set_only_after_it_is_released` rebuilds three times while the port is held and once after, and only the last one drops it.

One kind of instance never reaches `retire_instance`, though. After a restart, Bun retires some of the host-app instances it finds, a second host app on one port, say, and those take no claim in the allocator. Chapter 7 says why: the owning app can't be read reliably from the instance id, and a claim the allocator refused would stop Bun starting. No claim meant no port in `wanted`, so the first rebuild opened the port while the old process still listened on it. A review caught it. The retirement now asks the perimeter directly: `keep_lingering(port)` adds the port to `wanted` next to the allocator's, counted once per instance, and `forget_lingering` takes it out once the retirement has confirmed the exit. Nobody can refuse a lingering port, so Bun still starts. `a_retiring_host_app_keeps_its_port_in_the_perimeter_until_retired` holds and releases one through the agent's own two calls.

The tick's question, "has anything changed?", needed the same care. It used to compare the inputs with the ones the last rebuild rendered. A launch that covers its port and then fails releases the port before the next tick, so the allocator is back where the last rebuild left it, and the tick saw nothing to do. The kernel's set still held the port, though, so outsiders couldn't reach it, and if anything else on the host opened that port later, it answered only members. That's the safe direction, but it's still wrong. `needs_rebuild_for(wanted)` compares the view itself with what the allocator wants, and the tick rebuilds when they differ. It reads the view with `try_lock`, which returns at once instead of waiting: if a cover holds the lock across its `nft` call, the agent's loop doesn't sit behind it, and the next tick asks again. `a_covered_port_released_before_the_next_tick_leaves_the_set` covers a port, releases it and checks the next rebuild drops it.

What if a write fails? A failed cover fails the launch before `grill.create`, so nothing listens on a port that isn't covered, and it marks the perimeter as needing a rebuild, which the next tick does. A failed rebuild is subtler. `nft -f` applies a file as one transaction or not at all, so our first version kept its view after a failure and let covers trust it. But `apply_ruleset` kills an `nft` that runs past its timeout, and the kill can land after the kernel has committed. Say the rebuild was dropping a released port. The kernel no longer holds it, the view still does, and when the allocator hands the port to a new workload, its cover finds it already "there" and writes nothing: a published port open to everyone. So a failed rebuild now clears the view and marks the perimeter as needing a rebuild, the same as a failed cover. Covers wait for the next tick, which writes the whole set again. `a_failed_rebuild_forgets_what_the_kernel_held` fails a rebuild that drops a port, hands the port out again and checks that its cover waits for the rebuild.

### Surviving a crash

A Bun that crashes leaves its workloads running and its tables loaded, set and all. That's the safe direction: every port the old process published is still in the set. The new process starts knowing nothing about the kernel, though, and two things could go wrong. It could publish a new port into a table that isn't there (a fresh boot has no tables until the first rebuild), or keep a stale set forever.

So a cover waits for this process's first rebuild, through a `tokio::sync::watch` channel holding a single `bool`. Adoption runs before the agent's loop starts, and it reserves each surviving workload's port in the allocator. The first tick's rebuild then renders exactly those ports, plus anything allocated since, and drops whatever else the dead process left behind. Nothing is published before that rebuild has landed. `after_a_restart_nothing_is_covered_before_the_set_is_rebuilt` checks the order, and the gated `an_outsider_reaches_an_unused_port_in_the_range_but_not_the_published_ones` (`make test-linux`) checks it against the kernel. Two workloads' ports, covered through real `nft` inside a throwaway network namespace, answer the cluster member and not the outsider. A third listener, on a port nobody allocated, answers both. Then a new `PublishedPorts` adopts one of the two workloads, and its first rebuild closes that port and opens the other.

A cover that waits forever would hang a deploy, so it waits thirty seconds at most and then fails the launch with `the perimeter firewall wasn't in place within 30s to close host port …`. We chose to fail closed. A workload that can't be protected doesn't get published.

Operators feel that choice. Before 0.4.1 the perimeter was best effort: if `nft` was missing, or the kernel rejected a rule, Bun printed a warning and ran the workloads anyway. Now, on a node whose first `nft -f` never succeeds, every launch with a host port inside the range waits its thirty seconds and fails with that message, while Bun's log repeats `warning: firewall reconciliation failed:` with `nft`'s own error at each retry. `relish wtf` has no perimeter check yet, so all it shows is an app short of replicas on that node. Workloads with no published port, and host apps listening outside the range, start as before. The manual's security chapter tells the operator what to install or load. A deploy that fails loudly on one node is a better trade than a port that's quietly open to the internet.

The other half of the same issue: nothing ever removed the tables. Stop Bun for good and the drops stayed loaded until a reboot. Bun can't take them down on every stop, because a crashed Bun's workloads keep running and the drops guard their host ports until the next Bun takes over. A graceful shutdown stops every workload first, though, so `remove_perimeter_if_nothing_runs` checks that each one it stopped really is gone and then applies `removal_ruleset`: for each family, `table … reliaburger_fw {}` followed by `delete table … reliaburger_fw`. The empty `table` line is the same trick the apply uses. It creates the table if it's missing, so the delete never fails on a table that isn't there. Only the perimeter goes. The `reliaburger` table (port map and masquerade) and `reliaburger_isolation` belong to containers, and they stay.

### The packets that never reach input

Here's a question worth pausing on. A client outside the cluster connects to `node-ip:21000`, and 21000 is a port Bun published for a container. Which chain sees that packet?

Not the input chain. The `reliaburger` table's prerouting rule rewrites the destination to the container's address before the kernel decides where the packet goes. After the rewrite it isn't addressed to the node any more, so the kernel routes it down the *forward* path, past the input chain and its `tcp dport @published drop`, and into the container. The input chain only ever saw the host ports nothing had rewritten.

So the `reliaburger_fw` table has a second chain, a filter chain on the forward hook, where those packets do go:

```
chain forward {
    type filter hook forward priority -10; policy accept;
    ct direction reply ct state established,related accept
    iifname "veth-*" accept
    ip saddr { 10.0.1.1, 10.0.1.2 } accept
    ct status dnat oifname "veth-*" drop
}
```

It holds published ports to the input chain's policy: replies, this node's own containers (every host-side veth is `veth-…`) and cluster members get through. Any other connection the port map rewrote (`ct status dnat`: conntrack remembers that this connection's destination was translated) on its way to one of our containers (`oifname "veth-*"`) is dropped. Operator CIDRs and bootstrap peers aren't on the list, just as they aren't for host ports in the input chain.

Our first version of this chain sat on the prerouting hook, ahead of the rewrite, and dropped `tcp dport 10000-32767` for every local address. It did the job for published ports, and broke something else. The release soak runs Bun's API on 29117, ingress on 28080 and the registry on 25050, all inside the default range. Those ports are Bun's own listeners, not published ones, and the input chain lets operators reach the API port before its host-port drop. The prerouting chain had no such allowance, so it dropped them first. We briefly made Bun refuse to start with a service port inside the range, which would have refused the soak's own nodes. The fix was to stop matching a range at all. Only ports in `@portmap` are ever rewritten, so matching the rewrite drops exactly the published ports and leaves every other port in the range to the input chain's rules. Port numbers were the wrong question; "did the port map touch this?" was the right one.

The allocator got the matching half of the fix. It probes the host and skips ports something already listens on, but ingress binds late, after the first workloads may have started. So `PortAllocator::excluding` takes the node's own service ports (`NodeConfig::service_ports()` plus the `--listen` port), and those are never handed out, listening or not.

The same list used to close one more gap, in the input chain. Its old range drop didn't know which ports in the range were containers' and which were Bun's, so ingress on 28080 answered only cluster members, while on 80 it answers the world. The perimeter took the service ports and accepted them just ahead of the range drop. The `published` set made that line redundant: the allocator never hands out a service port, so none is ever in the set, and ingress on 28080 answers everyone because nothing drops it. The API and cluster ports keep their own `tcp dport 9117 drop` and friends, after the operator and member accepts, wherever they sit.

Legitimate traffic still flows. Wrapper on another node reaches a backend at `node-ip:host-port` from that node's address, a cluster member. A container calling a remote backend through Onion leaves its node masqueraded behind the node's address too. Local backends never need the host port at all: Onion and Wrapper send them to the container's own address.

### Two address families, two tables

An early version of this ruleset lived in a single `table ip reliaburger_fw`. Spot the problem? In nftables, the `ip` family only matches IPv4 packets. Every one of those carefully ordered drop rules was void for IPv6 traffic — a client connecting to `[::1]` equivalent addresses or the node's global v6 address sailed past the "blocked" management port. A firewall that only guards one address family isn't half a firewall; it's a decoy.

The generator now renders the same policy twice: once for `table ip reliaburger_fw` and once for `table ip6 reliaburger_fw` (same name, different family — nftables treats them as distinct tables). Port drops appear in both. Source-address rules go where they belong: v4 cluster nodes and operator CIDRs into the `ip` table, v6 ones into `ip6`. A test pins that a v6 operator CIDR never leaks into the v4 half and vice versa.

Two more hardening notes from the same pass. First, operator CIDRs come from `node.toml`, and the old code interpolated them into the `nft -f` script as raw strings — a config value of `10.0.0.0/8; drop` would have become part of the ruleset. Now every CIDR is parsed into a real address and prefix length, validated (`10.1.2.3/8` with host bits set is an error, not a guess), and only the re-serialised form is ever rendered. Config is input; input gets validated. Second, the `nft` invocation itself now runs under a ten-second `tokio::time::timeout` — a wedged nft process used to be able to hang the agent's event loop indefinitely.

### Testable without root

The ruleset generation is a pure function: it takes a config, a set of cluster node IPs and the published ports, and returns a string of nftables rules. No kernel interaction. We test it on macOS just like any other unit test:

```rust
#[test]
fn ssh_not_mentioned() {
    let config = PerimeterConfig::default();
    let rules = generate_ruleset(&config, &ClusterNodes::new(), &BTreeSet::new());
    assert!(!rules.contains("dport 22"));
}

#[test]
fn cluster_nodes_bypass_all_blocks() {
    let nodes = cluster_with_nodes(&["10.0.1.1"]);
    let rules = generate_ruleset(&config, &nodes, &BTreeSet::new());
    // Accept comes before drop
    let accept_pos = rules.find("10.0.1.1 } accept").unwrap();
    let drop_pos = rules.find("@published drop").unwrap();
    assert!(accept_pos < drop_pos);
}
```

Applying the rules to the kernel (`nft -f -`) is a separate function that only runs on Linux. The same split we use everywhere: pure logic is cross-platform, I/O is platform-gated.

### Rootless and the firewall

If you're running Bun in rootless mode (no root, user namespaces), the firewall is automatically disabled. nftables needs `CAP_NET_ADMIN`, which non-root users don't have. This is fine for development — single-user dev setups don't need a perimeter firewall. The `PerimeterConfig` has an `enabled` flag that's set to `false` automatically when rootless mode is detected.

You can also disable it manually in `node.toml` for any node that shouldn't apply perimeter rules (e.g., if you're behind an external firewall that handles this).

### TLS: the self-signed stub

Wrapper listens on port 443 with TLS 1.2+ enforced via `rustls` (a memory-safe TLS implementation — no OpenSSL). For Phase 3, we generate a self-signed certificate on startup using `rcgen`:

```rust
pub fn generate_self_signed_cert()
-> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), TlsError> {
    let cert = rcgen::generate_simple_self_signed(
        vec!["localhost".to_string(), "127.0.0.1".to_string()]
    )?;
    Ok((CertificateDer::from(cert.cert), PrivateKeyDer::try_from(cert.signing_key.serialize_der())?))
}
```

Operators can also provide their own cert and key via config (`tls_cert_path`, `tls_key_path`) for environments where a real certificate is available outside of Reliaburger's control.

Sesame later added cluster-CA certificates, and operators can load a certificate and key from disk. Automatic ACME/Let's Encrypt provisioning didn't make the v1 cut, so `auto` and `acme` failed route validation instead of falling back to either plaintext or a self-signed certificate. `acme` arrived in 0.4.0 ([Certificates from a public CA](#certificates-from-a-public-ca)).

### One listener, a certificate per route

Each route picks its certificate with `tls`: `cluster` for a leaf from the cluster's Ingress CA, `explicit` for the operator's pair. But a node has one HTTPS listener for every route, and until 0.3.0 that listener made one choice for all of them: the disk pair if the node had one, the Ingress CA if it didn't. So a `cluster` route on a node with a disk pair got the operator's certificate, and an `explicit` route on a node without one quietly got a cluster leaf (#2011). The route's mode only decided whether plain HTTP redirected.

The fix uses the one thing a TLS client tells us before we must answer: the hostname in its SNI (Server Name Indication, the name the client puts in its first handshake message). rustls asks a `ResolvesServerCert` for the certificate on every handshake, and `RouteCertResolver` answers by looking the host up in the routing table:

```rust
match (mode, server_name) {
    (Some(TlsMode::Explicit), _) if self.operator.is_some() => CertificateSource::Operator,
    (Some(TlsMode::Cluster), _) if self.cluster.is_some() => CertificateSource::Cluster,
    (Some(TlsMode::Explicit), Some(host)) => {
        self.warn_once(host, "explicit", "no tls_cert/tls_key pair in [ingress]");
        CertificateSource::SelfSigned
    }
    (Some(TlsMode::Cluster), Some(host)) => {
        self.warn_once(host, "cluster", "no Ingress CA (council state is missing)");
        CertificateSource::SelfSigned
    }
    _ if self.operator.is_some() => CertificateSource::Operator,
    _ => CertificateSource::SelfSigned,
}
```

A `match` arm can carry a guard (`if ...`) that must also hold for the arm to win, so the first two arms say "this mode, and the node has what it needs". When it doesn't, the host gets the self-signed certificate and one warning, never the other mode's certificate. A client that checks names rejects the self-signed one, which is the honest answer from a misconfigured node. Everything else (a plain-HTTP route reached over HTTPS, an unknown host, a handshake with no SNI) gets the operator pair when there is one, and the self-signed certificate when there isn't. That last part is a change: a cluster-mode node with no disk pair used to mint an Ingress CA leaf for any routed host, plain routes included. Now only a `tls = "cluster"` host gets one, which is what the mode says.

The resolver holds the two sources as `Option<Arc<FileCertResolver>>` and `Option<Arc<dyn ResolvesServerCert>>`. The second is a trait object: Bun wraps the Ingress CA resolver in a `ReloadableCertResolver` so a CA rotation can swap it, and the listener doesn't need to know which concrete type it got. `resolve` is a synchronous callback on the handshake path, so it can't `.await` the routing table's tokio lock. Our first version used `try_read()` and served self-signed when that failed. Review caught the hole: tokio's `RwLock` is fair, so `try_read()` fails not only while a rebuild holds the write lock but also while one is merely waiting for it, and a proxy handler can hold a read lock across an `.await`. Every `explicit` host then got a certificate a validating client rejects, for as long as that lasted.

So the table publishes a snapshot instead. `CertificateModes` holds an `Arc<HashMap<String, TlsMode>>` behind a `std::sync::RwLock`, and every `rebuild` ends by building a fresh map and swapping it in. The resolvers read the last one:

```rust
pub fn get(&self, host: &str) -> Option<TlsMode> {
    let current = Arc::clone(&self.current.read().unwrap_or_else(|p| p.into_inner()));
    current.get(&normalise_host(host)).copied()
}
```

This is the one place a std lock beats tokio's. It's held only long enough to clone an `Arc` (a reference-count bump), never across an `.await`, and the code reading it is synchronous anyway. Writers build the whole map first and swap the pointer, so a reader sees either the old map or the new one, never half of each. `unwrap_or_else(|p| p.into_inner())` recovers a poisoned lock: Rust marks a lock poisoned when a thread panics holding it, but a panic mid-swap can't leave a torn `Arc`.

The cluster resolver caches the leaf it signs for each host, up to 1,024 of them. The first version never evicted anything: once the cache was full, a new host was never cached, so every handshake for it generated a key and signed a leaf. TLS session resumption is off, so that was every connection. A team that deploys a preview app per pull request, each on its own host, gets there over the life of one Bun process (#2430). A full cache now makes room before it inserts: hosts that lost their `tls = "cluster"` route and expired leaves go first, and if every entry is still live, the one whose last handshake is oldest goes. Each entry records that time, updated on every cache hit. The cache stays a `HashMap` behind a `std::sync::Mutex`; at 1,024 entries a linear scan for the oldest is cheap, and it happens only when the cache is full. The tests shrink the cap to three or four with a test-only `with_cache_capacity`, so they don't sign a thousand certificates.

The resolver takes the `Arc<CertificateModes>` once, when the listener binds. That only works if the table keeps the same one for life, and the agent sometimes swaps in a whole new table (`*table = candidate`), which would leave the resolver watching an orphan. `RoutingTable::replace` takes the new routes but keeps its own handle and publishes to it, and the agent's three swap sites use it.

SNI names a host, not a path, so two routes on one host share a certificate. When they disagree, `explicit` wins over `cluster`, since the operator chose that certificate for that name on purpose. `RoutingTable::certificate_mode` makes that call, and its test pins it.

The tests that caught the old behaviour run real handshakes against one listener with both kinds of route and check which leaf comes back: the operator's for `explicit`, one the Ingress CA signed for `cluster` (`tests/suite/ingress_route_tls.rs`). Two older tests had passed a plain certificate as the "cluster" resolver to get a known leaf on every host. That leaned on the listener-wide behaviour, so they now load an operator pair instead.

### Certificates from a public CA

A `tls = "cluster"` certificate is only as good as the clients that trust the cluster root, which for a public website is nobody. `tls = "explicit"` works, but someone has to get a certificate, copy it to every node and remember to do it again in two months. ACME (Automatic Certificate Management Environment, [RFC 8555](https://datatracker.ietf.org/doc/html/rfc8555)) is how Let's Encrypt and most public CAs automate that: an account, an order for a name, a challenge proving you control the name, a CSR, a certificate. 0.4.0 adds `tls = "acme"` (#1667).

The interesting part isn't the protocol. It's that we have several nodes and one hostname. The CA's HTTP-01 challenge says "serve this string at `http://shop.example.com/.well-known/acme-challenge/<token>`", and the CA connects to whatever address DNS gives it. If every node ran its own ACME client, three nodes would place three orders for one name, race each other into the CA's rate limits, and answer each other's challenges wrong. So the leader is the one client, and the challenge goes where every node can read it: council state.

```rust
pub struct AcmeState {
    pub settings: Option<AcmeSettings>,
    pub account: Option<AcmeAccount>,
    pub challenges: BTreeMap<String, AcmeChallenge>,
    pub certificates: BTreeMap<String, AcmeCertificate>,
    pub failing: BTreeMap<String, AcmeHostStatus>,
    pub generation: u64,
}
```

Every change to it is one `RaftRequest::Acme(Box<AcmeChange>)`, and `AcmeState::apply` checks before it touches anything, so a refused change leaves the state as it was. The `Box` keeps `RaftRequest` small: an enum is as big as its biggest variant, and every log entry pays for that. Private keys never go in as they are. The account's credentials and each certificate key are sealed with the cluster's wrapping key, as the CA keys already are, and a test serialises the whole state and checks the secret isn't in it.

#### Why instant-acme, and why not its HTTP client

We didn't write RFC 8555 ourselves. Nonces, JWS signatures, polling an order until it's ready: that's a few thousand lines other people have already debugged against Let's Encrypt. [instant-acme](https://github.com/djc/instant-acme) is pure Rust on tokio, keeps account credentials as a serialisable value (we need to put them in Raft), supports ARI for renewal, and has P-256 account keys. Its default build brings hyper-rustls with the platform verifier and aws-lc. We already have rustls with ring and one reqwest client every outbound call starts from, so we turned its defaults off and gave it our own transport. instant-acme asks for one method:

```rust
pub trait HttpClient: Send + Sync + 'static {
    fn request(
        &self,
        req: Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, Error>> + Send>>;
}
```

That return type is worth a pause if you come from Go or Python. An `async fn` in Rust returns an anonymous type that implements `Future`; each `async fn` has its own. A trait the library stores as `Box<dyn HttpClient>` (a trait object: "some type implementing this, decided at run time") can't have a method returning "some type I'll tell you later", because callers through the `dyn` pointer need to know the return type's size. So the method returns a `Box<dyn Future>` instead: a heap pointer to any future. `Pin` promises the future won't move in memory once polled, which async code needs because a future can hold references into itself. Our implementation builds the future with an `async` block and boxes it:

```rust
fn request(&self, request: Request<BodyWrapper<Bytes>>) -> Pin<Box<dyn Future<...> + Send>> {
    Box::pin(Self::send(self.client.clone(), request))
}
```

`send` turns the request into a reqwest call. The body arrives as an `http_body::Body` whose error type is `Infallible`, an enum with no variants, so the error branch of collecting it can't happen, and Rust lets us say so with a `match` that has no arms:

```rust
let body = match body.collect().await {
    Ok(collected) => collected.to_bytes(),
    Err(never) => match never {},
};
```

The payoff is in the trust store. A test CA like Pebble serves its directory under its own root. Our transport starts from the same builder as every other client and adds the cluster's `acme_ca_root`, so pointing a cluster at Pebble is one line of config, not a different TLS stack.

#### The narrowest plaintext exception we could write

Port 80 redirects every TLS route to HTTPS, and that's why ACME needs an exception: the CA fetches the challenge over plain HTTP and won't follow a redirect to a certificate that doesn't exist yet. The exception is a token, not a path:

```rust
if !over_tls && let Some(answer) = acme_challenge_answer(state, &host, &path) {
    return /* 200, the key authorisation */;
}
```

That `if ... && let Some(...) = ...` is a let chain, new in Rust 2024: a condition and a pattern match in one `if`, with `answer` bound only when both hold. `acme_challenge_answer` answers only `/.well-known/acme-challenge/<token>` for a token in council state, asked for under the host it was issued for, before it expires. Any other token on that path gets the redirect it always got, and the HTTPS listener never answers a challenge at all.

How does the ingress see council state? The state machine already publishes API tokens on a `watch` channel when they change, so a node's API takes a new token at once. ACME does the same, and it gets the change detection almost free. `DesiredState` holds its collections in `Shared<T>`, a copy-on-write `Arc` (#2435): an entry that doesn't touch the ACME state leaves its pointer alone, so "did it change?" is a pointer comparison:

```rust
self.acme.send_if_modified(|current| {
    if Arc::ptr_eq(current, &applied) { false } else { *current = applied; true }
});
```

Then the order of events matters. If the leader told the CA "ready" the moment its own write committed, the CA might ask a follower that hasn't applied the entry yet and fail the authorisation, and Let's Encrypt doesn't let you retry a failed one. So the leader commits, then acts: `CouncilChallengePublisher` waits until every voter's log holds the challenge (from openraft's replication metrics), gives followers half a second to apply it, and only then readies the challenge. A voter that doesn't catch up in ten seconds is probably down, and the CA asks whichever node DNS names, so the leader goes ahead. The same commit-then-act order runs the CA rotation in chapter 10.

The publisher is a trait with two `async` methods, which Rust has allowed in traits since 1.75:

```rust
pub trait ChallengePublisher {
    fn publish(&mut self, host: &str, token: &str, key_authorization: &str)
        -> impl Future<Output = Result<(), String>> + Send;
    fn withdraw(&mut self, token: &str) -> impl Future<Output = ()> + Send;
}
```

`impl Future + Send` in a trait says "each implementation returns its own future type, and it's `Send`", so the order can run on any tokio worker. Unlike instant-acme's `HttpClient`, nothing stores a `dyn ChallengePublisher`, so we don't need the box. `order_certificate` withdraws every challenge it published before it returns, whether the order worked or not.

#### Issuing, and serving on every node

With an account and a way to answer challenges, the leader's job is a loop. Every tick it asks one question of council state: which `acme` host needs an order now? `needs_order` says yes when there's no certificate, when the certificate came from another CA, or when it's two-thirds of the way through its life, and no for a host whose last failure is still backing off. Two-thirds, not "30 days before expiry", because Let's Encrypt's certificates are getting shorter: 90 days now, 64 from February 2027, 45 from February 2028. The test pins all three. One order runs at a time for the whole cluster, which is the cheapest way to never hit a CA's rate limits from three directions at once.

What comes back goes into council state in one entry: the chain, and the key sealed the moment it leaves the order. A failure goes in too, with how many in a row and when to try again, so a new leader doesn't start hammering the CA the moment it's elected.

Serving is the part that has to be fast. rustls asks for a certificate on every handshake, synchronously, and unsealing a key is AES-GCM plus parsing a PKCS#8 blob. So `AcmeCertificates` does that work when council state changes, not when a client connects. It follows the same `watch` channel the challenges come from, and when the stored certificates differ from what it loaded, it unseals them all in `spawn_blocking` (a tokio call that runs a closure on a thread meant for blocking work, so the async workers keep serving) and swaps in a new map:

```rust
let unsealed =
    tokio::task::spawn_blocking(move || unseal_all(&unsealing, &wrapping_key)).await;
if let Ok((served, errors)) = unsealed {
    self.publish(served);
    // ...
}
```

The closure is `move`, so it owns its own `Arc` of the state and its own copy of the 32-byte key: `spawn_blocking` may run it on another thread after the caller has moved on, and Rust won't let it borrow anything that might not live that long. A handshake then does what `CertificateModes` does: clone an `Arc` out of a `std::sync::RwLock` and look the host up.

`RouteCertResolver` gets one more arm. An `acme` host with a valid stored certificate gets it; one without gets the cluster Ingress CA's leaf, because a site with a browser warning beats a site that's down while the first order runs or fails:

```rust
(Some(TlsMode::Acme), Some(host)) if self.acme_key(host).is_some() => CertificateSource::Acme,
(Some(TlsMode::Acme), _) if self.cluster.is_some() => CertificateSource::Cluster,
```

That fallback needed one change elsewhere: the Ingress CA resolver only mints leaves for hosts on its allowlist, so a stray SNI can't make it sign forever. `acme` hosts joined the list. Renewal needs nothing new at all. The leader orders again at two-thirds, the new certificate replaces the old in council state, every node reloads its map, and the next handshake gets the new one.

#### When the CA says so

Two-thirds is a guess about what the CA wants. ARI (ACME Renewal Information, [RFC 9773](https://www.rfc-editor.org/rfc/rfc9773.html)) lets the CA say it: give it the certificate's identifier and it answers with a window to renew in, and a `Retry-After` for when to ask again. When a CA has to revoke a batch of certificates early, it moves their windows into the past and every ARI client renews on its next check. So right after the leader stores a certificate it asks, records the window next to the certificate, and asks again when told. `renewal_due_at` uses the window when there is one:

```rust
if let Some(window) = certificate.renewal_window {
    return window.start_unix + (window.end_unix - window.start_unix) / 2;
}
```

The RFC suggests a random point in the window, so a CA's millions of clients don't all arrive at once. We're one client with one order at a time, so the midpoint does the same job and a test can predict it.

Rate limits needed a small trick. When Let's Encrypt is rate-limiting you, it answers 429 with a `Retry-After`, and the polite thing is to wait that long. instant-acme turns the response into an error and drops the header. But we own the transport, so the transport writes it down:

```rust
if matches!(status.as_u16(), 429 | 503)
    && let Some(until) = headers.get(RETRY_AFTER).and_then(/* seconds or an HTTP date */)
{
    retry_after.record(until);
}
```

`RetryAfterHint` is an `Arc<std::sync::Mutex<Option<i64>>>` shared by the transport and the leader; the transport is boxed away inside instant-acme's account where we can't reach it, so the shared `Arc` is how the two talk. It's a std lock, not tokio's, because it's held for the length of an integer copy and never across an `.await`, which is the one case the project allows. After a failed order the leader takes the hint and waits for whichever is later, the CA's time or its own backoff.

The rest of step 3 is about telling people. `relish acme` prints each host's dates, when it renews and why the last order failed, from `GET /v1/acme`, which reads council state and leaves out every key, sealed or not. `relish wtf` turns the same answer into findings: a host with no certificate whose orders fail is critical, because its visitors see a warning; a certificate a third of its remaining life past the renewal point is a warning, because the leader would have renewed it by then if it could; and seven days from expiry is critical. `relish acme --set node.toml` changes the settings afterwards, reading the CA root file on your machine, so the file never has to be on a node.

#### The node with no seat

Everything so far leaned on every node having a Raft replica. A cluster bigger than seven nodes has workers with no seat on the council, and no replica: they've been getting their API tokens and revocation list from the leader's security view since #1477, fetched every five seconds. ACME joins them (#2751). The view now carries the ACME state with one thing taken out, the account, which only the leader needs. On the worker, adopting a view does what applying an entry does on a voter:

```rust
if !self.holds_security_state().await {
    self.state_machine
        .publish_leader_acme(std::sync::Arc::new(view.acme.clone()));
}
```

`publish_leader_acme` sends on the same `watch` channel the ingress already follows, so nothing downstream knows or cares where the state came from. It compares by value rather than by pointer, because every fetched view is a fresh copy and a pointer comparison would wake the ingress every five seconds for nothing. The one cost is time: a worker can be a refresh behind, so after the voters hold a challenge the leader waits one refresh interval more before telling the CA. Six seconds per order, every couple of months per host. The Pebble test for it points the CA at a fourth node that never joins the council, feeds it the leader's view through the real API route, and checks that it answers the challenge and serves the certificate.

#### What an outside review found

Before the branch left draft, the laptop session read it cold. The happy path held up: keys sealed, the admin check on `--set`, the timeouts. The trouble was in what happens when things go wrong, which is where an orchestrator lives.

The worst one was a renewal that could never finish. A renewal order names the certificate it replaces, and a CA refuses a second order naming the same one (`alreadyReplaced`). So if a leader died between placing the order and finishing it, every later leader's renewal was refused, for days, or for good once the certificate expired. The fix is small and lives in `order_certificate`: when the CA refuses an order because of `replaces`, place it again without. And never name a certificate that has already expired; it isn't being replaced, it's gone.

Several more came from one habit: trusting that a write to council state lands. The leader backed off a failing host by writing the failure into council state and reading it back next tick. A write that timed out, or was refused, meant no backoff, and a new order to the CA five seconds later. Let's Encrypt allows five failed validations per name per hour. So the backoff now lives in two places, council state for the next leader and a `HashMap` in `AcmeLeader` for this one, and the later of the two wins. The same goes for an account the CA created but council state didn't take: the leader keeps it in memory and writes it again, rather than asking the CA for another.

A dead leader also left its challenges behind, and with 64 of them council state refused every new one. Now adding a challenge prunes every challenge expired as of the new one's creation. The cutoff comes from the entry, not from each node's clock, so every replica prunes exactly the same ones. That matters: a state machine that gives different answers on different nodes isn't one state machine.

The six-second wait for nodes with no Raft seat was a guess, and the review showed when it would be wrong: a view fetch can take ten seconds. Guessing longer would cost every order on every cluster. So the leader stopped guessing and asks: it fetches the challenge from every node's plain listener, with the real `Host`, until each answers. A node that refuses the connection has no ingress, and the CA can't reach it either. The probe takes a closure that names the nodes, `Fn() -> Vec<SocketAddr>`, which Bun builds from the gossip directory and a test builds from a fixed list. That's the one place in this module where a trait object earns its keep: an `Arc<dyn Fn ...>` lets the probe be cloned into each order without caring where the addresses come from.

The fake CA in `wrapper::acme::fake_ca` exists for these paths. Pebble is honest but polite; it won't answer 429 on demand. The fake serves just enough of RFC 8555 over TLS (a directory, a nonce, an account) to answer a rate limit or refuse every order, and it counts how often it was asked, so a test can check that a refused write didn't send the leader back to the CA.

#### Testing against a real CA

Mocking an ACME server would test our mock. [Pebble](https://github.com/letsencrypt/pebble) is Let's Encrypt's own small test CA, one Go binary, with a companion DNS server. `make test-acme` downloads a pinned release, checks its SHA-256, and runs `tests/acme_pebble.rs`. Each test makes a fresh root, serves Pebble's directory under it, points Pebble's DNS at a server that answers every name with 127.0.0.1, and tells Pebble to validate HTTP-01 on the ingress's plain port. Pebble injects bad nonces and random validation delays by default to shake out clients; our suite runs with retries at zero, so the test turns both off. The first test seeds the settings, applies an `acme` app, lets the leader create the account, reopens it from council state the way a new leader would, and orders a certificate, with Pebble fetching the challenge from the ingress. The second builds a three-node council on the real TCP Raft transport, gives each node its own ingress, and points Pebble at node 2's plain port, so the challenge has to travel through Raft to a follower before the CA can see it. Then it checks that all three nodes serve the certificate to a client that trusts nothing but Pebble's root, and that before the order, none did. The third is F08's completion test, "renewal under live traffic". Pebble issues certificates that last 30 seconds, so the renewal comes round quickly. While it happens, one task per node sends a request every 50 ms, each on a fresh TLS connection (`pool_max_idle_per_host(0)`), so every request does a handshake and sees whichever certificate the node is serving at that moment. The test waits until all three nodes serve the new certificate, then checks that not one request failed. CI runs all three on every PR, in the `ACME against Pebble` job.

Pebble and its DNS server need four listening ports between them, and the harness picks each one by binding port 0, reading the number the kernel chose and closing the socket. Between that close and Pebble's bind, any other process on the host can take the port. On 18 December 2026 one did, in a merge-queue run: Pebble logged "Listening", its error log said `bind: address already in use`, and the test waited 20 seconds for a directory that would never answer (#3026). Holding the socket open and passing it to the child would close the race, but Pebble takes addresses, not file descriptors. The fix has two parts. First, the ports no longer come from the kernel. The Bun fixtures already lease theirs from a range of their own, 27000 to 29999, which sits below every ephemeral range, so the kernel never hands one out for an outgoing connection. A lease is a lock on a file named after the port, and `PortBlockReservation::try_reserve` takes it only after binding each port for both TCP and UDP, which matters here because challtestsrv serves DNS on both. `PebblePorts::fresh` now leases a block of five, and the `Pebble` keeps the lease in a field until it's dropped, so no other test in the suite takes those ports while Pebble runs. Second, a lease only binds processes that take leases, so `Pebble::start` still treats a lost port as a reason to try again: while it waits for the directory, it checks whether either child has exited (`Child::try_wait`, which returns `Ok(None)` while the process is still running) or logged `address already in use`. If so, it kills both, drops the lease, takes a new one and starts again, up to three times. A healthy start does no extra work beyond a cheap check between polls. The test for the backstop holds a listener on the port it hands the first attempt, and checks that the second attempt comes up on another one.

## What we learned

### `wrapping_add` is not optional

In C, integer overflow wraps silently. In Go, it wraps silently. In Rust, it panics in debug mode. Our IP calculation code crosses a /24 boundary (that's the whole point of a /23), so the third octet needs to overflow from one block into the next. The first time we ran it, the test panicked. The fix: `wrapping_add`. Two extra characters and a lesson in Rust's "no silent bugs" philosophy.

If you come from C and find this annoying, think about it the other way: every integer operation in your C codebase that doesn't intend to wrap is a latent bug. Rust makes you choose. Explicit is better than implicit, even when it's more typing.

### Shell out to `ip` for one-time setup, eBPF for the hot path

We could have used the `netlink` crate to talk directly to the kernel for veth setup. We chose `ip` commands instead. Not because netlink is hard (it is, but that's not the point), but because debuggability matters more than elegance for one-time setup. When a veth pair isn't working, `ip link show` and `ip netns exec` are your friends. If we'd used netlink, we'd be debugging opaque byte sequences.

The eBPF connect hook is the opposite: it runs on every `connect()` syscall in the hot path. Zero overhead is non-negotiable. Shelling out to anything would be absurd. Match the tool to the frequency.

### Test the logic, gate the I/O

Half of this chapter's code needs root on Linux. But the interesting logic (IP calculation, rule generation, VIP hashing, service map operations, routing table lookups) is pure functions. By splitting them cleanly from the I/O (creating namespaces, loading BPF programs, applying nftables rules), we get fast cross-platform tests for the logic and gated integration tests for the plumbing. `cargo test` on a MacBook runs in 4 seconds. The full suite in a Linux VM takes 30 seconds.

### The BPF hook we wanted didn't exist

We spent two days trying to do DNS in-kernel with `cgroup/sendmsg4` and `cgroup/recvmsg4`. The hooks can modify the destination address but can't read the UDP payload. Can you see the problem? You can redirect a DNS query to your own server, but you can't parse which name was queried or synthesise a response. The BPF helper we'd need only works with `SK_MSG` programs, not cgroup socket address hooks.

50 microseconds in userspace beats two weeks fighting kernel limitations. Pragmatism over purity.

### Pin the instruction set, not just the source

When the quickstart guest moved to Ubuntu 26.04 (Chapter 9), we built `bun` inside a 26.04 VM to try it, and every node crash-looped at start-up. The verifier on 26.04's kernel 7.0 refused `onion_connect`:

```text
231: (9c) w5 %= w3        ; R5=scalar()
232: (26) if w5 > 0x1f goto pc+12
...
236: (0f) r0 += r4
math between map_value pointer and register with unbounded min value is not allowed
```

That's the backend pick, `idx = (rr + i) % val->count` followed by `if (idx < MAX_BACKENDS ...)`. The `w` registers are the giveaway. They're the 32-bit halves of the `r` registers, and they only appear in BPF v3, which newer clang targets by default. Our release builds run on Ubuntu 22.04, whose clang 14 targets v1 and does all of that arithmetic in 64 bits. The VM had clang 21. After the 32-bit modulo the verifier knew nothing about `w5`. The bounds check then limited only its lower 32 bits, and the 64-bit copy that indexes the array was still unbounded as far as the verifier could tell. The released `bun` 0.1.6, built with clang 14, loaded on the same kernel without complaint.

So the source hadn't changed and the kernel would take the program. What changed was the compiler's idea of which instructions to use. `build.rs` now passes `-mcpu=v1`, so every clang emits what the release builds always did. A test in `tests/ebpf.rs` opens each `.bpf.o` with the `object` crate and fails on any 32-bit ALU or jump instruction, the low three bits of each 8-byte opcode, so a toolchain upgrade can't quietly bring them back. It runs with `make test-linux`, beside the tests that load the programs into the kernel.

### AtomicU64 for round-robin

The routing table's round-robin counter uses `AtomicU64` with `Ordering::Relaxed`. If you're coming from Go, think `atomic.AddUint64` with no memory barrier. If you're coming from C, think `__atomic_fetch_add` with `__ATOMIC_RELAXED`.

Why relaxed? Because we don't care about precise ordering between threads. If two requests arrive simultaneously and both increment the counter, they'll pick different backends — that's the desired outcome. We're not coordinating anything; we're distributing load. The weaker memory ordering means no cache-line bouncing on most architectures.

The counter had a weakness that ordering has nothing to do with: it lived in the route, and the route didn't survive a rebuild. Any deploy, health flip or catalogue change anywhere in the cluster rebuilds the whole table, and every rebuilt route started its counter at 0 again. A route with fewer requests than rebuilds then sent almost all of them to its first backend, while the other replicas sat idle (#2454). The kernel had the same bug in its own counter: every write of a service's `backend_map` entry set `rr_index` back to 0. Now `rebuild` and `replace` copy each route's position into the new route with the same host and path prefix, and the BPF map writers read the old entry first and keep its index through `carry_round_robin`:

```rust
pub fn carry_round_robin(previous: Option<&BackendValue>, new: BackendValue) -> BackendValue {
    BackendValue {
        rr_index: previous.map_or(new.rr_index, |previous| previous.rr_index),
        ..new
    }
}
```

`..new` is the struct update syntax from Chapter 1: every field we didn't name comes from `new`. `map_or` is the `Option` version of "if present, transform it, else use this default". The read and the write aren't atomic against the connect hook, which may advance the index in between, so a few increments can be lost; for spreading load that doesn't matter. Keeping the helper pure lets a unit test check it without a kernel, and `a_rewritten_backend_entry_keeps_its_round_robin_position` in `tests/ebpf.rs` checks the real map: four connections to a VIP, each followed by a rewrite of its entry, must reach both backends.

### `#[repr(C)]` is your FFI contract

Without `#[repr(C)]`, Rust will reorder struct fields for alignment efficiency. That's great for pure-Rust code and terrible for eBPF maps, where the kernel reads raw bytes at fixed offsets. Every struct shared between Rust and BPF gets `#[repr(C)]` and explicit `_pad` fields. If you forget, the kernel reads garbage from the map — and debugging "why does my BPF program think the port is 0?" is not fun.

### A reverse proxy is a translator, not a photocopier (post-audit fix)

Once the ingress proxy was actually serving traffic, an audit caught it copying headers too faithfully. A proxy sits between two separate HTTP connections, and some headers describe *the connection*, not *the message*: `Connection`, `Transfer-Encoding`, `Keep-Alive`, `Upgrade`. RFC 7230 calls these "hop-by-hop", and they must not be passed along. We were forwarding all of them, and worse, copying the backend's `Transfer-Encoding: chunked` onto a response whose body we'd already buffered into a fixed-size chunk. The client saw a header promising chunked framing over a body that wasn't. The fix is a small filter applied in both directions: drop the hop-by-hop set, drop anything the peer named in its own `Connection` header, and let the HTTP library compute framing for the body we actually send.

The WebSocket path had a subtler hole. Our handler read the backend's `101 Switching Protocols`, then returned its own hand-written `101` to the client — without the `Sec-WebSocket-Accept` header the client needs to finish the handshake, and while quietly dropping the backend socket. It looked done in a code review and worked in no real browser. The real version takes the client's upgrade future (`hyper::upgrade::on`), relays the backend's *actual* handshake response verbatim, and then splices the two raw streams with `tokio::io::copy_bidirectional`. After the upgrade, Wrapper is a dumb pipe — it doesn't parse WebSocket frames, it just moves bytes. The lesson: a handshake stub that returns the right status code but the wrong headers is worse than no stub, because the tests that only check the status code go green.

The upgrade request kept a smaller version of the first hole until the 0.3.0 review ([#2046](https://github.com/reliaburger/reliaburger/issues/2046)). `build_upgrade_request` writes the backend's request by hand, and it dropped the forwarding headers and the session cookie but copied the rest, so `Proxy-Authorization`, the proxy's own credential, reached the backend, along with `Keep-Alive`, `TE` and anything the client named in `Connection`. It now skips the same set with the same two helpers as the HTTP path, `is_hop_by_hop` and `connection_tokens`, and then writes this leg's own `connection: upgrade` and the client's `Upgrade` value. An upgrade is the one case where `Connection` and `Upgrade` must reach the next hop, so they're set on purpose instead of copied by accident.

### Holding the permit for as long as it matters (post-audit fix)

The connection limit I described earlier had a leak. The counter went up when the handler started and down when it *returned* — fine for a normal request, badly wrong for a WebSocket. A WebSocket handler returns at the `101`, the moment the splice *begins*. So the count dropped to zero while thousands of live WebSockets were still spliced, and the 10,000-connection ceiling protected nothing.

The clean way to tie "resource held" to "work in progress" in Rust is a *permit* whose lifetime you control. We switched the counter to a `tokio::sync::Semaphore`: a handler acquires an owned permit (`try_acquire_owned` — it returns immediately with a 503 when the pool is empty rather than queueing), and the permit is a value that lives on the stack until it's dropped. For a normal request that's when the handler returns. For a WebSocket, we *move the permit into the splice task* — the same task running `copy_bidirectional` — so it's dropped only when the splice actually closes. Same trick for the drain guard, so a draining backend's WebSocket count stays honest for the life of the connection, not just the handshake. This is ownership doing exactly what it's for: the permit is released precisely when the last thing holding it goes away, and you can't forget to release it because there's no explicit release to forget.

The request gauge had the opposite problem ([#2044](https://github.com/reliaburger/reliaburger/issues/2044)). The handler bumped `ingress_requests_in_flight` on the way in and lowered it after `do_proxy(...).await` returned. But hyper drops a handler's future when the client resets an HTTP/2 stream or disconnects, or when a drained connection is closed, and a dropped future runs none of the code after its `.await`. Each of those added one to the gauge for good. The fix is the same ownership trick as the permit: `IngressMetrics::enter` returns an `InFlight` guard whose `Drop` lowers the gauge, and `counted` holds it while the handler runs. Rust runs `Drop` when a value goes out of scope on every path, including a future dropped half-way through, so there's no path left that forgets. `InFlight<'a>` carries a lifetime, `'a`, which says the guard borrows the metrics it counts in, and the compiler won't let it outlive them. The test polls a handler that never finishes, drops it, and checks the gauge is back to zero.

The `101`-then-splice tests are the ones that pin this down. It's not enough to check that a WebSocket connects. You open a WebSocket, hold it, and assert that a *second* connection is refused while the first is live — proving the permit didn't come back at the 101. Then close the first and assert the second now succeeds. A test that only opens one connection would pass against the buggy code.

TLS handshakes got the same "bound the resource" treatment from the other side. Spawning a task per handshake (the fix from a couple of sections ago) stops one slow handshaker blocking the accept loop, but it doesn't stop *ten thousand* slow handshakers spawning ten thousand tasks. So the accept loop now grabs a handshake permit from a second semaphore before it spends any work, and wraps the handshake itself in a `tokio::time::timeout`. A peer that opens a socket and never sends a ClientHello is dropped on the deadline, and its permit returns to the pool. Bounded concurrency plus a deadline: a flood costs a fixed amount of memory and clears itself.

The first test for this fell into the very trap the WebSocket tests avoid. It opened some silent sockets, waited past the deadline, and checked that it could write five bytes to a fresh connection. That write succeeds whatever the server does, because the kernel accepts the bytes into a socket buffer before the proxy has even looked at the connection. Delete the semaphore or the timeout and it stayed green ([#1057](https://github.com/reliaburger/reliaburger/issues/1057)). `stalled_tls_handshakes_are_bounded_and_reclaimed` now proves each half separately. Two silent sockets fill both slots, and a real `rustls` client is refused while they hold them; to rule out the deadline having already fired, the test checks that both silent sockets are still open at that moment. Then it waits for the server to close each silent socket, and finally the same client completes a full handshake and gets a `404` back from the empty routing table. Take the semaphore away and the first request succeeds. Take the timeout away and the silent sockets never close. Either way the test goes red, which is the only kind of test worth having here.

### Connections that never say goodbye (V02 soak fix)

The handshake deadline covered connections that never *start*. Nobody had thought hard about connections that never *end*, until the V02 soak left a quickstart cluster running for a few hours. Bun's memory on one node went 240 MB, 396, 570, 734 within an hour. `ss -tanp` on the node told the story: 320 established TCP connections owned by Bun, 209 of them on the API port, 46 on the registry and 40 on ingress port 80, nearly all from `127.0.0.1:<something>`. The other nodes had about 25.

Who talks to a node from its own loopback address? Lima does. A quickstart node is a Lima VM, and every port the Mac reaches (the API, the registry, ingress) arrives through Lima's port forwarder, which dials the service from inside the guest. The soak harness polls those ports every 30 seconds. We ran a tiny Python server in a Lima VM, `curl`ed it five times from the Mac and looked at the guest: five connections, all still `ESTABLISHED` minutes after every `curl` had exited, the other ends owned by `lima-guestagent`. The forwarder never passes the host's close on to the guest. Worse, when the server writes into one of those orphans, the agent swallows about 10 MB and then stops reading altogether.

So each poll left one socket behind. On its own that's a Lima bug. The reason it became *our* bug is that Hyper, the HTTP library under axum, has no idle deadline unless you give it one. Its HTTP/1 `header_read_timeout` exists (and defaults to 30 seconds), but it only runs if the connection builder has a *timer* to drive it, and `axum::serve` builds one without. HTTP/2 keep-alive pings: same story, off without a timer. The API and registry's TLS listener already retired a connection after an hour (a lifetime cap we added for certificate rotation), which is why the TLS ports levelled off at a couple of hundred sockets instead of growing forever. Plain port 80 had no limit at all.

The fix lives in `sesame::connection`, and all three listeners now share it. `serve_router_plain` replaces `axum::serve` for the plain API, registry and ingress ports; `serve_router_over_tls` and the ingress's own TLS loop hand each handshaken stream to the same `serve_http_connection`. Every connection gets the deadlines in `ConnectionTimeouts::PRODUCTION`:

| Deadline | Value | What it catches |
|----------|-------|-----------------|
| TLS handshake | 10 s | a socket that never sends a ClientHello |
| First byte, then HTTP/1 request head | 75 s | a connection that never sends a request; an idle keep-alive connection; a slowloris head |
| HTTP/2 ping, then ack | 30 s, then 20 s | an HTTP/2 peer that stopped answering |
| Write stall | 300 s | a response or WebSocket nobody reads any more |
| TCP keepalive | 60 s idle, 15 s probes | a peer that vanished off the network |

The nice surprise was in Hyper's source. We expected to build an idle timer ourselves, but Hyper restarts the header-read clock every time an HTTP/1 connection finishes a response and goes back to waiting for the next request head. So the header-read timeout *is* the keep-alive idle timeout, and it never runs while a response is streaming, because Hyper isn't reading a head then. `relish logs -f` on a quiet app can go minutes between lines without tripping it. We picked 75 seconds, nginx's default, because it's shorter than reqwest's 90-second pool idle time: a client that sees our FIN drops the pooled connection instead of reusing it.

Two gaps were left that no Hyper setting covers. Hyper's auto-detecting server first reads the connection preface to decide between HTTP/1 and HTTP/2, and that read has no deadline, so a client that connects and says nothing sits there forever. And a streaming response to one of Lima's orphans fills the socket buffer and then waits on a write that never completes. Both are properties of the byte stream, not of HTTP, so we wrap the stream. `StallGuardedIo<S>` sits between the socket (or TLS session) and Hyper:

```rust
impl<S: AsyncRead + Unpin> AsyncRead for StallGuardedIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        let Some(deadline) = self.first_byte.as_mut() else {
            return poll;
        };
        match poll {
            Poll::Ready(Ok(())) if buf.filled().len() > before => self.first_byte = None,
            Poll::Pending if deadline.as_mut().poll(cx).is_ready() => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no request arrived on the connection",
                )));
            }
            _ => {}
        }
        poll
    }
}
```

If you've written Go, you're used to `conn.SetReadDeadline` and a blocking `Read`. Tokio's I/O traits work the other way round. `AsyncRead` has one method, `poll_read`, which the runtime calls whenever it thinks progress is possible. It either fills the buffer and returns `Poll::Ready`, or returns `Poll::Pending` after registering the task's *waker* (inside `cx`) with whatever will make progress possible later. `Pin<&mut Self>` is a promise that the value won't move in memory while it's being polled; futures such as `tokio::time::Sleep` may hold pointers into themselves, so we keep ours in a `Pin<Box<...>>` and poll it in place with `as_mut()`.

That's the whole trick: when the inner read is pending, we also poll the deadline's `Sleep`, which registers the *same* waker with Tokio's timer. Whichever fires first (a byte arriving or the timer) wakes the task, and on the next poll we either clear the deadline or return `TimedOut`. Hyper sees an I/O error and closes the connection. `let ... else` is Rust's guard clause: bind the pattern or run the `else` block, which must leave the function. Once the first byte arrives, `first_byte` becomes `None` and reads have no deadline at all; the header-read timeout owns idleness from then on.

The write side does the same with a stall timer that starts when a write first returns `Pending` and is dropped the moment any write completes. A slow reader that drains a few bytes a minute keeps its download. Only a peer that accepts nothing for five whole minutes is cut off. Why so long? Because someone piping `relish logs -f` into `less` stops reading while they scroll, and we'd rather keep an orphaned stream a few minutes longer than cut off a human. The wrapper stays on the stream after an HTTP upgrade, so a WebSocket gets the same protection, and nothing else: a quiet WebSocket is fine for as long as it likes.

TCP keepalive (set with `socket2`, because Tokio's `TcpStream` doesn't expose the knobs) is the belt to those braces. It notices a peer that dropped off the network, but not Lima's case, where the forwarder is alive and happily acknowledges the probes on behalf of a client that left hours ago. That's why the HTTP-level deadlines had to exist.

The tests in `tests/suite/server_idle_connections.rs` run the real accept loops with millisecond deadlines. Forty idle keep-alive connections, forty that never send a byte, a half-sent request head, an HTTP/2 client that sends its preface and never acknowledges a ping, TLS sessions that go quiet: every one must be closed by the server within five seconds. The positive tests matter as much. A streaming response goes silent for three times the idle deadline and must still deliver its last line, and a WebSocket through ingress must echo after sitting idle for four deadlines. `forwarder_that_never_closes_upstream_does_not_accumulate_connections` replays the soak in miniature. We ran the suite against a build with the timers switched off: nine tests failed, and only the three positive ones passed.

Then we measured the real binary on Linux. A Python forwarder that behaves like Lima's (it never closes upstream), eight rounds of 300 requests each to the API and the registry, and a look at Bun 80 seconds after each round. The old Bun kept every socket: 4,800 of them after eight rounds, and resident memory climbed in a straight line from 111 MB to 741 MB, about 130 KB per plain-HTTP connection in a debug build (TLS sessions cost more). The new Bun was back to zero sockets after every round.

Its memory was less tidy, and that's worth being honest about. Each round still parks 600 connections at once for 75 seconds, and glibc's allocator spreads those buffers over one arena per thread and doesn't hand fragmented arenas back to the kernel. Resident memory crept up to about 397 MB over eight rounds and flattened out. With `MALLOC_ARENA_MAX=2` the same run levelled off at 284 MB after round two, and the same requests sent directly (every client closes its own socket) left Bun flat at 113 MB, exactly like an idle Bun. So what's left is allocator high-water, not a leak, and the soak's real rate (one poll every 30 seconds) keeps only a handful of idle connections alive at any moment.

### The buffer every connection kept (0.2.0 soak fix)

"A handful" turned out to be optimistic. In the 0.2.0 soak the node that took the cluster's API traffic sat at 600 to 800 MB of resident memory for hours while its two peers sat near 200 MB, and the kernel eventually killed it during an upgrade ([#892](https://github.com/reliaburger/reliaburger/issues/892), and [chapter 14](14-changing-the-tyres.md#a-binary-too-big-to-hold) for the upgrade half). It wasn't the leader. It was simply the node the harness's `relish` and the job controller talked to first, and when it was down and node 2 took the traffic, node 2 climbed to 600 MB and came back down when node 1 returned.

The soak's snapshots record each Bun's resident memory and its open file descriptors every few seconds. Over 2,201 samples across the three nodes the two move together (a correlation of 0.87), at about 2.5 MB of memory per descriptor. The API node held 220 to 320 descriptors, its peers 70 to 145. The job controller runs one `curl` per request, six job polls every two seconds, and each one arrives through Lima's forwarder as a new connection that then sits idle for its 75 seconds. So a couple of hundred idle connections was normal, and something in each one cost megabytes. A TLS session and Hyper's read buffer are tens of kilobytes. What's the rest?

Hyper's source answered it. When Hyper writes an HTTP/1 response, it asks the stream one question first:

```rust
let strategy = if io.is_write_vectored() {
    WriteStrategy::Queue
} else {
    WriteStrategy::Flatten
};
```

`is_write_vectored` is a method on Tokio's `AsyncWrite` trait. A stream that can send several buffers in one system call (`writev`) says `true`, and Hyper then queues the response body's own buffers behind the headers and writes them without copying. A stream that says `false` gets "flatten": Hyper copies every body chunk into its one write buffer, a `Vec<u8>`, however big the chunk is, and writes that. Between requests it empties the `Vec` with `clear()`, which keeps its capacity. So a connection that once sent a 4 MB `wtf` answer or cluster status keeps a 4 MB buffer for as long as it stays open.

TCP sockets and rustls sessions both say `true`. Our wrappers said `false`. `StallGuardedIo` and `LifetimeLimitedIo` implement `poll_write`, `poll_flush` and `poll_shutdown` and nothing else, and the trait gives every method you don't write a default. The default `is_write_vectored` returns `false`, and the default `poll_write_vectored` writes only the first non-empty buffer through `poll_write`. Nothing failed; Hyper just quietly picked the copying path. This is the cost of default methods in Rust traits: they make wrappers short, and they let a wrapper hide what the thing inside it can do. A wrapper around an I/O stream should forward every optional capability, not just the required ones.

The fix forwards both:

```rust
fn poll_write_vectored(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[io::IoSlice<'_>],
) -> Poll<io::Result<usize>> {
    let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
    self.track_write(cx, poll)
}

fn is_write_vectored(&self) -> bool {
    self.inner.is_write_vectored()
}
```

`io::IoSlice` is a borrowed buffer laid out like the C `struct iovec` that `writev(2)` takes, so a slice of them goes to the kernel as it is. The stall guard passes the result through `track_write` like any other write, so a vectored write that makes no progress still trips its five-minute limit, and a test pins that down.

`tests/connection_memory.rs` is the test that would have caught it. Like the Mayo and upgrade memory tests, it's a binary with a counting global allocator. It serves a 4 MiB answer (one shared `Bytes`, so the answer itself is never counted twice) on eight kept-alive connections through `serve_http_connection`, reads each answer, leaves the connections open, and divides the heap they still hold by eight. Before the fix each one held 4,217,881 bytes: the answer plus Hyper's bookkeeping. After it, 31,968. The unit tests beside the wrappers check the other half, that each one reports what the socket under it reports.

The 2.5 MB per connection is the soak's number and the 32 KB is the test's. We thought the rest of the API node's extra memory was short-lived work per request: verifying a bearer token hashes it with Argon2, which needs 19 MiB each time (up to four at once on the blocking pool), and a few handlers copy the council's whole desired state to read one field. We said neither grows over time. The next soak proved us half wrong. With this fix in, the API node still reached 1.1 GB, and it moved in steps of exactly 19 MiB: glibc kept nearly every Argon2 block it was handed, one or more in each of its arenas. Chapter 10's "Don't let the hash keep its memory" has the cause and the fix. In 0.2.0 Argon2's memory came from a mapping of its own and went back to the kernel when the hash was done; in 0.2.1 tokens are checked with SHA-256, which needs no working memory at all. The desired-state copies are still there; they really are short-lived.

### Count the request before you hide the route

The permit fixed WebSockets that started *during* a drain. It said nothing about a slow request that reached its backend a second *before* the drain began. The tracker had never counted it, so the drain reported "complete" while the request was still waiting for its answer, and Bun stopped the container underneath it. A gated test server that acknowledges a request and then waits to be released made this easy to reproduce.

Now the handler takes the routing table's read lock, picks its candidate backends and records a drain guard for all of them before letting go. Withdrawing a route needs the write lock, so Bun can't slip a withdrawal between "this handler copied an endpoint" and "this handler is counted against it". While no backend has answered, the guard holds every failover candidate, because any of them might still get the request.

Once one answers, the others are spectators. We first kept them captured for the whole response, and a review spotted what that does to a rolling deploy: a long server-sent-events stream served by healthy backend A also held failover candidate B. B's drain couldn't finish, and at B's deadline the cancellation meant for B tore down A's perfectly good stream. So the proxy narrows its ownership the moment a response arrives from candidate `idx`:

```rust
let mut drain_guard = drain_guard;
if let Some(guard) = &mut drain_guard {
    guard.keep_only(idx);
}
let terminate: Vec<_> = terminate.into_iter().nth(idx).into_iter().collect();
```

`if let Some(guard) = &mut drain_guard` borrows the guard mutably *inside* the `Option` without taking it out, so `keep_only` can edit it in place. `keep_only` moves the unused instance ids into a throwaway `DrainGuard` and drops it at once; its `Drop` releases them exactly as a finished request would, so there's one release path, not two. The last line keeps only the serving backend's cancellation token: `into_iter()` consumes the vector, `nth(idx)` yields an `Option` holding that one token, and `into_iter().collect()` turns the `Option` back into a zero- or one-element `Vec`.

One more distinction took a couple of rounds to get right. A drain deadline *cancels* work; it doesn't prove the work stopped. The tracker reports completion only after the guards have actually been dropped, and a response body that was cut short by cancellation ends with a `ConnectionAborted` error rather than a clean end-of-stream, so the client can tell it got half a response. Completion of cleanup and successful delivery are different facts, and each gets reported honestly.

### Streaming, not photocopying, the body (post-audit fix)

The "translator not photocopier" section was about headers. The bodies had their own version of the same sin. The proxy buffered the whole request body (up to a hardcoded 10 MiB) and collected the *entire* backend response into memory before sending a byte to the client. For a server-sent-events stream or a gRPC call or a large file download, that's not a proxy, it's a bucket — the first byte reaches the client only after the last byte arrives, and a big response pins its whole size in RAM.

The response side now streams. `reqwest` gives us `resp.bytes_stream()`, an async stream of chunks as they arrive off the backend socket; `axum::body::Body::from_stream` wires that straight into the response hyper sends to the client. Chunks flow through with backpressure — if the client reads slowly, the read from the backend slows to match, and memory stays flat regardless of body size. The request side keeps a *configurable* cap (not a magic 10 MiB) and rejects an over-cap body with `413 Payload Too Large`, so an unauthenticated client can't ask the proxy to buffer something enormous.

The test for this is deliberately a bit odd: the backend sends a 5 MiB response through a proxy configured with a 1 KiB *request* cap, and we assert the client receives all 5 MiB. If the response were bounded by (or buffered to) the request cap, it would be truncated. Getting every byte back proves the response path is genuinely unbounded and streaming.

### A body that stops arriving (0.3.4 audit fix)

The 413 cap bounded how big one body could get. It said nothing about how long the proxy would wait for it. The November 2026 audit ([#2381](https://github.com/reliaburger/reliaburger/issues/2381)) did the sums: a client that declares a 10 MiB body, sends all but the last byte and goes quiet holds that 10 MiB, one request permit and a drain count on three backends, for as long as it keeps the socket open. Four HTTP/2 connections with a hundred streams each pin 4 GiB inside Bun, and Bun's OOM score means the kernel kills your workloads first. Ten thousand requests that send only a head take every permit. Hyper has a deadline for the request head and none for the body, and our first-byte timer switches itself off after the first byte, so nothing ever fired.

Why not put a read deadline in `StallGuardedIo`, next to the write-stall timer? Because that wrapper is shared with the API and the registry, and a `docker push` of a big layer legitimately goes quiet while the client compresses the next chunk. The ingress is the only listener that buffers bodies, so the fix lives in its handler. `read_request_body` replaces the one-line `to_bytes` with a loop over the body's chunks, and wraps each `next()` in `tokio::time::timeout`:

```rust
let chunk = match tokio::time::timeout(idle, stream.next()).await {
    Err(_) => return Err(StatusCode::REQUEST_TIMEOUT),
    Ok(None) => break,
    Ok(Some(Err(_))) => return Err(StatusCode::BAD_REQUEST),
    Ok(Some(Ok(chunk))) => chunk,
};
```

The nesting reads inside out. `timeout` gives `Err` when the clock won and `Ok(whatever the future returned)` otherwise. `stream.next()` gives `None` at the end of the body and `Some(item)` otherwise, and the item is itself a `Result`. One `match` takes all four cases apart, and the compiler refuses to build it if we forget one. The deadline is per gap, not per body, so a large upload over a slow link is fine as long as it keeps moving. Thirty seconds of silence gets `408 Request Timeout`.

A deadline bounds time. It doesn't bound memory: a thousand clients each trickling a byte every 29 seconds still pin a thousand buffers. So the bodies being buffered now share a budget, a second `Semaphore` counted in KiB (256 MiB by default, `[ingress] request_body_budget_bytes`). Before reading a byte, the handler takes as many permits as the `Content-Length` declares, with `try_acquire_many_owned`; a chunked body with no declared length takes them as it grows, and `OwnedSemaphorePermit::merge` folds each new handful into the one permit the body holds. When the budget is gone the request gets 503 at once, rather than queueing. `BufferedBody` owns the permit next to the bytes, so dropping the body hands its share back, on every path, with no release call to forget. Why KiB? `try_acquire_many_owned` takes a `u32`, and counting single bytes would cap the budget at 4 GiB.

The third change is about drains. The proxy used to capture its backends' drain counts before reading the body, so a stalled upload made every rollout of that app wait its full `drain_timeout`. Now a plain request picks its backends only once the body is in hand, under a second read of the routing table. A WebSocket sends no body, so it still captures up front. `a_stalled_upload_holds_no_drain_open` starts an upload, waits until the handler has reserved budget for it (proof it's reading the body), retires the backend and checks the drain completes at once. The old code captured the count before the body, so that drain would have waited out its deadline.

### Waiting for a model to think (0.4.0)

Put a language model behind Wrapper and every limit in the last two sections bites at once. A 70-billion-parameter model with a long prompt can take a minute and a half to produce its first token, and the upstream client gave up after thirty seconds of silence: 502. A prompt with a few images attached is tens of megabytes, and the request cap was 10 MiB: 413. And when the user closes the tab half-way through a long answer, we'd like the GPU to stop generating it ([#1215](https://github.com/reliaburger/reliaburger/issues/1215)).

Start with the timeout. Thirty seconds was a property of the `reqwest::Client`: `.read_timeout(30 s)` restarts its clock on every read, which is exactly the "idle" semantics we want, but there's one client for the whole proxy, and different routes need different numbers. So the clients lost their read timeout and each route gained an `idle_timeout`, parsed into `PathRoute::idle_timeout`. The proxy enforces it in two places. Once the response head has arrived, the pump in `guarded_body_stream` wraps each `inner.next()` in `tokio::time::timeout(idle, ...)`, the same shape as the request body's deadline. Before the head arrives, `send_within_idle` races the send against a sleep:

```rust
loop {
    let progressed = async {
        match activity {
            Some(activity) => activity.notified().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        result = &mut send => return Ok(result),
        _ = progressed => continue,
        _ = tokio::time::sleep(idle) => return Err(UpstreamIdle),
    }
}
```

Why the loop? Because "the backend sent nothing" isn't the same as "nothing happened". While a 50 MiB body is uploading, the backend rightly says nothing until it has it all, and a two-minute upload would trip a one-minute idle timeout. So the upload announces each chunk on a `tokio::sync::Notify`, and every announcement goes round the loop again, which builds a fresh `sleep`. `send` is pinned (`tokio::pin!`) so the loop can poll the same in-flight request each time round, rather than starting a new one. `std::future::pending()` is a future that never finishes: a body held whole has nothing to announce, so that branch simply never fires. And `Notify::notify_one` stores a permit when nobody is waiting, so an announcement that lands between two turns of the loop isn't lost.

What should the default be? The first draft kept thirty seconds, because it's what Wrapper had always done and nobody's app would change behaviour under them. The maintainer chose sixty, and the reason is the company it keeps: nginx's [`proxy_read_timeout`](https://nginx.org/en/docs/http/ngx_http_proxy_module.html#proxy_read_timeout) defaults to 60 s, and so does an AWS Application Load Balancer's [idle timeout](https://docs.aws.amazon.com/elasticloadbalancing/latest/application/application-load-balancers.html#connection-idle-timeout). An app that's moving from behind one of those shouldn't find its slowest report suddenly cut in half. The number is still a trade. A long timeout costs nothing for a healthy backend and a lot for a hung one: each stuck request holds a request permit and a drain count for the whole wait. An ordinary web app that hasn't said anything in a minute is broken, and its client should hear 504 Gateway Timeout. (It used to hear 502, which blamed the backend for an answer it never gave.) A model route is the opposite case, so it sets `idle_timeout = "10m"` and pays that cost knowingly, on that route alone. The ceiling is an hour, because that's how long an ingress TLS connection lives anyway.

Now the body. We buffered request bodies for one good reason: a body in hand can be sent to a second backend when the first one's connection never opens. A streamed body can't, because once it has started to leave it's gone. And the 0.3.4 audit gave us two more reasons to keep a buffer: a slow upload that's still arriving holds no drain count, and the shared budget stops a crowd of uploads pinning memory. So we didn't swap buffering for streaming. We buffer *the first MiB*. `read_request_body` reads until the body ends or passes `REQUEST_BODY_BUFFER_BYTES`. A body that ended keeps every old behaviour: replay, budget, late backend capture. A longer one comes back as `RequestBody::Streaming`, carrying the prefix it has and the rest of the client's stream, and is passed to the backend as it arrives. Most API requests are a few KiB, so most requests never notice. The 50 MiB prompt costs the node one MiB, not fifty.

That made the per-route limit cheap to offer. `max_request_body = "256Mi"` on a model route doesn't mean "Wrapper may hold 256 MiB": it holds one, whatever the limit. The node's `max_request_body_bytes` becomes the default for routes that don't say.

Cheap in memory isn't the same as harmless, though. A tenant who can write `max_request_body = "20Gi"` can make the node accept 20 GiB uploads, which is disk and bandwidth at the backend and a long-held connection at the ingress. So the node's setting is also a ceiling: a route can ask for less than the operator allows, never more. The interesting question was *where* to enforce it. The friendliest place is `relish apply`, which could refuse the route with a clear error before anything runs. But `max_request_body_bytes` lives in each node's own `node.toml`, and the leader that validates an apply knows only its own. Nodes don't gossip their `[ingress]` sections, and a node that joins next week may set a different number. A check at apply would be a check against the wrong node half the time. So the node that serves the route enforces its own ceiling, and says so:

```rust
pub fn body_limit(&self, node_cap: u64) -> u64 {
    self.max_request_body
        .map_or(node_cap, |limit| limit.min(node_cap))
}
```

`Option::map_or` takes a default for `None` and a closure for `Some`, so this one expression reads "the node's cap, or the route's limit if it set one, but never above the cap". The proxy calls it per request, with the node's number from its own config.

Clamping silently would be the worst of both: the operator's tenant sets 256 MiB, uploads fail at 10 MiB, and nothing says why. So the agent records a `deploy` warning event, which `relish events --app llm` shows, naming the route, what it asked for and what this node allows. The agent rebuilds its routing table on every deploy, health change and catalogue update, so recording on every rebuild would bury the event log. `RoutingTable::take_new_body_clamps` keeps the set of clamps it has already reported (keyed on the app, the host and the limit asked for), returns only the new ones, and forgets the ones that went away, so a route that's fixed and broken again is reported again. The set lives in the routing table rather than in the agent because both paths that rebuild it, the agent's own and the cluster catalogue's, already hold its write lock.

An event scrolls away, though, so the limit is also on display. `relish routes` asks one node for its routing table, and each `RouteInfo` now carries `body_limit` (what this node enforces) and `max_request_body` (what the route asked for). The table prints `10.0 MiB (asks 256.0 MiB)` for a clamped route. Both are `Option<u64>`: a node that serves no ingress has no limit to report, and `None` says that, where a `0` would claim every body is refused. Because the answer comes from the node you asked, nodes with different caps give different answers, which is the truth. Showing every node's limit in one place would need nodes to report their caps to the leader, a wire change we didn't need to make for this.

The streamed body checks its own limits as it goes, and that raised a puzzle. The body is inside `reqwest` by then, being polled by the HTTP client, so when it grows past the limit all it can do is return an error, which fails the upstream request, which the proxy used to report as 502. The client should hear 413. So the stream writes down why it failed before it fails, in a `std::sync::OnceLock<StatusCode>` it shares with the handler through an `Arc`. A `OnceLock` is a cell that can be set once and then read without a lock, and its `set` returns an error rather than overwriting, so the first problem wins. When `send` fails, the handler checks the cell first.

Refusing a body turned out to need one more step, and a flaky test found it ([#2961](https://github.com/reliaburger/reliaburger/issues/2961)). The test that a route can't raise its limit past the node's cap failed once in a busy `make ci`, and looping it beside sixteen `yes` processes made its twin fail too, about one run in two hundred, with `BodyWrite ... Connection reset by peer`. The proxy answers 413 from the `Content-Length` header without reading a byte, and returning from the handler drops the request body. Hyper takes a dropped, unfinished body to mean nobody wants the rest, so it stops reading and closes the connection once the response is out. Closing a TCP socket with bytes still unread in its receive buffer doesn't send a polite `FIN`, though: the kernel answers with a reset, and so does every segment the client sends after that. A client still writing its 3 MiB never gets to read the 413 sitting in its buffer. Most of the time the test's client happened to finish first, which is why it was a flake and not a failure. A real upload over a slow link would lose that race every time.

The fix is what nginx calls a lingering close. `read_request_body` hands back the rest of a body it refuses with 413 or 503, and `discard_unread_body` spawns a task that reads and drops it, for at most 30 seconds and 8 MiB, and no longer than the body's idle deadline between chunks. While that task holds the body, Hyper keeps reading the connection, so the client finishes writing and then reads the refusal. The task needs no cancellation token: it ends when the connection does, or at its bounds. It does need a limit of its own, though. A drain outlives its request, so the request permits and the body budget no longer count it, and a client that opened thousands of connections, each declaring a huge body, would leave a drain and an open socket behind on every one. So the drains share a node-wide `Semaphore` of 64 slots, `ProxyState::unread_body_drains`; each task holds an owned permit until it ends, and when none is free the body is dropped and the client reset, as before. 8 MiB covers an honest client that overshot a limit; a body much longer than that is reset too. One case skips it: a client that sent `Expect: 100-continue` is waiting for permission before it sends anything, and reading its body would grant it. The streamed body does the same in a `Drop` impl, so whatever ends the upstream request early, a 413 mid-stream or a backend that answers 401 before reading the upload, the client hears it instead of a reset. `Drop` is Rust's destructor, which runs when the value goes out of scope; it can't be async, which is why it spawns a task rather than reading the body itself, and it checks `tokio::runtime::Handle::try_current()` first, because `tokio::spawn` panics when there's no runtime to spawn on. The tests for it are three raw-socket clients that keep writing after the answer, pausing so that the proxy has answered and, on the old code, closed. On the old code all three failed with `BrokenPipe` every time, which is a better test than a loop that fails once in two hundred.

That fixed the proxy's side of the client connection. The same race had a twin on the backend's side, and the test for the early 401 found it a few days later by failing under load with a 502 ([#2980](https://github.com/reliaburger/reliaburger/issues/2980)). A backend that answers before reading the upload and then closes does to the proxy exactly what the old proxy did to its client: the 401 arrives, and right behind it a reset. Hyper's client polls the socket's read side before its write side on every turn, so usually it reads the 401 first. But tokio only learns that a socket became readable when its I/O driver next asks the kernel, while a write is a system call made on the spot. If the answer and the reset land after hyper's read came back empty and before its write, the write fails with `BrokenPipe` or `ConnectionReset`, hyper fails the whole request with `BodyWrite`, and the 401 is still sitting unread in the kernel's buffer. A raw backend that answers and resets lost about one answer in five this way, with no load at all.

We can't change hyper's order, so the fix sits underneath it. `reqwest` builds its connections itself and hides the socket type, so the proxy now talks to backends through hyper-util's pooled `Client` directly, the client `reqwest` wraps, with a connector of our own in `src/wrapper/upstream.rs`. It dials with hyper-util's `HttpConnector` and wraps each socket in `KeepReading`, which implements tokio's `AsyncRead` and `AsyncWrite` by passing reads straight through and catching one kind of write error. The first write the peer refuses sets a flag, and from then on every write reports that it sent the whole buffer and sends nothing:

```rust
fn absorb<T>(&mut self, result: Poll<io::Result<T>>, written: T) -> Poll<io::Result<T>> {
    match result {
        Poll::Ready(Err(error)) if is_peer_gone(&error) => {
            self.peer_gone = true;
            Poll::Ready(Ok(written))
        }
        other => other,
    }
}
```

`absorb` is generic over `T` because `poll_write` reports a byte count and `poll_flush` reports `()`; one helper serves both, and the compiler fills in `T` at each call. Lying about a write sounds dangerous, but the read side keeps the truth. If the backend answered, hyper reads the answer and the client gets it. If it didn't, the next read returns the reset or the end of the stream, and the request fails as it did before. The two unit tests in `upstream.rs` pin both halves against a real reset socket, and `a_backend_answer_followed_by_a_reset_reaches_a_client_still_writing` runs the race forty times through the proxy. Leaving `reqwest` also dropped two things it did on our behalf that a reverse proxy shouldn't: an `Accept: */*` header on requests that had none, and honouring `HTTP_PROXY` from Bun's environment for traffic to backends.

That test then failed in CI, once in forty tries, in the coverage build on a Linux runner, and we took the fix back out of the release branch until we knew why. It wasn't the fix. Under six busy loops in a Linux VM the test lost a third of its answers, and none of them were the old 502: the client read nothing at all. Logging the proxy's connections showed hyper ending the client's connection with `IncompleteMessage` before the backend's answer arrived. The test's client wrote its body from a separate task on one half of a split socket, and when tokio drops an `OwnedWriteHalf` it shuts down the write side, which sends a FIN. hyper's server, with its `half_close` setting off, takes a FIN in the middle of a request for a client that hung up, and drops the request. That is the behaviour we want: it's how Wrapper notices that a client has gone and cancels the backend request. The old proxy never showed it because its upstream write failed first. With `KeepReading`, Wrapper now swallows the whole 4 MiB at loopback speed, so on a loaded host the client finished writing, and half-closed, before the answer came back. The client now keeps its write side open until it has read the answer, as a real upload does.

That left eight runs in a hundred losing one answer in forty, now as a 502 with `Connection reset by peer`. Counting the backend's accepted connections showed what they had in common: each failing request had no new connection of its own. The raw backend answered 401 on a keep-alive connection and reset it a moment later. Linux's socket buffers hold the whole 4 MiB, so the proxy could finish writing the body, read the 401, and put the connection back in the pool. The next request took it from the pool just before the reset landed. That is HTTP/1.1's keep-alive race, the one every proxy has. A request that has already sent its body can't safely go again, so the client gets a 502. A server that means to close says `Connection: close`, and the proxy then doesn't pool the connection, so the test's backend now says it too. On macOS the buffers are smaller and the 401 arrives while the proxy is still writing, which is why neither problem showed up there in 4,000 tries.

Changing the test's backend fixed the test, not the race. Plenty of real backends answer an unauthenticated upload with a 401 and keep the connection alive without reading the rest, then close it when they notice the unread bytes. We wrote that backend too ([#3053](https://github.com/reliaburger/reliaburger/issues/3053)): it answers a request carrying `x-early` at once, with no `Connection: close`, reads and drops whatever follows, and resets the connection as soon as the next request starts to arrive on it. `a_request_after_an_early_answer_does_not_reuse_that_connection` sends an upload it answers early, then an ordinary five-byte `POST`. Before the fix the `POST` got a 502 on the first try, every time, on macOS too: the proxy had pooled the connection the moment the upload ended, and the `POST` went down it.

The proxy can see this coming. An answer that arrives while the request body is still being sent means the backend didn't wait for the body, and a backend that didn't wait may well close the connection over it. hyper-util's pool has a switch for a connection that shouldn't be used again: `Connected::poison()`. A poisoned connection finishes the request it's on, and the pool never hands it out after that. To reach it from outside the pool, `upstream::watch` calls `capture_connection(&mut request)`, which puts a channel in the request's extensions; the pool fills it in with the connection's `Connected` when it picks one. `Exchange::answered` then poisons that connection when the response head arrives early.

"Early" needs a signal for "hyper has finished with the request body", and Rust's ownership gives us one for free. hyper drops the body the moment it has taken the last chunk, or gives up on it, so `watch` wraps the body in a stream whose closure owns a small guard:

```rust
let done = SetOnDrop(Arc::clone(&body_done));
Body::from_stream(body.into_data_stream().map(move |chunk| {
    let _ = &done;
    chunk
}))
```

`SetOnDrop` does nothing but set its flag in its `Drop` implementation, Rust's destructor hook. A `move` closure takes ownership of what it uses, so `done` lives exactly as long as the stream does, and the line `let _ = &done;` is there only to make the closure use it, and so own it. When hyper drops the stream, the closure goes, the guard goes with it, and the flag goes up. We can't wait for the stream to say it has ended instead: hyper never asks for the end of a body whose `Content-Length` it has already written, it just drops the body. A body with nothing in it never gets wrapped, and counts as done from the start.

The same `Exchange::answered` covers the narrower case the #2980 fix left open. When `KeepReading` swallows a refused write it knows the backend has gone, but until hyper's next read sees the reset the pool still thinks the connection is fine. `KeepReading`'s flag is now an `Arc<AtomicBool>`, shared with the connection's `Connected` through `Connected::extra`, which hyper-util copies into the extensions of every response from that connection. `answered` reads it there and poisons the connection too.

What does it cost? A connection that answered early is closed instead of reused, so the next request to that backend pays for a new TCP handshake. That happens only for answers that beat their own request body, which are rare and usually errors. `requests_answered_after_their_body_reuse_one_backend_connection` checks that ordinary requests keep sharing one connection: a small `POST`, a `GET`, a 2 MiB streamed upload and another `POST`, all down a single accepted socket. One case is still open, and it is the general keep-alive race. If the proxy has already handed hyper the whole body when the answer arrives, it can't tell whether the backend read it, and a backend that answers then closes without saying so can still cost the next `POST` a 502. Linux's large socket buffers make that more likely than macOS's. We measured it: with its `Connection: close` taken out, the #2980 test lost one answer in forty in 17 of 100 runs on a loaded Linux VM before this fix, and in 19 of 100 after it. So that test's backend keeps saying `Connection: close`, and the new test pins the case the proxy can see. Under the same load, `a_request_after_an_early_answer_does_not_reuse_that_connection` went from 100 failures in 100 runs to none.

The failover logic needed one more piece. `UpstreamBody::Streaming` keeps the body in an `Arc<tokio::sync::Mutex<Option<StreamingBody>>>`, and each attempt's request body is a stream whose first poll does `slot.lock().await.take()`. `Option::take` moves the value out and leaves `None` behind, so exactly one attempt ever gets the body, and the compiler wouldn't let two of them own it anyway. If the first backend's connection fails before the HTTP client polled the body, the slot is still full and the next candidate gets it. If not, the request answers 502 instead of sending half a body to someone else.

The last item was cancellation, and it turned out we already had it. When a client hangs up, Hyper drops what it was doing for that connection. Before the response head, that's the handler's future; dropping a Rust future cancels everything it owns, including `reqwest`'s in-flight request, and Hyper closes that upstream connection rather than pooling a socket with an unfinished exchange on it. After the head, it's the response body, and the pump sees its channel close (`tx.closed()`), stops, and drops the upstream body. Rust's ownership is doing the work here: there's no "cancel" call to forget, because owning a request *is* keeping it alive. But "it should work" isn't a test, so `tests/suite/ingress_streaming.rs` has a raw backend that reports whether its connection closed after the client hung up, in both phases.

The other tests in that file are built the same way, to fail on the old code rather than merely pass on the new. The first-byte test is the issue's 90 s against 30 s scaled down to 1.5 s against 3 s and 1 s, because the ratio is the point and nobody wants a 90-second test. The SSE test hands the backend one event at a time and doesn't send the next until the client has the last, so a buffering proxy deadlocks instead of passing slowly. And the 50 MiB upload pauses after 4 MiB until the backend reports it has seen 3, which a proxy that held the whole body could never satisfy. It runs with a 4 MiB node budget, too, so holding the body whole would have answered 503. Under the ceiling rule it also needs the node to allow 64 MiB, which it now says. The ceiling has its own test: a route asking for `64Mi` on a node that allows 2 MiB must refuse a 3 MiB body, and before the fix it passed the body straight through.

### Counting connections, not just requests (0.3.4 audit fix)

Remember the 10,000-permit semaphore from "Holding the permit for as long as it matters"? The config called it `max_connections`, and it counted requests. The same audit ([#2383](https://github.com/reliaburger/reliaburger/issues/2383)) pointed out that nothing counted connections. A client that opens a socket, sends one byte (which switches off the first-byte timer) and reopens it every 75 seconds costs a task and Hyper's buffers per socket, and the plain listener would spawn those until Bun ran out of file descriptors. At that point the accept loop met its second problem:

```rust
let Ok((tcp, remote)) = accepted else { continue };
```

`EMFILE` doesn't consume the pending connection. It's still queued, the listener is still readable, and `accept` fails the same way on the very next call: three accept loops (plain HTTP, HTTPS, DNS over TCP) spinning three cores until something else frees a descriptor. And the 512 TLS handshake slots were first come, first served, so one host opening 52 silent sockets a second kept all 512 full and every real HTTPS client was dropped.

Three small fixes, one per gap. `serve_router_plain_capped` takes a `Semaphore` of open connections and grabs an owned permit with `try_acquire_owned` before it spawns anything. The permit moves into the connection's task, so it comes back when the connection closes, by the same RAII trick as the request permit. When none is free, the loop just `continue`s, and dropping `tcp` closes the socket. The ingress's two listeners share one semaphore (`max_open_connections`, 32,768); the API and registry keep using `serve_router_plain`, which has no cap, because limiting the API quietly is the last thing you want while debugging a flood. (A 1 GiB node, which a flood would run out of memory, is the exception: chapter 9's lite profile caps its API at 256.)

The back-off is a pure function, because `EMFILE` is miserable to provoke in a portable test:

```rust
pub fn accept_backoff(error: &io::Error) -> Option<Duration> {
    const PAUSE: Duration = Duration::from_millis(100);
    let exhausted = [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM];
    error
        .raw_os_error()
        .filter(|code| exhausted.contains(code))
        .map(|_| PAUSE)
}
```

`raw_os_error()` is the errno behind an `io::Error`, if there is one. `Option::filter` keeps the value only when the closure says yes, and `map` turns a surviving errno into the pause. The `libc` constants matter here: `ENOBUFS` is 105 on Linux and 55 on macOS, so a hard-coded number would be wrong on one of them. Every accept loop calls `pause_after_accept_error`, the DNS-over-TCP one in `src/onion/dns.rs` included, which sleeps for that long unless shutdown fires first. A connection the peer aborted (`ECONNABORTED`) is that one socket's problem, so the loop carries on at once.

The per-source share is the only place in the ingress that uses `std::sync::Mutex` rather than tokio's. `HandshakeSources` keeps a `HashMap<IpAddr, usize>` of handshakes in progress, and `try_take` hands out a `SourceSlot` whose `Drop` counts it back down. `Drop` can't `.await`, so a tokio mutex would mean spawning a task per handshake just to subtract one. A std mutex held for one map update, never across an `.await`, is the right tool, and the project's rule says to leave a comment saying so, which it does. A source past its share of 16 has its connection dropped on the spot, so the slots it can't take stay free for everyone else. The test, `one_source_cannot_hold_every_handshake_slot`, opens four silent sockets with a share of two and checks the last two close at once rather than after the 30-second handshake deadline. Then it runs a real handshake from `127.0.0.2`. Linux has the whole of `127.0.0.0/8` on loopback; macOS has only `127.0.0.1`, so there the test says so and skips that half.

### Don't let the client lie about who it is (post-audit fix)

A backend behind a proxy often wants to know the real client's IP and whether the original request was HTTPS. The convention is the `X-Forwarded-For` and `X-Forwarded-Proto` headers, and the proxy is supposed to *set* them. Our header-copy loop forwarded them instead — including any the client sent. So a client could send `X-Forwarded-For: 10.0.0.1` and the backend would believe it came from `10.0.0.1`, defeating every IP allowlist or audit log that trusted the header.

The rule for a forwarding header is: the proxy owns it. We strip whatever the client sent (`X-Forwarded-For`, `X-Forwarded-Proto`, and the RFC 7239 `Forwarded`) and replace them with the proxy's own view — the real peer IP from `ConnectInfo`, and `https` or `http` depending on which listener the request arrived on. The backend gets the truth, and nothing the client puts in those headers survives. The test sends a request with a forged `X-Forwarded-For` and asserts the backend sees the real loopback address, not the forgery.

The list of headers the proxy owned had two gaps, and the November 2026 audit found both ([#2404](https://github.com/reliaburger/reliaburger/issues/2404)). First, we never forwarded the client's `Host`. The copy loop skipped it ("the backend derives its own"), and reqwest derived one from the upstream URL, so an app behind `shop.example.com` received `Host: 10.0.3.7:31842`. Every app that builds absolute links, sets a cookie domain or serves several virtual hosts got it wrong. The usual framework answer is to trust `X-Forwarded-Host` instead, and that was the second gap: we neither set nor stripped it. Django with `USE_X_FORWARDED_HOST = True` would happily build a password-reset link from a client's `X-Forwarded-Host: evil.example`.

nginx's `proxy_set_header Host $host`, HAProxy, Envoy and Traefik all send the client's `Host` by default, and so do we now. `do_proxy` gathers what it saw into a `ClientView` (the peer address, the scheme, the host exactly as sent and the listener's port) and both the HTTP path and `build_upgrade_request` build their headers from it. An explicit `Host` on the reqwest builder wins over the one it would derive from the URL. `X-Forwarded-Host` and `X-Forwarded-Port` joined the stripped set and the set we write. `backend_receives_the_clients_host_and_never_its_forwarded_host` sends both forgeries and checks the backend's echo has neither, and `build_upgrade_request_keeps_the_clients_host` does the same for a WebSocket, which used to write the backend's address as `Host` on purpose, with a test pinning it.

## Test count

Phase 3's new tests cover IP calculation (boundary cases, wrapping, max containers per node), service map operations (register, resolve, backend health, unregister), routing table lookups (longest prefix match, round-robin, case insensitivity), firewall rule generation (policy, ordering, SSH exclusion), the DNS responder (`.internal` resolution, upstream passthrough), and eBPF integration (BPF map ops, connect rewrite, backend failover).

Most of these run under a plain `cargo test` on any machine. The privileged ones split by gate: `RELIABURGER_NETNS_TESTS=1` (network namespaces, needs root on Linux), `RELIABURGER_RUNC_TESTS=1` (runc containers), and `RELIABURGER_EBPF_TESTS=1` together with `--features ebpf` (the connect-rewrite tests, needs Linux and cgroup v2). On a Mac, `relish dev test` sets all three env vars and the feature flag inside the Lima VM, so one command runs the lot — no need to remember the matrix.

## Release packaging: the eBPF object travels with Bun

A local build can load `onion_connect.bpf.o` from Cargo's output directory.
Copy that executable to another machine and the directory disappears. The old
configuration default therefore worked for development but failed for a release
that shipped only Bun.

An eBPF-enabled Linux build now embeds the object in the executable with Aya's
`include_bytes_aligned!` macro. Like Rust's `include_bytes!`, this reads a file at
compile time and produces a reference to its bytes. Aya's variant also gives the
bytes the alignment its ELF parser requires. `concat!` constructs the file name
from Cargo's `OUT_DIR` environment variable during compilation. No path lookup
happens when the installed binary starts.

Both embedded and explicitly configured objects go through the same map and
program validation and cgroup attachment code. An operator can still set
`ebpf.program_dir` for a custom object. If that override fails, we report the
failure; silently substituting another object would hide a configuration error.
The existing capability checks continue to refuse workloads requiring enforcement
when attachment fails.

The build script checks Cargo's target OS, rather than the OS running the build
script. Those differ when cross-compiling. An embedded-object integration test
loads and attaches the object on a real Linux kernel without supplying an object
directory. This belongs in the privileged eBPF suite; a macOS unit test can't
prove that a Linux kernel accepts a program.

The rest of the eBPF suite took longer to catch up. Its helper walked the
target directory and loaded the first `onion_connect.bpf.o` it found. That's
fine when one checkout owns the directory. Several worktrees sharing one
`CARGO_TARGET_DIR` each leave an object in there, though, and the walk had no
way of telling which was ours. A test could pass against another branch's
program. Now every test loads the embedded copy through `load_embedded`, the
way Bun does. The one test that covers the `program_dir` override copies this
build's object into a temporary directory first.

How do we know the object belongs to this build? `OnionEbpf::embedded_object()`
returns the embedded bytes, and a test that needs no kernel compares them with
the file in the test's own `OUT_DIR`. Cargo hands the library and its
integration tests the same build-script directory, so `env!("OUT_DIR")` can't
point at another tree. The test then reads `ebpf/onion_connect.bpf.c` and checks
that every map it declares appears as a symbol in the object. Add a map without
rebuilding the object and this test fails.

## A route belongs to the cluster

Our first three-VM quickstart started a healthy container and still returned
HTTP 502. We had combined its container IP with its published host port. Those
are two different ways into the same process: `10.0.2.5:8080` reaches it directly
from its node, while `192.168.104.3:40032` goes through that node's port mapping.
Combining the first address with the second port reaches nothing.

The agent now builds local backends from the container IP and the application's
declared port. A runtime sharing the host network keeps the published port.
Remote endpoints retain their node IP and published port. When we merge the
cluster catalogue, we exclude this node's own published endpoints; its local
service map already has the direct addresses. This also avoids routing a local
request through the node's external NAT rules.

There was another gap. Only nodes running a replica received its ingress
configuration. A request landing on an otherwise idle node had no route, even
though that node knew where the container lived. The placements response now
carries all desired ingress configurations alongside the endpoint catalogue.
Each node rebuilds its routes when either changes, including when a route is
removed. We keep these cluster configurations separate from locally deployed
ones, so a placements poll doesn't erase a standalone deployment's routes.

The regression tests use a mock runtime that returns a container IP, check the
port in the resulting backend, and install a remote route on an agent with no
local instances. Removing that route without changing any endpoints must remove
it from the routing table too. A healthy container is only half the story; the
request still has to reach it.

## An address is only free when everyone has let go

Here's an experiment that should worry you, run against our first version. A container exits normally. Runc tears down its namespace, and the lease journal marks its IP free. Meanwhile an old entry in the kernel's backend map still points a service VIP at that IP (we froze the map in the test, but a failed update or a slow remote node does the same thing). Now start an unrelated container. It gets the recycled address, and the old VIP answers HTTP 200 *with the new container's identity*. Nothing crashed. Traffic just went to the wrong workload.

Stopping a process and releasing its address are two separate facts, and everything in this section follows from keeping them apart. An address stays reserved while anything might still route to it: this node's kernel map, a request Wrapper captured, or another node's copy of the catalogue. Only when every one of those has positively let go does the address go back into the pool. When we can't tell, we keep it. Running out of addresses is an outage you can see; routing to the wrong container is one you can't.

### Writing it down before doing it

A node's half of this lives in a small discovery journal on disk. It records every service allocation Bun has published or tried to publish (exact VIP, port and backends), and every container address a runtime is holding on discovery's behalf. The rule is the same one the lease journal follows: write the journal *before* touching the kernel map, DNS or Wrapper. Then, after a crash, the saved state is always at least as large as what might actually be exposed, and recovery can clean up from it.

Each held address goes through two phases:

```rust
pub enum ReferencePhase {
    /// At least one publication obligation still retains this address.
    Held,
    /// Withdrawal was confirmed; runtime release may be performed or replayed.
    ReleaseAuthorised,
}
```

(In the code's vocabulary, an *obligation* is simply cleanup somebody still owes.) To release an address, Bun checks that the backend really is gone from the live service map, writes `ReleaseAuthorised` to disk, *then* asks the runtime to release it, and only after the runtime acknowledges does it forget the entry. Crash anywhere in that sequence and the next Bun finds either a `Held` entry (it hasn't released yet, and must prove withdrawal again) or a `ReleaseAuthorised` one (it can replay the release, even if the leader is unreachable). There's no state where the address is free but nobody remembers why.

Saving is synchronous file I/O, which must not run on the async executor, and it must not be abandoned halfway if the caller gives up waiting. The journal handles both by giving itself away:

```rust
pub async fn persist(mut self, next: DiscoveryInventory) -> io::Result<Self> {
    tokio::task::spawn_blocking(move || {
        self.save(next)?;
        Ok(self)
    })
    .await
    .map_err(io::Error::other)?
}
```

Look at the first parameter. Most methods take `&self` or `&mut self`, a borrow. This one takes `self`, so calling it *moves* the journal into the function and the caller no longer has it. The `move` closure then takes the journal (including its open lock file) into the blocking thread, and only a successful save hands it back as `Ok(self)`. If the awaiting future is cancelled, the blocking write keeps running and keeps the lock until it finishes. If the save fails, the caller doesn't get the journal back at all. Rust turns "you may not keep writing after an uncertain save" from a comment into a compile error.

The agent has to hold *something* while the journal is away. It keeps an enum:

```rust
let (DiscoveryOwnership::Ready(journal) | DiscoveryOwnership::Recovered(journal)) =
    std::mem::replace(&mut self.discovery_ownership, DiscoveryOwnership::Uncertain)
else {
    return Err(failure("discovery ownership changed during update".into()));
};
match journal.persist(next).await {
    Ok(journal) => { /* put Ready or Recovered back */ }
    Err(error) => { /* stay Uncertain; reopen from disk later */ }
}
```

`std::mem::replace` swaps a new value into a place and hands you the old one, which is how you move a value out of a struct field you only have `&mut` access to. The `let PATTERN = value else { ... };` form is a *let-else*: if the pattern matches, its bindings (here `journal`) stay in scope after the statement; if not, the `else` block runs and must leave the function. The `|` inside the pattern accepts either variant, as long as both bind the same names. So while a write is in flight the agent is `Uncertain`, and anything that tries to publish or release meanwhile gets refused.

Our first version had a nasty flaw here. It failed closed, but nothing ever reopened the door: one failed write (a full disk for a second, say) left the agent `Uncertain` until someone restarted Bun, publishing nothing while its health check said all was well. Now the agent remembers which directory it owned and, on every tick, reopens the journal from disk and adopts whichever checkpoint is durable. Because the journal is always written before the change it describes, either the old checkpoint or the new one is a safe description. While it's stuck, a critical readiness subsystem called `discovery:journal` reports the failure, so the scheduler stops sending work to a node that can't publish it.

### Recovering after Bun dies, or the machine does

On startup Bun reopens the journal, compares it against the runtime's own inventory of original launches, and reserves every old VIP *without* republishing the old backends. Saved health is history, not evidence. A workload that survived gets its backend back only after positive adoption, and it starts unhealthy until its health check passes again.

The kernel side has its own twist. If Bun dies but the machine doesn't, the pinned eBPF maps and cgroup links are still live and must be adopted. If the whole machine loses power, they're gone. An empty pin directory means completely different things in those two cases, so the kernel ownership record stores the Linux boot ID. Same boot: every pin must be present. Different boot: every pin must be absent, and we rebuild. Anything in between refuses to start. So does a missing lock or manifest file; quietly recreating one would give two processes an "exclusive" claim each.

### Whose pins are these?

Keeping the pins across a stop is deliberate. Runc workloads outlive Bun, and their egress allowlists, namespace isolation and VIP rewrites live in those maps. If a `systemctl stop` before an upgrade detached the hooks, every surviving workload would lose its isolation until the next Bun came up. So a stop leaves them, and the next Bun swaps its fresh programs into the same links with no gap.

That left a hole, and the shared test VM fell into it in December (#3033). The pin directory's name is `reliaburger-` plus a SHA-256 of the data directory, which keeps it short and safe to put in a path, but a hash only goes one way. Delete a stopped node's data directory and you've deleted the manifest too. Nothing can claim those pins again, nothing can say whose they were, and the connect hooks stay on the root cgroup, acting on every connection on the machine, until a reboot. Their maps are frozen, so a VIP that has since moved gets `EPERM`. Tests on the VM started failing for reasons that had nothing to do with them.

The obvious fix is to retire the pins on every clean stop. It breaks both reasons for pinning, so we didn't. We added three smaller things instead.

**A deliberate teardown.** `bun retire` claims the node's `kernel-policy` directory and retires through `retire_owned_state`, the same unpin-and-check code the kernel tests already covered. It refuses while a Bun runs, because the claim's `flock` is exclusive. `relish setup --ssh --remove` runs it before deleting the data, and keeps its `rm -rf /sys/fs/bpf/reliaburger-*` as the backstop. The Linux servers guide gained the same step for a node you set up by hand.

**A record you can read.** bpffs holds only pins and directories, so the record goes beside it, in `/run/reliaburger/kernel-owners/<pin directory name>`. `/run` is a tmpfs, cleared by a reboot just as the pins are, so the two always have the same lifetime. The record names the owner's state directory, and the owner holds an exclusive lock on it for as long as it runs. That gives five answers:

- **live**: someone holds the lock. That's a running Bun, even one whose data directory was deleted under it;
- **stopped**: nobody holds it, and the data directory's `owner.json` still names these pins. They're kept on purpose;
- **orphaned**: nobody holds it, and the data directory is provably gone or now names other pins. No Bun will ever adopt them;
- **unverifiable**: the data directory can't be seen, but that doesn't prove it was deleted. Kept;
- **unrecorded**: no trustworthy record. Pins from before the change look like this, and so would a live Bun's, so they're only reported.

"Provably gone" took a review to get right. Our first version treated "I can't see the data directory" as "it was deleted". Now picture a server whose `/var/lib/reliaburger` is its own disk. The operator stops Bun, unmounts the disk for maintenance, and runs the cleanup. The directory isn't there, so the pins look orphaned, and the cleanup pulls the hooks out from under workloads that are still running. Worse, the next Bun can't start, because its manifest says `Active` and its pins have vanished. So the record also stores the filesystem device (`st_dev`) of three things at claim time: the data directory's parent, the data directory and the state directory. A missing directory counts as deleted only when the deepest part of the path that still exists is on the device it was on, and nothing below it was a mount point. An unmounted volume fails that test: it leaves either nothing, or an empty mount point on the parent's filesystem. So does a cleanup running in a mount namespace that can't see the volume. Either way it's reported as unverifiable and kept.

The second review found the hole in that: a bind mount. Bind `/srv/rb` onto `/var/lib/reliaburger` when both are on `/`, and the data directory has its source's device number. Unmount it and you're left with an empty directory on the very device the record expects, which looks exactly like a deletion (#3055). Devices can't tell those apart; mounts can. Linux 5.8 added a mount ID to `statx`, the newer version of `stat`. So the record now stores the three paths' mount IDs beside their devices, and the same rule runs over both: nothing missing may have been its own mount, and what's left must be on the mount it was on. On 6.8 and later we ask for the 64-bit unique mount ID, which the kernel never reuses. If IDs were recorded but can't be read now, that proves nothing either.

`statx` is our first raw system call in this chapter, so a word on `unsafe`. The `libc` crate gives us the C function and the C struct, and Rust can't check what the kernel does with a pointer. So the call sits in an `unsafe` block, with a `// SAFETY:` comment that says why it's fine: the path is a NUL-terminated `CString` that outlives the call, and the buffer is a `MaybeUninit<statx>` the size of the struct. `MaybeUninit` is Rust's way of saying "memory that isn't a valid value yet". We only call `assume_init` after the kernel has returned success. In C you'd just declare `struct statx buf;` and trust yourself. Rust makes you write down the trust.

That's the right side to err on, but it leaves a way to get stuck: a data directory that was its own filesystem and really was wiped stays "unverifiable" for good. So the cleanup prints the `sudo rm -r` for those pins too, worded for that case: if the data directory is really gone, not just unmounted. A wrong "kept" costs a reboot's worth of stale hooks; a wrong "removed" costs the isolation of everything still running. The rule is in `provably_deleted`, a pure function with a test for each case.

The record directory and every record get the same suspicion as `owner.lock`. The directory must be a real directory, owned by root, mode `0700`, and each record a regular file, mode `0600`, with one link. Records and manifests are opened with `O_NOFOLLOW | O_NONBLOCK`, so a symlink is refused and a FIFO can't hang the cleanup. Anything that fails these checks is "unrecorded", never "orphaned". A record that couldn't be classified at all, say because a path component turned into a file, is reported on its own line as "unknown, kept", and the rest of the survey goes on.

The lock is what makes the classification safe. A cleanup holds it only for a moment, while it classifies, or while it unpins about fourteen files. So a Bun that starts during a cleanup waits up to five seconds for the record (`FileLock::lock_within`) instead of failing its start. Our first idea was to check the data directory's own `owner.lock`, but that misses a running Bun whose data was deleted under it: there's no lock file left to test. A lock on the record in `/run` follows the process, not the data directory. `claim` writes the record before anything is pinned, and a record that can't be written fails the claim, so there are never fresh pins nobody can attribute. Retirement removes the record after the last pin goes.

There's a small Rust detail in that last step. The record lives in a field of `Ownership`, and `detach` only borrows the struct (`&mut self`), so it can't move the field out the way a function that took `self` could. The field is an `Option<OwnerRecord>`, and `self.record.take()` hands back what was there and leaves `None` in its place. `OwnerRecord::remove(self)` then consumes the record, so nothing can use it after the file is gone. In Go you'd set the field to `nil` and hope nobody kept a copy. Here the compiler checks it.

Retirement saves the `Retired` phase before it removes the record. If removing the record fails, the pins are already gone, and the error says exactly that. Retiring again claims the record and removes it: a retired owner still takes its record on a claim, and a `load` that refuses a retired owner removes the record on the way out. `bun retire` without `--config` reads the cgroup from the manifest, so `--data DIR` works on a node whose `[ebpf] cgroup_path` isn't the default. It checks `owner.lock` first, so "a running Bun holds it" is said only when one does.

**A cleanup for after the fact.** `bun cleanup --orphans` lists every `reliaburger-*` directory with its answer and removes only the orphaned ones, after asking. It classifies each one again just before removing it, with the record's lock held, so a Bun that started in between is left alone. The removal unpins each file: removing a link's last pin detaches the hook, and a map goes when no program holds it.

```rust
pub fn remove_orphan(records: &Path, pin_directory: &Path) -> io::Result<PinOwner> {
    let (owner, held) = inspect(records, pin_directory)?;
    let (PinOwner::Orphaned { .. }, Some((lock, path))) = (&owner, held) else {
        return Ok(owner);
    };
    remove_pins(pin_directory)?;
    lock.remove(&path)?;
    Ok(owner)
}
```

`let ... else` matches a tuple here: only an orphan whose lock we still hold gets past it, and everything else returns what was found, untouched.

All the classification is ordinary file work, so `src/onion/kernel_owners/tests.rs` tests every case on any Unix, with temporary directories standing in for bpffs and `/run`. `tests/ebpf.rs` then does it with real pins on a real kernel. `deleting_a_stopped_owners_data_leaves_no_hook_attached` started life as the failing test that showed the hole; now it loads an owned policy, stops, deletes the data and checks that orphan cleanup leaves no link pin. `orphan_cleanup_keeps_a_live_or_stopped_owners_hooks` checks that it touches neither a running Bun, even one whose data directory has vanished, nor a stopped one, and that the next load still adopts what was kept. `bun_retire_and_cleanup_remove_a_stopped_nodes_hooks` runs the two commands as an operator would. The cleanup in it is host-wide by nature, and the gated suite runs tests in parallel, so a sweep there could remove another test's orphan between that test's own steps. The test passes the hidden `--pin-directory` flag to clean up only its own pins.

### Other nodes hold copies too

Everything so far is local. But the endpoint catalogue went to every node, and a node on the far side of a partition may still route to an address long after this one withdrew it. The leader replacing its catalogue doesn't erase anybody else's copy.

So the council keeps a ledger of withdrawals. Every node that polls for placements over mTLS is recorded in Raft as a *consumer* before it receives its first catalogue. When a publication removes endpoints, the leader records which backends left and which consumers might still have them:

```rust
pub struct EndpointWithdrawal {
    /// Qualified service identities with their original destinations.
    pub services: BTreeMap<String, ServiceWithdrawal>,
    /// Durable node identities; absence from gossip does not discharge them.
    pub consumers: BTreeSet<String>,
}

pub struct EndpointWithdrawals {
    /// Generation of the active catalogue, starting at zero before publication.
    pub generation: u64,
    /// Original publication generations, retained until every consumer confirms.
    pub pending: BTreeMap<u64, EndpointWithdrawal>,
}
```

A `BTreeSet` is a sorted set: each node name appears once, in a deterministic order, which keeps Raft snapshots reproducible. Each consumer finds its outstanding withdrawals in the next placements response, removes those routes locally (journal first, as above) and then posts a *receipt* to `/v1/discovery/withdrawn`: an authenticated "I've removed everything from generation 12". The server takes the node's identity from its TLS certificate, never from the request body, so one node can't answer for another. The consumer keeps the receipt queued until it gets exactly a 204; a timeout or a lost reply just means sending it again, which is harmless. When a generation's consumer set is empty, its entry disappears.

The V02 soak found a way to make a receipt impossible to send. Cut the power to the *leader* and the new one builds its first catalogue before every node has reported, so node 1's backends briefly vanish: a withdrawal is recorded, and a moment later node 1's report arrives and the same backends, same executions, are published again. Nodes 1 and 2 were polling throughout and confirmed. The node that had been cut came back to a catalogue that already listed those backends again, and a receipt is proven only when no view still exposes anything the withdrawal removed. It never would be. Worse, its own startup cleanup was queued behind that very withdrawal, so it refused every deploy, for good.

The generation numbers say which reading is right. A withdrawal's generation is the last catalogue that exposed the removed backends, so a catalogue *newer* than that which lists one of them again means the leader deliberately published it again. It's live, not a leftover exposure. A view now only counts a backend match against a withdrawal when the view isn't newer than it. A producer that really retires an execution fences it first, so it can't come back, and any later removal gets a withdrawal of its own.

Withdrawn VIPs stay reserved while their entry is pending:

```rust
pub fn reserved_vips(&self) -> impl Iterator<Item = super::vip::VirtualIP> + '_ {
    self.pending
        .values()
        .flat_map(|withdrawal| withdrawal.services.values())
        .filter_map(|removed| removed.retire_vip.then_some(removed.service.vip))
}
```

The return type says "some iterator yielding `VirtualIP`s" without naming the concrete type (`impl Trait` in return position), and `+ '_` says that iterator borrows from `self`, so the compiler won't let you keep it after the ledger is gone. `bool::then_some(x)` turns `true` into `Some(x)` and `false` into `None`, which is exactly what `filter_map` wants. Publication generations only ever go up, and the planner advances them with `checked_add(1)`, which returns `None` on overflow instead of wrapping, so an old receipt can never match a new generation.

The producer's side mirrors this. Before a node frees the host port or container address of a stopped instance, it asks the leader to *retire* that exact execution at `/v1/discovery/retire`. The leader records a permanent retirement (the code calls it a *fence*: any late report from that execution is ignored from then on, rather than put back in the catalogue) and answers "confirmed" only once every consumer has sent its receipt. Executions are identified by a runtime generation, an opaque SHA-256 fingerprint of the original launch record. A restart gets a new fingerprint even if it reuses the same name and port, so a delayed receipt for the old execution can't free the new one. The request runs as its own task with a one-second wait, so an unreachable leader makes retirement slow, not the whole agent.

To make a growing backlog visible before the ledger fills, the leader degrades a `discovery:withdrawal-backlog` readiness subsystem at 75% occupancy and exports `discovery_withdrawal_ledger_occupancy_ratio` for alerting.

### Deleted, then applied straight back

An outside evaluation of 0.2.0 ran a simple loop on three nodes: `relish delete` two apps, `relish apply` them again at once. Three cycles converged. The fourth stuck, with every retry refused: "original service withdrawal is unproven". It stayed stuck until someone restarted Bun. Wait for the delete to settle first, and it never happened.

That refusal is the check from [Writing it down before doing it](#writing-it-down-before-doing-it), and it's guarding something real. A retiring instance's address can go back in the pool only once we've shown that the *exact allocation that published it*, that VIP on that port, no longer routes to it. Any other evidence is worthless. An entry under a different VIP tells you nothing about the old one, which may still be sending traffic to an address that's about to be handed to a stranger. Relax the check to get past the wedge, and a client can end up talking to the wrong workload, with no error at all.

So the check was right, and we had to work out how the truth had changed underneath it. Here's the sequence on one node:

1. `relish delete` withdraws the service. Its VIP, say `127.128.3.7`, stays reserved in the ledger until every consumer sends its receipt.
2. The node stops its replica, but the replica's address has to wait for those receipts, so the retirement answers "not yet". The node's own record of the service stays, along with the journal's.
3. `relish apply` arrives before the receipts do. The old VIP is still reserved, so the council gives the *same service* a new one.
4. The node gets a deploy for an app it still holds stopped replicas of, so it treats it as a rollout. It starts a replacement, then registers the service again under the new VIP.

Step 4 breaks a rule the journal enforces. It holds one allocation per service, and it refuses to swap the VIP until the old allocation has retired, because that's the only way a crash leaves a complete list of what might be exposed. On 0.2.0 the node had already changed its in-memory map by the time the journal said no, so every retirement after that compared the journal's VIP with a map that had moved on. Hence "unproven", forever. A restart threw the map away and rebuilt it from the journal, which is why that fixed it. 0.2.4 stopped changing the map before the journal agreed, for reasons of its own (#1336), so main didn't print that message any more. It wedged all the same, this time with "original service allocation has not retired" on every attempt. The bug had changed its clothes, not its behaviour.

We could have taught the journal to hold two allocations per service. That's a change to durable state, plus a second answer to "which VIP does this backend belong to?" everywhere that question gets asked. There's something simpler: never let the two incarnations overlap on a node. The app was deleted, so nothing is lost by finishing that first. Before a deploy starts, the loop compares the node's reservation with the council's committed allocation:

```rust
let replaced = self
    .service_map
    .resolve(&id)
    .zip(catalog.resolve(&id))
    .is_some_and(|(local, committed)| {
        local.vip != committed.vip || local.port != committed.port
    });
```

`Option::zip` turns two options into one option of a pair: `Some((a, b))` if both are there, `None` otherwise. `is_some_and` then asks its question only of a value that exists. If the node has no reservation, or the council has no allocation yet, nothing has been replaced.

When something has, the deploy is refused and the old incarnation's retirement is started on the spot:

```rust
let (response, _) = oneshot::channel();
self.request_app_stop(target.name, target.namespace, StopPurpose::Retire, response)
    .await;
```

Binding the receiver to `_` drops it straight away, because nobody here cares how the stop ends. A send into a dropped receiver returns an error, and `request_app_stop` ignores that, so this is a cheap way of saying "do it, and don't tell me". The reconciler retries the deploy under its usual backoff of 5 s, 10 s, 20 s. Each attempt starts the retirement again if it's still waiting on the other nodes, and once it's finished the next attempt is an ordinary fresh deploy under the new VIP.

The check itself didn't change by a single character. Nobody weakened it. The old incarnation is now judged against the old allocation because the new allocation doesn't exist on this node until the old one has gone. A changed port goes the same way: the journal refuses that too, so an app whose port changes on an enrolled cluster now stops and starts rather than failing its rollout for ever.

One more thing this taught us: the regression test almost couldn't see the bug. The discovery journal only runs on enrolled runc nodes with eBPF, so a process-runtime cluster loops through delete and apply happily and proves nothing about it. The test that does reproduce it, `a_reapplied_app_under_a_new_vip_converges_without_a_restart`, drives one agent with a real journal through exactly the four steps above. `a_new_allocation_waits_here_until_the_old_incarnation_has_retired` checks the safety half: until the other nodes confirm, no new replica starts and the old address stays held. What we don't have is the evaluation's own loop on real runc nodes. We tried: our enrolled OCI fixture runs three nodes on one host, and their replicas collide on the same container routes (`RTNETLINK answers: File exists`), so it can't hold five replicas of two apps. Repeating that loop still needs real machines.

### When a node goes quiet

What happens when a consumer never sends its receipt? For a long time the answer was: we wait. A partitioned node that's still alive may still be routing to old addresses, and handing those addresses to someone else is worse than asking an operator to confirm the node is really gone. Decommissioning it discharges what it owed.

Then we recorded the homepage tour. Step 12 stops one of the three laptop nodes and invites you to watch the cluster put its frontend back. It didn't. Node-1 had started two new frontends and was retiring its old one, and the leader answered every release with "202, still waiting for node-3". Node-3 was a stopped virtual machine. It was never going to answer, and nothing else in the cluster could release an address until it did.

Waiting forever for a stopped node is safe, and useless. But silence is the only thing the leader can actually observe, and silence alone proves nothing: a stopped node and a partitioned one look identical from the outside. So we turned the question around. Instead of the leader deciding when a node has stopped routing, the node promises in advance to stop routing if the leader stops answering, and the leader waits a little longer than that promise. It's a lease, and its two halves never talk to each other.

The node's half is a `ViewLease`. Just before each placement poll, the reconciler reads the clock. Once the leader's answer has been published into the kernel map, DNS and Wrapper, the lease is extended to that reading plus 60 seconds:

```rust
pub struct ViewLease {
    enforced: AtomicBool,
    /// Expiry on [`boot_clock_ns`]; zero means already expired.
    expires_ns: AtomicU64,
}

impl ViewLease {
    pub fn renew(&self, requested_at_ns: u64) -> u64 {
        let lease = u64::try_from(CONSUMER_VIEW_LEASE.as_nanos()).unwrap_or(u64::MAX);
        let expires = requested_at_ns.saturating_add(lease);
        self.expires_ns
            .fetch_max(expires, Ordering::SeqCst)
            .max(expires)
    }
}
```

Look at the receiver: `&self`, not `&mut self`. Rust normally lets you change a value only through an exclusive `&mut` reference, but Wrapper checks this lease on every request while the agent renews it, and both hold it through an `Arc`. Atomic types are the escape hatch. Their methods take `&self` and change the value anyway, because the hardware makes each operation indivisible (Rust calls this *interior mutability*). `fetch_max` stores the larger of the current and the new value and returns the old one, in one step, so a slow answer to an older poll can never shorten a newer lease. We met `Ordering::Relaxed` on Wrapper's round-robin counter; here we use `SeqCst`, the strictest ordering, because the lease is written a few times a second and being easy to reason about is worth far more than a few nanoseconds. Finally, `Duration::as_nanos` returns a `u128`, and `u64::try_from` turns it into a `u64` or an error rather than silently truncating, the way a C cast would.

What exactly should a node stop doing when its lease lapses? Our first answer was "everything". That's the simplest thing that's obviously safe, and it has an ugly consequence: lose the council's quorum for a minute and every node stops routing, including a web server calling the cache replica sitting next to it on the same machine. A control-plane outage becomes a full traffic outage.

So let's be precise about the hazard. The danger is an address that some *other* node released and handed to something new after the leader stopped waiting for us. Now look at what a backend entry actually names. A remote backend is `node_ip:host_port` on another machine, and that machine releases it as soon as the leader says so. A local backend is one of this node's own container addresses (from its own `/23`, reserved in Bun's journal, reached through a `/32` route to the instance's own veth) or a `127.0.0.1` host port from this node's own allocator. Nobody but this node's Bun can release either of those. Another node can't reuse our local addresses, whatever the leader decides.

So a lapsed lease drops remote backends and keeps local ones. Every backend now carries a flag saying which it is:

```rust
pub struct BackendInstance {
    pub instance_id: String,
    pub node_ip: Ipv4Addr,
    pub host_port: u16,
    pub healthy: bool,
    #[serde(default)]
    pub local: bool,
}
```

Only one place sets it to `true`: `local_backend`, the function Bun uses to describe an instance it runs itself. Everything built from the leader's catalogue says `false`, and so does a record that predates the field (that's what `#[serde(default)]` does on a `bool`), which fails closed: a backend we can't prove is local is treated as remote.

The lease is then enforced in three places. Wrapper keeps routing, but asks its route for local backends only, and answers 503 when there aren't any. The choice is an enum rather than a `bool` argument, so a call site reads `select_backends(3, BackendScope::LocalOnly)` instead of a mysterious `true`. The agent loop installs the local part of its last publication in place of the whole, and brings the rest back only from a fresh leader answer. And the kernel gets its own copy, a one-entry `view_lease_map` that the connect hook reads before it picks a backend:

```c
int local_only = 0;
__u32 lease_key = VIEW_LEASE_KEY;
struct view_lease_value *lease =
    bpf_map_lookup_elem(&view_lease_map, &lease_key);
if (lease && lease->enforced == 1 &&
    bpf_ktime_get_boot_ns() >= lease->expires_ns)
    local_only = 1;
/* ... later, in the round-robin loop ... */
if (val->backends[idx].healthy == 1 &&
    (!local_only || val->backends[idx].local == 1))
```

The flag cost nothing in the map. `struct backend_endpoint` already had a spare padding byte after `healthy`, so `_pad` became `local` and the struct stayed eight bytes; the Rust mirror fills it with `u8::from(backend.local)`, the standard `From` conversion that turns `false` into 0 and `true` into 1 without a cast.

The kernel copy is the one that matters when things go properly wrong. If Bun dies, its pinned programs and maps stay attached and keep routing; that's a feature, since a Bun restart shouldn't break anyone's connections. But now the kernel's clock keeps moving with nobody renewing the lease, so after a minute the stale view's remote backends stop being honoured on their own. Its local ones carry on, and that's fine for exactly the reason above: a dead or frozen Bun releases nothing. If one of its containers dies meanwhile, the container's named network namespace, and the address in it, stays put until Bun tears it down, so a connection gets refused on this node instead of landing somewhere new. The clock is `CLOCK_BOOTTIME` rather than `CLOCK_MONOTONIC`, because the monotonic clock stops while a machine is suspended, and a laptop VM that slept through its lease must wake up with it expired, not paused. That helper arrived in Linux 5.8, which became Onion's minimum kernel. (Reading the same clock from Rust takes a `libc::clock_gettime` call inside an `unsafe` block, with the usual `// SAFETY:` comment explaining why handing the kernel a pointer to a local `timespec` is fine.)

There's one more hole, and it's in our own node. Normally, before the leader confirms that an address of ours can be released, it waits for every consumer's receipt, *including ours*: our receipt is what proves our own view stopped routing to the instance. After a discharge, nobody waits for our receipt any more. If the leader then confirmed a release while our lapsed view still routed to that local instance, we could hand its address to a new container and send traffic there. So the producer side now checks for itself:

```rust
if self.own_view_names(id) {
    return Err(BunError::ProducerReleasePending {
        instance_id: id.clone(),
        reason: "this node's own view still routes to it",
    });
}
```

`own_view_names` looks through every publication this node still retains, the ones the kernel or an in-flight Wrapper request might still be using. When the node hasn't been discharged, its own receipt already implies the same thing, so the check never delays a release that would otherwise have gone through. It only bites in the one case where it's needed.

The leader's half is a note of when it last served each consumer, kept in memory and thrown away whenever the Raft term changes. A consumer lapses when the leader hasn't served it for the lease plus a 20-second margin and gossip doesn't list it as alive. The leader then commits `DischargeEndpointConsumer`, which removes the node from the consumer set and from every pending withdrawal it still owed. Withdrawals whose sets empty complete, and the blocked releases go through.

```rust
pub const CONSUMER_VIEW_LEASE: Duration = Duration::from_secs(60);
pub const CONSUMER_DISCHARGE_MARGIN: Duration = Duration::from_secs(20);
pub const CONSUMER_DISCHARGE_AFTER: Duration = Duration::from_secs(
    CONSUMER_VIEW_LEASE.as_secs() + CONSUMER_DISCHARGE_MARGIN.as_secs(),
);
```

That third constant looks roundabout. Why not `CONSUMER_VIEW_LEASE + CONSUMER_DISCHARGE_MARGIN`? A `const` is evaluated by the compiler, so everything in its initialiser must be a `const fn`. `Duration::from_secs` and `as_secs` are; the `+` operator on `Duration` comes from the `Add` trait, and trait methods can't be called in a constant yet. So we add plain seconds and rebuild the `Duration`. The payoff is that the relationship between the two sides lives in one place, and a test pins that the leader always waits longer than any node routes.

Is this safe? Follow one poll. The node reads its clock at `t_s`, just before sending. The leader records its contact at `t_h`, before it even reads who's registered, and causality puts `t_s` before `t_h`. The node stops routing to other nodes at `t_s + 60 s`. The leader discharges no earlier than `t_h + 80 s`. Nobody compares wall clocks; the two machines only need their clocks to tick at roughly the same rate, and 20 seconds of margin over 80 covers far more drift than real hardware has. The awkward cases get the same treatment. Serving a consumer and deciding to discharge it take the same lock, so a poll can't sneak a fresh lease in while its discharge is being written, and a discharge whose write timed out keeps its node unserved until a no-op write proves the log has settled. A new leader counts silence from its own takeover, so it can only wait longer than its predecessor would have. And a node that's partitioned but still gossiping is never discharged at all: it may be alive enough to route, so its releases wait for an operator, exactly as before.

When the node comes back, its first poll registers it again. A restarted Bun withdraws everything it recovered before it publishes anything, as described above. A Bun that lived through a partition holds only its local view, and the answer replaces that in place. That's true even when the answer is the very catalogue generation it published before the lapse, which is the usual case after a short outage: the agent remembers it's running on the local part and installs the whole thing again. The answer is the current catalogue, so every remote address in it is live.

The price is still real, just smaller. A node that can't hear from any leader for a minute stops routing to *other* nodes until one answers. A service with a replica on every node (a daemon set, or simply enough replicas) rides out a council outage untouched; a call whose only backends live elsewhere fails with `EPERM` from `connect()` or 503 from Wrapper. Two corners stay fully closed. A Bun that restarts during the outage routes nothing until a leader answers, because it can't prove what it published before it died. And a local instance that crashes can't be restarted, because releasing its old address needs the leader. That's a council outage long enough to stop scheduling too, and failing closed on the cross-node traffic is the whole point of the protocol. Running out of connections is an outage you can see. It's only visible if someone has told the operator to look for it, though: for a while the ingress design doc still said Wrapper "continues routing with the last known good routing table", and the user manual didn't mention the lease at all (#2500). The manual's networking chapter now has a section on what keeps working and what stops a minute after the council loses its leader, and the `no-leader` and `quorum-loss` findings point to it.

### What went wrong on the way

This design took several attempts, and the mistakes are worth more than the final shape.

The first consumer registration included plaintext development clusters. But a receipt has to come from a TLS identity, so a plaintext node could never pay off what it owed. After about a thousand deploys the ledger filled and the whole cluster stopped publishing catalogue updates. Plaintext clusters now skip the ledger entirely and get the weaker behaviour, which is fine on a laptop and one more reason not to run one on a shared network.

The first way of replacing a view was painfully correct: hide DNS and ingress, empty the kernel map, cancel every captured request, wait for zero, publish the new view. The catalogue generation changes whenever anything deploys anywhere, so a single rolling deploy made every node drop every in-flight request for every service. No test noticed, because none kept traffic flowing while the catalogue changed. Now the journal keeps a short list of views that *might* still be exposed, Bun updates the kernel map in place, drains only the backends that actually left, and marks a receipt ready once no remaining view contains the withdrawn endpoint. The full withdraw-and-wait sequence survives only for the first publication after a restart, when we genuinely can't know what the previous process had captured.

And a small one with a big effect: reading a kernel map entry used `.ok()`, which turns *any* error into `None`. A permission error therefore looked exactly like "the entry is absent", and cleanup would have treated an unreadable route as already gone. The lookup now matches Aya's `KeyNotFound` explicitly and propagates everything else. A failed lookup is not proof of absence.

Stopping an app had the opposite problem: it removed too much. Before a stop releases any container address, it takes the app's VIP out of the kernel map, so nothing can still route to an address that's about to be reused. On a single node that's exactly right, because the kernel entry names only local backends. In a cluster it names the whole view, so when a scale-down moved the last replica off node-01, the stop deleted the entry and took node-02's and node-03's backends with it. Every client on node-01 got `EPERM` from `connect()` for about fifteen seconds, until the next catalogue arrived and put the entry back (#481). Meanwhile `relish resolve` cheerfully reported six healthy backends, because the userspace view had never changed. Now, when this node publishes a consumer view, the stop rewrites the entry from that view with only its own stopping instances left out, and marks the view stale so the next tick rebuilds it from the catalogue:

```rust
entry.backends.retain(|backend| {
    !(backend.local
        && instances
            .iter()
            .any(|stopping| stopping.0 == backend.instance_id))
});
```

`Vec::retain` keeps the elements for which the closure returns `true` and drops the rest, in place, without a new allocation (Python would write a list comprehension, Go a filtering loop). The `backend.local` test keeps the closure honest: a remote backend is never this stop's to remove, whatever it's called. A node without a consumer view, a standalone one, still deletes the entry, because there it holds nothing but local backends.

A rolling deploy had the same bug in a different place: its last step deleted the entry too, taking the new replicas down along with the other nodes' backends. It now goes through the same function and removes every local backend that isn't a replacement. Unit tests can't see the kernel map on a Mac, so the agent's no-eBPF stub records each whole-entry withdrawal in a `thread_local!` list that only exists under `#[cfg(test)]`. That works because a `#[tokio::test]` runs on a single thread, and a thread runs one test at a time. Both tests read that list, and both failed on the old code.

The lease came out of the tour, and so did two smaller bugs it had been hiding. A rolling deploy whose old instance couldn't be released yet *failed*, so the orchestrator retried it with a new generation of replacements. Each retry counted the replacements it had already started as "existing" instances, and with one more instance than the node wanted, the rollout's first move was to retire one of them: a healthy one. The frontend sat at two running replicas out of three for five minutes, with node-1 logging the same failure every thirty seconds. A release that's merely waiting isn't a failure. The deploy worker now hands the stopped, withdrawn instance to the agent loop, which keeps asking the leader each tick, and the rollout finishes; the retained instance no longer counts as part of the app, so nothing retires it twice. And `relish wtf` had cheerfully reported that every service had a healthy backend throughout, which was true and beside the point. It now compares running replicas with desired ones and names the nodes whose placements aren't running.

The Wrapper test for a lapsed lease had a bug of its own, and it's a classic. Its two fake backends wrote a canned `HTTP/1.1 200 OK` and hung up, without reading the request and without saying they'd hang up. HTTP/1.1 connections are keep-alive unless someone sends `Connection: close`, so Wrapper's HTTP client put each socket back in its pool. Usually it saw the close before the next request. Every so often, under a loaded `cargo test`, it didn't: it reused the dead socket, got nothing back, and answered 502 where the test wanted `local`. Holding each fake backend open for 20 ms after it wrote made the test fail on every run, which confirmed the story. The fix is in the fake, not in Wrapper: it now reads the whole request head and answers with `Connection: close`, as a server that closes after one response must. That fixed the test. It didn't fix Wrapper, because plenty of real backends close idle keep-alive connections on their own schedule. nginx gives up after 60 seconds, Go's `net/http` after 90, and a backend that closes just as Wrapper reuses the socket loses the same race our fake did. The user gets a 502 for a request nobody ever answered.

So Wrapper now retries, once, when the upstream client reports that the connection closed before any response came back. The retry goes through a second `reqwest::Client` built with `pool_max_idle_per_host(0)`, which never pools, so it always dials a fresh socket instead of picking another stale one from the same pool. The hard part is deciding when a retry is *safe*. The backend may have read the request before it hung up. For `GET`, `HEAD`, `PUT` or `DELETE` that doesn't matter: HTTP defines them as idempotent, so doing them twice has the same effect as doing them once, and `http::Method::is_idempotent` answers the question for us. A `POST` is different. If the backend charged a card and then dropped the connection, sending the `POST` again charges it twice.

Wrapper can't see into the backend, but it can see its own side. The request body is already buffered, so instead of handing the bytes straight to `reqwest` it hands over a one-item stream:

```rust
let flag = Arc::clone(&body_sent);
let stream = futures_util::stream::once(async move {
    flag.store(true, Ordering::SeqCst);
    Ok::<_, std::io::Error>(body)
});
request = request.body(reqwest::Body::wrap_stream(stream));
```

An `async` block in Rust is lazy: it's a value describing work, and nothing inside it runs until someone polls it. `stream::once` polls it only when the HTTP client asks for the first body chunk, so the `AtomicBool` flips at the exact moment the body starts leaving the proxy. A non-idempotent request is retried only if it had a body and that flag is still false. In practice Hyper pulls the body before it flushes the headers, so a `POST` with a body is almost never replayed; that's the conservative answer, and the one we want. A stream loses its size, so Wrapper sets `Content-Length` from the buffered body itself rather than forwarding whatever the client claimed.

The other half of the fix is to lose the race less often. `reqwest` keeps an idle pooled connection for 90 seconds by default, longer than nginx will. Wrapper's pool now drops idle connections after 50 seconds, under both common defaults, so usually Wrapper hangs up first and never reuses a socket the backend is about to close.

Two tests pin this down, both built on a fake backend that answers the first request on a connection and then drops the connection as soon as the next request arrives. `idempotent_request_on_a_closed_pooled_connection_is_retried` sends three `GET`s and wants three 200s; before the fix the second one came back 502 every time. `streamed_post_on_a_closed_pooled_connection_is_not_replayed` warms the pool, sends a `POST`, and wants a 502 plus a backend that saw the `POST` exactly once.

Finally, a limit. Rootless Runc can prove who owns its local host port, but nothing yet carries that proof through remote withdrawal. So for 0.1.0 rootless Runc is standalone only: Bun refuses `--cluster` when the runtime it would select is rootless Runc, before it touches any state. Container clusters are rootful Linux Runc with eBPF, which is what the macOS quickstart runs inside its Linux VM.

That refusal used to come later than it should. Bun first wrote its state-format marker, claimed the image upload lock and started hashing its own binary for self-upgrade, and only then selected the runtime and refused. The hash runs on Tokio's blocking pool (`spawn_blocking`, threads set aside for work that would stall the async scheduler), and dropping a Tokio runtime waits for every blocking task it started. So the error message waited for a SHA-256 of the whole binary: 2.5 seconds for an 850 MB debug build on an idle VM, 16 seconds on a loaded one, which is how a test with a 10 second bound found it ([#813](https://github.com/reliaburger/reliaburger/issues/813)). The conflict is between the command line and the host (no root, and a selection that means Runc), so `refuse_rootless_cluster` now runs straight after argument parsing, before Bun loads its config:

```rust
#[cfg(target_os = "linux")]
if cli.cluster {
    let rootless = reliaburger::grill::rootless::is_rootless();
    let runc_installed = rootless
        && cli.runtime == "auto"
        && matches!(detect_runtime().await, DetectedRuntime::Runc { .. });
    refuse_rootless_cluster(&cli.runtime, rootless, runc_installed)?;
}
```

`#[cfg(target_os = "linux")]` compiles the block only on Linux, where Runc exists. The `&&` chain short-circuits, as in C, so only a rootless `auto` cluster pays for the `which runc` probe. In the `matches!` pattern from Chapter 1, `{ .. }` ignores the variant's fields. The decision itself is a plain function of three inputs, so unit tests cover every selection without a rootless host. The integration test also checks that the refused node left nothing but its `node.toml` behind.

## A tunnel through the API: `relish port-forward`

Everything in this chapter so far is about workloads finding each other. People need a way in too. Host ports answer cluster members only, the perimeter sees to that, and putting a debug page behind ingress for five minutes is a lot of ceremony. Anyone coming from Kubernetes reaches for `kubectl port-forward` in their first hour, so 0.3.6 adds the same thing ([#2111](https://github.com/reliaburger/reliaburger/issues/2111)):

```sh
relish port-forward shop/api 8080:80
```

`localhost:8080` now reaches port 80 of one `api` instance, over the HTTPS connection `relish` already has to the API, with the caller's own token.

### One WebSocket per connection

The first decision was how to carry a byte stream over the API. Kubernetes multiplexes: one SPDY (now WebSocket) connection per `port-forward`, with a stream pair per TCP connection and its own framing to tell them apart. That's a small protocol of its own, with flow control per stream, because otherwise one slow connection holds up every other connection on the same pipe.

We went the other way: every TCP connection to the local port opens its own WebSocket to `/v1/ws/port-forward/{app}/{namespace}`. The API already speaks WebSockets (the live log and event streams in Chapter 6, through axum's `WebSocketUpgrade`), and `relish` already has `ws_connect`, which opens one with the right TLS roots and token. A WebSocket per connection inherits TCP's flow control for free, so there's no per-stream window to get wrong, and every connection is authenticated, authorised and audited on its own. The cost is one handshake per connection, a few milliseconds on a LAN. A browser opening six connections pays it six times, and nobody will notice.

The framing is almost nothing. Bytes travel in binary frames, exactly as read. A WebSocket has no half-close, though, and TCP does: a client may send its request, shut down its writing side and then read the answer. Closing the WebSocket at that point would throw the answer away. So there's one control message, a text frame `{"type":"eof"}`, meaning "this side has nothing more to send". The other end shuts down its socket's write half and keeps reading. When both sides have said EOF, the tunnel closes normally. A close frame with code `4410` means the instance went, and `relish` ends the whole forward with the node's reason rather than just that connection.

### One loop, two WebSocket libraries

The node uses axum's WebSocket; `relish` uses `tokio-tungstenite`'s. They speak the same wire format but have different Rust types, so the copy loop would have to be written twice. A trait fixes that:

```rust
pub trait TunnelMessage: Sized + Send {
    fn binary(bytes: Bytes) -> Self;
    fn text(text: String) -> Self;
    fn close(code: u16, reason: &str) -> Self;
    fn classify(self) -> Incoming;
}
```

A trait in Rust is close to a Go interface, with one difference that matters here: these functions take no `self` (apart from `classify`), so they're constructors, called on the type rather than on a value (`M::binary(bytes)`). Go interfaces can't express that. `Sized + Send` are supertraits: anything that implements `TunnelMessage` must also have a size known at compile time and be safe to move between threads. Both libraries' `Message` types get a ten-line `impl`, and the project's rule about traits (don't write one until there are two implementations) is satisfied on day one.

`bridge` in `src/bun/port_forward.rs` is then generic over the socket:

```rust
pub async fn bridge<S, M, E>(
    tcp: tokio::net::TcpStream,
    socket: S,
    stop: impl Future<Output = Stop>,
) -> BridgeEnd
where
    S: futures_util::Stream<Item = Result<M, E>> + futures_util::Sink<M, Error = E> + Unpin,
    M: TunnelMessage,
    E: std::fmt::Display,
```

The `where` clause reads: `S` is something you can read `Result<M, E>` items from (a `Stream`) and write `M` into (a `Sink`), and `M` is one of our messages. `impl Future<Output = Stop>` in argument position means "any future that eventually yields a `Stop`": the node passes one that fires when the instance is replaced or the credential is revoked, `relish` one that fires when the forward ends, and tests pass `std::future::pending()`, which never fires.

Inside, the two directions run as two `async` blocks joined with `tokio::try_join!`, which polls both concurrently on one task and returns early if either fails. It has to be two concurrent halves, not one loop that alternates: if both sides send a lot at once, a loop blocked on writing one way never gets round to reading the other way, both buffers fill, and the transfer deadlocks. `both_directions_flow_at_once_without_deadlock` sends 8 MiB each way at the same time to prove it doesn't. Each half waits for its write before it reads again, which is the backpressure: a slow reader slows the writer down through TCP's own window, and at most one 64 KiB frame per direction sits in memory.

The two halves borrow different parts of the split socket mutably at the same time (the sink in one, the stream in the other), which the borrow checker allows because they're different values. Once `select!` picks a winner, the losing future is dropped, its borrows end, and the function can use the sink again to send its close frame. In C you'd track that by hand; here, a use of the sink while a borrow was still live wouldn't compile.

### The tunnel goes where the instance is

A forward is pinned to one instance from the start. `relish` picks the node first, by the rule `relish exec` and `relish path` use too: the node it's connected to, when that node runs a matching instance, and otherwise the lowest-named node that does. On that node it takes the instance you named (`shop/api:1`) or, failing that, the lowest instance id, and asks *that* node, through `GET /v1/port-forward/{app}/{namespace}?port=80&instance=...`, where its tunnel would go. The answer carries the instance's start time (`generation`), and every tunnel asks for that instance and that start. A replacement that reuses the id (`shop__api-0` again) has a later start, and the node refuses it with `410 Gone`.

All three commands used to go straight to the lowest-named node with an instance ([#2682](https://github.com/reliaburger/reliaburger/issues/2682)). That's deterministic, but it ignores what you asked for: with `web` on `node-a` and `node-b`, `relish --endpoint https://node-b:9117 exec web -- hostname` answered from `node-a`. The soak harness read node 1's certificate three times, once per node, and recorded it as three nodes' evidence. Pointing `relish` at a node is how you say which node you mean, so the rule now starts there. The rule lives in one function, `relish::node_choice::choose_node`, which takes the test for "a matching instance" as a closure:

```rust
pub(crate) async fn choose_node(
    entry: &BunClient,
    app: &str,
    namespace: &str,
    wanted: impl Fn(&InstanceStatus) -> bool,
) -> Result<Option<ChosenNode>, RelishError>
```

`impl Fn(&InstanceStatus) -> bool` in argument position is a closure the function can call any number of times without changing it. Exec passes "has this id, if one was named", port-forward passes its looser `names_instance` (`1`, `api-1` or `shop__api-1`), and path passes one that accepts anything. Each call site is compiled with its own closure type, so the closure is inlined rather than called through a pointer. The answer carries the node's name, which `relish` learns for the node it's connected to from that node's `GET /v1/version`, so port-forward can say where it went, and exec too: before a session starts it writes `exec: default__web-1 on node-2` to stderr, and `-o json` carries `instance` and `node` in the envelope's `data`. Since the closure decides what matches, exec's `--instance` takes port-forward's short names too (`web-0`, or just `0`) by passing `names_instance` instead of an exact comparison, and `exec_finds_an_instance_by_its_short_name_on_another_node` checks both find `default__web-0` on another node. Exec now sends the instance it chose, the lowest id on that node, rather than leaving the node to pick, so the line names the instance that actually ran the command. The line goes out before the session puts the terminal into raw mode, and on stderr, so `relish exec web -- cat dump.sql > dump.sql` still writes only the command's output to the file. `exec_runs_on_the_node_relish_is_connected_to_when_it_has_an_instance`, `path_probes_from_the_node_relish_is_connected_to_when_it_has_an_instance` and `a_forward_reaches_the_instance_on_the_node_relish_is_connected_to` run three real routers with scripted agents, connect to the second and the third in turn, and check which node answered.

The node resolves the address with one pure function, `choose_target`, so the rules are unit-tested without a container in sight:

- a runc container has its own address in its own network namespace, so any port is fair game: that namespace is the instance's, and `relish exec` already lets the same caller run anything in it;
- a host app shares the node's network, so only its own declared `port` is allowed. Port 22 on the node's loopback isn't the app's to hand out.

On a laptop cluster only the first node's API is reachable from the Mac, and `relish` gets to the others through `/v1/nodes/{node}/relay/...` (Chapter 15). That relay reads a whole answer and passes it back, which can't carry a stream. So the relay grew a streaming half, `src/bun/api/stream_relay.rs`. When a relayed `GET` is a WebSocket handshake for an allowlisted path, the entry node repeats the handshake to the target with the caller's credential, through `reqwest`, and, if the target answers `101 Switching Protocols`, takes both upgraded connections and joins them with `tokio::io::copy_bidirectional`. The relay never parses a frame; the node that serves the tunnel does every check. Interactive `relish exec` ([#710](https://github.com/reliaburger/reliaburger/issues/710)) needs the same thing, and adds its path to the same allowlist.

### Who may, and what it bypasses

A forward is authorised exactly like exec: a Deployer token whose scope covers the app, and the `exec` action in any `[permission]` block. The checks are inline in both handlers, not in a helper, because the route matrix's test (Chapter 10) reads each handler's source and looks for them. Each tunnelled connection is audited as `app.port_forward` with its instance and port. The audit layer records a route when it succeeds, and a WebSocket succeeds with `101`, which `is_success()` calls informational, so the layer now counts `101` too.

The connection into the instance comes from Bun, outside every workload cgroup, so the eBPF isolation and `allow_from` don't see it, and the instance's egress allowlist doesn't apply to a connection it accepts. That's the same footing as a health check, and the same as exec: anyone who can exec into an app can reach its ports from inside it already. The `exec` permission is the gate.

### Tests

The unit tests in `src/bun/port_forward.rs` cover the framing in both libraries, the target rules, and real bridges back to back over loopback: a half-close whose answer still arrives, simultaneous 8 MiB transfers, a stop that reaches the other side with its code, and a reset that ends both bridges. `tests/suite/port_forward.rs` runs a real agent on the process runtime behind the authenticated API: a page fetched through the tunnel from an app published nowhere, two connections at once, a 48 MiB echo, three idle connections that all close on the instance's side when the forward stops, a read-only token refused with no audit record, two audit records for two connections, and a replaced instance that ends the forward with its id in the reason. `cluster_routing_tests` forwards through node-1's relay to an instance only node-2 runs, and `tests/owned_runc.rs` (under `make test-linux`) reaches a port inside a real runc container's network namespace that the node's loopback doesn't have.

### Reading the errors cold

We then used it the way the manual tells a newcomer to, on a one-node process-runtime cluster, and the tunnel itself just worked: `curl` through it got the app's health page, and three requests at once came back `200` together. The errors were rougher. A port the host app doesn't listen on came back as `API error (status 400): {"error":"..."}`, the node's JSON printed as it arrived, because the first request went through `?` without the `refusal_reason` the tunnels already used. A taken local port said `invalid --ports value`, for a command that has no `--ports` flag: `PORTS` is a positional argument, and the shared `InvalidFlag` error only knew how to say `--`. So there's now an `InvalidArgument` variant that names the argument as `--help` spells it, and a taken port suggests another one, or `:<remote>` for any free one.

None of these needed new machinery, with one trap. Rust usually makes adding an enum variant safe: a `match` that lists every variant stops compiling until it handles the new one. But the `match` that turns a `RelishError` into an agent's `error.code` ends in a catch-all `_ =>`, so the compiler stayed quiet, and `InvalidArgument` would have reached agents as `internal` rather than `usage`. A wildcard arm buys brevity with exactly that check, so it took a line by hand.

### What we left out

UDP, several port pairs in one command, and reconnecting to the replacement after a rollout (`kubectl` doesn't either; run the command again). A forward doesn't follow its instance's restarts: a restart ends the open connections, as it would any connection, and the next one connects again. Each connection opens with a few milliseconds of handshake, which a multiplexed design wouldn't pay; if anyone ever forwards thousands of short connections a second through it, that's the place to look.
