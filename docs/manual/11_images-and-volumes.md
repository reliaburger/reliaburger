# Images and volumes

## Where images come from

An app's `image` can name any public or private OCI registry. Every node
runs Pickle, the built-in registry, and by default external images go through
it as a pull-through cache: the first pull fetches from upstream, and later
pulls anywhere in the cluster come from peers.

```sh
relish images             # what the cluster's registry holds
```

A multi-platform image is one row, with the platforms it offers. Images
pulled through the cache live under `cache/<registry>/<repository>`, and the
columns widen to fit those long names:

```text
REPOSITORY                          TAG     PLATFORMS                 LAYERS     SIZE  UNPACKED
burger                              v1      linux/amd64, linux/arm64       -   9.4 MB      none
cache/ghcr.io/stefanprodan/podinfo  <none>  linux/amd64, linux/arm64       -  33.0 MB   71.2 MB
```

LAYERS is `-` because each platform has its own. `relish images --output json`
lists them under `platforms`, each with its own manifest `digest`, `layers`
and `total_size`; a single-platform image has no `platforms` field. The
image's `digest` is the index's, which is what a deploy of `burger:v1`
verifies and pins. UNPACKED is the disk the image's unpacked copies take on
the node you asked ([Unpacked images](#unpacked-images)).

Private registries take credentials from environment variables that Bun reads
at startup, so the password never sits in the config:

```toml
[[images.external_registries]]
host = "ghcr.io"
username = "bot"
password_secret = "GHCR_TOKEN"   # the name of an environment variable
```

`mirrors` sends digest-pinned pulls to a mirror first, falling back to the
upstream; tag references never use a mirror. Bun verifies the digest chain
whichever registry answers, so a bad mirror can slow a pull but can't change
what runs:

```toml
[images]
mirrors = { "ghcr.io" = "mirror.internal:5000" }
```

A layer may be a plain tar or a tar compressed with gzip or zstd, in OCI's
media types (`application/vnd.oci.image.layer.v1.tar`, `…tar+gzip`,
`…tar+zstd`) or Docker's (`application/vnd.docker.image.rootfs.diff.tar.gzip`),
so images BuildKit builds with `compression=zstd` run as they are. A pull
refuses any other layer type before downloading it, naming the type, for
example `layer sha256:… has media type application/vnd.oci.image.layer.v1.tar+bzip2,
which no node can unpack`. `relish apply` refuses such an image too, before
anything is scheduled, with the same message: it reads the layers from
Pickle's catalogue when the image is there, and otherwise asks the registry
for the manifest. If the registry doesn't answer in time, the apply goes
ahead and the pull refuses the image on the node instead. Foreign
(non-distributable) layers aren't supported.

Layers stream to disk as they arrive, so a large image doesn't need its
size in memory, and a slow link isn't a problem while bytes keep coming: an
attempt is abandoned only after 60 seconds with nothing received, and the
retry carries on from the bytes already on disk when the registry supports
it. One layer gets six minutes in all, or as long as it takes at 64 KiB/s
if that's longer; past that the pull fails with `layer … did not arrive
within N s`.

A node copying a blob from a peer, for a deploy or for heal, has no
deadline for the whole blob either. It gives up on that peer, and tries the
blob's next holder, when the peer sends nothing for 30 seconds (`peer blob
timed out: no bytes for 30s`) or when the transfer's average rate falls
below 64 KiB/s after its first 30 seconds (`peer blob fell below the
throughput floor`). A heal copy still has five minutes for all of an
image's blobs, about 3 GB at 10 MB/s.

Once a node has pulled and unpacked a digest-pinned image, it doesn't ask any
registry about it again, nor the cluster's catalogue: a replica of a pushed
or pull-through image restarts even while the cluster has no council
leader. Bun keeps the index, manifest and config it verified
and checks each against its digest before reusing it, so a burst of
containers or job executors from that image can't trip a registry's rate
limit. A tag reference, or a pin whose local copy is missing or no longer
matches its digest, goes to the registry as usual.

## Tags bind to digests at apply

A tag moves. `nginx:1.27` today needn't be `nginx:1.27` next week, so the
node that handles your apply (the leader, on a cluster) asks which manifest
the tag names right now and stores both:

```text
$ relish apply web.toml
  web: nginx:1.27 → sha256:3f2a1b9c04d7... (from the registry)
  app web: committed to the cluster
```

The app's image is now `nginx:1.27@sha256:3f2a…`. The digest decides what
every pull fetches, so every node, every restart and every replacement runs
the same bytes, and you still read the tag. Because a pinned pull may use a
mirror, `mirrors` now covers every image you apply.

- **Apply again to move.** Applying the same file re-resolves the tag, which
  is how you pick up a new `nginx:1.27` on purpose. The binding line shows it.
- **Rebuilt under the same tag?** Applying again binds the new digest, so the
  app rolls out, even if nothing in the image changed: the build's time is part
  of it. `relish apply --build` builds and applies in one go.
- **Already pinned?** An image you write as `name@sha256:…` or
  `name:tag@sha256:…` is stored as written.
- **Registry down?** The apply fails with the registry's error and stores
  nothing, unless the pull-through cache holds the tag: then the apply binds
  the cached copy and says so (`from the pull-through cache; the registry did
  not answer`). The registry gets 20 seconds to answer.
- **Pickle images** bind to the digest the cluster's registry holds for the
  tag, without asking anyone else.
- **Not built yet?** A name with no registry (`burger:v1`) that Pickle doesn't
  hold falls through to Docker Hub. When Docker Hub hasn't got it either, the
  apply fails with `burger:v1 isn't in this cluster's registry (Pickle); build
  it with relish build <file> or push it, or name the registry that has it`.
  Run `relish build` (or push the image) and apply again. An image whose own
  registry says it doesn't exist (`ghcr.io/acme/burger:v1`) fails with
  `doesn't exist or isn't visible to this node`: check the name, the tag and
  the node's registry credentials. Neither is worth retrying, so `relish
  apply` reports `404`, not the `502` of a registry that's down, on a
  standalone node and on a cluster alike.
- **Where you see it:** `relish history` shows the bound reference in its
  `IMAGE` column, one row per version. `relish rollback`
  restores the bound reference of the version before, so it runs the bytes
  that ran then, even if the tag has moved since.
- **GitOps** binds the same way when it writes an app. Git keeps the tag, and
  a bound image isn't drift; the tag re-resolves when the app changes in Git.

Binding happens only where the leader's own runtime pulls images (runc, or
Apple containers on a Mac). A cluster runs one runtime kind, so the leader's
speaks for every node.

An app that names an `image` needs a container runtime. The process runtime
(`bun --runtime process`) runs host workloads only, `exec` and `script` apps,
so it refuses an image app: `relish apply`, `relish apps` and `relish wtf`
say it `needs a container runtime to run image ...`. It doesn't run the app's
`command` on the host instead, or start a placeholder. In a cluster, the
scheduler places an image app only on nodes that run containers, and reports
it unschedulable (`no ready node has a container runtime to run its image`)
when none does. An init container that names its own image needs one too;
one that names none runs where its app does.

## Storage ceiling

`[images] max_storage` bounds each node's compressed CAS blob, temporary upload
and repository authority receipt payload bytes. `[images] max_files` (default
65,536) caps the payload files the store holds, with or without `max_storage`:
each pushed blob is two files (the blob and its receipt), and an upload in
progress is one more. A write over that cap is refused with HTTP 413 and
`image store holds 65536 files, the limit set by [images] max_files`, so you
can tell it from the byte limit. Raise it, or delete tags you don't need and
let expiry and GC free the files. Registry pushes, peer replication,
upstream cache fills and runtime image pulls share this ceiling. An upload chunk
that would exceed it is refused before writing, with HTTP 413 from the registry.
A pull checks the sizes the image's manifest gives before it downloads
anything, so an image that can't fit fails at once, naming both numbers:

```text
physical image storage quota exceeded: ghcr.io/acme/web@sha256:… needs
1610612736 bytes, 524288000 bytes remain under [images] max_storage
``` Completed uploads remain charged
without a manifest; deleting confirmed payloads returns their space to the budget.
The accounting is rebuilt from disk at startup.

Unpacked root filesystems, catalogue files and filesystem overhead need
additional disk capacity. This cap measures payload bytes, not filesystem
block allocation. Reusing an existing verified blob does not charge its bytes
twice, but uploading another physical copy needs room for that temporary copy
until completion.

## Image durability and cleanup

Pickle keeps each image's layers on `[images] redundancy` nodes (2 by
default). A push lands on the node you pushed to, and the council leader's
heal loop copies it to more nodes, rarest images first, about once a minute.
Until that first copy is made the image lives on one node, so there's a short
unprotected window after every push. On a single node there's nowhere to copy
to, and `redundancy` greater than one can't be met.

Heal counts only live copies: a node gossip reports alive or suspect. When a
node dies, every image it held drops a copy, and the next heal pass makes a new
one from a node that still holds it. Each chosen node copies the layers
straight from a holder; the leader takes a copy itself only when no other node
can. `relish decommission-node` also removes the node from every image's holder
list for good.

```toml
[images]
redundancy = 2          # copies of every layer, the pushing node's included
gc_retain_days = 7      # how long an untagged image is kept
keep_tags = 50          # tags each repository keeps; 0 keeps them all
gc_interval_hours = 1   # how often retention, expiry and GC run
```

### Deleting a tag

Pushing a tag again moves it to the new image and leaves the old one untagged.
You can also delete a tag yourself:

```sh
relish images delete team/web:v1     # or: relish image delete team/web:v1
```

This is the OCI `DELETE /v2/<name>/manifests/<tag>`, so any client that speaks
it works too, and it needs the same repository write permission as a push.
Deleting by digest isn't supported (`405 UNSUPPORTED`): an image leaves by
losing its tags.

An untagged image stays pullable by digest for `gc_retain_days`, counted from
the moment it lost its last tag. Then it expires and its layers are garbage
collected on every node. An image that an app or job pins
(`web:v1@sha256:…`, which is how an apply stores it) never expires, however
long ago its tag moved. Expiry is what keeps the blob store bounded: without
it, a CI job pushing `:latest` a few times a day would fill `max_storage`
until every push and pull got a 413.

### Old tags

A CI job that tags every build `web:<git sha>` never moves or deletes a tag,
so nothing would ever become untagged and nothing would expire. So each
repository keeps its newest 50 tags (`keep_tags`), counted by when each tag
was last pushed. Every hour the cluster untags the older ones, oldest first,
and from then on they're ordinary untagged images: pullable by digest for
`gc_retain_days`, then gone. Pushing `latest` again makes it new, however old
its image is.

A tag that an app, init container, sidecar, job or rollback target names
(`web:v1`, `node1:5050/web:v1` or just `web`, which means `web:latest`) is
never untagged, and neither is one whose image an app or job pins by digest,
or one a rolling upgrade still needs. Those don't use up one of the 50 places
either, so a repository can keep more than 50 tags. Set `keep_tags = 0` to keep
every tag.

### Unpacked images

Expiry covers compressed blobs only. To run an image, a node unpacks its
layers into a directory of its own under `images/rootfs/`, usually three or
four times the size of the layers, and keeps the image's manifest and, for an
image pinned by digest, the metadata that lets the next pull skip the
registry. The runtime collects these itself. Each time it creates a container
from an image, it starts a collection if the last one began more than an hour
ago, or at once when the image filesystem is 95% full. A collection removes
every unpacked image that no container on the node uses, running or
stopped-with-its-files, and the manifests and metadata only those images
needed. It keeps anything a pull handed out in the last hour, so a container
that's still starting doesn't lose its files, and it clears the half-written
directory an interrupted unpack leaves once that is an hour old. The node
logs what each collection removed:

```text
grill: image collection removed 3 generation(s), 0 partial tree(s), 3 manifest(s) and 6 metadata file(s)
```

An image that's collected and needed again later is pulled and unpacked
again, from the blob store if its layers are still there.

`relish images` shows how much disk each image's unpacked copies take on the
node you asked, in its UNPACKED column. It counts as `du` does: the blocks
each file has on disk, and a file with several names once, so busybox's few
hundred applets, all hard links to one binary, count that binary once. A
copy pinned to one platform's digest counts towards its image's row. `none`
means that node hasn't unpacked the image: an image you've just built or
pushed shows `none` everywhere until something runs it. A copy unpacked
before 0.3.5 has no size its marker records the way 0.3.5 counts (before
0.3.4 there was none; 0.3.4 counted a hard-linked file once per name), so the
node measures it itself the first time it's asked after it starts, which can
make that first `relish images` slower. `unknown` means it couldn't. A size
with a `+` after it, such as `3.1 MB+`, counts only the copies whose size is
known, and some aren't. `relish images --output json` has the bytes under
`unpacked`, keyed by digest, and the digests with a copy of unknown size
under `unpacked_unknown`. A digest can be in both, and its bytes are then a
lower bound. `relish wtf` warns with `image-collection-failing` when a node's
last collection failed, or was refused because the node couldn't read one of
its container bundles' specs and so couldn't tell which images are in use:
such a node removes nothing until a pass works. A nearly full image
filesystem is the `disk-high` finding on the `images` domain.

### What bounds disk use on a node

| What | Bounded by |
|------|------------|
| Compressed image layers, uploads | `[images] max_storage` and expiry (above) |
| One image's unpacked size | 16 GiB and a million files, and never more than the image filesystem's free space less 1 GiB; a bigger image fails to unpack with `the image expands past the unpack ceiling of N bytes` and leaves nothing behind |
| Unpacked images nobody uses | the runtime's collection (above) |
| A volume with a `size` | its size (see [volumes](#volumes)) |
| What a container writes to its own filesystem | nothing yet |
| A volume without a `size` | nothing yet |

The last two share the node's data filesystem with everything else, so a
container that writes without stopping can fill it. Give volumes a `size`,
and keep an eye on `relish wtf`, which warns as the disk fills.

### Lost images

An image is *lost* when some layer it needs has no live copy left, for
example when the only node that held it died before heal copied it. Pickle
can't rebuild it. `relish wtf` reports each lost image as an error, naming
it (so `relish status` counts it on its `wtf` line), and a deploy that needs
it fails with `image … is lost: … re-push it`. Push it again, or bring the node that held it
back.

### The cluster registry needs mTLS

Everything above, from pushes and heal to expiry and cleanup, goes through the
council leader. Nodes send their registry proposals and queries to the leader,
and the leader takes them only from a node that shows its cluster certificate.
That's how it knows which node is asking, so one node can't claim another's
copies. There's no token-only way in.

A plaintext cluster (`[security] require_mtls = false`, with
`allow_insecure_cluster = true` off loopback, which only
`relish init --development-plaintext` or a hand-written config sets up) has no
certificates, so it has no cluster registry.
Pushes, `relish build`, `relish images`, and pulls of images Pickle would
resolve (Docker Hub names such as `web:v1` or `nginx:1.27`) fail with:

```text
the registry needs mTLS: its leader accepts replication and forwarded queries
only from nodes with a cluster certificate, and this cluster runs plaintext
transports; start the cluster with TLS (`relish init`, then `relish join` on
each node)
```

Each node logs it once at start-up and once from its cleanup loop, not every
second. `relish wtf` warns `registry-needs-mtls`, naming the nodes, and
`relish status` counts the warning on its `wtf` line. An image with an
explicit registry host (`ghcr.io/org/app:v1`) still pulls straight from that registry. A short
name never falls back to a direct Docker Hub pull: Pickle is the only way to
Docker Hub, so short-name images need mTLS. To use Pickle, start the cluster
with TLS, which is the default: `relish init`, `relish setup --quickstart` and
`relish dev create` all do. A standalone node (no `--cluster`) keeps its own
loopback registry and needs none of this.

## Building images

`relish build` builds images from your config straight into Pickle:

```toml
[build.api]
context = "./api"               # relative to this file, or absolute
dockerfile = "Dockerfile"       # default
destination = "pickle://api:v1.2.3"
args = { RUST_VERSION = "1.97" }

[app.api]
image = "api:v1.2.3"
port = 8080
```

```sh
relish build app.toml
relish apply app.toml
```

Or do both, and wait for the verdict, with one command:

```sh
relish apply app.toml --build --wait
```

It applies only if every image built
([trying a code change](01_deploy-an-app.md#trying-a-code-change---build)).

`context` is a directory on the machine you run `relish` on: relative to the
file, or an absolute path. Before it uploads anything, `relish` checks that
every `[build.*]` section's context is a directory and holds its Dockerfile.
If one doesn't, nothing is built, and the error names the section:

```text
invalid [build.api]: dockerfile "Dockerfile" not found in context
```

`relish apply app.toml --build` checks the same things. `relish lint` and a
plain `relish apply` don't, since they don't need the context. The node builds
from what was uploaded and never looks at your path, so it can be on another
machine.

Relish uploads the context to the registry: through the quickstart's registry
forward (`127.0.0.1:15050`) on a laptop cluster, otherwise at `localhost:5050`,
so run it on a node or through a forward to one (`--registry-port` names the
port on this host). A node then builds it with Buildah, which must be installed
there (the quickstart's VMs and the bare-metal appliance have it). It doesn't
matter which node you ask: one without Buildah asks the others, for up to five
seconds, and hands the build to one that has it. With none, the build stops
with `no builder available` and two ways out: build the image elsewhere and
[push it](#pushing-with-docker-podman-skopeo-or-crane), or add a node with
Buildah. If a node is down or didn't answer, the error names it, because it may
be the one that can build; try again once it's back. A node waits 20 seconds
for its own Buildah. If `buildah --version` takes longer, which a very busy
node can manage, and no other node can build, the error says that Buildah on
this node didn't answer within 20 s. Buildah is probably installed, so try
again. The API gives the same
errors, as a 503 from `POST /v1/build`. To see who can build, look at `buildah`
under each node in `GET /v1/capabilities/cluster`. The five-minute tour builds
`examples/demo/burger` this way. A build has 15 minutes per stage
(`[images] build_timeout_secs`) and a 256 MiB context. Refer to the result by
its bare name, as `api:v1.2.3`, and nodes find it in Pickle. Built images are
signed by the cluster, which matters when `require_signatures` is on (see
`security`).

A build that sets `namespace` pushes into that namespace, so its destination
names it as the first path segment:

```toml
[namespace.shop]

[build.api]
context = "./api"
destination = "pickle://shop/api:v1.2.3"
namespace = "shop"

[app.api]
image = "shop/api:v1.2.3"
namespace = "shop"
port = 8080
```

The same build with `destination = "pickle://api:v1.2.3"` or
`"pickle://billing/api:v1.2.3"` is refused before anything uploads, and the
API refuses it with a 400 too, whoever sends it:

```
destination in "build spec": build is in namespace "shop" but destination
"pickle://api:v1.2.3" names no namespace; use pickle://shop/api:v1.2.3
```

A bare name belongs to no namespace, and every namespace can pull it, so a
namespaced build can't write one. Leave `namespace` out to build a shared
image under a bare name. That still takes a token that may push it: an
unscoped one, since a token scoped with `--namespaces` can't push a bare name
at all.

A build targets the architectures your nodes have, and says which it chose
and why:

```
  building linux/arm64 (all 3 nodes)
```

The node that takes the build asks every other node what it is, and waits up
to five seconds for the answers. With `-o json`, each image has `platforms`,
`platforms_from` and `platforms_reason`:

| The cluster | What it builds | `platforms_from` |
|---|---|---|
| `platform` is set in `[build.*]` | exactly those | `config` |
| every node is of one architecture | that one | `cluster` |
| nodes of both | `linux/amd64` and `linux/arm64` | `cluster` |
| a node is down, or didn't answer, and the rest are all alike | both, naming the node | `fallback` |

A cordoned node counts like any other, since it comes back. A node that's down
counts until you retire it with `relish decommission-node` (give the other
nodes a few seconds to hear of it). If you don't, it's forgotten after a day,
except that a build sent to a council member still counts a node that holds a
council seat. An empty `platform = []`
names nothing, so the cluster decides. If `relish` can't reach the cluster,
nothing is built.

Write `platform` yourself when the nodes you have now aren't the ones the
image is for. The usual case is a node of another architecture that you'll
add later: an image built before it joined has nothing for it, so either name
both platforms from the start, or run `relish build` and `relish apply` again
once it's in.

```toml
[build.api]
context = "./api"
destination = "pickle://api:v1.2.3"
platform = ["linux/amd64", "linux/arm64"]
```

A build fails if a platform it asked for is missing from the result. That
check goes by the label Buildah writes, and Buildah labels an image with the
platform it was asked for. So don't pin the last stage to one architecture
(`FROM --platform=linux/amd64 …`) in a build for another: the image passes
every check and then can't start.

Buildah runs a `RUN` step for a foreign platform under emulation, which is
slow or missing, so a Dockerfile that cross-compiles (as the demo's does)
builds both platforms quickly.

A node builds one image at a time, in its own Buildah storage under
`<storage.data>/buildah`. After every build it removes the build's containers
and images and keeps base images for the next build, up to
`[images] build_cache_max_bytes` (100 GiB by default, 2 GiB on a quickstart
node; `0` keeps nothing). Past that, it removes every cached image.

A `RUN` step that uses the network gets Buildah's own bridge (`podman0`,
`10.88.0.0/16`), with Buildah's firewall rules next to Reliaburger's. The two
don't interfere: Reliaburger's firewall only drops traffic to its own ports
from outside the cluster, and that includes a build step trying to reach the
node's API or registry. Add `--network=none` to `RUN` steps that don't need
the network.

## Pushing with docker, podman, skopeo or crane

Pickle speaks the standard registry API, so stock OCI clients push to and
pull from a cluster whose nodes have mTLS identities (every `relish init`
cluster and the quickstart). Log in with an API token of role `deployer` or
above as the password; the username is ignored. A `read-only` token pulls.

```sh
TOKEN="$(relish token create --name laptop-push --role deployer)"
docker login NODE:5050 -u push --password-stdin <<<"$TOKEN"
docker push NODE:5050/api:v1
docker pull NODE:5050/api:v1
```

Repository names and tags follow the OCI grammar: lowercase letters and
digits in `/`-separated parts joined by `.`, `_`, `__` or `-`, and tags of up
to 128 letters, digits, `_`, `.` and `-` that don't start with `.` or `-`.
Anything else is refused with 400 `NAME_INVALID` or `TAG_INVALID`.

podman takes the same `login`, `push` and `pull`. skopeo takes the token as
`--creds push:"$TOKEN"` (or `--src-creds` and `--dest-creds` on a `copy`),
and crane as `crane auth login NODE:5050 -u push -p "$TOKEN"`. Apps refer to
the image by its bare name, `api:v1`.

### Push limits

Each upload request may carry at most 512 MiB and must arrive within
5 minutes. A bigger request is refused with 413 and a slower one with 408, and
the client reports the push as failed. A layer over 512 MiB has to be sent in
several `PATCH` chunks, but docker, podman, skopeo and crane each send a layer
in one request, and we haven't found a setting in any of them that splits it.
`relish build` uploads each blob in one request too. So keep every layer under
512 MiB: split a large `COPY` or `RUN` into several steps.

A client that does send chunks names each one's place in the layer with a
`Content-Range` header. A chunk that doesn't start where the upload ends, such
as one resent after its answer was lost, gets 416 and changes nothing. The
answer's `Range` header says how many bytes the registry holds, so the client
can carry on from there.

At most four write requests run at once on a node. Clients push layers in
parallel, so a fifth waits for a free slot, for up to 6 minutes, longer than
an upload may take, and only then gets 429. Copies between nodes have slots of
their own and never take one of these.

CI runs all four against a Pickle TLS listener:
docker, podman and skopeo as the Ubuntu runner image ships them, and a pinned
crane. Each one logs in with a token, verifies the cluster CA, pushes a
two-layer image, pulls every layer back and checks the digests. Each is also
refused with a wrong token, with another cluster's CA, and when a scoped token
pushes outside its namespace. oras and buildah speak the same API but nothing
tests them.

A token made with `--apps` or `--namespaces` is held to repositories named
`<namespace>/<app>`, for pushes and pulls alike: the first path segment is the
namespace, the rest is the app. A deployer scoped to `shop` may push
`shop/api:v1` and `shop/api/worker:v1`, but not `billing/api:v1`, and not a
bare `api:v1` or `library/redis` either, because those name no namespace it
owns. The registry answers such a request with 403 `DENIED`, and the same rule
applies to a `relish build` destination. From a routable registry a scoped
token pulls only its own namespaces' images (a loopback registry serves reads
to anyone on the node, token or not), and `relish images` lists only those.
Unscoped tokens push and pull anything, as before.

A `[permission]` block (see `security`) narrows pushes further. Pushing an
image is a deploy of its app, so a token with a block may push only to
`<namespace>/<app>` repositories whose app the block grants `deploy` on. A
bare name like `api:v1` names no namespace, so only a block granting `deploy`
on `apps = ["*"]` with no `namespaces` may push it. The registry refuses
anything else with 403 `DENIED`, the answer `relish build` gives for the same
push. Pulls aren't part of a block: there's no pull action, so a token with a
block pulls whatever its role and scope allow.

### Trusting the cluster CA

The registry serves the node's certificate, which names the node rather than
its address, so `NODE` has to be the node's name (`relish nodes` lists them),
your machine has to resolve it, and the client has to trust the cluster's root
CA: `~/.reliaburger/clusters/NAME/security/identity/root-ca.crt`. Put it where
your client looks, under the registry's `host:port`:

| Client | Where the CA goes |
|---|---|
| docker on Linux | `/etc/docker/certs.d/NODE:5050/ca.crt` |
| Docker Desktop (macOS, Windows) | `~/.docker/certs.d/NODE:5050/ca.crt`, then restart Docker Desktop |
| podman on Linux | `/etc/containers/certs.d/NODE:5050/ca.crt`, or `~/.config/containers/certs.d/NODE:5050/ca.crt` for rootless podman |
| podman machine (macOS, Windows) | inside the VM: `podman machine ssh`, then the Linux path |
| skopeo | any directory holding `ca.crt`, passed as `--cert-dir` (`--src-cert-dir` and `--dest-cert-dir` on a `copy`) |
| crane | `SSL_CERT_FILE=root-ca.crt` on Linux; the system keychain on macOS, where Go ignores `SSL_CERT_FILE` |

Only the Linux rows are tested. Docker Desktop and podman machine run their
engine in a VM, so `NODE` must also resolve inside that VM, and to an address
the VM can reach.

Don't point `NODE` at `127.0.0.1` for docker on Linux. docker treats any
registry on `127.0.0.0/8` as insecure: it skips the certificate check and
falls back to plaintext, which Pickle refuses for a token. Use an address of
the machine instead. For the quickstart, add `<this machine's LAN address>
NODE-1-NAME` to `/etc/hosts` and use port `15050`.

Pickle only takes these credentials over TLS. A plaintext registry, which is
what a node without an identity serves, refuses them even with a good token,
because the password is your API token. There, use `relish build`, or push
anonymously to a standalone node's loopback registry before its first API
token exists. On a plaintext cluster neither works (see
[The cluster registry needs mTLS](#the-cluster-registry-needs-mtls)). Pickle
has no Docker token service. It removes images by tag
(see [Deleting a tag](#deleting-a-tag)); it doesn't mount layers across
repositories, so a client offering a mount gets an ordinary upload instead.

## Multi-platform images

A multi-platform image (an OCI image index or Docker manifest list) in Pickle
runs on every node whose platform it offers. The node reads the index, picks
`linux/amd64` or `linux/arm64` to match its own architecture, and pulls only
that platform's layers.

That covers `docker buildx build --platform linux/amd64,linux/arm64 --push`
and a `relish build` for both platforms
([what a build targets](#building-images)). Both store every platform under
one tag.

A node refuses an image that has nothing for it, whether that's an index
without its platform or a single image built for the other architecture. The
deploy fails, and `relish status` and `relish wtf` show why:

```
image api:v1.2.3 has no build for linux/arm64, which this node runs (it has linux/amd64): build it for linux/arm64 too (`platform` in its [build.*] section, or `docker buildx build --platform`), or keep the app on other nodes with `placement.required`
```

The instance stops there rather than restarting over and over.

A single image is judged by the `architecture` in its config, whatever the
binary inside really is. The usual surprise is a right binary under a wrong
label. On an Apple silicon Mac, a plain `docker build` of `FROM scratch` plus
an amd64 binary you cross-compiled makes an image that says `arm64`. It used
to run on amd64 nodes, and is now refused there. Say what you're building for
and the label is right:

```sh
docker buildx build --platform linux/amd64 -t NODE:5050/api:v1.2.3 --push .
```

A batch task is retried instead, up to its `max_attempts`, because a node of
the right architecture may take the next attempt.

Multi-platform images from an upstream registry work the same way through the
pull-through cache. The cache stores the upstream index under the tag, and
each platform's layers the first time a node of that architecture pulls the
image. So a cluster that mixes amd64 and arm64 nodes can run `redis:7`
straight from Docker Hub: every node gets its own platform, and each platform
comes from upstream only once.

## Volumes

```toml
[app.db]
image = "postgres:16"

[[app.db.volumes]]
path = "/var/lib/postgresql/data"   # managed: Bun creates and owns it
size = "10Gi"                       # optional

[[app.db.volumes]]
path = "/import"
source = "/srv/import"              # host path: needs a node allowlist entry
```

A managed volume lives under the node's `[storage] volumes` directory
(`/var/lib/reliaburger/volumes` by default), one per app and mount path, and
survives restarts and redeploys. Bun hands it to the container's user the first
time it's mounted. It stays on its node, so it's local storage, not a
network volume. An app with a managed volume stays with it too: after
`relish stop`, the next `relish apply` starts it again on the node that holds
its volume, and waits there if that node is short of room, not ready, or in the
middle of an upgrade. A running app stays put for the same reasons, and also
while its node is out of the cluster: restarting Bun, rebooting or a crash all
look the same to gossip, and the data is usually still there. While it waits,
`relish apps` and `relish inspect` say [which node it's waiting for and
why](#what-a-volume-app-waits-for), and
`relish wtf` reports it with what to do about it. An app with a
[standby](#standby-copies) fails over onto its copy, by itself
or with `relish volumes failover`. Do that first: nothing else keeps its data.
Without one, only decommissioning the node gives the volume up. `relish decommission-node <node> --workloads-stopped --reason <why>`
writes its volumes off, and the app starts elsewhere on a new, empty one
(restore a snapshot into it if you have one).

Labels never move an app off its volume. If you change the app's
`placement.required`, or take a label out of the node's own `[node] labels`,
and the two no longer match, the app stays with its data:

- A running app keeps running where it is. `relish wtf` warns with
  `placement-label-mismatch`, naming the app, the node and the missing label.
- An app with no placement (you stopped it, and applied it again) waits for
  that node, and `relish wtf` reports `volume-home-mislabelled` as critical.
  With several replicas on different nodes, the whole app waits if one of those
  nodes doesn't match.

New replicas still go only to nodes that match. To put a running app on a node
that matches, [move it](12_operations.md#moving-a-replica-to-another-node),
which takes the volume along: `relish move default/db --to node-3`. The target
has to have every label the app requires; a move to one that doesn't is refused.
To leave the app where it is, change `placement.required` to match its node, or
put the label back. An app that's waiting has no replica to move, so do one of
those first, and move it once it runs.

A node that comes back is listed before it has said which labels it has. For
those few seconds an app that requires a label waits for it too, and
`relish inspect` says `Waiting: for node-2, which holds its volume: it hasn't
said yet which labels it has (for at least 3s)`. `relish wtf` reports `volume-home-unheard`,
a warning that turns critical after a minute, because by then the node's own
gossip (UDP, port 9443) isn't reaching the leader.

A bigger `cpu` or `memory` request doesn't move it, even when its node is
now short of room. A host-path volume is never chowned: make it readable (or
writable) by the container's mapped user yourself.

Every volume, managed or host path, is mounted `nosuid,nodev`: a set-uid
binary in it gains nothing, and a device node in it can't be opened (see
`security`). Keep set-uid helpers in the image, and ask for a device with the
`devices` runtime knob. A host-path volume whose directory really holds
device nodes can say so (see "Host paths" below).

Two managed volumes of one app can't nest: an app that asks for both `/data`
and `/data/sub` is refused at deploy time.

Everything inside a managed volume belongs to the app, so a new volume can't
live inside an older one. A deploy that asks for `/data/cache` while the node
still holds the app's `/data` volume (or the reverse) fails, naming the path.
Pick a mount path beside the old one instead, such as `/cache`. A volume path
that runs through a symlink below the volumes directory is refused the same
way. The volumes directory itself, and the directories above it, are yours:
Bun follows a symlink there, so you can point it at another disk.

Bun keeps a small record beside each managed volume
(`<volumes>/<namespace>/<app>/data.volume.json` for `/data`) and syncs it to
disk on every write. If that record is damaged, the app fails to start with a
message naming it, and Bun leaves the volume alone: it never treats a volume
with a damaged record as new, and never formats a loop image that already
holds data. If a sized volume's first set-up fails part-way, Bun removes the
image it made, so the next start tries again from scratch. Restore the record from a backup, or delete the volume and its record
if they hold nothing you need.

`size` is a hard limit. A node running as root enforces it with a Btrfs quota
when the volumes directory is on Btrfs, or a loop-mounted ext4 file elsewhere.
A node that can do neither (rootless, or macOS) refuses a sized volume and
fails the deploy, rather than run it unbounded; leave `size` out there. The
size is fixed when the volume is created: a deploy that changes it on an
existing volume is refused, with a message naming the volume, because
resizing isn't supported yet.

### What a volume app waits for

When an app waits for the node with its volume, `relish apps`, `relish
inspect`, `relish apply --wait` and the app's page in the dashboard all say why
in the same words:

```text
db (namespace prod) waits for node-2, which holds its volume: it is cordoned
```

| It says | What ends the wait |
|---------|--------------------|
| it is out of the cluster | The node comes back. If it's gone for good: fail over, or decommission it |
| it hasn't said yet which labels it has | Usually nothing to do: a few seconds |
| it doesn't have the labels the app requires | Change `placement.required`, or put the label back |
| it hasn't reported fresh state | Usually nothing to do: a few seconds after a restart or a new leader |
| it isn't ready, or can't run the app | `relish nodes` says why it isn't ready |
| it is cordoned | `relish uncordon NODE` |
| it doesn't have room for the app | Move another app off it, or ask for less |

With more than one replica, the line names the replica, and counts the others
that wait as well: `waits for node-2, which holds the volume of its replica 0:
it is cordoned, and 1 more of its replicas waits too`.

Right after a new leader is elected, it hasn't looked yet. An app that isn't
fully running then `may wait for the node that holds its volume: the leader
can't say yet`. That isn't an all-clear: ask again in a few seconds.

`relish wtf` has [a finding for each reason](07_diagnostics.md), critical unless
the wait normally ends by itself. The three that end within seconds say how
long it has been, `(for at least 1m 15s)`, and turn critical after a minute.

### Getting back a volume left on another node

An app that started on a new, empty volume has lost nothing yet: its old volume
is still on the node it came from, and only `relish volumes delete` removes it.
Until the app runs on its old volume again, don't remove any of its volumes
with `relish volumes delete`, and don't decommission either node. To start the
app on the old volume, delete the app, which keeps its volumes but forgets
where it ran, and steer it to that node with a label no other node has:

1. Find the old volume: `relish volumes --orphaned` lists it, with its node.
2. On that node, add a label of its own to `[node] labels` in
   `/etc/reliaburger/node.toml`, such as `holds = "db"`, and restart Bun:
   `sudo systemctl restart reliaburger`. Then check that the cluster has heard
   it. `relish nodes -o json` shows each node's labels (the table doesn't):

   ```text
       "labels": {
         "holds": "db"
       },
   ```

   While that node's entry says `"labels_unheard": true`, or doesn't have the
   label yet, wait a few seconds and look again.
3. Delete the app: `relish delete db`. What it wrote on the new volume stays on
   the node it just ran on, in `/var/lib/reliaburger/volumes/default/db/data`
   (the node's volumes directory, then namespace, app and path). Nothing merges
   it with the old data, so if it matters, copy it out first. `relish stop`
   isn't enough: a stopped app goes back to the node it last ran on, whatever
   its labels say.
4. Add `"holds=db"` to the app's `placement.required` and apply it. It starts on
   the labelled node, on the volume that's already there.
5. Check the data. Then take `"holds=db"` out of the app's config again and
   apply it: the app stays where it is. Only after that take the label off the
   node and restart its Bun.

**If GitOps manages the app**, change the repository before you delete
anything. `relish delete` refuses such an app without `--force`, and after a
forced delete the next sync creates it again from the repository. Without the
label there, it could start on any node, on yet another volume. So after step 2:

- Add `"holds=db"` to the app's `placement.required` in the repository, and
  wait for the sync. `relish apps db --spec` shows the label once the cluster
  has it. The app keeps running where it is, since labels don't move it, and
  `relish wtf` warns with `placement-label-mismatch`.
- Then run `relish delete db --force`. The next sync (every 30 seconds, unless
  you changed `poll_interval_secs`) creates the app again, and it starts on the
  old volume. That replaces step 4.
- In step 5, take the label out of the repository, and wait for the sync before
  you take it off the node.

Now the volume with the writes from the meantime is the orphaned one. Once
you don't need them, `relish volumes delete db /data --node NEW-NODE` removes
it.

**An app with a `[standby]`** has one more copy of the old data. The leader
refuses copies of the new volume, so the standby keeps the last copy of the old
one, and `relish wtf` reports `standby-new-volume`. Deleting the app deletes
that copy 10 minutes later. So don't go past step 1 unless it listed the old
volume, and [copy the standby's files out](#standby-copies) first if you want
to keep both. Between steps 4 and 5 `relish apps` says `no standby`, because no
other node has the label, and the app can't fail over. Once the label is out of
the app, another node becomes the standby and copies the right volume. The app
can't fail over by itself until the first copy is complete.

### Removing a volume

`relish stop` and `relish delete` leave an app's managed volumes where they
are, on purpose: deleting an app by mistake shouldn't take its data with it.
So a volume goes only when you name it. `relish volumes` lists every managed
volume on every node, with the disk it takes, and whether an app still
claims it:

```sh
relish volumes
relish volumes --orphaned -n prod
```

```
NODE    NAMESPACE  APP    VOLUME  DISK       STATE
node-1  prod       db     /data   3.0 GiB    in use
node-1  prod       old    /data   512.0 MiB  orphaned
node-2  prod       db     /data   1.0 MiB    orphaned
node-3  prod       batch  /data   2.0 GiB    stopped
```

A volume is orphaned when its app was deleted, when the app no longer
declares that mount path, or when the app keeps its volume on other nodes now
and this copy was left behind. Scaling a volume app down leaves copies behind
this way: from three replicas to one, the two nodes it no longer runs on keep
their copies, and they show as orphaned. Nothing removes them by itself, since
scaling up again may use one. A replica that
[`relish drain --force`](12_operations.md#taking-a-node-out-of-service) stopped keeps its
copy: it isn't orphaned, and removing it is refused until you scale the app
down, delete it or stop it. `relish wtf` reports each one as a
`volume-orphaned` warning, with its node and size. A volume is `stopped` when
its app is stopped (`relish stop`): the app still owns it, so `relish wtf`
says nothing, but you may remove it, and the app then starts on an empty
volume next time. A volume named like `/data.move-tombstone-m4-e2` is a
`tombstone`: the old copy a move or a failover left on its source node (see
"Moving a replica" in [Operations](12_operations.md)). Its line says which.
After a cold move or a restore, the node removes it a day after the move
completed, and keeps it while the move didn't complete, since it may be the
only good copy. After a failover it's kept until you remove it, since it may
hold the writes the failover lost. To get those writes back, read the
tombstone on its node: it's a directory under the node's volumes directory,
`/var/lib/reliaburger/volumes/<namespace>/<app>/data.move-tombstone-m4-e2` by
default (`relish volumes` names the node). Copy the files you need out by
hand, or copy the whole directory and start a throwaway app on the copy
through a host-path `source` (the node's allowlist must name it), then remove
the tombstone. Either way its line names the move, for
`relish move status m4`. It isn't orphaned, so `--orphaned` leaves it out,
and `relish wtf` says nothing while its move completed or is still
finishing. Once the move was released or needs recovery, nothing removes the
tombstone but you, and `relish wtf` warns with `move-tombstone-kept`, naming
the move and, for a failover or a restore, saying so: keep it until you've
checked the replica has its data. A replica can run healthy on an empty
volume. A failover's tombstone may hold writes the failover lost, and a
restore's may hold writes newer than the archive, so copy those out first
too. The steps above for reading a tombstone's files get the data back. A
tombstone whose move completed you may remove sooner. A tombstone isn't one
of the app's volumes: the snapshot schedule and `relish snapshot create` leave it
out, and so do the copies named `.move-orphan-` and `.move-displaced-` that
a move sets aside. A restore from archives (`relish snapshot restore --from`)
never writes to a tombstone either: it restores the volumes the app declares,
and a mount path named like one of these copies can't be declared. A volume
named like `/data.move-orphan-m4` is the other thing a move can leave: a copy
it was bringing to this node and never switched in. It's `orphaned`, its line
names the move, and it may be incomplete, so check it before you rely on it.
A volume shown as `owed a moved copy`, with no disk, is one a
move or a failover handed to the node whose copy isn't live there yet: its app
doesn't start there until it is (see "Moving a replica" in
[Operations](12_operations.md)). Remove a volume with:

```sh
relish volumes delete old /data -n prod --node node-1
```

The command asks before it removes anything:

```
Remove volume /data of prod/old on node-1? Its data is gone for good. [y/N]
```

For a stopped app's volume the question adds that the app starts on an empty
volume next time, and so does the line printed once it's gone. Only `y` or
`yes` goes ahead. `--yes` skips the question. A script or an agent has to
pass it: with no terminal to ask at, or with `-o json`, the command refuses
before it sends anything, with an error that says to pass `--yes`.

The command names one volume: the app, the mount path exactly as the list
prints it, and the node. There are no patterns and no "remove everything
unused". `--node` can be left out when only one node holds that volume. The
node that holds it makes the final call, whichever node you send the command
to, and refuses (with a 409 naming the app and the node) while:

- an app still declares the volume and is placed on that node;
- the app isn't stopped but is waiting for room, and will start again on
  that node, with this data (stop or delete the app first if you mean to
  throw the data away);
- the app declares the volume and the cluster records no node for it, as for
  a daemon set, and it isn't stopped;
- an instance of the app is still on the node, running or about to restart
  (a stop that hasn't finished yet);
- a deploy, a snapshot or a restore holds the app's volumes.

It only removes what Bun made: a path with no provisioning record beside it,
a path that runs through a symlink, a host path, or anything inside another
volume is refused (a 404), and a mount path with `..`, a trailing slash or a
doubled slash is refused as malformed (a 400). Nothing beside the volume is
touched: not the app's other volumes, not a directory with a similar name,
and not the volume's snapshots, which `relish snapshot delete` removes. A
loop volume is unmounted and its image deleted; a Btrfs volume is deleted as
a subvolume.

Removing a volume needs a Deployer token that reaches the app's namespace,
the same as `relish delete`, and `deploy` on the app under a `[permission]`
block. Each removal is in the audit log as `volume.removed`, with who asked,
when, the mount path, the node and the bytes freed (`relish audit --action
volume.removed`). If Bun dies part-way through a removal, what's left is
marked as being removed: `relish volumes` shows it as `removing`, nothing
mounts it, and running the same `relish volumes delete` again finishes it.

### Host paths

A `source` on a volume (mounted read-write) or on a `config_file` (read-only)
reaches straight into the node's filesystem, past the app's namespace. Every
rootful container on a node shares one user-namespace id range, so a host path
that pointed at another app's managed volume would hand its files to your
container. Two gates stand in the way:

- **Every node refuses host paths by default.** It mounts a `source` only when
  `[storage] allowed_host_paths` in its `node.toml` lists a prefix that covers
  it. Prefixes match by whole path component (so `/srv/import-evil` isn't
  under `/srv/import`), after symlinks are resolved, and a `source` with `..`
  in it is refused outright:

  ```toml
  [storage]
  allowed_host_paths = ["/srv/import", "/etc/ssl/certs"]
  ```

  The node's own directories are refused even under a listed prefix: the five
  `[storage]` directories, the identity directory and the directories
  holding the master key and the security bootstrap. So is a
  path that contains one of them, such as `/var/lib`. A refused app fails its
  deploy on that node, and `relish apply` names the path and the reason.

  The node checks each `source` again just before it builds every container,
  including the replacements of a rolling or blue-green deploy, and mounts the
  resolved path it checked, not the path as written. A `source` of
  `/srv/import/current` that is a symlink to `/srv/import/releases/v2` mounts
  `/srv/import/releases/v2`, and swapping the link afterwards doesn't change
  what's mounted, until the next deploy checks it again. Just before runc
  starts each container, including on a restart, the node opens the
  resolved path one component at a time without following any symlink, and
  has runc mount the directory or file it opened rather than the name. If
  someone who can write under a listed prefix has replaced a directory on
  that path with a symlink since the check, the container fails to start,
  with an error naming the path; it never gets what the symlink points at.
  A new real directory at the same path is still under the prefix you
  listed, so it's mounted. On a rootless node the node can't mount, so it
  checks the path again a moment before runc mounts it by name, and a
  symlink swapped into that last moment is still followed. List only
  directories whose contents you're happy for the app to see.
- **A token with a `[permission]` block needs `host-exec`** as well as
  `deploy` for an app with any `source` (see `security`).

A host-path volume is mounted `nosuid,nodev`, like a managed one: a set-uid
binary or a device node in the directory gives the app nothing, whoever put
it there. For a directory that really holds device nodes, say so on the
volume:

```toml
[app.capture]
image = "capture:1"

[[app.capture.volumes]]
path = "/dev/capture"
source = "/srv/capture-devices"
holds_devices = true    # mount without nosuid,nodev
```

`holds_devices = true` lifts both flags, so a set-uid binary in the
directory keeps its bit too (it still runs as the app's own user: containers
run with `noNewPrivileges`). The device cgroup still decides which devices the
container may open: one outside runc's default set (`/dev/null`, `/dev/zero`
and the like) needs the `devices` runtime knob naming it as well (see
`security`). Only a host path may say `holds_devices`: `relish apply` refuses
it on a managed volume. The node needs no setting of its own for it:
`allowed_host_paths` already decides which directories an app may mount, and
`noNewPrivileges` keeps a set-uid binary inert. A host-path `config_file` is
always mounted `nosuid,nodev`, with no opt-out: a config file is never a
device.

`relish lint` and `relish apply --dry-run` accept a `source`, since they can't
see any node's allowlist; `relish apply` prints a line for each one, reminding
you which nodes will mount it. Managed volumes and inline `config_file`
content need neither gate.

## Snapshots

When the volumes directory is on Btrfs, each managed volume is a subvolume,
`size` becomes a quota, and snapshots are instant copy-on-write:

```sh
relish snapshot create db --volume /var/lib/postgresql/data --name before-upgrade
relish snapshot list db
relish stop db
relish snapshot restore db before-upgrade
relish snapshot delete db before-upgrade
relish apply db.toml     # start it again
```

Restore overwrites the live volume, so stop the app first. On other
filesystems, snapshot commands fail with an error that names the two ways
out: put `[storage] volumes` on Btrfs, or have the app dump its own data to
the object store from a cron job. Restoring an archive works on any
filesystem ([Restoring onto any node](#restoring-onto-any-node)).

A managed volume lives on the node that runs its app, and snapshot commands
act there whichever node you send them to: the node that receives one asks the
council where the app's volume lives and forwards the request, with your own
credential, to that node. A stopped app's volume is wherever it last ran. A
copy of the volume that an app left behind on another node is never
snapshotted or restored by mistake. When an app with several replicas keeps a
volume on each of several nodes, send the command to one of those nodes; any
other node refuses it with a 409 that names them.

While a restore runs it owns the app's volumes: `relish apply` for that app,
automatic restarts, and any other snapshot command for it get a "retry
shortly" refusal (a 409) until the restore finishes. The restored volume keeps
the original's `size` quota. If Bun dies mid-restore, it finishes or rolls back
the swap when it starts again, so the app sees either its old data or the
restored data, never a missing volume. When it can't tell which copy is right,
it keeps every copy (`<volume>.restore-staged`, `<volume>.restore-old`), logs
`needs manual recovery`, and refuses to mount that volume until you move the
right copy into place and delete the `<volume>.restore.json` journal.

`relish snapshot list` reports an error, rather than a shorter list, when
snapshot metadata can't be read.

Taking a snapshot is two steps: Btrfs makes the read-only copy, then Bun
writes its metadata. A power cut between the two used to leave a copy nobody
could see, list, upload or prune, holding disk forever. Now Bun writes a
`<name>.pending` file before the copy and removes it after the metadata. When
it starts, and at the start of every scheduled sweep, it deletes any copy that
still has a `.pending` file and no metadata: nothing ever reported it as
taken. A copy with neither (made by hand, or left by Reliaburger 0.2.0 or
earlier) isn't Bun's to delete, so the sweep logs it each time instead. Look
at it, then remove it with `btrfs subvolume delete` if nothing needs it.

`--volume` must be one of the app's own managed volumes, named by its
container mount path. A custom `--name` is 1 to 128 characters from
`A-Z a-z 0-9 . _ -` and can't start with a dot. Anything else is refused with
a 400. Without `--volume`, `create` snapshots every managed volume of the app
under one shared name. Restoring or deleting that name then needs `--volume`
to say which copy you mean:

```sh
relish snapshot restore db 1752000000 --volume /var/lib/postgresql/data
```

For scheduled snapshots, optionally uploaded as archives to object storage:

```toml
[storage.snapshots]
interval_secs = 86400                 # 0 (the default) disables it
retain = 7                            # newest N per volume; at least 1 when scheduled
upload_url = "s3://backups/volumes"   # optional; file:// and gs:// too
upload_timeout_secs = 3600            # deadline for archiving, then for uploading, each snapshot
```

Object-storage credentials come from each backend's standard environment
variables in Bun's environment: `AWS_*` (including `AWS_REGION` and
`AWS_ENDPOINT`) for S3, `GOOGLE_SERVICE_ACCOUNT` or
`GOOGLE_APPLICATION_CREDENTIALS` for GCS (see "Backing up the council" in
`operations` for the full list).

Each sweep takes new snapshots, uploads every snapshot the destination hasn't
confirmed, then prunes past `retain`. A snapshot that hasn't reached the
destination is never pruned: if the store is down for longer than the
retention window, snapshots pile up on the node (Bun logs how many it's
keeping) and ship once the store is back. Change `upload_url` and the new
destination receives every retained snapshot. `relish snapshot list` shows
which destinations hold each one.

On a node in a cluster, a sweep snapshots only the apps the leader places on
that node, and an app with a standby only while the node holds the app's
writer lease ([Standby copies](#standby-copies)). A home cut
off from the cluster stops snapshotting an app with a standby when its lease
runs out, at most a minute after the cut and before the leader may fail the
app over, so it never archives a copy that someone else has since taken over.
A Bun that has just started snapshots nothing until the leader has answered
it. Bun logs each app it leaves out and why (`not snapshotting default/db: it
has a standby, and this node holds no writer lease for it; trying again every
minute`). An app left out only because the leader was out of reach is tried
again every minute, so a short outage at the wrong moment doesn't cost a day's
archive. Snapshots taken before any of that still upload. A Bun that isn't in
a cluster snapshots every volume it holds.

A stopped app isn't placed anywhere, so the sweeps leave it alone. Instead its
node takes one last snapshot when `relish stop` has stopped the replica, and
uploads it straight away, so the archive holds everything the app wrote. A
replica that `relish drain --force` stopped on its data leaves one too, on the
node you're draining, whether or not the app has replicas elsewhere. If Bun
restarts or loses the leader before the snapshot, it takes it once it's back;
if Bun restarts before the upload has finished, the next sweep uploads it.
Applying the app again, or uncordoning the node, puts it back on the schedule.

If the snapshot fails (the disk is full, say), the node tries four more times,
a minute apart, and stops trying if the app starts again or its home changes.
One that takes longer than a minute counts as failed, but is left to finish; a
node with several apps to snapshot waits a minute for all of them together, so
a disk that hangs doesn't keep its other apps waiting.
After the fifth failure it records a `stop` event, and `relish wtf` warns with
`last-snapshot-failed` until the app is deployed there again or you've run
`relish snapshot create`. Keep the volume until then: it holds the only copy
of what the app wrote last. The warning comes from the node's recent events, so
a restart of Bun clears it.

The last snapshot needs a schedule on that node (`interval_secs` above 0), and
has these limits:

- An app that moved (by `relish move` or `relish drain --move-volumes`), failed
  over or was restored to another node leaves none on the old one.
- `relish delete` takes none: once the app is gone, the cluster no longer
  knows which node held its current data. The volume stays on its node, but
  what the app wrote after the last sweep is in no archive. Run `relish stop`
  first, and delete the app once `relish snapshot list` shows the snapshot.
- A replica a scale-down retires leaves none, even one `relish drain --force`
  had stopped: scale down after `relish snapshot list` shows its snapshot.
- A stopped daemon set leaves none, because it has no home node.

Archives are streamed to a spool file in `<volumes>/.snapshot-spool` and
uploaded in 8 MiB parts, so a large volume doesn't need its size in memory.
The spool always leaves 5% of the volumes filesystem free, or 10 GiB on a
filesystem larger than 200 GiB; an archive that would cut into that reserve
fails and is retried on the next sweep. Objects land under
`<prefix>/<namespace>/<app>/<node>/<volume>/`: the archive is
`archives/sha256-<digest>.tar.gz.sealed`, and a JSON manifest in
`manifests/` names the snapshot, its volume, node and creation time. Two
nodes running the same app never overwrite each other's archives, and
neither does reusing a snapshot name.

### Sealed archives

Every archive is sealed with keys derived from the cluster master key, the
way council backups are, so a copy of the bucket alone doesn't give anyone
your data. The seal also records the cluster that wrote it. A node with no
`[security] master_key_path` still takes scheduled snapshots, but it uploads
nothing, and logs `snapshot upload disabled` at start to say why.

The same snapshot always seals to the same bytes, so an export retried after
a power cut lands on the archive that's already there instead of adding
another.

An archive keeps file contents, owners and groups, modes (setuid, setgid and
sticky bits included), modification times, symlinks (as links: the archive
never reads what one points at), hardlinks (one file with several names, not
several copies) and sparse files (holes stay holes). It leaves out extended
attributes, and with them ACLs, as well as sockets, FIFOs and device nodes,
which mean nothing without the process or the host that made them. Each
manifest lists both under `keeps` and `drops`.

The manifest also records what a restore needs before it opens the archive:
`cluster` (the root CA fingerprint `relish` shows as the cluster id),
`written_by` (the release), and under `volume` the `backend`, the
`size_bytes` the volume was created with and the container user (`owner`) it
was last handed to. Its `authentication` is an HMAC of the rest under a key
derived from the master key, and the archive's sealed header names the
snapshot it holds, so a restore refuses a manifest someone edited or pointed
at another app's or another snapshot's archive (`manifest_mismatch`). It
can't stop someone with write access to the bucket from deleting the newer
manifests, though, so "the newest snapshot in the bucket" is only as
trustworthy as the bucket's delete permissions.

What the seal doesn't hide: manifests are plain JSON, so anyone who can read
the bucket sees each archive's cluster id, node, namespace, app, volume
path, snapshot name and time, sizes, the volume's backend, size and owner,
and the release that wrote it. Object keys carry the namespace, app, node
and volume too. Only file names and contents are sealed. Archives written by
0.4.1 and earlier stay unsealed in the bucket until you delete them.

To see what a destination holds for an app, ask it directly:

```sh
relish snapshot list db --from s3://backups/volumes
```

It lists the archives every node uploaded for the app, newest first, with
the node, volume, snapshot and size, and the manifest key that names each
one. It reads manifests only, so it needs no master key and no running
cluster, the same as `relish council backups`, and so nothing it prints is
authenticated: anyone with write access to the bucket can change what it
shows. It strips terminal escapes from what it prints, and in `-o json`
marks every string as `untrusted`. A manifest it can't read, or one filed
under another app, node or volume than it names, is listed as `unreadable`,
with the reason, rather than left out. It reads at most 10,000 manifests of
up to 64 KiB each.

Archives are the one format meant to cross releases before 1.0: the release
after 0.4.2 will still restore 0.4.2's archives.

### Restoring onto any node

When a node dies with your database on it, or a volume goes bad, put the
newest archive back on whichever node you like:

```sh
relish stop db
relish snapshot restore db --from s3://backups/volumes --to node-2
relish move status
relish apply db.toml     # start it again, now on node-2
```

A restore is a cold move whose source is an archive rather than a node, so
`relish move status` and the timeline show it the way they show a move, with
`archive` where a move names its source. The target downloads each volume's
archive, checks it against its manifest, and unpacks it into private staging
beside the volume, made the way that node makes a volume: a Btrfs subvolume
or a loop-mounted image gets the `size` the app's spec gives the volume now.
Only once every volume is unpacked and synced does the council activate the
restore, which switches the staged copy in by rename and makes the target the
app's home at a new ownership epoch. A restore killed at any point leaves the
old volume or the restored one at the live path, never a half-unpacked one.

A restore leaves the app in the run state it had. A stopped app stays
stopped, with its home on the target and the archive's data at the live path;
`relish move status` says so when the restore completes, and `relish apply`
of the app starts it there. An app that was running (only possible when its
home is powered off, below) carries on running on the target.

It works onto any backend: unpacking needs no snapshots, so a Btrfs archive
restores onto a loop-ext4 or plain-directory node, and back.

Without `--to`, the leader picks a live node the app fits on, preferring the
one with the fewest placements. Without `--archive`, the restore takes the
newest snapshot that has a readable archive for every volume the app's spec
declares, so the volumes come back from one moment; if no snapshot covers
them all, name archives with `--archive`, once per volume, using the manifest
keys `relish snapshot list --from` prints. Archives of any other volume, such
as one the app no longer declares, are ignored, and naming one is refused.
It also skips any archive a node took after the app had moved off that node,
by a move, a failover or an earlier restore that the council still keeps a
record of, and prints each newer archive it skipped, with the reason. So
after a failover, a restore takes the new home's newest archive, or, if
the new home hasn't taken one yet, the newest one the old home took while it
was still the home. You can still name a skipped archive with `--archive`.
`relish snapshot rehearse` picks its archives the same way.

Read what it skipped before you rely on the choice, because the records have
limits:

- The app counts as moved from the moment the move was asked for, not from
  when it changed node. The old home can go on writing until then, so its last
  archives from that time are skipped although they were current. The time
  includes pulling the image on the target, so it can be minutes.
- An archive carries its node's clock and a move the leader's. If a home's
  clock is wrong, an archive taken near the move can land on the wrong side of
  it.
- The council keeps the last 50 finished moves. Deleting an app drops its
  records, and a council recovered from a backup has only those the backup
  had. Without a record, the newest archive wins, whichever node took it.

An app can also change node without a move: the scheduler places it afresh
once its home is decommissioned, or, after a stop, once the home no longer
matches the app's required labels. The records then don't say which archive is
current. If the last move on record didn't go to the app's present home, the
restore and the rehearsal refuse to choose, list what they skipped, and ask
for `--archive`. That includes an app whose failover target you've
decommissioned. It lasts until the app moves again.

A scheduled rehearsal of such an app fails until then, and the failure is the
honest answer. Don't silence it by writing an `--archive` into the schedule:
that rehearses the same archive every week and reports success, however old it
gets and whatever has happened to the newer ones. Either move the app
(`relish move`, which leaves a record that leads to its present home), or
rehearse it by hand for now: take the newest manifest key from the app's
present node out of `relish snapshot list db --from URL`, and pass that one.

`relish` lists the store with the credentials in its own environment, and
the target opens it with the credentials in the target's environment, as the
snapshot schedule does. A `file://` store must be at the same path on both.
The store URL takes no user, password, query or fragment (no presigned URLs):
it's kept in the move's record, which any unscoped token can read.
`relish move status` shows a scoped token its own apps' moves without the
store or the archive keys; the app's own events still name the store.

A restore is refused while the app runs on a node gossip can see: stop it
first, so nothing writes to the copy being replaced. "Dead" to gossip only
means gossip can't see the node. A node cut off from the rest of the cluster
looks exactly the same, and it keeps running the app and taking writes from
the clients on its side of the cut; nothing stops it, and when it rejoins,
the writes it took after the cut are in its old copy, which the restore has
made a tombstone, not in the restored volume. So whenever gossip can't see
the app's home, running or stopped, the restore needs your word that the node
is powered off:

```sh
relish snapshot restore db --from s3://backups/volumes --to node-2 --node-is-off node-1
```

`--node-is-off` must name the app's home, and is refused for a node gossip
still sees. The leader goes on once gossip has called the home dead for 30
seconds, so a restore you start sooner than that after the home died waits
out the rest in `requested`; after that, the target takes it within a couple
of seconds. An app with a standby runs under a writer lease, which a
home that's only cut off keeps for up to a minute after its last renewal, and
runs the app until it runs out. So its restore also waits in `state-ready`,
unpacking meanwhile, until the leader has granted the home nothing for the
lease and its 20-second margin (80 seconds from the home's last renewal, or
from the leader's takeover if it has changed since), and refuses the home's
renewals from then on. `relish move status` says how long is left ("waiting
42s for node-1's writer lease to run out"), and the timeline records the
wait. A home that keeps renewing isn't powered off: the restore never
activates, and is cancelled after ten minutes saying so. Meanwhile the
leader notes the wait's new end only once the noted one has passed, about
once a minute, so `relish move status` can show an end up to a minute
early, and the wait costs the council a handful of log entries, not one
per renewal
([#3335](https://github.com/reliaburger/reliaburger/issues/3335)). If leaders keep
changing (each counts from its own takeover) or a recovered council holds
its grants for that long, the restore is cancelled with a reason that says
so: run it again. The target of such
an app's restore must be able to stop it if its workload owner dies, as the
scheduler requires for any node it runs on. The record keeps the statement (`restore.home_off`), and the
audit trail and the timeline name it. The restore then goes on without the
home's fence and releases the dead home without a decommission; if the node
comes back, it finds the app's home elsewhere and stops it. Either way, the
old home's copy becomes a labelled tombstone
(`<volume>.move-tombstone-<id>-e<epoch>`), which `relish volumes` lists and
`relish volumes delete` removes, as a move's is. A copy already at the
target's live path, as in a restore onto the app's own home, is kept aside as
`<volume>.move-displaced-<id>`. Nothing removes it on its own: `relish
volumes` lists it as an orphaned volume, and `relish volumes delete` removes
it once you're sure you don't need it.

Only an app with one replica can be restored: each replica keeps its own copy
of its volumes, and a restore puts back one. The app needs an archive for
every managed volume, and the target needs the master key
(`[security] master_key_path`) to open them.

Before it downloads anything, the target checks the archive's header and the
manifest's authentication, then that the archive fits: its files in the
volume's `size`, and the download plus the files in the volumes filesystem's
free space, with a tenth to spare. The download is spooled beside the volume
on that filesystem, outside the volume's quota, and removed once the archive
is unpacked.

A restore that fails is cancelled with the reader's `code` on the record
(`relish move status -o json` shows it as `restore.failure`), leaving the
app's volumes as they were: a manifest it can't read, including one from
0.4.1 or earlier, whose archive isn't sealed (`manifest_unreadable`), or one
that's gone (`manifest_missing`); a manifest that doesn't match its archive
or its place in the store, or whose authentication doesn't hold under the
master key, as when someone with write access to the bucket edited it
(`manifest_mismatch`); an archive of another app or volume (`other_volume`);
an archive another cluster wrote (`other_cluster`); a missing archive
(`archive_missing`); one shorter than its manifest says (`truncated`); one
whose bytes don't match its digest or whose seal doesn't hold (`corrupted`);
one sealed under another master key (`wrong_key`); one bigger than the
volume's `size` (`volume_too_small`); one the volumes filesystem has no room
for, or that fills it (`no_space`); one that won't unpack (`unpack_failed`); a
target with no master key (`no_master_key`); and a store URL the target won't
open (`invalid_source`). For a damaged or tampered archive the reason suggests
naming an older one with `--archive`. An object store that doesn't answer is
tried again, from zero, up to five attempts in all, as for any move; the
sixth cancels the restore with a reason that names the store (`the restore
of default/db-0's volumes from s3://backups/volumes started again 5 times,
...`). Check that the store answers from the target, then run the restore
again. While it copies, `relish move status` counts what it has written in
bytes and in files, directories and links, as a move's copy does.

A snapshot counts as exported only once its archive and manifest are stored
and its receipt is written, so a power cut or a restart mid-upload just means
the next sweep exports it again. If the destination already holds something
at the archive's key that isn't that archive (cut short, or zeroed by a
`file://` destination that lost data), the sweep replaces it and logs
`replacing <key>`. On a `file://` destination it hashes an existing archive
before trusting it; S3 and GCS store objects whole, so there it checks the
size. A multipart upload cut off by a power cut leaves its parts on S3 until
a lifecycle rule aborts incomplete uploads, so give the bucket one.

### Rehearsing a recovery

An archive that uploads isn't yet a backup anyone has restored. A rehearsal
restores one, starts your app on it, checks it and throws it away, without
going near the app itself:

```sh
relish snapshot rehearse db --from s3://backups/volumes --validate pg_isready -U postgres
relish snapshot rehearsals db
```

It takes the newest snapshot with a readable archive of each volume the
app's spec declares (or the archives you name with `--archive`, as for a
restore), never the live volume. The
store URL follows a restore's rules (`file://`, `s3://` or `gs://`, with no
user, password, query or fragment), and the copy's node checks, before it
downloads anything, that each archive fits the volume and its free space, as
a restore's target does.

The council does the rest of the setting up. It builds a scratch copy of the
app from the spec it holds, creates a test lease with its own `rbtest-*`
namespace, records the rehearsal as running, and writes the copy into the
lease's namespace itself. The record keeps the copy's digest, and the
council admits no other spec for it: a copy with a different command, its
secrets put back, open egress or an ingress route is refused, so the
isolation below doesn't depend on whoever runs `relish`. The copy's node
provisions fresh volumes for it, as it does for `relish test`, and before
the copy first starts it unpacks each archive into one, with every check a
restore makes. Then the copy starts on the archive's data. An app is
rehearsed once at a time: a second rehearsal waits for the first to end.

The copy runs the app's image, command, inline config files, health check
and managed volumes, as one replica, and nothing that would let it act as
the app:

- no ingress route, and no connections from other namespaces: its service
  name is the lease namespace's, never one in your app's;
- none of the app's secrets (encrypted or provider values), so it runs with
  no credentials of its own. Inline config files go with it as written, so
  a password you put in one in plain text goes too;
- egress denied: its allowlist is its own loopback, so it can resolve names
  but connect nowhere outside the cluster. Denying egress needs a node that
  enforces egress allowlists (rootful runc with eBPF), and that same eBPF
  data path keeps the copy out of every other namespace, so it can't reach
  your app, its database or its queue either, whatever addresses its plain
  settings name;
- no `pre_stop` hook, runtime knobs, metrics scraping, placement
  preferences (it keeps required labels) or config files from host paths;
- no `[standby]` and no resilience goals: the copy is thrown away, so it
  keeps no copy of its own on another node.

`--allow-egress` runs the copy with the app's own allowlist instead, for an
app that must reach something to start, or a cluster whose nodes can't
enforce egress allowlists. Be careful with it: on a node without eBPF,
nothing keeps the copy away from the cluster's live apps, so a copy whose
settings name a live database or queue can reach it, and a member of a
clustered database (PostgreSQL with a replica, a Redis cluster) may try to
rejoin its live peers. The report lists that under what it didn't test.

Apps that run a host process (`exec` or `script`) can't be rehearsed: a host
process isn't held by the copy's namespace, egress or mounts the way a
container is. Nor can daemon sets, or apps with a host-path volume.

Once the copy is up (and has passed its health check, if it has one), the
rehearsal runs `--validate` inside it: exit status 0 passes. Without
`--validate`, starting and passing its health check is the check. The
record keeps only the command's program and a SHA-256 of the whole command
line, because the rest can hold a credential (`psql
postgres://user:password@...`) that anyone who may read the app's
rehearsals would otherwise see. Then `relish` releases the lease, which
stops the copy and removes its volumes, and waits until the cluster
confirms they're gone. A rehearsal whose cleanup isn't confirmed never
reports success: the council checks the lease itself, and a pass whose
lease is still there is recorded as `cleanup_unconfirmed`. The lease's own
expiry removes the copy later.

The report says what you'd want to know before the real thing:

- the **recovery point**, when the oldest restored archive's snapshot was
  taken, which is what a restore from these archives gets back to;
- how long the **restore** (pulling the image and fetching, checking and
  unpacking the archives), the **start**, the **check** and the **cleanup**
  took, as `relish` measured them;
- the **outcome**, and for a failure its code;
- what it **didn't test**: the ingress route, the secrets, anything outside
  the copy, and application consistency.

That last one matters. An archive is a snapshot of a running volume, so a
rehearsal proves the app starts on what a power cut would have left
(crash-consistent), not that a dump your app wrote is whole. A database that
recovers from a crash passes; one that needs a clean shutdown fails, and
that's worth knowing too.

A failure has a code. An archive that won't restore has the reader's
(`wrong_key`, `corrupted`, `truncated`, `manifest_missing` and the rest listed
under "Restoring onto any node"); otherwise `unschedulable` (no node could
place the copy), `start_failed`, `start_timeout` (not running after
`--timeout` seconds, 600 by default), `validation_failed` (the check exited
non-zero; the report quotes the end of its output, credentials redacted),
`validation_error` (it couldn't run), `cancelled` (you pressed Ctrl-C) or
`cleanup_unconfirmed`. `relish` exits non-zero for any of them.

If `relish` dies part-way, the copy stays until the lease expires, a few
minutes after `--timeout`. The rehearsal reads as running until then, plus
half a minute, and after that as `abandoned`, its cleanup confirmed once the
lease is gone. That includes a rehearsal whose copy passed its check but
whose `relish` died before it recorded the end: nothing proves the pass, so
it doesn't count as one.

The council keeps the last five rehearsals of each app. `relish snapshot
rehearsals` lists them, `relish inspect db` shows the last one, `relish wtf`
warns when the last one failed (`rehearsal-failed`), and the timeline has a
`rehearsal` event for each start and end.

To rehearse on a schedule, run it from a cron job. The job needs a `relish`
in its image, the cluster's address in `RELIABURGER_ENDPOINT`, a deployer token in
`RELIABURGER_TOKEN` (an encrypted value; see `security`) and the object
store's credentials:

```toml
[job.rehearse-db]
image = "registry.example/ops/relish:0.4.2"
command = ["relish", "snapshot", "rehearse", "db", "--from", "s3://backups/volumes", "--validate", "pg_isready", "-U", "postgres"]
schedule = "0 4 * * 0"
task_timeout_secs = 1800
```

A rehearsal needs a deployer token that may deploy the app (with
`--validate`, one not scoped to namespaces, since the check runs in the
lease's), the master key on the node the copy lands on (the same one a
restore needs), and the object store's credentials on that node and wherever
`relish` runs. It doesn't need `[testing] allowed_operations`: the council
creates the lease for the rehearsal itself, and only that lease's copy may
fill its volumes from those archives.

## Standby copies

A managed volume lives on one node, so when that node dies, its app waits for
it to come back. A standby is 0.4.2's answer for an app with one replica: a
second node keeps a recent copy of the app's managed volumes, and the app
states how old that copy may get.

```toml
[app.db]
image = "postgres:17"

[[app.db.volumes]]
path = "/var/lib/postgresql/data"
size = "10Gi"

[app.db.standby]
max_loss = "5m"          # the data-loss window this app accepts
```

`max_loss` is the most recent data the app accepts to lose if its node dies:
from `3m` to `24h`, written like the other durations (`"200s"`, `"5m"`,
`"1h"`). The copy is asynchronous. There's no synchronous replication, so a
failover loses whatever was written since the last complete copy, and the
promise is that this is bounded, stated in advance, and visible when it's at
risk. `max_loss` is the whole of it: the leader never fails an app over by
itself when it may lose more, and leaves that to you instead
([failing over](12_operations.md#failing-over-onto-a-standby)). Declaring a standby, or removing it, restarts the app once, because
a standby-protected app runs under a lease that keeps its node from writing
after a failover, and it has to start that way; changing `max_loss`
restarts nothing.

Why not shorter than three minutes? A new copy starts every half of
`max_loss`, and a node cut off from the cluster may go on writing for up to
a minute before its app is stopped. So half the window, the minute, and 30
seconds to send the copy and to notice that the node has gone have to fit
in it, and three minutes is the shortest window they do. `relish apply`
refuses a shorter one and says so. An app that writes more than its nodes
can send in about 15 seconds, or a cluster under heavy load, needs a longer
window: every extra minute gives the copy another 30 seconds. If sending one
copy takes longer than half the window, the next one is due before it has
arrived and the app copies without a break, so raise `max_loss`.

The leader picks the standby node and records it in the council, the
standby pulls each copy from the app's node, as below, and when the app's
node dies the leader starts the app on the standby's newest copy
([failing over](12_operations.md#failing-over-onto-a-standby)). An app that
only an operator should fail over says so:

```toml
[app.db]
image = "postgres:17"

[[app.db.volumes]]
path = "/var/lib/postgresql/data"

[app.db.standby]
max_loss = "5m"
failover = "manual"      # the default, "auto", lets the leader decide
```

The leader picks the standby node: another node that's ready, carries every
`placement.required` label of the app, has reported its volumes directory on
Btrfs and isn't cordoned or retired. It prefers one with room for the app
today, then the one holding the fewest standbys; it doesn't yet prefer
another failure domain, which waits for the app to be able to name one
(`spread_across`, #631). It reserves nothing on that node, so on a small
cluster a standby costs disk, not CPU or memory; the record says whether the
app would fit there today. A standby stays on its node while that node can
hold it: a node that reboots, or whose reports a new leader hasn't had yet,
keeps it. One that gossip has called dead for two minutes, or that's
retired, or reports its labels or Btrfs volumes gone, hands the standby to
another node, which starts again from a full copy. So does a move of the
app, or any change of who owns its replica. When the app lands on its own
standby, its old home becomes the standby if it can. When no node can hold
one, the standby is `lost`, with the reason.

Some apps can't have a standby, and `relish apply` refuses them by name:

- an app with more than one replica, an autoscaled app or a daemon set. A
  standby copies one replica's volumes; apps with replicas usually replicate
  their own data;
- an app with a host-path volume (`source`), whose data stays on its node,
  or with no managed volume at all;
- on a cluster where no node has its `[storage] volumes` directory on Btrfs,
  or for an app that already runs on a node without one. Only Btrfs gives a
  consistent copy of a volume that's being written, and every appliance node
  has it. Move such an app to a Btrfs node first (`relish move`). A leader
  that has just taken over and hasn't heard the nodes' capabilities yet
  answers 503: apply again in a few seconds;
- on a standalone node, which has no second node to hold the copy.

A policy `default` can't add `[standby]`: declare it on the app. An app with
a standby is placed only on nodes with Btrfs volumes, and when none can take
it, `relish apps` says so.

Every half of `max_loss`, counted on the standby's own clock from when it
asked for its last complete copy, the standby node asks the app's node for a new copy. That
node takes a read-only Btrfs snapshot of each managed volume and sends each
with `btrfs send`. The first copy is the whole volume; every later one sends
only what changed since the last copy both nodes hold. The standby receives
each stream into a directory of its own, with `btrfs receive --chroot`
confined to it, checks its SHA-256, flushes it to disk, and only then writes
a receipt: from that moment the copy counts, and the leader records it. A
copy cut short, by a dropped connection or a power cut on either node,
leaves the previous one as it was; the next try, after 30 seconds, gets the
same snapshot again if it's recent, rather than a new one. The flush is of
the standby's whole volumes filesystem (`syncfs`), so each volume copied also
writes out whatever other apps on that node have waiting, once per volume
per copy.

The volumes of an app are snapshotted one after the other, not at one
instant. For an app with one managed volume that doesn't matter: the copy is
the volume as a power cut would have left it, which a database is built to
recover from. For a database with its data and its write-ahead log on two
volumes, the two copies can be a moment apart, and it may refuse to start
from them; keep them on one volume. `relish apply` says so for every
standby app with more than one managed volume.

The copies live outside `relish snapshot`'s snapshots, so the snapshot
schedule's `retain` never prunes them: `<volumes>/.standby-cuts/` on the
app's node, `<volumes>/.standby/` on the standby (only root can read the
latter: a copy holds whatever the volume holds, setuid files, device nodes
and file capabilities included). Each side keeps the copy the leader last
recorded and the newest two after it. That last recorded copy costs the app's
node disk as the volume changes: Btrfs keeps every block it still shares with
the copy, so a standby that stays alive but can't copy (cut off from the
app's node) lets that grow toward the volume's own size, until it reconnects
or the leader replaces it. Neither node takes or receives a copy while its
volumes filesystem has less than 5% free (at most 10 GiB kept free).

A copy is app data, so a node sends one only to the standby the leader
named, proven by its node certificate, and the standby only takes one from
the app's node, proven the same way; a cluster without node certificates
needs `[security] allow_insecure_volume_transfer = true` on every node, as a
move does. Each volume sent is recorded in the audit log as
`standby.volume_sent`.

#### Watching a standby

`relish inspect APP` shows where the copy is and how old:

```text
  Standby:   standby on node-2, copy 2m 10s old (max_loss 5m)
```

The line says `seeding its first copy for ...` before the first copy lands,
`late: soon too old to fail over by itself` when the next copy should have
replaced this one, `too old to fail over by itself` once a failover might
lose more than `max_loss`, `no standby: ...` with the reason when no node
can hold one, and `the app wouldn't fit there today` when the standby node
lacks the room to run the app if it took over. A first copy sends the whole
volume, so it may take `max_loss` and an hour more before it counts as slow.
`relish apps` and `relish status` add the same line as a note under their
tables for every app whose copy is late, which has no standby, or whose
first copy is slow, and `relish wtf` reports them as `standby-stale`,
`standby-lost` and `standby-seeding-slow` warnings.

A copy is too old one minute before `max_loss`, because the app's node may
write for that minute after it was last heard from. From a `max_loss` of
`5m` up it's late some time before that, so you hear of it while the app
still fails over by itself. A shorter window has no room for an early
warning, and there a copy is late only once it's too old:

| `max_loss` | A copy starts every | Late after | Too old after |
|---|---|---|---|
| `3m` | 1m 30s | 2m | 2m |
| `5m` | 2m 30s | 2m 50s | 4m |
| `10m` | 5m | 7m | 9m |
| `1h` | 30m | 44m 30s | 59m |

The app's node writes into its own metrics, every collection tick and for
each app it's the home of, labelled `app="namespace/name"`:
`reliaburger_standby_copy_age_seconds`, `reliaburger_standby_copy_age_ratio`
(the age over `max_loss`) and `reliaburger_standby_copy_late_ratio` (the age
over the one at which it's late) once a copy is recorded;
`reliaburger_standby_seeding_ratio` while a first copy is on its way (how
long, over `max_loss` plus an hour); `reliaburger_standby_lost`, 1 while no
node can hold one; and `reliaburger_standby_new_volume`, 1 while the app
runs on a new volume and its standby keeps the old one (below). It computes
the ages as it writes them, so they keep growing while it can't reach the
leader. It's the app's node, not the standby, because the alerts matter most
when the standby is the node that's cut off. Four built-in alerts read them:
`standby_stale` (the late ratio above 1), as soon as it's evaluated;
`standby_seeding_slow` (the seeding ratio above 1) and `standby_lost`, once
they've held for a minute; and `standby_new_volume`, after five (see
`observability`). An alert can take 70 seconds to fire, so `standby_stale`
comes before the copy is too old from a `max_loss` of `5m` up, and up to 70
seconds after it with a shorter one.

A series the node stops writing ends with one sample of 0: after a failover
the old home, back on the network, is no longer the app's home, and its
`standby_stale` (it went on counting the age while it was cut off) resolves
at its next evaluation, within 30 seconds, rather than firing on for minutes
(and showing in `relish wtf` as `alerts-firing`) while `relish inspect` shows
a fresh copy
([#3364](https://github.com/reliaburger/reliaburger/issues/3364)).

`relish wtf` also warns, as `volume-unprotected`, about every app that runs
one replica with a managed volume, has no `[standby]`, and whose node's
snapshot schedule uploads no archives (`[storage.snapshots] interval_secs`
with an `upload_url`): if that node dies, the volume goes with it.

A node that held an app's standby keeps the copies it received after the
leader hands the standby to another node, or loses it, for as long as no
node holds a recorded complete copy: while the new node seeds, those copies
may be the only ones there are. It deletes them 10 minutes after the leader
releases them: another node now holds a complete copy, or the app or its
`[standby]` is gone. The app's node deletes the snapshots it took for its
standby 10 minutes after it stops being the app's node. A node that
restarts (a power cut, say) counts those 10 minutes again from its start,
and looks for such copies even when it no longer takes part in any standby.

If the app's node is written off (decommissioned) and the scheduler starts
the app afresh on another node, the standby node included, the new volume
starts empty. The standby doesn't copy from it: that would replace the last copy of the old
volume with copies of an empty one. The leader keeps the newest complete
copy, and the node holding it, whether that node is still the standby, a
new standby is still seeding, or none can hold one. `relish inspect` says
so, `relish wtf` reports `standby-new-volume` (and says when the node
holding the copy is down too), and the app's new node writes
`reliaburger_standby_new_volume`, which raises the `standby_new_volume`
alert after five minutes (a move's placement can reach a node a moment
before the epoch it hands the replica). The standby stops copying from the
written-off node.

The old copy then stays until you drop `[standby]` from the app or delete the
app. Moving the app, draining its node, restarting a node and restoring a
snapshot leave it alone, and it stays when the app goes back to its old node
too, since that node may have come back with an empty disk. All that time **the
volume the app runs on has no standby: if its node dies, neither copy takes
over by itself**, and `relish volumes failover` is refused, because starting
from the old copy would throw away what the app wrote since. To give the
volume a standby:

1. Copy the old volume's files out (below).
2. Only then drop `[standby]` from the app, which deletes the old copy.
3. Apply the app with `[standby]` again.

Retiring the node that holds the old copy takes the copy with it: `relish
decommission-node` names each app that lost one, and the files are then only on
that node's disk.

One case holds a copy that isn't the last: you restore a stopped app onto
another node, 50 or more other moves finish, and only then do you start it. The
leader has forgotten the restore by then and can't tell it from an empty start,
so it keeps the old copy and the app runs without a standby. The same three
steps give it one
([#3473](https://github.com/reliaburger/reliaburger/issues/3473)).

So when an app's node dies for good, mind the order:

1. Fail the app over, or wait until the leader has. Once the node is powered
   off, `relish volumes failover db -n default --yes` starts the app from its
   copy.
2. Then decommission the node.

The other way round, the app starts empty, and `relish volumes failover`
refuses the copy from then on. You can only take the files out by hand, as
below.

The same goes for a volume made again in place, on the app's own node: a
replaced disk, a wiped volumes directory, or a node reinstalled under the
same name. Each volume gets a random identity when it's created, kept in
its record beside it (`relish snapshot restore` keeps it), and every copy
carries the identities of the volumes it was cut from. The leader refuses
to record a copy of a volume with another identity at the same ownership
epoch, so the last copy of the old volume stays the recorded one, and notes
it: `relish inspect` and `relish wtf` (`standby-new-volume`) say `new volume
in place at <node>`, `reliaburger_standby_new_volume` carries
`in_place_at="<node>"`, and the standby stops copying. To start copying the new
volume, copy the old one's files out first, then drop `[standby]`, which
deletes the old copy, and apply it again. A move carries the volume
and hands the replica a new epoch, so it isn't refused. `relish volumes
failover` is still accepted here, and throws away what the app wrote since the
volume was made again. The leader also
refuses a copy that leaves out a volume the last complete one has, unless
the app no longer declares it.

Before you drop `[standby]` from such an app, decide whether you need the
old data. Reliaburger uses a standby copy only to fail the app over onto
it; there's no command to restore from one. With root on the node holding it, the
copy is a read-only Btrfs subvolume under
`<volumes>/.standby/<namespace>/<app>/`, one directory per volume and cut,
beside each whole cut's `<cut>.receipt.json`; the receipt with the highest
sequence names the newest. Copy its files out (`cp -a`), or `btrfs
subvolume snapshot` it to a writable copy, first: dropping `[standby]`
deletes it 10 minutes later.

One known gap: if the council is restored from a backup taken before the
app had `[standby]`, the restored record doesn't know about the copy, and
the node holding it deletes it 10 minutes later, like any copy the leader
doesn't list. Take the copy out first, as above.

