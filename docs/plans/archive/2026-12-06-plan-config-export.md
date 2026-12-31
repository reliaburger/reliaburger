# Plan: export a cluster's configuration, import it into a fresh one

Issue [#2108](https://github.com/reliaburger/reliaburger/issues/2108), in
0.3.6. The maintainer agreed it on 19 November 2026 as a rider on 0.4.0
([the 0.4.x review](../2026-11-19-review-0.4.x.md), section 4, item 1); it moved
to 0.3.6 so the export exists on the cluster people leave when they cross
into 0.4.0.

## Why

Before 1.0.0 nearly every release changes a cluster format and needs a fresh
cluster ([compatibility before 1.0.0](../../releasing.md#compatibility-before-100)).
Crossing a bump today means re-applying everything from wherever you keep it,
and anything applied by hand is lost. The export writes what the cluster
holds as the TOML `relish apply` takes; the import applies it to a new
cluster. It's a logical export, not a migration, so it needs no
compatibility code.

## The commands

`relish export` and `relish import` already mean Kubernetes YAML (they
convert between manifests, offline), so these live under `relish cluster`,
beside `relish cluster create`:

```console
$ relish secret keygen --out export.key          # once: an age key pair
$ relish cluster export ./prod-export --seal-to age1...
$ relish cluster import ./prod-export --key export.key
```

- `relish cluster export DIR [--seal-to PUBLIC_KEY]` reads the cluster and
  writes `DIR`, which must be empty or not exist yet. It changes nothing on
  the cluster, though the cluster's audit log records it, since with
  `--seal-to` it hands over every secret. It needs an unscoped Admin token.
- `relish cluster import DIR [--key FILE]` reads `DIR`, checks its format
  version, and applies it to the cluster the context points at.
- `relish secret keygen --out FILE` writes an age identity file, the same
  format `age-keygen` writes, and prints its public key. Either tool's key
  works.

Both take `-o json`.

## The file layout

```text
DIR/
  manifest.toml                 format version, how secrets travelled, what was left out
  cluster.toml                  [namespace.*] (with their quotas), [permission.*], [policy.*]
  namespaces/<ns>/apps.toml     that namespace's [app.*]
  namespaces/<ns>/jobs.toml     that namespace's scheduled [job.*]
```

Apps are split by namespace because two namespaces may each have an app
called `web`, and one TOML file can hold only one `[app.web]`. Jobs get
their own file because `relish apply` takes policies and jobs in separate
manifests. Every file is one `relish apply` takes as it is, so an export
also reads as documentation of the cluster, and can live in git.

The import applies `cluster.toml` first, waits for any namespace with
`secret_key = true` to get its key, then applies each namespace's apps and
jobs, in name order.

### The format version

`manifest.toml` carries `format = 1`, the export's own version. It isn't
the cluster's `protocol` or `state` number (`src/compatibility.rs`): those
describe Raft entries, snapshots and the wire between nodes, and none of
them reach the export, which is the TOML a person writes. 0.3.6 bumps
`state` from 78 to 79 (#2703) and an export written by 0.3.6 still imports
into 0.4.0, because the import only ever sends `relish apply` manifests to
the new cluster's API.

The import refuses a `format` it doesn't know, naming both numbers. That's
the only compatibility check. The format version changes when the layout or
`manifest.toml` changes, not when a cluster format does. If a release
renames a field of the TOML itself, the import refuses that file with the
parser's message naming the field, as `relish apply` would; before 1.0.0 the
fix is to edit the file by hand.

## What goes in

| Kind | Where | Notes |
|---|---|---|
| Apps | `namespaces/<ns>/apps.toml` | The spec as declared, not the one the cluster filled in: policy defaults fill in again and tags bind to digests again on the new cluster. An app a template made is written as a plain app with its `provenance`; the cluster never keeps templates. |
| Scheduled jobs | `namespaces/<ns>/jobs.toml` | Jobs with a `schedule`, as declared. |
| Namespaces and quotas | `cluster.toml` | A quota is part of `[namespace.X]` (`cpu`, `memory`, `gpu`, `max_apps`, `max_replicas`), and so is `secret_key`. |
| Permissions | `cluster.toml` | |
| Policies | `cluster.toml` | |
| Secrets | in place, in each `env` | Sealed to the operator's key with `--seal-to`; left out without it. |

## What's left out, and said so

The command prints what it left out, and writes the same list into
`manifest.toml`:

- **Secrets**, without `--seal-to`: each `ENC[AGE:…]` value is dropped from
  its `env`, and the report names every one (`prod/api env.DB_PASSWORD`). A
  value the cluster can't decrypt any more is left out the same way, with
  its own reason.
- **One-shot jobs**: applying one would run it again.
- **Deploy hooks** (`run_before` jobs): the cluster keeps the hook but not
  the apps it runs before, so it can't write the `run_before` line back.
- **Stopped apps** are exported with their replicas, and listed: they start
  on the new cluster.
- **Autoscaler adjustments**: the autoscaler starts from each app's
  declared replicas.
- **GitOps settings**: set them again with `relish gitops set`. The apps
  GitOps wrote are exported like any other.
- State that isn't configuration, always listed: API and join tokens, deploy
  history and rollbacks, volumes' data and snapshots, images in the built-in
  registry, job runs and their results, logs, metrics and events, proposals
  and leases, and the cluster's CAs, keys and node identities.

Builds and templates aren't listed: the cluster never keeps either.

## Secrets: the operator's key

**Decided by the maintainer, 6 December 2026:** the export re-encrypts
each secret to a key the operator supplies, and the import takes the
matching private key. The old cluster's master key never leaves it, and the
export is safe to keep in git. Without the key flag the export leaves
secrets out and says so; it never writes plaintext.

The key is an **age X25519 key pair**, from the `age` crate the cluster
already uses for `ENC[AGE:…]` values (`src/sesame/secret.rs`). No new crate
and no new primitive. A passphrase would have needed scrypt or a KDF and
AEAD of our own; a key pair also lets someone export without being able to
read the result.

1. `relish cluster export --seal-to age1…` sends the public key to
   `POST /v1/cluster/export`. The answering council member opens each value
   with the namespace's keys, as a node does at launch, and seals it again
   to the operator's key. Plaintext lives only inside that call.
2. The export keeps the `ENC[AGE:…]` form, and `manifest.toml` names the
   public key.
3. `relish cluster import --key FILE` checks the file's public key against
   the manifest's, refusing a wrong key before it applies anything. It opens
   each value, seals it to the new cluster's key (the namespace's own, when
   it has one), and applies. The plaintext never leaves `relish`'s memory.

A sealed export isn't for `relish apply` straight: its values are sealed to
the operator, not the cluster, so the app would fail at launch. Each file
with sealed values says so in a comment at its top.

## Tests first

- **Unit, server side** (`src/bun/cluster_export.rs`): which kinds go in,
  the declared spec winning over the stored one, one-shot jobs and hooks left
  out, secrets dropped and named without a key, sealed to the key with one,
  an unreadable secret named, and no plaintext anywhere in the answer.
- **Unit, relish side** (`src/relish/cluster_export.rs`): the file layout,
  the manifest's format version, the left-out report's text, an unknown
  format refused, a wrong key refused.
- **Round trip** (`tests/suite/cluster_export.rs`): a council with every
  kind (two namespaces, one with a quota and its own secret key, an app with
  a sealed secret in each, a permission, a policy, a scheduled job) behind a
  real API; export, import into a second empty council, export again, and
  the two exports match, byte for byte without secrets and value for value
  once the sealed values are opened. The export files never contain the
  plaintext, and a wrong key fails before anything is applied.
- **An upgrade across a format bump**: not possible yet. The test needs an
  old build that has `relish cluster export`, and the first is 0.3.6 itself.
  The release runbook gains a step for 0.4.0's gate instead: export from a
  0.3.6 cluster, import into the candidate, every app healthy.

## Try a change on a copy of production (#1684)

[#1684](https://github.com/reliaburger/reliaburger/issues/1684) wants a
throwaway copy of a cluster's apps and settings, with no data and secrets as
stand-ins. This export is most of that copy: the same files, imported into a
cluster from `relish local`, with secrets left out. What #1684 needs beyond
it is stand-in values for the secrets the report names. Nothing here is
built for it.

## Docs

- The manual's upgrade section and [releasing.md](../../releasing.md)'s
  fresh-cluster section point at the export.
- The book's "Changing the Tyres at Full Speed" chapter, which covers
  upgrades, gains a section on the export and why it isn't a migration.
- README.md and docs/README.md list the commands.
