# Squeezing Every Drop

Phases 1 through 11 built a complete orchestrator. It works, it's tested, it ships containers and watches them and recovers when they fall over. Phase 12 is different in character: on paper, nothing here adds a feature you can point at. Every change makes something already working use less disk, less bandwidth, or less CPU. It's the phase where you stop asking "does it work?" and start asking "what's it costing me?"

That framing turned out to be half true, and the half that's false is the chapter's recurring plot twist. Optimisation work forces you to trace real data paths end to end, and untraced paths are where the gaps hide. Chasing O(1) port lookups uncovered that port mappings were never installed at all. Making image pulls faster uncovered that cluster-pushed images couldn't be deployed on other nodes, full stop. Wiring volume snapshots uncovered that managed volumes had never mounted. Again and again, "make it faster" became "make it exist".

The sections build up in the order the work happened: log storage first (compression and query pruning), then port mapping, the registry's replication and healing, peer-to-peer image distribution, the pull-through cache, volumes and snapshots, and finally batch and build execution. Running a *million* jobs needed more than squeezing, so that story has a chapter of its own, [Chapter 17](17-a-million-jobs.md).

## Where the bytes actually are

Ketchup (Chapter 6) keeps logs in two places. There's the live path (the in-memory buffer and the `MemTable` that answers `relish logs`) and there's the Parquet on disk, written every flush, exported to S3 or GCS, and queried by `relish logs-search`. When we reach for compression, it's worth being precise about which one we're optimising, because the answer is not the obvious one.

Look at how the live query path is built (`src/ketchup/log_store.rs`):

```rust
let table = MemTable::try_new(Arc::new(log_schema()), vec![all_batches])?;
ctx.register_table("logs", Arc::new(table))?;
```

The live queries run against `MemTable`, the Arrow `RecordBatch`es held in memory. They never read the Parquet files back. So compressing those files does *nothing* for a `relish logs web` on a running cluster; that data is already in RAM. What the Parquet files feed is the *archive*: the bytes that get exported off the node and later queried with `relish logs-search` over a directory of `.parquet` files. That's the read path that matters here, and it's exactly what "archived logs" means.

Knowing that changes the design. We're not trying to speed up the hot path: it's already as fast as memory. We're trying to make the cold, archived copy cheap to store and cheap to scan.

## One change, two wins

Both optimisations live in a single place: the properties we hand to the Parquet writer. Until now, Ketchup created its writer with no properties at all:

```rust
let mut writer = ArrowWriter::try_new(file, Arc::new(log_schema()), None)?;
```

That `None` means Parquet defaults: Snappy compression, no bloom filters. We replace it with a deliberate `WriterProperties` (`src/ketchup/log_store.rs`):

```rust
fn log_writer_properties() -> WriterProperties {
    const BLOOM_FPP: f64 = 0.01;
    const BLOOM_NDV: u64 = 10_000;

    let mut builder = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::default()))
        .set_max_row_group_size(LOG_ROW_GROUP_SIZE);
    for column in ["app", "namespace"] {
        builder = builder
            .set_column_bloom_filter_enabled(column.into(), true)
            .set_column_bloom_filter_fpp(column.into(), BLOOM_FPP)
            .set_column_bloom_filter_ndv(column.into(), BLOOM_NDV);
    }
    builder.build()
}
```

Then `Some(log_writer_properties())` goes where the `None` was. That's the whole integration. Everything else (the export job that copies files, the `ListingTable` that reads them back) gets the benefit for free, because they all operate on whatever bytes the writer produced. Now let's unpack the two decisions baked into that function, because both come with a caveat the roadmap glossed over.

### ZSTD, and why Parquet is already "seekable"

The first decision is `Compression::ZSTD`. Log lines are gloriously repetitive (the same request paths, the same status codes, the same stack trace printed ten thousand times) and ZSTD eats repetition for breakfast. Against the flat text a `.log` file would hold, the compressed Parquet comes out more than five times smaller, often far more.

The roadmap called this item "zstd seekable frame compression", and the word that matters is *seekable*. The worry is real: if you gzip a 100MB log file into one blob, answering "give me the lines from 14:05 to 14:06" means decompressing the whole thing. Useless for random access.

But Parquet sidesteps this without any special framing on our part. A Parquet file is split into *row groups*, and each column chunk in each row group is compressed independently. To read one row group you decompress that group's chunks and nothing else. The format is random-access by construction; ZSTD slots in underneath per chunk. So we don't build a separate "seekable zstd" container. That would be reinventing what Parquet already does. We set the codec to ZSTD, set a modest row-group size so a query can skip to the groups it needs, and we're done. It's the same instinct as Chapter 6: reuse the engine, don't rebuild it.

```rust
const LOG_ROW_GROUP_SIZE: usize = 8192;
```

Small groups mean a time-range query touches only the groups overlapping that range. Large groups would compress slightly better but force the reader to crack open more data per match. Eight thousand rows is a reasonable middle.

### Bloom filters help equality, not `LIKE`

The second decision is bloom filters, and here the roadmap's instinct was half right in a way worth dwelling on, because the wrong version is a trap.

A bloom filter is a compact probabilistic structure that answers one question: "is value X *definitely not* here?" Parquet can attach one per column chunk, so a reader checking `WHERE app = 'web'` can ask each row group's filter "any 'web' in you?" and skip the groups that answer no. Cheap, and it never lies in the dangerous direction: a bloom filter has false positives (it occasionally says "maybe" when the answer is no) but never false negatives (it never says "no" when the answer is yes), so you can't miss data.

The roadmap asked for a bloom filter on the `line` column "to skip row groups in LIKE queries". That doesn't work, and it's important to see why. A bloom filter answers *equality*: "is the value exactly X". A log search is `WHERE line LIKE '%ERROR%'`, a *substring* match. There's no value X to look up; "ERROR" isn't a value in the column, it's a fragment of millions of distinct values. A bloom filter on `line` would be built from whole log lines and could never answer a substring question. It would cost space on every write and earn nothing.

So we put the filters where equality actually happens: `app` and `namespace`. Those are the columns `relish logs-search` and the cross-node queries filter on exactly (`WHERE app = 'web' AND namespace = 'prod'`), and there a bloom filter genuinely lets the reader skip archived row groups that hold no rows for that app. The `line` column gets no filter. Substring searches still lean on what Chapter 6 already described: columnar pruning and per-row-group min/max statistics, which is the honest set of tools for that job.

We also pin the false-positive rate. Parquet's default is 5%; we set 1% (`BLOOM_FPP`) and size the filter for up to ten thousand distinct values (`BLOOM_NDV`). For columns whose real cardinality is a handful of app names, that's a filter measured in bytes with an effective false-positive rate near zero, and it satisfies the target we test against.

One last piece: a writer that writes bloom filters is only half the story. The reader has to be told to use them. In `src/ketchup/remote_query.rs`, the archive query path turns pruning on explicitly:

```rust
let mut config = SessionConfig::new();
config.options_mut().execution.parquet.bloom_filter_on_read = true;
let ctx = SessionContext::new_with_config(config);
```

It's on by default in DataFusion, but setting it here means a future default change can't silently switch off the optimisation we built the filters for.

## Tests

All of this is pure Parquet and DataFusion (no Linux, no root, no network), so it runs under a plain `cargo test` on any machine. The tests live next to the code in `src/ketchup/log_store.rs` and split along the two wins.

**Compression.** `zstd_parquet_is_over_5x_smaller_than_raw_text` writes twenty thousand semi-realistic log lines, measures the resulting `.parquet` against the byte size of the equivalent flat text, and asserts the archive is more than five times smaller. The comparison is deliberately against *raw text*, not against an uncompressed Parquet file: Parquet already dictionary-encodes repeated strings, so comparing compressed-Parquet to uncompressed-Parquet would understate the real saving and miss the point. `zstd_archive_round_trips_through_remote_query` writes a thousand lines, flushes, and reads them all back through `query_remote` to prove ZSTD costs us no data. `time_range_random_access_across_row_groups` writes three row groups' worth of lines and asks for ten of them by timestamp, proving the per-row-group seek survives compression.

**Bloom filters.** `bloom_filters_written_on_app_and_namespace_only` opens the written file's Parquet metadata and asserts a bloom filter offset exists for `app` and `namespace` and is absent for `line` and `timestamp`: the honest design, checked. `equality_query_on_archive_returns_correct_app` confirms an `app =` query still returns exactly the right rows through the pruning read path. And `bloom_filter_false_positive_rate_under_one_percent` writes two thousand distinct values, reads the filter back, probes ten thousand values known to be absent, and asserts the observed false-positive rate stays under our 1% target, while every present value still checks true, because a bloom filter never reports a false negative.

That last test is a direct statistical measurement rather than a property-based one. Proptest is the right tool for exploring an input space; a false-positive *rate* is better pinned down by one large, fixed sample than by many small generated ones.

### What the logs work taught us

**Optimise the copy that's actually cold.** The reflex was to compress "the logs". Half a minute reading `log_store.rs` showed the live queries never touch the Parquet at all: they run on in-memory batches. Compression and bloom filters only ever pay off on the archived, exported copy. Always confirm which copy of the data your optimisation touches before you write it; the obvious target and the real one diverge more often than you'd think.

**Know what your index can actually answer.** A bloom filter on a substring-searched column is the kind of change that looks productive, passes review, ships, and quietly does nothing but cost bytes. Equality and substring are different questions, and only one of them has a cheap probabilistic answer. The honest move was to put the filter where equality lives and leave the substring case to the column scan, and to say so plainly rather than claim a speed-up we didn't get.

**Reuse beats reinventing, again.** "Seekable compression" sounded like a new container format with frame boundaries and an index. It turned out to be one line (set the codec to ZSTD) because Parquet's row groups already give random access. The whole storage layer keeps paying off the Chapter 6 decision to stand on Arrow, DataFusion, and Parquet rather than roll our own.

## One rule to map them all

The second pass moves from storage to networking. Here's what happens today when a packet arrives on a published port, say 30017. The kernel enters our `prerouting` chain and starts checking rules. `tcp dport 30001 dnat to 10.0.2.2:8080`? No. `tcp dport 30002 dnat to 10.0.2.3:8080`? No. It keeps going, one rule per container, until it hits the one that matches. Fifty containers, fifty rules, and the unlucky packet checks all of them. That's O(n) in the hot path of every inbound connection, and it's exactly the design kube-proxy got hammered for at scale.

We've already solved this shape of problem once. Chapter 3's eBPF service discovery put backend lookups in a kernel hash map: `(vip, port)` in, backend out, O(1) no matter how many services exist. nftables has the same trick built in, no eBPF required: a **named map**.

```
nft add map ip reliaburger portmap '{ type inet_service : ipv4_addr . inet_service ; }'
nft add rule ip reliaburger prerouting fib daddr type local dnat ip addr . port to tcp dport map @portmap
```

