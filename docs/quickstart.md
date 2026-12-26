# A laptop cluster

The command below installs the published, signed 0.4.1 release
(25 December 2026) and builds a laptop cluster from it. A laptop cluster is a
development cluster: until 1.0.0, Reliaburger is for developers and
enthusiasts trying it out, not for production. From the first `curl` to a
ready three-node cluster, with empty caches, 0.4.1's two staged installs on
Apple silicon took 204 s, with one VM restarted when its console went silent
([record](qualification/2026-12-25-v0.4.1-release-staged-install-apple-silicon.md)),
and 155 s
([record](qualification/2026-12-25-v0.4.1-release-staged-install-apple-silicon-2.md)).
About 105 s of each was the download, 1.3 GiB at 12.4 MiB/s on that day's
connection; the rest took under 100 s.
On clean Linux hosts the published 0.2.8 took a median of 84.8 s on x86_64
and 83.2 s on arm64, over three installs each
([record](qualification/2026-11-12-v04-cold-installs-linux.md)). Your
connection and what's already cached decide most of the time.

It runs on macOS on Apple silicon, or on Linux (x86_64 or arm64) with QEMU and
KVM. Intel Macs aren't supported from 0.2.2: the installer refuses one and
suggests a Linux host, or 0.2.1, the last release built for Intel Macs
(`curl -fsSL https://reliaburger.com/install.sh | RELIABURGER_VERSION=v0.2.1 sh -s -- --laptop`).

## Install and boot

```sh
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop
relish status
relish nodes
relish apps
relish logs hello
relish dashboard             # Ctrl-C stops the browser connection
```

`--laptop` picks the laptop cluster. Run the installer with no flag and it
only explains the choices, then exits with status 2 having downloaded nothing:
`--laptop` for this computer, `--ssh MACHINES` to put a node on each Linux
machine you already have over SSH, and `--install-only` for the CLI alone
when you set those machines up by hand (the
[Linux servers guide](linux-servers.md) walks through `relish init` and
`relish join`). To install Reliaburger's own OS on spare machines over the
network, install the CLI with `--install-only`, then follow the
[appliance chapter](manual/17_appliance.md) (`relish manual appliance`):
`relish image download --dir os`, then `sudo relish netboot os`. An unknown
option gets the usage and status 2. Options after `--laptop` that aren't the
installer's own go to `relish setup --quickstart`.

The installer says what it's fetching before each download (for example
`Downloading relish v0.2.6 for macos-aarch64 (95.1 MiB)...`), draws curl's
progress bar when you run it in a terminal, and finishes each download with
the bytes and seconds it took. In a log or a pipe it prints only those lines.

The installer keeps `relish` in `~/.reliaburger/bin`. If `~/.local/bin` is
already on your `PATH`, it links `~/.local/bin/relish` there and you're done.
Otherwise it prints the one line to add for your shell (`~/.zshrc`,
`~/.bash_profile` on macOS, `~/.bashrc` on Linux, `fish_add_path` for fish)
and asks, on the terminal, whether to add it for you. It never edits a file
without a yes. Pass `--no-modify-path` (`sh -s -- --laptop --no-modify-path`) or set
`RELIABURGER_NO_MODIFY_PATH=1` to keep everything inside `~/.reliaburger`.
Until you open a new terminal, setup prints next steps with the full path.

The default is three Linux VMs, running real OCI containers with runc. Relish
installs Lima in your user directory, downloads the release's guest image (Ubuntu
26.04, the release the appliance OS is built on, with runc and the node's
other packages already installed) and signed
Linux binaries, creates the cluster's credentials, then enrols each
node. It checks the authenticated APIs, the three-member council and a sample
container through the host ingress port. Open `http://localhost:18080/` to see
the sample app, a small page with what to try next. Your first application config is saved under
`~/.reliaburger/clusters/laptop/hello.toml`.

