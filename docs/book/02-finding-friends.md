# Finding Friends

Your orchestrator runs on one machine. If that machine dies, everything dies with it. Your health checks keep containers alive on a single node, but they can't do anything about the node itself catching fire. You need more nodes.

This chapter turns Reliaburger from a single-node agent into a cluster. By the end, nodes will discover each other through a gossip protocol, elect a leader through Raft consensus, and distribute workloads across the cluster through a scheduler. It's the biggest architectural leap in the project.

We'll build three communication layers, each operating at a different scale:

1. **Mustard**: a gossip protocol based on SWIM, running on every node (up to 10,000). Handles membership discovery, failure detection, and metadata propagation.
2. **Raft**: consensus protocol running on a small council of 3–7 nodes. Handles leader election and replication of desired state (app specs, scheduling decisions).
3. **Hierarchical reporting tree**: worker nodes report runtime state to council members, who aggregate it for the leader. Keeps variable-size data off the gossip mesh.

Why three layers? Because a single protocol can't efficiently serve both 10,000 nodes and strong consistency. Gossip scales beautifully but gives you eventual consistency. Raft gives you strong consistency but only works with a handful of nodes. So we use gossip for the wide layer and Raft for the narrow one, then add the reporting tree to avoid bloating gossip messages with runtime state.

## Shared types

Before we write any protocol code, we need a shared vocabulary. The scheduler, gossip layer, and Raft module all talk about nodes, apps, and resources. If we let each module define its own types, we'll spend more time converting between them than doing useful work.

### Newtypes: NodeId vs InstanceId

In Chapter 1 we introduced `InstanceId`, a newtype wrapping `String` that identifies a container instance on a node. Now we need `NodeId` to identify nodes in the cluster. Both are strings underneath, but they mean completely different things. Rust's type system prevents us from accidentally passing one where the other is expected.

```rust
/// Unique identifier for a node in the cluster.
#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct NodeId(pub String);
```

Compare this to `InstanceId` from Chapter 1:

```rust
/// Unique identifier for a workload instance on this node.
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct InstanceId(pub String);
```

Same pattern, different derives. `NodeId` has `Ord` and `PartialOrd` because we'll need to sort nodes for deterministic council selection. It also has `Serialize` and `Deserialize` because node identities cross the wire in gossip messages and Raft entries. `InstanceId` doesn't need any of that: it lives entirely within a single node.

This is the `Newtype(pub Inner)` pattern. The `pub` on the inner field means callers can still access the raw string when they need to (for logging, display, serialisation). But they can't accidentally use a `NodeId` where an `InstanceId` is expected. The compiler catches it.

If you've used Go, you'd get something similar with `type NodeId string`, except Go's type aliases are structurally typed, so you can still pass a plain `string` where a `NodeId` is expected without a cast. Rust won't let you.

### AppId: namespace-qualified identity

Apps need identifiers too, but a bare name isn't enough. Two teams might both deploy an app called "web" in different namespaces. So `AppId` combines the name and namespace:

```rust
#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct AppId {
    pub name: String,
    pub namespace: String,
}
```

This is a struct rather than a newtype because identity comes from two fields, not one. We derive `Hash` and `Eq` so it can be used as a `HashMap` key, and `Ord` for deterministic iteration in `BTreeMap`.

### Resources: the currency of scheduling

The scheduler needs to reason about CPU, memory, and GPUs. We represent these as a single struct with saturating arithmetic:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Resources {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
    pub gpus: u32,
}
```

The key method is `fits()`:

```rust
impl Resources {
    pub fn fits(&self, required: &Resources) -> bool {
        self.cpu_millicores >= required.cpu_millicores
            && self.memory_bytes >= required.memory_bytes
            && self.gpus >= required.gpus
    }
}
```

All arithmetic is saturating (`saturating_sub` and `saturating_add`) because scheduling calculations should never overflow or underflow. If a node has 4000m of CPU and you subtract 5000m, you get 0, not a panic. This is a deliberate design choice: the scheduler should degrade gracefully under overcommit, not crash.

Why `Copy`? `Resources` is 20 bytes (two `u64`s and a `u32`). That's small enough to copy cheaply, and it makes the code much cleaner: no borrowing gymnastics when passing resource values around in scheduling calculations.

### NodeCapacity: what a node can offer

The scheduler doesn't just need to know what a node *has*. It needs to know what's *available*:

```rust
pub struct NodeCapacity {
    pub node_id: NodeId,
    pub address: SocketAddr,
    pub total: Resources,
    pub reserved: Resources,
    pub allocated: Resources,
    pub labels: BTreeMap<String, String>,
}

impl NodeCapacity {
    pub fn allocatable(&self) -> Resources {
        self.total
            .saturating_sub(&self.reserved)
            .saturating_sub(&self.allocated)
    }
}
```

`allocatable = total - reserved - allocated`. The `reserved` portion is for the OS and the Bun agent itself (you don't want the scheduler filling a node so completely that the agent can't function). The `allocated` portion tracks what's already been assigned to workloads. The difference is what's left for new placements.

Labels are stored in a `BTreeMap` rather than a `HashMap` because we need deterministic serialisation. When the scheduler evaluates placement constraints like `region = "us-east"`, it needs to iterate labels in a consistent order across all nodes.

Labels travel in each node's gossip extension, not in membership updates, and every node copies what it hears onto the sender's membership record. The snapshot the scheduler and `relish nodes` read, though, is only republished when a digest of the membership changes, and that digest held each member's id, state, incarnation and roles. The V02 soak restarted a node with a new label. It came back quickly enough that nobody suspected it, so its state and incarnation didn't move, the digest didn't move, and the new label never left the internal record: the app pinned to it could never be scheduled. The digest now includes labels and addresses. A snapshot is cheap; a change the scheduler can't see isn't.

Membership updates carry no labels, so what is a node's label map before the node itself has spoken? For a long time it was an empty map, and an empty map also means "this node has no labels". On 1 January 2027 a release check lost an app's data to that (#3454). A node had been off for over five minutes, long enough to be reaped. It came back, and as far as the logs let us tell, the leader heard of it from a third node first, so for a moment it listed the node with no labels. The app required one, so the scheduler concluded that the node no longer matched, gave up the app's home, and started it on another node with an empty volume.

In Go you might reach for a nil map, and hope every reader remembers to check. Rust lets the type say it:

```rust
pub enum NodeLabels {
    /// The node hasn't told us yet.
    Unheard,
    /// What the node said. Empty when it said it has none.
    Heard(BTreeMap<String, String>),
}
```

An `Option<BTreeMap<..>>` would hold the same two cases, but it invites `.unwrap_or_default()`, which turns "don't know" straight back into "none". `NodeLabels` has no `Default`, so every place that builds one has to say which it means, and changing the field's type made the compiler list every reader. Each then got its own answer to "what if we don't know?". Comparing with an app's `required` list gives `Matches`, `Differs` or `Unknown`. Only `Differs` moves anything that's already there; `Unknown` waits. A new replica goes only to a node known to match. The type can't tell who caused a `Differs`, though. If someone takes the label off the node itself, the scheduler sees the same mismatch as when the app's owner asks for other nodes, and the app still leaves its volume behind ([#3457](https://github.com/reliaburger/reliaburger/issues/3457)).

The test doesn't wait for the race. `a_placed_volume_app_stays_while_its_nodes_labels_are_unheard` hands a real gossip node a relayed update about `home`, before any datagram from `home`, and runs a scheduling pass over the result. That fails every time without the fix. On a real cluster the gap is short, and most returns miss it.

Gossip also has a limit on labels: 16 of them, 64 bytes a part, 512 bytes in all. The sender used to drop the rest in silence, which is the same mistake in slow motion, since the other nodes would never know. `NodeSection::validate` now refuses such a config when Bun starts. It also builds the largest probe a node with this name and these labels could send, with the longest leader name, a recovery id and a job summary, and refuses if its directory wouldn't fit.

"A snapshot is cheap" turned out to be true once, not on every datagram. `run` publishes after every probe tick *and* every received datagram, and each publish cloned every member (id, labels, resources) into a snapshot, cloned them again into a digest, sorted it, compared it, and then did all of that once more for the roster. An audit in 0.3.4 measured it (#2439): with five labels per member, a datagram that changed nothing cost 813 µs of the gossip task's time at 1,000 members and 12.8 ms at 10,000, on the one task that also has to answer probes within 200 ms. A node gets several datagrams a second.

The fix is a version counter on `MembershipTable`. Every method that changes something a snapshot shows bumps it: `apply_update` and `add_node` when they change a member, `suspect`, `declare_dead`, the reaps, `set_roles` when a flag actually flips, and two new narrow methods, `set_labels` and `acknowledge`, which replaced the places that reached into a record with `get_mut` on every datagram. `get_mut` itself still exists, and it bumps the version whatever the caller does with the reference: it can't know, so it has to assume a change. A spurious publish costs a snapshot; a missed one hides a change from the scheduler. `publish_membership` returns straight away when the version and the council roles (`watch::Receiver::has_changed`) are both where they were at the last publish. The digest comparison stays behind it, so a bump that changed nothing visible still publishes nothing. The same benchmark, `gossip_publish_after_datagram`, now reads about 210 ns per datagram at both sizes. `a_datagram_that_changes_nothing_takes_no_snapshot` took 100 snapshots for 50 datagrams before; `every_visible_change_still_publishes` checks an ACK that clears a suspicion, a relabel and new council roles still go out.

That made a datagram that changes nothing cheap. A datagram that changes *something* still paid the old price, and during a mass join nearly every datagram does: a join page is 64 `Sync` datagrams of eight new members each. Profiling a hollow fleet of a thousand nodes in one process (#1413) put two thirds of its gossip CPU in `publish_membership`, mostly in `membership_digest`, the sort, and `BTreeMap::clone` on each member's labels; and every publish then cost O(N) again in each subscriber, the council's membership filter, the report aggregator and the reconcilers. One node joining a cluster of N members did O(N²) work, and a fleet of N such nodes in one process did O(N³).

Three changes take that apart. First, the digest is gone. The table keeps two counters, `version` for the roster and `active_version` for the live members, and a change to a member that's down before and after (a dead node's incarnation, a reap) moves only the first. Equal counters mean equal views, so there's nothing left for a digest to catch, and `publish_membership` builds only the view whose counter moved. A property test, `equal_versions_mean_equal_views`, runs random histories of updates, joins, suspicions, deaths, reaps, relabels and role changes and checks, after every step, that an unchanged counter means an unchanged view, comparing against exactly the digest we deleted. Second, `run` paces its publishes, as the event loop section showed: a 64-datagram page now costs one publish instead of 64. `run_publishes_a_burst_of_changes_once_and_on_time` checks that 64 changes inside the interval publish nothing until it ends, and then everything at once. Pacing lives in `run`, not in `publish_membership`, so a test that drives a node step by step still sees every change at once. A benchmark, `gossip_join_page_publish`, delivers one 64-datagram join page to a node: publishing after every datagram costs 3.0 ms at 100 members, 24 ms at 1,000 and 370 ms at 10,000; paced, 0.13 ms, 0.54 ms and 4.6 ms. Third, the old value goes out of the channel before it's freed:

```rust
drop(tx.send_replace(self.membership.snapshot()));
```

`watch::Sender::send` stores the new value and drops the old one while it holds the channel's write lock, and dropping a thousand snapshots, each with its own `String` and `BTreeMap`, takes a while; every reader's `borrow()` waits for it. `send_replace` hands the old value back instead, so it's freed after the lock is released. The explicit `drop` just says that on purpose. The directory channel, which also cloned a map of every node per change, gets the same treatment: under `run` a change marks it dirty, and the paced publish sends it.

## The SWIM gossip protocol

Now for the interesting part. How do 10,000 nodes discover each other, detect failures, and propagate information — without a central registry?

The answer is SWIM: Scalable Weakly-consistent Infection-style Membership. The name is a mouthful, but the idea is elegant. Each node periodically pings a random peer. If the peer responds, great. If it doesn't, ask a few other nodes to try. If nobody can reach it, mark it suspect, and eventually declare it dead. Information about these state changes piggybacks on the ping/ack messages that are already flowing, so there's no extra network overhead.

### Node states

Every node in the cluster is in one of four states:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeState {
    Alive,
    Suspect,
    Dead,
    Left,
}
```

The transitions look like this:

```text
Alive ──> Suspect ──> Dead
  ▲          │
  └──────────┘  (refutation with higher incarnation)

Any ──> Left  (graceful departure)
```

`Alive` → `Suspect` happens when a node fails to respond to probes. `Suspect` → `Dead` happens after a timeout with no refutation. And `Suspect` → `Alive` happens when the suspected node hears about the suspicion and refutes it by bumping its incarnation number.

`Left` is special: it's a graceful departure. When a node shuts down cleanly, it announces "I'm leaving" and that overrides every opinion formed at or before that incarnation. Only the node itself, at a strictly higher incarnation, can take it back; we'll come to why that exception exists in "Coming back after maintenance".

### Incarnation numbers and conflict resolution

Here's the problem with distributed failure detection: information travels at the speed of gossip, and different nodes might have different views of the world at any given moment. Node A thinks Node B is alive. Node C thinks Node B is suspect. Who's right?

SWIM solves this with incarnation numbers. Each node maintains a monotonically increasing incarnation counter. When a node hears it's been suspected, it increments its incarnation and announces "I'm alive at incarnation N+1." The higher incarnation wins.

```rust
pub fn resolve_conflict(
    old_state: NodeState,
    old_incarnation: u64,
    new_state: NodeState,
    new_incarnation: u64,
) -> (NodeState, u64) {
    // Left outranks anything at or below its incarnation
    if new_state == NodeState::Left && new_incarnation >= old_incarnation {
        return (NodeState::Left, new_incarnation);
    }
    if old_state == NodeState::Left && old_incarnation >= new_incarnation {
        return (NodeState::Left, old_incarnation);
    }

    if new_incarnation > old_incarnation {
        (new_state, new_incarnation)
    } else if new_incarnation < old_incarnation {
        (old_state, old_incarnation)
    } else {
        // Equal incarnation: more severe state wins
        if new_state.dissemination_priority() >= old_state.dissemination_priority() {
            (new_state, new_incarnation)
        } else {
            (old_state, old_incarnation)
        }
    }
}
```

Three rules:
1. Higher incarnation always wins.
2. At equal incarnation, the more severe state wins (`Dead > Suspect > Alive`).
3. `Left` wins at an equal or higher incarnation: graceful departure outranks any opinion formed before it.

Rule 2 is important. If two updates arrive with the same incarnation (say, one marking a node Suspect and one marking it Alive), the Suspect update wins. This biases the protocol towards detecting failures rather than missing them. A false positive (marking a healthy node as suspect) is recoverable: the node just bumps its incarnation. A false negative (thinking a dead node is alive) isn't.

Incarnation and state are the whole conflict rule. Membership updates used to carry a `lamport` field too, which the code incremented locally but never merged from a received message or consulted when resolving a conflict. A counter that nobody compares isn't a Lamport clock, it's a misleading name, so we deleted it.

### The membership table

Each node maintains a local copy of every known member's state:

```rust
pub struct MembershipTable {
    members: HashMap<NodeId, NodeMembership>,
}
```

`NodeMembership` carries everything we know about a peer:

```rust
pub struct NodeMembership {
    pub node_id: NodeId,
    pub address: SocketAddr,
    pub state: NodeState,
    pub incarnation: u64,
    pub first_seen: Instant,
    pub last_ack: Instant,
    pub resources: Option<ResourceSummary>,
    pub labels: BTreeMap<String, String>,
    pub is_council: bool,
    pub is_leader: bool,
}
```

The table provides query methods that filter by state: `alive_members()`, `active_members()` (alive + suspect), `council_members()`, `leader()`. Each is a simple filter over the `HashMap`. Dead and left nodes stick around temporarily (so their state can be disseminated to nodes that haven't heard yet), then get cleaned up by `reap_dead()`.

One subtlety: when we receive a gossip update about a node we've never seen, we only add it if the state is `Alive`. We don't add unknown dead nodes. What would be the point? This prevents the table from accumulating records of nodes that died before we joined the cluster.

### Piggyback dissemination

SWIM doesn't use dedicated broadcast messages. Instead, membership updates piggyback on the PING/ACK messages that are already flowing. Each message carries up to `MAX_PIGGYBACK_UPDATES` (8) updates, 32 when they're failure news (more on that below), or fewer when they don't fit in the datagram (we'll get to that budget shortly), and each update is broadcast `3 * ceil(log2(cluster_size))` times, and at least 6, before it expires.

Why `ceil(log2(N))`? Because SWIM's mathematical properties guarantee that an update will reach every node within O(log N) protocol periods with high probability. The 3 is the SWIM paper's λ: every round spends a broadcast on both the PING and the ACK, and not every broadcast lands on a node that hasn't heard yet, so we pay a constant factor for headroom. The floor of 6 keeps an update alive while a young cluster is still tiny. For a 10,000-node cluster, `ceil(log2(N))` is 14, so each update goes out 42 times. Convergence still takes O(log N) rounds of 500 ms, a few seconds.

The dissemination queue prioritises failure-related updates:

```rust
impl NodeState {
    pub fn dissemination_priority(self) -> u8 {
        match self {
            NodeState::Dead | NodeState::Left => 3,
            NodeState::Suspect => 2,
            NodeState::Alive => 1,
        }
    }
}
```

Dead and suspect updates jump the queue. If the queue is full and we have to choose between telling people about a new join and telling them about a failure, the failure wins. Failure detection is time-sensitive; join announcements can wait.

There's one update that has to beat even a failure, and the first version got it wrong. When peers suspect *us*, we refute with "I'm alive at a higher incarnation", which is an `Alive`, priority 1. Picture a rack failure: forty Dead and Suspect rumours in the queue, eight going out per message, and somewhere behind them a healthy node's refutation. It waits five messages while its suspicion timer runs, and if the timer wins, a node that was never down gets declared dead and then has to fight its way back. So the queue now has a separate lane: `enqueue_urgent` marks the update, and the ordering puts the urgent flag before everything else:

```rust
impl Ord for QueuedUpdate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.urgent
            .cmp(&other.urgent)
            .then_with(|| /* state priority */)
            .then_with(|| /* remaining broadcasts */)
    }
}
```

`bool` implements `Ord` with `false < true`, and `BinaryHeap` pops the *largest* element, so `true` comes out first. `then_with` only runs its closure when the comparison so far is `Equal`, which is how you chain tie-breakers without nested `if`s.

That lane was first called `enqueue_refutation`, and only the refuting node used it. An audit in 0.3.4 asked what happens one hop later (#2441). A peer that hears the refutation re-queues "h Alive at 2" with plain `enqueue`, at priority 1, behind its own backlog. After 100 of 1,000 nodes die together, that backlog is 100 `Dead` rumours with 30 broadcasts each: 3,000 sends at eight per datagram, over a minute. So the refutation travelled only as fast as h itself could ping, about five peers a second, while every other node's five-second suspicion timer ran. A seeded simulation in `tests/gossip_10k.rs`, `a_refutation_outruns_a_correlated_failures_backlog`, shows it: 300 nodes, 30 dead, and after 20 rounds (ten seconds) only 29 survivors had heard the refutation.

The fix ranks an `Alive` that overturns a failure the same at every hop. `handle_message` checks the member's state before applying the update, and when it goes from `Suspect`, `Dead` or `Left` to `Alive`, it re-queues with `enqueue_urgent`, hence the rename. The simulation then turned up a second, quieter hole. The peers that hear the refutation *from h itself* never re-queued it at all: `add_node` registers the sender first and already raises its incarnation and state, so by the time the same `Alive` is read from the piggyback list there's nothing left to change, and a change is what triggers a re-queue. Those peers now notice that the sender was down or suspect to them at a lower incarnation and queue its `Alive` as urgent too. A plain join, an unknown node turning up `Alive`, stays at normal priority, or a mass join would starve failure news. The same simulation now finishes inside the ten-round budget for three seeds. One more small change: a node probing a target it already holds `Suspect` now says so in the PING, as its ACKs already did, so the target hears the claim from its suspecter and refutes straight away.

The other half is superseding. The queue used to happily send `n1 Suspect@5` after it already held `n1 Alive@6`: both went out, the stale one first because Suspect outranks Alive, and every receiver discarded it after spending datagram space on it. Now the queue keeps the best-ranked update it holds for each node (incarnation first, then state, the same order `resolve_conflict` uses) in a `HashMap`. An update that ranks below what's held is never queued, and an older entry that's still in the heap is thrown away when it's popped rather than sent. Why not remove it from the heap straight away? Because a binary heap can't find an element without scanning all of it, and on a 10,000-member cluster's first dissemination that's 10,000 scans of 10,000 entries. Marking stale and skipping later costs one hash lookup.

### A bigger budget for bad news

The 1,000-node runs in "A thousand nodes in one process" below left one question open: when a tenth of the fleet stopped at once, the council took about a minute to stop listing those nodes as alive. The suspect was this queue. A hundred dead nodes means a hundred `Dead` rumours on every survivor, thirty sends each, through eight slots a datagram. In December we measured it before changing anything (#2605).

Measuring needed two things the code didn't have. The first is counters in the queue: how long a failure rumour waits for its first send, how many sends it gets, and how full each datagram leaves. They live in `GossipStats`, next to the counters `relish status` already reads, as atomics the gossip task bumps without a lock. The wait comes from a timestamp each queued update now carries:

```rust
let first_wait =
    (!entry.sent).then(|| now.saturating_duration_since(entry.enqueued_at));
self.stats.record_rumour_sent(class, first_wait);
```

`bool::then` turns a `bool` into an `Option`: `Some` of the closure's result when it's `true`, `None` when it's `false`, and the closure only runs in the first case. So only a rumour's first send records a wait. The second thing is a timeline in the hollow-node harness: for every stopped node, when some survivor first holds it suspect, when one first holds it dead, when half and then all of them hold it down, and when the council does. A thread of its own reads every hollow node's roster watch twice a second, so the scan doesn't steal time from the fleet's runtime.

The minute didn't come back. On a 12-core laptop the council listed all hundred down in 13.7 s and 16.8 s, and in 16.3 s with six CPU spinners pushing the load average to 20. Those runs are on newer code than the ones that took a minute, and the record (`docs/qualification/2026-12-12-gossip-1000-rumour-queue.md`) says what that does and doesn't tell us. But the timeline showed where the 14 to 17 seconds went. Stopping a hundred nodes took the harness a second. Some survivor suspected each of them within 1.6 s at the median and 4.8 s at worst: probes are quick. The rest was spreading the news. Half the fleet held a typical node down by about 5 s, the council saw the last of them after 14 to 17 s, and twenty seconds in, most of the hundred still weren't held down by every survivor.

The counters said the queue wasn't slow, it was crowded. A failure rumour waited about 0.1 s for its first send, so nothing was stuck behind anything. But every datagram left full, eight of eight, with about 1,100 updates still queued (most of them the mass join's `Alive` rumours, still spending their thirty sends minutes later, behind the failures). The ordering is why a short wait and slow news go together. Among updates of equal priority the one with the most broadcasts left goes first, which deals sends out round-robin. A node holding a hundred fresh failure rumours and sending about 36 slots a second gives each of them a send every three seconds, and news that has to double ten times to reach 1,000 nodes takes ten of those steps.

A deterministic simulation in `tests/gossip_10k.rs`, `rounds_until_a_correlated_failure_is_known`, takes the CPU out of it. Every node knows every other, one survivor per dead node has just suspected it, and each round every survivor pings a random one and gets an ACK back. At 1,000 nodes, news of one failure reached every survivor in 7 to 9 rounds, of ten failures in 10 or 11, and of a hundred in 77 to 88. Once the failures outnumber the slots, ten times the failures cost ten times the rounds.

So failure news gets a bigger budget. Updates that are failure rumours (`Suspect`, `Dead`, `Left`) or urgent refutations may fill up to `MAX_FAILURE_PIGGYBACK_UPDATES` (32) slots; ordinary updates still stop at eight:

```rust
let failure_count =
    max_count.saturating_add(MAX_FAILURE_PIGGYBACK_UPDATES - MAX_PIGGYBACK_UPDATES);
while selected.len() < failure_count {
    let Some(mut entry) = self.queue.pop() else { break };
    let class = rumour_class(entry.update.state);
    if class.is_none() && !entry.urgent && selected.len() >= max_count {
        self.queue.push(entry);
        break;
    }
    // ... the byte budget and the broadcast count, as before
}
```

The heap already hands out urgent updates and failure rumours before anything else, so the first ordinary update past the ordinary count ends the datagram. A slot the caller keeps back (`probe_message` keeps one for its claim about the peer) comes off both counts. `saturating_add` stops at `usize::MAX` instead of overflowing: a plain `+` panics on overflow in a debug build and wraps round in a release one, and neither is what a caller passing a huge count means. The byte budget still decides how many really fit: with 63-byte names, IPv6 addresses and a full label set it can still be one, and with the hollow fleet's short names it's about 27. Why 32 and not more? A datagram's update list starts with its length as a varint, one byte up to 127 entries, so anything under 128 keeps the size arithmetic from earlier in this chapter exact. And why only failure news? Because a mass join queues a thousand `Alive` rumours on every node, and they'd fill every datagram to the byte limit for minutes. Failures are rare and urgent; joins can wait, as they always could.

Why not send each rumour fewer than thirty times instead? Because the resends aren't what crowds the queue. Fresh rumours already go first; the trouble is that a hundred of them arrive at once.

The same simulation now spreads a hundred failures in 21 to 24 rounds, and `a_correlated_failure_reaches_every_survivor_within_twelve_rounds` checks 30 of 300 in at most twelve (it took 20 to 24 before). In the hollow fleet, datagrams carried about 26 updates on average during the failure, the council listed all hundred down in 6.6 to 7.7 s instead of 14 to 17 s, every survivor held every one of them down within 11 to 12 s, and the fleet's CPU didn't go up.

On the quieter Mac Studio, with the change on the 0.4.0 train, two runs took 6.7 s and 12.2 s, where the same train without it took 26.9 s ([the record](../qualification/2026-12-16-hollow-nodes-2605-studio.md)). The 12.2 s was one straggler: 99 of the 100 were listed down within 6 s.

### The queue that had no ceiling, and the ceiling that was wrong

`enqueue` pushed unconditionally. `select_updates` drains at most eight per outgoing message. Nothing reconciled those two rates, so a node under churn (or one being fed replayed updates) could grow that heap without limit.

The obvious fix is a cap, and the obvious cap is a number. We picked 4096, wrote "comfortably above any real cluster's steady state" in the comment, truncated the excess by priority, and shipped it with tests that passed.

CI disagreed:

```
thread 'one_node_handles_10k_member_protocol_state' panicked at tests/gossip_10k.rs:87:9:
updates expired before first broadcast
```

Read the comment again. "Any real cluster's steady state": the mistake is sitting in that phrase. A 10,000-member cluster's first dissemination is *one update per member*: ten thousand entries, every one of which has to go out at least once. That isn't churn, it isn't an anomaly, it's a node joining and learning who else exists. Our cap threw away six thousand of them, and the queue that was supposed to be a memory fix became a correctness bug for exactly the clusters we most wanted to support.

So what actually bounds this? Not a number we choose: a property of the data. At most one update matters per node, because a newer incarnation supersedes an older one. Coalesce on node id and the queue is bounded by the number of distinct nodes, which the cluster's membership bounds in turn. No magic constant, and nothing legitimate discarded:

```rust
let threshold = cluster_size.saturating_mul(2).max(MIN_COMPACT_THRESHOLD);
if self.queue.len() > threshold {
    self.compact();   // coalesce per node; never truncate
}
```

The threshold that remains isn't a ceiling on what we keep, only a trigger for *when* to tidy, and it scales with the cluster, so a big cluster tidies later rather than constantly. There's still a `HARD_CAP` of 65,536 far above any plausible membership, but it exists for updates about ids that aren't members at all, and it logs what it drops. A queue forced to discard real updates is an incident; it shouldn't look like routine housekeeping.

Two things worth taking from this. First: when you bound a queue, ask what the data's own structure says the bound should be before reaching for a number. Constants encode an assumption about scale, and assumptions about scale are wrong at the edges — which is where scale problems live.

Second, and more uncomfortable: the unit tests passed. Of course they did, we wrote them to check the cap held, and it held beautifully. The test that caught this drives ten thousand real members through a real protocol state machine, and for a long time we `#[ignore]`d it on the assumption that it took minutes, then paid for a 21-minute release build in CI to run it. When we finally timed it, it took about a second in a debug build. It's now an ordinary test in `make test`. Measure before you assume a test is expensive. A local run that skips the expensive tests is a *fast* signal, not a complete one, and it's worth knowing which of your gates you've actually passed before you push.

### Message types

Every gossip message is a single UDP datagram, kept under 1400 bytes to avoid IP fragmentation:

```rust
pub struct GossipMessage {
    pub version: u8,
    pub sender: NodeId,
    pub incarnation: u64,
    pub hmac: [u8; 32],
    pub payload: GossipPayload,
}

pub enum GossipPayload {
    Ping { updates: Vec<MembershipUpdate> },
    PingReq { target: NodeId, requester: NodeId, updates: Vec<MembershipUpdate> },
    Ack { updates: Vec<MembershipUpdate> },
}
```

Three message types, each carrying piggybacked updates. `Ping` is a direct probe. `PingReq` asks a third party to probe on your behalf (the indirect probe). `Ack` is the response. That was the entire protocol vocabulary until a test found a hole in it; later in this chapter we add a fourth, `Sync`, for anti-entropy.

The `hmac` field is zeroed out for now. Phase 4 will fill it in with HMAC-SHA256 computed from the node's mTLS certificate, so nodes can verify that gossip messages are authentic. The field exists from day one so the message format doesn't change later.

## The transport layer

We have the data structures. Now we need a way to send messages between nodes.

The core idea: define a trait for "something that can send and receive gossip messages", then provide two implementations. The real one sends UDP datagrams across the network. The test one routes messages between nodes in the same process. Same interface, completely different plumbing underneath. If you've used Go's interfaces or C++'s virtual classes, this is the same pattern, except Rust checks it at compile time, not runtime.

### The MustardTransport trait

```rust
pub trait MustardTransport: Send + Sync {
    fn send(
        &self,
        target: SocketAddr,
        message: &GossipMessage,
    ) -> impl std::future::Future<Output = Result<(), MustardError>> + Send;

    fn recv(&self)
    -> impl std::future::Future<Output = Option<(SocketAddr, GossipMessage)>> + Send;
}
```

Two methods: `send` a message to an address, `recv` the next inbound message. That's all.

The return types look unusual if you're coming from Go or Python. Instead of `async fn send(...)`, we write `fn send(...) -> impl Future<...> + Send`. This is called Return Position Impl Trait in Traits (RPITit), and it landed in Rust edition 2024. Before this, you needed the `async_trait` crate, which heap-allocated every returned future by wrapping it in a `Box<dyn Future>`. RPITit avoids that allocation entirely: the compiler knows the concrete future type at compile time and can inline it.

The `Send + Sync` bound on the trait itself means any transport can be shared across async tasks. `Send` means it can move between threads. `Sync` means multiple threads can hold references to it simultaneously. These bounds are the backbone of Rust's thread safety story: the compiler won't let you share something across threads unless the type proves it's safe.

### InMemoryTransport: the test double

We don't want our gossip tests touching the network. They'd be slow, flaky, and impossible to control. Instead, we build an in-memory network that routes messages between nodes in the same process:

```rust
pub struct InMemoryNetwork {
    inner: Arc<Mutex<NetworkInner>>,
}

struct NetworkInner {
    inboxes: HashMap<SocketAddr, mpsc::Sender<(SocketAddr, GossipMessage)>>,
    partitions: Vec<(SocketAddr, SocketAddr)>,
}
```

Each node registers with the network and gets a mailbox (an `mpsc::Sender`). When node A sends to node B, the network looks up B's mailbox and drops the message in. If there's a partition between A and B, the message is silently dropped, exactly what a real network partition looks like from the sender's perspective.

The `Arc<Mutex<...>>` pattern is worth understanding. `Arc` is Rust's atomically reference-counted pointer; it's how you share ownership across multiple async tasks. `Mutex` (from tokio, not std) guards the inner state so only one task accesses it at a time. If you've used Go's `sync.Mutex`, it's the same idea, except Rust enforces it at compile time: you literally cannot access the inner data without holding the lock.

Why `tokio::sync::Mutex` and not `std::sync::Mutex`? Because `std::sync::Mutex` blocks the OS thread while waiting for the lock. In an async runtime, that blocks the entire executor thread, starving other tasks. Tokio's mutex yields to the runtime while waiting, so other tasks can make progress. This is a footgun that catches every Rust async beginner at least once.

### Partition injection for chaos testing

The `InMemoryNetwork` supports injecting partitions:

```rust
pub async fn partition(&self, a: SocketAddr, b: SocketAddr) {
    let mut inner = self.inner.lock().await;
    inner.partitions.push((a, b));
    inner.partitions.push((b, a));
}

pub async fn heal(&self) {
    let mut inner = self.inner.lock().await;
    inner.partitions.clear();
}
```

Bidirectional by default. Call `partition(a, b)` and neither node can reach the other. Call `heal()` to restore connectivity. This will become essential in the chaos tests we write later.

### When the port is taken by your own child

The real transport, `UdpMustardTransport`, binds one UDP socket and uses it for both directions. Binding can fail, and for a long time it failed with a `SendFailed` whose message said "failed to bind". That read oddly, and worse, it threw away the operating system's error, so a caller couldn't tell a taken port from any other failure. Now there's a variant of its own:

```rust
#[error("failed to bind UDP socket on {addr}: {error}")]
BindFailed {
    addr: std::net::SocketAddr,
    error: std::io::Error,
},
```

Why `error` and not the more obvious `source`? `thiserror` treats a field named `source` specially: it becomes what the standard `Error::source()` method returns, the way Go's `errors.Unwrap` walks a wrapped error. Our message already prints the OS error, so anything that walks the chain, like `anyhow`'s `{:#}`, would print it twice. The project's rule is to print a cause or return it, never both (#2577), and a test scans every error type for it. The variant keeps the `std::io::Error` all the same, so the cluster runtime can read its `ErrorKind` when it wraps this up: a taken gossip port comes out as `AddrInUse`, as a taken Raft port already did.

Who needed that? Our own test fixtures ([#2597](https://github.com/reliaburger/reliaburger/issues/2597)). A fixture leases a block of four ports, checks each is free by binding it and closing it again, and starts a node on them a moment later. On the Mac Studio, that node now and then found its gossip port taken, although nothing on the host bound it. The culprit was our own process. Linux creates a socket and marks it close-on-exec in one step (`SOCK_CLOEXEC`). macOS can't: Rust's standard library calls `socket()` and then sets the flag. A child that another thread spawns in between inherits the socket, keeps it across `exec`, and holds the port until it exits. In a test process, the node already running spawns `buildah --version` as its report worker starts, right when the next node's lease runs its check. A small program that spawns on one thread while another binds, closes and binds again saw the second bind fail with `EADDRINUSE` 459 times in 50,000 tries when it spawned `/usr/bin/true`, and 2,756 times when it spawned a program that doesn't exist, which is what `buildah` is on a Mac. Without the spawning thread it never failed.

You can't stop another thread spawning, so the failover fixture copes with it instead. If a node's first start fails with `AddrInUse` and the test hasn't read the node's ports yet, the fixture leases a fresh block and starts again. A node whose address the test has already handed to a peer keeps its block and fails as before.

## The SWIM probe cycle

With the transport in hand, we can now build the actual protocol driver: `MustardNode`.

### MustardNode: the protocol engine

```rust
pub struct MustardNode<T: MustardTransport> {
    pub node_id: NodeId,
    pub address: SocketAddr,
    pub incarnation: u64,
    pub membership: MembershipTable,
    pub dissemination: DisseminationQueue,
    pub config: GossipConfig,
    transport: T,
}
```

The generic parameter `T: MustardTransport` means we can construct a `MustardNode<InMemoryTransport>` for testing and a `MustardNode<UdpTransport>` for production, using the exact same protocol code. The transport is the only thing that changes.

If you're coming from Go, this is like defining a struct with an interface field, except Rust monomorphises it: the compiler generates specialised code for each concrete transport type. No virtual dispatch, no heap allocation for the trait object. In a gossip protocol running thousands of cycles per second, that matters.

### The event loop

The main loop uses `tokio::select!` to multiplex between three events:

```rust
pub async fn run(&mut self, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval(self.config.protocol_interval);

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = interval.tick() => {
                self.run_one_cycle().await;
            }
            msg = self.transport.recv() => {
                if let Some((from, message)) = msg {
                    self.handle_message(from, message).await;
                }
            }
        }
    }
}
```

`tokio::select!` is Rust's answer to Go's `select {}`. It waits for whichever event fires first: the shutdown signal, the next protocol interval tick, or an incoming message. Unlike Go's `select`, Tokio's version cancels the other futures when one completes: no leaked goroutines.

The `CancellationToken` pattern is how we do graceful shutdown. Every long-lived task gets a token. When the parent calls `cancel()`, all tasks break out of their loops and clean up. It's cleaner than the `done := make(chan struct{})` pattern in Go because it composes: child tasks can create child tokens that cancel when the parent does.

A fourth branch arrived with #1413, when a hollow fleet of a thousand nodes showed what publishing after every datagram costs during a mass join (the version counter above made a datagram that changed *nothing* cheap; one that changes something still costs a snapshot). `run` now publishes at most once per `PUBLISH_INTERVAL`, 200 ms, and a change that arrives sooner waits for a timer:

```rust
            msg = self.transport.recv() => {
                if let Some((from, message)) = msg {
                    self.handle_message(from, message).await;
                }
            }
            () = sleep_until_due(publish_due) => {}
        }
        publish_due = self.publish_paced(tokio::time::Instant::now());
```

`sleep_until_due` sleeps until the deadline, or, given `None`, never wakes: its `None` arm awaits `std::future::pending()`, a future that is never ready. That's how you switch a `select!` branch off without writing two loops. After whichever branch won, `publish_paced` either publishes and returns `None`, or returns the moment the next publish is allowed, which the next turn of the loop sleeps towards. We'll come back to why it matters when we get to the join sync.

### A single probe cycle

Each protocol interval, the node runs one probe cycle:

1. **Promote expired suspects.** Any node that's been suspected longer than `suspicion_timeout` without refuting gets declared dead.

2. **Pick a random target.** Select one alive or suspect peer at random (not ourselves). Random target selection is what gives SWIM its scalability: every node does O(1) work per interval regardless of cluster size.

3. **Send a PING.** The PING carries piggybacked membership updates from the dissemination queue.

4. **Wait for ACK.** If the target responds within `probe_timeout`, we're done. While waiting, we keep processing incoming messages, including PINGs from other nodes that need responses.

5. **Indirect probing.** If no direct ACK arrives, we send PING-REQ to a few random relay nodes, asking them to probe the target on our behalf. This distinguishes "the target is down" from "the network between us and the target is down."

6. **Mark as suspect.** We wait one more `probe_timeout` for a relayed ACK, or a late direct one. If nothing arrives, the target becomes suspect and a Suspect update is enqueued for dissemination.

That second wait happens even when there's no relay to ask. We first skipped it in that case, which sounds harmless until you picture a three-node cluster that has just lost a member. The lost member is the only possible relay, so the leader has none, and a single ACK that took more than 200 ms on a busy CI runner was enough to make it suspect its one healthy follower. Nothing broke, since the follower refuted the suspicion a moment later. But for that moment the leader's fault-safety rail counted two of its three voters as gone. Waiting both windows every time costs at most 200 ms of detection, and only in a cluster too small to have a relay.

### Handling incoming messages

When a message arrives, we process it in three stages:

**First,** register the sender. If this is a node we've never seen, add it to our membership table and enqueue an Alive update for dissemination. This is how new nodes propagate through the cluster: each direct contact generates a dissemination update that ripples outward through subsequent PING/ACK exchanges.

**Second,** apply piggybacked updates. Each update goes through the incarnation-based conflict resolution we defined earlier. If a piggybacked update says *we* are suspected, we refute it immediately by bumping our incarnation and enqueuing an Alive update.

**Third,** handle the message type:
- **PING:** reply with ACK, piggybacking our own queued updates.
- **PING-REQ:** probe the specified target on behalf of the requester.
- **ACK:** update the sender's last-ack timestamp.

### Refutation

When a node discovers it's been suspected, it needs to act fast:

```rust
fn refute(&mut self) {
    self.incarnation += 1;
    self.dissemination.enqueue(
        MembershipUpdate {
            node_id: self.node_id.clone(),
            address: self.address,
            state: NodeState::Alive,
            incarnation: self.incarnation,
            ..
        },
        self.membership.len(),
    );
}
```

Bump incarnation, then broadcast "I'm alive at a higher incarnation." Since higher incarnations always win in conflict resolution, this overrides the Suspect update across the entire cluster. Today the refutation goes through `enqueue_urgent`, so it rides the very next outgoing message whatever else is queued. (The listing above is the first version, which used plain `enqueue` and, as we saw in the dissemination section, could queue the refutation behind a backlog of other nodes' failures.)

The refutation jumps past the claim, `max(own, offending) + 1`, so a node that restarted at 1 while its peers hold it `Dead` at 50 wins in one step. The claim's incarnation comes straight off the wire, though, and an audit in 0.3.4 asked what a claim at `u64::MAX` does to that `+ 1` (#2395). In C an unsigned overflow silently wraps. Rust is stricter, and also less uniform than you might expect: a debug or test build checks every `+` and panics on overflow ("attempt to add with overflow"), while a release build, by default, skips the check and wraps. So the same claim killed the gossip task in our tests and, in production, wrapped the node's incarnation to 0, a refutation that loses to the claim everywhere. Neither is acceptable from one datagram.

The fix has two halves. Nothing real comes near half of `u64`'s range, so `handle_message` drops any incarnation above `MAX_INCARNATION` (`u64::MAX / 2`) before it's applied: the datagram's own, each update's, a `Stale` answer's and a floor's. And the arithmetic says what it means:

```rust
self.incarnation = self
    .incarnation
    .max(offending_incarnation)
    .saturating_add(1)
    .min(MAX_INCARNATION);
```

`saturating_add` clamps at the type's maximum instead of overflowing, in debug and release alike; `checked_add` is its sibling that returns `None` on overflow when you want to refuse instead. The `.min` keeps our own incarnation inside the range our peers accept. `a_claim_at_the_highest_incarnation_does_not_wrap_ours` panicked before the fix; `a_claim_at_the_ceiling_saturates_instead_of_wrapping` and `a_datagram_a_stale_answer_and_a_floor_above_the_ceiling_are_dropped` cover the rest.

A node only refutes a claim at or above its own incarnation. A `Suspect` at a lower one has already lost to the node's own record, since the higher incarnation wins, so refuting it would raise the incarnation and spread an `Alive` for nothing; a delayed or repeated rumour used to do exactly that. `a_claim_below_our_incarnation_is_not_refuted` checks `Suspect`, `Dead` and `Left` below the incarnation, and a `Suspect` at it.

### Three holes in the probe cycle

An audit of the gossip layer in 0.2.1 found three ways a healthy node could still be declared dead, all under exactly the conditions where a cluster is already busy.

**Datagrams that were too big.** The transport refuses anything over 1,400 bytes, and every caller threw that error away with `let _ =`. Was anything ever that big? Do the arithmetic. A PING carries a header (sender name, incarnation, HMAC), eight piggybacked updates chosen *by count*, and since Phase 12 the sender's directory extension: its endpoints, the leader hint, a recovery claim and up to 512 bytes of labels. With 63-byte node names (the longest a DNS label can be), IPv6 addresses and a full label set, the extension alone is about 1,100 bytes and eight updates are another 840. The node's ACKs would be refused, silently, the moment its queue held enough updates; its peers would suspect it during exactly the churn that filled the queue. No test caught it, because the only worst-case size test was for `Sync`, which carries no extension.

The fix is to choose updates by bytes, not by count. A probe is now built in order: header, then the extension, then updates until the next one doesn't fit:

```rust
let mut message = GossipMessage::new(self.node_id.clone(), self.incarnation, payload);
let room = match self.local_extension() {
    // Left off if it alone can't fit; returns the bytes still free.
    Some(extension) => message.attach_extension(extension),
    None => message.piggyback_room(), // 1,400 minus what's encoded so far
};
let updates = self.dissemination.select_updates_within(room, MAX_PIGGYBACK_UPDATES);
*message.payload.updates_mut() = updates;
```

(The real `probe_message` also puts our claim about the peer first, as we'll see in "Coming back after maintenance".) `piggyback_room` measures the message with `postcard::experimental::serialized_size` rather than adding up constants, so when a later release adds a field to the header or the extension, the budget shrinks by itself. An update that doesn't fit stays queued with its broadcast count untouched; selection stops there rather than skipping ahead, so priority order holds across messages. In the very worst case a PING still carries one update and a PING-REQ may carry none. That's fine: anti-entropy sends no extension and makes up the difference. And a send that does fail is now counted and logged, at most once every ten seconds with a count of what it held back, so a node that can't get its datagrams out says so.

**Replays.** Gossip has been HMAC-signed since Phase 4, but authentication stops forgery, not replay. "Coming back after maintenance" below deals with one replay, a stale `Left`. The audit found two more: `add_node` moved a known member to the UDP source address of *any* validly signed datagram from it, and directory fields were last-write-wins. So an attacker on the LAN could capture one of n2's PINGs and replay it from its own IP: everyone records n2 at the attacker's address, probes go there, and n2 is declared dead. Replay an old extension instead and n2's recovery epoch rolls back.

The fix is a sequence number inside the HMAC. Every `GossipMessage::new` takes the next value of a process-wide counter, every receiver remembers the highest sequence it has accepted from each sender, and anything at or below that is dropped before a single field is applied:

```rust
static SEQUENCE: OnceLock<AtomicU64> = OnceLock::new();

fn next_sequence() -> u64 {
    SEQUENCE
        .get_or_init(|| AtomicU64::new(wall_clock_micros()))
        .fetch_add(1, Ordering::Relaxed)
}
```

`AtomicU64` is a `u64` that several threads can update without a lock; `fetch_add` adds one and returns the old value as a single indivisible step, so two callers can never get the same number. `Ordering::Relaxed` says we only need that atomicity, not any ordering guarantee about *other* memory, which is all a counter needs. (It's `std::sync::atomic::Ordering`, not the `cmp::Ordering` from the dissemination queue: same name, different job.) `OnceLock`, which we met in Chapter 1, runs the initialiser the first time anyone asks. Seeding from wall-clock microseconds is what makes the counter rise across restarts: a node sends a few dozen datagrams a second, nowhere near a million, so a restarted process always starts above everything its previous run sent.

Why a counter and not just a timestamp in each message? Because a timestamp check needs the receiver's clock to agree with the sender's, and so it needs a tolerance window for skew. Anything captured inside that window replays fine. A counter needs no clock agreement at all: the only question is "is this newer than the last thing *you* sent me?", and only the sender can answer yes. The wall clock appears only once, as a seed, and the worst it can do is step backwards across a restart; we'll come back to that below. The price of strict ordering is that a datagram UDP delivers out of order behind a newer one is dropped. Gossip already treats loss as normal, so that's one lost datagram, not an error.

A review of the 0.3.0 train tightened the check in two places. The first was the reap. Sixty seconds after a member goes Dead or Left, `run_one_cycle` removes it from the table, and the first version removed its remembered sequence with it, so that a restarted node would be heard again. But a sender with no remembered sequence is admitted at *any* sequence, so after the reap the departed node's old datagrams counted as fresh again. Freshness shouldn't reset because we tidied up the table. Now the reap moves the sequence into a second map, `sequence_floors`, for 24 hours:

```rust
for node in &reaped {
    if let Some(sequence) = self.sequences.remove(node) {
        self.retain_floor(node.clone(), sequence, now + SEQUENCE_FLOOR_RETENTION);
    }
}
```

`HashMap::remove` hands back the value it removed as an `Option`, so moving an entry from one map to the other is one call, with no separate lookup. `admit_sequence` checks the floor before the per-sender sequence. A datagram at or below it is dropped; one above it is the node itself coming back (its counter carries on, or restarts from the wall clock, above anything it sent before), so the floor is removed and the sender is tracked as usual.

A floor only helps a node that heard the member before it left. One that joined, or restarted, after the reap has nothing to compare with. So floors travel in anti-entropy: after its membership entries, each side of a push-pull sends up to 16 floors in `Sync` datagrams of their own, as `SequenceFloor { node_id, incarnation, sequence, expires_in_secs }`. The expiry goes as *time remaining*, not a fresh 24 hours, so a floor handed from node to node never outlives the one that recorded it; otherwise two nodes could keep a floor alive forever by passing it back and forth. There's a subtlety in *whose* highest sequence the floor holds. The counter is per sender, not per receiver, so the last datagram a node sent to `b` has a higher sequence than its last one to `a`, and `a`'s floor alone wouldn't cover it. So members that are down but not yet reaped go into the exchange as well, and a node raises its remembered sequence for such a member to the highest any peer reports. The reap is a minute away, which leaves several push-pulls for the cluster to agree; `peers_agree_on_a_departing_members_floor_before_the_reap` checks it. Converting the remaining `Duration` to a `u32` uses `u32::try_from(secs).unwrap_or(u32::MAX)`: `try_from` is the checked conversion, returning a `Result` instead of silently truncating the way C's cast or Go's `uint32(x)` would, and `unwrap_or` picks the value to use when it doesn't fit. The table holds at most 1,024 floors, and the one closest to expiry makes room for a new one.

The first version of the floor had a cost we didn't want to ship. It turned the clock problem from earlier into a longer one: a node whose clock stepped backwards across a restart now wasn't heard until the floor expired, up to 24 hours, where before it was heard after the reap. That needs a large clock step at the wrong moment, but the 0.3.0 lab's thin-client appliances boot with exactly that, a wrong clock until NTP settles. So freshness now has two parts, compared in order:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Freshness {
    incarnation: u64,
    sequence: u64,
}
```

Deriving `PartialOrd` and `Ord` on a struct compares it field by field in declaration order, like comparing tuples in Python, so a higher incarnation wins whatever the sequence. (Go has nothing like this; you'd write the comparison by hand.) The receiver keeps a `Freshness` per sender and per floor, and `fresh <= *last` is the whole check.

That alone doesn't help: every run starts at incarnation 1, and the incarnation only rises when the node refutes a claim about itself. We could have persisted a boot counter in the data directory, but a reimaged node starts with an empty one and would be stuck exactly the same way. The node needs telling instead. When a receiver drops a datagram as stale, it answers the sender, at most once a second per sender, with a new payload, `Stale { held_incarnation, held_sequence }`: the freshest datagram it holds from it. The restarted node treats that like a `Suspect` about itself and refutes past it, so its next datagram is fresher, and it's heard after one round trip, whatever its clock says. A recording can't do the same: the answer goes back to whoever sent the old datagram, and the old datagram carries the old incarnation however often it's sent.

The first version of `Stale` carried only the incarnation, and refuted whenever it was at least the node's own. A review caught what that did to a *live* node. For a live sender, what the peer holds is the sender's current incarnation, so a UDP duplicate drew a `Stale` answer that made a healthy node bump its incarnation and spread a refutation, and resending one of its datagrams from its own address could do that once a second per peer. The answer has to say *how* fresh, not just which incarnation, and the node has to compare it with what it has actually sent:

```rust
fn behind(&self, held: Freshness) -> bool {
    let ours = Freshness {
        incarnation: self.incarnation,
        sequence: self.highest_sent,
    };
    ours < held
}
```

`send` records the highest sequence it has sent. A duplicate or a reordered datagram is at most that, so `behind` is false and nothing happens. Only a datagram from an earlier run is fresher than anything this run has sent. The comparison is strict: a duplicate of the node's newest datagram is exactly equal to what the peer holds. `a_duplicated_datagram_from_a_live_node_does_not_raise_its_incarnation` pins it, and `a_restart_recovers_when_peers_hold_different_incarnations` covers an old run that peers last heard at different incarnations. The node refutes past each answer in turn, and in between, a recording at the higher incarnation is fresher than the node at the peer it refuted for. That reopens the window for one `Stale` round trip, and only after a restart.

The second was smaller. `handle_message` skipped the sequence check when a datagram's `sender` was the receiving node itself, because a node keeps no sequence for itself, and then processed it like any other: it could move the node's own recorded address and roll its own directory entry back. Nothing in a datagram from yourself can be news, so the fix is one guard at the top, before anything is applied:

```rust
if message.sender == self.node_id {
    return false;
}
```

The only legitimate way to get one is a seed list that names the node's own address, and a reply from yourself tells you nothing. With the guard in place, the three `message.sender != self.node_id` checks further down had nothing left to do and went.

Each case has a test in `protocol.rs`. `a_departed_members_recorded_datagrams_do_not_bring_it_back_after_the_reap` and `a_node_that_never_heard_the_departed_member_learns_its_floor_in_push_pull` replay old datagrams after the reap, at a node that heard them and at one that didn't. `a_datagram_in_this_nodes_own_name_is_dropped` sends a node its own PING twice and checks its address, labels and directory entry stay put and nothing is answered. The others make sure the floors don't get in the way: `a_restart_with_its_clock_set_back_is_heard_after_its_reap` and its `_before_its_reap` twin restart a node whose sequences start below its old run's, check that it's heard after one `Stale` answer, and check that the old run's datagrams are still refused; `a_restart_recovers_at_a_peer_that_learned_its_floor_in_push_pull` does the same at a node that only has the floor from anti-entropy; `stale_answers_are_rate_limited` and `a_stale_answer_only_raises_our_incarnation_when_it_has_to` pin the answer down; `a_reaped_member_that_really_comes_back_is_heard` admits a newer datagram at a new incarnation, `a_restarted_node_rejoins_after_its_reap` runs two real nodes through a crash, a reap and a rejoin, and `a_shared_floor_keeps_its_original_expiry` and `the_floor_table_is_bounded_and_drops_the_soonest_to_expire` pin the expiry and the bound.

One wrinkle forced a wire change. A relay used to forward the target's ACK with `sender` set to the *target*, so the requester's `wait_for_ack` would recognise it. That datagram was physically stamped by the relay, with the relay's counter, under someone else's name: there's no way to give it a sequence that means anything. So a relay now sends the ACK in its own name and says whom it vouches for, `Ack { relayed_for: Some(target) }`. Every message has exactly one stamping node, a receiver ignores a directory extension that names anyone but the sender, and the M13 rule (never record the target at the relay's socket) falls out for free, because the only address a relayed ACK can teach is the relay's own.

**Relays that went deaf.** A relay used to wait inline for the target's ACK: send the PING, then loop on `recv` for one probe timeout, applying piggybacked updates and ignoring everything else. Calling the full `handle_message` from in there would have meant async recursion (`handle_message` waits for the relay, which calls `handle_message`, which can wait for another relay), and Rust won't compile a recursive `async fn` without boxing it, because the future would have to contain itself. So the wait took a shortcut, and the shortcut dropped every PING and `Sync` that arrived for 200 ms. A busy relay stopped acknowledging its own probers and got itself suspected for helping someone else.

Rather than box the recursion, we removed the wait. A relay records "forward b's ACK to a" with a deadline in a small bounded list and returns at once; b's ACK arrives through `handle_message` like any message, and the `Ack` arm forwards it. There's no waiting state left to be deaf in. `handle_message` now also returns whether it accepted the message, and `wait_for_ack` only counts an ACK that was accepted, so a replayed old ACK can't pass for a fresh one.

So who may move a member's address? After this fix, only two things: a fresh datagram from the member itself (its UDP source), and, since 0.3.4, a rumour that the member is `Alive` at a strictly higher incarnation (#2475). The second closed a gap the first left. A node that came back under the same name on a new IP fixed its address only on the peers it happened to contact; everyone else heard "Alive at incarnation 2" by rumour, raised the incarnation and kept probing the old IP, so the node flapped between `Alive` and `Suspect` for minutes. Only a node raises its own incarnation, and the address sits inside the HMAC with it, so a strictly higher `Alive` is the node's own newer word about itself. An equal incarnation could be a replay, and a `Suspect` or `Dead` carries the address its *accuser* holds, which may be the old one, so neither moves anything: `a_higher_incarnation_update_replaces_the_address`, `an_update_at_the_same_incarnation_keeps_the_address` and `a_higher_incarnation_failure_keeps_the_address` pin all three.

The tests read as the scenarios they prevent: `replayed_ping_from_another_address_does_not_move_the_member`, `replayed_extension_cannot_roll_a_recovery_epoch_back`, `ping_during_a_relay_wait_is_acknowledged`, `own_refutation_goes_out_before_suspect_and_dead`, and in `message.rs`, `worst_case_ping_with_full_extension_fits_the_udp_budget`, which signs a datagram with every field at its maximum and checks the bytes. The gated `nodes_with_maximal_labels_stay_alive_during_churn` runs it for real: nodes with 63-byte names and full label sets over UDP, one leaving and one joining, and nobody else is ever declared dead.

### Dead node cleanup

Nodes transition through Alive → Suspect → Dead, but what happens to Dead entries in the membership table? Without cleanup they accumulate forever, wasting memory and slowing down iteration.

The SWIM paper doesn't say much about this: it's an implementation detail. Our approach: track when each node last changed state via a `state_changed` timestamp on `NodeMembership`, then periodically remove Dead and Left nodes whose `state_changed` is older than `cleanup_timeout` (60 seconds by default).

Why 60 seconds? Each update is piggybacked `3 × ceil(log2(10000))` = 42 times, and at 500ms gossip intervals that's about 21 seconds for one update to reach every node of a 10,000-node cluster, if the queue isn't backed up. (That's one rumour's spread. A node *joining* a cluster that size needs the join pages described under anti-entropy below, and a fleet booting at once has thousands of rumours queued, so this figure is a lower bound, not a promise.) 60 seconds gives nearly three times that margin. We don't want to reap a Dead node before all other nodes have learned about its death, because a late-arriving node might add it back as Alive from stale gossip.

For a long time the delay was the *only* protection, and an audit in 0.3.4 showed how thin it was (#2474). Picture a 300-node cluster where node C is cut off for 90 seconds. While it's away, X dies, and everyone but C declares it dead and, a minute later, reaps it. C comes back still believing "X Alive at incarnation 4", and its first push-pull says so. Every receiver has no entry for X, so `apply_update` adds it as `Alive` and re-broadcasts it. Within seconds X is alive everywhere, and every node has to probe it, suspect it and declare it dead all over again. With tables over 64 entries you don't even need the partition: a node that missed the `Dead` rumour can easily miss X's entry in the rotating sync window too.

So a reap now leaves a tombstone: the incarnation X was reaped at, kept in the same `RetainedFloor` as its sequence floor, so it inherits the floor's 24-hour expiry and its 1,024-entry bound for free. Before an update is applied, one check:

```rust
fn tombstoned(&self, update: &MembershipUpdate, now: Instant) -> bool {
    update.state == NodeState::Alive
        && self.membership.get(&update.node_id).is_none()
        && self
            .sequence_floors
            .get(&update.node_id)
            .filter(|floor| floor.expires > now)
            .and_then(|floor| floor.reaped_incarnation)
            .is_some_and(|tombstone| update.incarnation <= tombstone)
}
```

The chain reads left to right: `get` gives an `Option<&RetainedFloor>`, `filter` turns an expired floor into `None`, `and_then` swaps the floor for its own `Option<u64>` tombstone, and `is_some_and` answers `false` for any `None` along the way. A higher incarnation is a real return and passes, and so does X's own datagram, which clears the floor. `a_stale_alive_about_a_reaped_member_does_not_bring_it_back` failed before the fix; `a_tombstone_expires_with_its_floor` and `a_restarted_member_refutes_past_its_tombstone` cover the edges. We could also have shared tombstones in the floor exchange, which would cover a node that joined after the reap, but that's a wire change for a corner of a corner, and a node that takes one stale `Alive` just probes X and finds it dead.

The reap runs every probe cycle (500ms). Iterating the membership table and comparing timestamps is trivial: even at 10,000 nodes it takes microseconds.

### Graceful leave

When a node shuts down on purpose (as opposed to crashing), it's wasteful for the rest of the cluster to go through the full Suspect → Dead → reap dance. That takes `suspicion_timeout` (5s) plus `cleanup_timeout` (60s): over a minute of uncertainty.

Instead, a departing node broadcasts a `Left` update. The `Left` state is terminal and sticky: once a node is Left, no amount of Alive updates at any incarnation can bring it back (see `resolve_conflict` in `state.rs`). This means the departure propagates cleanly through the cluster without any ambiguity.

```rust
pub async fn leave(&mut self) {
    // Mark ourselves as Left
    if let Some(member) = self.membership.get_mut(&self.node_id) {
        member.state = NodeState::Left;
        member.state_changed = now;
    }
    // Enqueue for dissemination + send to up to 10 peers
    // ...
}
```

The `run()` loop calls `leave()` automatically when the `CancellationToken` fires:

```rust
_ = shutdown.cancelled() => {
    self.leave().await;
    break;
}
```

This is fire-and-forget: the node can't stick around waiting for acknowledgement because it's shutting down. But that's fine. The dissemination queue ensures the update gets broadcast `3 × ceil(log2(N))` times, and we send an immediate burst to up to 10 peers to maximise the chance that it reaches enough of the cluster on the first try. Even if it only reaches one node, that node will re-disseminate it.

### Coming back after maintenance

So what happens when the node finishes maintenance and rejoins the cluster?

Left beats everything at the same or a lower incarnation. That's deliberate: if a node said "I'm leaving," we don't want stale gossip from before the departure to accidentally resurrect it. The other nodes must agree it's gone before it can come back.

For a long time that rule had no exception at all: Left won at *any* incarnation, full stop. Read that back and the problem shows itself. Every other state a node can be accused of, it can argue with. Suspect? Refute it. Dead? Refute it. Left was the one accusation with no appeal.

Does that matter, given gossip is HMAC-authenticated and an outsider can't forge a departure? It does, because authentication stops forgery, not *replay*. A datagram that legitimately said "n1 has left" during last week's maintenance is a perfectly valid datagram this week too. Replay it at a node that has since rejoined and it drops out of the cluster for the full 60-second reap, protesting the whole time to an audience that has stopped listening.

So Left now loses to a strictly higher incarnation, like everything else:

```rust
if new_state == NodeState::Left && new_incarnation >= old_incarnation {
    return (NodeState::Left, new_incarnation);
}
if old_state == NodeState::Left && old_incarnation >= new_incarnation {
    return (NodeState::Left, old_incarnation);
}
```

Why is that safe when "Left is final" was the point? Because of who owns an incarnation number. A node's incarnation is only ever increased by that node, about itself. A peer replaying an old departure has the old incarnation baked into the bytes it captured and no way to mint a newer one. So the only party who can override a Left is the node it's about, which is precisely the party we wanted to give a voice to, and nobody else.

There's an obvious way to get this wrong, and we did, briefly. A node that has genuinely left keeps running for a moment while its own announcement propagates, and that announcement comes echoing back off the peers it just told. Refute *that* and the node resurrects itself, undoing a deliberate shutdown. The fix is a one-line piece of state: a `left: bool` set in `leave()`, checked before refuting a Left. Our own departure coming home is not an accusation.

The rest of the story is unchanged.

The mechanism that makes this work is the cleanup timeout. After 60 seconds in the Left state, `reap_expired_dead` removes the entry from every node's membership table. When the returning node sends its first PING, none of its peers recognise it, so `add_node` creates a fresh entry with state Alive. From the cluster's perspective, it's a brand new node joining for the first time.

The `add_node` method enforces this explicitly:

```rust
Entry::Occupied(mut entry) => {
    let m = entry.get_mut();
    // Left is terminal — a returning node must wait for the
    // cleanup timeout to reap the old entry before rejoining.
    if m.state == NodeState::Left {
        return false;
    }
    // ...
}
```

This means there's a minimum rejoin delay of `cleanup_timeout` (60 seconds). In practice that's fine. You're not going to reboot a server and have it back in under a minute. And if you do, the 60-second cooldown actually helps: it prevents flapping where a misconfigured node repeatedly joins and leaves, generating a storm of membership updates.

If you absolutely need faster rejoins (testing, development), reduce `cleanup_timeout`. The only constraint is that it must be long enough for the Left update to propagate to all nodes: at least a few seconds for any reasonable cluster size.

### Finding the way home without a seed list

Reaping has a nasty corner. The first node in a cluster starts with no seeds; the others find it, and gossip teaches it their addresses. Now cut that first node off from everyone for longer than the cleanup timeout. It marks every peer dead and reaps them. When the network comes back, it has an empty membership table and an empty seed list, and nobody is probing it either. We found this while testing node-fault expiry: the fault lifted cleanly, but the node had forgotten its way home.

So Mustard remembers up to sixteen peers it has talked to directly, separately from live membership, and each cycle probes one of them if it's missing or not alive. A graceful `Left` removes the contact. On the far side, the peer may still hold the returning node as `Dead` long after the piggyback queue stopped repeating that claim, so a direct ping or ack now carries any non-alive claim about its recipient. The recipient refutes it with a higher incarnation, the normal way; we never flip `Dead` back to `Alive` just because a datagram arrived.

### Testing convergence

The most satisfying test: five nodes arranged in a ring, where each only knows its immediate neighbour. Can gossip propagate membership information to every node?

Our first instinct was to spawn all five nodes as concurrent tokio tasks and let them run for a while:

```rust
// The naive approach — DON'T DO THIS
#[tokio::test(start_paused = true)]
async fn gossip_convergence_five_nodes() {
    // ...spawn 5 nodes...
    tokio::time::sleep(Duration::from_secs(2)).await;
    shutdown.cancel();
    // ...check all nodes know about all others...
}
```

This looks clean. The `start_paused = true` annotation tells tokio to use a fake clock: time only advances when all tasks are idle. No real seconds pass. `sleep(2s)` completes instantly. Deterministic, right?

Wrong. It passed in isolation but failed randomly when run alongside the rest of the suite. Can you see why?

### Tokio's paused time: powerful but tricky

`start_paused = true` forces the `current_thread` runtime flavour. All spawned tasks run cooperatively on a single OS thread, only making progress when they yield at `.await` points. The runtime decides which task to poll next, and that order is non-deterministic.

Here's where it falls apart. When we call `tokio::time::sleep(2s)`, tokio auto-advances the clock to the nearest pending timer. But with five spawned tasks all using `tokio::time::interval` and `tokio::time::timeout`, the clock advances can fire timeouts before channel messages have been processed. Node A sends a PING to Node B, but the runtime polls Node A's timeout before it polls Node B's recv. Node A concludes B is dead. Oops.

This is a known issue ([tokio #3709](https://github.com/tokio-rs/tokio/issues/3709)): there's no ordering guarantee between a task that advances time and other tasks whose timers have expired. Under parallel test load (hundreds of other tests competing for CPU), the problem gets worse because the single-threaded runtime gets less scheduling time.

It gets sneakier. Tokio uses a process-wide static flag (`DID_PAUSE_CLOCK`) to track whether any test has ever paused the clock. Once set, it stays set for the entire process lifetime, changing the code path for `Instant::now()` in every subsequent test, even ones that don't use paused time.

The lesson: `start_paused = true` works brilliantly for testing a single task's timer logic. It breaks down when you need multiple spawned tasks to interact through channels and timers simultaneously. Go's `testing` package doesn't have this problem because goroutines are preemptively scheduled. Tokio's cooperative scheduling is a different beast.

### Manual protocol driving

The fix: don't spawn concurrent tasks. Drive the protocol manually from the test, separating PING sending from message processing:

```rust
#[tokio::test]
async fn gossip_convergence_five_nodes() {
    // ...setup 5 nodes in a ring...

    for _ in 0..100 {
        // Phase 1: each node sends a PING to a random peer
        for node in &mut nodes {
            if let Some((_, target_addr)) = node.pick_probe_target() {
                let updates = node.dissemination.select_updates();
                let ping = GossipMessage::new(/* ... */);
                let _ = node.transport.send(target_addr, &ping).await;
            }
        }

        // Phase 2+3: drain messages twice (PINGs then ACKs)
        for _ in 0..2 {
            for node in &mut nodes {
                while let Some((from, msg)) = node.transport.try_recv() {
                    node.handle_message(from, msg).await;
                }
            }
        }
    }

    for node in &nodes {
        assert_eq!(node.membership.active_members().len(), 5);
    }
}
```

Each round, every node sends one PING, then we drain all inboxes twice: first to process PINGs (which generate ACKs), then to process ACKs (which apply piggybacked updates). No timers, no spawned tasks, no flakiness. The `try_recv()` method returns immediately if the channel is empty, so no clock manipulation is needed at all.

Why a round cap at all? Because gossip propagation depends on random target selection, and with a ring topology each node initially knows only one peer. Information has to hop through intermediaries, and random target selection means some rounds are "wasted" pinging a node that already knows the update. We started with 50 rounds, later raised it to 100, and believed that was enough margin for even the unluckiest sequence.

It wasn't. In one full-suite run the test finished with one node seeing four members instead of five. More rounds would not have helped, and that's the interesting part. We ran twenty thousand unseeded schedules and about one in 1,700 got stuck for good (a hundred thousand gave 73, one in 1,370): every update about some member spent its bounded re-broadcasts before reaching one particular node, every dissemination queue drained, and from then on the PINGs carried nothing new. Nothing in Mustard resynchronised full membership, so a stranded node stayed stranded until something changed. That's a property of the protocol, not of the test, and the fix belongs in Mustard rather than in a longer test. We'll get to the fix in a moment. First, we needed to be able to replay a failure.

Each `MustardNode` owns its random number generator instead of reaching for `rand::rng()` on every probe:

```rust
use rand::rngs::StdRng;

pub struct MustardNode<T: MustardTransport> {
    // ...
    rng: StdRng,
}

// in MustardNode::new
rng: rand::make_rng(),

#[cfg(test)]
fn seed_rng(&mut self, seed: u64) {
    use rand::SeedableRng;
    self.rng = StdRng::seed_from_u64(seed);
}
```

`rand::make_rng()` builds any seedable generator from fresh operating-system randomness, so production behaves exactly as before. It's generic over the generator type, and the compiler works out which one we want from the field's type, `StdRng`. `seed_from_u64` comes from the `SeedableRng` trait, and here's a Rust rule that surprises Go and Python programmers: a trait's methods are only callable when the trait is in scope. Without `use rand::SeedableRng;` the compiler reports that `StdRng` has no function called `seed_from_u64`, even though the type implements it. The `#[cfg(test)]` attribute compiles `seed_rng` only into test builds, so the seam doesn't leak into the public API. That's also why the `use` sits inside the function: at the top of the file it would be an unused import in every non-test build, and we treat warnings as errors.

A seed alone wasn't enough. The membership table is a `HashMap`, and Rust's `HashMap` randomises its hashing per instance to resist denial-of-service attacks, so the candidate list came out in a different order every run. The same random index then picked a different peer. `pick_probe_target()` now sorts candidates by node ID before choosing. The choice is still uniform; it just depends only on the generator. With the generator seeded, a schedule that strands a member strands it every time, so we can study it, and later prove it rescued.

The test passes because of the dissemination mechanism. When n0 pings n1, n1 learns about n0 and enqueues a dissemination update. When n1 later pings n2, that update piggybacks on the PING. n2 receives it, re-enqueues it for further dissemination, and the ripple continues. The `MembershipUpdate` struct carries the node's address alongside its state, so nodes discovered via gossip (not direct contact) know how to reach each other.

### Anti-entropy: when the rumours run out

Why does a member get stranded at all? Look at the re-broadcast count again. Each update goes out `3 * ceil(log2(N))` times, six for our five nodes, and then it's gone. SWIM promises that's enough *with high probability*. It never promised every time. Now and then the random probe targets line up badly: the six copies of "n3 is alive" all land on nodes that already knew, the queue forgets the update, and n1 never hears about n3. Nobody will ever mention n3 to n1 again, because nobody has anything new to say.

Production SWIM implementations know this. HashiCorp's memberlist (the library under Consul and Nomad) adds a *push-pull* exchange on top of the rumour mill: every so often, a node picks a random peer and the two swap their entire membership tables. It's called anti-entropy because it undoes the slow drift between replicas that nothing else is correcting. Rumours are fast and cheap but can miss someone. The full exchange is slow and a little expensive, but it can't miss what the peer knows.

Mustard now does the same. Every `push_pull_interval` (10 seconds by default, twenty probe periods) the probe cycle starts an exchange with one random live peer:

```rust
// in run_one_cycle
if now >= self.next_push_pull && self.push_pull().await {
    self.next_push_pull = now + self.config.push_pull_interval;
}
```

`next_push_pull` starts at the node's creation time, so the very first cycle with a live peer syncs. That's the join sync: a new node pulls the seed's whole table straight away instead of waiting for the membership to trickle in as rumours. If `push_pull()` finds no live peer it returns `false`, the deadline stays in the past, and the node syncs as soon as it meets someone.

The exchange itself is a new message type:

```rust
pub enum GossipPayload {
    // ...Ping, PingReq, Ack...
    Sync {
        entries: Vec<MembershipUpdate>,
        wants_reply: bool,
    },
}
```

The node that starts the exchange sends its table as a burst of `Sync` datagrams, and only the first one sets `wants_reply`. The burst used to be cut by count alone, eight entries a datagram, on the assumption that a node name is at most 63 bytes. Nothing enforced that, and the November 2026 audit worked out that 150-byte names push every sync datagram past the 1,400-byte limit (#2394). The transport refuses those, so anti-entropy quietly stopped while probes, which already filled by bytes, carried on. Two fixes close it: `[node] name` must now be one DNS label, checked when Bun starts, and `sync_datagrams` fills each datagram while `encoded_len()` still fits, starting a new one when the next entry doesn't. It takes the payload as a closure, `impl Fn(Vec<T>, bool) -> GossipPayload`, so the one packing loop serves both the membership entries and the sequence floors. The peer merges the entries and answers once with its own table, with `wants_reply` always `false`. That rule matters more than it looks. If a reply could ask for a reply, two nodes would bounce their tables back and forth for ever.

How do the entries get merged? Exactly like piggybacked updates, and this is the part that makes push-pull safe. `GossipPayload::updates()` returns a `Sync`'s entries alongside every other variant's updates:

```rust
pub fn updates(&self) -> &[MembershipUpdate] {
    match self {
        GossipPayload::Ping { updates }
        | GossipPayload::PingReq { updates, .. }
        | GossipPayload::Ack { updates, .. }
        | GossipPayload::Sync { entries: updates, .. } => updates,
    }
}
```

The `entries: updates` pattern is new. In a struct pattern, `field: name` binds the field to a variable with a *different* name. We need it because the arms of an or-pattern (the `|` between them) must all bind the same variables with the same types. Three variants call their vector `updates`; `Sync` calls it `entries`; the rename makes all four arms agree, and the match compiles to a single arm body.

Since `handle_message` already walks `message.payload.updates()`, every entry in a `Sync` goes through `apply_update` and `resolve_conflict`, the same incarnation-then-state precedence we built at the start of the chapter. A stale table can't resurrect a node we hold `Dead` at the same incarnation, can't override a refutation at a higher one, and can't introduce a member we've only heard is `Dead` or `Left`. An entry saying *we* are `Suspect` triggers the usual refutation. There's no second merge path to get subtly wrong. The unit tests pin each of those cases, and they pin them through the public message handler rather than a private merge helper.

### Keeping the exchange bounded

memberlist swaps tables over TCP, because a table can be large: at 10,000 members it's hundreds of kilobytes. Mustard's gossip has only a UDP transport. We could add a TCP listener, with its own framing and authentication, for one message type. Or we could keep each exchange small enough for UDP. We chose the second.

Each `Sync` datagram carries at most eight entries, the same as a PING's piggyback, and no directory extension (the extension can take 1,100 bytes with a full label set, and every probe carries it anyway). That keeps a datagram under 1,400 bytes even with 63-byte node names and IPv6 addresses, and a test builds exactly that worst case. One side of an exchange is at most `MAX_SYNC_DATAGRAMS` (eight) datagrams, so at most 64 entries. A table that fits goes whole every time. A bigger one goes out as a window that rotates through the table:

```rust
fn membership_window(&mut self) -> Vec<MembershipUpdate> {
    let mut entries: Vec<MembershipUpdate> = /* every member, any state */;
    if entries.len() <= MAX_SYNC_ENTRIES {
        return entries;
    }
    entries.sort_unstable_by(|a, b| a.node_id.cmp(&b.node_id));
    let start = self.sync_cursor % entries.len();
    self.sync_cursor = start + MAX_SYNC_ENTRIES;
    entries
        .iter()
        .cycle()
        .skip(start)
        .take(MAX_SYNC_ENTRIES)
        .cloned()
        .collect()
}
```

That iterator chain reads left to right. `cycle()` turns the slice into an endless iterator that starts over when it reaches the end, which is how a window near the end of the table wraps round to the beginning. `skip(start)` throws away the first `start` items, `take(64)` stops after 64, and `cloned()` copies each borrowed entry into an owned one so `collect()` can build a new `Vec`. Nothing runs until `collect()` pulls on the chain; Rust iterators are lazy, like Python generators, so the "endless" iterator never allocates anything endless. `sort_unstable_by` sorts in place with a comparison closure. "Unstable" means equal elements may swap places, which can't matter here because node ids are unique, and it's a little faster.

A rotating window is fine for a member that already knows almost everyone. For a node that has just joined, it's a disaster that grows with the cluster, and an audit in 0.3.4 did the sums (#2442). The joiner's first exchange brings back 64 of the seed's 1,000 entries. The next one is ten seconds later, with a random peer whose cursor is wherever it happens to be, so windows overlap. Even with no overlap at all that's 80 seconds at 1,000 members and 13 minutes at 10,000, and the hollow-node runs in #1413 never saw a 1,000-node fleet agree on its membership within six minutes.

So a `Sync` now says how many members its sender knows, `known_members: u32`, a new field on the wire. A request from a peer that knows more than a window fewer than we do is a joiner's, and gets a *page* instead of a window: up to 512 entries in up to 64 datagrams, about 90 KB, small enough for a default UDP receive buffer to take in one burst. We keep a cursor per joiner, so its next page starts where this one stopped, and hand any one joiner at most one page per half protocol period. On the joiner's side, an exchange that taught it at least a window's worth of new members means it's still catching up, and it syncs again on the very next cycle, with the same peer. `a_joiner_learns_a_cluster_larger_than_one_sync_window_promptly` gives a seed 500 members and checks the joiner knows them all after one exchange (it knew 65 before), and `a_joiner_sees_a_10k_member_cluster_in_twenty_exchanges` in `tests/gossip_10k.rs` does 10,000 in twenty. Why not send the whole table in one go? At 10,000 members that's 1,250 datagrams, and a burst that size overruns the receiver's socket buffer, so most of it would be lost; memberlist does a full-state transfer over TCP instead, and our gossip transport is UDP only.

That fixed one joiner. A *mass* join, every node of a fleet powering on within a minute, still took 140 s at 500 hollow nodes and about 250 s at 1,000 (#1413), and the CPU fixes above don't explain the 500-node figure, where the fleet wasn't short of CPU. The trouble is the nodes that joined *early*. A node that joined at second five got the whole table as it stood then. Everything that joined after it is what it lacks, and from a peer's point of view it isn't a joiner any more: it knows most of the table, so it gets the ordinary 64-entry window, ten seconds apart, from a random peer whose cursor is anywhere. With 1,000 members a given missing member turns up in about one window in sixteen. Waiting for the last few to show up in random windows is a coupon-collector problem, and its tail is minutes long. If it was behind by more than a window, it got a page, but pages run in name order from the first name, which is exactly what an early joiner already had. (Rumours don't rescue it either: every node re-gossips each member it learns, from a page too, thirty times, so after a mass join every queue holds tens of thousands of sends and the new names wait their turn.)

So `answer_sync` now asks a sharper question than "is this a joiner?". The request already says how many members its sender knows, and we know how many live members we have. If it knows fewer, it's *behind*. A peer behind by more than a page (or half our table, whichever is smaller) is still a joiner and pages through the table in name order, as before. A peer behind by less gets a catch-up answer: our newest members, as many as it's missing, because those are most likely what it lacks, then the next 64 entries of our table in name order from a cursor we keep for it. The newest come from a sort by when we first saw each member:

```rust
members.sort_unstable_by(|a, b| {
    b.first_seen
        .cmp(&a.first_seen)
        .then_with(|| b.node_id.cmp(&a.node_id))
});
```

`b.first_seen.cmp(&a.first_seen)`, with `b` on the left, sorts newest first: swapping the operands reverses the order without a separate `reverse()`. `then_with` breaks ties, and takes a closure so the second comparison only runs when the first says `Equal`.

The newest guess is right for a node that joined early and missed the late joiners, and `a_member_behind_by_late_joiners_learns_them_in_one_exchange` checks one exchange is enough whether it lacks 10, 100 or 400 of 1,000. It isn't always right. The hollow fleet, with a timeline the harness now samples every five seconds, showed the real tail: ten seconds after the last start, 414 of 500 nodes saw everyone, and for the next two minutes a handful of nodes each lacked one to three members they had never heard of. Not the newest anywhere, just unlucky. So the requester does its half too. A reply says how many live members its sender holds; if that's more than we hold, the peer has something we lack, and we keep exchanging with that same peer, one exchange per cycle, until its replies show we've caught up or we've spent enough exchanges for its 64-entry windows to cover its whole table (`note_sync_reply`, and `a_node_missing_old_members_sweeps_a_larger_peers_table`, which hides three of 1,000 members spread through the name order).

A review of that sweep found three ways it could run for ever, and each now has a test. The first version compared whole table sizes, and a table holds down members until it reaps them. A peer with ten more `Dead` entries than us looked ten members ahead, yet a sweep could never close that gap, because an update can't introduce a member as down. So `known_members` now counts live members only, on both sides (`a_peer_ahead_only_in_down_members_draws_no_sweep`). Second, the budget re-armed with every reply, so it never stopped anything. Now one sweep gets one budget, and the next sweep of the same peer waits a whole anti-entropy interval. (Making *every* sweep wait slowed the 500-node join from 21 s to 36 s in one run: during a mass join every peer keeps learning members, and a node that has spent one peer's budget does well to sweep the next peer it asks.) A gap that can't close, such as live members we hold as dead at a higher incarnation, costs one sweep per interval (`a_sweep_that_cannot_catch_up_stops_at_its_budget`). The same bound covers a 0.3.4 peer, which still counts its down members and pages anyone who knows a window fewer: `an_old_peer_paging_on_down_members_draws_a_bounded_sweep` plays one and drew a page on every one of 21 exchanges in 20 cycles before the fix, and six (the first exchange and a budget of five) after. Third, nothing on the wire marks a reply. A request is a burst whose first datagram wants a reply and whose others don't, just like a reply's, so a peer's own request could read as its answer. A datagram now counts as the reply only if it comes from the peer we last asked, and that peer hasn't sent a request since. Last, a node that learnt members since its last exchange syncs again after a fifth of the interval, two seconds rather than ten, and pushes its own newest members instead of the next rotating window, so news travels by exchange in both directions, not only by rumour (`a_node_learning_members_syncs_sooner_and_pushes_its_newest`). Once a whole interval brings nothing new, it's back to every ten seconds. A peer that knows every live member we know still gets the rotating window, so a settled cluster's anti-entropy costs what it did, and a node behind by one member gets 65 entries, about a window's worth. No field changed on the wire: `known_members` was already there.

Sending is a loop over `chunks`:

```rust
for (index, entries) in window.chunks(MAX_PIGGYBACK_UPDATES).enumerate() {
    let sync = GossipMessage::new(
        self.node_id.clone(),
        self.incarnation,
        GossipPayload::Sync {
            entries: entries.to_vec(),
            wants_reply: wants_reply && index == 0,
        },
    );
    let _ = self.transport.send(target, &sync).await;
}
```

`chunks(8)` yields borrowed sub-slices (`&[MembershipUpdate]`) of eight items, the last one shorter. They point into `window` without copying, so `to_vec()` makes the owned `Vec` the message needs.

Because an exchange is capped, the cost per node doesn't grow with the cluster: at most about sixteen datagrams per ten seconds, counting the exchange a node starts and the one it answers. That's why the interval doesn't need to scale with cluster size, as memberlist's does. The trade-off is honest, though. In a 10,000-member cluster one exchange carries 64 entries, so sweeping a whole table takes 157 of them. At that size anti-entropy is a slow backstop and piggybacking does the real work. In a cluster of a few dozen nodes, every exchange is a full resync. `tests/gossip_10k.rs` gained a test for the large case: one node holding 10,000 members answers push-pull requests, every reply stays within eight datagrams of eight entries, and successive replies cover all 10,000 members within 157 exchanges.

Authentication came for free. `Sync` is just another `GossipPayload` variant, so the message HMAC from Phase 4 covers its entries, and a forged "n3 is alive at incarnation 2^64 - 1" fails verification like any other tampered datagram. The wire did change, though: a peer that doesn't know variant 3 of the payload enum can't decode it. That's what the protocol generation is for. It moved from 22 to 23, and a node refuses datagrams from any other generation before it decodes a single field.

### Proving the rescue

The five-node test now runs the simulation with an exchange every twenty rounds, starting at round 20 rather than round 0. Leaving the first twenty rounds to piggybacking alone means a seeded schedule replays exactly as it used to until the first exchange, so we can point at a specific failure and watch it get fixed:

```rust
#[tokio::test]
async fn a_stranding_schedule_is_rescued_by_push_pull() {
    assert_eq!(converge_five_node_ring(160, None).await, None);
    let rounds = converge_five_node_ring(160, Some(PUSH_PULL_EVERY_ROUNDS)).await;
    assert!(rounds.is_some_and(|round| round >= PUSH_PULL_EVERY_ROUNDS));
}
```

Seed 160 is the first of the stranding schedules. The first assertion checks that it still strands without push-pull, so the test can't quietly stop exercising the failure. The second checks that it converges, and only once an exchange has happened.

The main convergence test went back to being unseeded, which is the whole point. Each run takes a random base from the operating system and drives 2,000 consecutive seeds from it, allowing two exchanges' worth of rounds. The seeds wrap on overflow with `base.wrapping_add(offset)`: Rust panics on integer overflow in debug builds instead of wrapping silently like C, so when wrapping is what you want you say so. A failure prints the seed, and the seed replays it. Here are the numbers, over the same 100,000 seeds:

| | Stranded | Slowest to converge |
|---|---:|---:|
| Piggybacking only | 82 | never |
| With push-pull | 0 | round 22 |

Round 22 is two rounds after the first exchange. Not "more rounds", which never helped. A different mechanism.

That first assertion has already earned its keep. The test originally replayed seed 830, the first of 73 stranding schedules under `rand` 0.8. Upgrading to `rand` 0.10 changed how `choose` turns random bits into an index, so every seed now produces a different schedule, and seed 830 converged in two rounds. Without the guard, the rescue test would have kept passing while rescuing nobody. Instead it failed and told us to pick another seed. A rescan of the same 100,000 seeds found 82 stranding schedules, the first of them seed 160, and the table above shows the new numbers. The rate barely moved, which is what you'd expect: the protocol didn't change, only which seeds land on the unlucky schedules.

Last, a test for the join sync. A seed node knows three members it learnt long ago, so its dissemination queue is empty and has nothing left to say about them. A new node with only the seed's address runs one probe cycle while the test serves the seed:

```rust
let ((), requests) = tokio::join!(
    joiner.run_one_cycle(),
    serve(&mut seed, Duration::from_millis(100))
);
```

`tokio::join!` polls several futures concurrently on the current task and waits for all of them, returning their outputs as a tuple (here `()` from the cycle and a count from `serve`). Unlike `tokio::spawn`, it doesn't need the futures to be `'static`, so each one can borrow a different node mutably. The borrow checker is happy because the two borrows don't overlap. After that one cycle the joiner knows all four other members, and a second cycle straight afterwards sends no request, because the next exchange isn't due for another ten seconds.

### Benchmarking with criterion

In Go, you'd write `func BenchmarkFoo(b *testing.B)` and `go test -bench .` gives you nanoseconds-per-operation. Rust's built-in `#[bench]` exists but is nightly-only. The stable equivalent is the `criterion` crate, which goes further: statistical analysis, confidence intervals, and automatic regression detection between runs.

```rust
fn bench_single_gossip_round(c: &mut Criterion) {
    let rt = tokio::runtime::Runtime::new().unwrap();

    c.bench_function("single_gossip_round", |b| {
        b.iter_custom(|iters| {
            rt.block_on(async {
                // ...setup two nodes...
                let start = Instant::now();
                for _ in 0..iters {
                    // Send PING, process it, send ACK, process it
                }
                start.elapsed()
            })
        });
    });
}
```

A few things to notice. First, `iter_custom` lets us control the timing loop ourselves, which we need because setting up the tokio runtime and network shouldn't be measured. Second, `rt.block_on()` runs async code inside a synchronous benchmark: criterion doesn't natively understand async, so we bridge the gap manually. Third, criterion automatically determines how many iterations to run. No `b.N` equivalent to worry about.

We benchmark four things:

1. **Transport throughput**: raw InMemoryTransport send + recv. ~115ns per message, or about 8.7 million messages per second. This tells us the test infrastructure isn't the bottleneck.

2. **Single gossip round**: full PING → process → ACK → process cycle between two nodes. ~520ns. This is the per-node cost of one protocol period.

3. **Convergence scaling**: how long until all nodes in a ring know about all others, measured across cluster sizes from 5 to 250 nodes. This validates SWIM's theoretical O(log N) convergence guarantee and catches regressions in the dissemination logic.

4. **Dissemination queue**: enqueue 20 updates and drain them through the priority queue. ~38µs. The `BinaryHeap` ordering (Dead > Suspect > Alive) is the hot path for every outgoing message. This is higher than you might expect because each update gets broadcast `3 * ceil(log2(N))` times (the SWIM lambda parameter), so the queue does more work draining 20 updates with a cluster size of 100.

The convergence benchmark is the most interesting. Here's what we measured:

| Nodes | Time |
|------:|-----:|
| 5 | 35 µs |
| 10 | 133 µs |
| 25 | 1.1 ms |
| 50 | 5.7 ms |
| 100 | 30 ms |
| 250 | 337 ms |

These numbers improved dramatically when we switched from `ceil(log2(N))` to `3 * ceil(log2(N))` for the broadcast count. The SWIM paper calls this multiplier *lambda*. With lambda=1, updates expired before reaching all nodes, forcing extra gossip rounds. With lambda=3, updates survive long enough that convergence happens in fewer rounds: a case where doing more work per round means less total work. The scaling is roughly O(N² log N) in the benchmark, because we're simulating all N nodes sequentially. In a real deployment, nodes run concurrently, so the wall-clock convergence time is just O(log N) protocol intervals: about 3.5 seconds for a 1000-node cluster at 500ms intervals.

Run `cargo bench --bench gossip` to check for regressions. Criterion stores previous results in `target/criterion/` and reports whether performance changed. If you accidentally introduce an O(N²) loop where O(N) was expected, the benchmark will catch it before any user does.

For larger clusters, `cargo bench --bench gossip_large` measures full convergence at 500
and 1000 nodes. It keeps a sorted peer index as nodes learn about each other, so we're timing
the protocol rather than rebuilding and sorting every membership snapshot on every round.

What about 10,000 nodes? A real cluster distributes one 10,000-entry table to each machine.
Putting all 10,000 tables in one test process creates 100 million membership records and
asks one hosted runner to impersonate a datacentre. We tried it. It couldn't finish inside
90 minutes. `tests/gossip_10k.rs` therefore checks the real per-node contract: one Mustard node
learns 10,000 members through fixed-size messages, selects a probe target and makes every
update available in bounded dissemination batches. Full multi-node convergence remains
covered at 1,000 nodes. Different tests, different claims. Much less hand-waving.

### A thousand nodes in one process

Benchmarks time one node. The hollow-node harness (chapter 15) runs a real three-member council in one process and up to a thousand hollow nodes in another, each with real gossip, Raft, reporting and a placement reconciler, and a runtime that runs nothing. At 1,000 nodes the join didn't finish within six minutes in October, and took 250 s in November once other fixes landed. The fleet process sat at 720 to 800% CPU, and its 50 ms sleeps woke up to 1.8 s late.

The first question about a harness like that is which of its costs are real. A real node runs one gossip task in its own process, so O(N) work per node per change is O(N) per real node and O(N²) in a process that holds N of them. The fleet multiplies every per-node cost by N, and the starvation that follows is the harness's own: probes time out because the fleet can't run them in time, not because the nodes are slow. But the per-node costs it multiplies are real, and `sample` (macOS's sampling profiler, which records every thread's stack a thousand times a second) showed which: `publish_membership`, `membership_digest`, `BTreeMap::clone` on members' labels, the council's membership filter, the reconciler's ranking, and the directory clones. Those are the fixes above. The join time was a different matter: 140 s at 500 nodes too, where the fleet wasn't short of CPU at all. That one was the protocol, and the join timeline showed its shape.

Before and after, on the same Mac Studio with `qualify-hollow-nodes.sh --sizes 500,1000 --ports 36000-48000`. "Before" at 500 is a run on 30 November on the code this work started from; at 1,000 it's the run from the same code a few hours earlier, because a second attempt was stopped when another job pushed the host's load over 40.

| | 500, before | 500, after | 1,000, before | 1,000, after |
|---|---|---|---|---|
| Every node sees every member | 135 s | 21 s | 251 s | 33 s |
| Fleet CPU, join / steady | 113% / 164% | 76% / 98% | 360% / 721% | 190% / 343% |
| Council lists none of the 10% it lost alive | 23 s | 15 s | 57 s | 61 s |
| Every lost replica running again | 26 s | 17 s | 60 s | 63 s |
| Restarted nodes seen alive again | 6.6 s | 3.4 s | 30 s | 3.9 s |
| Report admissions that failed | 0 | 0 | 22,053 | 1,992 |

Two things the table doesn't fix. Failure handling at 1,000 nodes still took a minute, as it did before. The suspect was the dissemination budget: a hundred `Dead` rumours, thirty sends each, through eight slots per datagram. When we measured it in December the minute was gone, but the budget still set the pace; "A bigger budget for bad news" above has the measurement and the fix. And the failed admissions that are left are all resets on connect, the listen queue overflow the reporting section describes. Both runs are one process for the fleet on one shared machine, so the numbers are upper bounds for real hardware, as before.

### What's next

We have a working gossip protocol. Nodes discover each other, detect failures, and propagate membership changes. But gossip only gives us eventual consistency: every node eventually agrees on who's alive, but there's no single source of truth. For scheduling decisions, app deployments, and configuration changes, we need something stronger. That's where Raft comes in.

## Raft consensus

Gossip tells every node who's in the cluster. It doesn't tell them what should be running. If two nodes both think they're the scheduler, they'll make conflicting placement decisions, and now you have two copies of an app that should only have one, or zero copies of an app that should have two. You need a single source of truth, and you need agreement on who gets to update it.

That's consensus. Specifically, we use Raft, a protocol designed to be understandable. The original paper by Diego Ongaro and John Ousterhout ("In Search of an Understandable Consensus Algorithm", 2014) is worth reading in full; it's one of those rare academic papers that's actually pleasant to get through.

Here's the 60-second version. A Raft cluster has a leader and some followers. The leader accepts writes, appends them to a log, and replicates that log to followers. Once a majority (a quorum) acknowledges an entry, it's committed: guaranteed to survive crashes. If the leader dies, the remaining nodes hold an election. The candidate with the most up-to-date log wins. The new leader picks up where the old one left off. Clients only talk to the leader for writes; any node can serve reads.

We don't need Raft on all 10,000 nodes. Consensus is expensive: every write requires a round trip to a majority. We run Raft on a small "council" of 3 to 7 nodes, separate from the gossip layer. The council replicates desired state: which apps should run, where they should be placed, cluster-wide config. The other nodes learn about this through gossip and the reporting tree (covered later in this chapter).

### Standing on the shoulders of openraft

We're not implementing Raft from scratch. The openraft crate (v0.9) is a mature, async-native, tokio-compatible implementation with a clean trait-based adapter pattern. Implementing Raft correctly is notoriously fiddly: edge cases around log compaction and split votes alone would cost us weeks. (One thing it doesn't give us yet is pre-vote, the extension that stops a node returning from a partition from forcing an election. That's still on the to-do list.) openraft handles all of that and has been battle-tested by other projects.

What we do implement are three adapter traits that tell openraft how to store logs, apply entries to our state machine, and send messages between nodes:

1. **`RaftLogStorage`**: where the log entries and vote records live. We use an in-memory `BTreeMap` for now. Production would back this with disk.
2. **`RaftStateMachine`**: what happens when a committed entry gets applied. Our state machine maintains `DesiredState`: the set of apps, scheduling placements, and configuration the cluster should converge towards.
3. **`RaftNetworkFactory` + `RaftNetwork`**: how to send RPCs (append entries, vote requests, snapshot transfers) to other nodes. We start with an in-memory router for testing; TCP comes later.

The openraft API revolves around a type configuration macro:

```rust
openraft::declare_raft_types!(
    pub TypeConfig:
        D            = RaftRequest,
        R            = CouncilResponse,
        NodeId       = u64,
        Node         = CouncilNodeInfo,
        Entry        = openraft::Entry<TypeConfig>,
        SnapshotData = Cursor<Vec<u8>>,
);
```

This macro generates a type bundle that threads through the entire openraft API. `D` is the data you write to the log. `R` is what the state machine returns after applying an entry. `NodeId` and `Node` identify cluster members. `Entry` and `SnapshotData` control the wire format. If you've used associated types in Rust traits before, this is the same idea, just bundled into one declaration.

### The u64 problem

Our `NodeId` from the shared types module is a `String` newtype:

```rust
pub struct NodeId(pub String);
```

openraft requires its `NodeId` to be `Copy`. That's a hard constraint: the protocol needs to cheaply duplicate node IDs everywhere, and `Copy` guarantees this happens without allocation. `String` can't be `Copy` because it owns heap memory. Making a `String` `Copy` would mean copying the pointer without duplicating the buffer: a double-free waiting to happen. Rust won't let you.

So we use `u64` for Raft's internal node IDs and carry the human-readable name in a separate struct:

```rust
pub struct CouncilNodeInfo {
    pub addr: SocketAddr,
    pub name: String,
}
```

openraft attaches `CouncilNodeInfo` to each node in the membership. When we need to display node names in logs or map between the gossip layer (which uses `NodeId(String)`) and the Raft layer (which uses `u64`), the info struct is right there.

This is a pattern you'll hit often in Rust: a library requires a trait bound your type doesn't satisfy, so you introduce an adapter. In Go, you'd just pass an `int64` and a `string` separately and hope nobody mixes them up. In Rust, the type system makes the relationship explicit: `u64` is the identity, `CouncilNodeInfo` is the metadata, and openraft's `Node` trait ties them together.

### What goes in the log

Every mutation to the cluster's desired state is a `RaftRequest`:

```rust
pub enum RaftRequest {
    AppSpec { app_id: AppId, spec: Box<AppSpec> },
    AppDelete { app_id: AppId },
    SchedulingDecision(SchedulingDecision),
    ConfigSet { key: String, value: String },
    Noop,
}
```

`AppSpec` registers or updates an app. `AppDelete` removes one. `SchedulingDecision` records where replicas should run. `ConfigSet` handles cluster-wide key-value config. `Noop` exists for leader election: when a new leader takes over, it commits a no-op to establish its authority and advance the commit index.

Notice the `Box<AppSpec>` on the first variant. `AppSpec` is a large struct (800+ bytes with all its optional fields), while other variants are 72 bytes or less. Without the `Box`, clippy warns about `large_enum_variant`: the enum is sized for its largest variant, so every `Noop` would waste 800 bytes of stack space. Boxing the large payload puts it on the heap, so the enum itself stays small.

The state machine applies these entries in log order:

```rust
fn apply_request(&mut self, request: &RaftRequest) {
    match request {
        RaftRequest::AppSpec { app_id, spec } => {
            self.state.apps.insert(app_id.clone(), *spec.clone());
        }
        RaftRequest::AppDelete { app_id } => {
            self.state.apps.remove(app_id);
            self.state.scheduling.remove(app_id);
        }
        RaftRequest::SchedulingDecision(decision) => {
            self.state.scheduling
                .insert(decision.app_id.clone(), decision.placements.clone());
        }
        RaftRequest::ConfigSet { key, value } => {
            self.state.config.insert(key.clone(), value.clone());
        }
        RaftRequest::Noop => {}
    }
}
```

This early version committed one placement at a time. The current scheduler
commits a complete `SchedulingDecisions` pass with the log revision it used to
plan. Raft refuses stale plans and publishes the whole validated pass atomically,
so app placements and batch reservations share a capacity budget. The original
unguarded variant is refused; [batch scheduling](08-breaking-things-on-purpose.md#batch-scheduling)
explains the admission boundary.

Exhaustive `match`: add a new variant and the compiler forces you to handle it everywhere. Compare that to a `switch` in Go, where a forgotten `case` silently falls through to nothing.

### All or nothing, without copying everything

A placement pass is all or nothing: if its tenth decision is invalid, the first nine mustn't land either. Three other entries have the same rule: a job deployment's begin and its commit, and an approved agent proposal, each of which writes several apps. The first way we got there was the obvious one. Copy the whole `DesiredState`, apply the entry to the copy, and swap the copy in only if every part succeeded.

It was correct, and it cost the size of the cluster on every entry ([#2435](https://github.com/reliaburger/reliaburger/issues/2435)). `DesiredState` held plain `HashMap`s and `Vec`s, so the copy took every app spec, the image catalogue, the endpoint catalogue, the task arrays and the security state. It ran inside `apply`, under the state's write lock, on every voter and learner, on most two-second scheduler ticks. A pass that moved one app copied five thousand.

The fix has two halves. For a placement pass we didn't need a copy at all. A decision's checks never read what an earlier decision in the same pass wrote, apart from test-lease bookkeeping, so the state machine now checks every decision first and writes them all afterwards. The test leases get checked on a copy of the leases alone, which is committed with the pass.

The other three entries call back into the ordinary apply code on their staged copy, so splitting them would mean duplicating it. Instead we made the copy cheap. The large collections of `DesiredState` now sit behind a small wrapper:

```rust
pub struct Shared<T>(std::sync::Arc<T>);

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(std::sync::Arc::clone(&self.0))
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Clone> std::ops::DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        std::sync::Arc::make_mut(&mut self.0)
    }
}
```

`Deref` and `DerefMut` are the traits behind Rust's `*` operator, and the compiler calls them for you whenever you use a field or a method through the wrapper. That's called auto-deref: `state.apps.get(&id)` finds no `get` on `Shared`, so the compiler tries `Deref` and calls `HashMap::get` on what's inside. A Go programmer can think of embedding a struct, except that here the wrapper decides what happens on the way through. The same coercion turns a `&Shared<HashMap<..>>` into a `&HashMap<..>` when you pass it to a function that wants the latter.

The interesting half is `DerefMut`, which runs for every write. `Arc::make_mut` looks at the reference count. If this is the only handle on the value, it hands back a mutable reference to it, no copy. If another handle exists, it clones the value first, points this handle at the clone and hands that back. It's copy on write, enforced by the type system: you can't get a `&mut` to a value another copy can see.

So `state.clone()` now copies about twenty pointers. An entry staged on that copy pays for the collections it writes, once each, and nothing else. An app deployment copies the app maps, which it's about to change anyway; the image catalogue, the task arrays and the security state stay where they were. We hand-wrote `Clone` rather than deriving it, for two reasons. `#[derive(Clone)]` would ask for `T: Clone` even though cloning an `Arc` doesn't need it, and it would read as if it copied the collection.

There's one trap here. `DerefMut` doesn't know whether you'll write. `state.apps.get_mut(&id)` goes through `DerefMut` even when the key is missing, so if the map is shared at that moment, it gets copied for nothing. Inside `apply` that's rare, because nothing else holds the live state's collections for long. The snapshot builder does, and a reader that took a copy with `desired_state()` does, and then the next write to that collection pays for one copy. We took that trade.

The wrapper serialises as the value inside, so the snapshot format didn't change. `a_fixed_state_serialises_to_the_same_snapshot_bytes` pins the exact bytes of a small fixed state, taken before the change. The tests for the change itself look at pointers, not timings: `a_placement_pass_does_not_copy_state_it_does_not_touch` commits an image manifest, applies a placement pass and checks that the catalogue's `Vec` is the same allocation afterwards, and `deployments_and_proposals_do_not_copy_state_they_do_not_touch` does the same for the other three entries. The `council_apply` group in `benches/task_arrays.rs` times one one-app pass against states of 100, 1,000 and 10,000 apps; the line should be flat.

### Snapshots and the JSON key problem

When a follower falls far behind the leader's log, re-sending thousands of entries one by one is wasteful. Raft handles this with snapshots: the leader serialises the current state machine into a blob and sends it in one shot. The follower installs the snapshot and picks up replication from there.

Snapshots also persist to disk (redb) so a restarting node restores its applied state without replaying the whole log. That durability has a sharp edge worth calling out, because the first version got it dangerously wrong. On startup the state machine read the persisted snapshot blob and, if it failed to decode, treated it as *absent* and carried on with an empty `DesiredState`. That feels defensive ("corrupt data? ignore it and rebuild from the log"), but it's exactly backwards. Once a snapshot is taken, the log entries it covers are *compacted away*; there is no log to rebuild from. A snapshot blob that exists but won't decode therefore isn't "no state," it's "all your state, unreadable": every app spec, every CA key, every token. Booting empty in that situation doesn't recover the cluster, it silently erases it and then cheerfully re-schedules nothing. The rule for durable state that has no other source of truth is to **fail closed**: a present-but-corrupt snapshot now aborts startup with a corruption error so an operator restores from backup, rather than letting the node come up as a convincing, empty impostor of itself. "Absent" and "corrupt" are different states, and conflating them is how a reliability feature becomes a data-loss bug.

We serialise `DesiredState` to JSON. Simple, debuggable, good enough for testing. One wrinkle: `DesiredState` has `HashMap<AppId, AppSpec>` fields, and JSON requires object keys to be strings. `AppId` is a struct with `name` and `namespace` fields. Serialising it as a JSON key would require a custom string representation that's also reversible. Instead, we sidestep the problem:

```rust
mod map_as_vec {
    pub fn serialize<K, V, S>(map: &HashMap<K, V>, serializer: S)
        -> Result<S::Ok, S::Error>
    where
        K: Serialize + Eq + Hash,
        V: Serialize,
        S: Serializer,
    {
        let vec: Vec<(&K, &V)> = map.iter().collect();
        vec.serialize(serializer)
    }

    pub fn deserialize<'de, K, V, D>(deserializer: D)
        -> Result<HashMap<K, V>, D::Error>
    where
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let vec: Vec<(K, V)> = Vec::deserialize(deserializer)?;
        Ok(vec.into_iter().collect())
    }
}
```

This serialises `HashMap<AppId, AppSpec>` as a JSON array of `[key, value]` pairs instead of a JSON object. It's applied with serde's field-level attributes:

```rust
pub struct DesiredState {
    #[serde(serialize_with = "map_as_vec::serialize",
            deserialize_with = "map_as_vec::deserialize")]
    pub apps: HashMap<AppId, AppSpec>,
    // ...
}
```

The `'de` lifetime on the deserialise function is serde's way of tracking the lifetime of the input data. If you're deserialising from a borrowed `&str`, the `K` and `V` types could borrow from that string (if they contain `&str` fields). The `'de` lifetime makes this safe. Our types all own their data (they use `String`, not `&str`), so the lifetime doesn't change runtime behaviour, but serde's trait bounds require it regardless.

How many copies of a snapshot does a node hold? More than it needed to ([#2452](https://github.com/reliaburger/reliaburger/issues/2452)). The builder encoded the state to JSON, kept one copy of the bytes to hand to followers later, cloned them again for the redb write and returned the original to openraft. Each follower that needed the snapshot cloned the kept bytes once more. The kept bytes are an `Arc<Vec<u8>>` now, shared by the state machine and the redb write, so a build makes one extra copy, the one openraft's snapshot type insists on owning. Sending to a follower still copies, for the same reason: openraft 0.9 wants a `Cursor<Vec<u8>>` it can own, and a shared-bytes snapshot type would mean changing the transport too. The state itself is copied under a short read lock before the encode, which since the copy-on-write change above costs a few pointers.

### When the snapshot becomes the only copy

Failing closed on a snapshot that won't decode was half the fix. The Phase 12 review pointed out the other half: a snapshot that *does* decode can still be wrong. Flip one byte inside a stored string value and the blob is still perfectly valid JSON; it just describes a cluster that never existed. `serde_json` can't catch that, because there's nothing syntactically wrong to catch. And there's a second gap: if we ever change the snapshot layout, an old binary reading a new snapshot (or the reverse) has no way to notice. It would deserialise whatever fields happen to match and invent defaults for the rest.

So the persisted snapshot now travels in an envelope. Alongside the payload and the snapshot counter, the same redb table stores two more keys: a format version and a SHA-256 checksum of the payload bytes.

```rust
fn persist_snapshot(db: &Database, data: &[u8], index: u64) -> Result<(), redb::Error> {
    let checksum = snapshot_checksum(data);          // SHA-256 of the payload
    let wtx = db.begin_write()?;
    {
        let mut t = wtx.open_table(SNAPSHOT)?;
        t.insert(SNAP_DATA_KEY, data)?;
        t.insert(SNAP_INDEX_KEY, index.to_le_bytes().as_slice())?;
        t.insert(SNAP_VERSION_KEY, SNAPSHOT_FORMAT_VERSION.to_le_bytes().as_slice())?;
        t.insert(SNAP_CHECKSUM_KEY, checksum.as_slice())?;
    }
    wtx.commit()?;                                   // fsync: all four keys or none
    Ok(())
}
```

All four keys land in one write transaction, so they're always coherent: there is no window where the payload is new but the checksum is old.

That transaction also guards against a race the 0.3.0 review found (#2049). openraft builds a snapshot in a spawned task but installs one inline, so a follower can be building its own snapshot of log position 1,000 while the leader's snapshot of position 5,000 arrives. Each takes the state lock, bumps the counter, releases the lock and queues its fsync on the blocking pool, and nothing orders those two fsyncs. If the install's commit landed first, the build's older snapshot overwrote it, while openraft had already purged the log up to 5,000. The next start then found the log purged past the snapshot and refused. So before it writes, `persist_snapshot` reads the stored counter inside the same transaction and skips a write that isn't newer. The counter is taken under the state lock, so its order is the order of the states, and the check and the write can't be separated by another commit. `an_older_snapshot_committing_late_does_not_overwrite_a_newer_one` commits the two in the bad order and reopens the store. On load, the rules are strict. A checksum mismatch is a hard error naming both sums. A version we don't recognise is a hard error naming both versions. No cleverness, no "best effort". The operator gets told exactly what's wrong and the node refuses to start.

A store with a payload but no version key gets no special treatment either. We refuse it and leave the bytes where they are, so an operator can still recover them with a binary that understands them. A fixture test plants exactly that blob and checks both halves: the error, and the untouched payload.

Why SHA-256 rather than a cheaper CRC? Because `sha2` was already in the dependency tree and snapshots are written rarely (every few thousand log entries). Spending a millisecond hashing at snapshot time to make on-disk corruption *provable* at startup is a good trade. We're not defending against an attacker here, just against disks and torn writes, so no key, no signature; that's Chapter 10's problem.

There's a subtler invariant hiding behind all this. Once a snapshot is taken, openraft *purges* the log entries it covers; that's the whole point of compaction. The durable log remembers how far it purged (`last_purged`), and the snapshot remembers how far it applied (`last_applied`). Those two numbers must agree: everything purged must be covered. If the log says "I threw away entries up to index 500" and the snapshot only covers up to 300 (or is missing entirely), entries 301 to 500 exist nowhere. No amount of replication or retrying brings them back. Before the envelope work, a node in that state would boot happily with a silent 200-entry hole. Now startup cross-checks the boundary:

```rust
pub async fn validate_purge_boundary(
    log_store: &DurableLogStore,
    state_machine: &CouncilStateMachine,
) -> Result<(), SnapshotStoreError> {
    let Some(purged) = log_store.last_purged_log_id()? else {
        return Ok(()); // nothing ever purged: the log alone is complete
    };
    match state_machine.snapshot_last_applied().await {
        Some(applied) if applied.index >= purged.index => Ok(()),
        Some(applied) => Err(SnapshotStoreError::PurgedBeyondSnapshot {
            purged_index: purged.index,
            snapshot_index: applied.index,
        }),
        None => Err(SnapshotStoreError::PurgedWithoutSnapshot {
            purged_index: purged.index,
        }),
    }
}
```

The `let Some(purged) = ... else { return Ok(()); }` line is a *let-else*, new syntax if you're coming from C or Go. It reads: bind `purged` if the value is `Some`, otherwise run the `else` block, which must exit (return, break, or panic). It's the tidy way to peel a value out of an `Option` and bail early without nesting the rest of the function inside an `if let`.

The last piece is the bootstrap guard's freshness check. `is_fresh` used to return a plain `bool`, computed with `unwrap_or(None)`, meaning a redb read error quietly counted as "no vote, no log, must be a fresh node". Follow that thread: fresh node means bootstrap, bootstrap means initialise a brand-new single-node cluster, and now a node with a *damaged* store has elected itself a second leader next to the cluster it forgot it belonged to. That's the split-brain we fixed earlier in this chapter, reintroduced through the error path. The signature is now `Result<bool, StorageError>`, and startup treats an error as fatal. This is where Rust's `Result` earns its keep: once the return type says a read can fail, every caller is forced to write down what failure means: there's no Go-style `_` to silently drop it on the floor. "I can't read my store" and "my store is empty" are different answers, and only one of them should ever create a new cluster.

The test that ties the theme together does the full loop through the real startup path: bootstrap a node on durable storage, write state, trigger a snapshot, let openraft purge the log, then flip one byte in the stored payload and restart. The restart must return an error (the checksum mismatch) and never a plausible-looking empty cluster. A sibling test deletes the snapshot outright and expects the purge-boundary error instead. Corruption you can detect at startup is an incident; corruption you detect three weeks later is an archaeology dig.

One more thing about snapshots: they grow with the cluster. Encoding the whole `DesiredState` to JSON, or decoding a snapshot a follower receives, is CPU work that grows with that state, and it used to run on a Tokio worker thread. Building a snapshot did it while holding the state machine's write lock, too. A worker busy encoding can't run anything else, and on a small node the Raft core's heartbeats may be among the tasks waiting for it. The review behind [#2056](https://github.com/reliaburger/reliaburger/issues/2056) moved that work into `spawn_blocking`, along with the backup export's encoding and encryption and the durable log's reads (redb, decryption and decoding per entry, which openraft can ask for thousands at a time after a restart). Moving the encode wasn't enough on its own. Our first version took the write lock on the blocking thread with `blocking_write()`, Tokio's lock method for code that isn't async, and encoded while it held it. No worker thread stalled, but `apply` still waited for the lock, and every council write waits for `apply`. Now that writes have a 10-second deadline, an encode that takes a few seconds on a slow CPU could have made healthy writes time out. So the builder clones the state under a short `blocking_read()`, encodes the copy with no lock held, and takes the write lock only to store the result. If a snapshot from the leader was installed while it encoded, the installed one is newer, so the builder keeps it and hands that back. `a_snapshot_build_leaves_the_state_lock_free_while_it_encodes` checks, at the moment the encode starts, that the write lock is free. The fsync was already off the runtime: `persist_snapshot_blocking` does the same thing for the disk write.

### The file that outgrew its header

All that care about our own bytes didn't help when the store underneath us broke. The 0.2.1 soak cut the power to a node, and on the way back up Bun panicked inside redb before it had read a single key:

```
assertion failed: storage.raw_file_len()? >= header.layout().len()
```

It panicked on every start after that, so systemd gave up and the node was gone until someone wiped its Raft directory (#1024). Nothing we'd written was wrong. The file was.

redb keeps a header at the front of the file, and the header records the layout: how many regions the file holds, and so how long it must be. When a commit needs more room, redb 2 extended the file, wrote the pages, then wrote a header naming the bigger layout, and made all of it durable with one `fdatasync`. On ext4 that one call does two separate things. The header page is an overwrite of a block the file already owns, so it goes straight to disk. The file's new length (`i_size`) is metadata, so it waits for the journal to commit. Cut the power between the two and you wake up with a header that promises more file than there is. In our test that's a 34 MiB layout over a 1 MiB file. redb 2.6.3 checked that promise with `assert!`, and an assertion that fails at open time turns a recoverable store into a crash loop.

redb 4.2 closed that window: it now makes the longer file durable *before* any header can name the bigger layout, the same order it already used when shrinking. A cut part way through can only leave an old header over a longer file, and redb recovers from that on the next open. A file that's still shorter than its header (one redb 2 left behind, or one that a copy tool truncated) now gets a `StorageError::Corrupted` or an I/O error, which Bun reports and exits on, like any other unreadable store. So we upgraded from redb 2.6.3 to 4.4.0. Two tests in `durable_log.rs` build both crash images by copying a live store's file on either side of a growing commit, then cutting the copy to the other length. The short one panicked on redb 2.6.3, which is how we knew the test reproduced the soak. The other reopens with its vote and entries intact.

The upgrade changed redb's file format from v2 to v3, and redb 4 won't open v2 files. Before 1.0 we don't migrate, so this is one more line under the 0.2.1 `state` bump in `src/compatibility.rs`. A node refuses a 0.2.0 data directory before redb ever sees it.

The API change was one line per file, and it's a Rust lesson. redb 3 moved `begin_read` off `Database` and onto a `ReadableDatabase` trait, so `Database` and the new `ReadOnlyDatabase` can share it. The method still exists on `Database`, but the compiler wouldn't find it:

```
error[E0599]: no method named `begin_read` found for struct `Arc<redb::Database>`
    = help: items from traits can only be used if the trait is in scope
```

In Go, a method belongs to the type and is always callable. In Rust, a trait method is only callable where the trait is in scope, so the fix is to import it: `use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};`. It stops two crates' traits that define a method with the same name from clashing silently, and you can see from the imports which traits a file leans on. `ReadableTable` was already there for the same reason.

### One fsync per commit, not two

openraft tells the log store where the commit point is before it applies each committed batch: `save_committed(Some(log_id))`. The trait's default does nothing, because the pointer is optional for Raft's safety. A restarted node simply re-learns the commit point from the next leader. We persisted it anyway, in a redb write transaction of its own, which fsyncs. Appending the batch had already cost one fsync, so every committed batch cost two on every council member: one for the entries and one for an 8-to-20-byte pointer. On the appliance's eMMC, where each fsync is tens of milliseconds and the leader was already writing more than twice its daily budget (#2201), that's a lot of disk for very little data ([#2437](https://github.com/reliaburger/reliaburger/issues/2437)).

Why not just stop persisting it? Because Reliaburger reads it even if openraft doesn't need to. `relish council recover` rebuilds a dead council's state from a survivor's snapshot plus its log *up to the committed pointer*, and no further: entries past it were never agreed. Without a durable pointer, the last acknowledged write would vanish from a recovery.

So the pointer now waits in memory and rides on the next append. `write_entries` already opens a write transaction for the entries; if a pointer is waiting, it goes into `META` in that same transaction, and one fsync covers both. The pointer names an entry that was already on disk before this transaction, so it can never get ahead of the log. Two cases have no "next append". A council that goes quiet after a write gets a flush 1 second later (`COMMITTED_FLUSH_DELAY`), and a clean stop writes whatever is waiting. After a crash the pointer may be one batch behind, which costs openraft a re-apply and a crashed survivor's recovery its newest batch. The manual says so.

The clean-stop flush shows off one of Rust's best tools, `Drop`. The waiting pointer lives in a `CommittedPointer` behind an `Arc`, shared by every clone of the store (the Raft core holds one, each replication stream's reader another). Rust runs `Drop::drop` when the last `Arc` goes away, the way a C++ destructor runs, so "the last handle to the store was dropped" is exactly when the pointer must reach disk, and `impl Drop for CommittedPointer` does it there. There's no `defer` to remember at each call site, as there would be in Go. `Drop` can't be the only path, though. A process can exit before every replication task has dropped its reader, so the runtime also takes a `CommittedFlusher` and calls it after the council shuts down. The flusher, and the task that waits out the 1-second delay, hold a `std::sync::Weak`: a reference that doesn't count towards keeping the value alive. `weak.upgrade()` returns `Some(Arc)` while the store is still open and `None` once it's gone. A strong reference there would have kept the redb file open after the node stopped, and redb refuses a second open of a file the same process holds, so a node restarted in-process would have failed to start.

A `Weak` only helps until it's upgraded, though. The delayed flush upgrades it, then writes on the blocking pool, and for that fsync it holds a strong `Arc` like any other. If the council stops in that moment, the store's last handle drops, but the database stays open on the blocking thread until the commit finishes. `relish council recover` opens the store as soon as the council is down, and it found the file locked: "Database already open. Cannot acquire lock." It showed up once in a loaded `make ci`, then 9 times in 320 runs once we ran the test beside processes that fsync in a loop ([#2591](https://github.com/reliaburger/reliaburger/issues/2591)). A sleep or a retry before the reopen would only have made the window smaller. Instead, the store's close now waits for the flush. Each flush takes a lock, the `CloseGate`, before it upgrades, and holds it until its `Arc` is dropped again. `DurableLogStore` has a `Drop` of its own that takes the same lock. When `Arc::strong_count` shows it's the last handle, it marks the store closed, so no flush starts after it. Its fields drop as soon as `drop` returns, and with them the pointer and the database, so the file is closed before the caller's next line runs. The order inside the flush matters too. Rust drops local variables in reverse order of declaration, so the upgraded `Arc`, declared after the lock guard, is released before the lock is. A store handle waiting at the gate never wakes up to find a flush still holding the file. `dropping_the_last_handle_waits_for_a_flush_in_flight` holds a redb write transaction to park a flush inside its commit, drops the store on another thread and reopens the file. Before the gate it got `DatabaseAlreadyOpen`; with it, the file opens.

One bug of a kind usually means more, so we went looking for every other store a background task could hold open past its owner's drop. The Raft log and the snapshot store are the only redb databases left: the task ledger's index gave up its redb B-tree for an in-memory one, and the registry, the audit log, the metrics and the rollups write files nobody locks: Parquet for metrics, append-only logs for audit. The file locks elsewhere in `src/` are a different case: a write that owns one is meant to keep it until the write lands, so a cancelled caller can't let a second owner in halfway through. The snapshot store had the same hole, wider. openraft builds a snapshot in a task it spawns and never joins, and the builder kept the whole state machine, database included, behind an `Arc`. A node that stopped mid-build left `snapshot.redb` open until the build's commit finished. It now gets the same treatment. The state machine's handles own the database through a small `SnapshotStoreHandle`, and what the builder sees is a `SnapshotWriter`: a `Weak` and the gate, upgraded only for the commit. `dropping_the_last_handle_waits_for_a_snapshot_write_in_flight` parks a build inside its commit, drops the state machine and reopens the file.

The state itself sits behind a `std::sync::Mutex`, not Tokio's. It's touched in `Drop` and on the blocking pool, where an async lock can't be awaited, and it's held only to copy or set three fields, never across an `.await`. A generation counter stops a slow append that carried pointer 9 from marking pointer 10 as written.

`committing_a_batch_costs_one_fsync_not_two` counts durable commits with a test-only counter, behind `#[cfg(test)]` so the field doesn't even exist in a release build: ten appends and ten pointers used to cost 20 and now cost 10. `a_committed_pointer_survives_a_reopen_once_the_next_append_lands` checks the on-disk pointer is at least the previous batch's and never past the last entry, then reopens and finds the newest. `recovery_after_a_clean_stop_keeps_the_last_committed_write` runs the recovery path over a log written in openraft's order. While we were in there, `get_log_state`, `read_vote` and `read_committed` moved onto the blocking pool like every write: they used to read redb on the Raft core's own task.

### The in-memory log store

The log store is the simplest adapter. It stores entries in a `BTreeMap<u64, Entry>` keyed by log index:

```rust
struct LogStoreInner {
    vote: Option<Vote<u64>>,
    committed: Option<LogId<u64>>,
    log: BTreeMap<u64, Entry<TypeConfig>>,
    last_purged_log_id: Option<LogId<u64>>,
}
```

Why `BTreeMap` instead of `Vec`? After a snapshot purge, the log has a gap: indices 1 through 1000 get deleted, and the log starts at 1001. A `Vec` would either waste memory on empty slots or need index arithmetic. `BTreeMap` handles sparse indices naturally, gives us O(log N) lookups, and makes range queries trivial with `.range()`.

The `vote` field tracks which candidate this node voted for in the current term. Raft requires this to be durable: if a node votes for candidate A, crashes, and restarts, it must not accidentally vote for candidate B in the same term. In our in-memory store, "durable" means "until the process dies", which is fine for tests.

The `last_purged_log_id` is what you need after compaction. When the state machine takes a snapshot at log index 1000, entries 1 through 1000 can be purged. But we still need to know that the log *started* at 1001, so the field records where we left off.

### Testing consensus without a network

We tested gossip with `InMemoryNetwork`, a fake transport that routes messages between nodes in the same process. We use the same trick for Raft, but the shape is different. Gossip sends datagrams. Raft sends RPCs: request-response pairs where the caller blocks until the target responds.

The `InMemoryRaftRouter` holds a map of Raft handles:

```rust
pub struct InMemoryRaftRouter {
    rafts: Arc<Mutex<HashMap<u64, Raft<TypeConfig>>>>,
    partitions: Arc<Mutex<HashSet<(u64, u64)>>>,
}
```

When node 1 wants to send an `AppendEntries` RPC to node 3, it looks up node 3's `Raft<TypeConfig>` handle and calls its method directly. No serialisation, no TCP, no latency. The response comes back as the return value of a function call. This makes tests fast and deterministic.

The `partitions` set simulates network partitions. If `(1, 3)` is in the set, messages from node 1 to node 3 return `Unreachable`. Partitions are bidirectional: adding `(1, 3)` also adds `(3, 1)`.

One subtlety: `Raft<TypeConfig>` doesn't implement `Debug`. Rust requires `Debug` for `HashMap` values if you want to derive `Debug` on the containing struct. So we write a manual `Debug` impl:

```rust
impl fmt::Debug for InMemoryRaftRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryRaftRouter")
            .field("num_rafts", &"<opaque>")
            .field("partitions", &self.partitions)
            .finish()
    }
}
```

In Go, `fmt.Sprintf("%+v", router)` would just print the pointer. In Rust, you have to be explicit about what you can and can't display. It's more work upfront, but you never get surprised by accidental sensitive data in logs.

### The CouncilNode wrapper

Raw openraft is powerful but verbose. `CouncilNode` wraps it into the API the rest of Reliaburger actually needs:

```rust
pub struct CouncilNode {
    raft: Raft<TypeConfig>,
    raft_id: u64,
    state_machine: CouncilStateMachine,
}
```

The key methods:

- **`initialize(members)`**: called once on the very first node, with itself as the sole member. It becomes leader immediately (quorum of 1 = itself).
- **`write(request)`**: submits a `RaftRequest` to the leader. Returns `ForwardToLeader` if this node isn't in charge.
- **`add_learner(id, info)`**: adds a node that receives log replication but doesn't vote yet.
- **`change_membership(members)`**: promotes learners to voters, changing the quorum.
- **`desired_state()`**: reads the current state machine. Any node can serve this, not just the leader.

The `write` method shows a common pattern for wrapping library error types:

```rust
pub async fn write(&self, request: RaftRequest)
    -> Result<CouncilResponse, CouncilError>
{
    let result = self.raft.client_write(request).await;
    match result {
        Ok(resp) => Ok(resp.data),
        Err(e) => match e {
            RaftError::APIError(ClientWriteError::ForwardToLeader(fwd)) => {
                Err(CouncilError::ForwardToLeader {
                    leader: fwd.leader_id,
                })
            }
            other => Err(CouncilError::WriteFailed(other.to_string())),
        },
    }
}
```

We match on the specific error variant we care about (`ForwardToLeader`) and flatten everything else into a generic string. This is deliberate: the caller needs to know whether to retry on a different node, but doesn't need to distinguish between the dozen other failure modes openraft defines.

That listing is the first version. A later review ([#2055](https://github.com/reliaburger/reliaburger/issues/2055)) found the hole in it: `client_write` has no deadline. Picture a leader that proved it leads, then lost both followers to a partition. It proposes the entry, and the entry can't commit, because no quorum will ever acknowledge it. openraft keeps the write pending until a newer term reaches the leader, and that only happens when the partition heals. Every handler waiting on that write waits with it, and so does the lease reaper, so leases stop expiring for as long as the partition lasts. Today `write` gives up after `WRITE_TIMEOUT`, 10 seconds:

```rust
pub async fn write_within(
    &self,
    deadline: Duration,
    request: RaftRequest,
) -> Result<CouncilResponse, CouncilError> {
    tokio::time::timeout(deadline, self.write_unbounded(request))
        .await
        .unwrap_or(Err(CouncilError::WriteTimedOut { waited: deadline }))
}
```

`tokio::time::timeout` returns `Result<T, Elapsed>`, and here `T` is itself a `Result`. `unwrap_or` peels off the outer layer: an answer in time comes through as it is, and a late one becomes our own `WriteTimedOut`. Note that this `unwrap_or` can't panic, unlike `unwrap`. It takes the value to use instead. When the timeout fires, Rust drops the `write_unbounded` future, and with it openraft's pending `client_write`. That stops us waiting, but it doesn't take the entry back. If the leader already proposed it, it may still commit once the partition heals. So the error's message says "outcome unknown", not "failed", and the HTTP handlers answer 503 with that message. `write` is `write_within(WRITE_TIMEOUT, request)`. A deadline is a judgement about who's waiting, so callers pick their own. The scheduler's loop passes 5 seconds, so a stuck write can't hold up the next tick's placements, and the next tick plans again from committed state anyway. `relish apply` passes 60. A person is waiting on it, and an apply that stops halfway leaves them to work out how far it got, so its error says the outcome is unknown and that applying again is safe. The bootstrap passes 120. On a small box with eMMC storage the first fsyncs after boot can take many seconds, and nothing else is waiting yet. Its old 5-second retry loop now only covers the election race it was written for. `a_slow_first_commit_still_bootstraps_the_council`, in `src/cluster/runtime.rs`, makes every log append take 15 seconds and expects the bootstrap to finish.

`a_write_without_quorum_gives_up_at_the_write_timeout`, in `src/council/node.rs`, builds this case with the in-memory router: three voters, elections held so the followers don't depose anyone, and the leader cut off from both. Before the change the write never returned. The test runs on a paused clock (`#[tokio::test(start_paused = true)]`): when every task is waiting, Tokio moves the clock straight to the next timer, so a 10-second timeout costs no real time.

Ten seconds is a lot of time for one voter. It has no one to wait for: it appends the entry, fsyncs it, commits and applies. Yet on CI's coverage run a single-voter join-token write missed the timeout ([#3296](https://github.com/reliaburger/reliaburger/issues/3296)), on a runner writing about a gigabyte of coverage profiles a minute to a btrfs image on the same disk. On ext4 an fsync of one small file waits for the journal commit, and in `data=ordered` mode that commit first writes out other files' newly allocated data, here the image's. In a Lima VM on the Studio, with a writer filling such an image, a 4 KiB fsync in an unrelated directory took up to 4.9 seconds, and `relish init`, which fsyncs its keys, once took 30 seconds instead of 3. We found nothing in Bun that could hold the write that long, so the disk is the likeliest culprit. But the 503 couldn't say which, and Bun's log said nothing at all. So the durable log now times each append, and one that takes a second or more prints `raft: appending 1 log entry took 12345 ms`. `slow_append_warning` builds the line, kept apart from the append so `a_slow_log_append_is_reported_and_a_quick_one_is_not` can test it without a slow disk.

### Bootstrap: the loneliest node

How does a cluster start from nothing? If you need a majority to elect a leader, and you start with zero nodes, you're stuck. Raft solves this with an explicit initialisation step.

The first node starts a 1-member Raft group:

```rust
let mut members = BTreeMap::new();
members.insert(1, node_info(1));
nodes[0].initialize(members).await.unwrap();
```

With one member, quorum is 1 (itself), so it immediately becomes leader. It can accept writes: deploy an app, set config, record scheduling decisions. There's no "pre-Raft" special mode. From the very first node, all state changes go through Raft. One code path, always.

The tradeoff: a 1-node council has zero fault tolerance. If that node dies, everything is gone. But that's inherent to having one physical machine. You can't tolerate failures you don't have redundancy for. As soon as a second and third node join, the council grows and real fault tolerance kicks in.

### Growing the council

Growth happens in two steps: add a learner, then promote it to voter.

```rust
// Leader adds node 2 as a learner.
leader.add_learner(2, node_info(2)).await.unwrap();

// Node 2 catches up on the log via replication...

// Leader promotes all three to voters.
leader.change_membership(BTreeSet::from([1, 2, 3])).await.unwrap();
```

Why the learner phase? If you immediately add a new node as a voter, it has an empty log. The cluster now needs this node's vote for quorum, but the node can't meaningfully participate: it doesn't know what's been committed. Worse, the cluster might lose availability while the new node downloads gigabytes of log. The learner phase lets the new node receive replication and catch up *before* it gets a vote.

The progression is:

1. **1 node**: leader by definition. Quorum = 1. Zero fault tolerance, but you can write.
2. **2 nodes**: quorum = 2. Losing either blocks writes. Still fragile.
3. **3 nodes**: quorum = 2. Losing one node is survivable. This is the minimum production topology.
4. **5 nodes**: quorum = 3. Tolerates 2 failures.
5. **7 nodes**: quorum = 4. Tolerates 3 failures. This is our upper bound.

Beyond 7, more council members means slower commits (more nodes to wait for) without meaningful benefit. Additional nodes join the gossip layer but stay out of the council.

### Testing the full lifecycle

The integration tests exercise the complete lifecycle: bootstrap, growth, replication, failover, and partitions. Here's the pattern they all follow:

```rust
async fn create_cluster(n: u64) -> (Vec<CouncilNode>, InMemoryRaftRouter) {
    let router = InMemoryRaftRouter::new();
    let mut nodes = Vec::new();
    for id in 1..=n {
        let network = InMemoryRaftNetworkFactory::new(id, router.clone());
        let node = CouncilNode::new(id, fast_config(), network,
            MemLogStore::new(), CouncilStateMachine::new())
            .await.unwrap();
        router.register(id, node.raft().clone()).await;
        nodes.push(node);
    }
    (nodes, router)
}
```

Each test creates a cluster, initialises it, waits for a leader, and then does something interesting.

The failover test shuts down the leader and checks that a new one gets elected:

```rust
// Shut down the leader.
nodes[(leader_id - 1) as usize].shutdown().await.unwrap();

// Surviving nodes elect a new leader.
let new_leader = wait_for_leader_refs(&remaining, Duration::from_secs(5),
    Some(leader_id)).await;
assert!(new_leader.is_some());
assert_ne!(new_leader.unwrap(), leader_id);
```

The `Some(leader_id)` argument to `wait_for_leader_refs` tells the helper to ignore the old leader's ID. Without this, surviving nodes might briefly report the old leader before they notice it's gone and trigger an election. A subtle race condition that would make the test flaky.

The partition test is the most complex. It splits a 5-node cluster into a majority (3 nodes) and a minority (2 nodes), verifies the majority can still write and the minority can't, then heals the partition and verifies convergence:

```rust
// Partition: isolate nodes 4 and 5 from 1, 2, 3.
for &m in &[4, 5] {
    for &j in &[1, 2, 3] {
        router.partition(m, j).await;
    }
}

// Majority writes succeed.
ml.write(RaftRequest::ConfigSet {
    key: "after".to_string(),
    value: "partition".to_string(),
}).await.unwrap();

// Minority doesn't see the write.
let minority_state = nodes[3].desired_state().await;
assert!(!minority_state.config.contains_key("after"));

// Heal and wait for convergence.
router.heal().await;
tokio::time::sleep(Duration::from_millis(2000)).await;

// Now everyone has everything.
for node in &nodes {
    let state = node.desired_state().await;
    assert_eq!(state.config.get("after").map(String::as_str),
        Some("partition"));
}
```

This is the fundamental Raft guarantee: as long as a majority is connected, the cluster makes progress. The minority falls behind but catches up automatically when connectivity is restored. No manual intervention, no data loss.

The test configuration uses aggressive timers (50ms heartbeat, 200-400ms election timeout) so elections happen quickly. In production, you'd use longer intervals to avoid unnecessary elections during brief network hiccups.

### What we built

The council module is about 700 lines of Rust across 6 files, plus its tests. Here's what each file does:

| File | Lines | Purpose |
|------|------:|---------|
| `types.rs` | 225 | Type config, request/response envelopes, desired state model |
| `log_store.rs` | 200 | In-memory log and vote storage |
| `state_machine.rs` | 215 | Applies entries, builds and installs snapshots |
| `network.rs` | 145 | In-memory RPC routing with partition simulation |
| `node.rs` | 165 | High-level API wrapping openraft |
| `mod.rs` | 38 | Module root, error enum, re-exports |

Most of the complexity lives in the tests, not the implementation. The adapter code is straightforward: openraft does the hard work. What we get for our 700 lines is a replicated state machine with automatic leader election, log compaction, and partition tolerance. Try building that from scratch in a weekend.

### What's next

We have gossip for membership and Raft for consensus. The next pieces connect them: council selection decides which gossip members become Raft voters, the reporting tree gets runtime state from workers to the council, and the Meat scheduler turns desired state into placement decisions. Gossip is the nervous system, Raft is the brain. Now we need the decision-making.

## Choosing the council

The Raft council can grow from 1 to 7 members, but who gets promoted? In a small cluster you might pick nodes manually. In a 5,000-node deployment, that doesn't scale. We need an algorithm that examines the membership table and produces a ranked list of candidates.

Council selection is a pure function. It takes a snapshot of the membership table, the current council roster, a target size, and some configuration. It returns a list of node IDs, best candidates first. No Raft calls, no gossip mutations, no async. The caller (the agent integration layer we'll build later) reads the output and drives `add_learner()` and `change_membership()` on the Raft node.

### Four criteria

The algorithm evaluates candidates on four things, in priority order.

**Stability.** Older nodes rank first. A node that joined 30 seconds ago might be flapping (restarting repeatedly, hitting a boot loop, or just barely connecting), and we'd rather a node with a track record made quorum decisions. The age is `now.duration_since(node.first_seen)`, where `first_seen` is set when the node first appears in the membership table via gossip. The selection function can also refuse nodes younger than `min_node_age`, and its default is 10 minutes, but the cluster runtime that `bun --cluster` runs sets it to zero: a fresh cluster has to form a council at all before it can be choosy about one. So age orders candidates without blocking them. We'll come back to why in "Trying it yourself" below.

**Resource availability.** A council member runs the Raft engine, stores the log, applies entries to the state machine. That's not free. If a node is already at 95% CPU, adding council duties might push it over the edge. So `select_council_candidates` skips a node whose `ResourceSummary` shows CPU above 90% or memory above 85%. The catch is that gossip doesn't carry a `ResourceSummary` yet. Outside tests every member's `resources` is `None`, and selection treats a node that reported nothing as eligible, so today this check never refuses anyone. It's ready for the day nodes gossip their resources, which is a feature of its own.

What about nodes that haven't reported resources yet? They're eligible. We'd rather have a council than wait for numbers gossip doesn't carry, so a missing report counts as "no objection", and the thresholds apply only once a node reports.

**Zone diversity.** If all your council members are in the same rack and that rack loses power, your entire consensus layer dies. The algorithm collects the zones already represented in the current council (from the `"zone"` label in each node's labels map), then ranks candidates from *unrepresented* zones higher. A candidate in zone-c when the council already has members in zone-a and zone-b is more valuable than another zone-a candidate.

Candidates without a zone label don't get the diversity bonus. No label means no diversity information, so they rank the same as candidates in an already-represented zone.

**Deterministic tiebreak.** After filtering and scoring, multiple candidates might look identical: same zone novelty, same approximate age. The sort uses node ID (lexicographic) as the final tiebreaker. This is fully deterministic: same inputs, same output, every time. No randomness, no hash seeds. If you're debugging why node "beta" was chosen over node "gamma", you can reproduce the decision exactly by replaying the same membership table.

### The sort

The implementation is a single `sort_by` call with chained comparators:

```rust
candidates.sort_by(|a, b| {
    let a_novel = a.labels.get(&config.zone_label_key)
        .is_some_and(|z| !council_zones.contains(z.as_str()));
    let b_novel = b.labels.get(&config.zone_label_key)
        .is_some_and(|z| !council_zones.contains(z.as_str()));

    b_novel.cmp(&a_novel)                           // novel zones first
        .then_with(|| a.first_seen.cmp(&b.first_seen))  // oldest first
        .then_with(|| a.node_id.cmp(&b.node_id))        // lexicographic
});
```

`then_with` is Rust's way of chaining comparison keys. If the first comparison is `Equal`, it evaluates the next one. If that's also `Equal`, the next. The chain terminates at `node_id`, which is unique, so no two candidates ever compare equal. This gives us a total order: no ambiguity, no instability in the sort.

`is_some_and` is a method on `Option<T>` that returns `false` for `None` and applies the predicate for `Some`. It replaced the `map_or(false, |x| ...)` pattern in Rust 1.70. Cleaner to read, same semantics.

Comparing `bool` values works because `false < true` in Rust. So `b_novel.cmp(&a_novel)` puts `true` (novel) before `false` (not novel).

### Making time testable

The age check needs the current time. We could call `Instant::now()` inside the function, but then we can't write deterministic tests. Instead, we pass `now: Instant` as a parameter:

```rust
pub fn select_council_candidates(
    membership: &MembershipTable,
    current_council: &[NodeId],
    target_size: usize,
    config: &CouncilSelectionConfig,
    now: Instant,
) -> Vec<NodeId>
```

In production, the caller passes `Instant::now()`. In tests, we control both `now` and `first_seen` to create precise age differences:

```rust
let now = Instant::now();
let old = Duration::from_secs(700);
// This node's first_seen is 700 seconds before `now`.
add_node(&mut table, "old", 1, now, old, None, Some(healthy_resources()));
```

The test helper calls `table.apply_update(&update, now - age)`, which sets `first_seen` to a point in the past. When the algorithm computes `now.duration_since(first_seen)`, it gets exactly 700 seconds. No sleeps, no mocking, no global time override.

This is a general Rust pattern worth internalising: when a function depends on something external (time, randomness, I/O), pass it as a parameter instead of reaching for it internally. You get testability for free and the function signature documents its dependencies.

### Testing the algorithm

The test suite exercises each filter individually. Here's the zone diversity test:

```rust
#[test]
fn prefers_novel_zones() {
    let now = Instant::now();
    let mut table = MembershipTable::new();
    let old = Duration::from_secs(700);

    // Council member already in zone-a.
    let council_id = add_node(&mut table, "council-1", 1, now, old,
        Some("zone-a"), Some(healthy_resources()));

    // Two candidates: zone-a (same) and zone-b (novel).
    let _same_zone = add_node(&mut table, "candidate-a", 2, now, old,
        Some("zone-a"), Some(healthy_resources()));
    let novel_zone = add_node(&mut table, "candidate-b", 3, now, old,
        Some("zone-b"), Some(healthy_resources()));

    let result = select_council_candidates(
        &table, &[council_id], 3, &default_config(), now);
    assert_eq!(result[0], novel_zone);
}
```

The council already has a member in zone-a. Two candidates apply: one also in zone-a, one in zone-b. The algorithm should pick zone-b first because it adds diversity. Both candidates are old enough, have healthy resources, and aren't on the council. The only differentiator is zone novelty.

The bounds tests verify clamping: asking for target size 1 gets clamped to the minimum of 3, asking for 20 gets clamped to the maximum of 7. And the empty-result tests verify that the algorithm gracefully returns nothing when the council is already full or no candidates pass the filters.

### What's next

Council selection produces a ranked list of candidates. The agent integration step will wire this into the actual Raft membership changes: calling `add_learner()` for each selected candidate, waiting for them to catch up, then promoting them with `change_membership()`. Before that, we need the reporting tree: how worker nodes get their runtime state to the council, and how the council aggregates it for the leader.

## Looking at the cluster

We have gossip, Raft consensus, and a council selection algorithm. That's a lot of internal machinery with no way for an operator to peek inside. Before wiring the subsystems together, let's add two CLI commands: `relish nodes` (list gossip members) and `relish council` (show Raft state). Building the full pipeline now means we can test it in isolation, and when the agent integration step connects the real data sources, the commands just work.

### The pipeline

Every Relish command follows the same path: CLI binary → HTTP client → axum API endpoint → agent command channel → oneshot response. We saw this pattern in Chapter 1 with `relish status`. The cluster commands are identical, just with different types.

The CLI binary parses the subcommand:

```rust
/// List cluster nodes and their gossip state.
Nodes,
/// Show council (Raft) composition and status.
Council,
```

Each command calls a function in `commands.rs`, which creates a `BunClient` pointing at `localhost:9117` and calls the relevant method. The client sends an HTTP GET, the axum handler turns that into an `AgentCommand`, sends it over the `mpsc` channel, and awaits the `oneshot` response. The agent processes the command and sends back the data.

### Wire types vs internal types

The gossip layer uses `NodeMembership` internally, with `Instant` for timestamps and `NodeId` as a newtype wrapper. None of that serialises cleanly to JSON. So we define separate wire types (flat structs with strings and integers) that travel between the agent and the CLI.

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeStatus {
    pub node_id: String,
    pub address: String,
    pub state: String,
    pub incarnation: u64,
    pub is_council: bool,
    pub is_leader: bool,
    pub labels: BTreeMap<String, String>,
}
```

Same idea for `CouncilStatus`: it captures the Raft term, leader name, member list, and app count as plain types. The agent handler converts from internal types to wire types when the subsystems are connected. For now, the handlers return empty data.

### Stubs before wiring

The Bun agent doesn't have a membership table or Raft node yet. That's the agent integration step. So the handlers return empty responses:

```rust
AgentCommand::Nodes { response } => {
    // TODO(Phase 2): return real membership from mustard
    let _ = response.send(Vec::new());
}
```

The CLI handles the empty case with a short message:

```
$ relish nodes
no cluster nodes (single-node mode)

$ relish council
Leader: (none)
Term:   0
Apps:   0

no council nodes (single-node mode)
```

This isn't a stub in the "unfinished code" sense. The pipeline is complete and tested end-to-end. The data source is the only thing missing. When Step 9 connects the gossip and Raft subsystems to the agent, these commands will start returning real data without changing a single line in the CLI, client, or API layer.

Both commands support `--output json` and `--output yaml` from day one, so scripting against the cluster state works the moment we have real data flowing through.

## The reporting tree

We have gossip for membership and Raft for desired state. But there's a gap: how does the leader know what's actually running on each worker node? A node might have three apps running, one healthy and two crashing. It might be low on memory or have unusual CPU usage. This runtime state is variable-size, and the design doc is unambiguous: variable-size payloads do not go over gossip. Gossip messages are fixed-size UDP datagrams. If we started stuffing app lists into PING/ACK exchanges, we'd blow past the 1400-byte limit that avoids IP fragmentation, and gossip convergence would suffer.

So we need a third communication layer: the reporting tree.

### The architecture

The reporting tree is hierarchical. Each worker node is assigned to exactly one council member as its "parent." Workers send a full `StateReport` to their parent every 5 seconds. Council members aggregate the reports from their assigned workers and make the data available via a `tokio::sync::watch` channel.

```
                ┌────────────┐
                │   Leader   │
                └─────┬──────┘
          ┌───────────┼───────────┐
          ▼           ▼           ▼
    ┌──────────┐ ┌──────────┐ ┌──────────┐
    │Council-A │ │Council-B │ │Council-C │
    └────┬─────┘ └────┬─────┘ └────┬─────┘
     ┌───┼───┐    ┌───┼───┐    ┌───┼───┐
     ▼   ▼   ▼    ▼   ▼   ▼    ▼   ▼   ▼
    W1  W2  W3   W4  W5  W6   W7  W8  W9
```

With a council of 5 and 10,000 nodes, each council member aggregates reports from about 2,000 workers. That's 2,000 reports of 1-10 KB each, every 5 seconds. Plenty manageable.

That's the design, and the `src/reporting/` module below can build it. It isn't what a running cluster does, though. When `bun --cluster` wires the worker up, it hands the `ReportWorker` a council list with exactly one entry: the current Raft leader (`spawn_leader_target_maintainer` in `src/cluster/runtime.rs`). So production is a flat star. Every worker, voters included, reports straight to the leader, and only the leader's aggregator ever receives anything. The two-level tree is planned ([#364](https://github.com/reliaburger/reliaburger/issues/364)). Until it lands, the leader's report listener carries the whole fleet. It used to refuse report connections from about 500 nodes up; since [#1411](https://github.com/reliaburger/reliaburger/issues/1411) it makes excess senders wait instead, and chapter 15 tells that story.

Waiting has a limit of its own, and the 1,000-node hollow fleet found it (#1413). Thousands of reports a minute failed with `TCP connect ... Connection reset by peer`: refused before the leader's code ever saw them. Every report was a TCP connection of its own, three per node per five-second tick, so a thousand nodes opened about 600 a second to one port. Polling `netstat -Lan` (which prints each listening socket's queue as `queued/incomplete/limit`) every ten seconds during the run showed the leader's report listener at 116, 125 and then 128 of 128. A connection the kernel has finished but nobody has `accept`ed yet waits in that queue, and when it's full, macOS answers the next one with a reset. The 128 is `kern.ipc.somaxconn`, macOS's cap on every listen queue whatever the program asks for (tokio asks for 1,024; Linux's default cap is 4,096). The queue filled because the accept loop deliberately stops accepting while all 64 of its pending slots wait for a whole frame, and in the hollow fleet the senders are a thousand nodes sharing one starved runtime, so their frames arrive late. Two of the three causes are the harness's (one process for the whole fleet, and macOS's defaults); the third, a connection per report, was ours, and it's what the reporting tree (#364) or a long-lived connection per worker would remove.

### One connection per worker

We took the long-lived connection ([#2605](https://github.com/reliaburger/reliaburger/issues/2605)). The reporting tree would remove the bottleneck too, but it changes who aggregates what. A connection that stays open is a much smaller change: a worker opens one connection to the leader and sends every report over it, the same length-prefixed frames as before, each acknowledged with one byte before the next goes. A thousand nodes then hold a thousand open connections instead of opening 600 new ones a second.

Three things have to stay true for that to be safe.

**The sender has to notice a dead connection.** The leader closes a connection when it restarts, when it has heard nothing for 30 seconds (`SERVER_IDLE_TIMEOUT`), and after 60 seconds whatever happens (`SERVER_CONNECTION_MAX_AGE`). The sender retires its own connection a little earlier, after 20 seconds idle or 50 seconds open, so it's rarely the one caught out. When it is, the write or the acknowledgement fails at once, and the sender sends the same report again over a fresh connection: reports are idempotent, so a duplicate costs nothing. If the fresh dial fails too, because the connect or the TLS handshake fails or a frame's deadline passes, the leader is down, unreachable or stalled, and dialling it three times per tick would only stack up timeouts, so the sender waits: 200 ms after the first failure, doubling up to 4 s, always under the five-second report interval so a leader that comes back gets the next tick's report. A leader that answers and then closes the connection without an acknowledgement (its queue stayed full past the frame's deadline) is reachable, so it gets no backoff; the first loaded run after the change found that one, when a single unacknowledged report made the sender drop the rest of its tick (`a_leader_that_closes_without_acknowledging_is_dialled_again_at_once`). A report to a different address, which is what a leader change looks like from the worker, drops the old connection and dials the new leader straight away.

**One slow sender can't hold anyone else up.** Each connection gets a task of its own on the leader, for as long as it stays open. The accept loop only accepts; it never reads a frame. A sender that stops halfway through a frame holds its own task and nothing else, and its connection closes when the frame's ten-second deadline passes.

**Authentication can't get weaker.** This is the part that's easy to get wrong. With a connection per report, every report ran a TLS handshake, and every handshake checked the worker's certificate against the live CRL. A connection that lives for a minute checks once. So the listener checks again before every frame, the way the Raft transport does since it started reusing connections ([#928](https://github.com/reliaburger/reliaburger/issues/928)): `still_admitted` reads the chain the peer presented out of the TLS session, asks the `CrlHandle` whether anything in it has been revoked or retired, and checks the leaf hasn't expired. A revoked worker's next report on its open connection is refused and the connection closed; its next dial fails the handshake. The one thing the per-frame check can't see is a change of trust set (a CA rotation), and the 60-second maximum age bounds that.

The sender keeps its connection in a `tokio::sync::Mutex<SenderState>`, and here ownership does the real work. A send *takes* the connection out of the mutex, uses it, and puts it back only once the frame has been acknowledged:

```rust
let reusable = state
    .connection
    .take()
    .filter(|connection| connection.reusable_for(target, now));
```

`Option::take` moves the value out and leaves `None` behind, so while a send holds the connection, nobody else can see it. If the worker's shutdown drops the send future halfway through a frame, the connection is dropped with it, closing the socket. The next send can't pick up a connection with half a frame on it, because there's no way to reach it: the type system has already thrown it away. `filter` does the same for a connection that doesn't fit, one to the old leader or one that's been idle too long; it's dropped, and dropping a `TcpStream` closes it. The lock is never held across an `.await` that does I/O, so there's nothing for it to block.

On the leader's side, the per-connection memory needs a bound of its own. With a connection per report, at most 128 connection tasks could each be reading a frame of up to 1 MiB. With a long-lived connection per worker there are thousands of tasks, and if each could hold a megabyte the listener could need gigabytes. So a frame takes its bytes from a shared budget, `MAX_FRAME_BYTES_IN_FLIGHT` (64 MiB), as soon as its length prefix arrives and before anything is allocated. `Semaphore::acquire_many_owned(len)` takes one permit per byte, which is a nice trick: a semaphore doesn't care what its permits stand for. Established connections are capped at `MAX_REPORT_CONNECTIONS` (4,096); the pending budget for connections that haven't delivered their first frame stays as it was.

The four tests that drove it are in `src/reporting/transport.rs`: `reports_from_one_worker_reuse_one_connection` counts the leader's accepts after five reports; `a_broken_connection_reconnects_and_the_next_report_gets_through` uses a fake leader that closes after one frame and checks that the next two share a second connection; `a_leader_change_moves_the_connection` checks that the old leader's connection is gone; and `a_stalled_sender_does_not_block_other_workers_reports` parks 80 connections halfway through a frame and checks that another worker's reports still arrive within a second, and that a parked one, when it resumes, is served on the connection it already has. `revoking_a_worker_stops_reports_on_its_open_connection` in `tests/reporting_tcp.rs` checks the CRL part over real mTLS.

Did it work? We ran the 1,000-node hollow fleet with the old and new code on the same laptop, watching the leader's reporting port with `netstat` every couple of seconds ([the record](../qualification/2026-12-12-gossip-1000-rumour-queue.md#part-2-the-leaders-report-listener-13-december-2026)). Before, the port carried up to about 14,900 sockets in `TIME_WAIT`, one for every recent report, and on a busy host the listen queue sat at 128 of 128 in 30% of the samples while 24,512 reports failed. After, it held one established connection per node, 1,003 at most, about 400 in `TIME_WAIT` in steady state, and the deepest listen queue we saw was 6. No report failed in three of the four runs, two of them with the load average near 40. The fourth, at a load of 110, found the backoff bug above.

The wire format of a frame didn't change, but what a connection means did: an older sender gets one report through per connection, and a newer sender talking to an older leader would see every reused connection closed under it. So it needs a `protocol` bump in `src/compatibility.rs`. It shares the one 0.4.0 already made (one bump per release), and a cluster has to be on one version.

### Parent assignment

Parent assignment is deterministic. Given the same worker ID and the same council member list, every node in the cluster computes the same parent independently. No coordination needed.

The formula is simple: sort the council members by `NodeId` (they implement `Ord`), hash the worker's `NodeId`, and take the modulo:

```rust
pub fn assign_parent(worker_id: &NodeId, council_members: &[NodeId]) -> Option<NodeId> {
    if council_members.is_empty() {
        return None;
    }

    let mut sorted: Vec<&NodeId> = council_members.iter().collect();
    sorted.sort();

    let hash = fnv1a_64(worker_id.0.as_bytes());
    let index = (hash % sorted.len() as u64) as usize;

    Some(sorted[index].clone())
}
```

Why sort? Because different nodes might learn about council members in different orders through gossip. If node A sees `[c3, c1, c2]` and node B sees `[c1, c2, c3]`, they'd compute different parents for the same worker. Sorting eliminates that problem.

The hash deserves a confession. The first version used `std::collections::hash_map::DefaultHasher`, with a comment arguing that SipHash is deterministic within the same binary, all nodes run the same binary, so cross-node agreement is guaranteed. And if we ever needed mixed binary versions, that was "a problem for another day". That day arrived with Phase 14's self-upgrade, where old and new binaries coexist in one cluster by design, and the standard library explicitly reserves the right to change `DefaultHasher`'s algorithm between Rust releases. Two toolchains, two trees, and workers quietly reporting to a member that isn't expecting them. The Phase 12b review flagged it (finding CP10), and the fix is `fnv1a_64`: FNV-1a is a published, fixed algorithm, about four lines of fold-and-multiply, and a test now pins the exact worker-to-parent mapping so it can never drift again. The lesson generalises: anything two independently built binaries must agree on needs an algorithm you control, not one the standard library merely lends you.

### The StateReport

A `StateReport` contains everything the leader needs to know about a worker's runtime state:

```rust
pub struct StateReport {
    pub node_id: NodeId,
    pub timestamp: SystemTime,
    pub running_apps: Vec<RunningApp>,
    pub cached_specs: Vec<CachedSpec>,
    pub resource_usage: ResourceUsage,
    pub event_log: Vec<NodeEvent>,
}
```

Each `RunningApp` carries the app name, instance index, image, port, health status, uptime, and resource usage. The `ReportHealthStatus` enum is distinct from `bun::health::HealthStatus` on purpose. The probe-level health status tracks individual check results (HTTP 200, timeout, connection refused). The report-level status summarises the outcome: is the instance healthy, unhealthy, starting, or unknown?

```rust
pub enum ReportHealthStatus {
    Healthy,
    Unhealthy { consecutive_failures: u32 },
    Starting,
    Unknown,
}
```

The wire type has an `event_log` for event reporting, but the agent doesn't fill it yet, so it travels empty. The receiver refuses a report with more than 100 events rather than truncating it, and `max_events_per_report` only accepts 100 until something produces events. The sender also checks the complete encoded size against a 1 MiB limit before it allocates a buffer (Chapter 11 has the details).

### The transport trait

We follow the same pattern as `MustardTransport`: define a trait, implement an in-memory version for testing, and add real TCP later.

```rust
pub trait ReportingTransport: Send + Sync {
    fn send(
        &self,
        target: SocketAddr,
        message: &ReportingMessage,
    ) -> impl Future<Output = Result<(), ReportingError>> + Send;

    fn recv(
        &self,
    ) -> impl Future<Output = Option<(SocketAddr, ReportingMessage)>> + Send;
}
```

`InMemoryReportingNetwork` has the same structure as its gossip counterpart: `Arc<Mutex<NetworkInner>>` with per-address inboxes and partition injection for chaos testing. This is a bit of repetition, but keeping the transport implementations separate means we can evolve them independently. Gossip uses UDP; the reporting tree uses TCP with postcard encoding.

### The worker side

On each non-council node, a `ReportWorker` runs as a spawned task. Its event loop is straightforward:

```rust
loop {
    tokio::select! {
        _ = self.shutdown.cancelled() => break,
        _ = interval.tick() => {
            self.send_report().await;
        }
        result = self.council_rx.changed() => {
            if result.is_ok() {
                self.update_parent();
            }
        }
    }
}
```

Two things can happen: the interval fires (time to send a report) or the council membership changes (time to re-hash and possibly connect to a different parent).

How does the worker get the data for the report? It can't just reach into the `WorkloadSupervisor` because the supervisor is owned by the `BunAgent` event loop. Instead, the worker sends a snapshot request over a channel and waits for the response. This follows the same request-response pattern we already use for `AgentCommand::Status`:

```rust
pub struct CollectSnapshotRequest {
    pub response: oneshot::Sender<AgentSnapshot>,
}
```

The agent builds the snapshot during one iteration of its `tokio::select!` loop, so the snapshot is point-in-time consistent. No partial state, no lock contention.

### The council side

On each council member, a `ReportAggregator` runs as a spawned task. It receives reports, stores the latest one per worker, and publishes the aggregated view through a `watch` channel:

```rust
let (watch_tx, watch_rx) = watch::channel(AggregatedState::default());
```

Why `watch`? Because the consumer (the leader, the scheduler, the API) always wants the latest state, not a queue of historical states. If the aggregator receives three reports in quick succession, the consumer only sees the final result. This is exactly what `watch` is designed for: single-producer, multiple-consumer, latest-value-only semantics.

The aggregator also tracks stale reports. If a worker hasn't been heard from for longer than `stale_report_timeout` (default 30 seconds), it shows up in `AggregatedState.stale_nodes`. This is useful for the leader during scheduling: don't send work to a node that hasn't checked in.

One word in that sentence carries a lot of weight: *heard*. The first implementation judged staleness by the `timestamp` field inside the report: the sender's wall clock. Think about what that means. A node with its clock an hour behind reports diligently every second and gets branded stale anyway. Worse, a node with its clock a year ahead sends one report and stays "fresh" forever, feeding the scheduler a snapshot of the distant past (finding CP5). Distributed systems rule number one: never trust another machine's clock for anything you could measure locally. The aggregator now records its own monotonic receive time (`tokio::time::Instant::now()`) for every report, and both staleness and eviction run off that. The sender's timestamp is still in the report; it's honest observability data, but it decides nothing.

Two more honesty rules landed in the same pass. Entries now get evicted, not just flagged: a report older than three stale windows is dropped, and when gossip declares a node Dead or Left, its report goes immediately (the aggregator subscribes to the same membership watch as everyone else). Before that, nothing evicted at all: a departed node's last report sat in the map until process exit, satisfying coverage checks for a machine that no longer existed. And every entry is tagged with the leadership *epoch* it arrived under (the Raft term, which you'll meet properly in the failover section below): after a leader change, the new leader's aggregator only counts reports received under its own term. Whatever it happened to hold from an earlier life can't masquerade as current cluster truth.

### Failover

When a council member departs, workers need to re-hash and connect to a surviving member. The `ReportWorker` watches the council membership via a `watch::Receiver<Vec<(NodeId, SocketAddr)>>`. When the membership changes, the worker calls `assign_parent()` again and updates its `parent_address`, and sends a report immediately rather than waiting out the interval, so a fresh leader's view fills fast. In a running cluster that list holds only the leader, so "the council changed" means "the leader changed", and every worker moves to the new leader together.

The new parent receives a full `StateReport` from each reassigned worker on the next reporting cycle. No explicit "handoff" protocol is needed. The new parent simply starts accumulating reports.

One more detail in that event loop, easy to miss and expensive to get wrong. `watch::Receiver::changed()` returns `Err` once the sender is dropped, and then keeps returning `Err` immediately, forever. The first version of the loop did `if result.is_ok() { update_parent(); }`, which reads as "ignore errors" and actually means "spin at 100% CPU once the channel closes": the `select!` arm completes instantly on every iteration with nothing to wait for. The rule we adopted (CP10): every long-lived loop treats a closed channel as a reason to exit, logs if that happens outside shutdown, and the cluster runtime wraps each of these tasks in a small supervisor that shouts into the log if a task dies while the node is still running. We chose loud logging over automatic respawn deliberately: these tasks own sockets and channel endpoints a generic wrapper can't rebuild, and a node that silently lost its reporting worker is worse than one that tells you.

We test the re-hash end-to-end in the integration test: set up 3 council members and 2 workers, let reports flow, remove a council member, and verify that both workers re-hash to surviving members and reports arrive correctly.

### Configuration

The reporting tree section in `node.toml` has three knobs:

```toml
[reporting_tree]
report_interval_secs = 5
max_events_per_report = 100
stale_report_timeout_secs = 30
```

The defaults are sensible for most clusters. Smaller clusters might lower the interval; very large clusters might raise it to reduce load on council members.

The two numbers also have to agree with each other, and Bun checks that at startup. A zero interval would panic the worker on its first tick, because `tokio::time::interval` refuses a zero period. A stale timeout at or below the interval marks every node stale between two of its own reports. And a stale timeout near `u64::MAX` seconds overflowed when the worker multiplied it by `BUSY_LOOP_STALE_WINDOWS`: `Duration * u32` panics on overflow, just as `Instant + Duration` does. So validation refuses all three, and caps the timeout at a day. The worker also uses `Duration::saturating_mul`, the version that stops at `Duration::MAX` instead of panicking.

## The node directory: growing past the council

Here's an embarrassing question the Phase 12b review asked: what happens to the *eighth* node in a cluster whose council caps at seven?

The whitepaper promises two layers: a small Raft council and thousands of gossip-only workers. The reporting worker and the placement reconciler both need one piece of information to do their jobs: where is the leader? And for a long time they answered it the same way: by reading the node's own Raft metrics (`openraft` publishes them on a `watch` channel, including `current_leader`). Which works beautifully, on voters. A worker that was never admitted to the council has a Raft instance that has never heard from anyone. Its metrics say there is no leader. So it never reports, never polls for placements, and never converges. The two-layer design was, in practice, capped at seven nodes (findings H1 and CP1). The seven in-process nodes our tests used never noticed.

The fix follows a principle we already trust: gossip is the layer that reaches *everyone*. If the membership table can reach 10,000 nodes, it can carry three more facts per node: where my API listens, where my reporting port listens, and who I believe the leader is.

### The directory extension

Each node now stamps a small `DirectoryExtension` onto every gossip datagram it sends:

```rust
pub struct DirectoryExtension {
    pub node_id: NodeId,
    pub api_address: SocketAddr,
    pub reporting_address: SocketAddr,
    pub leader: Option<LeaderHint>,
    pub hmac: [u8; 32],
}

pub struct LeaderHint {
    pub node_id: NodeId,
    pub term: u64,
    pub recovery_epoch: u64,
    pub api_address: SocketAddr,
    pub reporting_address: SocketAddr,
}
```

The endpoints are the sender's own, straight from its config. No more "the API is probably at the gossip IP on port 9117" arithmetic: that guess held only while every node used identical port layouts, and it quietly broke the moment one didn't. If you're wondering why the extension carries `node_id` when the message already names its sender: an indirect-probe ACK is relayed: node C sends it, but the message's `sender` field says B (the probed target). The extension always describes the node that physically stamped the datagram, so it names itself.

The leader hint is the interesting part. Only the actual leader *originates* a hint: the cluster runtime watches the local Raft metrics and, while this node leads, publishes `Some(LeaderHint { me, my term, my endpoints })` into the gossip node. Everyone else just relays the highest-term hint they've seen. Raft terms only ever grow, so failover resolves itself: the new leader's hint carries a higher term and displaces the old one everywhere within a few gossip rounds, and a deposed leader's stale hint (or a replayed datagram) always loses the comparison. There's no retraction protocol, no invalidation message. Just max-by-term, the same trick incarnation numbers pull in SWIM.

On the receiving side, every node folds extensions into a `NodeDirectory` (a map of node to endpoints plus the best hint) and publishes it on a `watch` channel. The reporting worker's leader-target maintainer and the placement reconciler now resolve the leader through one shared function: Raft metrics stay authoritative when they know a leader (voters, same term or newer), and the gossip directory answers for everyone else. A worker outside the council learns the leader from its very first gossip exchange with anyone who knows.

### Whose term is it?

"Raft metrics stay authoritative, the hint answers for everyone else" hides a question: how far do you trust a hint? A hint claiming term `u64::MAX` would, if a voter believed it, carry that voter's reporting epoch to a number no real election will ever reach. So since July a node took a hint only if its term was at most ten above the node's own Raft term (`MAX_LEADER_HINT_TERM_LEAD`). An election bumps the term by one, so ten absorbs gossip outrunning Raft and still refuses nonsense.

Now ask what "the node's own Raft term" is on the eighth node, the one this whole section exists for. It never joins Raft. It never hears an AppendEntries. Its metrics say term 0, today and forever. The check reads `hint.term <= 0 + 10`, which holds until the cluster's eleventh election. Failovers, rolling upgrades, handovers, a voter deposed for a full disk: a long-lived cluster gets there. From then on every worker past the council cap finds no leader, stops polling for placements and stops reporting, and the leader, hearing nothing, places their replicas a second time while the old ones still run. The unit test passed a local term of 5, which no real non-member ever has, so it never saw this ([#1996](https://github.com/reliaburger/reliaburger/issues/1996)).

The fix is to admit that a non-member has no term to judge by. `raft_leader` now reports the local term only when this node sits in the Raft membership (voters and learners both do), and `resolve_leader_view` takes it as an `Option<u64>`:

```rust
let hint_plausible = |hint: &LeaderHint| {
    hint.recovery_epoch != local_epoch
        || local_term.is_none_or(|local| {
            hint.term <= local.saturating_add(MAX_LEADER_HINT_TERM_LEAD)
        })
};
```

`Option::is_none_or(f)` is `true` for `None` and `f(value)` for `Some(value)`: no term, no bound. A member keeps the bound, because its term is real, but only for hints from its own recovery epoch (more on epochs in a moment). A voter that a recovery has fenced still holds the old council's term, and comparing that with the new council's fresh term line would make it refuse the new leader for no reason. A non-member takes the newest hint gossip has shown it. Isn't that the forged-term problem again? Not really. Forging a hint takes the cluster's gossip key, since every extension carries an HMAC, and the reporting epoch a hint can move only gates anything on the leader, which is a member and judges hints by its own term.

"Not really" turned out to need one more piece. Every node derives the gossip key from the same master key, so any compromised worker can sign a hint naming itself at term `u64::MAX`. No later hint outranks that, so a seatless node followed it until it restarted (#2406). The security half of that issue closed elsewhere: a seatless node now fetches its security state only from a voter of the council it knows. The rest, a reporting stall that lasted for ever, closes here: hints now expire. Each extension carries `leader_age_ms`, how long ago its stamping node last heard the hint fresh. The leader stamps its own hint at 0, and a relay passes on the age it holds, so the real leader's hint arrives a few seconds old even across a large cluster, refreshed all the time. A forged hint nobody re-advertises ages on every hop, and once it's older than `LEADER_HINT_EXPIRY` (a minute) the directory drops it and refuses any copy that old:

```rust
pub fn observe_hint_at(&mut self, hint: &LeaderHint, age: Duration, now: Instant) -> bool {
    let expired = self.expire_leader(now);
    if hint.recovery_epoch < self.recovery_floor || age >= LEADER_HINT_EXPIRY {
        return expired;
    }
    let heard = now.checked_sub(age).unwrap_or(now);
    // ... adopt a newer hint, or refresh `leader_heard` for the same one
}
```

Why an age and not a timestamp? Hosts' clocks disagree, and an age needs no agreement: each node measures it on its own monotonic `Instant` and only ever adds to it. `Instant::checked_sub` returns `None` instead of panicking when the subtraction would go before the clock's start, which is the `Instant` version of the `checked_add` we met with incarnations. A compromised node can still re-sign its forged hint every few seconds; then the stall lasts as long as the attack, and the node doing it is the one to find and remove. `a_node_outside_raft_does_not_follow_an_unbounded_hint_for_ever` failed before the fix.

The same review found a second way for a hint to lie about its term. `relish council recover` builds a new council at a new *recovery epoch*, and its terms start again from the bottom. For a while, surviving workers still relay the old council's last hint: epoch 0, term 9, say, against the recovered leader's epoch 1, term 3. The directory ordered hints by `(recovery_epoch, term)`, but `resolve_leader_view` compared terms alone, so 9 beat 3 and the recovered leader's reporting epoch jumped to 9. The maintainer only ever let that epoch grow, and the scheduler skips every pass while the epoch differs from the leader's own term. Nothing would ever bring it back down ([#1997](https://github.com/reliaburger/reliaburger/issues/1997)).

Two changes close it. The gossip directory now holds a *recovery floor*, the newest epoch the node's own recovery fence knows. `observe_hint` refuses a hint from below the floor, and `raise_recovery_floor` drops one already held when the floor rises, so a node never resolves the old council at all. And the reporting epoch is keyed on the pair, not the term:

```rust
pub fn next_reporting_epoch(last: Option<(u64, u64)>, view: &LeaderView) -> Option<(u64, u64)> {
    let key = (view.recovery_epoch, view.term);
    let publish = match view.source {
        LeaderSource::Raft => last != Some(key),
        LeaderSource::Gossip => last.is_none_or(|last| key > last),
    };
    publish.then_some(key)
}
```

Tuples compare field by field, so a newer recovery epoch wins whatever the terms. The new `LeaderSource` enum records where a view came from. A node's own Raft metrics are the truth about its own term, so they always set the epoch, even downwards; a gossip hint may only move it forward. That's the half that rescues a node whose epoch an old hint has already raised.

While we were here, we also fixed three places that held two `watch` borrows at once, the pattern behind the deadlocks in Chapter 14. The leader-hint publisher read the recovery fence inside its metrics borrow. The fenced metrics filter borrowed both channels in one expression. And the handover hold read the metrics inside `send_if_modified`, which holds the hold's write lock. None of them had a partner taking the locks the other way round yet. Each now copies one value out before it takes the next lock.

### Keeping the extension out of the message body

Gossip messages are postcard, and postcard is positional: no field names, no tags, just bytes in struct order. Old and new binaries never share a wire format: the first byte is the protocol generation, and a mismatch is refused before anything else is read. Raft and reporting check their generations the same way, before decoding, because a development snapshot can deserialise cleanly and still mean something different. Until 0.1.0 a format change simply means starting a fresh cluster; Chapter 14 covers the compatibility policy that replaces that. The directory is still worth keeping apart from the membership payload, though. It's optional per datagram, and a bad one should cost us directory data, never membership.

So we don't put the extension in the message at all:

```rust
pub struct GossipMessage {
    // ... the five original fields, untouched ...
    #[serde(skip)]
    pub extension: Option<DirectoryExtension>,
}
```

`#[serde(skip)]` is new syntax for us: it tells serde the field doesn't exist for serialisation purposes: it's never written, and on deserialisation it's filled with its `Default` value (`None`). The UDP transport appends the encoded extension after the message bytes in the same datagram. The receiver reads the message, notices it hasn't consumed the whole datagram, and decodes the extension from the remainder. Trailing bytes that don't decode as an extension are dropped; the message still counts. The 10,000-member scale acceptance feeds these datagrams through the same production handler.

Authentication needed one extra step. The message HMAC (Phase 4) covers only the message, so a datagram whose extension is dropped still verifies. The extension carries its own HMAC, computed over the message's canonical bytes plus the extension, under the same cluster key. A keyed receiver that gets an extension with a bad or missing tag drops the extension and keeps the message: worst case you lose directory data, never membership.

### Moving off bincode

Until 0.2.2 every one of those bytes was bincode, and so were the reporting frames and the Raft log's vote. Then bincode stopped. In December 2025 its maintainers ended development after a doxxing and harassment incident, and RustSec filed [RUSTSEC-2025-0141](https://rustsec.org/advisories/RUSTSEC-2025-0141.html): unmaintained, no patched version. They called 1.3.3 complete, and it probably is. But our audit gate denies every advisory it isn't told to ignore, so bincode lived on an exception with an expiry date.

The usual fix for an old dependency is to bump its major version. We went to do exactly that and found that bincode 3.0.0 is a README and a `lib.rs` with one line in it:

```rust
compile_error!("https://xkcd.com/2347/");
```

`compile_error!` is a built-in macro that stops compilation with the message you give it, the Rust cousin of C's `#error`. Here it turns a crate into a tombstone: anything that depends on it can't build. The advisory covers bincode 2.x too, so no version would clear it. The only way out was a different crate.

There were four candidates. `wincode` writes bincode-compatible bytes, but it doesn't use serde. It has its own derive traits, so every wire type would need a second derive, and hand-written serde impls like `RecoveryId`'s (coming up later in this chapter) would need porting. `rkyv` is zero-copy, a different model altogether. `bitcode` packs harder than we need. `postcard` is maintained, has a 1.0 wire format with a written specification, and drives serde like bincode did. That last point decided it. Our types keep their `#[derive(Serialize, Deserialize)]`, and the change stays in the three places that call the codec: gossip, the reporting transport and the durable log.

What changes is the bytes. postcard writes integers as *varints*: seven bits per byte, with the top bit meaning "more follows". An incarnation of 3 takes one byte instead of bincode's fixed eight. A `u8` stays one raw byte, so the protocol generation is still the first byte of every datagram, and an older node's bincode datagram is refused on that byte alone. We didn't try to keep bincode's layout. Before 1.0 there's no mixed-version cluster to protect (Chapter 14), and 0.2.2 bumps the protocol and state generations anyway. So old peers and old data directories are refused before a single byte is decoded, and the new layout costs us nothing.

Varints do make sizes depend on values, which matters for a byte budget. `piggyback_room` already asked the codec for the encoded size rather than adding up constants, so it carried over with one call changed. Signing still doesn't change the size either: postcard writes the 32-byte HMAC array as exactly 32 bytes, with no length in front. One test needed real thought. The reporting transport's "exactly 1 MiB is admitted" test built a report whose timestamp was "now", and now's nanoseconds take one to five bytes depending on the instant. A fixed timestamp keeps that test honest.

The harder part was keeping bincode's safety properties, because postcard doesn't have bincode's `with_limit`. The datagram decoder is the one place unauthenticated bytes reach a deserialiser (the HMAC is inside the message, so we have to decode to find it), and a length prefix can claim a gigabyte from a datagram of forty bytes. Three things bound it now. First, a datagram longer than the 1400-byte budget is refused before decoding, because no peer sends one. Second, postcard reads only the slice it's handed. A string's claimed length is checked against the bytes left before anything is borrowed, and a sequence that claims more elements than there are bytes left reserves nothing up front. So an absurd claim is a decode error, not an allocation, and `a_hostile_length_prefix_is_a_decode_error` pins it. Third, trailing bytes are a decision, not an accident:

```rust
pub fn take_from_bytes<'a, T: Deserialize<'a>>(s: &'a [u8]) -> Result<(T, &'a [u8])>
```

That's postcard's signature, and the lifetime `'a` says the returned slice, everything the value didn't use, borrows from the input. It's a view into the same buffer, not a copy. Gossip uses the remainder as the directory extension. The reporting frame and the Raft metadata refuse it, because each holds exactly one value. For the Raft vote that refusal matters. A vote bincode wrote is seventeen bytes: two fixed-width `u64`s and a flag. Read as postcard, it decodes cleanly as term 3, node 0, uncommitted, with thirteen bytes left over. Without the check, a node would quietly believe it had voted for node 0. The state stamp refuses a 0.2.1 directory before the log is ever opened, so this is the second line of defence, not the first. It's still the line that turns "misread" into "unreadable", and unreadable is the failure Raft can survive.

### Proving it: eight-plus nodes through failover

The acceptance test for all of this (`tests/cluster_failover.rs`, gated behind `RELIABURGER_CLUSTER_TESTS=1` because nine Raft nodes deserve more than a 2-core CI runner) starts nine fully wired in-process nodes: the exact `bun --cluster` wiring, real UDP gossip, real TCP Raft. The council reconciler admits seven voters; two nodes stay genuine workers. The test then checks the three things this section promised: all nine nodes appear in the leader's aggregated reports (the workers found it through the directory; they have no other way), a daemonset app converges onto the workers, and after the leader is killed, every survivor re-points at the new leader without a restart, coverage recovers under the new epoch, and a fresh app still lands everywhere.

The test itself took a couple of fixes before it stopped failing at random. It used to give node *n* the ports `19510 + 10n` and a data directory named after them, and it assumed the bootstrap node led for the whole run. Each assumption broke once. `tests/placement.rs` had picked 19541 for one of its own clusters, so when `make test-cluster` ran both binaries at once our fourth node's reporting listener met the other test's Raft listener and lost. A killed run as root left a workload identity tmpfs mounted inside the fixed directory, and the next run's `let _ = std::fs::remove_dir_all(...)` threw that error away and started on the leftovers. (`let _ =` is how Rust lets you drop a `Result` on purpose. Here it dropped the one clue we needed.) And under load an election can move leadership before the test's first write, which then reaches a follower and comes back as `ForwardToLeader`.

Now each test builds a `Fixture`: a fresh temporary directory, plus a block of four ports per node leased from a range that every suite shares through file locks. Its `Drop` implementation cancels the cluster and clears the directory when the test ends, panic or not. Clearing unmounts anything still mounted beneath the directory and returns the error if removal fails, so a fixture can no longer inherit state silently. The tests ask which node leads each time they need one, because "the node that led a second ago" isn't an answer Raft promises.

The OCI crash tests in `tests/oci_crash.rs` leaked the same mounts another way (#780). Their `RootCleanup` guard killed what a test had started, deleted its containers, cgroups and networks, and then simply stopped. It never removed the root, so every rootful run left its identity tmpfs mounted under `/tmp`. Now the guard ends with the same `clear_fixture_dir`, which moved into `tests/support/fixture_dir.rs` so both harnesses share one copy. A `Drop` can't return an error, though, so how does it fail loudly? It asks `std::thread::panicking()` whether the test is already unwinding from a failure. If not, it panics with the path, and a test that passed but left its root behind fails. If it is, the guard only prints the error. A second panic during unwinding doesn't fail the test, it aborts the whole test binary and hides the first failure. Two tests mount a nested pair of identity tmpfs under a root on purpose, one dropping the guard normally and one panicking past it, and check that `/proc/self/mountinfo` lists nothing beneath the root afterwards.

The capacity harness in `tests/owned_runc.rs` turned out to have the quietest version of the bug (#852). It made a `tempfile::TempDir` for the agent's volumes and let it drop when the agent task finished. `TempDir`'s `Drop` tries `remove_dir_all` and ignores the result, because a destructor has nowhere to send an error. So a mounted identity tmpfs beneath it never failed anything. It just stayed. Now the harness keeps the path for as long as it lives, and its own `Drop` stops the agent first (nothing may mount while we're clearing) and then calls `clear_fixture_dir` with the same panicking check. The same pair of tests covers it: one drops the harness normally, one panics with the mounts in place.

## State reconstruction

We have gossip for membership, Raft for desired state, and the reporting tree for runtime state. But there's still a gap. When a new leader is elected, it inherits the Raft log (the desired state), but it has no idea what's actually running on each worker node. The old leader knew because it had been receiving StateReports. The new leader is starting from scratch.

If the new leader immediately started scheduling work, it might deploy a second copy of an app that's already running somewhere. Or it might not notice that an app crashed 30 seconds ago and needs to be restarted. We need a learning period.

### The five phases

State reconstruction is a five-phase state machine:

```
              leader elected
                    │
                    ▼
            ┌───────────────┐
            │  ANNOUNCING   │   broadcast via gossip
            └───────┬───────┘
                    ▼
            ┌───────────────┐
            │   LEARNING    │   accept StateReports
            │               │   no scheduling
            │ track % nodes │   no new deploys
            └───────┬───────┘
                    │
          ┌─────────┴─────────┐
          │  95% reported OR  │
          │  timeout (15s)    │
          └─────────┬─────────┘
                    ▼
            ┌───────────────┐
            │  RECONCILING  │   diff desired vs actual
            │               │   compute corrections
            └───────┬───────┘
                    ▼
            ┌───────────────┐
            │    ACTIVE     │   resume scheduling
            │               │   accept deploys
            └───────────────┘
```

The ANNOUNCING phase broadcasts leadership via gossip so workers know where to send reports. The LEARNING phase collects reports. RECONCILING diffs and produces corrections. ACTIVE resumes normal operations.

### Why 95% and why 15 seconds?

We can't wait for 100% of nodes to report. One slow node, one node that's rebooting, one node that has a dodgy network cable: any of these would block the entire cluster from accepting work. So we use 95%.

Why 15 seconds? At a 5-second reporting interval, three cycles is enough for healthy nodes to check in. If a node hasn't reported after 15 seconds, it's probably down or partitioned. The leader marks it as STATE_UNKNOWN and moves on. Those nodes become schedulable later when they do report.

For large clusters (over 5,000 nodes), the fan-in at council members takes longer. The timeout extends to 30 seconds.

```rust
pub fn effective_timeout(&self) -> Duration {
    if self.alive_count_at_start >= self.config.large_cluster_node_count {
        Duration::from_secs(self.config.large_cluster_timeout_secs)
    } else {
        Duration::from_secs(self.config.learning_period_timeout_secs)
    }
}
```

### The diff engine

The heart of reconstruction is a pure function. No async, no I/O, no side effects. It takes the desired state (from Raft) and the actual state (from aggregated reports) and produces a list of corrections.

```rust
pub fn compute_diff(
    desired: &DesiredState,
    actual: &AggregatedState,
    alive_nodes: &[NodeId],
    reported_nodes: &HashSet<NodeId>,
) -> Vec<Correction>
```

The algorithm uses set operations. Build two sets of `(AppId, NodeId)` pairs: one from the desired scheduling decisions, one from the actual running apps. Then:

- **Missing** = desired − actual. An app should be running on a node but isn't. Only checked for nodes that reported: we can't say an app is "missing" on a node we haven't heard from.
- **Extra** = actual − desired. An app is running on a node but shouldn't be. Maybe an old deployment that was never cleaned up.
- **Unknown** = alive nodes that didn't report. These get a `Correction::UnknownNode` and are excluded from scheduling until they check in.

One subtlety here: `RunningApp` needs a `namespace` field, not just `app_name`. Without it, we can't construct an `AppId` to compare against the desired state. The `DesiredState.scheduling` map is keyed by `AppId { name, namespace }`, so we need both halves to do the comparison.

### The controller

The `ReconstructionController` is method-based rather than a long-lived event loop. It exposes four methods:

- `on_leader_elected(alive_count)`: transition to Learning, start the clock
- `on_leader_lost()`: reset to Idle
- `on_report_received(aggregated, desired, alive_nodes)`: check coverage, maybe finish
- `check_timeout(desired, alive_nodes, aggregated)`: check the clock, maybe finish

The caller (the agent event loop, wired up in a later step) drives the controller by calling these methods at the right times. This makes the controller easy to test: no tokio runtime needed for unit tests, no faking of timers.

```rust
pub enum LearningOutcome {
    ThresholdMet { reported: usize, total: usize },
    TimedOut { reported: usize, total: usize },
}
```

When the learning period ends (by threshold or timeout), the controller calls `compute_diff` and produces a `ReconstructionResult` with the corrections, the list of unknown nodes, and the list of reported nodes.

The original edition of this section ended that sentence with "the corrections aren't executed yet (the scheduler doesn't exist), but they're ready for when it does." That was honest at the time and stale by July 2026: the scheduler *did* exist by then (Chapter 2's Meat), but the `ReconstructionController` still had no caller. Another library with the ignition wires cut.

The wiring turned out smaller than the machinery, because the controller and the scheduler slot together naturally. Both are leader-only; both run on the same 2-second tick. So reconstruction lives inside the scheduler loop as a gate. On the leadership edge (the tick where this node discovers it's the leader), the loop calls `on_leader_elected(alive_count)` and enters the learning period. While the controller's phase isn't `Active`, the loop feeds each round of reports through `on_report_received`, checks the timeout, and then *skips scheduling entirely*. Only once reconstruction reaches `Active` does the loop go on to place apps.

That gate is the whole point, and it's worth restating why. A freshly-elected leader doesn't yet know what's running where: the workers haven't reported since it took charge. If it scheduled immediately, it would look at desired state ("web wants 3 replicas"), see no reports proving they exist, and cheerfully start three more. The learning period is the leader holding its hands still until the picture fills in. `compute_diff`'s `MissingApp` and `ExtraApp` corrections then fall out for free: once the loop is scheduling again, it already reconciles placements against desired state on every tick, which *is* applying those corrections. We didn't need a separate execution path for them: the gate was the missing piece, not the diff.

One design note on what we *didn't* wire. The controller also reports `UnknownNode` corrections: nodes that never reported during the learning window. An early attempt excluded those nodes from scheduling. That backfired: a node merely slow to report in a two-second window got permanently blacklisted, and replicas piled onto the nodes that did report. The fix was to trust the gate and nothing more. A node that reports late isn't unknown for long; the ordinary scheduler picks it up on the next tick. The lesson is one this whole stage keeps teaching in different keys: wire the load-bearing thing, and resist gold-plating the rest.

### Key invariants

Throughout reconstruction, the data plane is completely unaffected. Running apps continue serving traffic. Health checks continue running. The gossip protocol continues probing. Only the control plane pauses: no new deployments, no scheduling decisions, no autoscaling. Once the learning period ends and the diff is computed, the leader resumes normal operations.

### Configuration

```toml
[reconstruction]
report_threshold_percent = 95
learning_period_timeout_secs = 15
large_cluster_timeout_secs = 30
large_cluster_node_count = 5000
```

## The Meat scheduler

We know who's in the cluster (Mustard gossip). We know who's in charge (Raft council). We know what's running where (reporting tree). We know how to recover after a leadership change (state reconstruction). Now we can finally answer the question that started this chapter: given an app with 3 replicas, which 3 nodes should run them?

That's the Meat scheduler's job.

### The four-phase pipeline

Meat uses a four-phase placement pipeline: Filter → Score → Select → Commit. For each replica, the pipeline runs once. After placing a replica, the cluster state cache is updated before placing the next. This prevents the scheduler from accidentally sending all replicas to the same node.

**Phase 1: Filter.** Eliminate nodes that can't run the workload. A node is filtered out if it's not ready (it hasn't sent a fresh readiness report since the leader took over, its egress enforcement has degraded, or it's been retired), doesn't match the app's required placement labels, can't enforce what the app needs, or doesn't have enough CPU/memory/GPU capacity.

```rust
pub fn filter_nodes(
    requirements: &WorkloadRequirements,
    cluster: &ClusterStateCache,
) -> Vec<NodeId>
```

`WorkloadRequirements` gathers every hard constraint an app puts on a node: its request, its `required` labels, whether it needs egress enforcement or internal DNS, and the host binary it runs, if any. The filter isn't its only reader. Daemon placement asks the same question, and so does the leader when it decides whether a committed placement still holds. Before 0.2.1 those three each took their own list of arguments, and they'd drifted: the filter ignored a process workload's binary allowlist entirely.

Required labels are hard constraints. If an app says `required = ["gpu=a100"]`, only nodes with that label are eligible. If no nodes match, the app stays unscheduled. Preferred labels are soft constraints handled in scoring.

The host binary is the newest constraint (#702). Nodes in one cluster can have different `[process_workloads]` policies: one allows `/usr/bin/python3`, another nothing at all. An `exec` app placed on a node that refuses it never starts, and its placement used to hold there for good. Now each node reports its policy in its capability report, next to egress and DNS, and the filter checks it:

```rust
pub fn host_binary(spec: &AppSpec) -> Option<&Path> {
    spec.exec.as_deref().or_else(|| {
        spec.script
            .as_ref()
            .map(|_| Path::new(crate::grill::process_workload::SCRIPT_INTERPRETER))
    })
}
```

`spec.exec` is an `Option<PathBuf>`, an owned path. `as_deref()` turns that into an `Option<&Path>`, a borrowed view, without copying anything; `PathBuf` is to `Path` what `String` is to `&str`. `or_else` runs its closure only when the first option is `None`, so a `script` app falls back to the interpreter, `/bin/sh`, which is the binary a node actually runs for it. One function answers "which binary does this app need?", so the node's own refusal, placement and (from #701) app validation can't give three different answers.

That answer had a hole until 0.2.2 (#935). An `exec` app's init container that names no image runs its command on the host, like its app, and nothing checked that command against the allowlist. A node would happily run `/usr/bin/migrate` as root for an app that was only allowed `/usr/bin/python3`. A second function names those binaries:

```rust
pub fn host_init_binaries(spec: &AppSpec) -> impl Iterator<Item = &Path> {
    let host = host_binary(spec).is_some();
    spec.init
        .iter()
        .filter(move |init| host && init.image.is_none())
        .filter_map(|init| init.command.first())
        .map(Path::new)
}
```

`impl Iterator<Item = &Path>` says "some iterator of borrowed paths" without naming its type, which here is a chain of adapters nobody wants to spell out. It's lazy, like a Python generator: nothing runs until someone pulls from it. The `move` keyword makes the closure take its own copy of `host`, because the iterator outlives the function's local variables. `WorkloadRequirements` now carries `host_binaries`, the app's binary followed by these, and the filter wants a node that runs every one of them. The node's admission walks the same iterator, so placement and refusal still agree.

Both of those answers arrive after `relish apply` has returned, as an unplaced reason or a refused deploy. The commonest mistake is writing `echo` where the allowlist says `/bin/echo`, and config validation can spot that before anything is sent (#1044). `Config::warnings` walks the same iterator and flags any binary with no `/` in it:

```rust
for binary in crate::meat::filter::host_init_binaries(app) {
    let binary = binary.to_string_lossy();
    if binary.contains('/') {
        continue;
    }
    warnings.push(format!("app {namespace}/{name}: init container command {binary:?} is a bare name, ..."));
}
```

`to_string_lossy` turns a `&Path` into text, swapping any bytes that aren't valid UTF-8 for a replacement character. It returns a `Cow<str>`, "clone on write": a borrow when the path was already valid UTF-8, an owned `String` only when it had to fix something. Paths on Unix are bytes, not text, which is why Rust makes you ask.

It's a warning, not a refusal. The allowlist compares paths exactly, and nothing stops a node from listing a bare `echo`, which ProcessGrill then finds on its `PATH`. Refusing would break that node's apps, so `relish lint` and `relish apply` print the warning and carry on.

The opposite constraint came in 0.2.1 (#914). A node on `--runtime process` runs host workloads only and refuses an app that names an image, so placing one there would fail after placement. Each node now reports `containers` in its capabilities, true for runc, Apple Container and the mixed runtime, and an image app needs it:

```rust
requires_containers: (spec.exec.is_none() && spec.script.is_none())
    || spec.init.iter().any(|init| init.image.is_some()),
```

An app with neither `exec` nor `script` runs an image (or, with only a `command`, a root filesystem). An init container that names its own image is a container too, even in front of an `exec` app. `Iterator::any` stops at the first match, like a `for` loop with an early `return true`. The field defaults to `false`, so a node whose capability report hasn't arrived takes no image app. That's the same fail-closed rule DNS and egress follow.

**Phase 2: Score.** Rank the surviving candidates. Spread goes first: a node running fewer replicas of this app always beats one running more. Between nodes running the same number, a weighted sum on a 0–90 scale decides:

| Dimension | Weight | Logic |
|-----------|--------|-------|
| Fit | 50 | Prefer nodes emptier in CPU and memory after placement, evenly (spread, the default); with `strategy = "pack"`, fuller ones |
| Preferred labels | 20 | Prefer nodes matching soft constraints |
| Image locality | 15 | Prefer nodes with cached images (Phase 5) |
| Stability | 5 | Prefer longer-running nodes |

These are points, not percentages. Image locality is wired into scoring, but nodes don't report their cached images to the leader yet, so in a live cluster it currently scores zero everywhere (#1214). Stability isn't a reported uptime either: the leader counts from when its own gossip table first saw the node, so a leader restart or failover makes every node look new again.

Until 0.3.6 the fit row was bin-packing, always: prefer the fuller node. We come back to why that changed below.

Spread used to be a weight too, and it took two bugs to get it out of the table. At 10 points against bin-packing's 50, the bin-packer put every replica of an app on one node, which defeats the point of having replicas. At 60 points, scored as "runs this app or doesn't", it beat bin-packing for a node with no replica at all, but once every candidate ran one, bin-packing chose again. Lose one node of three running four replicas and both survivors run the app, so the busier one took both replacements: three replicas on one node, one on the other. No weight fixes that for good, because the next dimension someone adds can outvote it. So the replica count is the first sort key and the weighted score only breaks ties:

```rust
scored.sort_by(|a, b| a.1.cmp(&b.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
```

Each tuple is `(node, replicas, score)`. `cmp` returns an `Ordering` (less, equal or greater), and `then` only looks at the next key when the first says equal. Fewest replicas ascending, then score descending (note the swapped `b` and `a`), then node id ascending. It's the same idea as a SQL `ORDER BY replicas, score DESC, node_id`, and it keeps working however many weights we add later.

Bin-packing scored CPU alone until 0.2.1. Picture a cache that asks for a tenth of a core and a gigabyte of memory. On CPU, two nodes with the same CPU load look identical, so the tie went to the alphabetically first one, even if the other had six gigabytes in use and room for exactly this. Memory-heavy apps spread thin and stranded memory everywhere. The design doc had always described a two-dimensional score, so we built that one (D30):

```rust
let score = match (cpu, memory) {
    (Some(cpu), Some(memory)) => {
        let average = (cpu + memory) / 2;
        average.saturating_sub(cpu.abs_diff(memory) / 10)
    }
    (Some(only), None) | (None, Some(only)) => only,
    (None, None) => 50,
};
```

`cpu` and `memory` are each node's utilisation after the placement, in percent, or `None` when the node reports none of that resource (`checked_div` returns `None` rather than panicking on a zero divisor). The score is their average less a tenth of the gap between them. A node at 90% CPU and 30% memory averages 60 but scores 54; a node at 60% of both scores 60. The lopsided one would strand its memory, because nothing can use memory without CPU to run on.

A few Rust details. `match` on a tuple lets us handle all four combinations of present and absent in one place, and the compiler refuses to build it if we miss one. The `|` in `(Some(only), None) | (None, Some(only))` is an or-pattern: both arms bind `only`, so they share one body. `abs_diff` gives the distance between two unsigned numbers without the underflow that `cpu - memory` would hit when memory is bigger (in debug builds that's a panic, in release a wrap to a huge number). `saturating_sub` stops at zero for the same reason. And the whole thing is integers: a float score could round differently on another machine and break a tie the other way, and determinism is the point of the tiebreak.

#### Spread by default (0.3.6)

For most of the project the fit row said "prefer the fuller node". The design doc called it "bin-packing first": pack apps onto as few nodes as possible, and the others stay empty for a big workload. That's a real benefit, and Nomad and Borg both offer it. It also rests on an assumption, that requests tell the scheduler how busy a node is.

They often don't. An app that states no `cpu` or `memory` requests zero of it, and a zero request never makes a node look fuller. In December 2026 the "slow under load" benchmark ran the same shop on a three-node Reliaburger lab and on k3s (#2859). Its BusyBox fleet states no requests. On Reliaburger every fleet app went to node 1: the nodes looked equal, so the lowest node id won, and after that node 1 was the fullest by the only measure the scheduler had. The shop's database, which does ask for 500m, then went to the fullest node, node 1 again. k3s spread the same workload over its three nodes, and under load our packed node starved the staging app the benchmark measures. The soak had shown the same thing for months without anyone calling it a bug: the busiest node took every fresh one-replica app (more on that in chapter 15).

Kubernetes avoids it in two ways, and we copied both. Its default scoring, `LeastAllocated`, prefers the node with the most free room after placement. And for scoring only, it counts a pod with no requests as 100 millicores and 200 MiB. The maintainer's call, on 9 December 2026, was "Spread by default". Packing stays, as an opt-in per app:

```toml
[app.batch-cache.placement]
strategy = "pack"   # the default is "spread"
```

The strategy is an enum, not a string, and serde maps the TOML word onto a variant:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlacementStrategy {
    #[default]
    Spread,
    Pack,
}
```

`#[derive(Default)]` on an enum needs to know which variant is the default, and `#[default]` marks it. In `PlacementSpec` the field is `#[serde(default, skip_serializing_if = "PlacementStrategy::is_spread")]`: a config that doesn't mention it gets `Spread`, and a spec that never set it encodes exactly as it did before the field existed. `strategy = "fill"` is refused when the config is parsed, as every unknown value of an enum is.

The score itself changed by one closure:

```rust
let fullness = |used: u64| match strategy {
    PlacementStrategy::Spread => BASIS_POINTS - used,
    PlacementStrategy::Pack => used,
};
let score = match (cpu, memory) {
    (Some(cpu), Some(memory)) => {
        fullness((cpu + memory) / 2).saturating_sub(cpu.abs_diff(memory) / 10)
    }
    (Some(only), None) | (None, Some(only)) => fullness(only),
    (None, None) => BASIS_POINTS / 2,
};
```

`fullness` is a closure that captures `strategy` from the enclosing function by reference; Python would write it as a nested function, Go as a function literal. `BASIS_POINTS - used` can't underflow because `utilisation_after` caps every utilisation at `BASIS_POINTS`, 10,000.

Basis points, hundredths of a percent, came out of review. The first version of this change kept whole percentages, as the bin-packer had used, and its tests ran on 4-core nodes. The Studio's reviewer simulated bigger ones. On a 64-core, 256 GiB node a nominal request is 0.16% of the CPU and 0.08% of the memory, so the next app's percentage didn't move until about twelve apps had landed, and the total was also divided by 100 before nodes were compared. Every node tied, and the lowest node id took all twelve: the bug we were fixing, back again on bigger machines. So the fit is now in basis points, and `score_nodes` sorts on `ScoreParts::rank`, the weighted sum before any division. The 0-90 total survives only for `relish agent explain`, where people read it. Both strategies keep the imbalance penalty, so a lopsided node still loses to a balanced one.

The nominal request needed more than the closure. `scoring_request` turns a zero CPU request into 100m and a zero memory request into 200 MiB for the app being placed. But the node's side has to count the same way, or ten request-less apps on node 1 still leave it looking empty. So `ClusterStateCache` keeps a separate `nominal_topup` per node, what its request-less instances would add at the nominal size. `reserve` adds to it for each placement in the pass, and `reserve_committed_instance` adds once for each committed instance, remembering which ones it has counted in a `HashSet` so a second reservation of the same instance doesn't count twice. It is never added to `allocated`. Admission and the capacity filter still count what the app asked for, zero, so a request-less app that fitted a full node before still fits it now. Only the ranking changed.

What stayed: the replica count of the app is still the first sort key, so one app's replicas spread under either strategy, and the lowest node id still breaks the last tie. The uptime bonus stayed too. It's worth at most five points, a lab's nodes boot minutes apart, and it still keeps a freshly joined node from taking everything while it catches up. Daemon sets aren't scored, and jobs never pass through this scorer: the task-array leader already hands chunks to the node holding the fewest.

The tests came first. `request_less_apps_spread_over_equal_nodes` places twelve apps with no requests on three equal nodes and checks no node takes more than five; before the change node 1 took all twelve. `a_database_after_the_fleet_goes_to_an_emptiest_node` is the benchmark's second half. `committed_request_less_instances_count_towards_spread` covers the leader's pass, which reserves what's already committed before it places anything. `a_request_less_app_is_admitted_onto_a_full_node` checks the nominal request never refuses anything. The three tests that pinned packing (`pack_prefers_fuller_nodes`, `memory_heavy_app_packs_onto_the_memory_full_node` and `schedule_with_pack_bin_packs_onto_fuller_node`) now set `strategy = "pack"` and pass as before.

**Phase 3: Select.** Pick the first node in that order. Ties end at `NodeId` (alphabetical), which gives us deterministic results. The same inputs always produce the same placement. This matters for debugging and for the property-based tests.

For a long time this paragraph promised property tests that didn't exist. Example-based tests check the cases we thought of; a scheduler goes wrong in the ones we didn't. Since 0.2.1 `meat::scheduler::properties` generates random clusters (1 to 16 nodes of random size, already up to 90% used) and random apps, and checks four things hold for every one:

```rust
proptest! {
    #[test]
    fn never_overcommits_a_node(
        shapes in prop::collection::vec(node_shape(), 1..16),
        apps in prop::collection::vec(app_shape(), 1..10),
    ) {
        // place every app, then add up what landed on each node
        // independently and check it still fits
    }
}
```

`proptest!` is a macro, code that writes code at compile time, a little like a C preprocessor macro but working on Rust syntax rather than text. Each argument names a *strategy*, a recipe for random values: `node_shape()` builds a node, and `prop::collection::vec(…, 1..16)` a list of one to fifteen of them. Proptest runs the body a few hundred times, and when an assertion fails it *shrinks* the input, retrying smaller versions until it finds the simplest one that still fails. That's the case you debug.

The four properties: no node ends up with more allocated than it has; with room everywhere, no node gets more than `ceil(replicas / nodes)` replicas of one app; the same cluster gives the same plan whatever order its nodes were inserted in (a `HashMap` iterates in an order that depends on insertion and hashing, so this checks the tiebreak really does its job); and a whole pass, quotas included, never places more CPU in a namespace than its budget.

**Phase 4: Commit.** Reserve the resources in the cluster state cache and record the placement. `ClusterStateCache::reserve()` adds to the node's allocated resources and counts one more replica of the app there, so the next replica sees it.

### Daemon mode

Some workloads need to run everywhere: log collectors, monitoring agents, security scanners. For these, you set `replicas = "*"` in the config. The scheduler skips the score/select loop and places one replica on every node that passes the filter. When a new node joins the cluster, the daemon app is automatically scheduled there too (that wiring happens in the agent integration step).

### Namespace quotas

Namespaces provide resource isolation. Each namespace can have limits on CPU, memory, GPUs, number of apps, and total replica count. The scheduler checks quotas before the filter phase. If a deployment would push a namespace over its budget, the scheduler refuses to place it, with a message like this:

```
namespace "staging" would exceed CPU quota: 1800+500 > 2000m
```

Notice *where* that message ends up. The quota check runs in the leader's scheduling pass, long after `relish apply` has committed the app to desired state and returned success. So in 0.1.0 the operator sees an app stuck at zero instances, and the reason is a `scheduler: quota rejects …` line in the leader's log, repeated every pass until the namespace has room. We'll meet the consequences of that in Chapter 15, where a test expected `apply` itself to fail. 

That was a poor place for it. Who reads the leader's log? Not the operator staring at `relish status`, and not someone connected to a follower. In 0.1.0 the app just sat at zero instances with no explanation, so in 0.1.3 (issue #326) we gave the reason a home in the council.

The scheduling pass now hands back two things: the placements, and every app it refused with the `QuotaError` that refused it.

```rust
struct PassPlan {
    decisions: Vec<SchedulingDecision>,
    quota_blocked: BTreeMap<AppId, QuotaError>,
}
```

`QuotaError` was already a `thiserror` enum with the numbers in it. Adding `Serialize` and `Deserialize` to its derive list is all it takes to send it through Raft. The leader stores the set in `DesiredState::quota_blocked`, and every node copies it into the desired-app evidence that `relish status`, `relish inspect`, `relish wtf` and the dashboard already read. Nothing new to query, so any node answers.

The interesting part is *when* to write. The leader plans a pass every tick, and an over-quota app stays over quota until somebody changes something. Write the set every tick and a quiet cluster grows its Raft log forever, one identical entry at a time. So the leader compares first:

```rust
fn quota_blocked_update(
    recorded: &HashMap<AppId, QuotaError>,
    planned: &BTreeMap<AppId, QuotaError>,
) -> Option<RaftRequest> {
    let unchanged = recorded.len() == planned.len()
        && planned
            .iter()
            .all(|(app_id, reason)| recorded.get(app_id) == Some(reason));
    if unchanged {
        return None;
    }
    Some(RaftRequest::QuotaBlocked { /* the whole planned set */ })
}
```

`recorded.get(app_id)` returns an `Option<&QuotaError>`, a reference to the value if the key is there. Comparing it with `Some(reason)` works because `Option<T>` implements `PartialEq` whenever `T` does, and `==` on two references compares what they point at. In C, `==` on two pointers compares addresses; in Rust you have to ask for that with `std::ptr::eq`.

Why does the planned set use a `BTreeMap` when the stored one is a `HashMap`? The planned set becomes a Raft entry, and a `BTreeMap` iterates in key order, so two leaders planning the same state produce byte-identical entries. The stored map is only looked up, so it keeps the same `HashMap`-serialised-as-pairs shape as its neighbours.

Clearing needs no special case. The write replaces the whole set, so an app that fits again simply isn't in the next one. Deleting an app drops its reason in the same Raft entry, and the state machine ignores a reason for an app that's already gone, in case a delete commits between planning and writing. The `scheduler: quota rejects …` log line is still there, but it follows the same rule and only fires when a reason is new.

The tests read like the issue: an over-quota app shows its reason, the reason clears when the quota grows or another app leaves, and a cluster that stays over quota for several passes writes once and then nothing (`a_steady_over_quota_cluster_stops_writing_after_the_first_pass`).

The leader tallies each namespace's usage once per scheduling pass and adds every app it admits as it goes, so two apps admitted in the same pass can't each squeeze under a limit they exceed together. It also skips nodes cordoned by an in-progress upgrade before selecting.

The node view the pass starts from mixes two sources, and they have to agree on what they've already counted. A node's report gives its allocated totals, and each running instance's CPU and memory; the pass then reserves every committed placement, adding only what the report doesn't cover yet. GPUs broke that bargain: the node's total includes every instance's GPUs, but the per-instance report has no GPU field, so each instance looked as if it held none and its GPUs were reserved a second time ([#2476](https://github.com/reliaburger/reliaburger/issues/2476)). Nothing can request a GPU yet, so no cluster hit it, but a two-GPU node running one GPU app would have looked full. `reserve_committed_instance` now treats a reported instance's GPUs as already in the total. We didn't add the field to the report: that's a wire change, and it belongs with GPU requests themselves.

### Placing what fits

A quota isn't the only reason an app can't get all its replicas. Ask for three replicas in a cluster with room for two, and until 0.2.1 you got none: `schedule_fixed` returned an error at the first replica that didn't fit, the pass threw away the two it had already placed, and the leader logged `cannot place web` every two seconds. Nothing recorded the reason anywhere `relish status` could see.

Kubernetes places what fits and leaves the rest pending, and that's what we do now (D29). The scheduler's leader-facing entry point says so in its return type:

```rust
pub struct Placed {
    pub decision: SchedulingDecision,
    pub unplaced: Option<Unplaced>,
}

pub struct Unplaced {
    pub missing: u32,
    pub reason: UnplacedReason,
}
```

There's no `Result` here, because a short placement isn't an error the caller can bail out on with `?`. It's an answer with two parts: what we placed, and, if anything is left over, how much and why. Capacity admission still wants all or nothing, so `schedule_app` keeps that contract and turns a non-empty `unplaced` into `NoEligibleNodes`.

`schedule_fixed` builds `placements` and `choices` with `Vec::new()`, not `Vec::with_capacity(replica_count)`. Pre-sizing a vector is a fine habit when the length is known and small, but here the length is a number someone typed, and a million replicas on three nodes would reserve room for a million placements to hold the few that fit. The vectors grow as replicas are placed, so the memory follows what happened rather than what was asked for ([#2368](https://github.com/reliaburger/reliaburger/issues/2368)).

`UnplacedReason` is an enum of the hard constraints in filter order: no ready node, no node with the labels, no node that runs containers for an image app, no node that can enforce the app's needs or run its binary, no node with a host app's port free (the next section), no room. `unplaced_reason` walks the nodes once per constraint and stops at the first that nobody passes, so "no node in zone east" isn't misreported as "no room" just because the east nodes don't exist.

The pass keeps every replica that found a node, reservations and all, so the apps planned after it see the room it took. It records `Unschedulable { placed, wanted, reason }` per short app, and the leader writes the set to the council the same way it writes quota blocks: `RaftRequest::Unschedulable`, only when the set changes. `relish status` prints `web (namespace default) is unschedulable: placed 2 of 3 replicas: no node that can run it has room`, `relish inspect` adds an `Unplaced:` line, and `relish wtf` raises an `unschedulable` warning.

Our first version of this had a hole, and CI found it. A lone node restarting into a new binary reported itself not ready for a moment. Its replica stopped holding, there was nowhere else to put it, and "place what fits" placed nothing and committed exactly that: an empty placement list, which retired the node's only workload. The old all-or-nothing code had hidden this by accident, since its error path committed nothing at all. The rule we wanted is narrower: nothing moves unless it has somewhere to go. A replica that no longer holds and finds no other node stays committed where it was (it isn't counted as placed), and moves when a node can take it. `a_replica_with_nowhere_to_go_stays_where_it_was` pins it. A pinned app on a dead node is the common case, and what the replica left there means to someone reading `relish status` is in [Built for Humans and Their Agents](19-built-for-agents.md#unknown-is-not-unplaceable).

Two more things were needed to keep it quiet. A short app is never converged, so the pass plans it every tick, and every tick it comes up with the same two placements. Committing those again would add a Raft entry every two seconds for nothing, so the pass compares the plan with what's committed and skips an identical one. And the log: the leader compares the recorded set with the planned one and logs only a change (`shortfall_changes`), with a `placement` event when an app becomes short and when it clears. `cannot_place_is_logged_once_per_change` checks that a steady shortfall says nothing.

The count itself needs a bound, which the November 2026 audit found missing (#2368). `replicas` is a `u32`, and before 0.3.4 nothing stopped an app asking for four billion of them. Only the leader plans, so the leader's `bun` reserved memory for every replica it was asked to place and died, and the next leader read the same desired state and died the same way. Placing what fits doesn't help: an app with no CPU or memory request fits on every node, so the loop never runs out of room. `MAX_REPLICAS` (ten thousand, in `config::types`) is now checked where a count enters: `validate_app` for a file, `scale_refusal` for `relish scale` and a scale proposal, and an `[autoscale] max` too. The rule of thumb is the same in C or Go: a number a user wrote mustn't size an allocation until something has bounded it.

The `check_quota` function is straightforward: for each limit that's set, check if current usage plus the requested resources exceeds it. No limit means unlimited.

### The cluster state cache

The scheduler doesn't query gossip or the reporting tree directly. Instead, it maintains a `ClusterStateCache` with one `SchedulerNodeState` per node. This cache holds the allocatable resources, current allocations, labels, readiness status, and set of running apps. After each placement, the cache is updated immediately, so the next placement sees the correct available resources.

This is a critical design choice. If the scheduler placed 3 replicas without updating the cache between placements, all three might land on the same node (it would appear to have the most free resources each time). The iterative update prevents this.

### A port is a per-node resource

CPU and memory aren't the only things a node runs out of. A host app (an `exec` or `script` app, which runs on the node itself rather than in a container) listens on its `port` in the node's own network, and only one process on a node can bind 8080. Since #2601 that port is where its service and the ingress send traffic, and the node holds it for the app in its port allocator. The scheduler didn't know any of that until 0.3.5 (#2611). Lose one node of three under a three-replica host app, and the leader put the lost replica on a survivor that already ran one. With a real server the newcomer failed to bind and restarted in a loop. A *different* host app on the same port fared worse: the node refused it by name, and the leader tried the same node again on every pass. Our own cluster suite had been doing this for months without noticing, because its fixtures ran `sleep`, which binds nothing.

The fix is one more requirement and one more question for the filter. `WorkloadRequirements` gains `host_port`, filled in by a function that says which apps have one:

```rust
pub fn host_port(spec: &AppSpec) -> Option<u16> {
    spec.port.filter(|_| spec.runs_on_host())
}
```

`Option::filter` keeps the value only when the closure says yes, so this reads "the port, if it's a host app". The closure ignores its argument, the port, hence the `_`.

An image app returns `None`, and that was a decision rather than an oversight. Its `port` is inside its container. The node publishes it on a host port its allocator picks from 10000 to 32767, a different one per instance, so three replicas of an image app on port 8080 can share a node happily. Nothing an image app declares ever binds a fixed port on the host, so there's nothing for placement to count.

Which nodes hold a port? The cache already counts each app's replicas per node, from three sources: what the node reports running, what the council has committed to it, and what this pass has reserved so far. All three matter. Counting only reports would let two apps placed a second apart both pick the same node before either had started. So the cache learns each host app's port once per pass, and a node holds port N if any app with replicas there listens on N:

```rust
pub fn host_port_taken(
    &self,
    node: &SchedulerNodeState,
    port: u16,
    replacing: Option<&AppId>,
) -> bool {
    node.app_replicas.iter().any(|(app, count)| {
        *count > 0 && Some(app) != replacing && self.host_ports.get(app) == Some(&port)
    })
}
```

`Some(app) != replacing` compares two `Option<&AppId>` values: Rust derives equality for `Option` whenever its contents have it, so this is true when `replacing` is `None` or names a different app. Nothing is copied to make the comparison; both sides are borrows.

A fixed-size app passes `None`: its own replica on a node holds the port as firmly as anyone else's, which is exactly what keeps a second replica off. A daemon set passes its own id. Its copy on a node is being replaced, not joined, so it mustn't block itself, the same reasoning that credits back a daemon's room (#433). Its rival on the same port still blocks it.

The leader's pass then needs no special case. The cache is shared across apps, so a host app placed early in a pass holds its port against an app placed later in the same pass. A replica with nowhere to go is left pending, like any other shortfall, with a reason of its own, `HostPortTaken`: `placed 2 of 3 replicas: every node that could run it already has its port taken`. That reason is a new variant in council state, so 0.3.5 bumps the cluster's protocol and state numbers, and a 0.3.5 node won't join an older cluster.

A review of that first version found the rule only ran when a replica was placed. Nothing checked it again for replicas already committed, and a spec change can break it without moving anything. Give an image app with two replicas on one node an `exec` and a port. Give a portless host app a port. Move host app `cache` onto the port `queue` already holds on their shared node. Every one of those placements still "held" by the old test, which asks whether the node is alive, ready, capable and roomy. The node then refused or failed to bind the newcomer forever, and since that's not a capacity refusal, nothing ever moved it.

So the leader's pass now asks a second question of a host app's committed placements, `host_port_collisions`, both when it decides whether the app has converged and when it picks which placements to keep. A placement collides if a lower ordinal of the same app is on the same node, or if another app holds the port there. "Holds" needs a tie-break that can't flip, or two apps would take turns evicting each other. The node's own report decides first: each running instance reports the host port it holds, and the cache now keeps that as `reported_ports`. Whoever the node says holds the port keeps it. Before any report (both apps freshly committed), the first app by id keeps it, which is arbitrary but the same on every pass and every leader. A colliding placement isn't kept, and it isn't left "stranded" either: the usual rule that a replica with nowhere to go stays where it was assumes it could still be running there, and this one can't.

Doesn't moving a replica risk leaving its data behind? An app with a managed volume keeps its data on the node it ran on, and the scheduler never moves it to a node that would start it on an empty volume (#423). A second review worried that a colliding volume replica would be moved anyway, and for a while we kept such replicas waiting at home instead. A third review asked whether the case could happen at all, and it can't: validation refuses `volumes` on an `exec` or `script` app (#701), because the process runtime never mounts anything, so no host app has a managed volume to leave behind. We took the waiting code out again. A test, `a_host_app_with_a_port_cannot_have_a_managed_volume`, now pins the refusal the scheduler relies on, so whoever lifts it finds out what else has to change. Code for a case that can't happen still has to be read, tested and kept true, and here it would have needed a per-replica home in council state to be right.

The reported ports fixed a smaller gap too. A deleted app, or one that changed its port, vanished from the cache's port map at once, but its instance holds the old port until the node stops it, and placing into that window earned a refusal and a retry. Counting what nodes report closes it, and it catches a port the node published for a container as well, which a host app couldn't take either. That widened the reason's wording to `every node that could run it already has its port taken`.

Fixing the scheduler broke two cluster tests, which was the point. `losing_the_leader_node_places_only_its_replica_on_the_survivors` and `a_killed_worker_has_its_replica_rescheduled_on_the_survivors` both ran a three-replica host app on port 8080 and asserted it came back to three replicas on two nodes. That's the bug, written down as a requirement. Their subject is rescheduling, not ports, so their `web` lost its `port` and kept its spread. A new test, `a_host_apps_port_holds_one_instance_per_node`, does the opposite: `testapp`, a real HTTP server, as a host app pinned by label to one node, with two replicas and then a second app on the same port. One replica runs and keeps answering on the port; the other replica and the rival app wait with `host_port_taken`, and no second process ever tries to bind. The unit tests cover the filter, the reason's order (a node with the port free but no room still says "no room"), the daemon set, and a property test that runs random mixes of host and image apps over a pass and checks that no node ever ends up with two instances needing one host port.

## Wiring it all together

We've built gossip, Raft, the reporting tree, state reconstruction, and the scheduler as standalone modules, each with their own in-memory transport for testing. Now we connect them to the running agent so `bun` can form a real cluster.

### Real network transports

Each subsystem gets a production transport alongside its in-memory test double:

**UDP for gossip.** `UdpMustardTransport` binds a single UDP socket. Gossip messages are small (under 1400 bytes to avoid IP fragmentation), so UDP is a natural fit. Each `send()` serialises the message with postcard and calls `sendto()`. Each `recv()` reads from the socket and deserialises. Malformed datagrams are silently skipped: the gossip protocol is resilient to lost messages anyway.

**TCP for reporting.** `TcpReportingTransport` uses length-prefixed framing: 4 bytes for the payload length, then the postcard payload. The server side (council members) spawns an accept loop that pushes inbound messages into a channel. The client side (workers) first opened a new connection for each report. At a 5-second reporting interval and a few dozen nodes, one connection per report was fine; at a thousand it filled the leader's listen queue, and a worker now keeps one connection open and sends every report over it ("One connection per worker", above).

**TCP for Raft.** `TcpRaftNetwork` implements openraft's `RaftNetwork` trait over length-prefixed TCP, just like reporting. The Raft RPC server accepts connections, reads the request envelope (`AppendEntries`, `Vote`, or `InstallSnapshot`), dispatches to the local Raft instance, and writes the response. We first opened a connection per RPC and reasoned that it was fine, because Raft's RPC volume is low (heartbeats every 150ms, but they're tiny). That reasoning didn't survive mTLS; the next section tells that story.

All three transports use plain TCP/UDP for now. mTLS comes in Phase 4.

### Keeping Raft connections open

Volume was never the problem. Latency was. When the leader serves a linearizable read, openraft first checks it's still the leader: it sends every voter a heartbeat and waits for a quorum to answer, giving each heartbeat `heartbeat_interval` (150 ms). Once Chapter 4 wrapped the transport in mTLS, each of those heartbeats paid for a TCP handshake *and* a TLS handshake with two certificate verifications. On a `relish dev` cluster of debug-build VMs that blew the 150 ms budget every time, and every linearizable read on the leader failed. We papered over it by optimising `ring` in debug builds (Chapter 4 has the details) and filed [#928](https://github.com/reliaburger/reliaburger/issues/928) to remove the cause.

The fix is the obvious one: keep connections open. There were two ways to do it. One multiplexed connection per peer (HTTP/2, or our own request ids on one stream) needs a background task to read responses and route them to whoever is waiting, and a way to clean up when a waiter gives up. A small pool of ordinary connections needs neither: an RPC takes a connection, sends one request, reads one response and gives it back. Raft sends to one peer from a single replication stream plus the occasional vote, so a pool rarely holds more than one or two connections per peer. We picked the pool.

`RaftConnectionPool` (in `src/council/connection_pool.rs`) is a map from peer to a `Vec` of idle connections, behind an `Arc<tokio::sync::Mutex<...>>` so every client the factory hands out shares it. That sharing matters more than it looks. openraft calls `RaftNetworkFactory::new_client` for every replication stream and every vote, so a pool held by one `TcpRaftNetwork` would be thrown away at the next election. The lock is held only to push or pop, never across a network call.

The pool holds both plain TCP and TLS streams, which are different types. Rust's answer is a *trait object*:

```rust
pub(crate) trait RaftIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> RaftIo for T {}

pub(crate) struct RaftConnection {
    pub(crate) stream: Box<dyn RaftIo>,
    // ...
}
```

`RaftIo` has no methods. It just names the four traits a connection needs, because `dyn` can only be followed by one trait (plus auto traits such as `Send`). The second line is a *blanket implementation*: "every `T` that has these four traits has `RaftIo` too", so `TcpStream` and `TlsStream<TcpStream>` both qualify without us writing anything for either. `Box<dyn RaftIo>` is then a pointer to some value of an unknown type plus a table of its methods, much like a Go interface value or a C struct of function pointers. It costs one indirect call per read or write, which is nothing next to a syscall.

#### Cancellation safety comes from ownership

The part we worried about most is cancellation. openraft gives up on an RPC by dropping its future: Rust has no other way to cancel async work, so a future can stop at any `.await` and simply never resume. Suppose a heartbeat is dropped after it wrote its request but before it read the answer. If that connection went back into the pool, the next RPC would write its own request and read the *previous* one's answer. That's the classic pooled-connection bug, and it hands one RPC another's response.

Here the type system makes it impossible. `take` *moves* a `RaftConnection` out of the pool into the RPC's future, which owns it, and only `put` moves it back, after a complete request and response:

```rust
if let Some(mut connection) = self.pool.take(&self.peer, &check).await
    && let Ok(response) = Self::exchange(&mut connection.stream, &payload).await
{
    self.release(connection, &response).await;
    return Ok(response);
}
let mut connection = self.dial().await?;
let response = Self::exchange(&mut connection.stream, &payload).await?;
self.release(connection, &response).await;
Ok(response)
```

If the future is dropped half-way, so is `connection`, and dropping a socket closes it. There is no code path that returns a connection with a request in flight, so there's nothing to remember. `if let ... && let ...` is a *let chain* (stable since Rust 1.88): both patterns must match for the block to run, and the second can use what the first bound. When the pooled connection fails, most often because the peer closed it while it sat idle, the RPC falls through to a fresh dial and sends again. Sending a Raft RPC twice is safe, because appends, votes and snapshot chunks are idempotent at the receiver.

The test for this, `a_cancelled_rpc_does_not_return_its_connection_to_the_pool`, runs a stub peer that answers the first request 300 ms late, cancels the RPC at 50 ms, sends another and checks that it went over a second connection.

#### Certificates outlive handshakes

Chapter 4 told the story of a pooled `reqwest` connection that kept presenting an expired certificate, because a TLS resolver runs only at the handshake. A Raft pool would repeat that mistake, so a pooled connection is retired instead of reused when:

- it is older than 30 seconds or has been idle for 10;
- this node's identity changed since it was dialled. `LiveNodeIdentity::snapshot()` returns an `Arc<NodeIdentity>`, and each connection remembers the one it was dialled with. A renewal or a new trust set publishes a new `Arc`, and `Arc::ptr_eq` compares the two pointers, not the contents. It's one comparison and it can't miss a change;
- the peer's certificate chain, saved at the handshake, is now on the CRL (`CrlHandle::admits`).

The server applies the same rules from its side. It serves request after request on a connection until the peer goes quiet for 20 seconds or the connection turns 60, and before each request it re-checks the client's chain against the live CRL. A peer revoked mid-connection is cut off at its next RPC, as it was when every RPC paid a handshake. The client's limits are deliberately shorter than the server's, so the client retires a connection before the server closes it under it. Two `const` assertions check that at compile time:

```rust
const _: () = assert!(CONNECTION_MAX_AGE.as_secs() < SERVER_CONNECTION_MAX_AGE.as_secs());
```

A `const` item is evaluated by the compiler, so if someone raises the client's limit past the server's, `assert!` fails the build rather than a test. `Duration`'s `<` isn't allowed in a `const` context yet, which is why we compare seconds.

Two small things also changed. A frame used to go out as two writes (the length prefix, then the payload), which on a long-lived TLS connection can become two records and two TCP segments; now it's one write. And both ends set `TCP_NODELAY`, so the kernel sends a small frame at once instead of holding it until the previous segment is acknowledged (Nagle's algorithm). With one request per connection that never mattered. With a connection carrying a heartbeat every 150 ms, it would.

#### Did it help?

`examples/raft-heartbeat-rtt.rs` forms a three-voter council over the real transport (TCP, mTLS, live identities, node-bound connectors) on loopback and times `ensure_linearizable` on the leader, which is exactly what a linearizable read pays. The results, before and after, in both build profiles and with and without CPU load, are in the [council design doc](../design/gossip-mustard.md#33-raft-integration). On an M2 Max with an idle host, the median leadership check fell from 2.50 ms to 0.53 ms in a debug build and from 1.43 ms to 0.26 ms in a release build. Under full CPU load the medians fell by similar factors, but the slowest checks barely moved: once every core is busy, the tail is the scheduler's, not the handshake's. No check came near 150 ms on loopback either way, because the debug builds already carried the `ring` fix and loopback has no virtual network in the way. The honest summary is that the pool takes the handshake out of the heartbeat's budget entirely, rather than making a slow cluster fast.

#### One late round isn't a lost leader

The tail still bit, in a merge queue on a saturated CI runner ([#1009](https://github.com/reliaburger/reliaburger/issues/1009)). A test asked the leader for a test lease right after creating it and got a 503 "retry shortly". The leader was settled: the test checked a moment later that it still led. What failed was the single leadership check behind the read. openraft's `ensure_linearizable` sends one heartbeat round and gives each follower one `heartbeat_interval` (150 ms) to answer. If both followers miss it, the leader can't prove a quorum, the check fails, and the route treats the node as "not leader". The node then tries to forward the read, sees that its own metrics name itself as leader, and answers 503 rather than forward to itself. Running the test in three parallel lanes at a load average of about 147, a probe of 3,600 reads against the settled leader got two 503s. That's rare, but every read pays the odds.

The check itself is right: a leader that can't hear a quorum mustn't serve a linearizable read. Giving up after one round is the bug, because the route already had a 3-second budget for it. `CouncilNode::confirm_leadership` spends that budget:

```rust
pub async fn confirm_leadership(&self, within: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    let retry_pause = std::time::Duration::from_millis(self.raft.config().heartbeat_interval);
    loop {
        match tokio::time::timeout_at(deadline, self.is_leader()).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
        let believes_it_leads = {
            let metrics = self.metrics();
            let metrics = metrics.borrow();
            metrics.current_leader == Some(metrics.id)
        };
        if !believes_it_leads || tokio::time::Instant::now() + retry_pause >= deadline {
            return false;
        }
        tokio::time::sleep(retry_pause).await;
    }
}
```

`timeout_at` is `timeout` with an absolute deadline instead of a duration, so every attempt shares the one budget, however many there are. It returns `Err` when the deadline passes, and `Ok` wrapping the inner future's answer otherwise, which is why the `match` has three arms. The `{ ... }` block that computes `believes_it_leads` is there for the borrow: `borrow()` on a `watch::Receiver` holds a read lock until the guard is dropped, and the guard is dropped at the block's closing brace, before the `sleep`'s `.await`. The retry only runs while the node still believes it leads. A follower knows another voter leads, so it gets "no" straight away and forwards the read, with no added delay.

The unit test models the slow followers with the in-memory router: it holds elections on every voter, cuts the leader off from both followers, checks that one `is_leader` round fails, and heals the partition 300 ms later while `confirm_leadership` is running. With the same probe and load, 102 runs of the test made 30,600 reads and got no 503. The integration test also stopped treating the 503 as fatal: it retries that one documented answer for up to 30 seconds and asserts 200 on whatever comes back.

The fix covered the lease routes and nothing else, and the same test found the gap two days later, on a loaded macOS runner. After the killed writer came back, it asked the registry for a manifest and got 503 where it expected 404. A manifest GET reads the council's catalogue, so the node's registry asks the leader through `/v1/registry/query`, and that route, like `/v1/registry/proposal`, still proved leadership with a single `ensure_linearizable` round inside `security_state_linearizable`. Both routes now call `security_state_confirmed`, which gives a settled leader the same 3 seconds. We didn't change `security_state_linearizable` itself: certificate renewal, the CA routes and more than a dozen call sites use it, and each has its own budget to think about. Weeks later the CA routes failed the same way in CI, so we checked those budgets and moved every request path to the confirmed read ([Chapter 17](17-a-million-jobs.md), #1937). The unit test is the lease test's twin: it partitions the leader under an election hold, checks that the one-round read fails, and heals 300 ms into the confirmed read. The integration test also retries the manifest GETs' 503 for up to 30 seconds, because that 503 is the registry failing closed (see [Chapter 5](05-where-the-images-live.md)), and a leader the rejoining writer briefly unsettles still gives it.

#### Who leads, and can I prove it?

`CouncilNode` answers two questions that sound like one. `current_leader()` asks "who leads?" and returns openraft's view: the node this one last heard from as leader, or itself. `is_leader()` asks "can I prove I lead, right now?" and runs `ensure_linearizable`, which needs a quorum to answer. Most of the time the answers agree. Sometimes they don't, and the gap is a node that Raft still names as leader but that can't hear a majority. openraft restores a node that led before a restart as leader, so every leader is in that gap for the council's startup recovery probe. A leader cut off from its followers is in it too, until someone else wins an election.

That gap is exactly where a lease goes wrong. A lease the leader hands out (a view lease, or since 0.4.0 a failover address) is only as good as the leader's right to hand it out. A leader cut off in a minority is still in the gap: Raft names it, and nothing stops it renewing leases for the nodes on its side of the cut while the majority elects someone else. So a renewal is answered only after `is_leader()`, a proof that starts *after* the renewal arrived. Chapter 3's failover addresses lean on this ([One address, one owner](03-talking-to-each-other.md#one-address-one-owner)).

Every leader-only API route used to follow the same pattern:

```rust
if !council.is_leader().await {
    let Some(leader_url) = leader_api_url(&state, &council).await else { ... };
    // forward the request to leader_url
}
```

Spot the hole? A node in the gap fails `is_leader`, so it forwards. `leader_api_url` looks up `current_leader`, which names this node, and builds a URL for this node's own API. The request comes straight back into the same handler, which fails `is_leader` again and forwards again. Each hop opens a fresh mTLS connection and carries the caller's token, and nothing limits the depth. The 0.2.1 soak found it three times ([#1069](https://github.com/reliaburger/reliaburger/issues/1069)), after a quorum-loss fault, a power cut and a graceful whole-cluster restart. The soak's job controller polls `GET /v1/batch/{id}`, so it fed the loop without trying. One node reached 1.7 GB of RSS within 18 seconds of starting on a 2 GB VM, with 2,818 established TCP connections from itself to its own API port. The kernel then killed everything except the node (which had a low OOM score), and the node thrashed until DNS and `nft` timed out.

A few routes already knew about this. The lease routes and the upgrade calls checked whether their own metrics named themselves before forwarding, and each had a private header that refused a second hop. They were each fixing the bug locally. The fix makes that the rule for every route, with two guards in shared code.

The first guard is that `leader_api_url` never names this node. It now returns a `Result` whose error says why there's nowhere to forward:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum NoLeaderRoute {
    #[error("no cluster leader known yet; retry shortly")]
    Unknown,
    #[error("this node holds the leader role but can't confirm it with a quorum; retry shortly")]
    ThisNode,
    #[error("this request was already forwarded to this node, which can't confirm it leads; ...")]
    AlreadyForwarded,
}
```

The old `Option<String>` could only say "here's a URL" or "no leader". It had no way to say "the leader is me, and I can't prove it", so that case slipped through as a URL. With an enum the compiler made us visit every call site, because each `let Some(url) = ... else` stopped type-checking. `NoLeaderRoute` also implements axum's `IntoResponse`, so most sites answer with `Err(refusal) => return refusal.into_response()`: a 503 with the message as JSON, and no outbound request at all. Sites that had their own "no leader known" wording, such as the fault reservation and the build runner, keep it by matching `NoLeaderRoute::Unknown` first. The upgrade calls, which used to treat "my metrics name me" as "I lead", now ask `confirm_leadership` too, and answer `ThisNode` when it says no.

The second guard is defence in depth. Every request one node forwards to the leader now carries `x-reliaburger-forwarded: 1`, added by `mark_leader_forwarded`. A node that receives a marked request and can't confirm it leads answers 503 instead of forwarding it again. That catches the loops the first guard can't see: two nodes that each think the other leads, or a stale gossip directory pointing back at the sender. A confirmed leader ignores the header and serves the request, so a marked request still lands. Anyone can set the header, but all it ever does is turn a forward into a 503 for the client who set it. It grants nothing, so there's nothing to authenticate.

There was a third hole, and it only showed on a node with no council seat. `leader_api_url` asked Raft who led — `current_leader` and the Raft membership table — and a worker's Raft metrics name no leader, because a worker isn't in Raft at all. So every write a worker couldn't serve answered `no cluster leader known yet`, a 503 that retrying never cleared: the worker knew the leader perfectly well through gossip, just not through Raft. `GET /v1/diagnostics/apps` had already hit this once ([#436](https://github.com/reliaburger/reliaburger/issues/436)) and been fixed in isolation; [#3487](https://github.com/reliaburger/reliaburger/issues/3487) is the same fault on every other forwarding route. The fix folds both leader-URL helpers — `leader_api_url` and the upgrade path's `leader_base_url` — onto one resolver that tries the gossip `NodeDirectory` first (the `leader_api_address` from above, the one source a seatless node has) and falls back to the Raft membership table only when no directory is attached, as in the small test routers. The guard that rules this node out and refuses a second hop stays in front; all that changes is where the leader's address comes from. A worker now forwards apply, scale, stop, delete, rollback, batch and the token writes to the leader, carrying the caller's own credential so the leader repeats every authorisation check, exactly as a follower does.

How the directory reaches the resolver took two tries. The first added a 32nd argument to `router_with_upgrade`, and every caller in the tests grew a `None` it didn't care about. Now the function is two steps: `api_state` builds the `ApiState` the handlers share, with `directory: None`, and `router_from_state` builds the router around it. `bun` sets `api_state.directory` between the two, in one place, and everybody else calls `router_with_upgrade`, which runs both. A struct field you assign is how Rust spells an optional argument: there are no default parameter values, so a long positional list can only grow, while a field with a default costs nothing to the callers that don't set it. `router_from_state` also attaches the same directory as the `LeaderDirectory` extension, so the handlers that take it as an extractor and the helpers that read it from the state can't disagree.

Gossip is a hint, and a hint goes stale. After an election a worker's directory names the old leader until the new leader's gossip arrives. `a_write_through_a_node_whose_directory_names_the_old_leader_is_refused_until_it_names_the_new_one` stages exactly that with the in-memory Raft router: three voters, and a worker outside them whose directory it controls. It cuts node 1 off, waits for a new leader, and applies through the worker. The request reaches node 1 carrying `x-reliaburger-forwarded`, node 1 can't confirm it leads, and the second guard answers 503 without forwarding again. The worker relays that 503 with node 1's own words, "already forwarded to this node, which can't confirm it leads". The test then checks that no node holds the refused write, heals the partition, and gets the same refusal from node 1 as a follower. Only when the directory names the new leader does the write land. So a stale directory costs a retry and never a lost or falsely reported write: the worker never answers for the leader, it only passes on what the node it asked said.

Forwarding the writes left the quiet half of #3487: the reads. A worker's copy of the council's state is empty and stays empty, so every handler that answered from `council.desired_state()` answered "nothing" with a 200. `GET /v1/apps` said `[]`, so `relish apply --dry-run` of a file that was already applied said "1 to create". `relish policy audit` found no policies to audit on a cluster with three. You can't tell that answer from a cluster that really has nothing, which makes it worse than the 503 was.

Twenty handlers had the fault, and the first instinct is twenty fixes: find each `desired_state()` and put a forward in front of it. That is how #436 fixed one of them, and how the other nineteen got left behind. So the fix is one function and one table, in `src/bun/api/seatless.rs`:

```rust
pub(crate) enum SeatlessRead {
    Forwards,
    AsksItself(&'static str),
    NodeLocal(&'static str),
    Gap(&'static str),
}

pub(crate) const SEATLESS_READS: &[(&str, SeatlessRead)] = &[
    ("/v1/health", NodeLocal("this node's own liveness")),
    ("/v1/apps", Forwards),
    // ...
];
```

An enum variant in Rust can carry data, and here three of the four carry a `&'static str`: a string slice that lives for the whole program, which is what a string literal is. That makes the reason part of the value. You can't write `NodeLocal` without saying why the answer is this node's own, because the variant doesn't exist without its text.

`forward_council_reads` is an axum middleware: a function that takes the request and a `Next`, and either calls `next.run(request)` to let the handler answer or answers itself. It's mounted with `route_layer` inside the authentication layer, so by the time it runs the caller has been checked once by this node. For a `GET` whose route is `Forwards`, on a node that `has_council_seat` says is outside Raft's membership, it sends the request to the leader with `forward_get_to_leader`, which copies the caller's `Authorization` and `Cookie` headers and nothing of the node's. That's the rule that keeps this safe: the leader sees the caller's own credential, so it authorises and filters exactly as if it had been asked directly. A worker that fetched as itself would get the whole answer, and would have to filter it for the caller as well as the leader does. `GET /v1/moves` got that wrong once (#3461). A voter or a learner has a seat and a real copy, and answers from it as before.

Two requests don't get forwarded. One that already carries `x-reliaburger-forwarded` gets the 503 from the second guard, so a directory that points at a worker can't start a loop. And one that a node passed on for a person without that mark came through the node relay (`/v1/nodes/{node}/relay/...`), whose caller asked for that node's own answer: `relish council` and the per-node GitOps drift check rely on it.

`every_read_says_what_it_does_without_a_council_seat` holds the line. It walks every `GET` row of `ROUTE_MATRIX`, the table from chapter 10 that a new route already has to join, and fails for one with no row in `SEATLESS_READS`. So the next person to add a read has to choose, with the handler open in front of them. The table is honest about what's left, too: the `Gap` rows are reads that still lean on the empty copy, such as the dashboard's GitOps and proposals pages, which can't be forwarded because a browser session belongs to the node that issued it.

Three writes had a smaller version of the same fault. A job replay, a deploy cancel and an apply under a test lease each looked the object up in the council's state before forwarding, so a worker answered 404 for a run the leader holds. `council_without_a_seat` gives them the same test the layer uses, and on a worker they forward first. The last piece was in relish. The dry run read the policies with `.unwrap_or_default()`, which turns any error into "no policies": a failed read printed a clean plan for a file a policy would refuse. It's a `?` now, so the dry run fails with the API's own error. `unwrap_or_default` is the right tool when the default means the same thing as the failure. Here it meant the opposite.

The tests build the gap with the in-memory Raft router. Three nodes elect node 1, then the router partitions node 1 from both followers and the test waits until `is_leader` fails while `current_leader` still answers `Some(1)`. Node 1's API port is a bare TCP listener that counts every connection it accepts. `a_leader_without_quorum_answers_503_instead_of_forwarding_to_itself` sends apply, stop, batch submit, batch status, upgrade start and abort, the desired-apps read and a build signature to node 1, expects 503 from each, and expects the counter to read zero. Before the fix, the first call came back 502: node 1 had connected to itself, and the counting listener hung up. `a_follower_never_forwards_a_request_another_node_already_forwarded` sends the same calls with the header to a healthy follower, whose leader is a fake that records what reaches it, and expects 503 from each and nothing recorded. `a_follower_marks_every_request_it_forwards_to_the_leader` checks the other side: the fake leader sees the header on everything it receives.

### Deadlines we didn't choose

`CouncilConfig::to_openraft_config` used to set five fields and take openraft's defaults for everything else. Defaults are someone else's guess about your system, and two of openraft's govern snapshot transfer. Each snapshot chunk got `install_snapshot_timeout`, 200 ms, to be sent, received, decoded and answered, and a chunk was up to `snapshot_max_chunk_size`, 3 MiB. A chunk that missed its 200 ms didn't get retried on its own. openraft dropped the RPC and the next attempt started again from offset 0, so a member that needed a snapshot over a slow link failed in exactly the same place for ever. That member is usually the one you need most: a fresh node replacing a dead voter, after the leader has already purged the log it would otherwise replay. It never caught up, so it was never promoted, and the council stayed one failure from losing quorum ([#2367](https://github.com/reliaburger/reliaburger/issues/2367)).

Our transport made it worse. The chunk's bytes are a `Vec<u8>`, and `serde_json` writes a `Vec<u8>` as an array of decimal numbers: `[123,34,97,...]`. The snapshot is itself JSON text, so most of its bytes are two or three digits plus a comma, about 3.6 bytes of frame per byte of snapshot. A 3 MiB chunk became an 11 MiB frame.

Both defaults are now our own decisions, as named constants with the reasoning beside them. A chunk gets 10 seconds (`SNAPSHOT_CHUNK_TIMEOUT_MS`, the transport's own bound on any RPC) and carries 256 KiB (`SNAPSHOT_CHUNK_BYTES`), under 300 ms of transfer even on a 10 Mbit/s link. The last chunk also waits while the follower decodes the whole state and fsyncs it, which is why seconds rather than milliseconds.

The encoding needed a Rust trick we haven't used yet. The obvious fix is to tell serde "write this field as base64", and serde has an attribute for it: `#[serde(with = "module")]` on a field makes serde call `module::serialize` and `module::deserialize` for that field instead of the type's own implementation. But the field is `InstallSnapshotRequest::data`, and `InstallSnapshotRequest` belongs to openraft. We can't add attributes to another crate's struct. What we can do is put the attribute one level up, on the variant of our own enum that carries the request:

```rust
pub enum RaftRpc {
    AppendEntries(AppendEntriesRequest<TypeConfig>),
    Vote(VoteRequest<u64>),
    InstallSnapshot(#[serde(with = "snapshot_chunk_wire")] InstallSnapshotRequest<TypeConfig>),
    CouncilVoters,
}
```

`snapshot_chunk_wire` serialises a local mirror of the request. On the way out it *borrows* the vote and the metadata (`&'a Vote<u64>`, a struct with a lifetime parameter, so the mirror can't outlive the request it points into) and holds only the chunk, freshly encoded as a base64 `String`. On the way in it reads an owned mirror and decodes the string back into bytes. Everyone else still builds and matches `RaftRpc::InstallSnapshot(InstallSnapshotRequest { .. })` exactly as before; only the bytes on the wire changed. `an_install_snapshot_frame_is_at_most_a_little_larger_than_its_chunk` encodes a 64 KiB chunk and holds the frame under 1.4 times that, and `an_install_snapshot_chunk_round_trips_through_its_frame` checks nothing is lost. The wire format changed, so `protocol` in `CURRENT` went up with it, from 61 to 62: nodes on either side of the change refuse each other. It was 0.3.4's first format change, so it carries the release's one bump: the state format went from 76 to 77 at the same time, and every later wire or state change in 0.3.4 adds its line under the same heading in `src/compatibility.rs` instead of bumping again.

The behaviour test needed a slow link, and the in-memory router had none. `InMemoryRaftRouter::delay_snapshots` makes each chunk sleep before it reaches the follower. `a_learner_installs_a_snapshot_over_a_link_slower_than_a_heartbeat` compacts a leader's log, delays every chunk by 400 ms and adds a learner. With openraft's 200 ms the learner never held the key written before the snapshot; with ours it has it in well under a second.

### A batch needs a byte limit too

AppendEntries had the same shape of problem with a different deadline ([#2370](https://github.com/reliaburger/reliaburger/issues/2370)). openraft sends a lagging follower up to 300 entries in one RPC (`max_payload_entries`) and gives it `heartbeat_interval`, 150 ms. Nothing bounded those 300 entries by *bytes*. Our endpoint catalogue was written whole on every change (it isn't any more; see [Talking to Each Other](03-talking-to-each-other.md)), and a placement pass can carry 131,072 placements, so a follower that came back 300 entries behind could be sent hundreds of megabytes in one frame. The receiver drops any frame over 64 MiB and closes the connection. The leader saw that as an unreachable peer, backed off, and sent the very same batch again. For ever.

openraft has the fix built in; we just never used it. Its replication task doesn't read the log with `try_get_log_entries` but with `limited_get_log_entries(start, end)`, a trait method whose default returns the whole range. A trait in Rust can ship a *default method body*, which an implementation gets for free unless it writes its own, and our log readers never wrote one. Now `DurableLogReader` and the in-memory reader stop before the entry that would take the batch past `LOG_READ_BUDGET_BYTES` (4 MiB), and always return the first entry, however big: openraft's contract says a non-empty range must never come back empty. The durable log stores entries as JSON, the same encoding they travel in, so the stored length redb already hands us is a fair measure of frame bytes, with no decoding to count.

Two more limits close the gaps the budget leaves. `TcpRaftNetwork` refuses to send a frame over 48 MiB and tells openraft why with `RPCError::PayloadTooLarge`, hinting at half the entries it was given. That's the one error openraft answers by sending *fewer* entries straight away, instead of retrying the same ones. Getting there meant separating "too large" from "unreachable" inside the transport: `rpc_sized` returns a small private `SendError` enum, and only `append_entries` looks at the difference; every other RPC turns it back into `Unreachable`. And `CouncilNode::write` refuses a request over `MAX_ENTRY_BYTES` (32 MiB of JSON) with `CouncilError::EntryTooLarge` before it reaches the log, because one entry nothing can carry would sit at the head of the log and stall every commit after it. Counting the request's JSON size uses a tiny type that implements `std::io::Write` and only adds up lengths: `serde_json::to_writer` streams into it and nothing is allocated. Two `const _: () = assert!(...)` lines make the compiler check the order of the three limits (entry < send < receive), so nobody can raise one past the next without a build error.

`a_bounded_read_stops_at_the_byte_budget_but_returns_at_least_one_entry` covers both readers, `an_append_too_large_for_a_frame_asks_openraft_for_a_smaller_batch` covers the transport without ever dialling, and `a_write_too_large_to_replicate_is_refused_before_it_reaches_the_log` checks the log doesn't move. The end-to-end one, `a_learner_far_behind_on_large_entries_catches_up_over_tcp`, writes 80 MiB of entries and then adds a learner over real TCP. Without the budget it never catches up; with it, a few seconds. Writing that test taught us something too. Our first version waited with `metrics.wait_for(...)` and kept the result in a variable. `wait_for` returns a `watch::Ref`, which holds the channel's read lock for as long as it lives, so openraft's next metrics update waited behind it and the test hung at shutdown. It's the same rule that bit the runtime twice (#1273, #1433): copy what you need out of a borrow, and let it go.

Bytes weren't the only limit, though. Time was too ([#2783](https://github.com/reliaburger/reliaburger/issues/2783)). That end-to-end test started failing in the coverage run on CI, where every line of code also bumps a counter. We looped it on a MacBook's efficiency cores, under `cargo llvm-cov nextest`, and it failed every time. The learner hadn't fallen behind slowly. It hadn't applied a single entry. Encoding one 3 MiB batch as JSON took 280 to 430 ms there, and openraft gives an AppendEntries `heartbeat_interval`, 150 ms. When that runs out, openraft drops the RPC future and sends the same batch again, which takes just as long. A `Timeout` is the one error openraft never answers with a smaller batch. A fast CPU on a slow link gets stuck the same way: 4 MiB takes about 335 ms to cross 100 Mbit/s.

So `TcpRaftNetwork::append_entries` keeps its own deadline now. openraft hands every RPC an `RPCOption`, whose `soft_ttl()` is three quarters of the hard limit, and it exists for exactly this: the transport gets to give up gracefully before openraft gives up for it. The deadline covers *sending* only: encoding the frame and writing it to the socket. A batch of more than one entry that can't be sent within it comes back as `PayloadTooLarge` with half the entries, the same answer a frame too large gets. openraft keeps that hint for ten RPCs, then tries a full batch again. Waiting for the answer doesn't count. Our first version put the whole round trip under the soft deadline, and a review caught what that costs: a Wyse follower whose redb fsync on eMMC can take 120 ms under I/O used to answer inside 150 ms, and would have had every batch cut to one entry. Splitting the budget took a third variant on `SendError`, `SendTooSlow`, and a `write_budget` that `exchange` puts on `write_frame` alone. Encoding never yields, so it can use up the budget before a byte is written, or outlast even openraft's hard deadline. That's fine: the RPC checks the clock right after encoding and returns at once, and tokio's `timeout` polls the future it wraps before its own timer, so openraft sees the smaller-batch answer, not a timeout. A single entry can't be halved, and that left one hole ([#2786](https://github.com/reliaburger/reliaburger/issues/2786)). The council admits entries up to 32 MiB on purpose (a placement pass of 131,072 placements is about 20 MB), and one of those takes longer than 150 ms to cross anything slower than about 2 Gbit/s. openraft dropped the attempt at 150 ms and started again from the first byte, for ever.

Lowering the entry limit would have broken the placement passes, and moving big payloads out of the log, the way snapshots travel, is a lot of machinery for a rare entry. The fix lets the send outlive the attempt, but only when it has to. The entry is encoded once. A small one goes out the usual way, under the same send budget a batch gets. One whose frame is over 256 KiB, or one that can't be *sent* within that budget, is detached. Size has to count on its own, because a missed write can't always show a slow link: a kernel that has grown a connection's send buffer to a few MiB takes a frame that size at once, and then the bytes sit in the buffer while the call waits for an answer. openraft drops the call at 150 ms, the connection closes, and the buffered bytes go with it. 256 KiB is the snapshot chunk size, and it crosses 100 Mbit/s in about 21 ms. The threshold is a trade, and both sides of it keep a corner. An entry over 256 KiB sent while a follower is cut off waits on its stuck send for up to the 10 s limit after the partition heals, instead of getting a fresh connection 150 ms later. An entry of 256 KiB or less is still sent in place, so on a link under about 14 Mbit/s, with a send buffer grown big enough to take it whole, it can still miss every deadline, the original livelock in miniature. A detached entry's send is different: `append_entries` starts its send on its own task with `tokio::spawn`, and keeps the task's `JoinHandle` in the `TcpRaftNetwork` itself, not in the future openraft is waiting on. When openraft's timeout drops that future, the task carries on. openraft's next attempt at the same append (the same vote, the same entry's place in the log) finds the task under way and waits for it again, and the attempt that's waiting when it finishes takes the follower's answer.

Our first version detached every single entry, and the review found what that costs. In a quiet cluster almost every write is a single entry. Send one while a follower is briefly cut off and its task hangs on a connect or a read that will never complete; every retry joined it, so after the partition healed the follower waited up to the 10 s limit, where a fresh 150 ms attempt used to catch it up at once. If that follower was the leader's only quorum partner, commits stalled with it. So small entries keep the old behaviour, and even a detached send waits only one heartbeat interval for its answer once the frame is written. A send that finished with an error while nobody was waiting isn't handed to a later attempt either: that attempt sends afresh. Anything that shows openraft has moved on drops the task: another entry, a new vote, a heartbeat that already covers the entry, a change in this node's recovery claim (a detached frame carries the claim it was encoded under), or a chaos partition or quiesce, which used to stop new sends but not one under way. A batch is subtler, and a second review caught it. openraft's smaller-batch hint lasts ten attempts, about 1.5 s, and then openraft grows the batch back around the entry that's still sending. Dropping the send then restarted it from the first byte, so an entry that needed more than about 1.5 s still never arrived. A batch from the same place in the same leader's log now keeps the send, and gets `PayloadTooLarge` with a hint of one entry, without sending anything, so openraft's next attempt is the entry alone, which joins. Dropping a `JoinHandle` in Rust doesn't stop its task, it only detaches it, so the field holds a small wrapper whose `Drop` calls `abort()`. That way a send nobody will collect doesn't keep running until its 10 s limit. That limit is what bounds a single entry now: 32 MiB needs about 27 Mbit/s. An entry slower than that still never arrives, ten seconds at a time instead of 150 ms. `a_single_entry_too_slow_for_one_deadline_arrives_over_several` reproduces the livelock with a peer that reads 4 MiB at about 8 MB/s, half a second, and retries the way openraft does: before the fix it never arrived in 10 s, and now it arrives once, whole. `a_small_entry_arrives_soon_after_a_brief_partition_heals` is the review's case, a follower that answers nothing for a second, and a dozen more pin down when a send is joined and when it's stopped. Each of those first checks that the send really was in flight (`network.in_flight.is_some()`), because the review noticed they could otherwise pass without ever stopping anything.

The encoding itself had a second problem ([#2787](https://github.com/reliaburger/reliaburger/issues/2787)): those 280 to 430 ms ran on the tokio worker that polled the RPC, and every other task queued on that worker waited with it, which breaks the rule we hold everywhere else, never block the runtime. `encode_envelope` now hands a large append, or a snapshot chunk, to `tokio::task::spawn_blocking`. "Large" took a second look. Our first version sent every append that carried an entry, and nearly every commit carries one: a 100-byte write then paid for a thread hand-off and a semaphore, and a busy pool would have stalled commits while heartbeats sailed through. Now an append goes to the pool only if its entries encode to more than 256 KiB. Finding that out mustn't cost a full encoding. Our first try encoded into a counter that implements `std::io::Write` and fails once the count passes the limit, and a re-review found the hole in it: `serde_json` scans a whole string for characters to escape before it writes any of it, so one 32 MiB value was still read end to end on the runtime. `json_len_exceeds` is a `serde::Serializer` of its own instead, about two hundred lines of trait methods that add up lengths. It counts a string as its length plus two quotes without reading it, and stops at the first item past the limit, so the check costs at most 256 KiB of items, however big the entries are. Implementing `Serializer` is how you get a new output format in serde: every type that derives `Serialize` drives it through the same calls it makes on `serde_json`. Commas and escapes are left out, so the estimate is never above the real length, which is right for deciding where to encode, though not for deciding whether something fits. Votes, heartbeats and small commits are encoded where they are. The closure has to own the envelope (`move ||`), because the blocking pool's thread may outlive the borrow, and that's fine here: the RPC is consumed by the send anyway. Moving the work changed the deadline logic too. While the encoding ran inline nothing could interrupt it, so the RPC checked the clock afterwards. Now it yields, so the send budget wraps it in its own `tokio::time::timeout`. When the budget runs out first, the RPC stops waiting, but nothing can stop a closure already running on the blocking pool: it finishes an encoding nobody reads. One of those is a waste we can accept. A pile of them isn't, and openraft's retries, 150 ms apart, could start one after another on a core slow enough to need more than 150 ms per encoding. So each peer gets an `EncodeSlot`, a `tokio::sync::Semaphore` with one permit. The factory keeps the slots in a map keyed by peer and hands the same one to every client for that peer, because openraft builds two clients per replication stream, one for appends and one for snapshots, and new ones whenever a stream restarts. The encoding takes the permit with `acquire_owned`, which returns a permit that owns its share of the semaphore rather than borrowing it, so it can move into the closure and live exactly as long as the encoding does, whether or not anyone is still waiting. The next attempt waits for the permit inside its own send budget, and gives up the same way. `abandoned_encodings_to_one_peer_do_not_pile_up` proves it without trusting the clock. First the test holds the permit itself, and four attempts start nothing. Then it holds a test-only latch inside the encoding's closure, so the encoding can't finish while the test checks that the permit is still taken after its attempt gave up, and that four more attempts start nothing beside it. The first version of that test passed just as well with the permit dropped the moment the attempt gave up; the latch is what makes it fail. A single entry needed one more step, because it can't shrink. If openraft dropped the attempt while its entry was still encoding, the next attempt would have started the encoding again, and an entry slower to encode than 150 ms would never get past it. So a single entry is encoded on its own task too, kept in the same `in_flight` slot as a detached send, now an enum with an `Encoding` stage and a `Sending` stage, and the next attempt at the same append picks the encoding up where it is. That also fixed a small waste the review spotted: the detached send used to encode the entry a second time. Now the bytes are encoded once, and the size check that decides whether to detach reads their length.

The review of that change pointed at the other end of the wire ([#2836](https://github.com/reliaburger/reliaburger/issues/2836)). Every follower decoded each frame, up to 64 MiB of JSON, with `serde_json::from_slice` on the worker serving the connection: the same cost the sender had just moved off, paid again on the far side, and on a far-behind learner catching up, paid frame after frame. The receiver has it easier than the sender, because it already holds the frame as an owned `Vec<u8>` and knows its length before decoding a byte. `decode_frame` decodes anything over 256 KiB on the blocking pool, moving the `Vec` into the closure, and everything smaller where it is. `only_large_frames_are_decoded_on_the_blocking_pool` holds the pool's only thread and polls once: a heartbeat, a vote and a small commit come back `Ready`, a 1 MiB append `Pending`. `a_large_append_is_encoded_on_the_blocking_pool` uses the crate's `assert_runs_on_blocking_pool` helper: it holds the pool's only thread, polls the append once and expects `Pending`, because encoding in place would have finished inside that poll. That's why the end-to-end test now writes 320 entries of 256 KiB instead of 80 of 1 MiB: the same 80 MiB, still more than 64 MiB in the first 300 entries, but with room to shrink. `an_append_that_cannot_be_sent_before_its_deadline_asks_for_a_smaller_batch` writes 8 MiB to a peer that never reads, and expects a hint of two before openraft's timeout fires. `a_peer_that_answers_slowly_but_in_time_gets_the_whole_batch` is the review's case: a peer that answers after 130 ms of a 150 ms deadline gets its whole batch. `an_encoding_slower_than_the_whole_deadline_still_asks_for_a_smaller_batch` gives openraft 1 ms, and `an_abandoned_append_is_not_pooled_and_the_next_one_redials` checks that a half-sent frame's connection never goes back in the pool.

The test's wait changed too. It used to give the learner 30 seconds in all, which said nothing useful about a slow build. Now it fails only when the learner stops making progress for 20 seconds. A stuck learner (#2370's oversized frame, or a batch that never fits its deadline) makes no progress at all. A slow build only makes slow progress. On the efficiency cores, the old code applied nothing in 18 runs out of 18; the new code applied 221 of 321 entries in its first minute, which is slow, but it's moving.

### A follower with a slow disk

Those 150 ms retries had a cost on the receiving end too, and it took a soak to find it ([#2888](https://github.com/reliaburger/reliaburger/issues/2888)). Every long soak throttles one node's disk writes to 20 IOPS for up to three minutes (`node-slow-fsync`), and in every one since 0.3.2 that node's Bun grew by 60 to 130 MiB during the hold. In the 0.3.6 gate it finally tripped the leak check. Nobody knew whether it was a buffer filling up behind the stuck disk or just glibc keeping freed pages.

We reproduced it with three Buns on one VM, a job benchmark running and one follower throttled the soak's way. The follower grew by 107 MiB in three minutes, and `ss` showed why: about 190 Raft connections open to it, most of them already closed by the leader, with 5 MB of frames nobody had read yet. Here's what happens. The follower hands each AppendEntries it reads to its Raft core through openraft's queue, which is unbounded, and the core works through it one request at a time, waiting on each log write. With the disk throttled, one write takes seconds. Meanwhile the leader gives each attempt 150 ms, drops it, and sends the same batch again on a new connection. Our server gives up on a request after 10 s, but dropping our side doesn't take the request back out of openraft's queue. So every retry left another copy of the batch inside Raft, hundreds of them a minute. When the write landed, the core drained the queue in a second (the copies were all for entries it already had) and freed them. glibc kept the pages until Bun's ten-minute `malloc_trim`, and the soak always killed the node before then. In our run the next trim gave back 90 MiB. So it wasn't a leak, but it wasn't harmless either: a 2 GiB appliance on slow eMMC can't spare 130 MiB every time its disk stalls.

The fix is a gate in front of Raft, `AppendGate` in `src/council/append_gate.rs`. It's a `tokio::sync::Semaphore` with four permits (`APPENDS_IN_RAFT`), shared by every connection the Raft listener accepts: one for the append the core is writing and three queued behind it. The core never waits on the network between two batches, and a disk that's merely busy, taking 300 ms over a 150 ms deadline, doesn't get the leader turned away. Our first version had two permits, and under the job benchmark the followers turned away an append every half a minute without any throttle at all. Four batches of at most 4 MiB each is a bound a 2 GiB node can afford. Hundreds weren't. A request that finds no permit is closed unanswered. The leader reads that as an unreachable peer, backs off briefly and sends again, which is what it does for any follower that's down. It loses nothing, because it keeps every entry until a follower acknowledges it.

The interesting part is *when* a permit comes back. If the connection's handler held it, the 10-second deadline that drops the handler would return the permit while the request still sat in openraft's queue, and we'd be back where we started, only slower. So `append_in_slot` moves the permit into a task of its own with `tokio::spawn`, and that task calls `raft.append_entries` and drops the permit only once Raft has answered. `try_acquire_owned` is what makes that possible: it returns an `OwnedSemaphorePermit`, which holds an `Arc` of the semaphore instead of borrowing it, so the permit can move into a task that outlives the handler that asked for it. The handler awaits the task's `JoinHandle`. If the handler is dropped first, the task carries on (dropping a `JoinHandle` detaches the task, it doesn't stop it), and the permit with it. Turned-away appends are counted, and the first one let in after a stall logs one line saying how many, rather than a line every 150 ms.

`a_follower_stuck_on_a_log_write_holds_only_a_few_appends` builds a real follower on a `MemLogStore` whose writes take four seconds an entry, sends it one append and then eight more on fresh connections, the way the leader retries. Before the gate, all eight hung. Now at most three wait, the rest are closed at once, and once the write lands the follower answers the next append as usual. On the VM, the same three-minute hold now costs the throttled follower about 10 MiB, the same drift its untouched twin shows, instead of 107. Its Raft connections never went above four, and it turned the leader away 1,931 times in 47 log lines. With no throttle it turned away nothing.

A review asked the obvious next question. Heartbeats are AppendEntries too, ones with no entries, and the gate turned them away with everything else. openraft 0.9 has no pre-vote, so a follower that thinks the leader has gone quiet starts an election with a higher term, and that term unseats a perfectly healthy leader. We ran the VM experiment again, sampling every node's role and term once a second. Without the gate, the term stayed at 1 through the whole hold. With it, the term went from 1 to 4 a minute into the hold: the *other* follower, which the gate had made turn away two appends a moment earlier, stood as a candidate twice, and the leader stepped down for a second before winning again. The leader kept its seat, but a term bump is exactly the disruption we're trying not to cause. So heartbeats now get two slots of their own (`HEARTBEATS_IN_RAFT`), which batches can't fill. A heartbeat costs a few hundred bytes queued, and it's what tells a follower whose write has just landed that the leader is still there. `a_follower_full_of_batches_still_takes_a_heartbeat` fills the gate with batches and sends one heartbeat: before the change it came back refused at once, and now it waits for Raft like any append. `a_follower_turning_appends_away_starts_no_election` runs a two-node council over TCP whose follower takes 1.5 s per entry, longer than the election timeout, and checks every 50 ms for ten seconds that the term and the leader haven't moved.

That left two loose ends ([#2946](https://github.com/reliaburger/reliaburger/issues/2946)). The first was the leak check itself. Even with the gate, a hold leaves the follower with some freed memory that glibc keeps until the next trim, and `leak-rss` still judged the node minutes after the hold, so it was really judging where Bun's ten-minute trim clock happened to stand. Now the soak asks Bun for a malloc point (`malloc_stats()` and a trim, on `SIGUSR2`; [A Million Jobs](17-a-million-jobs.md) has the code) the moment it lifts the throttle, before it looks at that node again. The second was a report from the first VM runs that the throttled node kept growing about 15 MiB faster than its twin after the hold. We looked for it with three dev VMs running the soak's own throttle under the shared-container job benchmark (about 13,000 jobs a second), and a malloc point on both followers every five to ten minutes. The hold cost the throttled follower 9.5 MiB of anonymous memory, against 1.2 MiB on its twin over the same three minutes. The point right after the hold found 9.6 MiB that malloc held free on the throttled node and 2.6 MiB on the twin, while the bytes actually in use had risen by 4.3 and 3.3 MB: the difference was nearly all glibc keeping pages, and the trim gave 3.9 MiB back at once. After that the two nodes moved together. In-use bytes climbed at the same rate on both, from 44.0 to 62.0 MB on the throttled one and 43.8 to 60.5 MB on the twin over 35 minutes, which is the benchmark's own growth, not the hold's. So in this setup there was no residual growth to chase. A soak runs apps, discovery and log tails that a job benchmark doesn't, so that's evidence about Raft and the job path, not proof about the rest.

### The ClusterHandle

The agent needs to answer questions like "who's in the cluster?" and "who's the leader?" without holding mutable borrows on gossip or Raft. We use watch channels for this.

`MustardNode` publishes a `Vec<MembershipSnapshot>` on a watch channel after each gossip cycle. `CouncilNode` already exposes a `watch::Receiver<RaftMetrics>` via its `metrics()` method. The agent subscribes to both.

```rust
pub struct ClusterHandle {
    pub membership_rx: watch::Receiver<Vec<MembershipSnapshot>>,
    pub raft_metrics_rx: Option<watch::Receiver<RaftMetrics>>,
    pub council: Option<Arc<CouncilNode>>,
    pub snapshot_rx: mpsc::Receiver<CollectSnapshotRequest>,
}
```

The `BunAgent` holds an `Option<ClusterHandle>`. When it's `None`, the agent runs in single-node mode (same as Phase 1). When it's `Some`, the Nodes and Council API endpoints return real data from the gossip and Raft subsystems.

### Snapshot requests

The reporting worker needs data from the agent's supervisor (running instances, health status, ports). It can't borrow the supervisor directly because the supervisor lives inside the agent's event loop. Instead, the worker sends a `CollectSnapshotRequest` over a channel, and the agent responds with an `AgentSnapshot`.

This follows the same request-response pattern we use for every other agent command. The agent's `tokio::select!` loop has a new branch for snapshot requests, sitting alongside the command channel and health check timer.

### Configuration

The cluster section in `node.toml` now includes ports for all three protocols:

```toml
[cluster]
join = ["10.0.1.5:9443"]
gossip_port = 9443
raft_port = 9444
reporting_port = 9445
```

The `join` addresses point to existing nodes' gossip ports. Raft and reporting ports are discovered through the cluster: Raft addresses come from `CouncilNodeInfo.addr` in the Raft membership, and reporting parent addresses come from the council membership watch channel.

### The `relish join` command

There are two different addresses in this story, and mixing them up makes for
a wonderfully unhelpful TLS error. `[cluster].join` contains **gossip** seeds
on port 9443. `relish join` performs identity enrolment against an existing
member's **agent API**, normally HTTPS on port 9117:

```
$ relish join --token abc123 --node-id node-02 \
    --identity-dir node-02/identity \
    --ca-fingerprint sha256:0123... \
    https://10.0.1.5:9117
joined as node-02: identity written to node-02/identity
```

The joining machine creates its private key and sends a certificate-signing
request (CSR). The member atomically consumes the one-use token, allocates a
serial and signs the CSR. The private key never crosses the network. The CLI
checks the returned root fingerprint before it commits the identity bundle to
disk.

Now, notice what the command doesn't do. It doesn't write node configuration,
copy the cluster master key, start Bun or wait for gossip convergence. The
operator (or provisioning system) prepares those node-specific files first,
including `join = ["10.0.1.5:9443"]` and an `identity_dir` matching the command
above. Enrolment grants an identity. Starting `bun --cluster` makes it a live
node. Those are separate state transitions, which is rather easier to reason
about than a CLI printing "joined" before the process exists.

## Bootstrapping a cluster

Let's walk through what actually happens when you start three nodes from nothing. This is the moment where all those subsystems (gossip, Raft, reporting, scheduling) come alive.

### The first node

```
$ relish init cluster --cluster-name prod --node-id node-01
$ bun --cluster --runtime runc --config cluster/reliaburger.toml
```

`relish init` only writes the secure bootstrap files; the second command starts
Bun. Node 1's generated `[cluster]` section has an empty `join` list and
`gossip_port = 9443`. Because `join` is empty, Bun knows this is the first node
in a new cluster. Its operator API is a separate HTTPS listener on
`127.0.0.1:9117`.

Here's the sequence:

1. **Bind ports.** UDP socket on `:9443` for gossip. TCP listener on `:9444` for Raft. TCP listener on `:9445` for reporting.
2. **Create MustardNode.** It adds itself to its own membership table: one node, state `Alive`, incarnation 1. The gossip protocol starts cycling, but there's nobody to ping yet.
3. **Self-promote to council.** With an empty `join` list, the node initialises a single-member Raft cluster with itself. It calls `CouncilNode::initialize()` with a one-member set. Raft immediately elects it as leader (quorum of 1 = itself). Term 1 begins.
4. **Start the Raft RPC server.** TCP connections on the Raft port dispatch to the local `Raft<TypeConfig>` instance.
5. **Start the ReportAggregator.** As a council member, this node aggregates state reports from workers. Right now there are no workers, so it sits idle.
6. **Start the BunAgent.** The agent receives its `ClusterHandle` with the membership watch and Raft metrics. The Nodes endpoint returns one node (itself). The Council endpoint returns one member with itself as leader.

At this point you have a fully functional cluster of one. You can deploy apps, and they'll run on this single node. Not very resilient, but it works.

### The second node joins

```
$ bun --cluster --runtime runc --config node-02/reliaburger.toml
```

This happens after the `relish join --token ... --node-id node-02` enrolment
above. Node 2's config has `join = ["10.0.1.5:9443"]` (the first node's gossip
address) plus the provisioned master-key and identity paths.

1. **Bind ports.** Same as before, different host or different port numbers.
2. **Create MustardNode with seed.** Node 2 adds the seed address to its membership table and starts the gossip protocol. On its first cycle, it pings `10.0.1.5:9443`.
3. **Gossip discovery.** Node 1 receives the PING, learns about Node 2, and piggybacks this on its next outgoing messages. Node 2 receives Node 1's ACK with its membership list. Within one or two gossip periods (500 ms each by default), both nodes know about each other.
4. **No council yet.** Node 2 starts as a non-council worker. It doesn't run Raft.
5. **Start ReportWorker.** Node 2 reports to the leader, which is Node 1. It starts sending `StateReport` messages to Node 1 every 5 seconds.
6. **Leader notices.** On Node 1, the leader checks whether the council should grow. With `min_council_size = 3`, it wants at least 3 council members. It only has 1 (itself), and Node 2 just appeared. The cluster runtime sets `min_node_age` to zero, so Node 2 is eligible straight away, and the reconciler starts walking it in on its next two-second tick.

Two nodes. One is the council, the other is a worker. Apps can be scheduled on both.

### The third node joins

Same process as Node 2: bind ports, gossip discovery, start as a worker. Now the leader sees 3 total nodes, but still only 1 council member.

The leader runs `select_council_candidates()` again. Both nodes pass the eligibility filters (alive, not overloaded, and old enough, which with a zero `min_node_age` every node is). The algorithm scores them for zone diversity (if they have different `zone` labels, that's a bonus) and picks the best candidates. With a target of 3 and only 1 current council member, it needs 2 more.

The leader promotes them:

1. **Add as learners.** `council.add_learner(2, info)` and `council.add_learner(3, info)`. The new nodes start receiving Raft log replication but can't vote yet.
2. **Wait for catch-up.** The learners replay the existing log entries to build their `DesiredState`. For a fresh cluster this is fast: there might be only a few entries.
3. **Change membership.** `council.change_membership({1, 2, 3})`. All three nodes are now voters. Raft requires a quorum of 2 for writes. The cluster can now survive the loss of any single node.

Every node runs a `ReportAggregator`, but only the leader's receives reports, because every worker reports to the leader (the flat star from "The reporting tree" above). Promoting Nodes 2 and 3 doesn't move anyone's reports; a change of leader does, and the workers follow it on their next report.

You now have a proper 3-node council. If the leader dies, Raft elects a new one within 1–2 seconds. If a council member dies, the leader promotes a replacement from the worker pool.

### Trying it yourself: `relish dev create`

You don't need three machines, or even three terminals, to watch this happen. On a Mac, `relish dev create` spins up a real multi-node cluster in [Lima](https://lima-vm.io) VMs:

```
$ relish dev create mycluster --nodes 3
```

It builds `bun` and `relish` for Linux from your *current* source tree (in a reusable build VM, so the first run is slow and later ones are incremental; no cross-toolchain on your Mac needed), installs them on each node, gives every node an mTLS identity, and starts every agent with `--cluster`. What you test locally is the exact binary that runs in the VMs. There's a `--bun <path>` / `--relish <path>` escape hatch if you'd rather supply a prebuilt Linux binary and skip the build.

The VMs sit on Lima's `user-v2` network, which gives them VM-to-VM connectivity with no `socket_vmnet` or `sudo` dance, and each node advertises its own address on that network. That network isn't routable from the host, though, so you check on the cluster from *inside* a node, where `relish` reaches the local agent on `127.0.0.1:9117`. It does so over HTTPS: `dev create` leaves each VM's `relish` a context file with the cluster's root CA and an administrator token, so you don't pass either by hand (chapter 4 covers how the VMs get their identities):

```
$ limactl shell reliaburger-mycluster-1 relish council
Leader: reliaburger-mycluster-1
Term:   1

RAFT_ID              NAME                      ADDRESS
2169132481472150103  reliaburger-mycluster-1   192.168.104.1:9444
2169132481472150104  reliaburger-mycluster-2   192.168.104.3:9444
2169132481472150105  reliaburger-mycluster-3   192.168.104.4:9444

$ limactl shell reliaburger-mycluster-1 relish nodes
NODE                     ADDRESS               STATE   COUNCIL  LEADER
reliaburger-mycluster-1  192.168.104.1:9443    alive   yes      yes
reliaburger-mycluster-2  192.168.104.3:9443    alive   yes      -
reliaburger-mycluster-3  192.168.104.4:9443    alive   yes      -
```

One thing you'll notice: the council forms in seconds. That's the zero `min_node_age` at work. The ten-minute default belongs to `select_council_candidates()` as a library function, written for a production cluster that's already humming, but the cluster runtime that `bun --cluster` runs sets it to zero, so a fresh node is eligible right away. Age still orders candidates; it just doesn't block them. The reconciler then walks members in, one membership action per two-second tick, up to the council size cap. For a dev cluster you want to see form now, that's the right trade-off, and it's the same reconcile loop a production cluster runs.

When you're done, `relish dev destroy mycluster` deletes the VMs.

## Council membership changes

The council isn't static. Nodes join, nodes leave, nodes crash. The council adapts.

### What triggers a membership change?

Three things:

**1. A council member departs.** Either gracefully (it announces `Left` via gossip) or by crashing, when gossip declares it dead and the leader's `HealthTracker` stops counting it as alive. Raft's own heartbeats don't decide this. The remaining members continue with reduced quorum. The leader evaluates the candidate pool and promotes a replacement.

**2. The cluster grows past the current council size.** The council starts at 1 and grows towards `max_council_size` (default 7). With 3 nodes, you have 3 council members. With 50 nodes, you probably want 5. With 500 nodes, 7. The leader periodically checks whether the council should grow.

**3. A council member has to go.** The planner replaces a voter that's under sustained disk pressure, as well as a dead one. A voter an operator retired leaves the voter set straight away, without waiting for a replacement. It doesn't replace a voter for being busy. There's no CPU or memory figure to judge by, because gossip carries none (see "Resource availability" above).

### How it works mechanically

The leader drives all council changes. Nobody else can modify the Raft membership. The sequence is always the same:

1. **Evaluate.** The leader calls `select_council_candidates()` with the current gossip membership table. This returns a ranked list of eligible nodes.
2. **Add learner.** `council.add_learner(new_id, CouncilNodeInfo { addr, name })`. The new node starts receiving log replication. It doesn't vote yet.
3. **Wait for catch-up.** The leader watches the learner's replicated index in the Raft metrics. The planner promotes a learner only once it's within `max_promotion_lag` (64) entries of the leader's log, and promotes two at a time (`PromotePair`) so the voter count stays odd.
4. **Change membership.** `council.change_membership(new_voter_set)`. Raft handles the joint consensus protocol internally: openraft does the heavy lifting. The old set and new set overlap during the transition, so there's no moment where no quorum exists.

A voter that has to go isn't removed first. If a caught-up learner exists, the planner swaps it in for the voter in one change (`Replace`), adding before it removes, so the voter count never passes through an even number. With no replacement, two dead voters leave together (`RemoveVoterPair`), and never below `min_council_size`. Raft's joint consensus keeps each change safe.

### The selection algorithm

`select_council_candidates()` is a pure function. No side effects, no I/O. It takes a `MembershipTable` snapshot and returns candidates sorted by desirability:

1. **Filter.** Only `Alive` nodes are eligible. Must not already be on the council. Must have been in the cluster for at least `min_node_age` (zero in the cluster runtime, so in practice this never refuses anyone). A node that reports CPU or memory above the thresholds is skipped. None reports any yet, so this never refuses anyone either.
2. **Score.** Zone diversity comes first: nodes in zones not yet represented on the council score higher. Then age: older nodes are more stable. Then a deterministic tiebreak by `NodeId` (lexicographic).

The leader calls this function periodically (every gossip cycle, since it's cheap) and acts only when the result differs from the current council composition. Most of the time, nothing changes. When something does change (a member departed, a new zone came online, the cluster grew), the leader reacts within one gossip period.

### What happens to running apps during a council change?

Nothing. Council changes affect the control plane only. Running workloads are managed by the Bun agent on each node, which doesn't care about Raft membership. Apps keep serving traffic. Health checks keep running. The gossip protocol keeps probing. If the leader changes, workers point their reports at the new leader and send one straight away, so its view fills within a cycle.

## Healing the council

Time for a confession. For quite a while, the four-step sequence above was better than the code that shipped. The reconciler could *add* members, and it carefully never demoted the leader, a fix for an earlier bug where the leader could vote itself off the island. But somewhere along the way, "never remove the leader" had quietly become "never remove anyone". The voter set was a one-way ratchet.

Why is that so bad? Count the votes. A five-voter council needs three votes to commit anything. Now two voters die and stay dead. Quorum is still three of five, and exactly three nodes are alive: every single write needs every single survivor. One more failure — one reboot, one network blip past the timeout — and the cluster goes read-only. Forever. It doesn't matter that ten healthy spares are gossiping away in the membership table, because nothing ever frees the dead seats. The post-Phase-12 review flagged this as a High finding, and this section is the fix.

### A planner that returns one action

The heart of the fix is a pure function, `plan_council_action()`, that looks at what the reconciler observed this tick and returns *at most one* thing to do:

```rust
pub enum CouncilAction {
    AddLearner(u64),
    Promote(u64),
    PromotePair(u64, u64),
    Replace { promote: u64, remove: u64 },
    RemoveVoter(u64),
    RemoveVoterPair(u64, u64),
    RemoveLearner(u64),
    Nothing,
}
```

(It started with four actions. "Odd numbers only", below, explains the other three.)

One action per tick is a deliberate straitjacket. Membership changes are the most dangerous writes a Raft cluster performs, and the failure modes multiply when several are in flight. So the planner refuses to pipeline: if a joint-consensus change is still committing, it returns `Nothing`; otherwise it proposes the single next step. If that step fails or times out, nothing is remembered: the next tick observes the actual state and re-plans from scratch. Idempotent planning means retrying is free, which is what keeps the reconciler non-wedging: every operation is bounded by a timeout, every error is logged and abandoned, and the loop never blocks on a peer that won't answer.

The planner's input is worth a look, because it introduces a bit of Rust we haven't written ourselves yet:

```rust
pub struct CouncilObservation<'a> {
    pub voters: &'a BTreeSet<u64>,
    pub learners: &'a BTreeSet<u64>,
    pub leader_id: u64,
    pub health: &'a HashMap<u64, MemberHealth>,
    pub candidates: &'a [u64],
    pub leader_last_log_index: Option<u64>,
    pub replication: &'a BTreeMap<u64, Option<u64>>,
    pub change_in_flight: bool,
}
```

That `<'a>` is a *lifetime parameter* on a struct. You met lifetimes briefly with serde's `'de` in chapter 1; this is the first struct we've defined that borrows its fields. The annotation tells the compiler: every reference inside a `CouncilObservation` is valid for at least the region `'a`, so the struct itself must not outlive the collections it points at. In C you'd hold these pointers and hope; in Go the garbage collector would keep the maps alive for you. Rust makes the dependency explicit and checks it at compile time. The pay-off is that building an observation allocates nothing: the reconciler owns the collections, the planner just looks at them.

### Add before remove

When a voter is confirmed dead and a spare exists, the planner walks a fixed sequence, one tick at a time:

1. **`AddLearner(spare)`**: the spare starts receiving log replication but has no vote. Quorum arithmetic is untouched.
2. **Wait for catch-up.** Promotion is gated on the learner's replicated log index being within `max_promotion_lag` entries (64 by default) of the leader's last index, read from openraft's replication metrics. A learner that can't catch up simply never gets a vote.
3. **`Replace { promote: spare, remove: dead }`**, one joint-consensus `change_membership`. Take the three-voter case with one seat dead: the old config is `{a, b, dead}` and the new one `{a, b, spare}`. The change must commit in *both* configs: a majority of the old three (two votes, `a` and `b`: fine) and of the new three (two of `a`, `b` and the caught-up spare: also fine). At no point does anything wait on the dead node. The change uses openraft's non-retaining mode, so the evicted node is dropped from the membership entirely rather than lingering as a learner the leader keeps trying to replicate to.

The first version took two steps here: promote the spare (four voters), then evict the dead seat (back to three). That worked, but it parked the council on an even number of voters between the two, and the next subsection is about why we no longer do that. Joint consensus doesn't care how many nodes join or leave in one change, so doing both in one costs nothing.

Could we remove first and add later? Removing a single dead voter from three would leave two, an even council that needs both survivors for every write. So the planner only ever evicts dead voters alone in pairs (five down to three, never below `min_council_size`) when nothing is left to replace them. Add-before-remove is the order that never gambles on the dead node's vote coming back.

Two guards apply to every plan. Live voters must form a majority of both the current and the proposed config, otherwise the change couldn't commit and proposing it would just wedge a timeout loop (if quorum is already lost, membership surgery can't fix it; that's disaster recovery's job, a later theme). And the planner never, under any input, proposes removing the leader. Gossip claiming the leader is dead gets ignored: the planner runs *on* the leader, and a node that's executing code is not dead, whatever the rumour mill says. When the leader itself must one day step aside (disk pressure, planned drain), that path needs a leadership transfer first, and openraft 0.9 has no graceful transfer, as we discovered the hard way in the self-upgrade work of chapter 14. The seam is documented and deliberately left empty rather than stubbed with something that can't work.

### Odd numbers only

What's the right number of voters for a two-node cluster? We used to say two, because the reconciler promoted every eligible node up to `max_council_size`. Count the votes again. Two voters need two votes for a majority, so losing *either* node stops the control plane. One voter needs one vote, so losing the other node costs nothing, and losing the voter costs exactly what it did before. The second voter bought no fault tolerance at all, and it doubled the failures that hurt. The whitepaper claimed a 2-node survivor "continues operating in single-leader mode", which was true of nothing we'd shipped.

The same arithmetic holds at every size. Four voters need three votes and survive one failure, same as three. Six need four and survive two, same as five. An even council never tolerates more failures than the odd one below it, and every write waits for one more acknowledgement. So the planner now aims at an odd target (D12):

```rust
pub fn largest_odd_at_most(n: usize) -> usize {
    match n {
        0 | 1 => 1,
        n if n % 2 == 1 => n,
        n => n - 1,
    }
}

let target = largest_odd_at_most(pool.len().min(config.max_council_size));
```

`pool` is every live node the council could seat: live voters, live learners and live spare candidates. Two nodes give a target of one, four give three, and seven or more give seven.

The awkward part is getting from one odd number to the next without stopping on an even one. Growing from one voter to three by single promotions would pass through two. So growth waits until two learners have caught up and promotes both in one change, `PromotePair`. Replacing a dead voter is the `Replace` swap above. And when the council is even on arrival, left over from an older release or a `relish decommission-node`, the planner returns it to odd: up by one with `Promote` if a caught-up learner and the live nodes allow it, otherwise down by one with `RemoveVoter`, a dead voter first.

"A dead voter first" had a gap ([#2374](https://github.com/reliaburger/reliaburger/issues/2374)). A voter only counts as dead once it's been down for `dead_window`, 30 seconds, so a voter that died ten seconds ago, or one SWIM only suspects, wasn't on the list, and the fallback picked the highest-numbered voter that isn't the leader, alive or not. On a four-node cluster with voter 2 freshly dead, the planner removed voter 4, which was fine, and kept voter 2. The council was three voters with one down: one more failure from losing quorum, for no reason. Now a shrinking even council looks for a voter that's down in any way before it touches a live one. That bends the hysteresis rule (eviction normally waits out the window), but the council loses a seat either way, and a node that comes back rejoins as a learner and gets promoted the usual way. `an_even_council_sheds_a_voter_that_is_down_before_a_live_one` checks it for a voter dead inside the window, a suspect one and one gossip hasn't seen.

The planner's guards look a little different with pairs about. The old code had one shrink rule; now there are three ways to change the voter count, and each has to be committable. Rather than repeat the majority arithmetic in each branch, every candidate action is turned into the voter set it would produce, and one closure checks it:

```rust
let committable = |next: &BTreeSet<u64>| {
    next.iter().filter(|id| alive(**id)).count() >= majority(next.len())
};
```

Picking a pair out of a ranked list uses a bit of syntax we haven't needed yet:

```rust
if voters.len() + 2 <= target
    && let [first, second, ..] = ready.as_slice()
{
    return CouncilAction::PromotePair(*first, *second);
}
```

`[first, second, ..]` is a *slice pattern*. It matches any slice with at least two elements, binds the first two, and `..` ignores the rest. A slice with fewer than two doesn't match, so the condition is false and we fall through. In C you'd check the length and then index; in Python you'd unpack and catch the error. Rust folds the length check and the binding into one pattern, and there's no index to get wrong. The `&& let` part is a let chain (stable since Rust 1.88): every condition in the `if` must hold, and the bindings from the pattern are in scope inside the block.

A two-node cluster ends up with one voter and one learner, and the gated `two_node_cluster_survives_losing_the_non_voter` test checks the half Raft can promise: kill the learner and the voter keeps committing alone.

For a while it ended up with one voter and one plain worker, and that broke something a long way from the planner (#1477). When we made the council odd, the learner step brought in only enough learners to reach the odd target, which for two nodes is the voter it already had. So the second node never joined Raft at all. On an mTLS cluster, a joining node keeps its API closed until the cluster's API tokens arrive in its replicated state, so it can't be opened wide to the network before it knows who may call it. A node outside Raft never gets that state. Its bun waited 30 seconds, gave up, was restarted by systemd and waited again, forever. The same went for the fourth node of four and the sixth of six. None of the cluster tests caught it, because the process-level harness runs without mTLS and the mTLS tests drive the cluster runtime without bun's start-up. The appliance's two-VM boot test did. Now spares join as learners up to the cap, and the voter count stays odd because only promotion decides it. The upgrade planner's refusal of a two-voter council (chapter 14) stays, as a guard for councils an older release left behind.

### Hysteresis, or why flapping must not churn

SWIM tells us a node's state; it doesn't tell us whether to trust it yet. A node that dies for four seconds and comes back (a GC pause, a switch reconvergence, an overloaded probe) must not trigger membership surgery. So both directions carry a waiting period: a voter must be continuously dead (or missing from gossip) for `dead_window` (30 seconds) before it's evictable, and a candidate must be continuously alive for `candidate_alive_window` (5 seconds) before it can be added or promoted.

The word *continuously* is doing the work, and gossip snapshots can't provide it: they only say what a node's state is now. A small `HealthTracker` folds one snapshot per tick and remembers when each node entered its current state. Any observed transition resets the clock, so a flapper keeps restarting its own countdown and never accumulates enough continuous death to be evicted, or enough continuous life to be trusted. There's one wrinkle: a member that was already alive before the tracker started (say, the reconciler just failed over to a new leader) seeds its alive-clock from gossip's `first_seen` instead of from zero, so a warm, stable cluster doesn't sit through the window again after every election.

While a voter is inside the dead window, its seat still counts as occupied. That detail matters: it means a brief flap doesn't even trigger the *add* half of a replacement, so the membership genuinely doesn't move at all.

### Testing it

The planner being pure pays for itself here. Unit tests feed it hand-built observations (dead voter with a spare, learner sixty entries behind, quorum already lost, leader reported dead by gossip) and assert the exact action. No cluster, no sleeps, no flakes.

On top of that sits a proptest. It generates arbitrary voter sets, learner sets, health maps and replication states, and asserts the invariants hold for all of them: the leader is never removed, evictions only target nodes dead past the window (or resigning under disk pressure), no plan drops live voters below a committable majority, every change to the voter count lands on an odd number, and the planner is deterministic. A second property starts from odd councils only and checks that no action ever leaves an even one. Writing the properties down turned out to be the best design review the planner got: two of the guards above exist because early property runs found inputs that violated them.

The full loop runs in three gated acceptance tests (`RELIABURGER_CLUSTER_TESTS=1`): kill a voter and watch a spare walk in while a writer hammers the council and asserts every write lands; kill a learner mid-catch-up (faked by partitioning it at the Raft layer while gossip still likes it) and confirm the voter set refuses to move until a healthy learner catches up; and flap a voter inside the window and confirm nothing changes at all. They use real `CouncilNode`s over the in-memory router with gossip supplied through a watch channel, so the tests control exactly who looks alive and when, the same trick the SWIM tests used, one layer up.

Those tests taught us one more thing, about the tests themselves. A few of them wait for "three voters" by reading the leader's Raft metrics, then kill the leader. That looks sound, and it failed now and then in CI with no successor ever elected. openraft reports a membership in the metrics as soon as the entry is *appended*, not when it commits. Mid-change, the configuration is joint, and `voter_ids()` returns the union of the old and new sets. So the leader could report `{a, b, c}` while it was still half-way from `{a, b}`. In one traced run the leader had appended the final configuration but not yet committed it, and the other old voter was still on the joint one. Kill the leader then, and the survivor sits on a configuration whose old half needs the dead node's vote. Nobody can win an election. That's Raft working exactly as designed; the test was asking the wrong node. The harness now waits until every surviving member reports the same uniform configuration (one config, not a joint pair) and has *applied* it, which means it committed. Only then does it pull the plug. We checked the product for the same shortcut. Decommissioning returns after its own Raft entry commits, and the reconciler's `change_membership` only returns once the final configuration has committed, so nothing in Reliaburger treats an appended membership as a done deal.

That last sentence hid a stall, and it took a slow disk to find it. openraft changes voters in two steps: it commits a joint configuration, and then proposes the uniform one. The second proposal doesn't come from inside Raft, though. It comes from the `change_membership` future itself, after the joint step returns. The reconciler wraps every operation in a five-second `tokio::time::timeout`, and in Rust a timeout cancels a future by *dropping* it: the future simply never gets polled again, so nothing after its current `.await` ever runs. On a qualification run with slow test storage, one promotion took longer than five seconds to commit its joint step. The timeout dropped the future. The joint step committed anyway, a moment later, and nobody was left to propose the uniform step. The council sat in `{[a], [a, b]}` for good, and every later tick saw a change "in flight" and planned nothing, so the third node never got a seat (#673).

openraft says as much in its docs: a caller that goes away between the steps leaves the cluster in the joint config. So the reconciler now finishes it. Before planning, the leader asks `unfinished_membership_change()`, which returns the target voter set when the membership is joint *and* that entry has been applied (so it committed). If there is one, the leader proposes that target as the next change. openraft turns a request for the joint config's own second half into the uniform config, so this is exactly the step the abandoned caller would have taken. It covers a leader that failed over between the two steps too, which no amount of patience in the caller could. The regression test makes the stall deterministic with the in-memory router. It partitions the learner so the joint step can't commit inside a 500 ms bound, heals the partition, waits for the joint step to commit, and then runs one reconciler tick, which must land the council on `{a, b}`.

The same slow disk raised a second question: what else was inside that five-second bound? We measured each phase against a test log store that takes 20 ms per entry. Every operation starts with a guard no-op (46 ms), the barrier that makes an earlier node-fault grant visible before membership moves. Then come one membership entry for adding a learner (90 ms in all) or two for a promotion (147 ms). Those costs are fixed: a handful of commits, whatever the size of the log. The one cost that wasn't fixed was hiding in `add_learner`. We called openraft's `add_learner(id, node, true)`, and that `true` means "block until the learner is up to speed", where up to speed is openraft's `replication_lag_threshold`, 5,000 entries. A learner joining a busy council with a long log, or one that needs a snapshot first, could spend the whole bound there, and the operation timed out (#779).

The wait was redundant anyway. The planner already refuses to promote a learner until it's within `max_promotion_lag` (64) entries of the leader. So `add_learner` now passes `false` and returns once the membership entry commits. The catch-up runs between ticks, where it can take as long as the log gap needs without holding anything up, and the next ticks plan nothing until the learner is ready. The bound stays at five seconds: it now covers a known number of commits, with plenty of room for a leader whose apply queue is busy. The regression test gives two learners a log store that takes half a millisecond per entry and an 8,000-entry gap. Its first version set the bound to one second and asserted that no reconciler tick reached it while the council grew to three voters. That was a test of the host as much as of the code: on a laptop's efficiency cores, with other builds running, the leader's own commits sometimes took longer than a second, and the test failed about four runs in ten with nothing wrong (#2801). So it now checks the order of events instead of a duration. The bound is only a 50-second hang guard. After each tick, the first time a learner shows up in the membership, the test reads how far the leader's replication metrics say that learner's log matches, and asserts it is still more than `replication_lag_threshold` entries behind. A blocking `add_learner` can't return before the learner is within that threshold, so if someone passes `true` again, the test fails on every host, fast or slow.

The test needed a slow store, and `MemLogStore` already had one test hook, `fail_appends`, for the full-disk case. We added a second beside it, `slow_entry_writes`, which sleeps in `append` for each entry it writes. Both hooks are fields marked `#[cfg(test)]`, so they exist only when the crate is compiled for its own unit tests. A production build has neither the fields nor the code that reads them, unlike Go, where a test hook usually stays in the binary behind a flag. The delay is per entry rather than per call because catch-up time has to grow with the log gap, which is the thing we were testing.

### What a tick costs

The reconciler runs on every node, every two seconds, so a follower's hysteresis clocks are warm if it's elected. A tick copied the whole gossip membership, filtered it, built a directory of every member's Raft address, and ranked every member with `select_council_candidates`, which sorts them. That's O(N log N) a tick, on every node, to produce a list of at most seven names that only changes when the membership does. In a thousand-node hollow fleet it was the third-largest cost after gossip publishing and the membership filter (#1413).

Two observations cut it down. Only a voter can lead, be deposed or campaign to depose, so a node outside the voter set now returns from the tick straight after reading its Raft metrics. It drops its `HealthTracker` while it does, so if it's promoted later it starts its clocks afresh instead of trusting readings from before. And on a voter, the ranking is cached. `CandidateCache` keeps the last answer with the inputs it came from: a `generation` the reconciler bumps when the membership watch, the retired names or the pressured set change, the current council, the target size and the config. The one input that moves with the clock alone is a member growing old enough for `min_node_age`, so the cache also notes the earliest moment that happens, and ranks again then. The reconciler learns whether the membership changed from the watch itself:

```rust
let members = {
    let latest = membership_rx.borrow_and_update();
    (latest.has_changed() || filter_changed || self.generation == 0)
        .then(|| latest.clone())
};
```

`borrow_and_update` marks the value seen, and the `Ref` it returns still knows whether it was new before that (`has_changed`). Taking both from one borrow matters: checking `rx.has_changed()` first and borrowing second would let a value that arrives in between be copied without bumping the generation, and the cache would keep an answer for the old membership. `bool::then` turns the condition into an `Option`, running the clone only when it's `true`, and the block ends the borrow before anything else touches a channel (the rule from #1273). `cache_answers_as_a_fresh_selection_does` drives one long-lived cache through random histories (joins, state changes, reaps, council and target changes, and waits that cross members' eligibility age with nothing else changing) and compares every answer with a fresh `select_council_candidates`. `council_candidates_per_tick` measures a tick in which nothing changed: ranking afresh costs 3.2 µs at 100 members, 30 µs at 1,000 and 359 µs at 10,000; from the cache, 110 ns at all three.

### Five voters, not seven

For a long time the cap was a constant: `max_council_size`, seven. Then the appliance lab arrived, ten Dell Wyse thin clients with 2 GB of RAM each, and seven voters on ten small machines looked like the wrong trade. Every voter keeps the whole council log on disk and has to acknowledge writes for a majority to form. Five voters ride out two failures at once; seven ride out three. On a ten-node lab that third failure isn't worth two more machines doing council work. So a cluster can now choose its size.

The first question was where the setting lives. The obvious place is each node's `node.toml`, next to the ports. But the reconciler only runs on the leader, and leadership moves. If node 1 said five and node 4 said seven, the council would grow or shrink depending on who won the last election. A setting every leader must agree on is cluster state, so it goes where cluster state goes: into the Raft log. A new request, `RaftRequest::CouncilSize`, sets `DesiredState::council_size`, and each reconciler tick reads it before it plans:

```rust
let selection = config.selection.sized(council.council_size().await);
```

`sized` returns a copy of the selection config with `max_council_size` capped at the cluster's size, and `min_council_size` lowered to match when the size is smaller than three, so a one-voter council isn't held to a floor it can never reach. Everything else, the planner and its invariants and the proptest that guards them, is unchanged: the planner already stops adding learners when the open seats run out, it just runs out sooner. `council_size()` reads the field through the state machine's lock without cloning the whole desired state, because the reconciler asks every two seconds.

Getting the size into the log uses the path the security state already took. `relish cluster create --bare-metal` writes it into node 1's seed, the seed becomes `[cluster] council_size = 5` in node 1's `node.toml`, and when node 1 bootstraps a fresh council it commits the security state and then the size. Joining nodes never read it; they get it from the log like everything else. `RaftRequest` is encoded with bincode, which writes a variant's position rather than its name, so the new variant goes at the end of the enum, and the change bumps both the protocol and the state generation in `src/compatibility.rs`.

The size itself is a newtype that refuses to exist with a bad value:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct CouncilSize(u8);

impl CouncilSize {
    pub fn new(voters: u8) -> Result<Self, CouncilSizeError> {
        match voters {
            0 => Err(CouncilSizeError::Zero),
            v if v > Self::MAX => Err(CouncilSizeError::TooLarge(v)),
            v if v % 2 == 0 => Err(CouncilSizeError::Even(v)),
            v => Ok(Self(v)),
        }
    }
}
```

The field is private (no `pub` inside the parentheses), so code outside the module can't write `CouncilSize(4)`; it has to go through `new`. The serde attribute closes the other door. `try_from = "u8"` tells serde to decode a plain number and then call `TryFrom<u8>`, which calls `new`, so an even size can't arrive through TOML, JSON or a Raft entry either. `into = "u8"` writes it back out as a plain number. `v if v > Self::MAX` is a *match guard*: the arm matches any value, binds it to `v`, and only fires when the condition holds. Arms are tried in order, so by the time the even check runs, zero and anything over seven are already gone. In Go you'd validate in a constructor and hope nobody builds the struct literal; in Python you'd validate in `__init__` and hope nobody unpickles one. Here the type can only hold 1, 3, 5 or 7.

Why refuse even sizes rather than quietly round them? A council of four needs three votes, so it survives one failure, the same as a council of three, while making every commit wait for one more machine. An operator who types `--council-size 4` almost certainly expects it to survive two, and a clear refusal teaches that better than a silent rounding would. The message says so: `a council of 4 voters survives no more failures than one of 3; pick an odd size from 1 to 7`.

The tests come at it from three sides. Unit tests check the type (1, 3, 5 and 7 accepted; 0, even numbers and anything over seven refused, also when decoding) and the planner (five healthy voters and five spares: `Nothing`; four voters: add the fifth). An in-memory council of five nodes, with the size committed at three, ticks the real reconciler until it has three voters and then keeps ticking, asserting that no fourth node ever joins, even as a learner. And the claimed-pair appliance test in CI checks the size end to end: `relish machines claim --create` records five in `fleet.json`, and `relish council --output json` reports five from council state once node 1 has bootstrapped.

## When the whole council dies

Self-healing has a floor. It keeps the council alive while a majority survives, because every membership change it proposes has to commit through Raft, and Raft needs a quorum to commit anything. Kill two of three voters and the planner does exactly nothing: there's no majority left to vote a replacement in. Kill all three and the cluster is, on paper, dead. Workers keep running whatever they were running, but nothing can elect a leader, schedule a new app, or answer a query about cluster state. There's no quorum to heal from.

That's the scenario the whitepaper's promise of "reconstructable state" has to survive. And it's the one finding D21 flagged: we had self-healing, but no story at all for total council loss. Let's fix that.

The shape of the fix is three pieces: back the state up somewhere the dying nodes don't control, let an operator restore it onto a survivor, and make sure the restored cluster can't be confused with the dead one.

### Backing up: seal it, then ship it

The council's whole job is to hold the desired state: app specs, scheduling decisions, CA material, tokens. That state already gets snapshotted to disk in a versioned, checksummed envelope (Chapter 5 covers the format). A backup is just that same envelope, encrypted and pushed off-box.

Encrypted how? Every node already holds the cluster master key under `/etc/reliaburger`, and we already derive purpose-specific keys from it with HKDF. We derive one more:

```rust
const BACKUP_SEAL_INFO: &str = "reliaburger-council-backup-seal-v1";

pub fn seal_snapshot(
    master_key: &[u8; 32],
    payload: &[u8],
    _config: &BackupConfig,
) -> Result<SealedBackup, BackupError> {
    let salt = crypto::random_bytes::<32>()?;
    let wrapping_key = crypto::hkdf_derive_key(master_key, &salt, BACKUP_SEAL_INFO)?;
    let (ciphertext, nonce) = crypto::aes_256_gcm_encrypt(&wrapping_key, payload)?;
    // ...pack salt, nonce, ciphertext into a self-describing envelope
}
```

The `info` string is the important bit. HKDF binds the derived key to that exact string, so a key derived for backups can't decrypt anything else, and nothing else can decrypt a backup. The salt is random per backup and travels in the (public) envelope; the master key never does. Tamper with a single byte of the ciphertext and AES-GCM's authentication tag refuses to open it: that's not a nice-to-have, it's the difference between restoring your cluster and restoring an attacker's.

Why derive from the master key rather than, say, generate a fresh backup key and store it somewhere? Because *any* surviving node must be able to restore, and every node already has the master key. There's no new secret to distribute, lose, or leak.

"Self-describing envelope" hid a size problem for a while ([#2452](https://github.com/reliaburger/reliaburger/issues/2452)). The envelope is JSON, and serde writes a `Vec<u8>` as a JSON array of numbers: `[201,17,88,...]`. Ciphertext bytes are uniformly random, so each costs 3.57 characters on average, digits plus a comma. A 40 MB state became a 143 MB backup, built in memory every five minutes and uploaded at that size. The field now goes through a small `#[serde(with = "base64_bytes")]` module, a pair of `serialize` and `deserialize` functions serde calls for that one field instead of its default, which writes one base64 string at 4 characters per 3 bytes. `an_encoded_backup_is_not_much_larger_than_its_payload` seals 64 KiB and checks the encoded backup is under 1.5 times that; it was 3.6 times. The envelope version follows the cluster's `state` compatibility number, so a backup written before the change is refused by name rather than mis-parsed.

Uploading rides `object_store`, the same crate the volume-snapshot worker uses, so `file://`, `s3://` and `gs://` all work with one code path and each backend's standard credentials. The loop runs only on the leader, only when you've set a destination, and prunes old backups past a retention count:

```toml
[cluster.backup]
url = "s3://my-bucket/council"
interval_secs = 300
retain = 24
```

Off by default. If you don't set `url`, the loop never starts and you pay nothing.

Here's a trap we built for ourselves, though. "The loop never starts" also happened when you *did* set `url`: with no master key on the node, or a URL the object store couldn't open, Bun printed one line to stderr and carried on. Nothing else noticed. You'd find out on the day you needed a restore and the bucket was empty (#2016). A backup you can't see is a backup you don't have, so each node now keeps its loop's state in a `tokio::sync::watch` channel and serves it from `GET /v1/diagnostics`:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BackupStatus {
    NotConfigured,
    Disabled { reason: String },
    Running(BackupProgress),
}
```

`#[serde(tag = "state")]` makes the JSON an object with a `"state"` field naming the variant, `{"state": "disabled", "reason": "..."}`, rather than serde's default of wrapping it in an object keyed by the variant name. `BackupProgress` holds the interval, when the loop started, the last successful export and the last failure. `prepare_backup` decides the starting state (and opens the store, so a bad URL is caught before the loop exists), and the loop calls `record_export` after each attempt. Both are plain functions, so the tests feed them a missing key, a bad URL and a failing store without a council in sight.

`relish wtf` reads every node's status. Configured but disabled is critical, since there'll be nothing to restore from. The leader's last export failing, or no export by *any* node for three intervals, is a warning; counting any node means a fresh leader that hasn't ticked yet isn't flagged while its predecessor's backup is still recent. One voter without `[cluster.backup]` while the others have it is a warning too, because whichever voter leads is the one that exports, and `[cluster.backup]` is per-node config. No voter configured at all is *not* a warning, though. Every fresh cluster starts that way, the bare-metal appliance included, and a status row that turns yellow on day one teaches people to ignore yellow. So that case is an OK row that says backups aren't configured and points at the manual. And when wtf can't see a leader, it says nothing about backups rather than claim the leader is exporting them.

"Each backend's standard credentials" was, for a while, a promise the code didn't keep. `object_store::parse_url` builds an S3 store with `AmazonS3Builder::new()`, which reads no environment at all, so `AWS_REGION` and friends were ignored and S3 quietly fell back to the instance's metadata credentials in `us-east-1` (#695). Chapter 15 has the fix in `object_storage::open`; the short version is that we now hand each builder its own `AWS_*` or `GOOGLE_*` variables.

The other problem was the name. The first version called each object `council-{millis}.backup`, from the leader's `SystemTime::now()`, and both "restore the newest" and "keep the newest 24" sorted by it. Picture a former leader whose clock ran a day fast. Its backups are the "newest" for a day. Once it has written 24 of them, every correct backup the new leader uploads sorts older and is pruned straight after upload, and a restore picks the stale state. The wall clock is the one thing in a cluster nobody agrees on.

Raft already gives us an order everybody agrees on: the log position. So a backup's key is the position of the state inside it.

```rust
pub struct BackupKey {
    pub recovery_epoch: u64,
    pub term: u64,
    pub index: u64,
    pub millis: u64,
    pub recovery_id: Option<RecoveryId>,
}

impl Ord for BackupKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.order().cmp(&other.order())
    }
}
```

Recovery epoch first, because a recovered council's state supersedes the dead one's whatever their terms. Then term, then the last applied index, and only then the clock, as a tie-break. `Ord` is the trait behind `sort()` and `<`, a bit like implementing `Less` for Go's `sort.Interface`, except the compiler insists the ordering is total. We write it by hand rather than `#[derive(Ord)]` because a derived one would compare `Option<RecoveryId>`, and `RecoveryId` has no business being ordered. `order()` returns a tuple, and tuples compare field by field, left to right, which is exactly the rule we want. The object name zero-pads every field (`council-e00000000000000000001-t…-i…-m…-r….backup`), so a plain lexicographic listing agrees with `Ord`, and the key's term and index come from the same linearizable read that produced the state, so they can't drift from the bytes.

Why is the recovery id in the name at all, when it doesn't order anything? Two survivors recovered independently from one backup land on the same epoch with fresh logs, so their first backups can agree on epoch, term, index and even the millisecond. Without the id, both councils would write the same object name, and the second upload would silently replace the first. With it, both survive, and `relish council backups` shows which council wrote which. The test `two_recoveries_on_one_epoch_never_share_a_backup_object` builds exactly that pair and checks both payloads come back.

Parsing the name uses a slice pattern:

```rust
let fields: Vec<&str> = body.split('-').collect();
let [epoch, term, index, millis, id] = fields.as_slice() else {
    return None;
};
```

`let ... else` binds the five fields if the slice has exactly five elements, and runs the `else` block (which must leave the function) otherwise. An old `council-{millis}.backup` name doesn't parse, so the listing logs it and leaves it alone: no compatibility before 1.0, but no silent deletes either.

A word on `_config`: see the leading underscore? In Rust, an unused function parameter is a warning, and warnings are errors in our CI. The underscore tells the compiler "I know, I'm not using it yet." We keep the parameter because sealing may grow config-driven options later, and changing the signature then would ripple through every caller. It's a small hedge, marked honestly.

### The honest cost

Here's the thing nobody likes to say out loud: a backup is a point in time, and you lose everything after it. Set `interval_secs = 300` and a total loss can cost you up to five minutes of committed writes. That's not a bug to be fixed, it's physics. The alternative (synchronously replicating every write off-cluster before acknowledging it) would make every write as slow as your object store, which is a cure worse than the disease. So we make the freshness a knob, document the cost, and let you choose. Shorter interval, less data at risk, more uploads. Your call.

### Restoring: re-bootstrap, don't resurrect

Recovery is deliberately manual. You run `relish council recover` against a *stopped* survivor:

```
relish council recover --data-dir /var/lib/reliaburger/data \
    --from s3://my-bucket/council
```

It tries the newest backup first. One that won't download, decode, unseal or parse, or whose state isn't at the position its name claims, gets a log line saying why, and recovery moves on to the next older one. It fails only when every backup fails, and then the error lists each one with its reason. The first version took `latest()` and gave up on the first bad blob, which is exactly the wrong moment to be fussy: when you're restoring a dead cluster, one torn upload shouldn't cost you the 23 good backups behind it. `relish council backups --from <url>` lists them newest first, and `--backup <name>` restores one by name and never falls back, because an operator who names a backup means that one.

It refuses if a council voter still answers, unless you pass `--force` with a loud warning: recovering a cluster that still has a quorum would give you two clusters that both think they're in charge, which is the split-brain we spend the whole chapter avoiding. In a genuine total loss the check simply passes, because there's nothing left to answer.

Then it restores the desired state and, crucially, *retires the dead cluster's Raft log*. Retiring isn't deleting. The first version did delete: it removed `log.redb` and `snapshot.redb` and then wrote the new snapshot. A crash between those steps, or a write that failed, left the node with neither the old state nor the new one. Worse, `remove_file` on Unix happily unlinks a file another process has open, so recovering a node that was still running quietly swapped the state out from under it.

So `recover_data_dir` now runs a small transaction (`src/council/recovery_storage.rs`):

```rust
pub(crate) fn replace(raft: &Path, state: DesiredState) -> io::Result<()> {
    let _guard = lock(raft)?;            // one recovery or startup at a time
    finish_pending(raft)?;               // complete any interrupted earlier run
    let stores = lock_existing(raft)?;   // refuse a store a live node holds
    // Build and validate the replacement in a staging directory...
    let transaction = stage.keep();
    // ...write a durable intent naming it, then rename raft/ aside and the
    // replacement into place.
    atomic_write(&raft.with_extension("recovery"), name.as_bytes())?;
    drop(stores);
    finish_pending(raft)
}
```

Every step before the intent file touches only the staging directory, so a failure there changes nothing. After it, the two renames are idempotent, and node startup calls `finish_pending` before it opens a store, so a crash between them is finished the next time anything looks at the directory. The old `raft/` directory ends up at `.raft-recovery-*/previous`, kept for inspection rather than deleted. `lock_existing` opens each old store with redb, which takes an exclusive file lock: a running node already holds it, so recovery refuses. A store redb can't open for any other reason doesn't block anything. A damaged store is exactly what recovery is for, and it's retained either way.

`File::try_lock` is the standard library's advisory file lock (stable since Rust 1.89). On Unix it's an `flock`, and the guard `lock` returns is the lock: when `_guard` goes out of scope at the end of the function, Rust drops it and the lock is released. There's no `unlock` for a caller to forget, which is the same ownership trick you'll see throughout the book.

The first version of that guard was the plain `File`, and "the file closes and the lock goes with it" turned out to be only mostly true. An `flock` belongs to the open file description, not to our descriptor, and a child process that another thread is halfway through spawning holds a copy of every descriptor until its `exec`. Close ours at that moment and the child keeps the lock until it gets round to `exec`, which under load can be milliseconds. The test that recovers a young voter from its committed log takes that lock four times in a row (run the voter, read its log, replace the directory, open the result), and in a full `cargo test --test suite` run, with dozens of other tests spawning processes, the last opening was refused with "lock acquisition failed because the operation would block" in three runs out of seven (#606). It's the bug Chapter 9 tells you to grep for, and we missed this one. The guard became a `RecoveryLock` whose `Drop` calls `unlock()` first, which frees the lock for every copy at once, and is now the shared `file_lock::FileLock` that every file lock in `src/` goes through (#613, in Chapter 9), with a test and a Clippy rule that refuse a lock taken any other way. In production the window was harmless: the only process that reopens the stores straight away is `relish council recover`, and it spawns nothing while it does. The new unit test takes and drops the guard a thousand times beside two threads spawning `true`. Without the `unlock` it was refused 5 to 12 times a run.

Why retire the log at all? A Raft node's log carries its term and its idea of who the voters are. If we kept it, the restored node would try to resume the dead cluster's history: voting for peers that no longer exist, at a term line nobody else shares. Instead the restored node starts from an empty log, re-bootstraps a fresh single-voter council (quorum of one: itself), and the self-healing reconciler grows it back from the surviving workers exactly as if it were a brand-new cluster. The restored desired state comes along for the ride, so the apps are all still there.

There's a catch in "when the node starts". A node bootstraps a council only when its store is fresh *and* it has no join seeds; a node with seeds waits to be invited. Most survivors' configs still list `cluster.join` seeds, so the first version of recovery produced a node that sat waiting for an invitation from a council that no longer existed. The runtime now also bootstraps when the state machine holds an offline recovery snapshot: one with a recovery epoch, no log position and no membership (`recovered_bootstrap_pending`). That last part matters. A node that joined the recovered council later holds the same epoch, but its snapshot came from Raft and carries a log position, so it can never mistake itself for a survivor and start a council of its own.

### The epoch marker

One subtlety. After recovery, the cluster looks brand new to Raft, but the world outside it doesn't know that. A worker might still hold a token issued by the dead cluster; a stale report might be in flight. How do we tell "before the loss" from "after"?

A monotonic counter, stamped into the restored state:

```rust
impl DesiredState {
    pub fn enter_recovery_epoch(&mut self, floor: u64) {
        self.recovery_epoch = self.recovery_epoch.max(floor).saturating_add(1);
        self.recovery_id = Some(RecoveryId::random());
        self.last_applied_log = None;
        self.last_membership = StoredMembership::default();
        self.endpoint_withdrawals
            .enter_recovery_epoch(self.recovery_epoch);
    }
}
```

Both recovery paths call it: the offline one that writes the snapshot `relish council recover` leaves behind, and the in-process one the tests use. The `floor` and the `recovery_id` arrived later, in "Two recoveries, one epoch" below, and the last line in "Three more from the field".

`saturating_add` is Rust's "add, but clamp at the maximum instead of overflowing." A plain `+` on an integer that's already at `u64::MAX` would panic in a debug build and wrap around in a release build: both wrong. Saturating arithmetic is the boring-correct choice for a counter that only ever goes up. Recover a cluster twice and the epoch reads 2; anything tagged with epoch 0 or 1 is demonstrably pre-recovery. It's cheap, it's monotonic, and it never lies.

### When the epoch wasn't enough

The epoch marker shipped with a fence attached. Every Raft RPC carried the sender's epoch, and the receiving side dropped anything that didn't match its own. A recovered survivor at epoch 1 would never talk to a dead-cluster peer at epoch 0. Job done, we thought.

Then a tester ran three-node clusters on EC2 with real fault injection. Stop two voters, recover the third with `--force`, write something, bring the two back. Their report was one line: two councils, both accepting writes, both reporting healthy.

Can you see the hole? The fence was a filter between *pairs* of nodes. It kept epoch 1 away from epoch 0. It did nothing to stop epoch 0 talking to epoch 0. The two returning voters still held the old three-voter membership in their data directories, and two out of three is a majority. They elected a leader between themselves, committed writes, and never once needed the recovered node. Worse, they didn't even know they'd been replaced: recovery runs offline on the survivor, so nothing ever told them. When they tried the recovered node, it simply closed the connection, which to Raft looks exactly like a dead peer.

So the fence moved from the wire into the node. It's now a small state machine in `src/council/fence.rs`:

```rust
pub enum FenceState {
    Unclaimed,
    Probing,
    Serving,
    Fenced { newer_epoch: u64 },
}
```

A node holding epoch 0 that hears about epoch 1 *from anywhere* fences itself, for good. It stops sending Raft RPCs, refuses every one it receives, rejects writes with a `CouncilError::Fenced`, stops naming any leader, and writes the fence to disk so a restart doesn't forget it. It hears about newer epochs in two ways. A refusal is no longer a silent hang-up: the refusing node replies `Fenced { recovery_epoch }`, naming the newest epoch it knows, so one fenced node passes the news to the next old voter that tries it. And gossip now advertises every node's epoch, so a restarted voter spends a few seconds in `Probing`, listening for its peers, before it serves Raft at all.

The state lives in a `tokio::sync::watch` channel shared by the transport, the council node and the runtime. Moving between states goes through `send_if_modified`, which hands you a mutable reference to the current value inside a closure and only wakes the subscribers if the closure returns `true`:

```rust
pub fn observe_peer(&self, peer: RecoveryClaim) -> bool {
    let was_fenced = self.is_fenced();
    self.state.send_if_modified(|current| {
        fence_if_newer(current, peer.epoch) || split_if_conflicting(current, peer)
    });
    !was_fenced && self.is_fenced()
}
```

(This is today's version. It took an epoch alone at first; the next-but-one subsection explains the `RecoveryClaim` and the second check.)

In Go you'd reach for a mutex around a struct and a separate condition variable to tell the watchers. Here the channel is both. The closure runs while the channel's internal lock is held, so two RPC handlers learning about epoch 1 at the same moment can't interleave a half-made update, and nobody gets woken for a no-op.

`Unclaimed` came out of fixing a second bug the first one was hiding. A node with a fresh data directory had epoch 0, the recovered council had epoch 1, and the equality filter meant the fresh node dropped every RPC from the council that was trying to admit it. So the documented way back for a replaced voter, wiping it and letting it rejoin, had never worked over real TCP. A fresh node now claims no epoch at all and adopts the first council that contacts it, with one floor: if gossip has already shown it a newer epoch, it refuses an older council's RPCs (and tells the sender, which fences itself). Without that, a wiped old voter could rejoin while an unfenced old voter was still calling elections, and hand it the second vote it needed. `relish council re-enrol` does the wiping: it removes a fenced node's Raft state and nothing else, and like recovery it refuses while a running node holds the stores open.

There was a third. Recovery seeds the state machine straight from the backup, and no log entry carries that state. A new member that replicated the log from the start got everything written *after* recovery and none of the apps, CAs or tokens from before it. The recovered node now takes a snapshot and purges its log right after it bootstraps, so Raft has no choice but to send newcomers the snapshot.

And chasing that one turned up a fourth, which had nothing to do with recovery. `get_current_snapshot` returned the stored snapshot's bytes but labelled them with the *live* state's last applied log index. Apply one entry after building a snapshot and the label lies. openraft hands that stored snapshot to any member that has fallen behind the purged log, the member records the lying index, and it never receives the entries in between. Debug builds caught it, because openraft asserts on it; release builds would have diverged silently. The fix is to keep the snapshot's own log id and membership beside its bytes. The lesson is an old one: metadata has to describe the bytes it travels with, not whatever the world looks like when someone asks.

The snapshot's *name* had the same problem (#2051). It was `mem-{counter}`, and every node counts its own snapshots, so two nodes that snapshotted equally often used the same name. openraft streams a large snapshot in chunks and keeps writing into the same buffer for as long as the snapshot id doesn't change. If leadership moved in the middle of a transfer, the new leader's chunks landed on top of the old leader's bytes, and a shorter snapshot left the old tail behind. The follower's JSON decode then failed, and that storage error stops its Raft. The id is now the snapshot's last log id, a random 64-bit value and the counter, made once when the snapshot is built or installed and kept beside its bytes, so `get_current_snapshot` hands out the same name the builder did.

The last piece is seeing it. One node's council status is only that node's opinion, and a split brain looks perfectly healthy from either half. That was the "both report healthy" part of the report. So `relish council status`, the header `relish status` now prints, and `relish wtf` all ask *every* node, through the relay, and compare. Two serving epochs, two leaders or a fenced node is critical, and each finding names the nodes and the way back.

Is the fence perfect now? No, and the manual says so. An old voter only learns of the new epoch from a node that holds it. Bring two old voters back where they can see each other but not the recovered side, and they have nothing to learn from. That's why the manual's advice after `council recover` is blunt: re-enrol the old voters before you start them. If you don't, `relish wtf` will tell you, loudly.

The November 2026 audit (#2406) then found that "hears about epoch 1 *from anywhere*" was too generous. Gossip is signed with an HMAC key, but every node derives that key from the same master key, so any node can sign anything. One compromised worker could gossip "I'm at epoch 4" and every voter would fence itself, permanently and on disk, with the only way back an operator re-enrolling the lot. So a claim on gossip is now a reason to ask, never evidence. When the fence supervisor sees a claim that would move the fence (`RecoveryFence::would_move`), it asks the voters of its own council which council they serve, with the same `CouncilVoters` question the membership check uses, over node-id-bound mTLS, at most once every five seconds. A voter that has joined the recovered council refuses the question with `Fenced`, and that reply moves the fence through the same code path as any other refusal. A voter that hasn't just answers, and nothing happens. The supervisor takes the asking as a plain closure, `impl Fn()`, so the runtime's version spawns the dials and the unit tests' version pretends to be a voter on whatever epoch the test sets. The cost is a slightly wider gap: an old voter none of whose own voters has joined the recovered council now has to dial a recovered node itself before it learns. The manual's advice, re-enrol the old voters before starting them, covers that too.

The cluster suite then caught a case the unit tests didn't. A council `relish council recover` has just formed has exactly one voter, itself, so "ask your own voters" means asking nobody. Two survivors recovered independently onto the same epoch saw each other's claims on gossip and never noticed the split, which is the very thing #694's recovery id exists to catch. The fix gives a recovered node a memory. `recover_data_dir` writes the voters of the council it is replacing, with their addresses, to `previous-council.json` next to the fence record, and the fence supervisor asks them as well as the current voters. Survivor A dials survivor B, B's fence peeks at A's claim, sees the same epoch with a different recovery id, and refuses with its own claim; A's transport hands that to A's fence, which moves to `Split`. Nobody outside the old council can play that role, because A only ever dials nodes from its own records. Two smaller changes made it work: a fenced node may still ask (a split node has to learn of the recovery that resolves it), and a node that won't answer now says why with the claim its fence would give a member, not only when the asker is behind. This was the lead's call while the maintainer was away, so the design doc lists the alternatives next to it.

### Two recoveries, one epoch

The 0.2.1 audit (#694) found four more holes in that story, all in the parts we'd been proudest of.

The first was the epoch itself. A new epoch was the restored state's epoch plus one. Recover survivor R to epoch 1, and old voter A fences itself at 1. Now an operator, perhaps a different one, recovers A from its own data directory. A's stores hold the state from epoch 0, so A lands on epoch 1 as well. Two councils, one epoch, and the fence admits a peer at an equal epoch. Neither fences the other. The same happens when two survivors are recovered independently, or a stale backup is restored twice.

Two fixes, because there are two ways in. A's own fence record already knew about epoch 1, and recovery moved the record aside without reading it. So `recover_data_dir` now reads it first and passes it to `enter_recovery_epoch` as the `floor`: the new epoch is above the restored state's, the record's and the epoch that fenced it. A record that says the node was fenced is also refused outright unless you pass `--force`, because recovering a replaced council's stores starts a rival.

That covers the case where the node knew. When neither node knew (two survivors, two operators, no contact), they really do land on the same epoch, and nothing about the number can tell them apart. So every recovery also draws a random 128-bit id:

```rust
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct RecoveryId(pub u128);

impl Serialize for RecoveryId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}
```

This is the first time we've written `Serialize` by hand instead of deriving it. A derived impl would write the `u128` as a JSON number, and a 128-bit integer doesn't survive a JavaScript `JSON.parse` (it rounds to a 53-bit float), which is how the dashboard and anything else reading `relish council status --output json` would see it. So it's written as 32 hex digits, and the matching `Deserialize` impl checks the length before parsing. `Serializer` is serde's trait for an output format; our impl doesn't know or care whether that's JSON, postcard for gossip, or redb's snapshot envelope.

The id travels next to the epoch everywhere the epoch goes: in the snapshot, in the fence record, on every Raft RPC, in a `Fenced` refusal and in each node's gossip directory extension. A node that meets its own epoch with a *different* id moves to a fifth fence state, `Split { other_id }`, and tells the other side its own id so it fences too. Both halves stop. That sounds harsh, and it's meant to: neither side can know which recovery the operator meant to keep, and guessing wrong loses writes. `relish council status` shows `1 split`, `relish wtf` raises a critical finding, and the way out is the `--force` path above: recover the side you're keeping (its record says it's fenced, so it lands above the split epoch) and re-enrol the other. `RecoveryClaim::conflicts_with` treats an unknown id as no conflict, which is what keeps epoch 0 (no recovery, no id) and a node that only knows a newer epoch by number from tripping it.

The second hole was the guard on `council recover`. It asked the *local* agent whether a live voter was visible. But the node has to be stopped before recovery can run, so nothing ever answered, and the check passed every time. `live_council_voter` had been reachable only from its own tests. The manual even admitted it. Now relish reads the voter set from the recovery source (the data directory's last membership, or the backup's) and asks each voter's `/v1/health`, which says `council_voter: true` on an unfenced voter. It refuses, naming the voter, while any of them says yes. A voter that doesn't answer counts as gone; one that answers with something relish can't read refuses too, and so does a source with no voters to ask. A guard that can't tell is not a guard, so it fails closed. The probe skips certificate checks, which looks alarming until you notice the worst a spoofed answer can do is make recovery refuse.

The third was the five seconds. A restarted voter served Raft once five seconds had passed since the *process* started, whatever gossip had shown it, and gossip only comes up a few seconds into that. Old voters that could reach the recovered node but heard from it late would elect a leader at epoch 0, acknowledge writes, and then fence themselves and lose them. The window now opens when gossip has joined and completed its first push-pull table exchange (the Mustard node publishes that on a `watch` channel), stays open for two anti-entropy intervals so a peer that missed every piggybacked update still reaches us, and closes early only when every peer the node's persisted membership names has advertised a claim. `[cluster] recovery_probe_window_secs` lets an operator stretch it on a slow network.

Testing a twenty-second window in real time would make a slow test, and testing it with `tokio::spawn` and paused time is a known trap: auto-advance can skip past a spawned task's work. So the supervisor is an `async fn` the test polls itself:

```rust
let (rig, supervisor) = rig(probing_fence(None));
tokio::pin!(supervisor);
run_for(&mut supervisor, Duration::from_secs(120)).await;
assert_eq!(rig.fence.snapshot().state, FenceState::Probing);
```

`tokio::pin!` pins the future to the stack so we can poll it through `&mut` again and again, and `run_for` races it against a `sleep` in a `select!`. With `#[tokio::test(start_paused = true)]`, the runtime jumps the clock forward whenever everything is waiting, so two minutes of probing take microseconds. A future is just a value in Rust, and nothing runs it until something polls it, which is what makes this possible. In Go, a goroutine runs whether you watch it or not.

The fourth was a one-liner. The supervisor set `recorded = current` even when `persist()` failed, so after a disk-full event the fence was never retried, and the next restart brought the node back unfenced. It now updates `recorded` only after a write lands, retries every five seconds, and keeps the error where `relish council status` and `relish wtf` can show it. Writing that test turned up a sibling: the supervisor assumed the fence it started with was already on disk, but a Raft RPC can fence or adopt a node before the supervisor's task first runs. It now writes once on its first pass.

The gated tests replay the audit's scenarios on real transports and real data directories. `recovering_two_survivors_independently_fences_one` recovers two survivors of one council separately, watches them meet and both fence as a split, refuses the plain re-recovery of a fenced directory, and shows that `--force` leaves exactly one council serving. `slow_gossip_restart_never_acknowledges_on_the_old_epoch` brings two old voters back first, keeps the recovered node down for eight seconds (past the old window), and checks that neither old voter acknowledges a single write before it hears about epoch 1.

Both tests stop a council and then open its stores offline, the way `relish council recover` does. Stopping a node cancels its tasks, but a cancelled task finishes in its own time, and until the last one holding the Raft log drops it, redb refuses a second open with "Database already open". The harness used to sleep 500 ms and hope. On a quiet laptop that's plenty. On the Studio at a load average of 30, it wasn't, and the slow-gossip test failed on a store its own stopped node still held (#2312). Now `FenceNode::stop` waits for the thing it actually needs: it opens each Raft store, inside `spawn_blocking` because opening a file is blocking work, and goes round again while redb answers `DatabaseAlreadyOpen`, for up to a minute. A fixed sleep guesses how slow the host is. A wait on the condition doesn't have to.

### Three more from the field

The same tester came back with three more reports, all from following the recovery runbook to the letter. Each one is a different way of forgetting that the restored state isn't the only state in the world.

**The bootstrap file that ate the tokens (#477).** A node's config can point at a security bootstrap file: the CAs and keys `relish init` wrote, before anyone had minted an API token. A brand-new council commits it as its first entry, `SecurityStateInit`. The recovered council bootstraps too, so it committed the file on top of the restored state, and the apply arm did what it had always done: replace `security_state` wholesale. Every API token, every join token and every revoked certificate in the backup, gone. The API listener then refused to start, because an empty token store on a public address is exactly what it's meant to refuse.

The fix has two layers. The runtime doesn't seed a state machine that already holds a security state. And the state machine refuses a second `SecurityStateInit` outright:

```rust
RaftRequest::SecurityStateInit(ss) => {
    if self.state.security_state.is_initialised() {
        return Some(CouncilResponse::Refused { reason: /* ... */ });
    }
    self.state.security_state = *ss.clone();
}
```

Why both? The runtime check fixes the bug. The state machine check fixes the *class* of bug: "initialise" should mean once, and a command that silently overwrites a live security state is a loaded gun whoever pulls the trigger next.

**The generation that went backwards (#478).** Nodes only accept a service catalogue whose generation is at least the newest they've seen. That's the guard that stops a stale leader rolling their routing back, and it's persisted, so it survives a restart. Now restore a backup taken at generation 5 when the dead council had already published generation 7. Every node that saw 7 refuses the recovered council's 5, for good. The scheduler then finds no eligible nodes, and the restored apps never run.

The tempting fix is to relax the guard after a recovery. Don't. The guard is right: a generation lower than one you've seen *is* what a stale leader looks like. What's wrong is that the recovered council speaks with an old voice. So recovery gives it a new one. Each recovery epoch owns its own range of generations:

```rust
pub const RECOVERY_EPOCH_SHIFT: u32 = 40;

pub fn epoch_floor(epoch: u64) -> u64 {
    epoch.saturating_mul(1 << RECOVERY_EPOCH_SHIFT)
}

pub fn enter_recovery_epoch(&mut self, epoch: u64) {
    self.generation = self.generation.max(Self::epoch_floor(epoch));
}
```

`1 << 40` is a left shift, as in C: 2 to the 40th. Epoch 1 publishes from about 1.1 trillion, epoch 2 from 2.2 trillion. The old council would need 2^40 publications to climb out of its range, a million a second for twelve days, so every generation of the new epoch is above every generation of the old one. Nodes follow the recovered council without being told anything, and an old voter that comes back and publishes generation 8 is still refused. `u64::max` returns the larger of two values, so a generation already above the floor is never lowered, and `saturating_mul` clamps instead of wrapping, the same reasoning as `saturating_add` above. The node-side check didn't change at all, which is the point: nobody had to argue about whether it's safe.

**The log nobody read (#479).** Without `--from`, recovery used to read only the node's snapshot. openraft takes the first one after 10,000 log entries. A young cluster, or a quiet one, hadn't got there, so `snapshot.redb` existed but was empty and recovery refused, while `log.redb` sat next to it holding every committed write. Worse, a cluster that *had* snapshotted lost everything committed after its last snapshot, up to 10,000 entries, without a word.

Recovery now does what a node start does: it opens the stores through the same `open_raft_storage` (so an interrupted recovery is finished and the purge boundary is checked), then replays every log entry from the snapshot's position to the node's commit point into the state machine:

```rust
let committed = log.read_committed().await.map_err(read_error)?;
if let Some(committed) = committed.filter(|committed| committed.index >= first) {
    let entries = log
        .try_get_log_entries(first..=committed.index)
        .await
        .map_err(read_error)?;
    // ...refuse a gap, then apply them in order
    machine.apply(entries).await?;
}
```

`Option::filter` keeps the value only when the closure returns `true`, so a commit point behind the snapshot reads as "nothing to replay". `first..=committed.index` is an inclusive range, both ends included, where `first..committed.index` would stop one short. `read_error` is a closure that captures `master_key` from the enclosing function, so every read failure can say "pass `--master-key`" when the key is missing: a secured cluster encrypts its log at rest, and replay needs the key that sealed it.

Why stop at the commit point and not the end of the log? Entries past it were never agreed by the dead council. Replaying one could resurrect a write whose client was told it failed. A follower's commit point can trail the leader's by a heartbeat, so recovering from a follower may lose the last write or two. That's the same honest cost as a backup's interval, just much smaller.

### A replaced voter that comes back

What happens when a voter the planner replaced while it was down comes back? It has its data and its log, but it missed its own removal, so its Raft state still says it's a voter. It does what a voter with no leader does: it campaigns. The other voters refuse it, because the leader's lease is still running, so no harm done yet. But a Raft candidate raises its term each time it campaigns, and the refusals don't lower it again.

Then gossip sees the node again. To the reconciler it's just a live spare, so the leader adds it as a learner and starts replicating to it. The node answers with its higher term, and Raft's rule is that anyone who hears a higher term steps down, the leader included. The node can't win the election that follows, because its log is behind, so the cost is a few seconds without writes. That's every time a replaced voter returns.

We found this by reading the code (#1524), and the test came before any fix: `a_replaced_voter_coming_back_joins_as_a_learner_without_an_election` in `tests/council_self_healing.rs`. The first version passed, and that was misleading. The returning node was added back within 200 ms, before its election timer had fired, so its term never rose. The version that counted waited until the node had campaigned, and then the leader stepped down every time.

The fix had a cost to weigh: stopping a returning node from campaigning mustn't slow the election after a real leader failure. So it can't be "hold every voter while gossip shows a leader", which would make every failover wait for gossip to declare the leader dead. It has to single out the node that's *back*, and only until it has heard from a leader.

Both halves turned out harder than they look. A node is "back" when it starts on a log store that already holds a vote: a fresh node has never voted. That's one storage call before openraft starts, and it lets us start openraft with elections already switched off, so there's no window in which the election timer could fire first:

```rust
let returning = log_store
    .read_vote()
    .await
    .map_err(|e| CouncilError::Fatal(e.to_string()))?
    .is_some();
let mut openraft_config = config.to_openraft_config();
openraft_config.enable_elect = !returning;
```

"Has heard from a leader" was the hard half. Our first attempt asked openraft's metrics, and a probe showed why that can't work: a restarted node restores its committed vote, so `current_leader` names the old leader at once, before anyone has said a word to it. Nothing in the metrics separates "I remember who led" from "the leader has spoken to me since I started". So the transport records it. Every AppendEntries a leader sends, over the TCP server or the in-memory router the tests use, notes a `LeaderContact` on the receiving node, unless the node refused it with a higher vote. `LeaderContact` is a `watch` channel of one `bool` behind an `Arc`, so the transport and the node's hold share it by cloning.

The hold then ends at the first of three things, and the decision is a pure function:

```rust
pub fn return_hold_ends(
    heard_from_leader: bool,
    gossip_names_live_leader: bool,
    now: Instant,
    grace_until: Instant,
    cap_until: Instant,
) -> bool {
    heard_from_leader || now >= cap_until || (now >= grace_until && !gossip_names_live_leader)
}
```

A voter that is still a member hears from the leader within a heartbeat, so its hold is over almost before it starts. A replaced voter hears nothing until the reconciler adds it back as a learner, and then follows at its old term. After a whole-council restart somebody has to lead: openraft brings the old leader back at its old term, the others hear from it, and the leader's own hold ends when the startup grace (three election timeouts) passes with gossip naming no live leader. "Live" means the leader's own gossip hint, for a node gossip counts alive, not suspect. And a cap of ten election timeouts stops a stale hint about a dying leader from holding a node for long.

The return hold shares `ElectionHold` with the handover hold from the next section, because both switch the same openraft setting. An `AtomicBool` records whether the return hold is still on. Each release switches elections back on only when the other hold isn't running, and both releases do it under the same `watch` write lock, so one can't switch elections on just as the other starts. `Ordering::SeqCst` on the atomic asks for the strongest ordering, which is the right default when you aren't measuring for speed.

The reproducer changed with the fix. It now checks that the returning node's term doesn't move in the two seconds it spends outside the others' gossip, which is longer than it used to take to campaign. It then checks that leadership and the leader's term stay put once it's added back, and that the leader's replication ended the hold. It passed six runs out of six, and it runs in `make test-cluster` again.

### Who may speak on the Raft port

mTLS answers "who are you?", and on the Raft port the answer was always good enough: a node certificate signed by the Node CA. Every node has one, though, workers included, and the listener stopped there. So a worker could send a Raft RPC that names any leader it liked, and a follower would take it on the strength of the vote inside. It could also stamp a newer recovery epoch on the envelope and fence the voter it reached. A code review found it in November 2026. What the listener was missing was the second question: are you someone this council lets drive Raft?

Start with who sends what. openraft has three RPCs. A leader sends `AppendEntries` and `InstallSnapshot`; a candidate sends `Vote`. Leaders and candidates are always voters, because openraft never lets a learner campaign. Learners only receive. So the check belongs on the *sender*, and it's the same for all three: the node the RPC's vote names (`voted_for`) must be a voter in this node's council, and it must be the node the connection's certificate names. The second half stops one node speaking for another.

The direction matters for learners. A leader dials a learner to replicate to it, so the learner is the receiver and the check runs against the leader. Adding a learner needs nothing new.

"This node's council" needs care too, because openraft keeps two memberships. The effective one is the newest entry in the log, committed or not; the committed one is the newest that has committed. A follower that has appended the entry removing the leader no longer has the leader in its effective membership. But the leader keeps sending until that very entry commits, and refusing it would stall the removal. So the council is the union of both memberships' voters, read from openraft's own state:

```rust
raft.with_raft_state(|state| {
    let committed = state.membership_state.committed().membership();
    let effective = state.membership_state.effective().membership();
    if committed.nodes().next().is_none() && effective.nodes().next().is_none() {
        return None;
    }
    let mut voters = CouncilVoters::new();
    add_voters(&mut voters, committed);
    add_voters(&mut voters, effective);
    Some(voters)
})
.await
```

`with_raft_state` sends the closure to the Raft core's own task and waits for the answer. The closure gets a reference to the core's state for the length of the call and can't keep it, so its signature asks for an `FnOnce` that is `'static`: it owns everything it captures. That's how openraft lets you look at state it never hands out. It costs a trip through the core, so the server tries the metrics channel's effective membership first and only asks the core when that doesn't settle it.

Two kinds of node had to keep working, and the tests were written for them before the check. A fresh node has no membership at all, and the first leader that replicates to it is how it joins. The first version let such a node serve any certificate, on the reasoning that it held nothing worth protecting yet. The November 2026 audit showed why that was wrong (#2397). Whatever a seatless node is fed becomes its replicated state, and that includes the API tokens, the CRL and the CA trust set its own API enforces. Nodes past the council cap stay seatless for their whole lives, so one compromised worker could have taken all of them over with an `AppendEntries` naming itself leader.

A fresh node needs an authenticated answer to "who is my council?" before it has any Raft state, and there is exactly one moment it gets one: the join. The token and the pinned cluster CA authenticate that exchange, and the leader that signs the certificate is the one place that knows the council for certain. So the join bundle now carries the council's voters with their Raft addresses, `relish join` saves them as `council.json` beside the identity, and Raft admission checks a seatless node's sender against that *expected* council exactly as it checks a member's: a voter, under its own certificate. A refresh task keeps the file current. Once the node has a membership, it copies that; while it has none, it asks the voters it expects with the same `CouncilVoters` RPC that vouching uses, so a node that sits seatless for months follows the council one change at a time. The type that holds the roster, `ExpectedCouncil`, wraps an `Arc<tokio::sync::RwLock<CouncilRoster>>`: the Raft server reads it on every RPC from a stranger, and the refresh task replaces it, so many readers and one occasional writer is exactly what a read-write lock is for. Cloning an `ExpectedCouncil` clones the `Arc`, not the roster, which is how the server and the refresh task share one.

The other is a member whose view is behind. Take the replaced voter from the last section. If the leader is a node that joined while it was down, its old membership has never heard of that leader, and a strict check would refuse it until leadership happened to move. Its vote counts as much as its log. Say the council swaps voter 3 for node 4 while voter 2 lags, and then the leader dies. Node 4 can't win without node 2's vote, and node 2 has never heard of node 4. The review of the first version of this check found exactly that: the council sat leaderless until the old leader came back. So a member that refuses replication from a stranger, or a vote from one whose log reaches at least as far as its own, asks the voters it *does* know, with a fourth RPC, `CouncilVoters`, dialled over the same node-id-bound mTLS as everything else. If one of them names the stranger, under the certificate's node name, the member admits it for 60 seconds, long enough to catch up and read the membership from its own log. One voucher is enough: a voter in the member's own view can already drive its Raft, so its word adds nothing it couldn't do anyway.

Vouching needs at least one live voter the member knows, and that leaves one gap we chose to keep. Suppose voter 3 is swapped out while node 2 lags, then voter 3 dies, then the leader dies. Node 2 knows only voters 1 and 3, both gone, so nobody can vouch for node 4, and node 4 needs node 2's vote. We tried serving a stranger's vote when nobody answers. Node 4 won the election and then couldn't replicate to node 2, so the council still couldn't commit anything. Making it work would have meant taking a stranger's log entries on trust, which is the very thing the check exists to stop. So the council waits until node 1 or node 3 comes back, and the manual tells an operator who can't wait to run `relish council recover` or re-enrol node 2. `a_lagging_voter_that_lost_every_voter_it_knows_waits_for_one_to_return` pins that behaviour down: no leader while they're gone, and a leader once node 1 returns.

The fence changed shape to match. Before, every RPC went through `fence.admit`, which could move the fence. Now only a member's RPC does. A stranger never moves it, but one on an *older* epoch still gets the `Fenced` reply, because that's how an old voter knocking on a recovered council learns it has been replaced. `refusal_for_outsider` is the read-only half:

```rust
pub fn refusal_for_outsider(&self, sender: RecoveryClaim) -> Option<RecoveryClaim> {
    let snapshot = self.snapshot();
    (sender.epoch < snapshot.newest_known_epoch()).then(|| snapshot.refusal_claim())
}
```

`bool::then` turns a condition into an `Option`: `Some` of the closure's result when it's true, `None` when it's false. It reads like Python's `x if cond else None`, and the closure only runs when it's needed.

What doesn't this cover? A fresh node still trusts whoever reaches it first, gossip carries epochs too, and every node still holds the master key, so the check doesn't make a worker harmless. It makes the Raft port mean what the security design always said it meant: changing the log takes the council. The tests in `tests/suite/council_tcp.rs` send each RPC kind from a certificate outside the council and from one speaking for a member, check that a newer epoch from outside leaves the fence alone, and run a council through adding a learner, promoting it and removing its own leader over mTLS. One more gives a member a view that's one voter behind, and checks it admits the leader its voters name and nobody else.

### Resigning under disk pressure

There's a slower failure worth heading off before it becomes a total loss: a voter whose disk is filling up. Raft can't make progress if a voter can't persist its log, so a voter drowning in disk pressure is a liability sitting in the quorum. Better it resigns and lets a healthy spare take the seat.

The decision is a tiny state machine with hysteresis, so a node oscillating around the threshold doesn't churn the council:

```rust
pub fn observe(&mut self, over_threshold: bool, now: Instant) -> ResignationVerdict {
    if !over_threshold {
        self.over_since = None;               // recovered — reset the clock
        return ResignationVerdict::Hold;
    }
    let since = *self.over_since.get_or_insert(now);
    if now.duration_since(since) >= self.hold_down {
        ResignationVerdict::Resign            // sustained pressure — resign
    } else {
        ResignationVerdict::Hold
    }
}
```

`get_or_insert(now)` reads the stored "pressure started at" time, or sets it to `now` the first time pressure crosses the threshold, in one move. Drop back under the threshold and the clock resets, so the next spell waits out the full window again. Only sustained pressure resigns.

A resigning *follower* is easy: it becomes a new input to the self-healing planner, which treats it like a soft-dead voter: bring a replacement in first, promote it, then evict the pressured seat, never dropping below quorum. The planner's existing invariants (never remove the leader, never break quorum, one action per tick) are untouched; disk pressure is just one more reason a seat might open. The property test that guards those invariants got a new generated input (a random set of pressured voters) and still holds.

"Bring a replacement in first" hid a gap that only showed on a full council. The planner gets its candidates from `select_council_candidates`, which hands out `max_council_size` minus the voters gossip can see. A pressured voter is alive, so gossip sees it. With seven voters seated, that's seven minus seven: no candidates, so no replacement, and the voter kept its seat until its disk filled and bun stopped. The planner's unit test passed its candidates in by hand, so it never went through the step that came back empty (#1523). Now the reconciler leaves pressured nodes out of both sides of that call. A pressured voter doesn't count as staying, which frees its seat, and no pressured node is offered as a candidate. A test drives `reconcile_council_once` on a full council: four nodes, a council size of three, then one follower's disk fills, and the spare must take its seat.

A resigning *leader* is the hard case, and it's where openraft 0.9 fought us.

### The leadership-transfer trick

openraft 0.9 has no graceful leadership transfer. You cannot say "hand off to node 2 and step down." The self-healing planner worked around this by making "never remove the leader" an absolute rule and leaving the transfer seam for later. Later is now.

The trick is to abuse the one lever openraft *does* give us: `trigger().elect()`, which forces a node to start a fresh election at a higher term. A node can only trigger an election on itself, so the leader can't push anyone. Instead every voter's reconciler works out the same deposition target, a healthy voter that isn't under pressure itself, and that voter campaigns:

```rust
if let Some(leader) = current_leader
    && leader != self_id
    && disk_pressured.contains(&leader)
    && pick_deposition_target(&voters, &health, leader, disk_pressured) == Some(self_id)
{
    council.raft().trigger().elect().await?;   // the chosen voter campaigns
    return;
}
```

A follower campaigning at a higher term deposes the current leader by the normal rules of Raft: the leader sees a higher term and steps down. Once it's an ordinary follower, the *new* leader's planner sees it as a pressured voter and replaces it with the follower path above. No new consensus primitive, no fork of openraft, just Raft's own term rules pointed at a useful outcome.

Before building anything on this, we checked the lever against openraft 0.9 in a gated test: elect a leader, make a healthy follower campaign, and assert that the term advances and a single leader settles. It does. Had it not, the fallback was an openraft version bump, a wire-and-storage compatibility risk we'd have flagged before taking.

Read that assertion again, though. It says *a* leader settles, not a *different* one. For a long time this chapter claimed the test showed leadership moving. It didn't, and the difference bit us.

### Deposed is not replaced

Deposing a leader only removes it. Who wins the election that follows is Raft's call, and Raft gives its vote to the most up-to-date log. On a busy cluster that's usually the old leader's: it wrote the newest entries, and a follower that campaigns a few milliseconds before receiving the latest one has the shorter log. The old leader and the other follower both refuse it. Its higher term still deposes the leader, and then the old leader's own election timer fires, it campaigns with the longest log, and it wins. The term went up, nothing moved.

The cron test in chapter 17 hit exactly this (#646), and its fix pointed at the production one (#755). openraft exposes a runtime switch, `raft.runtime_config().elect(false)`, that stops a node starting elections on its own timer. It still votes, still replicates, and still leads if it's the leader. It just never campaigns. So a node that must give up leadership *holds its elections* first, and the only voters left in the race are the ones we want.

Holding forever would be its own outage, so the hold is a little state machine with two ways out. The pure part is one function:

```rust
pub fn hold_ends(self_id: u64, current_leader: Option<u64>, now: Instant, until: Instant) -> bool {
    current_leader.is_some_and(|leader| leader != self_id) || now >= until
}
```

Another voter leads, so the handover worked and this node may campaign again. Or the deadline passed (30 seconds), so nobody else could win and the council needs this node back in the race. `Option::is_some_and` runs a test on the value if there is one and returns `false` for `None`, so "some other node leads" fits in one expression.

The impure part lives in `ElectionHold`, which `CouncilNode` owns. It keeps the deadline in a `tokio::sync::watch` channel rather than behind a mutex:

```rust
pub(crate) fn hold_until(&self, until: Instant) {
    let mut started = false;
    self.until.send_modify(|held| {
        started = held.is_none();
        *held = Some(held.map_or(until, |current| current.max(until)));
        self.raft.runtime_config().elect(false);
    });
    if started {
        tokio::spawn(release_when_settled(/* ... */));
    }
}
```

`send_modify` runs the closure while it holds the channel's write lock, and the release task flips elections back on inside `send_if_modified` under the same lock. So a hold and a release can't interleave and leave elections switched on with a hold in place. The closure mutates `started`, a local outside it: Rust lets a closure borrow a local mutably as long as nothing else touches it until the closure is gone, and the compiler checks that for us. A repeated hold only pushes the deadline out (`max`), and only the first one spawns the release task, which waits on the Raft metrics watch and on the deadline, whichever moves first.

The reconciler renews the hold on every tick while the pressured node leads *or nobody does*:

```rust
if pressured_voter_holds(
    self_id,
    current_leader,
    disk_pressured.contains(&self_id),
    pick_deposition_target(&voters, &health, self_id, disk_pressured).is_some(),
) {
    council.hold_elections_until(now + HANDOVER_HOLD);
}
```

That "or nobody does" matters. The follower's campaign and the leader's tick race each other, and if the follower deposes the leader first, the leader is no longer a leader on its next tick. It still has to hold, because the election it must not win is the one happening right now. And the hold only starts when there's a successor that could lead and isn't under disk pressure itself. Three pressured voters holding each other's elections would be a council with no leader at all, so `pick_deposition_target` now skips pressured voters too.

The admin endpoint got the same treatment. `POST /v1/cluster/elect` used to make the node that received it campaign once and report "election triggered", whoever won. Now the receiving voter first asks the leader to hold its elections (a forwarded call carrying the caller's own credential, so the leader repeats the admin check), then campaigns every one and a half leader leases until someone other than the old leader leads, and answers with who that is. Usually it's the node you asked. If another voter's log is longer, Raft picks that one instead, and that's still a handover. Sent to the leader itself, the request is refused: a leader can't campaign itself out of office.

The new tests check the thing that matters, the identity of the next leader, not the term. A unit test builds the #646 situation on purpose: one follower misses an entry and campaigns at a higher term with the shorter log. Without the hold, the old leader wins back leadership on every run; with it, the up-to-date follower wins on every run. A gated test does five handovers in a row while a writer hammers whoever leads, and asserts each one moves leadership and no old leader ever leads at a later term. With the hold switched off, its first round never completes: under constant writes the old leader wins every election for 20 seconds straight.

Is there anything here a reconciler timeout could abandon, the way #758 found a membership change left half done? No. `trigger().elect()` returns as soon as the campaign starts, and the hold is local state with its own deadline, so a slow tick leaves nothing half applied. A deposition in the middle of a membership change is #758's other case, a leader failing over between the two steps, and the new leader finishes it.

### Getting the signal to the person who can act on it

The reconciler runs on the leader, and it plans off a set of pressured Raft ids. But here's the catch we glossed over: a node only knows its *own* disk. The pressured follower can feel its disk filling up, and it's the only one who can. The leader, who has to do something about it, has no idea. So how does the bit get from the node that measures it to the node that acts on it?

It rides gossip. Every datagram already carries a small authenticated directory extension: the node's control-plane endpoints, its best leader hint, its placement labels. We add one more field, `disk_pressured: bool`, and the leader reads it out of the accumulated directory. A consumer task folds "who's advertising pressure" together with "who's currently a voter" and publishes the intersection (the pressured *voters*) into the channel the reconciler already drains. Non-voters under pressure aren't the council's problem, so they're filtered out.

Why gossip and not a new dedicated message? Because the directory extension is already there, already signed, already flowing to everyone on every datagram. Adding a bool to it is nearly free, and it inherits the extension's HMAC for free: the tag covers every field up to (but not including) the zeroed `hmac`, so a flipped `disk_pressured` bit fails verification exactly the way a tampered endpoint would. A test pins that: flip the bit on a signed extension, watch the check reject it.

Until this wiring existed, the production path fed the reconciler a permanently empty set: the resignation *machinery* was complete and tested, but nothing in a live cluster ever put a name into it. This is the piece that makes it engage.

### Measuring the right disk

The first version measured the wrong thing. It asked the log and metrics stores whether they were over their `max_storage_mb` caps after export and prune, and called that "disk pressure". The 0.1.4 soak caps both stores at 8 MB. Pruning only deletes files that have already been exported, so the unexported logs on the leader stayed over 8 MB for three ticks running, and the leader resigned. The disk was 38% full. Seven `relish test` cases failed with "no cluster leader known yet" while the council changed hands (#510).

A retention cap is a promise about how much history a store keeps. It says nothing about whether Raft can write. So resignation now asks the filesystem that holds the Raft log, through `statvfs(2)`:

```rust
pub fn is_pressured(&self) -> bool {
    self.available_bytes == 0 || self.used_percent() >= COUNCIL_DISK_PRESSURE_PERCENT
}
```

`COUNCIL_DISK_PRESSURE_PERCENT` is 95, the level `relish wtf` already calls critical. `FilesystemUsage::of` walks up `path.ancestors()` to the nearest directory that exists, because a standalone node has no `raft/` directory yet. `ancestors()` is an iterator over a path and each of its parents, so `find` returns the first one that's there. The block counts come back as `u32` on macOS and `u64` on Linux, so each goes through `u64::from`. On Linux that conversion does nothing and clippy says so; an `#[allow(clippy::useless_conversion)]` keeps one source for both platforms. When the node does resign, the log line says which filesystem, how full it was and how many bytes were left.

### When the disk fills anyway

Resignation takes ten minutes. A disk can fill in less. An external test filled a follower's disk with `fallocate`, and the durable log's `append` returned a `StorageError` for ENOSPC. openraft treats any storage error as fatal: it stops its core task for good and records why in the metrics' `running_state`. Nothing in Bun noticed. The node still answered its API, so `relish wtf` counted it as a healthy member. It never applied another entry, even after the disk was freed, and the cluster was one more failure away from timing out every write (#480).

Restarting the core in process isn't something openraft 0.9 offers, and a restart of bun fixed it at once in the report. So Bun does that. A small watchdog waits for the core to stop:

```rust
pub async fn raft_core_stopped(
    mut metrics_rx: watch::Receiver<openraft::RaftMetrics<u64, CouncilNodeInfo>>,
    shutdown: CancellationToken,
) -> Option<String> {
    loop {
        let running = metrics_rx.borrow_and_update().running_state.clone();
        if let Err(fatal) = running {
            return (!shutdown.is_cancelled()).then(|| fatal.to_string());
        }
        tokio::select! {
            _ = shutdown.cancelled() => return None,
            changed = metrics_rx.changed() => {
                if changed.is_err() {
                    return (!shutdown.is_cancelled()).then(|| "Raft core task ended".to_string());
                }
            }
        }
    }
}
```

`borrow_and_update` reads the latest metrics and marks them seen, and we clone `running_state` out at once. A `watch` borrow holds a read lock, and holding it across the `.await` below would block the core from publishing. `bool::then` turns `true` into `Some(..)` and `false` into `None`, so an orderly shutdown, which also stops the core, reports nothing. The `changed()` error covers a core that panicked without publishing a reason.

When it fires, Bun logs the reason, cancels its shutdown token and, after the usual orderly stop, returns an error from `main`, so the process exits non-zero. systemd's `Restart=always` starts it again. With the disk still full, the new core fails on its first append and the cycle repeats every few seconds, loudly, with the node down rather than quietly useless. Once there's room, the new core catches up from the leader.

`relish wtf` also learned to see the quiet version. It already asks every node for its council view, which includes the last applied log index. A voter more than 100 entries behind the furthest-applied voter is now a `council-voter-lagging` warning, and `relish council status` prints the same warning. That threshold is generous: replication keeps a healthy voter within a few entries even under steady writes.

The test for the watchdog needed a disk that fills on cue. The in-memory log store grew a test-only switch, compiled only under `#[cfg(test)]`, that makes every later append fail with `from_raw_os_error(28)`, which is ENOSPC. The test bootstraps a one-voter council, flips the switch, writes, and expects the watchdog to report "No space left on device". A second test checks that a cancelled shutdown reports nothing.

On the testing side, `relish test` now waits out a short leader change. Lease creation that gets a 503 whose body says "retry shortly" tries again every 250 ms for up to 30 seconds. The server only says that when no lease was created, so asking again is safe.

### Testing the whole thing

The headline acceptance test (`RELIABURGER_CLUSTER_TESTS=1`) is the black box: stand up three voters and two workers, take a backup, kill all three voters, run recovery on a survivor, and assert the council re-forms with the pre-loss state intact and a bumped epoch. Alongside it, a deposition test flags the leader under disk pressure through the real reconciler, keeps writes flowing, and watches leadership move off it without the old leader ever winning it back, and a second gated test drives the *whole* signal path: a pressured follower advertises its bit over real gossip, the leader's directory learns it, and the consumer turns it into the pressured-voter set, proving the production wiring, not just the mechanism it feeds. The seal/restore round-trip, tamper rejection, retention pruning, threshold bounds and the resignation state machine are all fast unit tests that need no cluster at all: the same discipline as the planner: push the logic somewhere pure, and the pure part is trivial to test exhaustively.

The three field bugs each got a test that failed first. `security_state_init_never_replaces_an_initialised_security_state` applies a bootstrap on top of a state holding a token, and `a_recovered_council_keeps_its_restored_tokens_over_the_bootstrap_file` starts a real node, bootstrap file and all, on a recovered directory. `durable_consumer_follows_a_recovered_council_and_still_refuses_the_replaced_one` drives a node's real durable consumer through the old council's generation, the recovered one, and the old one again. And `a_voter_that_never_snapshotted_recovers_from_its_committed_log` runs a one-voter council on durable, encrypted stores, writes fifty entries, stops it and recovers from what's on disk, with unit tests beside it for the commit point, the tail after a snapshot and the missing key.

## Breaking things on purpose

You don't know if your cluster recovers from failure until you actually break something. Hoping it works is not a strategy. So we built chaos testing into Reliaburger as a first-class citizen.

### Two layers of chaos testing

**Cargo tests** run in-memory clusters with simulated partitions. They're fast, deterministic, and run in CI. The `InMemoryNetwork::partition()` and `InMemoryRaftRouter::partition()` methods silently drop messages between specified nodes, simulating a network split without any real networking.

**`relish test --chaos`** operates on real running clusters. It talks to actual Bun agents, asks one of them to cut itself off from its council peers through the fault API, and then watches the cluster heal in real time. Every fault injection is time-bound with automatic cleanup, so if the CLI crashes, the agent heals itself when the TTL expires. (The first version of this was a separate `relish chaos` command. Chapter 8 explains why it went.)

### The council partition test

Split a 5-member council into a majority (3) and a minority (2):

1. Write a value to Raft before the partition
2. Isolate the minority from the majority
3. Verify: the majority can still elect a leader and accept writes
4. Verify: the minority cannot write (no quorum)
5. Heal the partition
6. Verify: all 5 nodes converge to the same state

This is the most important test in the cluster. If the council can't survive a minority partition, the system is broken.

### The worker isolation test

Partition a worker from all council members:

1. The worker's apps keep running (data plane is independent of control plane)
2. The leader stops receiving StateReports from the worker
3. After the stale timeout, the leader stops placing new work on the worker; its running replicas keep their placements for the stale-node grace, then move
4. When the partition heals, the worker reports again and becomes schedulable

This tests the key invariant: running workloads survive control plane disruption.

### Running it

`relish test --chaos --yes` runs the guarded scenario catalogue, including a minority partition. Every injection has a TTL. If you forget to heal, the agent does it for you, and `relish fault list` shows what's still active.

This is a foundation. Phase 8 adds Smoker, which uses eBPF for fine-grained fault injection: network delays, packet drops, DNS failures, CPU stress. But the principle is the same: inject, observe, heal, verify. Make failure routine so recovery is trustworthy.

## The scheduler finally schedules

Here is an uncomfortable admission. Everything above — the Meat scheduler, its four-phase Filter/Score/Select/Commit pipeline, the cluster state cache — was a library nobody called. The July 2026 review put it bluntly: no code path in the running binary ever schedules a workload onto another node. `relish apply` deployed to whichever node you happened to hit, and that node ran every replica itself. A distributed scheduler that only ever schedules locally isn't distributed; it's decoration.

Wiring it up is the structural heart of the whole cluster, so it's worth being precise about the design.

### Desired state, not remote procedure calls

The obvious way to place a replica on another node is to call it: "start this container." That's a push RPC, and it drags a tail of problems behind it. What if the call times out: did it start or not? What if the target dies mid-deploy? What if the leader that issued the call loses leadership before the replica is healthy? Every one of those needs bookkeeping, retries, idempotency keys.

Reliaburger already has a machine that solves exactly these problems: Raft. So placement is desired state, not a command. `relish apply` commits the `AppSpec` to Raft. The leader runs the scheduler and commits a `SchedulingDecision` (a list of `(node, replica)` placements), also to Raft. Every node polls the leader for "what is assigned to me" and reconciles its local instances to match: start what's missing, stop what's no longer listed.

The word that earns its keep here is *reconcile*. The node isn't told "start this container" once and expected to remember; it's told "you should be running these apps" over and over, and it makes reality match. A node that crashes and restarts re-reads its assignments and rebuilds. A reconcile that half-fails just runs again next tick. A new leader inherits the same desired state and keeps going. There is no per-instance RPC whose failure needs a bespoke recovery path, because there is no per-instance RPC. Kubernetes users will recognise the shape: it's the controller pattern, and it's popular for exactly this reason.

Workers poll the leader over HTTP (`GET /v1/placements/{node}`) rather than being Raft voters, because the council is capped at seven and a hundred-node cluster can't make everyone a voter. This is the same flat-star simplification the reporting tree uses, and it covers clusters up to the council size completely; larger fan-out is a later refinement behind the same interface.

### H8: the weight nobody integration-tested

While wiring the scheduler we fixed a bug the review flagged: `schedule_fixed_replicas_places_all` asserted that three replicas produced three placements, but never that they landed on *different* nodes. They didn't. The score weights had bin-packing at 50 and spread at 10, so the bin-packer's preference for the fullest node swamped the spread penalty: every replica stacked onto one machine. An app runs multiple replicas precisely so it survives one node failing; packing them together defeats the entire purpose.

So we made spread weigh 60. The reasoning was arithmetic, not taste: spread contributes all-or-nothing (a node either already runs the app or it doesn't), while bin-pack maxes out at 50, so spread's weight has to exceed 50 for an app-free node to always beat a fuller node that already runs the app. Among nodes that are equal on spread (none run the app, or all do), bin-pack still broke the tie as before. The test now asserts distinctness, so placement can't silently regress again. That was the first of the two bugs "Phase 2: Score" mentions: 60 points stopped helping once every candidate already ran the app, and spread is a sort key now, not a weight.

### One bug the wiring flushed out

The first time an `AppSpec` was ever written to Raft in anger, the write hung forever. Not our code: the serialization underneath it.

The durable Raft log and the council's TCP RPC both used bincode, a compact binary format. bincode is *not self-describing*: it writes no field names or type tags, so on read-back it must be told exactly what type to expect. That's fine for plain structs. But Reliaburger's config types accept flexible TOML (`replicas = 3` or `replicas = "*"`, `cpu = "200m-400m"`) and implement that with serde's `deserialize_any`, which asks the format "what's actually there?" A self-describing format like JSON can answer. bincode can't, and returns nonsense.

The bug had hidden for months because the only tests that wrote an `AppSpec` to Raft used a single-node, in-memory cluster: no serialization to disk, no replication over the wire. The moment a real three-node cluster tried to replicate an app-spec entry to a follower, the follower couldn't decode the RPC, never acked, and the write stalled. The snapshot code had actually hit this earlier and quietly switched to JSON; the log and RPC paths never got the memo. Now they have. The lesson the review keeps teaching: "library-only" doesn't just mean unused features; it means untriggered bugs, waiting for the first real caller.

### A cache you rebuild per decision is a cache that lies between decisions

The scheduler's cluster-state cache is the whole reason replicas of a single app spread out: place one, reserve its resources in the cache, and the next replica sees a node that's now fuller. That works beautifully *within* one app. But the leader schedules every app in the cluster on each tick, and the first wiring built a fresh cache for each app in the loop.

Picture two apps deployed in the same tick, each wanting 600m of CPU, and a node with 1000m free. App A plans against a fresh cache, sees 1000m, lands on the node. App B plans against *another* fresh cache (also showing 1000m, because A's reservation lived and died inside A's cache) and lands on the same node. Now 1200m is booked onto 1000m of hardware. Neither app is wrong on its own; together they overcommit, and nobody noticed because each planned in isolation.

The fix is one mutable reservation cache per planning *pass*, not per app. Build the cache once from gossip and reports, then plan every app against it in turn; each committed placement subtracts from the shared cache before the next app plans. App B now sees the 600m A already took and looks elsewhere, or, if there's nowhere else, is honestly refused rather than quietly stacked. The Rust wrinkle: the `Scheduler` *owns* its cache (no shared `&mut` aliasing allowed), so the pass hands the cache in with `std::mem::take` and takes it back out afterwards: a move in, a move out, no borrow that outlives the call.

Two more validations ride the same pass. Nodes mid-binary-upgrade are *cordoned*: marked not-ready in the cache before filtering, so a node being replaced takes no new work (the upgrade helper from Chapter 14 finally has a caller). And because the Raft write that commits a placement is `async`, a node can die between planning and committing; before each commit the pass re-checks the *latest* membership and drops any placement whose target has left. Plan against a snapshot, commit against the present.

### Losing a node shouldn't move the survivors

Stop one node of three and the scheduler has a replica to put back. The first version put back *all* of them: any placement that stopped holding made the leader re-plan the app from scratch, so losing node-3 could restart the perfectly healthy frontends on node-1 and node-2 on the way. A re-plan now keeps every placement that still holds and places only what's missing.

"Still holds" turned out to need more care than it looks. A node's readiness is evidence the leader collects from three separate reports (state, capabilities, readiness), and a leader keeps only the reports it received during its own term. So right after an election, and for a moment between those three messages at any time, the leader can hold a node's state report without its readiness report. The cache treats missing readiness as "not ready", which is the right call for *new* work: don't place anything on a node you can't vouch for. It's the wrong call for work that's already there. It's the likeliest way, in one of our recording runs, that a new leader moved node-2's untouched frontend onto node-1 and then kept asking node-2 to retire it.

So the scheduling pass now carries a set of *unheard* nodes, alive and freshly reporting but with readiness or capability evidence still on its way, and an existing placement on one of them holds:

```rust
fn unheard_nodes(alive: &HashSet<NodeId>, reports: &AggregatedState) -> HashSet<NodeId> {
    alive
        .iter()
        .filter(|node| reports.reports.contains_key(*node))
        .filter(|node| !reports.stale_nodes.contains(*node))
        .filter(|node| {
            !reports.readiness.contains_key(*node) || !reports.capabilities.contains_key(*node)
        })
        .cloned()
        .collect()
}
```

The `*node` is worth a second look. `alive.iter()` yields `&NodeId`, borrowed references into the set, and `filter` hands its closure a reference to each item, so inside the closure `node` is a `&&NodeId`. `contains_key` wants a `&NodeId`, and one `*` peels off the outer layer. At the end, `.cloned()` turns the surviving `&NodeId`s into owned `NodeId`s so they can live in a new set. In Go you'd write the loop and never think about it; in Rust the layers of borrowing are spelled out, which is noisier but means you can't accidentally keep a pointer into a set someone else is about to change.

What still moves a replica is evidence: a node that's dead in gossip, one whose reports have been stale for a while, or one that reported itself not ready or unable to enforce what the app needs. Silence while the post is still arriving isn't evidence.

Nor, it turned out in 0.2.4, is a node that is still booting. Walking a three-node cluster from 0.2.2 to 0.2.3 (#1449), every node adopted its running `hello` replica after the upgrade exec, and fifteen seconds later retired it while a fresh one started on another node. A plain `SIGKILL` of Bun, with systemd starting it again on the same build, did the same. The cause was the report worker's eagerness. When the new process joins the council, the worker re-points at the leader and reports at once, so its first report leaves while the API, DNS, ingress and registry are still starting. That report says `ready: false`, honestly, and the next one is five seconds away. The leader, planning every two seconds, took "not ready" as evidence and moved the replica. Sometimes the Raft write lost a race and was refused, which is why a restart sometimes kept its replicas.

The readiness report already says *why* a node isn't ready: each subsystem carries its state, when it entered it, and how many times it has been rebuilt. A node whose only missing pieces are critical subsystems in their *first* start (`Starting`, no restarts) hasn't failed anything; it's coming up. So `unheard_nodes` now counts it as unheard too, the same reprieve a node whose readiness hasn't arrived gets: it keeps what it runs, and the cache still marks it not ready, so nothing new lands there.

```rust
fn still_starting(evidence: &NodeReadinessEvidence, grace: Duration) -> bool {
    if evidence.ready {
        return false;
    }
    let grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
    let mut waiting = evidence
        .subsystems
        .iter()
        .filter(|subsystem| subsystem.critical && subsystem.state != SubsystemState::Ready)
        .peekable();
    waiting.peek().is_some()
        && waiting.all(|subsystem| {
            subsystem.state == SubsystemState::Starting
                && subsystem.restart_count == 0
                && evidence
                    .observed_at_unix_ms
                    .saturating_sub(subsystem.state_since_unix_ms)
                    < grace_ms
        })
}
```

`peekable()` wraps an iterator so you can look at the next item without consuming it. Here it answers "is anything waiting at all?" before `all`, which returns `true` for an empty iterator: a node that isn't ready but names no critical subsystem waiting is broken in a way we can't explain, and that stays evidence. The bound is the same stale-node grace, and both timestamps come from the node's own clock, so clock skew between machines never enters the subtraction. A subsystem being rebuilt after a failure (`restart_count` above zero), one that went `Degraded`, or a first start that outlasts the grace all still move the replica. `a_restarting_node_keeps_its_replicas_while_its_subsystems_start` replays the walk's report, and `only_a_first_start_within_the_grace_counts_as_unheard` pins each of those edges.

"For a while" is new in 0.2.1, and it fixed two bugs pointing in opposite directions. A node can be alive in gossip while its reports have stopped: the soak has caught report workers stalling for over a minute while the node and its workloads carried on. The scheduler's cache only holds nodes with a fresh report, so the stale node simply wasn't in it, and `placement_holds` ended in `cache.get_node(..).is_none_or(..)`: no entry, so the placement holds. Forever. Its daemon copies, meanwhile, were dropped at once, because a daemon set was re-planned over the eligible nodes, and a node missing from the cache isn't eligible.

Which is right? Both have a case. Moving at once duplicates a replica just because its reporter wedged, the lesson of #423. Holding forever means a node whose agent died quietly keeps its replicas off the cluster for good. We split the difference (D28): a stale node's placements hold for a grace period, `[reporting_tree] stale_node_grace_secs`, five minutes by default, and then move. Daemon sets get the same rule. The aggregator already knew when it last heard from each node; it now publishes when each stale node went stale, and the leader turns that into the set of *lapsed* nodes:

```rust
fn lapsed_nodes(alive: &HashSet<NodeId>, reports: &AggregatedState, grace: Duration)
    -> HashSet<NodeId>
{
    let now = tokio::time::Instant::now();
    alive
        .iter()
        .filter(|node| reports.stale_nodes.contains(*node))
        .filter(|node| {
            reports
                .stale_since
                .get(*node)
                .is_some_and(|since| now.saturating_duration_since(*since) >= grace)
        })
        .cloned()
        .collect()
}
```

A placement on a lapsed node no longer holds; everything else about "holds" is unchanged. Two details. The clock is the leader's own monotonic `Instant`, never anything a node sent, for the same reason the aggregator ignores report timestamps. And a node this leader has never heard from counts from when the leader started listening, so a fresh leader gives every node the full grace instead of moving replicas off nodes whose first report simply hasn't arrived. `saturating_duration_since` returns zero rather than panicking if `since` is somehow in the future.

For a daemon set the pass now keeps the committed copies on nodes it can't judge yet (stale within the grace, suspect, or unheard) and counts them in what the set wants, so it stays converged instead of dropping them. `a_daemon_on_a_stale_node_is_held_then_dropped_like_fixed_replicas` checks both halves.

The grace meets #692's node-by-node rollout in one place. The rollout releases a new spec to one node at a time, waiting on the first node that hasn't converged. A stale node can't converge, so it used to hold the rollout up for as long as its reports stayed away. Once its grace runs out its replica moves and the rollout carries on, which `a_rollout_waiting_on_a_stale_node_moves_on_after_the_grace` pins.

Neither is suspicion. The 0.1.1 tour recording showed node-2's frontend stopped and all three frontends on node-1 after node-3 went away, and the scheduler moved a replica for the same kind of reason in one more place: it only kept placements on nodes gossip called `Alive`. A `Suspect` node is one that missed a probe. SWIM gives it the suspicion timeout (five seconds) to refute that, and a three-node cluster that just lost a member has no third node left to relay an indirect probe, so one slow ack on a loaded laptop is enough to be suspected. The pass now takes the suspect set as well, and a placement on a suspect node holds until gossip declares it dead. Rescheduling a dead node's replicas waits those five seconds longer. That's the price, and we'd rather pay it than stop a healthy replica over a late packet.

Keeping placements put was half the job. The other half is where the missing replica goes. The pass tells the cache how many replicas of the app each node keeps, from the placements themselves rather than from the last reports (which can lag a new leader), and spread picks the survivor with the fewest. `replacements_spread_over_the_survivors_with_fewest_replicas` loses the node holding two of four replicas and checks the two replacements land one on each survivor, even though the busier survivor wins on bin-packing. `replacements_stack_only_when_the_other_survivor_is_full` checks the other side: spread gives way when a node simply has no room.

The node agent had its own version of the problem. A node's share of an app arrives as the app's spec with `replicas` set to that share, so when node-1's share went from one to two, it saw a changed spec and rolled every replica: the healthy frontend stopped, two new ones started. While a node is down, the old replica's address can't be released (the dead node never confirms the withdrawal), so the stopped instance lingered in `relish inspect` for a minute. Now, if the new spec is the old one with a higher count and every replica is running, the agent starts only the extra replicas beside the old ones, through the same path a fresh deploy uses. Anything else, a new image, a crash-looping replica, a stopped app, still rolls. (0.2.2 widened "the old one with a higher count" to any change of the share with the same version: a replica moving off the node is retired and one moving on is started, and the rest stay put. Chapter 7, "Moving a replica isn't a rollout", tells why.)

### An instance id that forgot which namespace it lived in

Here's a bug that hid in plain sight for most of the project. A workload instance had an id like `api-0`: the app name, a hyphen, the replica index. Clean, readable, and wrong.

Two teams can each run an app called `api`, one in the `default` namespace and one in `payments`. Same name, different namespace: that's the whole point of namespaces. But `default/api` and `payments/api` both produced the instance id `api-0`, and the supervisor keys its instance map by that string. So the second deploy silently overwrote the first. Stop `payments/api` and you might stop `default/api` instead. The two apps were never actually separate; they just looked separate until they collided.

The fix is a structured identity. `InstanceIdentity` carries four parts: `namespace`, `app`, an optional `generation` (for the canary instances a blue-green deploy spins up), and the replica `ordinal`, and renders one *canonical* string:

```rust
pub struct InstanceIdentity {
    pub namespace: String,
    pub app: String,
    pub generation: Option<u64>,
    pub ordinal: u32,
}
```

`default/api` replica 0 becomes `default__api-0`; `payments/api` replica 0 becomes `payments__api-0`. They can't collide any more, because the namespace is part of the id.

Why two underscores? Because the separator has to be a character that can never appear inside a namespace or app name, or parsing the namespace back out would be ambiguous. Namespaces and app names are DNS-1123 labels: lowercase letters, digits and single hyphens only. An underscore isn't legal in a DNS label at all, so `__` is a separator no real name can forge. That matters because the app name itself can contain hyphens (`my-web-app`), so we can't just split on the first `-`. Splitting on `__` first peels off exactly the namespace, and only then do we parse the app-and-ordinal suffix.

The interesting Rust here is `Option<u64>` doing real work. In C or Go you'd reach for a sentinel (generation `-1` or `0` means "no generation") and then every reader has to remember the convention and hope nobody forgets it. Rust's `Option` makes "no generation" a distinct value the type system tracks: a steady-state instance is `None`, a canary is `Some(n)`, and a `match` on the two is exhaustive. There's no magic number to misread. The `match` in `app_suffix` is the whole distinction:

```rust
match self.generation {
    Some(generation) => format!("{}-g{generation}-{}", self.app, self.ordinal),
    None => format!("{}-{}", self.app, self.ordinal),
}
```

What about records written with the old, namespace-less ids? A restarted bun re-adopts still-live processes from their adoption records (Chapter 14 covers adoption in full), so this could have been a migration problem. It isn't, because nothing has shipped: no node in the wild carries an `api-0` record. `parse` reads only the canonical form, and adoption refuses any record whose id doesn't match the one rebuilt from its own `namespace`, `app_name` and `replica_index` fields. A round-trip test pins the canonical form so a careless edit can't quietly break it.

### Three replicas, all called frontend-0

The namespace fix made ids unique on a node. It didn't make them unique in the cluster. A user running the tour sent us their `relish status`: three frontend replicas, one per node, and every one of them `default__frontend-0`. Each node agent got its share of the app as "run one replica" and numbered its replicas from 0, the way a single node always had. The names only meant something next to a node name, which is a poor property for a name you grep logs for.

The fix moves the numbering to the one place that sees every replica: the leader. A `Placement` in council state now carries the replica's ordinal next to its node and resources, and the leader hands each node the ordinals it should run instead of a count. The interesting part is keeping those numbers stable, because a name that changes every time the scheduler thinks is worse than a name that repeats. So every scheduling pass ends with one small function, `number_placements`, and three rules: a placement the pass kept keeps its ordinal; a new placement on a node that held one before takes that one back (that's for daemon sets, which are re-placed whole when a node joins); anything else takes the lowest free ordinal. After a node loss, "lowest free" is exactly the ordinal the lost replica had, so the replacement inherits its name. On a scale-up it's the next ones up. A scale-down sorts the surviving placements by ordinal before truncating, so it retires the highest. (Chapter 20 changes that sort: replicas that serve are kept before lower ordinals that don't.)

The free-ordinal search uses a Rust idiom worth a look:

```rust
let mut free = (0u32..).filter(|ordinal| !taken.contains(ordinal));
for mut placement in unnumbered {
    placement.ordinal = free.next().unwrap_or(u32::MAX);
    placements.push(placement);
}
```

`0u32..` is a range with no end: every `u32` from 0 upwards. In Python that would be `itertools.count()`, and in Go you'd write a `for i := 0; ; i++` loop. It doesn't allocate anything, because Rust iterators are lazy: `filter` wraps the range in another iterator, and nothing runs until `next()` asks for a value. Each call walks forward just far enough to find the next ordinal not in `taken`, and the iterator remembers where it stopped, so handing out three ordinals scans the range once, not three times. The `u32` suffix on `0u32` tells the compiler the range's type; without it, the integer would default to `i32` and wouldn't compare with the `u32` ordinals in `taken`. `next()` returns an `Option`, which is `None` only when an iterator runs dry, and this one can't (there are far fewer placements than `u32` values). We still don't `unwrap()` in library code, so `unwrap_or` names a fallback rather than a panic.

The council guards the result. A `SchedulingDecision` whose placements share an ordinal is refused before it reaches the log:

```rust
let mut ordinals = std::collections::HashSet::new();
if !decision.placements.iter().all(|placement| ordinals.insert(placement.ordinal)) {
    // refuse
}
```

`HashSet::insert` returns `true` if the value was new and `false` if it was already there, so `all` doubles as a duplicate check, and stops at the first repeat. It's the same trick as Go's `if _, seen := m[k]; seen`, folded into one expression.

The node side needed the ordinals to arrive with the spec the agent deploys, and to survive a restart, because adoption compares the spec each instance was launched from against what the leader asks for now. The cheapest carrier was the spec itself: `AppSpec` grew an `ordinals: Option<Vec<u32>>` field that only the placement reconciler fills in. `None` means a standalone node, which numbers from 0 as before. Config validation refuses the field, so nobody can pick their own ordinals in a TOML file. We considered a separate field on the agent's deploy command, which keeps the user-facing type clean, but every place that persists or compares a deployed spec (adoption records, the in-place scale-up check, the reconciler's fingerprint) would then have needed to learn about it separately. The agent creates exactly the assigned ordinals, starts only the new ones when its share grows, and a rolling deploy starts `frontend-g1-2` to replace `frontend-2`, so the ordinal survives every generation.

This changed what's in the Raft log and what a placement poll returns, so it bumped both compatibility versions. Before 1.0 that's the whole migration story: an old cluster and a new binary refuse each other, and you start the cluster fresh.

## What we built

Take a step back and look at what happened in this chapter. We started with a single-node container agent and turned it into a distributed system.

We built three communication layers: gossip for wide-scale membership (Mustard, SWIM protocol), Raft for strong consensus among a small council (openraft), and a hierarchical reporting tree that keeps variable-size runtime state off the gossip mesh. We added a scheduler (Meat) that places workloads across the cluster using a four-phase pipeline. We wired everything together with real network transports and built chaos testing into the system as a first-class citizen.

Along the way, we learned about newtypes for type safety, saturating arithmetic for resource tracking, trait-based transport abstraction for testability, watch channels for broadcasting latest-value state, and the `tokio::select!` event loop pattern that holds the whole thing together.

The cluster handles the hard cases: council member departure, minority partition, worker isolation. In every case, the data plane keeps running: apps serve traffic while the control plane sorts itself out. That's the whole point of a distributed orchestrator: your workloads survive infrastructure failures.

Next up: networking. Chapter 3 gives each container its own network namespace, adds eBPF-based service discovery so containers can find each other by name, and puts an ingress proxy in front of the cluster. The nodes can talk to each other now; it's time to let the apps do the same.

If you want to dig into the code itself, the [Phase 2 Code Walkthrough](02a-code-walkthrough.md) walks through every module in the order that makes sense, highlights the critical paths, and points out where the interesting bits are.

### A checkpoint isn't a running process

The laptop restart test found a gap in deployment recovery. The reconciler loaded
its saved fingerprint and skipped an unchanged assignment, even when shutdown
had stopped every instance. The desired state survived. The workload didn't.

Before trusting that checkpoint, the reconciler now asks the local agent for
its inventory under a five-second deadline. It retains an assignment only when
its expected number of active instances survived or were adopted. Missing or
stopped instances invalidate the fingerprint so normal reconciliation deploys
them again. If inventory is unavailable, it retries without guessing. A test
covers a live adopted instance, an absent app and a stopped instance together.

### Bootstrap is allowed to fail

A fresh council used to discard the result of `initialize()`. It also logged a
failed security-state write and carried on. That could leave a live-looking
agent without the credentials its joining nodes needed.

Startup now awaits both operations and returns their errors. A ten-second
outer deadline bounds the whole bootstrap, including a stalled Raft write;
the existing shorter retry loop still handles the first election settling.
The test initialises a real in-memory council, verifies a distinctive security
serial was committed, then attempts to initialise it again. That second attempt
must return an error.

A cancellation guard covers runtime construction. If any later `?` returns
an error, dropping the guard cancels the tasks already started, including a
watcher that shuts down Raft. We disarm the guard only after assembling the
complete runtime. This is Rust's scope-based resource cleanup applied to async
startup: the guard's destructor sends cancellation; the tasks perform their
asynchronous cleanup when they receive it.

### The first boot is part of the cluster

Our first empty-cache laptop run stopped at five minutes. SSH accepted the
managed key, then took two minutes to open each session on two guests. The
journals traced the wait to `pam_systemd`, after Lima had replaced the user
manager during first boot. Rebooting recovered those VMs, and setup resumed
with its original credentials. Useful recovery behaviour. Still a failed start.

System provisioning now restarts the guest login service after Lima's built-in
user setup. This changes only the managed guest. It doesn't weaken SSH or PAM,
and it doesn't touch the host's configuration. The next empty-home run booted
three Linux nodes and passed sample HTTP in 241.75 seconds. We record the
[conditions and exclusions](../qualification/2026-09-17-laptop.md): it used local
development binaries, so downloading and verifying a signed release remains a
separate acceptance gate. One passing measurement is evidence, not a guarantee.
