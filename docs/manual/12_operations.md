# Upgrades, GitOps and backups

The day-two jobs: moving to a new version, letting a Git repository drive the
cluster, and getting the council back when everything else has gone wrong.

## Upgrading bun

`relish upgrade` rolls a new `bun` across the cluster: workers first
(`--parallel` at a time), then council members one by one, the leader last.
The new binary adopts running workloads without restarting them, and one that
crash-loops on boot reverts to the previous version by itself, even one that
exits before it has read its config. It counts each start, and after
`[upgrades] max_boot_attempts` + 1 failed starts it puts the previous version
back. A new binary must also stay up for `[upgrades] boot_grace_secs` (30)
once it answers `/v1/version`, and in a cluster rejoin gossip within
`[upgrades] gossip_rejoin_secs` (60), or the node reverts. Rejoining means a
peer has heard from the new process. A node with no live peer when its
upgrade started (a one-node cluster, or the last node standing) has nobody to
hear from, so it counts as rejoined once it leads its own council instead. A
node that had peers at the start still needs one of them after the swap, so a
node cut off mid-upgrade reverts rather than committing unseen. The node
records which case it's in before the swap, so a one-node cluster on 0.3.5
or later upgrades itself to a later release with the same cluster formats.
0.3.5 changes the formats, so a 0.3.4 cluster, one node or more, is
reinstalled to get it. Adopted
replicas stay on their node: while a restarted bun's subsystems are still in
their first start, the leader keeps that node's placements and places nothing
new there. (Up to 0.2.3, a bun restart in a multi-node cluster could move its
replicas to another node, #1449.)

Until 1.0 it works only between builds of the same format. Every build speaks
one cluster protocol and one state format (`bun --compatibility` prints them),
and a node takes only a binary with its own pair. Every release from 0.1.0 to
0.2.2 changed one or the other, so none of them can roll onto the release
before it: moving between them means a fresh cluster, as described below.
0.2.3 is the only one so far that kept its predecessor's pair, and a 0.2.2
cluster rolled onto it in place. 0.2.4 changes both again, so a 0.2.3 cluster
moves to it as a fresh cluster.
`relish upgrade` is for a later build with the same pair, such as a patch release that doesn't
change a format, or your own rebuild. `relish upgrade check` tells you which
case you're in.

```sh
relish upgrade check                  # is there a newer release, and can it roll?
relish upgrade plan v0.2.1            # the rolling order and an estimate
relish upgrade start v0.2.1 --external-key keys/release.key
                                      # download, countersign, verify, roll
relish upgrade start --binary ./bun-v0.2.1   # a local, countersigned binary
relish upgrade status
relish upgrade resume                 # continue a paused upgrade
relish upgrade abort                  # end a paused upgrade that moved no node
relish upgrade rollback v0.2.0        # also replaces a paused upgrade
```

To see what a node runs, ask it. `bun --version` and `relish --version` print
the version and the commit it was built from, such as `bun 0.1.0 (3fcb1fd)`,
and so does bun's first log line. Two builds of the same version can hold
different code; the commit tells them apart. `GET /v1/version` has the full
commit in `commit`, next to `version` and `binary_sha256`.

It needs three things on every node:

- **A supervisor that restarts bun whenever it exits**, such as systemd with
  `Restart=always`. Bun replaces itself with the new binary in place, and
  recovering from a bad one depends on being started again. `on-failure`
  covers every exit bun makes on purpose; `always` also covers a release that
  exits cleanly while it's being verified. The quickstart uses `always`.
  Bun also exits non-zero on purpose when its council Raft core stops or
  its agent loop, which supervises every workload, ends or panics; the
  restarted bun adopts the workloads still running.
- **A writable binary directory.** Bun keeps `bun-vX.Y.Z` files beside its
  own binary and makes `bun` a symlink to the active one, with the previous
  versions kept for rollback (`[upgrades] retain_versions`, default 3). A
  plain `bun` binary is fine: the first upgrade copies it to `bun-vX.Y.Z` and
  turns `bun` into the symlink.
- **Two signatures for network upgrades**: the release's, checked against the
  key compiled into the running binary, and your own, from the key you name in
  `[upgrades] external_signing_key`. Generate that keypair with
  `relish dev keygen --out keys/` (or
  `openssl genpkey -algorithm ed25519 -outform DER -out operator.key`) and
  countersign each release binary with
  `relish dev countersign-binary --external-key keys/release.key bun-v0.2.1`.
  That adds your signature to the release's `bun-v0.2.1.sig` and leaves the
  release signature as it is; it also prints the `ed25519:…` public key to
  put in node.toml.

Published release metadata carries only the release's signature, never yours,
so the version form needs your key or your envelope. With
`--external-key keys/release.key`, relish countersigns each binary it
downloads before pushing it. Or countersign the downloaded binary yourself and
pass the envelope with `--sig bun-v0.2.1.sig`, which works when every node
runs on the same platform. Without either, `start` stops before it downloads
anything and says so.

relish downloads the build for the platform each node reports
(`platform` in `GET /v1/version`, such as `linux-aarch64`), not for the
machine relish runs on: from a Mac it still fetches the Linux builds the nodes
need. A cluster that mixes architectures gets one build per platform, each
node fetches its own, and `start` refuses before recording anything if the
release has no build for one of them.

`relish upgrade start --binary ./bun-v0.2.1` rolls a local binary instead of
downloading one, with its signatures in `bun-v0.2.1.sig` beside it (or
`--sig`). On a single node that's an air-gapped upgrade and needs only the
release signature. In a cluster the other nodes fetch the binary from the
registry, which counts as the network, so every node wants both signatures:
countersign it first. One local file is one platform's build, so the cluster
form refuses `--binary` when the nodes run on more than one platform.

relish asks the node it's connected to whether it belongs to a cluster
(`GET /v1/upgrade/cluster`). Only the node's own answer that it has no
council makes `start`, `status` and `rollback` act on that single node. Any
other failure, such as a timeout or a 5xx, stops the command with that error:
an upgrade that silently fell back to the connected node alone would skip the
rolling order, the quorum checks and the run record. On a single node, a
downloaded binary is staged in a fresh directory only relish's user can open,
and removed once the node has answered. So bun has to be able to read it: run
bun as root, or as the same user that runs relish. Otherwise download and
countersign the binary yourself and use `--binary` from a path bun can read.

relish pushes the binary to the registry of the node it's connected to and
tells the other nodes to fetch it from that node's cluster address. From a
laptop running a `relish local` cluster, the push goes through the registry
forward and works without flags. `--registry host:port` names one address for
both the push and the fetch.

Only the leader records and walks an upgrade, but you don't have to find it.
A council node that isn't the leader passes `start`, `resume`, `abort` and a
cluster `rollback` on to the leader with your own credentials, so the leader
checks your permissions as usual. The binary still goes to the registry of
the node you're connected to. A worker outside the council passes the calls
on too, but relish builds the `start` and `rollback` plans from the node list
of the node it's connected to, and a worker's list doesn't say which node
leads, so the leader refuses the plan. Run those two against a council node.

`start` refuses a candidate with the version the nodes already run but
different bytes: build it with a new version instead. If the bytes are
identical it reports that there's nothing to do. Moving to an older version
needs `--allow-downgrade` (note that `v0.2.0-rc.1` is older than `v0.2.0`);
`relish upgrade rollback` goes back to a retained version without it.

`start` also asks every node whether it can verify a cluster upgrade. A node
without `[upgrades] external_signing_key` would refuse the binary, so `start`
fails there and names the node, and nothing is recorded.

A cluster whose council has exactly two voters can't roll at all: taking
either one down for its swap leaves one, short of the two a quorum needs.
`start` and a cluster `rollback` refuse it and ask for a third node. Once a run
has started, losing a voter makes it wait in the council phase instead, and
the leader logs `cluster upgrade ... waiting: N of M voters alive`.

Then the leader does what every node will do with the candidate: it fetches
the binary from the registry, checks both signatures and runs
`bun --compatibility` on it. A release with a different protocol or state
format can't join the cluster, so `start` fails with both pairs and nothing is
recorded:

```text
refusing to upgrade to v0.2.0: incompatible binary: found protocol 51, state 68; this cluster (reliaburger v0.1.6 (…)) needs protocol 46, state 63. …
```

From 0.3.4 `bun --compatibility` also prints the binary's own version, and
the check refuses a binary that says it's a different version from the one
you asked for, such as `bun-v0.3.1` copied in as `bun-v0.3.5`. The signatures
prove the bytes are a release, not which release. A binary from before 0.3.4
doesn't say its version, so it can only be a downgrade and needs
`--allow-downgrade`. If a swapped-in binary still turns out to be neither the
old nor the new version, the node reverts to the old one by itself.

The candidate gets 60 seconds to answer. It normally takes milliseconds, but
on macOS the first run of a new executable waits while the system assesses
it: about a second for a release `bun`, and longer while the host is starting
other new programs. A candidate that doesn't answer in time is refused, and
the message says how far it got, for example `compatibility query timed out
after 60s (launched as pid 4242 after 2ms, no output, still running)`.

From 0.2.0 the release metadata names each release's pair (`compatibility` in
`metadata.json`), so relish can tell sooner. `relish upgrade check` reports a
release with another pair as needing a fresh cluster instead of offering the
command, and `relish upgrade start <version>` refuses it before downloading:

```text
v0.2.1 changes the cluster formats (protocol 51 -> 52, state 68 -> 69), so it needs a fresh cluster, not `relish upgrade start`; see …
```

A cluster `rollback` never downloads anything: each node goes back to a binary
already in its binary directory. So the leader first asks every node which
versions it holds (`installed_versions` in `GET /v1/version`) and refuses a
version any of them lacks, naming those nodes:

```text
cannot roll back to v0.1.0: it is not installed in the binary store on node node-2, node node-3. …
```

A node that ran or was upgraded from a version keeps it, up to
`[upgrades] retain_versions`.

A node that refuses or reverts pauses the upgrade, and a paused upgrade blocks
every new `start`. There are three ways on: fix the cause and
`relish upgrade resume`; `relish upgrade abort`, which ends the upgrade when no
node has moved to the new version yet; or `relish upgrade rollback <version>`,
which replaces the paused upgrade and walks every node, moved or not, back to
that version. `abort` refuses once a node has moved, and says which, because
ending the upgrade then would leave the cluster on two versions.