The first line declares a typed map: service port in, "address . port" pair out (the `.` builds a concatenation, nftables' way of saying tuple). The second line is the only rule the chain needs, ever. It says: if the packet is addressed to this node, take its TCP destination port, look it up in `@portmap`, and DNAT to whatever the map returns. (The "addressed to this node" part, `fib daddr type local`, came later; the end of this section explains why it matters.) Adding a container is no longer "append a rule"; it's "insert an element":

```
nft add element ip reliaburger portmap '{ 30017 : 10.0.2.5 . 8080 }'
```

One rule, one hash lookup, any number of containers. Removal gets better too, and this is the part I'm happiest about. The old code deleted a rule by running `nft -a list`, grepping the text output for the right rule, and parsing a handle number off the end of the line. Parsing the output of a CLI tool to undo your own change is a smell you learn to flinch at. With a map, deletion is `delete element ... { 30017 }`, keyed by the port we already know. No listing, no parsing, O(1).

### The Rust shape: generate argv, don't build strings

The new module (`src/grill/portmap.rs`) splits the work the same way the firewall chapter did: pure functions that *generate* commands, and a thin executor that *runs* them. The generators return `Vec<String>`, argv, not a shell string:

```rust
pub fn element_add(entry: &PortMapEntry) -> Vec<String> {
    ["add", "element", "ip", TABLE, MAP,
     &format!("{{ {} : {} . {} }}",
         entry.host_port, entry.container_ip, entry.container_port)]
    .into_iter().map(String::from).collect()
}
```

Why argv? Look at that last element: `{ 30017 : 10.0.2.5 . 8080 }`. In a shell, braces and spaces mean quoting, and quoting means the bug where your test passes and production breaks because something interpolated differently. Passed as a single argv element via `Command::args`, there is no shell and nothing to quote: `nft` receives the block exactly as we built it and joins the arguments itself. (Also note `{{` and `}}` in the `format!` string: that's how you write a literal brace, since `{}` is the placeholder syntax.)

Execution goes behind a trait, and this one introduces a Rust feature we haven't needed before:

```rust
pub trait NftExecutor: Send + Sync {
    fn run(&self, args: &[String])
    -> impl std::future::Future<Output = Result<(), String>> + Send;
}
```

If you're coming from Go: this is an interface with one method, except the method is async. Rust makes you say that explicitly: an async method really returns a future, and `impl Future<...> + Send` declares "some future type, and it's safe to move across threads" without naming the type. The payoff is the same as in Go: production code plugs in `NftCommandExecutor` (which shells out to `nft`), and the tests plug in a `RecordingExecutor` that appends every argv to a list and can be scripted to fail on the nth call. All the interesting logic becomes testable on a Mac with no nftables in sight.

And there is interesting logic, because batches can fail halfway. A container spec can publish several ports; if the second `add element` fails, we don't want the first one lingering as a half-applied mapping. `PortMapSet::apply` tracks what it added and rolls back on error:

```rust
if let Err(reason) = executor.run(&element_add(entry)).await {
    for port in &added_this_call {
        let _ = executor.run(&element_delete(*port)).await;
        self.applied.remove(port);
    }
    return Err(PortMapError::ApplyFailed { ... });
}
```

The same struct makes repeated applies *incremental*: a port that's already mapped is skipped, so re-registering a container's mappings after an agent restart doesn't error on duplicates. Both behaviours have direct unit tests (`apply_rolls_back_on_mid_batch_failure` asserts the exact argv sequence including the rollback delete; `apply_is_incremental` asserts the overlap is skipped), and they run everywhere precisely because the executor is a recording mock.

One design note: `PortMapError` is its own small error enum rather than reusing the netns module's `NetnsError`. Not for purity, for portability. The netns module is `#[cfg(target_os = "linux")]`, and tying portmap to it would have dragged the whole module (tests included) into Linux-only territory. A two-variant enum was the cheaper way to keep the logic testable on every platform. The Linux boundary wraps it at the call site.

### The switchover, and the surprise underneath it

Flipping `netns.rs` over was supposed to be mechanical: `ensure_nft_table` grows the map and the single lookup rule, `add_port_mapping` becomes an `add element`, teardown becomes `delete element`, and the forty lines of handle-parsing removal code get deleted with some satisfaction. All of that happened. But while tracing the call sites, a question wouldn't go away: who actually *calls* `add_port_mapping`?

The answer was: nobody. One integration test. The production runc path sets up the network namespace and the veth pair, but the DNAT rule that makes an allocated host port reach the container was never installed by any deploy. The whole per-rule mechanism we came to optimise was a well-tested library with no caller, the same trap we'll hit again with volumes later in this chapter, and the single most consistent lesson of the July review. An optimisation pass turned into a wiring fix. (A postscript: once runc grew its own command executor, the plain `add_port_mapping` wrapper lost even that test as a caller. We deleted it, and the test now calls `add_port_mapping_with_commands` directly.)

So how do you get the port pair to where the network is created? The supervisor allocates the host port; the app spec declares the container port; runc creates the netns. Rather than threading a new method through the agent's four start paths, the pair rides along on data that already makes the journey, the OCI spec:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    pub host_port: u16,
    pub container_port: u16,
}

// on OciSpec:
#[serde(default, skip_serializing_if = "Option::is_none")]
pub port_mapping: Option<PortMapping>,
```

`generate_oci_spec` already receives the allocated host port (it uses it for mounts), so populating the field is a `zip` of two `Option`s. RuncGrill installs the element right where it creates the namespace, stores the handle, and tears it down when the container dies or is deleted. OCI specs are persisted in instance records for Phase 14's self-upgrade adoption, so the field has to round-trip. `skip_serializing_if` leaves a `None` out of the JSON entirely, and `#[serde(default)]` turns that absence back into `None` on the way in. A test round-trips both a mapping and its absence.

Adoption has one more wrinkle worth savouring: when bun restarts under a self-upgrade, the containers keep running, and the kernel keeps their map elements. Nothing needs re-adding. But the *handle* (the Rust value whose shutdown deletes the element) died with the old process. So adoption rebuilds just the handle from the record, touching nftables not at all. Kernel state and process state have different lifetimes, and the adopt path is where you feel it.

One smaller note from the switchover. `ensure_nft_table` lists the chain once before adding the map rule, and that listing gave us a guard for free: it turns out `nft add rule` happily appends duplicates, so the masquerade rule had been quietly duplicating on every port mapping since Phase 3. Probing before adding fixed that too. (We don't sweep per-port rules left by the old scheme. Nothing has shipped, so no node in the wild carries them.)

And the C4 rule still stands: everything here lives in the `reliaburger` table, and nothing touches `reliaburger_fw`. The perimeter firewall reconcile deletes *its own* table wholesale; the day those two tables were one, a firewall refresh silently wiped every container's NAT. The guard test that keeps them separate stays green.

What the map deliberately doesn't fix: DNAT in `prerouting` only rewrites traffic *arriving at the node from outside*. A connection made from the node itself (or from a local container) to `container_ip:host_port` never traverses prerouting, and the cross-node story for container IPs is part of a bigger, known control-plane gap tracked in the July discrepancy register. This section made published ports genuinely reachable from outside the node, in O(1). It did not redesign the dataplane. And saying which is which out loud is half the value of a register like that.

### Whose port is it?

The first version of the map rule matched on the destination port alone. Read it again: `dnat ip addr . port to tcp dport map @portmap`. Nothing in it asks *which address* the packet was going to.

That's fine for a packet arriving from outside, which can only be addressed to this node. But prerouting also sees every packet a local container sends on its way out. Host ports are allocated per node, at random, so node A's 21000 and node B's 21000 belong to different apps. When a container on A called a service whose backend was `B_ip:21000`, the packet entered A's prerouting, matched port 21000 and was rewritten to A's *own* local container on that port. The same went for anything outside the cluster that happened to sit on a port in the range: a container's connection to a MongoDB on 27017 would land on whatever local app held 27017.

The fix is four words in the rule: `fib daddr type local`. `fib` asks the kernel's routing table (the forwarding information base) about the packet, and `daddr type local` is true only when the destination is one of this node's own addresses. Everything else leaves the node as sent. The rule's argv test pins the new text, and a namespace test in `tests/owned_network.rs` builds a node, a container and a peer that listens on the same port number, then checks that the container's call reaches the peer and not itself.

One wrinkle: the kernel keeps nftables state across a Bun upgrade, so an upgraded node could still hold the old rule. The probe that guards `add rule` against duplicates now checks for the current rule exactly, via `portmap::prerouting_is_current`, and if the chain holds anything else it flushes the chain and writes the rule again. The chain holds nothing but this one rule and the elements live in the map, so the flush loses no mapping.

The flush and the add go to nft as one command line, `flush chain ip reliaburger prerouting ; add rule …`, and that detail matters. nft applies everything in one invocation as a single transaction. Run them as two invocations and there's a moment when the chain is empty, and a failed add leaves it empty for good: every published port on the node stops answering until the next setup. With one transaction, the kernel sees either the old rule or the new one, never neither. Since 0.4.1 the probe itself is gone: every setup flushes both chains and writes their one rule each in a single transaction, so there's no listing to read first and no duplicate to guard against ([#2621](https://github.com/reliaburger/reliaburger/issues/2621)). `prerouting_is_current` stays, for the test that reads the kernel's own listing back.

## Deleting data without losing it

Before this chapter's peer-to-peer downloads can exist, the registry needs three things it didn't have at the end of Phase 5: a catalogue every node agrees on, more than one copy of each image, and a garbage collector that can't destroy the last copy. All three landed with the big wiring pass, and the design that shipped differs from what we'd sketched in ways worth studying. This section describes what's actually in the tree, then hardens its weakest part.

### The catalogue lives in Raft; the blobs don't

The split is the whole design. An image is two very different kinds of data. The *manifest* (which layers, which tags, who holds them) is tiny, changes rarely, and everyone must agree on it: that's a Raft value. The *blobs* are big, immutable, and self-verifying (their name is their SHA-256): those stay on local disk, because pushing gigabytes through a consensus log would be absurd, and because a corrupted blob can't lie about itself anyway.

So a push stores blobs locally and then calls one function (`src/pickle/api.rs`):

```rust
// record_commit: apply locally, persist, propose.
state.catalog.write().await.apply_manifest_commit(&commit);
if let Some(path) = &state.persist_path {
    // catalog.json — survives restarts even without a cluster
}
if let Some(council) = &state.council {
    let _ = council.write(RaftRequest::ManifestCommit(commit)).await;
}
```

Standalone nodes get a JSON file; clustered nodes get consensus; the code path is the same either way, with `Option` as the seam. The commit records `holder_nodes = {this node}`, one copy, honestly labelled.

### Replication is a loop, not a promise

The original design said a push replicates to N peers *synchronously* before returning success. What shipped is asynchronous: the push returns once the local copy is durable, and a leader-side loop finds under-replicated manifests and fixes them. (The whitepaper still describes the synchronous version; that's discrepancy D11 in the July register, and reconciling the docs is separate work. The book describes reality.)

Is async worse? It trades a durability promise for availability: a push succeeds even when every peer is down, and the system converges later. For a cluster whose images are also sitting in a git-driven build pipeline, that's the right trade, but it makes the *heal loop* the load-bearing component, which is why it deserved better than the version that shipped. Three gaps:

1. It processed manifests in catalogue order, so the image one failure away from loss waited behind twenty that were merely one copy short of policy.
2. It healed at most... whatever it could reach that tick, with no cap: a fresh empty node joining a full cluster would trigger replication of *everything* at once.
3. It only replicated manifests the leader itself fully held. An image pushed to a worker node never gained a second copy. Ever.

And a fourth, quieter problem: the whole loop was an inline closure in `main()`, which is why none of the above had a failing test to its name. You can't test what you can't call. So the fix starts with extraction: the tick body becomes `pickle::replication::heal_tick(...)`, a function taking the catalogue, the blob store, the peer list, and returning the holder updates to propose to Raft. `main()` keeps the schedule, the leadership check, and the proposing; the logic becomes something an integration test can call with two in-process registries.

The gaps then close almost mechanically. `plan_heal` sorts candidates by ascending holder count (**rarest first**, the same instinct BitTorrent uses, because the copy count *is* the risk ranking) and truncates to ten per tick, so catching up is a controlled drip rather than a storm. And the leader learns to **pull before it pushes**:

```rust
// Pull-first: become a holder before replicating onward.
if !digests.iter().all(|d| store.has_blob(d)) {
    pull_manifest_layers(&digests, &manifest.repository, catalog,
                         peers, store, client, timeout).await?;
}
```

If the image lives only on a worker, the leader fetches it, records *itself* as a holder, and carries on. Images pushed anywhere now converge to redundancy. The integration test for the roadmap's "under-replicated image auto-heals when a new node joins" is finally writable, and written.

One operational trap surfaced while wiring this: the registry binds to `127.0.0.1` by default, which is exactly right for a laptop and silently fatal for a cluster: every peer addresses you as `http://<your-ip>:<registry-port>`, connects to nothing, and the heal loop logs failures forever. Bun now warns loudly at startup in cluster mode. The warning also says why we don't just flip the default: the registry speaks plain HTTP with no authentication yet, so a wider bind belongs behind the perimeter firewall's cluster-node allowlist.

### Two-phase GC, or: the check-then-act bug across machines

Garbage collection is where "delete unused blobs" meets "never delete the last copy", and the naive version has a beautiful failure mode. Say an image has two copies, on nodes A and B, and both nodes run GC at the same moment. Each checks the catalogue: "two holders, safe to drop mine." Both delete. Zero copies. Each node behaved correctly against the state it read; the *interleaving* destroyed the data. C programmers know this as TOCTOU (time-of-check-to-time-of-use) and adding machines just gives the race more room.

Locks fix this on one machine. Across machines, the shipped design routes the *decision* through the one place that already serialises decisions: the Raft state machine. GC becomes two-phase. A node *nominates*: `gc_candidates` builds the list of blobs it wants to drop, protecting tagged manifests, active deployments, sole copies, and anything younger than an hour (a mid-push blob has no holders yet and looks exactly like garbage), and proposes a `GcReport`. The state machine, applying reports one at a time in log order, is the *approver*, and its rule is one line of arithmetic: a removal that would leave a layer with zero holders is refused. In the A/B race, both reports enter the log; whichever applies second finds one holder left and keeps it. Only after commit does a node physically delete what was approved.

Notice what did *not* need to change: the nodes still check first and act later. The race is still there. It's just that the "act" now passes through a total order, and the invariant is enforced at the single point where the order exists. That's the general shape of the fix for any distributed TOCTOU, and it's worth keeping in your pocket.

### Tests

The heal logic, being a plain function now, gets both kinds of coverage. Unit tests drive `plan_heal` against a fabricated catalogue: `audit_orders_rarest_first` (one-copy heals before two-copies; at-redundancy doesn't appear), `plan_heal_caps_work_per_tick`, `plan_heal_empty_when_redundancy_met`. Integration tests in `tests/suite/pickle_cluster.rs` run real registries on ephemeral ports: `heal_tick_replicates_to_new_peer` is the roadmap's auto-heal scenario end to end (push to node 1, node 2 appears, one tick, both hold everything and the proposed update says so); `heal_tick_pulls_missing_layers_first` proves the leader-pull path (image only on node 2; after one tick the leader holds it locally and the update records `{1, 2}`); `heal_tick_respects_per_tick_cap` pushes three images and asserts a cap of one heals exactly one.

A small fixture lesson from that last test: the shared push helper used constant layer bytes, so three "different" images shared every digest, and therefore one manifest. Content-addressed storage makes "distinct test data" something you must *construct*, not assume. The helper now varies layer content by repository name.

## Rarest first, like BitTorrent

With the catalogue in Raft and the heal loop keeping copies honest, we can finally make *pulls* fast: when a node needs an image, it should fetch layers from several peers at once instead of trickling them one at a time from whoever answers first. The interesting part isn't the downloading; it's deciding *which layer comes from which peer*, and that decision is a pure function.

```rust
pub fn plan_downloads(
    needed: &[Digest],
    local: &HashSet<Digest>,
    catalog: &ManifestCatalog,
    peers: &[Peer],
    self_node: u64,
) -> DownloadPlan
```

No I/O, no clock, no network. Everything the planner needs (who holds what) is already in the catalogue that Raft delivered. That's a deliberate design habit from earlier chapters: squeeze the decision-making into pure functions and leave thin I/O shells around them, because a pure function can be tested ten thousand times a second against inputs you'd never think to construct by hand. We'll cash that cheque below.

The plan applies four rules. **Dedup**: a digest listed twice (a config blob doubling as a layer) is fetched once. **Skip local**: anything already in the blob store is excluded. **Rarest first**: layers are ordered by ascending holder count. **Balance**: each layer goes to the holding peer with the fewest assignments so far, ties broken by node id so plans are deterministic.

Why rarest first, for a *download*? It sounds like a replication concern. The answer is what happens when ten nodes pull the same new image simultaneously. A rolling deploy does exactly this. Every completed fetch makes the fetching node a potential source for that layer. If everyone grabs the widely-held layers first, the layer with one copy stays at one copy while its sole holder gets hammered last, by everyone at once. If everyone grabs the scarce layers first, the scarce layers multiply fastest and the swarm feeds itself. BitTorrent figured this out twenty years ago; the copy count *is* the priority.

Layers that no reachable peer holds land in a separate `unavailable` list rather than an error: the caller decides whether to fall back to an external registry (the pull-through cache, next section) or fail honestly.

### Properties, not examples

The example-based tests cover the four rules directly (`plan_orders_rarest_first`, `plan_balances_across_sources`, `plan_dedups_digests`, `plan_skips_local_layers`). But a planner's failure modes live in topologies nobody writes by hand: seven peers, thirty layers, holder sets that overlap in awkward ways. That's proptest territory, and if you know Python's Hypothesis or Go's rapid, it's the same idea: describe the *shape* of valid inputs, let the framework generate hundreds of instances, and assert things that must hold for all of them.

```rust
fn arbitrary_topology() -> impl Strategy<Value = (Vec<Vec<u64>>, u64)> {
    (1u64..=8).prop_flat_map(|n_peers| {
        (
            proptest::collection::vec(
                proptest::collection::btree_set(1u64..=n_peers, 0..=n_peers as usize)
                    .prop_map(|s| s.into_iter().collect::<Vec<u64>>()),
                1..40,
            ),
            Just(n_peers),
        )
    })
}
```

A `Strategy` is a recipe for generating values: here "pick a peer count, then generate up to forty layers, each held by a random subset of those peers". `prop_flat_map` is how one generated value (the peer count) constrains the next (the subsets). When a property fails, proptest *shrinks*: it re-runs with progressively smaller inputs until it finds the minimal failing case, which is usually so small you can see the bug by staring at it.

Two properties hold for arbitrary topologies: every layer with at least one live holder is assigned exactly once (and holderless layers all land in `unavailable`), and no layer is ever assigned to a peer that doesn't hold it. The third (the balance bound) taught us something during writing. The draft property said "no peer gets more than ⌈layers/peers⌉ + 1". Generate freely and that's simply false: if one peer is the *sole holder* of ten layers, it must serve all ten, and no assignment strategy can help. The bound only holds when layers share the same holder set, so that's what the test generates: a uniform topology, where greedy least-loaded provably stays within ⌈n/k⌉. Property-based testing is good at this: it doesn't just check your code, it audits your *claims*, and it found the false one before a reviewer had to.

The parallel executor that runs these plans (bounded concurrency, retry against an alternate holder) is the next section, where the planner meets the wire.

### The executor: a JoinSet with a window

Running the plan is a classic bounded-concurrency loop, and it introduces `tokio::task::JoinSet`, the structured way to run a family of tasks. If you know Go's `errgroup` or Python's `asyncio.gather`, a `JoinSet` is the same social contract with one addition: tasks are *owned* by the set, so dropping it cancels everything still running. No leaked downloads.

```rust
loop {
    // Keep the window full, then wait for one completion.
    while in_flight.len() < concurrency {
        let Some(fetch) = queue.next() else { break };
        let store = Arc::clone(store);
        let client = client.clone();
        in_flight.spawn(async move { /* pull one layer */ });
    }
    let Some(joined) = in_flight.join_next().await else { break };
    // record success or push (digest, failed_peer) for the retry pass
}
```

Why a window (default four, `[images] p2p_concurrency`) instead of spawning everything? Backpressure. Fifty layers fired at two peers simultaneously is a self-inflicted denial of service; four in flight keeps the pipes full without the stampede. Note also what gets cloned into each task: an `Arc` of the blob store and a `reqwest::Client` (which is itself an `Arc` around a connection pool internally). Channels and tasks take ownership; cloning handles across that boundary is the normal cost of doing business, not a smell.

Failures don't abort the window; they accumulate, and a sequential retry pass afterwards tries each failed digest against its *other* holders. A digest that exhausts every holder fails the whole pull, which brings us to the most important line of the wiring.

### The seam, and the bug it turned out to fix

Where does the cluster path plug into the runtime? Inside `ImageStore::pull_and_unpack`, *before* the external registry client is built. The store gets an optional `ClusterImageSource` (a one-method trait implemented over the Pickle catalogue + planner + executor) and consults it first. Catalogue hit: layers arrive P2P, unpack, done. Miss: the existing external path runs untouched.

Except this "optimisation" turned out to be a correctness fix. Look at the external client's configuration:

```rust
let client_config = oci_client::client::ClientConfig {
    protocol: oci_client::client::ClientProtocol::Https,
    ..Default::default()
};
```

HTTPS only. Pickle registries speak plain HTTP inside the cluster. Which means an image pushed to the cluster registry *could not be deployed on any other node at all*: the pull had no path that could reach it. The P2P seam isn't making cluster deploys faster; it's making them exist. That's the second time this phase an optimisation task has flushed out a wiring hole (the port-mapping DNAT was the first), and it's worth pausing on why: optimisation work forces you to trace the *actual* data path end to end, and untraced paths are where the gaps hide.

One rule at the seam matters more than the rest. If the catalogue *knows* the image but its layers are unreachable, the pull **fails**: it must not fall through to the external path. `web:v1` in the cluster catalogue and `web:v1` on Docker Hub are different images that happen to share a name; silently substituting one for the other is how you deploy someone else's code. Errors are for when the truth is unavailable, not an excuse to guess.

Two mechanical notes. Name matching: parsing normalises `web:v1` to `docker.io/library/web:v1`, but the catalogue stores whatever the pusher put in the URL path (`web`), so the seam tries the bare name first, then the normalised one (`cluster_candidates`, unit-tested). Injection: the runtime is selected long before the registry or catalogue exist, so the source is installed *late* through a `OnceLock` slot shared by `ImageStore` clones: set once at startup, lock-free reads on every pull, and the standalone binary simply never sets it.

### Testing it, and a lesson about debug-mode crypto

The integration tests run two or three real registries on ephemeral ports: the roadmap's 100 MB five-layer pull lands in under five seconds with all blobs local; a plan against two holders provably uses both; a fetch whose planned peer is dead (a bound-then-dropped port) recovers via the alternate holder; a catalogue image with no reachable holder fails loudly; a catalogue miss returns `None` for the fall-through.

The 100 MB test failed on its first run, at 6.5 seconds, all of it CPU. Content-addressed storage verifies a SHA-256 on every write, and unoptimised debug-build SHA-256 crawls at roughly 30 MB/s; hashing dominated a localhost transfer several times over. The fix is a Cargo trick worth knowing: per-package profile overrides.

```toml
[profile.test.package.sha2]
opt-level = 3
```

Just the hash crates get compiled with optimisations; everything else keeps fast debug builds. The suite got faster across the board: every blob test was quietly paying the same tax.

## Caching other people's registries

A ten-node cluster deploying `redis:7` pulls the same 40 MB from Docker Hub ten times. That's rude to Docker Hub (which rate-limits you for it), slow for you, and pointless: the P2P machinery we just built can fan an image across the cluster from a single copy. The missing piece is getting that single copy *into* Pickle transparently: a pull-through cache. First external pull fetches from upstream and commits to the catalogue under `cache/<host>/<repo>`; every later pull anywhere in the cluster is a catalogue hit served peer-to-peer.

The entire difficulty of a pull-through cache is one fact: **tags move**. `redis:7` today and `redis:7` next month are different images under the same name. Cache it forever and you serve stale software; recheck it on every pull and you've rebuilt the rate-limit problem you came to solve. The middle path is a recheck window (`[images] cache_recheck_secs`, default an hour), and the state machine is small enough to be one pure function:

```rust
pub enum CacheState { Miss, Fresh, Stale(Digest) }

pub fn decide(catalog, cached_repo, tag, now, recheck) -> CacheState
```

`Miss` → fetch everything. `Fresh` (committed less than an hour ago) → serve the cache, touch nothing. `Stale` → the cheap move: a HEAD request for the manifest digest (a few hundred bytes) and compare with what we cached. Same digest: the tag hasn't moved, it's a `Hit`. New digest: `Refetch`. Note what `decide` takes: `now` is a *parameter*, not a call to the system clock. Time is an input like any other, which is why every path of this logic tests deterministically: no sleeps, no flaky windows.

The network side hides behind a three-method trait (`head_manifest_digest`, `fetch_manifest`, `fetch_blob`) with two implementations from day one. `OciUpstream` wraps the `oci-client` crate (called `oci-distribution` until 0.2.2) we already ship (with an `insecure_http` constructor so integration tests can point it at an in-process registry). The test mock scripts digests and *counts calls* with an `AtomicUsize`, which is how you prove statements like "a stale check makes exactly one HEAD and zero blob fetches", the pattern for testing internet-facing code with no internet.

Credentials follow the same resolve-at-startup shape as everything else in Sesame's orbit: `[images] external_registries` lists hosts with a username and a *secret name*; resolution maps names to plaintext through an injected lookup, and anything unresolvable degrades to anonymous access rather than failing the boot. Anonymous is what public registries want anyway.

### The fill path

The wiring slots into the seam we built for P2P: `pull_and_unpack` tries the cluster candidates first, and when those miss it asks the source's second method, `fetch_pull_through`. The failure semantics deliberately differ between the two. A cluster image that can't be materialised is a hard error: falling back would fetch a *different* image under the same name. A pull-through failure falls through to a direct external pull, because the identity upstream is the same either way; degrading is safe and gets logged.

Inside, the fill is the read-through shape every cache tutorial draws, with two guards worth naming. First, concurrent misses: a deploy of ten replicas lands ten pulls of the same new image at once, and without care they all download it from upstream. A `tokio::sync::Mutex` serialises fills, and — the part people forget — the winner's followers *re-check the cache after acquiring the lock*, because the image they were queueing to fetch is usually there by the time they hold it. One lock for all images, not per-image locks: the simplest correct thing, and contention is a deploy-time blip.

Second, the degradation rule. A stale entry whose upstream HEAD *fails* (registry down, rate-limited, DNS broken) serves the stale copy rather than failing the deploy. Availability over freshness, stated in the code, not buried in an error path.

Cached images are unsigned: they're upstream content, and we were never in a position to sign them. Under `require_signatures` they must still deploy, and it turns out the exemption needs no code at all: the scheduler's manifest lookup strips an image reference to its last path segment, which can never match a `cache/<host>/<repo>` repository. An exemption by construction is still a policy, though, so a test pins it (`check_image_schedulable_exempts_pull_through_cache`), the difference between "it happens to work" and "it's guaranteed to keep working". Upstream trust (digest pinning, verifying upstream cosign signatures) is future work, and the code says so.

### What the integration test flushed out

The headline test stands up an in-process registry as the "upstream" with a request counter, fills the cache from node A, copies the catalogue to node B (hand-simulating Raft), and pulls from B with A as the peer, asserting the counter *doesn't move*. First pull caches, second pull is served entirely by the cluster. Two more tests cover the switches: `pull_through = false` is a clean fall-through, and a stale cache with a dead upstream serves stale.

The first run failed, and the failure was a gift: multi-segment repository names. Real OCI names contain slashes (`library/nginx`, and our own `cache/<host>/<repo>` always does), but the registry's axum routes match `/v2/{name}/...` with a *single* path segment, so peer blob transfers for cached images 404'd on routing before any handler ran. The fix leans on content addressing: blob endpoints ignore the name entirely (a blob is its digest), so peer transfer URLs simply flatten the name (`cache/docker.io/library/redis` → one segment) and nothing round-trips through the flattened form: manifests travel via Raft, never over these URLs. Full multi-segment routing in the registry API is real future work; this is the honest minimum that makes the cache correct today.

## Volumes that actually mount

This section is short and slightly embarrassing, which is exactly why it's in the book. Since Phase 1, Reliaburger has had a `VolumeManager`: it creates a managed volume's host directory, and on Linux it can wrap it in a size-enforced loop-mounted ext4 filesystem. Well-designed, unit-tested. The July review found it had **no callers**. The OCI spec generator computed the bind-mount *paths* for managed volumes, runc dutifully tried to mount them, and failed with ENOENT, because nothing had ever created the directories. Every containerised app with a managed volume had been failing to start, forever, while eight unit tests passed.

The fix is a dozen lines in the agent's startup path: before the OCI spec is generated, filter the app's volumes to the managed ones (no explicit `source`; host-path volumes are the operator's own business), and run `create_managed_volume` for each inside `spawn_blocking` (it does filesystem work and, on Linux, shells out to `fallocate`/`mkfs`/`mount`). Failure fails the deploy closed: a container without its volume shouldn't limp up and write data into an unmounted path. And the `[storage] volumes` config key, parsed-but-ignored until now, finally reaches the agent instead of a hardcoded default.

The deliberate *non*-feature deserves more words than the feature. Volumes are **never deleted on Stop**. It's tempting: create on start, delete on stop, symmetric and tidy. But look at who sends Stop: users, yes, and also the placements reconciler every time an assignment moves between nodes during a routine rebalance, and the self-upgrade machinery around a binary swap. Delete-on-stop turns "the scheduler moved your database replica" into "the scheduler deleted your database". Orphaned volume trees are the cost, an explicit `relish volume rm` (future work) is the answer, and the asymmetry is the point: creating data automatically is safe, destroying it automatically is not.

What actually catches a library-not-wired bug? Not more unit tests of the library. The new tests drive the *agent*: deploy a config with a managed volume through the real command channel and assert the host directory exists afterwards; deploy a host-path volume and assert nothing appeared under the managed root. The test that would have caught M21 on day one is the one that starts from the user's artefact (the config file) and checks the world, not the code.

## Quotas without loop devices

How do you give a directory a size limit? Filesystems don't do that: a directory is just a namespace. The loop-mount trick from Phase 1 answers by making the directory *its own filesystem*: `fallocate` a sparse 10 GiB file, `mkfs.ext4` it, `mount -o loop` it over the directory. Writes past the limit fail with ENOSPC because the filesystem is genuinely full. It works, and it's clunky: three shelled commands, a `.img` file to manage, a mount to remember to unmount, and a filesystem-in-a-file's overhead.

Btrfs makes the whole trick unnecessary, because Btrfs directories *can* be filesystems, almost. A **subvolume** looks like a directory, costs nothing to create, and is independently snapshottable; a **qgroup limit** bounds how much data it can reference. Volume creation becomes `btrfs subvolume create` plus `btrfs qgroup limit 10485760 <path>`: no image file, no mkfs, no mount table entry. Writes past the limit fail with EDQUOT instead of ENOSPC; same kernel-level enforcement, cleaner mechanics.

The code follows the pattern this chapter keeps using: pure argv generators and one pure decision function, with a thin Linux shell layer. The decision is a three-bool truth table (is the volumes directory on Btrfs, are we Linux root, is there a size limit) and Btrfs wins *even without a size limit*, because only subvolumes can be snapshotted and the next section needs that. `is_btrfs` asks the kernel directly: `statfs` returns a filesystem type id, and `0x9123_683E` is Btrfs's magic number. That's the nix crate wrapping a syscall, the first time this book has read a filesystem's identity rather than its contents.

Which backend a volume got matters later: a loop mount must be unmounted, a subvolume needs `btrfs subvolume delete`, and `rm -rf` is wrong for both, so creation records it in a sidecar file *next to* the volume (inside it would leak a stray file into the container's mount). The sidecar bought an unplanned fix: creation is now **idempotent**. Instance restarts re-drive the startup path, so `create_managed_volume` runs again on every restart, and until now a restarted sized volume would loop-mount *again*, stacking mounts on each restart. Sidecar present → already provisioned → return. The bug predates this phase; the refactor surfaced it.

Two test notes. The quota integration test provisions its *own* filesystem (`truncate` a 1 GiB file, `mkfs.btrfs`, loop-mount it in a tempdir), so it assumes nothing about the host's disks, runs under the Lima gate (`RELIABURGER_BTRFS_TESTS=1`), and asserts an 11 MiB write into a 10 MiB volume fails at write *or* sync (Btrfs buffers; enforcement can arrive at either point; check both or flake). And the backend decision function briefly had swapped test arguments: three positional `bool`s in a row is an API that invites exactly that; the truth-table tests caught it before it shipped, which is their whole job.

## Point-in-time for free

Here's the payoff for insisting on subvolumes in the last section. A Btrfs snapshot is not a copy: it's a new subvolume whose metadata points at the same extents as the original, created in constant time regardless of size. Copy-on-write does the rest: as the live volume changes, only the changed blocks diverge. A 50 GiB database snapshots instantly and costs only what subsequently changes. That's why "snapshot" was never going to mean `cp -r` here, and why the non-Btrfs answer is a loud `UnsupportedFilesystem` error rather than a fallback: an rsync masquerading as a snapshot is slow, inconsistent under writes, and teaches operators the wrong expectations. Honest error beats fake feature.

The mechanics are two argv builders away. Create is `btrfs subvolume snapshot -r <live> <dest>`, `-r` for read-only, because a backup you can accidentally write to isn't a backup. Restore is the same command in reverse *without* `-r` (the restored volume must be writable), preceded by `btrfs subvolume delete` of the live volume. Snapshots live under `{volumes_dir}/.snapshots/{ns}/{app}/{volume-slug}/{name}` with a `meta.json` beside each; names default to unix seconds from an injected clock (tests pass a fixed time, so naming is deterministic, no wall-clock in test assertions, ever).

Restore's precondition does not belong to the filesystem layer. Swapping a subvolume under a running container corrupts the workload's view of its own data, so *the agent* (the thing that knows what's running) refuses to restore while any instance of the app is non-terminal, with a 409 at the API. The guard fires before any filesystem check, which has a pleasant testing consequence: the refusal tests on macOS with the mock runtime, no Btrfs required. Layering by knowledge: the snapshot manager knows filesystems, the agent knows workloads.

One design choice worth defending: `snapshot create` with no `--volume` snapshots *every* provisioned volume of the app, discovered from the E1 sidecars on disk, not from the app's spec. The filesystem is the source of truth, which means you can snapshot (and restore) an app that's stopped, deleted from config, or mid-migration. The API is four routes under `/v1/snapshots/`, the CLI is `relish snapshot create|list|restore|delete`, and the roadmap's acceptance test runs verbatim on the Lima loopback-btrfs rig: write `v1`, snapshot, overwrite with garbage, restore, read `v1` back.

### Scheduled sweeps, and the checkpoint that is also the retry policy

Manual snapshots are for the moment before a risky migration; backups are a *schedule*. The scheduler here is deliberately boring: `[storage.snapshots] interval_secs` drives a `tokio::time::interval` loop, the same house pattern as every other background worker in Bun. The roadmap said "cron", and we considered a real cron-expression parser, and rejected it, because it drags in a date-time stack for expressiveness nobody asked for by name. An interval loop satisfies "snapshots happen on a schedule"; if someone ever needs "3 a.m. on Sundays", that's the day the dependency earns its place. Write the trade-off down and move on.

The loop's tick is a plain async function taking the volumes directory, the retention count, an optional uploader, and (as always) `now` as a parameter. Three phases. *Snapshot* every provisioned volume (discovered from sidecars). *Prune* to the newest `retain` per volume, the plan for which is a pure function, tested with fabricated metadata. *Upload* anything not yet shipped: tar + gzip the snapshot directory on a `spawn_blocking` thread (compression is CPU work; the runtime's threads are for I/O), then `put` it through `object_store`, one trait over `file://`, `s3://`, and `gs://`, which is why the integration test can prove the whole upload path against a tempdir URL and the production S3 path differs only in configuration.

The nicest design element is the smallest: each snapshot's metadata has an `uploaded: bool`, flipped after a successful put. That single flag is simultaneously the **checkpoint** (a sweep never re-ships what's shipped, asserted by running the sweep twice and counting), the **retry policy** (a failed upload leaves it false, so next tick tries again, no retry queue, no backoff state machine), and the **audit trail** (`relish snapshot list` shows an UPLOADED column). When one bit of state can serve three masters, the design is probably right.

Failures accumulate into the tick's report rather than aborting it (one app's broken volume must not stop another app's backup), and the tests exercise exactly that: a sweep over unsnapshotable volumes (every macOS dev machine) reports errors and carries on.

### Whose volume is it?

A static review of the 0.1.0 release found the hole in all this. The API checked the token against the route (`POST /v1/snapshots/a/web` needs a Deployer allowed to touch `a/web`) and then handed the JSON body straight to the snapshot manager. The manager stripped a leading `/` from `volume` and joined the rest under the app's directory. So a token scoped to `a/web` could send `{"volume": "/../../b/db/data"}` and snapshot `b/db`'s volume. Worse, a later restore of that snapshot would swap `b/db`'s live data, and the "is the app running?" guard only looked at `a/web`. The custom `name` was no better: `Path::join` with an absolute path *replaces* the base (a Python `os.path.join` habit that Rust shares), so `"name": "/anywhere"` put a root-owned subvolume wherever the caller liked.

Path joining is where traversal bugs live, and the fix is not to sanitise the string harder. It's to stop building paths from request text at all. The volume a request names is now *looked up*, not joined. `resolve_volume` normalises the requested mount path, compares it with the app's inventory (`VolumeManager::provisioned_volumes`, rebuilt from the sidecars on disk), and returns the inventory's copy of the string. User input chooses *which* of the app's volumes; it never becomes part of a path. The normaliser walks `Path::components()`, an iterator over an enum with variants for the root, `.`, `..` and plain names, and a `match` refuses anything but `RootDir` and `Normal`. One wrinkle: `components()` quietly drops a `.` in the middle of a path, so `/./data` would sneak through as `/data`. The check reads the raw text for that case too.

Names get an allowlist rather than a blocklist: 1 to 128 bytes from `[A-Za-z0-9._-]`, not starting with a dot. That's a single path component by construction. Namespace and app must be the lowercase DNS labels config validation already demands, so neither can be `..` or reach the `.snapshots` bookkeeping directory. Every failure is a new `SnapshotError::InvalidInput`, which the API maps to 400, and every check runs before the first `read_dir` or `mkdir`. The tests assert exactly that: they snapshot the whole temporary directory tree before a batch of hostile requests and compare it afterwards.

Two quieter escapes turned up along the way. The inventory walk used `Path::is_dir()`, which follows symlinks, and it descended into the volumes themselves. Volume contents belong to the container, so a container could plant `x.volume.json` inside its own volume, or a symlink to `/`, and grow its app's "inventory". The walk now asks the directory entry for its own type (`DirEntry::file_type()` doesn't follow links) and never enters a provisioned volume. The other escape was persisted metadata: restore, delete and upload all act on what `list` returns, so `list` now trusts a `meta.json` only if its fields would have filed it exactly where it sits.

The same review caught an identity bug. A multi-volume snapshot deliberately gives every volume the same timestamp, but `find` looked up by name alone and took the first match. Restore restored whichever volume the directory listing produced first. Worse, the retention sweep deleted by name, so pruning `/data`'s old `100` could delete `/wal`'s newest backup instead. `find` now takes an optional volume and refuses a name that matches more than one (`SnapshotError::Ambiguous`, a 409 that lists the candidates). `relish snapshot restore` and `delete` gained `--volume`, and the sweep always passes the volume of the snapshot it means. Rust's `Option::is_none_or` reads well in the filter: keep a snapshot if no volume was asked for, *or* if it matches the one that was.

And one line of config validation: `retain = 0` with a schedule set is now refused at startup. At the time each sweep pruned before it uploaded, so retaining nothing deleted every snapshot the moment it was taken.

### Which node's copy?

An external test of 0.1.2 on three EC2 nodes found the next hole, and it had nothing to do with paths. `volapp` ran on node-03. The tester sent `relish snapshot create volapp` to each node's API in turn, and all three said yes. Only node-03's snapshot held the live data. Node-01 and node-02 had snapshotted stale copies of the volume, left behind when the app had moved earlier (#423), and each node's `list` showed only its own. A node with no copy at all answered "not a managed volume". So a "before-upgrade" snapshot could quietly miss the data it was meant to protect.

The cause was one line in each of the four handlers: `ask_agent(...)`, straight to the local agent. The agent resolves the volume from its own disk inventory, and any node with a leftover directory passes that check. The disk can't tell a live volume from an orphan. The council can, because since #423 it records where every managed-volume app lives: its placements, or for a stopped app, the nodes it last ran on (`last_placed_nodes`), so it can go back to its data.

So the handlers now ask the council first. `volume_homes` in `cluster/orchestrate.rs` turns that record into a list of nodes, less any decommissioned one, and it rides along in the desired-app evidence every node can already read (a non-leader forwards that read to the leader). Then a small pure function picks the route:

```rust
pub(super) fn snapshot_route(self_name: &str, homes: &[String]) -> SnapshotRoute {
    match homes {
        [] => SnapshotRoute::Here,
        _ if homes.iter().any(|home| home == self_name) => SnapshotRoute::Here,
        [home] => SnapshotRoute::Forward(home.clone()),
        _ => SnapshotRoute::Ambiguous(homes.to_vec()),
    }
}
```

That `match` uses *slice patterns*, which C and Go don't have. `[]` matches an empty slice, `[home]` matches a slice of exactly one element and binds it, and `_ if ...` is a pattern with a guard: it matches anything, but only when the condition holds. Arms are tried in order, so the guard sees every non-empty list before `[home]` does. No volume home on record (a standalone node, an app the council doesn't know) means answer here, as before. A node that holds one of the copies answers for its own replica. One other home means forward. Several other homes means there's no single right copy, so the request is refused with a 409 that names them.

Forwarding works like the fault routes from Chapter 8. The request goes on with the caller's own `Authorization` header, so the volume's node repeats every role and scope check, plus an `x-reliaburger-snapshot-forwarded` header. A request carrying that header is always answered where it lands, which means two nodes that briefly disagree about where a volume lives can't bounce it between them forever.

The test is the issue's reproduction on a fake three-node cluster in `cluster_routing_tests.rs`: real routers on loopback, a scripted agent per node, `db`'s volume on node-2. It runs create, list, restore and delete through node-1 and node-3 and checks that only node-2's agent saw them, and that the listing came back with node-2's snapshots. Before the fix, node-1 listed its own.

### Owning the volume, surviving the crash

The same review had four more findings about snapshots, and they share a theme: each check was right at the moment it ran and wrong a moment later.

Take restore. The agent checked that no instance of the app was running, handed the restore to `spawn_blocking`, and went straight back to its command queue. The very next command could be `relish apply` for the same app, and nothing stopped the deploy from mounting a volume the restore was halfway through renaming. A second restore of the same app would reuse the same `.restore-staged` and `.restore-old` paths at the same time. The check was sound. It just didn't *own* anything.

So the agent now takes a reservation before it dispatches the work. `VolumeMaintenance` is a map from `(namespace, app)` to what's holding the app's volumes, and the interesting part is how a reservation ends. The obvious design is a flag the task clears when it finishes. But what if the task panics, or returns early on an error path somebody adds next year? The flag stays set, and the app can never be deployed again. We'd rather the compiler ended the reservation for us, and Rust has the tool for it. `Arc<T>` is a reference-counted pointer: cloning it bumps a count, dropping a clone lowers it, and the value is freed at zero. `Arc::downgrade` gives you a `Weak<T>`, a pointer that *doesn't* keep the value alive; `Weak::strong_count` tells you how many real owners are left. The blocking task gets a `VolumeLease` wrapping an `Arc<()>` (an `Arc` of the empty tuple, which carries no data, only the count), and the map keeps the `Weak`. The reservation is live while `strong_count()` is above zero. When the task ends, however it ends, the lease is dropped and the reservation disappears with it. If the HTTP caller gives up and hangs up, nothing changes: the lease lives in the task, not the request. And because only the agent loop touches the map, there's no lock. Go programmers will recognise the shape of a `sync.WaitGroup`, except that forgetting to call `Done` is impossible here.

With the lease in place, a restore refuses a second restore (`SnapshotError::Busy`, a 409), `relish apply` for that app is refused with "being restored", storage preparation refuses too (for a deploy that was accepted a moment *before* the restore), and a crashed instance waiting for its automatic restart simply waits a little longer. One more hole: the old "is anything running?" check treated a stopped instance with a pending restart as not running. It counts now.

The test is the review's regression, nearly word for word. A test-only `std::sync::Barrier` pauses the restore after the agent has accepted it; while it's paused, the test sends a deploy and a second restore, sees both refused, and checks that the volumes directory is still empty. Then it releases the barrier, the restore resolves, and the same deploy succeeds.

The lease had one more lesson in it, and a release build taught it to us. Each blocking task started with `let _lease = lease;`, moving the lease into a local so it would live for the whole task. (Careful with that underscore: `let _lease = ...` keeps the value until the end of the scope, while `let _ = ...` drops it on the spot. One character, very different behaviour.) The task did its work, sent the answer down the oneshot channel, and only then reached the closing brace, where Rust drops locals. That's a gap. The HTTP handler wakes on the answer, the client gets its response, and the client's next request can reach the agent loop before the blocking thread has run those last few instructions. On a busy CI runner, a test that sent a create and then a delete got `409 busy` on the delete, refused by the very operation it had just watched finish. Any client scripting create-then-delete would have hit the same thing. The fix is to be explicit about order: the task calls `drop(lease)` (the standard library function that ends a value's life right there, instead of at the closing brace) and then sends the answer. Nothing can overlap the work, because the work is already done. The regression test makes the gap deterministic: a test-only hook parks every snapshot task *after* it has answered, so a lease still alive at that point is always seen by the next request. It failed against the old order on the first run. Scope-based cleanup is lovely until the scope is a little longer than you thought.

Owning the volume doesn't help if the owner dies. Restore builds the replacement next to the live volume, renames the live one to `.restore-old`, then renames the replacement into place. Each rename is atomic; the pair isn't. A crash between them left no live volume at all, and the next restore attempt began by "cleaning up leftovers", deleting `.restore-old`, which by then was the only copy of the data. Nothing on disk said which copy was the real one.

Now a journal does: `<volume>.restore.json`, written durably *before* each step it names. There are two phases. `Staging` means the replacement is being built and the live volume is untouched; `Swapping` means the replacement is complete and the renames have begun. Recovery reads the phase and checks which of the three copies exist, and a pure function, `plan_restore_recovery`, decides what to do. Three phases (counting "no journal") times three yes-or-no copies is a small enough table to test case by case, and the test does. If the journal says `Swapping`, the live name is empty and both copies exist, the crash hit between the renames, so recovery finishes the swap. If only the original survives, it goes back. Anything the table can't explain (copies with no journal, a missing original) is `Ambiguous`: recovery keeps every copy and the journal, and says so. Bun runs recovery at startup before it adopts any workload, and every restore runs it first. While a journal is present, `create_managed_volume` refuses to mount the volume. An app that can't start is a problem you'll notice; an app that starts on an empty directory is one you'll notice later, and worse.

How do you test a crash? The Btrfs test (it runs as root on CI's privileged Linux job) gives the snapshot manager a test-only `crash_at` point. At that point `restore` returns immediately, skipping every cleanup path, exactly as if the process had been killed. The test does this at each of the six boundaries, then runs recovery with a fresh manager and checks three things: the volume holds either the original or the restored data, complete; there are no stray copies or journal; and a fresh restore still works. It's an honest simulation of a killed process. It isn't a power cut, which is why every rename is followed by an `fsync` of the parent directory (the rename lives in the directory, not the file).

The review also asked an open question: does a restored volume keep its quota? It didn't. A Btrfs qgroup limit belongs to one subvolume, and restore swaps in a new one. The volume's sidecar now records the limit it was created with, and restore sets it on the replacement before the swap.

### Two nodes, one bucket

Export had subtler problems. The archive key was `<namespace>/<app>/<volume>/<name>.tar.gz`. Run two replicas of an app on two nodes, point both at the same bucket, and have their sweeps snapshot in the same second: same key, different bytes, and whichever finished second silently replaced the other. Reusing a custom name did the same thing on one node.

The key now carries the node's name and the volume, and the archive itself is named by the SHA-256 of its bytes: `<ns>/<app>/<node>/<volume>/archives/sha256-<digest>.tar.gz`. Content addressing makes collisions boring. If the key already exists with the same size, it's the same archive and the upload is skipped. (A different size was a refusal at first, never an overwrite. The power-cut work below shows why that was wrong.) The human-facing details (snapshot name, creation time, node, volume) go in a JSON manifest beside it, keyed by creation time, name and digest. The test is the review's: two independent volume directories, same app, same volume, same timestamp, one in-memory store. Both archives must come back with their own bytes.

Then the receipt. Remember the `uploaded: bool` that served three masters? It served them for exactly one destination. Change `upload_url` from A to B and every snapshot already sent to A looked uploaded, so B never got them. Worse, the sweep pruned *before* it uploaded, whatever the flag said, so an object-store outage longer than the retention window deleted snapshots that had never left the node. One bit wasn't enough state after all.

The flag became a list of receipts, one per destination: the destination's URL (minus credentials, so rotating keys isn't a new destination), the archive and manifest keys, the digest, the size and when it completed. "Needs exporting" now means "no receipt for *this* destination". The sweep uploads first and prunes second, and `prune_plan` holds back anything the current destination hasn't confirmed. We looked at letting disk pressure override that and decided against it for now: silently deleting unexported backups is exactly the bug we were fixing. Held snapshots are counted in the sweep's report and logged instead, so a long outage shows up as a growing number rather than a surprise. This mirrors what Ketchup's log export already did with its acknowledgements (Chapter 6).

Last, memory. The uploader built the whole `.tar.gz` in a `Vec<u8>` before calling `put`. `spawn_blocking` kept the compression off the async threads, but a 50 GiB volume of already-compressed data would still have wanted 50 GiB inside Bun. The archive now streams to a spool file in `.snapshot-spool` on the volumes filesystem, through a small writer that hashes and counts the bytes as they pass. That writer is also where the limits live: it returns an error once the archive would cut into the filesystem's reserve (5% of its size, at most 10 GiB), once the stage's deadline passes, or once Bun starts shutting down. The upload then reads the spool back one 8 MiB part at a time through `object_store`'s multipart API, so one part is all it ever holds. The whole upload has a deadline (`upload_timeout_secs`), and a cancelled or timed-out upload is aborted, so S3 doesn't keep the orphaned parts. `NamedTempFile` deletes the spool file when it's dropped, success or failure.

One line in the spooler matters more than its size suggests: `builder.follow_symlinks(false)`, set before `append_dir_all`. The `tar` crate's `Builder` follows symbolic links by default, archiving whatever a link points at as if it were an ordinary file in the directory. That's handy for a build context, but a snapshot is a copy of a volume the workload writes, and the workload can put anything in it, including a link named `notes` that points at `/etc/shadow` or at Bun's own state under `/var/lib/reliaburger`. Bun archives snapshots as root, so with the default it read the host file and shipped its contents to the object store, where anyone with read access to the bucket could fetch them. With `follow_symlinks(false)` the archive holds the link itself, its name and target, and never opens what's behind it, which is also what a restore wants: the volume back exactly as the app left it. The first test plants two links in a snapshot, one to a file and one to a directory outside it, and checks that the archive holds both as symlink entries with their original targets and that the secret's bytes appear nowhere in the tar stream. The second runs the whole export pass to a `file://` destination and checks the same of what landed there.

Testing this without gigabytes of fixtures means measuring the right thing. The large-archive test uploads 3 MiB of incompressible bytes with a 256 KiB part size and asserts the uploader never held a part bigger than that. A stalled destination is `object_store`'s own `ThrottledStore` with an hour-long delay per write: the sweep must give up within its deadline, write no receipt, and ship on the next sweep. A full spool gets the same treatment.

Cancellation taught us something about `spawn_blocking` (issue #3028). The first cancellation test started a sweep against the throttled store, cancelled 100 ms later and gave the sweep ten seconds to stop. It passed thousands of times, then timed out once in CI's coverage run, and the test process stayed alive another 50 seconds after its panic. That second half was the clue. Tokio's runtime waits for its blocking-pool threads when it's dropped, so something on a blocking thread was stuck, and a busy runner's disk is the likely culprit. The export awaited two `JoinHandle`s on the blocking pool without racing the token: the archiver, and the drop that deletes the spool file. The archiver checks the token before each write, but nothing can interrupt a write the kernel is holding. A `spawn_blocking` closure can't be cancelled at all; you can only stop waiting for it.

So now the sweep stops waiting. The archive task's handle goes in a `select!` with `cancel.cancelled()`, like every store call; if the token wins, the handle is dropped, the closure finishes on its own thread, and the spool file it made deletes itself when it's dropped there. The spool's `drop_and_wait` gets the same race, and a cancelled sweep leaves pruning to the next one. The review turned up one store call that wasn't raced either: `put_multipart`, which on S3 is a request of its own (CreateMultipartUpload) and could hold a cancelled sweep until the stage deadline.

The tests stopped guessing when to cancel. A small `StallingStore` wraps the in-memory store, never answers at one chosen point (starting the upload, or sending a part), and fires a `tokio::sync::Notify` when it gets there; the test cancels on that signal. A third test holds the archiver itself: its free-space reading is a fixture that blocks its thread until the test lets it go. Before the fix, two of the three failed every time, in exactly the CI signature: ten seconds, then `Elapsed`.

The quota itself hid a test that depended on the machine running it. At first the writer's limit came straight from `statvfs` on the real spool directory, and the reserve was a flat 5% of the filesystem. On a developer's 926 GiB laptop disk with 35 GiB free, 5% is 46 GiB, so the quota came out as zero and eight upload tests failed with "0 byte spool quota" while CI, on roomier disks, stayed green (issue #524). Two things were wrong. The tests read the host, so their outcome depended on whoever ran them. And the rule was too strict on large disks: refusing to spool 1 GiB when 35 GiB are free protects nothing.

The fix splits the reading from the rule. `spool_quota` is now a pure function of a `DiskSpace { available, total }`, so its edge cases are plain unit tests with no filesystem at all. The reserve is 5% or 10 GiB, whichever is smaller: a small disk keeps its 5%, and a big one keeps 10 GiB, which is plenty of headroom for logs and metadata on the volumes filesystem. The reading comes from a field on the uploader, `spool_space: fn(&Path) -> Result<DiskSpace, String>`, a plain function pointer like the ones in Chapter 1. `from_url` sets it to `host_disk_space`, which calls `statvfs`; the test helpers set it to a fixture that reports a roomy disk. A function pointer suits this better than a trait: there are only two kinds of reading, neither needs state, and `fn` is `Copy` and `Send`, so it moves into the `spawn_blocking` closure without an `Arc`. A new test runs the same export against a fixture disk with nothing free, where it fails with "0 byte spool quota", and then against the roomy one, where it succeeds. Whatever the host disk holds, the tests see only the fixture.

One smaller fix rode along. Snapshot directories were named by flattening the mount path, `/var/lib` to `var-lib`, so `/a/b` and `/a-b` both became `a-b` and an app with both volumes mixed their snapshots. The slug now escapes only `%` and `/` (percent-encoding style), which is reversible, so two paths can never share one. And `list` stopped quietly skipping what it couldn't read. A truncated `meta.json` or an unreadable directory is now an error, so "no snapshots" and "couldn't read the snapshots" no longer look alike.

These changes alter the on-disk layout, so the state generation went up: a 0.1.1 node refuses 0.1.0's state, and you start a fresh cluster. Before 1.0 that's the policy (Chapter 14), and it spared us a migration nobody would have tested properly.

The power-cut work (#287) closed one more gap, in 0.2.1 (#695). Taking a snapshot is two steps: `btrfs subvolume snapshot`, then `write_meta`. Cut the power between them and you have a read-only subvolume with no `.meta.json`. `list` only reads metadata files, so that subvolume is never listed, never uploaded and never pruned. It just holds disk, forever, and nobody is told.

The fix is the same trick the restore journal uses: say what you're about to do before you do it. `create` now writes `<name>.pending` atomically before the subvolume, and removes it after the metadata. Bun sweeps the snapshot store at startup and at the start of every scheduled sweep, and the decision for each name is a pure function of three facts:

```rust
pub fn plan_interrupted_snapshot(
    subvolume: bool,
    meta: bool,
    intent: IntentOwner,
) -> InterruptedSnapshot {
    match (intent, subvolume, meta) {
        (IntentOwner::ThisProcess, _, _) => InterruptedSnapshot::Settled,
        (IntentOwner::Abandoned, true, false) => InterruptedSnapshot::DeleteSubvolume,
        (IntentOwner::Abandoned, _, _) => InterruptedSnapshot::DropIntent,
        (IntentOwner::None, true, false) => InterruptedSnapshot::Unexplained,
        (IntentOwner::None, _, _) => InterruptedSnapshot::Settled,
    }
}
```

Matching on a tuple lets one `match` cover every combination, and `_` says "any value here". The compiler checks the arms are exhaustive, so a missing case is a build error rather than a forgotten branch. A subvolume with an abandoned intent and no metadata was never acknowledged to anyone, so deleting it loses nothing. A subvolume with neither is a different story: it might predate intents, or an operator might have made it by hand, so the sweep reports it every time instead of deleting it.

`IntentOwner::ThisProcess` is there because the sweep and `relish snapshot create` can run at the same time in one Bun. Without it, a sweep could find a create half-way through (intent and subvolume, no metadata yet) and delete it from under itself. So the intent records a random token drawn once per process (a `OnceLock<String>`, which initialises on first use and is read-only after that), and the sweep leaves this process's intents alone. A create that fails rewrites its intent with no owner and settles it on the spot, so a failure in a long-running Bun doesn't wait for a restart. The unit tests run the whole decision on plain directories, and `btrfs_interrupted_snapshot_is_cleaned_up_on_restart` repeats it on a loop-mounted Btrfs in `make test-linux`. The power cut itself came later, as #287's fixture (below).

### A backup that isn't one

The fixture arrived in 0.3.2: `qualify-storage-power-cut.sh --fixture volumes` loop-mounts a Btrfs volume in a throwaway VM, keeps a writer filling it and Bun's real sweep snapshotting, exporting and pruning it, and pulls the VM's power at a random moment. It passed 20 cuts of 20. Twice the cut landed between an archive landing and its receipt, and the next sweep did what it should: found the archive at its key, skipped the upload and wrote the receipt.

Read that skip again, though. "Found the archive" meant "found an object of the right size". On S3 or GCS that's enough, because they store an object whole or not at all. A `file://` destination is a filesystem, and filesystems lose data in a particular way after a power cut: the file's size reaches the disk, and its blocks don't. You get a file of exactly the right length, full of zeros. Our `file://` store syncs every object before it returns, so our own writes can't end up like that (Chapter 15). But the destination might be a network mount that ignores the flush, or a USB disk with a lying write cache. Then the next sweep finds a zeroed archive of the right size, calls it uploaded and writes a receipt. Once the snapshot ages past retention, pruning trusts the receipt and deletes it. The only copy of the data is now a file of zeros, and everything says it's backed up.

The other case was worse in a quieter way. An archive cut short at its key has the wrong size, and the wrong size was a "collision" that the sweep refused. Every sweep after that refused it again. The snapshot never shipped, so pruning held it past retention, so it held the disk too, for ever.

Both rules came from forgetting what the key is. It's the SHA-256 of the archive, under this node's own prefix. Nothing else can legitimately live there. So anything at the key that isn't these exact bytes is damage, and the right response to damage is to replace it. The check is now a small function returning one of three answers:

```rust
enum ExistingArchive {
    Absent,
    Whole,
    Damaged(String),
}
```

`Absent` uploads, `Whole` skips, and `Damaged` logs why and uploads over it. A wrong size is `Damaged` on any store. A right size is `Whole` on S3 and GCS, and on a `file://` destination the sweep streams the object back and hashes it first. Why not hash everywhere? Because an idle volume produces the same archive every sweep. On S3, hashing would download every idle volume's archive every day, and pay for it. On a local disk, reading the archive back costs about what spooling it did a moment earlier.

The tests reproduce each case without a power cut. One zero-fills a `file://` archive at its own size and forgets the receipt, which is the state a cut leaves. Before the fix, the sweep wrote a receipt for the zeros. One truncates an archive in an in-memory store; before the fix, the sweep refused it. A third keeps a whole archive and checks, by inode, that the sweep receipts it without uploading it again. And `an_interrupted_s3_upload_restarts_cleanly`, which `make test-s3` runs against a throwaway SeaweedFS server, cuts a real multipart upload off by its deadline. It checks that no object and no receipt are left behind, that the next sweep ships the archive whole, and that a half object left at the key is replaced rather than refused.


### Archives you can read back

Until 0.4.2, the sweep wrote archives nothing could read. The manifest beside each one was a struct that derived `Serialize` and not `Deserialize`, so Rust itself would have refused to read one back, and nothing tried. Restoring a volume onto a new node meant downloading the `tar.gz` and unpacking it by hand. 0.4.2's headline is "when a node dies", and you can't restore a dead node's database from an archive nobody can open, so the first piece of work (#2115) was the reader, and everything it turned out to need.

The first thing it needed was a seal. Council backups have been sealed with a key derived from the master key since 12b.2, but volume archives went to the bucket as plain gzip, so anyone who could read the bucket could read every database in it. Sealing a council backup is one call: serialise the state, `aes_256_gcm_encrypt` it, done. That holds the whole plaintext in memory, which is fine for a few megabytes of desired state and not fine for a 50 GiB volume we've carefully kept at one 8 MiB part. So the archive is sealed as a stream of 64 KiB chunks, each its own AES-256-GCM message.

Chunking a ciphertext opens holes a single message doesn't have. Someone could drop the last chunk, swap two chunks, or splice a chunk from one archive into another, and each chunk would still decrypt. The fix is an old construction called STREAM: each chunk's associated data (bytes the tag covers without encrypting them) is the header's hash, the chunk's index, and a flag saying whether it's the last. Swap two chunks and the index is wrong. Drop the tail and the stream ends on a chunk that wasn't sealed as last. Splice one in and the header hash is wrong.

Then the nonce, which is where AES-GCM bites. A nonce must never repeat under one key; if it does, an attacker can recover the authentication key and forge messages. The obvious design is a random salt per archive, which gives a fresh key each time. But archives are content-addressed: their key in the bucket is the SHA-256 of their bytes, and the power-cut work above leans on that, since a retried export finds its archive already at its key. A random salt makes every retry a new object, and an orphan for every power cut. The other obvious design, a salt derived from the snapshot's name with a counter for a nonce, is deterministic but dangerous: if the same snapshot ever archived to different bytes (a new gzip in a Bun upgrade would do it), two different chunks would share a nonce.

So the nonces are *synthetic*: each one is an HMAC of the chunk's position and its plaintext, under a key derived for nothing else. The same chunk in the same place always gets the same nonce, which is fine, because it also gets the same ciphertext. Different plaintext gets a different nonce, unless two 96-bit HMAC prefixes collide, which for any number of chunks a node will ever seal is too unlikely to plan for. The same snapshot seals to the same bytes every time, so content addressing still works, and a test exports a snapshot, forgets its receipt, exports again and checks that the store holds exactly the same objects.

Determinism has a price, and it's worth saying what. Someone who can read the bucket and sees two exports of the same snapshot (the same name, node and time) can tell which leading chunks they share, and so roughly where they start to differ. A snapshot never changes, so in practice that's two copies of identical bytes and tells them nothing. Exports of *different* snapshots use different salts, and so different keys, so nothing links their chunks.

The seal is a `Write` wrapper, which is the Rust version of a Unix pipeline. `std::io::Write` is a trait with one required method, `write(&mut self, buf: &[u8]) -> io::Result<usize>`, and anything that implements it can sit under anything that takes one. The archive goes `tar::Builder` into `GzEncoder` into `SealWriter` into the spool's hashing `SpoolWriter` into a `BufWriter` around the file, and each layer only knows about the one below. Reading back is the same stack in `Read`: an `OpenReader` under a `GzDecoder` under a `tar::Archive`.

That stack taught us something when a test aborted the whole test process instead of failing. The spool-quota test fills the spool on purpose. `SealWriter` sealed a chunk in place in its buffer, the write to the full disk failed, and the buffer was left holding the sealed chunk, 16 bytes longer than a chunk. The error went up, tar's and gzip's `Drop` implementations tried to finish their streams on the way out (they do that, quietly ignoring errors), the next `write` computed `CHUNK_BYTES - self.buffer.len()`, and that subtraction overflowed. A panic inside a `Drop` while another panic is unwinding aborts. The writer now remembers that a chunk failed and refuses every later write, and a unit test feeds it a writer that fills up after 200 bytes.

The second thing the reader needed was to say *why*. A restore that fails with "error" is no use at three in the morning, and the plan asked for four failures to be told apart: a corrupted archive, a truncated one, one sealed under another key and one from another cluster. They're checked cheapest first. The manifest names the cluster that wrote the archive (its root CA's fingerprint, which never rotates and comes back with a council recovered from a backup), so another cluster's archive is refused before a byte is downloaded, if the manifest is honest (more on that below). The download is counted and hashed against the manifest, so a short object is `truncated` and a wrong digest is `corrupted`. The seal's header carries a key check, so the wrong master key is `wrong_key` before any chunk is opened, rather than an authentication failure that looks exactly like damage. Each case is a test that breaks a real exported archive in an in-memory store and checks the error's `code()`, and that nothing is left on disk afterwards.

Then the security review read it, and found the hole in "cheapest first". Every check above trusts the manifest to say which archive it describes, and the manifest is a JSON file anyone with write access to the bucket can edit. Point `prod/web`'s manifest at `prod/db`'s archive, fix up the digest and size (both public), and the restore unpacks the database as the web app's volume. Point the newest manifest at last month's archive and a restore quietly rolls the data back while everything says "newest". Each archive was sealed with a salt computed from its snapshot's identity, which is the binding we needed, but nothing recomputed that salt from the manifest and compared.

Now a restore does: it recomputes the salt from the manifest's cluster, node, namespace, app, volume, snapshot and time, and the sealed header must carry the same one, or the restore fails as `manifest_mismatch`. That covers the fields that say *what* the archive is. The rest (the volume's owner, size and backend, which a restore will act on) is covered by an `authentication` field: an HMAC of the manifest's canonical JSON under a fourth key derived from the master key and that same salt. `list` still needs no key, which is the point of it, so `list` can't check either, and says so: in `-o json` every string it prints is wrapped as `untrusted`, like a workload's log lines. A manifest must also sit where its own fields say, beside its archive, and be under 64 KiB, so a listing can't be made to wander or swell.

The review's second finding was subtler, and it wasn't in the archive code at all. The first key check in the header *was* an HKDF output: `HKDF(master, salt, "...key-check-v1")`, published in the clear. Harmless on its own: it's a value derived for nothing else. But `unwrap_key`, which opens the cluster's wrapped CA and secret keys, derived its key from whatever salt and info the wrapped blob carried. A forged blob carrying the archive's salt and the key-check info would derive exactly the published value as its key, and decrypt to whatever its author chose. Two fixes, one at each end. The header now publishes an HMAC of the derived key, which is useless as a key, and `unwrap_key` takes the info its caller expects and refuses a blob wrapped for anything else, pinned at every one of its nine callers. The general lesson: a key-derivation function separates purposes only if every reader insists on its own purpose.

The tar and gzip layers only pass errors up as messages, so they'd blur all of this into "failed to unpack". The `OpenReader` keeps its own verdict in a field before it returns the `io::Error`, and the caller asks it first. That's a pattern worth knowing in Rust: when a value is lent down a stack of adaptors by `&mut`, the borrow ends when the adaptors are dropped, and you get the value back with whatever it learned.

The manifest's reader reads the schema first. A tiny `struct Schema { schema: Option<u32> }` deserialises any JSON object (serde ignores fields a struct doesn't name, unless it says `deny_unknown_fields`), and only a schema of 2 is parsed in full. Schema 1, from 0.4.1 and earlier, is refused by name: its archive isn't sealed, and the message says to unpack it by hand. Before 1.0 we break formats freely and start fresh clusters, but archives are how data crosses that line, so they're the one exception (decided question 10): the next release keeps a reader for schema 2 beside its own.

The last thing was the files themselves. `append_dir_all` with symlinks off got most of a volume right, but it wrote every name of a hardlinked file as a separate copy, and a PostgreSQL data directory can have hardlinks. Worse, it fails the whole archive on a socket. So the walk is ours now: names in sorted order (so the same tree always gives the same stream), `symlink_metadata` everywhere, files opened with `O_NOFOLLOW`, a map from (device, inode) to the first name each multiply-linked file was written under, and sockets, FIFOs and device nodes left out and counted. Sparse files keep their holes because the crate finds them with `SEEK_HOLE`. Unpacking is the crate's, with one gap filled: it skips the `./` entry, and that entry carries the volume root's owner and mode, which the hand-over to the container user set. Without it, a restored PostgreSQL would find its data directory owned by root.

What the archive still drops, it says. Extended attributes, and the ACLs stored in them, aren't written, because the crate can read them from an archive but not put them into one; every manifest lists `drops` beside `keeps`. The proof is a round trip per property on a real loop-mounted Btrfs in `make test-linux`: ownership (including the root's 999:999 and a symlink's own owner), modes (setuid, sticky, a read-only directory), symlinks (relative, absolute, dangling), hardlinks (one inode, two names), a 512 MiB sparse file that stays under a megabyte on disk, and an xattr that's gone on the other side, with the manifest saying so.

`relish snapshot list --from s3://...` is the first user of all this: it lists the manifests every node uploaded for an app, newest first, without a master key, the way `relish council backups` lists council backups. A manifest it can't read shows up as unreadable with the reason, rather than disappearing from the list. Restoring one onto a node is the next piece of 0.4.2.

The soak checks the sealed archives too, and its new `snapshot-none` check fails a node that has uploaded nothing for an hour, since a node without a master key now uploads nothing, quietly. Its first version held every node to it, and it would have failed every soak: the soak's guests kept their volumes on ext4, which refuses snapshots, so no soak had ever made an archive (every heavy check of the 0.4.0 fast tier listed none on the writer's node). Each guest now reports a line, `snapshots FS SCHEME VOLUMES`, its volumes' filesystem, where it uploads and how many managed volumes it holds, and only `btrfs file` with a volume is held to the check. A node that uploads to S3 is the rehearsal lane's to judge, since its archives never reach the directory the guest lists ([chapter 21](21-when-a-node-dies.md)).

So which node does the check judge? With 0.4.2's lanes, node 3: its volumes are on the lanes' Btrfs loop file, it uploads to the soak's directory, and the soak's Redis always lives there. Node 1 is on Btrfs too, but uploads to S3; node 2 keeps ext4. Node 3 is enough for the failure the check exists for: a node without a master key snapshots but uploads nothing, and node 3, like every quickstart node, has one, so an hour with no archive there means sealing or uploading broke. If the snippet can't tell (no `tomllib`, a `stat` that fails, a `node.toml` it can't read), it prints no line, and the node is held to the check as an old report is; a line the checker can't read is a `snapshot-capability` warning and holds the node too. A failure in the probe must never be what exempts a node.

## A thousand jobs, fifty envelopes

The `/v1/batch` endpoint has returned 501 since Phase 8, with the batch scheduler and tracker sitting library-complete beside it. Wiring it forced the one design question this chapter had left open: *how does the leader tell another node to run something?*

The obvious answer is "the same way deploys do". Stage 4 gave deploys a Raft-placements pipeline: the leader writes desired assignments into the replicated log, and every node runs a reconciler that polls its assignments and converges: starts what should run, **stops what shouldn't**. That machinery is exactly wrong for run-to-completion jobs, and the reasons are worth spelling out. A finished job looks like *drift* to a reconciler ("assignment says run, node says stopped, restart it!"). A rebalanced assignment means *stopping* the workload on the old node, which for a job means killing work half-done, not gracefully moving a stateless replica. Reconciliation is the right tool for "keep this running"; it is the wrong tool for "run this once". So batch dispatch is direct HTTP: the leader POSTs each node's job group to `/v1/batch/run` (service-token authenticated), and running nodes post per-job completion reports back to a callback URL. Same crate, two dispatch idioms, each matching its workload's semantics. That contrast is the section's real lesson.

The rest reuses what earlier phases built. Submissions carry *full job specs* (the old CLI sent only names, which required the cluster to already know the jobs, a genuine design bug found by wiring). Followers forward submissions to the leader with the same proxy shape as `/v1/apply`. Capacity comes from the reporting pipeline's aggregated worker reports, the very data the deploy scheduler uses, mapped into the bin-packer's `NodeCapacity`; a standalone node falls back to a single effectively-unbounded local entry, which is also what makes the integration tests run without a cluster. The `BatchTracker` lives leader-side, and a target node runs its share by synthesising a `Config` containing just those jobs and pushing it through the ordinary deploy path, retries, records, and all.

### The watcher, and an ambiguous "stopped"

Each running node watches its jobs to a terminal state by polling instance status. The first version of that watcher had a bug the failure-path test caught immediately: it treated `stopped` as success. But the runtime maps *any* process exit to `Stopped` (the exit code is tracked separately), so a job that exits non-zero shows as `stopped` while it waits out its retry backoff, and the watcher happily reported it completed. The fix exposes the exit code in `InstanceStatus` (long overdue; the TUI will want it too) and makes the predicate honest: `failed` is failure, `stopped` with exit 0 is success, `stopped` with a non-zero code is *backoff, keep waiting*; the agent will mark it `failed` once retries exhaust. States that look terminal and aren't are a classic distributed-systems trap; this one was two feet from home.

The first version of completion reporting was deliberately forgiving: reporting into an unknown batch id was a recorded no-op, because a leader restart lost the in-memory tracker and late reports from running nodes must not explode. That was a trade we wrote down at the time (batch status was best-effort across leader changes), and it didn't survive the 12b review. Forgiving turns out to be another word for forgeable, and "best-effort across restarts" is another word for lost. The section below ("When the leader forgets") replaces both halves. `relish batch` prints the batch id; `relish batch-status <id>` shows the live summary, and `--wait` polls it to a terminal state.

This engine didn't outlive 0.2.0. Once every job became a task array, a second way to run jobs was one too many, and "One budget, two schedulers" at the end of this chapter retires it.

## Building where the tools are

The build endpoint arrived with the wiring merge in a working-but-synchronous form: fetch the context blob, run `buildah bud` and `buildah push`, answer when done. Its own comment admitted the flaw: it "matches the CLI's 300 s client timeout". Real image builds routinely take longer, and a build that outlives the HTTP request strands the client mid-response with the build still running. Client timeouts are a design forcing function: any operation that can exceed them must become *submit-and-poll*, and pretending otherwise just moves the failure to the worst possible moment.

The refactor keeps the handler body (it was correct) and lifts it into a spawned runner behind a registry of build states: `POST /v1/build` answers `202 { build_id }` immediately, `GET /v1/build/{id}` reports `running`, `completed`, or `failed` with the last useful stderr, and each `buildah` stage now sits under `[images] build_timeout_secs` so a hung build terminates instead of squatting forever. `relish build` polls (with a bound, more on that later). The first cut of this tracker was a process-local `HashMap`, on the argument that a build lives on the node that accepted it and there's nothing to aggregate. Half right: there's nothing to aggregate, but there's plenty to *lose*, and the durability section below moves the records into Raft.

The second gap was placement. A macOS node (or any node without `buildah`) used to answer 501. Now capability travels with the state reports: each worker probes `buildah --version` once at startup and carries a `has_buildah` flag in every report, and a submit on an incapable node *delegates*: it picks a capable peer from the aggregated reports, forwards the request to that peer's `/v1/build/run`, and records the build locally as `Delegated { url, remote_id }` so status reads proxy through. The client polls one node and never learns the build ran elsewhere. No builder anywhere is an honest 503 naming the actual problem. (Those reports reach only the leader, which made this work on one node and fail on the rest. [Chapter 5](05-where-the-images-live.md#who-can-build) has the sequel.)

That probe ran in `ReportWorker::new` as `std::process::Command::new("buildah").arg("--version").output()`, and `output()` blocks the calling thread until the child exits. `new` is called from the async cluster start-up, so the probe sat on a tokio worker thread with no deadline. A `buildah` that hangs, waiting on a storage lock a crashed build left behind or on a dead NFS mount somewhere in `PATH`, then held that thread for as long as it hung, and the start-up task never got past the line: the node joined gossip but never reported, so the leader never scheduled on it, and nothing was logged ([#2459](https://github.com/reliaburger/reliaburger/issues/2459)).

The probe now runs at the top of `ReportWorker::run`, before the first report, through `tokio::process::Command` (chapter 1 met it) inside `tokio::time::timeout` with a two-second deadline:

```rust
let output = tokio::process::Command::new(program)
    .arg("--version")
    .stdin(std::process::Stdio::null())
    .kill_on_drop(true)
    .output();
match tokio::time::timeout(deadline, output).await {
    Ok(Ok(out)) => out.status.success(),
    Ok(Err(_)) => false,
    Err(_) => { /* log once */ false }
}
```

`tokio::process` waits for the child through the runtime's reactor, so the thread is free while it waits. The timeout alone isn't enough, though. When it fires it drops the `output()` future, and by default dropping a tokio `Child` leaves the process running. `kill_on_drop(true)` makes the drop kill it, so a hung `buildah` costs the worker two seconds and leaves no process behind. A timeout counts as no buildah, the honest answer for a builder that can't answer. `a_hanging_buildah_probe_does_not_block_the_worker` points the probe at a script that runs `exec sleep 30`: before the change the test sat for 30 seconds, now it's back in 200 ms. `the_first_report_carries_the_probed_buildah` checks a script that exits 0 still reaches the leader as `has_buildah = true`.

That delegation path is also a trust boundary, and the first cut got it wrong. `/v1/build/run` receives a `context_digest` from another node and later joins it into a temp directory to unpack the context tar, as a privileged process. Nothing validated it, so a digest of `sha256:../../something` (the `replace(':', "-")` that sanitises the colon leaves the `../` untouched) would escape the build sandbox. The fix is to treat the digest as the untrusted input it is: `Digest::new` already enforces `sha256:` + exactly 64 hex characters, and `.` and `/` are not hex, so validating the digest the moment the request arrives makes the traversal unrepresentable. The general lesson for any delegated endpoint: an identifier you received over the wire and are about to turn into a filesystem path is attacker-controlled until proven otherwise: validate its shape before it touches the filesystem, not after.

There was a second, sharper trust problem in the same neighbourhood, and it's worth dwelling on because it's the kind of bug that hides in plain sight in a distributed system. The node-to-node endpoints (`/v1/batch/run`, `/v1/batch/{id}/report` and `/v1/build/run`) had no authorization at all. They sit behind the general auth middleware, which during the bootstrap window (before the first token exists) waves everything through, and even afterwards only checks that *a* valid token is present, not *which* principal it is. So a ReadOnly token (or an anonymous caller against a node bound beyond loopback) could POST a batch of jobs and make the node execute them. Worse: the completion callback attaches the cluster **service token** (the `__system` principal, Admin-equivalent everywhere) to a `callback_base_url` taken straight from the request body. Point that URL at your own server and the node hands you the keys to the cluster.

The fix has two layers. First, these are node-to-node routes, so they now require the **system principal** specifically, a new `require_system` guard that accepts only a caller presenting the service token, and unlike the role check it refuses the bootstrap-window `None` outright, because internal endpoints are never part of first-run setup. That alone closes the hole: only a node that already holds the service token can trigger a callback, and it sets the callback to a real peer. Second, defence in depth: before sending the token, the node checks `callback_base_url` against its membership table and refuses a destination that isn't a known member, so even a *compromised* node can't redirect another node's token to an arbitrary URL. The submit endpoints (`/v1/batch`, `/v1/build`) got the ordinary Deployer check they were always missing. The lesson worth carrying: "authenticated" is not "authorized," and an internal RPC that trusts a caller-supplied URL with a credential is a credential-exfiltration primitive dressed up as a convenience.

Completion closes the trust loop from Phase 10: after the push lands the image in the local registry (real holders, catalog persistence, Raft propose, all through the standard push handlers), the runner looks up the manifest digest and signs it. The first version of that signing was best-effort with an ephemeral key, which sounds harmless and wasn't: the durability section below explains why, and makes signing part of the definition of a completed build when the trust policy demands it. The full circle is worth saying out loud: **build → push → replicate (heal loop) → sign → verify at schedule → deploy → serve**, every arrow now a real code path. That was the point of the phase.

### Hardening the builder: server-owned destinations and a tar you don't trust

The digest fix above was the first half of the trust story. The second half came out of a harder look at the same handler, and it's a nice case study in what "the server owns the truth" means in practice.

Look at what the build request used to carry: a `registry_port`. The caller picked the port, and the node fetched the context from `localhost:<that-port>` and pushed the result there. Think about what that hands an attacker who can reach the endpoint. A privileged process, told to go connect to any port on the loopback interface and unpack whatever tar it finds there. That's a server-side request forgery primitive wearing a config field's clothes. The port was never the caller's to choose. Every node already knows its own registry port from `[images] registry_port`, so the fix is to delete the field and read the config. To make sure nobody sneaks it back in through a stale client, the request struct gets one serde attribute:

```rust
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSubmitRequest {
    pub name: String,
    pub context_digest: String,
    pub spec: crate::config::build::BuildSpec,
}
```

`deny_unknown_fields` tells serde to reject any JSON key it doesn't recognise instead of quietly ignoring it. A body that still carries `registry_port` is now a `400`, not a silently-dropped field. The principle generalises: for anything that names a destination the server already knows (a port, a callback URL, a registry address), the request body is the wrong place to learn it. Server-owned beats caller-supplied every time a credential or a privileged action is downstream.

Then there's the tar. The old code did the most natural thing in the world:

```rust
tar::Archive::new(&context[..]).unpack(&extract_dir)?;
```

One line, and every one of its assumptions is wrong for input you got over the network. It buffers the whole body in memory first (a multi-gigabyte context is a multi-gigabyte allocation). It trusts entry paths, so an entry named `../../etc/cron.d/x` writes outside the directory. It follows the archive's idea of symlinks, so a link to `/` plus a later write walks straight out of the sandbox. It honours the mode bits, so a `04755 root` file lands as a setuid binary. And a sparse-file entry can claim to be a few kilobytes in its header while expanding to fill the disk. None of that matters for a tar *you* wrote. All of it matters for a tar a stranger sent you.

The replacement, `unpack_context`, treats the archive as hostile. It streams the download to disk against a hard byte cap (`[images] max_context_bytes`, default 256 MiB) so memory stays bounded whatever the body claims. It walks entries by hand and, for each one, rejects anything that isn't a plain file or a directory: no symlinks, no hard links, no devices, no FIFOs. It maps each path through a function that keeps only "normal" components and throws out anything absolute or containing `..`. It counts the bytes it actually *writes* (not the sizes the headers advertise, which is what defeats the sparse-file trick) and stops at the cap. It caps the entry count. And on Unix it masks the mode down to the `rwx` bits, so the setuid bit can't survive the trip. The Dockerfile gets the same suspicion: `confine_dockerfile` canonicalises the resolved path and asserts it still starts with the context directory, which catches both a literal `../../outside` and the sneakier "swap a subdirectory for a symlink" version.

One more thing had to change, and it's the sort of bug you only see when you think about failure. Each `buildah` stage runs under a timeout:

```rust
tokio::time::timeout(timeout, child.output()).await
```

When that timer fires, the future is dropped. Dropping a future does not kill the process it was waiting on. And even if it did, `buildah` spawns children of its own, which would be orphaned and reparented to init, still chewing CPU. So a build that hangs past its timeout used to leave a little colony of runaway processes behind. Two changes fix it. The child is spawned in its own **process group**: on Unix, `command.process_group(0)` makes the child the leader of a fresh group, and its descendants inherit that group id. On timeout we send `SIGKILL` to the *negative* pid, which POSIX defines as "signal every process in the group", so `buildah` and its children die together. As a backstop, `kill_on_drop(true)` guarantees the direct child dies even if we never reach the explicit kill. Testing this needs no real `buildah`: a shell shim that backgrounds a `sleep`, records the grandchild's pid, and waits is enough: after the timeout fires, the test polls until that grandchild is gone, proving the whole group went down and not just the parent.

That test taught us two more things when it failed once on a loaded machine ([#2347](https://github.com/reliaburger/reliaburger/issues/2347)). Its timeout was 300 ms, and under load `sh` can take longer than that just to start. The group kill then landed before the shim had written the grandchild's pid, so the test waited for a file that could never appear. Now an attempt that ends before the pid is recorded runs again with double the timeout, and the check itself is unchanged. The second lesson was in the product. One `SIGKILL` to the group isn't the end of it: a member in the middle of `fork` can produce a child the signal missed, and `run_bounded` returned while the group's members were still alive. A new test times out a shell that forks a sleeper every few milliseconds, then asks `killpg(group, None)` whether anyone is left, and before the fix someone always was. So the kill now does what Lettuce's git helper learned to do in [Chapter 7](07-ship-it.md): it sends `SIGKILL` to the group again and again until `killpg` answers `ESRCH`, for at most a second. Signalling a group after its leader died is safe because POSIX never reuses a pid while a process group still carries it as its id. The sweep is an `async fn` that sleeps between tries with `tokio::time::sleep`, so it never blocks a runtime worker.

The self-cleaning directory is a small thing that pays off on every error path. Rust has no `finally` block and no manual destructor call; instead the `Drop` trait runs code the instant a value leaves scope, on *every* exit: a normal return, an early `return`, a `?` that bails, or a panic unwinding the stack. Wrap the temp directory in a type whose `Drop` removes it, and a build that succeeds, fails, times out, or panics all leave nothing behind:

```rust
impl Drop for ScopedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
```

This is RAII (Resource Acquisition Is Initialisation, the same idiom C++ uses), and in Rust it's the *default* way to manage a resource, not a pattern you reach for. The directory also gets a random suffix now (`<build_id>-<random>`), because the old path was derived from the context digest, so two concurrent builds of the same context fought over one directory. Distinct directories, cleaned on every path: two bugs closed by one type.

That `Drop` had a cost we didn't see at first ([#1871](https://github.com/reliaburger/reliaburger/issues/1871)). The build runs in an `async fn`, so the value is dropped on a tokio worker thread, and `remove_dir_all` on a context with thousands of files can take most of a second. For that time every other task on the worker waits. The lint that catches blocking file calls in async code (`src/blocking_rule.rs`) can't see this one, because nothing calls `drop` by name: the compiler inserts the call. `Drop` can't be `async` either, so the fix hands the delete to tokio's blocking pool, a set of threads kept for exactly this kind of work:

```rust
fn drop(&mut self) {
    let path = std::mem::take(&mut self.path);
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(path);
            });
        }
        Err(_) => {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}
```

`Handle::try_current` asks whether this thread is running inside a tokio runtime. If it isn't, as in a plain `#[test]`, there's no worker to stall, so the delete runs inline. `std::mem::take` swaps an empty `PathBuf` into the field and hands back the old one. We need that because `drop` only gets `&mut self`, and the closure must own the path: `spawn_blocking` may run it after the `ScopedDir` is gone, so it can't borrow from it. `move` makes the closure take ownership of `path`. The first test dropped a 10,000-file directory on a single-threaded runtime while another task ticked every 5 ms, and failed if the ticker ever stalled past 200 ms. It timed out on busy hosts ([#1978](https://github.com/reliaburger/reliaburger/issues/1978)). Under load the drop never stalled the ticker for more than 11 ms, but creating and deleting the 10,000 files took several seconds on a disk shared with other builds. Fewer files wouldn't do: even 10,000 stalled the old inline delete for only about 280 ms on the Mac, close to the limit, and 1,000 for only 27 ms. A stopwatch measured the disk, not where the delete ran. So the test now asks that question directly, with the `off_runtime::assert_runs_on_blocking_pool` helper from Chapter 15. That helper holds the runtime's only blocking thread, then polls an async block that drops the directory and waits for it to disappear. A delete sent to the pool queues behind the held thread, so on the first poll the directory is still there and the block is `Pending`. An inline delete has already finished by then, so the block is `Ready` and the helper fails. Ten files are enough, and the answer doesn't depend on the clock.

The closure later grew a second line ([#3151](https://github.com/reliaburger/reliaburger/issues/3151)). Every build's directory sits under one shared `$TMPDIR/reliaburger-build`, and nothing removed that, so a node kept an empty directory in `$TMPDIR` forever. Now the drop also calls `std::fs::remove_dir` on the base, which removes a directory only when it's empty: while another build still works there the call fails and the error is ignored, and the last build out takes the base with it. [Chapter 15](15-ready-for-production.md#leave-the-kitchen-clean) tells how the leak was found.

### One table for "who may call this?"

The batch/build authorization fixes above were done handler by handler, each route growing its own `require_system` or `authorize(Deployer)` line. That works, but it leaves the answer to a basic security question (*which principal may call this route?*) scattered across four thousand lines. That kind of rule drifts: add a route, forget the check, and nobody notices until a review, if then.

So the role requirements now live in one table, `ROUTE_MATRIX`, mapping every mounted route to the principal it needs: `Public`, `AnyToken`, `Deployer`, `Admin` or `System`. It doesn't add enforcement (the per-handler checks still do that, and token *scopes* are a later theme); it makes the current rules auditable in one place. The guard that keeps it honest is a test: it scans the router's source for every `.route("…")` and asserts each path appears in the matrix. Add a route without a matrix entry and the test goes red. The point isn't the table; it's that a security-relevant list can no longer fall silently out of date with the code it describes.

## When the leader forgets

Here's a thought experiment. You submit a thousand-job batch, the leader answers "batch 3, accepted", and thirty seconds later the leader restarts. What does `relish batch-status 3` say now?

With the first version of the tracker, one of two things. Either "batch 3 not found": the tracker was a `HashMap` in the leader's process memory, and the process is gone. Or, worse, a summary of somebody *else's* batch: the id counter also lived in that process, so the restarted leader starts handing out 1, 2, 3 again, and the next submission wears your batch's name. The jobs themselves are fine (they run on other nodes and keep running), but every record of what was asked for, and every callback that arrives late, lands in a tracker that has never heard of them. The build registry had the same disease. In-memory bookkeeping in a distributed system isn't bookkeeping. It's a rumour.

The fix is the same move deploys made back in Stage 4: put the state where the cluster already keeps state it can't afford to lose. The Raft state machine grows two fields (`batch_state` and `build_state`, each a monotonic id counter plus the tracked records), and four log entry types: `BatchRegister`, `BatchJobUpdate`, `BuildRegister`, `BuildUpdate`. Registering a batch is now a Raft write whose *response* carries the allocated id, exactly the shape certificate serials already use: the counter increments inside `apply`, serialised by the log, so two concurrent submissions can't race to the same number and a restarted leader continues the sequence from the replicated value instead of starting over. New `RaftRequest` variants are appended, never inserted (the wire is self-describing JSON, but variant discipline costs nothing). The new `DesiredState` fields are required: a snapshot of a different state generation is refused before it's decoded (Chapter 14), so there's no older shape to fill in.

Two details of the state machine are worth pausing on, because they're both about the same rule: **`apply` must be deterministic**. Every replica runs the same entries and must arrive at the same state, or the cluster quietly forks. So the batch record's timestamp travels *in the request*: if `apply` called `SystemTime::now()`, three replicas would record three different times. And garbage collection of old terminal records happens *inside* `apply`, at registration time, keyed on the incoming record's clock: every replica prunes the same records at the same log index. We considered the obvious alternative, a periodic leader-side GC task, and turned it down: a timer is one more moving part, it needs its own leader-election awareness, and pruning exactly when the state grows is both deterministic and sufficient (a retention window plus a cap of fifty terminal records, the same cap deploy history uses).

Durable records make honest reports possible, and honest means *validated*. The report endpoint used to accept anything: any status string, any job name, any batch id, no questions asked, and with the trackers durable, "unknown batch" no longer has the excuse of "maybe the leader restarted". So reports now run through a transition table. The heart of it is one `match` on a tuple:

```rust
let legal = matches!(
    (job.status, status),
    (JobStatus::Pending, _)
        | (JobStatus::Running, JobStatus::Completed | JobStatus::Failed)
);
```

If you haven't seen it, `matches!` is a macro that asks "does this value fit this pattern?" and answers with a `bool`, and the value here is a *tuple*, so one pattern constrains both the current state and the proposed one at once. `|` inside a pattern means "either of these". Everything the table doesn't allow is refused: a forged status string is a 400, an unknown batch or job a 404, a conflicting transition (`completed` → `failed`) a 409. A *duplicate* terminal report, though, is a 200 that changes nothing: reports get retried now, and a retry must be safe to receive twice. Idempotency isn't a courtesy; it's what makes the retries below possible.

Because the other half of the JOB3 finding was delivery. A completion callback was fire-and-forget: one POST, result ignored. Dispatch was too: if the target node was down, its jobs stayed "pending" until the one-hour watch timeout shrugged them into `failed`. Both ends now retry with bounded backoff, and dispatch that exhausts its retries fails the affected jobs immediately, with the truth, instead of letting them age out. But retries only shrink the window; they can't close it. The node could die *after* running the job and *before* any callback lands. For that there's a pull backstop: the leader runs a per-batch watcher that polls the assigned nodes' status APIs (the same instance-status read `relish status` uses), and applies whatever terminal outcomes it finds through the same validated, idempotent report path. Push is the fast path; pull is the guarantee. And because the watcher's identity is just "a task in the leader's process", a restarted leader resumes it lazily: a status read on a non-terminal batch with no live watcher spawns one from the durable record. The integration test for this is pleasingly literal: register a batch in Raft, run its job on another node with the callbacks aimed at a dead port, build a fresh API process over the same council, and watch the batch complete anyway.

Two smaller batch repairs ride along. Unschedulable jobs used to vanish: the response listed them once and the tracker never heard of them; they're now first-class records with a terminal `Unschedulable` status that shows up in every summary. And the job namespace, which used to travel in two independent places (the submission field and the job spec; the agent deployed into one while the watcher matched on the other, stranding the batch for an hour if they disagreed), is resolved once at submit: a conflict is a 400, and the resolved value is written into both places so dispatch, deploy and watching can't diverge. While we were in the area, the allocator's profile groups moved from a `HashMap` to a `BTreeMap`, which closes an old low-priority finding: the same submission now produces the same assignment plan every time, instead of depending on hash iteration order.

(The batch half of this section, `batch_state`, `BatchRegister` and the pull watcher, went with the old engine in 0.2.0; only the shared id counter survives, as `BatchIds`.)

Builds got the same treatment with one extra wrinkle: a build can be submitted to any node, and only the leader can write to Raft. Batch dodges this because submissions are already leader-forwarded; a build has to run where `buildah` is. So build tracking gets a small internal endpoint, `/v1/build/track` (system principal only), that a builder whose council handle is a follower uses to route its register/update through the leader. Reads need no forwarding at all: every council member holds a replica of the state. And "resumes or terminates honestly" for a build means terminates: a `Running` record whose runner is this node, with no live runner task in this process, can only mean the node restarted mid-build, so the first status read rewrites it to `failed: builder restarted mid-build` — durably — rather than serving `running` until the heat death of the universe.

That repair only ran on the runner itself, and only if someone asked there (#2376). A runner node that never came back, replaced under a new name, left its build `Running` on every other node for good, and terminal-only pruning meant the record never left the replicated list either. So did a final write that lost to a leader election: `update_build_state` tried three times in well under a second, then logged and gave up, so the runner's own mirror said `completed` while every other node said `running`. Two changes close it. The build's final state, written once by `run_build`, is now retried for five minutes with a doubling pause capped at ten seconds, long enough for an election; other updates keep the three quick tries, because one of them runs inside a status read. And a `Running` record has a deadline of a day, `RUNNING_BUILD_DEADLINE_SECS`, derived from the `created_at_epoch_secs` it already carried, so `BuildRecord` and the replicated state keep their shape. `BuildRecord::state_at(now)` answers `Failed` past it; a status read on any node reports that, and the next registration writes it, so the record then ages out like any other. The clock it uses on that path is the new record's, as for pruning, so every replica fails the same records. The deadline is a constant rather than a multiple of `[images] build_timeout_secs`, because that setting is per node and replicas must agree. A real result that arrives after its record failed is refused as a transition out of a terminal state, which the failure reason says.

Delegation had a quieter gap, flagged in the review as "probably fine, please check". It wasn't fine. The context blob the CLI uploads is a *bare* blob: no manifest points at it, so the catalogue has no holder record for it, so the heal loop never replicates it. The delegated builder fetches the context from its own local registry, correct in principle, since request-supplied registry endpoints are exactly what the JOB2 fix banned; but its registry has never seen the blob, so the build dies on a 404. The fix keeps the endpoint discipline and moves the bytes instead: before POSTing `/v1/build/run`, the delegating node copies the blob from its own registry to the builder's (both addresses derived from membership plus its own config, a HEAD check first so the copy is idempotent). Delegation also stopped being single-shot: the submit path now walks *all* capable peers, transferring and dispatching to each until one accepts, and only then reports the honest 502 with the last error.

Running the buildah-gated suite for this theme flushed out one more bug, and not where we were looking. Real `buildah push` against Pickle failed with `determining upload URL: http: no Location header in response`, on main too, so the gated end-to-end test had been quietly red for a while. The debug log pointed at the chunked-upload PATCH: the OCI distribution spec says every chunk response carries a `Location` header (the URL for the next chunk or the final PUT), and containers/image 5.29 (the library inside buildah 1.33) started reading it strictly instead of falling back to the original URL. Our PATCH 202 never set one. One header, one line of axum, and the whole build → push → catalogue pipeline works against a modern buildah again. Gated tests only earn their keep if somebody runs them; this is what they're for.

Which leaves signing, and the finding that sounds pedantic until you follow it through. "Required signing is best effort" meant: the build runner asked the agent to sign, the agent generated a *fresh ephemeral keypair*, signed with it, and attached the result. Nothing trusts that key. It's not in any trust policy, it chains to nothing: the signature was cryptographically valid and semantically worthless, and a `require_signatures` cluster would refuse to deploy the image it decorated. Better still, `AttachSignature` for a digest the catalogue didn't know was a silent no-op, so a build could report `completed` having attached its useless signature to nothing at all. Both halves are now honest. The state machine refuses an attach for an unknown digest (the response is `Refused`, and the caller treats it as the failure it is). And the build runner signs with something the cluster actually trusts: it generates a workload CSR, has the council's Workload CA issue a certificate for it (the same CSR path every deployed instance uses), builds a keyless signature over the digest, and *verifies it against the cluster root CA* before attaching, the exact check enforcement will run at schedule time. When `[images.trust_policy] require_signatures` is set, that whole sequence is part of the terminal-state definition: no trusted signature, no `Completed`, and the failure reason says why. On a trust-free cluster the failure is still just a warning, because an unsigned image there is still a useful image.

The CLI got the last crumb of the review: its wait loops. `relish build` polled every two seconds, forever; a build stuck `running` (say, on a node that restarted before this theme) held the terminal hostage until Ctrl-C — and Ctrl-C was the *only* exit. Both `relish build` and the new `relish batch-status --wait` now take a `--timeout` (defaults sized to the server-side limits plus margin), race the poll against `tokio::signal::ctrl_c()` with `select!`, and exit non-zero carrying the last known state, so a timed-out wait tells you where things stood instead of nothing.

## Lessons from the phase

**Optimisation is an audit with a deliverable.** The single most consistent finding of this phase wasn't a speed-up. It was library-not-wired: `add_port_mapping` with no production callers, `VolumeManager` with no production callers, an HTTPS-only pull client that made cluster images undeployable, a CLI that sent job names to a cluster that had never heard of the jobs. Well-tested libraries pass review; only tracing the live path from the user's artefact to the kernel finds the missing arrow. If you take one habit from this chapter: when you're asked to optimise something, first prove it runs.

**Route distributed decisions through the place that already has an order.** The GC couldn't safely delete "one of two copies" until the *decision* went through Raft — not the deletion, the decision. The same shape appears in the heal loop's holder updates and the catalogue commits. Check-then-act across machines is always a race; a total order is the only fix, and you usually already have one.

**Match the dispatch idiom to the workload's lifecycle.** Deploys reconcile (converge on desired state, forever); jobs dispatch (run once, report, done). Stage 4's placements machinery is exactly right for the first and destructively wrong for the second: a completed job looks like drift, a moved assignment kills running work. One crate, two idioms, both correct.

**States that look terminal and aren't.** `stopped` meant "success", except when it meant "failing job between retries". `cache/redis:7` meant the same image as upstream, except when the tag had moved. A snapshot named like a directory was one, except it needed `subvolume delete`. Every one of these was caught by a test that checked the *unhappy* path, and the failing-job watcher bug went from written to caught to fixed inside an hour because the failure test existed before the fix.

**Say what you didn't do.** Cached upstream images are unsigned and exempt from trust policy, written at the exemption. The registry has no auth, so the loopback warning explains the firewall posture. Rootless proxies don't survive adoption; local-origin traffic bypasses the DNAT map; the whitepaper still describes synchronous replication. Each gap is recorded where a maintainer will trip over it. Honest edges are cheaper than surprises.

The roadmap's milestone for this phase reads: port mapping uses O(1) nftables maps, images download from multiple peers in parallel, logs compress 5× with random-access reads. All true. The truer summary: the paths those words describe now actually exist, end to end, with tests standing on each one.

## Where the jobs went next

The batch path in this chapter treats every job as its own record: a spec, a Raft entry per transition, an owner process on the node. That holds up to a few thousand jobs and no further. Making a million cheap meant replacing the record with a template and a count, and the fresh container with a warm or native executor. That work is the 0.2.0 release, and it's the subject of [Chapter 17, "A Million Jobs"](17-a-million-jobs.md).
