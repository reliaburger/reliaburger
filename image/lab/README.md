# The netboot lab

This is the lab for spike stages S2 to S4 (the plan and log are `docs/plans/archive/2026-09-28-plan-appliance-lab.md`). It builds a small LAN out of QEMU VMs on one Apple silicon Mac:
- a home router that hands out addresses and nothing else;
- a netboot server;
- up to five aarch64 appliance nodes that install themselves over the network and form a cluster;
- a virtual Wyse 3040.

It also holds the release gate's hardware lane, `run-lab.sh`, which runs the same checks on real machines ([section 9](#9-the-hardware-lane)).

Everything runs as your user. You don't need root, socket_vmnet or Lima.

The scripts keep their state (VM disks, logs, keys, seeds, downloaded artefacts) in `work/`, which git ignores. Nothing here builds images. CI does that (`.github/workflows/appliance.yml`), and the lab stages what a CI run produced.

## What you need

```sh
brew install qemu gh zstd mtools
gh auth login
```

## How the network fits together

```
Mac ── ssh 127.0.0.1:2222 ──> server VM (Ubuntu 26.04 arm64, HVF)
                               ├─ wan: QEMU user network (internet, NAT for the lab)
                               └─ lan ─┬─ br0 192.168.105.1   the "home router": dnsmasq,
                                       │                       addresses only, NAT out of wan
                                       └─ netns nb 192.168.105.2  the netboot server: dnsmasq as
                                                                  ProxyDHCP and TFTP, HTTP on 8080
QEMU hub 0 (inside the server's QEMU) ── 40 unix-socket slots ── nodes and virtual Wyses
```

- The router reserves 192.168.105.101 to .108 for the node MACs `52:54:00:00:01:01` to `:08` (`conf/router.conf`). bun's `bootstrap_peers` need literal addresses. Anything else gets an address from .100 to .199.
- The netboot server never hands out an address. It answers PXE requests with a boot file (`conf/proxy.conf`), exactly as `relish netboot` will next to a real router.

Three things about macOS and QEMU shaped this design:
- **UDP multicast doesn't work.** `-netdev dgram` fails on macOS with `EADDRNOTAVAIL`, so the shared segment is a QEMU hub inside the server's own QEMU process instead.
- **A hub slot can't be reused.** Its stream server doesn't deliver frames to a second client on the same slot. So every QEMU start takes a fresh slot from a counter, and `server-up.sh` resets the counter. There are 40 slots; when you run out, restart the server.
- **Homebrew's aarch64 edk2 can't network-boot under HVF on Apple silicon.** It has no RNG, so its network stack doesn't load. `rbnode.sh install` therefore starts our iPXE with `-kernel`, like booting an iPXE USB stick. Firmware PXE works under TCG, which is what the virtual Wyse uses.

## 1. Build the server

```sh
./build-server.sh      # the first time: fetches the cloud image, runs cloud-init, reboots
./server-up.sh         # afterwards: starts the existing server
./fetch-ovmf.sh        # Ubuntu's x86-64 OVMF, for the virtual Wyse
```

The first build takes a few minutes, most of it cloud-init waiting for the network once. The server has 2 GiB of RAM and an SSH port forward, and `./ssh.sh` gets you in.

## 2. Stage a build

Take a green `appliance.yml` run and stage its artefacts on the netboot server:

```sh
gh run list --workflow appliance.yml --branch feat/appliance-image
./stage-artefacts.sh <run-id> aarch64 <version>          # nodes
./stage-artefacts.sh <run-id> x86_64 <version>           # the virtual Wyse
```

The version is the image version from the run's step summary, for example `2026.40.22`. Staging puts iPXE and `boot.ipxe` on TFTP, and the installer, the signed disk image and its `SHA256SUMS` under `http://192.168.105.2:8080/<arch>/`.

By default TFTP serves iPXE's `snp` build, which drives the NIC through the firmware's own driver. The lab's runs so far used the full-driver `ipxe.efi`; `IPXE=full ./stage-artefacts.sh …` serves that one instead.