Rolling upgrades need matching protocol and state formats; `bun --compatibility`
prints what a binary supports. Nothing is migrated before 1.0.0: a release
that changes either format needs a fresh cluster. 0.1.1 is one: it moved the
state format from 44 to 46, so a 0.1.0 cluster refuses it and stays on 0.1.0
([upgrading from 0.1.0](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-010)).
0.1.2 is another: it moved the protocol to 28 and the state format to 47, so a
0.1.1 cluster refuses it too
([upgrading from 0.1.1](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-011)).
So is 0.1.3: protocol 33 and state format 49. A 0.1.2 cluster's leader refuses
it before recording a run, with the message above
([upgrading from 0.1.2](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-012)).
And 0.1.4: protocol 34, state format still 49. A 0.1.3 cluster's leader
refuses it the same way
([upgrading from 0.1.3](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-013)).
And 0.1.5: protocol 40 and state format 58. A 0.1.4 cluster's leader refuses
it the same way
([upgrading from 0.1.4](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-014)).
And 0.1.6: protocol 46 and state format 63. A 0.1.5 cluster's leader refuses
it the same way
([upgrading from 0.1.5](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-015)).
And 0.2.0: protocol 51 and state format 68. A 0.1.6 cluster's leader refuses
it the same way, and moving means recreating the cluster, which loses
everything the council held
([upgrading from 0.1.6](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-016)).
And 0.2.1: protocol 52 and state format 69. A 0.2.0 cluster's leader refuses
it the same way
([upgrading from 0.2.0](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-020)).
And 0.2.2: protocol 53 and state format 70. A 0.2.1 cluster's leader refuses
it the same way
([upgrading from 0.2.1](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-021)).
0.2.3 keeps 0.2.2's pair, protocol 53 and state format 70, so it's the first
published release a cluster can roll onto in place. The walk works, but
each node's app replicas restart, and may move, as that node upgrades
([#1449](https://github.com/reliaburger/reliaburger/issues/1449), fixed in
0.2.4; [upgrading from 0.2.2](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-022)).
And 0.2.4 changes the pair again: protocol 55 and state format 72. A 0.2.3
cluster's leader refuses it the way a 0.2.1 cluster refused 0.2.2
([upgrading from 0.2.3](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-023)).
0.2.5 moves it once more, to protocol 56 and state format 73, and a 0.2.4
cluster's leader refuses it the same way
([upgrading from 0.2.4](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-024)).
0.2.6 moves the protocol to 57 and keeps state format 73, and a 0.2.5
cluster's leader refuses it too
([upgrading from 0.2.5](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-025)).
0.2.7 keeps 0.2.6's pair, protocol 57 and state format 73, so a 0.2.6
cluster can roll onto it in place
([upgrading from 0.2.6](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-026)).
0.2.8 moves the pair to protocol 58 and state format 74, and a 0.2.7
cluster's leader refuses it
([upgrading from 0.2.7](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-027)).
0.3.0 moves the pair to protocol 60 and state format 76, and a 0.2.8
cluster's leader refuses it; its fresh cluster also keeps the root CA
offline
([upgrading from 0.2.8](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-028)).
0.3.1 keeps 0.3.0's pair. 0.3.2 moves the protocol to 61 and keeps state
format 76, and a 0.3.1 cluster's leader refuses it
([upgrading from 0.3.1](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-031)).
0.3.3 keeps 0.3.2's pair, protocol 61 and state format 76, so a 0.3.2
cluster can roll onto it in place
([upgrading from 0.3.2](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-032)).
0.3.4 moves the pair to protocol 62 and state format 77, and a 0.3.3
cluster's leader refuses it
([upgrading from 0.3.3](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-033)).
0.3.5 moves the pair to protocol 63 and state format 78, and a 0.3.4
cluster's leader refuses it
([upgrading from 0.3.4](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-034)).

A laptop cluster says the same thing when you rerun the quickstart installer
from a newer release over it. Its saved record names the release that set it
up, so setup refuses and names both versions:

```text
cluster "laptop" was set up with v0.1.0, and this installer is v0.1.1. Before 1.0, a release that changes the cluster's protocol or state format can't take over an older cluster: run `relish local destroy --yes` and set it up again, then re-apply your apps. …
```

### Carrying your configuration to a fresh cluster

From 0.3.6, `relish cluster export` writes what you declared on a cluster as
the TOML `relish apply` takes, and `relish cluster import` applies it to
another. So crossing a format change doesn't depend on having kept every
file you ever applied:

```sh
relish secret keygen --out export.key      # once: prints the public key, age1…
relish cluster export prod-export --seal-to age10vfftdwus47pahduz3u0yhv3c7x5ns9aaxu5e2yu8dlact0jheqq5shdwq
# set up the new cluster and point relish at it, then:
relish status                              # check it names the new cluster
relish cluster import prod-export --key export.key
```

Pass `--seal-to` the public key `keygen` printed (yours, not the one above),
not the file: the file holds the private half. Lost the printout? The file's
first line, `# public key: age1…`, has it. Keep `export.key` somewhere safe and
apart from the export: anyone with both can read every secret.

"Point relish at it" depends on the cluster. A laptop cluster is
`relish local destroy --yes` and `relish setup --quickstart` again, and relish
follows the new one. On servers, it's the steps in `cluster-basics`, then the
new cluster's endpoint, CA and first admin token. The import applies to
whichever cluster relish talks to, which is why `relish status` comes first.

The export needs an Admin token for the whole cluster; the import needs one
that may apply everything in the export, so on a new cluster use its first
admin token. Export from a cluster, not a standalone node: a standalone node
keeps no cluster configuration, so keep and re-apply the files you gave it.

The export holds apps, scheduled jobs, namespaces with their quotas,
permissions, policies and failover addresses, in one directory per namespace:

```text
prod-export/
  manifest.toml               export format, the secrets' key, what was left out
  cluster.toml                namespaces, permissions, policies, addresses
  namespaces/prod/apps.toml
  namespaces/prod/jobs.toml
```

It changes nothing on the old cluster, though the audit log records it, and
it takes an unscoped Admin token. Each app is written as you declared it, so
policy defaults and image digests are filled in again on the new cluster.

Secrets travel sealed to the key you pass with `--seal-to`: never to the old
cluster's keys and never in plaintext, so the directory is safe to keep in
git. The import opens them with the private key and seals each one to the new
cluster's key before it applies it, and it refuses the wrong key before
applying anything. Without `--seal-to` the export drops every secret, names
each one, and says how to export again with a key. `age-keygen` makes a key
just as well. A sealed export isn't for `relish
apply` on its own: its secrets open with your key, not a cluster's.

It's a copy of configuration, not of the cluster. The command prints what it
left out, and `manifest.toml` keeps the list: one-shot jobs (applying one runs
it again), deploy hooks (declare them again with their apps), stopped apps
(they start again), the autoscaler's adjustments and the GitOps settings, and
the state no export carries: tokens, deploy history, volumes' data and
snapshots, images in the built-in registry, job runs, logs and metrics,
proposals and leases, and the cluster's own CAs and keys. Move volume data
with [snapshots](11_images-and-volumes.md#snapshots) and images with your
build pipeline. Running the import again is safe: it applies the same
configuration again. Apps with secrets roll once more, though, because each
import seals their values afresh and the new ciphertext counts as a change.

`manifest.toml` carries `format = 1`, the export's own version, not the
cluster's protocol or state format. A cluster format change doesn't touch it,
so an export from 0.3.6 imports into 0.4.0. An import refuses a format it
doesn't know and says which one it reads.

### A walk through an upgrade

The same steps in order, for a three-node cluster moving to a release that
keeps its formats (`v0.2.1` stands for that release). Only one published
pair rolls, 0.2.2 to 0.2.3, and its
[record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-10-29-rolling-walk-0.2.2-to-0.2.3.md)
has the commands we ran. There's no script for this walk: run it when your
cluster and the release share a pair.

1. Check that it can roll. `upgrade check` compares the release's pair with
   the cluster's; `bun --compatibility` on the downloaded binary says the
   same thing locally. With `-o json` the answer is a `verdict` field
   (`up_to_date`, `available`, `needs_fresh_cluster`, `no_artefact_for_node`
   or `no_artefacts`), with the `command` to run when one is available.
   `relish agent upgrade-check` asks the same question for an agent, and
   adds `relish wtf`'s critical findings, the council's quorum and version
   skew ([Working with an AI agent](16_working-with-an-ai-agent.md#before-an-upgrade)).

   ```sh
   relish upgrade check
   relish -o json upgrade check
   relish agent upgrade-check
   ```

2. Make your countersigning key, once. Put the `ed25519:…` public key it
   prints in every node's `[upgrades] external_signing_key` and restart them.

   ```sh
   relish dev keygen --out keys/
   ```

3. Read the plan: workers first, then council members, the leader last.
   `plan` reads the live cluster, and if it can't reach it, it says why and
   stops rather than guess. `--cluster-size N` plans a cluster of N nodes
   without asking one.

   ```sh
   relish upgrade plan v0.2.1
   relish upgrade plan v0.2.1 --cluster-size 8
   ```

   A node gossip has `dead` or `left` can't take a binary, so the run leaves
   it out. `plan` lists such nodes under their own heading, `start` prints
   `not upgrading 1 node that is down: node-5 (dead); it will still run its
   current version when it returns`, and `status` names every member the run
   didn't cover, with "on 7 of 8 nodes" once it's finished. A node that comes
   back runs its old version, and `relish wtf` shows `version-skew` until you
   upgrade it. A node that joins while the run is going is left out too.

4. Start it. relish downloads each node's build, countersigns it with your
   key and pushes it to the cluster's registry; each node fetches it, checks
   both signatures and swaps itself.

   ```sh
   relish upgrade start v0.2.1 --external-key keys/release.key
   relish upgrade status
   ```

5. Confirm every node runs the new commit, and that each one is the
   published build, byte for byte. `relish verify` checks every node's
   binary against the release's SHA-256 and its signature, and exits `0`
   only when they all match ([is this the
   release?](#is-this-the-release)).

   ```sh
   relish nodes
   relish wtf
   relish verify
   ```

6. If a node refused or reverted, the upgrade pauses. Fix the cause and
   resume, end it if no node moved yet, or walk every node back.

   ```sh
   relish upgrade resume
   relish upgrade abort
   relish upgrade rollback v0.2.0
   ```

### Is this the release?

`relish verify` checks that the running cluster is exactly the published
release, byte for byte. It asks every node which `bun` it runs and the SHA-256
of that binary, and compares it with the hash the release's `metadata.json`
publishes for that version and platform. The release key signs a binary's
bytes, not its hash, so `verify` downloads each build the nodes run, once, and
checks its Ed25519 signature against the release keys compiled into `relish`.
The metadata isn't signed, and doesn't need to be: a node passes only against
bytes the release key signed, so a metadata host that lies can make the check
fail, never pass. It also checks that every node runs the same version, and
checks the `relish` running it against `cli-metadata.json` the same way. It
changes nothing.

```sh
relish verify
relish -o json verify
```

It exits `0` when everything matches, `1` for a mismatch and `3` when evidence
is missing. With `-o json`, or as `relish agent verify`, `verdict` is
`verified`, `mismatch` or `unknown`, and each entry in `reasons` has a `code`:

| Kind | Codes |
|------|-------|
| Mismatch | `hash_mismatch` (a node's binary has drifted), `bad_signature`, `artefact_mismatch` (published bytes that don't match their metadata), `version_skew`, `unpublished_version`, `no_artefact`, `relish_mismatch` (a development build of `relish` is one) |
| Missing evidence | `metadata_unavailable`, `cluster_unreachable`, `node_unanswered` (a dead node too), `platform_unknown`, `hash_unreported`, `signature_unchecked`, `relish_unchecked` |

A mismatch outranks missing evidence, and missing evidence is never
`verified`. `nodes` gives every node's `version`, `platform`, `sha256` and
`published_sha256`, and whether its `hash` and `signature` checks `pass`,
`fail` or stayed `unchecked`; `relish` is the same for the CLI, and
`trusted_keys` names the keys the signatures were checked against.

On a cluster without internet, download the release's files on a machine that
has it and carry them over. `--metadata` turns the network off; `--artefacts`
holds the `bun-<platform>` binaries for the signature check and
`--cli-metadata` the metadata for `relish`. Leave one out and that check stays
`unchecked`, so the verdict is `unknown`, and the reason names the flag.
`--release-url` points at a mirror of the release downloads instead.

```sh
gh release download v0.4.2 --repo reliaburger/reliaburger --pattern metadata.json --pattern cli-metadata.json --pattern 'bun-*' --dir release
relish verify --metadata release/metadata.json --cli-metadata release/cli-metadata.json --artefacts release
```

What it can't prove: a node reports its own hash, so a node someone has taken
over can lie, and so can a `relish` someone has replaced. Check `relish`
itself with `gh attestation verify` first ([checks a stranger can
run](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#checks-a-stranger-can-run))
if that matters to you. `relish mcp` doesn't offer `verify` as a tool: it
reaches past the cluster API to the internet, and its flags read local files.

### When bun refuses its data directory

Swap in a binary with a different state format and bun won't start. The first
line says what it found and what it needs, so even a truncated journal line
carries it:

```text
incompatible state format: found 63; this binary (reliaburger v0.2.0 (465fdeb)) needs 68. Pre-1.0 builds don't migrate state: …
```

A join between mismatched binaries fails the same way, starting
`cannot join: incompatible cluster formats: found protocol 28, state 47; …`.
The refusal is deliberate and leaves the data untouched. You have two ways on:
run the release that wrote the data (`bun --compatibility` on a candidate
tells you its pair), or move the data directory aside and recreate the
cluster. Don't write a new `state-format.json` by hand; the stamp is the only
thing standing between the new binary and data it can't read. The policy is
in [docs/releasing.md](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#compatibility-before-100).

## Taking a node out of service

A kernel wants patching, a disk wants swapping, a box wants moving to another
rack. Three commands take a node out of service and put it back:

```bash
relish cordon node-2
relish drain node-2 --timeout 30m
relish drain status node-2
relish uncordon node-2
```

`node-2` stands for the node's name as `relish nodes` lists it. On a
quickstart cluster that looks like `rb-b61af60035e1-2`: the `node-2` and `2`
that `relish local stop` takes are its own shorthand for the VMs on your
laptop, and the cluster doesn't know them. A name the cluster doesn't have
gets a refusal that lists the ones it does:

```text
no live node named node-2: the live nodes are rb-b61af60035e1-1, rb-b61af60035e1-2, rb-b61af60035e1-3 (relish nodes lists them)
```

`relish cordon` keeps new work off the node. What it already runs stays where
it is. `relish nodes` names the cordon and who set it, by the name of their
token (the audit log has the token's id). A cordoned node's downtime counts
as planned: if it dies, the leader doesn't fail its standby-protected apps
over by itself ([failing over](#failing-over-onto-a-standby)), so a cordon
left in place for weeks turns automatic failover off for its apps until you
`relish uncordon` it.

`relish drain` cordons the node and moves what can move. For each replica on
it, the leader starts a replacement on another node first and stops the old
one only when the app still has enough serving replicas without it: its
replica count less its deploy's `max_unavailable` (0 unless you set it). A
single-replica app is never down while it moves, and that holds for a host
app with a port too, although its own rollouts go one below. A leader that
hasn't heard from the node yet, just after an election, keeps the old
replica until the replacement serves. If no other node has room, the replica
stays and the drain waits.

A drain and a rolling deploy of the same app keep one ledger. The leader
records a step in the council for every replica either may stop, and each
counts the other's steps before it stops one, so you can deploy an app while
it moves: whichever takes a replica first, the other waits. Each checks the
ledger against its own ceiling. For a drain that's the app's
`max_unavailable` as you wrote it; for a rollout it's the same number,
except that an app with a managed volume, or a host app with a port, always
rolls with at least 1. A few things follow:

- A node the drain is emptying isn't rolled in place. Its replicas reach the
  new version by moving: each replacement starts the new version on its new
  node. `relish history APP` and `relish wtf` say "waits for the drain of
  NODE" while the rollout waits for that. If an OS rollout owns the drain,
  both name it, as that rollout ends the drain and `relish uncordon`
  doesn't: the drain ends when the rollout lets go of the node, after its
  reboot, if its update fails, or with `relish os abort`.
- A replica that isn't moving is rolled where it is: one with no room
  anywhere else, or one on a node whose drain has timed out. The rollout
  doesn't wait for a drain that's stuck.
- Replicas the node reports not serving cost nothing to stop. When the app
  is already down by its budget, the drain stops them one at a time.
- The drain's surge isn't counted against `max_surge`. While an app moves
  and rolls at once, it can run more instances over its count than
  `max_surge` says.
- A drain past its timeout keeps the budget it holds. Nothing is torn down,
  or handed back, because a clock ran out.

Some work can't move, and the drain names it instead of breaking it:

- An app with a managed volume or a host path keeps its data on the node, so
  it **blocks** the drain. With `relish drain NODE --move-volumes`, an app
  with a managed volume **moves cold** instead: the leader requests a cold
  move for each replica, one per app at a time, to a node the scheduler
  would place it on that holds no replica of the app. The leader checks the
  node has room for it, as it does for `relish move`, so a drain never sends
  a replica somewhere it can't start. With no such node the replica waits:
  `relish drain status` shows it as moving cold with no move yet, and the
  leader's Bun log says why ("no node can take it: ..."). The
  replica stops, its volume travels, and it starts there (see "Moving a
  replica" above). Its
  move is in `relish move status`, requested by `drain NODE`, and `relish
  drain status` lists it as moving cold, with its move and phase, until the
  move completes. Any move off the node that has activated holds the drain
  the same way, whoever asked for it, with or without `--move-volumes`. A
  move that needs recovery holds the drain until you resolve it; a released
  one doesn't, but `relish drain status` names it first: don't wipe the
  node until you've checked that replica has its data elsewhere, since its
  last good copy may be the one the move set aside there. A replica can run
  healthy on an empty volume, so its health isn't the test. The status says where it was set
  aside; `relish volumes` lists it if it's still there. A replica with no
  move yet says why: `no move yet:` and the reason, such as the app's budget,
  a rollout in flight, or that the leader is finding a node for it.
  A replica a drain or a rollout is already relocating can't be moved as
  well. `--move-volumes` is your choice to stop a stateful app for the
  move; a host path still blocks. With `--force` as well, a replica whose
  move hasn't activated is stopped in place instead, its move cancelled; an
  activated move is never interrupted.
- A daemon set's copy **stays**: it runs on every node by design.
- Job work isn't moved. The node takes no new grants. Chunks of a run that
  replays at least once (a task array, or a job with `replay_unknown`) go back
  to the queue, and another node runs them from the start. The drained node
  hears at the leader's next task sync, about a second later, and stops their
  tasks. Whatever those chunks had done there is done again elsewhere, so a
  drain costs a bulk run the unfinished chunks the node held. A
  single-attempt run's chunks are waited for until they finish.

`relish drain` follows the drain and prints a line whenever it changes. A
node is drained only once it says itself that it has stopped what moved. For
a replica that's its own report, after the replica's stop grace and
`pre_stop` hook, so `stopping` lines can follow the last `moving` one. For a
requeued chunk it's the node's count of the job chunks it still runs, run by
run (`job_chunks_running`), which it sends the leader about once a second:
the queue has the chunk back at once, but the node isn't drained until it
runs none, and until then the status names each run it's still stopping:

```text
  stopping run 9 (task array): 2 chunks back in the queue for another node, and node-2 is still stopping their tasks
  stopping run 12 (backup): 1 chunk back in the queue for another node, and node-2 is still stopping its tasks
```

The line `relish drain` prints while it follows names them too (`3 job
chunks running of run 9 (task array), run 12 (backup)`). If one run stays in
that list, `relish batch-status 9` is where to look next.

Once the status says `drained` it stays `drained` while the node holds
nothing, keeps reporting and the leader doesn't change: a script can read it
again after `relish drain` exits 0 and get the same answer. After a leader
change the status says `waiting for a fresh report` for a second or two,
until the new leader has heard from the node itself.

A node that stops answering part-way through isn't taken for empty. While
gossip only suspects it (it missed a probe), the drain waits for its next
report and the status says `waiting for a fresh report`. Once gossip
confirms it dead, or it left cleanly, or you retire it with `relish
decommission-node`, it runs nothing and the drain is done. A node the
leader has no record of at all is waited for too; decommissioning it is how
you say it has stopped.

`relish drain` stops when the node is drained (exit 0), when the timeout passes, or when only
blocked work is left (both exit 1). A forced drain also stops, with exit 1,
when only replicas waiting for a node are left (see below). In every case the node stays cordoned, and a
timeout stops nothing: the moves carry on and `relish drain status` lists
what's left. `--no-wait` starts the drain and returns.

```text
node-2: draining (started by alice, times out at unix 1765800000)
  moving   default/web replica 1: its replacement starts elsewhere first
  blocked  default/db replica 0: keeps its data in a managed volume on this node
  stays    system/ship replica 2: a daemon set runs on every node
only work that can't move is left: `relish drain node-2 --force` stops it and leaves its data, or `relish uncordon node-2` gives up
```

`--force` stops the blocked workloads. Their data stays on the node, and they
stay stopped (not started anywhere else on an empty volume) until you
uncordon the node; then a volume app goes back to its data. On a node with a
snapshot schedule, each leaves one last snapshot of its managed volumes
([Snapshots](11_images-and-volumes.md#snapshots)). If you can't wait for the
node, [restore the app's archive](11_images-and-volumes.md#restoring-onto-any-node)
onto another one: `relish stop` the app, restore it, and apply it again. It
runs there with the drain still on, and the uncordon leaves it there. The
status lists each under `stopped`, never as moved. Until the node has finished stopping
one, the status lists it under `stopping` too, and the node isn't drained
yet.

**An app with several replicas is the exception.** A forced drain of a node that
holds one of them forgets that replica's home, so after `relish uncordon` it can
start on another node with a new, empty volume, while the old one stays on the
drained node and may be listed as orphaned. Don't delete it. Drain such a node
with `--move-volumes` and without `--force`, or with a plain `relish drain`
([#3488](https://github.com/reliaburger/reliaburger/issues/3488)).

A replica that could move, but that no other node can take, is listed as
`waiting`, with the scheduler's reason. That happens when the app requires a
label only this node has, when no other node has room, or when every other
node is cordoned or down. The replica keeps running where it is, and moves by
itself once a node can take it. Until then the drain can't finish, and
`relish drain` keeps following it until the timeout. You have three ways on:
give another node what the reason names (the label, or room), stop the
replica with `--force`, or `relish uncordon` the node.

The scheduler finds that out a few seconds after the drain starts, so the
timeline's `started` line counts such a replica with the ones that move: `2
replicas to move or wait`. The `placement.drain_waiting` decision that
follows names the ones that wait.

```text
node-3: draining (started by alice, times out at unix 1765800000)
  waiting  default/web replica 1: no node can take a replacement: no ready node has its required labels (zone=a)
a waiting replica keeps running on node-3 and moves once another node can take it. Give one what the reason names; or `relish drain node-3 --force` stops the 1 waiting replica, and default/web runs 1 replica short until uncordon; or cancel the drain with `relish uncordon node-3`
```

`relish drain node-3 --force` stops a waiting replica where it is. It
starts nowhere else, so its app runs below its replica count, on purpose,
until you uncordon the node: an app that wants three runs two, and an app
with one replica runs none. The app isn't reported as unschedulable
meanwhile, since nothing is trying to place the replica. A replica that
another node can take is never stopped this way: it still moves, its
replacement first. If you scale the app down while a replica is stopped
(or its autoscaler does), the stopped replica is the one that goes: an app
of two with one stopped, scaled to one, keeps its running replica, and the
uncordon starts nothing. Scale it up and it still runs one short.
`relish stop` isn't a scale-down: start the app again during the drain and
its stopped replica stays stopped until you uncordon. For an app with a
volume, mind the order: scale it down and up again during the drain, and
the new replica starts on another node with an empty volume, while the
stopped one's data stays on the drained node. Delete
the app and its stopped replicas are forgotten, so an app you apply again
under the same name starts at its full count. The status lists the stopped
replica with the scheduler's reason, and each app that runs short:

```text
node-3: drained (started by alice)
  forced: what can't move is stopped, its data left in place, and so is what was waiting for a node
  stopped  default/web replica 1: forced; it had no other node that could take it (no ready node has its required labels), and stays stopped until uncordon
  short    default/web runs 1 replica short until uncordon: --force stopped what no other node could take
  stays    system/ship replica 2: a daemon set runs on every node
node-3 is drained and stays cordoned: do the maintenance, then `relish uncordon node-3`
```

`--force` stops the replicas that are listed as waiting when you run it.
The scheduler finds that a replica has nowhere to go a few seconds after the
drain starts, so `relish drain NODE --force` on a node that isn't draining
yet stops the blocked workloads and no waiting replica. If one then comes to
wait, `relish drain` stops following (exit 1) and the status tells you to
run the same command again:

```text
a replica that came to wait after `--force` ran keeps running on node-3 and moves once another node can take it. Give one what the reason names; or run `relish drain node-3 --force` again: it stops the 1 waiting replica, and default/web runs 1 replica short until uncordon; or cancel the drain with `relish uncordon node-3`
```

Read the reason before you run it again. "No room" can pass by itself, when
another app's deploy finishes and frees the space; a missing label won't.
`relish uncordon` undoes a stop either way: the app goes back to its full
count. An OS rollout's drain is never forced, so a waiting replica there
stays on the node through the reboot.

`relish wtf` shows all of it, so whoever looks at the cluster while you're
at lunch sees why a node is quiet. A cordon, a drain that's moving work and a
drained node are each an OK row naming who set it. A drain with blocked
workloads (`drain-blocked`), one whose replica no other node can take
(`drain-waiting`), one past its timeout (`drain-timed-out`) and a
forced one holding replicas stopped (`drain-forced-stops`) are warnings that
list the workloads and the commands above. An app a forced drain stopped
still shows as down, because it is, and its finding says the drain stopped it
and that `relish uncordon` brings it back
([diagnostics](07_diagnostics.md#cordons-and-drains)).

`relish uncordon` ends the drain and clears your cordon. A node an upgrade, an
OS rollout or a fault also holds stays cordoned until that clears too, and the
command says which. All three verbs need an unscoped admin token, like
`relish decommission-node`.

A drain an [OS rollout](17_appliance.md) started is the rollout's, not
yours. `relish drain status` names it and ends with what the rollout does
next, and `relish uncordon` doesn't end it:

```text
node-2: draining (started by OS rollout os-3, times out 2027-01-15T08:30:00Z)
  moving   default/web replica 1: its replacement starts elsewhere first
  blocked  default/db replica 0: keeps its data in a managed volume on this node
OS rollout os-3 reboots node-2 once everything it waits for is off it, with what can't move still on it, and uncordons it after (`relish os status`)
```

If the drain runs out of time with work the rollout waits for, the rollout
pauses, and it stays paused until you resume or abort it, even if the work
moves a minute later. The last line then gives its ways on:

```text
OS rollout os-3 paused on node-2 when its drain ran out of time, and stays paused until you resume or abort it: `relish os status` shows the rollout; `relish os resume` carries on and gives the drain a fresh timeout, `relish os resume --skip-drain node-2` reboots the node without waiting on the drain (what still runs there goes down with the node), and `relish os abort` ends the rollout and its hold on the node
```

While the node updates, the line is `OS rollout os-3 is updating node-2,
and uncordons it once it's back`, whatever the drain's own timeout says. In
`-o json` the status carries `rollout_hold`, whose `state` is `draining`
(with `waits`, false after `--skip-drain`), `stalled` or `updating`
([updating the OS](17_appliance.md)).

### Rebooting nodes that aren't appliances

An [appliance](17_appliance.md) cluster updates its own OS with
`relish os upgrade`, which drains each node before its reboot. On a cluster
of Ubuntu (or other) nodes you patch the OS yourself, and the same three
commands do the drain. One node at a time:

```bash
relish drain node-2            # waits until the node is drained (exit 0)
ssh node-2 'sudo apt-get update && sudo apt-get -y full-upgrade && sudo reboot'
relish nodes                   # wait until node-2 is back and ready
relish uncordon node-2
```

Then the next node. Wait for each node to be back and ready before you move
on, and do the council's nodes one at a time, so the others keep a majority.
`relish drain` exits 1 if only blocked work is left: an app with a managed
volume or a host path waits on the node through its reboot, as it would
through any reboot, and comes back with it. Reboot anyway if a minute or two
of downtime for those apps is fine, or stop them first.

`relish fault node-drain` is a different thing: a [Smoker fault](05_chaos.md)
that makes the node look unready for a while, to see how the cluster copes.
The leader treats it like a failing node and replaces its work there and
then, with no surge, no budget and no names. Use `relish drain` for
maintenance, and the fault to rehearse an outage.

### Reading a drain back

`relish timeline` keeps the story of a drain after `relish drain` has
returned: who asked for what, what the scheduler decided, and what became of
the drain. Here alice drains `node-2`, which runs `web` and a `db` with a
managed volume. The drain times out on `db`, she forces it, and then puts the
node back. Read it from the bottom:

```text
TIME (UTC)            SOURCE  KIND        RULE OR ACTION            NODE          APP                       MESSAGE
2027-01-15 08:02:20   event   placement   placement.volume_home     node-1        db                        placed default/db: default__db-0 on node-2
2027-01-15 08:02:10   event   drain       -                         node-2        -                         drain of node-2 ended: the node was drained; the 1 replica it stopped by --force starts there again
2027-01-15 08:02:00   event   cordon      -                         node-2        -                         node-2 uncordoned: a drain's cordon cleared (set by alice), the last it held
2027-01-15 08:01:50   event   operation   node.uncordoned           node-1        -                         node.uncordoned node-2 by alice
2027-01-15 08:01:40   event   drain       -                         node-2        -                         node-2 is drained after 10m20s: 1 replica stopped by --force with its data left in place; it stays cordoned until relish uncordon node-2
2027-01-15 08:01:30   event   placement   placement.drain_forced    node-2        db                        forced drain of node-2 stops default__db-0, not moved: its data stays in a managed volume there, and it starts there again after uncordon
2027-01-15 08:01:20   event   drain       -                         node-2        -                         drain of node-2 started again, forced: 1 replica to stop where it is
2027-01-15 08:01:10   event   operation   node.drain_started        node-1        -                         node.drain_started node-2 by alice (timeout 1h, forced)
2027-01-15 08:01:00   event   drain       -                         node-2        -                         drain of node-2 timed out after 10m with 1 replica blocked: the node stays cordoned, the moves carry on and nothing blocked was stopped
2027-01-15 08:00:50   event   placement   placement.drain_moved     node-1        web                       moved default/web off node-2, which is draining: stopped default__web-0 there, which the app can spare
2027-01-15 08:00:40   event   placement   placement.scored          node-1        web                       placed default/web: default__web-1 on node-1
2027-01-15 08:00:30   event   placement   placement.drain_blocked   node-2        db                        default/db blocks the drain of node-2: default__db-0 keeps its data in a managed volume there, and stays until --force or uncordon
2027-01-15 08:00:20   event   drain       -                         node-2        -                         drain of node-2 started: 1 replica to move or wait, 1 replica blocked
2027-01-15 08:00:10   event   cordon      -                         node-2        -                         node-2 cordoned by a drain (set by alice): it takes no new work
2027-01-15 08:00:00   event   operation   node.drain_started        node-1        -                         node.drain_started node-2 by alice (timeout 10m)
```

The `operation` lines are the requests, from the audit trail: `relish drain`,
`relish drain --force` and `relish uncordon`, each with who sent it. The
`drain` lines are what happened afterwards, which no request can say: what
the drain found on the node, that it timed out and with what left, that the
node is drained, and how things stood when the drain ended. The `placement`
lines are the scheduler's decisions about one app, each with a rule that
`relish agent explain --placement db` reads back with its evidence
([the rules](07_diagnostics.md#decisions-and-their-rules)). The `cordon` lines
mark each reason a node is cordoned for as it's set and cleared, with the
name of the token that set it. There's one "cordoned by a drain" line though
alice started the drain twice: starting a drain again leaves its cordon as it
was, and `relish nodes` still shows when the node was first cordoned.

`relish timeline --app web` shows the same drain from one app's side: its own
decisions, and the drain's lines for as long as the drain touched it. A forced
stop is always `placement.drain_forced`, never a move, so a search for what
moved won't claim a volume app did.

A replica with nowhere to go reads back the same way. The scheduler's
verdict is a `placement.drain_waiting` line, and the forced stop says what
it cost and why:

```text
2027-01-15 09:01:40   event   placement   placement.drain_forced    node-3        web                       forced drain of node-3 stops default__web-1, which no other node can take (no ready node has its required labels): default/web runs 1 replica short until uncordon
2027-01-15 09:00:30   event   placement   placement.drain_waiting   node-3        web                       default/web holds the drain of node-3: no node can take a replacement for default__web-1 (no ready node has its required labels (zone=a)), so it stays until a node can, or until --force or uncordon
```

The leader records these as it sees them, once a second. A drain that starts
and ends within one second leaves only its requests, and so does one whose
leader changes at that moment: the new leader starts from what it finds and
doesn't repeat what the old one said. The other way round can happen: a
leader cut off from the cluster that hasn't yet noticed it was replaced may
record a change the new leader records too, so after a partition a line can
appear twice. Like every event they live in the leader's memory, the newest
1,024, and the requests are in the audit log as well.

A drain's `timed_out`, `stalled`, `drained` and `ended` events list what they
are about under `details` (`moving`, `moving_cold`, `blocked`, `stopping`,
`jobs`, `job_chunks_running`, `moves`, `released`). Each list names the first
12 and then counts the rest (`+288 more`); the sentence gives the full
count, and `relish drain status` names every one. A `drained` or `ended` line
writes out the warnings for the first three released moves and counts the
others. A `placement.drain_moved` line that stops more than 12 replicas says
how many and names the first 12.

With `--move-volumes` the same drain reads differently, because `db` isn't
blocked any more: it moves cold. Here alice drains `node-2` again, this time
with `relish drain node-2 --move-volumes`:

```text
TIME (UTC)            SOURCE  KIND        RULE OR ACTION            NODE          APP                       MESSAGE
2027-01-15 08:02:00   event   drain       -                         node-2        -                         drain of node-2 ended: the node was drained
2027-01-15 08:01:50   event   cordon      -                         node-2        -                         node-2 uncordoned: a drain's cordon cleared (set by alice), the last it held
2027-01-15 08:01:40   event   operation   node.uncordoned           node-1        -                         node.uncordoned node-2 by alice
2027-01-15 08:01:30   event   drain       -                         node-2        -                         node-2 is drained after 42s: it stays cordoned until relish uncordon node-2
2027-01-15 08:01:20   event   move        -                         node-2        db                        move m1 completed after 42s: default__db-0 runs healthy on node-1
2027-01-15 08:01:10   event   move        -                         node-2        db                        move m1 activated: default__db-0 is node-1's now, which starts it; node-2 stopped and fenced it, and the move can't be cancelled any more
2027-01-15 08:01:00   event   placement   placement.drain_moved     node-1        web                       moved default/web off node-2, which is draining: stopped default__web-0 there, which the app can spare
2027-01-15 08:00:50   event   move        -                         node-2        db                        move m1 requested by the drain of node-2: default__db-0 from node-2 to node-1, cold, with its volume
2027-01-15 08:00:40   event   placement   placement.scored          node-1        web                       placed default/web: default__web-1 on node-1
2027-01-15 08:00:30   event   placement   placement.move_target     node-2        db                        moving default/db cold off node-2, which is draining: default__db-0 goes to node-1, which holds the fewest placements of the 2 nodes that can take it (move m1)
2027-01-15 08:00:20   event   drain       -                         node-2        -                         drain of node-2 started: 1 replica to move or wait, 1 replica to move cold
2027-01-15 08:00:10   event   cordon      -                         node-2        -                         node-2 cordoned by a drain (set by alice): it takes no new work
2027-01-15 08:00:00   event   operation   node.drain_started        node-1        -                         node.drain_started node-2 by alice (timeout 10m, moving volumes)
```

The `move` lines are the move's own life, and every move leaves them,
whoever asked: one you start with `relish move` says `requested by alice`.
A move is `requested`, then `activated` (from there the replica is the
target's, and the move can't be cancelled), then it ends: `completed`,
`cancelled` with the reason, `recovery-required` or `released`. The last
three are warnings. The phases in between (`prepared`, `source-fenced` and so
on) leave no line; `relish move status` shows them while they last. Each line
is listed under the move's source node, beside its drain's lines, and carries
the move's id, so `relish move status m1` and the timeline agree on which
move it is.

`placement.move_target` is the leader's choice of where a drain's move goes,
with what it chose from. When no node can take the replica, it records
`placement.move_no_target` once, with why, and the drain waits. A replica
that has a node to go to and waits for something else (its app's budget, a
rollout in flight, another relocation) records nothing: `relish drain
status` says why it has no move yet, and so do the drain's timeout and end
(`default__db-0, no move yet: app default/db already has 1 replica(s)
moving, and may have 1 down at once`). The node is drained only after the last move it waits on
completed: `drained` never comes before `completed`. If one of those moves
becomes `recovery-required`, the drain says so in a warning of its own
(`drain of node-2 can't finish by itself: move m1 of default__db-0 to node-1
is recovery-required`), and its timeout and its end name each move still
listed with its phase, and who asked for it when that wasn't the drain
(`default__web-0 to node-1, active, requested by alice`). A drain that ends
with a cold move under way says the move carries on: uncordoning a node
doesn't cancel a move.

An OS rollout's drains read back the same way, and each line says whose
drain it is. None of them tells you to uncordon, because the rollout does
that itself after the reboot:

```text
drain of node-2 for OS rollout os-3 started: 1 replica to move or wait, 1 replica blocked
default/db stays on node-2 through the reboot of OS rollout os-3: default__db-0 keeps its data in a managed volume there, so the drain doesn't move it and the rollout doesn't wait for it
node-2 is drained after 2m for OS rollout os-3: the rollout updates and reboots it, and uncordons it after (relish os status)
drain of node-2 for OS rollout os-3 ended: the node was drained; the rollout no longer holds the node (relish os status)
```

A node with a blocked replica never reads `drained`: the rollout reboots it
with the replica in place, and the drain's end says `ended with 1 replica
blocked: what hadn't moved stays where it is`. If the rollout pauses on
the drain's timeout, the line is a warning: `drain of node-2 for OS rollout
os-3 timed out after 30m with 1 replica still to move: the rollout paused
on it; the node stays cordoned and its drain carries on (relish os
status)`. If the node drains after that, its `drained` line is a warning
too, and says the rollout `paused on it when its drain timed out and stays
paused: relish os resume carries on with the update`. A timeout that passes
while the node updates is an info line (`the rollout is updating the node
and no longer waits on its drain`), and so is one after `--skip-drain`.
`relish os resume` records no end for the old drain: the new run's reads
`started again`. In `-o json` every `drain` event's details carry `owner`
(`operator` or `os_rollout`) and, for a rollout's, `rollout_id` and
`rollout_hold` (`draining`, `stalled` or `updating`).

A released move doesn't hold the drain, so the node can read `drained` with
one. The `drained` line is then a warning, and so is the drain's end, and
both repeat what `relish drain status` says first:

```text
node-2 is drained after 42s: it stays cordoned until relish uncordon node-2; released default/db replica 0 (move m1): don't wipe node-2 until you've checked db#0 has its data elsewhere; its last good copy was set aside as /data.move-tombstone-m1-e1 on node-2; `relish volumes` lists it if it's still there
```

`relish timeline --app db` finds all of it: the move, the leader's choice and
the drain's lines.

## Moving a replica to another node

`relish move` takes one replica of an app off its node and starts it on
another, cold: it stops on the source, then starts fresh on the target. It
keeps its ordinal, so its instance name (`web-0`), its service name and its
DNS don't change; its processes, PIDs and cgroups are new. Moving takes an
admin token.

```sh
relish move default/web --to node-3
relish move status
relish move status m4
relish move cancel m4
relish move resolve m4
```

An app with more than one replica needs `--replica N` to say which. The
command prints the move as the council recorded it, and `relish move status`
follows it through its phases, leading with the outcome: where it goes from
and to, the phase, and what it's waiting for. A token scoped to some apps or
namespaces sees the moves of its own apps, so "no moves" there means none of
its own.

While a move carries a replica, the app runs one replica short, and `relish
wtf` says so. Its `under-replicated` warning names the move and what it's
doing, so it doesn't read as an outage:

```text
WARNING [under-replicated] app mv-sized/default runs 0 of 1 replicas: move m2 is copying its volume to node-3 (`relish move status m2`) (app.mv-sized/default)
```

It names the move only when moves in flight cover the whole shortfall. A
second replica that's down for its own reasons keeps the plain warning.

A move never lets two copies run at once. The source writes a fence to its
own disk before it stops the replica, and tells the leader only once its
runtime no longer lists any instance of it, stopping ones included. The target
starts the replica only after the council has committed the move's
*activation*. From activation on, the target's copy is the current one.

Before activation a move ends cancelled, and the replica stays where it was:
when you run `relish move cancel`, when the app gets a new spec, is stopped
or is scaled in, when the target goes down or is cordoned or retired, when
the source dies before it stopped the replica, or after ten minutes without
progress (or after thirty minutes by the time the council recorded, when the
leader keeps changing; a copy that keeps pace renews those thirty, and so
does hashing that one leader has watched keep pace for ten minutes).

A replica with a managed volume has two more ways to end cancelled, because
carrying the volume has two stages. First the source hashes every file, so
the target can check what it receives; then the target copies. Both can take
long on a large volume, and neither has a time limit that depends on the
volume's size. Each has to keep making progress:

- **Hashing.** The source must keep reading. If it reads nothing more for
  ten minutes, the leader cancels the move with `source node-1 was still
  hashing default/db-0's volumes and hashed nothing more for 10 minutes
  (5.0 GiB and 340 entries so far); the copy to node-3 hadn't started`. If it
  reads, but slower than 64 KiB or one entry (a file, a directory or a link)
  a second, averaged over ten minutes or more, the reason is `source node-1
  hashed only 4.0 KiB and 1 entry of default/db-0's volumes in 11 minutes
  (5.0 GiB and 341 entries so far), under the floor of 64 KiB or one entry a
  second; the copy to node-3 hadn't started`. Look at the source's disk.
- **Copying.** From its first byte or file, the target must write at least
  64 KiB or make one entry a second, averaged over ten minutes or more. Each
  file, directory or link counts, so a volume of many empty or tiny files (a
  maildir, say) keeps going on its files. Under that, the reason is `target
  node-3 wrote only 4.0 KiB and 2 entries of default/db-0's volumes in 11
  minutes (5.0 GiB and 341 entries so far), under the floor of 64 KiB or one
  entry a second`. Look at the network between the two nodes and at the
  target's disk. The ten minutes the copy is measured over never include the
  hashing.

While the volumes are carried, `relish move status m4` says which stage the
move is in and how far it has got, and `relish drain status` says the same
on the move's line:

```text
m4 default/db-0: node-1 -> node-3, in progress; the source still owns it
  phase:        source-fenced
  epoch:        3
  requested by: alice
  transfer:     the source is hashing the volumes: 5.0 GiB and 340 entries read; last grew 20s ago
  unresolved:   waiting for node-3 to copy the volumes from node-1
```

When the copy or the hashing fails and starts again (a network error, a
node's Bun restarting), it starts from zero, and the line says so:
`the target is copying the volumes (attempt 2, from zero): 1.0 GiB and 12
entries written`. A move gets five attempts; the sixth cancels it with
`the transfer of default/db-0's volumes started again 5 times, more than
the 5 attempts a move allows; now ...`. Look at both nodes' logs for why each
attempt failed.

The counts are the leader's, written to the move's record every half minute
while they grow, so they can be that far behind. "Last grew" is the one to
watch: a figure that keeps climbing is a move at work, and one that hasn't
grown for minutes is the stall the leader ends at ten. `-o json` has the
same in the record's `transfer`.

A stall at any other point of the transfer (the target never asked for the
volume, or stopped writing altogether) reads `it stayed source-fenced within
10 minutes`. In every case the replica starts again on its source, and you
can move it again once you've found the cause. A working link and disk are
far above the floor (100 Mbit carries about 180 times as much), and it stays
the same for a volume of any size: at exactly 64 KiB a second a gibibyte
takes about four and a half hours.

After activation:

- if the target doesn't confirm a start within ten minutes, or the replica
  doesn't turn healthy within fifteen, the move is marked
  `recovery-required`. The target keeps the replica and keeps trying it, and
  no other node gets it. `relish move resolve ID` (admin) ends the move and
  hands the replica back to ordinary scheduling;
- if the target is retired, or gossip has called it dead for thirty seconds,
  the leader resolves the move itself, and the replica is re-placed as it
  would be without a move (a volume app waits for the node that holds its
  data, as it always does).

The thirty seconds count from when gossip first called the node dead, as the
node running the leader saw it, not from when the move started: a move
that names a node already dead for that long (one you start after the node
died, or one already under way when it did) is cancelled or released at
once. A node the leader's Bun has never seen alive, such as one lost before
a council recovery, counts as dead from the moment that Bun started.

From activation on, the target never makes the moved volume empty. Once its
poll lists a move past activation and the copy isn't live yet, the target
writes `<volume>.move-owed.json` beside the volume, naming the move. Until
the copy is switched in, Bun refuses to create that volume, even when no
poll lists the move any more: the move was resolved, its record left the
council's window, or the node missed a poll. The app doesn't start, and the
deploy's error names the volume and the move:

```text
volume /data of default/db was handed to this node by m4, and its copy isn't here, so Bun won't make it empty. The app starts once the copy is made live. To start it on an empty volume instead, stop it (`relish stop db -n default`), remove the volume on this node (`relish volumes delete db /data -n default --node node-3`) and start it again
```

`relish volumes` lists such a volume as `owed a moved copy`, naming the
move, and `relish wtf` reports it as `volume-owed-copy` (critical). While the
council still lists the move for the node, the error says to follow it with
`relish move status m4` and resolve it there instead. A copy that was staged
with its complete receipt and never switched in waits the same way, whether
or not a poll lists its move. `relish volumes delete` on that node sets it
aside as `<volume>.move-orphan-<id>` (nothing is deleted), and the next start
makes an empty volume.

If the copy is gone for good (the node lost its disk, say) and you'd rather
start empty than restore a snapshot, do what the error says. Pass `--node`:
`relish volumes` doesn't list a volume that was never made. The removal
takes the record away, and the next start makes an empty volume. This works
once the council no longer lists the move for that node. While it does (the
move is in flight, needs recovery, or was resolved or released and the
replica is still placed there), the node leaves the replica out of every
pass and writes the record again, as it always has. Deleting the app
(`relish delete`) forgets its moves; apply it again, and the steps above
work wherever it lands.

A replica with a managed volume carries it: once the source has stopped,
the target copies the volume from the source over the cluster's node
certificates, checks every file against the source's digest, and only then
lets the move activate; the source keeps its old copy as
`<volume>.move-tombstone-<id>-e<epoch>` beside the volume until a day after
the move completed, then removes it (sooner with `relish volumes delete`,
and not while an instance of the app runs on that node). A move that didn't
complete (released because its target was lost, or waiting for you to
resolve it) keeps its tombstone until you remove it: it may be the only good
copy. A tombstone the node never recorded (it crashed straight after the
rename) also stays until you remove it, and so does one whose move the node
never saw complete (it was down while 50 later moves finished, so the
council no longer lists it), or a released move's tombstone after a later
move of the replica completed. `relish volumes` lists them all, as
`tombstone`, naming the move and saying whether a cold move or a failover set
it aside; `relish wtf` doesn't count them as orphaned volumes, and the
snapshot schedule doesn't archive them. `relish wtf` warns about one whose
move the cluster still lists as released or waiting for recovery
(`move-tombstone-kept`), with the move, the volume and the command that
removes it, for once you've checked the replica has its data. A replica can
run healthy on an empty volume, so its health isn't the test. A failover's
or a restore's tombstone says so, since it may hold writes the new copy
doesn't have: the ones the failover lost, or any newer than the archive. When
the node is draining, its drain's warning names the tombstone and this one stays quiet. It can't tell
about a tombstone whose move the cluster no longer lists, or one the node
never recorded, so look at `relish volumes` before you wipe a node that was
ever a move's source. Every kind of
managed volume moves: a plain directory, a loop-ext4 volume or a Btrfs
subvolume with a quota. The target gives the copy the kind a new volume of
that size would get on it (so a loop volume moved onto a Btrfs node becomes
a subvolume with the same quota), and refuses a sized volume it can't
enforce (a node without root), before anything stops. Every file keeps its
owner, group and mode, and the target's first start keeps them too: it
knows which container user the volume was last handed to, so it doesn't
hand the whole tree over again as it does a new volume (a PostgreSQL data
directory stays its service user's, with its root at 0700). A moved
file never keeps its setuid or setgid bits; sockets and FIFOs stay behind
(the app makes them again), and extended attributes, ACLs and modification
times aren't carried yet. With node certificates the two ends check each
other: the source serves the volume only to the node whose certificate says
it's the target, and the target takes it only from the node whose
certificate says it's the source, not from any other node the cluster CA
signed, whatever answers at the source's address. Without node certificates a cluster can't tell
which node asks for a volume, so there the council refuses to start a volume
move, and a source refuses to serve one. On a development cluster you can
opt in with `[security] allow_insecure_volume_transfer = true` on every node
(the leader checks it to admit the move, the source to serve the volume);
never set it in production. Each node checks before anything stops: a
source whose volume it can't serve, or a target that can't take it, refuses
the move and the council cancels it with the reason, while the replica keeps
running where it was. A copy left half-moved by a move that ended oddly is
kept as `<volume>.move-orphan-<id>`. It may be incomplete (an import can stop
part-way), so check it before you rely on it: `relish volumes` lists it as
`orphaned` with a line naming the move, `relish wtf` warns about it
(`volume-orphaned`), and `relish volumes delete` removes it once you're sure
you don't need it.

The council refuses a move, and says why, for a volume app with another
replica on the source or the target (a volume belongs to its app on each
node), one that reads a host path,
a daemon set, an app whose rollout is in flight, a replica already moving,
and a target that's retired or cordoned. `relish move` also asks the leader's
scheduler whether the target can run the replica, and refuses it with the
reason when it can't: the target isn't ready, lacks a label the app
requires, has no container runtime for its image, can't provide something
the app needs, already has the app's host port taken, or hasn't the CPU,
memory or GPUs its request asks for. A target the leader has no fresh report
from, or that gossip doesn't see alive, is refused too. If the leader can't
judge yet (it has just been elected), the command fails with "try again". The
check counts the replicas already moving to the target against its room. It's
stricter than placement in one way: room that only batch work holds counts as
taken, though placement would make the batch work yield. It isn't a
reservation: a target that fills up after it fails to start the replica, and
the move ends `recovery-required`. An app may have as many replicas moving at
once as its `[deploy] max_unavailable` allows, and at least one.

On a cluster with no credentials at all (a development cluster with no
tokens and plain HTTP), nodes report their moves without proving who they
are, so anything that can reach the API could claim a source has stopped.
Run moves on a cluster with node certificates.

Each node keeps its move fence in `move-fence.json` in its state directory.
If Bun can't read it, the node's placement reconciler stops acting and logs
`cannot load the move fence` every few seconds: treating it as empty could
start a replica the node gave up. `relish wtf` names the node
(`move-fence-blocked`, critical). Fix or restore the file; delete it only if
the node runs no replica a move took away from it.

The fence also remembers which councils it has left. If the leader's answers
name one of them, the node skips that poll: the answer came from older
state. `relish wtf` warns (`move-fence-blocked`) while it does. After about a
minute of such answers in a row the node decides that council is the one the
cluster runs (two recoveries at one epoch can do this), follows it and drops
its fence's entries. An answer from an earlier state of the same council (a
lower recovery epoch, or from before the cluster's first move) is never
followed: only a leader that has fallen behind sends one. To follow at once, stop Bun on the node, move
`move-fence.json` aside, and start it again. A fence from another
council (one recovered with `council recover --force` or restored from a
backup, or a data directory from another cluster, with credentials or
without) is dropped automatically. Restoring a council from a backup taken
before a move puts the replica back on its source, and for about one poll
interval plus the old target's stop time, both run it.

## The writer lease

An app with a standby (#2114) runs on its home node
only while that node holds a **writer lease** for it. Bun renews the lease
with the leader every 10 seconds, and each answer lets the app run for 60
seconds from when Bun sent the renewal. The workload's owner process, which
keeps a container running through a Bun crash, enforces it: 10 seconds
before the lease runs out it sends the app its stop signal, and 5 seconds
before, it kills whatever is left. The leader moves the app to its standby
only after 80 seconds without renewing it, so the old home has always
stopped first. That's how a failover avoids two copies of a database taking
writes, with no smart plug or IPMI.

What you'll notice:

- A new protected app, or one on a node whose Bun has just restarted, waits
  for its first lease before it starts. Bun's journal says
  `orchestrator: default/db waits for its writer lease: ...` until the
  leader answers, normally within a second.
- If the council loses quorum for more than about 40 seconds, every app with
  a standby stops. The home can't tell "I'm cut off" from "nobody can
  answer", so it stops; it starts again once a leader answers. Bun's
  journal says so when it happens: `writer lease: writer lease on
  default__db-0 runs out in 10 s and no leader has renewed it, so its owner
  stops it now`, and `relish events` has the same line as a `stop` event.
  The owner's own log (`owner.log` beside the workload) says `the writer
  lease runs out in ... ms; stopping the workload`.
- While it has no lease, the node doesn't try to start the app again: it
  waits, stopped, and starts it as soon as a leader grants the lease. Its
  journal says `waits for a writer lease to start again`, once, and the
  timeline has one `stop` event with the decision
  `restart.awaits_writer_lease`. Those waits aren't restarts: `relish apps`
  doesn't count them and `relish wtf` doesn't call them a crash loop
  ([#3351](https://github.com/reliaburger/reliaburger/issues/3351)). If the
  app failed over meanwhile, the node retires it once it hears.
- Every start of a protected app, on `runc` and `process` alike, reads its
  lease again once the workload's owner runs: a failover's revoke that
  lands while the start is launching would otherwise reach no owner. If the
  lease has gone, the owner kills the app at once and the start fails with
  `its writer lease ended as it started`. A placement poll that leaves the
  replica out for one pass while the leader still grants it isn't a
  revoke, and the start goes on. A moved volume that's already live here
  keeps its replica placed even if checking it again fails
  ([#3359](https://github.com/reliaburger/reliaburger/issues/3359)).
- An app with a standby needs a runtime whose workload owner can enforce the
  lease, and that stops the app if the owner itself dies: rootful `runc`,
  or `process` on a node where Bun runs as root on cgroup v2, so each host
  app gets a cgroup of its own. Rootless runc can't: its containers have no
  cgroup of their own to kill, so an owner's death would leave the app
  writing past its lease
  ([#3284](https://github.com/reliaburger/reliaburger/issues/3284)). Nor
  can Apple Container, or `process` anywhere else: the kernel's
  parent-death signal kills only the owner's direct child, not a script's
  children or a server's workers. Each node reports
  `writer_lease` in its capabilities, and the scheduler places an app with a
  standby only on a node that reports it. With none, `relish wtf` and
  `relish inspect APP` say `it has a standby, and no ready node can stop it
  if its workload owner dies`, `relish move` to such a node says why, and
  a node that's sent the app anyway refuses it. Adding a standby to an app
  that already runs on such a node is refused at `relish apply`, by name,
  with the `relish move APP --replica N --to NODE` that fixes it: otherwise
  its next start there would fail, with its volume stuck on that node.
- If the owner process itself dies (the OOM killer, say), its app goes with
  it: a small guardian process, one per protected app, kills the app's
  cgroup. The guardian lives in the root cgroup, so stopping Bun's unit hard
  doesn't take it too, and if the guardian dies, its owner starts another.
  It needs cgroup v2 on Linux 5.14 or later: Bun refuses to start an app
  with a standby, saying why, on a node without `cgroup.kill`.
- `relish exec` into a protected app runs inside its container, so it lives
  and dies with the app: when the lease runs out, or the owner dies, the
  exec'd command goes too.
- Declaring a standby on a running app restarts each of its replicas once,
  so that the replica runs under a lease from its start.
- The lease fences the app's own container only, so `relish apply` refuses
  init containers and sidecars on an app with a standby: they mount the
  same volumes.
- A replica the leader takes away in the ordinary way (scaled in, moved by
  `relish move` or a drain) stops with its full grace. Only a failover
  kills the old home at once.
- Leaders changing faster than every 80 seconds delay a failover, since
  each new leader counts the home's silence from its own takeover.
- A council recovered with `relish council recover`, from a backup or with
  `--force`, grants no lease for its first 80 seconds, so every app with a
  standby stops for a while (see [a walk through a
  recovery](#a-walk-through-a-recovery)).

**Don't pause a VM that runs an app with a standby.** A hypervisor that
pauses a whole VM stops its clocks too: on QEMU with KVM or HVF, a guest
paused for 90 seconds comes back believing no time has passed
([#3251](https://github.com/reliaburger/reliaburger/issues/3251)). If the app
failed over meanwhile, the old home goes on writing until its next renewal
is refused, which revokes the lease and kills the app at once: about 10
seconds, or up to a minute if it can't reach the leader. Those writes stay
on the old home's copy, not the standby. `relish volumes failover` skips
the lease wait on your word that the old home is off: off has to mean not
paused as well. On arm64 QEMU with KVM,
`-cpu host,kvm-no-adjvtime=on` keeps the guest's clocks counting through a
pause, which closes the gap. Suspending the whole host (a laptop's sleep)
is fine: the lease's clock, `CLOCK_BOOTTIME`, counts through a suspend.

## Failing over onto a standby

When the node an app with a standby runs on dies, the leader starts the app
on the standby's newest whole copy (#2114). It does so once all of these
hold, each counted on the leader's own clock:

- gossip has called the home dead for two minutes. A Wyse reboots in about
  41 seconds, so a reboot doesn't fail anything over, and a drain moves the
  app before a planned one;
- the leader hasn't renewed the home's writer lease for 80 seconds (the
  60-second lease and a 20-second margin), so the home has stopped the app
  by itself, Bun or no Bun ([the writer lease](#the-writer-lease));
- the leader has just proved it holds a quorum;
- the standby node is alive, reports it can stop the app if its workload
  owner dies (rootful runc, [#3284](https://github.com/reliaburger/reliaburger/issues/3284)),
  and holds a whole copy of the app's current placement.

A new leader counts both waits from when it took over, so leaders changing
quickly delay a failover, and never hasten one. A partition that cuts off
several homes fails their apps over two at a time, the longest dead first.

The leader leaves the failover to you, and says why in its log, in
`relish inspect APP` (`Failover:  by hand only now: ...`) and, once the app
is down, in `relish wtf` (`failover-withheld`), when:

- the app says `failover = "manual"`;
- the failover might lose more than the app's `max_loss`: the copy's age when
  the home was last heard from, plus the minute the home may have gone on
  writing under its lease, is over it. Only you can say that losing more is
  better than waiting. The leader's line has the sum, and the council refuses
  such a failover too, whatever the leader thought;
- the standby is still seeding and the only whole copy is an earlier
  standby's, or the standby is held back (its volume was made again);
- the home is cordoned, by `relish cordon`, a drain, an OS rollout or an
  upgrade: that's planned downtime, and the app waits for its node rather
  than lose up to its window. Smoker's node-drain fault isn't planned;
- the council was just recovered from a backup or with `--force`: it can't
  know what leases the lost council granted, so it fails nothing over for
  the lease and its margin.

A new leader can't know when the last one heard from the home, so it counts
to its own takeover. When the home was the leader itself, that's seconds
later, and `max_loss` has room for it. When the leader is lost *after* the
home, while it waits out the two minutes, it can be two minutes later, and an
app with a `max_loss` under about `8m` may then be left to you, although its
copy was fresh
([#3446](https://github.com/reliaburger/reliaburger/issues/3446)). If you
want failovers to survive losing two nodes one after the other, give the app
a longer window.

All of this compares times from different nodes, so keep their clocks within
about three seconds of each other, as NTP does. One node whose clock runs
ahead can't make an old copy look fresh, even when it's the app's node and
the leader: the standby reports a cut as taken no later than it first asked
for it, by its own clock. What can still hide a loss is a new leader whose
clock runs slow, an app's node and standby that both run fast, or a fast
app's node whose standby forgot when it asked for that copy: its Bun
restarted in the middle of it, or the copy finished just as the standby was
briefly told of no such app. An
automatic failover may then lose more than `max_loss`, by about as much as
the clocks are out. `relish wtf` doesn't compare the nodes' clocks yet
([#3445](https://github.com/reliaburger/reliaburger/issues/3445)).

A leader that has just taken over hears each node's capability report
afresh, within a few seconds. Until the standby's node has reported, the
leader waits and says so in its log (`failover: default/db waits to fail
over: node-2 hasn't reported yet whether it can stop the app ...`), with no
command in the line: that's not a failover left to you, and the leader fails
the app over by itself once the report arrives
([#3363](https://github.com/reliaburger/reliaburger/issues/3363)). A
failover by hand onto that node is refused until then, with "try again
shortly".

The wait has a limit: the report deadline (`[reporting_tree]
stale_report_timeout_secs`, 30 seconds by default), counted from the
leader's takeover or the node's joining. A standby node alive in gossip
whose capability report still hasn't arrived by then (its Bun is stuck,
or its path to the leader is blocked), or stopped arriving for that long,
is a fault, and the leader says so: `node-2 hasn't sent the leader its
capability report (1m 35s past its deadline) ...; check its Bun`. The failover is still held back, automatic and by hand alike, since
nobody knows whether node-2 could stop the app; `relish wtf` reports it as
`failover-withheld` once the app is down, as it does a standby node that
says it can't fence. Neither offers `relish volumes failover` then, since
it would be refused.

The failover is one council entry: the app moves to the standby at a new
ownership epoch, a move record in `failover` mode records it (`relish move
status` lists it, and it ends `completed` once the app runs healthy there),
and the old home becomes the new standby. The standby's node makes the copy
the app's live volume before anything starts: a writable Btrfs snapshot of
it, so the copy itself stays as it was. Every file keeps its owner, group
and mode, and the app's first start there keeps them too: the copy says
which container user the home had handed the volume to, so the new home
doesn't hand the whole tree over again as it does a new volume (a
PostgreSQL data directory stays its service user's, with its root at
0700).

What it costs is in the timeline:

```text
$ relish timeline --app db
... move m7 failed db-0 over from node-3 to node-2, decided by the leader: it
    starts from cut g4-31, taken 4m10s before; the writes node-3 took in up to
    2m45s after that cut (to its last word to the leader, and under its last
    lease after) are on its copy, kept aside, and not on node-2; the app's
    max_loss is 5m
```

What the failover lost is at most the writes between the cut and the home's
last contact with the leader, both on the leader's clock, plus the minute a
home cut off then could still write under its last lease. The two minutes
spent waiting for gossip to call the home dead aren't in it beyond that. An
automatic failover's bound is never more than `max_loss`. That event is a
warning, and critical when the bound was more than `max_loss`, which only a
failover by hand can be. Its details carry the same numbers (`lost_ms`,
`cut_age_ms`, `max_loss_ms`, `cut`), and `relish move status -o json` has
them under `failover` (`loss_bound_ms`).

**While the old home is cut off but running**, it stops the app when its
lease runs out and logs it then, and it doesn't start it again without a
lease ([the writer lease](#the-writer-lease)). `relish wtf` run once the
link is back finds no crash loop there: the waits aren't restarts.

**When the old home comes back** it never starts the app: the leader answers
its lease renewal with "failed over", which kills the app at once if it's
somehow still running, and the node fences the app at its old epoch, on
disk. Its own copy, which may hold the writes the failover lost, is renamed
aside and kept: `relish volumes` lists it as
`/data.move-tombstone-m7-e0` (the failover's move and epoch), says a failover
set it aside, and it stays until you remove it with `relish volumes delete`.
It isn't one of the app's volumes, so the snapshot schedule doesn't archive
it, and a later `relish snapshot restore --from` neither looks for its archive
nor writes to it. To recover the lost writes, read it on that node, under the
volumes directory
(`/var/lib/reliaburger/volumes/<namespace>/<app>/data.move-tombstone-m7-e0` by
default): copy the rows out by hand, or copy the directory and start a
throwaway app on the copy through a host-path `source`, then remove the
tombstone. The node then becomes the
standby again, brought up to date by an incremental send against the copy
both nodes share, not a full one. If it doesn't come back within two minutes
of the failover, the leader gives the standby to another node, which starts
from a full copy.

**Failing over by hand.** When you know the home is gone and don't want to
wait for gossip's two minutes, or the leader has left it to you:

```text
$ relish volumes failover db --yes
default/db failed over from node-3 to node-2 (m7, epoch 1).
It starts from cut g4-31, taken 40s before: writes node-3 made after it are on
node-3's copy, which it keeps aside, not on node-2.
Follow it with `relish move status`.
```

`--yes` skips gossip's wait, never the writer lease's: the failover still
commits only once the leader hasn't renewed the home's lease for 80 seconds
(counted from its own takeover if it never has), and until then it's refused
with the seconds left (`Wait 23s more and ask again`). The leader also
refuses while its gossip roster calls the home alive or suspect, unless the
standby is alive and says it can stop the app if its owner dies, and during
a council's recovery hold. A home the roster no longer knows (gossip forgets
a dead member after about a minute, so a leader started since never heard
of it) is taken as gone: the lease's wait from the leader's takeover still
holds. So a node that's only paused or cut
off can't be failed over onto while its lease may still run; a VM paused
longer than that and then thawed is the one case the lease doesn't cover
([the writer lease](#the-writer-lease)). `--to NODE` names the standby, to
be sure; any other node is refused. The command asks for your confirmation
on a terminal and needs `--yes` otherwise, and an admin token. An agent
shouldn't run it on its own: it's not read-only, and only a person can know
the node is off. If the answer is that the outcome isn't known (a leader
change mid-write), `relish move status` lists the failover once it has
committed; don't ask again until it says.

A failover is refused, by name, when no node holds a whole copy of the
volume the app runs on, when the copy is on a retired node, and while a
move of the app is in flight. That includes a copy kept from before the app was
started afresh on another node, even once the app is back on its old one
([standby copies](images-and-volumes#standby-copies)). A copy taken before a move that was then
cancelled (a drain that gave up, say) still counts: the replica never left.
While a replacement standby seeds, the last whole copy, on the node that
held it, is still used by hand.

**A failover that can't start.** If the new home never starts the app (its
copy was lost, its disk failed), the failover is held for recovery after
ten minutes, like any move past activation: `relish wtf` reports
`failover-needs-recovery`, `relish move status m7` says why, and `relish
move resolve m7` gives the replica back to ordinary scheduling. It no longer
counts against the two at a time, but no other failover of that app starts
until it's resolved. If the new home dies, the failover is released by
itself.

The new home never starts the app on an empty volume in place of the copy,
even after the failover stops being listed for it: as for a cold move, it
records the copy it owes and refuses to make the volume until the copy is
live, or until you stop the app and remove the volume there ([moving a
replica](#moving-a-replica-to-another-node)).

**Breaking a failover on purpose.** Every release is checked by the
`failover-recovery` profile, and you can run it yourself from a source
checkout, on a Mac or on a Linux machine with `/dev/kvm`. It builds a
throwaway three-node quickstart cluster of its own (it never touches yours),
puts two nodes' volumes on Btrfs, runs a standby-protected app that writes a
numbered line a second to its volume, and breaks its failover in fourteen
ways: the home losing power, and again while it's also the leader; Bun
killed on the standby while the leader waits, and again the moment the
failover commits; the leader's Bun killed just before it decides, with a
window wide enough for that and again at the shortest, where the app must
wait for a person, and once more just after it decides; the new home's Bun
killed once the app serves there; the old home's Bun killed while it becomes
the standby again; the home back before two minutes, and back the moment the
failover commits; the home cut off from both peers with its Bun running, and
again with its Bun hung; and a home whose Bun freezes with a lease renewal
in flight and wakes up after the failover. After each, it reads the app's
own ledger in every copy on the two nodes that can run it and checks that no
two writers' runs overlapped, that nothing reached a copy set aside after
the failover was decided, that the loss was within `max_loss`, that the app
ended up on exactly one node, that its ledger there continues the one it had
before the fault, and that the old home became the standby again.

```sh
scripts/release/qualify-failover-recovery.sh --record /tmp/failover-recovery.md \
  --development-binaries /path/to/linux-binaries   # or nothing, for the release relish installs
scripts/release/qualify-failover-recovery.sh --record /tmp/zombies.md \
  --only zombie-partitioned,zombie-hung-bun
```

All fourteen take about 75 minutes, since the one that ends a race runs three
times (`--only NAME:COUNT` repeats any of them), and the record says what each one
proves, what it saw and how long each new leader took to take over. These
are real faults, a `kill -9`, a power cut, an nftables partition, a
`SIGSTOP`, which is why it's a script with a shell on each VM and not part
of `relish test --chaos`: the chaos suite works through Bun's API, under the
cluster's own test policy, and its node-kill fault leaves Bun running.

## Sizing a node's disk

A node's disk holds four growing things besides images and volumes: logs,
metrics, job data and the council log. Logs and metrics are capped by default
(`[logs] max_storage_mb = 2048`, `[metrics] max_storage_mb = 1024`; see
[Observability](04_observability.md)), and Bun refuses a cap larger than the
filesystem. Job data is the outcome ledger, its result index and the kept
output of failed tasks, under `<data>/task-arrays/`. It stays while the cluster
lists the run and goes about an hour after the run finishes, whether or not
anyone submits more work. Each chunk keeps the output of its first 16 failed
tasks only, so a run that fails everywhere costs a few hundred kilobytes of
output per thousand tasks, not a file per task.

Plan for job data at the measured bytes per task in
[Batch jobs](14_batch-jobs.md#execution-and-capacity-limits), multiplied by
the tasks a node finishes in an hour plus whatever the retained runs hold.
When job data and the audit log (`audit/`, see
[Audit log](10_security.md#audit-log)) together pass a quarter of the filesystem, or less than 1 GiB of it is
free, the node keeps running the chunks it already holds but advertises no free
slots, so it takes no new grants until retention frees space.

## When a node runs out of memory

A workload over its own `memory.limit` is killed inside its cgroup and
restarts with backoff. When the whole machine runs out, the kernel's OOM
killer picks a victim by `oom_score_adj` instead, and losing Bun stops the
node's discovery updates, health checks and, on an API node, the API. So Bun
runs at -900 (the `OOMScoreAdjust=-900` in the systemd units we ship and in
`relish dev`'s launch), and every app, init container, job and task starts at
+500. The kernel takes a workload or a task first, then the machine's own
daemons, and Bun last.

Check a node with `cat /proc/$(pidof bun)/oom_score_adj`. If you run Bun from
your own unit, copy `OOMScoreAdjust=-900` from
[Linux servers](https://github.com/reliaburger/reliaburger/blob/main/docs/linux-servers.md);
without it Bun runs at 0 and can lose to any daemon that asked for less.

### Small devices

Bun reads all of its code, and the code of the libraries it links, into memory
at startup and locks it there. Without the lock, a node short of memory has
the kernel drop pages of Bun's own code and read them back from disk when they
next run, and Bun's agent loop stalls while it waits. The lock costs memory
the kernel can't reclaim: about 120 MiB, which is 6% of a 2 GB node.

The lock holds only if the kernel's memory compaction leaves locked pages
alone, which takes `vm.compact_unevictable_allowed = 0`. The appliance and the
quickstart's VMs set it; on a server you set up yourself, add it to
`/etc/sysctl.d/` (the Linux servers guide shows how). Bun warns at startup
while it's `1`, the kernel's default: compaction can then unmap the locked
code under memory pressure, and the stalls come back.

On a node where that 120 MiB matters more than the stalls, turn the lock off:

```toml
[node]
lock_code_in_memory = false
```

Bun says so once at startup (`bun: not locking its code in memory`). The
trade-off is the stalls: under memory pressure, agent-loop turns can run long
again, and the loop-stall watchdog may write snapshots to the journal.

Keeping the lock and raising the memory alerts is the other way. Every alert
threshold is in `[alerts.thresholds]` ([alerts](04_observability.md#alerts));
on a fleet of 2 GB nodes, for example:

```toml
[alerts.thresholds]
memory_high = 90
oom_risk = 97
```

## GitOps

Point the config at a repository and the council leader keeps the cluster in
step with it. It merges the TOML files under `path` (an app declared in two
files is an error) and validates the result like `relish apply`. Its watched
tree uses the same inherited `_defaults.toml` values and directory namespaces
as `relish compile`. The configured `path` is the root: its own name adds no
namespace, and defaults outside it are not inherited. A workload's explicit
namespace wins. GitOps reconciles deletions too: delete an app from the
repository and it goes from the cluster.

To see it on your laptop, run the GitOps demo from a checkout. It starts a
one-node cluster, pushes `examples/gitops/repository` (a repository with
`_defaults.toml` and two namespace directories) to a `file://` repository,
applies an app by hand, and turns GitOps on with `examples/node/gitops.toml`.
Then it deletes an app from the repository and checks that GitOps deleted it
from the cluster, and that the hand-applied app survived every sync:

```sh
scripts/demo/gitops.sh
```

Like the rollout demo, it shows Bun's memory and CPU at every step and ends
with their average and peak ([measuring a
demo](01_deploy-an-app.md#rolling-deploys) has the details).

### What GitOps owns

GitOps owns only what it wrote. The cluster remembers, in Raft, every app,
namespace and permission a sync created or changed, and a sync removes only
those. Turn GitOps on in a working cluster, or commit an empty tree, and the
apps you deployed with `relish apply` stay where they are. A resource that
already exists and matches the repository is adopted the first time a sync
sees it: from then on GitOps owns it, and deleting it from the repository
deletes it from the cluster. A running test's `rbtest-*` namespace, and
everything in it, never enters a sync at all.

So GitOps and `relish apply` coexist, with a few rules for the resources
GitOps owns:

- `relish apply` of a GitOps-managed resource goes ahead and warns:
  `warning: namespace 'production' is managed by GitOps; manual changes are
  reverted on the next sync`.
- `relish delete`, `relish rollback` and `relish scale` of a GitOps-managed
  app are refused, because the next sync would undo them. Change the repository instead, or
  pass `--force` when you really want the cluster to differ for a poll.
- A forced delete also forgets the ownership. While the repository still
  declares the app, the next sync recreates it and owns it again.

A change the cluster refuses (an image that can't be bound, an identity a job
already holds) doesn't hold the others up. The sync applies every change it
can and records a partial result naming each refused one in the sync status.
The applied commit doesn't move until everything applies, so the next poll
retries the rest.

GitOps reconciles apps, namespaces, permissions, policies and failover
addresses (`[address.NAME]`). An address removed from the repository is given
up by its holder first, as `relish addresses remove` does; who holds an
address is the cluster's business, not the repository's. Any `[job.*]` declaration,
including a cron registration or a `run_before = ["app.web"]` migration, refuses
the whole commit before desired-state writes. The failed sync names the jobs;
the applied SHA stays at the previous successful commit. Use `relish apply`
with the migration and dependent app in the same manifest to execute their
ordering, or `relish batch` for batch work. Lettuce has no durable job identity
or dispatch path tied to a Git revision yet.

### Configuring it

```toml
[gitops]
repo = "https://deploy-bot:TOKEN@git.example.com/org/infra.git"
branch = "main"                  # default
path = "/"                       # default
poll_interval_secs = 30          # default
require_signed_commits = true
trusted_signing_keys = ["<GPG or SSH key fingerprint>"]
webhook_secret = "a-long-random-string"
```

The configuration lives in the cluster, in Raft, so every council member syncs
the same repository and a leader failover carries on where the last leader
stopped. A node's `[gitops]` section in `node.toml` only seeds it: the first
leader that finds the cluster without a configuration writes its own. After
that the cluster's copy wins. A node whose `[gitops]` differs logs the
difference and `relish wtf` reports it, but the node still syncs the
cluster's repository. A node with no `[gitops]` at all syncs it too.

Change the cluster's configuration with `relish gitops` (an Admin token,
and audited):

```sh
relish gitops status            # repository, last sync, warnings, what GitOps owns
relish gitops set gitops.toml   # a file with a [gitops] section, or node.toml
relish gitops disable           # stop syncing; what GitOps wrote stays
```

The credentials (a `user:token@` in the repository URL, and the webhook
secret) never reach Raft in clear: the leader seals them with a key derived
from the cluster master key, the way it seals CA keys. A configuration with a
credential therefore needs `[security] master_key_path` on the council
members, and `relish gitops status` never shows one.

The sync always reads every `.toml` file under `path`, subdirectories
included. Credentials go in the URL, either as `https://user:TOKEN@host/...`
or as a bare token, `https://TOKEN@host/...`. Bun strips them out of git's
process arguments and the clone's config in both forms, and hands them to git
through a credential helper; a clone an older Bun left with a token in its
config is cleaned the next time it's opened. With `require_signed_commits`, a commit that doesn't verify
against `trusted_signing_keys` isn't applied, and an empty key list refuses
everything. List full fingerprints: the 40-hex-digit GPG fingerprint of the
signing key or its primary key (case and spaces don't matter), or an SSH
key's `SHA256:…` fingerprint exactly as `ssh-keygen -lf` prints it. Git checks
the signature against the node's own GnuPG keyring or
`gpg.ssh.allowedSignersFile`, so install the public keys there. Even without
`require_signed_commits`, a commit that adds, edits or removes an app's or
job's `script` needs a signature from one of `trusted_signing_keys`, and so
does any script on the first sync.

A commit that leaves no `.toml` file under `path` at all (the files renamed,
moved elsewhere, or lost in a bad merge) is refused while GitOps owns
anything, since applying it would remove everything GitOps wrote. The sync
shows the error and waits for a commit that brings the files back. To remove
every GitOps-managed resource on purpose, commit an empty `.toml` file under
`path` instead; a comment line is enough. To stop GitOps without removing
anything, use `relish gitops disable`.

Every poll reconciles, not just polls that find a new commit: change or delete
a GitOps-managed app by hand and the next poll puts it back. Autoscaler
replica overrides and `relish stop` are left alone. A `git` command that runs
longer than two minutes is killed and the sync retried later, so a stalled
remote can't wedge GitOps. `relish gitops status` and the web dashboard's
GitOps page show the last sync.

A sync that lost the leadership it started with is abandoned before it
writes. It read the cluster's state in one Raft term, and the cluster refuses
its writes in any other, so a leader that lost and regained leadership mid-sync
can't apply a stale diff. The new leader's sync takes over.

### Plaintext secrets

An `env` value whose key looks secret (it contains `PASSWORD`, `SECRET`,
`TOKEN` or `CREDENTIAL`, or ends in `_KEY`, in any case) but isn't an
`ENC[AGE:...]` value gets a warning. It shows in the leader's log, in the
sync status (`relish gitops status`) and in `relish wtf`. The sync still
applies it: refusing would break repositories that worked yesterday. Encrypt
the value with `relish secret encrypt`, which reads it from a file or
standard input (see [Secrets](10_security.md#secrets)), and commit that
instead.

To sync on push rather than on the next poll, point a GitHub, Gitea or GitLab
webhook at `https://NODE:9117/v1/gitops/webhook` with the same secret. The
endpoint needs no token, only the HMAC signature (`X-Hub-Signature-256`) or
GitLab's `X-Gitlab-Token`. It refuses replays and is rate-limited
(`webhook_rate_limit`, 10 a minute by default). For a signed delivery a replay
is the same body again, whatever its delivery ID, since the signature covers
only the body; the provider's "Redeliver" button on an old delivery is
refused as a replay too. A GitLab token isn't a signature but the secret
itself, so anyone who captures one GitLab delivery holds your secret: there
only the delivery ID is checked, and the endpoint should sit behind TLS. A delivery refused for the
rate limit isn't counted as seen, so the provider's retry gets through.

A follower forwards an authenticated webhook to the leader. A clustered
`202 Accepted` confirms that the cluster has durably accepted the delivery;
the sync finishes later and pending work survives a leader change. A push
arriving during a sync remains pending for a later run. If leadership or
replication cannot be confirmed, the endpoint returns `503`; retrying the
original delivery ID is safe. Admission has one five-second budget, including
waiting for the validator, resolving the leader and forwarding or replicating
the trigger. Timing out releases the local rate and replay reservation.
The cluster retains the most recent 1,000
committed deliveries across restarts and leader changes. A delivery still
in that inventory is refused as a replay; one that was not admitted can be
tried again. Older deliveries can be admitted again after eviction.

Durable webhook admission changes both protocol and state formats. Check
`bun --compatibility` before upgrading. Before 1.0, recreate the cluster
with matching new binaries and re-apply the repository; older-format logs
and snapshots are refused rather than migrated.

## Backing up the council

The council holds the cluster's desired state: apps, jobs, tokens and the
rest. Turn on sealed backups to object storage, and you can rebuild a cluster
that has lost every council member. Don't wait long to decide: a minute
after the council loses its leader, nodes stop routing to each other ([When
the council has no leader](03_networking.md#when-the-council-has-no-leader)).


```toml
[cluster.backup]
url = "s3://backups/prod-council"   # or file://, gs://
interval_secs = 300                 # default
retain = 24                         # default
```

The leader writes one every `interval_secs`, encrypted with a key derived from
the cluster's master key. Each object is named after the state inside it: its
recovery epoch, Raft term and last applied log index, then the leader's clock
and the recovery id. Restores and retention go by that position, not by the
time. A former leader whose clock ran fast can't push correct backups out of
retention or win a restore with stale state, and the clock only breaks ties.
The leader confirms it's still the leader before each export, so a deposed
one skips it. Backups written by 0.2.0 or earlier are named by time alone;
they're left alone and never restored.

A backup is a small JSON envelope with the encrypted state in it as one
base64 string, about a third larger than the state itself. Its format follows
the cluster's state format, so a release that changes either refuses older
backups by name: `relish council recover` says the envelope version isn't
supported. Backups written before 0.3.4 stored the ciphertext as a list of
numbers, about 3.6 times the state, and 0.3.4 doesn't restore them; take a
fresh backup after upgrading.

A configured backup can still be off. With no master key on the node (there's
nothing to seal with, and plaintext state never leaves it), or a `url` the
object store can't open, the loop never starts. `relish wtf` reports either as
a critical `backup-disabled` finding naming the node and the reason. It warns
`backup-failing` when the leader's last export failed, or when nothing has been
exported for three intervals, and `backup-not-configured` when one council
member lacks `[cluster.backup]` while others have it: as leader, that member
would export nothing. Give every council member the same `[cluster.backup]`.
With none configured anywhere, `wtf`'s `backups` row is OK and says backups
aren't configured.

For `s3://` and `gs://`, Bun reads the standard variables of each backend:
`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`,
`AWS_REGION` (or `AWS_DEFAULT_REGION`) and `AWS_ENDPOINT` for S3 and
S3-compatible stores; `GOOGLE_SERVICE_ACCOUNT` (or `SERVICE_ACCOUNT`) and
`GOOGLE_APPLICATION_CREDENTIALS` for GCS. Set them in Bun's environment, and in
the shell you run `relish council recover` from. With none set, S3 falls back
to the instance's metadata credentials. Volume-snapshot upload and log and
metrics export read the same variables. Volumes aren't in it; snapshot those separately (see
`images-and-volumes`). Nor is the root CA's private key, which never enters the
council: its only copy is the backup `relish init` wrote for you, sealed to a
passphrase or your own age key. Check it with `relish ca verify` (see
`security`).

If every voter is gone, stop a surviving node and recover it:

```sh
relish council recover --data-dir /var/lib/reliaburger/data \
  --from s3://backups/prod-council --master-key /etc/reliaburger/master.key
```

With `--from`, it restores the newest backup that it can download, unseal
and parse, and whose state sits where its name says. A backup that fails any
of those (a torn upload, one sealed under another master key) is skipped with
a line saying why, and the next older one is tried. Recovery fails only when
none is usable, listing every backup and its reason. To see what's there, or to
pick one yourself:

```sh
relish council backups --from s3://backups/prod-council
relish council recover --data-dir /var/lib/reliaburger/data \
  --from s3://backups/prod-council \
  --backup council-e00000000000000000001-t00000000000000000004-…backup
```

`council backups` lists newest first, in the order recover tries them, and
needs no master key. `--backup` restores exactly that object, and fails rather
than falling back if it's unusable.

Without `--from`, it rebuilds the state from the node's own Raft directory:
its snapshot, if it has taken one, plus every committed log entry after it.
That only works on a node that was a voter, and the log is encrypted, so pass
`--master-key` (it defaults to `/etc/reliaburger/master.key` when that file
exists). Entries the node hadn't seen committed are left out. A node that was
stopped cleanly recovers every write it saw committed. A node that crashed may
have its record of the commit point one batch behind, since that record is
written with the next batch rather than on its own, so recovering a crashed
survivor can leave out its newest writes. It moves the dead
council's Raft directory aside (to `.raft-recovery-*/previous` in the data
directory, where you can delete it once the cluster is healthy) and stamps a
new recovery epoch, with a random recovery id that tells this recovery apart
from any other. The epoch lands above both the restored state's and any
epoch the node's own fence record knows of. It refuses while the node is still running, and the next
start finishes a recovery that crashed part-way. Starting the node brings up a
one-voter council that grows again as nodes rejoin, even if its config still
lists `cluster.join` seeds. New members receive the whole restored state.
Anything written after the backup is lost. The restored state keeps its API
tokens, join tokens and certificate revocations: the node's
`security.bootstrap_path` file seeds only a brand-new cluster, never a
recovered one. Nodes that saw the old council publish a newer service
catalogue than the backup holds still follow the recovered one, because each
recovery starts a new range of catalogue generations; a leader of the replaced
council stays refused.

Before it changes anything, it reads the voters of the council the restored
state came from (the data directory's last membership, or the backup's) and
asks each one's `/v1/health` whether it still serves a council. It refuses,
naming the voter, while any of them says yes, or answers in a way it can't
read. A voter that doesn't answer at all counts as gone. Pass `--api-port` if
your nodes' API doesn't listen on 9117. When the restored state names no
voters, it can't check, so it refuses too. Recovering a cluster that's still
alive splits the brain; `--force` skips the check once you're sure.

It also refuses a data directory whose fence record says another recovery
already replaced it (see below): recovering it would start a rival council
next to the one that fenced it. Re-enrol that node instead. `--force`
recovers it anyway, on an epoch above the one that fenced it, which in turn
fences that newer council when the two meet.

When a majority is gone but not every voter (two of three, say), the survivor
can't regrow the council alone, because changing membership needs a quorum
too. Stop it and recover it as above: the dead voters don't answer, so the
check passes without `--force`.

### A walk through a recovery

The whole council is gone, and one worker survives with backups turned on
(`[cluster.backup] url = "file:///var/backups/council"` here):

1. See what the backups hold.

   ```sh
   relish council backups --from file:///var/backups/council
   ```

2. Stop Bun on the surviving node (`systemctl stop reliaburger`, say), then
   restore the newest usable backup into its data directory.

   ```sh
   relish council recover --data-dir /var/lib/reliaburger/data \
     --from file:///var/backups/council --master-key /etc/reliaburger/master.key
   ```

3. Start Bun again. It comes up as a one-voter council on a new recovery
   epoch, and the reconciler regrows the council as nodes join.

   ```sh
   relish council status
   relish status
   ```

   For its first 80 seconds as leader (one writer lease plus its margin),
   the recovered council grants no
   [writer lease](#the-writer-lease), so apps with a standby stop and
   start again once it does
   ([#3285](https://github.com/reliaburger/reliaburger/issues/3285)). The
   backup doesn't say what the lost council granted: it may have failed an
   app over to its standby after the backup was taken, and the restored
   state puts it back on its old home. Waiting out every lease the lost
   council could have granted keeps the two from writing at once. Every
   recovery holds, with `--force` or without, and so does each new leader
   until one has held for the whole 80 seconds. The leader answers each
   renewal with `the council was recovered and grants no writer lease for
   ... ms more`, and the node's journal says `waits for its writer lease`
   until the hold is over. The app comes back on the restored state's node, with the data that node
   holds, which may be older than the standby's.

   **Every council recovery stops every app with a standby**, even when
   nothing failed over: for the 80-second hold, plus the time each app
   takes to start again once its lease is granted. Plan the recovery as an
   outage of those apps.

   **Before `recover --force`, stop the old voters**, or cut them off from
   the workers. The hold assumes the lost council is really gone. An old
   majority that's only partitioned still has a quorum on its side, and
   still answers renewals.

   What protects you when you can't: every recovery starts a new recovery
   epoch, and every renewal and every answer names one
   ([#3294](https://github.com/reliaburger/reliaburger/issues/3294)). A node
   that has had an answer from the recovered council ignores every answer
   from the old one, grant or refusal, and the old leader refuses it too,
   saying `this council was replaced by a recovery`. Bun writes the newest
   epoch it has heard to `writer-lease/recovery-epoch.json` in its data
   directory before it acts on it, so a restarted Bun keeps refusing the
   old council
   ([#3313](https://github.com/reliaburger/reliaburger/issues/3313)); the
   file names the kernel boot it was written in, and a reboot starts clean,
   as the leases do. The workload owner remembers the newest council it
   has had a lease from too. The old council's lease isn't cut short: nobody extends it,
   so the app stops within a minute, and starts again under the recovered
   council's lease once the hold is over.

   What it can't cover is a node that never hears from the recovered
   council: one cut off with the old majority, such as the node it
   promoted, goes on running under the old council's leases for as long as
   the partition lasts, while the recovered council grants the old home.
   That's two writers. A node that reboots forgets too: its record is from
   the old boot, so until the recovered council answers it, it can take a
   lease from the old one. So stop the old voters, or cut them off from
   every worker, before you recover with `--force`.

   If Bun can't read `writer-lease/recovery-epoch.json` (its journal says
   `can't read ...`), it asks for no writer lease until it can, so no app
   with a standby starts on that node. Remove the file only if you know no
   council was recovered on this boot.

4. Before an old voter comes back, stop it and wipe its replaced council
   state, so it rejoins as a fresh member (next section). It never heard of
   the recovery, so it isn't fenced yet, hence `--force`.

   ```sh
   relish council re-enrol --data-dir /var/lib/reliaburger/data --force
   ```

### Restoring onto a clean machine

Sometimes nothing survives: a fire, a flood, or a cloud account closed by
mistake. Then you rebuild on new machines from what you kept somewhere
else, and only from that:

- the council's sealed backups (`[cluster.backup] url`), which hold the apps,
  jobs, tokens and the rest of the desired state;
- the volumes' sealed archives (`[storage.snapshots] upload_url`), which hold
  the data;
- the cluster's keys: the master key, which opens both, and the root CA
  backup with its passphrase or age identity, kept apart from each other.
  For a cluster `relish setup` built, the master key and the root backup are
  in the bootstrap directory its report told you to back up, and the age
  identity that opens the backup is under `~/.reliaburger/root-backup-keys/`.
  For one you built with `relish init`, keep the master key file and the root
  backup off the cluster.

A new machine needs a node identity to start, and on a running cluster it
gets one from a member with a join token. With every machine gone there's
no member to ask, so you sign a *recovery identity* yourself, on your own
machine, from the root CA backup:

```sh
relish council recovery-identity --root-backup root-ca-backup.age \
  --node-id node-01 --out recovery-node-01.pem
```

It asks for the backup's passphrase (or takes `--passphrase-file`, or
`--identity` for a backup sealed to an age key), and never talks to a
cluster. The file it writes is a certificate the root signed for one node,
valid for an hour (`--ttl`, up to `7d`), and nothing else: no private key, so
nothing can use it for TLS, and a key usage no TLS client or server accepts.
It isn't a node identity either. The only command that takes it is `relish
council recover --recovery-identity`, which checks the restored cluster's
root signed it and that it hasn't expired by the recovering machine's clock,
gives the machine a node certificate from the restored Node CA with a key
made on the machine, and revokes two certificates in the recovered council:
the recovery identity, and whatever certificate an old machine of the same
name held. It writes the use into that node's audit log as
`council.recovery-identity-used`, which `relish audit` and `relish timeline`
show while you ask that node; the audit record stays on that machine, and
what the council replicates is the revocation.

Be clear about what that buys you. It's a record of your consent, not a
lock: anyone who holds a council backup and the master key can issue node
certificates without a recovery identity, so those two are what you guard.
"Revoked" means the recovered council won't take the same file again; a
council restored from an older backup, from before the revocation, would
take it again until it expires. That's why it lasts an hour by default.
Delete it once the machine has recovered.

Losing every node loses what changed after the newest backup and the newest
archive. The council comes back as the newest backup has it, and each volume
as its newest archive has it: apps you applied since the backup aren't there,
and writes since the archive are gone. Pick `interval_secs` for both with that
in mind.

Here's the walk-through, as `scripts/release/qualify-clean-restore.sh`
rehearses it before each release. The bucket is `s3://backups`, and the old
nodes were `node-01`, `node-02` and `node-03`.

1. Install the same release on three new machines, with the master key at
   the path the old `node.toml` names, the old configuration with each new
   machine's address, and the credentials the store needs in Bun's
   environment. Don't start Bun yet.

2. On your own machine, sign a recovery identity for the first machine. Here
   it keeps the name `node-01`; a new name works too. Copy the file to that
   machine.

   ```sh
   relish council recovery-identity --root-backup root-ca-backup.age \
     --node-id node-01 --out recovery-node-01.pem
   ```

3. On the first machine, see what the backups hold, and recover the newest
   one into its empty data directory with the recovery identity, which
   writes the node's identity where `node.toml` looks for it:

   ```sh
   relish council backups --from s3://backups/council
   relish council recover --data-dir /var/lib/reliaburger/data \
     --from s3://backups/council --master-key /etc/reliaburger/master.key \
     --recovery-identity recovery-node-01.pem --identity-dir /etc/reliaburger/identity
   rm recovery-node-01.pem
   ```

   The old voters don't answer, so it doesn't need `--force`. Once the
   cluster is up, decommission the old names that aren't coming back
   (step 7), so nothing waits for them and they can't be enrolled again.

4. Start Bun on it. It comes up as a one-voter council on a new recovery
   epoch, with the old apps, tokens and join tokens. Your old administrator
   token works again.

5. Enrol the other machines under new names, with a join token each, as a
   new node joins any cluster (`docs/linux-servers.md`, §4):

   ```sh
   relish join-token create --node-id node-04 --ttl 15m
   relish join-token create --node-id node-05 --ttl 15m
   ```

6. `relish apps` now shows every volume app waiting for its old home. See
   what the store holds for each, and restore it onto a new node, saying the
   old home is gone:

   ```sh
   relish snapshot list db --from s3://backups/volumes
   relish snapshot restore db --from s3://backups/volumes --to node-04 --node-is-off node-02
   relish move status
   ```

   An app that was running when the cluster died is still running as far as
   the council knows, so once the restore completes it starts on the new node,
   on the archive's data. Check the data before you send traffic to it.

7. Retire the old nodes that won't come back, so nothing waits for them:

   ```sh
   relish decommission-node node-02 --workloads-stopped --reason "machine lost"
   relish decommission-node node-03 --workloads-stopped --reason "machine lost"
   ```

A volume app whose home was the old `node-01` is the one to watch: the new
first machine has its name, so the council sees the home alive. A recovered
council doesn't know which homes kept their disks, so it holds every volume
app's homes: a home that still has the app's volume runs it as before, and
one that doesn't leaves it unstarted rather than start it on a new, empty
volume. `relish apps` shows the app not running, and `relish wtf` and
`relish inspect` say it's held after the recovery. Stop it, which lifts the
hold, restore it onto `node-01` itself, and apply it again:

```sh
relish stop db
relish snapshot restore db --from s3://backups/volumes --to node-01
relish move status
relish apply db.toml
```

If an empty volume is what you want (a cache, say), skip the restore: the
apply after the stop starts it on one. Applying it without the stop, as
GitOps does on every sync, keeps the hold.

The drill's last record is
[2026-12-27-clean-machine-restore.md](../qualification/2026-12-27-clean-machine-restore.md):
how long each step took, and what it lost.

### When the old voters come back

The voters you gave up on still hold the old council in their data
directories. Two of three old voters are a majority of it, so on their own
they would elect a leader and take writes: a second council. The recovery
epoch stops that, as long as they can reach the recovered side:

- A restarted voter doesn't serve Raft until gossip has joined and synced,
  and then for two anti-entropy intervals (20 seconds), unless every peer its
  membership names has advertised an epoch sooner. If any peer holds a newer
  epoch, it fences itself. On a network where gossip converges slowly, raise
  `[cluster] recovery_probe_window_secs`. The node logs when the window runs
  out without hearing from every peer. A single-voter council has no peers to
  wait for and serves as soon as gossip is up.
- A voter that talks to the recovered council, or to an already fenced
  peer, is refused with the newer epoch and fences itself on the spot.
- A fenced node serves no Raft, refuses writes, claims no leader, and stays
  fenced across restarts. It keeps running its workloads as a worker. If the
  fence can't be written to disk (a full disk), the node keeps retrying, and
  `relish council status` and `relish wtf` warn that a restart would forget
  it.
- Two councils on the same epoch with different recovery ids came from two
  separate recoveries, for example two survivors that two operators
  recovered independently. Each side fences itself as a `split` when it
  meets the other, because neither can tell which one is real. Pick the side
  to keep, stop one of its nodes and run `relish council recover --force` on
  it (its fence record says it's fenced, hence `--force`): it lands on a newer
  epoch, and the other side's nodes fence themselves against it. Re-enrol
  those.

`relish council status` shows such a node as `fenced` (its epoch column reads
`0 < 1`, or `1 split` for a split), and `relish wtf` reports it as CRITICAL
until you re-enrol it, so `relish status` counts it on its `wtf` line. If
status sees two leaders at once, its `council` line reads `SPLIT: leader node-1
AND node-4`; with no leader or no majority it reads `NO LEADER` or `QUORUM
LOST`, and the verdict is `DOWN`.
Stop the node, then:

```sh
relish council re-enrol --data-dir /var/lib/reliaburger/data
```

That removes the replaced council's Raft state (its log, snapshot and fence
record) and nothing else. Start the node with `cluster.join` pointing at the
current council: it joins as a fresh member, adopts the council's epoch, and
the reconciler can promote it to voter. `re-enrol` refuses on a node that
isn't fenced; `--force` overrides that for an old voter that never heard of the
recovery.

The fence has one gap. An old voter learns of the new epoch only from a node
that holds it: a recovered node it dials, or a voter of its own council that
serves the new epoch when it asks. A claim it merely hears over gossip makes
it ask, but doesn't fence it, because any node could forge one. **After `council recover`, don't start the old voters where
they can reach each other but never the recovered side.** Wipe them with
`relish council re-enrol` first, or keep them stopped until they can see the
recovered council. If two of them do come back cut off from it, they form a
council of their own; `relish council status` and `relish wtf` show it as two
recovery epochs and two leaders.

### A voter that missed a swap

The Raft port only takes RPCs from voters a node knows, or from a node one
of those voters names. That leaves one combination where a council can't
elect a leader on its own. A voter (node 2, say) lags while the council
swaps another voter out (node 3 for node 4), so node 2's membership still
lists the old voters. If node 3 and then the leader both stop, node 2 can
reach none of the voters it knows. Nobody can tell it that node 4 is a
voter, so it won't vote for node 4, and if node 4 needs that vote the
council has no leader. `relish council status` shows `NO LEADER`, and node
2 logs `none of the voters asked ... names it`.

Bring back the old leader or the swapped-out voter if you can: once node 2
reaches one of them, it learns of node 4 and the council elects a leader.

Otherwise recover the council, as above, and do it in this order. We haven't
tried these steps on a cluster in this situation, so don't skip the copy in
step 3.

1. Make sure that nodes 1 and 3 are off, and that they stay off until step 4.
   If the old leader comes back halfway through, you can end up with two
   councils.
2. Stop Bun on node 2 and on node 4.
3. On node 4, the voter that was swapped in, copy `/var/lib/reliaburger/data`
   to a safe place. The copy holds the cluster's secrets. Then run `relish
   council recover` there and start Bun. Node 2 is behind, so it's the wrong
   one to recover from.
4. Once `relish council status` shows a leader, wipe node 2's old council state
   with `relish council re-enrol --data-dir /var/lib/reliaburger/data --force`
   and start Bun on it. It joins as a fresh member. Do the same on nodes 1 and
   3 before you start Bun there again: they're old voters too. On each of them,
   `[cluster] join` must list node 4's gossip address.

A recovery can lose the newest changes. It keeps only what node 4 knew to be
committed, so a change made just before the leader stopped may be missing, and
a few more if Bun crashed on node 4. It also stops every app with a standby
for more than 80 seconds.

**Don't wipe node 2 before step 4.** Until then it's still a voter, and wiping
a voter can lose changes that the council had accepted.

### A node that lost its seat while it was down

This can only happen in a cluster with more nodes than council seats: eight
or more by default, or fewer with a smaller `[cluster] council_size`. A
council member that is down for 30 seconds or more can lose its seat to
another node. If it comes back and no seat is free, it doesn't know that it
was replaced. It keeps using the tokens it had when it stopped, so it still
accepts one that was revoked after it left. Restarting Bun doesn't help.

The steps below delete that node's old council state, so that it starts again
as a node without a seat. **`--force` doesn't check that the node really lost
its seat. On a node that is still a voter, it deletes a live voter's log.** So
do step 1 every time, and do one node at a time.

**On Reliaburger OS** you can't run step 3: a published image has no shell. If
steps 1 and 2 say the node lost its seat, switch the machine off, so that nobody
can use an old token on it. The only repair is to reinstall it. We haven't
tested this yet, so keep a backup of anything you need from that machine.
Reinstalling also deletes the volumes on it, so move them to another node before
you switch it off. Boot the installer with [`relish netboot
--reinstall`](17_appliance.md), then run `relish machines claim` with your
cluster directory and the machine's MAC address, without `--create`. It comes
back under its old name, so don't retire that name. **Never do this with the
cluster's first machine:** it would start a second cluster. Leave that one
switched off.

`relish council status` gives the first hint. The `MEMBER` column is what each
node believes about itself, so a node that lost its seat still says `voter`
there. Look for more nodes marked `voter` than the `Quorum:` line counts, and
for one whose `APPLIED` number stays still while the others' numbers grow. If
the node was the leader when it went down, it still calls itself `leader`, and
`relish status` says `SPLIT`.

If any node's role is `fenced` or `starting`, stop: this isn't that problem.

1. Ask every leader who is on its council, and who follows it:

   ```sh
   relish council status --output json | jq '.nodes as $all | $all[]
     | select(.role == "leader") | .node_id as $l
     | {leader: $l, epoch: .recovery_epoch, term, applied: .last_applied,
        council: [.members[] | select(.voter) | .name],
        learners: [.members[] | select(.voter | not) | .name],
        followed_by: [$all[] | select(.leader == $l) | .node_id]}'
   ```

   A node that didn't answer isn't in `followed_by`, so it never counts towards
   a majority. If a healthy cluster fails the checks below, get the silent nodes
   to answer and ask again.

   **One answer:** if its `followed_by` names more than half of its own
   `council`, that's the current leader. Go to step 2. If not, it may be a
   leader that was replaced, so stop here and delete nothing.

   **No answer, or more than two:** stop here and delete nothing. The old state
   may be what you recover from. Go to "A walk through a recovery" instead.

   **Two answers:** either the suspect node was the leader and doesn't know it
   was replaced, or you have two councils. Deleting the wrong one loses your
   cluster's state. The answer with the higher `term` is the current leader, and
   the other must be the suspect node. Go on only if all of this is true:

   - Both have the same `epoch`, and their `term`s differ.
   - The current leader's `followed_by` names more than half of its own
     `council`.
   - It also names more than half of the **suspect's** `council`. The nodes that
     used to vote with the suspect have moved on, so it can't have a majority.
   - The current leader's `applied` is at least the suspect's.
   - Since the suspect went down, nobody has deleted another node's council
     state or disk, and nobody has run `relish council recover`.

   If one of these is false, or you don't know, stop here and delete nothing.

2. Go on only if the current leader names the node in neither `council` nor
   `learners`, and its `applied` is at least the node's `APPLIED`. If the leader
   names it, the node is a voter, or is on its way back to being one. If the node
   has applied more than the leader, it may hold state the leader has lost.

3. On that node, stop Bun:

   ```sh
   sudo systemctl stop reliaburger
   ```

   Check that `[cluster] join` in its config lists the gossip address (port
   9443) of a node in the current leader's `council`. **With no `join`, the node
   starts a new cluster of its own.** The node you ran `relish init` on usually
   has none, so add it. Then keep a copy of the old council state, delete it
   and start Bun. Give the copy a name that doesn't exist yet: `cp` would put it
   inside a folder that does.

   ```sh
   sudo cp -a /var/lib/reliaburger/data/raft /root/raft-before-re-enrol
   sudo relish council re-enrol --data-dir /var/lib/reliaburger/data --force
   sudo systemctl start reliaburger
   ```

   The copy holds the cluster's old secrets. Delete it once step 4 has worked.

4. Check that it worked. `relish council status` should show the node's role as
   `worker`, or `learner` if a seat has come free. Then try a token you revoked
   earlier, on that node:

   ```sh
   RELIABURGER_TOKEN=<revoked token> relish --endpoint https://<node>:9117 status
   ```

   It must be refused as invalid. If the node still accepts it, stop Bun on that
   node and leave it stopped.
