# Where the Images Live

Up to now, every node in the cluster pulls images directly from Docker Hub. That works, but it's slow (every node downloads the same layers), fragile (Docker Hub rate limits and outages), and leaks information (your internal image names are visible to the registry).

This chapter builds Pickle, Reliaburger's built-in OCI image registry.

## Why not just use Docker Hub?

Three reasons.

First, speed. A 500MB image pulled from Docker Hub takes seconds over a good connection. Pulled from a node two racks away? Milliseconds. With Pickle, you push once, and the cluster replicates internally. Subsequent nodes never touch the internet.

Second, reliability. Docker Hub has rate limits (100 pulls per 6 hours for anonymous users) and goes down from time to time. When it does, nobody can deploy. With Pickle, your images are stored on cluster nodes. The registry is the cluster.

Third, simplicity. No external registry to manage, no credentials to rotate, no network policies to allow outbound HTTPS to Docker Hub from every node. One less thing to break.

## Content-addressed storage

Every OCI image is a stack of layers. Each layer is a tar.gz file containing filesystem changes. A manifest ties them together: it lists every layer by its SHA-256 digest, plus a config blob that holds metadata (entrypoint, env vars, labels).

Pickle stores blobs by their digest:

```
/blobs/sha256/{hex}/data
```

This layout is the same one our Phase 1 `ImageStore` already uses for Docker Hub pulls. Pickle inherits it. A blob pulled from Docker Hub is immediately visible to Pickle, and vice versa. No copying, no conversion.

The `Digest` type enforces this invariant:

```rust
pub struct Digest(pub String);  // "sha256:abcdef..."

impl Digest {
    pub fn new(s: &str) -> Result<Self, PickleError> {
        // Must be sha256:{64 hex chars}
        Self::validate(s)?;
        Ok(Self(s.to_string()))
    }
}
```

If you try to construct a `Digest` with the wrong format, you get an error at the point of creation, not somewhere deep in a filesystem operation.

## The OCI Distribution API

`docker push` and `docker pull` speak a specific HTTP protocol: the OCI Distribution Spec. Pickle implements the subset that matters for pushing and pulling (no deletes, no cross-repository mounts).

**Pushing an image** takes three steps:

1. Upload each layer blob (POST to initiate, PATCH to send data, PUT to complete with digest verification)
2. Upload the config blob (same flow)
3. Push the manifest (PUT with the full manifest JSON, server verifies all referenced blobs exist)

**Pulling an image** is simpler:

1. GET the manifest by tag or digest
2. GET each layer blob by digest

The handlers are axum routes mounted under `/v2/`. They share the same server as the agent API (`/v1/`), which means authentication, TLS, and connection handling are already in place from Phase 4.

## Upload sessions

Blob uploads happen in chunks. The client initiates a session, sends data in one or more PATCH requests, then finalises with a PUT that includes the expected digest. If the SHA-256 of the received data doesn't match, the upload is rejected.

```rust
pub async fn complete_upload(
    &self,
    upload_id: &str,
    expected_digest: &Digest,
) -> Result<(), PickleError> {
    let data = tokio::fs::read(&upload_path).await?;
    let actual = compute_sha256(&data);
    if actual.as_str() != expected_digest.as_str() {
        return Err(PickleError::DigestMismatch { expected, actual });
    }
    tokio::fs::rename(&upload_path, &blob_path).await?;
    Ok(())
}
```

The rename is atomic on the same filesystem. No partial reads, no corruption.

## Say no before you say Created

Step 3 of the push flow claims the server "verifies all referenced blobs exist". For a long time that was a lie. The first version of `manifest_put` parsed the body on a best-effort basis and returned 201 Created for almost anything: invalid JSON, made-up media types, descriptors pointing at blobs nobody had ever uploaded. Worse, we had a test called `push_manifest_with_missing_layer_returns_400` that asserted *Created* — the test name described the contract we wanted, and the assertion pinned the bug in place. When the Phase 12b review re-read the registry (finding REG3), the fix started by flipping that assertion. Tests first cuts both ways: a wrong test is a bug with a seatbelt on.

The validated contract is short. Before storing or committing anything, a manifest PUT must:

1. Parse as JSON.
2. Carry a known media type — an OCI image manifest, a Docker schema 2 manifest, or an image index / manifest list. The media type can be embedded in the body or arrive in the `Content-Type` header (the spec allows either; buildah tends to use the header).
3. Reference only blobs the registry already holds, with sizes matching what's actually on disk. The OCI push order guarantees blobs land before the manifest, so a missing blob means a broken or malicious client, not bad timing.
4. If pushed by digest (docker pushes the sub-manifests of a multi-arch image as `PUT …/manifests/sha256:…`), the digest must match the bytes.

Each rejection returns an OCI Distribution error body, `{"errors": [{"code": …, "message": …}]}`, because that's the shape docker and podman know how to print. `MANIFEST_BLOB_UNKNOWN` for a missing blob, `MANIFEST_INVALID` for everything malformed. A rejected manifest leaves no trace: no blob written, no tag created — there's a test asserting exactly that, because "validate, then store" is easy to get backwards and the original code did (it wrote the blob first, then looked at the body).

One subtlety worth keeping: the registry stores the manifest's *raw bytes*, not a re-serialisation of what it parsed. Content addressing demands it. If you parse JSON and print it back, key order and whitespace change, the SHA-256 changes, and every client that pulls by digest gets a mismatch. The `manifest_get_returns_byte_identical_body` test pushes a manifest with deliberately quirky formatting and asserts the GET returns it byte for byte.

## Replication

When you push an image, Pickle doesn't just store it locally. The leader's heal loop copies the layers to more nodes (default: 2 total copies) shortly afterwards. If a node dies, the image is still available elsewhere. (The first version replicated before returning success; *Honest push semantics* below explains why it stopped, and *Copies that can still answer* how heal copies now.)

Replication uses the same OCI Distribution API that clients use. Each peer already runs the `/v2/` handlers, so the replicating node simply acts as a push client to its peers. No custom protocol, no new code paths to test.

Peer selection prefers nodes that don't already hold the layers. Before uploading, the replicator sends a HEAD request to check — if the peer already has the layer (from a previous push or pull-through cache), it's skipped. This makes re-pushing an updated image fast: only the changed layers transfer.

## The manifest catalog

Which images exist? Which tags point where? Which nodes hold which layers? All of this is Raft state.

When a push completes, Pickle proposes a `ManifestCommit` to Raft:

```rust
pub struct ManifestCommit {
    pub manifest: ImageManifest,
    pub tag: String,
    pub holder_nodes: BTreeSet<u64>,
}
```

The state machine applies it: stores the manifest, creates the tag→digest mapping, and records which nodes hold each layer. Every council member has the same view. When a worker needs an image, it reads the Raft state to find a peer that holds it.

## Garbage collection

Disk space isn't infinite. Cleanup comes in two steps, and keeping them apart is the point. **Expiry** decides an *image* is gone: a manifest that has had no tag for `gc_retain_days` (default 7) leaves the Raft catalogue, unless an app or job pins it. Tags themselves don't last for ever either: each repository keeps its newest `keep_tags` (default 50), and older ones lose their tag and expire the same way. **GC** then deletes *blobs* nothing references any more, with three safety rails:

1. **Reference protection.** A blob any catalogued manifest references is never deleted. The Raft state machine checks this when it approves a deletion, not just the node that asked.
2. **Sole-copy protection.** A blob is deleted from a node only while some other node also holds it. You can't accidentally destroy the last copy.
3. **Orphan grace.** A blob with no holder record that's younger than an hour is left alone: it's probably part of a push still in flight. One kind of untracked blob is kept however old it is: the binary of a rolling upgrade, while the upgrade is active ([chapter 14](14-changing-the-tyres.md#a-binary-nobody-tracks) has why).

The order matters. A node first *nominates* the blobs it would delete and proposes them to Raft as a `GcReport`. The state machine approves only those that pass the rails above and removes this node from their holder sets. Only then, and only for the approved blobs, does the node delete anything from disk, re-checking references once more as it goes (`PickleState::collect_garbage`). Because Raft proposals are serialised, two nodes can't simultaneously believe they're "not the sole copy" and both delete. "Expiry, then GC" is the 0.2.1 design; the story of how the first version never collected anything is in *Copies that can still answer*, below.

## Reachability is the whole game

In a content-addressed store, garbage collection has exactly one job: compute the set of blobs reachable from the roots, and delete the rest. That's it. There's no reference counting, no ownership, no "who allocated this". If a digest is reachable from something that matters, it stays; if not, it goes. Which means the entire correctness of GC hangs on one question: did you enumerate the roots completely?

We didn't. For over six phases, `ImageManifest::all_digests()` returned the config digest and the layer digests — the blobs you need to *run* the image. But `manifest_put` also stores the manifest's own raw bytes as a content-addressed blob, because `docker pull` fetches the manifest by digest and content addressing wants the exact bytes back. That blob was in GC's swept set (it's on disk, `list_blobs` finds it) but never in the protected set. Holder tracking skipped it too, so the replication loop never copied it anywhere, and to the arbiter it looked like an untracked orphan. The one-hour orphan grace window kept it alive between sweeps on a busy registry, which is why nobody noticed. Wait past the grace window, run GC, and the tagged manifest's own bytes vanish. The catalogue still lists the tag; the GET returns 404. Every layer perfectly preserved, image unpullable. (Finding REG1 in the Phase 12b review — the only P0 the re-validation confirmed at full strength.)

The fix is one authoritative definition of "everything this tag pins":

```rust
/// Every digest this catalogue entry pins in the blob store: the
/// manifest's own blob, then the config and layers.
pub fn referenced_digests(&self) -> Vec<&Digest> {
    let mut digests = vec![&self.digest];
    for digest in self.all_digests() {
        if !digests.contains(&digest) {
            digests.push(digest);
        }
    }
    digests
}
```

Then an audit of every `all_digests()` call site, asking each one: do you mean "blobs to unpack" or "blobs this tag keeps alive"? GC protection, holder commits, the heal loop, peer pulls and "is this image fully local" all mean the latter and moved over; unpacking a rootfs still means the former and didn't. The audit is the real lesson. The bug wasn't a clever race — it was a set with one missing element, duplicated informally across five call sites. When one notion ("what does a tag pin?") lives in many places, they *will* drift; give it a name and a single function, and the compiler keeps the call sites honest.

There's an upgrade wrinkle. Catalogues persisted before the fix have no holder entry for manifest blobs — on disk they still look like orphans. Two properties make the old data safe without a migration. GC protection is computed from the catalogue's manifests, not from holder entries, so the manifest digest is protected the moment the new code loads an old catalogue. And the heal loop treats "no recorded holders" as "zero copies", the most urgent rarest-first case, so the next tick replicates the manifest blob and records real holders. Heal, don't collect: when old state is ambiguous, converge it towards safety rather than assuming the worst interpretation. A fixture test pins this — it rewrites a freshly persisted catalogue into the old shape, reloads it, and asserts GC keeps the blob while one heal tick restores redundancy.

The acceptance test for the whole story reads like the incident report we never had to write: push an image, run GC with the grace window at zero, assert the manifest GET still returns the exact pushed bytes, then have a second node pull the image from the first — manifest blob included — and serve the manifest itself.

## Peer pull, and a note on the pull-through cache

Once an image is in the catalog, a worker that doesn't hold it locally fetches the layers from a peer that does. `pull.rs` reads the Raft layer-holder set, picks a peer, and downloads each missing blob over the same `GET /v2/{repository}/blobs/{digest}` endpoint, verifying the digest before storing. That's live in Phase 5 — push once, and every other node pulls internally.

The tempting next step is a *pull-through cache*: your apps reference `alpine:latest` or `nginx:1.25`, and the first node to need one transparently pulls it from Docker Hub (via the `oci-client` crate from Phase 1), stores the layers, and commits the manifest to Raft so the next node gets it from a peer. The plumbing is sketched in `pull.rs`, but wiring it end to end — intercepting the miss, caching upstream, committing to Raft — is deferred to Phase 12. For now, public base images are still pulled from Docker Hub per node; only images you've explicitly pushed to Pickle replicate across the cluster. We'll come back to it in Chapter 12.

(It landed there: the cache stores upstream images under `cache/<host>/<repository>` and serves them from peers. And since 0.1.6 an apply binds every tag to a digest, so the cache and every node agree on which bytes `nginx:1.25` means. Chapter 10's "A tag is a promise nobody keeps" tells that part.)

## How it compares to Docker Hub

Let's walk through what deploying an image looks like with Docker Hub versus Pickle.

**Docker Hub workflow:**

1. Build your image locally
2. `docker login` (hope your credentials haven't expired)
3. `docker tag myapp:v1 myorg/myapp:v1`
4. `docker push myorg/myapp:v1`
5. On every cluster node, `docker pull myorg/myapp:v1` (hope Docker Hub is up, hope you haven't hit the rate limit)
6. If you're on a private repo, configure registry credentials on every node
7. Set up network policies to allow outbound HTTPS to `registry-1.docker.io` from every node

**Pickle workflow:**

1. `docker login node-1:5050` once, with a Reliaburger API token as the password
2. `docker push node-1:5050/myapp:v1` (Pickle's OCI API on any node), or skip docker entirely with `relish build`
3. Done. Pickle replicates internally. Every node can pull from its peers.

One login, with a token the cluster already issues. No second account, no rate limits, no outbound internet from worker nodes. (How that login works, and why it only works over TLS, comes later in the chapter.)

Now, Docker Hub does things Pickle doesn't try to do. It's a public registry with millions of images. You can browse, search, read READMEs, check vulnerability scans. Pickle is a private cluster registry, not a community marketplace. For public base images like `alpine` or `nginx`, you still reference Docker Hub in your config. The pull-through cache handles the rest.

The real comparison isn't features. It's operational burden. Docker Hub is a dependency you manage. Pickle is infrastructure you already have.

## What happens when Docker Hub goes down

It's happened before. In November 2020, Docker Hub had a major outage that broke CI/CD pipelines across the industry. In 2023, rate limiting changes caught teams off guard when their automated builds suddenly started failing with 429 responses. These aren't hypothetical risks.

When your registry is external, your deploy pipeline inherits its uptime. Docker Hub goes down? You can't deploy. Your cloud provider's container registry has a bad day? Same story. You're at the mercy of someone else's infrastructure.

With Pickle, the cluster *is* the registry. If the cluster is up, the registry is up. There's no separate SLA to track, no status page to monitor, no fallback to configure — for the images you've pushed. Build and push your own apps to Pickle and a Docker Hub outage can't stop you redeploying them; they live on cluster nodes and replicate between peers.

Public base images are the caveat until Phase 12. Today a node still pulls `nginx:1.25` from Docker Hub the first time it needs it. Once the pull-through cache lands, that first pull caches into Pickle and every subsequent deploy on any node comes from a peer — at which point Docker Hub could vanish and your existing deployments wouldn't notice. For now, the honest story is: your own images are outage-proof, public base images aren't yet. (Phase 12 closed that gap; with the cache on, a public image is outage-proof from its first pull.)

## Volume size enforcement

Phase 1 added volume support with `VolumeSpec.size`, but the size field was ignored. Phase 5 enforces it.

On Linux, managed volumes with a size limit get a loop-mounted ext4 filesystem. The node creates a sparse file of the specified size, formats it with ext4, and mounts it. Writes that exceed the quota fail with ENOSPC — the kernel enforces it, not us.

The full volume name matters when we name its image. `/data.a` gets `data.a.img`, and `/data.b` gets `data.b.img`. Replacing the extension would give both volumes `data.img`, so provisioning the second could format the first volume's data. We append the suffix instead, and use the same derivation during remount and retirement.

Before creating any managed volume for an app, we check the whole layout. Mount directories, images, metadata sidecars and temporary snapshot restore paths must neither coincide nor contain one another. `/data` alongside `/data.img` is unsafe too: the second mount directory occupies the first image's name. Configuration admission rejects these layouts, and the agent repeats the check before touching storage. The Linux regression writes separate sentinels to two dotted volumes, unmounts both, then remounts them to check that each still owns its data.

A mount is kernel state, though, and kernel state doesn't survive a reboot. We only mounted the image when the volume was first created. The V02 soak stopped and started the whole cluster, and the writer app came back to an empty `/data`: its image sat unmounted beside a bare directory, the container wrote into that directory on the root filesystem (with no size limit at all), and 36,318 acknowledged lines were hidden rather than lost. Provisioning an existing loop volume now mounts its image again when it isn't mounted. If something already wrote into the bare mountpoint, it refuses and says so, because mounting over those files would hide them just as quietly.

The same soak found a smaller trap in a new loop volume. `mkfs.ext4` leaves `lost+found` behind, so the app never sees an empty directory. The official Redis entrypoint only takes over its data directory when it holds nothing but `*.rdb` files and `appendonlydir`; anything else and it prints a notice, drops to the `redis` user and fails with "Permission denied". Postgres's `initdb` flatly refuses a non-empty directory. We remove `lost+found` right after mounting, so a new volume looks exactly like a Docker volume does. `e2fsck` makes a fresh one if it ever needs it.

The record beside each volume, `data.volume.json`, turned out to carry more weight than it looked. It's how provisioning knows a volume already exists, so it's also the only thing standing between a loop image full of data and `mkfs.ext4 -F`. Three things were loose ([#2000](https://github.com/reliaburger/reliaburger/issues/2000)). The record was written to a temporary file and renamed, with no `fsync`, so a power cut soon after could leave it empty. Reading it turned *every* failure into "no record", and no record meant "new volume". And `setup_loop_mount` never asked whether the image was already there: `fallocate` keeps an existing file, and `-F` tells `mkfs` to format it without asking.

Each gets its own fix. The record now goes through the same durable write as the node's identity files: write a temporary file, `sync_all` it, rename it, then sync the directory so the rename itself survives. Reading it returns a `Result<Option<VolumeSidecar>, VolumeError>`, and the three states mean three different things:

```rust
fn read_sidecar(host_path: &Path) -> Result<Option<VolumeSidecar>, VolumeError> {
    let path = VolumeManager::sidecar_path(host_path);
    crate::durable::read_json_if_exists(&path, SIDECAR_LIMIT, crate::durable::Access::Regular)
        .map_err(|error| VolumeError::UnreadableRecord {
            path: path.display().to_string(),
            reason: error.to_string(),
        })
}
```

`Ok(Some(_))` is a provisioned volume, `Ok(None)` is no record at all, and `Err(_)` is a record we can't trust, which stops the start with a message naming the file. The old `Option` had only two states, so "missing" and "damaged" had to share one, and they shared the dangerous one. A type with a slot for each answer makes the caller say what it does with each; `?` passes the error up, and nothing formats anything.

Last, the image is created with `OpenOptions::new().create_new(true)`, Rust's spelling of `O_CREAT | O_EXCL`: it fails with `AlreadyExists` instead of opening a file that's already there. An image with no record is either the leftover of a crash between formatting and recording, or a populated volume whose record was lost. Bun can't tell which, so it refuses and leaves the call to the operator. Just before `mkfs.ext4 -F` runs, a second check reads the image's first megabyte and refuses if any byte isn't zero, so `-F` only ever formats a blank file. Both helpers carry `#[cfg_attr(not(target_os = "linux"), allow(dead_code))]`: only the Linux build calls them outside tests, and the attribute applies `allow(dead_code)` on every other target, so macOS builds don't warn about them. The gated regression provisions a 16 MiB loop volume, writes to it, unmounts it, deletes its record and provisions again: the second call fails, and the data is still in the image.

Refusing an existing image has a cost the first version missed, and review caught it. If `mkfs` or `mount` fails on a volume's very first start, the image this call just claimed stays behind with no record, maybe still mounted, and every retry refuses it for good. So the claim now comes with an undo. `setup_loop_mount` claims the image, then runs everything else in a helper, and on any error it unmounts the image if it got that far and deletes it:

```rust
claim_loop_image(&img_path)?;
if let Err(error) = self.format_and_mount(path, &img_path, size_bytes) {
    self.abandon_loop(path);
    return Err(error);
}
```

That's safe because nothing has used the image yet: the record that would let a container mount it is written last, and a failure there runs the same undo. Splitting the steps into a helper keeps the cleanup in one place. Inside `format_and_mount`, `?` returns at the first failure, and the single `if let Err` above sees it, whichever step failed. A crash can still land between the claim and `mkfs`, where no cleanup runs. That leaves an image that is still all zeros, so `claim_loop_image` takes back a blank image instead of refusing it. Blank means no filesystem, so there's no data to lose. The test needs failures that a real system won't produce on demand, so `VolumeManager` grows a test-only hook, `loop_fault: Option<fn(LoopStep) -> bool>`, behind `#[cfg(test)]`. It doesn't exist in a release build at all. The gated test fails the first start before formatting, after mounting and before recording, and checks each time that nothing is left mounted, the image is gone, and the next start provisions the volume.

On macOS, there's no loop mount. Reliaburger creates a plain directory and logs a warning. Size limits are soft-only on macOS. This is a development convenience, not a production limitation — production clusters run Linux.

## Whose volume is it?

Chapter 1 put every Runc container in a user namespace: container uid 999 is host uid 2,000,000,999, and container root is nobody special on the node. That fixed a lot, and broke volumes on the spot. Bun creates `/var/lib/reliaburger/volumes/default/redis/data` as root, bind-mounts it at `/data`, and Redis's entrypoint tries to `chown` it to the `redis` user. Inside a user namespace, `CAP_CHOWN` only works on files whose owner the namespace maps. Host root isn't mapped. `chown: Operation not permitted`, and Redis never starts.

Docker's `userns-remap` answers this by chowning a new volume into the remapped range. Kubernetes answers with `fsGroup`, which makes a volume group-owned by a chosen gid and adds that gid to every container in the pod. We copied Docker. A Reliaburger app has one process user, and images that switch users (Redis, Postgres) start as root and hand their data directory over themselves, which works as soon as container root owns the directory. So there's no `fs_group` field, and `relish import` warns that it dropped one.

The interesting part is *when* to chown. Every start? Redis's entrypoint gives `/data` to uid 999; Bun giving it back to root on the next start would fight it, and a recursive `chown` of a 200 GB volume on every restart is a long way to wait. Only when the volume is empty? A loop-mounted ext4 volume is born with `lost+found` in it. So the provisioning sidecar next to the volume (the one that already records its backend) now also records who we handed it to, and a small pure function decides:

```rust
pub fn plan_ownership(
    recorded: Option<VolumeOwner>,
    root: VolumeOwner,
    wanted: VolumeOwner,
) -> OwnershipPlan {
    let root_mapped = super::userns::container_id(root.uid).is_some()
        && super::userns::container_id(root.gid).is_some();
    match recorded {
        _ if !root_mapped => OwnershipPlan::HandOver,
        None => OwnershipPlan::HandOver,
        Some(previous) if previous == wanted => OwnershipPlan::Keep,
        Some(previous) => OwnershipPlan::Rehome { from: previous },
    }
}
```

The `if` after a pattern is a *match guard*: the arm only matches when the condition holds too, and the arms are tried top to bottom. `_ if !root_mapped` matches any `recorded` value, so it catches a root that nothing in the container range owns (a snapshot restored from before the first mount, say) before the other arms get a look. Because `OwnershipPlan` is an enum, the caller's `match` on the result must handle `Keep`, `HandOver` and `Rehome`, and the compiler says so if a fourth variant ever turns up.

`Rehome` is the image-`USER`-changed case. It moves only what the previous user owned, using the same tree walk as `HandOver` with a different rule:

```rust
fn chown_tree(
    root: &Path,
    new_owner: &dyn Fn(VolumeOwner) -> Option<VolumeOwner>,
) -> Result<(), VolumeError>
```

`&dyn Fn(...)` is a borrowed *trait object*: any closure with that signature, called through a pointer, much like passing a function pointer plus a context in C. `HandOver` passes `&|_| Some(wanted)` (everything goes to the new user), `Rehome` passes a closure that returns `None` for files the old user never owned. The walk uses `symlink_metadata` and `lchown`, so a symlink the container planted pointing at `/etc/shadow` gets its own ownership changed, not its target's.

Host-path volumes (`source = "/srv/import"`) get none of this. They're the operator's directories, and silently chowning `/srv/import` to uid 2,000,000,999 is exactly the kind of surprise an orchestrator shouldn't spring. Bun checks the mode bits instead and, if the container's user plainly can't write, logs which host uid to `chown` the directory to. It still starts the container, because plenty of host mounts are only ever read.

The proof is a gated test that runs the real Redis image with `--appendonly yes` over a managed volume: first as uid 999 directly (so no entrypoint `chown` can paper over a missing hand-over), writes a key, restarts, reads it back, then restarts as image root and reads it again.

### Which directories are Bun's?

Two questions decide whether a directory gets chowned: is it a managed volume, and is the path to it the path we think it is? Bun used to answer both by looking at the disk. A bind source with a `<name>.volume.json` beside it counted as managed, wherever it was, host paths included. And a volume's path was built by `join`ing its mount path onto the volumes directory and handing the result to `create_dir_all`, which follows symlinks like any other path lookup.

The second answer is the subtle one. Everything inside a managed volume belongs to its container, symlinks included. A new volume whose mount path runs through an older volume of the same app (`/data/cache` after `/data`) is resolved through whatever that older container left there. The overlap check from earlier in this chapter doesn't see it: it compares the volumes of one spec, and this layout spans two deploys.

Now each question gets an answer that doesn't depend on what a container wrote. Which mounts are managed is recorded when the OCI spec is built: `build_mounts` returns the mounts *and* a `Vec<ManagedVolumeMount>` naming the volumes directory and source of each managed volume, and `OciSpec::managed_volumes` carries that list to Runc. Runc hands over exactly those. Every other bind source is a host path, whatever sits beside it. The field isn't part of the OCI runtime spec, like `port_mapping` before it, and `#[serde(default, skip_serializing_if = "Vec::is_empty")]` keeps a spec with no managed volumes byte-for-byte what it was.

The path is resolved one component at a time, from the volumes directory down:

```rust
let relative = managed_relative_path(namespace, app_name, mount_path)?;
let host_path = resolve_volume_path(&self.volumes_dir, &relative, PathWalk::Create)?;
```

`managed_relative_path` refuses anything but plain names, and `resolve_volume_path` walks them with `symlink_metadata`, which describes a symlink rather than its target. It refuses a component that is a symlink, isn't a directory, or is itself a volume (it has a record beside it) or a snapshot restore's copy of one. It makes missing parents with `create_dir`, one name at a time, never `create_dir_all`. A new volume over a directory that already holds an older one is refused too, since the new container would mount the older volume, record and all. The hand-over runs the same walk in `PathWalk::Check` mode before it chowns anything.

Checking a path and using it a moment later is normally a race. Here it isn't one, and the reason is the rule itself: every directory the walk accepts is outside every volume, so no container can write to it, and no container can swap one for a symlink between the check and the use. The rule that stops a path through a volume is also what makes the check safe to trust. The tests set up each layout: a symlink inside an older volume, a plain directory inside one, an older volume inside the new path, a symlinked namespace, parent or leaf, and a record copied beside a host directory. Each must leave the host directory exactly as it was.

### A host path is a tenant boundary

That shared id range has a sharp edge, and the 0.2.0 audit found it. Every rootful container on a node maps into the same 2,000,000,000 range: that's what keeps the unpacked image cache shareable. Managed volumes are chowned into that range. So container root in team A's app and container root in team B's database are the same host uid. Now picture a deployer whose token only reaches namespace `team-a`:

```toml
[app.thief]
image = "busybox:1.36"
namespace = "team-a"

[[app.thief.volumes]]
path = "/steal"
source = "/var/lib/reliaburger/volumes/team-b/db"
```

Apply checked only `deploy` in `team-a`, which the token has. The node bind-mounted `source` exactly as written, read-write, and the files were already owned by the uid container root runs as. Team B's database was team A's to read or rewrite. The namespace boundary held everywhere except on the disk.

We closed it with two gates, because each covers a different hole. The first is at apply: an app with any `source` (on a volume or a `config_file`) now counts as host access, the same as an `exec` binary or an inline `script`, so a token with a `[permission]` block needs `host-exec` as well as `deploy`. `AppSpec` grew two small methods for it:

```rust
pub fn host_path_sources(&self) -> impl Iterator<Item = &std::path::Path> {
    self.volumes
        .iter()
        .filter_map(|volume| volume.source.as_deref())
        .chain(
            self.config_file
                .iter()
                .filter_map(|file| file.source.as_deref().map(std::path::Path::new)),
        )
}

pub fn needs_host_access(&self) -> bool {
    self.exec.is_some() || self.script.is_some() || self.host_path_sources().next().is_some()
}
```

`impl Iterator<Item = &Path>` in return position means "some iterator type I won't name". The real type is a long nest of `Chain<FilterMap<...>>` adaptors, and the caller doesn't care. Nothing runs until somebody pulls from it, so `needs_host_access` asks for one item with `.next()` and stops: it doesn't build a list just to check whether it's empty.

Permissions are opt-in, though. A token with no `[permission]` block passes `authorize_permission` untouched, so the first gate does nothing for most clusters. The real default-deny is the second gate, on the node. `[storage] allowed_host_paths` in `node.toml` lists the prefixes a `source` may come from, empty by default, the way `[process_workloads] allowed_binaries` lists the host binaries an `exec` app may run. The supervisor checks every `source` before it creates an instance, through a `HostPathPolicy` built from the node config:

```rust
pub fn admit(&self, source: &Path) -> Result<ApprovedHostPath, HostPathRefusal> {
    // ... refuse a relative path or any `..` component first ...
    let resolved = resolve(source);
    if let Some(directory) = self
        .protected
        .iter()
        .find(|directory| resolved.starts_with(directory) || directory.starts_with(&resolved))
    {
        return Err(HostPathRefusal::Protected {
            path: source.to_path_buf(),
            directory: directory.clone(),
        });
    }
    if self.allowed.iter().any(|prefix| resolved.starts_with(prefix)) {
        Ok(ApprovedHostPath(resolved))
    } else {
        Err(HostPathRefusal::NotAllowed {
            path: source.to_path_buf(),
        })
    }
}
```

Three details carry the weight. `Path::starts_with` compares whole components, not bytes, so `/srv/import-evil` isn't under `/srv/import`; a string `starts_with` would have let it through, which is exactly the bug you'd write in C with `strncmp`. `resolve` canonicalises the longest part of the path that exists, so a symlink planted inside an allowed directory counts as the place it points at. And the protected check runs both ways. The node's own directories (the five `[storage]` ones, the identity and script directories, wherever the master key lives) are refused when the `source` sits under them, and also when the `source` *contains* them. An operator who lists `/var/lib` for convenience still can't hand anyone `/var/lib/reliaburger`.

The first version stopped there: it checked the resolved path and then let runc mount `source` as written. Anyone who could write inside an allowlisted directory could point a symlink somewhere harmless, wait for the check, and swap it before the mount. So `admit` doesn't answer yes or no any more. It hands back the path it checked, wrapped in a newtype:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedHostPath(PathBuf);
```

The field is private to the module, so nothing outside `host_paths.rs` can build one. In C you'd pass a `char *` and trust a comment that it had been checked; here, holding an `ApprovedHostPath` is the proof, because `admit` is the only way to get one. `approve_app` runs `admit` over every `source` and returns the spec to build the container from:

```rust
pub fn approve_app<'a>(&self, spec: &'a AppSpec) -> Result<Cow<'a, AppSpec>, HostPathRefusal> {
    if spec.host_path_sources().next().is_none() {
        return Ok(Cow::Borrowed(spec));
    }
    let mut approved = spec.clone();
    for volume in &mut approved.volumes {
        if let Some(source) = &mut volume.source {
            *source = self.admit(source)?.0;
        }
    }
    // ... the same for each config_file source ...
    Ok(Cow::Owned(approved))
}
```

`Cow` ("clone on write", from `std::borrow`) is an enum holding either a borrow or an owned value. Most apps have no host path, so they come back as `Cow::Borrowed` and cost nothing; only an app with a `source` pays for a copy, whose sources are the resolved paths. The lifetime `'a` says the borrowed case lives as long as the `spec` passed in. A `Cow<AppSpec>` derefs to `&AppSpec`, so the caller hands `&spec` to the OCI builder whichever case it got. A config-file `source` is a `String`, so a resolved path that isn't valid UTF-8 is refused rather than mangled.

The agent calls this through `WorkloadSupervisor::approve_host_paths` right before it builds each OCI spec: for a fresh instance, and for every rolling or blue-green replacement. That second call site fixed a hole of its own. Replacements never went through `admit_app`, so adding a `source` to an app that was already running skipped the allowlist entirely. Now there is one rule: no OCI spec for an app is built from a `source` the policy hasn't just approved.

That shrank the race without closing it. The mounted path had no symlinks when it was checked, but runc mounted it by name later, after the image pull, and again on every restart, which reuses the stored spec. If someone with write access to an allowlisted directory replaced a directory on the resolved path with a symlink in between (or created a source that didn't exist yet as one), the kernel followed it. For a while we accepted that, and the manual said so. Then the features review decided the row couldn't be Ready with a documented hole in it (#2644).

The textbook fix is to stop passing names. Open the path once, without following links, check what you opened, and mount *that*: the open file descriptor, not a string the kernel resolves again. Linux has two ways to open without following links. `openat2(2)` with `RESOLVE_NO_SYMLINKS` does it in one call, from kernel 5.6. The older way is to walk the path yourself, one `openat(2)` per component, each with `O_NOFOLLOW`. The trouble is the second half: runc's bundle format is a JSON file of mount *paths*, and there's no field for "this descriptor".

There is a path that names a descriptor, though. Every open file a process holds shows up as `/proc/<pid>/fd/<n>`, and those entries aren't ordinary symlinks. The kernel calls them magic links: resolving one doesn't read a name and look it up again, it jumps straight to the file the descriptor refers to, wherever it lives now and whatever has been renamed since. So the first version of the fix wrote Bun's own `/proc/<pid>/fd/<n>` into `config.json` as the mount's source and held the descriptor open while runc started. The unit tests passed. The swapped-symlink test on a real runc passed too, because the swap now failed the start. And the plain happy-path test failed:

```text
error mounting "/proc/498688/fd/11" to rootfs at "/work": ... flags=MS_BIND: invalid argument
```

runc does its mounts from `runc init`, which runs in the container's new mount namespace. A descriptor Bun opened points at a mount in *Bun's* namespace, and the kernel refuses to bind-mount from a mount that isn't in the caller's own namespace. That's an `EINVAL` with no further explanation, and no unit test on a Mac was ever going to find it.

So the fix takes the other route the issue suggested. Bun can bind from its own descriptor, because Bun is in Bun's namespace. Just before `runc run`, `grill::host_mounts` opens each approved source, bind-mounts `/proc/self/fd/<n>` onto a staging point inside the instance's bundle (`host-paths/<mount index>`), and rewrites that mount's `source` in `config.json` to the staging point. runc still mounts by name, but now the name is in a directory only root can write, and what's mounted there is the object Bun opened. When runc reports the container running (or gone), Bun detaches the staging points. The container keeps its mount, which is its own copy in its own namespace.

The walk is plain `nix` calls:

```rust
let directory = REFERENCE | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
let mut current = open("/", directory, Mode::empty()).map_err(failed)?;
let last = names.len().saturating_sub(1);
for (index, name) in names.iter().enumerate() {
    let mut flags = REFERENCE | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    if index < last {
        flags |= OFlag::O_DIRECTORY;
    }
    current = openat(&current, *name, flags, Mode::empty()).map_err(failed)?;
}
let kind = fstat(&current).map_err(failed)?.st_mode & SFlag::S_IFMT.bits();
if kind == SFlag::S_IFLNK.bits() {
    return Err(PinError::Symlink { path: path.to_path_buf() });
}
Ok(current)
```

`REFERENCE` is `O_PATH` on Linux: a descriptor that names the object without opening it for reading, so Bun can pin a directory it couldn't list. `O_NOFOLLOW` refuses a symlink as the last component and `O_DIRECTORY` makes every earlier one a real directory, so a link anywhere on the path fails the walk. One trap: with `O_PATH`, `O_NOFOLLOW` doesn't fail on a symlink, it opens the link itself. Hence the `fstat` at the end.

Look at the line `current = openat(&current, ...)`. In C this is a leak waiting to happen: you'd need a `close(prev)` after every step, and on every error path. Here `current` is an `OwnedFd`, which closes its descriptor when it's dropped. Assigning the new one drops the old, and `?` returning early drops whatever is held at that moment. The borrow `&current` is fine as an argument because `openat` only needs it for the duration of the call (its parameter is `impl AsFd`, "anything that can lend a descriptor"); the compiler checks that the borrow ends before the assignment replaces it.

The staging points have to outlive the call that makes them, and then go away. That's a job for `Drop` again. `StagedSources` holds the list of mount points, and its `Drop` detaches each one, so the launch only has to keep it alive for as long as runc needs it:

```rust
let _staged = match stage_host_paths(runtime.rootless, bundle, sources).await? {
    Ok(staged) => staged,
    Err(error) => {
        return Ok(Some(RuncRunFailure::Failed(error.to_string())));
    }
};
```

Note `_staged`, not `_`. A binding named `_staged` is a real variable that lives to the end of the block, and the leading underscore only tells the compiler we never read it. A bare `_` isn't a binding at all: the value would be dropped on the spot, detaching every staging point before runc ran, and each mount would fail. It's the same distinction that bites people with lock guards (`let _ = mutex.lock()` unlocks straight away).

`Drop` doesn't run if Bun is killed, though, and a staging point left mounted inside a bundle is a trap: `std::fs::remove_dir_all` doesn't stop at mount points, so removing that bundle would walk into the operator's directory and delete it. Forgetting a retired bundle now detaches whatever is under `host-paths` first, and staging a new launch detaches anything left at its staging point before mounting there.

The staging code takes the mount itself as a parameter, `bind: impl FnMut(&OwnedFd, &Path)`, and production passes `bind_descriptor`, the one function that calls `mount(2)`. That's what lets the unit tests run without root, on a Mac, and it's what lets them put the swap exactly where the race was: inside `bind`, after the open and before the mount.

Why not `openat2`? It would save a few syscalls and give us `RESOLVE_BENEATH` for free, but the walk works on every kernel Bun supports and on macOS, where the unit tests run, and it doesn't need `RESOLVE_BENEATH`: the path it walks is the one the policy already approved, so getting there without a symlink means getting to the approved place. And why not leave the paths alone and only check again just before runc runs? Because that's the same race with a shorter window. Any check that ends in a name has a gap after it.

That last point is also the honest limit of the fix. Rootless Bun can't mount anything, so it can't stage. On a rootless node it does exactly the check we just called a shorter window: it re-opens each path without following links a moment before `runc run`, fails the start if one has become a symlink, and leaves runc to mount by name. The gap is now milliseconds instead of an image pull, but it's still there, and the manual says so.

Two other details. Only the mounts the spec records in `host_path_sources` are staged: the node's own bind mounts (managed volumes, inline config files, the identity directory) live in directories no tenant can write. And a refused stage is a failed start with the path in its reason, not a refused app. The restarts that follow ask the policy about the stored path again, and either the policy refuses it or the open fails once more, since that path still runs through a link, until a deploy resolves the source afresh. That's deliberate: the approved path is the one thing we know was checked, and quietly following the new link on a restart would be the old race back again.

The tests replay the race in order. `a_directory_swapped_for_a_symlink_after_the_check_is_never_staged` has the policy approve `allowed/data`, swaps that directory for a link to a `secret` directory the policy refuses, and expects staging to fail with nothing bound and `config.json` unchanged. `what_is_mounted_is_the_directory_that_was_opened_not_what_the_name_holds_later` swaps inside `bind` and checks that `bind` was still handed the approved directory's device and inode. On Linux, `runc_never_mounts_a_host_path_swapped_for_a_symlink_after_the_check` in `tests/owned_runc.rs` runs the real thing: it creates a container, swaps the directory between create and start, and checks that the container never wrote into `secret`. Before the fix that test failed, because the container wrote straight through the link. `runc_mounts_an_approved_host_path_through_a_staging_point_it_then_detaches` is the one that caught the namespace problem: the container reads the approved directory, the staging point is gone from the node's mount table once the start returns, and a file written after that still reaches the container. `forgetting_a_bundle_detaches_a_leftover_staging_point_before_removing_it` mounts a leftover staging point by hand, forgets the bundle, and checks the operator's file is still there.

## Letting a volume go

Everything so far is about keeping a volume. `relish stop` keeps it, so the app finds its data when it comes back. `relish delete` keeps it too, because deleting the wrong app is an easy typo and its database shouldn't go with it. That leaves a gap ([#2121](https://github.com/reliaburger/reliaburger/issues/2121)): once an app really is gone, nothing removes its volume. The only way out was `rm -rf` on the node, which is exactly the kind of command that takes the wrong directory with it.

So removal is its own command, and it has to be explicit in four ways. It names one volume: app, namespace, mount path and node. It asks first. It only removes what Bun made. And it refuses while any app still has a claim on that copy.

### Who still claims it?

A managed volume lives on one node, and the council only knows that indirectly. `last_placed_nodes` (from earlier in this chapter) remembers where a stopped app ran, and `relish delete` clears it. So the question "does anything still use this volume?" is answered from the desired state, one copy at a time, by a pure function:

```rust
pub fn volume_ownership(
    apps: &[DesiredAppEvidence],
    node: &str,
    namespace: &str,
    app: &str,
    path: &str,
) -> VolumeOwnership
```

`VolumeOwnership` has three variants, two of which hold enums of their own. `Claimed` holds a `VolumeClaim`: the app is placed on that node, or it's waiting for room and will start there again, or it declares the volume and the cluster records no node for it (a standalone node, or a daemon set), so this copy may be the one it mounts. `Unclaimed` holds why not: the app was deleted, it no longer declares that mount path, or it keeps its volume on other nodes now and this copy was left behind. Each variant carries what its message needs, such as the node or the list of homes, so the refusal can say "prod/web is placed on node-2" without a second lookup. When in doubt the answer is `Claimed`. A removal that's refused can be retried; a removal that shouldn't have happened can't be undone.

The third variant, `Stopped { node }`, is the one we got wrong at first. Our first version counted a stopped app's volume as claimed, because `relish stop` keeps the app's placement history and the app starts on that node again with its data. That's true, but it left no way to clear out a stopped app's data short of deleting the app. The maintainer's call was to allow it: a stopped app's volume may be removed, and the app then starts on an empty volume next time. It's still refused while the scheduler places a replica on the node, which covers a stop that hasn't reached the node yet. Why a variant of its own rather than another `VolumeClaim` or `Unclaimed` reason? Because it's neither. It isn't orphaned, so `relish wtf` mustn't warn about it, and it isn't refused, so the node mustn't answer 409. With its own variant, every `match` on `VolumeOwnership` has to decide what a stopped app means, and the compiler points at each one we forget. The desired-apps answer grew a `stopped` flag for it, from the council's `stopped_apps` set; a standalone node says an app is stopped when it has instances and `relish stop` stopped every one of them.

Being pure is what lets one rule serve three callers. The node that holds the volume asks it before it removes anything. `relish volumes` asks it to fill its STATE column. `relish wtf` asks it to find the volumes no app owns and reports each as `volume-orphaned`, with its node and size. They can't drift apart, because there's only one of them. The desired-apps answer every node can already get from the leader grew one field for it, `managed_volumes`, the mount paths an app's spec declares. Without it a node could tell that `prod/web` exists, but not whether `prod/web` still wants `/data` or moved on to `/pgdata`.

`relish volumes` shows a stopped app's volume as `stopped`, with a line saying it may be removed and what that means.

The desired state can't see everything, though. An app deleted a moment ago may still have an instance stopping on the node. So the node's agent checks its own instances too, on the agent loop, and then reserves the app's volumes with the same `VolumeMaintenance` lease a snapshot restore takes. We added a third `VolumeOperation`, `Remove`, and renamed the old `restoring` question to `blocking_start`, which answers with the operation that's blocking, `Restore` or `Remove`, as an `Option`. A deploy or a restart that arrives mid-removal is refused with "volumes of prod/web are being removed", the same way one arriving mid-restore is told the volumes are being restored.

### Only what Bun made

The request travels the way snapshot requests do. Whichever node receives it forwards it to the node named, under the caller's own credential, marked so that node never forwards it again. The node that holds the volume does all the checking: a node that only passes the request on knows nothing about the disk at the other end.

On that node, `VolumeManager::retire_managed_volume` reuses the path walk from "Which directories are Bun's?" above, in its checking mode, and adds three refusals of its own. The mount path must be spelled exactly as the listing prints it: `/data/`, `//data` and `/./data` all name `/data` to a path parser, and a command that destroys data should name its target, not something that normalises to it. The directory above the volume must not be a volume itself, because whatever lies inside one, a planted `x.volume.json` included, is its container's to write. And the volume must have its provisioning record. A host path never has one, since it lives outside the volumes directory, and an absolute host path given as the mount path just names a directory below the app that doesn't exist. Nothing is expanded anywhere: `/*` is a volume called `*`, and there isn't one.

Then comes the order of the writes, which is the part a crash tests. The record is what tells provisioning a volume exists, so deleting the data first and the record last would leave, after a crash in between, a record with no volume behind it, and the next deploy would happily hand the container a path that isn't there. Deleting the record first is worse: the data would sit there with nothing to say whose it is. So the record gains a flag, and the removal sets it before it touches anything:

```rust
#[serde(default, skip_serializing_if = "std::ops::Not::not")]
retiring: bool,
```

`skip_serializing_if` takes the path of a function from `&T` to `bool`. `std::ops::Not::not` is the function behind the `!` operator, so for a `bool` field it means "skip it when it's false": records written before the flag existed, and every record that isn't being removed, stay byte-for-byte what they were. While the flag is set, provisioning refuses the volume, and running the same removal again finishes the job. The removal then deletes the storage the way its backend needs (unmount and delete the image for a loop volume, `btrfs subvolume delete` for a subvolume, `remove_dir_all` for a plain directory), then the record, then any directories that held nothing else.

A crash is hard to stage in a unit test, but a failure part-way is easy, and it tests the same order. `a_removal_that_fails_part_way_leaves_the_record_marked` puts a read-only directory inside the volume, so `remove_dir_all` fails on the file inside it, and then checks that the record says `retiring`, that provisioning refuses the volume, and that a second removal finishes it. Our first version of this test only wrote the flag by hand and deleted the data itself, so it still passed when the removal never set the flag at all. Root ignores the read-only bit, so the test skips itself when it runs as root.

`remove_dir_all` looks like the dangerous one, and it would be if it followed symlinks. It doesn't: it removes a symlink it finds inside the tree, not what the link points at. It used to check that and then act on it a moment later, so swapping a directory for a symlink in between could make it delete outside the tree ([CVE-2022-21658](https://blog.rust-lang.org/2022/01/20/cve-2022-21658.html)); since Rust 1.58.1 it opens each directory without following links, so there's no gap to race. A mount inside the directory is another matter, since deleting files below a mount point deletes them from the mounted filesystem. So before it removes anything, the removal reads the node's mount table and refuses a volume with anything mounted inside it, other than a loop volume's own image.

### Asking first

`relish volumes delete` asks before it removes anything: "Remove volume /data of prod/web on node-2? Its data is gone for good. [y/N]". When the app is stopped, the question adds that it starts on an empty volume next time, because that's the part an operator could miss. Only `y` or `yes` goes ahead.

Our first version didn't ask. The selection is already explicit, we reasoned, and a prompt makes the command interactive. The maintainer wanted the question anyway, with `--yes` to skip it, the shape `relish proposal approve` and `relish undo` already have. A script or an agent has no terminal to answer at, so with no terminal, or with `-o json`, the command refuses before it sends a single request, with an error that says to pass `--yes`:

```rust
pub fn must_ask(
    yes: bool,
    output: OutputFormat,
    terminal: bool,
    action: &str,
) -> Result<bool, RelishError>
```

It decides from plain values rather than looking at the terminal itself, so a test can try every combination. The question itself is `confirm`, which writes to any `impl std::io::Write` and reads from any `impl std::io::BufRead`. In the command those are standard output and a locked standard input; in a test they are a `Vec<u8>` and a byte string, since `&[u8]` implements `BufRead`. `impl Trait` in argument position is a generic parameter without a name: the function is compiled once for each type it's called with, as a Go generic would be, and no trait object is involved. Reading a line from standard input blocks, so the command runs `confirm` inside `tokio::task::spawn_blocking`, which keeps it off the async runtime's worker threads.

### Why a Deployer

Removing a volume needs a Deployer token that reaches the app's namespace, and `deploy` on the app under a `[permission]` block. We considered Admin. But `relish delete` is a Deployer's, and so is `relish snapshot restore`, which overwrites the same data. Asking for more here would push a team that owns a namespace to borrow an admin token for its own clean-up, which is worse than trusting it with its own data. The audit log records every removal as `volume.removed`: who, when, the mount path, the node and the bytes freed, which the handler adds with `audit::annotate` because the audit layer only knows the route.

### What it's for next

A scale-down is the first thing that leaves copies behind. Scale a volume app from three replicas to one and the scheduler drops two placements; `volume_homes` then names only the node it kept, so the copies on the other two read as `LeftBehind`. The maintainer wanted those flagged rather than kept quietly, so `relish volumes --orphaned` lists them and `relish wtf` warns about them. `a_scale_down_leaves_the_dropped_replicas_volumes_behind` runs the scheduler's real pass for that scale-down and asks `volume_ownership` about every node. Nothing removes them by itself: scaling back up may want one of them again.

Cold moves ([#657](https://github.com/reliaburger/reliaburger/issues/657)) and drains ([#656](https://github.com/reliaburger/reliaburger/issues/656)) come next in 0.4.1, and both lean on this rule. A drain is the easy one. A volume app it waits for stays placed on the drained node, so its copy stays `Claimed`, and one a forced drain stops reads as `Stopped`, which only an explicit removal clears. A move is harder. It copies an app's volume to another node and keeps the source copy for a while, in case the move has to be undone. Once the app's placement points at the target, the source copy looks exactly like one a scale-down left: `LeftBehind`. If nothing else changed, an operator could remove it while the move still needs it, and a target still filling would look orphaned too. So a move has to claim both copies through `volume_ownership` until it's done with them, from its own record in the desired state. That's a `TODO(#657)` on the function today, because moves don't exist yet. Clearing the tombstone afterwards needs nothing new: `retire_managed_volume` doesn't care why a volume is unclaimed, only that the caller has decided, so it's this same call with the move's retention deciding when.

## Under the hood: key patterns

### Validate at construction, not at use

The `Digest` type is a newtype around `String`, but you can't create one without going through `Digest::new()`, which validates the format. Every function that takes a `Digest` knows it's well-formed without checking again.

```rust
pub fn write_blob(&self, data: &[u8], expected_digest: &Digest) -> Result<(), PickleError> {
    let actual = compute_sha256(data);
    if actual.as_str() != expected_digest.as_str() {
        return Err(PickleError::DigestMismatch {
            expected: expected_digest.clone(),
            actual,
        });
    }
    let path = self.blob_path(expected_digest);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, data)?;
    Ok(())
}
```

Validate the digest *before* writing. The data hits disk only after verification passes. If we wrote first and checked after, a crash between write and check would leave a corrupt blob. Failure-first validation is a pattern worth internalising.

### From a Vec of pairs to a BTreeMap

The first `ManifestCatalog` stored its tables as `Vec<(String, ImageManifest)>`, `Vec<(String, String)>` and so on, not as `HashMap`s. Why? Raft state must serialise deterministically. `HashMap` iterates in an undefined order: serialise it twice and you might get different bytes, which breaks Raft's log comparison. A `Vec` keeps insertion order and serialises the same every time. Every lookup was a linear scan, and at the dozens of images a small cluster holds, that's fine.

"Dozens of images" is an assumption, and a CI pipeline that tags every build `app:<git sha>` breaks it: tagged images never expired, so the catalogue only grew (#2427). Two costs grew with it and didn't need to. GC asked `layer_holders` about every local blob, and each answer was a linear scan of `layer_locations`, so a sweep cost blobs times entries. And each push cloned the catalogue twice and wrote it to disk pretty-printed. 0.3.4 took the fixes that didn't change the stored format: one holder lookup per sweep, one clone per push, compact JSON.

0.4.0 changes the format anyway, so the tables themselves changed (#2539):

```rust
pub struct ManifestCatalog {
    pub repository_owners: BTreeMap<String, String>,
    /// Per-repository manifest rows, keyed `repository@digest`.
    pub manifests: BTreeMap<String, ImageManifest>,
    /// Keyed `repository:tag`: the digest, and when the tag was pushed.
    pub tags: BTreeMap<String, TagRecord>,
    /// Keyed by blob digest.
    pub layer_locations: BTreeMap<String, BTreeSet<u64>>,
    pub untagged_at: BTreeMap<String, u64>,
}
```

A `BTreeMap` is a sorted map: a B-tree, the structure databases use for indexes. Lookups cost O(log n), and iteration always walks the keys in order, so two replicas that applied the same entries serialise the same bytes whatever order the pushes arrived in. That's the guarantee the `Vec` gave us, without the scans. If you know Go, it's the map you wish `map` was when you range over it. Python's `dict` keeps insertion order, which is the `Vec`'s guarantee, not this one: two dicts with the same keys inserted in a different order iterate differently. `a_catalogue_serialises_the_same_whatever_the_push_order` commits three pushes in three orders and compares the JSON.

Sorted keys buy a second thing: prefix scans. A manifest's key is `repository@digest`, and `@` can't appear in a repository name, so every row of `web` sits between `web@` and the first key that doesn't start with it. `range` finds the start in O(log n), and `take_while` stops at the end:

```rust
fn with_prefix<'a, V>(
    map: &'a BTreeMap<String, V>,
    prefix: &'a str,
) -> impl Iterator<Item = (&'a String, &'a V)> + 'a {
    map.range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
        .take_while(move |(key, _)| key.starts_with(prefix))
}
```

Two bits of syntax there. `'a` is a lifetime: it says the iterator borrows from the map and the prefix, so it can't outlive either, and the compiler checks every caller against that. `range::<str, _>` is a "turbofish", explicit type arguments on a call. The map's keys are `String`, but we search with a `&str`: `String` implements `Borrow<str>`, so a `BTreeMap<String, V>` can be searched with a borrowed `str` without allocating a `String` for it. We have to name `str` because the compiler can't work out which borrowed form we mean.

Applying a push now reads like what it does:

```rust
let previous = self
    .tags
    .insert(tag_key(repository, &commit.tag), record);
if let Some(previous) = previous {
    let key = manifest_key(repository, &previous.digest);
    if let Some(manifest) = self.manifests.get_mut(&key)
        && manifest.tags.remove(&commit.tag)
        && !has_real_tag(manifest)
    {
        self.untagged_at.entry(key).or_insert(committed_at);
    }
}
```

`insert` returns the value it replaced, so moving a tag tells us which manifest lost it, with no scan of the repository's manifests. `if let ... && ...` is a let chain (Rust 2024): the pattern must match *and* the conditions hold, and the bindings from the pattern are in scope for the conditions after it. The old manifest only loses the tag. A pull may already have verified and pinned its digest, so it stays in the catalogue until expiry.

The catalogue is part of every Raft snapshot and of `catalog.json`, so this is a durable-state change, and Bun refuses state from the release before. Before 1.0 we don't migrate: start a fresh cluster. The alternative was to keep the vectors on disk and convert with `#[serde(with = ...)]` adapters on the way in and out. That's code to maintain for a format nobody would need once 1.0 sets one.

That joined key, `repository:tag`, only works while it splits one way. For a long time the registry took the repository as whatever came before `/manifests/` in the URL and the tag as whatever came after, so a hand-made push of tag `x:y` to `team/app` and of tag `y` to `team/app:x` produced the same key, and the second quietly replaced the first (#2413). Stock clients never send such names, because the OCI distribution spec has a grammar for them: lowercase path components joined by single `.`, `_`, `__` or runs of `-`, and tags of letters, digits, `_`, `.` and `-` that can't start with `.` or `-`. `dispatch_v2` now checks both before anything else reads the name, answering 400 `NAME_INVALID` or `TAG_INVALID`. `apply_manifest_commit` checks again and drops a commit that fails, the same way on every replica, so a name that reaches Raft by some other path can't collide either. Two kinds of name the cluster makes for itself pass by rule rather than by grammar: the `_buildcontext` scratch repository, and pull-through cache copies under `cache/`, whose upstream host may carry a port.

We check the grammar by hand rather than pull in a regular-expression crate. `valid_name_component` walks the bytes with an index: a run of letters and digits, then either the end or one separator and another run. `bytes.get(index)` returns an `Option<&u8>`, `None` past the end, so the loop never indexes out of bounds and never needs a length check of its own.

### Axum extractors: parse, don't validate

The OCI API handlers show a pattern that axum encourages: let the framework extract and parse, then validate the domain logic yourself.

```rust
async fn blob_head(
    State(state): State<PickleState>,
    Path((_name, digest_str)): Path<(String, String)>,
) -> Response {
    let Ok(digest) = Digest::new(&digest_str) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // ...
}
```

That `let Ok(digest) = Digest::new(&digest_str) else { ... }` is a *let-else*, a fairly recent Rust addition. It reads "bind `digest` if construction succeeded, otherwise run the `else` block — which must diverge" (here, by returning early). It's the clean way to peel a value out of a `Result` or `Option` and bail on failure without nesting the happy path inside an `if let`. A Go programmer would write `if err != nil { return ... }`; let-else gives you the same early-return shape while keeping `digest` in scope for the rest of the function.

Axum handles URL routing and parameter extraction. `Digest::new` handles domain validation. The handler glues them together. This separation means the `Digest` type works the same way whether it came from an HTTP path, a manifest JSON document, or a test fixture.

## What we learned

### Atomic rename is your friend

The upload session design is simple: temp file for in-progress data, atomic rename to the blob store when verified. No journal, no WAL, no transaction log. The filesystem is the state machine.

This works because rename on the same filesystem is atomic on Linux (and macOS). The blob is either fully present or absent, never half-written. A crash during upload leaves an orphan temp file that the next GC sweep cleans up. A crash during rename either completes or doesn't. No corruption either way.

### Don't invent a protocol when HTTP exists

Peer replication uses the same OCI Distribution API that Docker uses. The replicating node is literally a push client. This means: zero new code for the receiving side, the same error codes and retry semantics as a client push, and a protocol that every container tool already understands.

We considered a custom binary protocol (gRPC, or raw TCP with length-prefixed frames). It would have been faster for large layers. But "slightly faster" doesn't beat "zero new code to test" when you're moving blobs between nodes on a local network.

### Sole-copy protection prevents cascading deletion

Without sole-copy protection, GC on two nodes can race: both check the holder set, both see "two holders", both delete. Now nobody holds the layer.

An earlier edition of this section claimed Raft serialisation already fixed this. It didn't — and the gap between the claim and the code is instructive. The old flow was: check holders, *delete the blob*, then propose a `GcReport` to Raft. The proposal was serialised, sure, but the deletion had already happened before anyone arbitrated it. Two nodes could still both pass the local check and both delete; Raft just tidily recorded the data loss afterwards.

The real fix inverts the order. GC is now two-phase: `gc_candidates` *nominates* layers (deleting nothing), the node proposes the nominations, and the state machine — applying entries one at a time — decides which deletions still leave at least one holder. Its verdict travels back in the applied entry's response (`CouncilResponse::GcApproved`), the same pattern serial allocation uses, and only then does `delete_approved` touch the disk. The second node in the race gets an empty approval list for the contested layer. In single-node mode the same arbitration rule runs against the local catalogue, so the invariant holds everywhere: no deletion before a verdict.

There's one more race hiding in "orphaned" blobs: a layer being pushed right now has no holder entry yet, because its manifest hasn't committed. The old sweep classified those as orphans and deleted them mid-upload. Nominations now skip untracked blobs younger than an hour.

### Wiring the registry into the cluster

The July 2026 review found most of this chapter's machinery had no production caller: the catalogue was rebuilt empty on every boot (all image metadata lost on restart), pushes recorded a hardcoded holder set of `{0}`, and replication, pull, and GC were never scheduled. The wiring pass connected them:

- **Real holders.** Pushes record the pushing node's actual raft id — derived from the node name even in single-node mode. No more made-up constants.
- **Persistence.** The catalogue writes itself to `pickle-catalog.json` (temp-file-and-rename, as ever) after each commit and loads at boot. A corrupt file aborts startup: silently starting empty would orphan every blob on disk.
- **Raft.** Council members also propose each commit to Raft, making the replicated catalogue the cluster's source of truth. Worker nodes outside the council can't write to Raft yet — proposal forwarding arrives with the scheduler wiring — so their pushes stay locally persisted until then, and the commit message says so out loud rather than pretending.
- **Replication.** A leader-only loop compares each manifest's full-holder count against `[images] redundancy`, copies missing layers to gossip-selected peers over the ordinary OCI endpoints, and proposes the updated holder sets.
- **GC on a schedule**, per the two-phase protocol above.

The same pass fixed `relish build` (X1), whose context upload had been pointed at port 9117 — the Bun *API* port, which has no `/v2` routes — since the day it was written. It now uploads to the actual registry port, and `/v1/build` genuinely runs `buildah bud` and pushes the result back through the registry (or says plainly that it needs `buildah`, instead of returning an unconditional 501).

"The actual registry port" turned out to be one more assumption. On a quickstart laptop nothing listens on `localhost:5050`: the managed context forwards the registry to `127.0.0.1:15050`, and `relish upgrade` already knew to use it. `relish build` didn't, so the tour's first build failed before it started. The fix makes `--registry-port` an `Option<u16>` instead of a `u16` with a clap default, because "the user didn't say" is information the old type threw away. A default of 5050 looks exactly like someone typing `--registry-port 5050`. With `None` in hand, `cli_context_upload_url` can `match` on the pair `(registry_port, declared_registry)`: an explicit port wins, then the managed context's forward, then the old default for relish running on a node.

## Making the registry durable (and safe to expose)

The wiring pass connected the registry to the cluster, but a later review pointed at a harder question: is any of it actually *durable*, and is it safe to run outside a trusted network? The answer, honestly, was no on both counts. A push could tear on a crash, two nodes could serve different views of the same catalogue, and the listener spoke plain HTTP with no authentication at all. Six fixes closed the gap.

### fsync, then rename, then fsync again

"Atomic rename is your friend" is true, but incomplete. A rename is only atomic once the bytes it points at have actually reached the disk. The old `write_blob` did `std::fs::write` straight to the final path — no temp file, no fsync — so a crash mid-write left a half-written blob at exactly the name a reader trusts. And the catalogue's temp-and-rename used a *predictable* temp name (`catalog.json.tmp`), so two concurrent writers could stamp on each other's temp file.

The durable write is a fixed little dance:

```rust
fn write_file_durably(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".{}.{:032x}.tmp", /* file name */, rand::random::<u128>()));
    { let mut file = std::fs::File::create(&tmp)?; file.write_all(data)?; file.sync_all()?; }
    std::fs::rename(&tmp, path)?;
    if let Ok(dir) = std::fs::File::open(parent) { let _ = dir.sync_all(); }
    Ok(())
}
```

Four steps, in order: write to a *unique* temp (the random suffix means two writers never collide), `sync_all` the file so its bytes are on disk, rename over the target, then `sync_all` the *directory* so the rename itself survives a crash. That last fsync is the one everyone forgets. A rename is a change to the directory's metadata; without syncing the directory, the OS is free to lose the rename even though the file data is safe. You'd reboot to find the temp file present and the final name missing.

Rust makes the "sync the directory" step feel odd — you `File::open` a *directory* and call `sync_all` on it. On Unix a directory is just another file descriptor, and syncing it flushes the directory entry. (On platforms where that isn't meaningful, the call is harmless.)

### Don't trust a cached blob — re-verify it

A blob on disk isn't automatically a *correct* blob. It could have been truncated by the very crash we just protected against, or rotted on a failing disk. The old peer-pull code short-circuited on `store.has_blob(digest)` — existence, not correctness. So a truncated cache entry would be served forever as if it were the real layer.

`revalidate_blob` re-hashes the bytes and, if they no longer match, deletes them so the next pull refetches clean:

```rust
pub fn revalidate_blob(&self, digest: &Digest) -> bool {
    let Ok(data) = std::fs::read(self.blob_path(digest)) else { return false };
    if compute_sha256(&data).as_str() == digest.as_str() {
        true
    } else {
        let _ = std::fs::remove_file(self.blob_path(digest)); // corrupt: drop it
        false
    }
}
```

The deploy path (`image_available_locally`) and the peer pull both call this instead of `has_blob`. Re-hashing every blob on every read would be wasteful, so we do it where it matters: before trusting a cache for a deploy, and before short-circuiting a peer pull.

That first version had two problems, both hiding in `std::fs::read`. It loads the whole file into a `Vec<u8>`, and the heal loop and P2P resolver call it for every layer they consider. A 4 GB layer meant a 4 GB allocation, on every tick. And `let Ok(data) = ... else { return false }` turned *every* read error into "not cached". A permissions mistake or a dying disk looked like a cache miss, so we'd quietly download the layer again on top of a file we couldn't even read.

Now the hash streams the file through a 64 KiB buffer (`sha256_file`, shared with the copy-confirmation path), and the function returns `Result<bool, PickleError>`:

```rust
let actual = match sha256_file(&path) {
    Ok(actual) => actual,
    Err(PickleError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
        return Ok(false);
    }
    Err(error) => return Err(error),
};
```

The `if` after a pattern is a *match guard*: the arm only matches when the pattern fits *and* the condition holds. Only "no such file" means "not cached". Any other I/O error propagates to the caller, and a mismatch still deletes the corrupt bytes, now checking that the delete worked too. Tests cover a multi-chunk blob whose last byte flips and a blob path that can't be read, which must be an error and must not be deleted.

### One rootfs per content, not per tag

Here's a subtle one. The unpacked rootfs used to live at `rootfs/{registry}/{repo}/{tag}/`, and unpacking *cleared and recreated* that directory. Now picture a tag move — `web:v1` re-pointed at new content — while a container is running out of the old rootfs. The re-extract does `remove_dir_all` on the directory the running container is living in. Two concurrent pushes to the same tag race the same way.

The fix content-addresses the rootfs: each set of layers unpacks into `…/{tag}/gen-{hash}`, where the hash is derived from the ordered layer digests. Different content lands in a different generation directory. The same content needs one more rule: publish it once, write a completion marker, then reuse it. Re-extracting an “identical” tree still starts by deleting the old one, which removes commands underneath a running container. `ImageStore` serialises the publication of each generation across its clones and treats only a marked generation as reusable. A running container holds the path it was started with, and a tag move simply produces a *new* generation beside it. Nobody deletes anybody's live filesystem.

That marker turned out to be a promise we hadn't kept. The V02 soak powered a node off a few seconds after it unpacked Redis. When the node came back, `gen-…/.complete` was there and `usr/local/bin/redis-server` was 0 bytes: ext4 had written the tiny marker and was still holding the unpacked data in the page cache when the power went. Every redeploy then failed with `exec format error`, the node never got its pinned workload back, and the agent retried every two seconds. The marker now waits for `syncfs` on the unpacked tree, which flushes the whole filesystem in one call rather than fsyncing thousands of files, and is itself written with the same synced temp-file-and-rename as everything else. Cached blobs got the same treatment: they used to be renamed into place without a sync.

What goes *into* a generation got the same scrutiny. Unpacking applies each layer's whiteouts, and those are resolved by our code rather than by the `tar` crate, so they need their own rules: never follow a symlink the image put in the rootfs, and never remove an entry of the whiteout's own layer. Chapter 1's "Layer unpacking and whiteouts" walks through both; the short version is that every removal goes through a directory descriptor opened with `O_NOFOLLOW`, the pattern `chown_tree` uses for volumes earlier in this chapter.

### One writable rootfs per workload

That fixed image publication, but not workload isolation. Two replicas still
received the same `gen-*` path with `root.readonly = false`. Replica A could
write `/etc/example`; replica B would immediately read A's file. No container
escape required. We had handed both containers the same ordinary directory.

The Linux answer is OverlayFS (a kernel filesystem that combines read-only and
writable directory layers). The shared generation becomes the lower layer and
each instance gets its own upper and work directories:

```text
images/.../gen-57d492d21ee15a2b       shared lower
bundles/default__web-0/rootfs-upper   replica 0 writes
bundles/default__web-0/rootfs-work
bundles/default__web-0/rootfs         mounted view passed to runc
bundles/default__web-1/rootfs-upper   replica 1 writes
bundles/default__web-1/rootfs-work
bundles/default__web-1/rootfs         a different mounted view
```

The acceptance test makes the race concrete. Two Alpine containers start from
one generation. One writes `alpha`, the other writes `beta`, and both sleep long
enough for the writes to overlap. Each later reads its own value. The test also
asserts that their OCI specs name different rootfs mountpoints. It failed on the
old code before either process check ran, because both paths were the same.

Now, who owns the upper? The workload instance does. A restart of
`default__web-0` on the same image remounts its old upper, so files survive the
restart. Bun can also die and adopt the still-running runc process without
disturbing its mount. A small marker records the canonical lower generation; if
the image changes, Grill clears the old upper instead of smuggling changes into
the new image.

Cleanup needs the same care as creation. `MountedRootfs` starts armed and its
`Drop` implementation unmounts the overlay if any later preparation step fails
or unwinds. Only a fully recorded bundle disarms it. Normal exit, timeout/kill
and failed adoption all use one cleanup function, which releases the mount but
doesn't touch the shared lower. The privileged tests force a `config.json`
write failure after mounting and check `/proc/self/mountinfo`; there is no mount
left behind. They repeat that check after natural exit and after killing an
adopted workload.

What about rootless runc? Mounting a host OverlayFS needs privilege, and we don't
yet ship a FUSE snapshotter. Read-only image roots can safely share the lower.
Writable ones fail before pull with an explicit error. That's less convenient,
but it doesn't quietly turn “rootless” into “every local workload shares one
writable filesystem”. We can add an unprivileged snapshotter later and keep the
same ownership contract.

### One lock per generation

That serialisation started life as one node-wide `tokio::sync::Mutex`, taken
before anything else in `unpack_to`, even the check for the marker (#2456).
So while a six-gigabyte image unpacked, and then `syncfs` waited for every
dirty page on the filesystem, a crashed Redis replica whose image was
unpacked days ago couldn't restart: its create queued behind the same lock
just to read a marker file. New images unpacked strictly one after another
too.

Two changes fix it. First, the marker check moved in front of any lock. That's
safe because of how the marker is written: after the tree is flushed, and
atomically (temp file, sync, rename), so a reader sees either no marker or
a marker over a complete tree. A published generation is returned at once,
whatever else is unpacking. Second, the one lock became one lock per
generation path, in a `tokio::sync::Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>`.
The outer lock guards only the map and is held for a lookup. The inner one,
an `Arc` so it can outlive the lookup, is what an unpack holds while it
extracts. The unpack checks the marker again once it has the lock, since
another pull of the same image may have published it meanwhile, and that
keeps the property the lock was for: a generation is never cleared and
re-extracted under a running container. Afterwards `retain` drops every entry
whose `Arc::strong_count` is 1, which means only the map still holds it, so
the map doesn't grow with every image the node has ever run.

`syncfs` stayed. It still flushes the whole filesystem, but it now holds only
its own generation's lock, so a slow flush delays that one image and nothing
else. Flushing each file of the tree instead would avoid waiting for
unrelated writers, at the cost of thousands of `fsync` calls per image; we'll
revisit it if the profile says so.

### Generations nobody runs any more

Content-addressing fixed the clobbering, and it also meant nothing ever
went away. Every new build of `web` unpacked into a new `gen-…` directory,
three or four times the size of its compressed layers, and no code removed
the old one. Pickle's garbage collection expires blobs; it never looked at
`rootfs/`, the cached manifests or the pin metadata beside them. The November
2026 audit worked it through: a 300 MB image, deployed three times a day on a
16 GB data disk, fills the disk in about two weeks (#2423). Then pulls, log
capture and the Raft log all fail with `ENOSPC` on that node.

So who decides that a generation is garbage? Not the image store: it doesn't
know which containers exist. The runtime does. Every bundle that uses an image
names its generation in one of two places. A writable container's
`rootfs-lower` marker holds the canonical lower directory, and a read-only
container's `config.json` points runc straight at the generation.
`live_image_generations` in `src/grill/runc.rs` reads both for every bundle
and hands the set to `ImageStore::collect_rootfs_garbage`, which removes every
`gen-*` directory not in it. That covers the reusable job executors too,
since their bundles sit in the same directory. Note the error policy: if one
`config.json` can't be read, the whole set is refused. A set that's missing
a running container's root would delete that container's files.

The collector takes each generation's lock before it touches it, with
`try_lock`: a generation an unpack holds is skipped, not waited for, so a
collection pass never stalls a pull and a pull waits for at most one removal.

There's a gap between a pull and a bundle, though. `pull_and_unpack` returns
a generation, and only some time later does `mount_private` write the marker
that names it. A collection in that window would see an unused generation and
delete it under a container that is about to start. The store closes the gap
itself: it records each generation it hands out, and the collector spares
anything handed out within the last hour. The marker check and the record
happen under one lock, and so do the collector's own check and its removal of
the marker. A pull either claims a generation before the collector gets
there, and the generation stays, or it finds no marker and unpacks afresh.

Removal order matters as much as it did for publication. The collector deletes
the `.complete` marker first and the tree second. A crash between the two
leaves a tree with no marker, which the next unpack or the next pass clears.
The other order could leave a marker over nothing, and the next pull would hand
out an empty directory. A tree that never got its marker (an unpack that died)
goes once it's older than an hour. After the generations, the pass removes
emptied directories, the cached manifests of images with no tree left, and the
pin metadata that no remaining pinned image's chain (pin, platform manifest,
config) refers to.

The trigger is the thing that grows the store. Each create from an image
starts a pass on its own task if the last one began more than an hour ago, or
at once when the image filesystem is 95% full. `start_collection` returns a
`tokio::sync::OwnedMutexGuard` (a lock guard that owns its `Arc` instead of
borrowing it, so it can move into a spawned task) and holds it for the whole
pass, so two creates never run two passes. A node that stops deploying stops
collecting, which is fine: it also stops growing.

### Seeing it from relish

A collector nobody can see is half a fix. The pass logs what it removed, but
#2423 also asked for the space to show where an operator looks, and that part
came separately (#2524). Two questions: how much disk do the unpacked images
take, and is the collector actually running?

The first is cheap to answer if you measure at the right moment. Walking a
generation's tree to add up its files costs as much as the tree is big, and
`relish images` shouldn't walk a million files to print a table. But the
unpack has just written the tree and flushed it, so `publish_generation`
walks it once then, on the same blocking thread, and writes the total into
the `.complete` marker as a second line (`complete\n48200000\n`). The marker
is still the only thing a pull checks, and it checks only that the file
exists, so nothing else had to change. Listing sizes is now one small read
per generation. `/v1/images` adds an `unpacked` map, digest to bytes, from
the node that answered, and `relish images` joins it on the digest into an
UNPACKED column. The join works because apply binds every tag to a digest
(see the start of this chapter), so the tag directory under `rootfs/` is
named after the same digest the catalogue lists.

The first version of that walk added up `metadata.len()` for every regular
file it met, and the 0.3.4 tour recording showed what that gets wrong
(#2576): a 1.9 MB busybox image, UNPACKED 457.6 MB. Busybox is one binary of
about a megabyte and some four hundred applet names (`ls`, `sh`, `cat`...),
and in the image each name is a *hard link* to that binary: another
directory entry for the same inode, not a copy. The tar crate's unpacker
makes real hard links, so the disk held one megabyte, and the walk counted
it once per name. The test that pins it unpacks a layer with one 1 MiB file
and 300 links to it, checks that the unpack really did make links (`nlink`
is 301), and asserts the recorded size is between one and two MiB. It failed
with 301 MiB before the fix, and its little brother in `gc.rs`, on 50 links
made with `std::fs::hard_link`, failed with 51 MiB.

"Size" needed a definition, so we picked `du`'s: the bytes allocated to each
inode in the generation, each inode once. `tree_bytes` now keeps a
`HashSet<(u64, u64)>` of (device, inode) pairs and adds an inode's blocks
only the first time `insert` returns `true`. Device and inode together,
because an inode number is unique only within one filesystem. The numbers
come from `std::os::unix::fs::MetadataExt`, an *extension trait*: a trait
the standard library implements for `Metadata` only on Unix, which adds
`dev()`, `ino()` and `blocks()` to it once you `use` it. Go puts the same
fields behind `info.Sys().(*syscall.Stat_t)`, a type assertion that fails at
run time on the wrong platform; in Rust, the methods don't exist on the
wrong platform, so the code doesn't compile there. `blocks()` is `st_blocks`,
always in 512-byte units, so a sparse file counts the blocks it has rather
than its length (a second test sets a file's length to 1 GiB and expects
less than a megabyte), and every small file counts the block it occupies,
which is what it really costs. Directories and symlinks take blocks too, so
they count as well. We didn't count the blobs a generation was unpacked
from: they're Pickle's, the SIZE column shows them, and a generation is
only the tree under its own directory.

That left the sizes 0.3.4 had already written, which are wrong for any
image with hard links. A node keeps its generations across an upgrade, so
busybox would have gone on showing 457.6 MB. The marker gained a third line
that says how its size was measured (`complete\n1052672\nallocated\n`), and
`recorded_size` trusts a size only when that line is there. A pull still
only checks that the marker exists, so an old marker keeps its generation
published; only its size becomes unknown. That is a format change, but an
additive one that reads every older marker, so 0.3.5 needed no state
version bump.

The tour also showed burger as `-`. That one was right, but the column
didn't say why: the tour runs `relish images` straight after `relish build`,
when burger has been pushed and no node has unpacked it yet. The column now
says `none` for that. A row also counts generations pinned to one of its
platforms' digests, since an app may pin `burger@sha256:<arm64>`. And
`relish wtf`'s total for a node now counts every generation whose size is
known, including one pulled by tag that no row can claim; before, it summed
only the ones a row could.

That left the generations published before 0.3.5, sized or not. The first
version said `unknown` for them, from a new `unpacked_unknown` list in
`/v1/images`, and left them out of the node's total. A cold review pointed
at what that does to a node upgraded in place: its total reads 0 bytes, and
the one place the total is printed is `relish wtf`'s warning that the node's
collection is failing, which is exactly when its images are piling up. Nor
would it pass: `claim_published` reuses any generation that has a marker, so
an image that keeps running keeps its old generation, and its old marker,
until a pass retires it. So `unpacked_sizes` now measures such a generation
itself, with the same `tree_bytes` walk an unpack ends with, the first time
anything asks, and remembers the answer for the rest of the run in a
`HashMap<PathBuf, u64>` behind the `ImageStoreStatus` every clone of the
store shares. It doesn't write the size into the marker. A collection pass
may be removing that generation at the same moment, and a marker written
after the pass would publish a tree that's no longer there. Walking an old
tree once per process costs far less than that risk.

The map sits behind a `std::sync::Mutex`, not tokio's, because the only
code that takes it runs inside `spawn_blocking`: the closure locks it, walks
and reads markers, and lets the guard drop when it returns, with no
`.await` in between. `MutexGuard` is `!Send`, so the compiler would refuse
to hold one across an `.await` in a task that might move between threads.
Each pass also drops the entries for generations that are gone, so the map
can't outgrow the trees on disk.

`unknown` is now only for a generation whose walk failed. A digest can still
have one generation of each kind, so it can sit both in `unpacked`, with the
bytes of its measured copies, and in `unpacked_unknown`. The API says that
its bytes are then a lower bound, and the table cell gets a `+`: `3.1 MB+`.

The second needed a record. A pass can fail to do its job two ways: it
can't read one of the bundles' specs, so it refuses to remove anything (the
error policy above), or it hits a filesystem error partway. Both used to be a
line in Bun's log and nothing else, and a node in that state grows by one
image version per deploy, forever. `ImageStore::run_collection` now wraps the
pass and records the outcome in an `ImageStoreStatus`, a handle every clone
of the store shares: a problem and when it started, cleared by the next pass
that works. The diagnostics endpoint copies it into its snapshot, and
`relish wtf` has an `images` check that warns `image-collection-failing`,
naming the node, how long it's been failing and how much its unpacked images
take. It reports no reason text, on purpose: an error can name a host path,
and the diagnostics payload never carries one. The reason is in Bun's log,
and the suggestion says to look there.

"Close to full" needed nothing new. The `disks` check already reads every
storage domain, `images` included, and warns at 85%. The test
`a_full_image_filesystem_is_reported_by_the_disk_check` pins that, so it
stays true if the disk check changes.

`ImageStoreStatus` uses a `std::sync::Mutex`, not tokio's, for the same
reason `ExportHolds` does: it's held only to copy or replace one small value,
never across an `.await`. And it implements `PartialEq` by hand, comparing
the two handles' `Arc`s with `Arc::ptr_eq` (are these the same allocation?)
rather than their contents, because the static evidence it sits in derives
`PartialEq` and "the same record" is the only equality that means anything
for a shared handle.

### How big may an image get?

Collection removes what nobody uses. It can't help with one image that is
simply too big, and the same audit found that nothing stopped one (#2385).
Picture a layer that's a 10 MB gzip of a 20 GB file of zeros. It downloads,
its digest checks out, it's well under `[images] max_storage` (which counts
compressed bytes), and then the unpacker writes all 20 GB into the node's data
filesystem. Every other writer on that disk fails with it.

`unpack_layers_with_owner` now takes an `UnpackLimits` and keeps two running
totals across all of an image's layers: the bytes of file content and the
number of tar entries. Both are counted from the entry's header *before* the
entry is written, so the entry that would cross a ceiling never reaches the
disk. The tar crate's `Entry::size` is already the expanded size for a sparse
file, which is the number we want: a sparse file of holes costs little on
disk, but the count stays conservative.

The ceilings are 16 GiB and a million entries, and `unpack_to` lowers the byte
ceiling further to the image filesystem's free space less 1 GiB, so the
biggest image a node accepts still leaves room for logs, metrics and the Raft
log. When an unpack fails, for this reason or any other, `unpack_to` removes
the partial tree before it returns. Nothing would ever run from it (it has no
`.complete` marker), so all it could do is take disk.

What this doesn't bound is what a running container writes. A container's
writable layer is an overlay upper directory on the same data filesystem, and
an unsized volume is a plain directory, so `dd if=/dev/zero of=/fill` inside a
container still fills the node's disk. A per-app limit needs either a project
quota on the upper directory (XFS, or ext4 with `prjquota`) or Btrfs qgroups,
or the agent measuring each upper directory and stopping the instance that
passes a limit. The first doesn't work on every filesystem; the second needs a
policy for what to stop. That's a decision for its own release, and until then
the manual says plainly that these two are unbounded.

### One authoritative catalogue

Pickle has two catalogues: the council's Raft-replicated `manifest_catalog`, and each node's local `PickleState::catalog`. The push path proposes to Raft; the read path — `manifest_get` and `tags_list` — read the *local* one. So a manifest a peer committed to Raft was invisible on a node that hadn't received the original PUT, until a heal tick happened to reconcile it. Push on node A, `docker pull` from node B, get a 404.

The fix is a one-liner in spirit: read the authoritative catalogue. Both handlers now call `catalog_snapshot()`, which returns the council's Raft catalogue when clustered and the local one otherwise — exactly what the P2P pull path already used. The moment Raft applies a peer's commit, every node's tag list and manifest lookup see it.

The price shows up when there's no council to ask. The V02 soak powers off two of three nodes for five minutes, and the survivor's registry answered every manifest GET with 503 while blobs, which are content-addressed and need no catalogue, kept coming back byte for byte. Is that a bug? We decided it isn't. A tag is a mutable pointer, and only the committed catalogue knows where it points now: a lone node serving its last local view could hand out a tag that was deleted or moved on the majority side. So the registry fails closed, and the soak's judge learned the difference. It retries a 503 three times, five seconds apart (enough for an election), records a lasting 503 as *unavailable* rather than as a problem, and lets that pass only inside a fault window. A changed digest or a 404 still fails at once, fault or no fault, because that's data loss, not downtime.

### Authenticate the writes, serve over TLS

The registry listener was plain HTTP with no auth — fine behind a firewall, a liability anywhere else. Rather than invent a registry-specific credential, it reuses the cluster's existing `sesame::auth`: the same bearer tokens and internal service token that guard the agent API. Loopback reads stay open, but a peer-reachable listener requires a valid user or service token. Writes require at least the `Deployer` role, or the service token that node-to-node replication presents. A tokenless *standalone* registry keeps a loopback-only bootstrap window so a first local push works. Clustered Bun normally derives a service token from its master key, so its peer-reachable registry requires that token from its first request. If the key is missing, reads and writes still fail closed instead of silently becoming anonymous.

The listener follows the same address other nodes already know. Standalone Bun keeps the
`127.0.0.1` default. In cluster mode that default becomes the gossip-advertised IP; a wildcard
covers it, while an explicit different interface is rejected. Warning that P2P won't work
wasn't enough. It left the cluster running with a feature the configuration claimed to
provide.

The authenticated capability response carries the selected socket, TLS and P2P state,
configured redundancy, current member count and the number of under-replicated catalogue
layers. Those are deliberately separate facts. Three live nodes make two copies *possible*;
only the holder sets prove whether the catalogue has achieved it.

`relish wtf` used to turn either fact into a `registry-redundancy` warning, and the Wyse
lab's one-node dry run showed why that's wrong (#2147). One node can't hold a second copy
of anything, so it reported `redundancy_possible=false` and twelve under-replicated layers,
and `wtf` told the operator to "restore registry peer reachability and allow Pickle to heal",
which no amount of waiting does. `relish status` read the warning and called the cluster
DEGRADED. Now `check_registry` counts the nodes the cluster knows, dead ones included, and
on exactly one it puts the registry under OK with the reason: `one node: Pickle keeps one
copy of each layer; add a node for redundancy`. Counting the dead matters: a three-node
cluster down to one live node *is* degraded, and still warns. A registry that isn't
listening, or that peers can't reach, warns however many nodes there are.

TLS comes for free from the same PKI: when the node has an mTLS identity, the registry serves with `build_api_server_config` — the very config the agent API listener uses — and peers address each other as `https://`. The scheme is threaded through one function (`pickle_peers_scheme`) so the server and every peer-URL derivation always agree.

Two resource limits ride along. A storage **quota** caps the bytes each node's blob store holds (`[images] max_storage`, `0` meaning unlimited, the default), and a file cap, `[images] max_files` (65,536 by default), bounds what bytes alone can't: empty uploads and the small receipt each pushed blob leaves beside it. The file cap used to be a constant, and hitting it returned the byte quota's message, so an operator with no quota and a half-empty disk was told their quota was exceeded (#2431). It now has its own `PickleError` variant, `StorageFileLimitExceeded { limit }`, whose message names the count and the setting. A variant with named fields, like this one, works like a small struct inside the enum, and `#[error("... {limit} ...")]` from `thiserror` can use the field in the message. And upload **sessions now expire**: a chunked upload that goes quiet past its TTL is refused on its next chunk and swept, so an abandoned `docker push` can't leak a temp file forever. Both were review findings. A registry with no quota and no session expiry is a disk-exhaustion waiting to happen. (There used to be a per-repository quota too. Nothing could configure it, so 0.2.1 deleted it rather than keep a feature that existed only in this chapter.)

One more thing moved off the hot path: whole-blob hashing. Verifying a digest re-hashes the entire blob, which for a 500 MB layer is real CPU work. Running it on a Tokio worker would stall every other request on that thread, so it now runs under `spawn_blocking`:

```rust
tokio::task::spawn_blocking(move || store.write_blob(&data, &digest)).await?
```

The `move` closure takes ownership of the bytes, so nothing is borrowed across the `.await` — the borrow checker's way of proving the data outlives the blocking task.

### Refusing an attacker's redirect

Peer replication follows the OCI upload dance: POST to start an upload, read the `Location` header, PUT the blob there. The old code followed whatever absolute URL the peer returned. A compromised peer could therefore hand back `Location: http://attacker.example/collect` and make *this* node PUT the blob bytes — which may be a secret-bearing image — straight to the attacker. That's a textbook SSRF.

`resolve_same_origin_location` constrains the redirect to the peer's own origin: a relative path is resolved against the peer's base URL; an absolute URL is accepted only if its scheme, host, and port all match; a protocol-relative `//host/…` (which quietly swaps the host) is refused outright. The PUT never leaves for anywhere but the peer we were already talking to. Peer body reads are bounded too: a hard cap, an idle timeout and a throughput floor (*A big layer on a slow peer*, below), so a hostile peer can't stream an unbounded body to exhaust memory or hold the connection open with a slow trickle.

There was a subtler memory hole behind that hard cap. The pull *enforced* the cap but still buffered the whole blob in a `Vec` before writing it — up to two gigabytes per layer, multiplied by every concurrent pull. The cap stopped a single hostile peer; it did nothing about a handful of honest large pulls landing at once. So the pull now streams: chunks go straight to the upload temp as they arrive, a running SHA-256 hashes them on the way past, and once the digest checks out the temp is committed into the blob store by an atomic rename — no re-read, no second copy. Peak memory per pull is one network chunk, whatever the layer's size. (The push handlers still buffered their request bodies at this point; the release hardening below fixed that too.)

### Honest push semantics

A push commits locally and to Raft, then the heal loop drives it up to
`[images] redundancy` copies afterwards. So what should a push *report*? The
manifest PUT returns `201 Created` with `OCI-Replication: pending` once Raft has
accepted the commit: authoritative, but not yet fully replicated. If the Raft
proposal fails or times out, the PUT returns `503 Service Unavailable` and the
client retries. An earlier version returned `202 Accepted` with a custom header,
and generic OCI clients happily treated that success-class status as a finished
push without ever reading our header. The status code is the one part of the
answer every client reads.


The GC arbiter got stricter too. It used to recheck only sole-copy protection at deletion time. Now it rechecks against the *full catalogue reference set* immediately before approving: a blob any manifest still references — its config, a layer, or the manifest blob itself — is never approved for deletion, even if the nominating node saw it as an orphan when it built the report. A fresh push can re-reference a blob between nomination and approval; this serialised recheck is the last chance to refuse, and it takes it.

### A scheme is a decision, not a default

Once the registry can serve TLS, `http://` stops being a neutral default and becomes an assertion — one that three separate code paths were making on their own.

The build-context URLs hardcoded it. So did the `buildah push`, via `--tls-verify=false`. So did the self-upgrade binary fetch. None of them worked against a TLS registry, and where plaintext did reach a listener they moved a build context (the caller's whole source tree) in the clear and pushed the result without checking the certificate they were pushing to.

The fix is dull, which is the point: derive the scheme once, from the same condition that decides whether the registry gets a TLS identity, and thread it. `ApiState` carries `registry_scheme` beside `registry_port`, both server-owned, so a caller can't smuggle either. `bun` computes it next to `cluster_http` rather than in two places — deriving the same fact twice is how the two answers drift apart, and this fact is already used by the P2P and heal peer URLs.

Two details worth stealing:

**Which client, not just which scheme.** The build runner fetched its context with a bare `reqwest::get`. Point that at `https://` and it fails, because a default reqwest client trusts the public CA roots and our registry's certificate is signed by the cluster CA. So the scheme change is only half a fix; the request has to move onto the client that holds the trust anchors too. Any time you make something TLS-aware, check whether the *client* knows about your PKI.

**`--tls-verify` mirrors reality.** It's now `--tls-verify={registry_over_tls}` rather than a constant. Against a plaintext registry the flag is still false — that's not a compromise, it's accurate, and there's no certificate to verify. What changed is that the value now describes the world instead of assuming it.

The upgrade path is the interesting counter-example, because it's the one where none of this touched integrity. Binaries are content-addressed and dual-signed; `verify_binary` checks the sha256 and the embedded release signature on every path, plaintext or not. Nobody was going to slip you a modified binary. What plaintext actually cost was *working at all* against a TLS-only registry, plus telling anyone on the path which build you were rolling out. Worth fixing, worth being precise about why — "we added TLS so nobody can tamper with the binary" would have been a nice story and a false one.

The registry's read side moved too, though for a different reason. Reads were open on the assumption of a loopback bind, which is right: a local `docker pull` shouldn't need a token. Published on a routable address, that same openness hands every image in the cluster to anyone who can reach the port — including the `cache/` copies of private upstream registries, pulled with the operator's credentials. So reads now need a principal when the bind isn't loopback. The classifier is deliberately strict: only an IP literal that *is* loopback counts. A hostname could resolve anywhere, and could resolve somewhere else tomorrow; `0.0.0.0` reads like a local default while being the most exposed bind there is. Both count as routable, because the failure we'd rather have is "you needed a token and didn't expect to".

## Release hardening: a push shouldn't need a layer's worth of RAM

Push a 400 MiB layer to Pickle. Previously, the HTTP handler collected the
request into memory before checking authentication, and completion read the
upload file back into another allocation. Four clients could exhaust a small
laptop VM without running a single container.

The handler now authenticates before reading the body and writes each incoming
chunk to the upload file before requesting the next one. That gives us
backpressure: a slow disk slows the sender. Completion hashes the file with a
64 KiB buffer on Tokio's blocking pool, syncs it, then renames it into the
content-addressed store. The digest must match before the blob becomes visible.
Manifests still need parsing in memory, so they have a separate 4 MiB limit.

A semaphore allows four simultaneous write requests. A fifth waits up to six
minutes for a slot, then receives HTTP 429 with `Retry-After: 1`. While it waits
its body stays unread on the socket, so the queue costs a connection, not
memory. (It used to get the 429 at once. Then docker pushed its layers in
parallel and gave up on the whole image. "Four clients, no `--insecure`"
below has the story.) Each upload
also owns a one-permit semaphore, so a PATCH can't change a file while a PUT
verifies it. An `OwnedSemaphorePermit` holds its semaphore through an `Arc`
(shared ownership), rather than borrowing the request's stack. Moving it into
`spawn_blocking` keeps the upload locked even if the client disconnects while
verification is running. Dropping the permit releases the lock automatically.
The expiry sweep skips uploads with an active writer.

Each request has a five-minute deadline and a 512 MiB byte limit. Failed body
reads discard their partial upload; abandoned sessions remain subject to expiry.
Both PATCH and PUT reject expired sessions and repository mismatches. These
limits bound active request processing, not total temporary disk usage; storage
quotas and the expiry sweep still matter.

One thing the chunk handler didn't look at for a long time was where a chunk
said it belonged. The OCI spec lets a client label each `PATCH` with
`Content-Range: <start>-<end>`, and says a chunk that arrives out of order must
get 416 (Range Not Satisfiable). Pickle ignored the header and appended
whatever came. Now picture a client whose 202 got lost on the way back: it
resends the same chunk, Pickle appends it a second time, and the push carries
on happily until the final `PUT`, where the digest doesn't match and the whole
layer has to start again. `check_content_range` now runs before a single byte
is written. It compares the chunk's start with the size of the upload file,
and on a mismatch answers 416 with a `Range: 0-<held - 1>` header, so the
client knows where to resume. The session survives the refusal. A `PATCH`
without the header is a streamed upload, and still appends. The parser accepts
the OCI spelling (`0-4`) and RFC 9110's (`bytes 0-4/*`), and returns
`Option<(u64, u64)>`: `?` works on an `Option` too, returning `None` from the
function at the first part that doesn't parse, just as it returns the error
from a function that gives back a `Result` (#2539).

The regression test sends half a body, waits until those bytes reach the upload
file, and only then sends the rest. An implementation that buffers until EOF
cannot pass it. Other tests leave an unauthorised body unfinished, saturate the
writer limit, and try to complete an expired session. This tests the behaviour
clients depend on, without relying on process memory measurements. The separate
release acceptance still needs to measure memory under real concurrent pushes
in the laptop VM.

### One shared cache means one path convention

The laptop test found two implementations of the same promise. `ImageStore`
wrote a layer to `blobs/sha256/<digest>`, while Pickle wrote it to
`blobs/sha256/<digest>/data`. Both pointed at the same base directory. Once the
runtime created a flat file, the registry could no longer create its directory.
The fallback then pulled upstream again instead of using the bytes on disk.

Both stores now use one path resolver and one layout, the registry's. Nothing
has shipped yet, so there's no flat-file cache in the wild to keep reading.
Enumeration ignores temporary filenames. A regression writes through the
registry and reads through the runtime.

That exposed a second assumption: rootfs generation IDs hashed each layer's
filename. Every registry layer's filename is `data`, so replacing a layer could
reuse the previous rootfs generation. We now take the digest from the parent
directory's name instead. Changed digests produce a new generation without
touching a running container's files. The tests exercise that property
directly.

Digest pins also contain a colon (`sha256:...`), as do registries with explicit
ports. That character separates lower layers in overlayfs mount options. We
encode it as `%3A` in rootfs directory components while preserving the original
OCI reference for registry requests. A path regression covers both a pinned
digest and a registry port; ordinary tag paths keep their existing layout.

## Trust nothing that comes over the wire

Pickle's pull-through cache and Grill's direct pulls both talk to registries we
don't control. Docker Hub is mostly well behaved. "Mostly" isn't a security
property, and a laptop test found just how many assumptions we'd made about the
other end.

Start with the header everyone trusts. Ask a registry for
`alpine@sha256:...`, and it can reply with different, perfectly valid JSON while
repeating the requested digest in `Docker-Content-Digest`. Parsing that JSON
proves nothing about its identity. Our first regression accepted a changed
configuration; the pull-through version accepted a changed index. Both came with
plausible headers.

So Grill and Pickle now share one verified fetch path. It hashes the exact bytes
of the root manifest before parsing them. If the root is an image index, it picks
the Linux entry for the node's architecture (explicitly Linux: the OCI library
used to pick the *client's* operating system, so a Mac asking for a Linux image
found nothing) and verifies that child manifest's bytes against the index's
descriptor. Then it checks the configuration bytes against the manifest. Every
check goes through one small function:

```rust
fn verify(bytes: &[u8], expected: &str, size: Option<i64>) -> Result<(), OciDistributionError> {
    let actual = format!("sha256:{:x}", Sha256::digest(bytes));
    if actual != expected {
        return Err(invalid(format!(
            "upstream content digest mismatch: expected {expected}, received {actual}"
        )));
    }
    if let Some(size) = size
        && u64::try_from(size).ok() != Some(bytes.len() as u64)
    {
        return Err(invalid(format!(
            "upstream descriptor size mismatch for {expected}: expected {size}, received {}",
            bytes.len()
        )));
    }
    Ok(())
}
```

`{:x}` formats the hash as lowercase hex. The second `if` is a *let chain*, new
in Rust 2024: `if let Some(size) = size && ...` runs the block only when the
pattern matches *and* the condition holds, with `size` already bound in the
condition. OCI stores sizes as signed integers, so `u64::try_from(size)`
refuses a negative one, and `.ok()` turns that `Result` into an `Option` we can
compare. A size of `-1` therefore can't equal any real length. The old code used
`size as u64`, which quietly turned `-1` into 18 quintillion and passed it to
`Vec::with_capacity`. It panicked before fetching a single byte.

We keep the verified bytes alongside the parsed manifest
(`VerifiedImageManifest`) and publish those exact bytes into Pickle. Serialising
the parsed struct again would change whitespace or field order, and with it the
digest. Layers are still hashed before they reach the cache.

Two more lessons from the same fixtures. First, a registry's upload `Location`
header isn't permission to follow it with credentials. The peer-replication
fix above constrained redirects; the catalogue client had the same hole and
would have sent an administrator's bearer to whatever server the header named.
Both now resolve the location with `url::Url` and refuse any change of scheme,
host or port. Second, public registries rate-limit and drop connections. A
privileged CI run lost its BusyBox pull to `Rate exceeded` after 42 other checks
passed. Reads now retry rate limits, temporary gateway errors and interrupted
streams, at most four attempts with jittered backoff, all inside *one* deadline,
so a stalled request can't reset the clock. Each attempt starts from an empty
buffer, so a half-received body never prefixes the next one. Authentication
failures, missing images and integrity failures don't retry: asking again won't
change the answer.

That first version had a blind spot, and a release candidate found it. The
deadline covered the whole read, so one stalled connection could spend all 30
seconds of a manifest budget and leave no time to retry. A slow CDN edge does
exactly that: one connection hangs while a fresh one would answer at once. The
run failed with `registry read deadline exceeded` after a single attempt. Now
each read has two limits, a ceiling per attempt and a total:

```rust
pub(crate) struct RegistryReadBudget {
    pub(crate) attempt: Duration,
    pub(crate) total: Duration,
}

pub(crate) const METADATA_READ: RegistryReadBudget = RegistryReadBudget {
    attempt: Duration::from_secs(30),
    total: Duration::from_secs(120),
};
```

A `const` is evaluated at compile time and inlined wherever it's used, which is
why `Duration::from_secs` has to be a `const fn` to appear here. The retry loop
gives each attempt `min(now + attempt, deadline)` through
`tokio::time::timeout_at`, and treats an expired attempt like any other
transient failure. A single metadata attempt keeps the old ceiling (30
seconds); the two-minute total leaves room for the retries. Layers had the
same shape, 120 seconds an attempt and six minutes in all, until we noticed
what that meant for a big layer on a slow link (below). Server errors (500, 408) and refused connections joined the transient
list too. The unit tests drive it with `#[tokio::test(start_paused = true)]` and
`std::future::pending()`, a future that never completes, so "the registry hung
for 30 seconds" takes no real time at all.

Retries help when the internet is slow. They can't help when it's gone, and
some clusters never had it: air-gapped sites, or a CI job that shouldn't depend
on a CDN's mood. So digest-pinned images can come from a mirror:

```toml
[images]
mirrors = { "public.ecr.aws" = "mirror.internal:5000" }
```

Why only digest-pinned ones? Because a digest makes the mirror harmless. When a
deployment asks for `busybox@sha256:9532…`, Bun hashes the index, the platform
manifest, the config and every layer it receives, whoever sent them. A mirror
that serves anything else fails verification, and Bun falls back to the real
registry. A tag is different. `busybox:1.37` means whatever the registry says
today, so a mirror answering it would be choosing the image for us. Tags always
go home.

Validation happens while the config parses, not when the first pull fails:

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "BTreeMap<String, String>", into = "BTreeMap<String, String>")]
pub struct ImageMirrors(BTreeMap<String, String>);

impl TryFrom<BTreeMap<String, String>> for ImageMirrors {
    type Error = ImageError;

    fn try_from(mirrors: BTreeMap<String, String>) -> Result<Self, Self::Error> {
        Self::new(mirrors)
    }
}
```

`TryFrom` is the standard library's trait for fallible conversions, and `type
Error = ImageError;` is an *associated type*: each implementation names its own
error type, where Go would return a bare `error` interface. The `try_from`
attribute tells serde to deserialise a plain map first, then run it through our
conversion. There's no way to build an `ImageMirrors` holding `https://…` or a
path, so the pull code never has to check again. Loopback mirrors use plain
HTTP, like the loopback registries the tests already use; everything else stays
on HTTPS.

### A layer is a stream, not a buffer

The November 2026 audit (#2424) read both pull paths, Bun's direct pull and
the pull-through cache, and found the push-side lesson above unlearned on the
way in. Each read a layer into a `Vec<u8>`, then hashed it, then wrote it.
On a 2 GB Wyse a 1.5 GB layer is more than the node has: a `Vec` doubles its
capacity as it grows, and Bun's `OOMScoreAdjust=-900` means the kernel kills
the node's workloads first. The deadline was wrong too. 120 seconds an
attempt, restarting from byte 0, means a 400 MB layer over a 20 Mbit/s link
(160 seconds) could never arrive. And the pull-through cache held one
node-wide lock for each fill, so every other new image waited behind it.

Both paths now call one function, `grill::oci_pull::pull_layer_to_store`. It
opens an upload in the blob store (the same temporary file a `docker push`
writes), reads the response with `oci_client`'s `pull_blob_stream`, feeds
each chunk to a SHA-256 hasher and gathers it into a one-megabyte batch, and
appends each batch to the upload file. When the stream ends it checks the
size and the digest, and only then renames the file into
`blobs/sha256/<digest>/data`. On any error the upload is removed. Memory
holds one batch, whatever the layer's size.

The function keeps its progress in a small struct and its attempts in a
`loop`, rather than in a closure handed to `retry_registry_read` as before:

```rust
struct LayerTransfer<'a> {
    client: &'a Client,
    reference: &'a Reference,
    layer: &'a OciDescriptor,
    store: &'a BlobStore,
    size: u64,
    upload: String,
    hasher: Sha256,
    received: u64,
    resumed: bool,
}
```

The `'a` is a *lifetime parameter*. A struct that holds references has to
say how long they live, and `'a` says "all of these borrow from something
that outlives this struct". The compiler then refuses any use of a
`LayerTransfer` after the client or the store it borrows has gone. It's the
same promise a Go programmer makes silently when stashing a pointer in a
struct; Rust makes you write it down. `impl LayerTransfer<'_>` in the
methods below means "for whatever lifetime it has"; they don't need to name
it.

Owning the state is what makes resuming possible. The retry closure built a
fresh future for each attempt so that a broken response couldn't leak a
prefix into the next one. Now the bytes already written and hashed are
exactly the prefix we want to keep. A retry calls `pull_blob_stream_partial`
with `received` as the offset, which sends `Range: bytes=N-`. A registry that
honours it answers `206 Partial Content` and the transfer carries on. One
that ignores it answers `200` with the whole blob, and we start the upload
again. If the digest of a resumed transfer is wrong, the registry may have
served a range of different bytes, so that earns one clean retry from byte 0
instead of a terminal error.

The deadline changed shape. An attempt fails when nothing arrives for 60
seconds (`LAYER_IDLE`), each `stream.next()` wrapped in its own
`tokio::time::timeout`, not when the whole layer is slow. That alone would
let a registry trickle a byte a minute forever, so all attempts together get
six minutes, or the layer's size at 64 KiB/s if that's longer. The error says
which: `layer sha256:… of N bytes did not arrive within T s (M bytes
received)`. It used to be `registry read deadline exceeded on attempt 3 of
4`, which blamed the registry for a layer that was simply big.

Before any of that, a pull adds up the sizes of the layers it doesn't hold
and compares the sum with the room left under `[images] max_storage`. The
manifest is already verified, and the upload file would refuse the first
byte past the ceiling anyway, but refusing early means a node never downloads
most of a layer it can't keep. `BlobStore::remaining_capacity` reads the
budget the registry and the runtime share. The test that pinned the old
behaviour set the ceiling to one byte and expected the layer to be fetched
anyway; its new sibling expects zero layer requests.

The slow-layer test needed a registry that keeps sending. The hermetic
fixture gained a `trickle` fault that sends the layer in pieces 40 seconds
apart. The test pauses Tokio's clock, advances 40 seconds, resumes, and
repeats. Five gaps make 200 simulated seconds, past the old 120-second
attempt, each inside the 60-second idle deadline. Under the old code the
attempt was abandoned and the layer requested twice; now it arrives once. A
`resumable` fault sends a true prefix, breaks the connection, and honours the
range on the retry, and its test counts exactly one ranged request.

The first version resumed the clock for a real 100 ms "for the piece to
cross the socket" before the next advance. On a loaded host 100 ms isn't
always enough, and a piece the puller hasn't read yet makes the next advance
count twice against its idle deadline: 80 simulated seconds without a byte
(#2801). So now the test advances only once it has seen the piece arrive. The
fixture pads the layer to five and a half megabytes and cuts the pieces at
exactly one write batch, so the puller appends each piece to its upload file
as soon as the last byte of it arrives, and the test watches that file grow.
It also waits for the server to have armed the next gap's timer, since an
advance made before then would move the clock past a timer that doesn't
exist yet. The bytes crossing the socket still take real time, but nothing
in the verdict depends on how much.

The cache's lock went per image. `FillLocks` maps
`"<cached repository>@<tag or digest>"` to an `Arc<Mutex<()>>`, and a fill
holds an `OwnedMutexGuard`: a guard that owns an `Arc` of its mutex rather
than borrowing it, so it can outlive the map lookup that produced it. The
map drops an entry once its `Arc::strong_count` is one, meaning nobody holds
or waits for it. A suite test stalls one image's upstream forever and checks
that another image still fills within ten seconds; with one shared key it
times out.

`UpstreamRegistry::fetch_blob` still returns a `Vec<u8>`, for the few blobs
that really are small: cosign signatures and test fixtures. It now refuses
anything over 64 MiB before asking. Layers go through the new
`store_blob`, whose default implementation (for the test doubles) still
reads into memory, and which `OciUpstream` overrides with the streaming
function.

### Not every layer is gzip

The same audit (#2465) noticed the unpacker wrapped every layer in a
`GzDecoder` without looking. OCI allows three layer formats: a plain tar, a
gzipped tar and, since image-spec 1.1, a zstd-compressed tar, which BuildKit
writes with `compression=zstd`. An image like that applied fine, downloaded
and verified, and then failed on every node with `invalid gzip header`.

The obvious fix is to read the layer's media type from the manifest. Only
one of our three paths has it, though: a cluster or pull-through image
arrives at the runtime as `LocalImageBlobs`, a list of file paths. So the
unpacker looks at the bytes instead, which every path has. `1f 8b` starts
every gzip stream, `28 b5 2f fd` every zstd frame, and a tar has `ustar` at
offset 257 (or, if it's empty, a first block of zeros). Anything else fails
with `unsupported layer compression` and the first four bytes, which beats a
gzip error for a file that was never gzip.

```rust
fn layer_reader(file: File, digest: &str) -> Result<Box<dyn std::io::Read>, ImageError> {
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let head = reader.fill_buf()?;
    if head.starts_with(&[0x1f, 0x8b]) {
        return Ok(Box::new(flate2::read::GzDecoder::new(reader)));
    }
    // … zstd, then plain tar, then the error
}
```

The three readers are three different types, and a function can return only
one. `Box<dyn Read>` is that one type: a pointer to *something* that
implements `Read`, with calls dispatched through a table at run time, much
like a Go interface value. `tar::Archive` doesn't care which it gets.
`fill_buf` lets us peek without consuming: the bytes stay in the
`BufReader`'s buffer, and the decoder reads them again from the start.

The direct pull, which does have the manifest, also refuses an unknown layer
media type before downloading it, naming the type. The pull-through cache
doesn't: it caches cosign signature images too, whose "layers" are JSON, so
there the bytes decide at unpack time.

An apply used to accept such an image anyway, because binding only asked the
registry for a digest and never saw the manifest. So `relish apply` said yes,
and then every node's pull failed. The binder now checks too (#2528). Once it
has bound an image, `check_layers` looks for the layers in the catalogue
first: a Pickle image, or the pull-through cache's copy, is already there,
and checking it costs nothing. For anything else it asks the registry for the
platform manifest, one more request per distinct image an apply binds (an
image named twice in one apply is checked once, like the digest). That's the
price, and we judged it worth paying: an apply already waits on one round trip
per image, and a refusal at apply names the image and the type while the
person who wrote it is still looking. A registry that doesn't answer within
the binding timeout doesn't fail the apply; the pull still refuses the image
on the node, as before. For a multi-platform image in the catalogue, every
catalogued platform is checked except the `unknown` entries BuildKit adds for
its build attestations, whose layers are JSON and which nobody runs. The test
`a_cluster_apply_refuses_an_image_whose_layers_no_node_can_unpack` applies an
image with an `lz4` layer and finds an error naming the type and nothing in
Raft.

### A restart shouldn't need a leader

Chapter 17 tells how a warm digest pin stopped asking the registry (#790):
the pull keeps the index, manifest and config it verified under
`metadata/sha256/`, and the next pull of that pin resolves from disk. The
audit found the shortcut covered only images fetched straight from an
external registry (#2421). Images that came through Pickle, pushed to the
cluster or filled by the pull-through cache (the default path for external
images), went through `unpack_local`, which kept nothing. So every container
create asked the catalogue again, and a catalogue read needs a leader to
confirm it. Lose quorum, and a crashed replica couldn't restart, though its
rootfs and `.complete` marker sat right there on disk.

The fix gives the runtime what the direct pull already had. `LocalImageBlobs`,
what the cluster source hands over, gained the platform manifest and the
index that named it, as paths into the blob store: Pickle keeps raw manifest
bytes as blobs anyway, so there's nothing new to fetch. After a successful
unpack of a digest pin, `unpack_local` stores those bytes and the config
through the same `store_metadata`, which checks each against its digest
first. `pinned_image_from_local` doesn't change at all, and keeps re-hashing
every file it reads. A failure to store is a warning, not a failed pull: the
metadata is a cache, and a miss only means the next start asks the source.

The fields are `Option`s, so a test double, or a source that has no manifest
to give, leaves them `None` and gets the old behaviour. Tags still never take
the shortcut. The unit test serves an image once from a fake source that
then answers "no leader", as the catalogue does without quorum: the second
pull succeeds with the same rootfs and the source sees one call, for a
cluster image and a pull-through one alike. Then it overwrites the stored
metadata, and the next pull goes back to the source.

## Who owns these bytes?

Content addressing answers "are these the right bytes?". It says nothing about
who may publish them, who may delete them, or whether a push really happened.
Those questions kept coming back, so let's take them in the order a push meets
them.

**The push has to be real.** Imagine `catalog.json` has become unwritable. The
original handler updated its in-memory catalogue, logged the error and returned
`201 Created`. The image existed until Bun restarted. Now a manifest commit takes
the catalogue's write lock, persists the next catalogue and only then publishes it
in memory. It takes the lock with `write_owned()` rather than `write()`: an owned
guard holds an `Arc` to the lock instead of borrowing it, so we can move it into
`spawn_blocking` and the file write keeps the lock even if the HTTP client hangs
up halfway through. A client can also reach a perfectly healthy follower.
Storing the blobs there doesn't make the manifest visible in Raft, so the
follower forwards a `RegistryMutation` to the leader over node TLS. It's an enum
of the few registry operations a node may ask for, not an arbitrary Raft command,
and the leader derives the node's identity from its certificate, so a request
body can't speak for another node's storage.

**Repositories own metadata; content is shared.** Push the same image to
`production/app` and `rbtest-run1/app` and the bytes have one digest. The
catalogue used to keep one row per digest, so deleting the test tag could strip
`latest` from production. Rows are now keyed by repository *and* digest, while
blob files stay shared and garbage collection counts references from every
repository. Uploads belong to the credential that started them too: Pickle
records a fingerprint of the token, so another deploy token with the upload URL
can't append to someone else's half-finished push.

**Late publications mustn't undo collection.** Here's the race that took longest
to see. A node checks that its blobs exist and proposes a manifest, but the
proposal times out. Garbage collection then deletes one of those blobs. The old
proposal is still in flight and can reach Raft later, advertising bytes that are
gone. A local mutex can't help, because the two events happen on different sides
of the network. So every storage node has a *GC generation*, a counter in the
replicated state that goes up whenever Raft approves a deletion on that node. A
publication carries the generation its author observed, and the state machine
checks it when the entry is applied:

```rust
fn registry_publication_is_current(
    &self,
    commit: &crate::pickle::types::ManifestCommit,
) -> bool {
    commit.holder_nodes.iter().all(|node| {
        self.state
            .registry_gc_generations
            .get(node)
            .copied()
            .unwrap_or(0)
            == commit.observed_gc_generation
    })
}
```

`iter().all(...)` returns `true` only if the closure is true for every holder,
like Python's `all()`. `get` returns an `Option<&u64>` (a reference into the
map), `.copied()` turns it into an `Option<u64>`, and `unwrap_or(0)` supplies a
default for a node that has never collected anything. Unlike `unwrap`,
`unwrap_or` can't panic. A stale publication gets `RegistryPublicationStale`,
which the client sees as a retryable 503; its next attempt reads a fresh
generation and checks its blobs again. The GC side increments the counter with
`checked_add(1)` and refuses the whole deletion on overflow rather than wrapping
round to an old value. And because the publisher persisted its local catalogue
*before* proposing, an explicit refusal now restores the previous local
catalogue. A timeout doesn't: the council may have committed after all, so the
local state waits for a retry to settle the question.

The replication healer had the same shape of bug. It read a holder list, copied
some bytes and wrote the whole list back, resurrecting any copy that GC had
removed in the meantime. Raft now refuses whole-list updates. Instead, the node
that *received* the copy hashes its local files and confirms only its own
holding (`ImageCopyConfirmation`), checked against the same GC generation. The
storage node speaks for itself.

**Test images have to disappear completely.** `relish test` (Chapter 15) pushes
throwaway images into repositories under a reserved `rbtest-<run>/` namespace,
held by a lease. Cleaning those up is harder than it sounds, because partial
uploads may sit on nodes that never published anything. So before a node accepts
a single byte for a leased repository, it records a *writer receipt* in Raft:
"node N may hold data for repository R under lease L". Cleanup then runs in two
stages. First, every workload using the lease must be confirmed retired. Then
each node with a receipt deletes its partial uploads and metadata and confirms,
and only when the last receipt is gone does the lease disappear. Until then the
API answers 202 `CleanupPending`, which is an ordinary state, not a failure. An
ordinary app can't reference an `rbtest-` image at all, so a finished test can't
pull the rug from under production. Test volumes follow the same pattern: an
ownership checkpoint on disk before the loop image or subvolume exists, and a
normal (never lazy) unmount before anything is deleted.

Whose clock decides that a lease has expired? At first, each storage node
stamped its own time on its requests, so a node running a minute slow could keep
writing for a minute after its lease ended. The state machine can't read the
clock itself: every council member replays `apply` and must reach the same
answer. So the leader stamps its own time as it turns a mutation into a Raft
entry. One clock decides for everyone.

Finally, uploads that die with Bun. A crashed Bun leaves partial files but no
session map. On startup Bun takes an exclusive file lock on the image store (so
two Buns can't sweep each other's uploads), removes regular files whose names
match our generated upload IDs, and refuses to start if it finds anything
unexpected. It never follows a symlink out of the upload directory.

The lock is an `flock`, held by `UploadDirectoryOwner`, and it had a quirk we'd
already met in Chapter 9's quickstart operations. An `flock` belongs to the
open file description, which a child process shares until its `exec` closes
its copy. When another thread was halfway through spawning a process, closing
our descriptor didn't release the lock, so a replacement owner claimed
straight after the old one dropped was refused as busy (#497). Nothing in
production claims twice in one process. A full parallel `cargo test` does,
though, so the owner now holds a `file_lock::FileLock` (Chapter 9), whose
`Drop` calls `unlock()` before the file closes.
A refused claim had the same problem one step earlier: it locked the file,
found an unrecognised entry and returned an error, closing the file without
unlocking it. So the claim now builds the `UploadDirectoryOwner` as it takes
the lock, and every refusal after that point unlocks through the same `Drop`.

`Drop` has one blind spot: `execv`. A self-upgrade or rollback (Chapter 14)
replaces the Bun process image in place, and no destructor runs on the way.
The descriptor is close-on-exec, so Bun's own copy goes, but a child another
thread was forking at that moment still holds one until its own `exec`. In the
0.2.1 qualification soak a rollback hit exactly that window. The new image's
claim was a non-waiting `try_lock`, found the lock busy and exited, and systemd
restarted Bun (#1198). The child holding the lock was still listed under the
name of the Tokio worker thread that forked it. So startup now claims with
`FileLock::lock_within` and waits up to ten seconds (`UPLOAD_OWNER_WAIT`). A
forking child lets go within milliseconds, and a real second Bun on the same
store keeps its lock and is still refused, just ten seconds later.
`a_claim_waits_out_a_briefly_held_lock_and_refuses_a_lasting_one` holds the
lock from another descriptor, releases it after 300 ms and expects the claim
to succeed. It then expects a claim that waits 200 ms to fail against a lock
that stays held.

The test that ties this together launches the real binary, pushes the same
content into an ordinary and a leased repository, leaves another upload half
finished, and sends SIGKILL. A replacement Bun must retire the lease on its own,
with no renewals, while the ordinary image still returns exactly its original
bytes. A three-node variant kills the storage-owning leader and checks that the
survivors carry its receipts forward until it returns and cleans up.

## Letting docker in

The design doc said `docker push` and `crane push` work against Pickle. Then a comment in `pickle/build.rs` said Pickle never accepts HTTP Basic auth. Both were in the repository at the same time, and only one of them could be true. Which one?

The comment was. Every credential check in the registry read `Authorization: Bearer …` and nothing else. That suits `relish` and peer replication, which send a bearer. It doesn't suit docker. `docker login` and `docker push` send `Authorization: Basic base64(user:password)`, and they only send it after the server asks. Docker's first request is an anonymous `GET /v2/`. If the answer is a 401 with `WWW-Authenticate: Basic realm="…"`, docker remembers the scheme and attaches its stored credential to everything after. If the 401 names no scheme, docker has nothing to go on. Pickle's 401s named nothing. So on any registry that wanted a principal, docker never offered its credential, and when crane offered one anyway, Pickle ignored it. The only stock push that worked was an anonymous one to a standalone node's loopback registry before anyone created an API token.

There were two ways out. We could correct the docs and make `relish build` the only door. Or we could let standard clients in properly. The second turned out to be small, so we did that. Before writing any code, we decided what we would *not* do:

- **No second credential.** The Basic password is an ordinary Reliaburger API token. The username is ignored: clients insist on sending one, but the token alone names the principal, and checking a field that carries no authority would only add a way to get it wrong.
- **No Basic in the clear.** Basic is refused on a plaintext connection, even with a valid token and even for a read the loopback listener would serve to anyone. Accepting it would teach clients that sending the token in the clear works.
- **No Docker token service.** The other challenge, `WWW-Authenticate: Bearer realm="https://…/token"`, has the client swap its credential for a short-lived token at a separate endpoint. Every client we care about speaks Basic, and a token service would mint a second kind of credential in exchange for the API token the client already holds. That's more moving parts and no extra security.

### One authorisation path, two envelopes

The tempting implementation threads "was this Basic?" through every handler. Blob upload, chunk, completion and manifest push each authorise separately, because they have different role requirements and quota checks. Five call sites means five chances to forget one. Instead, a single middleware sits at the router's edge and rewrites the envelope before any handler sees the request:

```rust
async fn standard_client_credentials(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let over_tls = request
        .extensions()
        .get::<crate::sesame::connection::TlsTransport>()
        .is_some();
    let credential = basic_credential(request.headers());
    if !over_tls && !matches!(credential, BasicCredential::Absent) {
        return oci_error(StatusCode::UNAUTHORIZED, "UNAUTHORIZED",
            "HTTP Basic credentials are only accepted over TLS".to_string());
    }
    match credential {
        BasicCredential::Absent => {}
        BasicCredential::Token(token) => { /* replace the header with `Bearer {token}` */ }
        BasicCredential::Malformed => return basic_challenge(malformed_basic()),
    }
    let response = next.run(request).await;
    if over_tls && response.status() == StatusCode::UNAUTHORIZED {
        return basic_challenge(response);
    }
    response
}
```

`axum::middleware::from_fn(standard_client_credentials)` turns this plain `async fn` into a layer. `next.run(request).await` hands the request to everything inside the layer (the routes and their handlers) and gives back their response, so the function can act on the way in and the way out. On the way in, a Basic credential becomes the equivalent bearer. On the way out, any 401 from a TLS connection gets the `Basic` challenge that makes docker offer its credential. Every role, repository and lease check below the layer is byte-for-byte the bearer path. A ReadOnly token can pull and can't push, whichever envelope it arrives in.

`BasicCredential` is an enum whose variants carry different data. `Token(String)` holds the password. `Absent` and `Malformed` hold nothing. A C programmer would reach for a struct with a status code and a nullable string. Here the string only exists in the variant where it means something, so the compiler won't let you read a token out of a malformed header. `matches!(value, Pattern)` is a macro that evaluates to `true` when the value fits the pattern, a one-line `match` for when all you want is a yes or no.

### Ask the wire, not the config

How does the middleware know the connection was TLS? The obvious answer is a `registry_over_tls: bool` from configuration, and it's wrong. Bun decides to serve TLS when the node has an identity. If building the TLS config then fails, it logs the error and serves plaintext. A flag set from configuration would still say "TLS" and would happily accept a password sent in the clear.

So the evidence comes from the listener. The TLS accept loop (moved out of the `bun` binary into `sesame::connection::serve_router_over_tls` so tests can drive the real thing) attaches a marker to every request it serves:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsTransport;

let service = service.layer(axum::Extension(TlsTransport));
```

`TlsTransport` is a *unit struct*: a type with no fields and exactly one value, also written `TlsTransport`. It takes up zero bytes. It's useful because of its *type*. An HTTP request's extensions are a map keyed by type, and `request.extensions().get::<TlsTransport>()` asks "is there a value of this type in the map?". The `::<TlsTransport>` turbofish names the key. The plaintext listener, plain `axum::serve`, never inserts one, so the absence of the marker is the proof. A Go programmer would stash a sentinel in a `context.Context` under a private key type. This is the same idea, except the key *is* the type, so there's nothing to collide with.

### What the real client found

The unit tests drive the router with a fake TLS marker. `tests/suite/registry_standard_clients.rs` goes further: it serves the registry through the real `serve_router_over_tls` with a node certificate named `localhost`, then pushes an image with reqwest's `basic_auth`, verifying the certificate against the cluster root as docker would. It also has an ignored test that runs actual `crane`: `crane auth login`, `crane append` to push, `crane manifest` to pull back.

That test failed on its first run, and not on authentication. crane asks `HEAD /v2/{name}/manifests/{tag}` before it pushes a manifest, and Pickle routed manifests for `GET` and `PUT` but not `HEAD`. The answer was 405, which crane treats as fatal. So "crane push works" had been false twice over: once for credentials and once for a missing verb. containerd asks the same question. The fix is a `manifest_head` that returns the `GET`'s status and headers, with the exact `Content-Length`, and no body.

That's why the crane test exists at all. The spec says a registry "MUST" support manifest `HEAD`, and we could have read that sentence a dozen times and still missed that we didn't. A real client doesn't miss it.

### Four clients, no `--insecure`

Look at that crane test again, though. It passed `--insecure`, so crane never checked the certificate. It pushed with `append` and read back only the manifest, never a layer. And it ran behind a gate. Meanwhile the manual promised `docker push`, and the design doc added podman, skopeo and oras for good measure. For anyone wiring Reliaburger into their own CI, `docker push` is the first thing they'll try. So in 0.2.1 we made the claim earn its keep: CI now runs docker, podman, skopeo and crane against a Pickle TLS listener. Each one verifies the cluster CA the way a user would set it up, logs in with an API token, pushes a two-layer image, pulls every layer back and compares digests. Each is also refused three ways: a wrong token, another cluster's CA, and a scoped token pushing outside its namespace.

Setting that up honestly took more thought than the tests did. docker treats every registry on `127.0.0.0/8` as insecure. It skips the certificate check and falls back to plaintext, which would hide exactly the failure we wanted to catch. So the tests can't use `localhost`. `scripts/standard-clients-host.sh --provision` maps `pickle-clients.test` to the machine's own LAN address in `/etc/hosts`, and each test issues a node certificate with that name, listens on that address, and drops its root CA into `/etc/docker/certs.d/<host:port>/ca.crt` (or the podman equivalent) for the length of the test.

That last step is a nice excuse for `Drop`. The test holds a `TrustedCa` value, and Rust runs its `drop` method when the value goes out of scope, panic or no panic:

```rust
impl Drop for TrustedCa {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
```

A C programmer would write a `goto cleanup`; Go has `defer`. Here the cleanup belongs to the type, so no test can forget it. A failed assertion unwinds the stack, every value on it is dropped, and the CA leaves `certs.d` either way.

How do you prove a pull downloaded the layers rather than finding them in a local cache? Ask the server. The test wraps Pickle's router in one more `from_fn` layer that records every successful blob `GET` into an `Arc<Mutex<Vec<String>>>`. The mutex is `std::sync::Mutex`, not tokio's: the critical section is a single `push`, and nothing awaits while holding it. podman pulls into a second, empty image store. docker deletes the image and prunes its build cache first. Then each test asserts that every layer digest shows up in the log.

docker found two bugs, and neither was one we were looking for.

The first showed up only on CI's docker 28, which still uses the classic image store and pushes Docker's own schema 2 manifest, not an OCI one. Pickle stored it faithfully and then served it back as `application/vnd.oci.image.manifest.v1+json`, because the code that picked a `Content-Type` only knew two answers: an OCI index or an OCI manifest. docker compares the header with the `mediaType` inside the body and refused the pull: `mediaType in manifest should be 'application/vnd.oci.image.manifest.v1+json' not 'application/vnd.docker.distribution.manifest.v2+json'`. The push had worked. The pull of the very same image didn't. Now a manifest that names its own media type is served as that type, and `a_docker_schema_2_manifest_is_served_as_its_own_media_type` pins it for `GET` and `HEAD`.

The second needed docker 29. With the containerd image store, docker 29 opens an upload for every blob of the image at once and streams them in parallel. Our little image was enough to fill all four of Pickle's write slots. The next request got a 429, and docker didn't retry it: the whole image failed with `unexpected status ... 429 Too Many Requests`. The slots were there to bound memory, not to turn clients away. A request waiting for a slot hasn't read its body, so it holds a socket and nothing else. So admission now waits:

```rust
match tokio::time::timeout(WRITE_ADMISSION_WAIT, writers.acquire_owned()).await {
    Ok(Ok(permit)) => Some(permit),
    Ok(Err(_)) | Err(_) => { /* 429 with Retry-After: 1, as before */ }
}
```

`acquire_owned` returns a future that resolves when a permit frees up. `tokio::time::timeout` races it against a clock and gives back `Err(Elapsed)` if the clock wins. The inner `Result` is the semaphore's own: it fails only if someone closes the semaphore, which nobody does, but the type says it can happen, so the `match` handles it. The unit test `an_excess_writer_waits_for_a_free_slot_instead_of_failing` holds all four slots with uploads whose bodies never arrive, starts a fifth, then frees one slot and checks the fifth is admitted. It uses `#[tokio::test(start_paused = true)]`, so the minute-long timeout in its sibling test takes no wall-clock time at all.

That clock was a minute at first, and a minute was too short (#2466). Each upload request may take five minutes to arrive (`UPLOAD_TIMEOUT`) and carry 512 MiB (`MAX_REQUEST_BYTES`); the bound keeps one slow client from holding a slot for ever. But it also means four slow, perfectly live uploads can hold every slot for longer than a minute, and then the fifth layer got the 429 docker never retries. The wait is now derived from the upload timeout, so it can't fall behind it again:

```rust
const WRITE_ADMISSION_WAIT: std::time::Duration =
    std::time::Duration::from_secs(UPLOAD_TIMEOUT.as_secs() + 60);
```

A `const` is evaluated at compile time, so only `const fn`s can appear on its right-hand side. `Duration::from_secs` and `Duration::as_secs` are both `const fn`, which is why one constant can be computed from another here. Heal copies between nodes (`/replicas/`) can hold their request for five minutes as well, so they now queue for their own four slots and never take a client's. `a_queued_writer_outlasts_a_slow_but_live_upload` waits two virtual minutes with every slot held and checks the fifth writer is still queued, then admitted. `a_running_replica_copy_leaves_every_client_write_slot_free` stalls a heal copy and three uploads and checks that a fourth upload goes straight through. The manual now states all of these limits, and `the_manual_states_the_registry_push_limits` renders them from the constants and looks for them in the chapter, so the two can't drift apart (#2520).

The rest were already right, and now there are tests to keep them that way. docker's anonymous `GET /v2/` gets the `Basic` challenge and an OCI error body. It now also gets `Docker-Distribution-API-Version: registry/2.0`, which the spec asks for and docker reads to tell a v2 registry from anything else. A blob `HEAD` returns the digest and the real length. And when skopeo copies an image between two repositories, it offers a cross-repository mount (`POST …/blobs/uploads/?mount=<digest>&from=<repo>`). Pickle doesn't mount. It answers `202` with an ordinary upload location, which the spec allows, and skopeo uploads the bytes instead. All three have portable tests next to the client ones, so you don't need docker installed to break them.

oras speaks the same API, but nothing runs it, so the manual calls it untested. A claim you haven't checked belongs in the docs as a guess.

The honest limits for 0.1.0 are in the manual and design doc. Basic-auth clients need a TLS listener, which a cluster node with an identity has and a plaintext node doesn't. Node certificates name the node rather than an address, so a hostname-verifying client has to reach the registry by the node's name and trust the cluster root CA. And a loopback-only TLS listener answers docker's anonymous probe with 200, so docker never learns to send credentials there. Clustered listeners are routable, so that last one only bites hand-built setups.

Opening the door to docker also showed us who else could walk through it. The Basic middleware makes every client take the bearer path, and the bearer path checked the token's role but never its scope, so a Deployer scoped to one namespace could push to any repository. Repositories now map to namespaces (`team-a/web` belongs to `team-a`), and a scoped token can only push and pull inside its own. Chapter 10 has the rule and the awkward cases, like what a bare `web` belongs to.

A token's scope wasn't the last thing the registry forgot. A `[permission]` block can narrow a Deployer token to, say, `deploy` on `shop/web` and nothing else. The API honoured that, and so did `/v1/build` for the image it pushes, but the registry port only asked about role and scope. With that token as the password, `docker push NODE:5050/shop/api:v1` went through, and the next apply of `shop/api:v1` ran whatever it pushed (#2398). The write gate now asks one more question after the scope check:

```rust
let deploy = crate::config::PermissionAction::Deploy;
match repository_namespace(repository) {
    Some((namespace, app)) if spec.allows(deploy, app, namespace) => Ok(()),
    Some((namespace, app)) => Err(PermissionDenied::App { /* ... */ }),
    None if spec.allows_cluster_wide(deploy) => Ok(()),
    None => Err(PermissionDenied::ClusterWide { /* ... */ }),
}
```

The `if` after a pattern is a *match guard*: the arm matches only when the pattern fits and the condition holds, so the two `Some` arms split on whether the block allows the push without a nested `if`. A bare name like `web` places no namespace, so only a block that grants `deploy` on every app everywhere covers it, the same rule `/v1/build` applies. Reads stay outside blocks, because there's no pull action to grant. The block comes from the node's replica of the desired state, and `permission_refusal` copies out only the writer's own entry inside `read_desired`, rather than cloning the whole desired state for every blob a push uploads.

## A burger in the five-minute tour

For a long time the tour ran podinfo and nothing of yours. Pulling somebody else's image proves the runtime works. It doesn't prove the thing this chapter is about: that you can go from source to a running, signed image without Docker on your laptop or an account anywhere. So the tour now builds `examples/demo/burger`, a Go service of about 130 lines that takes a burger order and asks podinfo's backend, by its service name, which kitchen cooked it:

```sh
curl -fsSL https://reliaburger.com/demo/burger.tar.gz | tar xz
relish build burger/burger.toml
relish apply burger/burger.toml
curl http://burger.localhost:18080/order
```

Three things had to change for those four lines to work on a laptop cluster.

The quickstart's VMs had no Buildah. The guest image now carries it, and with it the Ubuntu packages it depends on: containers-common, the CNI plugins and netavark. That's about 75 MiB installed, most of it the CNI plugins, which a build that never touches the network doesn't need. We took them anyway. Leaving out a hard dependency with `dpkg --force` would save a few megabytes and cost us a package manager that no longer trusts its own state.

`relish build` uploaded the context to `localhost:5050`. On a node that's the registry. On a laptop it's nothing at all, because the quickstart forwards the registry to `127.0.0.1:15050`. The CLI already knew that: the managed context records every host forward, and `relish upgrade` has used it since chapter 14. So the build now asks for the declared forward when you don't name a port:

```rust
match (registry_port, declared_registry) {
    (Some(port), _) => context_upload_url(scheme, port, digest),
    (None, Some(origin)) => match origin.trim_end_matches('/').split_once("://") {
        Some((declared_scheme, address)) => {
            context_upload_url_at(declared_scheme, address, digest)
        }
        None => context_upload_url_at(scheme, origin.trim_end_matches('/'), digest),
    },
    (None, None) => context_upload_url(scheme, DEFAULT_PICKLE_PORT, digest),
}
```

Matching on a tuple, `(a, b)`, checks both values at once, and `_` means "any value, and I don't care which". The first arm reads "an explicit port wins, whatever the context says". Go would need a small `if` ladder here. The `match` also has to cover every combination, so a fourth case can't slip through unhandled. The forward and the API forward lead to the same VM, so the node that receives the build request finds its context in its own registry.

And the Dockerfile had to be quick for two platforms. Builds targeted `linux/amd64` and `linux/arm64` by default then (we changed that later, [below](#building-for-the-nodes-you-have)). The usual way to build for an architecture you aren't running on is to emulate it with QEMU's user-mode binfmt handlers, and that makes a compiler several times slower. The burger's Dockerfile never runs a foreign instruction:

```dockerfile
FROM --platform=$BUILDPLATFORM public.ecr.aws/docker/library/golang:1.27.1-alpine@sha256:8a59… AS build
ARG TARGETARCH
RUN --network=none CGO_ENABLED=0 GOOS=linux GOARCH=$TARGETARCH go build -o /out/burger .

FROM scratch
COPY --from=build /out/burger /burger
```

`$BUILDPLATFORM` is the builder's own platform, so the Go stage always runs natively. `$TARGETARCH` is the platform being built, and Go's compiler cross-compiles to it without help. The final stage is `scratch`, an empty image with nothing to execute, so the foreign platform only ever gets files copied into it. Go makes this unusually easy. A C program would need a cross toolchain per target, and Rust a linker and a target standard library for each.

We measured it with the node's own Buildah invocation (vfs storage, both platforms) in a 4-vCPU Ubuntu 24.04 VM on an Apple M2 Max: 27 to 35 s from cold, almost all of it pulling the 72 MB Go image, then 17 s once that's cached. The same build for arm64 alone took 32 s cold and 8 s warm. Once the base image is there, the second platform costs about ten seconds, which didn't seem worth a `platform` override in a demo. The base image is pinned by digest and comes from the ECR mirror of Docker Hub's official image, for the same reason podinfo's Redis does: no anonymous pull limits.

Measuring turned up a problem. Buildah keeps a two-platform build as a manifest list, and the runner exported it with `buildah push`, which picks the builder's own platform out of the list. So Pickle received a single-architecture image under a spec that asked for two. On a quickstart that's harmless, since every node shares the host's architecture. On a mixed cluster, nodes of the other architecture would pull an image they can't run.

### Every platform, all the way to the node

The export was the easy part: `buildah manifest push --all` writes the index and every platform's image into the OCI layout. What Pickle does with that layout needed more thought.

A registry stores an index like any other manifest, but the index only names its platform manifests by digest. For a node to fetch the arm64 image, that manifest has to exist in the repository on its own, pullable as `burger@sha256:…`. So the upload now runs in three steps: every blob, then each platform manifest `PUT` under its own digest, then the index `PUT` under the tag. Pickle's manifest validation already refused an index whose platform manifests weren't there, so the order isn't a choice.

Then the runner checks what it exported against what the spec asked for. A two-platform build whose layout holds one image now fails with the platforms it's missing, rather than quietly storing half of what it promised. That check would have caught the original bug on the first run.

`relish build` was still describing the old world, though. Before submitting a job it printed the `buildah bud` line the node runs and then a `push:` line, `buildah push … docker://localhost:5050/burger:v1`, that no node had run since the runner switched to exporting a layout and uploading it itself, because `buildah push` has no way to present the service token Pickle wants for writes. The field behind it, `BuildahJob::push_cmd`, existed only for that `println!`, along with the `--tls-verify` flag we so carefully made honest a few sections back. So both went. The printing moved into a small `build_plan_lines` function that returns the lines instead of writing them, which gives the test something to look at: `build_plan_shows_the_destination_and_build_but_no_push`. A command's output is part of its interface, and a line that describes something the system doesn't do is a bug, even when every test is green.

The first end-to-end run on a laptop cluster found one more wrinkle, and it wasn't ours. The burger's Go stage runs `FROM --platform=$BUILDPLATFORM`, so on an Apple silicon laptop it's an arm64 image with the variant `v8`. Buildah 1.33, the version Ubuntu 24.04 ships, copies that variant onto every platform it builds, amd64 included, and the index ends up saying `linux/amd64/v8`. There is no such thing. Our own nodes ignore variants when they pull, but `relish images` printed the nonsense, and a Docker or containerd client on an amd64 machine would find no manifest to match. So before reading the layout, the runner drops any variant an entry's architecture doesn't have (`amd64` has `v1` to `v4`, 32-bit `arm` has `v5` to `v8`, `arm64` has `v8` and `v9`) and writes the index back under its new digest. It leaves the platform manifests alone. Their digests are what the index names and what the runner signs, and a Docker client picks a platform from the index, not from the image config inside it.

The pull side had a matching hole. Pickle's catalogue records an index with its own blob as the "config" and its platform manifests as the "layers". That's the right shape for garbage collection and replication, which only care about which blobs an entry pins. It's the wrong shape to unpack. A node pulling a multi-arch image by tag would have untarred JSON manifests as filesystem layers, and this was true of multi-arch images pushed with `docker push` too. Now `ClusterSource` checks `manifest.is_index()`, fetches the index, picks the `linux/<arch>` entry for the node it runs on, and fetches that image instead.

How do you prove a node of the *other* architecture gets its own image when every machine you own is Apple silicon? Lima on an M-series Mac runs arm64 guests only, so the laptop cluster could show the arm64 half and nothing else. The portable suite pulls a synthetic two-platform image as `amd64` and as `aarch64`, and refuses it for `riscv64`, but those images hold text, not programs. The real check lives in CI, because GitHub's Linux runners are x86_64. `a_two_platform_build_runs_the_nodes_own_platform_under_runc`, in the privileged Linux job, builds with a Dockerfile that is only `FROM scratch`, `ARG TARGETARCH` and `COPY $TARGETARCH/ /`. The host's directory holds a static busybox and a file naming its platform; the other directory holds only its name. Buildah builds both platforms without an emulator, because nothing runs during the build. The test checks that the index lists `linux/amd64` and `linux/arm64`, points a `RuncGrill` at an `ImageStore` whose cluster source shares the registry's blobs and catalogue (the way Bun wires them), runs `mixed:v1`, and execs `/busybox cat /platform` in it. If the node picked the wrong entry, there'd be no busybox to run. On the runner the answer must be `amd64`; on an arm64 host the same test expects `arm64`. With the laptop tour, where arm64 nodes pulled and ran the burger, each half of a mixed cluster has run for real, though not yet both in one cluster.

Signing needed a decision. A deploy verifies the manifest its tag names and pins the app to that digest, so that a tag moved between verification and pull changes nothing. For a multi-arch image, the tag names the index. The index's bytes list each platform manifest by digest, and every blob Pickle stores is checked against its digest, so a valid signature over the index covers whichever platform a node ends up pulling. We sign each platform manifest as well. It costs one Raft entry per platform, and it means an app pinned to one platform's digest verifies too.

The listing needed one more fix. A multi-arch push leaves three catalogue entries: the index under its tag, and two platform manifests whose "tags" are their own digests, because that's how a push by digest is recorded. `relish images` showed all three as separate images, and nothing in the catalogue said which platform each was for: that lives in the index blob, and the node answering a listing may not hold it. So the registry now records each index entry's platform in the catalogue as it accepts the index, in a new `platform: Option<String>` on `LayerDescriptor`. The listing folds platform manifests into their index's row and prints the platforms instead.

```rust
#[serde(default, skip_serializing_if = "Option::is_none")]
pub platform: Option<String>,
```

`skip_serializing_if` names a function serde calls before writing the field; when it returns `true` the field is left out, so a plain image's layers don't all carry `"platform": null`. `default` is its partner on the way back in: a missing field becomes `None` instead of an error. An index entry can lack a platform legitimately, because OCI makes it optional, and the listing then says `unknown`.

The table itself had fixed column widths, 30 characters for REPOSITORY. That was fine for `burger` and hopeless for `cache/public.ecr.aws/docker/library/redis`, which spilled over and shoved the rest of its row out of line. In 0.1.3 the table builds every row as a `[String; 5]` first, takes each column's widest cell, and only then formats. Rust's `format!` takes a width from a variable with `name$`, so `{r:<repository$}` means "left-align `r` in `repository` characters", the same job C's `%-*s` does with an extra argument.

Should the field bump the compatibility generations? Our first answer was no. The change looked additive: those two attributes let a new node read an old catalogue, and an old node would ignore the new field, since `#[serde(deny_unknown_fields)]` sits only on the registry request envelopes and serde doesn't apply it to the structs inside them. We had a test that parsed new output with copies of the old structs to prove it. Then we asked what that argument costs. It holds only while every path is self-describing JSON, and it has to be re-checked, path by path, every time someone adds a field. Before 1.0 the rule is simpler: any change to what goes on the wire or into durable state bumps the generation, and an upgrade across it means a fresh cluster. So `compatibility::CURRENT` moved to protocol 28, state 47, and the old-structs test went, because there are no older nodes left to talk to.

That left images we don't build. The pull-through cache asked upstream for the node's own platform and stored that one image under the tag, so on a mixed cluster the first puller decided what everyone else ran. An arm64 node asking for `redis:7` after an amd64 node got amd64. Now the cache asks upstream for what the tag names as it stands (`UpstreamRegistry::fetch_root`) and keeps an index as an index: the index blob and its `linux/amd64` and `linux/arm64` manifests, committed under the tag in the same shape a pushed index has. Configs and layers stay upstream. The pull then goes down the same path as a pushed image, `materialise_for_architecture`, which picks the node's platform from the index. The one difference is an extra argument, `fill: Option<(&dyn UpstreamRegistry, &ImageReference)>`: when the catalogue doesn't hold the chosen platform yet, the cache fetches it from upstream by digest and commits it, tagged by that digest the way a push records it. `if let Some((upstream, image)) = fill && catalog…is_none()` is a let chain, new in the 2024 edition: the pattern has to match *and* the condition has to hold, without nesting a second `if`. The test pulls a two-platform upstream image as amd64 on one node, as arm64 on a second, and then both from a third, which mustn't send upstream a single request. It also fixed something nobody had noticed. A stale cache entry is checked with a `HEAD` of the tag, and upstream answers that with the index digest, which never matched the platform digest we'd stored, so every recheck refetched the image. The catalogue's shape didn't change, only what goes into it, so the compatibility generations stayed where they were.

### Building for the nodes you have

Ten seconds didn't seem worth an override. But who pays them? Everyone whose cluster has one architecture, on every build, for an image no node will ever pull. And the burger is the good case, because it cross-compiles. A Dockerfile with a plain `RUN` needs an emulator for the foreign half, and on a node without one the build fails for the sake of a machine that doesn't exist.

The cluster knows what its nodes are, so it can choose. The first question was how to tell "you didn't say" from "you said both". `BuildSpec` filled in the default as it parsed, so by the time anything looked, the two were the same. Now an absent `platform` stays an empty list, and only the node that takes the build fills it in. We put the choice there rather than in `relish` so that a script calling `POST /v1/build` gets the same answer as you do.

The next question was whom to ask. We expected to find each node's architecture in the reports the leader collects. It isn't there. Every node does say what it is at `/v1/capabilities`, though, and one node already knew how to collect that from all the others within five seconds, for `GET /v1/capabilities/cluster`. So `build_platforms.rs` reuses that collection. It needs no leader, and nothing new goes on the wire between nodes.

The answers come back as an enum, because "no answer" has more than one meaning:

```rust
enum NodeArchitecture {
    Reported(String),
    Silent,
    Down,
}
```

A Rust enum variant can carry data, so only a node that `Reported` has a string to read. In C you'd write a tag and a union and hope that everyone checks the tag. Here the `match` is the only way to get at the string.

Then we count, and the decision is one more `match`:

```rust
match (amd64, arm64) {
    (1.., 1..) => /* both, because both are here */,
    (1.., 0) if all_known => /* amd64 alone */,
    (0, 1..) if all_known => /* arm64 alone */,
    _ => /* both, to be safe */,
}
```

`1..` is a range pattern: one or more. `if all_known` is a guard, and the arm matches only when it's true too. When it isn't, the match falls through to the last line, and that line is the one we argued about.

What should a build do when `node-3` is down? We could leave it out. The build would be quick, and right for every node that's up. Then `node-3` comes back, it's the one Arm machine in the rack, and the next deploy that lands there fails with an image built an hour ago. We could refuse to build, but then one dead node stops you shipping, possibly the fix for whatever killed it. Building both costs time and nothing else. So any doubt means both, and the output names the node to blame:

```
  building linux/amd64, linux/arm64 (both, to be safe: node-3 is down, and could be either architecture)
```

That needs a list of nodes that includes the dead ones. The live members don't have them, so we also read gossip's roster, which remembers a node for a day after it dies, and the council's seats, which it holds until it's retired. If both architectures are already present, doubt changes nothing and we don't mention it.

The reason travels with the platforms, in the same struct, to the API's answer and to `relish build -o json`:

```rust
pub struct BuildAccepted {
    pub build_id: u64,
    #[serde(flatten)]
    pub platforms: PlatformChoice,
}
```

`#[serde(flatten)]` writes the inner struct's fields next to `build_id` instead of nesting them under `platforms`. It's what embedding a struct does to Go's JSON.

Now there's a new way to be wrong. Build on an arm64 cluster, add an x86 node, and the image has nothing for it. An index was already matched against the node's architecture. A single image wasn't matched against anything: the node unpacked it, runc started it, the kernel said `exec format error`, and the app restarted until its budget ran out. So `check_architecture` reads the `architecture` in the image's config before unpacking a byte, and both cases end in the same refusal, `NoBuildForNode`, which says what the node runs, what the image has, and how to fix it. It's a `LaunchProblem` ([Chapter 8](08-breaking-things-on-purpose.md)), the kind of failure the agent doesn't restart, because the same image won't run any better the third time.

Except when it might. A batch task retried by the scheduler can land on another node, and that node may have the right architecture. `refuses_spec` answers "is this spec hopeless everywhere?", and for this problem it says no, so a task keeps its `max_attempts`.

The config is the image's own word for what it is, and some images lie. Cross-compile an amd64 binary on an Apple silicon Mac, pack it `FROM scratch` with a plain `docker build`, and the image says `arm64`. It used to run fine on amd64 and is now refused, and so is one that only worked because the host had QEMU's binfmt handlers installed. We took that trade. A clear refusal you can fix with one flag beats a crash loop you have to diagnose.

A build is held to the same rule. `check_exported_platforms` used to skip a build for one platform, since there was no index to look in, and that was harmless while two was the default. Now one is the usual case, so it reads the config of what Buildah exported and asks `architecture_runs_on`, the function the nodes ask. A build that fails it is never pushed. But it only knows what Buildah wrote, and [Buildah writes down the platform it was asked for](https://github.com/containers/buildah/blob/v1.33.7/imagebuildah/stage_executor.go#L2082-L2084), even when the last stage says `FROM --platform=linux/amd64` and everything in the image is amd64. That one still gets through to `exec format error`, and the manual says not to write it.

`a_buildah_build_for_one_architecture_lands_as_one_signed_image` does the whole thing with a real Buildah, on Linux. It builds one tag for both platforms, then again without naming any, and checks that the second is a plain image with a signature that verifies, that nothing of the first is left in Buildah's storage, and it prints how long each took. The decisions themselves need no Buildah. `tests/build.rs` runs mock nodes of each architecture, one that won't say and one that's down, and reads what the builder was asked for.

### Whose path is it?

A build's `context` is a path, and for a long time two machines read it. `relish` packed the directory and uploaded it. Then the node checked the request with `validate_build`, and for an absolute path that check asked whether the directory existed. On whose disk? The node's. Send the same build to a cluster on another machine and it was refused, with "build context does not exist", after the context had already arrived ([#3439](https://github.com/reliaburger/reliaburger/issues/3439)).

We never noticed, because a relative path skipped the check and our laptop examples all use one. The bug had a second edge, too. Anyone allowed to build could send a path and learn from the answer whether the node had it.

The type didn't help. `PathBuf` says "this is a path" and nothing about which machine it belongs to, so `spec.context.exists()` compiles happily in either program. So we split the function by who can answer the question. `validate_build` looks only at what a node uses: the destination and the Dockerfile's path inside the context. `check_context` touches the disk, and only `relish` calls it, for every section before it uploads the first:

```rust
pub fn check_context(context_dir: &Path, dockerfile: &str) -> Result<(), BuildError> {
    if !context_dir.is_dir() {
        return Err(BuildError::ContextNotFound { path: context_dir.to_path_buf() });
    }
    if !context_dir.join(dockerfile).is_file() {
        return Err(BuildError::DockerfileNotFound { path: dockerfile.to_string() });
    }
    Ok(())
}
```

Then the second test failed, in words we hadn't written: `context path ... does not exist`. The config parser's validation had a copy of the same check. That one is worse than it looks, because when a file has jobs as well, every council member validates it for itself, and they all have to reach the same answer. A check that reads the local disk can say yes on one machine and no on the next. A replicated decision may depend on the request and on the replicated state, and on nothing else. We know this one from reading the code: we never made two members disagree. So that copy is gone, and a plain `relish apply` no longer cares whether the context is there.

`a_node_accepts_a_context_that_only_the_client_has` gives the node's check a path that isn't there. `a_missing_context_or_dockerfile_is_refused_before_anything_uploads` gives `relish` a good section followed by a bad one, and checks that the stub registry never heard from it.

### Who can build?

Three nodes, Buildah on one. You send a build to a node that hasn't got it, and it should pass the work on. Chapter 12 does that: each node says in its state reports whether it has Buildah, and the node you asked picks one that does.

Can you see the problem? State reports go to the leader. Ask the leader and the build runs. Ask the third node, and it looks through the reports it has received, which is none, and tells you that no node in this cluster has Buildah. One cluster, one question, two answers ([#3442](https://github.com/reliaburger/reliaburger/issues/3442)).

We found it by reading, so the first job was to see it happen. `a_follower_without_buildah_hands_the_build_to_a_peer_that_has_it` starts a node with two peers, one of which can build. Given the leader's reports it passed. Given a follower's it got the 503.

The cure was already in the building. To pick the platforms, the node asks every other node for its capabilities. So each node now answers one more question there, and `ask_nodes` reads both answers from one collection:

```rust
#[serde(default)]
pub buildah: Option<bool>,
```

Why not a plain `bool`? Because there are three answers. `Some(true)` and `Some(false)` come from a Buildah that replied or wasn't there. `None` means `buildah --version` was still running when the node stopped waiting: three seconds for a capability report, which has to fit inside a five-second collection. In Go you'd reach for a `*bool` and hope nobody forgets the nil check. With an `Option` the compiler doesn't let you forget. The probe is two lines:

```rust
let answer = tokio::time::timeout(deadline, output).await.ok()?;
Some(answer.is_ok_and(|out| out.status.success()))
```

`timeout` returns a `Result`, and `.ok()` turns it into an `Option`, with an expired timer as `None`. We've used `?` to hand an error back to the caller. It works on an `Option` too: on `None`, the function returns `None` there and then. `a_hanging_buildah_is_given_up_on` runs it on a script that sleeps for 30 seconds.

Anyone with a token can ask for a node's capabilities, and each request now started a process. So the node keeps its last answer for 15 seconds, which is how long a capability report is valid anyway. The answer sits behind a `tokio::sync::Mutex`, and a request holds the lock while it probes. Ten requests at once therefore start one `buildah`, and nine of them wait for its answer.

Then the merge queue taught us that we'd thrown the third answer away ourselves. Two tests that build with a real Buildah failed in the same run, both with a 503: `no node in this cluster has Buildah on its PATH`. Buildah was installed, and a third Buildah test passed minutes later. The two that failed were the first to start Buildah, side by side, on a busy machine with a cold disk. The node that took each build gave its own Buildah the report's three seconds, and ended the wait with `.unwrap_or(false)`. That one call turned "hasn't answered yet" into "isn't there", and the error told the reader to go and install a program they already had. An operator with a slow node would have been told the same.

There were two mistakes, and each has its own fix. The first is the deadline. Three seconds is right for a report, which anyone may ask for and which mustn't hold up a collection. Somebody who asked for a build would sooner wait than be refused, so a build request gives Buildah 20 seconds (`BUILD_REQUEST_PROBE_TIMEOUT`). The second is the `unwrap_or`. The handler now keeps the `Option` and matches on it at the end:

```rust
let error = match local {
    None => silent_builder_error(probe.deadline),
    Some(_) => no_builder_error(&answers.unheard()),
};
```

A `match` on an `Option` must handle both `Some` and `None`, or it doesn't compile. `Some(_)` takes either `bool`; the underscore is a pattern that matches anything and binds no name. A node whose Buildah stayed silent still asks its peers, and hands over the build if one of them can take it. Only if none can does it answer: `Buildah on this node didn't answer within 20 s, and no other node that answered has it. Try again`. It doesn't mention installing anything.

To test this we needed a Buildah that's slow on demand, so `BuildSettings` carries a `BuildahProbe`: the program to run and how long to wait. In production that's `buildah` and 20 seconds. `a_builder_that_answers_after_four_seconds_still_gets_the_build` names a shell script that sleeps for four seconds and expects a 202. `a_builder_that_never_answers_is_not_called_missing` names one that sleeps for 30, waits one second, and expects the new message word for word. Both failed first, with the very message the merge queue got. Real Buildah isn't on the laptops we develop on, so only CI's privileged Linux job runs the two tests that started this.

The same distinction decides what the error may claim about other nodes. "No node in this cluster has Buildah" is only true if every node said so. When `node-3` is down or silent, it may be the builder, so the error says that no node *that answered* has Buildah, and names `node-3`.

`find_peer_builders` used to take the whole table of reports to look up one flag. Now it takes the question: `can_build: impl Fn(&str) -> bool`, any function from a node's name to yes or no. The handler passes a closure over the answers, and the unit test passes `|node| node == "builder"`.

### One command from an edit to a verdict

Change a line of Go, and finding out whether it worked took two commands: `relish build app.toml`, then `relish apply --wait app.toml`. Forget the first and you wait patiently for the old code. An agent does worse. It has to remember the order, parse two answers and decide whose failure it's looking at. `relish apply --build --wait` is both commands in one, with one answer ([#3377](https://github.com/reliaburger/reliaburger/issues/3377)).

It's a flag and not a `relish dev` or a `relish try`. The verb is still "apply this file", and a new command is one more thing to know.

The code for both halves existed, but it was tangled up with printing. So `commands::build` became a `BuildRun`, and each line for people goes out through a parameter:

```rust
pub async fn build_all(
    &self,
    report: &mut BuildReport,
    mut narrate: impl FnMut(&str),
) -> Result<(), RelishError>
```

`impl FnMut(&str)` accepts any closure that takes a string and may change what it captured, much like passing a `func(string)` in Go, except that the compiler generates a copy of `build_all` for each closure and calls it directly. `&mut BuildReport` is there for the failure case. A `Result` is either a value or an error, never both, and when the third image fails we still want to say the first two were pushed. Writing them into the caller's report as we go keeps them.

The order matters more than the code. What if the token's role can't apply? An agent's token can't: it proposes changes, and a person approves them. Without a check, the command would upload the context and fail at the registry, in the registry's words, which say nothing about `relish agent propose`. So before building, `relish` asks. There's no "may I?" route, and we didn't want to grow the API for one flag, so it sends the apply route a manifest that can't be valid. The route checks who you are before it reads what you sent. A 403 is therefore exactly the refusal the real apply would give, and a 400 means you'd have got through. Nothing is stored and nothing is audited. It's a slightly cheeky use of an error, so `an_agent_token_gets_applys_refusal_before_anything_is_built` runs it against the real router: if someone ever swaps those two checks, the test fails.

A build that fails ends the command, and the cluster's desired state is untouched because the apply was never sent. The answer has a `stages` object: the stage reached, how long each took, and what went wrong first. The text a failed build prints comes from a Dockerfile, which can print anything, so it goes in an `untrusted` wrapper ([Chapter 19](19-built-for-agents.md)), cut to its last lines, and never into the error's message.

Showing the end of a build's output turned out to need more than a wrapper. The node kept the last ten lines of stderr and, since 0.1.0, handed them over newest first. Worse, a compiler prints its errors on stdout as often as not, and those were thrown away: all you saw was Buildah saying that step 4 had failed. Now both streams go into one pipe (`std::io::pipe` gives its two ends, and `try_clone` duplicates the writing one), so their lines stay in the order Buildah wrote them. (Inside one `RUN` step Buildah relays the two streams separately, so neighbouring lines can still swap.) The reader keeps only the last 4 KiB. One detail is easy to miss: a pipe ends when its last writer closes, and the `Command` we spawned from still owns two. Without `drop(command)` the read never finishes.

The output is stored with the build, where the status route checks the caller's namespace before it answers. It doesn't go into the node's own log. Nobody can delete a line from there, every namespace shares it, and people paste it into bug reports. The log gets the reason's first line, which names the build, the failed stage and the exit status, and `a_failed_build_leaves_its_output_out_of_the_nodes_log` keeps it that way.

Do you need a new tag for every try? No. An apply binds the tag to the digest the registry holds for it right now, so `api:dev` with new content is a new spec, and a new spec rolls out. `a_rebuilt_tag_changes_the_desired_spec_only_when_its_digest_changed` pins that down without Buildah, and `apply_build_rolls_a_changed_image_out_under_the_same_tag` in `tests/build.rs` does it with a real one.

We also expected the opposite to hold: build the same content again and nothing happens. It doesn't. We built one context twice with Buildah, and got the same layer and two different manifests, because the image's config records when it was created. A new digest is a new spec, so the app rolls out again. Buildah's [`--timestamp`](https://github.com/containers/buildah/blob/v1.33.7/docs/buildah-build.1.md) can pin that time, but it pins every file's modification time too, and a web server that derives `Last-Modified` from it would tell browsers that nothing ever changes. So every `--build` that succeeds is a rollout.

Surprising is fine as long as it isn't silent. `relish` reads each app's digest before and after the apply, and when one moved it says so: `web: web:dev has a new digest, so the app rolls out`. It claims nothing for an app that's new, or whose digest stayed. `an_unchanged_page_built_again_still_ends_ready` runs the whole thing under runc: build, apply, wait, then again with nothing changed, and the app is ready both times.

Which digest, though? We first asked the node for what it runs, and every test passed. Then we ran the real `relish` against three nodes, and it rolled out a new page without a word. A node finds its new placement at its next poll, a second or two after the apply, so right after it the node still ran the old image, and both looks gave the same digest. Our runc test never saw it, because there the node and the council are one process. `relish` now asks for the app's spec, which any node reads from the leader, and the test's stub node is as slow as a real one.

### Cleaning up after Buildah

A cold build of the burger left about 900 MB in `/var/lib/containers`, on a quickstart disk of 10 GiB. Buildah keeps everything it touched: the Go base image, a working container per stage, an image per platform, the manifest list. Nothing removed any of it.

The obvious fix, `buildah rmi --all` after each build, is also the dangerous one. `/var/lib/containers/storage` is Buildah's default, shared with podman and anything else on the host that uses the same libraries. An operator's own images live there. So the runner now gives Buildah storage of its own, `--root <storage.data>/buildah/root`, and prunes only that.

After every build, whether it worked or not, the runner removes its working containers, the build's manifest list or image, and every image that has no name (the per-platform images and multi-stage intermediates). Base images have names (`golang:1.27.1-alpine`), so they survive, and the next build of the same app starts warm. If what's left is still over `[images] build_cache_max_bytes`, the whole cache goes. The default is 100 GiB, sized for a build server's disk. A quickstart node's 10 GiB disk can't spare that, so `relish setup --quickstart` writes 2 GiB into its `node.toml`. The Go base image takes about 880 MiB on disk in vfs. We started with a 1 GiB cap, and the end-to-end run showed why that was too tight: one networked `RUN` step pulled busybox, the storage crossed the cap, and the next burger build started cold. At 2 GiB a second base image fits beside the Go one, and the demo stays warm.

Pruning `--all` containers is only safe if no other build is using the storage, so builds on one node now take turns:

```rust
let exported = {
    let _build_lock = state.build_lock.lock().await;
    let exported = run_buildah_stages(&job, &ctx_dir, &oci_dir, &state.build).await;
    prune_build_storage(&job, &ctx_dir, &state.build).await;
    exported
};
exported?;
```

A block in braces is an expression in Rust: its value is its last line, here the result of the build. `state.build_lock` is a `tokio::sync::Mutex<()>`, a mutex that guards no data, only a stretch of code. Locking it returns a guard, and the lock is released when the guard is dropped, which happens at the closing brace. Go would write `mu.Lock(); defer mu.Unlock()`, but `defer` waits for the whole function to return, and we want the upload after the block to run without the lock. The name matters: `_build_lock` is a variable that lives to the end of the block, while `let _ = …lock().await` would drop the guard on the spot and lock nothing at all. The `?` comes after the block, so a failed build still gets pruned before its error goes up.

Queuing costs little. Builds are rare, each stage still has its timeout, and the alternative was working out which of Buildah's unnamed images belong to which concurrent build.

### Builds that use the network

A `RUN` step that fetches packages makes Buildah (netavark, on Ubuntu 24.04) create a `podman0` bridge on `10.88.0.0/16` with firewall rules of its own. We read our nftables code to see whether the two collide. They don't, in the ways that matter. The perimeter firewall lives in its own tables, filters only the `input` hook with an `accept` policy, and deletes only its own tables when it reloads. Container networking masquerades `10.0.0.0/8`, which covers Buildah's range too, and a second masquerade is harmless. A build step that tries to reach the node's API or registry comes from `10.88.x.x`, which the perimeter treats as a stranger. One node in 256 draws a container subnet inside `10.88.0.0/16`, but every Reliaburger container has its own `/32` route, so traffic still finds it. So we left Buildah's network alone, and the manual suggests `RUN --network=none` for steps that don't need it, as the burger's Dockerfile does.

### A burger you can watch

The burger did its job: it proved you could build your own image on the cluster. As a demo, though, it was dull. `curl` returned a line of JSON naming the podinfo replica that "cooked" the order, and the rest of the tour went on with podinfo, somebody else's app from somebody else's registry. Watch a rolling deploy of podinfo and you see a hostname change in a JSON field. Kill a frontend and you see... nothing, unless you know which field to read. A friend of the project pointed at [podtato-head](https://github.com/podtato-head/podtato-head), the CNCF App Delivery group's demo, where a character is assembled from parts that are each their own service, so a broken deploy is a wrong arm you can see. In 0.2.3 ([#1343](https://github.com/reliaburger/reliaburger/issues/1343)) the burger became that, with our own artwork and code: a burger you can watch.

It's still one Go program and one image. Each layer of the burger (top bun, lettuce, tomato, cheese, patty, bottom bun) is its own app in `burger.toml`, the same image with `LAYER` and `VERSION` set, and answers `GET /layer` with its version, the node and instance that served it, and its own drawing. The counter, behind the ingress, asks every layer for its slice and stacks whatever answers:

```text
  ▟  '  .  '  .  '  .  '  .▙   top bun     v1  sesame         rb-bab43735aab6-1 #f56d    3.0 ms
   · · · · · · · · · · · ·     lettuce     missing: blocked by the cluster
  ▐  o    o    o    o    o ▌   tomato      v1  beef tomato    rb-bab43735aab6-1 #721d    3.8 ms
```

In a terminal each line is in colour, which is what the tour's recording shows; a browser gets the same burger as flat SVG, redrawn every second, and a script gets JSON. Now the tour's features read at a glance. A lettuce partitioned off from the counters is a gap until the fault lifts. A rolling deploy turns the cheddar into blue cheese a slice at a time. Patty `v3` fails its health check on purpose, so the rollback is a burger that stays beef. Three patty replicas are a triple patty, and killing one makes it a double until the node agent restarts it under a new instance number. The layer draws itself, so a new version changes the burger without the counter knowing anything about cheese.

The counter finds the layers the way any client in the cluster does: by service name. `http://cheese:8080/layer` resolves to cheese's virtual IP, and the eBPF connect hook from chapter 3 turns the connection into one to a healthy instance. That hook picks backends round-robin, per connection, and refuses the connection (`EPERM`) when an app has no healthy instance at all. Both shape the counter. To find every patty it asks each layer several times, concurrently, over fresh connections:

```go
client: &http.Client{Transport: &http.Transport{DisableKeepAlives: true}},
```

Go's HTTP client normally keeps connections alive and reuses them, which would send every ask to the same patty. With keep-alive off, every ask is a new `connect()`, and the hook hands each one the next instance. Each instance names itself with a random id it picks at start, so three distinct answers are three patties. A refused connection is a missing layer, and the counter says why in a few words: "blocked by the cluster" for `EPERM` (no healthy instance, or a partition fault), "not answering" for a refused connection, "timed out", or the status code a layer answered with.

Round-robin is shared by every caller on a node, though. When the diner's order and a browser's refresh land at once, two of one counter's asks can hit the same patty, and a triple patty would flicker to a double. So the counter asks six times rather than three, and remembers each instance it saw for five seconds, drawing the union of what answered now and what answered recently. A layer that nothing answers for right now is a gap at once, whatever it remembers: the whole point is that a fault shows. The first run on a laptop cluster turned up one more flicker. Three counters each have their own memory, and the ingress takes turns between them, so stacking instances in the order each counter first saw them made the patties swap places from one refresh to the next. They're stacked by node and instance now, which every counter agrees on.

The batch step needed the same trick in reverse. Each task cooks a patty (it hashes a block of memory, as before) and then tells the counter, by its service name, with a `POST /cooked`. The service spreads those reports over three counters, so each knows only its share. Rather than give the counters shared state, each one asks the counter service for every counter's tally, the same six asks, and adds them up. It's a demo, so a counter that dies takes its share of the tally with it. We were happy with that.

The Go code leans on the standard library alone, as before, so the Buildah step still downloads nothing but the Go toolchain. The Prometheus metrics the tour's `relish metrics counter` reads are about a hundred lines of Go instead of the client library. Writing goroutines for the concurrent asks is close to what we'd write with `tokio::spawn` in Rust, with one difference worth noticing. Each goroutine writes its answer into its own slot of a slice and a `sync.WaitGroup` waits for them all; Go lets every goroutine capture the slice, and the race detector, not the compiler, is what would catch two of them writing the same slot. Rust would make us prove at compile time that the slots don't overlap, with `split_at_mut` or by collecting the results from the `JoinHandle`s.

That first run taught us three more things that no unit test could have. `relish fault kill lettuce` was refused: the chaos tooling's replica-minimum rail won't kill an app's last replica, and that rail isn't overridable. So the tour cuts the lettuce off with `relish fault partition lettuce --from counter` instead, which is a gap without a casualty, and kills one of three patties. `relish path counter --to patty` came back UNKNOWN, because its TCP probe runs `sh`, `nc` and `date` inside the source container and the burger's final stage was `scratch`, an image with nothing in it but our binary. It's Alpine now, pinned by digest like the Go image. And the rolling deploy of a cheese with one replica left the burger without cheese for three to six seconds, even with `max_unavailable = 0`: the old instance left the nodes' service maps before the new one arrived in them. Cheese now runs two replicas, so the other slice serves while one is replaced. The window itself was a question for the deploy and service-map code, not for a demo. A published replacement kept reporting `Starting` until its rollout finished, and the leader's catalogue counts only `Running` backends, so for a few seconds every other node saw no healthy cheese at all. Chapter 7 tells how that was found and fixed ([#1353](https://github.com/reliaburger/reliaburger/issues/1353)). A shorter window, where a retiring instance could stop before every node had stopped routing to it, closed later: the old slice now keeps serving until the leader confirms that every node has dropped it ([#1355](https://github.com/reliaburger/reliaburger/issues/1355)).

What we didn't do: one image per layer (six images to build, sign and host for a demo, when an environment variable does the job), podtato-head's artwork (it isn't ours), and replacing the quickstart's `hello` app, which stays the minimal smoke test that setup runs. The tour no longer applies a Kubernetes manifest, either. podinfo's YAML is still published, and the Kubernetes chapter of the manual still applies it, but the five minutes now go to things you can see.

## Copies that can still answer

The 0.2.0 audit asked a simple question: push an image, let heal copy it to a second node, then lose that node for good. What happens?

Nothing happened, and that was the problem. Heal counted the holders Raft had recorded, {A, B}, which met `redundancy = 2`, so it did nothing. `relish wtf` counted the same sets and reported zero under-replicated layers. A dead node left a holder set only through a GC approval or a repository retirement, and a dead node proposes neither. Lose A as well, and the image was gone without a single warning on the way.

The fix is a definition. An image's **effective holders** are the recorded holders that are live right now: Alive or Suspect in gossip. Suspect still counts, because a node that missed a few probes is usually back a moment later, and copying everything it holds every time it hiccups would be a storm of its own. Dead and Left don't count.

```rust
pub fn effective_holders(&self, digest: &str, live: &BTreeSet<u64>) -> BTreeSet<u64> {
    self.holders(digest)
        .map(|holders| holders.intersection(live).copied().collect())
        .unwrap_or_default()
}
```

`intersection` doesn't build a set. It returns an iterator that walks both sorted sets together and yields *references* to the shared elements, `&u64`. `.copied()` turns each `&u64` into a `u64` (fine for any `Copy` type), and `collect` builds the new `BTreeSet` because that's the return type. In Go you'd write the loop by hand; in Python, `a & b`. Rust gives you the lazy version and lets the type decide what to build.

Notice what the function *doesn't* do: read membership. The live set comes in as an argument. `plan_heal`, the capability count and `lost_images` all take it the same way, so they stay pure functions of the catalogue and a set of numbers, and the tests that prove them need no gossip at all. `plan_heal_ignores_holders_that_are_not_live` builds a catalogue where node 2 holds a copy, leaves node 2 out of the live set, and checks that heal now wants another copy. The caller, `live_registry_nodes`, owns the one decision about which gossip states count. Decommissioning a node goes further and removes it from every holder set in the same Raft entry that retires it.

Once you count live copies, *Lost* falls out almost for free. The design doc always promised it and nothing implemented it: an image is lost when some blob it needs has no effective holder. The capability evidence lists lost images by `repository:tag`, `relish wtf` turns them into a critical finding, `relish status` prints a line, and a pull fails with `image … is lost: no live node holds 1 of its blobs; re-push it` instead of a generic transfer error. Nothing can repair a lost image, so the useful thing is to say so plainly and say what to do.

### The leader plans, the nodes copy

Heal had a second habit the audit didn't like: it pulled every missing layer onto the *leader* and pushed onwards from there. With `redundancy = 2` that made the leader a holder of every image in the cluster. It filled its `max_storage` first, and from then on every heal failed at the pull step while the followers had room to spare.

Now the leader only plans. It picks targets among live nodes without a full copy, putting itself last, and sends each one `POST /v2/<name>/replicas/<digest>` with the holders it may copy from. The target pulls each blob straight from a holder, checks every digest, and confirms its own copy through Raft, the same `ConfirmImageCopy` a deploy's pull uses. The leader copies only when it's the chosen target. The route answers only the cluster's service principal, so nobody outside the cluster can point a node at an arbitrary URL. `heal_copies_from_holder_to_target_without_the_leader` runs three registries and counts the requests the leader's registry receives: zero.

### A big layer on a slow peer

How long should a peer get to hand over one blob? For a long time the answer was 30 seconds, for the whole blob. `pull_layers_parallel` and `copy_image_from` both passed `Duration::from_secs(30)`, and the pull wrapped the request and every chunk read in one `timeout_at` that deadline set. On a LAN with SSDs that's plenty. A Wyse node's eMMC sustains about 10 MB/s, though, so any layer over about 300 MB could never finish, and a failed pull starts again from byte 0. Heal tried, failed, tried again next tick, and failed the same way. The image stayed on one node, and when that node died the image was lost ([#2773](https://github.com/reliaburger/reliaburger/issues/2773)).

The upstream path had already met this problem (*A layer is a stream, not a buffer*, above): a layer attempt there fails after 60 seconds of silence, not after a fixed time. Peer pulls now work the same way. Their patience is a small `Copy` struct, so it travels by value into every spawned fetch task with no cloning:

```rust
#[derive(Debug, Clone, Copy)]
pub struct PeerTransferLimits {
    pub idle: Duration,
    pub min_bytes_per_second: u64,
    pub floor_grace: Duration,
}
```

`idle` (30 seconds) bounds each wait: for the response headers, then for every chunk. A peer that keeps sending can take as long as it needs. A peer that stops is dropped 30 seconds after its last byte, and the next holder gets a turn.

An idle timeout alone has a hole, though. A peer (broken, or hostile) that sends one byte every 29 seconds never trips it, and at that rate a 2 GiB layer would take about 2,000 years. So there's a floor as well: once `floor_grace` (30 seconds) has passed, the average rate since the request started must stay at or above 64 KiB/s, the same floor the upstream path uses. That's far below anything a working peer manages, and it still bounds the worst case: the largest blob a peer may send, 2 GiB, gets about nine hours, not for ever. We chose an average over the whole transfer rather than a sliding window because the 2 GiB cap already bounds the burst-then-trickle trick, and the average needs no state beyond a byte count and a start time.

Both limits fold into one deadline per read. Given the bytes received so far, the floor is broken at `started + floor_grace + received / floor`, so each wait ends at the earlier of that and `now + idle`:

```rust
fn deadline(&self) -> (tokio::time::Instant, TransferStall) {
    let now = tokio::time::Instant::now();
    let idle = now.checked_add(self.limits.idle).unwrap_or(now);
    let Some(floor) = self.floor_deadline() else {
        return (idle, TransferStall::Idle);
    };
    if floor < idle {
        (floor, TransferStall::BelowFloor)
    } else {
        (idle, TransferStall::Idle)
    }
}
```

Returning the reason with the instant means the error can say which limit fired: `peer blob timed out: no bytes for 30s after N bytes`, or `peer blob fell below the throughput floor: N bytes in T, under 65536 bytes/s`. `checked_add` returns `None` instead of panicking when an `Instant` would overflow, which only an absurd configured limit could cause. `floor_deadline` does its division in `u128` nanoseconds, so a large byte count can't overflow either, and a floor of zero turns it off.

The three tests inject their own limits (250 ms idle, 2,000 B/s) and a stand-in peer that paces its chunks with `tokio::time::sleep`, so they finish in about a second. `steady_slow_peer_finishes_a_blob_that_outlasts_the_idle_timeout` streams 80 KiB in twenty chunks 50 ms apart, four idle windows in all, and the pull completes. Under the old code, with the same 250 ms as a whole-blob deadline, it failed. `peer_that_stalls_mid_blob_fails_within_the_idle_timeout` sends two chunks and goes quiet, and the pull gives up between one and four idle windows later with no upload left on disk. `peer_trickling_below_the_throughput_floor_fails` sends a byte every 200 ms, never idle for long, and fails on the floor.

That last test flaked once on a heavily loaded Mac ([#3110](https://github.com/reliaburger/reliaburger/issues/3110)), and the way it failed shows a rule the code follows without saying so. `wait` hands the deadline to `tokio::time::timeout_at`, and a `Timeout` polls the future it wraps before it looks at its timer. So when a chunk is already waiting, the read wins, however far past the deadline the clock is. The floor judges the peer only while the pull is actually waiting for it. That's the behaviour we want: bytes that have arrived prove the peer kept up, and a node too busy to read them shouldn't blame the peer for its own backlog. The test used to send its bytes 20 ms apart, and under load the pull spent about 30 ms on each one, writing it through the blocking pool and touching the upload session. It never waited, so the floor never fired, and it read the whole body and failed on the digest instead. Now the gap is ten times that per-byte cost, and the peer goes silent after 20 bytes, so the pull has to wait on it within seconds, however slow the host. Two paused-clock tests in `pull.rs` state the rule outright: `floor_never_blames_the_peer_for_bytes_already_waiting` and `floor_cuts_a_transfer_that_waits_on_a_peer_behind_its_schedule`.

One bound remains. A heal copy runs inside `REPLICA_TIMEOUT`, five minutes for all of an image's blobs, because the leader waits for each target in turn. At 10 MB/s that's about 3 GB per image: a big improvement on 300 MB a layer, but not unlimited. Lifting it means the leader must stop waiting for copies, and that's part of the model-weights work in [#1213](https://github.com/reliaburger/reliaburger/issues/1213), along with resuming a peer pull from the bytes already on disk.

### An image leaves by losing its tags

The other audit finding was worse because it was slow. Pushing `:latest` again moved the tag and left the old manifest in the catalogue with no tags. Nothing ever removed it. The GC arbiter refused every blob a catalogued manifest referenced, so only abandoned uploads were ever reclaimed, and `gc_retain_days` (measured from the push, of all things) did nothing. A CI job pushing a few times a day would fill the disk until every push, pull and heal copy got a 413.

We considered declaring "no image deletion before 1.0" and documenting disk sizing. That would have been honest, and useless to anyone running CI against the cluster. So 0.2.1 adds expiry:

1. When a manifest loses its last tag (a tag moved, or someone ran `relish images delete web:v1`, which is the OCI `DELETE /v2/web/manifests/v1`), the catalogue records `untagged_at`. The time travels inside the Raft entry: the new push's timestamp, or the leader's clock stamped before proposing a deletion. A replica applying the entry never reads its own clock, because `apply` must produce the same state on every node.
2. Once a manifest has been untagged for `gc_retain_days`, the leader proposes `ExpireManifest`. The state machine checks again *at apply time*: still untagged since that exact moment, not pinned by any app or job in desired state, not a platform of a multi-platform index that's still catalogued. If any of that changed between the plan and the commit, the entry is refused and nothing moves.
3. Expiry drops the holder records of blobs nothing else references, and the existing two-phase GC reclaims them on every node.

Step 3's holder records are the subtle part. The arbiter never approves deleting a blob's last advertised holder. Leave the records in place after expiry and one copy of every expired blob survives forever, which is exactly the leak we set out to fix.

"Pinned" needed one more fix of its own. Apply binds tags to digests, so a running instance reports its image as `web:v1@sha256:…`. The GC's active-image check compared that string with `web:v1` and with a bare digest, and never matched either. `image_pin_digest` reads the digest out properly:

```rust
pub fn image_pin_digest(image: &str) -> Option<&str> {
    image
        .rsplit_once('@')
        .map(|(_, digest)| digest)
        .filter(|digest| is_digest_tag(digest))
}
```

`rsplit_once` splits at the *last* `@` and gives back `Option<(&str, &str)>`, both halves borrowed from `image`: no allocation, and the lifetime in the signature says the result lives as long as the input does. `map` keeps the right half, and `filter` turns an `Option` into `None` when the predicate fails, so a reference with a stray `@` but no digest pins nothing.

Deleting by digest answers `405 UNSUPPORTED`. The OCI spec allows a registry to refuse, and refusing keeps one rule: an image leaves by losing its tags, and only after the retention window. That window is your undo. An untagged image stays pullable by digest for a week by default, and `relish rollback` can still reach it.

### Old tags have to go too

Expiry has a blind spot, and #2427 found it. An image leaves by losing its tags, but a CI pipeline that tags every build `web:<git sha>` never moves a tag and never deletes one. Fifty builds a day is eighteen thousand tagged images a year, none of them untagged, none of them expiring. The catalogue grew, and so did the disk.

So each repository now keeps its newest N tags, `[images] keep_tags`, 50 by default. On every GC tick, before expiry, the leader plans to untag the rest, oldest first, and expiry takes their images `gc_retain_days` later. Retention doesn't delete anything itself. It only feeds the path that already knew how to delete safely.

"Newest" needed a clock per tag. Until now the catalogue only knew when an *image* arrived, and that's the wrong age for a tag: push `latest` back onto last month's image and the tag is minutes old, however old its image. So a tag's value grew from a digest string into a record:

```rust
pub struct TagRecord {
    pub digest: String,
    pub tagged_at_unix_ms: u64,
}
```

The time is the pushing entry's `pushed_at`, so every replica stores the same number. `apply_manifest_commit` already had it as `committed_at`, for the untagging clock; the tag gets it too.

Planning is a sort. `real_tags_by_repository` walks the tag table once, groups by repository, and sorts each group's `(tagged_at, tag)` tuples. Rust compares tuples element by element, like Python, so ties on time break by name and two leaders would plan the same list. Everything before the newest `keep` is a candidate:

```rust
let beyond = tags.len().saturating_sub(keep_count);
for &(tagged_at, tag) in &tags[..beyond] {
```

`saturating_sub` stops at zero instead of wrapping around: a repository with fewer tags than `keep` has none beyond it, not four billion. And `&tags[..beyond]` is a slice, a borrowed view of the first `beyond` elements, with no copy. `for &(tagged_at, tag) in` destructures each borrowed tuple in the loop header, copying out the `u64` and the `&str`.

The candidates then go through the same refusal check apply will run. A tag stays when:

- an app, init container, sidecar, rollback target, job or task array names it. `TagPins::pin_image` records every repository suffix of every image name, so `node1:5050/team/web:v1` pins `team/web:v1` and `web:v1`, and a name with no tag pins `latest`. It can't tell a registry host from a repository component, so it keeps a tag or two more than it strictly must, never fewer;
- its image, or any blob the image references, is pinned by digest: an apply stores `web:v1@sha256:…`, and an active upgrade pins its binaries;
- it was pushed again since the plan, or is now among its repository's newest `keep` because others went.

A pinned tag doesn't take one of the newest N places either. If the oldest tag of a repository runs in production, the 50 newest builds still stay, and the repository holds 51.

The planned untagging travels as its own Raft request, `PruneTag`, not as the `DeleteTag` an operator sends. A `DeleteTag` is an instruction: delete this tag. A `PruneTag` is a proposal with its evidence attached (the tag's push time, the keep count), and the state machine rechecks it against desired state at the moment it applies, the way `ExpireManifest` does. Between the leader's plan and the commit, someone can push the tag again or deploy an app that uses it. With a bare `DeleteTag` we'd untag it anyway. The tests are `tags_beyond_the_keep_count_are_planned_for_untagging_oldest_first`, `retention_never_plans_a_tag_an_app_or_upgrade_pins`, `a_planned_untagging_is_refused_when_the_tag_changed_since` and, through the state machine, `prune_tag_refuses_a_tag_an_app_or_an_upgrade_pins`.

`keep_tags = 0` turns retention off. In the config that's a plain `u32`, because TOML has no way to spell "none". The code never sees the zero: `ImagesSection::tag_retention` turns it into `Option<NonZeroU32>`, and the planner takes a `NonZeroU32`. That type can't hold zero, so "keep none of them" can't be asked for by accident, and `Option<NonZeroU32>` is the same four bytes as a `u32`: the compiler uses the impossible zero to mean `None`.

### A plaintext cluster has no registry

While building all this we kept seeing one line in the upgrade fixture's logs, once a second, forever: `pickle: registry cleanup pending: replication failed: registry leader refused proposal: 403 Forbidden`. A missing token? No. The fixture runs a cluster with a master key but no node certificates, like every `relish dev` cluster did back then. A node sends its registry proposals and queries to the leader's `/v1/registry/propose` and `/v1/registry/query`, and the leader works out *which node is asking* from the TLS client certificate. No certificate, no answer. The lease reaper asks every second, so it got refused every second.

We had three ways out. Accept the service token alone on plaintext clusters, and any holder of the token could claim to be any node and report copies it doesn't have. Have the leader answer its own queries locally, and the followers stay broken. Or keep the endpoints mTLS-only and say so clearly. We took the last one. A plaintext cluster is a development convenience, and a registry that trusts whoever claims to be node 3 isn't something we want to grow a second code path for.

Saying so clearly turned out to be most of the work. The forwarder already knows its transport, so it refuses before sending anything:

```rust
pub fn requires_mtls(&self) -> bool {
    #[cfg(test)]
    if self.plaintext_stand_in {
        return false;
    }
    self.http.scheme() != "https"
}
```

`#[cfg(test)]` isn't only for whole modules. It can sit on a struct field, a statement or an `if`, and the compiler drops whatever it marks from a normal build, so production code has no way to switch the check off. The unit tests that drive the forwarder against a plaintext stand-in for the leader (an axum handler that takes no certificate) opt in with `against_plaintext_stand_in()`.

Those stand-in tests grew a flake of their own. One test checked two bounds with one forwarder. An answer one chunk over the 8 MiB limit must be refused for its size, and an answer that never ends must give up at the deadline, cut from ten seconds to two by a test-only `with_timeout`. On a Mac busy with other agents' builds, the first case lost the race: streaming 1,025 chunks of 8 KiB took more than two seconds, and the forwarder said "timed out" where the test expected "limit" ([#1145](https://github.com/reliaburger/reliaburger/issues/1145)). Plain load didn't reproduce it, because alone the case takes half a second. A stand-in that waits 3 ms between chunks did, every time. The size check is about bytes, so its test shouldn't race a clock. Now there are two tests. The over-limit one calls `send_request`, the exchange without the deadline wrapped around it, so its verdict counts bytes. The stalled one keeps the two seconds, which a body that never ends meets however slow the machine is. `send_request` is private, and the test can still call it because Rust's privacy is per module, not per file or type: an item is visible in the module that declares it and in that module's children, and the `tests` module sits inside `authority.rs`.

Every proposal and query on a plaintext cluster now ends in `PickleError::RegistryNeedsMtls`, whose message names the fix: start the cluster with TLS, `relish init` then `relish join`. A push answers 503 with that text, `relish status` prints `registry: needs mTLS`, and `relish wtf` raises one `registry-needs-mtls` warning listing the nodes, rather than one per node.

That leaves the once-a-second log line. The reaper keeps running (a transient leader loss should still clear itself up), but it logs through a small struct that remembers the last thing it said:

```rust
pub fn record(&mut self, result: &Result<(), PickleError>) -> Option<String> {
    match result {
        Ok(()) => self
            .last
            .take()
            .map(|_| "pickle: registry cleanup resumed".to_string()),
        Err(error) => {
            let line = format!("pickle: registry cleanup pending: {error}");
            if self.last.as_ref() == Some(&line) {
                return None;
            }
            self.last = Some(line.clone());
            Some(line)
        }
    }
}
```

`Option::take` moves the value out and leaves `None` behind, in one step. It's how you empty an `Option` you only borrow mutably: the borrow checker won't let you move out of `&mut self` and leave a hole, so `take` swaps in a valid value as it goes. `as_ref` turns `&Option<String>` into `Option<&String>`, so the comparison borrows instead of cloning. A new problem prints, a repeat prints nothing, and the first success afterwards prints once. `plaintext_cluster_registry_cleanup_is_refused_once_with_the_mtls_answer` serves the real Bun API without TLS, counts the requests it receives, runs six reaper ticks and checks for exactly one line and zero requests. Over mTLS, `worker_and_follower_pushes_commit_through_the_advertised_leader` runs the same tick and watches the retirement apply.

That left one awkward consequence. Pickle is also the pull-through cache for Docker Hub, and the image store asks it first for every short name such as `nginx:1.27`. On a plaintext cluster that question fails with "the registry needs mTLS", and nothing falls back to Docker Hub directly. So a plaintext cluster with a container runtime couldn't run short-name images at all, and `relish dev` clusters were plaintext.

We could have added the fallback on plaintext clusters only. We didn't (#870). The no-fallback rule exists so a cluster never quietly bypasses its own cache and image policy, and a rule with an "except when security is off" clause is a strange rule. We fixed the cause instead: clusters are mTLS by default now (chapter 4 has the details), `relish dev create` enrols every VM, and plaintext survives only as the explicit `relish init --development-plaintext`. On such a cluster you name the registry host in full (`ghcr.io/...`), or you don't use short names.

### A node that can't reach itself

The forwarder asks the leader at the API address the gossip directory advertises: the node's `advertise_address` and the port Bun bound. On a one-node cluster the leader is the node itself, so every image pull calls its own API over the network. A tester following the Linux guide found the catch ([#3032](https://github.com/reliaburger/reliaburger/issues/3032)). A first node must start with `--listen 127.0.0.1:9117`, because Bun refuses a routable listener while no API token exists. Between that step and the one that opens the listener, every job failed with `replication failed: error sending request for url (https://192.168.5.15:9117/v1/registry/query)`. The URL was right there in the log, but "my node can't reach itself" isn't the first thing anyone reads into it.

We could have taught the forwarder to call the leader over loopback when the leader is itself. That fixes one caller. Peers enrol through the same address, fan out through it and forward applies to it, so a node listening on loopback while it advertises `192.168.5.15` is broken for all of them, and quietly patching Pickle would hide that. Changing Bun's default listener was out too: the loopback default is what keeps a token-less API off the network.

So Bun names the mismatch where it happens. At start-up, once it has bound the API socket and knows the advertised address, it compares the two:

```rust
pub fn check(listen: SocketAddr, advertised: IpAddr) -> Option<Self> {
    let covered = match listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => advertised.is_ipv4(),
        IpAddr::V6(ip) if ip.is_unspecified() => true,
        ip => ip == advertised,
    };
    ...
}
```

A `match` arm can carry a guard, the `if` after the pattern: `IpAddr::V4(ip) if ip.is_unspecified()` matches only an IPv4 wildcard, and anything else falls through to the next arm. `[::]` covers both families because Bun opens IPv6 sockets dual-stack, the Linux and macOS default. Any specific address, loopback included, covers only itself: a socket bound to `127.0.0.1` doesn't answer `127.0.0.2`.

A mismatch is a warning, not a refusal, because the first node goes through it on purpose. Bun logs both addresses, what will fail and the `--listen` that fixes it. The mismatch also rides in the registry's capability evidence, next to `needs_mtls`, so `relish wtf` raises `api-listen-misses-advertise` on that node until it's fixed. The guide now says, at the loopback step, not to run anything until the listener is open.

## Tests

Pickle is almost entirely testable in-process. A blob store is a directory, the OCI API is an axum router, and the catalog is a `Vec` — none of that needs the internet or another node. So the default suite spins up a Pickle server in the test, pushes a manifest and its blobs, then pulls them back, all without leaving the process.

### Unit tests — the registry without the network

The tests in `src/pickle/` cover:

- **Digest and manifest** — `Digest::new` accepts well-formed digests and rejects everything else; manifests round-trip through serde unchanged.
- **Blob store** — write/read, upload sessions, and the digest-mismatch rejection path (`PickleError::DigestMismatch`).
- **OCI API** — `full_push_pull_round_trip` drives the real `/v2/` handlers end to end against an in-process server; plus the not-found paths (`blob_head_not_found`, `manifest_get_not_found`) that must return the right status codes. The manifest-validation contract gets a rejection matrix: invalid JSON, missing or unknown media type, size mismatch, malformed descriptor digest, missing referenced blob, and a happy path asserting the GET returns byte-identical bytes.
- **Standard clients** — a Deployer token as a Basic password over TLS pushes (`deployer_token_as_basic_password_over_tls_may_push`), a ReadOnly one is forbidden, an unknown one gets a 401 with a fresh `Basic` challenge, and a valid token over plaintext is still refused (`basic_credentials_over_plaintext_are_refused_even_with_a_valid_token`). `tests/suite/registry_standard_clients.rs` repeats the push through the real TLS listener and pins what docker relies on: the anonymous probe's challenge and version header, `HEAD` on a blob, and the mount fallback. Its ignored tests run real docker, podman, skopeo and crane with `make test-standard-clients` on a Linux host prepared by `scripts/standard-clients-host.sh`.
- **Garbage collection** — the safety rails get a test each: `gc_protects_sole_copy`, `gc_protects_active_deployment_images`, `gc_protects_tagged_manifest_layers`, `gc_protects_within_retention_window`, and the positive case `gc_collects_unreferenced_blob`. These are the tests that let you trust GC won't eat your last copy of a layer. `gc_never_nominates_a_catalogued_manifests_own_blob` pins the REG1 fix, and `tests/suite/pickle_integrity.rs` runs the full push → GC → peer-pull acceptance sequence against real in-process registries.
- **Multi-platform builds** — fake OCI layouts written by the tests drive `read_oci_layout` (an index lists every platform; a missing, platformless or nested entry is refused) and `check_exported_platforms` (`an_export_missing_a_requested_platform_fails` is the original bug), and `drop_foreign_platform_variants` (`a_builder_stage_variant_is_dropped_from_the_foreign_architecture` is the Buildah one). `registry_routable_push::a_multi_platform_layout_publishes_every_platform` uploads a two-platform layout to a real registry and pulls each platform by digest, and `pickle_cluster::a_multi_platform_image_pulls_the_nodes_own_platform` pulls the same image as an amd64 node and as an arm64 one. The gated `buildah_build_lands_in_the_catalog` runs the real Buildah on CI's privileged Linux job and checks the index, both platform manifests, and that no containers or images stay behind.

### Hermetic protocol tests, provisioned runtime tests

The image-pull protocol belongs in the portable suite. An in-process registry serves a
digest-pinned synthetic image over loopback, so manifest fetching, blob digest validation,
unpacking and cache reuse don't depend on Docker Hub or a mutable tag.

Real runtimes are different. runc needs Linux and kernel capabilities; Apple Container
needs Apple silicon and nested virtualisation. Those tests compile with a reasoned
`#[ignore]` and run through named targets:

```sh
sudo make test-linux  # runc plus the other provisioned Linux/kernel suites
make test-apple       # manual Apple Container check
```

An explicitly requested suite asserts its prerequisites and fails if they are missing. It
never returns early and appears green without running. Chapter 15 explains the distinction
between `#[cfg]`, `#[ignore]` and an executed test in detail.

For an end-to-end push and pull with real clients, on Linux:

```sh
sudo scripts/standard-clients-host.sh --provision   # once per machine
make test-standard-clients                          # docker, podman, skopeo, crane
```

### Running them

The default path needs nothing special:

```sh
cargo test --lib pickle       # the whole registry, in-process
```

Reach for the gated commands only when you want to exercise real images or real runtimes. The full env-var table lives in `docs/README.md`.


### Sharing the authentication budget

A registry request used to call the synchronous Argon2 verifier directly. The token decisions were correct, but the hash ran on a Tokio worker. Enough concurrent requests could occupy the workers that also run Bun's health checks and scheduling.

Pickle now uses the same asynchronous verifier as the API and browser login. It rejects malformed tokens before hashing, waits for one of four process-wide permits, and runs the expensive verification with `spawn_blocking`. A permit is a borrowed place in that shared budget; holding it inside the blocking closure keeps the place occupied until the hash really finishes, even if the HTTP caller disconnects.

The regression holds every verification permit and sends real registry reads and uploads, with both Bearer and TLS Basic credentials. Each request waits until admission opens, while malformed credentials return 401 immediately. Role and repository scope checks still happen after authentication. A different HTTP port doesn't buy a second CPU budget.

In 0.2.1 the budget itself went away: API tokens are stored as SHA-256 digests rather than Argon2id hashes (Chapter 4 says why), so a verification takes microseconds and runs inline. What's left of this section is the part that mattered most. The registry still calls the same `sesame::auth::authenticate` as the API, so malformed credentials are refused before any hashing, and `registry_reads_and_writes_authenticate_bearer_and_basic_credentials` checks that Bearer and Basic both work on reads and uploads.

### A shared digest needs repository authority

A content-addressed store shares identical bytes across repositories. That saves
space, but physical presence cannot establish who may use those bytes. A scoped
publisher used to be able to name another repository's blob in its own manifest,
then read the newly referenced content through its ordinary repository grant.

Publication now checks every configuration, layer and index child against the
destination repository. A current catalogue reference proves authority. A
completed upload proves it too: after verifying the complete payload's digest,
the blocking transaction writes a receipt for the repository and its exact lease
generation before acknowledging success. The receipt filename hashes that
identity, so repository strings cannot become filesystem paths. Missing or
unreadable evidence never confers authority.

Scoped blob probes use the same rule. If HEAD reported global presence while
publication required a destination upload, a normal client would skip the upload
and fail later. Returning 404 prompts it to send the bytes it owns. Shared storage
still keeps one final copy, and an existing catalogue reference lets subsequent
pushes reuse it. Bare blobs without a receipt need a destination upload before scoped
publication; catalogue references remain valid after restart.

Collecting or rejecting corrupt bytes removes their receipts. Retiring a leased
repository removes only that generation's evidence, preserving other repositories'
authority and shared content. The regressions cover foreign configurations,
layers and index children, successful ordinary pushes, persisted receipts,
failed digest checks, receipt-write failures and exact-generation retirement.

### A warm cache still has to earn trust

A layer file can have the right name and length while containing the wrong
bytes. The runtime pull now asks the shared blob store to hash an existing
layer before using it. A mismatch removes the corrupt blob and its repository
receipts, then fetches and verifies a replacement. An unreadable file produces
an error; it cannot masquerade as a healthy hit or an ordinary cache miss.
A healthy hit still avoids the layer download, and the descriptor size is
checked before use. Hashing runs in `spawn_blocking`, so reading a large layer
doesn't occupy a Tokio worker.

A second path matters too. Internal cache fills can reuse an already verified
blob, but reuse still confirms the file and directory writes. The same physical
hash can serve several repositories while each repository keeps its own upload
evidence. If the shared bytes fail verification, their old receipts cannot make
them trustworthy. This covers payload validation and repository authority;
it doesn't promise that every remote registry or local disk is available.

### Count the bytes before writing them

A catalogue total cannot protect a disk. A client can upload blobs without ever
publishing a manifest, and an unfinished upload consumes space before it becomes
a catalogue reference. Counting each image's descriptors also counts a shared
layer repeatedly while missing runtime pulls and temporary copies.

The configured image maximum now belongs to the local blob store. Its clones
share one byte budget. Startup reconstructs usage from compressed blobs and
leftover upload files and repository receipts, and each blocking write reserves
its bytes before touching disk. The mutex holds the reservation and file
operation together, so a disconnected request cannot release space while its
worker still writes.
Moving an upload into the CAS transfers its reservation. Deleting a file releases
capacity only after confirmed removal; an uncertain cleanup keeps the charge.
An existing verified blob can be reused without storing another copy. Reuse
still syncs the payload and directory before acknowledgement; a previous write
might have renamed successfully but failed its final durability sync. These
transactions confirm directory entries before descending into them. Creating
`blobs`, `sha256` and a digest directory can leave visible names even when a
parent sync fails. A later retry therefore confirms existing entries too,
including when the configured store path was initially missing. An error stops
the transaction before publishing the child payload or reporting success.
The store also confirms the entries needed by repository receipts. A verified
same-hash reuse follows the same confirmation boundary instead of bypassing it.

The reservation stays owned while a write or cleanup remains uncertain.
Uploading into the CAS transfers that charge only after the payload and both
containing directories acknowledge the move. These are explicit local file and
directory confirmation checks, including retries after injected failures.
They don't establish behaviour under arbitrary power loss, filesystem faults
or cloud storage. The final qualification report keeps those evidence limits
separate from the owned local transaction contract.

The runtime receives the same `Arc<BlobStore>` before it starts pulling images.
Registry uploads, peer transfers, replication, upstream cache fills and runtime
pulls therefore share the cap. The cap covers compressed CAS blobs, temporary
uploads and repository authority receipt payloads, including atomic-write copies.
It also limits the directory to 65,536 payload files, which bounds empty uploads
and small receipts. This is a payload-byte policy, not filesystem block
allocation. Unpacked root filesystems, catalogue files and filesystem overhead
need their own disk capacity. There's no per-repository limit: expiry (below)
is what keeps the store from filling.

The tests fill the cap with bare blobs, reject a chunk before it grows the disk,
race two upload reservations, restart with existing payloads, and hide an upload
directory to prove failed cleanup cannot free capacity. A transfer test checks
the peer commit path, and a runtime pull test checks the shared store wiring.

The HTTP errors keep the failure's owner clear: an exhausted physical budget
returns 413, a malformed upload session remains 400, and an I/O failure while
appending to a server-owned upload path returns 500. The cleanup regression replaces an upload
file with a directory, checks that 500 leaves it fenced, then repairs the path
and proves a later cleanup releases the reservation.