Artefacts only last a day, so stage them soon after the run.

## 3. Netboot the nodes

```sh
for n in 1 2 3 4 5; do ./rbnode.sh $n install fresh & done; wait
```

Each node gets a blank 10 GB disk and 2 GiB. It starts iPXE, takes its reserved address from the router and its boot script from the ProxyDHCP, and chains the installer. The installer checks the signature and streams the image onto the disk. On the first run, all five installed at once in 42 s, and none used more than 32 MiB of anonymous memory while streaming. `./show.sh rb1.install.log` shows what happened.

## 4. Form the cluster

Use the release that the image's bun came from; the run's step summary names it. The lab seeds its nodes the way the manual seeds real machines, with `relish cluster create --bare-metal`:

```sh
./fetch-relish.sh <release-tag>          # relish for the Mac (work/relish) and the server
./seed-lab.sh 5                          # the cluster, and a seed per node in work/cluster/stick/seeds
for n in 1 2 3 4 5; do ./rbnode.sh $n run; done
./ssh.sh '. ~/lab/env.sh; relish nodes; relish council'
```

`seed-lab.sh` runs `relish cluster create --bare-metal` on the Mac, naming each node's reserved MAC and address, with `--yes` to skip the master-key backup prompt (the lab's cluster is disposable). The cluster's PKI is made there. Node 1's seed carries the cluster's keys, and every other seed a single-use join token, so the joiners enrol with node 1 on their first boot. The cluster's directory is `work/cluster`, and its `secrets/` hold the master key and the admin token. The script then puts the admin token, the root CA and an `env.sh` on the server, because relish runs there: the server is on the nodes' network and in their `operator_cidrs`, and the Mac isn't. `OPERATOR_KEY="ed25519:…"` passes the key cluster bun upgrades need.

`rbnode.sh run` passes a node its seed (`work/cluster/stick/seeds/<mac>.seed`) as the `reliaburger.seed` systemd credential, and bun's `appliance prepare` takes it from there. It also passes the lab's SSH key as the `ssh.authorized_keys.root` credential, the only thing that starts sshd on the appliance. So `ssh -F work/ssh_config root@192.168.105.101` works.

### Or seed from a USB stick, as on real machines

The manual's bare-metal chapter (`docs/manual/17_appliance.md`) carries seeds to real machines on a stick labelled `RBSEED`. To try that path here, turn the cluster's `stick` directory into a FAT image and plug it in with `STICK=`:

```sh
./make-seed-stick.sh work/stick.img work/cluster/stick
STICK=work/stick.img ./rbnode.sh 1 run
```

The node's console then says `seed installed from the RBSEED stick`. To add machines to the running cluster, `relish image seed` writes more seeds into the same directory.

### Or serve the netboot with relish

`relish netboot` can run on the server too, inside the `nb` namespace, in place of the lab's own ProxyDHCP and HTTP services (`sudo systemctl stop l2lab-proxy l2lab-http` first). The manual describes it; CI installs through it on every lab build (`image/tests/relish-netboot-install.sh`).

### Measuring the fleet

`fleet-measure.sh` samples every node over SSH into one CSV per node, for the Wyse lab's 24-hour run: memory, zram, bun's RSS, bytes written to the system disk, disk use, load and temperature. `fleet-nodes.py` tells it which nodes there are, from a cluster directory's `fleet.json` or from `relish nodes --output json` (`--relish`):

```sh
./fleet-measure.sh ~/wyse 300 288          # every 5 minutes for 24 hours
```

It needs root SSH on the nodes, so it only works on lab images, whose seeds carry a key (`--ssh-key`). No relish command samples these numbers yet, which is why the script stays.

## 5. The tour

`relish` runs on the server, which is in every node's `operator_cidrs`:

