# Pickle: Built-In Distributed Image Registry

**Component:** Pickle (image registry)
**Whitepaper Section:** 12
**Status:** Partly shipped. Push, pull, peer-to-peer distribution, durability and expiry ship (durability and expiry as of 0.2.1).
**Reconciled against:** not reconciled
**Sketches:** §4, §5.7, §5.8 except §5.8.1, the `PickleConfig` listing in §6, §8.1, the range-split downloads in §9.3

---

## 1. Overview

Pickle is Reliaburger's built-in, distributed, OCI-compatible container image registry. Rather than requiring an external registry service (Docker Hub, Harbor, ECR), Pickle embeds image storage directly into every cluster node. Every node has a local image store on disk. When an image is pushed to any node, Pickle stores it locally, commits the manifest to Raft, and makes it available for peer-to-peer distribution across the cluster. A background heal loop replicates layers to peer nodes over time until the configured redundancy is met.

Core capabilities:

- **Asynchronous, eventual replication.** A push stores the blobs locally, commits the manifest to Raft, and returns `201 Created` with an `oci-replication: pending` header. It does **not** block on replication. A leader-only heal loop (running roughly every 60s) then copies layers to peer nodes until the configured `redundancy` is met. `redundancy` counts the pushing node itself, so the default of 2 means two total copies — the pusher plus one peer. A freshly pushed image is therefore not guaranteed to survive the immediate loss of the pushing node until the heal loop has run at least once.
- **P2P layer distribution.** OCI images are composed of content-addressed layers. Pickle downloads different layers from different peer nodes simultaneously (BitTorrent-like fan-out), bounding load on any single node and decreasing total deployment time as cluster size increases.
- **Pull-through cache.** For images from external registries (Docker Hub, GHCR, ECR), Pickle acts as a transparent pull-through cache. The first node to need an external image pulls it from upstream; every subsequent node pulls from the peer cache.
- **OCI Distribution API.** Stock OCI clients push and pull over the standard `/v2/` API. What a client needs depends on the listener (see §1.2): `relish build` and peer replication send an API token as a bearer; `docker`, `crane` and other Basic-auth clients log in with an API token as the password, over TLS only.
- **Integrated image signing.** Keyless signing via workload identity, in Reliaburger's own format (not cosign's), with optional enforcement that unsigned images are unschedulable. Key-based cosign signatures in the classic `.sig` layout are read for upstream images (§5.6).
- **Digest binding.** The node that accepts an apply binds every image tag to the manifest digest it names then (`nginx:1.27@sha256:…`), so every node, restart and replacement pulls the same bytes (F03 U1, #361).
- **Build job integration.** Build jobs push directly to Pickle via the `pickle://` URI scheme through a scoped Unix socket, eliminating the need for Docker-in-Docker or external CI registries.

### 1.1 Current listener and evidence contract

The implementation derives the registry listener from the cluster address contract. A
standalone node keeps the loopback default. A clustered node replaces that default with its
gossip-advertised IP; `0.0.0.0`/`::` covers the advertised address, and an explicit different
interface fails startup. Peers therefore never receive a registry URL whose address Bun did
not bind.

Cluster reads and writes require authentication even before an operator creates the first
user token. Normal nodes use the master-key-derived internal service token; a cluster missing
that token still refuses anonymous requests. With a node identity the listener and peer client
use cluster TLS. The tokenless bootstrap is limited to a standalone registry, which remains
on loopback by default.

`GET /v1/capabilities` exposes the actual listener, readiness, peer reachability, TLS/P2P
state, redundancy target, active membership count and under-replicated layer count. Phase
15 diagnostics must use those live fields. They must not infer redundancy from configuration
or turn an impossible target into a green skip.

### 1.2 Client authentication

Pickle has one authorisation path: a Reliaburger API token (or, for peers, the internal
service token), checked for at least the `Deployer` role on writes and for any valid token
on routable reads. Clients reach it in one of two envelopes:

- **Bearer.** `Authorization: Bearer <token>`. `relish`, the build runner and peer
  replication use it. Accepted over TLS and plaintext.
- **HTTP Basic.** `Authorization: Basic base64(<anything>:<token>)`, which is what
  docker, podman, skopeo, crane and oras send. The password
  is the API token; the username is ignored. Accepted **only on a TLS connection**: the
  TLS listener tags each request, and a Basic header on an untagged (plaintext) request is
  refused with 401 even when the token is good. A Basic credential over TLS is rewritten
  to the equivalent bearer before any handler runs, so role, repository and lease checks
  are the bearer path's, unchanged.

Every 401 from a TLS listener carries `WWW-Authenticate: Basic realm="reliaburger"`, which
is what makes docker offer its stored credential. Plaintext 401s carry no challenge.
Pickle does not implement the Docker token service (`WWW-Authenticate: Bearer realm=…`):
every client above speaks Basic, and a token service would add a second credential type
with nothing to gain over the API token it would be exchanged for. Every `/v2/` response
also carries `Docker-Distribution-API-Version: registry/2.0`, as the distribution spec asks.
A manifest is served with the `Content-Type` its own `mediaType` names (Docker schema 2 or
OCI, image or index), because docker refuses a pull whose header and body disagree; one
with no `mediaType` is served as an OCI index if it lists manifests, else an OCI manifest.

**Tested clients.** `make test-standard-clients` (`tests/suite/registry_standard_clients.rs`,
run by CI's acceptance job) drives docker, podman, skopeo and crane against a TLS listener
on a non-loopback address, named `pickle-clients.test` by `scripts/standard-clients-host.sh`.
docker treats `127.0.0.0/8` registries as insecure and would skip the certificate check.
Each client trusts the cluster root the way users do (`/etc/docker/certs.d`,
`/etc/containers/certs.d`, skopeo `--cert-dir`, crane `SSL_CERT_FILE`), logs in with a token,
pushes a two-layer image and pulls every layer back. A request log on the router proves the
pull fetched the layers. Each client is also refused for a wrong token, another cluster's
CA, and a scoped token outside its namespace. skopeo's repository-to-repository copy
exercises the declined cross-repository mount. oras and buildah are not tested. Versions
are whatever the runner image ships; the gate logs them.

**Write admission.** At most four write requests (`POST`, `PATCH`, `PUT`, `DELETE`) run at
once. A fifth waits up to six minutes for a slot, with its body unread, and only then gets
429 with `Retry-After: 1`. Refusing at once broke `docker push`: docker 29 with the
containerd image store uploads every blob of an image in parallel and doesn't retry a 429.
The wait is longer than a slot can be held (an upload may take five minutes, then it is
verified and stored), so a layer queued behind four slow but live uploads still gets its
turn; until 0.3.4 it gave up after 60 seconds (#2466). The internal storage routes other
nodes call (`/copies/` and the heal loop's `/replicas/`, which can hold a request for five
minutes) queue for four slots of their own, so heal work never takes a client's slot. A
queued request costs an open connection, not memory.

**Token scope.** A token created with `--apps` or `--namespaces` is also held to its
scope, on every write (blob upload start, chunk and completion, manifest `PUT`, and the
internal copy confirmation) and on every routable read (manifest and blob `GET`/`HEAD`,
tag listing), over Bearer and Basic alike. The rule
(`pickle::registry_auth::check_repository_scope`):

- A repository's namespace is its first path segment and its app is everything after
  the first `/`: `team-a/web` is app `web` in `team-a`, `team-a/web/debug` is app
  `web/debug`. The token's `TokenScope::allows(app, namespace)` must accept that pair.
- Names that don't place a repository in a namespace are refused to scoped tokens with
  403 `DENIED`: bare names (`web`, `reliaburger-bun`), names with an empty, `.` or `..`
  segment, and the pull-through cache's reserved `cache/…`. `library/redis` is not special:
  it is app `redis` in namespace `library`.
- The one exception: a scoped token may upload *blobs* (never a manifest, never a read)
  to the two blob-only scratch repositories. `relish build` sends the caller's source
  tarball to `_buildcontext` before `/v1/build` checks the destination's scope, and
  `relish upgrade` sends the new binary to `reliaburger-bun` before `/v1/upgrade/start`
  checks for an admin. A content-addressed blob with no tag grants nothing.
- Blobs are stored once and shared by digest, so a scoped reader's blob `GET` must also be
  for a blob the named repository's catalogue references; `team-a/web/blobs/<digest of a
  team-b layer>` answers 404. A blob `HEAD` (which a push sends before uploading) skips that
  lookup and reveals only whether the digest exists.
- Unscoped tokens (Admin, Deployer and ReadOnly), the internal service token (replication,
  peer pulls, the build runner's push, upgrade binary fetches) and the standalone bootstrap
  window are unaffected.
- On the loopback listener reads are open to anyone, so no read scope applies there; a
  scoped token could simply be left off.

`/v1/build` applies the same function to a `pickle://` destination (the runner pushes with
the service token, so the submit handler is the only gate), and `/v1/images` lists only
the repositories the caller may read. Before this, a namespace-scoped Deployer could push
to any repository through `docker push`, and a bare build destination counted as
`default`.

A build that declares a `namespace` must push into it, whoever submits it: the
destination's repository must be `<namespace>/<name>` by the same
`repository_namespace` rule. `pickle://production/api:v1` in namespace `production` is
admitted; `pickle://staging/api:v1` and a bare `pickle://api:v1` are refused with a 400
whose error names the scoped destination to use. A bare name isn't quietly scoped,
because the build would then push somewhere other than the destination it names, and
pushing it as written would put a namespace's build in a repository every namespace
pulls (#1066). `/v1/build` runs this check before the scope check, with or without a
council, and `relish` config validation runs the same function first. A build with no
`namespace` is held only by its caller's token, so an unscoped admin can still build a
shared bare-named image.

What works where:

| Listener | Bearer clients (`relish build`) | Basic clients (docker, crane) |
|----------|--------------------------------|-------------------------------|
| Standalone, loopback, no API token yet | open (bootstrap window) | anonymous push works; Basic refused |
| Standalone, loopback, tokens exist | token | refused: plaintext |
| Cluster with node identity (TLS, routable) | token | `docker login` / `crane auth login` with a token |
| Cluster without node identity (plaintext) | refused: the registry needs mTLS (§8.5) | refused: plaintext |

Node certificates name the node (its node id), not an IP address or `localhost`, so a
client that verifies hostnames (docker, crane) must reach the registry by the node's name
and trust the cluster root CA. On the laptop quickstart that means an `/etc/hosts` entry
for node 1's name and the port forward on `15050`. For docker on Linux that entry must be
a non-loopback address of the machine, for the insecure-registry reason above. A loopback-only
TLS listener answers anonymous `GET /v2/` with 200, so docker (which only offers
credentials after a challenge on that probe) can't push to one; clustered listeners are
routable, so this only affects hand-built configurations.

---

## 2. Dependencies

| Dependency | Role in Pickle |
|-----------|---------------|
| **Bun** (node agent) | Runs the Pickle image store on each node. Manages local layer storage, executes garbage collection, tracks under-replicated images, handles replication to peers, and mounts the scoped Unix socket for build jobs. |
| **Raft** (council consensus) | Stores image manifests (the metadata describing which layers compose an image) for consistency. The Raft state machine is the authoritative source for manifest data, tag-to-digest mappings, and the peer location map (which nodes hold which layers). |
| **Mustard** (gossip protocol) | Provides cluster membership and peer discovery. Pickle uses Mustard to discover which nodes are alive and their network addresses, enabling peer selection for replication and parallel downloads. Mustard also disseminates node resource summaries that inform peer selection (e.g., least-loaded node). |
| **Sesame** (security / mTLS / identity) | Provides the mTLS certificates for secure inter-node layer transfers and the Workload CA that mints the persistent per-namespace build-signer identity used for keyless image signing (an X.509 leaf, not a JWT). Verification chains the signature back to the cluster root CA. |
| **Meat** (scheduler) | Consumes image availability from Raft state to make scheduling decisions. Meat considers an image schedulable once its manifest exists in Raft with sufficient replication. Meat places unsigned images; Bun refuses to deploy them when `require_signatures = true` (§8.2). |

---

## 3. Architecture

### 3.1 Node-Local Store

Every node maintains a local content-addressed store on disk under a configurable root directory (governed by `[images] max_storage`). The store contains:

- **Layers** (blobs): stored by their content digest (SHA-256), deduplicated across all images on the node.
- **Manifests**: stored as ordinary content-addressed blobs (they are just more bytes under `blobs/sha256/`). The authoritative catalogue — which digest a `repository:tag` resolves to, and which nodes hold each layer — lives in Raft.
- **Tags**: mirrored into a local `pickle-catalog.json` file (under the node's data directory), kept in sync with the Raft catalogue.

```
<images root, e.g. /var/lib/reliaburger/images>/
  blobs/
    sha256/
      aabbccdd.../data          # layer, config, or manifest blob
      eeff0011.../data
  <tmp upload dir>/             # in-progress uploads (atomic rename on completion)

<data dir>/
  pickle-catalog.json           # local mirror of the Raft manifest/tag catalogue
```

The blob store shares its on-disk layout with the local image store (`grill::image::ImageStore`), so cached and pushed blobs interoperate. There is no separate `manifests/` symlink tree and no embedded key-value database in the Pickle store itself; the local catalogue is the single JSON file above, and Raft is authoritative.

#### Unpacked generations and their collection

The runtime's `ImageStore` keeps three more trees beside `blobs/`, which Pickle's garbage collection never touches:

```
<images root>/
  rootfs/<registry>/<repo>/<tag>/gen-<hash>/    # unpacked layers, one per layer set
  rootfs/<registry>/<repo>/<tag>/gen-<hash>.complete
  manifests/<registry>/<repo>/<tag>.json        # last pull's manifest, never read back
  metadata/sha256/<hex>                         # verified pin, platform manifest, config
```

A generation is published once: the tree is unpacked, the filesystem is synced, then the `.complete` marker is written atomically. Only a marked generation is reused or handed out.

An unpack is bounded (#2385): `UnpackLimits` caps the file content (each entry's header size, the expanded size for sparse files) and the number of tar entries across all of an image's layers, counted before each entry is written. The defaults are 16 GiB (`MAX_UNPACKED_BYTES`) and 1,000,000 entries (`MAX_UNPACKED_ENTRIES`), and `unpack_to` lowers the byte ceiling to the image filesystem's free space less 1 GiB (`UNPACK_FREE_RESERVE_BYTES`). A failed unpack removes its partial tree before returning. A container's overlay upper directory and unsized volumes are not bounded; see the manual's "What bounds disk use on a node".

The runc runtime collects what no container uses (#2423). After each create from an image it starts `ImageStore::collect_rootfs_garbage` on its own task when the last pass began over an hour ago, or at once when the image filesystem is at least 95% full (`FilesystemUsage::is_pressured`). The live set is every bundle's `rootfs-lower` marker (writable overlays) and `config.json` `root.path` (read-only roots), read by `grill::runc::live_image_generations`; an unreadable bundle spec aborts the pass. A pass:

1. Takes each generation's publication lock with `try_lock` before touching it, and skips a generation an unpack holds. Publication itself checks the marker before any lock, then takes only its own generation's lock (#2456), so unpacks of different images never wait for each other.
2. For each `gen-*` directory outside the live set and not handed out by a pull within the grace period (one hour): removes the marker, then the tree. The hand-out record and the marker removal share one lock with a pull's own marker check, so a generation is either claimed by a pull or retired, never both.
3. Removes marker-less trees (interrupted unpacks) older than the grace period, markers whose tree is gone, and emptied directories.
4. Removes cached manifests whose `rootfs/<registry>/<repo>/<tag>` directory is gone, and metadata files that no remaining pinned tag directory (`sha256%3A<hex>`) reaches through its pin, index entries and configs. Both spare files younger than the grace period, which a pull in flight may have just written.

### 3.2 Push Flow

Push is a local, synchronous commit followed by asynchronous replication. The
receiving node never blocks on peers.

```
Client (docker push / crane push over TLS, relish build)
  │
  ▼
[1] OCI Distribution API endpoint on receiving node (Bun HTTP server)
    │
    ├── Receive layer blobs via chunked upload
    │   └── Stream to tmp upload dir, verify SHA-256 on completion
    │       └── Atomic rename to blobs/sha256/<digest>/data
    │
    ├── Receive manifest
    │   └── Validate manifest references (all layers present locally)
    │
    ▼
[2] Store manifest blob locally on disk
    │
    ▼
[3] Commit manifest to Raft
    │
    ├── Propose the catalogue entry (repository, tag, digest, layers,
    │   initial holder = receiving node)
    │
    ├── Raft commits → manifest is now the authoritative record
    │
    ▼
[4] Return to client
    │
    ├── 201 Created + `oci-replication: pending` (Raft committed), or
    │   503 Service Unavailable (local bytes may exist, but cluster
    │   acceptance is unconfirmed; the client must retry)
    │
    ▼
[5] Meat considers the image schedulable once the manifest exists in Raft
    │
    ▼
[6] Leader-only heal loop (≈ every 60s) later replicates layers to peers
    │
    ├── For each under-replicated manifest (rarest first, capped per tick):
    │   └── Pull any layers the leader lacks, then stream layers to peers
    │       that lack them, over the registry's HTTP transport (TLS when
    │       cluster TLS is configured); peers verify SHA-256 on receipt.
    │
    └── Update the Raft layer-location map as holders change, until every
        layer meets the configured redundancy.
```

Replication is never on the push critical path. There is no synchronous
replicate-then-commit mode and no configurable per-push durability toggle; the
heal loop is the sole replication driver. `redundancy` includes the pushing
node, so `redundancy = 2` targets one peer copy in addition to the pusher.

### 3.3 Pull Flow

```
Meat schedules app.api to Node 4 → Node 4 needs myapp:v1.4.2
  │
  ▼
[1] Check local store
    ├── Layer already cached? Use it immediately.
    │
    ▼ (cache miss)
[2] Resolve manifest from Raft state (or local cache)
    ├── Manifest contains list of layer digests + sizes
    ├── An image index (multi-platform image): fetch the index, pick the
    │   linux/<this node's arch> entry, resolve that manifest by digest in
    │   the same repository; no matching entry is an error, never a guess
    │
    ▼
[3] Query peer location map (from Raft state)
    ├── For each layer: which nodes hold it?
    │
    ▼
[4] Parallel multi-source download
    │
    ├── layer sha256:aaa (50MB) ← Node 5 (closest / least loaded)
    ├── layer sha256:bbb (30MB) ← Node 3
    ├── layer sha256:ccc (5MB)  ← Node 1 (only source)
    │
    ├── All downloads happen concurrently (tokio tasks)
    ├── Each download verifies SHA-256 on completion
    ├── Large layers may be range-requested from multiple sources
    │
    ▼
[5] Store layers locally, update local manifest cache
    │
    ▼
[6] Report new layer holdings to council (async, via reporting tree)
    │
    ▼
[7] Start container
```

### 3.4 Manifest Storage in Raft

Image manifests are small (typically < 10KB) and must be consistent across the cluster. They are stored in the Raft state machine as key-value entries:

- **Key:** `images/<repository>/<tag>` maps to a manifest digest.
- **Key:** `images/<repository>/manifests/<digest>` contains the full OCI manifest JSON.
- **Key:** `images/locations/<layer_digest>` contains the set of node IDs holding the layer.

This ensures that tag resolution (which digest does `myapp:v1.4.2` point to?) is always consistent, even during concurrent pushes. Layer location data is updated asynchronously via the reporting tree but committed to Raft periodically to survive leader elections.

As shipped, the tables live in `ManifestCatalog` (`src/pickle/types.rs`) as `BTreeMap`s: manifests keyed `repository@digest`, tags keyed `repository:tag`, blob holders keyed by digest, and untagging times keyed like the manifests. A `BTreeMap` serialises in key order, so every replica writes the same snapshot bytes whatever order the pushes arrived in, and lookups cost O(log n) instead of a scan. Neither `@` nor `:` can appear in a repository name, so one repository's manifests or tags are a contiguous key range, found by a range scan (`repository_manifests`, `tags_for_repository`). A push keeps one copy of the catalogue for rollback and writes `catalog.json` as compact JSON (#2427). The tables were vectors of pairs until 0.4.0 (#2539); the re-type changed the durable state, so 0.4.0 needs a fresh cluster.

### 3.5 Layer Storage on Disk

Layer blobs are the bulk of image data (megabytes to gigabytes) and are too large for Raft. They live on each node's local filesystem in the content-addressed blob store. Layer transfer between nodes uses a direct node-to-node HTTP streaming protocol over mTLS, outside the Raft consensus path.

---

## 4. Data Structures

### 4.1 Core Structs

> **Original sketch; most of these types are not in the tree.** `ManifestMetadata`, `PeerLocation`, `ReplicationState`, `LayerReplicationStatus`, `ReplicationHealth`, `GcPolicy`, `GcSweepState`, `GcCandidate`, `SpareReason`, `ExternalRegistry` and `ReplicationRequest` were never written. The shipped types are in `src/pickle/types.rs` (`Digest`, `ImageManifest`, `LayerDescriptor`, `ManifestCatalog`, `ManifestCommit`, `GcReport`, ...), `src/pickle/gc.rs` (`GcConfig`, `GcCandidates`) and `src/config/node.rs` (`ImagesSection`, `ExternalRegistrySection`). `GcPolicy::retain_tags` in particular describes retain-by-tag-count, which isn't shipped (§6).

```rust
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// Unique identifier for a content-addressed object (layer or config blob).
#[derive(Clone, Debug, Eq, Hash, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct Digest(pub String); // e.g. "sha256:aabbccddee..."

/// Unique identifier for a node in the cluster.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct NodeId(pub u64);

/// OCI image manifest stored in Raft state.
/// Represents the metadata for a single image (one platform).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageManifest {
    /// OCI schema version (always 2).
    pub schema_version: u32,

    /// Media type of this manifest.
    /// e.g. "application/vnd.oci.image.manifest.v1+json"
    pub media_type: String,

    /// Digest of the image configuration blob.
    pub config: LayerDescriptor,

    /// Ordered list of layer descriptors composing this image.
    pub layers: Vec<LayerDescriptor>,

    /// Optional annotations (OCI spec).
    pub annotations: BTreeMap<String, String>,

    /// Pickle-specific metadata (not part of OCI spec, stored alongside).
    pub pickle_meta: ManifestMetadata,
}

/// Describes a single content-addressed blob (layer or config).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerDescriptor {
    /// Media type of the blob.
    /// e.g. "application/vnd.oci.image.layer.v1.tar+gzip"
    pub media_type: String,

    /// Content-addressable digest.
    pub digest: Digest,

    /// Size in bytes.
    pub size: u64,

    /// Optional annotations.
    pub annotations: BTreeMap<String, String>,
}

/// Pickle-internal metadata attached to each manifest in Raft.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestMetadata {
    /// Repository name (e.g. "api", "frontend").
    pub repository: String,

    /// Tags pointing to this manifest.
    pub tags: BTreeSet<String>,

    /// When the manifest was first pushed.
    pub created_at: SystemTime,

    /// Node that originally received the push.
    pub pushed_by: NodeId,

    /// Signature status.
    pub signature: Option<ImageSignature>,

    /// Total uncompressed size of all layers (for display / quota).
    pub total_size: u64,
}

/// Tracks which nodes hold a given layer and its replication health.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerLocation {
    /// The layer digest this location record describes.
    pub digest: Digest,

    /// Set of node IDs currently holding a verified copy of this layer.
    pub holders: BTreeSet<NodeId>,

    /// Last time this location record was updated.
    pub last_updated: SystemTime,
}

/// Tracks the replication state of an image across the cluster.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplicationState {
    /// Manifest digest this state tracks.
    pub manifest_digest: Digest,

    /// Per-layer replication status.
    pub layer_replicas: BTreeMap<Digest, LayerReplicationStatus>,

    /// Overall replication health.
    pub health: ReplicationHealth,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerReplicationStatus {
    /// Desired replica count (from [images] redundancy).
    pub desired: u32,

    /// Current verified replica count.
    pub actual: u32,

    /// Nodes holding this layer.
    pub holders: BTreeSet<NodeId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ReplicationHealth {
    /// All layers meet the desired redundancy level.
    Healthy,
    /// Some layers are under-replicated but at least 1 copy exists.
    UnderReplicated { layers: Vec<Digest> },
    /// At least one layer has zero known copies (image is lost).
    Lost { layers: Vec<Digest> },
}

/// Per-node garbage collection policy and state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GcPolicy {
    /// Maximum number of tags to retain per repository.
    pub retain_tags: u32,

    /// Number of days to retain unreferenced images.
    pub retain_days: u32,

    /// Maximum total storage for the Pickle store on this node.
    pub max_storage: u64,

    /// Set of manifest digests currently referenced by running deployments.
    /// Populated from Raft state before each GC run.
    pub active_refs: BTreeSet<Digest>,
}

/// State maintained during a GC sweep on a single node.
#[derive(Clone, Debug)]
pub struct GcSweepState {
    /// Layers identified as candidates for deletion.
    pub candidates: Vec<GcCandidate>,

    /// Layers that passed all safety checks and were actually deleted.
    pub deleted: Vec<Digest>,

    /// Layers that were spared (sole copy or active reference).
    pub spared: Vec<(Digest, SpareReason)>,
}

#[derive(Clone, Debug)]
pub struct GcCandidate {
    pub digest: Digest,
    pub size: u64,
    pub last_referenced: SystemTime,
    pub reference_count: u32,
}

#[derive(Clone, Debug)]
pub enum SpareReason {
    /// This node is the only known holder of the layer.
    SoleCopy,
    /// Layer is referenced by an active manifest.
    ActiveReference { manifest: Digest },
    /// Layer is within the retention window.
    WithinRetention,
}

/// An image signature in Pickle's own format (not cosign's).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageSignature {
    /// The signing method.
    pub method: SigningMethod,

    /// Base64-encoded signature payload.
    pub signature: String,

    /// The certificate or public key used to verify.
    pub verification_material: VerificationMaterial,

    /// When the signature was created.
    pub signed_at: SystemTime,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SigningMethod {
    /// Keyless signing using the build node's persistent build-signer
    /// identity (a Workload-CA leaf, `spiffe://…/job/build-signer`).
    /// `issuer`/`identity` are descriptive labels recorded on the
    /// signature, not a live OIDC issuance path.
    Keyless {
        issuer: String,           // descriptive label
        identity: String,         // e.g. "spiffe://prod/ns/default/job/build-signer"
    },
    /// External key-based signing (`relish sign` with a pre-registered
    /// public key; Reliaburger's format, not cosign's).
    ExternalKey {
        key_id: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum VerificationMaterial {
    /// Certificate chain for keyless signatures: the build-signer leaf
    /// plus the cluster's Workload CA, verified back to the cluster root
    /// CA (no Fulcio involved).
    CertificateChain(Vec<Vec<u8>>),
    /// Public key bytes (for external key signing).
    PublicKey(Vec<u8>),
}

/// Configuration for an external registry used for pull-through caching.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalRegistry {
    /// Registry hostname (e.g. "ghcr.io", "docker.io").
    pub host: String,

    /// Username for authentication (optional for public registries).
    pub username: Option<String>,

    /// Name of an environment variable holding the password/token.
    /// Resolved once at startup, not an age-encrypted cluster secret
    /// (see Section 8.3). Unset means anonymous access.
    pub password_secret: Option<String>,
}

/// A request to replicate a set of layers to a peer node.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReplicationRequest {
    /// The manifest this replication is for (informational).
    pub manifest_digest: Digest,

    /// Layers to replicate.
    pub layers: Vec<LayerDescriptor>,

    /// Target node.
    pub target: NodeId,

    /// Whether to wait for completion (sync push) or fire-and-forget (async).
    pub synchronous: bool,
}

/// Outcome of a replication attempt.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ReplicationResult {
    Success {
        target: NodeId,
        layers_transferred: u32,
        bytes_transferred: u64,
        duration: Duration,
    },
    PartialFailure {
        target: NodeId,
        succeeded: Vec<Digest>,
        failed: Vec<(Digest, String)>,
    },
    Failure {
        target: NodeId,
        reason: String,
    },
}
```

### 4.2 Raft State Machine Entries

> **Original sketch; `PickleRaftCommand` is not in the tree.** The shipped commands are variants of `RaftRequest` in `src/council/types.rs`: `ManifestCommit`, `UpdateLayerLocations`, `GcReport`, `DeleteTag`, `AttachSignature`, `ConfirmImageCopy` and `ExpireManifest`.

```rust
/// Commands proposed to the Raft state machine for Pickle operations.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PickleRaftCommand {
    /// Commit a new manifest (after push + replication).
    ManifestCommit {
        repository: String,
        tag: String,
        digest: Digest,
        manifest: ImageManifest,
        initial_holders: BTreeSet<NodeId>,
    },

    /// Update the peer location map for a layer.
    UpdateLayerLocations {
        digest: Digest,
        added: BTreeSet<NodeId>,
        removed: BTreeSet<NodeId>,
    },

    /// Record that a node has completed GC and removed layers.
    GcReport {
        node: NodeId,
        removed_layers: Vec<Digest>,
    },

    /// Attach a signature to an existing manifest.
    AttachSignature {
        manifest_digest: Digest,
        signature: ImageSignature,
    },

    /// Delete a tag. The manifest stays, untagged, until it expires.
    DeleteTag {
        repository: String,
        tag: String,
        deleted_at_unix_ms: u64, // stamped by the leader
    },

    /// Remove a manifest untagged for `gc_retain_days` (§5.5). Rechecked at
    /// apply: still untagged since `untagged_at_unix_ms`, not pinned.
    ExpireManifest {
        repository: String,
        digest: Digest,
        untagged_at_unix_ms: u64,
    },
}
```

The shipped variants live in `RaftRequest` (`src/council/types.rs`); the
catalogue they mutate is `ManifestCatalog` (`src/pickle/types.rs`), which
also carries `untagged_at: BTreeMap<"repository@digest", u64>`.

### 4.3 On-Disk Layout

The layout below reflects what Bun actually writes. Blobs (layers, config
blobs, and manifests alike) live under the images root; the tag/manifest index
is a single JSON file in the data directory, mirroring the authoritative Raft
catalogue. There is no on-disk `manifests/` symlink tree and no embedded KV
database in the Pickle store.

```
<images root>/                       # e.g. /var/lib/reliaburger/images
└── blobs/
    └── sha256/
        ├── <digest_hex>/
        │   └── data                 # blob content: layer, config, or manifest bytes
        └── .../

<tmp upload dir>/                     # in-progress chunked uploads (atomic rename on completion)

<data dir>/
└── pickle-catalog.json              # local mirror of the Raft manifest/tag catalogue
```

Pull-through cache entries are not a separate on-disk namespace: an upstream
image is committed like any other push, under a `cache/<host>/<repo>`
repository name in the same blob store and catalogue.

---

## 5. Operations

### 5.1 OCI Push

Pickle implements the OCI Distribution Spec push flow:

1. **Initiate upload session.** Client calls `POST /v2/<name>/blobs/uploads/` to start a chunked upload. Bun returns an upload UUID and a `Location` header.

2. **Upload layer chunks.** Client sends `PATCH /v2/<name>/blobs/uploads/<uuid>` with chunk data. Bun streams chunks to `tmp/upload-<uuid>/data`, tracking byte offsets. A chunk with a `Content-Range` must start at the upload's current size, or it gets 416 (§11.6).

3. **Complete layer upload.** Client calls `PUT /v2/<name>/blobs/uploads/<uuid>?digest=sha256:...`. Bun:
   - Computes SHA-256 of the received data.
   - Verifies it matches the client-provided digest.
   - Atomic-renames from `tmp/` to `blobs/sha256/<digest>/data`.
   - Returns `201 Created` with `Docker-Content-Digest` header.

4. **Push manifest.** Client calls `PUT /v2/<name>/manifests/<reference>` with the manifest JSON. Bun:
   - Validates the manifest (media type, all referenced layers exist locally).
   - Stores the manifest blob locally.

5. **Raft commit.** Propose the catalogue entry (manifest, tag, initial holder = receiving node) to the Raft state machine.

6. **Return to client.** `201 Created` with `oci-replication: pending` when the Raft proposal committed, or `503 Service Unavailable` when cluster acceptance is unconfirmed. The receiving node never waits on peers.

7. **Background replication.** The leader-only heal loop later replicates layers to peers until the configured redundancy is met (see §3.2). This is not part of the push response.

```
Sequence (push, redundancy=2):

Client          Node A (receiver)                         Raft
  │                  │                                       │
  ├─POST uploads/───►│                                       │
  │◄──upload UUID────┤                                       │
  ├─PATCH chunks────►│                                       │
  ├─PUT  digest─────►│                                       │
  ├─PUT  manifest───►│                                       │
  │                  ├──commit catalogue entry──────────────►│
  │                  │◄──────────────────────────────commit──┤
  │◄─201, oci-replication: pending─┤                         │

Later, independently:

Leader heal loop (≈60s)  ──POST /v2/<name>/replicas/<digest>──►  target node
target node              ──GET missing blobs──►  a live holder (never via the leader)
target node              ──ConfirmImageCopy──►  Raft
```

### 5.2 OCI Pull

Pickle implements the OCI Distribution Spec pull flow:

1. **Resolve tag.** Client calls `GET /v2/<name>/manifests/<reference>`. Bun resolves the tag to a manifest digest from its local cache (refreshed from Raft state).

2. **Return manifest.** The manifest JSON is returned with `Docker-Content-Digest` header.

3. **Pull layers.** For each layer in the manifest, client calls `GET /v2/<name>/blobs/<digest>`. Bun:
   - **Local hit:** Stream directly from local blob store.
   - **Local miss:** Look up `PeerLocation` for this digest from Raft-synchronised state. Select the best source (closest, least loaded). Fetch the layer from the peer via HTTP streaming, store locally, and stream to the client simultaneously (tee).

### 5.3 Parallel Multi-Source Downloads

When a node needs to pull an image it doesn't have, it exploits the content-addressed nature of OCI layers to download from multiple peers concurrently:

```rust
/// Downloads all layers for a manifest in parallel from the best available peers.
async fn parallel_pull(
    manifest: &ImageManifest,
    locations: &HashMap<Digest, PeerLocation>,
    local_store: &BlobStore,
) -> Result<(), PullError> {
    let mut tasks = Vec::new();

    for layer in &manifest.layers {
        if local_store.has(&layer.digest).await? {
            continue; // already cached
        }

        let peers = locations.get(&layer.digest)
            .ok_or(PullError::NoKnownSource(layer.digest.clone()))?;

        // Select best peer: prefer closest (same rack > same zone > any),
        // then least loaded, then random tiebreak.
        let source = select_best_peer(&peers.holders).await?;

        let digest = layer.digest.clone();
        let store = local_store.clone();
        tasks.push(tokio::spawn(async move {
            fetch_layer_from_peer(&digest, &source, &store).await
        }));
    }

    // Await all downloads concurrently.
    for task in tasks {
        task.await??;
    }

    Ok(())
}
```

For very large layers, a single layer can be split into range requests served by multiple peers simultaneously (similar to HTTP range requests in download accelerators). The content-addressed digest verifies integrity of the reassembled layer.

As images fan out during a deployment, each node that completes a download becomes a new source. The first few nodes pull from the original holders, but subsequent nodes pull from peers that already have the layers. This creates exponential fan-out:

```
Time T0: Nodes [1, 5, 9] have layers (original push + 2 replicas)
Time T1: Nodes [2, 3, 4] pull in parallel from [1, 5, 9]
         → 6 nodes now have layers
Time T2: Nodes [6, 7, 8, 10, 11, 12] pull from any of the 6 holders
         → 12 nodes now have layers
...exponential fan-out continues
```

### 5.4 Pull-Through Cache for External Registries

When an image reference includes a registry hostname (e.g., `docker.io/redis:7-alpine`), Pickle operates as a pull-through cache:

1. **First request.** Bun checks the local store and the cluster peer location map. On a cluster-wide miss:
   - Authenticate to the external registry using credentials from `[images] external_registries` (the `password_secret` names an environment variable resolved once at startup — see §8.3).
   - Pull the manifest and layers from the upstream registry. Each layer
     streams into an upload file while it's hashed and is published only once
     its digest and size match, so no layer is ever held in memory. The
     manifest's layer sizes are checked against `max_storage` first, and an
     image that can't fit is refused before any layer is requested. A layer
     attempt fails only when no bytes arrive for 60 s; a retry asks for the
     rest with a `Range` request (starting over when the registry sends the
     whole blob). All attempts together get six minutes, or the time the
     layer takes at 64 KiB/s if that's longer. Bun's direct pull does the
     same (`grill::oci_pull::pull_layer_to_store`).
   - The runtime keeps a pinned image's index, platform manifest and config
     as pin metadata after it unpacks the image, as a direct pull does, so the
     next start of that pin resolves locally, without the catalogue read that
     needs the council leader (#2421).
   - Fills of one image are serialised by a lock per cached repository and
     tag (or platform digest); fills of different images run side by side.
   - Store locally and commit the manifest to Raft (same as a regular push); the heal loop replicates to peers afterwards.

2. **Subsequent requests.** Other nodes resolve the image from Raft state and pull layers from peers. The upstream registry is never contacted again until the cached manifest expires or is explicitly refreshed.

3. **Digest mirrors.** `[images] mirrors` maps an upstream host to a mirror
   (`{ "public.ecr.aws" = "mirror.internal:5000" }`). For a digest-pinned
   reference, the pull-through cache and Bun's direct pull read from the mirror
   first and fall back to the upstream on any failure. The digest chain is
   verified either way, so the mirror is untrusted. Tag references always go to
   their own registry, because a mirror could answer a mutable tag with a
   different image. Loopback mirrors use plain HTTP.

4. **Tag re-resolution.** For mutable tags (e.g., `redis:7-alpine`), Pickle re-checks the upstream registry lazily: there's no background task. When a pull hits a cached tag older than `[images] cache_recheck_secs` (default 3600), Pickle asks upstream for the tag's digest; if it has changed, the new manifest and any new layers are pulled and cached. If upstream can't be reached, the stale copy is served. Since F03 U1 this matters less: an apply binds each tag to a digest (`redis:7-alpine@sha256:…`), so pulls ask for the digest and a moved tag changes nothing until the next apply. A fresh fill of a bound reference also records the image under the tag it carries, so an apply while upstream is down can bind the tag from the cache.

5. **Binding at apply.** The node that handles `POST /v1/apply` (the leader, on a cluster), the GitOps runner, and a standalone node's apply resolve each tag through `pickle::binding::ImageBinder`: Pickle's catalogue for a Pickle image, otherwise a manifest `HEAD` upstream (20 s), otherwise the cached tag. With none of those the apply fails rather than store an unbound tag. A reference that already carries a digest is left alone, which is why a rollback restores the digest that ran. Bun attaches a binder only when its runtime pulls images. ProcessGrill pulls none: it refuses image apps (#914), so there's nothing to bind.
   Once bound, each distinct image's layer media types are checked (#2528): from the catalogue when it holds the image, otherwise from the platform manifest upstream (20 s). A layer that isn't a plain, gzip or zstd tar fails the apply with the type named, before anything is scheduled; a registry that doesn't answer leaves the refusal to the pull.

```rust
/// Pull-through cache resolution for an external image reference.
async fn resolve_external(
    registry: &str,
    repository: &str,
    reference: &str,
    config: &ExternalRegistriesConfig,
    raft_state: &RaftState,
    local_store: &BlobStore,
) -> Result<ImageManifest, PullError> {
    // Check if we have a cached manifest in Raft.
    if let Some(cached) = raft_state.get_external_manifest(registry, repository, reference).await? {
        if !cached.is_stale() {
            return Ok(cached.manifest);
        }
    }

    // Authenticate to external registry.
    let creds = config.credentials_for(registry)?;
    let client = OciRegistryClient::new(registry, creds).await?;

    // Pull manifest from upstream.
    let manifest = client.pull_manifest(repository, reference).await?;

    // Pull any layers we don't have cluster-wide.
    for layer in &manifest.layers {
        if !raft_state.layer_exists(&layer.digest).await? {
            let blob = client.pull_blob(repository, &layer.digest).await?;
            local_store.store(&layer.digest, blob).await?;
        }
    }

    // Replicate and commit (same as regular push).
    replicate_and_commit(&manifest, local_store, raft_state).await?;

    Ok(manifest)
}
```

### 5.5 Expiry and Garbage Collection

Pickle splits cleanup in two. **Expiry** decides that an *image* is gone and removes its manifest from the Raft catalogue. **Garbage collection** reclaims *blobs* nothing references any more. GC never decides an image is gone; it only follows expiry.

**Untagging.** Pushing a tag that already points somewhere moves it, and the manifest it left loses that tag. `DELETE /v2/<name>/manifests/<tag>` (or `relish images delete repo:tag`) removes a tag outright; it needs the same repository write scope as a push. Either way, when a manifest loses its last real tag the catalogue records `untagged_at` for it, keyed `repository@digest`. The time comes from the Raft entry: the new push's `pushed_at` for a tag move, the leader's clock (stamped when the deletion becomes a Raft request) for a deletion. No replica ever reads its own clock while applying. A manifest pushed by digest only (a multi-platform image's platform manifests are) counts as untagged from the moment it arrives. An untagged manifest stays in the catalogue and stays pullable by digest. Deleting by digest answers `405 UNSUPPORTED`.

**Tag retention.** Untagged images expire, but a CI system that tags every build `app:<git sha>` never untags anything, so without retention the catalogue only grows (#2427). On every GC tick, before expiry, the council leader lists each repository's real tags (not digest pushes) by when each was last pushed (`TagRecord::tagged_at_unix_ms`, the pushing entry's time, not the image's), keeps the newest `[images] keep_tags` (50 by default; 0 turns retention off) and proposes `PruneTag { repository, tag, tagged_at_unix_ms, keep, pruned_at_unix_ms }` for each older one, oldest first. A tag something pins is never planned, and doesn't take one of the newest N places: one an app, init container, sidecar, rollback target, job or task array names (with or without a registry host, `latest` when the reference has no tag), one whose image or any blob it references an app or job pins by digest, or an active upgrade (paused included) distributes as a binary, and on the leader one an instance on the leader runs. The state machine rechecks at apply time and refuses when the tag is gone or was pushed again (its `tagged_at` differs), something pins it now, or fewer than `keep` of its repository's tags are newer than it. An accepted `PruneTag` untags exactly as a deletion does, with `pruned_at_unix_ms` as the untagging time, so the image stays pullable by digest and expires `gc_retain_days` later. A standalone node applies the same rule to its own catalogue (#2539).

**Expiry.** On every GC tick the council leader lists manifests untagged for at least `gc_retain_days` and proposes `ExpireManifest { repository, digest, untagged_at_unix_ms }` for each. The state machine rechecks at apply time and refuses (`Refused`) when:

- the manifest is gone, or tagged again;
- its `untagged_at` differs from the one the leader planned with (it was tagged and untagged again since);
- an app or job in desired state pins it (`repo:tag@sha256:…`: app and init-container images, job definitions, task-array templates), directly or through a pinned multi-platform index;
- it's a platform of a multi-platform index still in the catalogue.

An accepted expiry removes the manifest and drops the holder records of every blob no other manifest references. That last step matters: the GC arbiter never approves deleting a blob's last advertised holder, so without it one copy of every expired blob would live forever. A standalone node applies the same rule to its own catalogue, counting the images its instances run as pinned. On a cluster the rollback targets in each app's rollout record (the last ten specs that rolled out everywhere, #692) count as pinned too, so `relish rollback` can always pull them.

**GC (per node, two-phase).**

```
[1] Nominate: walk the local blob store. Skip blobs that a manifest protects:
    tagged, running here (an instance's pinned digest), or untagged for less
    than gc_retain_days. Skip untracked blobs younger than the orphan grace
    (an hour: an upload mid-push), and the binaries of an active rolling
    upgrade, however old (#2419). Skip blobs this node holds alone.
    Council members nominate against the Raft catalogue; a worker, whose
    local view only knows its own pushes, nominates freely.

[2] Arbitrate: propose GcReport { node_id, deleted_layers } through Raft.
    The state machine refuses every digest any catalogued manifest still
    references, and approves a tracked blob only while another node also
    holds it, removing this node from its holder set. Untracked blobs are
    approved as orphans, except the binaries of `active_upgrade` (the
    `reliaburger-bun` blobs nodes fetch when their turn comes), which are
    struck from the report while the upgrade is active, paused included.
    Completing or aborting the upgrade clears the pin.

[3] Delete only the approved blobs, re-checking each against the live
    reference set first (a push may have re-referenced one since).
```

**Sole-copy protection** lives in the arbiter, serialised through Raft: two nodes racing to delete the last two copies of a blob can't both win.

### 5.6 Image Signing

Pickle's own signatures (keyless build signing and `relish sign`) use
Reliaburger's format: an ECDSA P-256 signature over the manifest digest
string, kept in the Raft catalogue. That is **not** compatible with
Sigstore/cosign: `cosign verify` can't check these signatures, and cosign's
signatures aren't read as Pickle signatures. Upstream images are the other way
round: Pickle can't sign them, so it reads the cosign signatures their
publishers made (see "Upstream images: cosign `.sig` signatures" below).

**Keyless signing (build jobs):**

When `relish build` pushes an image (§5.8.1), the signing flow is:

```
[1] The build runner uploads the OCI layout to Pickle with the service token.

[2] The build runner signs what it uploaded.

[3] The node uses a persistent, per-namespace build-signer identity
    (`spiffe://<cluster>/ns/<namespace>/job/build-signer`), a leaf
    certificate the council mints once from the cluster's Workload CA
    and Bun caches — not a fresh ephemeral CSR per build.

[4] Bun signs the image manifest digest with the build-signer's
    ECDSA P-256 private key (Reliaburger's format: the message is
    the digest string, not a cosign payload).

[5] The signature plus the certificate chain (build-signer leaf +
    Workload CA) are attached to the manifest in the Raft catalogue via
    the AttachSignature command. Signatures are stored in the catalogue,
    not as OCI referrer artifacts.

[6] Verification checks the signature against the digest and validates
    the certificate chain back to the cluster's root CA (and against the
    CRL, so a revoked signer fails closed).
```

Only the council leader can do steps 3 to 5: minting the signer's certificate reads the CA through a linearised read, and `AttachSignature` is a Raft write. A build runs on whichever node has Buildah, so a runner that isn't the leader sends `POST /v1/build/sign` (`{build_id, namespace, digests}`, system principal) to the leader, which checks that the build is tracked and still running, provisions its own cached signer for the namespace and attaches the signatures. A request a follower already forwarded carries `x-reliaburger-forwarded-sign` and is refused rather than forwarded again (#331).

There is no Fulcio-style ephemeral-key/OIDC exchange and no external signing key to manage: the build-signer is tied to the cluster's own Workload CA, so the trust policy accepts it by construction. Because the identity is persistent, `issuer` and `identity` on the signature are descriptive labels, not a live OIDC issuance path.

**External key signing:**

For images pushed from external CI systems, signed with an operator-held
key (not cosign: the signed message is the digest string, not cosign's
simple-signing payload, and signatures live in the Raft catalogue rather
than as OCI referrer artifacts):

```
[1] Operator creates a key once and lists its public half on every node:
    relish sign keygen --out ci-signing.pem
    [images.trust_policy]
    keys = ["<base64 uncompressed ECDSA P-256 public key>"]

[2] After each push, relish resolves the tag to its manifest digest via
    GET /v1/images and signs the digest locally:
    relish sign mycluster:5050/myapp:v1.4.2 --key ci-signing.pem

[3] relish POSTs {digest, public_key, signature} to /v1/identity/sign
    (unscoped Admin). The agent checks the signature verifies under that
    public key and writes AttachSignature; the state machine refuses a
    digest the catalogue doesn't hold. The private key never leaves the
    operator's machine.

[4] At deploy, the gate verifies the signature and checks the public key
    is in the node's trust_policy.keys, then pins the deploy to the
    verified digest.
```

Trust lives in node config rather than in the API on purpose: an Admin API
token can attach a signature, but only a key listed in each node's config
file makes it count. See Sesame §5.10.

**Upstream images: cosign `.sig` signatures (F03 U3, #361):**

`src/pickle/cosign.rs` verifies key-based cosign signatures in cosign's
classic layout. For an image bound to `repo@sha256:<hex>`:

```
[1] Fetch the manifest at tag sha256-<hex>.sig in the same repository,
    through the pull-through cache when it's on
    (ClusterSource::cosign_signature caches it under cache/<host>/<repo>
    like any tag), straight from the registry otherwise
    (cosign::fetch_signature). No tag means no signature.

[2] For each layer of type application/vnd.dev.cosign.simplesigning.v1+json
    that carries a dev.cosignproject.cosign/signature annotation: fetch
    the payload blob and check it hashes to the layer digest.

[3] Verify the annotation (base64 DER ECDSA P-256 / SHA-256) over the
    payload's exact bytes against each trusted key (cosign.pub PEM,
    SubjectPublicKeyInfo). Only then parse the payload, and require
    critical.type == "cosign container image signature" and
    critical.image.docker-manifest-digest == the bound digest.

[4] Accept when any payload passes under any key. Otherwise refuse,
    listing why each payload failed.
```

The verifier uses `ring`, as Pickle's own signing does. Planned for a later
release ([#619](https://github.com/reliaburger/reliaburger/issues/619), F03c):
keyless cosign signatures (Fulcio certificates, Rekor proofs), which need
Sigstore's trust roots; and the Sigstore bundle stored as an OCI referrer, which cosign 3
writes by default (sign with `--new-bundle-format=false` for the classic
layout). A survey of public images on 4 October 2026 found `.sig` tags on
Chainguard, distroless, cosign's and Flux's images, all keyless, no cosign
referrers on any of them, and no cosign signatures on Docker Hub library
images or `quay.io/prometheus`. The per-repository upstream rules that decide
when a signature is required (`require_signatures`, `cosign_keys`) come with
F03 U2; until they're wired in, upstream images are not signature-checked.

**Enforcement:**

When `require_signatures = true`:

- Unsigned images are accepted into Pickle (pushes don't fail).
- Unsigned images remain **unschedulable** -- Meat refuses to place them.
- `relish inspect <image>` shows signature status.

```bash
$ relish inspect api:v1.4.3
Repository:  api
Tag:         v1.4.3
Digest:      sha256:abc123...
Signed:      yes (keyless, identity: spiffe://prod/ns/default/job/build-api)
Replicas:    3/3 nodes
```

### 5.7 Proactive Distribution

> **Status: planned — not yet implemented.** The `pre_pull` config key and the
> pre-pull loop below are a design sketch. No proactive pre-pull runs today;
> nodes fetch an image's layers when the scheduler places a workload that needs
> them (§3.3). The following is the intended shape, not shipped code.

Nodes could optionally pre-pull images that appear in cluster registry announcements, even before being scheduled to run them:

```rust
/// Pre-pull handler: listens for new manifest commits in Raft
/// and proactively fetches layers if pre_pull is enabled.
async fn pre_pull_loop(
    raft_watcher: &mut RaftWatcher,
    config: &PickleConfig,
    local_store: &BlobStore,
) {
    if !config.pre_pull {
        return;
    }

    while let Some(event) = raft_watcher.next_manifest_commit().await {
        // Don't pre-pull if we're low on storage.
        if local_store.available_space().await < config.pre_pull_min_free {
            continue;
        }

        // Background fetch — do not block the event loop.
        let store = local_store.clone();
        tokio::spawn(async move {
            if let Err(e) = parallel_pull(&event.manifest, &event.locations, &store).await {
                tracing::warn!(repo=%event.repository, tag=%event.tag, err=%e,
                    "pre-pull failed, will retry on actual schedule");
            }
        });
    }
}
```

By the time Meat schedules a new replica on a node, the image may already be cached, reducing scheduling-to-running latency to near zero.

### 5.8 Build Job Integration

Builds reach Pickle through `relish build` (§5.8.1). One rule from the original design survives:

1. **`pickle://` URI scheme.** Builds reference the Pickle registry using `pickle://` URIs (e.g., `pickle://api:v1.4.3`). Bun translates this to the local Pickle registry endpoint. A `[build.*]` that declares a `namespace` must name a repository in it (`pickle://<namespace>/api:v1.4.3`); see the registry authorisation section above.

#### 5.8.1 `relish build` as shipped

The shipped path is `relish build` (`[build.*]` sections), not the socket in §5.8.2. The CLI uploads the context tarball to Pickle as a bare blob, and a node with Buildah builds it (`src/bun/build_runner.rs`).

`spec.context` in `POST /v1/build` is the client's path, and no node reads it (#3439). The client checks that it's a directory holding the Dockerfile before it uploads (`pickle::build::check_context`, for every section first). The node checks the destination, that `spec.dockerfile` stays inside the context, and `context_digest`, and answers 400 if one is wrong (`pickle::build::validate_build`). Config validation doesn't look for the context either: the node that takes an apply runs it, and so does every council member when the file also has jobs, and each would answer for its own disk. (It used to. That members could have disagreed about such a file is from reading the code; it was never reproduced.) A Dockerfile missing from the archive fails the build once it's unpacked.

The steps:

0. **Choose the platforms** (`src/bun/api/build_platforms.rs`, #3376), on the node that takes `POST /v1/build` and before it builds or delegates. A spec that names any keeps them. Otherwise the node collects every member's `runtime.architecture` from `/v1/capabilities` (the collection behind `GET /v1/capabilities/cluster`, 5 s for all of them) and builds for those. Members are the live ones, the ones the roster remembers as down, and the council's seats, less any retired. If one of them is down, silent or of an architecture no build targets, and the rest are all alike, the build covers `linux/amd64` and `linux/arm64`. The answer carries `platforms`, `platforms_from` (`config`, `cluster`, `fallback`) and `platforms_reason` beside `build_id`. The builder is always sent an explicit list.
1. **Build and export** under a node-wide build lock, on Buildah storage the node owns (`--root <storage.data>/buildah/root`, `--runroot <storage.data>/buildah/run`). One platform: `buildah bud -t`, then `buildah push … oci:<dir>:<tag>`. Several: `buildah bud --manifest`, then `buildah manifest push --all … oci:<dir>:<tag>`. Plain `buildah push` of a manifest list exports only the builder's own platform.
2. **Prune**, still under the lock and whatever the outcome: `buildah rm --all`, `buildah manifest rm` (or `rmi --force`) of the build's own tag, `buildah rmi --prune`. Named base images stay cached; if the storage root is still over `[images] build_cache_max_bytes` (default 100 GiB, 2 GiB on quickstart nodes, 0 keeps nothing), `buildah rmi --all --force`. Failures are logged, never fatal. The lock is what makes `rm --all` safe: builds on one node run one at a time.
3. **Check platforms.** First drop any variant an index entry's architecture doesn't have (`pickle::build::drop_foreign_platform_variants`): Buildah 1.33 on arm64 copies the `FROM --platform=$BUILDPLATFORM` stage's `v8` onto every platform, so its index says `linux/amd64/v8`, which `relish images` would show and an amd64 Docker or containerd client wouldn't match. The index is rewritten in the layout (new digest); the platform manifests, and so their digests and signatures, are untouched. Then a multi-platform build whose layout lacks a requested `os/arch` fails (`BuildError::MissingPlatforms`). A build for one platform exports no index, so its image config's `architecture` is checked instead, by the rule the nodes use (`grill::image::architecture_runs_on`); a config that declares none passes. Buildah declares the platform it was asked for, so neither check catches a last stage pinned to another one.
4. **Upload** (`pickle::build::upload_oci_layout`) with the service-token bearer: every blob, then each platform manifest `PUT` by digest, then the top manifest `PUT` by tag. Platform manifests become catalogue entries in the same repository, so a node can resolve them by digest and GC pins their layers. When Pickle accepts an index it records each entry's platform in the catalogue (`LayerDescriptor::platform`, optional), so `relish images` can show one row per image with its platforms without reading the index blob. An index entry that names no platform (OCI makes it optional) lists as `unknown`. The field changes both the catalogue Raft stores and the listings nodes exchange, so it moved `compatibility::CURRENT` to protocol 28, state 47.
5. **Sign** the top manifest and every platform manifest with the namespace's build signer (§5.6). Deploys verify the tag's manifest (the index) and pin its digest; the index names each platform manifest by digest, so its signature covers the pulled platform. Signing the platform manifests as well makes a reference pinned to one platform's digest verify too. Under `require_signatures`, a signing failure fails the build.

**Who builds.** The node that takes `POST /v1/build` builds if it has Buildah. Otherwise it makes one collection of `/v1/capabilities`, as in step 0, and reads both the architectures and each node's `buildah` from it (`build_platforms::ask_nodes`, #3442). It hands the build to the first live member that said `true`, and to the next if that one fails. State reports carry `has_buildah` too, but they reach only the leader, so a build doesn't use them. `buildah` is `null` when `buildah --version` took over 3 s, and a node keeps its answer for 15 s (`CAPABILITY_TTL_MILLIS`), so asking often doesn't start a process each time. The node that takes the build gives its own Buildah 20 s (`BUILD_REQUEST_PROBE_TIMEOUT`), since only someone who asked for a build waits for it, and so does the node a build is handed to. A Buildah that stays silent that long is not treated as absent: the node still asks the others. If nobody can build, the answer is a 503: `no builder available: no node in this cluster has Buildah on its PATH`, or, if some node is down, didn't answer or said `null`, `no node that answered has Buildah on its PATH, and node-3 didn't answer`, or, if the node's own Buildah stayed silent, `Buildah on this node didn't answer within 20 s, and no other node that answered has it. Try again`.

Build steps that use the network get Buildah's netavark bridge (`podman0`, `10.88.0.0/16`) and its own iptables-nft rules. These coexist with Reliaburger's tables: the perimeter firewall uses its own `reliaburger_fw` tables with an `accept`-policy `input` hook, container NAT masquerades `10.0.0.0/8` (covering Buildah's range), and every Reliaburger container has a `/32` route, so a node whose container subnet falls inside `10.88.0.0/16` still routes correctly.

#### 5.8.2 Deferred design: scoped build socket

> **Status: planned, not implemented.** No job field named `build`, `build_push_to`, `source` or `trigger` is parsed: `relish apply` refuses the job below with `unknown field build`, and nothing mounts a registry socket into any container. Registry write access today is §8.1.

The original design gave build jobs a scoped socket instead of the registry API:

2. **Scoped Unix socket.** When a job has `build = true`, Bun mounts a Unix socket into the job container that provides write access to the local Pickle registry. This socket:
   - Is scoped to the repositories listed in `build_push_to` (e.g., `build_push_to = ["api"]` allows pushing only to `pickle://api:*`).
   - Doesn't provide read access to other images in the registry.
   - Isn't mounted into non-build containers.

3. **Automatic signing.** When the build job pushes an image through the Unix socket, Bun automatically signs it using the job's workload identity (see Section 5.6).

```toml
[job.build-api]
image = "gcr.io/kaniko-project/executor:latest"
command = [
  "--context", "/workspace",
  "--destination", "pickle://api:v1.4.3",
  "--cache=true"
]
build = true                     # grants Pickle registry write access
build_push_to = ["api"]          # scoped: can only push to pickle://api:*
source = "git::main::services/api"
trigger = "push"
run_before = ["app.api"]
```

The Unix socket approach avoids granting the build container network access to the registry API (which would allow pushing to any repository). The socket is intercepted by Bun, which enforces the `build_push_to` scope before forwarding the request to the local Pickle store.


---

## 6. Configuration

All Pickle configuration lives in the `[images]` section of `node.toml`:

```toml
[images]
# Maximum disk space for the Pickle blob store on this node. Writes that
# would exceed it are refused with 413 (§7.4); expiry is what frees space.
max_storage = "0"   # Default: 0, unlimited. For example "50Gi" caps it.

# Target number of layer copies across the cluster, INCLUDING the pushing
# node. The leader-only heal loop replicates toward this target in the
# background; push itself does not wait. Default 2 = pusher + one peer.
redundancy = 2

# Days an untagged image is kept, counted from when it lost its last tag.
# Then it expires (§5.5) and GC reclaims its blobs. Images an app or job
# pins never expire. Default: 7
gc_retain_days = 7

# Tags each repository keeps. Every GC pass untags the ones older than the
# newest N (§5.5), unless an app, job or upgrade pins them; their images then
# expire after gc_retain_days. 0 keeps every tag. Default: 50
keep_tags = 50

# Hours between retention, expiry and GC passes. Default: 1
gc_interval_hours = 1

# External registries for pull-through caching (see the pull_through flag).
# Pickle authenticates to these when pulling external images. password_secret
# names an environment variable resolved once at startup (Section 8.3), NOT an
# age-encrypted cluster secret. Unset means anonymous access.
external_registries = [
  { host = "ghcr.io", username = "bot", password_secret = "GHCR_TOKEN" },
  { host = "docker.io", username = "myorg", password_secret = "DOCKERHUB_TOKEN" },
]

# Mirrors for digest-pinned images (§5.4). Tried first, upstream on failure.
mirrors = { "public.ecr.aws" = "mirror.internal:5000" }

# Image trust policy. Require all Pickle-hosted images to be signed before
# Meat will schedule them. Unsigned images are accepted into Pickle but
# remain unschedulable. Default: false.
[images.trust_policy]
require_signatures = false
```

> **Not shipped as config keys:** the `push_sync` toggle does not exist — there
> is no synchronous-push mode to switch off (§3.2). `pre_pull` (§5.7
> proactive distribution) is **planned — not yet implemented**, and is not
> parsed today. Retaining N tags per repository shipped as `keep_tags` (§5.5).

**Corresponding Rust config struct (original sketch):** the shipped struct is `ImagesSection` in `src/config/node.rs`, which keeps `max_storage` as a string (`"0"` by default) and adds `max_files`, the registry and build settings, mirrors and the trust policy. `PickleConfig` below was never written.

```rust
#[derive(Clone, Debug, Deserialize)]
pub struct PickleConfig {
    /// Maximum blob store size on this node.
    pub max_storage: ByteSize,

    /// Target layer copies across the cluster, including the pusher.
    #[serde(default = "default_redundancy")]
    pub redundancy: u32,

    /// Days an untagged image is kept before it expires.
    #[serde(default = "default_gc_retain_days")]
    pub gc_retain_days: u32,

    /// External registries for pull-through caching.
    #[serde(default)]
    pub external_registries: Vec<ExternalRegistry>,

    /// Image trust policy (signature requirements) — nested under
    /// `[images.trust_policy]`.
    #[serde(default)]
    pub trust_policy: TrustPolicySection,
    // Note: the shipped `ImagesSection` also carries registry_port,
    // registry_bind, p2p_concurrency, pull_through, cache_recheck_secs,
    // build_timeout_secs, max_context_bytes, build_cache_max_bytes and
    // mirrors. There is no push_sync,
    // pre_pull, or gc_retain_tags field.
}

fn default_redundancy() -> u32 { 2 }
fn default_gc_retain_days() -> u32 { 7 }
```

---

## 7. Failure Modes

Everything here counts **effective holders**: the nodes recorded as holding a blob that are live right now, meaning Alive or Suspect in gossip (plus the node doing the counting). A Suspect node may be back in a moment, so heal doesn't race to replace it. A Dead or Left node's copy can't serve a pull, so it stops counting the moment gossip says so, even though Raft still lists it until it's decommissioned.

### 7.1 Peers Unreachable at Push Time

**Scenario:** A push arrives at Node A, which stores the layers locally and commits the manifest, but no peers are currently reachable to replicate to.

**Behaviour:** The push still succeeds — replication is not on the push path. Node A stores the blobs, commits the manifest to Raft, and returns `201 Created` with `oci-replication: pending`. The image is immediately schedulable but under-replicated (only Node A holds the layers). If the Raft proposal itself fails or times out on a council member, the response is `503 Service Unavailable`; the client must retry before treating the image as accepted.

**Recovery:** The leader-only heal loop (≈ every 60 s) adds copies once peers are reachable, until `redundancy` is met. Until then the image lives on one node: losing Node A in that window loses the image (§7.3). Capability and status reporting expose the under-replicated count.

### 7.2 Under-Replicated Images

**Scenario:** A node holding one of the copies goes down permanently (e.g., hardware failure). The image's live copy count drops below `redundancy`.

**Behaviour:** As soon as gossip marks the node Dead, its copies stop counting: heal, the `under_replicated_layers` capability count and P2P source planning all use effective holders. The image stays schedulable from the survivors.

**Recovery:** The leader plans and the targets copy. Each tick (rarest first, capped at 10 manifests) the leader picks targets among live nodes without a full copy, putting itself last so it never ends up relaying and storing every image. It sends each target `POST /v2/<name>/replicas/<digest>` with the live holders as sources. The target pulls every blob it lacks straight from a holder, verifies each digest, and confirms its own copy through Raft (`ConfirmImageCopy`). Only the cluster's service principal may call the route. The leader copies only when it is itself a chosen target. Decommissioning the node (`DecommissionNode`) also removes it from every holder set for good.

### 7.3 Node Holding Sole Copy Goes Down

**Scenario:** The only nodes holding some blob of an image are gone: a node died before heal copied a fresh push, or `redundancy = 1`.

**Behaviour:** The image is **Lost**: some blob it references has no effective holder. A multi-platform image is lost when its index or any of its platforms is. The registry capability evidence carries `lost_images` (`repository:tag`, or `repository@digest` when untagged; at most 50 names) and `lost_image_count`. `relish status` prints a line naming them, `relish wtf` raises a CRITICAL `registry-lost-images` finding, and a pull or deploy fails with `image … is lost: no live node holds N of its blobs; re-push it` rather than a generic pull failure. Running instances that already unpacked the image carry on.

**Recovery:** If the node comes back, its copies count again and the image isn't lost any more. If it's gone for good, re-push the image. Nothing is lost silently.

### 7.4 Storage Cap Reached

**Scenario:** A node's blob store reaches `max_storage`.

**Behaviour:** Every write that would grow it (push chunks, peer copies, pull-through fills, runtime pulls) is refused before writing, with `413` from the registry. Pull-through fills and runtime pulls compare the manifest's layer sizes with the room left before downloading, and fail with `physical image storage quota exceeded: <image> needs N bytes, M bytes remain under [images] max_storage`. GC doesn't run "more aggressively"; it reclaims only what expiry has released.

**Recovery:** Expiry bounds growth: superseded and deleted tags leave after `gc_retain_days`, and the next GC tick frees their blobs. Lower `gc_retain_days`, delete tags you don't need, or raise `max_storage`.

The store also caps its payload files at `[images] max_files` (default 65,536), with or without a byte limit, because a byte ceiling can't bound empty uploads or tiny receipts. Each pushed blob is two files, the blob and its receipt. Hitting the cap is a separate error, `PickleError::StorageFileLimitExceeded`, also `413`, whose message names the count and the setting (#2431). The same recovery applies, or raise `max_files`.

### 7.5 GC Race Conditions

**Scenario:** Two nodes each hold one of the two copies of an unreferenced blob and both nominate it.

**Mitigation:** The Raft state machine arbitrates `GcReport`s in log order. The first is approved (another holder exists); the second is refused (it would remove the last holder).

**Scenario:** A push re-references a blob between nomination and deletion (a client `HEAD`s the blob, skips the upload, and `PUT`s a manifest that pins it).

**Mitigation:** The arbiter refuses any digest a catalogued manifest references at apply time, and the node re-checks the live reference set immediately before each physical delete. A publication that verified its blobs before a GC generation that removed them is refused as stale (`RegistryPublicationStale`) and must re-verify.

**Scenario:** A deploy pins an untagged image just as the leader plans its expiry.

**Mitigation:** `ExpireManifest` rechecks desired state at apply time, so whichever commits first wins consistently: either the deploy pins an image that still exists, or it is refused because the image already expired.

---

## 8. Security Considerations

### 8.1 Registry Write Access

Nothing reaches the registry through a socket; every write is an HTTP request to the registry port, and §1.2 decides who may make it:

- **Tokens and roles.** A push authenticates with an API token, as a bearer or (over TLS) a Basic password. It needs the `deployer` role or above; the internal service token that replication and the build runner use is accepted too.
- **Token scope.** A token made with `--apps` or `--namespaces` may write only to repositories named `<namespace>/<app>` inside its scope (`check_repository_scope`, `src/pickle/registry_auth.rs`), and a scoped token may not write a bare name at all.
- **Permission blocks.** A token with a `[permission]` block may push only where the block grants `deploy` on the repository's app; a bare name needs a cluster-wide grant (`check_repository_permission`, #2398). Reads are outside blocks.
- **Build destinations.** `relish build` uploads the source as a bare blob, and `/v1/build` checks the destination against the same scope and permission rules before a node builds. A `[build.*]` with a `namespace` must push into that namespace.
- **Build signing.** Build output is signed by the namespace's build signer (§5.6). There is deliberately no key to configure: the signer is a code-signing identity the council mints from the cluster's Workload CA, so the trust policy accepts it by construction (`src/config/node.rs` explains why).

Any container that holds a deployer token and can reach the registry port can push. There is no confinement of build containers beyond that: the socket design that would have provided it is deferred (§5.8.2).

### 8.2 Image Signing Enforcement

When `require_signatures = true`:

- **Unsigned images are accepted but undeployable.** Pushes never fail due to missing signatures, which avoids breaking CI pipelines. However, Bun refuses to deploy unsigned images (`enforce_image_signature`, before every deploy); Meat still places them. This creates a clear separation: the registry accepts all valid OCI images; the node that would run one enforces trust policy.
- **Keyless signing eliminates key management.** Build nodes sign automatically with the cluster's persistent per-namespace build-signer identity (a Workload-CA leaf). No operator-provisioned signing keys to rotate, distribute, or protect.
- **External signatures are Reliaburger's own, not cosign's.** Teams pushing from external CI sign with `relish sign` and list their public keys in each node's `trust_policy.keys`. Pickle verifies the signature over the digest string against those keys. Cosign signatures are read only for upstream images, in the classic `.sig` layout (§5.6).
- **Upstream images follow node rules.** `[[images.trust_policy.upstream]]` in `node.toml` names the registries and repositories a node runs images from (the most specific `match` wins); `upstream_default.allow = false` refuses the rest, at apply and again in Bun before every deploy (F03 U2, #361). Pickle's own images are judged by signature, not by these rules.
- **Signature verification is cached.** Once a manifest's signature is verified and recorded in Raft, subsequent scheduling decisions don't re-verify. The signature status is part of the `ManifestMetadata`.

### 8.3 Pull-Through Cache Credential Handling

Credentials for external registries come from the node's startup environment,
not from the cluster secret machinery. `password_secret` on an
`[[images.external_registries]]` entry names an **environment variable** whose
value Bun reads **once, at startup**, into memory. Registry credentials are
needed before the age/secret subsystem is up, and env-injected credentials are
the registry-auth convention, so this is a deliberate exception rather than the
age-encrypted-in-Raft path used for app secrets. An unset variable falls back to
anonymous access for that host. Credentials are:

- **Never checked into git as `ENC[AGE:...]` values.** They are not encrypted in Raft with the cluster age key; they live only in the node's environment and in Bun's memory.
- **Never exposed to workload containers.** The pull-through cache operates at the Bun agent level, not inside any container.
- **Scoped per registry.** Each external registry entry specifies credentials only for that host. A credential for `ghcr.io` can't be used to authenticate to `docker.io`.
- **Not hot-rotatable.** Because the value is resolved once at startup, changing it requires restarting Bun. There is no runtime re-read.

> **Status: partially implemented.** The env-var credential path above is what ships today. Sourcing pull-through credentials from age-encrypted cluster secrets, with rotation that takes effect without a restart, remains planned.

### 8.4 Inter-Node Layer Transfer

All layer transfers between nodes occur over the cluster's mTLS connections (Sesame node certificates). No layer data travels in plaintext. Node identity is verified by the certificate common name, preventing a rogue node from intercepting layer transfers.

### 8.5 Registry Control Traffic Needs mTLS

Every catalogue change and every authoritative read goes through the council leader. A follower or worker sends `POST /v1/registry/propose` (manifest commits, writer claims, copy confirmations, GC reports, retirements, tag deletes) and `POST /v1/registry/query` (GC generation, image list, repository view, lease owner, retirements) to the leader's API. Both endpoints require the internal service token **and** a TLS client certificate. The leader takes the proposing node's identity from that certificate's URI SAN and builds the Raft request for that node, so a node can only report its own copies and its own cleanup. The service token alone can't, because any holder of the token could then claim to be any node (#792).

So a plaintext cluster (`require_mtls = false` with no node identities, as `relish dev` and the upgrade fixture run) has no cluster registry. `RegistryForwarder::requires_mtls` is true when its transport is plaintext, and the forwarder then answers every proposal and query with `PickleError::RegistryNeedsMtls` without sending anything: "the registry needs mTLS … start the cluster with TLS (`relish init`, then `relish join` on each node)". Registry writes answer 503 with that message. The leader's own local proposals (heal, expiry) still commit, because they don't forward, but pushes, builds, catalogue reads and Pickle-resolved pulls all need a query, so they fail. Bun logs the refusal once at start-up. The 1 s lease reaper logs through `RegistryCleanupLog`, which prints a problem once, stays quiet while it repeats, and prints "registry cleanup resumed" when a pass succeeds. The capability evidence carries `needs_mtls`, `relish status` prints `registry: needs mTLS`, and `relish wtf` raises one `registry-needs-mtls` warning listing the nodes.

A standalone node (no `--cluster`) has no forwarder: it commits to its local catalogue and is unaffected.

---

## 9. Performance

### 9.1 Push Latency

Because replication is off the push path, push latency is the time to receive
and store the blobs locally plus the Raft manifest commit. It does **not**
include peer replication (which the heal loop does afterwards).

| Image size | Expected push latency | Notes |
|-----------|----------------------|-------|
| 5 MB (small app layer) | < 1s | Local store + Raft commit |
| 50 MB (typical app) | ~1s | Upload/store bandwidth to the receiving node |
| 200 MB (large app with deps) | 1-2s | Upload/store bandwidth |
| 1 GB+ (ML model, large base) | seconds | Only in chunks: see below |

Each upload request carries at most 512 MiB and must finish within 5 minutes (`MAX_REQUEST_BYTES` and `UPLOAD_TIMEOUT` in `src/pickle/api.rs`); a bigger body is refused with 413 and a slower one with 408. A layer over 512 MiB therefore has to arrive in several `PATCH` chunks, and a client that streams it in one request fails. Within those bounds, push latency is dominated by the client→receiving-node upload and local disk write. The Raft commit for the manifest is small (< 10KB) and adds negligible latency (typically < 50ms). Replicating to peers happens later, on the heal loop, and does not count against the push.

### 9.2 Fan-Out Speed

During a rolling deployment to N nodes, total image distribution time grows logarithmically with N due to peer-to-peer fan-out:

| Cluster size | Time to distribute 100MB image | Effective throughput |
|-------------|-------------------------------|---------------------|
| 3 nodes | ~3s (direct from holders) | 100 MB/s |
| 10 nodes | ~5s (2 rounds of fan-out) | 200 MB/s aggregate |
| 100 nodes | ~8s (4 rounds of fan-out) | 1.2 GB/s aggregate |
| 1000 nodes | ~12s (6 rounds of fan-out) | 8+ GB/s aggregate |

Each node that completes a download becomes a source, creating exponential fan-out. The load on any individual node is bounded (it serves at most a few concurrent transfers), while aggregate cluster throughput scales with the number of nodes.

### 9.3 Parallel Download Throughput

Per-node pull throughput depends on the number of available sources:

- **Single source:** Limited by the source node's upload bandwidth (typically 1-10 Gbps).
- **Multiple sources (common case):** Each layer is fetched from a different peer concurrently. A 200MB image with 4 layers can be pulled in the time it takes to download the single largest layer.
- **Range-split large layers: planned -- not yet implemented.** Each layer comes whole from one peer; there are no byte-range requests across peers. A single peer transfer is capped at 2 GiB (`src/pickle/pull.rs`).

### 9.4 Storage Overhead

Layer deduplication across images on the same node means that the actual disk usage is often significantly less than the sum of all image sizes. Common base layers (OS, language runtime) are stored once regardless of how many images reference them.

---

## 10. Testing Strategy

### 10.1 Push/Pull Round-Trip

```
Test: push image, verify local storage
  - Push a multi-layer image via OCI API to Node A.
  - Verify all layers exist in Node A's blob store with correct digests.
  - Verify manifest is committed to Raft.
  - Pull the image from Node A via OCI API.
  - Verify pulled manifest and layer digests match the pushed image.
  Expected: 1-2s

Test: push image, pull from different node
  - Push image to Node A (redundancy=2, replicated to B and C).
  - Pull image from Node D (which has no local copy).
  - Verify Node D downloads layers from peers (A, B, or C).
  - Verify pulled image matches pushed image (digest comparison).
  Expected: 3-5s
```

### 10.2 Replication Verification

```
Test: push returns immediately with oci-replication: pending
  - Push image to Node A (redundancy=2).
  - Verify 201 Created with header oci-replication: pending.
  - Verify the manifest is in the Raft catalogue and schedulable at once,
    with Node A as the only initial holder.

Test: heal loop reaches redundancy in the background
  - Push image to Node A with redundancy=2.
  - Run heal ticks (leader-only, ≈60s in production; driven directly in tests).
  - Verify layers appear on one additional node (2 total copies = pusher + 1).
  - Verify the Raft layer-location map reflects both holders.

Test: peers unreachable at push time does not fail the push
  - redundancy=2, take the other nodes offline.
  - Push image to the remaining node.
  - Verify push still succeeds (201, oci-replication: pending); the image is
    under-replicated but committed and schedulable.
  - Bring nodes back online, run heal ticks.
  - Verify redundancy is restored.

Test: under-replicated image auto-heals
  - Push image with redundancy=2 (holders: A, B).
  - Remove a holder from the cluster.
  - Run heal ticks.
  - Verify a surviving/new node now holds the layers and the Raft
    layer-location map is updated.
```

### 10.3 GC Safety

```
Test: GC does not collect active images
  - Push image, deploy app referencing it.
  - Trigger GC manually.
  - Verify image is not collected.

Test: GC collects unreferenced images after retention
  - Push image, do not reference it in any deployment.
  - Advance time past gc_retain_days.
  - Trigger GC.
  - Verify image layers are removed.
  - Verify Raft peer location map updated (node removed from holders).

Test: GC does not delete sole copy
  - Push image with redundancy=0 (single holder).
  - Advance time past gc_retain_days.
  - Trigger GC.
  - Verify image is NOT collected (sole copy protection).

Test: concurrent GC across nodes does not cause total loss
  - Push image with redundancy=2 (holders: A, B, C).
  - Stop all deployments referencing the image.
  - Trigger GC on all three nodes simultaneously.
  - Verify at least one copy survives (serialised GcReport processing).

Test: build job pushes to pickle:// and app deploys from it
  - Define build job with pickle://api:test destination.
  - Run build job.
  - Verify image appears in Pickle.
  - Deploy app referencing pickle://api:test.
  - Verify app starts successfully.
  Expected: ~12s
```

### 10.4 Signing Verification

```
Test: build job auto-signs image
  - Enable require_signatures = true.
  - Run `relish build` for an app in the namespace.
  - Verify image has keyless signature in Raft.
  - Verify signature identity matches build job's SPIFFE ID.
  - Deploy app — verify Meat schedules it (signed).

Test: unsigned image is unschedulable
  - Enable require_signatures = true.
  - Push image externally without a signature.
  - Attempt to deploy app referencing the image.
  - Verify Bun refuses the deploy (unsigned), naming the image.
  - Verify relish inspect shows "unsigned".

Test: external relish sign signature accepted
  - Register external public key in cluster config.
  - Sign the pushed image with relish sign and the matching private key.
  - Verify image is schedulable.

Test: upstream cosign .sig signature (src/pickle/cosign.rs,
tests/suite/pickle_cluster.rs cosign_signature_*)
  - Fixture made by real `cosign sign --key` (tests/fixtures/cosign/).
  - Verifies under its key; refuses another key, a payload for another
    digest, a payload edited after signing, a missing .sig tag.
  - Served by an in-process registry and read over the OCI protocol,
    directly and through the pull-through cache (second check: zero
    upstream requests).

Test: require_signatures=false allows all images
  - Leave require_signatures at default (false).
  - Push unsigned image.
  - Deploy app — verify Meat schedules it.
```

### 10.5 Pull-Through Cache

```
Test: external image is cached on first pull
  - Reference docker.io/redis:7-alpine in an app spec.
  - Deploy app — verify first node pulls from Docker Hub.
  - Deploy second replica on different node.
  - Verify second node pulls from peer cache (not Docker Hub).

Test: pull-through with authentication
  - Configure external_registries with ghcr.io credentials.
  - Reference a private GHCR image.
  - Verify pull succeeds with authentication.
  - Verify credentials are not exposed to the app container.
```

---

## 11. Prior Art

### 11.1 Docker Hub / Container Registries

Traditional container registries (Docker Hub, GitHub Container Registry, Amazon ECR, Google Artifact Registry, Azure Container Registry) are centralized services that store and serve images. They provide the OCI Distribution API, authentication, and image scanning, but they are external dependencies that must be provisioned, credentialed, and maintained. They introduce a network dependency for every deploy, and for on-premises, edge, or air-gapped environments, this dependency is especially painful.

**What Pickle borrows:** The OCI Distribution API (push/pull protocol), content-addressed blob storage model, manifest/layer separation.

**What Pickle does differently:** Pickle is built into every node -- no separate service to provision. Images are stored locally on cluster nodes with automatic replication.

### 11.2 Harbor

[Harbor](https://goharbor.io/) is an open-source container registry with enterprise features: RBAC, vulnerability scanning, replication across registries, and a web UI. Harbor is a multi-component system (core, database, Redis, registry, job service) that must be deployed and operated as a separate service.

**What Pickle borrows:** The concept of replication policies and garbage collection with safety checks.

**What Pickle does differently:** Harbor is an external service; Pickle is embedded. Harbor replicates between registry instances; Pickle replicates between cluster nodes at the layer level.

### 11.3 Dragonfly (P2P Image Distribution)

[Dragonfly](https://d7y.io/) is a CNCF project that provides P2P-based image distribution. It works as a proxy/cache layer in front of an existing registry, intercepting image pulls and distributing layers via a P2P network between nodes. Dragonfly uses a supernode/CDN architecture and supports intelligent scheduling of download tasks.

**Reference:** [Dragonfly Architecture](https://d7y.io/docs/concepts/terminology/architecture/)

**What Pickle borrows:** The P2P layer distribution model. The insight that content-addressed layers are naturally suited to multi-source parallel downloads. The fan-out pattern where each node that completes a download becomes a new source.

**What Pickle does differently:** Dragonfly is a separate system overlaid on existing registries. Pickle is the registry -- P2P distribution is native, not retrofitted. Pickle doesn't need a supernode or scheduler daemon; peer selection uses the existing Mustard gossip and Raft location map.

### 11.4 Uber Kraken (P2P Image Distribution)

[Kraken](https://github.com/uber/kraken) is Uber's P2P Docker registry. It uses a BitTorrent-like protocol for layer distribution with dedicated tracker and origin components. Kraken achieves very high throughput in large clusters (distributing a 1GB image to thousands of nodes in under 30 seconds).

**What Pickle borrows:** The BitTorrent-inspired parallel download strategy. The insight that image fan-out speed improves (rather than degrades) as cluster size increases.

**What Pickle does differently:** Kraken is a standalone registry with dedicated tracker/origin infrastructure. Pickle embeds the tracker function in Raft and the origin function in the pushing node, requiring no additional components.

### 11.5 containerd Content Store

[containerd](https://containerd.io/) stores image content in a local content-addressed store (`/var/lib/containerd/io.containerd.content.v1.content/`). Each node manages its own content independently -- there's no built-in replication or P2P distribution.

**What Pickle borrows:** The on-disk content-addressed storage model (blobs indexed by digest). The separation of manifests (metadata) from layers (data).

**What Pickle does differently:** containerd is a local-only store. Pickle adds distributed replication, P2P fan-out, and global manifest consistency via Raft.

### 11.6 OCI Distribution Specification

**Reference:** [OCI Distribution Spec](https://github.com/opencontainers/distribution-spec)

Pickle implements the push and pull subset of the OCI Distribution Specification (blob `HEAD`/`GET`, monolithic and chunked uploads, manifest `HEAD`/`GET`/`PUT`, tag listing). Tools that speak it (docker, crane, buildah, podman, skopeo, oras) should work without modification, subject to the authentication rules in §1.2: Basic-auth clients need a TLS listener and an API token. docker, podman, skopeo and crane are exercised end to end with CA verification by `tests/suite/registry_standard_clients.rs` (§1.2, "Tested clients"); buildah and oras are not. Repository names and tags follow the spec's grammar: a request naming anything else is refused with 400 `NAME_INVALID` or `TAG_INVALID` before it is authorised or stored, and the catalogue drops a commit that fails the same check. The cluster's own `_buildcontext` scratch repository and `cache/` copies (whose upstream host may carry a port) are accepted by rule. Tag `DELETE` exists (§5.5). Not implemented: manifest `DELETE` by digest, blob `DELETE`, cross-repository mounts (a `mount` request falls back to an ordinary upload, as the spec allows), the referrers API, the catalogue endpoint, `Range` requests on blob `GET` (a blob is always served whole, with 200), upload status (`GET` on an upload session answers 405, so a client can't ask how much of an interrupted upload arrived). A `PATCH` that carries `Content-Range` must start where the upload ends: one that doesn't (a chunk resent after its 202 was lost, or one that skips ahead) is refused with 416 `BLOB_UPLOAD_INVALID` before any of its bytes are written, with a `Range` header naming what the upload holds; the session stays open, so the client can resume. A malformed `Content-Range`, or one whose length disagrees with `Content-Length`, is 400. A `PATCH` without `Content-Range` is a streamed chunk and is appended as before (#2539).

---

## 12. Libraries and Dependencies

### 12.1 Rust Crates

| Crate | Purpose | Notes |
|-------|---------|-------|
| `oci-client` (formerly `oci-distribution`) | OCI Distribution API client primitives | Provides types for manifests, layer descriptors, and registry protocol handling. May need forking/wrapping for the server-side (Pickle is both client and server). |
| `hyper` | HTTP server for the OCI Distribution API endpoint | The registry API is an HTTP endpoint on each node. `hyper` provides the low-level server. |
| `axum` | HTTP framework layered on `hyper` | Routing for the `/v2/` API endpoints (blob uploads, manifest push/pull, tag listing). |
| `reqwest` | HTTP client for external registry pull-through | Used to pull manifests and blobs from upstream registries (Docker Hub, GHCR, ECR). |
| `tokio` | Async runtime | All Pickle I/O (disk, network, replication) is async. tokio provides the task scheduler, timers, and I/O primitives. |
| `ring` or `sha2` | SHA-256 hashing for content addressing | Every blob is verified by its SHA-256 digest. `ring` for performance-critical paths; `sha2` as a pure-Rust fallback. |
| `rustls` | TLS implementation for mTLS connections | Used by `hyper` (HTTPS) and `reqwest` for Sesame certificate-based authentication. |
| `serde_json` (local catalogue) | Local mirror of the manifest/tag catalogue | The shipped Pickle store keeps its tag-to-digest index in a single `pickle-catalog.json` file mirroring the authoritative Raft catalogue; it does **not** embed a key-value database (redb) of its own. Blobs are plain files under `blobs/sha256/`. |
| `serde` + `serde_json` | Serialisation for manifests and Raft commands | OCI manifests are JSON. Raft commands are serialised for consensus. |
| `flate2` | Compression for layer blobs | OCI layers are typically gzip-compressed tars. |
| `tempfile` | Temporary file handling for upload sessions | Atomic file creation in the `tmp/` upload directory. |

### 12.2 OCI Spec Compliance

Pickle targets compliance with:

- **OCI Distribution Spec v1.1** -- the HTTP API for push, pull, and content discovery.
- **OCI Image Spec v1.1** -- the manifest and layer format for container images.
- **OCI Artifacts** -- for storing signatures alongside image manifests.

Compliance is verified by running the [OCI Distribution Spec conformance tests](https://github.com/opencontainers/distribution-spec/tree/main/conformance) against the Pickle endpoint as part of the integration test suite.

---

## 13. Open Questions

### 13.1 Large Image Handling

Very large images (multi-gigabyte ML models, monolithic base images) stress replication: the heal loop must copy a 5GB image's layers to a peer before redundancy is met, and the whole image is under-replicated until it does. (Push itself stays fast, since it does not wait on replication.) Options under consideration:

- **Streaming replication:** Begin replicating layers to peers as they are received (before the full image upload is complete), overlapping client upload with peer replication.
- **Tiered redundancy:** Allow per-image or per-repository redundancy overrides. Large ML model images might use `redundancy = 1` to trade durability for push speed.
- **Chunked layer replication:** Split large layers into chunks for parallel replication to the same peer, saturating network bandwidth.

### 13.2 Cross-Datacenter Replication

The current design assumes a single cluster within a single network (or at least low-latency connectivity between all nodes). For multi-datacenter deployments:

- **Inter-cluster replication:** Should Pickle support replicating images between independent Reliaburger clusters? This would require a federation protocol.
- **WAN-aware peer selection:** If nodes span datacenters, peer selection for replication should prefer intra-datacenter peers for latency, while ensuring at least one cross-datacenter copy for disaster recovery.
- **Bandwidth throttling:** Cross-datacenter replication should be bandwidth-limited to avoid saturating WAN links.

### 13.3 Manifest List / Multi-Architecture Support

OCI supports manifest lists (also called "fat manifests" or image indices) that reference multiple platform-specific manifests under a single tag. For example, `myapp:v1.4.2` might contain manifests for `linux/amd64` and `linux/arm64`.

- **Storage:** Each platform-specific manifest and its layers are stored independently. The manifest list itself is a small JSON document stored in Raft.
- **Replication:** Should all platform variants be replicated, or only the variants that match nodes in the cluster? Replicating all variants wastes storage on homogeneous clusters; replicating only matching variants risks missing a variant when a new architecture node joins.
- **Pull behaviour:** When a node pulls a multi-arch image, it should automatically select the manifest matching its architecture. This requires Bun to report its platform in the node metadata.

### 13.4 Registry Quotas

Should Pickle enforce per-repository or per-namespace storage quotas? The current `max_storage` is a per-node global limit. (A per-repository quota existed in the code until 0.2.1, but nothing could configure it, so 0.2.1 deleted it.) In multi-tenant environments, a single team pushing large images could exhaust the Pickle storage for the entire node.

### 13.5 Image Vulnerability Scanning

Harbor and commercial registries integrate vulnerability scanning (Trivy, Clair). Should Pickle offer built-in scanning, or delegate to an external scanner? Options:

- **Built-in scanning job:** A Reliaburger job that runs Trivy against newly pushed images and attaches scan results as OCI annotations.
- **Scan-before-schedule policy:** Similar to `require_signatures`, a `require_scan` policy that makes un-scanned or vulnerable images unschedulable.
- **External integration:** Expose a webhook or event stream for external scanners.

### 13.6 Layer-Level Deduplication Across Repositories

Pickle already deduplicates layers on-disk by content address. However, the Raft location map tracks layers per-manifest. If two repositories share a base layer (identical digest), should the location map track the layer independently of manifests? This is already the case in the current design (locations are keyed by layer digest, not by manifest), but the interaction with GC reference counting needs careful analysis to ensure a shared layer is not collected when one repository's images are removed while the other's still reference it.
