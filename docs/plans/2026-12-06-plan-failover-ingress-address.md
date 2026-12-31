# Plan: an ingress address that fails over between nodes

[#2109](https://github.com/reliaburger/reliaburger/issues/2109), milestone
[0.4.0, "The front door"](https://github.com/reliaburger/reliaburger/milestone/13).
6 December 2026, against `main` at
[`e2cd49f50`](https://github.com/reliaburger/reliaburger/tree/e2cd49f50) and
the 0.4.0 train (`release-1-4-0`, formats 63/79). A draft for the maintainer:
the approaches, the one we recommend and why, how it sits on the council and
beside ACME, the configuration and commands, the tests, the work groups and
the questions left. No code moves with this plan. Status lives in the
milestone; this plan doesn't track it.

Where this comes from:

- The [0.4.x review](2026-11-19-review-0.4.x.md) of 19 November 2026 named
  gap 4, "on bare metal, nothing brings traffic to a healthy node", and put
  the fix beside ACME in the front-door release. It also made this address
  the first half of spike S11: the ownership record and the announcement
  that 0.5.0's movable workload addresses
  ([#662](https://github.com/reliaburger/reliaburger/issues/662)) reuse.
- On 4 December 2026 the maintainer moved the front door to 0.4.0, ahead of
  planned maintenance ([roadmap](../roadmap.md)).
- The [ACME plan](archive/2026-11-06-plan-f08-acme.md) is the other half of the exit
  test, and is being built now.

## The problem

Take the Wyse lab: three thin clients on a home router, `192.168.1.11` to
`.13`. Every node with `[ingress] enabled = true` binds ports 80 and 443 on
`0.0.0.0` (`bind` in `src/wrapper/proxy.rs`), and the manual says to put an
L4 load balancer in front. There isn't one. The router's port forward for 80
and 443 names one LAN address, so it names one node. Switch that node off and
the site is down, although two healthy nodes are still serving the same
routes a metre away.

Kubernetes has the same hole on bare metal, and fills it with an add-on:
[MetalLB](https://metallb.universe.tf/concepts/layer2/) or
[kube-vip](https://kube-vip.io/docs/). We want it in the binary.

**Exit test** (the roadmap's): on three bare-metal nodes with no load
balancer, a public hostname serves a trusted certificate and keeps answering
when the node that held the address is switched off.

### What it has to do

From the issue:

- One or more cluster addresses, each owned by exactly one ingress node, with
  an ownership generation in Raft.
- The owner answers ARP (NDP for IPv6) for the address and announces itself
  when it takes over. Layer 2 only.
- A node that is going away or is unhealthy gives the address up before it
  stops serving.
- `relish status` and `relish wtf` show who holds each address.

### What's out

- **BGP and anycast.** No home router or Wyse lab speaks BGP. Later, if
  someone with a routed network asks.
- **Cloud floating IPs.** Most VPS networks ignore gratuitous ARP and move a
  floating address only through the provider's API. Question 8 asks whether
  a takeover hook belongs in 0.4.0.
- **Spreading load across nodes.** One address is one node's bandwidth, as
  with MetalLB's layer 2 mode. Several addresses spread over nodes, plus DNS
  round robin, is the answer for now (question 5).
- **Keeping established connections across a failover.** A connection to the
  node that died dies with it. Browsers and HTTP clients reconnect. Keeping
  sessions is 0.5.0's problem, and only for VMs.
- **The cordon record.** The issue says a cordoned or draining node gives the
  address up. The single cordon record
  ([#2106](https://github.com/reliaburger/reliaburger/issues/2106)) and drain
  are now 0.4.1, after this. 0.4.0 handles what exists today: a graceful Bun
  stop, a Bun upgrade, an OS rollout reboot and an unhealthy ingress. 0.4.1's
  cordon then becomes one more reason to release, a few lines in its PR.

## The approaches

| Approach | Extra daemon | IPv4 and IPv6 | Split brain | Failover after power-off | Verdict |
|---|---|---|---|---|---|
| keepalived (VRRP) beside Bun | yes | yes (VRRPv3) | its own election; two masters on a partition | about 3.6 s with VRRP's defaults | no |
| VRRP spoken by Bun | no | yes | still a second election beside Raft | about 3.6 s | no |
| **A lease from the council, announced by Bun** | **no** | **yes** | **fenced by the council's lease and the kernel** | **about 8 to 10 s (estimate)** | **recommended** |
| DNS failover | no, but needs authoritative DNS or a provider API | yes | none, but clients cache past the TTL | the TTL, often minutes in practice | no, as the main answer |
| BGP anycast | no, but needs a BGP router | yes | routers decide | seconds | out of scope |

**keepalived** is what most people reach for, and it works. It's also a
second program to install, configure and upgrade on an appliance whose only
service is Bun, and it elects its own master with
[VRRP](https://datatracker.ietf.org/doc/html/rfc5798) multicast, knowing
nothing about the council. It can hand the address to a node the leader
considers unready, and on a partition both sides become master, which VRRP
accepts by design. Its speed comes from that: a backup takes over after three
missed one-second advertisements plus a skew (`Master_Down_Interval` in
RFC 5798 §6.1), with nobody to ask.

**VRRP inside Bun** removes the daemon and keeps both problems: two elections,
and no fencing.

**DNS failover** means publishing one A record per node and pulling a dead
node's record. It needs an authoritative DNS server the cluster controls, or a
provider API per provider, and it doesn't help the home router whose port
forward names one address. It's still worth saying in the manual that several
A records already work as a crude version.

**BGP anycast** is the right answer in a data centre and the wrong one here.

**Our own lease** puts the decision where every other decision in the
cluster lives. The leader grants an address to one eligible node, with a
generation in Raft; the holder keeps it only while the leader keeps renewing
its lease; and the leader never grants it again until the old lease has
certainly run out. Bun adds the address to the interface and announces it
with gratuitous ARP and unsolicited neighbour advertisements. Nothing new is
installed, the leader already knows which nodes have a working ingress, and
the safety argument is the one the view lease already makes
(`src/onion/lease.rs`). The price is speed: a few seconds slower than
keepalived, because we wait out a lease rather than trust a missed packet.

**Recommendation:** the council lease (question 1).

## The design

### The record

One Raft-replicated record per address in desired state:

```rust
/// A cluster address that one node holds at a time (#2109).
pub struct FailoverAddress {
    pub name: AddressName,
    /// The address and the prefix of the segment it lives on, e.g.
    /// 192.168.1.50/24 or 2001:db8::50/64.
    pub network: IpNetwork,
    /// What the address is for. Only `Ingress` in 0.4.0; #662 adds a
    /// workload.
    pub purpose: AddressPurpose,
    /// The node granted the address, if any.
    pub holder: Option<NodeId>,
    /// Bumped on every grant and release, so a stale holder's messages
    /// are refused by number.
    pub generation: u64,
}
```

Grants and releases are Raft entries (`AddressGrant { name, node,
generation }`, `AddressRelease { name, node, generation, reason }`), applied
only when the generation matches, like `PolicyFenced` and `LeaseFenced`.
`purpose` is an enum so that #662's workload addresses reuse the record, the
assigner and the announcement without a second ownership model.

Renewals are **not** Raft writes. A renewal every second per address would
be a council write every second forever. The leader keeps renewal times in
memory, as `ConsumerContacts` does for the view lease, and only a change of
holder goes through Raft.

### Who may hold it

A node is eligible for an address when:

- its `[ingress]` is enabled and both listeners are bound;
- it has an interface on the address's segment (an address of its own inside
  `network`), or `[ingress] address_interface` names one;
- gossip says it's alive and the leader has a fresh report from it saying its
  ingress is ready;
- it isn't upgrading or rebooting (today's upgrade cordon; 0.4.1's cordon
  record later);
- no conflict has been seen on the address from it (below).

Among eligible nodes the leader prefers one that isn't itself, so losing the
leader and losing the address don't stack, and then the lowest node id. Once
granted, an address stays put: a node that comes back doesn't take it back
(question 6).

### The lease, with three fences

The holder's Bun renews each of its addresses with the leader every second.
Three rules keep two nodes from answering for the address at once:

1. **The holder fences itself.** Its lease runs for `LEASE` (5 s) from the
   moment it *sent* the last renewal the leader answered. When it runs out,
   Bun removes the address before anything else. This is `ViewLease`'s rule,
   measured on the holder's monotonic clock.
2. **The kernel fences a dead Bun.** Bun adds the address with a valid
   lifetime (`valid_lft`) equal to what's left of the lease, and refreshes it
   on each renewal. If Bun crashes, hangs or is killed, the kernel removes the
   address by itself when the lifetime runs out
   ([ip-address(8)](https://man7.org/linux/man-pages/man8/ip-address.8.html):
   "When it expires, the address is removed by the kernel"). It's the same
   idea as the view lease's connect hook, which refuses remote backends "even
   if Bun itself has died".
3. **The leader waits it out.** The leader grants the address elsewhere only
   after `LEASE + MARGIN` (7 s) without answering a renewal from the holder,
   measured from when it last answered, which is after the holder sent. A new
   leader doesn't know when its predecessor last answered, so it treats every
   holder as renewed at the moment it became leader and waits the full
   `LEASE + MARGIN` before moving anything. A live holder just carries on
   renewing with the new leader.

One more rule closes the deposed-leader hole: a leader answers renewals only
after a leadership proof. An old leader cut off in a minority still believes
it leads for a while, and would otherwise keep a holder alive on the wrong
side. Renewals wait on `SharedProof` (`src/council/proof.rs`), the quorum
heartbeat round the job and upgrade handlers already share, so a second of
renewals from every holder costs one proof round, not one per address.

Neither side compares wall clocks. The argument assumes only that monotonic
clocks run at roughly the same rate and that `MARGIN` covers a tick of
lateness and the kernel's lifetime check. The spike measures the second.

### Taking the address

When the grant commits, the leader tells the new holder directly, and the
holder also sees the grant on its next renewal round. It then:

1. checks nobody else answers for the address: an ARP probe
   ([RFC 5227](https://datatracker.ietf.org/doc/html/rfc5227)) for IPv4, a
   neighbour solicitation for IPv6. An answer from a MAC that isn't a cluster
   node means the address is taken (typically by the router's DHCP pool):
   the node refuses the grant with `AddressRelease { reason: Conflict }`, and
   `relish wtf` says which MAC answered;
2. adds the address as a `/32` (or `/128`) with its lifetime, on the
   interface it found. A host route, not a subnet, so the node's own source
   address and routes don't change, and the address never becomes a primary
   that Linux would promote. IPv6 adds it with `nodad`, because the probe has
   already run;
3. sends three gratuitous ARPs (or unsolicited neighbour advertisements with
   the override flag, [RFC 4861 §7.2.6](https://datatracker.ietf.org/doc/html/rfc4861#section-7.2.6)),
   one second apart, as keepalived and MetalLB do, so a switch or router that
   missed the first still updates.

The ARP frames go out on an `AF_PACKET` socket and the advertisements on an
ICMPv6 raw socket, both through `socket2` and `libc`, which the crate already
has. Adding and removing the address shells out to `ip`, as Bun's network
namespace setup does (`src/grill/netns.rs`): it's a one-off per takeover, not
a hot path. Both need `CAP_NET_ADMIN` and `CAP_NET_RAW`, which a rootful Bun
has. A rootless Bun can't hold an address, and says so.

On the node side the holder is a state machine, as `CLAUDE.md` asks:

```rust
enum HolderState {
    Idle,
    Probing { generation: u64 },
    Holding { generation: u64, lease_until: Instant },
    Releasing { generation: u64, reason: ReleaseReason },
}
```

The node-side work (probe, add, announce, remove) sits behind a small trait
with two implementations: the real one, and a recording fake for the
in-process cluster tests. That's the first trait this feature earns.

### Giving it up

A graceful release hands over without waiting out a lease:

1. the holder stops taking new keep-alive requests on existing connections
   (`Connection: close` on HTTP/1, `GOAWAY` on HTTP/2) and waits up to five
   seconds for requests in flight (question 10);
2. removes the address and commits `AddressRelease`;
3. the leader grants it to the next eligible node at once, since the release
   proves the old holder let go.

New connections arriving during the drain are still served, so the gap a
client sees is the commit plus the takeover, well under a second. Bun does
this on:

- a graceful Bun stop (systemd stop, `relish local stop`);
- a Bun upgrade. Workloads survive the `exec` (chapter 14), but Wrapper's
  connections don't, so handing over first costs nothing extra;
- an OS rollout reboot, before the rollout's cordon;
- its own ingress going unhealthy: a listener that won't bind, a view lease
  that has run out (the node can only route to its own backends), or a
  stalled agent loop as `loop_watchdog` sees it;
- `relish addresses move`, by hand.

### What happens when

| Event | What happens | Traffic moves after |
|---|---|---|
| Holder switched off | Renewals stop. The leader waits 7 s, grants the next node, which probes, adds and announces. | about 8 s, plus the client's SYN retry (estimate) |
| Holder was also the leader | Raft elects a new leader in 1 to 2 s; it waits 7 s from its election, then grants. | about 9 to 10 s (estimate) |
| Holder's cable pulled | The holder drops the address at 5 s; the majority's leader grants at 7 s. The cable comes back to a node with no address. | about 8 s |
| Leader cut off in a minority, holder in the majority | The old leader's proofs fail, so it stops answering renewals. The majority elects a leader within the 5 s lease, and the holder renews with it. | no move |
| Leader and holder cut off together | The holder drops at 5 s; the majority's new leader grants at 7 s after its election. | about 9 to 10 s |
| Bun crashes on the holder | Renewals stop; the kernel removes the address when its lifetime runs out; the leader grants elsewhere at 7 s. A Bun that restarts first removes any address it finds that it doesn't hold. | about 8 s |
| Bun hangs, process alive | As a crash: the kernel lifetime isn't refreshed. | about 8 s |
| Leader restarts or moves | Holders renew with the new leader; nothing moves. | no move |
| Someone else's device takes the address | A non-holder's periodic probe sees a MAC that isn't the holder's. `relish wtf` goes critical and names the MAC. The cluster doesn't fight it. | — |
| Graceful stop, upgrade or reboot | Handover as above. | under a second, after the drain |

The estimates come from the timings, not a measurement; the Wyse exit test
records the real ones. For comparison, MetalLB's documentation says failover
"happens within a few seconds" when clients handle gratuitous ARP, and calls
anything over about 10 s slow
([MetalLB, layer 2](https://metallb.universe.tf/concepts/layer2/)). We'd sit
at the slow end of normal, in exchange for never having two holders.

One limit is worth saying plainly. The lease follows the council's network,
not the clients'. On the target (one LAN for everything) they're the same
network. On a node with a separate cluster network, a holder that can talk to
the leader but not to clients keeps the address; `relish wtf`'s reachability
probe (below) is what catches it.

### The listener and the firewall

- **IPv6.** Wrapper binds `0.0.0.0` only. An IPv6 address needs a `[::]`
  listener too (question 3). Backends stay IPv4: the cluster's internals are
  IPv4 (`node_ip: Ipv4Addr` in `src/onion/catalog.rs`), and only the front
  door changes.
- **The perimeter.** nftables accepts ports by number, whatever the
  destination address, so today the new address would answer on the
  management port and DNS as well. We recommend one rule per address that
  accepts only the ingress ports and drops the rest (question 11): the
  address you give the world is the front door and nothing else.
- **Address detection.** Bun works out its own address from the default
  route. It must never pick the failover address, which is a host route on
  the same interface. A unit test pins that.

### Getting along with networkd

The appliance's `80-wired.network` runs DHCP with systemd-networkd, which
removes addresses it didn't configure when it reconfigures a link. A DHCP
renewal or `networkctl reconfigure` could take the address off the holder
behind Bun's back. Two defences: Bun checks every second that the address is
still on the interface while it holds it, and puts it back; and the appliance
image gets a `KeepConfiguration=` drop-in if the spike shows that's enough
([systemd.network(5)](https://www.freedesktop.org/software/systemd/man/latest/systemd.network.html)).
A plain Linux server with NetworkManager has the same question, and the spike
answers it for Ubuntu 26.04's default.

## How it fits ACME

The ACME plan already has every node answer HTTP-01 challenges from council
state: the leader writes the key authorisation into desired state, waits for
a quorum to apply it, and only then tells the CA to validate. That stays as
it is, and it's the right choice here for three reasons:

- the CA reaches whichever node holds the address, and any node can answer;
- a failover in the middle of a validation doesn't fail it, because the new
  holder already has the token;
- clusters behind a real load balancer, or using DNS round robin, work the
  same way without the address.

So the address changes nothing in ACME's design. What the exit test needs
from both is a public name whose A (or AAAA) record leads to the address,
usually through the router's port forward for 80 and 443 (question 9), and
both plans' `relish wtf` checks pointing at each other: "certificate pending:
the CA couldn't reach port 80" should say which address the name resolves to
and whether that is the cluster's failover address.

The certificate itself lives in council state, so every node serves it, and
the new holder serves the same certificate the moment it takes over.

## Configuration, commands and status

### Declaring an address

An address is a cluster fact, not a node's, so we recommend it goes where
other cluster facts go: a top-level table that `relish apply`, GitOps and
0.4.0's export and import
([#2108](https://github.com/reliaburger/reliaburger/issues/2108)) already
carry (question 2):

```toml
[address.front]
network = "192.168.1.50/24"   # the address, and its segment's prefix
serves = "ingress"            # the only purpose in 0.4.0
```

Apply refuses an address that is one of the nodes' own, one inside no
eligible node's segment (as a warning, since nodes may join later), a
duplicate, or more than eight. Deleting the table releases the address and
removes it.

`node.toml` gets one optional key, for nodes whose interface can't be found
from the segment:

```toml
[ingress]
enabled = true
address_interface = "enp1s0"   # optional; default: the interface on the address's segment
```

### Commands

- `relish addresses`: each address, its holder, generation, how long it has
  held it, the last move and why, eligible nodes, and any conflict. `-o json`
  like everything else; the concept budget goes up by one command.
- `relish addresses move <name> [--to <node>]`: a graceful handover by hand,
  for maintenance before 0.4.1's cordon exists and for the exit test.
  Admin-only, and a person's: an agent token is refused (decided 13
  December 2026, below).
- `relish status`: one line, `Front door: 192.168.1.50 on wyse-1`, critical
  when an address has no holder.
- `relish wtf` checks:
  - an address with no holder, and why (no eligible node, a conflict);
  - a conflict: another MAC answers for the address;
  - reachability: a non-holder fetches `http://<address>/` every 30 s and
    expects any HTTP answer from the holder;
  - an address outside every node's segment;
  - a node that can't hold addresses because Bun is rootless.
- The API: `GET /v1/addresses`, and the address in `/v1/cluster/summary`.
  `relish agent context` includes it.

## Compatibility

Desired state gains the address records and two Raft entries, and the renewal
is a new leader RPC, so this bumps `state` and `protocol`. It folds into the
0.4.0 train's one bump, as ACME's entries do.

## Tests

Tests come first in every group, as always.

**Unit:**

- the assigner, a pure function of the records, renewal times, eligibility
  and `now`: grants only to eligible nodes, prefers a non-leader, never
  regrants before `LEASE + MARGIN`, waits the full window after becoming
  leader, moves at once on a release, never moves back on return;
- the holder state machine: every transition, and that a renewal for an old
  generation is refused;
- the ARP and neighbour advertisement frames, byte for byte against captured
  `arping` and `ndisc6` output;
- config: the `[address.*]` table's refusals; `address_interface`;
- address detection never returns the failover address;
- `relish addresses` and the status line, as `insta` snapshots.

**Property:** a proptest model of the lease (the shape S12's model uses):
three to five nodes, message loss and delay, partitions, leader changes, Bun
crashes and clocks running up to 1% apart. The invariant: at no instant do
two nodes hold the address with an unexpired lease or a live kernel lifetime.
This is the test that says the fencing is right, and it runs on every PR.

**Cluster (`make test-cluster`, in-process):** three nodes with the fake
address layer. The holder is killed, partitioned from the leader, made
leader and killed, and gracefully stopped; each time exactly one node ends up
holding, within the timings, and generations only go up.

**Gated Linux (`make test-linux`, a new `tests/failover_address.rs`):** three
network namespaces on a Linux bridge, each running a real Bun, and a fourth
as the client, curling the address ten times a second. A packet socket on the
bridge records every ARP reply. The test switches off the holder (its veth
goes down and its Bun is frozen with `SIGSTOP`, the nearest thing to pulling
the plug), then kills a Bun with `SIGKILL`, then partitions the leader. It
passes when the client's longest gap stays inside the budget and the bridge
never sees two MACs answer for the address in one window. IPv4 and IPv6 both.

**The appliance (QEMU lab, `image/lab/`):** three appliance VMs on one
bridge, the same switch-off with a hypervisor kill. It catches what the
namespaces can't: networkd, the real image's capabilities, the kernel's
lifetime timing on a slow machine. It runs on train PRs that touch the
address code, and in the gate (question 12).

**The exit test, on the Wyse lab:** three Wyses on the smart plugs from the
[power-cut plan](2026-11-18-plan-power-cut-endurance.md), a name with an A
record at the lab's public address, the router forwarding 80 and 443 to the
failover address, and `tls = "acme"` against Let's Encrypt production. A
client outside the LAN (a VPS, or a phone off Wi-Fi) fetches the name every
200 ms with certificate checks on. Switch off the holder's plug. It passes
when the client is answered again within the budget (question 4) with a
trusted certificate throughout, exactly one node holds the address after, and
the old node, back on, doesn't take it back. Three switch-offs, one of them
the leader. Its record goes in `docs/qualification/`.

**Soak coverage:** a `features/front-address.{toml,sh}` lane and
`soak_features/front_address.py`, on the [soak coverage plan](2026-12-05-plan-soak-coverage.md)'s
feature layer. The host prober curls the address once a second; after each
power fault on the holder the record gets the gap, and the gate fails on a
gap over the budget or two holders at once. It needs the soak VMs and the
host on one L2 segment, which the spike checks for the Studio's VMs. It's an
0.4.0 row, beside chunk D (ingress traffic), and it doesn't touch the core
files. The staged install gets one step: add an address, curl it, move it,
curl it again.

## The book and the manual

- **Book, chapter 3 ("Talking to Each Other")**, in the Wrapper section: a
  new part, "One address, one owner", after "Switching the proxy on". It
  starts with the router's port forward naming one node, walks through the
  three fences and why renewals aren't Raft writes, and shows the first
  `AF_PACKET` socket in the book. The Rust to teach on first use: building a
  fixed-layout frame in a `[u8; 42]` with `to_be_bytes`, `socket2`'s raw
  sockets and what makes them `unsafe` underneath, and the holder state
  machine as an `enum` whose `match` won't compile without a release path.
- **Book, chapter 2 ("Finding Friends")**: a paragraph in the leader section
  on leadership proofs gating leases, pointing to chapter 3.
- **Book, chapter 15a ("Becoming the Operating System")**: networkd and the
  address it didn't configure.
- **Manual, chapter 3 ("Networking and ingress")**: a new "An address that
  moves" section, replacing "put an L4 load balancer in front" as the only
  advice.
- **Manual, chapter 17 ("Bare metal")**: in "Take the tour", reach the
  podinfo route on the failover address and pull the holder's cord; in "What
  you need", pick an address outside the router's DHCP pool.
- **Manual, chapters 12 and 13**: `relish addresses` and the
  `[address.*]` and `[ingress] address_interface` reference.
- **Design doc** `ingress-wrapper.md`: §1 and §3.1 (listeners, the
  address), §7 (failure modes), §8 (the perimeter rule).
- `README.md`, `docs/README.md` and `features.toml`: a new row, Beta until a
  gate has exercised it.

## Work groups

Sizes, for one agent with tests first: **S** is a day or two, **M** is
several days and one or two PRs, **L** a week or more. Estimates, not
measurements.

| # | Group | Size | Depends on | Can run beside |
|---|---|---|---|---|
| 0 | **Spike** on a Linux VM and one Wyse: IPv4 lifetimes and how late the kernel removes an expired address; networkd and NetworkManager with a foreign address; a home router's and macOS's ARP cache after a gratuitous ARP; the Studio soak VMs' L2 | S | the decisions | ACME |
| 1 | **The record and the lease**: Raft entries, the state machine, the assigner, the renewal RPC behind `SharedProof`, the new-leader wait, the proptest model | M | 0 | 2 |
| 2 | **The node side**: the holder state machine, probe, add with lifetime, announce, remove, the startup sweep, the networkd check, the trait and its fake | M | 0 | 1 |
| 3 | **Graceful handover**: Bun stop, upgrade, OS rollout, unhealthy ingress, the drain window | S–M | 1, 2 | 4, 5 |
| 4 | **Config, commands and status**: `[address.*]`, `address_interface`, `relish addresses` and `move`, status, wtf, the API, the concept budget | M | 1 | 3, 5 |
| 5 | **Listener and perimeter**: the `[::]` listener, the per-address nftables rule | S | none | everything |
| 6 | **Gated tests**: the namespace test, the QEMU appliance lane | M | 2, 3 | 7 |
| 7 | **Soak lane and staged step** | M | 4, the soak feature layer | 6 |
| 8 | **The exit test** with ACME on the Wyses, and its record | S (plus lab time) | everything, and ACME | — |

The book and manual changes ride in each group's PR, not at the end. All in,
about three to four weeks of agent work, two with groups 1, 2 and 5 in
parallel.

## Risks

- **A router or client that ignores gratuitous ARP.** It keeps sending to
  the dead node's MAC until its cache entry expires, which can be minutes.
  MetalLB's documentation names the same risk and says modern Windows,
  macOS and Linux behave. The spike tries the maintainer's router; the
  manual names the symptom.
- **networkd removing the address.** Covered by the per-second check, but a
  removal between checks is a second of failed connections. The spike
  decides whether the drop-in is needed.
- **The kernel's lifetime check runs late.** If it lags by more than
  `MARGIN`, the second fence is weaker than the third assumes. The spike
  measures it on a Wyse; if it lags, `MARGIN` grows, and failover with it.
- **Slow leaders.** Renewals ride on leadership proofs. A leader with slow
  turns (#1707 in 0.2.7, #2565 in 0.3.5) delays renewals, and a holder whose
  renewals miss the 5 s lease drops the address with nobody dead. The soak
  lane counts moves with no fault behind them; any is a finding.
- **The address in the router's DHCP pool.** The commonest setup mistake.
  The probe refuses the grant and `relish wtf` names the MAC, but the manual
  has to say it first.
- **The lab's public reachability.** A home line behind carrier-grade NAT has
  no public IPv4 to forward (question 9).
- **The agent loop and the `watch` rule.** The holder task reads the leader
  and the directory; it must use `resolve_leader` and never hold two `watch`
  borrows.

## A rough order of events

0.3.6 ships around 15 December 2026, and 0.4.0's work starts after. Elapsed
time, not dates:

| Stage | What | Estimate |
|---|---|---|
| Before 0.3.6 ships | This plan and its decisions; nothing on the Studio while 0.3.6 gates | now |
| Spike | Group 0 on the laptop's Linux VM and one Wyse | 2–3 days |
| Core | Groups 1, 2 and 5 in parallel on `0-4-0/*` branches into `release-1-4-0` | about a week |
| Around it | Groups 3 and 4; group 6's namespace test as soon as 2 lands | about a week |
| Proof | Group 6's QEMU lane, group 7's soak lane in a Studio fast pass | 3–5 days |
| Exit test | Group 8 on the Wyses, once ACME issues against staging | 1–2 days, plus lab time |

About three to four weeks from the start, alongside ACME and the health
lifecycle ([#634](https://github.com/reliaburger/reliaburger/issues/634)).
The long pole is the spike's answers: if the kernel lifetime or networkd
misbehaves, group 2 grows.

## Found along the way

- #2109's body still says "Part of **0.4.1: the front door**", from before
  the swap, and lists cordoned and draining nodes, which 0.4.1 now brings.
- The ingress design doc's §1 suggests "BGP anycast" in front of the ingress
  nodes as if it were ready to hand.

This plan changes neither.

## What the maintainer must decide

1. **The mechanism.** Options: (a) a lease from the council, announced by
   Bun; (b) keepalived beside Bun; (c) VRRP inside Bun. *Recommendation:* (a).
   No new daemon, one source of truth for who holds what, and fencing a
   keepalived master can't have. It costs a few seconds of failover against
   VRRP's defaults.
2. **Where an address is declared.** Options: (a) an `[address.<name>]`
   table applied like apps and policies, listed by `relish addresses`;
   (b) `node.toml` on every ingress node, which must agree; (c) a
   `relish addresses add` command only. *Recommendation:* (a). It's a
   cluster fact, GitOps and the export carry it, and #662 extends the same
   table with a workload purpose.
3. **IPv6 in 0.4.0.** Options: (a) IPv4 and IPv6 both, with a `[::]`
   listener; (b) IPv4 now, IPv6 later. *Recommendation:* (a). The mechanism
   is the same shape and the extra code is the advertisement and the
   listener. The exit test runs on IPv4; the namespace test covers both.
4. **The timings, and the exit test's budget.** Options: (a) fixed constants:
   renew every 1 s, a 5 s lease, a 2 s margin, so about 8 to 10 s to move,
   with the exit test passing at 15 s; (b) shorter, 0.5 s / 2.5 s / 1 s, about
   4 to 5 s, but a slow leader turn then drops the address with nobody dead;
   (c) configurable. *Recommendation:* (a), fixed and not configurable, and
   revisit with the Wyse measurements. Every knob is a concept, and a wrong
   setting is a split brain.
5. **How many addresses.** Options: (a) several, up to eight, each held on
   its own, spread over nodes where possible; (b) exactly one in 0.4.0.
   *Recommendation:* (a). The assigner is the same, and two addresses in DNS
   are the cheapest way past one node's bandwidth.
6. **Does an address go back to a returning node?** Options: (a) no, it
   stays where it is (sticky); (b) a preferred node it returns to.
   *Recommendation:* (a). Every move breaks connections; moving back on
   purpose breaks them for nothing.
7. **Which nodes may hold one.** Options: (a) every node with ingress
   enabled on the address's segment; (b) plus a label selector per address.
   *Recommendation:* (a) in 0.4.0. Disabling ingress on a node already takes
   it out; add a selector when someone needs one.
8. **VPS floating addresses.** The positioning review's reader runs a few
   machines or VPSs, and most VPS networks ignore gratuitous ARP. Options:
   (a) out of 0.4.0: a follow-up issue for a takeover hook (an exec command,
   like keepalived's notify scripts, that calls the provider's API);
   (b) the hook in 0.4.0. *Recommendation:* (a). The exit test is bare metal,
   a hook carries provider credentials onto every node, and the record and
   the lease are what the hook would sit on. `relish wtf`'s reachability
   probe tells a VPS user the address isn't arriving.
9. **The exit test's public reachability, and the name.** Options: (a) the
   home router forwards 80 and 443 to the failover address, if the line has
   a public IPv4; (b) a small VPS forwarding both ports to the lab over
   WireGuard, for a line behind carrier-grade NAT (a forward to one address,
   not a load balancer, but one more box); (c) an AAAA record at an IPv6
   failover address, if the ISP's prefix is stable. And a name, for example a
   subdomain of reliaburger.com. *Recommendation:* (a) if the maintainer's
   line allows it, else (b), with a `lab.` subdomain whose record the
   maintainer controls.
10. **The handover drain.** Options: (a) up to 5 s for requests in flight,
    keep-alives closed, before releasing; (b) release at once.
    *Recommendation:* (a). It's the difference between a planned move
    dropping requests and not, and 5 s is small beside a reboot.
11. **What the address answers.** Options: (a) only the ingress ports, by an
    nftables rule per address; (b) whatever the node answers.
    *Recommendation:* (a). The address you put in DNS should expose the front
    door and nothing else.
12. **What gates the tag.** Options: (a) the Wyse exit test, run before the
    tag with its record, plus the QEMU appliance lane in the gate; (b) the
    QEMU lane alone, the Wyses beside it as for 0.3.0. *Recommendation:* (a).
    The headline is about real routers and real ARP caches, which QEMU
    doesn't have; the Wyse hardware lane
    ([#2656](https://github.com/reliaburger/reliaburger/issues/2656)) is
    0.4.1's, so this run is by hand from a run sheet.

## Decided

The maintainer decided on 9 December 2026, about 07:15 GMT: "All recommended, no public IP."

1. The mechanism: **(a)**, a lease from the council, announced by Bun.
2. Where an address is declared: **(a)**, an `[address.<name>]` table applied like apps and policies, listed by `relish addresses`.
3. IPv6 in 0.4.0: **(a)**, IPv4 and IPv6 both, with a `[::]` listener.
4. The timings: **(a)**, fixed constants: renew every 1 s, a 5 s lease, a 2 s margin. The exit test passes at 15 s.
5. How many addresses: **(a)**, several, up to eight, each held on its own.
6. A returning node: **(a)**, no; the address stays where it is.
7. Which nodes may hold one: **(a)**, every node with ingress enabled on the address's segment.
8. VPS floating addresses: **(a)**, out of 0.4.0; a follow-up issue for a takeover hook.
9. The exit test's public reachability: **(b)**. The line has no public IPv4, so a small VPS forwards 80 and 443 to the lab's failover address over WireGuard, under a `lab.` subdomain whose record the maintainer controls. The exit test's run sheet gains the VPS and the WireGuard tunnel, and an issue covers setting them up. The VPS provider and the subdomain are still to be chosen with the maintainer.
10. The handover drain: **(a)**, up to 5 s for requests in flight before releasing.
11. What the address answers: **(a)**, only the ingress ports, by an nftables rule per address.
12. What gates the tag: **(a)**, the Wyse exit test, run by hand before the tag with its record, plus the QEMU appliance lane in the gate.

### 13 December 2026

After the first implementation (#2945), measured in the in-process cluster
test: a graceful handover takes 2 to 3 s (the leader's next pass, the new
holder's next renewal, its probe), a crashed holder about 9 s, and a crashed
holder that was also the leader about 12 s. The maintainer accepted the 2 to
3 s handover for 0.4.0: the leader doesn't tell the new holder directly, as
"Taking the address" first had it. The three-namespace bridge test runs in a
throwaway Lima VM of its own, never in the shared `reliaburger-test` VM.

Also on 13 December: agents can't move or remove an address. The plan first
said an agent's `relish addresses move` would become a proposal, but the
[agent proposals design](archive/2026-11-08-design-agent-proposals.md) ("What an
agent may propose") covers changes to apps in one namespace, and leaves
platform changes to a person. An address is cluster-wide and touches no app,
so it's a platform change: an agent token, whatever its role, is refused
with the command to draft for its human, and no proposal kind is added in
0.4.0.

## Done when

The record, lease and node side are on `release-1-4-0` with their tests; the
namespace test, the QEMU lane and the soak lane pass; the Wyse exit test
passes with ACME and has its record; and #2109 closes with the 0.4.0 gate PR.

## Sources

- [#2109](https://github.com/reliaburger/reliaburger/issues/2109), the
  [0.4.0 milestone](https://github.com/reliaburger/reliaburger/milestone/13),
  [#662](https://github.com/reliaburger/reliaburger/issues/662),
  [#2106](https://github.com/reliaburger/reliaburger/issues/2106) and
  [#2656](https://github.com/reliaburger/reliaburger/issues/2656)
- [Roadmap](../roadmap.md), the 0.4.0 entry
- [Review: the 0.4.x releases](2026-11-19-review-0.4.x.md), gap 4 and S11
- [Certificate automation (ACME), F08](archive/2026-11-06-plan-f08-acme.md)
- [Moving running workloads](2026-10-09-plan-container-migration.md), "The network design S11 tests"
- [A release gate that exercises every feature it can](2026-12-05-plan-soak-coverage.md)
- [Power-cut endurance](2026-11-18-plan-power-cut-endurance.md)
- [Wrapper design](../design/ingress-wrapper.md) and
  [Mustard design](../design/gossip-mustard.md) (§5.2, §5.6)
- Code at `e2cd49f50`:
  [`src/wrapper/proxy.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/wrapper/proxy.rs) (`bind`),
  [`src/onion/lease.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/onion/lease.rs),
  [`src/council/proof.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/council/proof.rs),
  [`src/proposal/lease.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/proposal/lease.rs),
  [`src/mustard/config.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/mustard/config.rs),
  [`src/firewall/rules.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/firewall/rules.rs),
  [`src/config/node.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/config/node.rs) (`IngressSection`),
  [`image/mkosi.extra/usr/lib/systemd/network/80-wired.network`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/image/mkosi.extra/usr/lib/systemd/network/80-wired.network)
- [RFC 5798, VRRP version 3](https://datatracker.ietf.org/doc/html/rfc5798), §6.1
- [RFC 5227, IPv4 address conflict detection](https://datatracker.ietf.org/doc/html/rfc5227)
- [RFC 4861, Neighbor Discovery for IPv6](https://datatracker.ietf.org/doc/html/rfc4861), §7.2.6
- [MetalLB, layer 2 mode](https://metallb.universe.tf/concepts/layer2/)
- [kube-vip documentation](https://kube-vip.io/docs/)
- [keepalived](https://www.keepalived.org/)
- [ip-address(8)](https://man7.org/linux/man-pages/man8/ip-address.8.html), `valid_lft` and `nodad`
- [systemd.network(5)](https://www.freedesktop.org/software/systemd/man/latest/systemd.network.html), `KeepConfiguration=`