```sh
./ssh.sh
. ~/lab/env.sh
relish apply -f https://reliaburger.com/demo/podinfo.yaml
relish status
curl -H 'Host: podinfo.localhost' http://192.168.105.101/
relish path frontend --to redis
relish fault delay redis 300ms --from frontend --duration 2m --acknowledge
relish path frontend --to redis --count 3
relish fault kill frontend --count 1 --acknowledge
relish wtf
```

To pull a node's power cord, run `kill -9 $(cat work/rb3.pid)` on the Mac, and then `./rbnode.sh 3 run` to bring it back. The tour's `relish dashboard` step needs a browser, so skip it here.

## 6. OS updates and the fallback

Stage the next build with `--update`, then roll it node by node, leader last:

```sh
./stage-artefacts.sh <next-run-id> aarch64 <next-version> --update
./os-update.sh 192.168.105.105 <next-version>
```

`os-update.sh` runs the image's `os-stage`, which stands in for bun:
1. check the build's signed `SHA256SUMS`;
2. download the UKI and both `/usr` images and verify them;
3. run `systemd-sysupdate`, which writes the inactive slot and the ESP.

Then it reboots the node and waits until the node is back on the new version with `boot-complete.target` reached. That's when `systemd-bless-boot` marks the new UKI good.

For the bad update, build an image whose bun never gets healthy, stage it the same way, and don't wait. Start it with a dispatch (Actions → Appliance image → Run workflow, `broken_bun` on), or with a throwaway pull request into `main`, marked ready for review, that adds an empty `image/spike-broken-bun`. A draft builds no image, and since 27 December 2026 neither does a pull request into a release train: only a push to the train builds there, and a train never carries the marker file. The broken run must come at least two runs after the one the nodes run, so its version sorts above that run's next version:

```sh
gh workflow run appliance.yml --ref main -f broken_bun=true
./stage-artefacts.sh <broken-run-id> aarch64 <broken-version> --update
NOWAIT=1 ./os-update.sh 192.168.105.105 <broken-version>
```

`stage-artefacts.sh --update` serves the broken run's own key beside it, which `os-update.sh` hands to `os-stage`. Each of the two tries has until 150 s after the kernel starts for bun to be healthy and the node to have an address, or the boot check reboots it. After the second, systemd-boot falls back to the previous UKI and slot. Watch it with `./show.sh rb5.serial.log`.

