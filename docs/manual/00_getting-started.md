# Getting started

Reliaburger is a batteries-included container orchestrator in a single binary.
One agent (`bun`) runs on every node; one CLI (`relish`) drives it. No
add-ons to install, no YAML sprawl.

## A cluster on your laptop

The quickest way to see all of it is a three-node cluster in Linux VMs on your
laptop, running real OCI containers with runc:

```sh
relish setup --quickstart
```

Relish installs a private copy of Lima, downloads a signed Ubuntu 26.04 guest image
and signed Linux binaries, forms an mTLS cluster, deploys a sample app and
checks it answers on <http://localhost:18080/>. Rerun the same command to
resume if it stops. It needs a Mac with Apple silicon, or Linux with QEMU and
KVM, plus about 8 GiB of free memory and 15 GiB of disk. From 0.2.2 there's
no Intel Mac build: the installer refuses one and suggests a Linux host, or
0.2.1, the last release built for Intel Macs. `--nodes 1` builds a single-node
cluster instead. `curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop`
installs the released `relish` and runs this for you. Without `--laptop` the
installer only explains the choices and installs nothing. A laptop cluster is
for development: until 1.0.0, Reliaburger is good enough for home labs and dev
clusters, not production.

The guest VMs don't update themselves. Ubuntu's automatic upgrades are
switched off in them, and needrestart, where it's installed, only lists what it
would restart. Left on, an automatic libc upgrade restarted Bun without
warning. The cluster is disposable and each release builds its guest image
again from a pinned Ubuntu image, so security updates arrive with Reliaburger
releases: upgrade `relish` and build a fresh cluster to pick them up.