`relish dashboard` opens a temporary, read-only browser session on a loopback
port. Relish keeps the cluster credentials and CA verification on the CLI side;
you don't need to install the cluster CA in your browser or copy a token.
Ctrl-C stops the browser connection, leaving the cluster running. Use
`--no-open` to print the browser link, or `--port PORT` to select a local port.

There is no Rust build and no repository checkout in the published path.
Native macOS uses Apple's Virtualization.framework through Lima. Linux needs
QEMU, KVM access and Lima's host prerequisites already installed. QEMU 10.2
and later abort under Lima's `user-v2` network while io_uring is open to
ordinary users ([#1495](https://github.com/reliaburger/reliaburger/issues/1495)),
so setup refuses that combination; `sudo sysctl -w kernel.io_uring_disabled=1`,
or QEMU 10.1 or older, gets you past it. Allow at
least 8 GiB of available memory and 15 GiB of free disk for the default cluster
(with `--profile lite`, 1 GiB VMs and a GiB free per node plus one;
[getting started](manual/00_getting-started.md#small-machines-the-lite-profile));
image download time also depends on your connection. The VMs don't install
anything at first boot, so setup doesn't depend on Ubuntu's package mirrors. No host directories are mounted into the VMs. Managed Lima state lives under
`~/.reliaburger/lima`, isolated from your normal Lima configuration.

Relish pins Lima 2.2.1, whatever Lima you have installed yourself. Older Lima
releases have two problems for the quickstart: before 2.1.3 any user inside a
QEMU VM could reach the guest agent's socket and become root
([CVE-2026-53657](https://nvd.nist.gov/vuln/detail/cve-2026-53657)), and
before 2.2.0 the guest agent leaked a socket for every connection forwarded
to a host port ([lima-vm/lima#5210](https://github.com/lima-vm/lima/issues/5210)),
so a script polling the API slowly filled the guest's memory. Relish uses
Lima's default port forwarder; you don't need `LIMA_SSH_PORT_FORWARDER`.

Each VM takes its time from your Mac. Lima's guest agent sets the guest clock
to the host's whenever the two drift more than 100 ms apart, checking every
10 s, so the guests catch up within seconds after the laptop wakes from sleep
and don't need to reach an NTP server. That makes Lima the guests' only clock
source: the guest image ships with Ubuntu's time daemon (chrony on 26.04)
disabled, and provisioning disables chrony or systemd-timesyncd on a stock
Ubuntu image. With both running, they fought, and the guest clock jumped back
about 0.1 s every 10 s.

The VMs don't update themselves. The guest image ships with Ubuntu's
`apt-daily.timer`, `apt-daily-upgrade.timer` and `unattended-upgrades` masked,
and provisioning masks them on a stock image or an older guest image too.
Where needrestart is installed, it's set to list the services it would restart
and restart none. Left on, they upgraded libc in a guest and restarted Bun
without warning: a short API outage, with every workload restarted
([#2274](https://github.com/reliaburger/reliaburger/issues/2274)). A laptop
cluster is disposable, and each release builds its guest image again from a
pinned Ubuntu image, so the guest's packages change with releases, never under
a running cluster. Security updates arrive with Reliaburger releases: upgrade
`relish` and build a fresh cluster to pick them up.

For a smaller single-node cluster:

```sh
curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop --nodes 1
```

To install only the CLI, pass `--install-only` instead of `--laptop`. Then
start it separately:

```sh
relish setup --quickstart --nodes 3
```

Homebrew installs the same CLI from 0.2.7: `brew install reliaburger/tap/relish`,
then `relish setup --quickstart`. Homebrew owns that copy, so `brew upgrade
relish` updates it and `relish uninstall` leaves it for `brew uninstall relish`.

Use `/install.sh`: GitHub Pages serves the same static page to browsers and
curl, so the site's root is HTML. The bootstrap downloads a complete,
version-specific installer over HTTPS before running it. That installer pins
the native CLI's SHA-256; Relish separately requires the compiled-in release
signing key for guest binaries and for the guest image's checksum. Lima archives
have fixed checksums. The initial shell bootstrap trusts HTTPS. Both scripts are plain POSIX sh,
so any `sh` runs them; pass installer options after `sh -s --`.

## Resume, stop and remove

```sh
relish local status
relish local stop
relish local start
relish local destroy --yes
```

`stop` and `start` also take one node, by the name `relish nodes` shows, its
number or `node-N`, so losing a machine is one command:

```sh
relish local stop node-3     # the other two keep the council's quorum
relish local start node-3    # boots it and waits for its API
```

Two stops ask for `--yes` first. Node 1 carries every host forward (the CLI
endpoint, the ingress on `localhost:18080` and the registry), so while it's
down the cluster keeps running but `relish` can't reach it. And stopping a
node that would leave fewer than two of three running costs the council its
quorum. Both are fair experiments; neither should happen by accident.

Setup shows a line per step as it goes: each download with its size and
speed, each VM boot, and each node's install, enrolment and start. It ends with
a short summary of where the time went. Add `--timings` to also print every
step's duration. Each run, successful or not, saves the same data as JSON in
`~/.reliaburger/clusters/laptop/timings.json`. On an M2 Max, a three-node
cluster took about 3¼ minutes with an empty cache (1½ of them downloading)
and under two minutes with cached downloads; the
[measurements](qualification/2026-09-23-quickstart-timings.md) have the detail.

Setup saves ownership and credentials before creating VMs. Building the
cluster, from the first VM boot to the demo app, has a five-minute deadline.
Downloads don't count towards it, because their speed is your network's. When a
connection drops, stalls (no data for 30 seconds) or the server answers with a
temporary error, setup reconnects and asks for the rest of the file, and the
progress line says so (`resumed at 113.1 MiB (retry 2)`). It gives up only
after ten attempts in a row that bring no new data, or after 30 minutes of
downloads in total; the partial file stays, and the next run resumes it. The
installer's own `curl` download does the same, up to five attempts, and prints
a line for each one. If setup
fails or runs out of time, rerun the same command. It reuses verified cached
assets, the original CA and the owned VMs. A retry won't silently
change the version, topology or ports, or replace a previously running VM
that disappeared. The error tells you where the checkpoint lives.

`status` checks every owned VM and its authenticated API. Exit 0 means every
node is running and its critical subsystems are ready. Missing or stopped VMs,
unresponsive APIs and unavailable evidence return exit 1 after printing the
observations. A saved provisioning checkpoint is not a live health check.

`stop` preserves data. It asks each guest to power itself off, so every node
shuts down cleanly in a few seconds. If a guest is still running after two
minutes, `stop` says so and falls back to `limactl stop`, which cuts the
power after 30 seconds. `destroy --yes` removes only the VMs named in this
cluster's saved record, along with its credentials and checkpoints. It keeps
the downloaded tool and image cache for future clusters. `--name NAME` selects
a different saved cluster; setup currently supports one active CLI context.

To remove Reliaburger from the laptop afterwards, destroy each cluster, then:

```sh
relish uninstall            # asks first; --yes skips the question
```

It removes the CLI, its `~/.local/bin` link, the private Lima tools, the
download cache and the managed Lima home. It refuses while a quickstart cluster
or managed VM still exists and names the `relish local destroy` command to run.
Anything else under `~/.reliaburger` stays, and it lists what it kept. It
doesn't edit your shell's rc file; if you added the `PATH` line, it reminds
you to remove it.

The API forwards bind loopback ports 19117–19119. The first node's HTTP ingress
uses 18080, and its authenticated HTTPS Pickle registry uses 15050. Change these
with `setup --quickstart --api-port PORT --ingress-port PORT --registry-port PORT`
if needed. Other guest ports aren't automatically exposed. The saved context
records the explicit host forwards so catalogue tests don't guess guest ports.
Older development clusters without a registry forward can still be stopped or
destroyed; recreate them to use the new setup ports.
The context contains an administrator credential and is stored with mode 0600;
normal CLI commands read it without requiring a VM shell. The node APIs use
TLS and pinned cluster CAs. Explicit `--endpoint` settings don't inherit this
context's credentials.

Each VM runs Bun as `reliaburger.service`. systemd restarts it 2 seconds after
it exits, and `OOMScoreAdjust=-900` makes the kernel kill workloads before
Bun when the guest runs out of memory: Bun starts every workload, job and task
at `oom_score_adj` +500. Containers resolve `.internal` names
through Bun, and everything else through the guest's own resolvers from
`/etc/resolv.conf`, not a public one.

For guest diagnostics, use the VM name printed by `relish local status`:

```sh
LIMA_HOME="$HOME/.reliaburger/lima" \
  ~/.reliaburger/tools/lima-2.2.1/bin/limactl shell VM_NAME \
  sudo journalctl -u reliaburger.service --no-pager -n 100
```

## Signed candidate qualification

A release candidate can use an explicit HTTPS mirror of its unchanged assets:

```sh
relish setup --quickstart --release-mirror https://YOUR_HOST/candidate
```

This keeps guest-image and binary signatures enabled. It
cannot be combined with development binaries. Repeat the mirror option when
resuming. The [release guide](releasing.md#qualifying-a-candidate-from-another-host) covers
candidate verification and the matching installer environment variable.

## Development qualification

To try a change that isn't in a release, build Linux `bun` and `relish` with
`--features ebpf` and supply their directory explicitly. Once main changes a
format after a release, a build from it carries a `-dev` version (as
`0.2.0-dev` did before 0.2.0), and setup refuses to download release nodes for
it, because none exist and the last release speaks older cluster formats:

```sh
RELIABURGER_HOME=/absolute/path/to/isolated-state \
  target/debug/relish setup --quickstart \
  --development-binaries /absolute/path/to/linux-binaries
```

This bypasses release downloads for those two operator-supplied binaries. With
no release to take the built guest image from, it boots the stock Ubuntu cloud
image that image is built from, checked against its pinned SHA-256. That's
much slower than a release. The stock Ubuntu 26.04 image can't name its
network interface on its first boot (it renames `eth0` to `enp0s1` and
stalls), so on a Mac the boot watchdog restarts each VM about 30 s in, with
the note "restarted a VM whose console went silent". The second boot then
installs the node packages from Ubuntu's mirrors, which took about 130 s on
the Mac Studio: roughly 200 s per VM in all, or longer when the mirror is
slow. A release image boots in about 65 s. If setup stops at its deadline,
rerun the same command to resume. It still verifies the Lima archive. It
prints a notice and does not count as qualification of a signed, downloadable
release. Use the same `RELIABURGER_HOME` for subsequent CLI and lifecycle
commands.

To test a change to the guest image itself, boot one you built with
`scripts/release/build_guest_image.sh` instead of the stock image. Name it,
and the SHA-256 you expect it to have, in two environment variables:

```sh
RELIABURGER_HOME=/absolute/path/to/isolated-state \
  RELIABURGER_DEV_GUEST_IMAGE=/absolute/path/to/guest-aarch64.qcow2 \
  RELIABURGER_DEV_GUEST_IMAGE_SHA256="$(shasum -a 256 /absolute/path/to/guest-aarch64.qcow2 | cut -d' ' -f1)" \
  target/debug/relish setup --quickstart \
  --development-binaries /absolute/path/to/linux-binaries
```

The image must be for the host's architecture, since a laptop's VMs run its
own. Setup hashes the file and refuses it unless the digest matches, then
boots it with no package installs and no restart, like a release image. These
variables are for development only: setup refuses them without
`--development-binaries`, so a release quickstart always boots the signed
release image.

The [release runbook](releasing.md) lists the gates a candidate passes before
it's published, including clean-host timing, interrupted setup, real container
networking, restart, recovery and cleanup.

The demo uses Docker's public ECR BusyBox repository, pinned to the same image
index digest as the test workload. It does not need a Docker Hub login. Public
registry availability and quotas still apply; setup only succeeds after the
container answers through ingress.
