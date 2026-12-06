# Plan: nodes whose address changes

Today a Reliaburger machine has to keep its IP address. The appliance manual
asks for "a DHCP reservation for each machine, so each keeps the same
address", and the Wyse lab pins every MAC in the router. Plenty of the people
we want, with a home router, a shop's ISP box or a lab switch nobody admins,
can't set a reservation, or don't know they should. Then the router reboots,
hands `wyse-2` a new lease, and `wyse-2` falls out of the cluster for good.

This plan makes a node keep working when its address changes. A machine is
known by its name, and the address is just where it lives today. It says what
already copes, what breaks, the order we'd build the fix in, the tests that
prove each step, and what it leaves out.

## What already copes

More than you'd think:

- **Gossip.** Mustard keys members by name. An `Alive` update at a strictly
  higher incarnation replaces the member's address (#2475,
  `src/mustard/membership.rs`), so a node that restarts on a new address
  and raises its incarnation reaches every peer without help.
- **Certificates.** Node leaves carry the advertised IP as a SAN, because
  strict clients connect by address (#1508). The renewal worker already asks
  for a new leaf when the leaf doesn't name the address the node advertises
  (`address_renewal_due` in `src/sesame/renewal_worker.rs`). A node that
  restarts on a new address gets a matching certificate on its next renewal
  tick.
- **Join seeds, by hand.** `cluster.join` takes `hostname:port` as well as
  IP literals (`resolve_join_seeds` in `src/bin/bun.rs`), so a hand-written
  Linux config with DNS names survives a renumbering already. Appliance
  seeds don't: `relish bare-metal` writes every other member's IP
  (`src/relish/bare_metal.rs`, `JoinSeed.members`).
- **Workloads across a Bun restart.** `KillMode=process` and instance
  adoption at startup (`src/cluster/orchestrate.rs`) keep containers running
  while Bun restarts, so "restart Bun" doesn't mean "restart the apps".

## What breaks

A review of this plan (6 December 2026) found more than the first draft
listed. In the order a renumbered node hits them:

1. **Seeds pin the address.** Every seed `relish bare-metal` writes sets
   `advertise: Some(node.address)` (`src/relish/bare_metal.rs`), so a rule
   that leaves an explicitly chosen address alone would never fire on a
   claimed appliance. The seed has to say whether the address was detected
   or pinned.
2. **The firewall drops the moved node.** Cluster ports accept only the
   IPs gossip knows (`collect_cluster_node_ips` in
   `src/bun/agent/status.rs`) plus `[security] bootstrap_peers`
   (`src/firewall/rules.rs`), and seeds set those to each machine's exact
   IP, with a CIDR only when `fleet.network` was given. Peers drop the
   moved node's gossip from its new address before any membership update
   can reach them. A restarted node also comes back at incarnation 1 and
   needs one `Stale` round trip to refute past its old value
   (`src/mustard/message.rs`), so that round trip has to get through.

3. **The appliance writes its address once.** `appliance prepare` detects the
   default-route address on first boot (`src/appliance/address.rs`) and
   writes it into `node.toml` as `[network] advertise_address`. Nothing reads
   it again. After a new lease, Bun binds and advertises an address the
   machine no longer has. The 26 September research (G3) promised a warning
   when DHCP changes it; no code gives one.
4. **Bun reads the address once.** Gossip binds to it, the API advertises it
   and the renewal worker names it, all at startup. A lease that changes
   while Bun runs leaves all three stale until something restarts it.
5. **Raft dials the address in the membership.** `CouncilNodeInfo` holds each
   voter's Raft RPC `addr`, and `TcpRaftNetworkFactory::new_client` dials
   exactly that (`src/council/network.rs`). It's durable state, so a voter
   that moved is unreachable to every other voter until the membership says
   otherwise. Lose a majority of voters' addresses at once and the council
   has no quorum, even though every machine is up.
6. **Everything else that stored an address.** The expected and previous
   council rosters on disk (`src/council/admission.rs`) are dialled for
   vouching and epoch checks; the Raft partition blocklist is keyed by
   `SocketAddr` (`src/council/network.rs`), so a moved node escapes its
   fence and a node that inherits the old IP is blocked; relish contexts
   hold node IPs (`src/relish/local_context.rs`), and so does the seed's
   `operator_cidrs` for the operator's laptop (`src/appliance/seed.rs`);
   Onion's remote backends carry `node_ip` (`src/onion/types.rs`).
7. **Everyone moves at once.** A router that reboots and forgets its leases
   renumbers the whole LAN. Then the gossip peers each node remembers are
   all wrong, and an IP-literal seed list points at nobody.

## The design

A node's name is its identity; its address is a fact it reports about
itself, and the cluster follows the report. Every step starts with failing
tests, one PR each.

### Step 0: prerequisites

Three changes that the rest stands on:

- **Raft checks who answered.** Today the dialler's verifier ignores the
  server name (`src/council/network.rs`), the RPC envelope carries no
  target id, and admission checks only the sender
  (`src/council/admission.rs`). That's fine while addresses never move. Once
  they can, a dial to a stale IP can reach a different node, and openraft's
  own docs name "the new address belongs to another node" as how
  `SetNodes` splits a brain. So the dialler refuses a peer whose
  certificate doesn't name the target's `CouncilNodeInfo.name`, with a test
  that dials node C at node B's stored address and gets a refusal, not a
  vote.
- **Seeds say "detected" or "pinned".** `relish bare-metal` writes
  detected by default and pinned only when the operator gives an address.
- **The firewall allows the LAN.** `bootstrap_peers` defaults to the
  detected LAN's CIDR rather than exact IPs, so a moved node's packets
  arrive. mTLS still decides who's a member; the firewall only decides who
  may knock.

### Step 1: the appliance re-detects its address on every boot

Before Bun starts, the appliance runs the same detection it ran on first
boot. If the address differs from `advertise_address`, it rewrites
`node.toml` atomically (`write_atomic`, as `prepare` does now), keeps the old
value in a comment line for whoever reads the file later, and prints one line
to the console and the journal: `address changed: 192.168.1.23 -> 192.168.1.41`.
A seed that names an address explicitly (`SeedConfig::advertise`) is left
alone: someone chose it.

Tests: unit tests on a pure function that takes the detected address and the
current config and returns the new config or `None` (unchanged, changed,
explicitly pinned, no address yet); a QEMU lab test that changes a node's
lease between two boots and checks the rewritten file.

This step alone turns "falls out for good" into "falls out until the next
reboot", and it's small enough to land first.

### Step 2: Bun restarts itself when the address changes

On appliance nodes, a watcher compares the default-route address with the
advertised one every 30 seconds. After two readings in a row that agree on a
new address (so a lease renewal that flaps for a moment doesn't bounce the
node), it runs step 1's rewrite and asks systemd to restart Bun. A restart
reuses every startup path we already test, and it raises the gossip
incarnation, which is what moves the address on every peer. Rebinding
gossip, the API and Raft live would touch every listener for a rare event;
we don't.

On plain Linux servers (`advertise_address` typed by hand) the watcher only
warns, once per change, through `relish status` and `wtf`. Those operators
chose a fixed address, and we don't overwrite their config.

Tests: the debounce as a pure state machine (stable, one odd reading, two
agreeing readings, back to the old address); the warning as a `wtf` finding
with a fixture; the restart in the QEMU lab.

### Step 3: the council follows the gossip address

The council reconciler (`reconcile_council_once` in `src/cluster/runtime.rs`)
gets one more duty. On the leader, for every member of the Raft membership,
compare `CouncilNodeInfo.addr` with the address gossip holds for the member
of the same name. When they differ, the gossip member is `Alive`, and its
address has been stable for one reconciler pass, write the new node info with
openraft's `ChangeMembers::SetNodes`.

openraft warns that `SetNodes` can split the brain if it's misused, because
it can rewrite the node set. We use it for one thing only: the same node id,
the same name, a new address. A guard refuses any `SetNodes` call that would
change a name, add an id or drop one, and that guard gets its own tests. The
voter set itself doesn't change, so there's no joint consensus to wait for.

The same pass refreshes the stored expected and previous council rosters
(`maintain_expected_council`), and the partition blocklist moves to node
names, so a fence follows a node, not an address. A test checks both after
a `SetNodes`.

When the leader itself moves, it restarts (step 2) and loses leadership. The
remaining voters elect a new leader among themselves, since they still have
each other's addresses, and the new leader writes the old leader's new
address on its next pass.

Tests: the decision as a pure function over (membership, gossip roster) with
proptest (never touches an id that gossip doesn't report `Alive`, never
changes a name, never changes the voter set); the `SetNodes` guard; a
`tests/suite/` cluster test that restarts one voter of three on a new port
and checks it's a voter again within a bounded time; the same with the
leader.

### Step 4: finding each other when everyone moved (parked)

Parked until a lab shows that whole-LAN renumbering really happens. Most
home routers hand a MAC its old address back; losing the lease table is
the rarer case. The design, for when it's needed:

The appliance already announces unclaimed machines over mDNS as
`_rb-unclaimed._tcp` (`src/appliance/claim.rs`). Claimed nodes would announce
a second service, `_rb-node._tcp`, carrying the node name and the cluster's
CA fingerprint, which is public, and nothing secret. When a node starts and
none of its remembered peers or configured seeds answer, it browses for
`_rb-node._tcp` with its own CA fingerprint and uses what it finds as gossip
seeds. Gossip, mTLS and the join rules decide whether a peer is real, so a
forged announcement can waste a dial and nothing more.

Once gossip has the new addresses, step 3 repairs the council. The edge case
is a council whose leader is gone and whose voters all moved: no voter can
reach a majority at its stored address, so no leader exists to write
`SetNodes`. Step 4 has to cover that too, with a rule each voter applies to its
own Raft network rather than the membership: dial a voter at the address
gossip reports for its name, and fall back to the stored address. Step 0's identity check is what makes
that safe. The first
leader elected that way writes the real addresses back.

Tests: the browse-and-filter as a pure function (wrong fingerprint, own name,
duplicates); the dial-address rule; a QEMU lab test that renumbers all three
nodes at once and checks the cluster heals with no human.

### Step 5: the docs and the book

- `docs/manual/17_appliance.md`: a DHCP reservation becomes a recommendation
  ("so `relish machines` shows stable addresses"), not a requirement, and a
  short section says what happens when an address changes.
- `docs/linux-servers.md`: hostnames in `cluster.join` and what the warning
  in step 2 means.
- relish contexts: `relish machines` (and step 4's mDNS when it lands)
  refreshes a context's `endpoint` and `other_endpoints` when they stop
  answering.
- `docs/design/agent-bun.md` and the gossip and council design docs: the
  address as a reported fact.
- The book: the "Finding Friends" chapter on incarnations and addresses, and
  "Becoming the Operating System" on what the appliance does at boot, in the
  same PRs as the code.

## Compatibility

Step 0's identity check changes no format, but a node without it would
accept the wrong peer, so that PR bumps `protocol` in `CURRENT` to keep old
nodes out. Steps 1, 2 and 5 change no wire or stored format. Step 3 writes an existing
Raft entry type. Step 4 adds an mDNS service and a dialling rule, which old
nodes ignore. If review finds that the dialling rule changes what a peer must
send, that PR bumps `protocol` in `CURRENT` (`src/compatibility.rs`), as the
pre-1.0 rule says.

## What this leaves out

- **Live rebinding without a restart.** A restart costs a few seconds of
  gossip suspicion on a rare event. We can revisit it if a soak says
  otherwise.
- **Public addresses and NAT.** A cluster on one LAN only. Reaching it from
  outside when the ISP changes the public address is a dynamic DNS job, and
  ingress already takes a hostname.
- **IPv6 privacy addresses.** Detection stays IPv4, as it is today.
- **Machines with several wired interfaces.** The default-route rule still
  picks; a node whose default route moves to another interface is treated as
  an address change, which is what its peers see anyway.

## Questions for the maintainer

Each has a default the plan assumes:

1. Which release? Default: a point release after 0.4.0 ("The front door"),
   as its own headline is elsewhere.
2. Steps 0–3 first, and step 4 only if a Wyse lab shows whole-LAN
   renumbering? Default: yes.
3. Should plain Linux servers (not appliances) rewrite their own config
   too, behind a `[network] follow_address = true` key? Default: no, a warning
   only.