On Linux, QEMU 10.2 and later abort as soon as the VMs talk to each other
over Lima's `user-v2` network, with `net_fill_rstate: Assertion 'size == 0'
failed`, while io_uring is open to ordinary users
([#1495](https://github.com/reliaburger/reliaburger/issues/1495)). Rolling
distributions such as Arch and Fedora 45 ship QEMU 11.1. Setup, `relish local
start` and `relish dev create` refuse that combination and say so. To get past
it, keep io_uring for root, and QEMU quietly does without it:

```sh
sudo sysctl -w kernel.io_uring_disabled=1
echo 'kernel.io_uring_disabled = 1' | sudo tee /etc/sysctl.d/90-io-uring.conf
```

The second line keeps the setting after a reboot. Installing QEMU 10.1 or
older works too. Then rerun setup.

On Linux machines you already have, 0.2.6 builds the cluster over
SSH instead:

```sh
relish setup --ssh ubuntu@10.0.0.1,ubuntu@10.0.0.2,ubuntu@10.0.0.3
```

The machines need Ubuntu or Debian, and passwordless `sudo` for that user. Every
machine is checked first, and if any fails nothing changes on any of them. Rerun
the same command to resume. Credentials stay on the machine you ran it from, so
back up the directory setup names when it finishes. `relish local` doesn't
manage these clusters. If a machine has several private addresses, give each
machine's address in the same order with `--advertise`. Afterwards `relish`
talks to port 9117 on the first machine, so a firewall in between has to let
you through; if it doesn't, setup and commands such as `relish status` print
the `ufw` rule to add, or the SSH tunnel to use instead. The
[Linux servers guide](https://github.com/reliaburger/reliaburger/blob/main/docs/linux-servers.md)
covers doing all this by hand.

Setup uses your own `ssh`, with your keys, `~/.ssh/config` and
`known_hosts`, and never asks a question, so a machine whose host key your
`known_hosts` doesn't hold yet stops it before anything changes
(`host_key_unknown`). Check that machine's SSH host key fingerprint on its
console or in your provider's panel, then add `--accept-new-host-keys`.
Setup then records the key of each machine your `known_hosts` holds no key
for, on first contact, as OpenSSH's `StrictHostKeyChecking=accept-new` does,
and its report lists every machine's fingerprints and marks the ones it just
accepted, so you can compare them. A key that changed since it was recorded
is refused even with the flag (`host_key_changed`), and so is a key of
another type from a machine you already know. If you reinstalled that machine, check its new
key and forget the old one with `ssh-keygen -R HOST`; if you didn't,
something may be intercepting the connection. `--remove` takes the same
flag, and lists the fingerprints the same way before it asks. On a new cloud machine, setup waits for cloud-init to finish before it
installs packages, so the two don't fight over `apt`.

To remove such a cluster, name the same machines with `--remove`:

```sh
relish setup --ssh ubuntu@10.0.0.1,ubuntu@10.0.0.2,ubuntu@10.0.0.3 --remove
```

It checks every machine first, shows what it found on each, and asks before
it changes anything; `--yes` skips the question. On each machine it stops
Bun and the workloads it left running, unmounts what they used, deletes
`/etc/reliaburger`, `/var/lib/reliaburger`, the unit and the binaries, and
drops the `reliaburger` firewall tables, the iptables rules for containers
and the eBPF programs, so no reboot is needed. Once every machine is clean
it deletes this computer's state and saved context for the cluster; if one
fails, it keeps them, so you can run the same command again. Run twice, it
finds nothing the second time. `--name` picks the cluster when you gave
setup one, and the command refuses machines that aren't that cluster's.
Setup's own report prints the exact command.

### Small machines: the lite profile

A standard node wants 2 GiB of memory. From 0.3.5 `--profile lite` builds
nodes that fit in 1 GiB, on either path:

```sh
relish setup --quickstart --nodes 1 --profile lite
relish setup --ssh ubuntu@10.0.0.1 --profile lite
```

The quickstart's VMs get 1 GiB each instead of 2, and its check wants a GiB
free per node plus one more, rather than two per node plus two: an 8 GiB Mac
with a browser open usually has that. Over SSH a machine needs 900 MiB, which
lets in the 1 GB free-tier machines (Google's `e2-micro`, AWS's `t4g.micro`).
When the standard check fails and lite would pass, setup says so.

It's the same binary and the same cluster. Setup writes
`[resources] profile = "lite"` into each node's config, and the node:

- samples its own metrics and scrapes its apps every 60 seconds instead of
  every 10 (`[metrics] collection_interval_secs` and
  `app_scrape_interval_secs`, which you can change);
- flushes its metrics buffer to disk at 10,000 rows instead of 50,000, and
  keeps at most 100,000 unflushed rows instead of 1,000,000, so a disk that
  refuses writes can't grow Bun by 200 MB;
- holds at most 256 connections open on its API (from 0.4.0), so a flood
  of clients can't take the node's memory. A client that connects while
  256 are open is disconnected at once, and gets in once another closes.

`relish status` shows a `profile` line on a cluster with a lite node, and
`relish agent context` carries the same line.

A lite quickstart VM also gets a 65,536-entry connection-tracking table.
The kernel sizes it from memory, and on a 1 GiB VM its 7,680 entries filled
up with the tour's apps on one node, so the kernel dropped packets. Setup
over SSH leaves the machine's own setting alone: if `dmesg` says
`nf_conntrack: table full`, raise it with
`sudo sysctl -w net.netfilter.nf_conntrack_max=65536`.

Measured on 1 GiB Lima VMs, Bun used 100–120 MiB idle or running the tour's
twelve containers, and peaked at 240 MiB during an upgrade
([record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-01-lite-profile-1gib-node.md)).

What you give up: a minute between samples, so short spikes can slip
between them, and about 450 MiB for workloads on a 1 GiB node, since the
node still holds back `reserved_memory` (512 MiB) for the OS and Bun. The
tour's apps fit; a database won't. Builds still run on the node (the tour's
took under a minute), and a build that runs out of memory is killed before
Bun is. A setup can't change profile halfway: rerun it with the profile it
started with. A one-node cluster on 0.3.5 or later, lite or not, upgrades
itself to a later release with the same cluster formats. 0.3.5 changes the
formats, so a cluster on 0.3.4 is set up again rather than upgraded.

Setup saves an admin credential for the cluster in `~/.reliaburger/context.json`
(readable only by you), so every `relish` command on this machine reaches the
cluster without flags. Then take the tour: `relish manual tour`.

Manage the laptop cluster with `relish local status`, `relish local stop`,
`relish local start` and `relish local destroy --yes`. `stop` and `start` also
take a single node, as in `relish local stop node-3`. Once a cluster is
destroyed, `relish local status` says there's no cluster by that name and
exits `5`. `relish uninstall` removes Relish itself once the cluster is gone.

## A server or a VM you already have

The guided path detects, installs and configures `bun` on this machine:

```sh
relish setup
```

It verifies `bun` against the release signatures, asks a few questions and
writes a starter `reliaburger.toml`. Pass `--yes` to accept every default.
Real containers need runc on Linux, and a cluster needs rootful runc with eBPF
(see `cluster-basics`). On macOS, use the quickstart above: it runs the same
runc path inside Linux VMs. Bun doesn't run Apple Container directly:
`--runtime apple` is refused.

## From source, without containers

You'll need Rust 1.97 or later. Build every binary, including the `testapp`
workload the examples run:

```sh
git clone https://github.com/reliaburger/reliaburger
cd reliaburger && cargo build --locked --bins
```

The built-in process runtime supervises plain OS processes, so you don't
need a container runtime to try it. It runs host binaries the node allows,
not images. From the repository root, start Bun with the example node config,
which allows the `testapp` binary:

```sh
target/debug/bun --runtime process --config examples/node/process-runtime.toml
```

Leave it running. In a second terminal, also from the repository root:

```sh
target/debug/relish apply examples/phase-1/proc-first-run.toml
target/debug/relish status
target/debug/relish apps
```

`relish status` should count one app running on its `apps` line, and
`relish apps` lists `hello` as `running`. Open
<http://127.0.0.1:9117/> for the web dashboard, or run `relish` with no
arguments for the terminal one. The process runtime supervises real processes but
doesn't isolate them, so keep it for trying things out.

## Checking a download

From 0.2.7, every release file carries a build
provenance attestation: a signed statement that the build workflow on `main`
made a file with exactly this SHA-256. Check the `relish` you installed with
the GitHub CLI (<https://cli.github.com>), the same command
`install.sh --help` prints:

```sh
gh attestation verify ~/.reliaburger/bin/relish --repo reliaburger/reliaburger \
  --signer-workflow reliaburger/reliaburger/.github/workflows/build.yml \
  --source-ref refs/heads/main
```

The last two flags matter: without them, any workflow in the repository, on
any branch, could have made the attestation. Any other release file works in
place of the binary: `SHA256SUMS`, `install.sh`, `metadata.json`, a guest
image. Releases before 0.2.7 and nightly builds carry no attestation, so the
check fails for them.

## Where to next

- The five-minute tour: `relish manual tour`
- Write and ship your own app: `deploy-an-app`
- Bring your Kubernetes manifests: `kubernetes`
- Form a real cluster on servers: `cluster-basics`
- Tokens, secrets and signed images: `security`
- Diagnose a broken cluster (`wtf`, `path`, `bench`): `diagnostics`
- Flags, environment variables, files and ports: `reference`
- Press `/` in this manual to search; `q` quits.