Every lab run now signs with the same lab key ([#2967](https://github.com/reliaburger/reliaburger/issues/2967), [Lab OS signing key](../../docs/releasing.md#lab-os-signing-key)), so the served key is the same file from run to run, and a node installed from one run also takes a later run's update through bun with `relish os upgrade`. A run the lab key's secret didn't reach signs with a throwaway key, and its summary says so.

On x86_64 there's no need for a second run: every lab build carries a broken version of its own in `appliance-x86_64-next`, signed with its key, and CI's "OS fallback" step rolls it out and times the fallback (`image/tests/os-update.sh --fallback`).

`keeper.toml` is a small app with a managed volume that appends a line every time it starts. Deploy it before an update to check that volume data survives.

## 7. The virtual Wyse

```sh
./wyse.sh 1 fresh
./show.sh wyse1.serial.log
```

This is x86-64 under TCG with a Westmere CPU (no AVX, like the Wyse's Atom), 2 GiB and an 8 GB disk. It uses real firmware PXE, with the disk first in the boot order, so one QEMU process installs and then boots the installed system. On the first run the install took 29 s, and bun was healthy 62 s into the installed system's boot.

## 8. Tear down

```sh
./down.sh
```

This kills the nodes and Wyses, shuts the server down cleanly and closes any tunnels. The disks stay in `work/`, so `./server-up.sh` and `./rbnode.sh <n> run` pick up where you left off. To start from nothing, delete `work/` yourself.

## 9. The hardware lane

`run-lab.sh` is the release gate's hardware lane (#2656): it reinstalls the lab's real machines (three Dell Wyse 3040s so far) over netboot, claims them, runs every check the QEMU lab can't, and writes the qualification record. [`docs/releasing.md`](../../docs/releasing.md#the-hardware-lane) says when it runs. It started as the run sheet on the maintainer's laptop and moved here with its fixes from the first full runs.

### The config

Everything that names the lab lives in `lab.toml`, which git ignores: the machines (name, MAC, address), the router, and the plugs. Start from the example:

```sh
cp lab.example.toml lab.toml
./run-lab.sh ~/wyse-lab/lab-v0.4.1 plan
```

`hardware/labconf.py` reads it and stops the run before anything touches a machine if it's missing, partial or wrong, listing every problem. The schema, all of it in `lab.example.toml` with comments:

| Key | Says |
|---|---|
| `[lab] name` | The cluster's name; the install step's wipe confirmation must repeat it |
| `[lab] network`, `interface` | The lab's subnet, and the Mac's adapter on its switch |
| `[lab] ssh_key` | The public key the claim puts on the units |
| `[lab] failover_address` | A free address for the #2109 failover check (optional) |
| `[router] address` | The Mac that routes the lab ([`mac/README.md`](mac/README.md)): DHCP, NAT, operator and OS channel |
| `[router] mac_pf` | `true` when that Mac can cut a unit off with `pfctl` |
| `[router] channel_port` | The OS channel's port (8000) |
| `[plugs] keys` | The Tuya keys file, `plugs.json` by default, relative to `lab.toml` |
| `[[machine]]` | `name`, `mac`, `address`, and optionally `power_plug`, and `cable_plug` or the pair `cable_down`/`cable_up` |

The first three machines have fixed roles. The first takes the ten reboots, the power pull, the network cut and out of tries. The second takes the cable pull, the network-first boot and the SIGKILL drill. The third takes the broken update.

The plugs are Tuya smart plugs on the home network (EIGHTREE ET32 so far), switched locally by `hardware/power.py` with `tinytuya`. `python -m tinytuya wizard` reads each plug's local key from Tuya's cloud once; copy them into `plugs.json` in `power.py`'s format. The keys switch the plugs from anywhere on that network, so `plugs.json`, and the four files the wizard writes, are in `.gitignore`, and `image/tests/test_lab_ignore.py` fails if a rule goes.

### A run

```sh
RUN=<appliance run id> ./run-lab.sh ~/wyse-lab/lab-v0.4.1 fetch
LAB_CONFIRM_WIPE=wyse ./run-lab.sh ~/wyse-lab/lab-v0.4.1 all
```

The steps run in this order, whatever order you name them in, and each leaves `results/.done-<step>`, so `all` picks up where it stopped:

| Step | Does | Who |
|---|---|---|
| `fetch` | Downloads the lab build's images and builds or downloads `relish` (only when named) | script |
| `stopsoak` | Stops the last soak's sampler, boot-log listener and channel server | script |
| `netboot` | Writes `start-netboot.sh` (never wipes) | you start it, with sudo |
| `install` | Wipes and reinstalls every machine, confirmed by `relish machines` | you start the install netboot |
| `claim` | `relish machines claim` with the lab's operator key, then checks every node is alive | script |
| `console` | The dashboard on each monitor (#2150); optional | you |
| `chaos` | The chaos suite after a cold boot (#2242, #286) | script |
| `fallback` | A broken update falls back (#2143), twice (#2602), and out of tries stays up (#2581) | script |
| `cable` | The next version with the cable out for both tries (#2245) | plug or router, else you |
| `update` | A stalled download (#2418), then the rollout to the next version | script |
| `bootorder` | Network-first with netboot serving (#2603) | script |
| `netbootoff` | Stops netboot and starts the boot-log listener | you stop netboot |
| `reboots` | Ten warm reboots | script |
| `drills` | SIGKILL of Bun, then a reboot of the leader | script |
| `power` | A power pull on a follower | plug, else you |
| `pf` | A network cut and restore at the Mac | `pfctl`, else you |
| `failover` | The #2109 address: a move, a crash of its holder, and staying put | script |
| `soak` | The soak workload, and `hardware/sample.sh` sampling every node each minute | script |
| `record` | Writes `docs/qualification/DATE-vX.Y.Z-hardware.md` (runs every time) | script |

A step that couldn't run stops the lane and leaves no marker. A check that ran and failed is a `fail` line in `results/verdicts.tsv`, which the record turns into its table, and the lane carries on, so one bad check doesn't cost the afternoon. `LAB_UNATTENDED=1` turns every question into a failure instead of a wait, and records the console check as not checked. If the lane stops half way, through Ctrl-C or a failed command, it switches back on any plug it turned off and lifts a network cut before it exits.

### The 0.4.2 exit test

0.4.2's exit test (#2114) cuts the power to the node running a PostgreSQL with a standby, and checks that it serves again from the standby within its window, that it lost no more than its `max_loss`, that it has a standby with a current copy again while the old node comes back without starting it, and that a second writer never ran. [`hardware/exit-test-0.4.2.md`](hardware/exit-test-0.4.2.md) is its run sheet, with [`hardware/workloads/exit-test.toml`](hardware/workloads/exit-test.toml). It also pulls a running home's cable, restores from an archive onto another node and rehearses the archive. It was rehearsed once on the QEMU lab (29 December 2026) and hasn't been run on the Wyses, and it runs by hand after `claim`: its steps move into `run-lab.sh` once they've passed once.

### Bun upgrades on the lab

A cluster bun upgrade needs two signatures: the release key's, and the operator's, checked against each node's `[upgrades] external_signing_key` ([Upgrading bun](../../docs/manual/12_operations.md#upgrading-bun)). A claim without that key leaves nodes that refuse every `relish upgrade start` with a 409 ([#3101](https://github.com/reliaburger/reliaburger/issues/3101)). So the `claim` step makes an operator key on the Mac the first time, with `relish dev keygen`, keeps it in the lab folder as `operator-key/release.key` and `release.pub`, and passes the public half to the claim with `--external-signing-key`. A second claim in the same folder reuses it. relish records it in `cluster/fleet.json`, so a unit added later with `relish machines claim` trusts it too.

To upgrade the lab's bun to a release's, countersign that release's binary with the key and pass the envelope `countersign-bun.sh` writes:

```sh
gh release download <tag> -p bun-linux-x86_64 -p bun-linux-x86_64.sig
./countersign-bun.sh ~/wyse-lab/lab-v0.4.1 bun-linux-x86_64
~/wyse-lab/lab-v0.4.1/relish upgrade start --binary bun-linux-x86_64 --sig bun-linux-x86_64.lab.sig
```

It writes `bun-linux-x86_64.lab.sig` and leaves the release's `.sig` as it came. The binary still needs a release signature the running bun trusts: a bun built from source, as a lab image's is, has none, so it can't be the target. The operator key is not the lab OS key ([#2967](https://github.com/reliaburger/reliaburger/issues/2967)): it is made on the Mac and never leaves it, so no image, CI run or release trusts it, and losing it costs a new claim. `image/tests/test_run_lab.py` and `image/tests/test_lab_countersign.py` cover both scripts.

### What the lane never does

- **Wipe without being told.** Only the `install` step writes the wiping netboot script, and only after `LAB_CONFIRM_WIPE=<lab name>` or the typed answer `wipe <lab name>`. Once the machines are installed, `.installed` exists, and the install step and the script both refuse. On 5 December 2026 a restarted wipe netboot wiped the council's leader, which is why `start-netboot.sh` can never wipe.
- **Trust a pipe into `grep -q`.** Under `pipefail`, `grep -q` exits at its first match, the writer dies of SIGPIPE, and the pipeline fails on a match. Every check captures the output in a variable first.
- **Match boot logs by time.** It takes a line mark in `results/01-netboot.log` before each action and reads only what came after.
- **Ask SSH whether an install finished.** A fresh appliance keeps SSH off until it's claimed, so the install is confirmed by `relish machines` listing the unit's MAC.
